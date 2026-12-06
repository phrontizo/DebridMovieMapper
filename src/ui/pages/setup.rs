//! First-start setup: seven screens that need no session, and the confirmation that finishes setup.
//!
//! The screens are the admin, the connections, the other users, the stored Trakt lists (only when
//! there are any), the titles already in the library, the finished titles (only when the rule
//! offers any), the settings, and the confirmation (rule 24 of the settings design). Until the
//! confirmation, these pages write the draft (`setup::SETUP_DRAFT`), the settings record from the
//! connections and settings screens, which save as the Settings page saves and can switch to
//! another debrid account or Jellyfin server, and, with each watch reading they take, the title
//! records of the watched shows in the library (`titles::refresh_titles`); nothing else. No page of
//! setup shows a token, a key, a proxy address or a release search address, typed or stored. A
//! password is hashed before the draft is written, and it is never stored, logged, echoed into a
//! form or put in a redirect. Every user id, Trakt name, Jellyfin account and title a form names is
//! checked against the draft, the stored Trakt names, the list Jellyfin returns and the library,
//! and an unknown one is dropped.

use super::{
    chosen_link, finished, form_error, jellyfin_field, jellyfin_users, message, password_label,
    user_error_message, JellyfinUsers,
};
use crate::app_state::AppState;
use crate::auth::{hash_password_limited, random_hex, MIN_PASSWORD_CHARS};
use crate::config::Config;
use crate::error::AppError;
use crate::setup::{
    self, DraftUser, Known, LibraryRow, RowChoice, SetupDraft, SetupStep, SetupSummary, SetupWatch,
    SETUP_DRAFT,
};
use crate::store::{title_key, Store, WantedRecord};
use crate::ui::html::{layout, Nav};
use crate::ui::http::{
    page, read_form, redirect, title_value, Form, MAX_FORM_BYTES, MAX_SETUP_FORM_BYTES,
};
use crate::ui::UiService;
use crate::users::{validate_new, NewUser, Role};
use crate::vfs::MediaType;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

mod connections;
use connections::{connections_screen, post_connections, post_settings, settings_screen};

/// How long the setup pages reuse one reading of the watch state.
pub(crate) const WATCH_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// The most users the draft holds.
const MAX_DRAFT_USERS: usize = 50;

/// The setup page, which shows the step the draft is on.
const SETUP: &str = "/ui/setup";

/// The connections screen, which a GET shows once the draft is past the admin step.
const CONNECTIONS: &str = "/ui/setup/connections";

/// The settings screen, which a GET shows once the draft has reached the confirmation.
const SETTINGS: &str = "/ui/setup/settings";

/// On the library step while the first read runs, below how far it has got (rule 25).
const READING_WAIT: &str =
    "This page looks again every few seconds, and shows the titles once the read is done.";

/// On the library step while the debrid service cannot be read.
pub(crate) const READ_FAILED: &str = "The debrid service could not be read, so the library is not \
     known yet. DMM tries again at every scan, and this page looks again every few seconds.";

/// How often the waiting library step asks again, in seconds.
const READING_REFRESH_SECS: u32 = 5;

/// On the users step after a change of the Jellyfin connection took the draft's links away. The
/// users step has no control that links a user already in the draft, so it says how each is linked
/// again: a user by being added again, the admin through the admin step.
pub(crate) const UNLINKED: &str = "The Jellyfin connection changed, so every link to a Jellyfin \
     account was taken away, and a user with no password of their own was taken out of setup. To \
     link a user again, remove them and add them back with their Jellyfin account, and with their \
     password if they had one. To link the admin again, use Back to reach the admin step and send \
     it again with their Jellyfin account and password.";

/// What a confirmation answers when it cannot tell which Jellyfin server is in use: the settings
/// could not be read, or the record names none and Jellyfin did not answer.
pub(crate) const SERVER_UNKNOWN: &str = "The settings or Jellyfin could not be read, so setup was \
     not finished and nothing was changed. Try again in a moment.";

/// What a confirmation answers when the Jellyfin server changed after the draft's users were
/// linked to it.
pub(crate) const SERVER_CHANGED: &str = "The Jellyfin server changed after the users were linked, \
     so setup was not finished and nothing was written. The links were taken away: link the users \
     again.";

/// The watch reading the library step and the confirmation share, with what it was read for.
pub(crate) struct HeldWatch {
    pub read_at: tokio::time::Instant,
    /// `(user id, Jellyfin id)` of every linked draft user, in draft order.
    pub linked: Vec<(String, String)>,
    pub trakt_map: BTreeMap<String, Option<String>>,
    pub watch: SetupWatch,
}

/// `(user id, Jellyfin id)` of every draft user with a link, in draft order.
fn linked_users(draft: &SetupDraft) -> Vec<(String, String)> {
    draft
        .users
        .iter()
        .filter_map(|u| {
            u.jellyfin
                .as_ref()
                .map(|(id, _)| (u.id.clone(), id.clone()))
        })
        .collect()
}

/// Whether `held` may be used for `draft` at `now`: read less than [`WATCH_MAX_AGE`] ago, for the
/// same linked users and the same Trakt mapping.
pub(crate) fn reusable(held: &HeldWatch, draft: &SetupDraft, now: tokio::time::Instant) -> bool {
    now.saturating_duration_since(held.read_at) < WATCH_MAX_AGE
        && held.linked == linked_users(draft)
        && held.trakt_map == draft.trakt_map
}

/// Whether a path is one of the setup pages: `/ui/setup` or anything under `/ui/setup/`.
pub(crate) fn is_setup_path(path: &str) -> bool {
    path == SETUP || path.starts_with("/ui/setup/")
}

/// A date as the pages write it, "6 December 2026" (UTC).
pub(crate) fn date_text(secs: u64) -> String {
    i64::try_from(secs)
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|d| d.format("%-d %B %Y").to_string())
        .unwrap_or_default()
}

/// The watch reading for the request's draft: the held one while [`reusable`], otherwise a new one,
/// which is then held. A failed read is not held, so the next request tries again.
async fn watch_reading(ui: &UiService, s: &Setup, now: u64) -> Result<SetupWatch, AppError> {
    let draft = &s.draft;
    let mut held = ui.setup_watch.lock().await;
    if let Some(h) = held.as_ref() {
        if reusable(h, draft, tokio::time::Instant::now()) {
            return Ok(h.watch.clone());
        }
    }
    *held = None;
    let jellyfin = ui.app.jellyfin_client.get();
    match setup::read_watch(jellyfin.as_deref(), draft, &s.wanted, now).await {
        Ok(watch) => {
            // The title records the plan judges watched shows by, fetched once per reading
            // through the scan loop's refresh: a fresh record costs no request, and a TMDB
            // failure ends the pass after one title's retries.
            let shows = setup::watched_shows(&s.library_shows, &watch);
            // Setup holds no run gate, so nothing cuts the refresh short.
            let tmdb = &ui.app.tmdb_client;
            crate::titles::refresh_titles(&ui.app.store, tmdb, &shows, now, || false).await;
            *held = Some(HeldWatch {
                read_at: tokio::time::Instant::now(),
                linked: linked_users(draft),
                trakt_map: draft.trakt_map.clone(),
                watch: watch.clone(),
            });
            Ok(watch)
        }
        Err(e) => {
            warn!("Setup could not read the watch state from Jellyfin: {e}");
            Err(e)
        }
    }
}

// ── the draft and where it stands ────────────────────────────────────────────

/// The stored draft, or an empty one. A draft that does not decode starts setup again; the log
/// names only where it stopped decoding, since the draft holds password hashes.
async fn load_draft(store: &Store) -> SetupDraft {
    let Some(text) = store.ui_setting(SETUP_DRAFT).await else {
        return SetupDraft::default();
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        warn!(
            "The setup draft does not decode (line {}, column {}); setup starts again",
            e.line(),
            e.column()
        );
        SetupDraft::default()
    })
}

/// What a setup request works from: the draft, and the stored Trakt names `(slug, user name)` and
/// Trakt rows from one read of what setup plans from (`Store::setup_snapshot`), and the
/// configuration as it was when the request came in.
struct Setup {
    draft: SetupDraft,
    trakt: Vec<(String, String)>,
    wanted: Vec<WantedRecord>,
    /// The TMDB ids of the shows in the library.
    library_shows: BTreeSet<u64>,
    /// The request's one reading of the configuration (`ui::Ctx::config` for a signed-in page).
    config: Arc<Config>,
}

impl Setup {
    /// Fails when the read fails: the steps and the Trakt step's lists depend on what it holds,
    /// and an empty read would hide the Trakt step.
    async fn load(ui: &UiService, config: Arc<Config>) -> Result<Self, AppError> {
        let snapshot = ui.app.store.setup_snapshot().await?;
        let library_shows = crate::tasks::group_owned(&snapshot.owned)
            .into_keys()
            .filter(|(media_type, _)| *media_type == MediaType::Show)
            .map(|(_, id)| id)
            .collect();
        Ok(Self {
            draft: load_draft(&ui.app.store).await,
            trakt: snapshot.trakt_names,
            wanted: snapshot.wanted,
            library_shows,
            config,
        })
    }

    fn has_trakt(&self) -> bool {
        !self.trakt.is_empty()
    }

    /// The step the admin is on. A draft with no users is at the admin step, and a Trakt step with
    /// no Trakt names stored is the library step.
    fn step(&self) -> SetupStep {
        if self.draft.users.is_empty() {
            return SetupStep::Admin;
        }
        match self.draft.step {
            SetupStep::Trakt if !self.has_trakt() => SetupStep::Library,
            step => step,
        }
    }

    /// Whether the draft has reached `step`, which must exist. No step after the admin's is reached
    /// until the connections screen is sent and accepted (decision 6 of Task 10).
    fn reached(&self, step: SetupStep) -> bool {
        (step == SetupStep::Admin || self.draft.connections_done)
            && (step != SetupStep::Trakt || self.has_trakt())
            && self.step() >= step
    }

    fn next(&self, step: SetupStep) -> SetupStep {
        match step {
            SetupStep::Admin => SetupStep::Users,
            SetupStep::Users if self.has_trakt() => SetupStep::Trakt,
            SetupStep::Users | SetupStep::Trakt => SetupStep::Library,
            SetupStep::Library | SetupStep::Confirm => SetupStep::Confirm,
        }
    }

    fn previous(&self, step: SetupStep) -> SetupStep {
        match step {
            SetupStep::Admin | SetupStep::Users => SetupStep::Admin,
            SetupStep::Trakt => SetupStep::Users,
            SetupStep::Library if self.has_trakt() => SetupStep::Trakt,
            SetupStep::Library => SetupStep::Users,
            SetupStep::Confirm => SetupStep::Library,
        }
    }

    /// Every draft user other than `except`, as `validate_new` compares them.
    fn others(&self, except: Option<&str>) -> Vec<(String, Option<(String, String)>)> {
        self.draft
            .users
            .iter()
            .filter(|u| Some(u.id.as_str()) != except)
            .map(|u| (u.name.clone(), u.jellyfin.clone()))
            .collect()
    }
}

/// Store `draft` and go back to the setup page.
async fn save(ui: &UiService, draft: &SetupDraft) -> Response<Body> {
    match store_draft(&ui.app.store, draft).await {
        Ok(()) => redirect(SETUP),
        Err(e) => draft_not_stored(&e),
    }
}

/// Store `draft` with a fresh revision.
async fn store_draft(store: &Store, draft: &SetupDraft) -> Result<(), AppError> {
    let draft = SetupDraft {
        revision: random_hex(8),
        ..draft.clone()
    };
    store_draft_as_is(store, &draft).await
}

/// Store `draft` as it is, its revision included: for the mark a save of the connections screen
/// stores before a change, and for the draft as it was when that change was not made.
async fn store_draft_as_is(store: &Store, draft: &SetupDraft) -> Result<(), AppError> {
    match serde_json::to_string(draft) {
        Ok(text) => store.set_ui_setting(SETUP_DRAFT, text).await,
        Err(e) => Err(AppError::Task(format!(
            "the setup draft did not serialise: {e}"
        ))),
    }
}

/// The answer when the draft could not be stored.
fn draft_not_stored(e: &AppError) -> Response<Body> {
    warn!("The setup draft could not be stored: {e}");
    message(
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
        "Not saved",
        html! { "This step was not saved. " a href=(SETUP) { "Try again." } },
    )
}

// ── requests ─────────────────────────────────────────────────────────────────

/// Answer a request for a setup page. `config` is the request's one reading of the
/// configuration, which every value the pages show comes from.
pub(crate) async fn handle<B>(
    ui: &UiService,
    req: Request<B>,
    now: u64,
    config: Arc<Config>,
) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let path = req.uri().path().to_string();
    if req.method() == Method::GET {
        if ![SETUP, CONNECTIONS, SETTINGS].contains(&path.as_str()) {
            return redirect(SETUP);
        }
        let mut s = match Setup::load(ui, config).await {
            Ok(s) => s,
            Err(e) => return library_unreadable(&e),
        };
        // A GET takes no lock, so it cannot tell a mark a save in flight stored from one a save
        // cut short left: it shows the screen the draft will be on once the change is finished,
        // and writes nothing.
        s.draft.finish_interrupted();
        return match path.as_str() {
            CONNECTIONS if s.step() != SetupStep::Admin => {
                connections_screen(ui, &s, StatusCode::OK, None).await
            }
            SETTINGS if s.reached(SetupStep::Confirm) => {
                settings_screen(ui, &s, StatusCode::OK, None, None).await
            }
            SETUP => show(ui, &s, now).await,
            _ => redirect(SETUP),
        };
    }
    if req.method() != Method::POST {
        return super::not_found(None);
    }
    // Only the library step and the finished titles screen send a field for every title they show.
    let limit = if path == "/ui/setup/library" || path == "/ui/setup/finished" {
        MAX_SETUP_FORM_BYTES
    } else {
        MAX_FORM_BYTES
    };
    // Nobody is signed in before setup is finished, and the sign-in page leads to setup then, so
    // the way back is setup itself.
    let form = match read_form(req.into_body(), limit).await {
        Ok(form) => form,
        Err(e) => return form_error(e, None, SETUP, "Back to setup."),
    };
    // Owned, so the connections screen's save can hand it to the task it runs in.
    let draft_lock = ui.setup_draft.clone().lock_owned().await;
    // A confirmation may have finished setup while this form waited for the lock; a draft saved
    // now, holding a password hash, would never be read or removed. A mark that cannot be read is
    // not taken for an unfinished setup, as the UI's own check before the page takes none.
    match ui.app.store.try_setup_finished_at().await {
        Ok(Some(_)) => return redirect(super::HOME),
        Ok(None) => {}
        Err(e) => {
            warn!("A setup form could not read whether first-start setup is finished: {e}");
            return crate::ui::store_unreadable();
        }
    }
    let mut s = match Setup::load(ui, config).await {
        Ok(s) => s,
        Err(e) => return library_unreadable(&e),
    };
    // The save of the connections screen holds the draft lock from start to end, so a mark this
    // form finds was left by a save a panic cut short: the change is finished before this form
    // does its own work (finding 2 of Task 10's review).
    if s.draft.finish_interrupted() {
        info!("Setup's draft followed a change of connection a save left unfinished");
        s.draft.revision = random_hex(8);
        if let Err(e) = store_draft_as_is(&ui.app.store, &s.draft).await {
            return draft_not_stored(&e);
        }
    }
    match path.as_str() {
        "/ui/setup/admin" => post_admin(ui, s, &form).await,
        CONNECTIONS => post_connections(ui, s, form, now, draft_lock).await,
        SETTINGS => post_settings(ui, s, &form).await,
        "/ui/setup/users/add" => post_add_user(ui, s, &form).await,
        "/ui/setup/users/remove" => {
            if !s.reached(SetupStep::Users) {
                return redirect(SETUP);
            }
            let id = form.get("id").unwrap_or_default();
            if s.draft.remove_user(id) {
                s.draft.finished_submitted = false;
                return save(ui, &s.draft).await;
            }
            redirect(SETUP)
        }
        "/ui/setup/users/done" => {
            if !s.reached(SetupStep::Users) {
                return redirect(SETUP);
            }
            s.draft.step = s.next(SetupStep::Users);
            // The step is sent, so its line about links taken away has been read.
            s.draft.links_taken = false;
            save(ui, &s.draft).await
        }
        "/ui/setup/trakt" => post_trakt(ui, s, &form).await,
        "/ui/setup/library" => post_library(ui, s, &form, now).await,
        "/ui/setup/finished" => post_finished(ui, s, &form, now).await,
        "/ui/setup/confirm" => post_confirm(ui, s, &form, now).await,
        "/ui/setup/back" => {
            // The connections screen, shown at any step until it is accepted, goes back to the
            // admin step.
            let back = if s.draft.connections_done {
                s.previous(s.step())
            } else {
                SetupStep::Admin
            };
            if s.draft.users.is_empty() || back == s.draft.step {
                return redirect(SETUP);
            }
            s.draft.step = back;
            save(ui, &s.draft).await
        }
        _ => super::not_found(None),
    }
}

/// `GET /ui/setup`: the screen the draft is on, in the order of rule 24. Until the connections
/// screen is accepted, every step after the admin's shows it; at `Confirm` the finished titles
/// screen comes first while it is due, then the settings screen until it is accepted, then the
/// confirmation. The users step says that links were taken away while the draft's `links_taken`
/// says so.
async fn show(ui: &UiService, s: &Setup, now: u64) -> Response<Body> {
    let step = s.step();
    if step != SetupStep::Admin && !s.draft.connections_done {
        return connections_screen(ui, s, StatusCode::OK, None).await;
    }
    match step {
        SetupStep::Admin => {
            let name = s.draft.users.first().map_or("", |u| u.name.as_str());
            admin_page(ui, s, name, None).await
        }
        SetupStep::Users => users_page(ui, s, "", None).await,
        SetupStep::Trakt => trakt_page(s),
        SetupStep::Library => library_page(ui, s, now).await,
        SetupStep::Confirm => {
            if !s.draft.finished_submitted {
                if let Some(screen) = finished_page(ui, s, now).await {
                    return screen;
                }
            }
            if !s.draft.settings_done {
                return settings_screen(ui, s, StatusCode::OK, None, None).await;
            }
            confirm_page(ui, s, now, None).await
        }
    }
}

/// Hash `password` for the draft. `None`, logged, when hashing failed.
async fn hash(password: &str) -> Option<String> {
    hash_password_limited(password.to_string())
        .await
        .inspect_err(|e| warn!("Setup could not hash a password: {e}"))
        .ok()
}

