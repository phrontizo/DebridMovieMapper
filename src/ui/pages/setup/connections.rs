//! Setup's connections and settings screens (rules 24 to 28 of the settings design): how each is
//! drawn, and their saves, which use the Settings page's form functions, tests and saves. The
//! routes, the draft and the rest of setup are the parent's.

use super::{
    back_button, draft_not_stored, held_offer, next_at_confirm, save, setup_page, store_draft,
    store_draft_as_is, Screen, Setup, CONNECTIONS, SETTINGS, SETUP,
};
use crate::app_state::{AppState, SettingsNotChanged};
use crate::error::AppError;
use crate::points::{kind_words, AKind, Points, Resolution};
use crate::settings::{
    advanced_from_form, debrid_from_form, either, jellyfin_from_form, library_from_form,
    quality_from_form, upgrades_from_form, DeletingSwitch, FieldError, JellyfinForm, Settings,
};
use crate::setup::{Changing, SetupStep};
use crate::store::Store;
use crate::ui::http::{redirect, Form};
use crate::ui::pages::message;
use crate::ui::pages::settings::{
    carries_no_fingerprint, connection_outcome, drawn_field, drawn_stale, group_fields, is_ticked,
    secrets_set, stored_values, test_stored, unusable, Connection, Group, GroupRefusal, Outcome,
    PendingChange, Place, Saver, SETUP_LIBRARY_BUSY, SETUP_SYNC_BUSY, STALE_FORM, UNMARKED_FORM,
};
use crate::ui::UiService;
use dav_server::body::Body;
use hyper::{Response, StatusCode};
use maud::html;
use tracing::{info, warn};

/// Rule 26, on the connections screen.
pub(crate) const SETUP_OPEN: &str =
    "Until setup is finished, anyone who can reach this page can enter or change these connections.";

/// What the connections screen is for.
/// It names the two connections going on tests (`test_stored`): the token and the TMDB key.
const CONNECTIONS_INTRO: &str = "DMM reads the library from Real-Debrid or TorBox and names each \
     title through TMDB, so setup needs a token for the one and a key for the other. Jellyfin is \
     optional. If the environment set the debrid service's token or the TMDB key, its field says \
     Set. Leave it empty to test the one that is set.";

/// Beside the debrid service's token when setup cannot go on without one.
pub(crate) const TOKEN_NEEDED: &str =
    "Choose a debrid service and type its token: setup cannot go on without one.";

/// Beside the TMDB key when setup cannot go on without one.
pub(crate) const TMDB_NEEDED: &str = "Type a TMDB key: setup cannot go on without one.";

/// What the settings screen is.
const SETTINGS_INTRO: &str = "DMM runs with these settings. Each was filled in from the \
     environment where the environment set a value. After setup, the Settings page can change any \
     of them.";

/// Rule 27, on the settings screen, while both switches are on.
pub(crate) const SETTINGS_DEFAULTS: &str = "The upgrade engine and the removal of duplicates are \
     on. Going on means you have read what each of them deletes, which the sentences below say.";

/// Rule 27 on the settings screen, said of the two switches going on stands for as the screen draws
/// them from `values`, the lookup their fields are drawn from: the record's on a first draw, the
/// form's when a refused form is drawn again. The upgrade engine counts as on unless
/// `upgrades_from_form` reads its interval as off, and the removal of duplicates while its box is
/// ticked. None when neither is on, so the sentence is true of the switches drawn below it.
pub(crate) fn settings_defaults(values: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    let interval = DeletingSwitch::UpgradeEngine.field();
    let interval_only = |name: &str| (name == interval).then(|| values(name)).flatten();
    let engine_off = matches!(
        upgrades_from_form(&interval_only),
        Ok(upgrades) if !DeletingSwitch::UpgradeEngine.is_on(&upgrades)
    );
    let dedup = is_ticked(values(DeletingSwitch::RemoveDuplicates.field()).as_deref());
    match (!engine_off, dedup) {
        (true, true) => Some(SETTINGS_DEFAULTS),
        (true, false) => Some(
            "The upgrade engine is on. Going on means you have read what it deletes, which the \
             sentence below says.",
        ),
        (false, true) => Some(
            "The removal of duplicates is on. Going on means you have read what it deletes, \
             which the sentence below says.",
        ),
        (false, false) => None,
    }
}

