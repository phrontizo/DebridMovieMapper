//! The Settings page's three connections: the saves of the provider and the release search, of
//! the TMDB key and of Jellyfin, each tested before it is saved; the decision, under the saves
//! lock, whether the new values are the account or the server the record holds or a move; and the
//! page that asks the admin to confirm a move, with the moves held in memory until then
//! ([`PendingMoves`]). Setup's connections screen makes the same saves ([`connection_outcome`],
//! by [`Saver::Setup`]) and answers them itself. The field tables and the drawing of the page are
//! the parent's, with the other groups.

use super::{not_saved, secret_is_set, show, Connection, Group, Refused, SETTINGS};
use crate::app_state::{AppState, SettingsNotChanged};
use crate::error::{AppError, ConnectionFailure};
use crate::provider::ProviderKind;
use crate::settings::{
    debrid_change, debrid_from_form, jellyfin_change, jellyfin_from_form, listing_decides,
    provider_label, tmdb_from_form, DebridChange, DebridForm, DebridSettings, FieldError,
    JellyfinChange, JellyfinForm, JellyfinSettings, LibraryIn, Settings,
};
use crate::ui::html::{layout, Nav};
use crate::ui::http::{page, redirect, Form};
use crate::ui::pages::message;
use crate::ui::Ctx;
use crate::users::Role;
use dav_server::body::Body;
use hyper::{Response, StatusCode};
use maud::html;
use std::collections::HashMap;
use std::time::Duration;
use tracing::{info, warn};

/// Where a move to another account or server is confirmed.
pub(super) const CONFIRM: &str = "/ui/settings/confirm";

/// How long a move waits for its confirmation.
const CONFIRMATION_LIFETIME: Duration = Duration::from_secs(600);

/// Above the provider's form while the stored token builds no client.
pub(crate) const TOKEN_UNUSABLE: &str = "The token that is set cannot be used, so nothing in the \
     library can be read or fetched until one that works is saved.";
/// Above the provider's form while the stored release search builds none.
pub(crate) const SEARCH_UNUSABLE: &str = "The release search that is set cannot be used, so no \
     release can be found until its address or proxy is changed.";
/// Above Jellyfin's form while the stored connection builds no client.
pub(crate) const JELLYFIN_UNUSABLE: &str = "The Jellyfin connection that is set cannot be used. \
     Type its address and key again, or clear it.";

/// Above a connection's form when the record, or the library, changed while the new values were
/// being tested.
pub(crate) const CHANGED: &str = "These settings, or the library, changed while the new values \
     were being tested, so nothing was saved. Look at them again and save once more.";
/// The notice after a confirmation that cannot be used.
pub(crate) const CONFIRMATION_GONE: &str = "That confirmation can no longer be used: it was used \
     already, it is more than ten minutes old, it is another admin's, or DMM does not know it, as \
     after a restart. Nothing was changed.";

/// Rules 30 to 35, in the order a move does them, for the debrid service whose name is `label`.
pub(crate) fn account_move_points(label: &str) -> [String; 6] {
    [
        "DMM notes every copy in the library: its release, its title and the episodes it holds. \
         A copy of a title that is leaving is not noted, so it is not brought over."
            .to_string(),
        "It then forgets the copies in the present account and switches to the new one, in one \
         step. From then on the library is what the new account holds, and the present account is \
         never touched again: nothing is deleted there."
            .to_string(),
        format!(
            "It asks the new account for each noted release in turn, as fast as {label} allows. \
             A release the new account supplies is checked like any release that is fetched, and \
             takes the place the old copy had: the same title and the same episodes."
        ),
        "A release the new account cannot supply is given up. If its title is on a list, another \
         release of it is searched for, as for any listed title the library lacks."
            .to_string(),
        "Whatever the new account already holds joins the library, as a copy added at the debrid \
         service does."
            .to_string(),
        "The users, their lists and what they have watched stay as they are. Until a title's \
         copy arrives it shows as being fetched, and a media server sees its files go and come \
         back."
            .to_string(),
    ]
}

/// On the confirmation of a move: the `n` copies that hold several films the move leaves in the
/// present account (`account_move::plan`), and what the admin can do about them. `None` for none.
pub(crate) fn several_films_to_confirm(n: u32) -> Option<String> {
    match n {
        0 => None,
        1 => Some(
            "The library holds 1 copy that holds several films. The move does not bring it over: \
             it stays in the present account, and you can add it to the new account by hand, \
             where DMM takes it up as it takes up anything already in an account."
                .to_string(),
        ),
        n => Some(format!(
            "The library holds {n} copies that each hold several films. The move does not bring \
             them over: they stay in the present account, and you can add them to the new account \
             by hand, where DMM takes them up as it takes up anything already in an account."
        )),
    }
}

/// On the move's line of the Settings page: the `n` copies that hold several films the move left
/// in the old account (`MoveState::several_films_left`). `None` for none.
pub(crate) fn several_films_left_behind(n: u32) -> Option<String> {
    match n {
        0 => None,
        1 => Some(
            "1 copy that holds several films was not brought over: it stays in the old account, \
             and you can add it to the new account by hand."
                .to_string(),
        ),
        n => Some(format!(
            "{n} copies that hold several films were not brought over: they stay in the old \
             account, and you can add them to the new account by hand."
        )),
    }
}

/// How the service came to call a change a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Basis {
    /// The record names another account or server, or the other provider.
    Known,
    /// The record names none, and the service infers it: the new account lists half of the
    /// library's copies or fewer, or the server the service uses now could not be told from the
    /// new one.
    Inferred,
}

/// What a move to another debrid account is, before rules 30 to 35 say what it does: what the
/// service knows, or, where it infers the move, what it found.
pub(crate) fn account_move_lead(label: &str, basis: Basis) -> String {
    match basis {
        Basis::Known => format!(
            "This token belongs to another account than the one the library is in now, so saving \
             it moves the library to the {label} account it belongs to. Nothing has been saved yet."
        ),
        Basis::Inferred => format!(
            "DMM has no record of which account the library is in, and the {label} account this \
             token belongs to holds half of the library's copies or fewer, so saving it moves the \
             library to that account. Nothing has been saved yet."
        ),
    }
}

/// What a move to another Jellyfin server is, before rules 37 to 43 say what it does: what the
/// service knows, or, where it infers the move, what it found.
pub(crate) fn server_move_lead(basis: Basis) -> &'static str {
    match basis {
        Basis::Known => {
            "This address and key lead to another Jellyfin server than the one DMM uses now, so \
             saving them moves DMM to that server. Nothing has been saved yet."
        }
        Basis::Inferred => {
            "DMM has no record of which Jellyfin server it uses now, so it cannot tell whether \
             this address and key lead to the same one, and saving them moves DMM to the server \
             they lead to. Nothing has been saved yet."
        }
    }
}

/// Rules 37 and 39 to 43, in the order a move does them. Rule 38 refuses the move before this
/// page is drawn.
pub(crate) const SERVER_MOVE_POINTS: [&str; 6] = [
    "Each user is linked again. A user whose Jellyfin user name is on the new server is linked at \
     once to the new server's account of that name, and a user with no match is left unlinked, \
     for you to link on the users page. The page then lists who was linked and who was not.",
    "For each user linked to the new server, what they have watched is written to it: a played \
     mark with its date, and the position to resume from, for every item the new server holds.",
    "A title the new server does not hold yet has nowhere to take this, because Jellyfin keeps it \
     per item of its own library. It is kept, and written when the server first reports the \
     title.",
    "Until it has been written for an item, the new server's report that the item is unplayed \
     does not clear what is stored. After that, such a report means the user marked the item \
     unplayed there.",
    "Where the new server already has a played mark or a position for an item, a played mark is \
     never undone, and the later of two positions wins.",
    "A write that fails is tried again at the next sync, and nothing is cleared when one fails.",
];

/// Above the provider's form when a save of another account's token over an empty library found
/// the library busy for longer than `account_move::SWITCH_BOUND` (decision 8 of the account move).
pub(crate) const LIBRARY_BUSY: &str = "The library was busy for 45 seconds, so nothing was saved. \
     Save once more.";
/// Above the provider's form on setup's connections screen when a token for another account found
/// the library busy for longer than `account_move::SWITCH_BOUND`.
pub(crate) const SETUP_LIBRARY_BUSY: &str = "The library was busy for 45 seconds, so the new \
     token was not saved. Send the form once more.";
/// Above Jellyfin's form on setup's connections screen when a change to another Jellyfin server
/// found the Jellyfin sync busy for longer than `account_move::SWITCH_BOUND`.
pub(crate) const SETUP_SYNC_BUSY: &str = "The Jellyfin sync was busy for 45 seconds, so the new \
     Jellyfin server was not saved. Send the form once more.";
/// What confirming a move to another debrid account answers when the library stayed busy for
/// longer than `account_move::SWITCH_BOUND`. The confirmation is used up, so the admin sends the
/// form again.
pub(crate) const MOVE_BUSY: &str = "The library was busy for 45 seconds, so it was not moved \
     and nothing was saved. Save the debrid service form again to be asked once more.";
/// The first line of the page a confirmed move to another Jellyfin server answers with.
pub(crate) const SERVER_MOVE_DONE: &str = "DMM now uses the new Jellyfin server. What each linked \
     user has watched is written to it over the next syncs, for every item it holds.";
/// Above the names of the users a move linked again (rule 37).
pub(crate) const SERVER_MOVE_LINKED: &str =
    "Linked to the account of the same name on the new server:";
/// Above the names of the users a move left unlinked (rule 37).
pub(crate) const SERVER_MOVE_UNLINKED: &str =
    "Not linked, because the new server has no single account of the same name:";
/// What confirming a move to another Jellyfin server answers when the new server's users could
/// not be read. The confirmation is used up, so the admin sends the form again.
pub(crate) const SERVER_MOVE_UNREAD: &str = "The new Jellyfin server did not give its users, so \
     DMM did not move to it and nothing was saved. Save the Jellyfin form again to be asked once \
     more.";
/// Above Jellyfin's form, and on the page a confirmation answers with, when the server a move would
/// go to is older than `jellyfin_client::WRITES_FROM`, which the writing of the watch state needs.
pub(crate) const JELLYFIN_TOO_OLD: &str = "That Jellyfin server runs a version older than 10.9. \
     Moving to it needs 10.9 or later, because DMM then writes what each user has watched to it, \
     so nothing was saved.";
/// What confirming a move to another Jellyfin server answers when the server at that address now
/// gives another id than the one the form was sent for.
pub(crate) const SERVER_MOVE_OTHER: &str = "The Jellyfin server at that address is no longer the \
     one the form was sent for, so DMM did not move and nothing was saved. Save the Jellyfin form \
     again.";
/// What confirming a move to another Jellyfin server answers when the Jellyfin sync stayed busy for
/// longer than `account_move::SWITCH_BOUND`.
pub(crate) const SERVER_MOVE_BUSY: &str = "The Jellyfin sync was busy for 45 seconds, so DMM did \
     not move to the new server and nothing was saved. Save the Jellyfin form again to be asked \
     once more.";

/// A move the admin has still to confirm: the values the move would save, the id of the account
/// or the server they reach, which the move records, and how the service came to call it a move.
/// Held in memory only ([`PendingMoves`]): never stored, never logged, and its `Debug` shows no
/// secret and no id.
pub(crate) enum PendingChange {
    /// A move to another debrid account of the provider `kind`: the provider group's new values,
    /// the account's id, and the stored provider group the decision was made against (`against`),
    /// which the confirmation checks the record still holds.
    Account {
        kind: ProviderKind,
        debrid: DebridSettings,
        account: String,
        basis: Basis,
        against: DebridSettings,
    },
    /// A move to another Jellyfin server: the Jellyfin group's new values, and the server's id.
    Server {
        jellyfin: JellyfinSettings,
        server: String,
        basis: Basis,
    },
}

/// `"<redacted>"` for an id that is set, `"none"` for an empty one.
fn hidden(id: &str) -> &'static str {
    if id.is_empty() {
        "none"
    } else {
        "<redacted>"
    }
}

impl std::fmt::Debug for PendingChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The record's own `Debug` of each group redacts its secrets.
            PendingChange::Account {
                kind,
                debrid,
                account,
                basis,
                against,
            } => f
                .debug_struct("Account")
                .field("kind", kind)
                .field("debrid", debrid)
                .field("account", &hidden(account))
                .field("basis", basis)
                .field("against", against)
                .finish(),
            PendingChange::Server {
                jellyfin,
                server,
                basis,
            } => f
                .debug_struct("Server")
                .field("jellyfin", jellyfin)
                .field("server", &hidden(server))
                .field("basis", basis)
                .finish(),
        }
    }
}

/// One change held for its confirmation.
struct Held {
    user_id: String,
    at: tokio::time::Instant,
    change: PendingChange,
}

/// The moves waiting for an admin's confirmation, kept in memory on the UI service, so a restart
/// forgets them. Each is keyed by a random id, which is all its confirmation page carries, is
/// bound to the admin who made it, is used once, and is gone after [`CONFIRMATION_LIFETIME`]. An
/// admin holds one at a time. The lock is never held across an `.await`.
pub(crate) struct PendingMoves {
    held: std::sync::Mutex<HashMap<String, Held>>,
}

impl PendingMoves {
    pub(crate) fn new() -> Self {
        Self {
            held: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Held>> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hold `change` for the admin `user_id` from `now`, and give the id its confirmation sends.
    /// It replaces any change that admin held, and every change older than the lifetime goes.
    fn hold(&self, user_id: &str, change: PendingChange, now: tokio::time::Instant) -> String {
        let id = crate::auth::new_token();
        let mut held = self.lock();
        held.retain(|_, h| {
            h.user_id != user_id && now.saturating_duration_since(h.at) < CONFIRMATION_LIFETIME
        });
        held.insert(
            id.clone(),
            Held {
                user_id: user_id.to_string(),
                at: now,
                change,
            },
        );
        id
    }

    /// The change `id` names, taken out, when it is the admin `user_id`'s and was held less than
    /// the lifetime before `now`. `None` for an id that is unknown, used, expired or another
    /// admin's; another admin's stays held for its own. Every change older than the lifetime goes
    /// first, whoever sends the id.
    fn take(&self, id: &str, user_id: &str, now: tokio::time::Instant) -> Option<PendingChange> {
        let mut held = self.lock();
        held.retain(|_, h| now.saturating_duration_since(h.at) < CONFIRMATION_LIFETIME);
        if held.get(id)?.user_id != user_id {
            return None;
        }
        let held = held.remove(id)?;
        (now.saturating_duration_since(held.at) < CONFIRMATION_LIFETIME).then_some(held.change)
    }

    /// How many changes are held.
    #[cfg(test)]
    fn held(&self) -> usize {
        self.lock().len()
    }
}

// ── the connections ──────────────────────────────────────────────────────────

/// Who saves a connection: an admin on the Settings page, or first-start setup, where nobody is
/// signed in and no user exists yet. The saves are the same; three things differ (decision 1 of
/// Task 10). Rule 17 needs no read of the users in setup, a server older than Jellyfin 10.9 is not
/// refused there, since no watch state is stored to write to it, and a log line names "Setup" for
/// the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Saver<'a> {
    /// The admin whose user id this is.
    Admin(&'a str),
    /// First-start setup.
    Setup,
}

impl Saver<'_> {
    /// Who a log line names.
    pub(crate) fn who(self) -> String {
        match self {
            Saver::Admin(id) => format!("User {id}"),
            Saver::Setup => "Setup".to_string(),
        }
    }
}

/// How a connection's save ended.
pub(crate) enum Outcome {
    /// Saved; `cleared` for Jellyfin cleared.
    Saved { cleared: bool },
    /// The form changed nothing, so nothing was tested or saved.
    Unchanged,
    /// Refused with `status`: messages beside fields, and a sentence above the form when given.
    Refused {
        status: StatusCode,
        errors: Vec<FieldError>,
        alert: Option<String>,
    },
    /// A move, which the admin confirms first.
    Move(Box<PendingChange>),
    /// The record or the users could not be read, or the record written, or a client built.
    Failed(AppError),
}

impl Outcome {
    /// Values a form function refused (400).
    fn refused(errors: Vec<FieldError>) -> Self {
        Outcome::Refused {
            status: StatusCode::BAD_REQUEST,
            errors,
            alert: None,
        }
    }

