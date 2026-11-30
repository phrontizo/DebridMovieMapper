//! First-start setup: six steps that need no session, and the confirmation that finishes setup.
//!
//! The steps are the admin, the other users, the stored Trakt lists (only when there are any), the
//! titles already in the library, the finished titles (only when the rule offers any), and the
//! confirmation. Until the confirmation, these pages write
//! the draft (`setup::SETUP_DRAFT`) and, with each watch reading they take, the title records of
//! the watched shows in the library (`titles::refresh_titles`); nothing else. A password is hashed
//! before the draft is written, and it is never stored, logged, echoed into a form or put in a
//! redirect. Every user id,
//! Trakt name, Jellyfin account and title a form names is checked against the draft, the stored Trakt
//! names, the list Jellyfin returns and the library, and an unknown one is dropped.

use super::{
    chosen_link, finished, form_error, jellyfin_field, jellyfin_users, message, user_error_message,
};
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
use tracing::warn;

/// How long the setup pages reuse one reading of the watch state.
pub(crate) const WATCH_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// The most users the draft holds.
const MAX_DRAFT_USERS: usize = 50;

/// The setup page, which shows the step the draft is on.
const SETUP: &str = "/ui/setup";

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

    /// Whether the draft has reached `step`, which must exist.
    fn reached(&self, step: SetupStep) -> bool {
        (step != SetupStep::Trakt || self.has_trakt()) && self.step() >= step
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
    let draft = SetupDraft {
        revision: random_hex(8),
        ..draft.clone()
    };
    let saved = match serde_json::to_string(&draft) {
        Ok(text) => ui.app.store.set_ui_setting(SETUP_DRAFT, text).await,
        Err(e) => Err(AppError::Task(format!(
            "the setup draft did not serialise: {e}"
        ))),
    };
    match saved {
        Ok(()) => redirect(SETUP),
        Err(e) => {
            warn!("The setup draft could not be stored: {e}");
            message(
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                "Not saved",
                html! { "This step was not saved. " a href=(SETUP) { "Try again." } },
            )
        }
    }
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
        if path != SETUP {
            return redirect(SETUP);
        }
        return match Setup::load(ui, config).await {
            Ok(s) => show(ui, &s, now).await,
            Err(e) => library_unreadable(&e),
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
    let _draft = ui.setup_draft.lock().await;
    // A confirmation may have finished setup while this form waited for the lock; a draft saved
    // now, holding a password hash, would never be read or removed.
    if ui.app.store.setup_finished_at().await.is_some() {
        return redirect("/ui/library");
    }
    let mut s = match Setup::load(ui, config).await {
        Ok(s) => s,
        Err(e) => return library_unreadable(&e),
    };
    match path.as_str() {
        "/ui/setup/admin" => post_admin(ui, s, &form).await,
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
            save(ui, &s.draft).await
        }
        "/ui/setup/trakt" => post_trakt(ui, s, &form).await,
        "/ui/setup/library" => post_library(ui, s, &form, now).await,
        "/ui/setup/finished" => post_finished(ui, s, &form, now).await,
        "/ui/setup/confirm" => post_confirm(ui, s, &form, now).await,
        "/ui/setup/back" => {
            let back = s.previous(s.step());
            if s.draft.users.is_empty() || back == s.draft.step {
                return redirect(SETUP);
            }
            s.draft.step = back;
            save(ui, &s.draft).await
        }
        _ => super::not_found(None),
    }
}

/// `GET /ui/setup`: the step the draft is on.
async fn show(ui: &UiService, s: &Setup, now: u64) -> Response<Body> {
    match s.step() {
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
    if !s.reached(SetupStep::Library) {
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

/// `POST /ui/setup/confirm`: finish setup from the library as it is now. A failed watch reading
/// writes nothing. Until the "Finished titles" screen is sent, a confirmation while it has anything
/// to offer goes back to it and writes nothing. After a confirmation that wrote, the jobs are
/// nudged, the held reading is dropped, and the admin is sent to the library, which asks them to
/// sign in.
async fn post_confirm(ui: &UiService, s: Setup, form: &Form, now: u64) -> Response<Body> {
    if !s.reached(SetupStep::Confirm) {
        return redirect(SETUP);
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

/// What a setup page shows, for the list of steps at its top: a step of the draft, or the
/// "Finished titles" screen. That screen is no `SetupStep`: the draft is at `Confirm` while it is
/// shown, and `SetupDraft::finished_submitted` says whether it was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Screen {
    Admin,
    Users,
    Trakt,
    Library,
    Finished,
    Confirm,
}

const STEPS: [(Screen, &str); 6] = [
    (Screen::Admin, "Admin"),
    (Screen::Users, "Users"),
    (Screen::Trakt, "Trakt lists"),
    (Screen::Library, "Existing library"),
    (Screen::Finished, "Finished titles"),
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
                button type="submit" { "Next: users" }
            }
        },
    )
}

/// The users step. `name` is the name typed into the add form, and `problem` why it was refused.
async fn users_page(
    ui: &UiService,
    s: &Setup,
    name: &str,
    problem: Option<String>,
) -> Response<Body> {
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

/// The library step: every title in the library, what is known about it, the lists it goes on
/// and "Keep forever".
async fn library_page(ui: &UiService, s: &Setup, now: u64) -> Response<Body> {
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
                button type="submit" { "Next: confirm" }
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
                "Nothing is written until you finish setup. Afterwards, sign in with the admin's "
                "name and password."
            }
            form method="post" action="/ui/setup/confirm" {
                input type="hidden" name="revision" value=(s.draft.revision);
                button type="submit" { "Finish setup" }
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
            r#"aria-current="step">4 Finished titles</li>"#,
            "<li>5 Confirm</li>",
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
            body.contains("<li class=\"done\">4 Finished titles ✓</li>"),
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
}