/// Rule 26 of the points design, on the settings screen, which has no points: the resolutions
/// `points` have on "Never" and where that is changed. None when there is none.
fn resolutions_never_fetched(points: &Points) -> Option<String> {
    let kinds = Resolution::ALL.into_iter().map(AKind::Resolution);
    let never: Vec<&str> = kinds
        .filter(|kind| points.is_never(*kind))
        .map(kind_words)
        .collect();
    let them = match never.len() {
        0 => return None,
        1 => "it",
        _ => "them",
    };
    Some(format!(
        "DMM does not fetch {} until you take {them} off Never under the points on the Settings \
         page, after setup.",
        either(&never)
    ))
}

/// Rule 28, above the moved variables the environment sets.
pub(crate) const NO_LONGER_NEEDED: &str = "These environment variables are set, and DMM no longer \
     needs them: the database keeps their settings now, and the Settings page changes them. They \
     can be taken out of the environment.";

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

/// What a refused form shows again: the form as sent, whose secrets are never drawn, the message
/// beside each field it names, and the sentence above each group that has one.
pub(super) struct Problems<'a> {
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
/// `problems`, the form as it was sent and why it was refused. Its button names the screen it goes
/// on to, as a forecast from the draft as drawn (`next_at_confirm`). Drawing it sends no request:
/// at the confirm step, while the finished titles screen is due, the label comes from a watch
/// reading already held ([`held_offer`]), and with none it says "Save and continue setup".
pub(super) async fn connections_screen(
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
    // The admin step never shows this screen: the first user comes first.
    let next = match s.step() {
        SetupStep::Admin | SetupStep::Users => "Next: users",
        SetupStep::Library => "Next: existing library",
        SetupStep::Confirm => {
            let offers = if s.draft.finished_submitted {
                Some(false)
            } else {
                held_offer(ui, s).await
            };
            next_at_confirm(offers, s.draft.settings_done)
        }
    };
    setup_page(
        status,
        Screen::Connections,
        html! {
            h2 { "Connections" }
            p { (CONNECTIONS_INTRO) }
            p.caution { (SETUP_OPEN) }
            @if problems.is_some() {
                p.problem role="alert" { (CONNECTIONS_REFUSED) }
            }
            // Going on tests the connections (finding 6).
            form method="post" action=(CONNECTIONS) data-busy="Testing the connections…" {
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
                button.primary type="submit" { (next) }
            }
            div.actions { (back_button()) }
        },
    )
}