    /// The record or the library changed while the connection was tested (409).
    pub(crate) fn changed() -> Self {
        Outcome::Refused {
            status: StatusCode::CONFLICT,
            errors: Vec::new(),
            alert: Some(CHANGED.to_string()),
        }
    }

    /// The library stayed busy past the bound a change of account waits (503), with the sentence
    /// of the place `saver` saves from.
    fn busy(saver: Saver<'_>) -> Self {
        let sentence = match saver {
            Saver::Admin(_) => LIBRARY_BUSY,
            Saver::Setup => SETUP_LIBRARY_BUSY,
        };
        Outcome::Refused {
            status: StatusCode::SERVICE_UNAVAILABLE,
            errors: Vec::new(),
            alert: Some(sentence.to_string()),
        }
    }

    /// A failed test of the connection `tested`, as an outcome ([`TestRefusal::of`]).
    fn test_failed(tested: Tested, failure: ConnectionFailure) -> Self {
        TestRefusal::of(tested, failure).into()
    }
}

/// A test of a connection that failed, as the page says it: the messages beside fields, the
/// sentence above the form, and the status. It can be nothing else, so a caller that tests a
/// connection cannot take another error for a pass.
pub(crate) struct TestRefusal {
    pub(crate) status: StatusCode,
    pub(crate) errors: Vec<FieldError>,
    pub(crate) alert: Option<String>,
}

impl From<TestRefusal> for Outcome {
    fn from(refusal: TestRefusal) -> Self {
        Outcome::Refused {
            status: refusal.status,
            errors: refusal.errors,
            alert: refusal.alert,
        }
    }
}

impl TestRefusal {
    /// A failed test of the connection `tested` (decision 8 of the page): a value refused is said
    /// beside its field, or above Jellyfin's form, whose address and key are refused together
    /// (400); a service that could not be reached is said above the form (503). Neither sentence
    /// quotes an error, a token, a key or an address, and each names its connection.
    fn of(tested: Tested, failure: ConnectionFailure) -> Self {
        info!(
            "A {} connection test failed: {failure}",
            tested.connection().group().slug()
        );
        let alert = |status, sentence: String| TestRefusal {
            status,
            errors: Vec::new(),
            alert: Some(sentence),
        };
        let beside = |field, message| TestRefusal {
            status: StatusCode::BAD_REQUEST,
            errors: vec![FieldError { field, message }],
            alert: None,
        };
        let unreachable = StatusCode::SERVICE_UNAVAILABLE;
        match (failure, tested) {
            (ConnectionFailure::Refused, Tested::Provider(kind)) => beside(
                "token",
                format!(
                    "That token cannot be used with {}, so nothing was saved. Check that it was \
                     copied in full.",
                    provider_label(kind)
                ),
            ),
            (ConnectionFailure::Refused, Tested::Tmdb) => beside(
                "tmdb_api_key",
                "That key cannot be used with TMDB, so nothing was saved. Check that it was \
                 copied in full."
                    .to_string(),
            ),
            (ConnectionFailure::Refused, Tested::Jellyfin) => alert(
                StatusCode::BAD_REQUEST,
                "That address and key cannot be used with Jellyfin, so nothing was saved. Check \
                 that the address starts with http:// or https:// and that the key was copied in \
                 full."
                    .to_string(),
            ),
            (ConnectionFailure::Unreachable, Tested::Provider(kind)) => alert(
                unreachable,
                format!(
                    "{} could not be reached, so the token could not be tested and nothing was \
                     saved. Try again later.",
                    provider_label(kind)
                ),
            ),
            (ConnectionFailure::Unreachable, Tested::Tmdb) => alert(
                unreachable,
                "TMDB could not be reached, so the key could not be tested and nothing was \
                 saved. Try again later."
                    .to_string(),
            ),
            (ConnectionFailure::Unreachable, Tested::Jellyfin) => alert(
                unreachable,
                "Jellyfin could not be reached at that address, so the connection could not be \
                 tested and nothing was saved. Check the address, or try again later."
                    .to_string(),
            ),
        }
    }
}

/// The connection a test that failed was of: the provider's with the provider it was for, TMDB's
/// or Jellyfin's.
#[derive(Debug, Clone, Copy)]
enum Tested {
    Provider(ProviderKind),
    Tmdb,
    Jellyfin,
}

impl Tested {
    fn connection(self) -> Connection {
        match self {
            Tested::Provider(_) => Connection::Debrid,
            Tested::Tmdb => Connection::Tmdb,
            Tested::Jellyfin => Connection::Jellyfin,
        }
    }
}

/// A connection save refused under the saves lock, or a move handed back for its confirmation.
enum Refusal {
    /// Values the form refused against the record as stored now, each beside its field (400).
    Fields(Vec<FieldError>),
    /// A rule refused the change, with the sentence shown above the form (400).
    Rule(&'static str),
    /// The record changed since the connection was tested, so the test is not of what would be
    /// saved (409).
    Changed,
    /// A move to another account or server, which saves nothing until the admin confirms it.
    Move(Box<PendingChange>),
}

/// The outcome of a connection's `change_settings`; `cleared` for a save that clears Jellyfin.
fn settled(result: Result<(), SettingsNotChanged<Refusal>>, cleared: bool) -> Outcome {
    match result {
        Ok(()) => Outcome::Saved { cleared },
        Err(SettingsNotChanged::Refused(Refusal::Fields(errors))) => Outcome::refused(errors),
        Err(SettingsNotChanged::Refused(Refusal::Rule(sentence))) => Outcome::Refused {
            status: StatusCode::BAD_REQUEST,
            errors: Vec::new(),
            alert: Some(sentence.to_string()),
        },
        Err(SettingsNotChanged::Refused(Refusal::Changed)) => Outcome::changed(),
        Err(SettingsNotChanged::Refused(Refusal::Move(change))) => Outcome::Move(change),
        Err(SettingsNotChanged::Failed(e)) => Outcome::Failed(e),
    }
}

/// `POST /ui/settings/{debrid,tmdb,jellyfin}`: the save of `connection` ([`connection_outcome`])
/// by the signed-in admin, answered as the page answers it. A move is held for its confirmation.
pub(super) async fn save_connection(
    ctx: &Ctx,
    connection: Connection,
    form: &Form,
) -> Response<Body> {
    let group = connection.group();
    let stored = match crate::settings::load(&ctx.app.store).await {
        Ok(Some(stored)) => stored,
        Ok(None) => {
            let e = AppError::SettingsRecord("the database holds no settings record".to_string());
            return not_saved(ctx, group, &e);
        }
        Err(e) => return not_saved(ctx, group, &e),
    };
    let saver = Saver::Admin(&ctx.user.id);
    match connection_outcome(&ctx.app, saver, connection, form, &stored).await {
        Outcome::Saved { cleared } => {
            info!("{} saved the {} settings", saver.who(), group.slug());
            let said = if cleared { "cleared" } else { "saved" };
            redirect(&format!("{SETTINGS}?{said}={}", group.slug()))
        }
        Outcome::Unchanged => redirect(&format!("{SETTINGS}?unchanged={}", group.slug())),
        Outcome::Refused {
            status,
            errors,
            alert,
        } => {
            let refused = Refused {
                group,
                sent: Some(form),
                errors: &errors,
                alert: alert.as_deref(),
            };
            show(ctx, status, None, Some(refused)).await
        }
        Outcome::Move(change) => {
            // A move to another account leaves the copies that hold several films behind, and the
            // confirmation says how many (`account_move::plan`).
            let several_films = match change.as_ref() {
                PendingChange::Account { .. } => {
                    match crate::account_move::several_films_left_out(&ctx.app.store).await {
                        Ok(n) => n,
                        Err(e) => return not_saved(ctx, group, &e),
                    }
                }
                PendingChange::Server { .. } => 0,
            };
            confirmation(ctx, *change, several_films)
        }
        Outcome::Failed(e) => not_saved(ctx, group, &e),
    }
}

/// The save of `connection` from `form` by `saver`, over the record `stored`, as the record was
/// read when the save began. In order: read the form and refuse what it shows to be wrong against
/// the record; test the connection, with no lock held; then, under the saves lock, apply the form
/// to the record as it is stored then, decide whether it is the same account or server or a move,
/// and save, recording the identity in the same save. A move saves nothing and is handed back:
/// the Settings page asks the admin to confirm it, and setup makes it at once.
pub(crate) async fn connection_outcome(
    app: &AppState,
    saver: Saver<'_>,
    connection: Connection,
    form: &Form,
    stored: &Settings,
) -> Outcome {
    match connection {
        Connection::Debrid => debrid_save(app, saver, form, stored).await,
        Connection::Tmdb => tmdb_save(app, form, stored).await,
        Connection::Jellyfin => jellyfin_save(app, saver, form, stored).await,
    }
}

/// Decision 2 of Task 10: test what the record `stored` holds for `connection` once, with no lock
/// held, as a typed value is tested: the provider token, or the TMDB key. `Ok` with nothing stored
/// to test, and for Jellyfin, which setup can go on without. A test that fails is the refusal to
/// answer with, which says what the page says of a typed value.
pub(crate) async fn test_stored(
    app: &AppState,
    connection: Connection,
    stored: &Settings,
) -> Result<(), TestRefusal> {
    match connection {
        Connection::Debrid => {
            let Some((kind, token)) = stored.debrid.connection() else {
                return Ok(());
            };
            app.connections
                .test_debrid(kind, &token)
                .await
                .map(|_| ())
                .map_err(|failure| TestRefusal::of(Tested::Provider(kind), failure))
        }
        Connection::Tmdb => {
            let Some(key) = stored
                .tmdb
                .api_key
                .as_deref()
                .filter(|key| !key.trim().is_empty())
            else {
                return Ok(());
            };
            app.connections
                .test_tmdb(key)
                .await
                .map_err(|failure| TestRefusal::of(Tested::Tmdb, failure))
        }
        Connection::Jellyfin => Ok(()),
    }
}

/// What the test of a new provider token found: the provider and the token it tested, the id of
/// the account the token belongs to, what the library holds against that account, and whether
/// that came from the account's listing (`listed`) or only from `Store::has_owned`.
#[derive(Clone)]
struct TestedToken {
    kind: ProviderKind,
    token: String,
    account: String,
    library: LibraryIn,
    listed: bool,
}

/// The provider form's save, up to the decision under the lock ([`decide_debrid`]). Only a change
/// of the provider or the token is tested (decision 2 of the page), so that a provider that is down
/// does not stop an admin from correcting the release search.
async fn debrid_save(app: &AppState, saver: Saver<'_>, form: &Form, stored: &Settings) -> Outcome {
    let get = |name: &str| form.get(name).map(str::to_string);
    let parsed = match debrid_from_form(&get) {
        Ok(parsed) => parsed,
        Err(errors) => return Outcome::refused(errors),
    };
    let new = match parsed.apply(&stored.debrid) {
        Ok(new) => new,
        Err(errors) => return Outcome::refused(errors),
    };
    if new == stored.debrid {
        return Outcome::Unchanged;
    }
    let mut tested = None;
    if let Some((kind, token)) = new.connection() {
        if Some((kind, token.clone())) != stored.debrid.connection() {
            match test_token(app, stored, kind, &token).await {
                Ok(found) => tested = Some(found),
                Err(outcome) => return outcome,
            }
        }
    }
    // A token for another account is saved with no confirmation only because the library held no
    // copy when it was looked at. The save changes the account, so it is guarded as a move is
    // (decision 2 of the account move): under the run gate the library is looked at once more, and
    // a copy that arrived while the token was tested makes the change a move to confirm.
    if let Some(t) = tested
        .as_ref()
        .filter(|t| t.library == LibraryIn::Empty && changes_account(stored, t))
    {
        use crate::account_move::{save_over_empty_library, EmptyLibrarySave};
        // The save runs in a task of its own, so its change owns what it reads.
        let (form, tested) = (parsed.clone(), t.clone());
        let change = move |s: &mut Settings| decide_debrid(s, &form, Some(&tested));
        return match save_over_empty_library(app, change).await {
            EmptyLibrarySave::Saved => Outcome::Saved { cleared: false },
            EmptyLibrarySave::Busy => Outcome::busy(saver),
            EmptyLibrarySave::NotSaved(not) => settled(Err(not), false),
            // The test found the library empty, so no listing was compared with it: where the
            // listing would decide, the record counts as changed and the admin saves again.
            EmptyLibrarySave::HoldsCopy => {
                let holds = TestedToken {
                    library: LibraryIn::NotHeldByNewAccount,
                    listed: false,
                    ..t.clone()
                };
                settled(
                    app.change_settings(move |s| decide_debrid(s, &parsed, Some(&holds)))
                        .await,
                    false,
                )
            }
        };
    }
    // The save runs in a task of its own (`AppState::change_settings`), so its change owns what it
    // reads.
    settled(
        app.change_settings(move |s| decide_debrid(s, &parsed, tested.as_ref()))
            .await,
        false,
    )
}

/// Whether the token `t` tested is for another account than the one `stored` names, so that with
/// a copy in the library it would be a move: the other provider, an account other than the one the
/// record names, or one the record cannot compare by id and whose listing did not find the library
/// (`settings::debrid_change`).
fn changes_account(stored: &Settings, t: &TestedToken) -> bool {
    debrid_change(
        &stored.identity,
        &stored.debrid,
        t.kind,
        &t.account,
        LibraryIn::NotHeldByNewAccount,
    ) == DebridChange::Move
}

/// Rule 12 and decision 5 of the page for the token `token` of `kind`, with no lock held: what the
/// library holds against its account, from its listing when `settings::listing_decides` says the
/// listing is read and from `account_move::holds_copies` otherwise, so a release a move still
/// waits for counts as a copy, then the account it belongs to. A test that fails is the outcome to
/// answer with.
async fn test_token(
    app: &AppState,
    stored: &Settings,
    kind: ProviderKind,
    token: &str,
) -> Result<TestedToken, Outcome> {
    let connections = &app.connections;
    let listed = listing_decides(&stored.identity, &stored.debrid, kind);
    let library = if listed {
        match connections.library_in(&app.store, kind, token).await {
            Ok(library) => library,
            Err(AppError::Connection(failure)) => {
                return Err(Outcome::test_failed(Tested::Provider(kind), failure))
            }
            Err(e) => return Err(Outcome::Failed(e)),
        }
    } else {
        match crate::account_move::holds_copies(&app.store).await {
            Ok(false) => LibraryIn::Empty,
            // `debrid_change` reads no more than that the library holds a copy here; of the two
            // answers this one would be a move.
            Ok(true) => LibraryIn::NotHeldByNewAccount,
            Err(e) => return Err(Outcome::Failed(e)),
        }
    };
    let account = connections
        .test_debrid(kind, token)
        .await
        .map_err(|failure| Outcome::test_failed(Tested::Provider(kind), failure))?;
    Ok(TestedToken {
        kind,
        token: token.to_string(),
        account,
        library,
        listed,
    })
}

/// Under the saves lock: apply the provider form to the record as it is stored now (`s`). A
/// provider and token other than the record's must be the ones `tested` tested, or the record
/// changed meanwhile and nothing is saved; so must a record that the listing decides for, where the
/// test did not list the account. They are then the account the record holds, saved with the
/// account's id as the identity, or a move, which saves nothing and is handed back for the admin to
/// confirm (rule 14), inferred where the listing decided it.
fn decide_debrid(
    s: &mut Settings,
    form: &DebridForm,
    tested: Option<&TestedToken>,
) -> Result<(), Refusal> {
    let new = form.apply(&s.debrid).map_err(Refusal::Fields)?;
    let pair = new.connection();
    if pair != s.debrid.connection() {
        let Some(t) = tested.filter(|t| pair == Some((t.kind, t.token.clone()))) else {
            return Err(Refusal::Changed);
        };
        let listing_decides = listing_decides(&s.identity, &s.debrid, t.kind);
        if listing_decides && !t.listed {
            return Err(Refusal::Changed);
        }
        match debrid_change(&s.identity, &s.debrid, t.kind, &t.account, t.library) {
            DebridChange::Same => s.identity.debrid_account = Some(t.account.clone()),
            DebridChange::Move => {
                return Err(Refusal::Move(Box::new(PendingChange::Account {
                    kind: t.kind,
                    debrid: new,
                    account: t.account.clone(),
                    basis: if listing_decides {
                        Basis::Inferred
                    } else {
                        Basis::Known
                    },
                    against: s.debrid.clone(),
                })))
            }
        }
    }
    s.debrid = new;
    Ok(())
}

/// The TMDB form's save: a key typed is tested (rule 12), and a blank one, or the stored one,
/// changes nothing.
async fn tmdb_save(app: &AppState, form: &Form, stored: &Settings) -> Outcome {
    let Some(key) = tmdb_from_form(&|name| form.get(name).map(str::to_string)) else {
        return Outcome::Unchanged;
    };
    if stored.tmdb.api_key.as_deref().map(str::trim) == Some(key.as_str()) {
        return Outcome::Unchanged;
    }
    if let Err(failure) = app.connections.test_tmdb(&key).await {
        return Outcome::test_failed(Tested::Tmdb, failure);
    }
    settled(
        app.change_settings(move |s| {
            s.tmdb.api_key = Some(key);
            Ok(())
        })
        .await,
        false,
    )
}

/// What the test of a Jellyfin connection found: the values it tested, and the server's id and
/// version.
struct TestedServer {
    values: JellyfinSettings,
    info: crate::jellyfin_client::ServerInfo,
}

/// The Jellyfin form's save, up to the decision under the lock ([`decide_jellyfin`]). A change of
/// any of the three values is tested (rule 12). With no server id stored and a connection set, the
/// present server's id is read once through the held client, recorded, and used for the decision
/// (decision 6 of the page). Whether an admin has no local password is read just before the save
/// (rule 17), since the function the save applies cannot await; in setup no user exists, so
/// nothing is read and rule 17 refuses nothing, and a server older than Jellyfin 10.9 is not
/// refused either (decision 3 of Task 10).
async fn jellyfin_save(
    app: &AppState,
    saver: Saver<'_>,
    form: &Form,
    stored: &Settings,
) -> Outcome {
    let parsed = match jellyfin_from_form(&|name| form.get(name).map(str::to_string)) {
        Ok(parsed) => parsed,
        Err(errors) => return Outcome::refused(errors),
    };
    let new = match parsed.apply(&stored.jellyfin) {
        Ok(new) => new,
        Err(errors) => return Outcome::refused(errors),
    };
    if new == stored.jellyfin {
        return Outcome::Unchanged;
    }
    let mut tested = None;
    if let Some(c) = new.connection() {
        match crate::connections::test_jellyfin(&c.url, &c.api_key, &c.mount_path).await {
            Ok(info) => {
                tested = Some(TestedServer {
                    values: new.clone(),
                    info,
                })
            }
            Err(failure) => return Outcome::test_failed(Tested::Jellyfin, failure),
        }
    }
    let mut present = None;
    if stored.identity.jellyfin_server.is_none() && stored.jellyfin.connection().is_some() {
        if let Some((client, id)) = app.connections.present_server_id().await {
            if let Err(e) = app.record_identity(None, Some((client, id.clone()))).await {
                warn!("Which Jellyfin server the address names could not be recorded: {e}");
            }
            present = Some(id);
        }
    }
    let no_password = match saver {
        Saver::Admin(_) => match an_admin_has_no_password(&app.store).await {
            Ok(no_password) => no_password,
            Err(e) => return Outcome::Failed(e),
        },
        Saver::Setup => false,
    };
    let cleared = parsed == JellyfinForm::Clear;
    let refuse_old = matches!(saver, Saver::Admin(_));
    let read = stored.clone();
    settled(
        app.change_settings(move |s| {
            decide_jellyfin(
                s,
                &parsed,
                &read,
                tested.as_ref(),
                present.as_deref(),
                no_password,
                refuse_old,
            )
        })
        .await,
        cleared,
    )
}

/// Whether an admin has no local password (rule 17), read from the store
/// (`Store::try_all_users`); a read that fails is the store's error.
async fn an_admin_has_no_password(store: &crate::store::Store) -> Result<bool, AppError> {
    Ok(store
        .try_all_users()
        .await?
        .iter()
        .any(|u| u.role == Role::Admin && u.password_hash.is_none()))
}

/// Under the saves lock: apply the Jellyfin form to the record as it is stored now (`s`), which
/// `read` was when the save began. New values must be the ones `tested` tested, or the record
/// changed meanwhile and nothing is saved. With no server id in the record, `present`, the id the
/// held client read just now, stands for it while the record's Jellyfin values are still those it
/// was read through. `settings::jellyfin_change` then decides: the same server is saved with its
/// id as the identity, and a clear keeps the id, so a server set later is still told from this
/// one; a move saves nothing and is handed back for the admin to confirm (rule 16); and rule 17's
/// refusal is the sentence to show. With `refuse_old`, a move to a server whose version is known
/// to be older than `jellyfin_client::WRITES_FROM` is refused with [`JELLYFIN_TOO_OLD`], since the
/// writing of the watch state that follows a move needs it; a first connection and the same server
/// are not checked.
fn decide_jellyfin(
    s: &mut Settings,
    form: &JellyfinForm,
    read: &Settings,
    tested: Option<&TestedServer>,
    present: Option<&str>,
    an_admin_has_no_password: bool,
    refuse_old: bool,
) -> Result<(), Refusal> {
    let new = form.apply(&s.jellyfin).map_err(Refusal::Fields)?;
    if new == s.jellyfin {
        return Ok(());
    }
    let tested = match form {
        JellyfinForm::Clear => None,
        JellyfinForm::Set { .. } => match tested.filter(|t| t.values == new) {
            Some(t) => Some(t),
            None => return Err(Refusal::Changed),
        },
    };
    let server = tested.map(|t| t.info.id.as_str());
    let mut identity = s.identity.clone();
    if identity.jellyfin_server.is_none() && s.jellyfin == read.jellyfin {
        identity.jellyfin_server = present.map(str::to_string);
    }
    let change = jellyfin_change(&identity, &s.jellyfin, server, an_admin_has_no_password);
    match (change, server) {
        (Err(sentence), _) => Err(Refusal::Rule(sentence)),
        (Ok(JellyfinChange::Move), Some(_))
            if refuse_old && tested.is_some_and(|t| !t.info.takes_writes()) =>
        {
            Err(Refusal::Rule(JELLYFIN_TOO_OLD))
        }
        (Ok(JellyfinChange::Move), Some(server)) => {
            Err(Refusal::Move(Box::new(PendingChange::Server {
                jellyfin: new,
                server: server.to_string(),
                basis: if identity.jellyfin_server.is_none() {
                    Basis::Inferred
                } else {
                    Basis::Known
                },
            })))
        }
        // A move with no server to move to is nothing this page can confirm; `jellyfin_change`
        // never answers one, and saving it would move the service with no confirmation.
        (Ok(JellyfinChange::Move), None) => Err(Refusal::Changed),
        // The same server, or a clear, which `jellyfin_change` lets through as `Same`.
        (Ok(JellyfinChange::Same), _) => {
            s.identity.jellyfin_server = server.map(str::to_string).or(identity.jellyfin_server);
            s.jellyfin = new;
            Ok(())
        }
    }
}

/// The page that asks the admin to confirm `change`, a move: what it is, what it does (rules 30
/// to 35 for an account, 37 to 43 for a server), how many copies that hold several films a move to
/// another account leaves behind (`several_films`) when there are any, a form that sends only the
/// id the change is held under, and a way back. Nothing has been saved.
fn confirmation(ctx: &Ctx, change: PendingChange, several_films: u32) -> Response<Body> {
    let left_behind = several_films_to_confirm(several_films);
    let (heading, lead, points, go, stay) = match &change {
        PendingChange::Account { kind, basis, .. } => {
            let label = provider_label(*kind);
            (
                "Move the library to another account?",
                account_move_lead(label, *basis),
                account_move_points(label).to_vec(),
                "Move the library",
                "Keep the present account",
            )
        }
        PendingChange::Server { basis, .. } => (
            "Move to another Jellyfin server?",
            server_move_lead(*basis).to_string(),
            SERVER_MOVE_POINTS.map(str::to_string).to_vec(),
            "Move to this server",
            "Keep the present server",
        ),
    };
    info!(
        "User {} is asked to confirm a move to another {}",
        ctx.user.id,
        match change {
            PendingChange::Account { .. } => "debrid account",
            PendingChange::Server { .. } => "Jellyfin server",
        }
    );
    let id = ctx
        .moves
        .hold(&ctx.user.id, change, tokio::time::Instant::now());
    page(
        StatusCode::OK,
        layout(
            heading,
            Some(&ctx.user),
            Nav::Settings,
            html! {
                div.settings {
                    h1 { (heading) }
                    p { (lead) }
                    p { "When you confirm:" }
                    ul.move-points {
                        @for point in &points {
                            li { (point) }
                        }
                    }
                    @if let Some(left_behind) = &left_behind {
                        p.caution { (left_behind) }
                    }
                    // Confirming can wait on the library or on Jellyfin (finding 6).
                    form method="post" action=(CONFIRM) data-busy="Moving…" {
                        input type="hidden" name="move" value=(id);
                        button.primary type="submit" { (go) }
                    }
                    p.alone { a href=(SETTINGS) { (stay) } }
                }
            },
        ),
    )
}

/// `POST /ui/settings/confirm`: the admin confirms the move held under the form's `move` id. One
/// that is unknown, used, expired or another admin's is refused, and the admin is sent back to the
/// Settings page with a notice; nothing changes. `session` is the session that sent the form.
pub(super) async fn confirm(ctx: &Ctx, form: &Form, session: Option<&str>) -> Response<Body> {
    let now = tokio::time::Instant::now();
    let Some(change) = form
        .get("move")
        .and_then(|id| ctx.moves.take(id, &ctx.user.id, now))
    else {
        return redirect(&format!("{SETTINGS}?confirmation=gone"));
    };
    match change {
        PendingChange::Account {
            debrid,
            account,
            against,
            ..
        } => start_account_move(ctx, debrid, account, against).await,
        PendingChange::Server {
            jellyfin, server, ..
        } => start_server_move(ctx, jellyfin, server, session).await,
    }
}

/// Start the move to another debrid account that the admin confirmed (rules 30 to 36), with the
/// provider group's new values `debrid` and the account's id `account` (`account_move::start`).
/// Once it has switched, the admin is sent back to the Settings page, which shows how far the move
/// has got. A record whose provider group is no longer `against`, the one the move was decided
/// against, as after a save of the release search from another tab, answers 409 with [`CHANGED`]
/// and changes nothing. A library that stays busy past the bound answers 503 and saves nothing;
/// any other failure answers as a save that failed does.
async fn start_account_move(
    ctx: &Ctx,
    debrid: DebridSettings,
    account: String,
    against: DebridSettings,
) -> Response<Body> {
    use crate::account_move::Started;
    match crate::account_move::start(&ctx.app, debrid, account, against).await {
        Ok(Started::Made) => {
            info!(
                "User {} confirmed a move to another debrid account",
                ctx.user.id
            );
            redirect(&format!("{SETTINGS}?saved={}", Group::Debrid.slug()))
        }
        Ok(Started::ChangedMeanwhile) => {
            info!(
                "User {} confirmed a move to another debrid account, and the provider settings \
                 had changed since the form was sent; nothing was saved",
                ctx.user.id
            );
            message(
                StatusCode::CONFLICT,
                Some(&ctx.user),
                "Settings changed",
                html! { (CHANGED) " " a href=(SETTINGS) { "Back to the settings." } },
            )
        }
        Err(AppError::LibraryBusy) => message(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(&ctx.user),
            "Library busy",
            html! { (MOVE_BUSY) " " a href=(SETTINGS) { "Back to the settings." } },
        ),
        Err(e) => not_saved(ctx, Group::Debrid, &e),
    }
}

/// Make the move to another Jellyfin server that the admin confirmed (rules 37 to 39), with the
/// Jellyfin group's new values `jellyfin` and the new server's id `server`. With no lock held, it
/// first reads the new server's users, id and version through a client built for those values,
/// within `connections::TEST_BOUND`; a server that does not give them starts no move and the page
/// says so (503). A server that now answers another id than `server`, read up to ten minutes
/// earlier, starts no move either (409, [`SERVER_MOVE_OTHER`]), nor does one older than
/// `jellyfin_client::WRITES_FROM` (400, [`JELLYFIN_TOO_OLD`]); a version that cannot be read refuses
/// nothing. The move is then `jellyfin_move::move_to_server`. Once it is made, the session that sent
/// the confirmation keeps the admin signed in if the move moved their own link, and the page lists
/// who was linked again and who was not, by name. Rule 38's refusal answers 400 with its sentence,
/// a Jellyfin sync that stays busy past the bound answers 503, and a record that already names the
/// server saves the values and leads back to the Settings page. Any other failure answers as a save
/// that failed does. Nothing is written to either server here.
async fn start_server_move(
    ctx: &Ctx,
    jellyfin: JellyfinSettings,
    server: String,
    session: Option<&str>,
) -> Response<Body> {
    use crate::jellyfin_move::{move_to_server, ServerMove};
    let back = || html! { " " a href=(SETTINGS) { "Back to the settings." } };
    let Ok((accounts, info)) = new_server_reading(&jellyfin).await else {
        info!(
            "User {} confirmed a move to another Jellyfin server whose users could not be read; \
             nothing was saved",
            ctx.user.id
        );
        return message(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(&ctx.user),
            "Jellyfin not reached",
            html! { (SERVER_MOVE_UNREAD) (back()) },
        );
    };
    if !crate::jellyfin_client::same_id(&info.id, &server) {
        info!(
            "User {} confirmed a move to another Jellyfin server, and the server at that address \
             is now another; nothing was saved",
            ctx.user.id
        );
        return message(
            StatusCode::CONFLICT,
            Some(&ctx.user),
            "Another server",
            html! { (SERVER_MOVE_OTHER) (back()) },
        );
    }
    if !info.takes_writes() {
        return message(
            StatusCode::BAD_REQUEST,
            Some(&ctx.user),
            "Jellyfin too old",
            html! { (JELLYFIN_TOO_OLD) (back()) },
        );
    }
    match move_to_server(&ctx.app, jellyfin, server, accounts, ctx.now).await {
        Ok(ServerMove::Moved(relinked)) => {
            info!(
                "User {} confirmed a move to another Jellyfin server",
                ctx.user.id
            );
            keep_session(&ctx.app.store, &ctx.user.id, session, &relinked).await;
            moved_page(ctx, &relinked)
        }
        Ok(ServerMove::Saved) => redirect(&format!("{SETTINGS}?saved={}", Group::Jellyfin.slug())),
        Ok(ServerMove::Refused(sentence)) => message(
            StatusCode::BAD_REQUEST,
            Some(&ctx.user),
            "Not moved",
            html! { (sentence) " " a href=(SETTINGS) { "Back to the settings." } },
        ),
        Err(AppError::LibraryBusy) => message(
            StatusCode::SERVICE_UNAVAILABLE,
            Some(&ctx.user),
            "Jellyfin sync busy",
            html! { (SERVER_MOVE_BUSY) " " a href=(SETTINGS) { "Back to the settings." } },
        ),
        Err(e) => not_saved(ctx, Group::Jellyfin, &e),
    }
}

/// Step 1 of a move to another Jellyfin server: the users of the server `jellyfin` names, then its
/// id and version (`JellyfinClient::server_info`), read with a client of its own (GET requests
/// only) within `connections::TEST_BOUND`. `Err` when the values build no client, the server does
/// not answer, or it refuses the key.
async fn new_server_reading(
    jellyfin: &JellyfinSettings,
) -> Result<
    (
        Vec<crate::jellyfin_client::JellyfinUser>,
        crate::jellyfin_client::ServerInfo,
    ),
    (),
> {
    let c = jellyfin.connection().ok_or(())?;
    let client = crate::jellyfin_client::JellyfinClient::new(c.url, c.api_key, c.mount_path)
        .map_err(|_| ())?;
    let read = async { Ok::<_, AppError>((client.users().await?, client.server_info().await?)) };
    match tokio::time::timeout(crate::connections::TEST_BOUND, read).await {
        Ok(Ok(reading)) => Ok(reading),
        Ok(Err(e)) => {
            info!("The new Jellyfin server could not be read: {e}");
            Err(())
        }
        Err(_) => Err(()),
    }
}

/// After a move that moved the confirming admin's own link, which raised their credentials version
/// and so ended their sessions, the session that sent the confirmation (`session`, the admin being
/// `user_id`) takes the new version, so they stay signed in, as the users page keeps the session of
/// an admin who changes their own way of signing in. It does so only when the move wrote this
/// admin's record (`relinked`), the session held the version that record had just before the move
/// wrote it, and the stored record still holds the version the move wrote; a session another
/// change ended stays ended. A failure is logged at warn; the move stands.
async fn keep_session(
    store: &crate::store::Store,
    user_id: &str,
    session: Option<&str>,
    relinked: &crate::users::Relinked,
) {
    let Some(token) = session else {
        return;
    };
    let Some(written) = relinked.records.iter().find(|r| r.id == user_id) else {
        return;
    };
    let Some(&before) = relinked.before.get(user_id) else {
        return;
    };
    let (Some(user), Some(mut own)) = (
        store.get_user(user_id.to_string()).await,
        store.get_session(token.to_string()).await,
    ) else {
        return;
    };
    if own.user_id != user.id
        || own.credentials_version != before
        || user.credentials_version != written.credentials_version
    {
        return;
    }
    own.credentials_version = written.credentials_version;
    if let Err(e) = store.put_session(token.to_string(), own).await {
        warn!("The move to another Jellyfin server was made, but the session that confirmed it was not kept: {e}");
    }
}

/// The page a move to another Jellyfin server answers with: that it is made, who was linked again
/// and who was not (rule 37), by their names in the service, and the way to the users page.
fn moved_page(ctx: &Ctx, relinked: &crate::users::Relinked) -> Response<Body> {
    let heading = "Moved to another Jellyfin server";
    page(
        StatusCode::OK,
        layout(
            heading,
            Some(&ctx.user),
            Nav::Settings,
            html! {
                div.settings {
                    h1 { (heading) }
                    p { (SERVER_MOVE_DONE) }
                    @if !relinked.linked.is_empty() {
                        p { (SERVER_MOVE_LINKED) }
                        ul { @for name in &relinked.linked { li { (name) } } }
                    }
                    @if !relinked.unlinked.is_empty() {
                        p { (SERVER_MOVE_UNLINKED) }
                        ul { @for name in &relinked.unlinked { li { (name) } } }
                        p { "Link them on the " a href="/ui/users" { "users page" } "." }
                    }
                    p.alone { a href=(SETTINGS) { "Back to the settings." } }
                }
            },
        ),
    )
}

/// What the page, and setup's connections screen, say above a connection's form while what the
/// record holds for it built no client in `connections`: a token, a release search or a Jellyfin
/// connection that is set but cannot be used.
pub(crate) fn unusable(
    connections: &crate::connections::Connections,
    group: Group,
    stored: &Settings,
) -> Vec<&'static str> {
    let mut said = Vec::new();
    match group {
        Group::Debrid => {
            let token_set = secret_is_set(stored, "token");
            if token_set && connections.provider.get().is_none() {
                said.push(TOKEN_UNUSABLE);
            }
            let search_set =
                secret_is_set(stored, "scraper_addon_url") || stored.debrid.connection().is_some();
            if search_set && connections.scraper.get().is_none() {
                said.push(SEARCH_UNUSABLE);
            }
        }
        Group::Jellyfin
            if stored.jellyfin.connection().is_some() && connections.jellyfin.get().is_none() =>
        {
            said.push(JELLYFIN_UNUSABLE);
        }
        _ => {}
    }
    said
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::super::*;
    use super::*;
    use crate::settings::{JELLYFIN_CHANGE_REFUSED, SETTINGS_KEY};
    use crate::store::Store;
    use crate::test_loopback::{serve, serve_fn, Loopback, Reply, Step};
    use crate::ui::test_support::*;
    use crate::users::Role;
    use hyper::StatusCode;
    use std::sync::Arc;