/// The answer when a password could not be hashed.
fn not_hashed() -> Response<Body> {
    message(
        StatusCode::INTERNAL_SERVER_ERROR,
        None,
        "Not saved",
        html! { "The password could not be stored. " a href=(SETUP) { "Try again." } },
    )
}

/// `POST /ui/setup/admin`: the first user, an admin with a local password and an optional link.
/// Sent again, it replaces the first user and keeps its id.
async fn post_admin(ui: &UiService, mut s: Setup, form: &Form) -> Response<Body> {
    let name = form.get("name").unwrap_or_default();
    let password = form.get("password").unwrap_or_default();
    let problem = |text: String| (name, text);
    if password.chars().count() < MIN_PASSWORD_CHARS {
        let text =
            format!("The admin needs a password of at least {MIN_PASSWORD_CHARS} characters.");
        return admin_page(ui, &s, name, Some(problem(text))).await;
    }
    let link = match chosen_link(ui.app.jellyfin_client.get().as_deref(), form).await {
        Ok(link) => link,
        Err(text) => return admin_page(ui, &s, name, Some(problem(text.into()))).await,
    };
    let admin_id = s.draft.users.first().map(|u| u.id.clone());
    let new = NewUser {
        name: name.to_string(),
        role: Role::Admin,
        password: Some(password.to_string()),
        jellyfin: link.clone(),
    };
    if let Err(e) = validate_new(&s.others(admin_id.as_deref()), &new) {
        return admin_page(ui, &s, name, Some(problem(user_error_message(&e).into()))).await;
    }
    let Some(password_hash) = hash(password).await else {
        return not_hashed();
    };
    if link.is_some() {
        s.draft.jellyfin_server = present_server(&ui.app).await;
    }
    let admin = DraftUser {
        id: admin_id.unwrap_or_else(|| random_hex(8)),
        name: name.trim().to_string(),
        role: Role::Admin,
        password_hash: Some(password_hash),
        jellyfin: link,
    };
    match s.draft.users.first_mut() {
        Some(first) => *first = admin,
        None => s.draft.users.push(admin),
    }
    s.draft.step = SetupStep::Users;
    s.draft.finished_submitted = false;
    save(ui, &s.draft).await
}

/// `POST /ui/setup/users/add`: another user, with a password, a link, or both.
async fn post_add_user(ui: &UiService, mut s: Setup, form: &Form) -> Response<Body> {
    if !s.reached(SetupStep::Users) {
        return redirect(SETUP);
    }
    let name = form.get("name").unwrap_or_default();
    if s.draft.users.len() >= MAX_DRAFT_USERS {
        let text = format!("Setup adds at most {MAX_DRAFT_USERS} users.");
        return users_page(ui, &s, name, Some(text)).await;
    }
    let role = match form.get("role") {
        Some("admin") => Role::Admin,
        _ => Role::User,
    };
    let password = form.get("password").filter(|p| !p.is_empty());
    let link = match chosen_link(ui.app.jellyfin_client.get().as_deref(), form).await {
        Ok(link) => link,
        Err(text) => return users_page(ui, &s, name, Some(text.into())).await,
    };
    let new = NewUser {
        name: name.to_string(),
        role,
        password: password.map(str::to_string),
        jellyfin: link.clone(),
    };
    if let Err(e) = validate_new(&s.others(None), &new) {
        return users_page(ui, &s, name, Some(user_error_message(&e).into())).await;
    }
    let password_hash = match password {
        Some(p) => match hash(p).await {
            Some(h) => Some(h),
            None => return not_hashed(),
        },
        None => None,
    };
    if link.is_some() {
        s.draft.jellyfin_server = present_server(&ui.app).await;
    }
    s.draft.users.push(DraftUser {
        id: random_hex(8),
        name: name.trim().to_string(),
        role,
        password_hash,
        jellyfin: link,
    });
    s.draft.finished_submitted = false;
    save(ui, &s.draft).await
}

/// Which Jellyfin server the service uses, as setup can tell it ([`server_in_use`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerInUse {
    /// The server whose id this is. Never shown or logged.
    Server(String),
    /// The settings hold no Jellyfin connection.
    NoServer,
    /// The settings could not be read, or they name no server and Jellyfin did not answer.
    Unknown,
}

/// Which Jellyfin server the service uses: none while the settings record holds no Jellyfin
/// connection; otherwise the server the record names, or, while it names none, the one the held
/// client reads, which is then recorded (`AppState::record_identity`). A record that cannot be read,
/// and a server that does not answer while the record names none, are `Unknown`.
async fn server_in_use(app: &AppState) -> ServerInUse {
    let record = match crate::settings::load(&app.store).await {
        Ok(Some(record)) => record,
        Ok(None) => return ServerInUse::Unknown,
        Err(e) => {
            warn!("Setup could not read which Jellyfin server the settings name: {e}");
            return ServerInUse::Unknown;
        }
    };
    if record.jellyfin.connection().is_none() {
        return ServerInUse::NoServer;
    }
    if let Some(id) = record.identity.jellyfin_server {
        return ServerInUse::Server(id);
    }
    let Some((client, id)) = app.connections.present_server_id().await else {
        return ServerInUse::Unknown;
    };
    if let Err(e) = app.record_identity(None, Some((client, id.clone()))).await {
        warn!("Which Jellyfin server the address names could not be recorded: {e}");
    }
    ServerInUse::Server(id)
}

/// The id of the Jellyfin server a link made now is made on ([`server_in_use`]), or `None` when it
/// cannot be told.
async fn present_server(app: &AppState) -> Option<String> {
    match server_in_use(app).await {
        ServerInUse::Server(id) => Some(id),
        ServerInUse::NoServer | ServerInUse::Unknown => None,
    }
}

/// Whether the Jellyfin server the draft's links were made on is still the one the service uses
/// ([`server_in_use`]). True for a draft with no link, and for one that names no server, as a draft
/// written before the draft kept it does: its links were made on the server set then, and every
/// change of server since took them away. False only for another server, or for none. `Err` when
/// the server in use cannot be told: that is no change of server, and changes nothing.
async fn links_hold(app: &AppState, draft: &SetupDraft) -> Result<bool, ()> {
    let Some(made_on) = draft.jellyfin_server.as_deref() else {
        return Ok(true);
    };
    if draft.users.iter().all(|u| u.jellyfin.is_none()) {
        return Ok(true);
    }
    match server_in_use(app).await {
        ServerInUse::Server(now) => Ok(crate::jellyfin_client::same_id(&now, made_on)),
        ServerInUse::NoServer => Ok(false),
        ServerInUse::Unknown => Err(()),
    }
}

/// `POST /ui/setup/trakt`: each stored Trakt name given to a draft user, or skipped. A name
/// given to anyone the draft does not have is skipped.
async fn post_trakt(ui: &UiService, mut s: Setup, form: &Form) -> Response<Body> {
    if !s.reached(SetupStep::Trakt) {
        return redirect(SETUP);
    }
    let mut map = BTreeMap::new();
    for (slug, _) in &s.trakt {
        let user = form
            .get(&format!("trakt.{slug}"))
            .filter(|id| s.draft.user(id).is_some())
            .map(str::to_string);
        map.insert(slug.clone(), user);
    }
    s.draft.trakt_map = map;
    s.draft.step = SetupStep::Library;
    save(ui, &s.draft).await
}

/// `POST /ui/setup/library`: the admin's choice for each title the table showed. A row that comes
/// to its suggestion is dropped from the draft, so it keeps following the suggestion. The bulk
/// button "mine" puts each row the table showed with no list on the admin's list. "next" goes on
/// to the "Finished titles" screen, which shows before the confirmation when it has anything to
/// offer.
async fn post_library(ui: &UiService, mut s: Setup, form: &Form, now: u64) -> Response<Body> {
    // Before the first read of the library is done the table is not whole (rule 25).
    if !s.reached(SetupStep::Library) || !ui.app.first_scan.is_done() {
        return redirect(SETUP);
    }
    let watch = match watch_reading(ui, &s, now).await {
        Ok(watch) => watch,
        Err(_) => return unreadable(&s, Screen::Library),
    };
    let rows = match setup::library_rows(&ui.app.store, &s.draft, &watch).await {
        Ok(rows) => rows,
        Err(e) => return library_unreadable(&e),
    };
    let by_key: HashMap<String, &LibraryRow> = rows
        .iter()
        .map(|r| (title_value(&r.media_type, r.tmdb_id), r))
        .collect();
    // Each title's ticks, as `<title>.<user id>`; a title's form key holds one dot.
    let mut ticked: HashMap<&str, Vec<&str>> = HashMap::new();
    for value in form.all("on") {
        match value.rsplit_once('.') {
            Some((key, user)) if !user.is_empty() => ticked.entry(key).or_default().push(user),
            _ => {}
        }
    }
    let kept: HashSet<&str> = form.all("keep").into_iter().collect();
    let action = form.get("action").unwrap_or_default();
    let admin_id = s
        .draft
        .users
        .first()
        .map(|u| u.id.clone())
        .unwrap_or_default();
    let mut seen = HashSet::new();
    for key in form.all("row") {
        let Some(row) = by_key.get(key) else { continue };
        if !seen.insert(key) {
            continue;
        }
        let ticks = ticked.get(key).map(Vec::as_slice).unwrap_or_default();
        // A table drawn for users the draft no longer has: leave the row as it was, so a title
        // ticked only for a removed user does not come to no list.
        if ticks.iter().any(|id| s.draft.user(id).is_none()) {
            continue;
        }
        let mut choice = RowChoice {
            lists: s
                .draft
                .users
                .iter()
                .filter(|u| ticks.contains(&u.id.as_str()))
                .map(|u| u.id.clone())
                .collect(),
            keep_forever: kept.contains(key),
        };
        if action == "mine" && choice.lists.is_empty() {
            choice.lists = vec![admin_id.clone()];
        }
        let suggested = RowChoice {
            lists: row.suggestion.lists.clone(),
            keep_forever: row.suggestion.keep_forever,
        };
        let title = title_key(&row.media_type, row.tmdb_id);
        if choice == suggested {
            s.draft.rows.remove(&title);
        } else {
            s.draft.rows.insert(title, choice);
        }
    }
    s.draft.step = if action == "next" {
        SetupStep::Confirm
    } else {
        SetupStep::Library
    };
    // The rows may have changed, so the finished titles screen is due again.
    s.draft.finished_submitted = false;
    save(ui, &s.draft).await
}

/// `POST /ui/setup/finished`: the "Finished titles" screen. Each ticked title the screen offers
/// now goes on no list, as its row in the draft, and setup goes on to the confirmation. A ticked
/// title the screen does not offer now is dropped, and with nothing ticked the rows stay as they
/// were.
async fn post_finished(ui: &UiService, mut s: Setup, form: &Form, now: u64) -> Response<Body> {
    if !s.reached(SetupStep::Confirm) {
        return redirect(SETUP);
    }
    let watch = match watch_reading(ui, &s, now).await {
        Ok(watch) => watch,
        Err(_) => return unreadable(&s, Screen::Finished),
    };
    let offered = match setup::finished_rows(&ui.app.store, &s.draft, &watch).await {
        Ok(rows) => rows,
        Err(e) => return library_unreadable(&e),
    };
    let ticked = finished::ticked(form);
    for row in offered {
        if ticked.contains(&(row.media_type.clone(), row.tmdb_id)) {
            let no_list = RowChoice {
                lists: Vec::new(),
                keep_forever: false,
            };
            s.draft
                .rows
                .insert(title_key(&row.media_type, row.tmdb_id), no_list);
        }
    }
    s.draft.finished_submitted = true;
    save(ui, &s.draft).await
}

/// `POST /ui/setup/confirm`: finish setup from the library as it is now. Until the connections and
/// the settings screens are accepted it goes back to the missing one and writes nothing. It holds
/// the Jellyfin gate for reading (`AppState::jellyfin_gate`) from its watch reading to its store
/// write, so no change to another Jellyfin server comes between them, and under the gate it checks
/// that the server the draft's links were made on is still the one in use ([`links_hold`]): when it
/// is not, the links are taken away, the draft goes back to the users step and nothing is written
/// (409). A failed watch reading writes nothing. Until the "Finished titles" screen is sent, a
/// confirmation while it has anything to offer goes back to it and writes nothing. After a
/// confirmation that wrote, the jobs are nudged, the held reading is dropped, and the admin is sent
/// to My watchlist (`super::HOME`), where a person starts, which asks them to sign in (finding 16
/// of the follow-up).
async fn post_confirm(ui: &UiService, mut s: Setup, form: &Form, now: u64) -> Response<Body> {
    if !s.reached(SetupStep::Confirm) || !s.draft.settings_done {
        return redirect(SETUP);
    }
    let _reading = ui.app.jellyfin_gate.run().await;
    let hold = links_hold(&ui.app, &s.draft).await;
    if hold.is_err() {
        info!("Setup was not finished: which Jellyfin server is in use could not be told");
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            "Setup not finished",
            html! { (SERVER_UNKNOWN) " " a href=(SETUP) { "Try again." } },
        );
    }
    if hold == Ok(false) {
        info!("Setup was not finished: the Jellyfin server changed after the users were linked");
        s.draft.jellyfin_changed(None);
        *ui.setup_watch.lock().await = None;
        if let Err(e) = store_draft(&ui.app.store, &s.draft).await {
            return draft_not_stored(&e);
        }
        return message(
            StatusCode::CONFLICT,
            None,
            "Jellyfin changed",
            html! { (SERVER_CHANGED) " " a href=(SETUP) { "Go to the users step." } },
        );
    }
    let watch = match watch_reading(ui, &s, now).await {
        Ok(watch) => watch,
        Err(_) => return unreadable(&s, Screen::Confirm),
    };
    if !s.draft.finished_submitted {
        match setup::finished_rows(&ui.app.store, &s.draft, &watch).await {
            Ok(rows) if !rows.is_empty() => return redirect(SETUP),
            Ok(_) => {}
            Err(e) => return library_unreadable(&e),
        }
    }
    // The draft changed after the summary was drawn, from another tab perhaps: show the summary
    // of what would be written now instead of writing it.
    if form.get("revision").unwrap_or_default() != s.draft.revision {
        return confirm_page(ui, &s, now, Some(CHANGED)).await;
    }
    match setup::confirm(&ui.app.store, &s.draft, &watch, now).await {
        Ok(wrote) => {
            if wrote {
                ui.app
                    .reconcile_nudge
                    .send_modify(|n| *n = n.wrapping_add(1));
                *ui.setup_watch.lock().await = None;
            }
            redirect(super::HOME)
        }
        Err(e) => {
            warn!("Setup could not be finished: {e}");
            message(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "Setup not finished",
                html! { "Setup could not be saved, and nothing was changed. " a href=(SETUP) { "Try again." } },
            )
        }
    }
}

// ── pages ────────────────────────────────────────────────────────────────────

/// What a setup page shows, for the list of steps at its top: a step of the draft, or one of the
/// three screens that are no `SetupStep`. The connections screen shows at any step after the
/// admin's until `SetupDraft::connections_done`; the "Finished titles" and settings screens show at
/// `Confirm`, until `SetupDraft::finished_submitted` and `SetupDraft::settings_done` say they were
/// sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Screen {
    Admin,
    Connections,
    Users,
    Trakt,
    Library,
    Finished,
    Settings,
    Confirm,
}

const STEPS: [(Screen, &str); 8] = [
    (Screen::Admin, "Admin"),
    (Screen::Connections, "Connections"),
    (Screen::Users, "Users"),
    (Screen::Trakt, "Trakt lists"),
    (Screen::Library, "Existing library"),
    (Screen::Finished, "Finished titles"),
    (Screen::Settings, "Settings"),
    (Screen::Confirm, "Confirm"),
];

/// The list of steps, the current one marked. The Trakt step is shown only when Trakt names are
/// stored. The "Finished titles" screen is always listed, also when it is skipped because it has
/// nothing to offer.
fn steps(current: Screen, has_trakt: bool) -> Markup {
    let shown: Vec<&(Screen, &str)> = STEPS
        .iter()
        .filter(|(step, _)| *step != Screen::Trakt || has_trakt)
        .collect();
    html! {
        ol.steps {
            @for (i, (step, label)) in shown.iter().enumerate() {
                @if *step == current {
                    li.current aria-current="step" { (i + 1) " " (label) }
                } @else if *step < current {
                    li.done { (i + 1) " " (label) " ✓" }
                } @else {
                    li { (i + 1) " " (label) }
                }
            }
        }
    }
}

/// A whole setup page for `step`.
fn setup_page(status: StatusCode, s: &Setup, step: Screen, body: Markup) -> Response<Body> {
    page(
        status,
        layout(
            "Setup",
            None,
            Nav::None,
            html! {
                div.setup {
                    h1 { "First-start setup" }
                    (steps(step, s.has_trakt()))
                    (body)
                }
            },
        ),
    )
}

fn back_button() -> Markup {
    html! {
        form.inline method="post" action="/ui/setup/back" {
            button type="submit" { "Back" }
        }
    }
}

fn problem_line(text: Option<&str>) -> Markup {
    html! {
        @if let Some(text) = text {
            p.problem role="alert" { (text) }
        }
    }
}

/// The admin step. `problem` is the name typed and why the form was refused.
async fn admin_page(
    ui: &UiService,
    s: &Setup,
    name: &str,
    problem: Option<(&str, String)>,
) -> Response<Body> {
    let users = jellyfin_users(ui.app.jellyfin_client.get().as_deref()).await;
    let linked = s
        .draft
        .users
        .first()
        .and_then(|u| u.jellyfin.as_ref())
        .map(|(id, _)| id.as_str());
    let status = if problem.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let name = problem.as_ref().map_or(name, |(typed, _)| typed);
    setup_page(
        status,
        s,
        Screen::Admin,
        html! {
            h2 { "The admin" }
            p {
                "The admin signs in with this name and password, adds the other users, and can "
                "change any watchlist. The admin keeps a password of their own, so a Jellyfin "
                "outage cannot lock everyone out."
            }
            (problem_line(problem.as_ref().map(|(_, text)| text.as_str())))
            // Where a Jellyfin account can be chosen, the step reads Jellyfin's accounts again
            // (finding 6).
            form.fields method="post" action="/ui/setup/admin"
                data-busy=[matches!(users, JellyfinUsers::Listed(_)).then_some("Saving…")] {
                label for="name" { "Name" }
                input #name type="text" name="name" value=(name) maxlength="40"
                    autocomplete="username" required autofocus;
                label for="password" { "Password" }
                input #password type="password" name="password" minlength=(MIN_PASSWORD_CHARS)
                    autocomplete="new-password" required;
                (jellyfin_field(&users, linked))
                button.primary type="submit" {
                    @if s.draft.connections_done { "Next: users" } @else { "Next: connections" }
                }
            }
        },
    )
}