/// `POST /ui/setup/connections`. The whole save runs in a task of its own that holds the draft
/// lock (`draft_lock`), so a request dropped at any moment leaves a switch to another debrid
/// account or Jellyfin server and the draft's change for it both made or both not made
/// (decision 3 of Task 10).
pub(super) async fn post_connections(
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
/// through `account_move::start`, which before setup is finished brings nothing over, and which
/// changes nothing when the provider group is no longer the one the move was decided against
/// (answered as a record that changed meanwhile, [`Outcome::changed`]). Another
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
            debrid,
            account,
            against,
            ..
        } => match crate::account_move::start(app, debrid, account, against).await {
            Ok(crate::account_move::Started::Made) => Outcome::Saved { cleared: false },
            Ok(crate::account_move::Started::ChangedMeanwhile) => Outcome::changed(),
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
/// ready or switched the account, whether or not the request goes on, and not otherwise.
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
    // Whether or not the request goes on: the next one finds the service ready already, or the
    // account switched already, and would wake nothing.
    if (!was_ready && app.connections.ready()) || app.connections.account_changes() != switches {
        app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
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
/// duplicates draw no tick, since going on stands for it (rule 27). It ends with the moved
/// variables the environment sets
/// (`AppState::env_moved`), by name. With `problems`, the form as it was sent and why it was
/// refused, and the sentence above the groups says what is true of the switches as that form drew
/// them ([`settings_defaults`]). With `stale`, the screen is drawn as the record holds it now,
/// under that sentence: [`STALE_FORM`] for a form drawn before another save of one of its groups,
/// or [`UNMARKED_FORM`] for one that left out a group's fingerprint.
pub(super) async fn settings_screen(
    ui: &UiService,
    status: StatusCode,
    problems: Option<&Problems<'_>>,
    stale: Option<&str>,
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
    let env = &ui.app.env_moved;
    setup_page(
        status,
        Screen::Settings,
        html! {
            h2 { "Settings" }
            p { (SETTINGS_INTRO) }
            @if let Some(defaults) = settings_defaults(&values) {
                p { (defaults) }
            }
            @if let Some(never) = stored.points.as_ref().and_then(resolutions_never_fetched) {
                p { (never) }
            }
            @if problems.is_some() {
                p.problem role="alert" { (SETTINGS_REFUSED) }
            }
            @if let Some(stale) = stale {
                p.problem role="alert" { (stale) }
            }
            form method="post" action=(SETTINGS) {
                @for group in SETTINGS_GROUPS {
                    @let heading = format!("{}-heading", group.slug());
                    section aria-labelledby=(heading) {
                        h3 id=(heading) { (group.heading()) }
                        (group_fields(group, &values, errors, &[], &set, Place::Setup))
                    }
                }
                button.primary type="submit" { "Next: confirm" }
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
/// assigns those groups only. A value outside its limits refuses the form. A switch that deletes
/// needs no tick, since going on stands for it (rule 27). A refusal saves nothing, and so does a
/// form one of whose groups was saved since it was drawn ([`drawn_stale`]), or that left out a
/// group's fingerprint ([`carries_no_fingerprint`]), each with 409 and a sentence of its own. Once
/// saved, the screen
/// is marked sent and accepted. The setup gate holds back the upgrade pass, the removals and every
/// fetch until the confirmation, whatever the switches say.
pub(super) async fn post_settings(ui: &UiService, mut s: Setup, form: &Form) -> Response<Body> {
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
        return settings_screen(ui, StatusCode::BAD_REQUEST, Some(&refusal(errors)), None).await;
    };
    // The save runs in a task of its own (`AppState::change_settings`), so its change owns what it
    // reads of the form.
    let drawn: Vec<(Group, Option<String>)> = SETTINGS_GROUPS
        .into_iter()
        .map(|group| {
            let sent = drawn_field(group).and_then(|name| form.get(name));
            (group, sent.map(str::to_string))
        })
        .collect();
    let (quality, library, upgrades, advanced) = (
        quality.clone(),
        library.clone(),
        upgrades.clone(),
        advanced.clone(),
    );
    let saved = ui
        .app
        .change_settings(move |record| {
            if drawn
                .iter()
                .any(|(_, sent)| carries_no_fingerprint(sent.as_deref()))
            {
                return Err(GroupRefusal::Unmarked);
            }
            if drawn
                .iter()
                .any(|(group, sent)| drawn_stale(*group, sent.as_deref(), record))
            {
                return Err(GroupRefusal::Stale);
            }
            quality.put_in(&mut record.quality);
            record.library = library;
            record.upgrades = upgrades;
            record.advanced = advanced;
            Ok(())
        })
        .await;
    match saved {
        // The change above never refuses as unchanged, or for a field, which only the Settings
        // page's saves of one group do; values that are as stored are as good as saved.
        Ok(()) | Err(SettingsNotChanged::Refused(GroupRefusal::Unchanged)) => {
            info!("Setup saved the quality, library, upgrade and advanced settings");
            s.draft.settings_done = true;
            save(ui, &s.draft).await
        }
        Err(SettingsNotChanged::Refused(GroupRefusal::Fields(errors))) => {
            settings_screen(ui, StatusCode::BAD_REQUEST, Some(&refusal(errors)), None).await
        }
        Err(SettingsNotChanged::Refused(GroupRefusal::Stale)) => {
            info!(
                "Setup's settings screen was sent as drawn before another save; nothing was saved"
            );
            settings_screen(ui, StatusCode::CONFLICT, None, Some(STALE_FORM)).await
        }
        Err(SettingsNotChanged::Refused(GroupRefusal::Unmarked)) => {
            info!(
                "Setup's settings screen was sent with a group's fingerprint missing; nothing was \
                 saved"
            );
            settings_screen(ui, StatusCode::CONFLICT, None, Some(UNMARKED_FORM)).await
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
    use super::super::tests::*;
    use super::*;
    use crate::setup::test_support::{admin, draft, own, user};
    use crate::store::title_key;
    use crate::test_loopback::Loopback;
    use crate::ui::html::wording::{assert_wording, assert_wording_naming, SETTINGS_NAMES};
    use crate::ui::pages::settings::{DEDUP_SENTENCE, UPGRADE_ENGINE_SENTENCE};
    use crate::ui::pages::setup::UNLINKED;
    use crate::ui::test_support::*;
    use crate::ui::UiService;
    use crate::vfs::MediaType;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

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

    /// Decision 5b of Task 11: a request whose save makes the service ready wakes the scan though
    /// it does not go on, here a TMDB key typed beside a Jellyfin key its server refuses. The next
    /// request finds the service ready already and wakes nothing, so this one has to.
    #[tokio::test]
    async fn a_save_that_makes_the_service_ready_wakes_the_scan_though_the_screen_is_refused() {
        let server = jellyfin_server("srv-a", "10.10.3").await;
        let mut record = seeded();
        record.tmdb.api_key = None;
        let (f, _fakes) = at_connections(&record, &[]).await;
        f.app.tmdb_client.set_api_key(None);
        assert!(!f.app.connections.ready());
        let scan = f.app.scan_nudge.subscribe();
        let resp =
            f.ui.handle(post(
                "/ui/setup/connections",
                &connections_form(
                    &record,
                    &[
                        ("tmdb_api_key", "key-good"),
                        ("jellyfin_url", &server.base),
                        ("jellyfin_api_key", "jf-bad"),
                        ("jellyfin_rclone_mount_path", "/media"),
                    ],
                ),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let stored = record_of(&f.store).await;
        assert_eq!(stored.tmdb.api_key.as_deref(), Some("key-good"));
        assert_eq!(stored.jellyfin.url, None, "the Jellyfin group is refused");
        assert!(!stored_draft(&f.store).await.connections_done);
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

    /// What the connections screen is for, in sentences that read at the first go (finding 29),
    /// with DMM as the program and only the two connections that going on tests named; the label
    /// of the debrid service's field; and the button, which names the users step it goes on to
    /// (finding 30).
    #[tokio::test]
    async fn the_connections_screen_says_what_it_is_for_and_where_it_goes_on_to() {
        let (f, _fakes) = at_connections(&seeded(), &[]).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        // It names the two connections that going on tests, and no other.
        assert!(
            body.contains(
                "DMM reads the library from Real-Debrid or TorBox and names each title through \
                 TMDB, so setup needs a token for the one and a key for the other. Jellyfin is \
                 optional. If the environment set the debrid service's token or the TMDB key, its \
                 field says Set. Leave it empty to test the one that is set."
            ),
            "{body}"
        );
        assert!(
            body.contains(r#"<button class="primary" type="submit">Next: users</button>"#),
            "{body}"
        );
        assert!(
            field_block(&body, "provider").contains(r#"<label for="provider">Debrid service"#),
            "{body}"
        );
        assert_wording_naming(&body, SETTINGS_NAMES);
    }

    /// Two sentences the other tests check only against their constants, in their words.
    #[test]
    fn the_missing_token_and_the_moved_variables_read_as_written() {
        assert_eq!(
            TOKEN_NEEDED,
            "Choose a debrid service and type its token: setup cannot go on without one."
        );
        assert_eq!(
            NO_LONGER_NEEDED,
            "These environment variables are set, and DMM no longer needs them: the database \
             keeps their settings now, and the Settings page changes them. They can be taken out \
             of the environment."
        );
    }

    /// The filled button with `label` that takes setup forward (finding 13).
    fn button(label: &str) -> String {
        format!(r#"<button class="primary" type="submit">{label}</button>"#)
    }

    /// Finding A-I1 of round 1: drawing the connections screen sends no request, whatever the
    /// step. At the confirm step, with the finished titles screen still due and no watch reading
    /// held, the button forecasts nothing: "Save and continue setup". A refused form, drawn again
    /// inside the save that holds the draft lock, asks nothing either.
    #[tokio::test]
    async fn the_connections_screen_draws_with_no_request_and_forecasts_nothing_with_no_reading_held(
    ) {
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        let record = with_jellyfin(seeded(), &jellyfin, "srv-a");
        crate::settings::save(&f.store, &record).await.unwrap();
        own(&f.store, MediaType::Movie, 1).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let d = draft(vec![sam]);
        assert!(!d.finished_submitted);
        put_draft(&f.store, &d).await;

        let resp = f.ui.handle(get("/ui/setup/connections")).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains(&button("Save and continue setup")), "{body}");
        assert!(jellyfin.heads().is_empty(), "{:?}", jellyfin.heads());

        let refused = connections_form(&record, &[("scraper_min_interval_ms", "soon")]);
        let resp = f.ui.handle(post("/ui/setup/connections", &refused)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(body.contains(&button("Save and continue setup")), "{body}");
        assert!(jellyfin.heads().is_empty(), "{:?}", jellyfin.heads());
    }

    /// With a watch reading held and still reusable, the label names the screen that comes next,
    /// worked out from that reading and the store, and drawing the screen still asks Jellyfin
    /// nothing. With the finished titles screen already sent, no reading is needed.
    #[tokio::test]
    async fn with_a_reading_held_the_connections_screen_names_the_next_screen() {
        let jellyfin = fake_jellyfin(false).await;
        // Sam has played movie 1, so the finished titles screen offers it.
        let f = before_setup(Some(&jellyfin.base)).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        own(&f.store, MediaType::Movie, 1).await;
        let mut sam = admin();
        sam.jellyfin = Some(("jf-sam".into(), "sam".into()));
        let d = draft(vec![sam.clone()]);
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains("<h2>Finished titles</h2>"), "{body}");
        let asked = jellyfin.heads().len();
        let body = body_text(f.ui.handle(get("/ui/setup/connections")).await).await;
        assert!(body.contains(&button("Next: finished titles")), "{body}");
        assert_eq!(jellyfin.heads().len(), asked);

        // The library holds only movie 2, which nobody has played, so the screen offers nothing.
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        own(&f.store, MediaType::Movie, 2).await;
        let mut d = draft(vec![sam]);
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
        assert!(body.contains(r#"action="/ui/setup/settings""#), "{body}");
        let asked = jellyfin.heads().len();
        let body = body_text(f.ui.handle(get("/ui/setup/connections")).await).await;
        assert!(body.contains(&button("Next: settings")), "{body}");
        d.settings_done = true;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup/connections")).await).await;
        assert!(body.contains(&button("Next: confirm")), "{body}");
        assert_eq!(jellyfin.heads().len(), asked);

        // The finished titles screen already sent: the next screen is known with no reading.
        let jellyfin = fake_jellyfin(false).await;
        let f = before_setup(Some(&jellyfin.base)).await;
        crate::settings::save(&f.store, &seeded()).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.finished_submitted = true;
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let body = body_text(f.ui.handle(get("/ui/setup/connections")).await).await;
        assert!(body.contains(&button("Next: settings")), "{body}");
        assert!(jellyfin.heads().is_empty(), "{:?}", jellyfin.heads());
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
            !f.store.has_torrents().await.unwrap(),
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
        assert!(f.store.has_torrents().await.unwrap());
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
        assert_eq!(location(&resp), "/ui/watchlist");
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

    /// Rules 27 and 9: the settings screen shows the four groups that are not connections, and
    /// with them the sentence of each switch that deletes. The upgrade engine and the removal of
    /// duplicates need no tick.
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
        for heading in ["Languages", "Library", "Upgrades and clean-up", "Advanced"] {
            assert!(
                body.contains(&format!(">{heading}</h3>")),
                "{heading}: {body}"
            );
        }
        for sentence in [UPGRADE_ENGINE_SENTENCE, DEDUP_SENTENCE, SETTINGS_DEFAULTS] {
            assert!(body.contains(sentence), "{sentence}: {body}");
        }
        // Each sentence above the groups reads at the first go, with DMM as the program.
        for sentence in [
            "DMM runs with these settings. Each was filled in from the environment where the \
             environment set a value. After setup, the Settings page can change any of them.",
            "The upgrade engine and the removal of duplicates are on. Going on means you have \
             read what each of them deletes, which the sentences below say.",
        ] {
            assert!(body.contains(sentence), "{sentence}: {body}");
        }
        assert_wording(&body);
        assert!(!body.contains(r#"name="upgrade_engine_read""#), "{body}");
        assert!(
            !body.contains(r#"name="dedup_remove_duplicates_read""#),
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

    /// Rule 26 of the points design: the screen has no field for the resolutions. It names those on
    /// "Never" in the points the database was seeded with, and says nothing of them where none is.
    #[tokio::test]
    async fn the_settings_screen_names_the_resolutions_on_never() {
        const AFTER: &str = " off Never under the points on the Settings page, after setup.";
        for (seed, never) in [
            (
                "1080p",
                Some("DMM does not fetch 2160p or 1440p until you take them"),
            ),
            (
                "720p",
                Some("DMM does not fetch 2160p, 1440p or 1080p until you take them"),
            ),
            ("2160p", None),
        ] {
            let f = before_setup(None).await;
            let lookup = |name: &str| (name == "MAX_RESOLUTION").then(|| seed.to_string());
            let record = Settings::seed(&lookup).unwrap();
            crate::settings::save(&f.store, &record).await.unwrap();
            let mut d = draft(vec![admin()]);
            d.settings_done = false;
            put_draft(&f.store, &d).await;
            let body = body_text(f.ui.handle(get("/ui/setup")).await).await;
            assert!(!body.contains("max_resolution"), "{body}");
            match never {
                Some(sentence) => {
                    let sentence = format!("<p>{sentence}{AFTER}</p>");
                    assert_eq!(body.matches(&sentence).count(), 1, "{seed}: {body}");
                }
                None => assert!(!body.contains("DMM does not fetch"), "{seed}: {body}"),
            }
            assert!(body.contains(">Languages</h3>"), "{body}");
            assert_wording(&body);
        }
        let mut one = Points::seeded(true, false, crate::config::MaxResolution::P2160);
        assert_eq!(resolutions_never_fetched(&one), None);
        one.p2160.never = true;
        let sentence = format!("DMM does not fetch 2160p until you take it{AFTER}");
        assert_eq!(resolutions_never_fetched(&one), Some(sentence));
    }

    /// B-M7 of the final review, on setup's settings screen, through the Settings page's functions:
    /// a form drawn before another save of one of its groups is refused with 409, saves nothing and
    /// draws the screen as the record holds it now under the sentence that says so; a form drawn
    /// after the other save goes through.
    #[tokio::test]
    async fn a_settings_screen_drawn_before_another_save_saves_nothing() {
        let record = seeded();
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &record).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let stale = settings_form(&record, &[("removal_delay_secs", "60")]);
        assert!(stale.contains("library_drawn="), "{stale}");
        let mut other = record.clone();
        other.library.removal_delay_secs = 120;
        crate::settings::save(&f.store, &other).await.unwrap();

        let resp = f.ui.handle(post("/ui/setup/settings", &stale)).await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(body.contains(STALE_FORM), "{body}");
        assert!(
            field_block(&body, "removal_delay_secs").contains(r#"value="120""#),
            "{body}"
        );
        assert_eq!(record_of(&f.store).await, other);
        assert!(!stored_draft(&f.store).await.settings_done);

        let fresh = settings_form(&other, &[("removal_delay_secs", "60")]);
        let resp = f.ui.handle(post("/ui/setup/settings", &fresh)).await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(record_of(&f.store).await.library.removal_delay_secs, 60);
    }

    /// R2 of the residual review, on setup's settings screen: a form that leaves out one group's
    /// fingerprint is refused as a form drawn before another save is, with 409 and the sentence for
    /// a form with no fingerprint, saves nothing and draws the screen with each group's
    /// fingerprint as the record holds it now; the screen's own form sent again goes through.
    #[tokio::test]
    async fn a_settings_screen_with_no_fingerprint_saves_nothing() {
        use crate::ui::pages::settings::fingerprint;
        let record = seeded();
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &record).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let drawn = settings_form(&record, &[("removal_delay_secs", "60")]);
        let mut bare = form_urlencoded::Serializer::new(String::new());
        for (name, value) in form_urlencoded::parse(drawn.as_bytes()) {
            if name != "library_drawn" {
                bare.append_pair(&name, &value);
            }
        }
        let bare = bare.finish();
        assert!(!bare.contains("library_drawn"), "{bare}");

        let (resp, logs) = crate::test_log::capture_async(
            tracing::Level::INFO,
            f.ui.handle(post("/ui/setup/settings", &bare)),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        // M5 of round 1: the screen and the log say a fingerprint was missing, not that the
        // settings changed after the screen was drawn.
        assert!(
            body.contains(crate::ui::pages::settings::UNMARKED_FORM),
            "{body}"
        );
        assert!(!body.contains(STALE_FORM), "{body}");
        assert!(
            logs.contains("sent with a group's fingerprint missing"),
            "{logs}"
        );
        assert!(!logs.contains("drawn before another save"), "{logs}");
        for group in SETTINGS_GROUPS {
            let name = drawn_field(group).unwrap();
            let now = fingerprint(group, &record).unwrap();
            assert!(
                body.contains(&format!(r#"name="{name}" value="{now}""#)),
                "{name}: {body}"
            );
        }
        assert_eq!(record_of(&f.store).await, record);
        assert!(!stored_draft(&f.store).await.settings_done);

        let resp = f.ui.handle(post("/ui/setup/settings", &drawn)).await;
        assert_eq!(location(&resp), "/ui/setup");
        assert_eq!(record_of(&f.store).await.library.removal_delay_secs, 60);
    }

    /// A settings screen drawn by the build before the update, whose upgrades group held one switch
    /// more, still saves, whichever way that switch stood.
    #[tokio::test]
    async fn a_settings_screen_drawn_before_the_switch_for_copies_above_the_limit_went_saves() {
        use crate::ui::pages::settings::fingerprint;
        use std::hash::{Hash, Hasher};
        for switch in [false, true] {
            let record = seeded();
            let f = before_setup(None).await;
            crate::settings::save(&f.store, &record).await.unwrap();
            let mut d = draft(vec![admin()]);
            d.settings_done = false;
            put_draft(&f.store, &d).await;
            let now = serde_json::to_string(&record.upgrades).unwrap();
            let fields = now.strip_suffix('}').unwrap();
            let mut hasher = std::hash::DefaultHasher::new();
            format!(r#"{fields},"allow_resolution_downgrade":{switch}}}"#).hash(&mut hasher);
            let drawn = format!("{:016x}", hasher.finish());
            let field = drawn_field(Group::Upgrades).unwrap();
            let sent = settings_form(&record, &[(field, &drawn), ("removal_delay_secs", "60")]);
            let mut form = form_urlencoded::Serializer::new(sent);
            for group in SETTINGS_GROUPS
                .into_iter()
                .filter(|g| *g != Group::Upgrades)
            {
                let name = drawn_field(group).unwrap();
                form.append_pair(name, &fingerprint(group, &record).unwrap());
            }
            form.append_pair("allow_resolution_downgrade", "on");
            let resp =
                f.ui.handle(post("/ui/setup/settings", &form.finish()))
                    .await;
            assert_eq!(location(&resp), "/ui/setup", "{switch}");
            let stored = record_of(&f.store).await;
            assert_eq!(stored.library.removal_delay_secs, 60, "{switch}");
        }
    }

    /// R1 of the residual review: a form refused for one field is drawn again with the values it
    /// sent, and the sentence above the groups is said of the switches as they are drawn, so a
    /// form that turned one of the two off names only the one still on.
    #[tokio::test]
    async fn a_refused_settings_screen_says_the_sentence_of_the_switches_it_draws_again() {
        let record = seeded();
        assert!(
            record.upgrades.upgrade_interval_secs != 0 && record.upgrades.dedup_remove_duplicates
        );
        let f = before_setup(None).await;
        crate::settings::save(&f.store, &record).await.unwrap();
        let mut d = draft(vec![admin()]);
        d.settings_done = false;
        put_draft(&f.store, &d).await;
        let engine_on = "The upgrade engine is on. Going on means you have read what it deletes, \
                         which the sentence below says.";
        let dedup_on = "The removal of duplicates is on. Going on means you have read what it \
                        deletes, which the sentence below says.";
        let refused = settings_form(&record, &[("removal_delay_secs", "soon")]);
        let dedup_off = refused.replace("&dedup_remove_duplicates=on", "");
        assert!(
            !dedup_off.contains("dedup_remove_duplicates"),
            "{dedup_off}"
        );
        let engine_off = settings_form(
            &record,
            &[
                ("removal_delay_secs", "soon"),
                ("upgrade_interval_secs", "0"),
            ],
        );
        for (form, still_on, gone) in [
            (dedup_off, engine_on, dedup_on),
            (engine_off, dedup_on, engine_on),
        ] {
            let resp = f.ui.handle(post("/ui/setup/settings", &form)).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{form}");
            let body = body_text(resp).await;
            assert!(
                field_block(&body, "removal_delay_secs").contains(r#"class="problem""#),
                "{body}"
            );
            assert!(body.contains(still_on), "{still_on}: {body}");
            assert!(!body.contains(gone), "{gone}: {body}");
            assert!(!body.contains(SETTINGS_DEFAULTS), "{body}");
            if still_on == engine_on {
                let tag = field_block(&body, "dedup_remove_duplicates");
                assert!(!tag.contains(" checked"), "the box is drawn off: {tag}");
            } else {
                let tag = field_block(&body, "upgrade_interval_secs");
                assert!(
                    tag.contains(r#"value="0""#),
                    "the engine is drawn off: {tag}"
                );
            }
            assert_eq!(record_of(&f.store).await, record);
        }
    }

    /// Rule 27 and decision 5 of Task 10: going on from the settings screen stands for the ticks of
    /// the upgrade engine and the removal of duplicates, whatever the record held before. The four
    /// groups are saved to the record in one save, and a value out of its limits saves nothing. B-M2
    /// of the final review: the sentence above the groups says only what is true of the switches
    /// drawn below it, so a record with both off draws none, one with one on names that one, and one
    /// with both on names both.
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
        let screen = || async { body_text(f.ui.handle(get("/ui/setup/settings")).await).await };
        let body = screen().await;
        assert!(!body.contains("Going on means"), "{body}");
        let mut one_on = record.clone();
        one_on.upgrades.dedup_remove_duplicates = true;
        crate::settings::save(&f.store, &one_on).await.unwrap();
        assert!(screen().await.contains(
            "The removal of duplicates is on. Going on means you have read what it deletes, \
             which the sentence below says."
        ));
        let mut engine_on = record.clone();
        engine_on.upgrades.upgrade_interval_secs = 86_400;
        crate::settings::save(&f.store, &engine_on).await.unwrap();
        assert!(screen().await.contains(
            "The upgrade engine is on. Going on means you have read what it deletes, which the \
             sentence below says."
        ));
        crate::settings::save(&f.store, &record).await.unwrap();

        let typed = [("removal_delay_secs", "soon")];
        let resp =
            f.ui.handle(post("/ui/setup/settings", &settings_form(&record, &typed)))
                .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            field_block(&body, "removal_delay_secs").contains(r#"class="problem""#),
            "{body}"
        );
        assert_eq!(record_of(&f.store).await, record);
        assert!(!stored_draft(&f.store).await.settings_done);

        let resp =
            f.ui.handle(post(
                "/ui/setup/settings",
                &settings_form(
                    &record,
                    &[
                        ("upgrade_interval_secs", "21600"),
                        ("dedup_remove_duplicates", "on"),
                        ("removal_delay_secs", "4567"),
                    ],
                ),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        let stored = record_of(&f.store).await;
        assert_eq!(stored.upgrades.upgrade_interval_secs, 21600);
        assert!(stored.upgrades.dedup_remove_duplicates);
        assert_eq!(stored.library.removal_delay_secs, 4567);
        assert_eq!(stored.debrid, record.debrid, "no connection is touched");
        assert!(stored_draft(&f.store).await.settings_done);
        assert_eq!(f.app.config.get().watchlist.removal_delay_secs, 4567);
        assert!(screen().await.contains(SETTINGS_DEFAULTS), "both on now");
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
    /// the upgrade engine and the removal of duplicates turned on through the screen: the upgrade
    /// pass lists nothing; a reconcile run, whose one list holds a film the library lacks, fetches
    /// nothing, puts nothing on a list and sets no leaving time; and a scan tick over two identified
    /// copies of one film adds nothing and deletes neither copy nor its record. Once setup is
    /// finished, the next tick deletes the worse copy, so the gate is what held it back.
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
                unverified: false,
                ..Default::default()
            });
            store
                .put_authoritative(hash.clone(), rec.request.metadata.clone())
                .await
                .unwrap();
            let file = format!("Owned.1.2001.{resolution}p.BluRay.mkv");
            // With its file read and placed on the film, as dedup judges a copy (rule 25).
            let record = crate::torrents::TorrentRecord {
                files: crate::torrents::Files::Read(vec![crate::torrents::FileRecord {
                    path: format!("/{file}"),
                    bytes: 4_000_000_000,
                    placement: crate::torrents::Placement::Film { tmdb_id: 1 },
                    quality: rec.quality.clone(),
                    numbering: Default::default(),
                }]),
                ..crate::torrents::TorrentRecord::single_title(&rec)
            };
            store.put_torrent(hash.clone(), record).await.unwrap();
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
        crate::languages::fixtures::read_every_file(&store).await;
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
                    ],
                ),
            ))
            .await;
        assert_eq!(location(&resp), "/ui/setup");
        let config = app.config.get();
        assert!(config.upgrade.enabled() && config.dedup_remove_duplicates);

        crate::upgrade::run_upgrade_once(&app).await;
        assert_eq!(
            listings.load(Ordering::SeqCst),
            0,
            "the upgrade pass lists nothing"
        );

        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let namer = crate::scheduler::TitleNamer::new(shutdown);
        let refresher = crate::renumber::Refresher::default();
        crate::scheduler::reconcile_job(&app, &refresher, &namer, crate::now_unix_secs()).await;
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