    /// The account ids, which no response and no log line may hold.
    const ACCOUNT_IDS: [&str; 3] = ["7340001", "7340002", "7340003"];

    /// The sentences of a move and of its confirmation, in their words: the other tests check each
    /// against its constant or function, so a change of words shows here.
    #[test]
    fn the_sentences_of_a_move_read_as_written() {
        assert_eq!(
            CONFIRMATION_GONE,
            "That confirmation can no longer be used: it was used already, it is more than ten \
             minutes old, it is another admin's, or DMM does not know it, as after a restart. \
             Nothing was changed."
        );
        assert_eq!(
            MOVE_BUSY,
            "The library was busy for 45 seconds, so it was not moved and nothing was saved. Save \
             the debrid service form again to be asked once more."
        );
        assert_eq!(
            SERVER_MOVE_DONE,
            "DMM now uses the new Jellyfin server. What each linked user has watched is written \
             to it over the next syncs, for every item it holds."
        );
        assert_eq!(
            SERVER_MOVE_UNREAD,
            "The new Jellyfin server did not give its users, so DMM did not move to it and \
             nothing was saved. Save the Jellyfin form again to be asked once more."
        );
        assert_eq!(
            SERVER_MOVE_OTHER,
            "The Jellyfin server at that address is no longer the one the form was sent for, so \
             DMM did not move and nothing was saved. Save the Jellyfin form again."
        );
        assert_eq!(
            SERVER_MOVE_BUSY,
            "The Jellyfin sync was busy for 45 seconds, so DMM did not move to the new server and \
             nothing was saved. Save the Jellyfin form again to be asked once more."
        );
        assert_eq!(
            JELLYFIN_TOO_OLD,
            "That Jellyfin server runs a version older than 10.9. Moving to it needs 10.9 or \
             later, because DMM then writes what each user has watched to it, so nothing was \
             saved."
        );
        assert_eq!(
            account_move_lead("TorBox", Basis::Inferred),
            "DMM has no record of which account the library is in, and the TorBox account this \
             token belongs to holds half of the library's copies or fewer, so saving it moves the \
             library to that account. Nothing has been saved yet."
        );
        assert_eq!(
            server_move_lead(Basis::Known),
            "This address and key lead to another Jellyfin server than the one DMM uses now, so \
             saving them moves DMM to that server. Nothing has been saved yet."
        );
        assert_eq!(
            server_move_lead(Basis::Inferred),
            "DMM has no record of which Jellyfin server it uses now, so it cannot tell whether \
             this address and key lead to the same one, and saving them moves DMM to the server \
             they lead to. Nothing has been saved yet."
        );
        let points = account_move_points("TorBox");
        assert_eq!(
            points[0],
            "DMM notes every copy in the library: its release, its title and the episodes it \
             holds. A copy of a title that is leaving is not noted, so it is not brought over."
        );
        assert_eq!(
            points[2],
            "It asks the new account for each noted release in turn, as fast as TorBox allows. A \
             release the new account supplies is checked like any release that is fetched, and \
             takes the place the old copy had: the same title and the same episodes."
        );
        assert_eq!(
            points[4],
            "Whatever the new account already holds joins the library, as a copy added at the \
             debrid service does."
        );
        // The Settings page may name the debrid service, as these points do.
        for point in &points {
            crate::ui::html::wording::assert_wording_naming(
                &format!("<p>{point}</p>"),
                crate::ui::html::wording::SETTINGS_NAMES,
            );
        }
    }