/// The users step. `name` is the name typed into the add form, and `problem` why it was refused.
/// While the draft's `links_taken` is set, a line above the table says that links were taken away
/// ([`UNLINKED`]).
async fn users_page(
    ui: &UiService,
    s: &Setup,
    name: &str,
    problem: Option<String>,
) -> Response<Body> {
    let notice = s.draft.links_taken.then_some(UNLINKED);
    let users = jellyfin_users(ui.app.jellyfin_client.get().as_deref()).await;
    // Without Jellyfin each user needs a password, and the table has no Jellyfin column, as the
    // users page has none then (fix round 1, P-M4).
    let configured = !matches!(users, JellyfinUsers::NotConfigured);
    let status = if problem.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let next = if s.has_trakt() {
        "Next: Trakt lists"
    } else {
        "Next: existing library"
    };
    setup_page(
        status,
        s,
        Screen::Users,
        html! {
            h2 { "Users" }
            @if let Some(notice) = notice {
                p.notice role="status" { (notice) }
            }
            p {
                @if configured {
                    "Add everyone who will use the library. Each user needs a password of their "
                    "own, a Jellyfin account, or both."
                } @else {
                    "Add everyone who will use the library. Each user needs a password of their own."
                }
            }
            // The table sits in a box of its own, so it could never widen the page, and under
            // 48 rem it is a block for each user (`stack`), each cell under the name of its
            // column, so that nothing hides past the edge of the screen.
            div.scroll {
                table.list.stack {
                    thead {
                        tr {
                            th { "Name" } th { "Role" } th { "Own password" }
                            @if configured { th { "Jellyfin account" } }
                            th {}
                        }
                    }
                    tbody {
                        @for (i, u) in s.draft.users.iter().enumerate() {
                            tr {
                                td { (u.name) }
                                td data-label="Role" { @if u.role == Role::Admin { "Admin" } @else { "User" } }
                                td data-label="Own password" { @if u.password_hash.is_some() { "Has one" } @else { "None" } }
                                @if configured {
                                    td data-label="Jellyfin account" {
                                        @match &u.jellyfin {
                                            Some((_, jf_name)) => (jf_name),
                                            None => span.dim { "Not linked" },
                                        }
                                    }
                                }
                                td {
                                    @if i > 0 {
                                        form.inline method="post" action="/ui/setup/users/remove" {
                                            input type="hidden" name="id" value=(u.id);
                                            button type="submit" { "Remove" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            h3 { "Add a user" }
            (problem_line(problem.as_deref()))
            // Where a Jellyfin account can be chosen, adding a user reads Jellyfin's accounts
            // again (finding 6).
            form.fields method="post" action="/ui/setup/users/add"
                data-busy=[matches!(users, JellyfinUsers::Listed(_)).then_some("Adding…")] {
                label for="name" { "Name" }
                input #name type="text" name="name" value=(name) maxlength="40" required;
                label for="role" { "Role" }
                select #role name="role" {
                    option value="user" { "User" }
                    option value="admin" { "Admin" }
                }
                label for="password" { (password_label(&users)) }
                input #password type="password" name="password" minlength=(MIN_PASSWORD_CHARS)
                    autocomplete="new-password";
                (jellyfin_field(&users, None))
                button type="submit" { "Add user" }
            }
            // The step's own button comes first and "Back" after it, on a line of its own, as on
            // every other step, so the keyboard meets the step's button first (finding 44 of the
            // follow-up).
            div.actions {
                form.inline method="post" action="/ui/setup/users/done" {
                    button.primary type="submit" { (next) }
                }
            }
            div.actions { (back_button()) }
        },
    )
}

/// "81 films, 19 shows".
fn title_counts(movies: usize, shows: usize) -> String {
    let part = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    match (movies, shows) {
        (0, 0) => "No titles".into(),
        (m, 0) => part(m, "film", "films"),
        (0, s) => part(s, "show", "shows"),
        (m, s) => format!("{}, {}", part(m, "film", "films"), part(s, "show", "shows")),
    }
}

/// The Trakt step: each stored Trakt name, how many titles it holds, and whom it goes to.
fn trakt_page(s: &Setup) -> Response<Body> {
    let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
    for row in &s.wanted {
        let c = counts.entry(row.user.as_str()).or_default();
        match row.media_type {
            MediaType::Movie => c.0 += 1,
            MediaType::Show => c.1 += 1,
        }
    }
    setup_page(
        StatusCode::OK,
        s,
        Screen::Trakt,
        html! {
            h2 { "Bring over the Trakt lists" }
            p {
                "Each Trakt name can be given to a user. Its titles go on that user's watchlist, "
                "and what Trakt knew they had watched comes with them. A name given to nobody is "
                "skipped. The Trakt lists are deleted when setup is finished."
            }
            form method="post" action="/ui/setup/trakt" {
                // The table scrolls on its own, so a narrow phone does not scroll the page
                // sideways.
                div.scroll {
                    table.list {
                        thead { tr { th { "Trakt name" } th { "Titles" } th { "Becomes" } } }
                        tbody {
                            @for (slug, username) in &s.trakt {
                                @let (movies, shows) = counts.get(slug.as_str()).copied().unwrap_or_default();
                                @let chosen = s.draft.trakt_map.get(slug).cloned().flatten();
                                tr {
                                    td {
                                        label for=(format!("trakt.{slug}")) { (username) }
                                        @if username != slug { " " span.dim { "(" (slug) ")" } }
                                    }
                                    td.dim { (title_counts(movies, shows)) }
                                    td {
                                        select id=(format!("trakt.{slug}")) name=(format!("trakt.{slug}")) {
                                            option value="" { "Nobody: skip" }
                                            @for u in &s.draft.users {
                                                @if chosen.as_deref() == Some(u.id.as_str()) {
                                                    option value=(u.id) selected { (u.name) }
                                                } @else {
                                                    option value=(u.id) { (u.name) }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                button.primary type="submit" { "Next: existing library" }
            }
            div.actions { (back_button()) }
        },
    )
}

/// "Sam", "Sam and Jo", "Sam, Jo and Kim".
fn and_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A title as the library step's table names it: "Evergreen · 2012 · film", the year left out when
/// it is not known.
fn row_name(row: &LibraryRow) -> String {
    let kind = if row.media_type == MediaType::Movie {
        "film"
    } else {
        "show"
    };
    match &row.year {
        Some(year) => format!("{} · {year} · {kind}", row.title),
        None => format!("{} · {kind}", row.title),
    }
}

/// What is known about a title, in words.
fn known_text(s: &Setup, row: &LibraryRow) -> String {
    let names: Vec<String> = row
        .suggestion
        .lists
        .iter()
        .map(|id| {
            s.draft
                .user(id)
                .map_or_else(String::new, |u| u.name.clone())
        })
        .collect();
    match row.suggestion.known {
        Known::OnTraktList => {
            let owners: Vec<String> = names.iter().map(|n| format!("{n}'s")).collect();
            let lists = if names.len() == 1 { "list" } else { "lists" };
            format!("On {} Trakt {lists}", and_list(&owners))
        }
        Known::PartWay => {
            let verb = if names.len() == 1 { "is" } else { "are" };
            format!("{} {verb} partway through", and_list(&names))
        }
        Known::NobodyStarted => "Nobody has started it".into(),
        Known::AllFinished => {
            let verb = if names.len() == 1 { "has" } else { "have" };
            format!("{} {verb} finished it", and_list(&names))
        }
    }
}

fn on_a_list_text(n: usize) -> String {
    match n {
        0 => "No title goes on a list.".into(),
        1 => "1 title goes on a list.".into(),
        n => format!("{n} titles go on a list."),
    }
}

fn leaving_text(n: usize, leaving_on: u64) -> String {
    let date = date_text(leaving_on);
    match n {
        0 => "Nothing leaves the library.".into(),
        1 => format!("1 title goes on no list and leaves the library on {date}."),
        n => format!("{n} titles go on no list and leave the library on {date}."),
    }
}

fn fetching_text(s: &SetupSummary) -> String {
    let count =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut parts = Vec::new();
    if s.movies_to_fetch > 0 {
        parts.push(count(s.movies_to_fetch, "film", "films"));
    }
    let shows = count(s.shows_to_fetch, "show", "shows");
    if s.episodes_to_fetch > 0 {
        parts.push(format!(
            "{} of {shows}",
            count(s.episodes_to_fetch, "episode", "episodes")
        ));
    } else if s.shows_to_fetch > 0 {
        parts.push(format!("episodes of {shows}"));
    }
    if parts.is_empty() {
        "Nothing new will be fetched.".into()
    } else {
        format!("DMM will start fetching {}.", parts.join(" and "))
    }
}

/// "it leaves 7 days after setup".
fn leaves_after(secs: u64) -> String {
    let unit = |n: u64, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    if secs == 0 {
        return "it leaves as soon as setup is finished".into();
    }
    let delay = if secs.is_multiple_of(86_400) {
        unit(secs / 86_400, "day")
    } else if secs.is_multiple_of(3_600) {
        unit(secs / 3_600, "hour")
    } else {
        unit(secs.div_ceil(60), "minute")
    };
    format!("it leaves {delay} after setup")
}

/// The answer when what setup plans from could not be read. Nothing has been written.
fn library_unreadable(e: &AppError) -> Response<Body> {
    warn!("Setup could not read the library: {e}");
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        None,
        "Library not read",
        html! {
            "The library could not be read, and nothing has been changed. "
            a href=(SETUP) { "Try again" }
        },
    )
}

/// A page saying the watch state could not be read, for the library step, the finished titles
/// screen and the confirmation.
fn unreadable(s: &Setup, step: Screen) -> Response<Body> {
    setup_page(
        StatusCode::SERVICE_UNAVAILABLE,
        s,
        step,
        html! {
            h2 {
                @match step {
                    Screen::Confirm => "Confirm",
                    Screen::Finished => "Finished titles",
                    _ => "Existing library",
                }
            }
            p.problem role="alert" {
                "Jellyfin could not be read, so what each person has watched is not known. "
                "Nothing has been changed."
            }
            p.alone { a href=(SETUP) { "Try again" } }
            div.actions { (back_button()) }
        },
    )
}

/// "1,210".
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// How far the first read of the library has got, in words: how many of the listing's torrents
/// were checked, identified or not.
fn reading_text(checked: usize, total: usize) -> String {
    if total == 0 {
        return "The library is being read for the first time.".to_string();
    }
    format!(
        "The library is being read for the first time: {} of {} checked.",
        thousands(checked.min(total)),
        thousands(total)
    )
}

/// The library step while the first read of the library is not done (rule 25): how far it has
/// got, or that the provider could not be read with a link to the connections screen, and no way
/// to go on. The page asks again by itself every [`READING_REFRESH_SECS`] seconds, through the
/// `Refresh` header, which a browser follows as it does a meta refresh.
fn library_waiting(ui: &UiService, s: &Setup) -> Response<Body> {
    let scan = &ui.app.first_scan;
    let (checked, total) = scan.progress();
    let mut resp = setup_page(
        StatusCode::OK,
        s,
        Screen::Library,
        html! {
            h2 { "Reading the library" }
            @if scan.has_failed() {
                p.problem role="alert" { (READ_FAILED) }
                p.alone { a href=(CONNECTIONS) { "Check the connections." } }
            } @else {
                p role="status" { (reading_text(checked, total)) }
                p { (READING_WAIT) }
            }
            div.actions { (back_button()) }
        },
    );
    resp.headers_mut().insert(
        hyper::header::REFRESH,
        hyper::header::HeaderValue::from(READING_REFRESH_SECS),
    );
    resp
}

/// The library step: every title in the library, what is known about it, the lists it goes on
/// and "Keep forever"; until the first read of the library is done, how far that has got
/// ([`library_waiting`]).
async fn library_page(ui: &UiService, s: &Setup, now: u64) -> Response<Body> {
    if !ui.app.first_scan.is_done() {
        return library_waiting(ui, s);
    }
    let watch = match watch_reading(ui, s, now).await {
        Ok(watch) => watch,
        Err(_) => return unreadable(s, Screen::Library),
    };
    // The table and what its button forecasts come from the one reading and the one plan.
    let (rows, offered) =
        match setup::library_and_finished_rows(&ui.app.store, &s.draft, &watch).await {
            Ok(both) => both,
            Err(e) => return library_unreadable(&e),
        };
    let delay = s.config.watchlist.removal_delay_secs;
    let leaving = rows.iter().filter(|r| r.choice.lists.is_empty()).count();
    // Sending the table clears `finished_submitted`, so the finished titles screen is due again.
    // A forecast from the table as drawn (`next_at_confirm`).
    let next = next_at_confirm(Some(!offered.is_empty()), s.draft.settings_done);
    let heading = match rows.len() {
        0 => "Nothing is in the library yet".to_string(),
        1 => "1 title is already in the library".to_string(),
        n => format!("{n} titles are already in the library"),
    };
    setup_page(
        StatusCode::OK,
        s,
        Screen::Library,
        html! {
            h2 { (heading) }
            p {
                "Each one needs a watchlist, or " (leaves_after(delay)) ". The suggestion comes "
                "from what each person has watched. Nothing is removed until you finish setup."
            }
            // Either button can take a watch reading from Jellyfin and TMDB (finding 6), which can
            // rightly take minutes, so `app.js` does not put the form back after its minute.
            form method="post" action="/ui/setup/library" data-busy="Saving…" data-busy-long {
                div.actions {
                    button type="submit" name="action" value="mine" {
                        "Put everything with no list on mine"
                    }
                }
                // Under 48 rem the table is a block for each title (`stack`). Each tick sits in a
                // label that fills its cell, and its words, which the table's head says on a wide
                // screen, show in the block.
                div.scroll {
                    table.list.stack {
                        thead {
                            tr {
                                th { "Title" }
                                th { "What DMM knows" }
                                @for u in &s.draft.users { th { (u.name) } }
                                th { "Keep forever" }
                                th {}
                            }
                        }
                        tbody {
                            @for row in &rows {
                                @let key = title_value(&row.media_type, row.tmdb_id);
                                @let named = row_name(row);
                                tr {
                                    td {
                                        input type="hidden" name="row" value=(key);
                                        (named)
                                    }
                                    td.dim data-label="What DMM knows" { (known_text(s, row)) }
                                    // A tick's name says the title as the first cell names it, with
                                    // its year and kind, so two titles of one name have ticks of two
                                    // names, and then the list, which a box for each title shows no
                                    // column head for; the words beside it are for the eye, and a
                                    // screen reader skips them.
                                    @for u in &s.draft.users {
                                        td {
                                            label.cell {
                                                input type="checkbox" name="on"
                                                    value=(format!("{key}.{}", u.id))
                                                    checked[row.choice.lists.contains(&u.id)]
                                                    aria-label=(format!("{named}: on {}'s list", u.name));
                                                span.stacked aria-hidden="true" { "On " (u.name) "'s list" }
                                            }
                                        }
                                    }
                                    td {
                                        label.cell {
                                            input type="checkbox" name="keep" value=(key)
                                                checked[row.choice.keep_forever]
                                                aria-label=(format!("{named}: keep forever"));
                                            span.stacked aria-hidden="true" { "Keep forever" }
                                        }
                                    }
                                    td {
                                        @if row.choice.lists.is_empty() {
                                            span.leaves { "No list: leaves" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                p.summary {
                    (on_a_list_text(rows.len() - leaving)) " "
                    (leaving_text(leaving, now.saturating_add(delay)))
                }
                button.primary type="submit" name="action" value="next" { (next) }
            }
            div.actions { (back_button()) }
        },
    )
}

/// The label of a button that leads to what `GET /ui/setup` shows at `Confirm` (finding 30 of the
/// audit). `offers` is whether the finished titles screen would offer a title, worked out by the
/// test [`finished_page`] uses (`setup::finished_rows`), and false when that screen is not due;
/// `None` when that cannot be known without a request. The label is then "Save and continue
/// setup", which forecasts nothing. Otherwise it is "Next: finished titles" while that screen
/// offers a title, "Next: settings" until the settings are accepted, and "Next: confirm".
///
/// The label is a forecast from the page as it was drawn, and the next screen can differ: when
/// the form is sent with other values than it was drawn with (other ticks on the library table
/// change what the finished titles screen offers, and a connection's save that switches the debrid
/// account or the Jellyfin server takes the draft back to the library or the users step), when
/// another tab changes the draft meanwhile, or when the watch reading is taken again and reads
/// otherwise.
fn next_at_confirm(offers: Option<bool>, settings_done: bool) -> &'static str {
    match offers {
        None => "Save and continue setup",
        Some(true) => "Next: finished titles",
        Some(false) if !settings_done => "Next: settings",
        Some(false) => "Next: confirm",
    }
}

/// Whether the finished titles screen would offer a title, from a watch reading already held and
/// still [`reusable`], and the store, with no request to Jellyfin or TMDB. `None` when no such
/// reading is held, when another request holds its lock (it is not waited for), or when the store
/// cannot be read.
async fn held_offer(ui: &UiService, s: &Setup) -> Option<bool> {
    let watch = {
        let held = ui.setup_watch.try_lock().ok()?;
        let held = held.as_ref()?;
        reusable(held, &s.draft, tokio::time::Instant::now()).then(|| held.watch.clone())?
    };
    setup::finished_rows(&ui.app.store, &s.draft, &watch)
        .await
        .ok()
        .map(|rows| !rows.is_empty())
}

/// The "Finished titles" screen, between the library step and the confirmation: the table the
/// admin's finished titles page shows (`pages::finished`), drawn from the draft, every row ticked.
/// `None` when it has nothing to offer, and the confirmation is shown instead.
async fn finished_page(ui: &UiService, s: &Setup, now: u64) -> Option<Response<Body>> {
    let watch = match watch_reading(ui, s, now).await {
        Ok(watch) => watch,
        Err(_) => return Some(unreadable(s, Screen::Finished)),
    };
    let offered = match setup::finished_rows(&ui.app.store, &s.draft, &watch).await {
        Ok(rows) => rows,
        Err(e) => return Some(library_unreadable(&e)),
    };
    if offered.is_empty() {
        return None;
    }
    let rows: Vec<finished::Row> = offered
        .into_iter()
        .map(|r| finished::Row {
            title: (r.media_type, r.tmdb_id),
            name: r.title,
            year: r.year,
            listers: r
                .listers
                .iter()
                .filter_map(|id| s.draft.user(id).map(|u| u.name.clone()))
                .collect(),
        })
        .collect();
    let delay = s.config.watchlist.removal_delay_secs;
    Some(setup_page(
        StatusCode::OK,
        s,
        Screen::Finished,
        html! {
            h2 { "Finished titles" }
            p { (finished::INTRO) }
            // Going on can take a watch reading from Jellyfin and TMDB (finding 6), which can
            // rightly take minutes, so `app.js` does not put the form back after its minute.
            form method="post" action="/ui/setup/finished" data-busy="Saving…" data-busy-long {
                // Title pages are not open until setup is finished, so the titles are not linked.
                (finished::table(&rows, false))
                p.hint {
                    "Each title ticked goes on no list, and " (leaves_after(delay)) ". Until then "
                    "anyone can put it back from its page."
                }
                button.primary type="submit" {
                    @if s.draft.settings_done { "Next: confirm" } @else { "Next: settings" }
                }
            }
            div.actions { (back_button()) }
        },
    ))
}

/// Why a confirmation sent from a summary of an older draft was refused.
const CHANGED: &str =
    "The choices have changed since this page was shown. Check the summary again.";

/// The confirm step: how many titles go on a list, how many leave and on what date, and what will
/// be fetched. With `problem`, it says why the last confirmation was refused, with status 409.
async fn confirm_page(
    ui: &UiService,
    s: &Setup,
    now: u64,
    problem: Option<&str>,
) -> Response<Body> {
    let watch = match watch_reading(ui, s, now).await {
        Ok(watch) => watch,
        Err(_) => return unreadable(s, Screen::Confirm),
    };
    let delay = s.config.watchlist.removal_delay_secs;
    let summary = match setup::summarise(&ui.app.store, &s.draft, &watch, now, delay).await {
        Ok(summary) => summary,
        Err(e) => return library_unreadable(&e),
    };
    let status = if problem.is_some() {
        StatusCode::CONFLICT
    } else {
        StatusCode::OK
    };
    setup_page(
        status,
        s,
        Screen::Confirm,
        html! {
            h2 { "Confirm" }
            (problem_line(problem))
            p { "When you finish setup:" }
            ul.summary {
                li { (on_a_list_text(summary.on_a_list)) }
                li { (leaving_text(summary.leaving, summary.leaving_on)) }
                li { (fetching_text(&summary)) }
            }
            p {
                "The users, their lists and what they have watched are written only when you "
                "finish setup. Afterwards, sign in with the admin's name and password."
            }
            p {
                "Before you finish, you can look at the " a href=(CONNECTIONS) { "connections" }
                " or the " a href=(SETTINGS) { "settings" } " again."
            }
            // Finishing takes a watch reading and asks which Jellyfin server is in use (finding 6),
            // which can rightly take minutes, so `app.js` does not put the form back after its
            // minute.
            form method="post" action="/ui/setup/confirm" data-busy="Finishing setup…"
                data-busy-long {
                input type="hidden" name="revision" value=(s.draft.revision);
                button.primary type="submit" { "Finish setup" }
            }
            div.actions { (back_button()) }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::test_support::{admin, draft, own, tokens, user, ADMIN};
    use crate::setup::{RowChoice, SetupStep, SETUP_DRAFT};
    use crate::store::title_key;
    use crate::ui::html::wording::assert_wording;
    use crate::ui::http::MAX_FORM_BYTES;
    use crate::ui::test_support::*;
    use crate::vfs::MediaType;
    use hyper::StatusCode;

    pub(super) fn no_list() -> RowChoice {
        RowChoice {
            lists: vec![],
            keep_forever: false,
        }
    }

    pub(super) fn lists(ids: &[&str], keep_forever: bool) -> RowChoice {
        RowChoice {
            lists: ids.iter().map(|s| s.to_string()).collect(),
            keep_forever,
        }
    }

    /// The words a setup form shows while it waits, as finding 6 gives them: the connections
    /// screen tests the connections; the library step and the finished titles screen can take a
    /// watch reading from Jellyfin and TMDB; the confirmation takes one too; and where Jellyfin
    /// lists its accounts, the admin's step and the users step's add read them.
    fn setup_words(action: &str, jellyfin: bool) -> Option<&'static str> {
        match action {
            "/ui/setup/admin" if jellyfin => Some("Saving…"),
            "/ui/setup/users/add" if jellyfin => Some("Adding…"),
            "/ui/setup/connections" => Some("Testing the connections…"),
            "/ui/setup/library" | "/ui/setup/finished" => Some("Saving…"),
            "/ui/setup/confirm" => Some("Finishing setup…"),
            _ => None,
        }
    }

    /// Finding 6: each setup screen's forms that can wait on another service carry the words
    /// their buttons show while they wait ([`setup_words`]), with Jellyfin and without it; going
    /// back, removing a user, going on from the users step, the Trakt step and the settings screen
    /// wait on nothing and carry none.
    #[tokio::test]
    async fn the_setup_forms_that_wait_say_what_they_wait_for() {
        let jellyfin = fake_jellyfin(false).await;
        for with in [Some(jellyfin.base.as_str()), None] {
            let f = before_setup(with).await;
            crate::settings::save(&f.store, &crate::settings::Settings::default())
                .await
                .unwrap();
            own(&f.store, MediaType::Movie, 1).await;
            f.store
                .put_trakt_tokens("sam-trakt".into(), tokens("sam"))
                .await
                .unwrap();
            let mut drafts = vec![("/ui/setup/admin", None)];
            let mut d = draft(vec![admin(), user("b1b1b1b1b1b1b1b1", "Jo")]);
            d.step = SetupStep::Users;
            d.connections_done = false;
            drafts.push(("/ui/setup/connections", Some(d.clone())));
            d.connections_done = true;
            drafts.push(("/ui/setup/users/add", Some(d.clone())));
            d.step = SetupStep::Trakt;
            drafts.push(("/ui/setup/trakt", Some(d.clone())));
            d.step = SetupStep::Library;
            drafts.push(("/ui/setup/library", Some(d.clone())));
            d.step = SetupStep::Confirm;
            d.settings_done = false;
            drafts.push(("/ui/setup/settings", Some(d.clone())));
            d.settings_done = true;
            drafts.push(("/ui/setup/confirm", Some(d.clone())));
            for (main, draft) in drafts {
                if let Some(draft) = &draft {
                    put_draft(&f.store, draft).await;
                }
                let body = body_text(f.ui.handle(get(SETUP)).await).await;
                let words = busy_words(&body);
                assert!(words.iter().any(|(a, _)| a == main), "{main}: {body}");
                for (action, said) in words {
                    assert_eq!(
                        said.as_deref(),
                        setup_words(&action, with.is_some()),
                        "{action} on the screen of {main}, with Jellyfin: {}",
                        with.is_some()
                    );
                }
                // The small fault under finding 6 of the follow-up: the forms that take a watch
                // reading can rightly wait minutes, so they carry the mark that keeps `app.js`
                // from putting them back after its minute, and no other setup form does.
                let long = long_waits(&body);
                for action in &long {
                    assert!(
                        matches!(
                            action.as_str(),
                            "/ui/setup/library" | "/ui/setup/finished" | "/ui/setup/confirm"
                        ),
                        "{action} on the screen of {main}: {body}"
                    );
                }
                if matches!(main, "/ui/setup/library" | "/ui/setup/confirm") {
                    assert_eq!(long, [main], "{body}");
                }
                crate::ui::html::wording::assert_wording_naming(
                    &body,
                    crate::ui::html::wording::SETTINGS_NAMES,
                );
            }
        }
    }

    /// Finding 37 of the follow-up: the users step calls the password optional with a Jellyfin
    /// account only while a Jellyfin account can be chosen; without Jellyfin, and while Jellyfin
    /// cannot be read (fix round 1, P-M2), the field is "Password". Fix round 1, P-M4: without
    /// Jellyfin the step says each user needs a password of their own, and its table has no
    /// Jellyfin column, as the users page has none then.
    #[tokio::test]
    async fn the_users_step_calls_the_password_optional_only_with_jellyfin() {
        let jellyfin = fake_jellyfin(false).await;
        let unreadable =
            crate::test_loopback::serve_fn(|_| crate::test_loopback::Reply::json(404, "{}")).await;
        let either = "Add everyone who will use the library. Each user needs a password of their \
                      own, a Jellyfin account, or both.";
        let password_only =
            "Add everyone who will use the library. Each user needs a password of their own.";
        for (with, label, opening, column) in [
            (
                Some(jellyfin.base.as_str()),
                "Password (optional with a Jellyfin account)",
                either,
                true,
            ),
            (Some(unreadable.base.as_str()), "Password", either, true),
            (None, "Password", password_only, false),
        ] {
            let f = before_setup(with).await;
            crate::settings::save(&f.store, &crate::settings::Settings::default())
                .await
                .unwrap();
            let mut d = draft(vec![admin()]);
            d.step = SetupStep::Users;
            put_draft(&f.store, &d).await;
            let body = body_text(f.ui.handle(get(SETUP)).await).await;
            assert!(
                body.contains(&format!(r#"<label for="password">{label}</label>"#)),
                "{body}"
            );
            assert!(body.contains(&format!("<p>{opening}</p>")), "{body}");
            assert_eq!(
                body.contains("Jellyfin is not set up, so each user needs a password."),
                with.is_none(),
                "{body}"
            );
            assert_eq!(body.contains("<th>Jellyfin account</th>"), column, "{body}");
            assert_eq!(
                body.contains(r#"data-label="Jellyfin account""#),
                column,
                "{body}"
            );
            crate::ui::html::wording::assert_wording_naming(
                &body,
                crate::ui::html::wording::SETTINGS_NAMES,
            );
        }
    }

    // Notes ruling 1
    #[tokio::test]
    async fn a_post_for_a_step_the_draft_has_not_reached_changes_nothing() {
        let f = before_setup(None).await;
        for (path, form) in [
            (
                "/ui/setup/users/add",
                "name=Jo&password=password1&role=user",
            ),
            ("/ui/setup/users/remove", "id=a0a0a0a0a0a0a0a0"),
            ("/ui/setup/users/done", ""),
            ("/ui/setup/trakt", ""),
            ("/ui/setup/library", "row=m.1&action=next"),
            ("/ui/setup/confirm", ""),
        ] {
            let resp = f.ui.handle(post(path, form)).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
            assert_eq!(location(&resp), "/ui/setup", "{path}");
            assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None, "{path}");
        }
        // At the users step, the library and confirm forms are still out of reach.
        put_draft(&f.store, &{
            let mut d = draft(vec![admin()]);
            d.step = SetupStep::Users;
            d
        })
        .await;
        for path in ["/ui/setup/library", "/ui/setup/confirm"] {
            let before = stored_draft(&f.store).await;
            f.ui.handle(post(path, "row=m.1&action=next")).await;
            assert_eq!(stored_draft(&f.store).await, before, "{path}");
        }
        assert_eq!(f.store.setup_finished_at().await, None);
    }

    // Notes ruling 1
    #[tokio::test]
    async fn back_goes_one_step_back_skipping_an_absent_trakt_step_and_stops_at_the_admin() {
        let f = before_setup(None).await;
        let mut d = draft(vec![admin()]);
        put_draft(&f.store, &d).await;
        let step = || async { stored_draft(&f.store).await.step };
        for want in [
            SetupStep::Library,
            SetupStep::Users,
            SetupStep::Admin,
            SetupStep::Admin,
        ] {
            f.ui.handle(post("/ui/setup/back", "")).await;
            assert_eq!(step().await, want);
        }
        f.store
            .put_trakt_tokens("sam-trakt".into(), tokens("sam"))
            .await
            .unwrap();
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        f.ui.handle(post("/ui/setup/back", "")).await;
        assert_eq!(step().await, SetupStep::Trakt);
    }

    /// B-M3 of the final review: under the draft lock a setup POST checks again that setup is not
    /// finished, since a confirmation may have finished it while the POST waited. A mark that
    /// cannot be read then is not taken for an unfinished setup: the POST answers as the UI
    /// answers a store it cannot read, and writes nothing.
    #[tokio::test]
    async fn a_setup_post_that_cannot_read_the_mark_under_the_draft_lock_writes_nothing() {
        let f = before_setup(None).await;
        // The UI's own check before the page reads the mark once; the check under the lock fails.
        f.store.fail_setup_mark_reads_after(1);
        let resp =
            f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
                .await;
        f.store.fail_setup_mark_reads_after(usize::MAX);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body_text(resp)
            .await
            .contains("The library could not be read. Try again."));
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
    }

    // Notes ruling 3
    #[tokio::test]
    async fn the_admin_needs_a_password_resubmitting_keeps_its_id_and_the_first_user_stays() {
        let f = before_setup(None).await;
        let resp =
            f.ui.handle(post("/ui/setup/admin", "name=Sam&password=short"))
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(resp).await.contains("at least 8 characters"));
        let resp =
            f.ui.handle(post("/ui/setup/admin", "name=Sam&password="))
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
        f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
            .await;
        connections_accepted(&f.store).await;
        let first = stored_draft(&f.store).await;
        assert_eq!(first.step, SetupStep::Users);
        let admin = &first.users[0];
        assert_eq!(
            (admin.name.as_str(), admin.role),
            ("Sam", crate::users::Role::Admin)
        );
        // The first user cannot be removed.
        f.ui.handle(post("/ui/setup/users/remove", &format!("id={}", admin.id)))
            .await;
        assert_eq!(stored_draft(&f.store).await.users.len(), 1);
        // Submitting the admin step again replaces the first user and keeps its id.
        f.ui.handle(post("/ui/setup/back", "")).await;
        f.ui.handle(post("/ui/setup/admin", "name=Samantha&password=password2"))
            .await;
        let again = stored_draft(&f.store).await;
        assert_eq!(again.users.len(), 1);
        assert_eq!(again.users[0].id, admin.id);
        assert_eq!(again.users[0].name, "Samantha");
        assert!(crate::auth::verify_password(
            "password2",
            again.users[0].password_hash.as_deref().unwrap()
        ));
        // Another user's name cannot be taken by the admin.
        f.ui.handle(post(
            "/ui/setup/users/add",
            "name=Jo&password=password1&role=user",
        ))
        .await;
        f.ui.handle(post("/ui/setup/back", "")).await;
        let resp =
            f.ui.handle(post("/ui/setup/admin", "name=jo&password=password1"))
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(stored_draft(&f.store).await.users[0].name, "Samantha");
    }

    // Notes ruling 4
    #[tokio::test]
    async fn a_jellyfin_link_comes_from_the_servers_list_and_takes_its_name_from_it() {
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("<option value=\"jf-jo\">jo</option>"),
            "{body}"
        );
        // An id the server did not list is refused.
        let resp =
            f.ui.handle(post(
                "/ui/setup/admin",
                "name=Sam&password=password1&jellyfin=jf-evil",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
        // The stored name is the list's, whatever the form says.
        f.ui.handle(post(
            "/ui/setup/admin",
            "name=Sam&password=password1&jellyfin=jf-sam&jellyfin_name=jo",
        ))
        .await;
        connections_accepted(&f.store).await;
        f.ui.handle(post(
            "/ui/setup/users/add",
            "name=Jo&role=user&jellyfin=jf-jo",
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.users[0].jellyfin, Some(("jf-sam".into(), "sam".into())));
        assert_eq!(d.users[1].jellyfin, Some(("jf-jo".into(), "jo".into())));
        assert_eq!(d.users[1].password_hash, None);
        // One Jellyfin account links to one user.
        let resp =
            f.ui.handle(post(
                "/ui/setup/users/add",
                "name=Kim&role=user&jellyfin=jf-jo",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(stored_draft(&f.store).await.users.len(), 2);
    }

    // Notes ruling 4
    #[tokio::test(start_paused = true)]
    async fn when_jellyfin_cannot_be_read_the_form_offers_no_link_and_says_so() {
        // Nothing listens on port 9.
        let f = before_setup(Some("http://127.0.0.1:9")).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Jellyfin could not be read"), "{body}");
        assert!(!body.contains("name=\"jellyfin\""), "{body}");
        let resp =
            f.ui.handle(post(
                "/ui/setup/admin",
                "name=Sam&password=password1&jellyfin=jf-sam",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
        f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
            .await;
        connections_accepted(&f.store).await;
        let resp =
            f.ui.handle(post("/ui/setup/users/add", "name=Jo&role=user"))
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(resp).await.contains("needs a password"));
        // Without Jellyfin configured the form offers no link either.
        let f = before_setup(None).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(!body.contains("name=\"jellyfin\""), "{body}");
    }

    #[tokio::test]
    async fn setup_adds_at_most_fifty_users() {
        let f = before_setup(None).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Users;
        for i in 1..50 {
            d.users
                .push(user(&format!("{i:016x}"), &format!("User {i}")));
        }
        put_draft(&f.store, &d).await;
        let resp =
            f.ui.handle(post(
                "/ui/setup/users/add",
                "name=One+more&password=password1&role=user",
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(body_text(resp).await.contains("at most 50 users"));
        assert_eq!(stored_draft(&f.store).await.users.len(), 50);
    }

    #[tokio::test]
    async fn only_the_library_and_finished_forms_may_be_larger_than_an_ordinary_form() {
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let padding = "x".repeat(MAX_FORM_BYTES);
        for path in ["/ui/setup/admin", "/ui/setup/users/add", "/ui/setup/trakt"] {
            let resp = f.ui.handle(post(path, &format!("pad={padding}"))).await;
            assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
            // It says what went wrong and leads back to setup, where sign-in would lead too.
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"The form sent was larger than this page accepts. <a href="/ui/setup">Back to setup.</a>"#
                ),
                "{path}: {body}"
            );
        }
        let resp =
            f.ui.handle(post(
                "/ui/setup/library",
                &format!("row=m.1&action=next&pad={padding}"),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(stored_draft(&f.store).await.step, SetupStep::Confirm);
        // The finished screen sends a field for every title it offers.
        let resp =
            f.ui.handle(post("/ui/setup/finished", &format!("pad={padding}")))
                .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(stored_draft(&f.store).await.finished_submitted);
    }

    #[tokio::test]
    async fn a_row_ticked_for_a_user_the_draft_no_longer_has_is_left_as_it_was() {
        // The table was drawn while Jo was in the draft, and Jo was removed before it was sent.
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        own(&f.store, MediaType::Movie, 2).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        d.rows
            .insert(title_key(&MediaType::Movie, 2), lists(&[ADMIN], true));
        put_draft(&f.store, &d).await;
        let jo = "b1b1b1b1b1b1b1b1";
        let form = format!("row=m.1&on=m.1.{jo}&row=m.2&on=m.2.{jo}&on=m.2.{ADMIN}&action=next");
        f.ui.handle(post("/ui/setup/library", &form)).await;
        let stored = stored_draft(&f.store).await;
        assert_eq!(stored.step, SetupStep::Confirm);
        assert_eq!(stored.rows, d.rows, "neither row changes");
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Nothing leaves the library."), "{body}");
    }

    #[tokio::test]
    async fn the_library_form_keeps_what_differs_from_the_suggestion_and_drops_unknown_values() {
        let f = before_setup(None).await;
        for id in [1, 2, 3] {
            own(&f.store, MediaType::Movie, id).await;
        }
        let mut d = draft(vec![admin(), user("b1b1b1b1b1b1b1b1", "Jo")]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("3 titles are already in the library"),
            "{body}"
        );
        assert!(body.contains("name=\"row\" value=\"m.1\""), "{body}");
        assert!(
            body.contains(&format!("value=\"m.1.{ADMIN}\" checked")),
            "{body}"
        );
        // Movie 1 stays as suggested, movie 2 goes to Jo and is kept forever, movie 3 goes on no
        // list. Unknown titles and malformed values are dropped.
        let form = format!(
            "row=m.1&on=m.1.{ADMIN}&row=m.2&on=m.2.b1b1b1b1b1b1b1b1&keep=m.2\
             &row=m.3&row=m.99&on=m.99.{ADMIN}&row=x.1&on=m.3&on=m.2.&action=next"
        );
        let resp = f.ui.handle(post("/ui/setup/library", &form)).await;
        assert_eq!(location(&resp), "/ui/setup");
        let d = stored_draft(&f.store).await;
        assert_eq!(d.step, SetupStep::Confirm);
        assert_eq!(
            d.rows.into_iter().collect::<Vec<_>>(),
            vec![
                (
                    title_key(&MediaType::Movie, 2),
                    lists(&["b1b1b1b1b1b1b1b1"], true)
                ),
                (title_key(&MediaType::Movie, 3), no_list()),
            ]
        );
    }

    #[tokio::test]
    async fn the_bulk_button_puts_the_titles_with_no_list_on_the_admins_list() {
        let f = before_setup(None).await;
        for id in [1, 2, 3] {
            own(&f.store, MediaType::Movie, id).await;
        }
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let row = |key: &str| title_key(&MediaType::Movie, key.parse().unwrap());
        // Movies 1 and 3 are sent with no list; movie 2 stays on the admin's.
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&row=m.2&on=m.2.{ADMIN}&row=m.3&action=next"),
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.rows.get(&row("1")), Some(&no_list()));
        assert_eq!(d.rows.get(&row("3")), Some(&no_list()));
        // "Put everything with no list on mine" brings both back to the admin's list, which is
        // their suggestion, so their rows go, and the table stays on screen.
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&row=m.2&on=m.2.{ADMIN}&row=m.3&action=mine"),
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert!(d.rows.is_empty(), "{:?}", d.rows);
        assert_eq!(
            d.step,
            SetupStep::Library,
            "a bulk button stays on the table"
        );
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(!body.contains("No list: leaves"), "{body}");
    }

    /// A UI before setup at the library step, with the admin Sam linked to `jf-sam` on the fake
    /// Jellyfin, who has played movie 1, and movies 1 and 2 in the library. By the suggestions both
    /// go on Sam's list, and the rule offers movie 1, which Sam has finished.
    async fn sam_finished_movie_1() -> (crate::test_loopback::Loopback, BeforeSetup) {
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        own(&f.store, MediaType::Movie, 1).await;
        own(&f.store, MediaType::Movie, 2).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![sam]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        (jellyfin, f)
    }

    /// The library table as drawn: both movies on the admin's list.
    fn table_as_drawn() -> String {
        format!("row=m.1&on=m.1.{ADMIN}&row=m.2&on=m.2.{ADMIN}")
    }

    #[tokio::test]
    async fn after_the_library_step_the_finished_screen_offers_what_the_rule_passes_and_ticked_rows_go_on_no_list(
    ) {
        let (_jellyfin, f) = sam_finished_movie_1().await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&action=next", table_as_drawn()),
        ))
        .await;
        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        for part in [
            "<h2>Finished titles</h2>",
            crate::ui::pages::finished::INTRO,
            r#"<form method="post" action="/ui/setup/finished" data-busy="Saving…" data-busy-long>"#,
            r#"<input type="checkbox" name="title" value="m.1" checked"#,
            "Owned 1 (2001)",
            "<td>Film</td>",
            "<td>Sam</td>",
            r#"aria-current="step">5 Finished titles</li>"#,
            "<li>6 Settings</li>",
            "<li>7 Confirm</li>",
            "Each title ticked goes on no list, and it leaves 7 days after setup. Until then \
             anyone can put it back from its page.",
            r#"action="/ui/setup/back""#,
        ] {
            assert!(body.contains(part), "{part} in {body}");
        }
        assert!(
            !body.contains("value=\"m.2\""),
            "Sam has not started movie 2: {body}"
        );
        assert!(
            !body.contains("/ui/title/"),
            "no page to link to before setup: {body}"
        );
        assert!(
            !body.contains("name=\"revision\""),
            "not the confirmation: {body}"
        );

        let resp = f.ui.handle(post("/ui/setup/finished", "title=m.1")).await;
        assert_eq!(location(&resp), "/ui/setup");
        let d = stored_draft(&f.store).await;
        assert_eq!(
            d.rows.into_iter().collect::<Vec<_>>(),
            vec![(title_key(&MediaType::Movie, 1), no_list())]
        );
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("name=\"revision\""),
            "the confirmation: {body}"
        );
        assert!(
            body.contains("<li class=\"done\">5 Finished titles ✓</li>"),
            "{body}"
        );
        assert!(
            body.contains("1 title goes on no list and leaves the library on"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn unticking_everything_on_the_finished_screen_leaves_the_rows_as_they_were() {
        let (_jellyfin, f) = sam_finished_movie_1().await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&keep=m.2&action=next", table_as_drawn()),
        ))
        .await;
        let before = stored_draft(&f.store).await.rows;
        assert_eq!(before.len(), 1, "movie 2 is kept forever: {before:?}");
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("value=\"m.1\" checked"), "{body}");

        let resp = f.ui.handle(post("/ui/setup/finished", "")).await;
        assert_eq!(location(&resp), "/ui/setup");
        let d = stored_draft(&f.store).await;
        assert_eq!(d.rows, before);
        assert_eq!(d.step, SetupStep::Confirm);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Nothing leaves the library."), "{body}");
        assert!(body.contains("name=\"revision\""), "{body}");
    }

    #[tokio::test]
    async fn with_nothing_to_offer_the_library_step_leads_straight_to_the_confirmation() {
        // Sam has finished movie 1, but the row for it is marked "Keep forever".
        let (_jellyfin, f) = sam_finished_movie_1().await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&keep=m.1&action=next", table_as_drawn()),
        ))
        .await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("name=\"revision\""),
            "the confirmation: {body}"
        );
        assert!(!body.contains("<h2>Finished titles</h2>"), "{body}");
        assert!(body.contains("Nothing leaves the library."), "{body}");
        // With nobody linked, nothing is finished either.
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&on=m.1.{ADMIN}&action=next"),
        ))
        .await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("name=\"revision\""),
            "the confirmation: {body}"
        );
    }

    #[tokio::test]
    async fn the_confirmation_is_not_reachable_before_the_finished_screen_is_submitted() {
        let (_jellyfin, f) = sam_finished_movie_1().await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&action=next", table_as_drawn()),
        ))
        .await;
        let revision = stored_draft(&f.store).await.revision;
        let resp =
            f.ui.handle(post("/ui/setup/confirm", &format!("revision={revision}")))
                .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(f.store.setup_finished_at().await, None);
        assert!(f.store.all_users().await.is_empty());
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("<h2>Finished titles</h2>"), "{body}");

        f.ui.handle(post("/ui/setup/finished", "")).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&body)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        assert!(f.store.setup_finished_at().await.is_some());
        // Movie 1 stays on Sam's list, as the screen was sent with nothing ticked.
        assert_eq!(f.store.all_list_entries().await.len(), 2);
    }

    /// The admin has not watched movie 1, and Jo (linked to `jf-sam`) has played it, so the table
    /// suggests it for Jo's list alone, and the finished titles screen then offers it, since its
    /// one lister has finished it. Movie 2, which nobody has started, stays on the admin's list
    /// and is not offered.
    #[tokio::test]
    async fn a_film_only_another_user_played_is_suggested_for_their_list_and_then_offered() {
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        own(&f.store, MediaType::Movie, 1).await;
        own(&f.store, MediaType::Movie, 2).await;
        let jo = "b1b1b1b1b1b1b1b1";
        let mut jo_user = user(jo, "Jo");
        jo_user.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![admin(), jo_user]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;

        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Jo has finished it"), "{body}");
        assert!(
            body.contains(&format!("value=\"m.1.{jo}\" checked")),
            "{body}"
        );
        assert!(
            !body.contains(&format!("value=\"m.1.{ADMIN}\" checked")),
            "{body}"
        );
        assert!(body.contains("Nobody has started it"), "{body}");
        assert!(
            body.contains(&format!("value=\"m.2.{ADMIN}\" checked")),
            "{body}"
        );
        assert!(
            !body.contains(&format!("value=\"m.2.{jo}\" checked")),
            "{body}"
        );

        // The table as drawn goes on.
        let table = format!("row=m.1&on=m.1.{jo}&row=m.2&on=m.2.{ADMIN}&action=next");
        f.ui.handle(post("/ui/setup/library", &table)).await;
        assert!(
            stored_draft(&f.store).await.rows.is_empty(),
            "both as suggested"
        );
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("<h2>Finished titles</h2>"), "{body}");
        assert!(body.contains("value=\"m.1\" checked"), "{body}");
        assert!(body.contains("<td>Jo</td>"), "{body}");
        assert!(!body.contains("value=\"m.2\""), "{body}");

        f.ui.handle(post("/ui/setup/finished", "title=m.1")).await;
        assert_eq!(
            stored_draft(&f.store)
                .await
                .rows
                .into_iter()
                .collect::<Vec<_>>(),
            vec![(title_key(&MediaType::Movie, 1), no_list())]
        );
    }

    /// The admin Sam (`jf-sam`) and Jo (`jf-jo`) have both played movie 1, and nobody else has
    /// started it, so the table suggests it for both their lists and names them both.
    #[tokio::test]
    async fn a_film_the_admin_and_another_user_finished_is_suggested_for_both_their_lists() {
        use crate::test_loopback::{serve_fn, Reply};
        let jellyfin = serve_fn(|req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            if target == "/Users" {
                return Reply::json(
                    200,
                    r#"[{"Id":"jf-sam","Name":"sam"},{"Id":"jf-jo","Name":"jo"}]"#,
                );
            }
            let linked = target.contains("userId=jf-sam") || target.contains("userId=jf-jo");
            if linked && !target.contains("includeItemTypes=Series") {
                return Reply::json(
                    200,
                    r#"{"Items":[{"Id":"i1","Type":"Movie","ProviderIds":{"Tmdb":"1"},
                        "UserData":{"Played":true,"PlaybackPositionTicks":0,
                        "LastPlayedDate":"2026-01-01T00:00:00Z"}}],"TotalRecordCount":1}"#,
                );
            }
            Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#)
        })
        .await;
        let f = before_setup(Some(&jellyfin.base)).await;
        own(&f.store, MediaType::Movie, 1).await;
        let jo = "b1b1b1b1b1b1b1b1";
        let kim = "c2c2c2c2c2c2c2c2";
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut jo_user = user(jo, "Jo");
        jo_user.jellyfin = Some(("jf-jo".into(), "jo".into()));
        let mut d = draft(vec![sam, jo_user, user(kim, "Kim")]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;

        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Sam and Jo have finished it"), "{body}");
        for who in [ADMIN, jo] {
            assert!(
                body.contains(&format!("value=\"m.1.{who}\" checked")),
                "{who}: {body}"
            );
        }
        assert!(
            !body.contains(&format!("value=\"m.1.{kim}\" checked")),
            "{body}"
        );
    }

    /// A user added, removed or replaced after the finished titles screen was sent, from another
    /// tab say, changes the draft the screen was drawn from, so the screen is due again.
    #[tokio::test]
    async fn a_change_to_the_users_after_the_finished_screen_was_sent_makes_it_due_again() {
        let (_jellyfin, f) = sam_finished_movie_1().await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&action=next", table_as_drawn()),
        ))
        .await;
        let send_screen = || async {
            f.ui.handle(post("/ui/setup/finished", "")).await;
            assert!(stored_draft(&f.store).await.finished_submitted);
        };
        let shows_screen = || async {
            let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
            body.contains("<h2>Finished titles</h2>")
        };

        send_screen().await;
        assert!(!shows_screen().await, "sent, so the confirmation shows");
        f.ui.handle(post(
            "/ui/setup/users/add",
            "name=Jo&password=password1&role=user",
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.users.len(), 2);
        assert_eq!(d.step, SetupStep::Confirm);
        assert!(!d.finished_submitted, "adding a user");
        assert!(shows_screen().await);

        send_screen().await;
        f.ui.handle(post(
            "/ui/setup/users/remove",
            &format!("id={}", d.users[1].id),
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.users.len(), 1);
        assert!(!d.finished_submitted, "removing a user");
        assert!(shows_screen().await);

        send_screen().await;
        f.ui.handle(post(
            "/ui/setup/admin",
            "name=Sam&password=password1&jellyfin=jf-sam",
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.step, SetupStep::Users);
        assert!(!d.finished_submitted, "sending the admin again");
    }

    /// The library step's button names the screen it goes on to (finding 30): the finished titles
    /// screen when the table as drawn leaves it a title to offer, else the settings screen, or the
    /// confirmation once the settings are accepted. The table says what DMM knows of each film.
    #[tokio::test]
    async fn the_library_steps_button_names_the_screen_it_goes_on_to() {
        let next = |label: &str| {
            format!(
                r#"<button class="primary" type="submit" name="action" value="next">{label}</button>"#
            )
        };
        let (_jellyfin, f) = sam_finished_movie_1().await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&next("Next: finished titles")), "{body}");
        assert!(body.contains("<th>What DMM knows</th>"), "{body}");
        assert!(body.contains("Owned 1 · 2001 · film"), "{body}");
        assert_wording(&body);
        // Sent as drawn, it goes on to the finished titles screen.
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&action=next", table_as_drawn()),
        ))
        .await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("<h2>Finished titles</h2>"), "{body}");

        // Nobody has watched anything, so the finished titles screen has nothing to offer.
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&next("Next: settings")), "{body}");
        d.settings_done = true;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&next("Next: confirm")), "{body}");
        assert!(!body.contains(&next("Next")), "{body}");
    }

    #[tokio::test]
    async fn the_library_step_no_longer_has_the_old_button_and_its_old_action_changes_nothing() {
        let (_jellyfin, f) = sam_finished_movie_1().await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Sam has finished it"), "{body}");
        assert!(!body.contains("Let the finished titles leave"), "{body}");
        assert!(!body.contains("leave_finished"), "{body}");
        assert!(
            body.contains("Put everything with no list on mine"),
            "{body}"
        );
        let before = stored_draft(&f.store).await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&action=leave_finished", table_as_drawn()),
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.rows, before.rows, "movie 1 stays on Sam's list");
        assert_eq!(d.step, SetupStep::Library);
    }

    #[tokio::test]
    async fn the_trakt_step_gives_each_name_to_a_user_and_drops_unknown_values() {
        let f = before_setup(None).await;
        for (slug, name) in [("sam-trakt", "sam"), ("jo-trakt", "jo"), ("alexr", "alex")] {
            f.store
                .put_trakt_tokens(slug.into(), tokens(name))
                .await
                .unwrap();
        }
        let mut d = draft(vec![admin(), user("b1b1b1b1b1b1b1b1", "Jo")]);
        d.step = SetupStep::Trakt;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("name=\"trakt.sam-trakt\""), "{body}");
        // The table scrolls on its own, so a narrow phone does not scroll the page sideways
        // (finding 11).
        assert!(
            body.contains(
                r#"<div class="scroll"><table class="list"><thead><tr><th>Trakt name</th>"#
            ),
            "{body}"
        );
        assert_wording(&body);
        let form = format!(
            "trakt.sam-trakt={ADMIN}&trakt.jo-trakt=b1b1b1b1b1b1b1b1&trakt.alexr=ffffffffffffffff\
             &trakt.unknown={ADMIN}"
        );
        f.ui.handle(post("/ui/setup/trakt", &form)).await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.step, SetupStep::Library);
        assert_eq!(
            d.trakt_map.into_iter().collect::<Vec<_>>(),
            vec![
                ("alexr".to_string(), None),
                ("jo-trakt".to_string(), Some("b1b1b1b1b1b1b1b1".to_string())),
                ("sam-trakt".to_string(), Some(ADMIN.to_string())),
            ]
        );
    }

    // Notes ruling 7
    #[tokio::test]
    async fn removing_a_user_sends_the_rows_only_they_were_on_back_to_the_suggestion() {
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        let jo = "b1b1b1b1b1b1b1b1";
        let mut d = draft(vec![admin(), user(jo, "Jo")]);
        d.step = SetupStep::Users;
        d.rows
            .insert(title_key(&MediaType::Movie, 1), lists(&[jo], false));
        d.rows
            .insert(title_key(&MediaType::Movie, 2), lists(&[ADMIN, jo], false));
        d.trakt_map.insert("jo-trakt".into(), Some(jo.into()));
        put_draft(&f.store, &d).await;
        f.ui.handle(post("/ui/setup/users/remove", "id=ffffffffffffffff"))
            .await;
        assert_eq!(
            stored_draft(&f.store).await,
            d,
            "an unknown id changes nothing"
        );
        f.ui.handle(post("/ui/setup/users/remove", &format!("id={jo}")))
            .await;
        let d = stored_draft(&f.store).await;
        assert_eq!(d.users.len(), 1);
        assert_eq!(d.rows.get(&title_key(&MediaType::Movie, 1)), None);
        assert_eq!(
            d.rows.get(&title_key(&MediaType::Movie, 2)),
            Some(&lists(&[ADMIN], false))
        );
        assert_eq!(d.trakt_map["jo-trakt"], None);
    }

    // Notes ruling 5
    #[tokio::test]
    async fn the_table_and_the_confirmation_share_one_reading_until_it_is_old_or_its_users_change()
    {
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![sam]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let reads = || {
            jellyfin
                .heads()
                .iter()
                .filter(|h| h.contains("userId=jf-sam"))
                .count()
        };
        f.ui.handle(get("/ui/setup")).await;
        assert_eq!(reads(), 1);
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&on=m.1.{ADMIN}&action=next"),
        ))
        .await;
        // Sam has played movie 1, so the finished screen comes first; sent with nothing ticked.
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("value=\"m.1\" checked"), "{body}");
        f.ui.handle(post("/ui/setup/finished", "")).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("1 title goes on a list."), "{body}");
        assert_eq!(
            reads(),
            1,
            "the finished screen and the confirm page use the table's reading"
        );
        // A change to the linked users is read again.
        let mut d = stored_draft(&f.store).await;
        d.users.push({
            let mut jo = user("b1b1b1b1b1b1b1b1", "Jo");
            jo.jellyfin = Some(("jf-jo".into(), "jo".into()));
            jo
        });
        put_draft(&f.store, &d).await;
        f.ui.handle(get("/ui/setup")).await;
        assert_eq!(reads(), 2);

        // The age rule, on its own.
        let held = HeldWatch {
            read_at: tokio::time::Instant::now(),
            linked: vec![
                (ADMIN.into(), "jf-sam".into()),
                ("b1b1b1b1b1b1b1b1".into(), "jf-jo".into()),
            ],
            trakt_map: d.trakt_map.clone(),
            watch: Default::default(),
        };
        assert!(reusable(
            &held,
            &d,
            held.read_at + WATCH_MAX_AGE - Duration::from_secs(1)
        ));
        assert!(!reusable(&held, &d, held.read_at + WATCH_MAX_AGE));
        let mut mapped = d.clone();
        mapped
            .trakt_map
            .insert("sam-trakt".into(), Some(ADMIN.into()));
        assert!(!reusable(&held, &mapped, held.read_at));
    }

    // Pre-review fix
    #[tokio::test]
    async fn when_the_library_cannot_be_read_the_trakt_library_and_confirm_steps_say_so_and_write_nothing(
    ) {
        for step in [SetupStep::Trakt, SetupStep::Library, SetupStep::Confirm] {
            let f = before_setup(None).await;
            own(&f.store, MediaType::Movie, 1).await;
            f.store
                .put_trakt_tokens("sam-trakt".into(), tokens("sam"))
                .await
                .unwrap();
            let mut d = draft(vec![admin()]);
            d.step = step;
            put_draft(&f.store, &d).await;
            f.store
                .make_setup_table_unreadable(crate::store::SetupTable::Titles);
            let resp = f.ui.handle(get("/ui/setup")).await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{step:?}");
            let body = body_text(resp).await;
            assert!(
                body.contains("The library could not be read"),
                "{step:?}: {body}"
            );
            assert!(
                body.contains("href=\"/ui/setup\">Try again</a>"),
                "{step:?}: {body}"
            );
            for (path, form) in [
                ("/ui/setup/trakt", format!("trakt.sam-trakt={ADMIN}")),
                ("/ui/setup/library", "row=m.1&action=next".to_string()),
                ("/ui/setup/confirm", String::new()),
            ] {
                let resp = f.ui.handle(post(path, &form)).await;
                assert_eq!(
                    resp.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{step:?} {path}"
                );
                assert_eq!(stored_draft(&f.store).await, d, "{step:?} {path}");
            }
            assert_eq!(f.store.setup_finished_at().await, None, "{step:?}");
            assert!(f.store.all_users().await.is_empty(), "{step:?}");
            assert_eq!(f.store.trakt_usernames().await.len(), 1, "{step:?}");
        }
    }

    /// A UI before setup whose TMDB is the loopback `tmdb`, with the admin linked to `jf-sam` on
    /// `jellyfin` and the draft at the library step.
    async fn with_tmdb(jellyfin: &str, tmdb: &str) -> BeforeSetup {
        let mut f = before_setup(Some(jellyfin)).await;
        f.app.tmdb_client = std::sync::Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.to_string()).unwrap(),
        );
        f.ui = UiService::new(f.app.clone());
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![sam]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        f
    }

    // Fix round 1, finding 2
    #[tokio::test]
    async fn a_watched_show_with_no_title_record_counts_from_setup_and_still_reads_as_partway() {
        // TMDB serves nothing, so show 2 has no title record.
        let tmdb = crate::test_loopback::routes::spawn(vec![]).await;
        let jellyfin = fake_jellyfin_with_episodes(&[2]).await;
        let f = with_tmdb(&jellyfin.base, &tmdb.base_url).await;
        own(&f.store, MediaType::Show, 2).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Sam is partway through"), "{body}");
        let table = format!("row=s.2&on=s.2.{ADMIN}");
        f.ui.handle(post("/ui/setup/library", &format!("{table}&action=next")))
            .await;
        // The finished screen does not offer a show it reads as partway, so it is skipped.
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(!body.contains("<h2>Finished titles</h2>"), "{body}");
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&body)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        let entry = f
            .store
            .all_list_entries()
            .await
            .into_iter()
            .find(|e| e.tmdb_id == 2)
            .unwrap();
        assert_eq!(entry.counts_from, Some(entry.added_at));
    }

    // Fix round 1, finding 2
    #[tokio::test]
    async fn the_reading_step_fetches_the_records_of_watched_shows_once_and_judges_by_them() {
        // TMDB serves show 2 (ended, one regular episode) and not show 3.
        let tmdb = crate::test_loopback::routes::spawn(vec![(
            "/tv/2?api_key=k&append_to_response=external_ids%2Cvideos",
            crate::test_loopback::routes::Reply::json(
                r#"{"name":"Two","status":"Ended","seasons":[{"season_number":1,"episode_count":1}]}"#,
            ),
        )])
        .await;
        let jellyfin = fake_jellyfin_with_episodes(&[2, 3]).await;
        let f = with_tmdb(&jellyfin.base, &tmdb.base_url).await;
        own(&f.store, MediaType::Show, 2).await;
        own(&f.store, MediaType::Show, 3).await;
        // A show nobody has watched is not looked up.
        own(&f.store, MediaType::Show, 4).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        let two = f.store.get_title(MediaType::Show, 2).await.unwrap();
        assert_eq!((two.title.as_str(), two.episode_count), ("Two", Some(1)));
        assert!(body.contains("Sam has finished it"), "{body}");
        assert!(
            body.contains("Sam is partway through"),
            "show 3 keeps the estimate: {body}"
        );
        assert_eq!(
            (tmdb.hits("/tv/2"), tmdb.hits("/tv/3"), tmdb.hits("/tv/4")),
            (1, 1, 0)
        );
        // A second request within 5 minutes uses the held reading and asks TMDB nothing.
        f.ui.handle(get("/ui/setup")).await;
        assert_eq!((tmdb.hits("/tv/2"), tmdb.hits("/tv/3")), (1, 1));
    }

    // Fix round 1, finding 4
    #[tokio::test]
    async fn the_confirmation_is_refused_when_the_choices_changed_after_the_summary_was_shown() {
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        own(&f.store, MediaType::Movie, 2).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let both = format!("row=m.1&on=m.1.{ADMIN}&row=m.2&on=m.2.{ADMIN}&action=next");
        f.ui.handle(post("/ui/setup/library", &both)).await;
        let shown = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(shown.contains("Nothing leaves the library."), "{shown}");
        let seen = revision_on(&shown);
        assert!(
            !seen.is_empty(),
            "the confirm form carries the draft's revision: {shown}"
        );
        // Another tab sends movie 2 to no list after the summary was drawn.
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&on=m.1.{ADMIN}&row=m.2&action=next"),
        ))
        .await;
        for form in [format!("revision={seen}"), String::new()] {
            let resp = f.ui.handle(post("/ui/setup/confirm", &form)).await;
            assert_eq!(resp.status(), StatusCode::CONFLICT, "{form:?}");
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    "The choices have changed since this page was shown. Check the summary again."
                ),
                "{body}"
            );
            assert!(
                body.contains("1 title goes on no list"),
                "the summary as it is now: {body}"
            );
            assert_eq!(f.store.setup_finished_at().await, None);
            assert!(f.store.all_leaving().await.is_empty());
        }
        let now = body_text(f.ui.handle(get("/ui/setup")).await).await;
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&now)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        assert_eq!(f.store.all_leaving().await.len(), 1);
    }

    // Fix round 1, finding 5
    #[tokio::test]
    async fn a_form_that_waited_behind_the_confirmation_saves_no_draft() {
        let f = before_setup(None).await;
        // Stands for a confirmation holding the draft lock.
        let held = f.ui.setup_draft.lock().await;
        let ui = f.ui.clone();
        let waiting = tokio::spawn(async move {
            ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
                .await
        });
        // Long enough for the form to pass the first check and wait for the lock.
        tokio::time::sleep(Duration::from_millis(300)).await;
        f.store.mark_setup_finished(5).await.unwrap();
        drop(held);
        let resp = waiting.await.unwrap();
        assert_eq!(location(&resp), "/ui/watchlist");
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
    }

    #[tokio::test]
    async fn names_reach_the_setup_pages_as_text() {
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin(), user("b1b1b1b1b1b1b1b1", "<b>Jo</b>")]);
        d.step = SetupStep::Users;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("&lt;b&gt;Jo&lt;/b&gt;") && !body.contains("<b>Jo</b>"),
            "{body}"
        );
        // Whether each has a password of their own reads "Has one" or "None" (finding 28).
        assert_eq!(
            body.matches(r#"<td data-label="Own password">Has one</td>"#)
                .count(),
            2,
            "{body}"
        );
        assert!(
            !body.contains(r#"<td data-label="Own password">Set</td>"#),
            "{body}"
        );
        assert_wording(&body);
        let mut kim = user("c1c1c1c1c1c1c1c1", "Kim");
        kim.password_hash = None;
        kim.jellyfin = Some(("jf-kim".into(), "kim".into()));
        let mut linked = d.clone();
        linked.users.push(kim);
        put_draft(&f.store, &linked).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains(r#"<td data-label="Own password">None</td>"#),
            "{body}"
        );
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("&lt;b&gt;Jo&lt;/b&gt;") && !body.contains("<b>Jo</b>"),
            "{body}"
        );
        for word in ["account", "torrent", "debrid", "cached"] {
            assert!(!body.to_lowercase().contains(word), "{word}: {body}");
        }
        assert_wording(&body);
    }

    /// A title in the library whose name is known neither from a title record nor from its copy
    /// is named so in the library step's table (finding 23), never by its TMDB number.
    #[tokio::test]
    async fn a_title_whose_name_is_not_known_reads_so_in_the_library_step() {
        let f = before_setup(None).await;
        let mut rec = crate::setup::test_support::owned(
            MediaType::Movie,
            7,
            crate::setup::test_support::mirror(),
        );
        rec.request.metadata.title = String::new();
        f.store.put_owned("a".repeat(40), rec).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("Title not known yet · film"), "{body}");
        assert_wording(&body);
    }

    /// The Trakt step counts a name's titles in films and shows.
    #[test]
    fn the_trakt_step_counts_films_and_shows() {
        assert_eq!(title_counts(0, 0), "No titles");
        assert_eq!(title_counts(1, 0), "1 film");
        assert_eq!(title_counts(0, 1), "1 show");
        assert_eq!(title_counts(81, 19), "81 films, 19 shows");
    }

    #[test]
    fn a_date_is_written_as_day_month_and_year() {
        // 2026-12-06T00:00:00Z
        assert_eq!(date_text(1_796_515_200), "6 December 2026");
        assert_eq!(date_text(1_796_515_200 + 86_399), "6 December 2026");
    }

    // ── the connections and the settings ─────────────────────────────────────

    use crate::settings::Settings;
    use crate::test_loopback::{routes, serve_fn, Loopback, Reply};
    use crate::ui::pages::settings::stored_values;
    use std::sync::atomic::Ordering;

    /// The tokens the fake provider takes, with the id of the account each belongs to: `tb` is
    /// the test app's own token, and `tok-st0red` reads the same account.
    const ACCOUNTS: [(&str, u64); 3] = [
        ("tb", 7_340_001),
        ("tok-st0red", 7_340_001),
        ("tok-other", 7_340_002),
    ];

    /// What a fake TorBox answers `req`: the account its token reads ([`ACCOUNTS`], any other
    /// token refused with a 401), and a listing of `listed`.
    fn fake_torbox(req: &str, listed: &[&str]) -> Reply {
        let target = req.split(' ').nth(1).unwrap_or_default();
        let account = ACCOUNTS
            .iter()
            .find(|(token, _)| req.contains(&format!("Bearer {token}\r\n")))
            .map(|(_, id)| *id);
        let Some(id) = account else {
            return Reply::json(
                401,
                r#"{"success":false,"error":"BAD_TOKEN","detail":"","data":null}"#,
            );
        };
        match target {
            "/user/me" => Reply::json(200, format!(r#"{{"success":true,"data":{{"id":{id}}}}}"#)),
            t if t.starts_with("/torrents/mylist") => {
                let shown: &[&str] = if t.contains("offset=0") { listed } else { &[] };
                let items: Vec<String> = shown
                    .iter()
                    .enumerate()
                    .map(|(i, hash)| {
                        format!(
                            r#"{{"id":{},"hash":"{hash}","name":"r{i}","download_finished":true,"files":[]}}"#,
                            i + 1
                        )
                    })
                    .collect();
                Reply::json(
                    200,
                    format!(r#"{{"success":true,"data":[{}]}}"#, items.join(",")),
                )
            }
            _ => Reply::json(404, "{}"),
        }
    }

    /// The fake services a connection's test reaches in place of the real ones: a TorBox
    /// ([`fake_torbox`]) and TMDB, which takes the keys `k`, `tmdb-st0red` and `key-good` and
    /// refuses any other.
    pub(super) struct Fakes {
        pub(super) provider: Loopback,
        pub(super) tmdb: routes::Server,
    }

    impl Fakes {
        pub(super) async fn start(f: &BeforeSetup, listed: &'static [&'static str]) -> Fakes {
            let provider = serve_fn(move |req| fake_torbox(req, listed)).await;
            let good = || routes::Reply::json(r#"{"success":true,"status_code":1}"#);
            let tmdb = routes::spawn(vec![
                ("/authentication?api_key=k", good()),
                ("/authentication?api_key=tmdb-st0red", good()),
                ("/authentication?api_key=key-good", good()),
            ])
            .await;
            f.app
                .connections
                .send_to(Some(&provider.base), Some(&tmdb.base_url));
            Fakes { provider, tmdb }
        }

        /// How many times the provider was asked which account a token belongs to.
        pub(super) fn account_reads(&self) -> usize {
            self.provider
                .heads()
                .iter()
                .filter(|h| h.starts_with("GET /user/me"))
                .count()
        }
    }

    /// A fake Jellyfin server whose id is `id` and whose version is `version`. It refuses the key
    /// `jf-bad` with a 401, lists the accounts `sam` (`jf-sam`) and `jo` (`jf-jo`), gives its
    /// information, reports that Sam has played movie 1, and answers any other read with an empty
    /// list.
    pub(super) async fn jellyfin_server(id: &'static str, version: &'static str) -> Loopback {
        serve_fn(move |req| {
            if req.contains("Token=\"jf-bad\"") {
                return Reply::json(401, "{}");
            }
            let target = req.split(' ').nth(1).unwrap_or_default();
            if target == "/Users" {
                return Reply::json(
                    200,
                    r#"[{"Id":"jf-sam","Name":"sam"},{"Id":"jf-jo","Name":"jo"}]"#,
                );
            }
            if target == "/System/Info" {
                return Reply::json(
                    200,
                    format!(r#"{{"ServerName":"home","Id":"{id}","Version":"{version}"}}"#),
                );
            }
            if target.contains("userId=jf-sam") && !target.contains("includeItemTypes=Series") {
                return Reply::json(
                    200,
                    r#"{"Items":[{"Id":"i1","Type":"Movie","ProviderIds":{"Tmdb":"1"},
                        "UserData":{"Played":true,"PlaybackPositionTicks":0,
                        "LastPlayedDate":"2026-01-01T00:00:00Z"}}],"TotalRecordCount":1}"#,
                );
            }
            Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#)
        })
        .await
    }

    /// The record of an environment that set the test app's own connections: TorBox's token
    /// `tb` and the TMDB key `k`, every other value at its default.
    pub(super) fn seeded() -> Settings {
        let mut s = Settings::default();
        s.debrid.provider = Some("torbox".into());
        s.debrid.token = Some("tb".into());
        s.tmdb.api_key = Some("k".into());
        s
    }

    /// `record` with Jellyfin at `server` (the key `jf-key`, the folder `/media`), whose id `id`
    /// is recorded as its identity.
    pub(super) fn with_jellyfin(mut record: Settings, server: &Loopback, id: &str) -> Settings {
        record.jellyfin.url = Some(server.base.clone());
        record.jellyfin.api_key = Some("jf-key".into());
        record.jellyfin.rclone_mount_path = Some("/media".into());
        record.identity.jellyfin_server = Some(id.into());
        record
    }

    /// The Jellyfin client the holder holds while the record names `server` with `key`.
    pub(super) fn jellyfin_client(
        server: &Loopback,
        key: &str,
    ) -> Arc<crate::jellyfin_client::JellyfinClient> {
        Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                server.base.clone(),
                key.into(),
                "/media".into(),
            )
            .unwrap(),
        )
    }

    /// The connections form as the screen draws it for `record`, with `typed` in place of the
    /// fields they name or added: the provider and the interval, Jellyfin's address and folder as
    /// stored, and every secret field empty.
    pub(super) fn connections_form(record: &Settings, typed: &[(&str, &str)]) -> String {
        let interval = record.debrid.scraper_min_interval_ms.to_string();
        let mut fields: Vec<(&str, String)> = vec![
            (
                "provider",
                record.debrid.provider.clone().unwrap_or_default(),
            ),
            ("token", String::new()),
            ("scraper_addon_url", String::new()),
            ("scraper_proxy_url", String::new()),
            ("scraper_min_interval_ms", interval),
            ("tmdb_api_key", String::new()),
            (
                "jellyfin_url",
                record.jellyfin.url.clone().unwrap_or_default(),
            ),
            ("jellyfin_api_key", String::new()),
            (
                "jellyfin_rclone_mount_path",
                record
                    .jellyfin
                    .rclone_mount_path
                    .clone()
                    .unwrap_or_default(),
            ),
        ];
        for (name, value) in typed {
            match fields.iter_mut().find(|(n, _)| n == name) {
                Some(field) => field.1 = value.to_string(),
                None => fields.push((name, value.to_string())),
            }
        }
        let mut form = form_urlencoded::Serializer::new(String::new());
        for (name, value) in &fields {
            form.append_pair(name, value);
        }
        form.finish()
    }

    /// The settings form as the screen draws it for `record`, with `typed` added after it: every
    /// value of the four groups as the record holds it, and no tick.
    pub(super) fn settings_form(record: &Settings, typed: &[(&str, &str)]) -> String {
        let mut values: Vec<(&str, String)> = stored_values(record).into_iter().collect();
        values.sort();
        let mut form = form_urlencoded::Serializer::new(String::new());
        for (name, value) in values
            .iter()
            .filter(|(name, _)| !typed.iter().any(|(t, _)| t == name))
        {
            form.append_pair(name, value);
        }
        for (name, value) in typed {
            form.append_pair(name, value);
        }
        form.finish()
    }

    /// A UI before setup over `record`, whose draft holds the admin Sam and shows the connections
    /// screen, with the provider's and TMDB's tests sent to fakes whose account lists `listed`.
    pub(super) async fn at_connections(
        record: &Settings,
        listed: &'static [&'static str],
    ) -> (BeforeSetup, Fakes) {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, record).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Users;
        d.connections_done = false;
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let fakes = Fakes::start(&f, listed).await;
        (f, fakes)
    }

    /// The stored record.
    pub(super) async fn record_of(store: &Store) -> Settings {
        crate::settings::load(store).await.unwrap().unwrap()
    }

    /// The block of the field named `name`: from the start of its field to the end of its message.
    pub(super) fn field_block<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body
            .find(&format!(r#"name="{name}""#))
            .unwrap_or_else(|| panic!("no field {name}: {body}"));
        let start = body[..at].rfind(r#"<div class="field"#).unwrap();
        let end = at + body[at..].find("</div>").unwrap();
        &body[start..end]
    }

    /// Where `resp` leads, failing with its status and page when it leads nowhere.
    pub(super) async fn led_to(resp: hyper::Response<Body>) -> String {
        if resp.status() != StatusCode::SEE_OTHER {
            panic!("{}: {}", resp.status(), body_text(resp).await);
        }
        location(&resp).to_string()
    }

    /// Wait until `holds`, for at most ten seconds, failing as `what` past that.
    pub(super) async fn until(what: &str, holds: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !holds() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// The marker of the current step in the list at the top.
    pub(super) fn current(n: usize, label: &str) -> String {
        format!(r#"<li class="current" aria-current="step">{n} {label}</li>"#)
    }

    /// Finding 21: a step marker is plain numbered text, not a link and not a filter: it carries
    /// no link and not the filters' class, and the stylesheet draws no edge, fill or rounded
    /// corner around it. The current step is in the strong weight, and a finished one is ticked.
    #[test]
    fn a_step_marker_is_plain_text_and_not_a_filter() {
        let out = steps(Screen::Library, true).into_string();
        assert!(out.starts_with(r#"<ol class="steps">"#), "{out}");
        assert!(!out.contains("<a"), "{out}");
        assert!(!out.contains("pill"), "{out}");
        assert!(out.contains(r#"<li class="done">1 Admin ✓</li>"#), "{out}");
        assert!(out.contains(&current(5, "Existing library")), "{out}");
        assert!(out.contains("<li>6 Finished titles</li>"), "{out}");

        let rules = crate::ui::test_support::css_rules(crate::ui::APP_CSS);
        let mut seen = 0;
        for rule in rules.iter().filter(|r| r.selectors.contains(".steps")) {
            seen += 1;
            for (property, value) in rule.declarations() {
                assert!(
                    !property.starts_with("border")
                        && !property.starts_with("background")
                        && !property.starts_with("outline")
                        && property != "cursor"
                        && property != "text-decoration",
                    "{} sets {property}: {value}",
                    rule.selectors
                );
            }
        }
        assert!(seen > 0, "no rule for the steps");
        let current = crate::ui::test_support::css_rule(&rules, ".steps .current");
        assert!(
            current.body.contains("font-weight: 600"),
            "{}",
            current.body
        );
    }

    /// Rule 24: the screens come in order, each leading to the next: the admin, the connections,
    /// the users, the existing library, the finished titles (skipped here, with nothing to offer),
    /// the settings and the confirmation. The list of steps at the top names every one, marks the
    /// current one and ticks the ones before it.
    #[tokio::test]
    async fn the_screens_come_in_order_each_leading_to_the_next() {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let _fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let shown = || async { body_text(f.ui.handle(get("/ui/setup")).await).await };

        // Each screen has one filled button, the one that takes setup forward (finding 13). Where
        // a screen has "Back", it comes after that button, on a line of its own, so that the
        // keyboard meets the step's own button first, the users step's too (finding 44 of the
        // follow-up).
        let forward = |body: &str, label: &str| {
            assert_eq!(filled_buttons(body), [label], "{body}");
            if body.contains(">Back</button>") {
                assert_eq!(body.matches(">Back</button>").count(), 1, "{body}");
                let line = concat!(
                    r#"<div class="actions"><form class="inline" method="post" "#,
                    r#"action="/ui/setup/back"><button type="submit">Back</button></form></div>"#
                );
                let back = body
                    .find(line)
                    .unwrap_or_else(|| panic!("Back is not on a line of its own: {body}"));
                let own = body
                    .find(&format!(">{label}</button>"))
                    .unwrap_or_else(|| panic!("no {label}: {body}"));
                assert!(own < back, "Back comes before {label}: {body}");
            }
        };

        let body = shown().await;
        assert!(body.contains(&current(1, "Admin")), "{body}");
        forward(&body, "Next: connections");
        for (n, label) in [
            (2, "Connections"),
            (3, "Users"),
            (4, "Existing library"),
            (5, "Finished titles"),
            (6, "Settings"),
            (7, "Confirm"),
        ] {
            assert!(
                body.contains(&format!("<li>{n} {label}</li>")),
                "{label}: {body}"
            );
        }
        assert!(body.contains("Next: connections"), "{body}");
        f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
            .await;

        let body = shown().await;
        assert!(body.contains(&current(2, "Connections")), "{body}");
        assert!(
            body.contains(r#"<li class="done">1 Admin ✓</li>"#),
            "{body}"
        );
        assert!(body.contains(r#"action="/ui/setup/connections""#), "{body}");
        assert!(body.contains("Next: users"), "{body}");
        forward(&body, "Next: users");
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&seeded(), &[]),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");

        let body = shown().await;
        assert!(body.contains(&current(3, "Users")), "{body}");
        assert!(
            body.contains(r#"<li class="done">2 Connections ✓</li>"#),
            "{body}"
        );
        // "Add user" and "Back" are plain.
        forward(&body, "Next: existing library");
        // The users table sits in a box of its own, so it never widens the page (finding 11);
        // under 48 rem it is a block for each user.
        assert!(
            body.contains(
                r#"<div class="scroll"><table class="list stack"><thead><tr><th>Name</th>"#
            ),
            "{body}"
        );
        assert_eq!(
            body.matches("<table").count(),
            body.matches(r#"<div class="scroll"><table"#).count(),
            "{body}"
        );
        f.ui.handle(post("/ui/setup/users/done", "")).await;

        let body = shown().await;
        assert!(body.contains(&current(4, "Existing library")), "{body}");
        forward(&body, "Next: settings");
        let sam = stored_draft(&f.store).await.users[0].id.clone();
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&on=m.1.{sam}&action=next"),
        ))
        .await;

        let body = shown().await;
        assert!(
            body.contains(&current(6, "Settings")),
            "the finished titles screen has nothing to offer: {body}"
        );
        assert!(
            body.contains(r#"<li class="done">5 Finished titles ✓</li>"#),
            "{body}"
        );
        assert!(body.contains(r#"action="/ui/setup/settings""#), "{body}");
        assert!(body.contains("Next: confirm"), "{body}");
        forward(&body, "Next: confirm");
        assert!(!body.contains(r#"name="revision""#), "{body}");
        let resp =
            f.ui.handle(post("/ui/setup/settings", &settings_form(&seeded(), &[])))
                .await;
        assert_eq!(location(&resp), "/ui/setup");

        let body = shown().await;
        assert!(body.contains(&current(7, "Confirm")), "{body}");
        assert!(
            body.contains(r#"<li class="done">6 Settings ✓</li>"#),
            "{body}"
        );
        forward(&body, "Finish setup");
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&body)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        assert!(f.store.setup_finished_at().await.is_some());
    }

    /// Findings 11, 3 and 22 on setup's screens. Under 48 rem the users table and the library
    /// table are a block for each user or title (`stack`): each cell of a user's block names its
    /// column, and so does a title's "What DMM knows"; each tick of a title's block sits in a label
    /// that fills its cell, with words of its own for the eye on the narrow screen and a name that
    /// says the title, its year and kind, and the list. The connections and settings screens wrap
    /// each group's fields in the class whose rules the Settings page's fields follow.
    #[tokio::test]
    async fn setups_tables_stack_into_labelled_blocks_and_its_fields_share_the_settings_class() {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let _fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let shown = || async { body_text(f.ui.handle(get("/ui/setup")).await).await };
        f.ui.handle(post("/ui/setup/admin", "name=Sam&password=password1"))
            .await;
        let body = shown().await;
        assert!(body.contains(&current(2, "Connections")), "{body}");
        assert_eq!(
            body.matches(r#"<div class="setting-fields">"#).count(),
            3,
            "one for each connection: {body}"
        );
        f.ui.handle(post(
            "/ui/setup/connections",
            &connections_form(&seeded(), &[]),
        ))
        .await;
        f.ui.handle(post(
            "/ui/setup/users/add",
            "name=Robin&role=user&password=password2",
        ))
        .await;

        let body = shown().await;
        assert!(body.contains(&current(3, "Users")), "{body}");
        for label in ["Role", "Own password"] {
            assert_eq!(
                body.matches(&format!(r#"<td data-label="{label}">"#))
                    .count(),
                2,
                "{label}: {body}"
            );
        }
        // Without Jellyfin the table has no Jellyfin column, as the users page has none then
        // (fix round 1, P-M4).
        assert!(!body.contains(r#"data-label="Jellyfin account""#), "{body}");
        f.ui.handle(post("/ui/setup/users/done", "")).await;

        let body = shown().await;
        assert!(body.contains(&current(4, "Existing library")), "{body}");
        assert!(
            body.contains(r#"<div class="scroll"><table class="list stack">"#),
            "{body}"
        );
        let draft = stored_draft(&f.store).await;
        let (sam, robin) = (&draft.users[0].id, &draft.users[1].id);
        // The title as the row's first cell names it, with its year and whether it is a film or
        // a show, so two titles of one name have ticks of two names.
        let title =
            regex::Regex::new(r#"<td><input type="hidden" name="row" value="m\.1">([^<]+)</td>"#)
                .unwrap()
                .captures(&body)
                .unwrap_or_else(|| panic!("no row for m.1: {body}"))[1]
                .to_string();
        assert!(title.ends_with(" · film"), "{title}");
        // What DMM knows sits under its column's name in a title's block.
        assert!(
            body.contains(r#"<td class="dim" data-label="What DMM knows">"#),
            "{body}"
        );
        // Each tick's name says the title and the list, since a block has no column head to say
        // either; its visible words are for the eye, and a screen reader skips them.
        for (value, name, words) in [
            (
                format!("m.1.{sam}"),
                format!("{title}: on Sam's list"),
                "On Sam's list",
            ),
            (
                format!("m.1.{robin}"),
                format!("{title}: on Robin's list"),
                "On Robin's list",
            ),
            (
                "m.1".to_string(),
                format!("{title}: keep forever"),
                "Keep forever",
            ),
        ] {
            let tick = regex::Regex::new(&format!(
                r#"<td><label class="cell"><input type="checkbox" name="(on|keep)" value="{}"(?: checked)? aria-label="{}"><span class="stacked" aria-hidden="true">{}</span></label></td>"#,
                regex::escape(&value),
                regex::escape(&name),
                regex::escape(words),
            ))
            .unwrap();
            assert!(tick.is_match(&body), "{value}: {body}");
        }
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&on=m.1.{sam}&action=next"),
        ))
        .await;

        let body = shown().await;
        assert!(body.contains(&current(6, "Settings")), "{body}");
        assert_eq!(
            body.matches(r#"<div class="setting-fields">"#).count(),
            4,
            "one for each group: {body}"
        );
    }

    /// Decision 6 of Task 10: until the connections screen is sent and accepted, every screen
    /// after the admin's is the connections screen, and their forms redirect to it and change
    /// nothing; until the settings screen is too, the confirmation is the settings screen, and
    /// a confirmation writes nothing.
    #[tokio::test]
    async fn the_confirmation_cannot_be_reached_before_the_connections_and_settings_are_sent() {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let _fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.connections_done = false;
        d.settings_done = false;
        d.finished_submitted = true;
        d.revision = "r1".into();
        put_draft(&f.store, &d).await;

        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(2, "Connections")), "{body}");
        for (path, form) in [
            (
                "/ui/setup/users/add",
                "name=Jo&password=password1&role=user",
            ),
            ("/ui/setup/users/done", ""),
            ("/ui/setup/library", "row=m.1&action=next"),
            ("/ui/setup/finished", ""),
            ("/ui/setup/settings", "removal_delay_secs=60"),
            ("/ui/setup/confirm", "revision=r1"),
        ] {
            let resp = f.ui.handle(post(path, form)).await;
            assert_eq!(location(&resp), "/ui/setup", "{path}");
            assert_eq!(stored_draft(&f.store).await, d, "{path}");
        }
        assert_eq!(record_of(&f.store).await, seeded());
        assert_eq!(f.store.setup_finished_at().await, None);

        f.ui.handle(post(
            "/ui/setup/connections",
            &connections_form(&seeded(), &[]),
        ))
        .await;
        let d = stored_draft(&f.store).await;
        assert!(d.connections_done && !d.settings_done);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(6, "Settings")), "{body}");
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", d.revision),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(f.store.setup_finished_at().await, None);
        assert!(f.store.all_users().await.is_empty());

        f.ui.handle(post("/ui/setup/settings", &settings_form(&seeded(), &[])))
            .await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(7, "Confirm")), "{body}");
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&body)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/watchlist");
        assert!(f.store.setup_finished_at().await.is_some());
    }

    /// Decision 6 of Task 10: a draft stored by the version before the two screens holds neither
    /// flag, so an admin who was in the middle of setup lands on the connections screen, and keeps
    /// everything else in the draft.
    #[tokio::test]
    async fn a_draft_from_before_the_two_screens_lands_on_the_connections_screen_and_keeps_the_rest(
    ) {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let _fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        d.rows
            .insert(title_key(&MediaType::Movie, 1), lists(&[ADMIN], true));
        let mut old: serde_json::Value = serde_json::to_value(&d).unwrap();
        for field in ["connections_done", "settings_done", "jellyfin_server"] {
            old.as_object_mut().unwrap().remove(field);
        }
        f.store
            .set_ui_setting(SETUP_DRAFT, old.to_string())
            .await
            .unwrap();

        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(2, "Connections")), "{body}");
        f.ui.handle(post(
            "/ui/setup/connections",
            &connections_form(&seeded(), &[]),
        ))
        .await;
        let after = stored_draft(&f.store).await;
        assert_eq!(after.step, SetupStep::Library);
        assert_eq!(after.rows, d.rows);
        assert_eq!(after.users, d.users);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(4, "Existing library")), "{body}");
    }

    /// Decision 7 of Task 10: no response of setup holds a provider token, a TMDB key, a Jellyfin
    /// key, a proxy address or a release search address, typed or stored, nor an account or a
    /// server id, and no log line does: not on any screen, nor on a screen drawn again after a
    /// refusal, nor in a redirect.
    #[tokio::test]
    async fn no_setup_response_or_log_line_holds_a_secret() {
        let server = jellyfin_server("srv-1d-a", "10.10.3").await;
        let mut stored = with_jellyfin(seeded(), &server, "srv-1d-a");
        stored.debrid.token = Some("tok-st0red".into());
        stored.debrid.scraper_addon_url =
            Some("https://addon.example/torbox=addon-st0red/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://user:pr0xy-st0red@proxy.lan:3128".into());
        stored.tmdb.api_key = Some("tmdb-st0red".into());
        stored.jellyfin.api_key = Some("jf-st0red".into());
        stored.identity.debrid_account = Some("7340001".into());
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &stored).await.unwrap();
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(&server, "jf-st0red")));
        let _fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let secrets = [
            "tok-st0red",
            "addon-st0red",
            "pr0xy-st0red",
            "tmdb-st0red",
            "jf-st0red",
            "tok-typ3d",
            "addon-typ3d",
            "pr0xy-typ3d",
            "tmdb-typ3d",
            "jf-typ3d",
            "7340001",
            "srv-1d-a",
        ];
        let holds_none = |what: &str, text: &str| {
            for secret in secrets {
                assert!(!text.contains(secret), "{what}: {secret}: {text}");
            }
        };
        let answer = |what: String, resp: hyper::Response<Body>| async move {
            if let Some(to) = resp.headers().get("location") {
                holds_none(&what, to.to_str().unwrap());
            }
            holds_none(&what, &body_text(resp).await);
        };
        let (_, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            answer("the admin".into(), f.ui.handle(get("/ui/setup")).await).await;
            let mut sam = admin();
            sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
            let mut d = draft(vec![sam]);
            d.jellyfin_server = Some("srv-1d-a".into());
            d.finished_submitted = false;
            let screens = [
                ("the connections", SetupStep::Users, false, false),
                ("the users", SetupStep::Users, true, false),
                ("the library", SetupStep::Library, true, false),
                ("the finished titles", SetupStep::Confirm, true, false),
                ("the settings", SetupStep::Confirm, true, false),
                ("the confirmation", SetupStep::Confirm, true, true),
            ];
            for (what, step, connections, settings) in screens {
                d.step = step;
                d.connections_done = connections;
                d.settings_done = settings;
                d.finished_submitted = what != "the finished titles";
                put_draft(&f.store, &d).await;
                answer(what.into(), f.ui.handle(get("/ui/setup")).await).await;
            }
            // A settings value out of its limits, refused, with what was typed.
            let resp =
                f.ui.handle(post(
                    "/ui/setup/settings",
                    &settings_form(&stored, &[("removal_delay_secs", "soon")]),
                ))
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            answer("a refused setting".into(), resp).await;
            answer(
                "the connections route".into(),
                f.ui.handle(get("/ui/setup/connections")).await,
            )
            .await;
            answer(
                "the settings route".into(),
                f.ui.handle(get("/ui/setup/settings")).await,
            )
            .await;
            let at_confirmation = d.clone();
            f.app.first_scan.done.store(false, Ordering::SeqCst);
            d.step = SetupStep::Library;
            put_draft(&f.store, &d).await;
            answer(
                "the waiting library".into(),
                f.ui.handle(get("/ui/setup")).await,
            )
            .await;
            f.app.first_scan.failed.store(true, Ordering::SeqCst);
            answer(
                "the failed read".into(),
                f.ui.handle(get("/ui/setup")).await,
            )
            .await;
            f.app.first_scan.done.store(true, Ordering::SeqCst);

            // Refused, each with what was typed: a token the provider turns down, typed with the
            // address again; a key TMDB turns down; a Jellyfin key the server turns down; and a
            // proxy that cannot be used.
            for (what, typed) in [
                (
                    "a refused token",
                    vec![
                        ("provider", "torbox"),
                        ("token", "tok-typ3d"),
                        (
                            "scraper_addon_url",
                            "https://addon.example/torbox=addon-typ3d/manifest.json",
                        ),
                    ],
                ),
                ("a refused key", vec![("tmdb_api_key", "tmdb-typ3d")]),
                (
                    "a refused Jellyfin key",
                    vec![
                        ("jellyfin_url", server.base.as_str()),
                        ("jellyfin_api_key", "jf-bad"),
                    ],
                ),
                (
                    "a refused proxy",
                    vec![("scraper_proxy_url", "socks5://user:pr0xy-typ3d@proxy:1080")],
                ),
            ] {
                let resp =
                    f.ui.handle(post(
                        "/ui/setup/connections",
                        &connections_form(&stored, &typed),
                    ))
                    .await;
                assert!(resp.status().is_client_error(), "{what}: {}", resp.status());
                answer(what.into(), resp).await;
            }

            // Accepted: nothing typed, then the confirmation.
            let resp =
                f.ui.handle(post(
                    "/ui/setup/connections",
                    &connections_form(&stored, &[]),
                ))
                .await;
            assert_eq!(location(&resp), "/ui/setup");
            answer("the accepted connections".into(), resp).await;
            put_draft(&f.store, &at_confirmation).await;
            let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
            holds_none("the confirmation", &body);
            let resp =
                f.ui.handle(post(
                    "/ui/setup/confirm",
                    &format!("revision={}", revision_on(&body)),
                ))
                .await;
            assert_eq!(location(&resp), "/ui/watchlist");
        })
        .await;
        holds_none("the log", &logs);
    }

    /// A Jellyfin server whose id is `id`, as [`jellyfin_server`], that holds its answer to the
    /// reading of Sam's items until `release` is sent `true`, and notifies `asked` when that reading
    /// arrives.
    async fn holding_jellyfin(
        id: &'static str,
    ) -> (
        String,
        tokio::sync::watch::Sender<bool>,
        Arc<tokio::sync::Notify>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (release, released) = tokio::sync::watch::channel(false);
        let asked = Arc::new(tokio::sync::Notify::new());
        let notify = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (mut released, notify) = (released.clone(), notify.clone());
                tokio::spawn(async move {
                    let req = crate::test_loopback::read_request(&mut sock).await;
                    let target = req.split(' ').nth(1).unwrap_or_default().to_string();
                    let reply = if target == "/System/Info" {
                        Reply::json(200, format!(r#"{{"Id":"{id}","Version":"10.10.3"}}"#))
                    } else if target == "/Users" {
                        Reply::json(200, r#"[{"Id":"jf-sam","Name":"sam"}]"#)
                    } else if target.contains("userId=jf-sam")
                        && !target.contains("includeItemTypes=Series")
                    {
                        notify.notify_one();
                        let _ = released.wait_for(|go| *go).await;
                        Reply::json(
                            200,
                            r#"{"Items":[{"Id":"i1","Type":"Movie","ProviderIds":{"Tmdb":"1"},
                                "UserData":{"Played":true,"PlaybackPositionTicks":0,
                                "LastPlayedDate":"2026-01-01T00:00:00Z"}}],"TotalRecordCount":1}"#,
                        )
                    } else {
                        Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#)
                    };
                    crate::test_loopback::write_reply(&mut sock, &reply).await;
                });
            }
        });
        (base, release, asked)
    }

    /// A draft at the confirmation, every screen sent, whose admin Sam is linked to `jf-sam` on the
    /// server `server`, with the revision `r1`.
    pub(super) fn sam_linked_on(server: &str) -> SetupDraft {
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut d = draft(vec![sam]);
        d.finished_submitted = true;
        d.jellyfin_server = Some(server.into());
        d.revision = "r1".into();
        d
    }

    /// Decision 3 of Task 10: the confirmation holds the Jellyfin gate from its reading of what
    /// Sam has watched to its store write, so a change to another server made meanwhile waits
    /// behind it: the confirmation stores what the old server said, with Sam linked there, and the
    /// change then links Sam again on the new server (here to nobody). Had the change come first,
    /// the confirmation would have stored a link to the old server's account under the new one.
    #[tokio::test]
    async fn a_server_change_waits_behind_a_confirmation_that_is_reading() {
        let (base, release, asked) = holding_jellyfin("srv-a").await;
        let f = before_setup(Some(&base)).await;
        let mut record = seeded();
        record.jellyfin.url = Some(base.clone());
        record.jellyfin.api_key = Some("test-key".into());
        record.jellyfin.rclone_mount_path = Some("/media".into());
        record.identity.jellyfin_server = Some("srv-a".into());
        crate::settings::save(&f.store, &record).await.unwrap();
        own(&f.store, MediaType::Movie, 1).await;
        put_draft(&f.store, &sam_linked_on("srv-a")).await;
        let asking = asked.notified();

        let confirming = {
            let ui = f.ui.clone();
            tokio::spawn(async move { ui.handle(post("/ui/setup/confirm", "revision=r1")).await })
        };
        tokio::time::timeout(Duration::from_secs(10), asking)
            .await
            .expect("the confirmation reads what Sam has watched");
        let new = jellyfin_server("srv-b", "10.10.3").await;
        let mut values = record.jellyfin.clone();
        values.url = Some(new.base.clone());
        let moving = {
            let app = f.app.clone();
            tokio::spawn(async move {
                crate::jellyfin_move::move_to_server(&app, values, "srv-b".into(), Vec::new(), 9)
                    .await
            })
        };
        until("the move waits behind the confirmation", || {
            f.app.jellyfin_gate.switch_waiting() || moving.is_finished()
        })
        .await;
        assert!(
            !moving.is_finished(),
            "the move waits behind the confirmation"
        );
        assert_eq!(
            record_of(&f.store)
                .await
                .identity
                .jellyfin_server
                .as_deref(),
            Some("srv-a"),
            "the change waits"
        );
        release.send(true).unwrap();

        let resp = confirming.await.unwrap();
        assert_eq!(location(&resp), "/ui/watchlist");
        let moved = moving.await.unwrap().unwrap();
        assert!(
            matches!(&moved, crate::jellyfin_move::ServerMove::Moved(r) if r.unlinked == ["Sam"]),
            "{moved:?}"
        );
        assert!(f.store.setup_finished_at().await.is_some());
        let users = f.store.all_users().await;
        assert_eq!(users.len(), 1);
        assert_eq!(
            users[0].jellyfin_user_id, None,
            "linked again on the new server"
        );
        assert_eq!(
            record_of(&f.store)
                .await
                .identity
                .jellyfin_server
                .as_deref(),
            Some("srv-b")
        );
    }

    /// Decision 3 of Task 10: a confirmation whose draft linked its users on another server than
    /// the one the record names now writes nothing. The links are taken away, and the admin goes
    /// back to the users step.
    #[tokio::test]
    async fn a_confirmation_for_links_made_on_another_server_writes_nothing() {
        let server = jellyfin_server("srv-b", "10.10.3").await;
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &with_jellyfin(seeded(), &server, "srv-b"))
            .await
            .unwrap();
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(&server, "jf-key")));
        own(&f.store, MediaType::Movie, 1).await;
        put_draft(&f.store, &sam_linked_on("srv-a")).await;

        let resp = f.ui.handle(post("/ui/setup/confirm", "revision=r1")).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(body.contains(SERVER_CHANGED), "{body}");
        assert!(!body.contains("srv-a") && !body.contains("srv-b"), "{body}");
        assert_eq!(f.store.setup_finished_at().await, None);
        assert!(f.store.all_users().await.is_empty());
        assert!(f.store.all_watch().await.is_empty());
        let d = stored_draft(&f.store).await;
        assert!(d.users[0].jellyfin.is_none());
        assert_eq!(d.step, SetupStep::Users);
        assert!(server.heads().iter().all(|h| !h.contains("userId=jf-sam")));
    }

    /// Finding 1 of Task 10's review: a confirmation that cannot tell which Jellyfin server is in
    /// use writes nothing, answers 503, and leaves the draft exactly as it was, its links, its users,
    /// their rows and its step included: first while the record names no server and Jellyfin does
    /// not answer, then while the settings cannot be read.
    #[tokio::test]
    async fn a_confirmation_that_cannot_tell_the_jellyfin_server_keeps_the_draft_as_it_was() {
        let jo = "b1b1b1b1b1b1b1b1";
        let linked = || {
            let mut d = sam_linked_on("srv-a");
            let mut jo_user = user(jo, "Jo");
            jo_user.password_hash = None;
            jo_user.jellyfin = Some(("jf-jo".into(), "jo".into()));
            d.users.push(jo_user);
            d.rows
                .insert(title_key(&MediaType::Movie, 1), lists(&[jo], false));
            d
        };
        // Nothing listens on port 9.
        let down = "http://127.0.0.1:9";
        let f = before_setup(Some(down)).await;
        let mut record = seeded();
        record.jellyfin.url = Some(down.into());
        record.jellyfin.api_key = Some("test-key".into());
        record.jellyfin.rclone_mount_path = Some("/media".into());
        crate::settings::save(&f.store, &record).await.unwrap();
        let unreadable = before_setup(None).await;
        unreadable
            .store
            .set_ui_setting(crate::settings::SETTINGS_KEY, "not settings".into())
            .await
            .unwrap();
        for (what, f) in [("Jellyfin down", f), ("settings unreadable", unreadable)] {
            own(&f.store, MediaType::Movie, 1).await;
            put_draft(&f.store, &linked()).await;
            let before = f.store.raw_ui_setting_row(SETUP_DRAFT);
            let resp = f.ui.handle(post("/ui/setup/confirm", "revision=r1")).await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{what}");
            let body = body_text(resp).await;
            assert!(body.contains(SERVER_UNKNOWN), "{what}: {body}");
            assert!(!body.contains(SERVER_CHANGED), "{what}: {body}");
            assert_eq!(f.store.raw_ui_setting_row(SETUP_DRAFT), before, "{what}");
            assert_eq!(stored_draft(&f.store).await, linked(), "{what}");
            assert_eq!(f.store.setup_finished_at().await, None, "{what}");
            assert!(f.store.all_users().await.is_empty(), "{what}");
        }
    }

    /// Finding 2 of Task 10's review: a draft a save of the connections screen left marked, as a
    /// stop or a panic cut that save short, is finished by the next setup form once it holds the
    /// draft lock, before that form's own work, and stored. A GET takes no lock, so it shows the
    /// screen the draft will be on and writes nothing.
    #[tokio::test]
    async fn a_change_a_save_cut_short_is_finished_by_the_next_form_and_shown_by_a_get() {
        let f = before_setup(Some(&jellyfin_server("srv-a", "10.10.3").await.base)).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        own(&f.store, MediaType::Movie, 1).await;

        // Cut short while it switched the account: the library step comes again.
        let mut d = draft(vec![admin()]);
        d.rows.insert(title_key(&MediaType::Movie, 1), no_list());
        d.finished_submitted = true;
        d.changing = crate::setup::Changing {
            account: true,
            server: false,
        };
        put_draft(&f.store, &d).await;
        let before = f.store.raw_ui_setting_row(SETUP_DRAFT);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(4, "Existing library")), "{body}");
        assert_eq!(
            f.store.raw_ui_setting_row(SETUP_DRAFT),
            before,
            "a GET writes nothing"
        );
        // The finished titles screen's form, which the finished draft no longer reaches.
        let resp = f.ui.handle(post("/ui/setup/finished", "")).await;
        assert_eq!(location(&resp), "/ui/setup");
        let after = stored_draft(&f.store).await;
        assert_eq!(after.changing, crate::setup::Changing::default());
        assert!(after.rows.is_empty() && !after.finished_submitted);
        assert_eq!(after.step, SetupStep::Library);

        // Cut short while it changed the Jellyfin server: the links go, and the users step comes
        // again and says so.
        let mut d = sam_linked_on("srv-a");
        d.changing = crate::setup::Changing {
            account: false,
            server: true,
        };
        put_draft(&f.store, &d).await;
        let before = f.store.raw_ui_setting_row(SETUP_DRAFT);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(3, "Users")), "{body}");
        assert!(body.contains(UNLINKED), "{body}");
        assert_eq!(
            f.store.raw_ui_setting_row(SETUP_DRAFT),
            before,
            "a GET writes nothing"
        );
        let resp = f.ui.handle(post("/ui/setup/confirm", "revision=r1")).await;
        assert_eq!(location(&resp), "/ui/setup");
        let after = stored_draft(&f.store).await;
        assert_eq!(after.changing, crate::setup::Changing::default());
        assert!(after.users[0].jellyfin.is_none() && after.links_taken);
        assert_eq!(after.step, SetupStep::Users);
        assert_eq!(f.store.setup_finished_at().await, None);
    }

    /// Finding 6 of Task 10's review: the confirmation links to the connections and the settings
    /// screens, and each, sent again from there, leads back to the confirmation with nothing else in
    /// the draft changed.
    #[tokio::test]
    async fn the_confirmation_links_back_to_both_screens_and_each_leads_back_to_it() {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let _fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.finished_submitted = true;
        put_draft(&f.store, &d).await;
        let but_the_revision = |mut draft: SetupDraft| {
            draft.revision = String::new();
            draft
        };

        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(7, "Confirm")), "{body}");
        for path in [CONNECTIONS, SETTINGS] {
            assert!(
                body.contains(&format!(r#"href="{path}""#)),
                "{path}: {body}"
            );
        }
        for (path, form) in [
            (CONNECTIONS, connections_form(&seeded(), &[])),
            (SETTINGS, settings_form(&seeded(), &[])),
        ] {
            let body = body_text(f.ui.handle(get(path)).await).await;
            assert!(body.contains(&format!(r#"action="{path}""#)), "{body}");
            let resp = f.ui.handle(post(path, &form)).await;
            assert_eq!(led_to(resp).await, "/ui/setup", "{path}");
            let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
            assert!(body.contains(&current(7, "Confirm")), "{path}: {body}");
            assert_eq!(
                but_the_revision(stored_draft(&f.store).await),
                but_the_revision(d.clone()),
                "{path}"
            );
        }
    }

    /// Finding 7 of Task 10's review: while the settings are not yet accepted, the finished titles
    /// screen says on its button that it leads to the settings screen, and does.
    #[tokio::test]
    async fn the_finished_titles_screen_leads_to_the_settings_screen() {
        let (_jellyfin, f) = sam_finished_movie_1().await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let mut d = stored_draft(&f.store).await;
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("{}&action=next", table_as_drawn()),
        ))
        .await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(5, "Finished titles")), "{body}");
        assert!(body.contains(">Next: settings</button>"), "{body}");
        f.ui.handle(post("/ui/setup/finished", "")).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(6, "Settings")), "{body}");
        assert!(body.contains(r#"action="/ui/setup/settings""#), "{body}");
    }

    /// Rule 25: before the first read of the library is done, the library step says how far it
    /// has got, asks again by itself, and has no way to go on: its form is refused and changes
    /// nothing. Once the read is done it shows the table as before.
    #[tokio::test]
    async fn before_the_first_read_the_library_step_says_how_far_it_has_got_and_cannot_be_passed() {
        let f = before_setup(None).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        f.app.first_scan.done.store(false, Ordering::SeqCst);
        f.app.first_scan.checked.store(342, Ordering::SeqCst);
        f.app.first_scan.total.store(1210, Ordering::SeqCst);

        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["refresh"].to_str().unwrap(),
            READING_REFRESH_SECS.to_string()
        );
        let body = body_text(resp).await;
        // B-M8 of the final review: the count is of the torrents tried, identified or not, so the
        // sentence says "checked".
        assert!(
            body.contains("The library is being read for the first time: 342 of 1,210 checked."),
            "{body}"
        );
        assert!(body.contains(READING_WAIT), "{body}");
        assert!(body.contains(&current(4, "Existing library")), "{body}");
        assert!(!body.contains(r#"action="/ui/setup/library""#), "{body}");
        let resp =
            f.ui.handle(post(
                "/ui/setup/library",
                &format!("row=m.1&on=m.1.{ADMIN}&action=next"),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(stored_draft(&f.store).await, d);
        for word in ["account", "torrent", "debrid", "cached"] {
            assert!(!body.to_lowercase().contains(word), "{word}: {body}");
        }
        assert_wording(&body);

        f.app.first_scan.done.store(true, Ordering::SeqCst);
        let resp = f.ui.handle(get("/ui/setup")).await;
        assert!(resp.headers().get("refresh").is_none());
        let body = body_text(resp).await;
        assert!(body.contains("1 title is already in the library"), "{body}");
        assert!(body.contains(r#"action="/ui/setup/library""#), "{body}");
    }

    /// Decision 4 of Task 10: while the provider cannot be read, the library step says so, rather
    /// than a count that never moves, and links back to the connections screen.
    #[tokio::test]
    async fn when_the_provider_cannot_be_read_the_library_step_says_so_and_links_to_the_connections(
    ) {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.step = SetupStep::Library;
        put_draft(&f.store, &d).await;
        f.app.first_scan.done.store(false, Ordering::SeqCst);
        f.app.first_scan.failed.store(true, Ordering::SeqCst);

        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(READ_FAILED), "{body}");
        assert_eq!(
            READ_FAILED,
            "The debrid service could not be read, so the library is not known yet. DMM tries \
             again at every scan, and this page looks again every few seconds."
        );
        assert_wording(&body);
        assert!(body.contains(r#"href="/ui/setup/connections""#), "{body}");
        assert!(!body.contains("being read for the first time"), "{body}");
        let body = body_text(f.ui.handle(get("/ui/setup/connections")).await).await;
        assert!(body.contains(r#"action="/ui/setup/connections""#), "{body}");
        assert!(body.contains(&current(2, "Connections")), "{body}");
    }

    /// The brief: once setup is finished, the connections and settings routes of setup redirect to
    /// My watchlist, as its other routes do, and change nothing (finding 16 of the follow-up).
    #[tokio::test]
    async fn after_setup_the_connections_and_settings_routes_lead_to_the_watchlist() {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        crate::tasks::test_support::finish_setup(&f.store).await;
        let before = f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        for req in [
            get("/ui/setup/connections"),
            get("/ui/setup/settings"),
            post(
                "/ui/setup/connections",
                &connections_form(&seeded(), &[("tmdb_api_key", "key-good")]),
            ),
            post(
                "/ui/setup/settings",
                &settings_form(&seeded(), &[("removal_delay_secs", "60")]),
            ),
        ] {
            let what = format!("{} {}", req.method(), req.uri());
            let resp = f.ui.handle(req).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{what}");
            assert_eq!(location(&resp), "/ui/watchlist", "{what}");
        }
        assert_eq!(
            f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            before
        );
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
    }
}
