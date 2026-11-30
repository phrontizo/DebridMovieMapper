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

use super::settings::{
    connection_outcome, group_fields, is_ticked, secrets_set, stored_values, test_stored,
    tick_name, ticks_to_draw, unusable, Connection, Group, Outcome, PendingChange, Place, Saver,
    SETUP_LIBRARY_BUSY, SETUP_SYNC_BUSY, TICK_NEEDED,
};
use super::{
    chosen_link, finished, form_error, jellyfin_field, jellyfin_users, message, user_error_message,
};
use crate::app_state::{AppState, SettingsNotChanged};
use crate::auth::{hash_password_limited, random_hex, MIN_PASSWORD_CHARS};
use crate::config::Config;
use crate::error::AppError;
use crate::settings::{
    advanced_from_form, debrid_from_form, jellyfin_from_form, library_from_form, quality_from_form,
    unticked, upgrades_from_form, DeletingSwitch, FieldError, JellyfinForm, Settings,
};
use crate::setup::{
    self, Changing, DraftUser, Known, LibraryRow, RowChoice, SetupDraft, SetupStep, SetupSummary,
    SetupWatch, SETUP_DRAFT,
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

/// Rule 26, on the connections screen.
pub(crate) const SETUP_OPEN: &str =
    "Until setup is finished, anyone who can reach this page can enter or change these connections.";

/// What the connections screen is for.
const CONNECTIONS_INTRO: &str = "The service reads the library from Real-Debrid or TorBox and \
     names each title through TMDB, so setup needs a token for the one and a key for the other. \
     Jellyfin is optional. A token or key the environment set says Set, and going on with nothing \
     typed tests it.";

/// Beside the provider's token when setup cannot go on without one.
pub(crate) const TOKEN_NEEDED: &str =
    "Choose a provider and type its token: setup cannot go on without one.";

/// Beside the TMDB key when setup cannot go on without one.
pub(crate) const TMDB_NEEDED: &str = "Type a TMDB key: setup cannot go on without one.";

/// On the library step while the first read runs, below how far it has got (rule 25).
const READING_WAIT: &str =
    "This page looks again every few seconds, and shows the titles once the read is done.";

/// On the library step while the provider cannot be read.
pub(crate) const READ_FAILED: &str = "The provider could not be read, so the library is not \
     known yet. The service tries again at every scan, and this page looks again every few \
     seconds.";

/// How often the waiting library step asks again, in seconds.
const READING_REFRESH_SECS: u32 = 5;

/// What the settings screen is.
const SETTINGS_INTRO: &str = "The service runs with these settings, each filled in from the \
     environment where a value was set there. After setup, the Settings page changes any of them.";

/// Rule 27, on the settings screen.
pub(crate) const SETTINGS_DEFAULTS: &str = "The upgrade engine and the removal of duplicates are \
     on. Going on from this screen says you have read what each of them deletes, as the sentences \
     below say.";

/// Rule 28, above the moved variables the environment sets.
pub(crate) const NO_LONGER_NEEDED: &str = "These environment variables are set, and the service \
     no longer needs them: the database keeps their settings now, and the Settings page changes \
     them. They can be taken out of the environment.";

/// On the users step after a change of the Jellyfin connection took the draft's links away.
pub(crate) const UNLINKED: &str = "The Jellyfin connection changed, so every link to a Jellyfin \
     account was taken away, and a user with no password of their own was taken out of setup. \
     Link the users again here.";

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
                settings_screen(ui, &s, StatusCode::OK, None).await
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
    let form = match read_form(req.into_body(), limit).await {
        Ok(form) => form,
        Err(e) => return form_error(e, None),
    };
    // Owned, so the connections screen's save can hand it to the task it runs in.
    let draft_lock = ui.setup_draft.clone().lock_owned().await;
    // A confirmation may have finished setup while this form waited for the lock; a draft saved
    // now, holding a password hash, would never be read or removed.
    if ui.app.store.setup_finished_at().await.is_some() {
        return redirect("/ui/library");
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
                return settings_screen(ui, s, StatusCode::OK, None).await;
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
/// to the library, which asks them to sign in.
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
            redirect("/ui/library")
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
            button.secondary type="submit" { "Back" }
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
            form.fields method="post" action="/ui/setup/admin" {
                label for="name" { "Name" }
                input #name type="text" name="name" value=(name) maxlength="40"
                    autocomplete="username" required autofocus;
                label for="password" { "Password" }
                input #password type="password" name="password" minlength=(MIN_PASSWORD_CHARS)
                    autocomplete="new-password" required;
                (jellyfin_field(&users, linked))
                button type="submit" {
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
                "Add everyone who will use the library. Each user needs a password of their own, "
                "a Jellyfin account, or both."
            }
            table.list {
                thead {
                    tr { th { "Name" } th { "Role" } th { "Own password" } th { "Jellyfin account" } th {} }
                }
                tbody {
                    @for (i, u) in s.draft.users.iter().enumerate() {
                        tr {
                            td { (u.name) }
                            td { @if u.role == Role::Admin { "Admin" } @else { "User" } }
                            td { @if u.password_hash.is_some() { "Set" } @else { "None" } }
                            td {
                                @match &u.jellyfin {
                                    Some((_, jf_name)) => (jf_name),
                                    None => span.dim { "Not linked" },
                                }
                            }
                            td {
                                @if i > 0 {
                                    form.inline method="post" action="/ui/setup/users/remove" {
                                        input type="hidden" name="id" value=(u.id);
                                        button.secondary type="submit" { "Remove" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            h3 { "Add a user" }
            (problem_line(problem.as_deref()))
            form.fields method="post" action="/ui/setup/users/add" {
                label for="name" { "Name" }
                input #name type="text" name="name" value=(name) maxlength="40" required;
                label for="role" { "Role" }
                select #role name="role" {
                    option value="user" { "User" }
                    option value="admin" { "Admin" }
                }
                label for="password" { "Password (optional with a Jellyfin account)" }
                input #password type="password" name="password" minlength=(MIN_PASSWORD_CHARS)
                    autocomplete="new-password";
                (jellyfin_field(&users, None))
                button type="submit" { "Add user" }
            }
            div.actions {
                (back_button())
                form.inline method="post" action="/ui/setup/users/done" {
                    button type="submit" { (next) }
                }
            }
        },
    )
}

/// "81 movies, 19 shows".
fn title_counts(movies: usize, shows: usize) -> String {
    let part = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    match (movies, shows) {
        (0, 0) => "No titles".into(),
        (m, 0) => part(m, "movie", "movies"),
        (0, s) => part(s, "show", "shows"),
        (m, s) => format!(
            "{}, {}",
            part(m, "movie", "movies"),
            part(s, "show", "shows")
        ),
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
                button type="submit" { "Next: existing library" }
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
        parts.push(count(s.movies_to_fetch, "movie", "movies"));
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
        format!("The service will start fetching {}.", parts.join(" and "))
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
            p { a href=(SETUP) { "Try again" } }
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

/// How far the first read of the library has got, in words.
fn reading_text(identified: usize, total: usize) -> String {
    if total == 0 {
        return "The library is being read for the first time.".to_string();
    }
    format!(
        "The library is being read for the first time: {} of {} identified.",
        thousands(identified.min(total)),
        thousands(total)
    )
}

/// The library step while the first read of the library is not done (rule 25): how far it has
/// got, or that the provider could not be read with a link to the connections screen, and no way
/// to go on. The page asks again by itself every [`READING_REFRESH_SECS`] seconds, through the
/// `Refresh` header, which a browser follows as it does a meta refresh.
fn library_waiting(ui: &UiService, s: &Setup) -> Response<Body> {
    let scan = &ui.app.first_scan;
    let (identified, total) = scan.progress();
    let mut resp = setup_page(
        StatusCode::OK,
        s,
        Screen::Library,
        html! {
            h2 { "Reading the library" }
            @if scan.has_failed() {
                p.problem role="alert" { (READ_FAILED) }
                p { a href=(CONNECTIONS) { "Check the connections." } }
            } @else {
                p role="status" { (reading_text(identified, total)) }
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
    let rows = match setup::library_rows(&ui.app.store, &s.draft, &watch).await {
        Ok(rows) => rows,
        Err(e) => return library_unreadable(&e),
    };
    let delay = s.config.watchlist.removal_delay_secs;
    let leaving = rows.iter().filter(|r| r.choice.lists.is_empty()).count();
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
            form method="post" action="/ui/setup/library" {
                div.actions {
                    button.secondary type="submit" name="action" value="mine" {
                        "Put everything with no list on mine"
                    }
                }
                div.scroll {
                    table.list {
                        thead {
                            tr {
                                th { "Title" }
                                th { "What we know" }
                                @for u in &s.draft.users { th { (u.name) } }
                                th { "Keep forever" }
                                th {}
                            }
                        }
                        tbody {
                            @for row in &rows {
                                @let key = title_value(&row.media_type, row.tmdb_id);
                                tr {
                                    td {
                                        input type="hidden" name="row" value=(key);
                                        (row.title)
                                        @if let Some(year) = &row.year { " · " (year) }
                                        @if row.media_type == MediaType::Movie { " · movie" } @else { " · show" }
                                    }
                                    td.dim { (known_text(s, row)) }
                                    @for u in &s.draft.users {
                                        td {
                                            input type="checkbox" name="on"
                                                value=(format!("{key}.{}", u.id))
                                                checked[row.choice.lists.contains(&u.id)]
                                                aria-label=(format!("On {}'s list", u.name));
                                        }
                                    }
                                    td {
                                        input type="checkbox" name="keep" value=(key)
                                            checked[row.choice.keep_forever]
                                            aria-label="Keep forever";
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
                button type="submit" name="action" value="next" { "Next" }
            }
            div.actions { (back_button()) }
        },
    )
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
            form method="post" action="/ui/setup/finished" {
                // Title pages are not open until setup is finished, so the titles are not linked.
                (finished::table(&rows, false))
                p.hint {
                    "Each title ticked goes on no list, and " (leaves_after(delay)) ". Until then "
                    "anyone can put it back from its page."
                }
                button type="submit" {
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
            form method="post" action="/ui/setup/confirm" {
                input type="hidden" name="revision" value=(s.draft.revision);
                button type="submit" { "Finish setup" }
            }
            div.actions { (back_button()) }
        },
    )
}

// ── the connections and the settings ─────────────────────────────────────────

/// Above a refused connections form.
const CONNECTIONS_REFUSED: &str = "Setup cannot go on yet. The message beside each marked \
     field, or above its group, says why. A connection that was not refused is saved.";

/// Above a refused settings form.
const SETTINGS_REFUSED: &str =
    "Nothing on this screen was saved. The message beside each marked field says why.";

/// The four groups of the settings screen, which are not connections.
const SETTINGS_GROUPS: [Group; 4] = [
    Group::Quality,
    Group::Library,
    Group::Upgrades,
    Group::Advanced,
];

/// Whether going on from the settings screen stands for `switch`'s tick (rule 27): the upgrade
/// engine's and the removal of duplicates', which are on by default.
fn stands_for_tick(switch: DeletingSwitch) -> bool {
    matches!(
        switch,
        DeletingSwitch::UpgradeEngine | DeletingSwitch::RemoveDuplicates
    )
}

/// What a refused form shows again: the form as sent, whose secrets are never drawn, the message
/// beside each field it names, and the sentence above each group that has one.
struct Problems<'a> {
    sent: &'a Form,
    errors: Vec<FieldError>,
    alerts: Vec<(Group, String)>,
}

/// The stored settings record; a database with none is an `AppError::SettingsRecord`, as a record
/// that cannot be read is.
async fn stored_record(store: &Store) -> Result<Settings, AppError> {
    crate::settings::load(store).await?.ok_or_else(|| {
        AppError::SettingsRecord("the database holds no settings record".to_string())
    })
}

/// The answer when the settings record cannot be read.
fn settings_unread(e: &AppError) -> Response<Body> {
    warn!("Setup could not read the settings: {e}");
    message(
        StatusCode::SERVICE_UNAVAILABLE,
        None,
        "Settings not read",
        html! { "The settings could not be read. " a href=(SETUP) { "Try again" } },
    )
}

/// The connections screen (rules 24 and 26): the provider and the release search, TMDB and
/// Jellyfin, each drawn as the Settings page draws it ([`group_fields`]) in one form, with the
/// sentences setup says ([`Place::Setup`]). A secret field is drawn empty and says whether one is
/// set; a stored connection no client could be built from says so above its group. With
/// `problems`, the form as it was sent and why it was refused.
async fn connections_screen(
    ui: &UiService,
    s: &Setup,
    status: StatusCode,
    problems: Option<&Problems<'_>>,
) -> Response<Body> {
    let stored = match stored_record(&ui.app.store).await {
        Ok(stored) => stored,
        Err(e) => return settings_unread(&e),
    };
    let shown = stored_values(&stored);
    let values = |name: &str| match problems {
        Some(p) => p.sent.get(name).map(str::to_string),
        None => shown.get(name).cloned(),
    };
    let set = secrets_set(&stored);
    let errors = problems.map_or(&[][..], |p| p.errors.as_slice());
    let next = match s.step() {
        SetupStep::Users => "Next: users",
        SetupStep::Trakt => "Next: Trakt lists",
        SetupStep::Library => "Next: existing library",
        SetupStep::Admin | SetupStep::Confirm => "Next",
    };
    setup_page(
        status,
        s,
        Screen::Connections,
        html! {
            h2 { "Connections" }
            p { (CONNECTIONS_INTRO) }
            p.caution { (SETUP_OPEN) }
            @if problems.is_some() {
                p.problem role="alert" { (CONNECTIONS_REFUSED) }
            }
            form method="post" action=(CONNECTIONS) {
                @for connection in Connection::ALL {
                    @let group = connection.group();
                    @let heading = format!("{}-heading", group.slug());
                    @let alert = problems.and_then(|p| p.alerts.iter().find(|(g, _)| *g == group));
                    section aria-labelledby=(heading) {
                        h3 id=(heading) { (group.heading()) }
                        @for caution in unusable(&ui.app.connections, group, &stored) {
                            p.caution { (caution) }
                        }
                        @if let Some((_, alert)) = alert {
                            p.problem role="alert" { (alert) }
                        }
                        (group_fields(group, &values, errors, &[], &set, Place::Setup))
                    }
                }
                button type="submit" { (next) }
            }
            div.actions { (back_button()) }
        },
    )
}

/// `POST /ui/setup/connections`. The whole save runs in a task of its own that holds the draft
/// lock (`draft_lock`), so a request dropped at any moment leaves a switch to another debrid
/// account or Jellyfin server and the draft's change for it both made or both not made
/// (decision 3 of Task 10).
async fn post_connections(
    ui: &UiService,
    s: Setup,
    form: Form,
    now: u64,
    draft_lock: tokio::sync::OwnedMutexGuard<()>,
) -> Response<Body> {
    if s.step() == SetupStep::Admin {
        return redirect(SETUP);
    }
    use tracing::instrument::WithSubscriber;
    let ui = ui.clone();
    // With the subscriber of the request, so what the save logs goes where the request's lines go.
    let work = tokio::spawn(
        async move {
            let _draft_lock = draft_lock;
            save_connections(&ui, s, &form, now).await
        }
        .with_current_subscriber(),
    );
    match work.await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::error!(
                "Setup's save of the connections stopped part-way ({})",
                if e.is_panic() {
                    "it panicked"
                } else {
                    "it was cancelled"
                }
            );
            message(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "Not saved",
                html! {
                    "The connections could not all be saved. " a href=(SETUP) { "Try again." }
                },
            )
        }
    }
}

/// A move [`connection_outcome`] handed back, made at once, since setup asks for no confirmation
/// (decision 3 of Task 10), as the outcome of the save. Another debrid account's token goes
/// through `account_move::start`, which before setup is finished brings nothing over. Another
/// Jellyfin server goes through `jellyfin_move::move_to_server`, which takes the Jellyfin gate for
/// writing and saves the record with the server's id; with no user in the store it links nobody
/// and notes no watch mark, so it is given no account of the new server. Either switch that finds
/// its gate busy past `account_move::SWITCH_BOUND` saves nothing and says so.
async fn make_move(app: &AppState, change: PendingChange, now: u64) -> Outcome {
    let busy = |sentence: &str| Outcome::Refused {
        status: StatusCode::SERVICE_UNAVAILABLE,
        errors: Vec::new(),
        alert: Some(sentence.to_string()),
    };
    match change {
        PendingChange::Account {
            debrid, account, ..
        } => match crate::account_move::start(app, debrid, account).await {
            Ok(()) => Outcome::Saved { cleared: false },
            Err(AppError::LibraryBusy) => busy(SETUP_LIBRARY_BUSY),
            Err(e) => Outcome::Failed(e),
        },
        PendingChange::Server {
            jellyfin, server, ..
        } => {
            use crate::jellyfin_move::{move_to_server, ServerMove};
            match move_to_server(app, jellyfin, server, Vec::new(), now).await {
                Ok(ServerMove::Moved(_) | ServerMove::Saved) => Outcome::Saved { cleared: false },
                Ok(ServerMove::Refused(sentence)) => Outcome::Refused {
                    status: StatusCode::BAD_REQUEST,
                    errors: Vec::new(),
                    alert: Some(sentence.to_string()),
                },
                Err(AppError::LibraryBusy) => busy(SETUP_SYNC_BUSY),
                Err(e) => Outcome::Failed(e),
            }
        }
    }
}

/// The connections screen's save, in the task [`post_connections`] runs it in. Each of the three
/// groups is saved as the Settings page saves it ([`connection_outcome`], by [`Saver::Setup`]),
/// over the record as it is stored when its turn comes, and a move is made at once
/// ([`make_move`]). A group refused saves nothing of its own; one that is not refused is saved.
///
/// The draft follows what was saved. After a switch to another debrid account
/// (`Connections::account_changes` moved), the answers about the old library go
/// (`SetupDraft::library_changed`). After a change to another Jellyfin server, or a clear, the
/// links go (`SetupDraft::jellyfin_changed`), and the users step says so until it is sent.
/// Before a group's save that may make either change, and before a move is made, the change is
/// marked in the draft and the draft stored as it is ([`changes_to_mark`],
/// `SetupDraft::changing`); the mark goes with the store that follows, so a save a stop or a panic
/// cuts short leaves it for the next start or the next setup form to finish
/// (`SetupDraft::finish_interrupted`). A draft whose content changed is stored with a fresh
/// revision; one that only carried a mark, because the change was not made, is stored as it was,
/// its revision included.
///
/// When nothing was refused, the provider token and the TMDB key that no save tested here are
/// tested once each, as typed ones are ([`test_stored`]), and going on then needs a provider and
/// a TMDB key the service can use (`Connections::ready`). Going on marks the screen sent and
/// accepted. The scan is woken (`AppState::scan_nudge`) when this request's save made the service
/// ready or switched the account, and not otherwise.
async fn save_connections(ui: &UiService, mut s: Setup, form: &Form, now: u64) -> Response<Body> {
    let app = &ui.app;
    let was_ready = app.connections.ready();
    let switches = app.connections.account_changes();
    let before = match stored_record(&app.store).await {
        Ok(record) => record,
        Err(e) => return settings_unread(&e),
    };
    let original = s.draft.clone();
    let mut problems = Problems {
        sent: form,
        errors: Vec::new(),
        alerts: Vec::new(),
    };
    let mut status = StatusCode::OK;
    let mut unlinked = false;
    // Whether a mark was stored, so the store at the end clears it.
    let mut marked = false;
    // The answer to give, once the draft is stored, when a read or a save failed.
    let mut failed: Option<Response<Body>> = None;
    for connection in Connection::ALL {
        let group = connection.group();
        let stored = match stored_record(&app.store).await {
            Ok(record) => record,
            Err(e) => {
                failed = Some(settings_unread(&e));
                break;
            }
        };
        let mark = changes_to_mark(connection, form, &stored);
        if mark != Changing::default() {
            s.draft.changing = mark;
            if let Err(e) = store_draft_as_is(&app.store, &s.draft).await {
                failed = Some(draft_not_stored(&e));
                break;
            }
            marked = true;
        }
        let accounts = app.connections.account_changes();
        let outcome = match connection_outcome(app, Saver::Setup, connection, form, &stored).await {
            Outcome::Move(change) => {
                let (mark, server) = match change.as_ref() {
                    PendingChange::Server { server, .. } => (
                        Changing {
                            account: false,
                            server: true,
                        },
                        Some(server.clone()),
                    ),
                    PendingChange::Account { .. } => (
                        Changing {
                            account: true,
                            server: false,
                        },
                        None,
                    ),
                };
                if s.draft.changing != mark {
                    s.draft.changing = mark;
                    if let Err(e) = store_draft_as_is(&app.store, &s.draft).await {
                        failed = Some(draft_not_stored(&e));
                        break;
                    }
                    marked = true;
                }
                let outcome = make_move(app, *change, now).await;
                if let (Outcome::Saved { .. }, Some(server)) = (&outcome, server) {
                    unlinked |= s.draft.jellyfin_changed(Some(server));
                }
                outcome
            }
            outcome => outcome,
        };
        if app.connections.account_changes() != accounts {
            s.draft.library_changed();
        }
        // The change is made or not made, and the draft follows it.
        s.draft.changing = Changing::default();
        match outcome {
            Outcome::Saved { cleared } => {
                info!("{} saved the {} settings", Saver::Setup.who(), group.slug());
                if cleared {
                    unlinked |= s.draft.jellyfin_changed(None);
                }
            }
            Outcome::Unchanged | Outcome::Move(_) => {}
            Outcome::Refused {
                status: refused,
                errors,
                alert,
            } => {
                status = status.max(refused);
                problems.errors.extend(errors);
                problems.alerts.extend(alert.map(|alert| (group, alert)));
            }
            Outcome::Failed(e) => {
                // Logged, and not shown, as the Settings page shows none.
                warn!("Setup could not save the {} settings: {e}", group.slug());
                failed = Some(message(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    None,
                    "Not saved",
                    html! {
                        "A connection could not be saved, and it was not changed. "
                        a href=(CONNECTIONS) { "Try again." }
                    },
                ));
                break;
            }
        }
    }
    let refused = |p: &Problems<'_>| !p.errors.is_empty() || !p.alerts.is_empty();
    let after = match &failed {
        Some(_) => None,
        None => match stored_record(&app.store).await {
            Ok(record) => Some(record),
            Err(e) => {
                failed = Some(settings_unread(&e));
                None
            }
        },
    };
    if let Some(after) = after.filter(|_| !refused(&problems)) {
        let untested = [
            (
                Connection::Debrid,
                before.debrid.connection() == after.debrid.connection(),
            ),
            (Connection::Tmdb, before.tmdb.api_key == after.tmdb.api_key),
        ];
        for (connection, untested) in untested {
            if !untested {
                continue;
            }
            if let Err(refusal) = test_stored(app, connection, &after).await {
                status = status.max(refusal.status);
                problems.errors.extend(refusal.errors);
                problems
                    .alerts
                    .extend(refusal.alert.map(|alert| (connection.group(), alert)));
            }
        }
        if !refused(&problems) && !app.connections.ready() {
            status = StatusCode::BAD_REQUEST;
            if app.connections.provider.get().is_none() {
                problems.errors.push(FieldError {
                    field: "token",
                    message: TOKEN_NEEDED.to_string(),
                });
            }
            if !app.tmdb_client.has_api_key() {
                problems.errors.push(FieldError {
                    field: "tmdb_api_key",
                    message: TMDB_NEEDED.to_string(),
                });
            }
        }
    }
    // A failure that broke off the loop leaves no change under way: a save or a move that failed
    // was not made.
    s.draft.changing = Changing::default();
    let going_on = failed.is_none() && !refused(&problems);
    if going_on {
        s.draft.connections_done = true;
    }
    // Stored whether or not the screen goes on: a switch made above changed what the draft holds,
    // and a mark stored above goes with this store.
    let stored = if s.draft != original {
        store_draft(&app.store, &s.draft).await
    } else if marked {
        store_draft_as_is(&app.store, &original).await
    } else {
        Ok(())
    };
    if let Err(e) = stored {
        return draft_not_stored(&e);
    }
    if unlinked {
        *ui.setup_watch.lock().await = None;
    }
    if let Some(answer) = failed {
        return answer;
    }
    if !going_on {
        return connections_screen(ui, &s, status, Some(&problems)).await;
    }
    let made_ready = !was_ready && app.connections.ready();
    if made_ready || app.connections.account_changes() != switches {
        app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
    }
    redirect(SETUP)
}

/// The changes the save of `connection`'s group from `form` may make that the draft must follow,
/// as the form functions read the form against the record `stored`, marked before the save
/// (finding 2 of Task 10's review): a provider and token other than the stored ones may switch
/// the account, inside the save when the library holds no copy (`account_move::save_over_empty_library`);
/// a clear of a Jellyfin connection takes the links away. A move the save hands back is marked
/// when it is handed back, before it is made. At worst a mark stands for a change the save did
/// not make, which only makes the admin pass a step again should the save be cut short.
fn changes_to_mark(connection: Connection, form: &Form, stored: &Settings) -> Changing {
    let get = |name: &str| form.get(name).map(str::to_string);
    match connection {
        Connection::Debrid => Changing {
            account: debrid_from_form(&get)
                .ok()
                .and_then(|parsed| parsed.apply(&stored.debrid).ok())
                .is_some_and(|new| {
                    new.connection().is_some() && new.connection() != stored.debrid.connection()
                }),
            server: false,
        },
        Connection::Tmdb => Changing::default(),
        Connection::Jellyfin => Changing {
            account: false,
            server: stored.jellyfin.connection().is_some()
                && jellyfin_from_form(&get) == Ok(JellyfinForm::Clear),
        },
    }
}

/// The settings screen (rules 27 and 28): the quality, library, upgrade and clean-up, and advanced
/// groups, drawn as the Settings page draws them ([`group_fields`]), in one form with one save,
/// with the sentence of each switch that deletes. The upgrade engine and the removal of
/// duplicates draw no tick, since going on stands for it; the resolution downgrade draws its tick
/// while it is off, as on the page. It ends with the moved variables the environment sets
/// (`AppState::env_moved`), by name. With `problems`, the form as it was sent and why it was
/// refused.
async fn settings_screen(
    ui: &UiService,
    s: &Setup,
    status: StatusCode,
    problems: Option<&Problems<'_>>,
) -> Response<Body> {
    let stored = match stored_record(&ui.app.store).await {
        Ok(stored) => stored,
        Err(e) => return settings_unread(&e),
    };
    let shown = stored_values(&stored);
    let values = |name: &str| match problems {
        Some(p) => p.sent.get(name).map(str::to_string),
        None => shown.get(name).cloned(),
    };
    let set = secrets_set(&stored);
    let errors = problems.map_or(&[][..], |p| p.errors.as_slice());
    let ticks: Vec<DeletingSwitch> = ticks_to_draw(&stored.upgrades, errors)
        .into_iter()
        .filter(|switch| !stands_for_tick(*switch))
        .collect();
    let env = &ui.app.env_moved;
    setup_page(
        status,
        s,
        Screen::Settings,
        html! {
            h2 { "Settings" }
            p { (SETTINGS_INTRO) }
            p { (SETTINGS_DEFAULTS) }
            @if problems.is_some() {
                p.problem role="alert" { (SETTINGS_REFUSED) }
            }
            form method="post" action=(SETTINGS) {
                @for group in SETTINGS_GROUPS {
                    @let heading = format!("{}-heading", group.slug());
                    section aria-labelledby=(heading) {
                        h3 id=(heading) { (group.heading()) }
                        (group_fields(group, &values, errors, &ticks, &set, Place::Setup))
                    }
                }
                button type="submit" { "Next: confirm" }
            }
            @if !env.is_empty() {
                section aria-labelledby="no-longer-needed" {
                    p id="no-longer-needed" { (NO_LONGER_NEEDED) }
                    ul {
                        @for name in env.iter() {
                            li { code { (name) } }
                        }
                    }
                }
            }
            div.actions { (back_button()) }
        },
    )
}

/// `POST /ui/setup/settings`: the four groups of the settings screen, read with the Settings
/// page's form functions and saved to the record in one save (`AppState::change_settings`), which
/// assigns those groups only. A value outside its limits refuses the form, and a switch that
/// deletes which the form turns on needs its tick (`settings::unticked`), except the two that
/// going on stands for. Either refusal saves nothing. Once saved, the screen is marked sent and
/// accepted. The setup gate holds back the upgrade pass, the removals and every fetch until the
/// confirmation, whatever the switches say.
async fn post_settings(ui: &UiService, mut s: Setup, form: &Form) -> Response<Body> {
    if !s.reached(SetupStep::Confirm) {
        return redirect(SETUP);
    }
    let get = |name: &str| form.get(name).map(str::to_string);
    let (quality, library, upgrades, advanced) = (
        quality_from_form(&get),
        library_from_form(&get),
        upgrades_from_form(&get),
        advanced_from_form(&get),
    );
    let refusal = |errors: Vec<FieldError>| Problems {
        sent: form,
        errors,
        alerts: Vec::new(),
    };
    let (Ok(quality), Ok(library), Ok(upgrades), Ok(advanced)) =
        (&quality, &library, &upgrades, &advanced)
    else {
        let errors: Vec<FieldError> =
            [quality.err(), library.err(), upgrades.err(), advanced.err()]
                .into_iter()
                .flatten()
                .flatten()
                .collect();
        return settings_screen(ui, &s, StatusCode::BAD_REQUEST, Some(&refusal(errors))).await;
    };
    let saved = ui
        .app
        .change_settings(|record| {
            let ticked = |switch| stands_for_tick(switch) || is_ticked(form.get(tick_name(switch)));
            let refused: Vec<FieldError> = unticked(&record.upgrades, upgrades, &ticked)
                .into_iter()
                .map(|switch| FieldError {
                    field: tick_name(switch),
                    message: TICK_NEEDED.to_string(),
                })
                .collect();
            if !refused.is_empty() {
                return Err(refused);
            }
            record.quality = quality.clone();
            record.library = library.clone();
            record.upgrades = upgrades.clone();
            record.advanced = advanced.clone();
            Ok(())
        })
        .await;
    match saved {
        Ok(()) => {
            info!("Setup saved the quality, library, upgrade and advanced settings");
            s.draft.settings_done = true;
            save(ui, &s.draft).await
        }
        Err(SettingsNotChanged::Refused(errors)) => {
            settings_screen(ui, &s, StatusCode::BAD_REQUEST, Some(&refusal(errors))).await
        }
        Err(SettingsNotChanged::Failed(e)) => {
            warn!("Setup could not save the settings: {e}");
            message(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "Settings not saved",
                html! {
                    "The settings could not be saved, and nothing was changed. "
                    a href=(SETTINGS) { "Try again." }
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::test_support::{admin, draft, own, tokens, user, ADMIN};
    use crate::setup::{RowChoice, SetupStep, SETUP_DRAFT};
    use crate::store::title_key;
    use crate::ui::http::MAX_FORM_BYTES;
    use crate::ui::test_support::*;
    use crate::vfs::MediaType;
    use hyper::StatusCode;

    fn no_list() -> RowChoice {
        RowChoice {
            lists: vec![],
            keep_forever: false,
        }
    }

    fn lists(ids: &[&str], keep_forever: bool) -> RowChoice {
        RowChoice {
            lists: ids.iter().map(|s| s.to_string()).collect(),
            keep_forever,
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
            r#"<form method="post" action="/ui/setup/finished">"#,
            r#"<input type="checkbox" name="title" value="m.1" checked"#,
            "Owned 1 (2001)",
            "<td>Movie</td>",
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
        assert_eq!(location(&resp), "/ui/library");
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
        assert_eq!(location(&resp), "/ui/library");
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
        assert_eq!(location(&resp), "/ui/library");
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
        assert_eq!(location(&resp), "/ui/library");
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
    use crate::ui::pages::settings::{
        stored_values, DEDUP_SENTENCE, DOWNGRADE_SENTENCE, SETUP_LIBRARY_BUSY, SETUP_SYNC_BUSY,
        TICK_NEEDED, UPGRADE_ENGINE_SENTENCE,
    };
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
    struct Fakes {
        provider: Loopback,
        tmdb: routes::Server,
    }

    impl Fakes {
        async fn start(f: &BeforeSetup, listed: &'static [&'static str]) -> Fakes {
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
        fn account_reads(&self) -> usize {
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
    async fn jellyfin_server(id: &'static str, version: &'static str) -> Loopback {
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
    fn seeded() -> Settings {
        let mut s = Settings::default();
        s.debrid.provider = Some("torbox".into());
        s.debrid.token = Some("tb".into());
        s.tmdb.api_key = Some("k".into());
        s
    }

    /// `record` with Jellyfin at `server` (the key `jf-key`, the folder `/media`), whose id `id`
    /// is recorded as its identity.
    fn with_jellyfin(mut record: Settings, server: &Loopback, id: &str) -> Settings {
        record.jellyfin.url = Some(server.base.clone());
        record.jellyfin.api_key = Some("jf-key".into());
        record.jellyfin.rclone_mount_path = Some("/media".into());
        record.identity.jellyfin_server = Some(id.into());
        record
    }

    /// The Jellyfin client the holder holds while the record names `server` with `key`.
    fn jellyfin_client(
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
    fn connections_form(record: &Settings, typed: &[(&str, &str)]) -> String {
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
    fn settings_form(record: &Settings, typed: &[(&str, &str)]) -> String {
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
    async fn at_connections(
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
    async fn record_of(store: &Store) -> Settings {
        crate::settings::load(store).await.unwrap().unwrap()
    }

    /// The block of the field named `name`: from the start of its field to the end of its message.
    fn field_block<'a>(body: &'a str, name: &str) -> &'a str {
        let at = body
            .find(&format!(r#"name="{name}""#))
            .unwrap_or_else(|| panic!("no field {name}: {body}"));
        let start = body[..at].rfind(r#"<div class="field"#).unwrap();
        let end = at + body[at..].find("</div>").unwrap();
        &body[start..end]
    }

    /// Where `resp` leads, failing with its status and page when it leads nowhere.
    async fn led_to(resp: hyper::Response<Body>) -> String {
        if resp.status() != StatusCode::SEE_OTHER {
            panic!("{}: {}", resp.status(), body_text(resp).await);
        }
        location(&resp).to_string()
    }

    /// Wait until `holds`, for at most ten seconds, failing as `what` past that.
    async fn until(what: &str, holds: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !holds() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// The marker of the current step in the list at the top.
    fn current(n: usize, label: &str) -> String {
        format!(r#"<li class="current" aria-current="step">{n} {label}</li>"#)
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

        let body = shown().await;
        assert!(body.contains(&current(1, "Admin")), "{body}");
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
        f.ui.handle(post("/ui/setup/users/done", "")).await;

        let body = shown().await;
        assert!(body.contains(&current(4, "Existing library")), "{body}");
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
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&body)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/library");
        assert!(f.store.setup_finished_at().await.is_some());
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
        assert_eq!(location(&resp), "/ui/library");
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

    /// The brief: with the connections the environment set, each secret field says "Set", and
    /// going on needs nothing typed; the stored token and key are then tested once each, with
    /// the requests a typed one gets, and nothing is saved. Jellyfin is optional.
    #[tokio::test]
    async fn with_the_environments_connections_going_on_needs_nothing_typed_and_tests_them_once() {
        let (f, fakes) = at_connections(&seeded(), &[]).await;
        let before = f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        for (field, state) in [
            ("token", "Set"),
            ("tmdb_api_key", "Set"),
            ("scraper_addon_url", "Not set"),
            ("jellyfin_api_key", "Not set"),
        ] {
            assert!(
                field_block(&body, field).contains(&format!(">{state}<")),
                "{field}: {body}"
            );
        }
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&seeded(), &[]),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(fakes.account_reads(), 1);
        assert_eq!(fakes.tmdb.hits("/authentication"), 1);
        assert!(stored_draft(&f.store).await.connections_done);
        assert_eq!(
            f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            before
        );
    }

    /// Decision 2 of Task 10: a stored token or key that its test refuses keeps the admin on the
    /// screen with the page's sentence beside its field, and one whose service cannot be reached
    /// keeps them there with the other sentence. Neither the stored value nor anything else is
    /// saved.
    #[tokio::test]
    async fn a_stored_token_or_key_that_fails_its_test_keeps_the_admin_on_the_screen() {
        let mut record = seeded();
        record.debrid.token = Some("tok-unkn0wn".into());
        record.tmdb.api_key = Some("key-unkn0wn".into());
        let (f, _fakes) = at_connections(&record, &[]).await;
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[]),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            field_block(&body, "token").contains("That token cannot be used with TorBox"),
            "{body}"
        );
        assert!(
            field_block(&body, "tmdb_api_key").contains("That key cannot be used with TMDB"),
            "{body}"
        );
        assert!(!body.contains("tok-unkn0wn") && !body.contains("key-unkn0wn"));
        assert!(!stored_draft(&f.store).await.connections_done);
        assert_eq!(record_of(&f.store).await, record);

        // Nothing listens on port 9.
        f.app
            .connections
            .send_to(Some("http://127.0.0.1:9"), Some("http://127.0.0.1:9"));
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[]),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains("TorBox could not be reached"), "{body}");
        assert!(body.contains("TMDB could not be reached"), "{body}");
        assert!(!stored_draft(&f.store).await.connections_done);
    }

    /// The brief: with no connection set, the service is not ready and going on is refused; a
    /// provider token and a TMDB key that pass their tests are saved to the record, the service
    /// is ready, and the scan starts. A TMDB key that makes the service ready on its own starts
    /// the scan too (decision 4).
    #[tokio::test]
    async fn with_no_connections_a_token_and_key_that_pass_are_saved_and_the_scan_starts() {
        let (f, fakes) = at_connections(&Settings::default(), &[]).await;
        f.app.connections.provider.set(None);
        f.app.tmdb_client.set_api_key(None);
        assert!(!f.app.connections.ready());
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        for field in ["token", "tmdb_api_key"] {
            assert!(field_block(&body, field).contains(">Not set<"), "{body}");
        }
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&Settings::default(), &[]),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(field_block(&body, "token").contains(TOKEN_NEEDED), "{body}");
        assert!(
            field_block(&body, "tmdb_api_key").contains(TMDB_NEEDED),
            "{body}"
        );
        assert!(!stored_draft(&f.store).await.connections_done);

        let scan = f.app.scan_nudge.subscribe();
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(
                    &Settings::default(),
                    &[
                        ("provider", "torbox"),
                        ("token", "tok-st0red"),
                        ("tmdb_api_key", "key-good"),
                    ],
                ),
            ))
            .await;
        assert_eq!(led_to(resp).await, "/ui/setup");
        let stored = record_of(&f.store).await;
        assert_eq!(stored.debrid.provider.as_deref(), Some("torbox"));
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-st0red"));
        assert_eq!(stored.tmdb.api_key.as_deref(), Some("key-good"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340001"));
        assert!(f.app.connections.ready());
        assert!(scan.has_changed().unwrap(), "the scan is woken");
        assert!(stored_draft(&f.store).await.connections_done);
        assert!(fakes.account_reads() >= 1);

        // A provider set from the environment and no TMDB key: the key alone makes the service
        // ready, and wakes the scan.
        let mut record = seeded();
        record.tmdb.api_key = None;
        let (f, _fakes) = at_connections(&record, &[]).await;
        f.app.tmdb_client.set_api_key(None);
        let scan = f.app.scan_nudge.subscribe();
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[("tmdb_api_key", "key-good")]),
            ))
            .await;
        assert_eq!(led_to(resp).await, "/ui/setup");
        assert!(f.app.connections.ready());
        assert!(scan.has_changed().unwrap(), "the scan is woken");
    }

    /// The brief: a typed token or key that fails its test saves nothing and keeps the admin on
    /// the screen, with the page's sentence beside the field.
    #[tokio::test]
    async fn a_typed_token_or_key_that_fails_its_test_saves_nothing() {
        let (f, _fakes) = at_connections(&seeded(), &[]).await;
        let before = f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        for (typed, field, sentence) in [
            (
                ("token", "tok-unkn0wn"),
                "token",
                "That token cannot be used with TorBox",
            ),
            (
                ("tmdb_api_key", "key-unkn0wn"),
                "tmdb_api_key",
                "That key cannot be used with TMDB",
            ),
        ] {
            let resp =
                f.ui.handle(post(
                    "/ui/setup/connections",
                    &connections_form(&seeded(), &[("provider", "torbox"), typed]),
                ))
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{field}");
            let body = body_text(resp).await;
            assert!(field_block(&body, field).contains(sentence), "{body}");
            assert!(!body.contains(typed.1), "{body}");
            assert_eq!(
                f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
                before
            );
            assert!(!stored_draft(&f.store).await.connections_done);
        }
    }

    /// Rule 26: the screen says that anyone who can reach it can enter these until setup is
    /// finished. Decision 2: a stored connection no client could be built from says so, as the
    /// Settings page does.
    #[tokio::test]
    async fn the_connections_screen_says_who_can_enter_them_and_which_cannot_be_used() {
        let (f, _fakes) = at_connections(&seeded(), &[]).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(SETUP_OPEN), "{body}");
        assert!(!body.contains(crate::ui::pages::settings::TOKEN_UNUSABLE));
        // A stored token no provider client could be built from leaves the holder empty.
        f.app.connections.provider.set(None);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains(crate::ui::pages::settings::TOKEN_UNUSABLE),
            "{body}"
        );
        let resp = f.ui.handle(get("/ui/setup/connections")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp).await.contains(SETUP_OPEN));
    }

    /// Decision 1 of Task 10: no user exists before setup is finished, so rule 17 does not apply
    /// and the save reads no user: a Jellyfin connection is saved while the users cannot even be
    /// read. Nobody is signed in, so the log line that names the user on the page says "Setup".
    #[tokio::test]
    async fn a_jellyfin_connection_saved_in_setup_reads_no_user_and_logs_setup() {
        let server = jellyfin_server("srv-a", "10.10.3").await;
        let (f, _fakes) = at_connections(&seeded(), &[]).await;
        f.store
            .make_ui_table_unreadable(crate::store::UiTable::Users);
        let (resp, logs) = crate::test_log::capture_async(
            tracing::Level::INFO,
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(
                    &seeded(),
                    &[
                        ("jellyfin_url", &server.base),
                        ("jellyfin_api_key", "jf-key"),
                        ("jellyfin_rclone_mount_path", "/media"),
                    ],
                ),
            )),
        )
        .await;
        assert_eq!(location(&resp), "/ui/setup");
        let stored = record_of(&f.store).await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(server.base.as_str()));
        assert_eq!(stored.identity.jellyfin_server.as_deref(), Some("srv-a"));
        assert!(logs.contains("Setup saved the jellyfin settings"), "{logs}");
        assert!(!logs.contains("User "), "{logs}");
        assert!(!logs.contains("srv-a"), "{logs}");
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
            assert_eq!(location(&resp), "/ui/library");
        })
        .await;
        holds_none("the log", &logs);
    }

    /// Every secret and id the tests of a switch and a move look for: the five stored secrets, the
    /// ones typed, and the account and server ids.
    const SECRETS: [&str; 13] = [
        "tok-st0red",
        "addon-st0red",
        "pr0xy-st0red",
        "tmdb-st0red",
        "jf-st0red",
        "tok-other",
        "addon-typ3d",
        "jf-typ3d",
        "7340001",
        "7340002",
        "srv-1d-a",
        "srv-1d-b",
        "srv-1d-z",
    ];

    /// Fail when `text`, what `what` gave, holds any of [`SECRETS`].
    fn holds_no_secret(what: &str, text: &str) {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{what}: {secret}: {text}");
        }
    }

    /// Fail when the answer `resp`, its body or the address it leads to, holds any of [`SECRETS`].
    async fn answer_holds_no_secret(what: &str, resp: hyper::Response<Body>) {
        if let Some(to) = resp.headers().get("location") {
            holds_no_secret(what, to.to_str().unwrap());
        }
        holds_no_secret(what, &body_text(resp).await);
    }

    /// A UI before setup at the confirmation, every screen sent, over a record that holds every
    /// stored secret and both ids: TorBox's `tok-st0red` of account 7340001, a release search
    /// address and a proxy, the TMDB key `tmdb-st0red`, and Jellyfin at `server` (`srv-1d-a`)
    /// under the key `jf-st0red`. The library holds a copy of movie 1, Sam is linked to `jf-sam` on
    /// `server`, and the provider's and TMDB's tests go to fakes.
    async fn holding_secrets(server: &Loopback) -> (BeforeSetup, Fakes, Settings) {
        let mut record = with_jellyfin(seeded(), server, "srv-1d-a");
        record.debrid.token = Some("tok-st0red".into());
        record.debrid.scraper_addon_url =
            Some("https://addon.example/torbox=addon-st0red/manifest.json".into());
        record.debrid.scraper_proxy_url = Some("http://user:pr0xy-st0red@proxy.lan:3128".into());
        record.tmdb.api_key = Some("tmdb-st0red".into());
        record.jellyfin.api_key = Some("jf-st0red".into());
        record.identity.debrid_account = Some("7340001".into());
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &record).await.unwrap();
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(server, "jf-st0red")));
        let fakes = Fakes::start(&f, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = sam_linked_on("srv-1d-a");
        d.revision = String::new();
        put_draft(&f.store, &d).await;
        (f, fakes, record)
    }

    /// The typed values that switch [`holding_secrets`]' library to account 7340002.
    const OTHER_ACCOUNT: [(&str, &str); 3] = [
        ("provider", "torbox"),
        ("token", "tok-other"),
        (
            "scraper_addon_url",
            "https://addon.example/torbox=addon-typ3d/manifest.json",
        ),
    ];

    /// Finding 4 of Task 10's review: neither a switch to another account, nor a move to another
    /// Jellyfin server, nor the users step after it, nor a confirmation refused because the links
    /// were made on another server, shows a secret or an id, and nothing `account_move` and
    /// `jellyfin_move` log while setup makes them holds one either.
    #[tokio::test]
    async fn no_response_or_log_line_of_a_switch_or_a_move_holds_a_secret() {
        let server = jellyfin_server("srv-1d-a", "10.10.3").await;
        let other = jellyfin_server("srv-1d-b", "10.10.3").await;
        let (f, _fakes, record) = holding_secrets(&server).await;
        let (_, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            // Links made on a server the record does not name.
            let mut d = stored_draft(&f.store).await;
            d.jellyfin_server = Some("srv-1d-z".into());
            put_draft(&f.store, &d).await;
            let resp = f.ui.handle(post("/ui/setup/confirm", "")).await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            answer_holds_no_secret("the confirmation refused", resp).await;

            // A switch to another account, Sam linked on the record's server again.
            put_draft(&f.store, &sam_linked_on("srv-1d-a")).await;
            let resp =
                f.ui.handle(post(
                    "/ui/setup/connections",
                    &connections_form(&record, &OTHER_ACCOUNT),
                ))
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            answer_holds_no_secret("the switch", resp).await;
            assert_eq!(
                record_of(&f.store).await.identity.debrid_account.as_deref(),
                Some("7340002")
            );
            answer_holds_no_secret(
                "the library after the switch",
                f.ui.handle(get("/ui/setup")).await,
            )
            .await;

            // A move to another Jellyfin server, and the users step that follows it.
            let switched = record_of(&f.store).await;
            let resp =
                f.ui.handle(post(
                    "/ui/setup/connections",
                    &connections_form(
                        &switched,
                        &[
                            ("jellyfin_url", &other.base),
                            ("jellyfin_api_key", "jf-typ3d"),
                        ],
                    ),
                ))
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            answer_holds_no_secret("the move", resp).await;
            assert_eq!(
                record_of(&f.store)
                    .await
                    .identity
                    .jellyfin_server
                    .as_deref(),
                Some("srv-1d-b")
            );
            let resp = f.ui.handle(get("/ui/setup")).await;
            let body = body_text(resp).await;
            assert!(body.contains(UNLINKED), "{body}");
            holds_no_secret("the users step after the move", &body);
        })
        .await;
        assert!(
            logs.contains("moved to another debrid account"),
            "account_move's lines are captured: {logs}"
        );
        assert!(
            logs.contains("moved to another Jellyfin server"),
            "jellyfin_move's lines are captured: {logs}"
        );
        holds_no_secret("the log", &logs);
    }

    /// A switch to another account (`server_move` false) or a move to another Jellyfin server
    /// (true) over [`holding_secrets`] that finds its gate held past the bound: its 503 page and
    /// what is logged meanwhile hold no secret and no id. The clock is paused once the change
    /// waits, after the tests of what was typed.
    async fn a_busy_change_holds_no_secret(server_move: bool) {
        let server = jellyfin_server("srv-1d-a", "10.10.3").await;
        let other = jellyfin_server("srv-1d-b", "10.10.3").await;
        let (f, _fakes, record) = holding_secrets(&server).await;
        let gate = if server_move {
            f.app.jellyfin_gate.clone()
        } else {
            f.app.run_gate.clone()
        };
        let form = if server_move {
            connections_form(
                &record,
                &[
                    ("jellyfin_url", &other.base),
                    ("jellyfin_api_key", "jf-typ3d"),
                ],
            )
        } else {
            connections_form(&record, &OTHER_ACCOUNT)
        };
        let held = gate.run().await;
        let ((resp, ()), logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            let sent = f.ui.handle(post("/ui/setup/connections", &form));
            let pause = async {
                until("the change waits", || gate.switch_waiting()).await;
                tokio::time::pause();
            };
            tokio::join!(sent, pause)
        })
        .await;
        drop(held);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        let sentence = if server_move {
            SETUP_SYNC_BUSY
        } else {
            SETUP_LIBRARY_BUSY
        };
        assert!(body.contains(sentence), "{body}");
        holds_no_secret("the busy page", &body);
        assert!(logs.contains("busy for 45s"), "the wait is logged: {logs}");
        holds_no_secret("the log", &logs);
    }

    /// Finding 4 of Task 10's review: the busy page of a switch to another account.
    #[tokio::test]
    async fn the_busy_page_of_a_switch_holds_no_secret() {
        a_busy_change_holds_no_secret(false).await;
    }

    /// Finding 4 of Task 10's review: the busy page of a move to another Jellyfin server.
    #[tokio::test]
    async fn the_busy_page_of_a_move_holds_no_secret() {
        a_busy_change_holds_no_secret(true).await;
    }

    /// Decision 7 of Task 10: changing only a field that decides where a request goes, with every
    /// secret field blank, sends no stored secret to the new place. A new Jellyfin address needs
    /// the key typed again, and the new server gets no request; a new release search address is
    /// checked for form only and searches with no stored token; a new proxy needs a stored
    /// address that is not https typed again; and another provider needs its token typed.
    #[tokio::test]
    async fn changing_only_where_a_request_goes_sends_no_stored_secret_there() {
        let old = jellyfin_server("srv-a", "10.10.3").await;
        let new = jellyfin_server("srv-b", "10.10.3").await;
        let mut record = with_jellyfin(seeded(), &old, "srv-a");
        record.debrid.token = Some("tok-st0red".into());
        record.debrid.scraper_addon_url =
            Some("http://addon.lan/torbox=tok-st0red/manifest.json".into());
        let (f, fakes) = at_connections(&record, &[]).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(&old, "jf-key")));
        let before = f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        let refused = |field: &'static str| {
            move |body: &str| {
                assert!(
                    field_block(body, field).contains(r#"class="problem""#),
                    "{field}: {body}"
                );
            }
        };

        // Jellyfin's address alone.
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[("jellyfin_url", &new.base)]),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        refused("jellyfin_api_key")(&body_text(resp).await);
        assert!(
            new.requests.lock().unwrap().is_empty(),
            "the new address is never asked"
        );

        // The proxy alone, while the stored address is an http one.
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[("scraper_proxy_url", &new.base)]),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        refused("scraper_addon_url")(&body_text(resp).await);
        assert!(
            new.requests.lock().unwrap().is_empty(),
            "the proxy is never used"
        );

        // The provider alone.
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[("provider", "realdebrid")]),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        refused("token")(&body_text(resp).await);
        assert_eq!(
            f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            before
        );
        let carried = || {
            fakes
                .provider
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.contains("tok-st0red"))
                .count()
        };
        assert_eq!(carried(), 0, "a refused form tests nothing");

        // The release search address alone: saved with no request to it, and its searches go to
        // the address as typed, which holds no stored token.
        let address = format!("{}/manifest.json", new.base);
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&record, &[("scraper_addon_url", &address)]),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(
            record_of(&f.store)
                .await
                .debrid
                .scraper_addon_url
                .as_deref(),
            Some(address.as_str())
        );
        assert!(new.requests.lock().unwrap().is_empty());
        assert_eq!(
            carried(),
            1,
            "the stored token is tested once, at its own provider"
        );
        let base = f.app.scraper.base_url().unwrap();
        assert_eq!(base, new.base);
        assert!(!base.contains("tok-st0red"));
    }

    /// Decision 3 of Task 10: a token for another account, typed after the library was read, is
    /// saved through `account_move::start` with no confirmation: everything the store held of the
    /// old account goes and nothing is noted to bring over, the first read starts again, and the
    /// draft's answers about the old library go, so the library step comes again. The switch and
    /// the draft's change are made together: a request dropped while the switch waits for the
    /// library leaves both made once the library is free.
    #[tokio::test]
    async fn a_token_for_another_account_moves_the_library_and_the_library_step_comes_again() {
        let mut record = seeded();
        record.identity.debrid_account = Some("7340001".into());
        let (f, _fakes) = at_connections(&record, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let mut d = draft(vec![admin()]);
        d.rows.insert(title_key(&MediaType::Movie, 1), no_list());
        d.finished_submitted = true;
        put_draft(&f.store, &d).await;

        // A scan tick holds the library while the form is sent, and the request is dropped
        // while the switch waits for it.
        let run = f.app.run_gate.run().await;
        let request = {
            let ui = f.ui.clone();
            let form = connections_form(&record, &[("provider", "torbox"), ("token", "tok-other")]);
            tokio::spawn(async move { ui.handle(post("/ui/setup/connections", &form)).await })
        };
        until("the switch waits for the library", || {
            f.app.run_gate.switch_waiting()
        })
        .await;
        assert!(
            stored_draft(&f.store).await.changing.account,
            "the switch is marked in the draft before it is made"
        );
        request.abort();
        let _ = request.await;
        drop(run);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !stored_draft(&f.store).await.rows.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the draft's change is made with the switch");

        let stored = record_of(&f.store).await;
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-other"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340002"));
        assert!(
            !f.store.has_owned().await.unwrap(),
            "the old copy is forgotten"
        );
        let noted = crate::account_move::load_state(&f.store).await.unwrap();
        assert!(
            noted.is_none_or(|state| state.waiting.is_empty()),
            "nothing is brought over"
        );
        assert!(!f.app.first_scan.is_done(), "the first read starts again");
        let after = stored_draft(&f.store).await;
        assert_eq!(after.step, SetupStep::Library);
        assert!(after.rows.is_empty() && !after.finished_submitted);
        assert!(after.connections_done);
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(
            body.contains("The library is being read for the first time"),
            "{body}"
        );
    }

    /// Decision 3 of Task 10: a token for another account that finds the library busy for longer
    /// than the bound saves nothing: the record, the library and the draft are as they were, and
    /// the admin stays on the connections screen with a sentence that says so. The clock is paused
    /// once the switch waits, after the test of the token.
    #[tokio::test]
    async fn a_token_for_another_account_that_finds_the_library_busy_saves_nothing() {
        let mut record = seeded();
        record.identity.debrid_account = Some("7340001".into());
        let (f, _fakes) = at_connections(&record, &[]).await;
        own(&f.store, MediaType::Movie, 1).await;
        let d = stored_draft(&f.store).await;
        let before = f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);

        let run = f.app.run_gate.run().await;
        let form = connections_form(&record, &[("provider", "torbox"), ("token", "tok-other")]);
        let sent = f.ui.handle(post("/ui/setup/connections", &form));
        let pause = async {
            until("the switch waits for the library", || {
                f.app.run_gate.switch_waiting()
            })
            .await;
            tokio::time::pause();
        };
        let (resp, ()) = tokio::join!(sent, pause);
        drop(run);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains(SETUP_LIBRARY_BUSY), "{body}");
        assert!(body.contains(r#"action="/ui/setup/connections""#), "{body}");
        assert_eq!(
            f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            before
        );
        assert!(f.store.has_owned().await.unwrap());
        assert_eq!(stored_draft(&f.store).await, d);
        assert_eq!(f.app.connections.account_changes(), 0);
    }

    /// Decision 3 of Task 10: another Jellyfin server, typed after the users step, is saved through
    /// the move with no confirmation, even one older than Jellyfin 10.9. Every link the draft held
    /// was to the old server, so every link goes, a user who had no password of their own goes with
    /// theirs, and the admin passes the users step again. Setup sends either server nothing but GET
    /// requests and notes no watch mark as still to be written: once the users are linked on the
    /// new server and setup is finished, no stored mark waits to be written.
    #[tokio::test]
    async fn another_jellyfin_server_is_saved_and_the_users_step_comes_again() {
        let old = jellyfin_server("srv-a", "10.10.3").await;
        let new = jellyfin_server("srv-b", "10.8.13").await;
        let record = with_jellyfin(seeded(), &old, "srv-a");
        let (f, _fakes) = at_connections(&record, &[]).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(&old, "jf-key")));
        own(&f.store, MediaType::Movie, 1).await;
        let jo = "b1b1b1b1b1b1b1b1";
        let kim = "c2c2c2c2c2c2c2c2";
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let mut jo_user = user(jo, "Jo");
        jo_user.password_hash = None;
        jo_user.jellyfin = Some(("jf-jo".into(), "jo".into()));
        let mut d = draft(vec![sam, jo_user, user(kim, "Kim")]);
        d.rows
            .insert(title_key(&MediaType::Movie, 1), lists(&[jo], false));
        d.finished_submitted = true;
        d.jellyfin_server = Some("srv-a".into());
        put_draft(&f.store, &d).await;

        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(
                    &record,
                    &[("jellyfin_url", &new.base), ("jellyfin_api_key", "jf-new")],
                ),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let stored = record_of(&f.store).await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(new.base.as_str()));
        assert_eq!(stored.identity.jellyfin_server.as_deref(), Some("srv-b"));
        let after = stored_draft(&f.store).await;
        let names: Vec<&str> = after.users.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["Sam", "Kim"], "Jo had no password of their own");
        assert!(after.users.iter().all(|u| u.jellyfin.is_none()));
        assert!(
            after.rows.is_empty(),
            "the row only Jo was on goes back to its suggestion"
        );
        assert_eq!(after.step, SetupStep::Users);
        assert!(!after.finished_submitted);
        assert_eq!(after.jellyfin_server.as_deref(), Some("srv-b"));
        let body = body_text(f.ui.handle(get(location(&resp))).await).await;
        assert!(body.contains(&current(3, "Users")), "{body}");
        assert!(body.contains(UNLINKED), "{body}");

        // Sam is linked again on the new server, and setup is finished.
        f.ui.handle(post("/ui/setup/back", "")).await;
        f.ui.handle(post(
            "/ui/setup/admin",
            "name=Sam&password=password1&jellyfin=jf-sam",
        ))
        .await;
        assert_eq!(
            stored_draft(&f.store).await.jellyfin_server.as_deref(),
            Some("srv-b")
        );
        f.ui.handle(post("/ui/setup/users/done", "")).await;
        let sam_id = stored_draft(&f.store).await.users[0].id.clone();
        f.ui.handle(post(
            "/ui/setup/library",
            &format!("row=m.1&on=m.1.{sam_id}&action=next"),
        ))
        .await;
        f.ui.handle(post("/ui/setup/finished", "")).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        let resp =
            f.ui.handle(post(
                "/ui/setup/confirm",
                &format!("revision={}", revision_on(&body)),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/library");
        let watch = f.store.all_watch().await;
        assert!(!watch.is_empty(), "Sam's play of movie 1 is stored");
        assert!(
            watch.iter().all(|(_, _, _, w)| w.unwritten.is_empty()),
            "no mark waits to be written: {watch:?}"
        );
        for server in [&old, &new] {
            for head in server.heads() {
                assert!(head.starts_with("GET "), "{head}");
            }
        }
    }

    /// Decision 3 of Task 10: a change to another Jellyfin server that finds the Jellyfin sync busy
    /// for longer than the bound saves nothing, and the admin stays on the connections screen with
    /// a sentence that says so.
    #[tokio::test]
    async fn another_jellyfin_server_that_finds_the_sync_busy_saves_nothing() {
        let old = jellyfin_server("srv-a", "10.10.3").await;
        let new = jellyfin_server("srv-b", "10.10.3").await;
        let record = with_jellyfin(seeded(), &old, "srv-a");
        let (f, _fakes) = at_connections(&record, &[]).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(&old, "jf-key")));
        let mut d = stored_draft(&f.store).await;
        d.users[0].jellyfin = Some(("jf-sam".into(), "sam".into()));
        d.jellyfin_server = Some("srv-a".into());
        put_draft(&f.store, &d).await;
        let before = f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);

        let sync = f.app.jellyfin_gate.run().await;
        let form = connections_form(
            &record,
            &[("jellyfin_url", &new.base), ("jellyfin_api_key", "jf-new")],
        );
        let sent = f.ui.handle(post("/ui/setup/connections", &form));
        let pause = async {
            until("the move waits for the sync", || {
                f.app.jellyfin_gate.switch_waiting()
            })
            .await;
            assert!(
                stored_draft(&f.store).await.changing.server,
                "the move is marked in the draft before it is made"
            );
            tokio::time::pause();
        };
        let (resp, ()) = tokio::join!(sent, pause);
        drop(sync);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains(SETUP_SYNC_BUSY), "{body}");
        assert_eq!(
            f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            before
        );
        assert_eq!(stored_draft(&f.store).await, d);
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
    fn sam_linked_on(server: &str) -> SetupDraft {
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
        assert_eq!(location(&resp), "/ui/library");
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

    /// Finding 5 of Task 10's review: the users step says that links were taken away the first
    /// time it is shown after a change of server took them, though the form that changed the
    /// server was refused for another group and the next one went on; once the users step is sent
    /// it says it no more.
    #[tokio::test]
    async fn the_users_step_says_links_were_taken_away_however_the_screen_went_on() {
        let old = jellyfin_server("srv-a", "10.10.3").await;
        let new = jellyfin_server("srv-b", "10.10.3").await;
        let record = with_jellyfin(seeded(), &old, "srv-a");
        let (f, _fakes) = at_connections(&record, &[]).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client(&old, "jf-key")));
        let mut d = stored_draft(&f.store).await;
        d.users[0].jellyfin = Some(("jf-sam".into(), "sam".into()));
        d.jellyfin_server = Some("srv-a".into());
        put_draft(&f.store, &d).await;

        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(
                    &record,
                    &[
                        ("jellyfin_url", &new.base),
                        ("jellyfin_api_key", "jf-new"),
                        ("tmdb_api_key", "key-unkn0wn"),
                    ],
                ),
            ))
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "the TMDB key is refused"
        );
        assert!(stored_draft(&f.store).await.users[0].jellyfin.is_none());
        let moved = record_of(&f.store).await;
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&moved, &[]),
            ))
            .await;
        assert_eq!(led_to(resp).await, "/ui/setup");
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(3, "Users")), "{body}");
        assert!(body.contains(UNLINKED), "{body}");

        f.ui.handle(post("/ui/setup/users/done", "")).await;
        f.ui.handle(post("/ui/setup/back", "")).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(&current(3, "Users")), "{body}");
        assert!(!body.contains(UNLINKED), "said once: {body}");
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

    /// Finding 7 of Task 10's review: going on from the connections screen wakes the scan only for
    /// a reason, the service made ready or the account switched; with nothing changed it wakes
    /// none, though the first read is not done.
    #[tokio::test]
    async fn going_on_with_nothing_changed_wakes_no_scan() {
        let (f, _fakes) = at_connections(&seeded(), &[]).await;
        f.app.first_scan.done.store(false, Ordering::SeqCst);
        let scan = f.app.scan_nudge.subscribe();
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(&seeded(), &[]),
            ))
            .await;
        assert_eq!(led_to(resp).await, "/ui/setup");
        assert!(!scan.has_changed().unwrap(), "nothing changed");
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
        f.app.first_scan.identified.store(342, Ordering::SeqCst);
        f.app.first_scan.total.store(1210, Ordering::SeqCst);

        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["refresh"].to_str().unwrap(),
            READING_REFRESH_SECS.to_string()
        );
        let body = body_text(resp).await;
        assert!(
            body.contains("The library is being read for the first time: 342 of 1,210 identified."),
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
        assert!(body.contains(r#"href="/ui/setup/connections""#), "{body}");
        assert!(!body.contains("being read for the first time"), "{body}");
        let body = body_text(f.ui.handle(get("/ui/setup/connections")).await).await;
        assert!(body.contains(r#"action="/ui/setup/connections""#), "{body}");
        assert!(body.contains(&current(2, "Connections")), "{body}");
    }

    /// Rules 27 and 9: the settings screen shows the four groups that are not connections, and
    /// with them the sentence of each switch that deletes. The upgrade engine and the removal of
    /// duplicates need no tick; the resolution downgrade, off, has its tick.
    #[tokio::test]
    async fn the_settings_screen_shows_the_four_groups_and_what_each_switch_that_deletes_deletes() {
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        d.finished_submitted = true;
        put_draft(&f.store, &d).await;

        let resp = f.ui.handle(get("/ui/setup")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        for heading in ["Quality", "Library", "Upgrades and clean-up", "Advanced"] {
            assert!(
                body.contains(&format!(">{heading}</h3>")),
                "{heading}: {body}"
            );
        }
        for sentence in [
            UPGRADE_ENGINE_SENTENCE,
            DEDUP_SENTENCE,
            DOWNGRADE_SENTENCE,
            SETTINGS_DEFAULTS,
        ] {
            assert!(body.contains(sentence), "{sentence}: {body}");
        }
        assert!(!body.contains(r#"name="upgrade_engine_read""#), "{body}");
        assert!(
            !body.contains(r#"name="dedup_remove_duplicates_read""#),
            "{body}"
        );
        assert!(
            body.contains(r#"name="allow_resolution_downgrade_read""#),
            "{body}"
        );
        assert!(!body.contains(r#"name="token""#), "no connection: {body}");
        assert_eq!(
            body.matches(r#"<form method="post" action="/ui/setup/settings">"#)
                .count(),
            1,
            "one form for the four groups"
        );
        let resp = f.ui.handle(get("/ui/setup/settings")).await;
        assert!(body_text(resp).await.contains(SETTINGS_DEFAULTS));
    }

    /// Rule 27 and decision 5 of Task 10: going on from the settings screen stands for the ticks of
    /// the upgrade engine and the removal of duplicates, whatever the record held before; the
    /// resolution downgrade needs its tick, as on the Settings page. The four groups are saved to
    /// the record in one save, and a value out of its limits saves nothing.
    #[tokio::test]
    async fn going_on_from_the_settings_screen_stands_for_the_ticks_of_the_two_defaults_that_are_on(
    ) {
        let mut record = seeded();
        record.upgrades.upgrade_interval_secs = 0;
        record.upgrades.dedup_remove_duplicates = false;
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &record).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        put_draft(&f.store, &d).await;

        let refused = |field: &'static str, sentence: &'static str| {
            move |body: &str| {
                assert!(field_block(body, field).contains(sentence), "{body}");
            }
        };
        for (typed, field, sentence) in [
            (
                vec![
                    ("allow_resolution_downgrade", "on"),
                    ("removal_delay_secs", "4567"),
                ],
                "allow_resolution_downgrade_read",
                TICK_NEEDED,
            ),
            (
                vec![("removal_delay_secs", "soon")],
                "removal_delay_secs",
                "",
            ),
        ] {
            let resp =
                f.ui.handle(post("/ui/setup/settings", &settings_form(&record, &typed)))
                    .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{field}");
            let body = body_text(resp).await;
            refused(field, sentence)(&body);
            assert!(
                field_block(&body, field).contains(r#"class="problem""#),
                "{body}"
            );
            assert_eq!(record_of(&f.store).await, record, "{field}");
            assert!(!stored_draft(&f.store).await.settings_done);
        }

        let resp =
            f.ui.handle(post(
                "/ui/setup/settings",
                &settings_form(
                    &record,
                    &[
                        ("upgrade_interval_secs", "21600"),
                        ("dedup_remove_duplicates", "on"),
                        ("allow_resolution_downgrade", "on"),
                        ("allow_resolution_downgrade_read", "on"),
                        ("removal_delay_secs", "4567"),
                    ],
                ),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        let stored = record_of(&f.store).await;
        assert_eq!(stored.upgrades.upgrade_interval_secs, 21600);
        assert!(stored.upgrades.dedup_remove_duplicates);
        assert!(stored.upgrades.allow_resolution_downgrade);
        assert_eq!(stored.library.removal_delay_secs, 4567);
        assert_eq!(stored.debrid, record.debrid, "no connection is touched");
        assert!(stored_draft(&f.store).await.settings_done);
        assert_eq!(f.app.config.get().watchlist.removal_delay_secs, 4567);
    }

    /// Rule 28: the settings screen ends with the moved variables the environment sets, by name,
    /// saying they are no longer needed; with none set it shows no list.
    #[tokio::test]
    async fn the_settings_screen_ends_with_the_moved_variables_the_environment_sets() {
        let mut f = before_setup(None).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(!body.contains(NO_LONGER_NEEDED), "{body}");

        f.app.env_moved = Arc::from(["TMDB_API_KEY", "MAX_RESOLUTION"]);
        f.ui = UiService::new(f.app.clone());
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        let list = body.find(NO_LONGER_NEEDED).expect("the list");
        assert!(list > body.find(">Advanced</h3>").unwrap(), "{body}");
        let rest = &body[list..];
        for name in ["TMDB_API_KEY", "MAX_RESOLUTION"] {
            assert!(
                rest.contains(&format!("<li><code>{name}</code></li>")),
                "{body}"
            );
        }
    }

    /// The brief: once setup is finished, the connections and settings routes of setup redirect to
    /// the library, as its other routes do, and change nothing.
    #[tokio::test]
    async fn after_setup_the_connections_and_settings_routes_lead_to_the_library() {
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
            assert_eq!(location(&resp), "/ui/library", "{what}");
        }
        assert_eq!(
            f.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            before
        );
        assert_eq!(f.store.ui_setting(SETUP_DRAFT).await, None);
    }

    /// Run the scan loop over `app` until `done` holds, then stop it.
    async fn scan_until(app: &AppState, what: &str, done: impl Fn() -> bool) {
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let scan = tokio::spawn(crate::tasks::run_scan_loop(app.clone(), shutdown));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
        stop.send(true).unwrap();
        let _ = scan.await;
    }

    /// The setup gate holds whatever the settings screen turns on. With the connections ready and
    /// the upgrade engine, the removal of duplicates and the resolution downgrade turned on through
    /// the screen: the upgrade pass lists nothing; a reconcile run, whose one list holds a film the
    /// library lacks, fetches nothing, puts nothing on a list and sets no leaving time; and a scan
    /// tick over two identified copies of one film adds nothing and deletes neither copy nor its
    /// record. Once setup is finished, the next tick deletes the worse copy, so the gate is what
    /// held it back.
    #[tokio::test]
    async fn the_setup_gate_holds_whatever_the_settings_screen_turns_on() {
        use crate::provider::MockProvider;
        use crate::rd_client::{Torrent, TorrentFile, TorrentInfo};
        use crate::setup::test_support::{mirror, owned};
        let store = Store::in_memory();
        // Two copies of film 1, at 1080p and at 720p, each identified as it and owned.
        let mut files = HashMap::new();
        let mut torrents = Vec::new();
        for (n, resolution) in [(1u32, 1080u16), (2, 720)] {
            let (id, hash) = (format!("t{n}"), format!("h{n}"));
            let mut rec = owned(MediaType::Movie, 1, mirror());
            rec.quality = Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 6_000,
                resolution,
                score: 1,
                unverified: false,
            });
            store
                .put_authoritative(hash.clone(), rec.request.metadata.clone())
                .await
                .unwrap();
            store.put_owned(hash.clone(), rec).await.unwrap();
            let file = format!("Owned.1.2001.{resolution}p.BluRay.mkv");
            files.insert(
                id.clone(),
                TorrentInfo {
                    id: id.clone(),
                    hash: hash.clone(),
                    filename: file.clone(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 1,
                        path: format!("/{file}"),
                        bytes: 4_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                },
            );
            torrents.push(Torrent {
                id,
                hash,
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        // A user lists film 10, which the library lacks.
        crate::tasks::test_support::list(
            &store,
            "u1",
            MediaType::Movie,
            10,
            crate::watchlist::EntryOrigin::Ui,
            5,
        )
        .await;
        let entries = store.all_list_entries().await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn crate::provider::DebridProvider> = Arc::new(MockProvider {
            torrents,
            torrent_info_by_id: files,
            deleted: deleted.clone(),
            added: added.clone(),
            get_torrents_calls: listings.clone(),
            ..Default::default()
        });
        let app =
            crate::tasks::test_support::app_before_setup(store.clone(), provider, None, false)
                .await;
        let scraper = Arc::new(crate::scraper::MockScraper::default());
        app.connections.scraper.set(Some(scraper.clone()));
        assert!(app.connections.ready());
        let ui = UiService::new(app.clone());
        crate::settings::save(&store, &seeded()).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        put_draft(&store, &d).await;
        let resp = ui
            .handle(post(
                "/ui/setup/settings",
                &settings_form(
                    &seeded(),
                    &[
                        ("upgrade_interval_secs", "3600"),
                        ("dedup_remove_duplicates", "on"),
                        ("allow_resolution_downgrade", "on"),
                        ("allow_resolution_downgrade_read", "on"),
                    ],
                ),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        let config = app.config.get();
        assert!(config.upgrade.enabled() && config.dedup_remove_duplicates);
        assert!(config.allow_resolution_downgrade);

        crate::upgrade::run_upgrade_once(&app).await;
        assert_eq!(
            listings.load(Ordering::SeqCst),
            0,
            "the upgrade pass lists nothing"
        );

        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let namer = crate::scheduler::TitleNamer::new(shutdown);
        crate::scheduler::reconcile_job(&app, &namer, crate::now_unix_secs()).await;
        assert_eq!(scraper.call_count(), 0, "the reconcile run fetches nothing");
        assert_eq!(store.all_list_entries().await, entries, "nothing on a list");
        assert!(store.all_leaving().await.is_empty(), "no leaving time");

        scan_until(&app, "a scan tick ran", || app.first_scan.is_done()).await;
        assert!(
            added.lock().unwrap().is_empty(),
            "no add reaches the provider"
        );
        assert!(deleted.lock().unwrap().is_empty(), "no copy is deleted");
        for hash in ["h1", "h2"] {
            assert!(store.get_owned(hash.into()).await.is_some(), "{hash}");
        }
        assert_eq!(scraper.call_count(), 0, "the scan fetches nothing");
        assert_eq!(store.all_list_entries().await, entries);
        assert!(store.all_leaving().await.is_empty());
        assert_eq!(store.setup_finished_at().await, None);
        assert!(stored_draft(&store).await.settings_done);

        crate::tasks::test_support::finish_setup(&store).await;
        scan_until(&app, "the worse copy is deleted after setup", || {
            deleted.lock().unwrap().contains(&"t2".to_string())
        })
        .await;
        assert!(store.get_owned("h2".into()).await.is_none());
        assert!(store.get_owned("h1".into()).await.is_some());
    }
}