    /// A fake Jellyfin server whose id is `id`. It takes the keys `jf-key` and `jf-new`, refuses
    /// any other with a 401, lists one user and gives its information, and answers any other read
    /// with an empty list.
    async fn fake_jellyfin_server(id: &'static str) -> Loopback {
        serve_fn(move |req| {
            if !(req.contains("Token=\"jf-key\"") || req.contains("Token=\"jf-new\"")) {
                return Reply::json(401, "{}");
            }
            match req.split(' ').nth(1).unwrap_or_default() {
                "/Users" => Reply::json(200, r#"[{"Name":"sam","Id":"jf-sam"}]"#),
                "/System/Info" => {
                    Reply::json(200, format!(r#"{{"ServerName":"home","Id":"{id}"}}"#))
                }
                _ => Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#),
            }
        })
        .await
    }

    /// [`record`] with the account its token `tb` belongs to recorded as its identity.
    fn connected() -> Settings {
        let mut s = record();
        s.identity.debrid_account = Some("7340001".into());
        s
    }

    /// [`connected`] with Jellyfin at `server`, with the key `jf-key` and the folder `/media`,
    /// and `server_id` recorded as its identity when given.
    fn with_jellyfin(server: &Loopback, server_id: Option<&str>) -> Settings {
        let mut s = connected();
        s.jellyfin.url = Some(server.base.clone());
        s.jellyfin.api_key = Some("jf-key".into());
        s.jellyfin.rclone_mount_path = Some("/media".into());
        s.identity.jellyfin_server = server_id.map(str::to_string);
        s
    }

    /// A Jellyfin client for `server`, as the holder holds it while the record names that server.
    fn jellyfin_client_for(server: &Loopback) -> Arc<crate::jellyfin_client::JellyfinClient> {
        Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                server.base.clone(),
                "jf-key".into(),
                "/media".into(),
            )
            .unwrap(),
        )
    }

    /// The Jellyfin form for `server`, with `key` typed.
    fn jellyfin_form(server: &str, key: &str) -> String {
        format!("jellyfin_url={server}&jellyfin_api_key={key}&jellyfin_rclone_mount_path=%2Fmedia")
    }

    /// A copy of a film in the library, as an owned record for `hash`.
    async fn own(store: &Store, hash: &str) {
        let record = crate::store::OwnedRecord {
            request: crate::store::AcquireRequest {
                imdb_id: "tt0000001".into(),
                tmdb_id: 1,
                kind: crate::scraper::MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: None,
                metadata: crate::vfs::MediaMetadata {
                    title: "Film".into(),
                    year: Some("2001".into()),
                    media_type: crate::vfs::MediaType::Movie,
                    external_id: Some("tmdb:1".into()),
                },
            },
            provenance: crate::store::Provenance { entries: vec![] },
            added_at: 0,
            status: crate::store::OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        store.put_owned(hash.to_string(), record).await.unwrap();
    }

    /// B-M1 of the final review: a confirmation of a move sent after another save of the provider
    /// group, here the release search's interval from another tab, answers 409 with the sentence
    /// that the settings changed meanwhile, and changes nothing: the save in between is kept, the
    /// account is not switched and the library keeps its copy.
    #[tokio::test]
    async fn a_move_confirmed_after_another_save_of_the_provider_group_changes_nothing() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        let id = move_id(&body_text(resp).await);
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=&scraper_min_interval_ms=4000",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let between = f.store.raw_ui_setting_row(SETTINGS_KEY);

        let resp = f.post(CONFIRM, &format!("move={id}")).await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(body.contains(CHANGED), "{body}");
        assert_page_wording(&body);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), between);
        assert_eq!(f.stored().await.debrid.scraper_min_interval_ms, 4_000);
        assert_eq!(f.stored().await.debrid.token.as_deref(), Some("tb"));
        assert_eq!(f.app.connections.account_changes(), 0);
        assert!(f.store.has_owned().await.unwrap());
    }

    /// C-M4 of the final review: right after a switch every release waits in the move and the
    /// library holds no copy. A token for yet another account then asks for a confirmation, as a
    /// move does while the library holds a copy, and nothing is saved or switched.
    #[tokio::test]
    async fn during_a_move_a_token_for_another_account_asks_to_confirm_a_move() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let moving = crate::account_move::MoveState {
            waiting: vec![crate::account_move::MoveItem {
                hash: "aaaa".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::account_move::save_state(&f.store, &moving)
            .await
            .unwrap();
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("<h1>Move the library to another account?</h1>"),
            "{body}"
        );
        // The confirming button is the page's one filled button, in the accent: a move deletes
        // nothing (finding 13).
        assert!(
            body.contains(r#"<button class="primary" type="submit">Move the library</button>"#),
            "{body}"
        );
        assert_eq!(filled_buttons(&body), ["Move the library"], "{body}");
        // Finding 6: confirming can wait on the library for 45 seconds, or on Jellyfin, so the form
        // carries the words its button shows meanwhile.
        assert_eq!(busy_words_of(&body, CONFIRM).as_deref(), Some("Moving…"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.app.connections.account_changes(), 0);
    }

    /// Identify the copy `hash` as a release that holds two films, each of feature size.
    async fn holds_several_films(store: &Store, hash: &str) {
        let video = |id, name: &str| crate::rd_client::TorrentFile {
            id,
            path: format!("/{name}.2001.1080p.mkv"),
            bytes: 900_000_000,
            selected: 1,
        };
        let info = crate::rd_client::TorrentInfo {
            id: hash.into(),
            hash: hash.into(),
            filename: "Films.1-2".into(),
            status: "downloaded".into(),
            files: vec![video(1, "Film.One"), video(2, "Film.Two")],
            ..Default::default()
        };
        let metadata = crate::vfs::MediaMetadata {
            title: "Film".into(),
            year: Some("2001".into()),
            media_type: crate::vfs::MediaType::Movie,
            external_id: Some("tmdb:1".into()),
        };
        store
            .put_matches(vec![(hash.into(), info, metadata)])
            .await
            .unwrap();
    }

    /// C-I1 of the final review: the confirmation of a move says how many copies that hold
    /// several films the move leaves in the present account, and that the admin can add them to
    /// the new account by hand. Once the move is made, its line on the Settings page gives the
    /// count, in the singular for one. A library with no such copy hears nothing of them on either
    /// page. Neither page uses the words the pages avoid.
    #[tokio::test]
    async fn a_move_says_how_many_copies_of_several_films_it_leaves_out() {
        let several = "The library holds 2 copies that each hold several films. The move does not \
                       bring them over: they stay in the present account, and you can add them to \
                       the new account by hand, where DMM takes them up as it takes up anything \
                       already in an account.";
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        for hash in ["aaaa", "bbbb"] {
            own(&f.store, hash).await;
            holds_several_films(&f.store, hash).await;
        }
        own(&f.store, "cccc").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        let body = body_text(resp).await;
        assert!(body.contains(several), "{body}");
        assert_page_wording(&body);
        let resp = f.post(CONFIRM, &format!("move={}", move_id(&body))).await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains(
                "2 copies that hold several films were not brought over: they stay in the old \
                 account, and you can add them to the new account by hand."
            ),
            "{body}"
        );
        assert_page_wording(&body);
        let finished = crate::account_move::MoveState {
            several_films_left: 1,
            ..Default::default()
        };
        crate::account_move::save_state(&f.store, &finished)
            .await
            .unwrap();
        let (_, body) = f.get("/ui/settings").await;
        assert!(
            body.contains(
                "1 copy that holds several films was not brought over: it stays in the old \
                 account, and you can add it to the new account by hand."
            ),
            "{body}"
        );

        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        let body = body_text(resp).await;
        assert!(!body.contains("several films"), "{body}");
        let resp = f.post(CONFIRM, &format!("move={}", move_id(&body))).await;
        let (_, body) = f.get(location(&resp)).await;
        assert!(body.contains(r#"id="move""#), "{body}");
        assert!(!body.contains("several films"), "{body}");
    }

    /// The id the confirmation on `body` sends.
    fn move_id(body: &str) -> String {
        let marker = r#"name="move" value=""#;
        let at = body
            .find(marker)
            .unwrap_or_else(|| panic!("no move id: {body}"))
            + marker.len();
        body[at..at + body[at..].find('"').unwrap()].to_string()
    }

    /// The form that confirms the move on `body`.
    fn confirmation_form(body: &str) -> &str {
        let start = body
            .find(&format!(r#"<form method="post" action="{CONFIRM}""#))
            .unwrap_or_else(|| panic!("no confirmation form: {body}"));
        &body[start..start + body[start..].find("</form>").unwrap()]
    }

    /// The sentence above a refused form.
    fn alert(body: &str) -> &str {
        let marker = r#"<p class="problem" role="alert">"#;
        let at = body
            .find(marker)
            .unwrap_or_else(|| panic!("no alert: {body}"))
            + marker.len();
        &body[at..at + body[at..].find("</p>").unwrap()]
    }

    /// Rule 8 and review focus 4: no response holds a secret, stored or typed, nor an account or a
    /// server id: not the plain page, nor a page drawn after a valid save, a refused one or a move
    /// to confirm; nor does a log line. Each secret field says "Set" or "Not set" instead.
    #[tokio::test]
    async fn no_response_or_log_line_holds_a_stored_or_a_typed_secret() {
        let jellyfin = fake_jellyfin_server("5e7ver-1d").await;
        let mut stored = with_jellyfin(&jellyfin, Some("5e7ver-1d"));
        stored.debrid.token = Some("tok-same".into());
        stored.debrid.scraper_addon_url =
            Some("https://addon.example/torbox=addon-st0red/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://user:pr0xy-st0red@proxy.lan:3128".into());
        stored.tmdb.api_key = Some("tmdb-st0red".into());
        stored.jellyfin.api_key = Some("jf-key".into());
        let f = fixture_with(&stored).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&jellyfin)));
        let _fakes = Fakes::start(&f).await;
        let secrets = [
            "tok-same",
            "addon-st0red",
            "pr0xy-st0red",
            "tmdb-st0red",
            "jf-key",
            "5e7ver-1d",
            "tok-unknown",
            "addon-typ3d",
            "tmdb-typ3d",
            "jf-typ3d",
            "tok-other",
        ];
        let holds_none = |what: &str, body: &str| {
            for secret in secrets.iter().chain(&ACCOUNT_IDS) {
                assert!(!body.contains(secret), "{what}: {secret}: {body}");
            }
        };
        let (_, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            let (status, body) = f.get("/ui/settings").await;
            assert_eq!(status, StatusCode::OK);
            holds_none("the page", &body);
            for field in [
                "token",
                "scraper_addon_url",
                "scraper_proxy_url",
                "tmdb_api_key",
                "jellyfin_api_key",
            ] {
                assert!(block(&body, field).contains(">Set<"), "{field}: {body}");
                let tag = control(&body, field);
                assert!(tag.contains(r#"type="password""#), "{tag}");
                assert!(!tag.contains("value="), "{tag}");
            }
            // The address and the folder Jellyfin reads are no secrets, and are shown.
            assert!(control(&body, "jellyfin_url").contains(&jellyfin.base));

            // Refused: a token the provider turns down, typed with the address again.
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    "provider=torbox&token=tok-unknown\
                     &scraper_addon_url=https://addon.example/torbox=addon-typ3d/manifest.json",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            holds_none("a refused token", &body_text(resp).await);
            let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=tmdb-typ3d").await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            holds_none("a refused key", &body_text(resp).await);
            let resp = f
                .post(
                    "/ui/settings/jellyfin",
                    &jellyfin_form(&jellyfin.base, "jf-typ3d"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            holds_none("a refused Jellyfin key", &body_text(resp).await);

            // A move to confirm: a token for another account, with the library holding a copy.
            own(&f.store, "aaaa").await;
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    "provider=torbox&token=tok-other&scraper_addon_url_clear=on",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::OK);
            holds_none("a move to confirm", &body_text(resp).await);

            // Saved: the same account's token, with the address typed again.
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    "provider=torbox&token=tb\
                     &scraper_addon_url=https://addon.example/torbox=addon-typ3d/manifest.json",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let (_, body) = f.get(location(&resp)).await;
            holds_none("the page after a save", &body);
            assert!(body.contains(r#"class="notice good""#), "{body}");
        })
        .await;
        holds_none("the log", &logs);

        // With none stored, each says "Not set".
        let f = fixture_with(&Settings::default()).await;
        let (_, body) = f.get("/ui/settings").await;
        for field in [
            "token",
            "scraper_addon_url",
            "scraper_proxy_url",
            "tmdb_api_key",
            "jellyfin_api_key",
        ] {
            assert!(block(&body, field).contains(">Not set<"), "{field}: {body}");
        }
    }

    /// Rule 8: a blank secret field keeps the stored secret, and a save that changes only the
    /// release search's interval tests nothing (decision 2); the clear boxes remove the address,
    /// the proxy and the Jellyfin connection, which keeps the server's id. A form sent with
    /// nothing changed saves nothing and says so.
    #[tokio::test]
    async fn a_blank_secret_keeps_the_stored_one_and_a_clear_removes_an_optional_one() {
        let jellyfin = fake_jellyfin_server("srv-a").await;
        let mut stored = with_jellyfin(&jellyfin, Some("srv-a"));
        stored.debrid.scraper_addon_url = Some("https://addon.example/manifest.json".into());
        stored.debrid.scraper_proxy_url = Some("http://proxy.lan:3128".into());
        let f = fixture_with(&stored).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&jellyfin)));
        let fakes = Fakes::start(&f).await;

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=&scraper_addon_url=&scraper_proxy_url=\
                 &scraper_min_interval_ms=2500",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let now = f.stored().await;
        assert_eq!(
            now.debrid,
            crate::settings::DebridSettings {
                scraper_min_interval_ms: 2_500,
                ..stored.debrid.clone()
            }
        );
        assert!(fakes.provider.heads().is_empty(), "nothing was tested");

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_addon_url_clear=on&scraper_proxy_url_clear=on\
                 &scraper_min_interval_ms=2500",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let now = f.stored().await;
        assert_eq!(now.debrid.scraper_addon_url, None);
        assert_eq!(now.debrid.scraper_proxy_url, None);
        assert_eq!(now.debrid.token.as_deref(), Some("tb"));
        assert!(fakes.provider.heads().is_empty(), "nothing was tested");

        // Nothing changed: the notice says so, and nothing is tested.
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for (path, form, named) in [
            (
                "/ui/settings/debrid",
                "provider=torbox&token=&scraper_min_interval_ms=2500",
                "debrid service and release search",
            ),
            ("/ui/settings/tmdb", "tmdb_api_key=", "TMDB"),
            ("/ui/settings/tmdb", "tmdb_api_key=k", "TMDB"),
            (
                "/ui/settings/jellyfin",
                &jellyfin_form(&jellyfin.base, ""),
                "Jellyfin",
            ),
        ] {
            let resp = f.post(path, form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path} {form}");
            let (_, body) = f.get(location(&resp)).await;
            assert!(
                body.contains(&format!(
                    "Nothing in the {named} settings was changed, so nothing was saved."
                )),
                "{path} {form}: {body}"
            );
        }
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(fakes.provider.heads().is_empty() && fakes.tmdb.requests().is_empty());
        assert_eq!(jellyfin.heads().len(), 0, "Jellyfin was not tested");

        // A clear removes the three Jellyfin values and keeps the server's id.
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &format!("jellyfin_clear=on&{}", jellyfin_form(&jellyfin.base, "")),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?cleared=jellyfin");
        let now = f.stored().await;
        assert_eq!(now.jellyfin, crate::settings::JellyfinSettings::default());
        assert_eq!(now.identity.jellyfin_server.as_deref(), Some("srv-a"));
        assert!(
            f.app.jellyfin_client.get().is_none(),
            "Jellyfin is no longer used"
        );
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains("The Jellyfin connection is cleared, and DMM no longer uses Jellyfin."),
            "{body}"
        );
        assert_page_wording(&body);
    }

    /// Rule 12: a token, a key or a Jellyfin connection that fails its test saves nothing, and the
    /// page says why in a sentence that names the connection and holds nothing typed (decision 8).
    #[tokio::test]
    async fn a_connection_that_fails_its_test_saves_nothing_and_says_why() {
        let jellyfin = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let provider = f.app.connections.provider.get().unwrap();

        for (provider_name, label) in [("torbox", "TorBox"), ("realdebrid", "Real-Debrid")] {
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    &format!(
                        "provider={provider_name}&token=tok-unknown&scraper_min_interval_ms=3000"
                    ),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{label}");
            let body = body_text(resp).await;
            assert!(
                block(&body, "token").contains(&format!(
                    r#"<p class="problem" id="token-error">That token cannot be used with {label}, so nothing was saved. Check that it was copied in full.</p>"#
                )),
                "{label}: {body}"
            );
            assert_eq!(alert(&body), REFUSED);
            assert!(control(&body, "scraper_min_interval_ms").contains(r#"value="3000""#));
            assert!(options(&body, "provider")
                .contains(&format!(r#"<option value="{provider_name}" selected>"#)));
        }

        let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=key-bad").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "tmdb_api_key").contains(
                "That key cannot be used with TMDB, so nothing was saved. Check that it was \
                 copied in full."
            ),
            "{body}"
        );

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&jellyfin.base, "jf-wrong"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert_eq!(
            alert(&body),
            "That address and key cannot be used with Jellyfin, so nothing was saved. Check \
             that the address starts with http:// or https:// and that the key was copied in \
             full."
        );
        assert!(
            control(&body, "jellyfin_url").contains(&jellyfin.base),
            "kept"
        );
        assert!(!control(&body, "jellyfin_api_key").contains("value="));
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form("jellyfin.lan:8096", "jf-key"),
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "an address with no scheme"
        );

        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        assert!(Arc::ptr_eq(
            &f.app.connections.provider.get().unwrap(),
            &provider
        ));
    }

    /// Review focus 5: a provider that cannot be reached during the token's test, or during the
    /// listing of its account, saves nothing and says the provider could not be reached; TMDB and
    /// Jellyfin the same. Each answers 503.
    #[tokio::test]
    async fn a_service_that_cannot_be_reached_saves_nothing_and_says_so() {
        let f = fixture_with(&connected()).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let unreachable = "TorBox could not be reached, so the token could not be tested and \
                           nothing was saved. Try again later.";
        let down = serve(Vec::new(), Some(Step::json(503, "{}"))).await;
        let closed = serve(Vec::new(), None).await;
        for provider in [down, closed] {
            let _fakes = Fakes::with_provider(&f, provider).await;
            let resp = f
                .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
                .await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(alert(&body_text(resp).await), unreachable);
        }

        let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=key-busy").await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            alert(&body_text(resp).await),
            "TMDB could not be reached, so the key could not be tested and nothing was saved. \
             Try again later."
        );
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form("http://127.0.0.1:9", "jf-key"),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            alert(&body_text(resp).await),
            "Jellyfin could not be reached at that address, so the connection could not be \
             tested and nothing was saved. Check the address, or try again later."
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Review focus 5: a provider that takes the connection and never answers saves nothing, and
    /// the page answers within the test's bound; one whose account is read and whose listing then
    /// fails (the record holds no account, so the listing decides) saves nothing either.
    #[tokio::test(start_paused = true)]
    async fn a_provider_that_does_not_answer_saves_nothing_within_the_tests_bound() {
        let f = fixture_with(&connected()).await;
        let hang = serve(Vec::new(), Some(Step::HangUntilClosed)).await;
        let _fakes = Fakes::with_provider(&f, hang).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let started = tokio::time::Instant::now();
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert!(
            started.elapsed() <= crate::connections::TEST_BOUND + std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(alert(&body_text(resp).await).starts_with("TorBox could not be reached"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let f = fixture_with(&record()).await;
        own(&f.store, "aaaa").await;
        let listing_down = serve_fn(|req| {
            if req.contains("/torrents/mylist") {
                Reply::json(503, "{}")
            } else {
                fake_provider(req, &[])
            }
        })
        .await;
        let fakes = Fakes::with_provider(&f, listing_down).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(alert(&body_text(resp).await).starts_with("TorBox could not be reached"));
        assert!(
            fakes
                .provider
                .heads()
                .iter()
                .any(|h| h.contains("/torrents/mylist")),
            "the listing was asked"
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// Rule 14: a token for another account while the library holds a copy is not saved. The
    /// page answers with a confirmation that says what a move does (rules 30 to 35), whose form
    /// carries only the id of the change held in memory, and no response holds the token. The
    /// same token while the library is empty is saved at once, with its account recorded.
    #[tokio::test]
    async fn a_token_for_another_account_asks_to_confirm_a_move_while_the_library_holds_a_copy() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let config = f.app.config.get();
        let provider = f.app.connections.provider.get().unwrap();
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("<h1>Move the library to another account?</h1>"),
            "{body}"
        );
        assert!(
            body.contains(&account_move_lead("TorBox", Basis::Known)),
            "{body}"
        );
        for point in account_move_points("TorBox") {
            assert!(
                body.contains(&format!("<li>{point}</li>")),
                "{point}: {body}"
            );
        }
        let form = confirmation_form(&body);
        assert_eq!(form.matches("<input ").count(), 1, "{form}");
        assert!(form.contains(r#"<input type="hidden" name="move" value=""#));
        assert_eq!(move_id(&body).len(), 64);
        assert!(body.contains(r#"href="/ui/settings""#), "a way back");
        assert!(!body.contains("tok-other"), "{body}");
        assert_page_wording(&body);
        assert_eq!(
            f.store.raw_ui_setting_row(SETTINGS_KEY),
            before,
            "nothing saved"
        );
        assert!(Arc::ptr_eq(&f.app.config.get(), &config));
        assert!(Arc::ptr_eq(
            &f.app.connections.provider.get().unwrap(),
            &provider
        ));

        // With an empty library there is nothing to move: the token is saved with no
        // confirmation, and the account counts as changed, as at a move (decision 2), with nothing
        // to bring over and so no line about a move.
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-other"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340002"));
        assert_eq!(f.app.connections.account_changes(), 1);
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains(
                "The debrid service and release search settings are saved and in use from now."
            ),
            "{body}"
        );
        assert!(!body.contains(r#"id="move""#), "{body}");
    }

    /// Rule 14 and review focus 5: a token for the account the record holds is saved as any other
    /// value, with no confirmation, while the library holds a copy. With no account stored, the
    /// new token's listing decides: one that holds the library's copies is the same account, and
    /// one that does not is a move.
    #[tokio::test]
    async fn a_token_for_the_same_account_is_saved_as_any_other_value() {
        let f = fixture_with(&connected()).await;
        let fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-same"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340001"));
        assert!(
            !fakes
                .provider
                .heads()
                .iter()
                .any(|h| h.contains("/torrents")),
            "an account stored: the listing is not asked"
        );

        let f = fixture_with(&record()).await;
        let fakes = Fakes::listing(&f, &["AAAA", "bbbb"]).await;
        own(&f.store, "aaaa").await;
        own(&f.store, "bbbb").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(
            f.stored().await.identity.debrid_account.as_deref(),
            Some("7340001")
        );
        assert!(fakes
            .provider
            .heads()
            .iter()
            .any(|h| h.contains("/torrents/mylist")));

        let f = fixture_with(&record()).await;
        let _fakes = Fakes::listing(&f, &["cccc"]).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp)
            .await
            .contains("<h1>Move the library to another account?</h1>"));
        assert_eq!(f.stored().await.debrid.token.as_deref(), Some("tb"));
    }

    /// The provider can be chosen at any time, and the other provider is a move like any other,
    /// even when its account has the same id. Choosing it needs its token. With an empty library
    /// it is saved, and the provider client is the other provider's.
    #[tokio::test]
    async fn the_provider_can_be_chosen_at_any_time_and_the_other_one_is_a_move() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for token in ["tok-rd", "tok-rd-same"] {
            let resp = f
                .post(
                    "/ui/settings/debrid",
                    &format!("provider=realdebrid&token={token}"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::OK, "{token}");
            let body = body_text(resp).await;
            assert!(
                body.contains(&account_move_lead("Real-Debrid", Basis::Known)),
                "{body}"
            );
        }
        let resp = f.post("/ui/settings/debrid", "provider=realdebrid").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(block(&body_text(resp).await, "token").contains(
            "Type the Real-Debrid token. The token that is set is for another debrid service."
        ));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let resp = f
            .post("/ui/settings/debrid", "provider=realdebrid&token=tok-rd")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.provider.as_deref(), Some("realdebrid"));
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-rd"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340003"));
        assert_eq!(f.app.provider.name(), "real-debrid");
    }

    /// Rules 30 and 31: confirming a move to another account starts it (`account_move::start`).
    /// The record holds the new token with the new account's id, the library's copy is forgotten
    /// and noted as a release to bring over, and the Settings page says how far the move has got.
    /// A confirmation is the admin's who asked for it and is used once: one that is unknown, used or
    /// another admin's is refused, leads back to the Settings page and changes nothing.
    #[tokio::test]
    async fn confirming_a_move_to_another_account_starts_it_and_a_confirmation_is_used_once() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        let id = move_id(&body_text(resp).await);

        let kim = person(&f.store, "Kim", Role::Admin).await;
        let kim_token = session(&f.store, &kim).await;
        let resp =
            f.ui.handle(signed(post(CONFIRM, &format!("move={id}")), &kim_token))
                .await;
        assert_eq!(location(&resp), "/ui/settings?confirmation=gone");
        let (_, body) = f.get(location(&resp)).await;
        assert!(body.contains(CONFIRMATION_GONE), "{body}");
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let stored = f.stored().await;
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-other"));
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("7340002"));
        assert!(
            !f.store.has_owned().await.unwrap(),
            "the old copy is forgotten"
        );
        let state = crate::account_move::load_state(&f.store)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.waiting.len(), 1);
        assert_eq!(state.waiting[0].hash, "aaaa");
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains(
                "The library is moving to the new account: 0 brought over, 0 given up and 1 \
                 still waiting."
            ),
            "{body}"
        );
        assert!(!body.contains("tok-other") && !body.contains("7340002"));
        assert_page_wording(&body);

        let moved = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for form in [format!("move={id}"), "move=0123".to_string(), String::new()] {
            let resp = f.post(CONFIRM, &form).await;
            assert_eq!(location(&resp), "/ui/settings?confirmation=gone", "{form}");
        }
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), moved);
    }

    /// Decision 8: a confirmed move that finds the library busy for longer than the bound answers
    /// 503 with a sentence that says so, and saves nothing; the confirmation is used up.
    #[tokio::test]
    async fn a_confirmed_move_that_finds_the_library_busy_saves_nothing() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        let id = move_id(&body_text(resp).await);
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);

        tokio::time::pause();
        let run = f.app.run_gate.run().await;
        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains(MOVE_BUSY), "{body}");
        assert!(body.contains(r#"href="/ui/settings""#));
        drop(run);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(f.store.has_owned().await.unwrap());
        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(location(&resp), "/ui/settings?confirmation=gone");
    }

    /// Minor M8 of the account move's review: a save of another account's token over an empty
    /// library that finds the library busy for longer than the bound answers 503 with the busy
    /// sentence above the provider's form, and saves nothing. The clock is paused once the save
    /// waits for the gate, after its test of the token.
    #[tokio::test]
    async fn a_save_over_an_empty_library_that_finds_it_busy_saves_nothing() {
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let provider = f.app.connections.provider.get().unwrap();

        let run = f.app.run_gate.run().await;
        let post = f.post("/ui/settings/debrid", "provider=torbox&token=tok-other");
        let pause = async {
            while !f.app.run_gate.switch_waiting() {
                tokio::task::yield_now().await;
            }
            tokio::time::pause();
        };
        let (resp, ()) = tokio::join!(post, pause);
        drop(run);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains(LIBRARY_BUSY), "{body}");
        assert!(!body.contains("tok-other"), "{body}");
        assert_page_wording(&body);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.app.connections.account_changes(), 0);
        assert!(Arc::ptr_eq(
            &f.app.connections.provider.get().unwrap(),
            &provider
        ));
    }

    /// Decision 7: a change waiting for its confirmation is held in memory, bound to the admin who
    /// made it, usable once, for ten minutes; an admin holds one at a time. Its `Debug` holds no
    /// secret and no id.
    #[test]
    fn a_move_waits_for_its_admins_confirmation_once_and_for_ten_minutes() {
        let moves = PendingMoves::new();
        let now = tokio::time::Instant::now();
        let change = || PendingChange::Account {
            kind: crate::provider::ProviderKind::TorBox,
            debrid: crate::settings::DebridSettings {
                provider: Some("torbox".into()),
                token: Some("tok-held".into()),
                ..Default::default()
            },
            account: "acct-held".into(),
            basis: Basis::Known,
            against: crate::settings::DebridSettings {
                provider: Some("torbox".into()),
                token: Some("tok-against".into()),
                ..Default::default()
            },
        };
        let id = moves.hold("alex", change(), now);
        assert!(moves.take(&id, "kim", now).is_none(), "another admin's");
        let minute = std::time::Duration::from_secs(60);
        assert!(moves.take(&id, "alex", now + 9 * minute).is_some());
        assert!(moves.take(&id, "alex", now + 9 * minute).is_none(), "used");
        let late = moves.hold("alex", change(), now);
        assert!(
            moves.take(&late, "alex", now + 10 * minute).is_none(),
            "expired"
        );
        assert!(moves.take("not-an-id", "alex", now).is_none());
        let first = moves.hold("alex", change(), now);
        let second = moves.hold("alex", change(), now);
        assert_ne!(first, second);
        assert!(moves.take(&first, "alex", now).is_none(), "replaced");
        assert!(moves.take(&second, "alex", now).is_some());
        let shown = format!("{:?}", change());
        assert!(
            !shown.contains("tok-held")
                && !shown.contains("acct-held")
                && !shown.contains("tok-against"),
            "{shown}"
        );
        let server = PendingChange::Server {
            jellyfin: crate::settings::JellyfinSettings {
                url: Some("http://jellyfin:8096".into()),
                api_key: Some("jf-held".into()),
                rclone_mount_path: Some("/media".into()),
            },
            server: "srv-held".into(),
            basis: Basis::Inferred,
        };
        let shown = format!("{server:?}");
        assert!(
            !shown.contains("jf-held") && !shown.contains("srv-held"),
            "{shown}"
        );
    }

    /// Rule 15: a new token while a release search address is set is refused until the address is
    /// typed again or cleared, before anything is tested; and a proxy address that cannot be used
    /// is refused with a message that does not hold it.
    #[tokio::test]
    async fn a_new_token_with_a_release_search_address_set_needs_the_address_again_or_cleared() {
        let mut stored = connected();
        stored.debrid.scraper_addon_url =
            Some("https://addon.example/torbox=tb/manifest.json".into());
        let f = fixture_with(&stored).await;
        let fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "scraper_addon_url").contains(
                "The address can hold the old token, so a new token needs the address typed \
                 again, or Clear ticked."
            ),
            "{body}"
        );
        assert!(fakes.provider.heads().is_empty(), "nothing was tested");
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=tok-same\
                 &scraper_addon_url=https://addon.example/torbox=tok-same/manifest.json",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(
            f.app.scraper.base_url().as_deref(),
            Some("https://addon.example/torbox=tok-same"),
            "the release search uses the new address at once"
        );

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&token=tb&scraper_addon_url_clear=on",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(f.stored().await.debrid.scraper_addon_url, None);
        assert_eq!(
            f.app.scraper.base_url().as_deref(),
            Some("https://torrentio.strem.fun/torbox=tb")
        );

        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_proxy_url=socks5://user:pa55word@proxy.lan:1080",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "scraper_proxy_url").contains(
                "Type an http or https proxy address, such as http://user:password@host:3128, \
                 or tick Clear. A socks proxy cannot be used."
            ),
            "{body}"
        );
        assert!(
            !body.contains("pa55word") && !body.contains("proxy.lan"),
            "{body}"
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// A fake Jellyfin server whose id is `id` and whose users are `users` (name, id), taking the
    /// keys `fake_jellyfin_server` takes.
    async fn fake_jellyfin_server_of(id: &'static str, users: &'static [(&str, &str)]) -> Loopback {
        serve_fn(move |req| {
            if !(req.contains("Token=\"jf-key\"") || req.contains("Token=\"jf-new\"")) {
                return Reply::json(401, "{}");
            }
            match req.split(' ').nth(1).unwrap_or_default() {
                "/Users" => {
                    let list: Vec<_> = users
                        .iter()
                        .map(|(name, id)| serde_json::json!({"Name": name, "Id": id}))
                        .collect();
                    Reply::json(200, serde_json::Value::Array(list).to_string())
                }
                "/System/Info" => {
                    Reply::json(200, format!(r#"{{"ServerName":"home","Id":"{id}"}}"#))
                }
                _ => Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#),
            }
        })
        .await
    }

    /// `user` linked to the Jellyfin account `account` under the user name `name`.
    async fn link(store: &Store, user: &crate::users::UserRecord, account: &str, name: &str) {
        let mut linked = user.clone();
        linked.jellyfin_user_id = Some(account.into());
        linked.jellyfin_username = Some(name.into());
        store.put_user(linked).await.unwrap();
    }

    /// A played film in `user`'s stored watch state, read from the server `server`.
    async fn played_film(store: &Store, user: &crate::users::UserRecord, server: &str) {
        let update = crate::watch_state::WatchUpdate {
            media_type: crate::vfs::MediaType::Movie,
            tmdb_id: 1,
            item: crate::watch_state::ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(500),
            },
        };
        store
            .merge_reading(user.id.clone(), Some(server.into()), vec![update])
            .await
            .unwrap();
    }

    /// Rules 16, 37 and 39: an address and key for another Jellyfin server are not saved; the page
    /// answers with a confirmation that says what a move does (rules 37 to 43). The same server at
    /// another address is saved as any other value. Confirming reads the new server's users, links
    /// each user again by their Jellyfin user name, notes every stored mark as still to be written
    /// to the new server, saves the new values with its id, and puts a client for it in place; the
    /// page lists who was linked and who was not, by name. The admin who confirmed, whose own link
    /// moved, stays signed in, and nothing is written to either server.
    #[tokio::test]
    async fn another_jellyfin_server_asks_to_confirm_a_move_and_confirming_makes_it() {
        let a = fake_jellyfin_server("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b").await;
        let b = fake_jellyfin_server_of(
            "99999999999999999999999999999999",
            &[("Alex", "b-alex-1d"), ("sam", "b-sam-1d")],
        )
        .await;
        let a_again = fake_jellyfin_server("4F1C9E2A-7B3D-4E5F-8A9B-0C1D2E3F4A5B").await;
        let f = fixture_with(&with_jellyfin(&a, Some("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        link(&f.store, &f.alex, "a-alex-1d", "alex").await;
        let sam = person(&f.store, "Sam", Role::User).await;
        link(&f.store, &sam, "a-sam-1d", "sam").await;
        let pat = person(&f.store, "Pat", Role::User).await;
        link(&f.store, &pat, "a-pat-1d", "pat").await;
        played_film(&f.store, &sam, "4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b").await;

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&a_again.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(a_again.base.as_str()));
        assert_eq!(stored.jellyfin.api_key.as_deref(), Some("jf-key"));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let client = f.app.jellyfin_client.get().unwrap();

        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-new"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("<h1>Move to another Jellyfin server?</h1>"),
            "{body}"
        );
        assert!(body.contains(server_move_lead(Basis::Known)), "{body}");
        for point in SERVER_MOVE_POINTS {
            assert!(
                body.contains(&format!("<li>{point}</li>")),
                "{point}: {body}"
            );
        }
        assert_eq!(confirmation_form(&body).matches("<input ").count(), 1);
        assert!(
            !body.contains("jf-new") && !body.contains("99999999"),
            "{body}"
        );
        assert_page_wording(&body);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.jellyfin_client.get().unwrap(), &client));

        let resp = f.post(CONFIRM, &format!("move={}", move_id(&body))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("<h1>Moved to another Jellyfin server</h1>"),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                "{SERVER_MOVE_LINKED}</p><ul><li>Alex</li><li>Sam</li></ul>"
            )),
            "{body}"
        );
        assert!(
            body.contains(&format!("{SERVER_MOVE_UNLINKED}</p><ul><li>Pat</li></ul>")),
            "{body}"
        );
        assert!(body.contains(r#"href="/ui/users""#), "{body}");
        // The way back stands alone, so it is a paragraph that is one link, which the stylesheet
        // gives a target's height (finding 3).
        assert!(
            body.contains(
                r#"<p class="alone"><a href="/ui/settings">Back to the settings.</a></p>"#
            ),
            "{body}"
        );
        for hidden in [
            "jf-new",
            "99999999",
            "b-sam-1d",
            "b-alex-1d",
            b.base.as_str(),
        ] {
            assert!(!body.contains(hidden), "{hidden}: {body}");
        }
        assert_page_wording(&body);

        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(b.base.as_str()));
        assert_eq!(stored.jellyfin.api_key.as_deref(), Some("jf-new"));
        assert_eq!(
            stored.identity.jellyfin_server.as_deref(),
            Some("99999999999999999999999999999999")
        );
        let held = f.app.jellyfin_client.get().unwrap();
        assert!(!Arc::ptr_eq(&held, &client), "a client for the new server");
        let account = |id: String| async { f.store.get_user(id).await.unwrap().jellyfin_user_id };
        assert_eq!(account(sam.id.clone()).await.as_deref(), Some("b-sam-1d"));
        assert_eq!(
            account(f.alex.id.clone()).await.as_deref(),
            Some("b-alex-1d")
        );
        assert_eq!(account(pat.id.clone()).await, None);
        let film = f
            .store
            .get_watch(sam.id.clone(), crate::vfs::MediaType::Movie, 1)
            .await
            .unwrap();
        assert!(film.is_unwritten(0, 0), "Sam's mark waits to be written");
        for server in [&a, &a_again, &b] {
            assert!(
                server.heads().iter().all(|h| h.starts_with("GET ")),
                "{:?}",
                server.heads()
            );
        }
        let (status, _) = f.get("/ui/settings").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "the admin who confirmed is still signed in"
        );
    }

    /// Rule 38 when the move is confirmed: an admin who has no local password by then refuses it
    /// with the rule's sentence, and nothing is saved. A new server whose users cannot be read at
    /// the confirmation starts no move, and the page says so.
    #[tokio::test]
    async fn a_confirmed_move_is_refused_while_an_admin_has_no_password_or_the_server_cannot_be_read(
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let a = fake_jellyfin_server("srv-a").await;
        let refusing = Arc::new(AtomicBool::new(false));
        let b = {
            let refusing = refusing.clone();
            serve_fn(move |req| match req.split(' ').nth(1).unwrap_or_default() {
                _ if refusing.load(Ordering::SeqCst) => Reply::json(401, "{}"),
                "/Users" => Reply::json(200, r#"[{"Name":"kim","Id":"b-kim"}]"#),
                "/System/Info" => Reply::json(200, r#"{"Id":"srv-b"}"#),
                _ => Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#),
            })
            .await
        };
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let kim = person(&f.store, "Kim", Role::Admin).await;
        link(&f.store, &kim, "a-kim", "kim").await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let client = f.app.jellyfin_client.get().unwrap();
        let ask = || async {
            let resp = f
                .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-new"))
                .await;
            move_id(&body_text(resp).await)
        };

        let id = ask().await;
        crate::users::set_password(&f.store, &kim.id, None)
            .await
            .unwrap();
        let users_now = f.store.all_users().await;
        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            body.contains(crate::settings::JELLYFIN_CHANGE_REFUSED),
            "{body}"
        );
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.store.all_users().await, users_now);
        assert!(Arc::ptr_eq(&f.app.jellyfin_client.get().unwrap(), &client));

        // Kim has a password again; the server now refuses the key the move would use.
        crate::users::set_password(&f.store, &kim.id, Some("password2"))
            .await
            .unwrap();
        let id = ask().await;
        let users_before = f.store.all_users().await;
        refusing.store(true, Ordering::SeqCst);
        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains(SERVER_MOVE_UNREAD), "{body}");
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.store.all_users().await, users_before);
        assert!(Arc::ptr_eq(&f.app.jellyfin_client.get().unwrap(), &client));
        assert!(b.heads().iter().all(|h| h.starts_with("GET ")));
    }

    /// Decision 9 on the page: a confirmed move that finds the Jellyfin sync busy for longer than
    /// the bound answers 503 with a sentence that says so, and saves nothing. The clock is paused
    /// once the move waits for the gate, after its read of the new server's users.
    #[tokio::test]
    async fn a_confirmed_move_that_finds_the_jellyfin_sync_busy_saves_nothing() {
        let a = fake_jellyfin_server("srv-a").await;
        let b = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-new"))
            .await;
        let id = move_id(&body_text(resp).await);
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);

        let run = f.app.jellyfin_gate.run().await;
        let form = format!("move={id}");
        let confirm = f.post(CONFIRM, &form);
        let pause = async {
            while !f.app.jellyfin_gate.switch_waiting() {
                tokio::task::yield_now().await;
            }
            tokio::time::pause();
        };
        let (resp, ()) = tokio::join!(confirm, pause);
        drop(run);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_text(resp).await;
        assert!(body.contains(SERVER_MOVE_BUSY), "{body}");
        assert_page_wording(&body);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// A fake Jellyfin server that lists the user sam and answers `GET /System/Info` with the id
    /// and the version (`None` for no `Version` field) that `info` holds when it is asked, taking
    /// the keys `fake_jellyfin_server` takes.
    async fn changing_server(
        info: Arc<std::sync::Mutex<(&'static str, Option<&'static str>)>>,
    ) -> Loopback {
        serve_fn(move |req| {
            if !(req.contains("Token=\"jf-key\"") || req.contains("Token=\"jf-new\"")) {
                return Reply::json(401, "{}");
            }
            match req.split(' ').nth(1).unwrap_or_default() {
                "/Users" => Reply::json(200, r#"[{"Name":"sam","Id":"jf-sam"}]"#),
                "/System/Info" => {
                    let (id, version) = *info.lock().unwrap();
                    let mut body = serde_json::json!({"ServerName": "home", "Id": id});
                    if let Some(version) = version {
                        body["Version"] = serde_json::json!(version);
                    }
                    Reply::json(200, body.to_string())
                }
                _ => Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#),
            }
        })
        .await
    }

    /// Finding 1 of the review: the writing needs Jellyfin 10.9 or later, so a move to a server
    /// older than that is refused when the form is sent, with nothing to confirm, and again at the
    /// confirmation, with nothing saved. A version that cannot be read refuses nothing, and the
    /// same server at another address is never checked.
    #[tokio::test]
    async fn a_move_to_a_server_older_than_10_9_is_refused_when_asked_and_when_confirmed() {
        let a = fake_jellyfin_server("srv-a").await;
        let b_info = Arc::new(std::sync::Mutex::new(("srv-b", Some("10.8.13"))));
        let b = changing_server(b_info.clone()).await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let client = f.app.jellyfin_client.get().unwrap();
        let ask = || async {
            f.post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-new"))
                .await
        };

        let resp = ask().await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(alert(&body_text(resp).await), JELLYFIN_TOO_OLD);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        *b_info.lock().unwrap() = ("srv-b", Some("10.11.2"));
        let id = move_id(&body_text(ask().await).await);
        *b_info.lock().unwrap() = ("srv-b", Some("10.8.13"));
        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(body.contains(JELLYFIN_TOO_OLD), "{body}");
        assert_page_wording(&body);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(Arc::ptr_eq(&f.app.jellyfin_client.get().unwrap(), &client));
        assert!(b.heads().iter().all(|h| h.starts_with("GET ")));

        *b_info.lock().unwrap() = ("srv-b", Some("unstable"));
        let id = move_id(&body_text(ask().await).await);
        let resp = f.post(CONFIRM, &format!("move={id}")).await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "an unread version refuses nothing"
        );
        assert_eq!(
            f.stored().await.identity.jellyfin_server.as_deref(),
            Some("srv-b")
        );

        let b_again =
            changing_server(Arc::new(std::sync::Mutex::new(("srv-b", Some("10.8.1"))))).await;
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&b_again.base, "jf-new"),
            )
            .await;
        assert_eq!(
            location(&resp),
            "/ui/settings?saved=jellyfin",
            "the server the record names is not checked"
        );
    }

    /// Finding 6 of the review: `keep_session` revives only the session the move itself ended:
    /// the move wrote this admin's record, the session held the version that record had just
    /// before, and the stored record still holds the version the move wrote. A version raised by
    /// anything else, a session that held another version, and a record the move did not write
    /// leave the session alone.
    #[tokio::test]
    async fn keep_session_revives_only_the_session_the_move_itself_ended() {
        let store = Store::in_memory();
        let alex = person(&store, "Alex", Role::Admin).await;
        let kim = person(&store, "Kim", Role::Admin).await;
        let mut written = alex.clone();
        written.credentials_version = alex.credentials_version + 1;
        let relinked = crate::users::Relinked {
            linked: vec!["Alex".into()],
            unlinked: vec![],
            records: vec![written.clone()],
            before: [(alex.id.clone(), alex.credentials_version)].into(),
        };
        let version = |token: String| {
            let store = store.clone();
            async move { store.get_session(token).await.unwrap().credentials_version }
        };
        store.put_user(written.clone()).await.unwrap();

        let token = session(&store, &alex).await;
        keep_session(&store, &alex.id, Some(&token), &relinked).await;
        assert_eq!(
            version(token).await,
            written.credentials_version,
            "the move's own raise"
        );

        let held_other = crate::auth::new_token();
        let other = crate::users::SessionRecord {
            user_id: alex.id.clone(),
            expires_at: crate::now_unix_secs() + 3600,
            credentials_version: 7,
        };
        store.put_session(held_other.clone(), other).await.unwrap();
        keep_session(&store, &alex.id, Some(&held_other), &relinked).await;
        assert_eq!(
            version(held_other).await,
            7,
            "a session that held another version"
        );

        let token = session(&store, &alex).await;
        let mut reset = written.clone();
        reset.credentials_version += 1;
        store.put_user(reset).await.unwrap();
        keep_session(&store, &alex.id, Some(&token), &relinked).await;
        assert_eq!(version(token).await, 0, "a version raised after the move");

        let token = session(&store, &kim).await;
        let mut raised = kim.clone();
        raised.credentials_version += 1;
        store.put_user(raised).await.unwrap();
        keep_session(&store, &kim.id, Some(&token), &relinked).await;
        assert_eq!(version(token).await, 0, "a record the move did not write");
    }

    /// Finding 1: the confirmation reads the server's id again, since up to ten minutes pass after
    /// the form was sent. A server at that address that answers another id starts no move, and
    /// nothing is saved.
    #[tokio::test]
    async fn a_server_that_answers_another_id_at_the_confirmation_starts_no_move() {
        let a = fake_jellyfin_server("srv-a").await;
        let b_info = Arc::new(std::sync::Mutex::new(("srv-b", Some("10.11.2"))));
        let b = changing_server(b_info.clone()).await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let users = f.store.all_users().await;
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-new"))
            .await;
        let id = move_id(&body_text(resp).await);

        *b_info.lock().unwrap() = ("srv-z", Some("10.11.2"));
        let resp = f.post(CONFIRM, &format!("move={id}")).await;

        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_text(resp).await;
        assert!(body.contains(SERVER_MOVE_OTHER), "{body}");
        assert!(!body.contains("srv-z") && !body.contains("srv-b"), "{body}");
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.store.all_users().await, users);
    }

    /// Rule 17: clearing Jellyfin, or moving it to another server, while an admin has no local
    /// password is refused with the rule's sentence, and nothing is saved; the same server at a
    /// new address is still saved, and so is a save that does not touch Jellyfin.
    #[tokio::test]
    async fn clearing_or_moving_jellyfin_while_an_admin_has_no_password_is_refused() {
        let a = fake_jellyfin_server("srv-a").await;
        let b = fake_jellyfin_server("srv-b").await;
        let a_again = fake_jellyfin_server("srv-a").await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let _fakes = Fakes::start(&f).await;
        crate::users::add_user(
            &f.store,
            crate::users::NewUser {
                name: "Sam".into(),
                role: Role::Admin,
                password: None,
                jellyfin: Some(("jf-sam".into(), "sam".into())),
            },
            1,
        )
        .await
        .unwrap();
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        for form in [
            format!("jellyfin_clear=on&{}", jellyfin_form(&a.base, "")),
            jellyfin_form(&b.base, "jf-new"),
        ] {
            let resp = f.post("/ui/settings/jellyfin", &form).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{form}");
            assert_eq!(
                alert(&body_text(resp).await),
                JELLYFIN_CHANGE_REFUSED,
                "{form}"
            );
            assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before, "{form}");
        }
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&a_again.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_min_interval_ms=4000",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
    }

    /// Rule 20: a saved connection is in use at once, with no restart: the next call through
    /// `app.provider` reaches the new provider, the Jellyfin holder holds a client for the new
    /// server, and TMDB has the key.
    #[tokio::test]
    async fn a_saved_connection_is_in_use_at_once() {
        let jellyfin = fake_jellyfin_server("srv-a").await;
        let f = fixture_with(&record()).await;
        let fakes = Fakes::start(&f).await;
        let mut no_key = record();
        no_key.tmdb.api_key = None;
        crate::settings::save(&f.store, &no_key).await.unwrap();
        f.app.tmdb_client.set_api_key(None);
        assert!(!f.app.connections.ready());

        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        let asked = fakes.provider.heads().len();
        f.app.provider.get_torrents().await.unwrap();
        let heads = fakes.provider.heads();
        assert!(heads.len() > asked, "the listing reached the new provider");
        assert!(
            heads[asked..]
                .iter()
                .all(|h| h.contains("Bearer tok-other\r\n") && h.contains("/torrents/mylist")),
            "{heads:?}"
        );

        let resp = f.post("/ui/settings/tmdb", "tmdb_api_key=key-good").await;
        assert_eq!(location(&resp), "/ui/settings?saved=tmdb");
        assert!(f.app.tmdb_client.has_api_key() && f.app.connections.ready());
        let (_, body) = f.get(location(&resp)).await;
        assert!(
            body.contains("The TMDB key is saved and in use from now."),
            "{body}"
        );

        assert!(f.app.jellyfin_client.get().is_none());
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&jellyfin.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let asked = jellyfin.heads().len();
        let users = f.app.jellyfin_client.get().unwrap().users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(
            jellyfin.heads().len(),
            asked + 1,
            "the read reached the new server"
        );
        assert_eq!(
            f.stored().await.identity.jellyfin_server.as_deref(),
            Some("srv-a")
        );
    }

    /// Decision 6: with no server id stored and a Jellyfin connection set, the present server's
    /// id is read through the held client first, recorded, and used for the decision, so the same
    /// server at a new address is saved. When that server does not answer, the decision runs with
    /// none stored, and a new server is a move.
    #[tokio::test]
    async fn with_no_server_stored_the_present_server_is_read_first() {
        let a = fake_jellyfin_server("srv-a").await;
        let a_again = fake_jellyfin_server("SRV-A").await;
        let f = fixture_with(&with_jellyfin(&a, None)).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&a_again.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        assert!(a.heads().iter().any(|h| h.starts_with("GET /System/Info ")));
        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.url.as_deref(), Some(a_again.base.as_str()));
        assert!(stored.identity.jellyfin_server.is_some());

        let gone = serve(Vec::new(), None).await;
        let b = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&with_jellyfin(&gone, None)).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&gone)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-key"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp)
            .await
            .contains("<h1>Move to another Jellyfin server?</h1>"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// The library gaining a copy while a token for another account was tested over an empty
    /// library saves nothing (decision 2 of the account move): the run gate is taken, the library
    /// is looked at once more under it, and the copy found turns the save into the confirmation of
    /// a move. Where the record names no account, so that only the listing could tell the accounts
    /// apart, the record counts as changed instead, and the admin saves again to have the listing
    /// read. Nor is a provider and token saved that no test was made for, as when another save
    /// changed the record meanwhile.
    #[tokio::test]
    async fn a_change_made_while_a_connection_was_tested_saves_nothing() {
        let fills_during_test = |f: &Fixture| {
            let store = f.store.clone();
            serve_fn(move |req| {
                if req.starts_with("GET /user/me ") {
                    store.put_raw_owned_row("aaaa", b"a copy the scan just added");
                }
                fake_provider(req, &[])
            })
        };
        let f = fixture_with(&connected()).await;
        let _fakes = Fakes::with_provider(&f, fills_during_test(&f).await).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp)
            .await
            .contains("<h1>Move the library to another account?</h1>"));
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(f.app.connections.account_changes(), 0);

        let f = fixture_with(&record()).await;
        let _fakes = Fakes::with_provider(&f, fills_during_test(&f).await).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-other")
            .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(alert(&body_text(resp).await), CHANGED);
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let form = debrid_from_form(&|name: &str| match name {
            "provider" => Some("torbox".into()),
            "token" => Some("tok-other".into()),
            _ => None,
        })
        .unwrap();
        let tested = TestedToken {
            kind: crate::provider::ProviderKind::TorBox,
            token: "tok-else".into(),
            account: "7340002".into(),
            library: LibraryIn::Empty,
            listed: false,
        };
        for tested in [None, Some(&tested)] {
            let mut s = connected();
            assert!(matches!(
                decide_debrid(&mut s, &form, tested),
                Err(Refusal::Changed)
            ));
            assert_eq!(s, connected());
        }
        let jellyfin_form = jellyfin_from_form(&|name: &str| match name {
            "jellyfin_url" => Some("http://new:8096".into()),
            "jellyfin_api_key" => Some("jf-key".into()),
            "jellyfin_rclone_mount_path" => Some("/media".into()),
            _ => None,
        })
        .unwrap();
        let other = TestedServer {
            values: crate::settings::JellyfinSettings {
                url: Some("http://other:8096".into()),
                ..Default::default()
            },
            info: crate::jellyfin_client::ServerInfo {
                id: "srv".into(),
                version: None,
            },
        };
        let mut s = connected();
        let read = s.clone();
        assert!(matches!(
            decide_jellyfin(
                &mut s,
                &jellyfin_form,
                &read,
                Some(&other),
                None,
                false,
                true
            ),
            Err(Refusal::Changed)
        ));
        assert_eq!(s, read);
    }

    /// Decision 3: a stored token, release search or Jellyfin connection that no client could
    /// be built from is set but cannot be used, and the page says so in its group.
    #[tokio::test]
    async fn a_stored_connection_that_cannot_be_used_says_so() {
        let f = fixture_with(&everything_changed()).await;
        let (_, body) = f.get("/ui/settings").await;
        for sentence in [TOKEN_UNUSABLE, SEARCH_UNUSABLE] {
            assert!(!body.contains(sentence), "{sentence}");
        }
        assert!(body.contains(JELLYFIN_UNUSABLE), "the holder has no client");
        f.app.connections.provider.set(None);
        f.app.connections.scraper.set(None);
        f.app.connections.jellyfin.set(Some(Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                "http://jellyfin.lan:8096".into(),
                "jf-key".into(),
                "/media".into(),
            )
            .unwrap(),
        )));
        let (_, body) = f.get("/ui/settings").await;
        let section = |slug: &str| {
            let start = body
                .find(&format!(r#"aria-labelledby="{slug}-heading""#))
                .unwrap();
            &body[start..start + body[start..].find("</section>").unwrap()]
        };
        assert!(section("debrid").contains(TOKEN_UNUSABLE), "{body}");
        assert!(section("debrid").contains(SEARCH_UNUSABLE), "{body}");
        assert!(!section("jellyfin").contains(JELLYFIN_UNUSABLE), "{body}");
    }

    /// Rule 16: a new Jellyfin address with the key left blank is refused beside the key before
    /// anything is tested, so neither address gets a request and nothing is saved. The same address
    /// with another folder still saves, keeping the key, and a new address with the key typed is
    /// tested and decided.
    #[tokio::test]
    async fn a_new_jellyfin_address_with_the_key_left_blank_sends_the_key_nowhere() {
        let a = fake_jellyfin_server("srv-a").await;
        let elsewhere = fake_jellyfin_server("srv-a").await;
        let f = fixture_with(&with_jellyfin(&a, Some("srv-a"))).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&a)));
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&elsewhere.base, ""))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "jellyfin_api_key").contains(
                "Type the key again: the key that is set would otherwise be sent to the new \
                 address."
            ),
            "{body}"
        );
        assert!(elsewhere.heads().is_empty() && a.heads().is_empty());
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &format!(
                    "jellyfin_url={}&jellyfin_api_key=&jellyfin_rclone_mount_path=%2Fmnt",
                    a.base
                ),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        let stored = f.stored().await;
        assert_eq!(stored.jellyfin.rclone_mount_path.as_deref(), Some("/mnt"));
        assert_eq!(stored.jellyfin.api_key.as_deref(), Some("jf-key"));

        let resp = f
            .post(
                "/ui/settings/jellyfin",
                &jellyfin_form(&elsewhere.base, "jf-key"),
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=jellyfin");
        assert!(elsewhere
            .heads()
            .iter()
            .any(|h| h.starts_with("GET /System/Info ")));
        assert_eq!(
            f.stored().await.jellyfin.url.as_deref(),
            Some(elsewhere.base.as_str())
        );
    }

    /// Rule 15: a new proxy while the stored release search address is a plain http one, and the
    /// save keeps it, is refused beside the address before anything is tested, and nothing is
    /// saved; the page shows neither address. Typed again, it is saved.
    #[tokio::test]
    async fn a_new_proxy_with_a_plain_http_release_search_address_kept_is_refused() {
        let mut stored = connected();
        stored.debrid.scraper_addon_url = Some("http://search.lan:7000/torbox=tb".into());
        let f = fixture_with(&stored).await;
        let fakes = Fakes::start(&f).await;
        let before = f.store.raw_ui_setting_row(SETTINGS_KEY);
        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_proxy_url=http://proxy.lan:3128",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = body_text(resp).await;
        assert!(
            block(&body, "scraper_addon_url").contains(
                "The address is not an https address, so a new proxy would see it in full: a new \
                 proxy needs the address typed again, or Clear ticked."
            ),
            "{body}"
        );
        assert!(
            !body.contains("search.lan") && !body.contains("proxy.lan"),
            "{body}"
        );
        assert!(fakes.provider.heads().is_empty());
        assert_eq!(f.store.raw_ui_setting_row(SETTINGS_KEY), before);

        let resp = f
            .post(
                "/ui/settings/debrid",
                "provider=torbox&scraper_proxy_url=http://proxy.lan:3128\
                 &scraper_addon_url=http://search.lan:7000/torbox=tb",
            )
            .await;
        assert_eq!(location(&resp), "/ui/settings?saved=debrid");
        assert_eq!(
            f.stored().await.debrid.scraper_proxy_url.as_deref(),
            Some("http://proxy.lan:3128")
        );
    }

    /// The lead of a confirmation is true in every case that reaches it: where the service only
    /// infers a move, it says what it found. With no account recorded and a new account that lists
    /// half of the library's copies or fewer, and with no server recorded and a present server
    /// that does not answer, the page says so, and not that the token or the address is for
    /// another account or server.
    #[tokio::test]
    async fn a_confirmation_says_what_the_service_found_where_it_infers_a_move() {
        let f = fixture_with(&record()).await;
        let _fakes = Fakes::listing(&f, &["cccc"]).await;
        own(&f.store, "aaaa").await;
        let resp = f
            .post("/ui/settings/debrid", "provider=torbox&token=tok-same")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains(&account_move_lead("TorBox", Basis::Inferred)),
            "{body}"
        );
        assert!(!body.contains(&account_move_lead("TorBox", Basis::Known)));
        assert!(
            !body.contains("This token belongs to another account"),
            "{body}"
        );

        let gone = serve(Vec::new(), None).await;
        let b = fake_jellyfin_server("srv-b").await;
        let f = fixture_with(&with_jellyfin(&gone, None)).await;
        f.app
            .connections
            .jellyfin
            .set(Some(jellyfin_client_for(&gone)));
        let resp = f
            .post("/ui/settings/jellyfin", &jellyfin_form(&b.base, "jf-key"))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains(server_move_lead(Basis::Inferred)), "{body}");
        assert!(!body.contains("lead to another Jellyfin server"), "{body}");
        for lead in [
            account_move_lead("TorBox", Basis::Inferred),
            server_move_lead(Basis::Inferred).to_string(),
        ] {
            assert!(
                !lead.chars().any(|c| c.is_ascii_digit()),
                "no id and no count: {lead}"
            );
        }
    }

    /// Decision 7: a held change whose ten minutes are over is dropped by the next form either
    /// admin sends that holds or takes one, so a token outlives its ten minutes only while nobody
    /// sends either form.
    #[test]
    fn an_expired_move_is_dropped_when_any_confirmation_is_taken() {
        let moves = PendingMoves::new();
        let now = tokio::time::Instant::now();
        let minute = Duration::from_secs(60);
        let change = || PendingChange::Server {
            jellyfin: crate::settings::JellyfinSettings::default(),
            server: "srv".into(),
            basis: Basis::Known,
        };
        moves.hold("alex", change(), now);
        let kim = moves.hold("kim", change(), now + 5 * minute);
        assert_eq!(moves.held(), 2);
        assert!(moves.take("not-an-id", "kim", now + 10 * minute).is_none());
        assert_eq!(moves.held(), 1, "Alex's expired change is gone");
        assert!(moves.take(&kim, "kim", now + 10 * minute).is_some());
        assert_eq!(moves.held(), 0);
    }

    /// Decision 6: the present server's id stands for the stored one only while the record's
    /// Jellyfin values are still those it was read through. Once another save changed them, the
    /// decision runs with no id stored, and a new server is a move the service only infers.
    #[test]
    fn the_present_servers_id_is_used_only_while_the_record_is_as_it_was_read() {
        let values = |url: &str| crate::settings::JellyfinSettings {
            url: Some(url.into()),
            api_key: Some("jf-key".into()),
            rclone_mount_path: Some("/media".into()),
        };
        let form = jellyfin_from_form(&|name: &str| match name {
            "jellyfin_url" => Some("http://new:8096".into()),
            "jellyfin_api_key" => Some("jf-key".into()),
            "jellyfin_rclone_mount_path" => Some("/media".into()),
            _ => None,
        })
        .unwrap();
        let tested = TestedServer {
            values: values("http://new:8096"),
            info: crate::jellyfin_client::ServerInfo {
                id: "srv-a".into(),
                version: None,
            },
        };
        let mut read = connected();
        read.jellyfin = values("http://old:8096");

        let mut s = read.clone();
        assert!(decide_jellyfin(
            &mut s,
            &form,
            &read,
            Some(&tested),
            Some("srv-a"),
            false,
            true
        )
        .is_ok());
        assert_eq!(
            s.jellyfin,
            values("http://new:8096"),
            "the same server: saved"
        );

        let mut s = read.clone();
        s.jellyfin = values("http://changed:8096");
        let before = s.clone();
        match decide_jellyfin(
            &mut s,
            &form,
            &read,
            Some(&tested),
            Some("srv-a"),
            false,
            true,
        ) {
            Err(Refusal::Move(change)) => {
                assert!(
                    matches!(
                        *change,
                        PendingChange::Server {
                            basis: Basis::Inferred,
                            ..
                        }
                    ),
                    "{change:?}"
                )
            }
            _ => panic!("the present id was used though the record changed"),
        }
        assert_eq!(s, before);
    }
}
