//! Moving the library to another debrid account (rules 30 to 36 of the settings design).
//!
//! [`start`] notes every copy the library holds ([`plan`]), then forgets the old account's copies
//! and switches to the new account in one step: one store transaction
//! (`Store::begin_account_move`), then the new clients put in place. The old account is never
//! touched again. [`run_once`] then asks the new account for the noted releases, a few at a time
//! ([`RELEASES_PER_RUN`], every [`RUN_EVERY`]), through the path a fetched copy takes. The noted
//! releases wait in a [`MoveState`] stored under [`MOVE_KEY`], so a move goes on after a restart.
//!
//! The [`RunGate`] keeps a run that read one account from writing records or sending deletes after
//! the switch to another.

use crate::acquire::Added;
use crate::app_state::AppState;
use crate::error::AppError;
use crate::settings::{DebridSettings, Settings};
use crate::store::{AcquireRequest, OwnedRecord, OwnedStatus, Store};
use crate::torrents::Origin;
use crate::vfs::MediaType;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tracing::{debug, info, warn};

/// The `ui_settings` key the move's state is stored under, as one JSON value.
pub const MOVE_KEY: &str = "account_move";

/// How long a switch to another account waits for the runs in flight to end
/// ([`RunGate::switch`]). Under the minute a reverse proxy commonly waits for an answer, so the
/// admin gets the page's busy answer before the proxy's own error.
pub const SWITCH_BOUND: Duration = Duration::from_secs(45);

/// How many waiting releases one run of [`run_once`] asks the new account for at most. Each costs
/// one add, one lookup and one selection, and the run lists the account once. With [`RUN_EVERY`] a move
/// asks for at most 40 releases an hour: two thirds of TorBox's `createtorrent` limit of about 60 a
/// window (`docs/design/providers.md`), leaving the rest to the watchlist jobs' own fetches, and
/// far below Real-Debrid's 250 requests a minute.
pub const RELEASES_PER_RUN: usize = 10;

/// How often the scheduler runs [`run_once`]. A switch to another account runs it at once too.
pub const RUN_EVERY: Duration = Duration::from_secs(15 * 60);

/// How many failed adds of one release give it up: adds that failed with no refusal from the
/// provider (a 5xx, a 408, no answer at all), and adds refused with a 401 or a 403 that [`run_once`]
/// counts against the release. A move therefore ends, unless three or more releases are left and
/// every add is refused, as for an account whose subscription lapsed: then it waits.
pub const MAX_FAILED_ADDS: u32 = 3;

/// A run gate: a read-write lock between the runs that read a connection's far side and then act
/// on what they read, which hold it for reading from start to end, and a switch to another far
/// side, which takes it for writing. No run therefore reads one side and acts after the switch to
/// another. While a switch waits, [`Self::switch_waiting`] is true, and the runs that loop stop at
/// their next step, so the wait is short.
///
/// The service has two. `AppState::run_gate` is the debrid account's: the runs that read the
/// account and then write records or send deletes hold it, and a move to another account
/// ([`start`], [`save_over_empty_library`]) switches it. `AppState::jellyfin_gate` is the Jellyfin
/// server's: the runs that read the server and write the store, or read the store and write the
/// server, hold it, and a move to another server (`jellyfin_move::move_to_server`) switches it.
///
/// The lock queues fairly: once a switch waits, a run that asks for the gate waits behind it. So no
/// holder may ask for the gate again while it holds it, and nothing that holds it for reading may
/// wait for the saves lock (`Connections::lock_saves`), which a switch holds while it holds the
/// gate.
#[derive(Debug, Default)]
pub struct RunGate {
    runs: tokio::sync::RwLock<()>,
    /// How many switches wait for the gate.
    switches_waiting: AtomicUsize,
}

/// Counts a switch as waiting for as long as it lives, also when its future is dropped mid-wait.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A run's hold of a [`RunGate`] for reading, from [`RunGate::run`] until it is dropped.
/// `jellyfin_sync::sync_all` and `jellyfin_sync::sync_and_maintain_lists` take one, so a caller
/// with no hold of a gate does not compile. The type does not tell one gate from the other: their
/// one caller, the Jellyfin job, passes its hold of `AppState::jellyfin_gate`.
#[must_use = "the gate is released as soon as the hold is dropped; bind it to a variable that lives to the run's end"]
#[clippy::has_significant_drop]
pub struct RunHold<'a> {
    gate: &'a RunGate,
    _read: tokio::sync::RwLockReadGuard<'a, ()>,
}

impl RunHold<'_> {
    /// The gate this holds.
    pub fn gate(&self) -> &RunGate {
        self.gate
    }
}

impl RunGate {
    /// Hold the gate for a run, from its start to its end.
    pub async fn run(&self) -> RunHold<'_> {
        RunHold {
            gate: self,
            _read: self.runs.read().await,
        }
    }

    /// Whether a switch waits for the runs in flight to end.
    pub fn switch_waiting(&self) -> bool {
        self.switches_waiting.load(Ordering::SeqCst) > 0
    }

    /// Wait at most `bound` for every run in flight to end, and hold off new ones: the guard, or
    /// `None` when the runs did not end in time.
    pub async fn switch(&self, bound: Duration) -> Option<tokio::sync::RwLockWriteGuard<'_, ()>> {
        self.switches_waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(&self.switches_waiting);
        tokio::time::timeout(bound, self.runs.write()).await.ok()
    }
}

/// A release the move asks the new account for: the copy's release (its hash), the request it was
/// fetched for, how it came to the library, the episodes it supplies and its quality, all as its old
/// record held them; whether its title was on no list when the move noted it; and how many of its
/// adds have failed, with no refusal from the provider or with a 401 or a 403 counted against it
/// ([`MAX_FAILED_ADDS`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MoveItem {
    pub hash: String,
    pub request: AcquireRequest,
    #[serde(
        rename = "provenance",
        with = "crate::store::v9_provenance",
        default = "crate::store::v9_provenance::missing"
    )]
    pub origin: Origin,
    pub provides: Vec<(u32, u32)>,
    pub quality: Option<crate::release::QualitySummary>,
    pub on_no_list: bool,
    pub failed_adds: u32,
}

impl Default for MoveItem {
    /// An item that names no release, which [`run_once`] gives up without asking the account: what
    /// a stored item missing its fields reads as.
    fn default() -> Self {
        MoveItem {
            hash: String::new(),
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: 0,
                kind: crate::scraper::MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: None,
                metadata: crate::vfs::MediaMetadata {
                    title: String::new(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: None,
                },
            },
            origin: Origin::AddedDirectly,
            provides: Vec::new(),
            quality: None,
            on_no_list: false,
            failed_adds: 0,
        }
    }
}

/// How far a move has got: the releases that still wait, and how many were brought over and how
/// many given up. A state with nothing waiting and nothing counted is no move.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MoveState {
    pub waiting: Vec<MoveItem>,
    pub brought_over: u32,
    pub given_up: u32,
    /// How many copies that hold several films the move left in the old account ([`plan`]).
    #[serde(default)]
    pub several_films_left: u32,
}

/// What [`plan`] makes of the library's copies: the releases a move notes, and how many copies
/// that hold several films it leaves out.
#[derive(Debug, Default)]
pub struct Plan {
    pub items: Vec<MoveItem>,
    pub several_films: u32,
}

/// The title a request names.
fn title_of(req: &AcquireRequest) -> (MediaType, u64) {
    (crate::tasks::media_type_of(req.kind), req.tmdb_id)
}

/// Rule 30: every copy in `owned` as an item with its release (the hash, lowercased), its request,
/// its origin and the episodes it supplies, in `owned`'s order, except a copy whose title is
/// `leaving`. A show request that names no episode (an account-mirror season pack's record) names
/// the first episode the copy supplies instead, since `observe` checks a show's copy by the file of
/// its requested episode; one that supplies none it knows of keeps its request, and [`run_once`]
/// gives it up.
///
/// A film's copy whose release holds several films (its lowercased hash in `collections`, from
/// `tasks::multi_feature_hashes`) is left out and counted ([`Plan::several_films`]): the account
/// mirror records such a copy as one film's, and the new account's check (`observe`) would reject
/// it as a pack, delete it there and fetch one film in its place. It stays in the old account. A
/// show's copy is never left out for it, since a season pack holds several feature-sized files by
/// nature, and one whose title is leaving is left out as a leaving one and not counted.
pub fn plan(
    owned: &[(String, OwnedRecord)],
    leaving: &HashSet<(MediaType, u64)>,
    collections: &HashSet<String>,
) -> Plan {
    let mut several_films = 0;
    let items = owned
        .iter()
        .filter(|(_, rec)| !leaving.contains(&title_of(&rec.request)))
        .filter(|(hash, rec)| {
            let holds_several = rec.request.kind == crate::scraper::MediaKind::Movie
                && collections.contains(&hash.to_ascii_lowercase());
            several_films += u32::from(holds_several);
            !holds_several
        })
        .map(|(hash, rec)| {
            let mut request = rec.request.clone();
            if crate::acquire::requests_no_episode(&request) {
                if let Some(&(season, episode)) = rec.provides.iter().min() {
                    request.season = Some(season);
                    request.episode = Some(episode);
                }
            }
            MoveItem {
                hash: hash.to_ascii_lowercase(),
                request,
                origin: rec.origin,
                provides: rec.provides.clone(),
                quality: rec.quality.clone(),
                ..MoveItem::default()
            }
        })
        .collect();
    Plan {
        items,
        several_films,
    }
}

/// The stored move, or `None` when there is none. A row that is read but does not decode counts as
/// no move, with an error logged that names no value, so it stops neither the watchlist jobs nor the
/// page; the next move writes over it. A read that fails is the error.
pub async fn load_state(store: &Store) -> Result<Option<MoveState>, AppError> {
    let Some(row) = store.try_ui_setting_row(MOVE_KEY).await? else {
        return Ok(None);
    };
    let decoded = serde_json::from_slice::<String>(&row)
        .ok()
        .and_then(|text| serde_json::from_str::<MoveState>(&text).ok());
    if decoded.is_none() {
        tracing::error!(
            "The stored state of the account move does not decode; it counts as no move"
        );
    }
    Ok(decoded)
}

/// Store `state` as the move's state.
pub async fn save_state(store: &Store, state: &MoveState) -> Result<(), AppError> {
    let text = serde_json::to_string(state)
        .map_err(|_| AppError::Task("the state of the account move does not encode".into()))?;
    store.set_ui_setting(MOVE_KEY, text).await
}

/// The titles whose release still waits for the new account, which the reconcile run and the
/// episode monitor do not fetch (decision 7). A state that cannot be read is the error.
pub async fn waiting_titles(store: &Store) -> Result<HashSet<(MediaType, u64)>, AppError> {
    Ok(load_state(store)
        .await?
        .map(|state| state.waiting.iter().map(|i| title_of(&i.request)).collect())
        .unwrap_or_default())
}

/// The releases a stored move still waits for, by lowercased hash, each once. A state that cannot
/// be read is the error.
pub async fn waiting_hashes(store: &Store) -> Result<Vec<String>, AppError> {
    let mut seen = HashSet::new();
    Ok(load_state(store)
        .await?
        .map(|state| {
            state
                .waiting
                .into_iter()
                .map(|item| item.hash.to_ascii_lowercase())
                .filter(|hash| !hash.is_empty() && seen.insert(hash.clone()))
                .collect()
        })
        .unwrap_or_default())
}

/// Whether the library counts as holding copies where a change of account is decided (rule 14):
/// it holds an owned record, or a stored move still waits for a release. Right after a switch
/// every release waits and the library holds no copy, yet a token for a third account, or for the
/// old one, would carry the waiting releases with it, so it is a move to confirm. A read that
/// fails is the error.
pub async fn holds_copies(store: &Store) -> Result<bool, AppError> {
    Ok(store.has_owned().await? || !waiting_hashes(store).await?.is_empty())
}

/// Whether `record` already names the provider of `debrid` and the account `account`: then a token
/// change moves nothing.
fn names_account(record: &Settings, debrid: &DebridSettings, account: &str) -> bool {
    record.debrid.provider == debrid.provider
        && record.identity.debrid_account.as_deref() == Some(account)
}

/// What a move starts from (rules 30 and 36): every copy the library holds and every release a move
/// still running waits for, each once, less those of a leaving title, counted afresh. Each item the
/// library's copies give records whether its title is on no list now (`MoveItem::on_no_list`); a
/// release carried over keeps what it recorded when it was first noted. A film's copy whose release
/// holds several films, told by the stored identifications, is left out and counted
/// (`MoveState::several_films_left`, [`plan`]). Before first-start setup is finished it notes
/// nothing: no list exists yet, and setup's library step reads the new account. A read that fails
/// is the error.
async fn next_state(store: &Store) -> Result<MoveState, AppError> {
    if store.try_setup_finished_at().await?.is_none() {
        return Ok(MoveState::default());
    }
    let owned = store.try_all_owned().await?;
    let lists = store.list_snapshot().await?;
    let leaving: HashSet<(MediaType, u64)> = lists
        .leaving
        .into_iter()
        .map(|(media_type, tmdb_id, _)| (media_type, tmdb_id))
        .collect();
    let listed: HashSet<(MediaType, u64)> = lists
        .entries
        .into_iter()
        .map(|e| (e.media_type, e.tmdb_id))
        .collect();
    let matches = store.try_all_matches().await?;
    let collections = crate::tasks::multi_feature_hashes(matches.iter().map(|(_, (info, _))| info));
    let Plan {
        items: mut waiting,
        several_films,
    } = plan(&owned, &leaving, &collections);
    for item in &mut waiting {
        item.on_no_list = !listed.contains(&title_of(&item.request));
    }
    if let Some(running) = load_state(store).await? {
        let mut noted: HashSet<String> = waiting.iter().map(|i| i.hash.clone()).collect();
        waiting.extend(running.waiting.into_iter().filter(|item| {
            noted.insert(item.hash.to_ascii_lowercase())
                && !leaving.contains(&title_of(&item.request))
        }));
    }
    Ok(MoveState {
        waiting,
        brought_over: 0,
        given_up: 0,
        several_films_left: several_films,
    })
}

/// How many copies that hold several films a move made now would leave in the present account
/// ([`plan`], through [`next_state`]), for the confirmation page. A read that fails is the error.
pub async fn several_films_left_out(store: &Store) -> Result<u32, AppError> {
    Ok(next_state(store).await?.several_films_left)
}

/// The switch to the account `record` names, under the run gate's write side and the saves lock
/// (`saves`): build the clients `record` needs, make the move's state ([`next_state`]), then in one
/// store transaction store the state, forget the old account's records and save `record`
/// (`Store::begin_account_move`). A failure in any of the three changes nothing.
/// Then the new clients go in place and the configuration is set, the account counts as changed
/// (`AppState::account_changed`), the served tree is emptied (`tasks::empty_vfs`, whose
/// notification of Jellyfin goes from a task of its own) and the scan loop and the move's job are
/// woken. No request is sent before either lock is let go.
async fn switch(
    app: &AppState,
    saves: &crate::connections::SavesGuard,
    record: Settings,
) -> Result<(), AppError> {
    let built = app.build_settings(saves, &record)?;
    let state = next_state(&app.store).await?;
    let noted = state.waiting.len();
    app.store.begin_account_move(state, &record).await?;
    app.put_built(saves, built);
    app.account_changed().await;
    crate::tasks::empty_vfs(app).await;
    app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
    info!(
        "The library moved to another debrid account; {noted} release(s) wait to be brought over"
    );
    Ok(())
}

/// Move the library to the account of `debrid`'s token, whose id is `account` (rules 30 and 31),
/// once the admin has confirmed it. In order: take the run gate for writing, waiting at most
/// [`SWITCH_BOUND`] for the runs in flight ([`AppError::LibraryBusy`] when they do not end, and
/// nothing has changed); take the saves lock; load the record as stored now. A record whose
/// provider group is no longer `against`, the one the move was decided against (another tab saved
/// the release search meanwhile, say), changes nothing and gives [`Started::ChangedMeanwhile`], so
/// the move never puts back a group the admin did not confirm. Otherwise put `debrid` and
/// `account` in it. A record that already names this provider and account moves nothing and is
/// saved as `AppState::change_settings` saves it. Otherwise the switch is made ([`switch`]), which
/// makes the move's state ([`next_state`]). From then on the old account's client gets no call, and
/// nothing in that account is deleted. The token was tested when the form was sent, so no request
/// is made here. It all runs in a task of its own ([`in_own_task`]), so a caller that goes away
/// leaves the switch either not made or made in whole.
pub async fn start(
    app: &AppState,
    debrid: DebridSettings,
    account: String,
    against: DebridSettings,
) -> Result<Started, AppError> {
    let app = app.clone();
    in_own_task(DEBRID_ACCOUNT, async move {
        start_in(&app, debrid, account, against).await
    })
    .await
    .unwrap_or_else(|| Err(AppError::Task(stopped_part_way(DEBRID_ACCOUNT))))
}

/// What a confirmed [`start`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// The move was made, or, for the account the record already names, the values saved.
    Made,
    /// The record's provider group is no longer the one the move was decided against, as when a
    /// save of the release search came between the form and its confirmation: nothing changed.
    ChangedMeanwhile,
}

/// What the switches of this module are, for [`in_own_task`] and [`stopped_part_way`].
const DEBRID_ACCOUNT: &str = "switch to another debrid account";

/// What `what`, work whose task panicked, answers, as a save that failed.
pub(crate) fn stopped_part_way(what: &str) -> String {
    format!("the {what} stopped part-way")
}

/// Run `work` in a task of its own and wait for its answer: `what` is a save of the settings
/// record (`AppState::change_settings`), a record of a connection's identity
/// (`AppState::record_identity`), a dismissal of a finished move ([`dismiss_finished`]) or a switch
/// to another debrid account or Jellyfin server. The task goes on to its end when its caller is
/// dropped, so the work is not cut short by the request that asked for it: a switch still waiting
/// for its gate goes on, since the admin asked for it, and is made or given up within
/// [`SWITCH_BOUND`]; work already writing finishes the swap and the rest. The task logs through
/// the caller's subscriber. `None` when the task panicked, which is logged at error with `what`.
pub(crate) async fn in_own_task<T: Send + 'static>(
    what: &'static str,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Option<T> {
    use tracing::instrument::WithSubscriber;
    match tokio::spawn(work.with_current_subscriber()).await {
        Ok(answer) => Some(answer),
        Err(e) => {
            tracing::error!(
                "The {what} stopped part-way ({})",
                if e.is_panic() {
                    "it panicked"
                } else {
                    "it was cancelled"
                }
            );
            None
        }
    }
}

/// [`start`]'s work, in its own task.
async fn start_in(
    app: &AppState,
    debrid: DebridSettings,
    account: String,
    against: DebridSettings,
) -> Result<Started, AppError> {
    let Some(_switch) = app.run_gate.switch(SWITCH_BOUND).await else {
        info!(
            "The library stayed busy for {}s, so it was not moved to another debrid account",
            SWITCH_BOUND.as_secs()
        );
        return Err(AppError::LibraryBusy);
    };
    let saves = app.connections.lock_saves().await;
    let mut record = app.stored_settings(&saves).await?;
    if record.debrid != against {
        info!("The provider settings changed since the move was asked for, so nothing was moved");
        return Ok(Started::ChangedMeanwhile);
    }
    let stays = names_account(&record, &debrid, &account);
    record.debrid = debrid;
    record.identity.debrid_account = Some(account);
    if stays {
        app.put_settings(&saves, record).await?;
        return Ok(Started::Made);
    }
    switch(app, &saves, record).await?;
    Ok(Started::Made)
}

/// What [`save_over_empty_library`] did.
pub enum EmptyLibrarySave<R> {
    /// Saved; when the record names another account now, switched to it as a move does.
    Saved,
    /// The library holds a copy now, or a move waits for a release ([`holds_copies`]), so the
    /// change is a move for the admin to confirm, and nothing was saved.
    HoldsCopy,
    /// The runs in flight did not end within [`SWITCH_BOUND`], so nothing was saved.
    Busy,
    /// `change` refused, or the record could not be read or written, or a client built: nothing
    /// was saved.
    NotSaved(crate::app_state::SettingsNotChanged<R>),
}

/// Decision 2: the save of a token for another account while the library holds no copy, which
/// changes the account too and so is guarded as a move is. It takes the run gate for writing
/// (at most [`SWITCH_BOUND`]), asks [`holds_copies`] under it (an owned record, or a release a
/// stored move still waits for, makes it [`EmptyLibrarySave::HoldsCopy`]), then under the saves
/// lock applies `change` to the record as stored now. When the record then names another provider
/// or account than it did, the save is a switch ([`switch`]) with the move's state made as
/// [`start`] makes it, so the old account's records are forgotten in the same transaction;
/// otherwise it is saved as any other value. It runs in a task of its own, as [`start`] does.
pub async fn save_over_empty_library<R: Send + 'static>(
    app: &AppState,
    change: impl FnOnce(&mut Settings) -> Result<(), R> + Send + 'static,
) -> EmptyLibrarySave<R> {
    let app = app.clone();
    in_own_task(DEBRID_ACCOUNT, async move { save_in(&app, change).await })
        .await
        .unwrap_or_else(|| {
            EmptyLibrarySave::NotSaved(crate::app_state::SettingsNotChanged::Failed(
                AppError::Task(stopped_part_way(DEBRID_ACCOUNT)),
            ))
        })
}

/// [`save_over_empty_library`]'s work, in its own task.
async fn save_in<R>(
    app: &AppState,
    change: impl FnOnce(&mut Settings) -> Result<(), R>,
) -> EmptyLibrarySave<R> {
    use crate::app_state::SettingsNotChanged::{Failed, Refused};
    let Some(_switch) = app.run_gate.switch(SWITCH_BOUND).await else {
        return EmptyLibrarySave::Busy;
    };
    match holds_copies(&app.store).await {
        Ok(false) => {}
        Ok(true) => return EmptyLibrarySave::HoldsCopy,
        Err(e) => return EmptyLibrarySave::NotSaved(Failed(e)),
    }
    let saves = app.connections.lock_saves().await;
    let mut record = match app.stored_settings(&saves).await {
        Ok(record) => record,
        Err(e) => return EmptyLibrarySave::NotSaved(Failed(e)),
    };
    let account = |s: &Settings| (s.debrid.provider.clone(), s.identity.debrid_account.clone());
    let before = account(&record);
    if let Err(refusal) = change(&mut record) {
        return EmptyLibrarySave::NotSaved(Refused(refusal));
    }
    let saved = if account(&record) == before {
        app.put_settings(&saves, record).await
    } else {
        switch(app, &saves, record).await
    };
    match saved {
        Ok(()) => EmptyLibrarySave::Saved,
        Err(e) => EmptyLibrarySave::NotSaved(Failed(e)),
    }
}

/// Whether `state` is a move to show on the Settings page: one with releases waiting, or a finished
/// one that brought something over, gave something up or left a copy of several films in the old
/// account, and has not been dismissed.
pub fn is_shown(state: &MoveState) -> bool {
    !state.waiting.is_empty()
        || state.brought_over > 0
        || state.given_up > 0
        || state.several_films_left > 0
}

/// What a dismissal is, for [`in_own_task`] and [`stopped_part_way`].
const MOVE_DISMISSAL: &str = "dismissal of a finished move";

/// Dismiss a finished move's line on the Settings page: under the saves lock, which a switch holds
/// while it writes a new move, a stored move with nothing waiting is replaced by one that shows
/// nothing. A move still running is left as it is. Returns whether a move was dismissed. It takes
/// the lock, then reads and writes in a task of its own that owns the hold ([`in_own_task`]), so a
/// request dropped while the write commits leaves the move dismissed and the lock held to the end
/// of the write. A caller dropped while it waits for the lock dismisses nothing.
pub async fn dismiss_finished(app: &AppState) -> Result<bool, AppError> {
    let saves = app.connections.lock_saves().await;
    let store = app.store.clone();
    in_own_task(MOVE_DISMISSAL, async move {
        let _saves = saves;
        match load_state(&store).await? {
            Some(state) if state.waiting.is_empty() && is_shown(&state) => {
                save_state(&store, &MoveState::default()).await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    })
    .await
    .unwrap_or_else(|| Err(AppError::Task(stopped_part_way(MOVE_DISMISSAL))))
}

/// What [`run_once`] did with one waiting release.
enum Handled {
    /// It is in the library: brought over.
    BroughtOver,
    /// It is given up, for good.
    GivenUp,
    /// The new account was asked for it and took the add: its copy waits for `observe`'s check,
    /// or, when its record could not be written, it is asked for again at the next run. Either
    /// way it cost a request and shows the account takes adds.
    Asked,
    /// The new account was asked for it and refused it: given up, for good.
    Refused,
    /// The new account was asked for it and the add failed with no refusal (a 5xx, a 408, no
    /// answer): it waits, unless that has happened [`MAX_FAILED_ADDS`] times.
    AddFailed,
    /// Nothing this run: its copy waits for its check, or a record of it appeared while it was
    /// being asked for.
    NotYet,
    /// It needs an add and none was made this run: the run's asking had ended (its limit, or two
    /// refusals since its last add taken or refused for its own release), or the add could not
    /// start (another staging holds its intent).
    NotAsked,
    /// The provider is busy: nothing more is asked for this run.
    Busy,
    /// The new account refused the add with this 401 or 403, which can be about the token or the
    /// account, or about the release: [`run_once`] sets it aside, and the run's other adds decide.
    AuthRefused(reqwest::StatusCode),
}

/// A release a 401 or a 403 refused in this run, with the status, and whether that refusal has
/// counted a failed add against it yet.
struct RefusedHere {
    item: MoveItem,
    status: reqwest::StatusCode,
    counted: bool,
}

/// What a run reads before it handles a release: what the library holds, by lowercased hash; the
/// titles on a list and those leaving; and the new account's listing, as lowercased hashes.
struct RunReads {
    owned: HashMap<String, OwnedRecord>,
    listed: HashSet<(MediaType, u64)>,
    leaving: HashSet<(MediaType, u64)>,
    present: HashSet<String>,
}

/// Rules 32 to 34 for one waiting `item`, against what the run read (`reads`). A release whose copy
/// is `Verified` is brought over, and one still `Pending` waits for its check. With no copy: a
/// release that names nothing is given up, and so is one on its title's blacklist (a check rejected
/// it, before the move or as `observe` checked it in the new account). One the new account already
/// holds is brought over with no add, for the account mirror to adopt (rule 34). A show request
/// naming no episode cannot be checked and is given up. A release whose title is on no list now is
/// given up when its title was listed when the move noted it, or has a leaving time now (rule 30 at
/// the time of the run); one whose title was on no list then and has no leaving time is asked for.
/// Any other is added through the path a fetched copy takes (`AcquisitionEngine::add_release`) and
/// recorded `Pending`, with its request, origin, episodes and quality. An add the provider
/// refuses for the release (a 4xx other than 401, 403, 408 and 429) gives the release up; a 401 or
/// a 403 is [`Handled::AuthRefused`], for [`run_once`] to decide; one that fails otherwise is
/// [`Handled::AddFailed`]. An add the account took whose record could not be written is
/// [`Handled::Asked`] too, since it cost a request and the account took it. With `may_ask` false,
/// one that would be asked for waits for the next run ([`Handled::NotAsked`]).
async fn handle(app: &AppState, item: &MoveItem, reads: &RunReads, may_ask: bool) -> Handled {
    let hash = item.hash.to_ascii_lowercase();
    if let Some(rec) = reads.owned.get(&hash) {
        return match rec.status {
            OwnedStatus::Verified => Handled::BroughtOver,
            OwnedStatus::Pending => Handled::NotYet,
        };
    }
    let title = title_of(&item.request);
    if hash.is_empty() {
        return Handled::GivenUp;
    }
    let rejected = app
        .store
        .blacklisted_hashes_for(item.request.kind, item.request.tmdb_id)
        .await;
    if rejected.contains(&hash) {
        debug!("move: tmdb {}: {hash} failed a check; given up", title.1);
        return Handled::GivenUp;
    }
    if reads.present.contains(&hash) {
        debug!(
            "move: tmdb {}: {hash} is in the new account already",
            title.1
        );
        return Handled::BroughtOver;
    }
    if crate::acquire::requests_no_episode(&item.request) {
        debug!(
            "move: a release of tmdb {} cannot be checked; given up",
            title.1
        );
        return Handled::GivenUp;
    }
    if !reads.listed.contains(&title) && (!item.on_no_list || reads.leaving.contains(&title)) {
        debug!(
            "move: tmdb {} has left every list; {hash} is given up",
            title.1
        );
        return Handled::GivenUp;
    }
    if !may_ask {
        return Handled::NotAsked;
    }
    let added = app
        .engine
        .add_release(
            &item.request,
            item.origin,
            &hash,
            item.provides.clone(),
            item.quality.clone(),
            true,
        )
        .await;
    match added {
        Added::Pending => {
            // As after any fetch, a title whose last entry left while the add ran starts leaving.
            // A title that was on no list when the move noted it starts none, so the list
            // maintenance gives it to the designated user.
            if !item.on_no_list {
                if let Err(e) = app
                    .store
                    .set_leaving_if_unlisted(vec![title.clone()], crate::now_unix_secs())
                    .await
                {
                    warn!(
                        "move: starting the leaving time of tmdb {} failed: {e}",
                        title.1
                    );
                }
            }
            Handled::Asked
        }
        Added::Failed { busy: true, .. } => Handled::Busy,
        // A 401 or a 403 can be about the token or the account (a subscription that lapsed, a
        // limit of the plan, TorBox's passing `AUTH_ERROR`) or about this release, and one answer
        // does not say which: `run_once` lets the run's other adds decide.
        Added::Failed {
            status:
                Some(status @ (reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN)),
            ..
        } => {
            debug!(
                "move: the new account refused the add of {hash} ({status}); the run's other \
                 adds decide whether it counts against the release"
            );
            Handled::AuthRefused(status)
        }
        Added::Failed { status, .. }
            if crate::error::ConnectionFailure::of_status(status)
                == crate::error::ConnectionFailure::Refused =>
        {
            info!(
                "move: the new account refused {hash} (tmdb {}); given up",
                title.1
            );
            Handled::Refused
        }
        Added::Failed { .. } => Handled::AddFailed,
        Added::NotClaimed => Handled::NotAsked,
        Added::OwnedMeanwhile(_) => Handled::NotYet,
        Added::NotRecorded => Handled::Asked,
    }
}

/// Count one failed add against each release in `refused` whose refusal has not counted yet, now
/// that an add the account took or judged in this run, or the lack of any other release to compare
/// it with, says the refusal was about the release. Each is logged at info with its hash, the
/// status and its count out of [`MAX_FAILED_ADDS`]; one that reaches it is given up (counted in
/// `state`) and taken out of `refused`.
fn count_refused(refused: &mut Vec<RefusedHere>, state: &mut MoveState) {
    refused.retain_mut(|r| {
        if r.counted {
            return true;
        }
        r.counted = true;
        r.item.failed_adds += 1;
        let given_up = r.item.failed_adds >= MAX_FAILED_ADDS;
        info!(
            "move: the new account refused the add of {} ({}), and the refusal counts against \
             the release: {} of {MAX_FAILED_ADDS} failed adds{}",
            r.item.hash,
            r.status,
            r.item.failed_adds,
            if given_up { "; given up" } else { "" }
        );
        if given_up {
            state.given_up += 1;
        }
        !given_up
    });
}

/// One run of the move (rules 32 to 34): go through the waiting releases in the order they were
/// noted ([`handle`]), settling each whose outcome the store or the listing shows, which costs no
/// request, and asking the new account for at most [`RELEASES_PER_RUN`] of the rest. Returns how
/// many it handled: brought over, given up or asked for, an add refused with a 401 or a 403
/// included. A release whose copy waits for its check is handled once it is settled. The run holds
/// the run gate for reading, and stops at its next release while a switch waits or once the
/// provider is busy.
///
/// An add refused with a 401 or a 403 sets its release aside, and the run goes on, the refused add
/// counting against its limit. An add in the same run that the account takes, or refuses for its
/// own release, before the refusal or after it, shows that the account takes adds, so the refusal
/// was about the release: it counts one failed add ([`count_refused`]), at once when that add came
/// first. Two adds refused with a 401 or a 403 since the run's last such add, or since its start
/// when it has none, end the asking: the rest of the list is walked with no add, to learn whether
/// another release needs one. So a lapse in the middle of a run counts against two releases at
/// most, and two refused for their own sake, one after the other, leave the releases behind them
/// to the next run. A run with no such add counts the refusals only when it walked the whole list
/// and no other release needs an add (one past the limit or the end of the asking, one whose add
/// could not start, or one whose add failed with no refusal and did not give it up); a run cut
/// short by a busy provider or a waiting switch counts nothing. Every release a 401 or a 403
/// refused in the run, and still waiting, then moves behind the rest of the list in the order it
/// was refused, so the next run starts with the others.
///
/// It first reads the move's state, the owned records, the lists and the new account's listing;
/// when one cannot be read, or the listing is a suspect empty one, it handles nothing and the next
/// run tries again. The state is written back only when the run handled something; a write that
/// fails leaves the next run to find the same outcomes again in the store, except that a release
/// the account refused is asked for once more and a failed add is not counted.
pub async fn run_once(app: &AppState) -> usize {
    let _run = app.run_gate.run().await;
    let mut state = match load_state(&app.store).await {
        Ok(Some(state)) if !state.waiting.is_empty() => state,
        Ok(_) => return 0,
        Err(e) => {
            warn!("move: the state of the account move could not be read ({e}); trying again at the next run");
            return 0;
        }
    };
    // As every job that needs the provider: nothing while no provider or no TMDB key is set.
    if !app.connections.ready_to_run() {
        return 0;
    }
    let owned: HashMap<String, OwnedRecord> = match app.store.try_all_owned().await {
        Ok(owned) => owned
            .into_iter()
            .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec))
            .collect(),
        Err(e) => {
            warn!("move: the owned records could not be read ({e}); trying again at the next run");
            return 0;
        }
    };
    let (listed, leaving) = match app.store.list_snapshot().await {
        Ok(lists) => (
            lists
                .entries
                .into_iter()
                .map(|e| (e.media_type, e.tmdb_id))
                .collect::<HashSet<_>>(),
            lists
                .leaving
                .into_iter()
                .map(|(media_type, tmdb_id, _)| (media_type, tmdb_id))
                .collect::<HashSet<_>>(),
        ),
        Err(e) => {
            warn!("move: the lists could not be read ({e}); trying again at the next run");
            return 0;
        }
    };
    let torrents = match app.provider.get_torrents().await {
        Ok(torrents) => torrents,
        Err(e) => {
            warn!("move: the new account could not be listed ({e}); trying again at the next run");
            return 0;
        }
    };
    if crate::tasks::listing_is_suspect(&app.store, &torrents).await {
        warn!("move: the new account's listing is empty while the library is not; trying again at the next run");
        return 0;
    }
    let reads = RunReads {
        owned,
        listed,
        leaving,
        present: torrents
            .iter()
            .map(|t| t.hash.to_ascii_lowercase())
            .collect(),
    };
    let (mut handled, mut asked) = (0, 0);
    let mut kept = Vec::with_capacity(state.waiting.len());
    // The releases a 401 or a 403 refused in this run and still waiting, in the order refused.
    let mut refused: Vec<RefusedHere> = Vec::new();
    // Whether an add in this run was taken, or refused for its own release: the account takes
    // adds, so a 401 or a 403 in this run was about its release.
    let mut adds_taken = false;
    // How many adds were refused with a 401 or a 403 since the run's last add taken or refused for
    // its own release, or since its start when it had neither. Two end the asking. An add that
    // fails with no refusal leaves it as it is.
    let mut refused_since_taken = 0;
    // Whether the run stopped before it walked the whole list, and whether another release still
    // needs an add: either leaves a refusal with nothing to compare it with uncounted.
    let (mut cut_short, mut another_needs_an_add) = (false, false);
    let mut items = std::mem::take(&mut state.waiting).into_iter();
    for mut item in items.by_ref() {
        if app.run_gate.switch_waiting() {
            kept.push(item);
            cut_short = true;
            break;
        }
        // Two adds refused since the last one taken or refused for its own release end the
        // asking; the walk goes on.
        let may_ask = asked < RELEASES_PER_RUN && refused_since_taken < 2;
        match handle(app, &item, &reads, may_ask).await {
            Handled::BroughtOver => {
                state.brought_over += 1;
                handled += 1;
            }
            Handled::GivenUp => {
                state.given_up += 1;
                handled += 1;
            }
            Handled::Refused => {
                state.given_up += 1;
                handled += 1;
                asked += 1;
                adds_taken = true;
                refused_since_taken = 0;
                count_refused(&mut refused, &mut state);
            }
            Handled::Asked => {
                handled += 1;
                asked += 1;
                kept.push(item);
                adds_taken = true;
                refused_since_taken = 0;
                count_refused(&mut refused, &mut state);
            }
            Handled::AddFailed => {
                handled += 1;
                asked += 1;
                item.failed_adds += 1;
                if item.failed_adds >= MAX_FAILED_ADDS {
                    info!(
                        "move: the add of {} failed {MAX_FAILED_ADDS} times; given up",
                        item.hash
                    );
                    state.given_up += 1;
                } else {
                    another_needs_an_add = true;
                    kept.push(item);
                }
            }
            Handled::NotYet => kept.push(item),
            Handled::NotAsked => {
                another_needs_an_add = true;
                kept.push(item);
            }
            Handled::Busy => {
                info!("move: the new account is busy; the rest waits for the next run");
                kept.push(item);
                cut_short = true;
                break;
            }
            Handled::AuthRefused(status) => {
                handled += 1;
                asked += 1;
                refused_since_taken += 1;
                refused.push(RefusedHere {
                    item,
                    status,
                    counted: false,
                });
                if adds_taken {
                    count_refused(&mut refused, &mut state);
                }
                if refused_since_taken == 2 {
                    let took = if adds_taken {
                        "since it last took an add or refused one for its release"
                    } else {
                        "and took none"
                    };
                    warn!(
                        "move: the new account refused two adds in this run {took} ({status}), \
                         which points to the token or the account; no more adds are sent this \
                         run"
                    );
                }
            }
        }
    }
    // With no add taken, a refusal counts only when nothing is left to compare it with.
    if !cut_short && !another_needs_an_add {
        count_refused(&mut refused, &mut state);
    }
    kept.extend(items);
    kept.extend(refused.into_iter().map(|r| r.item));
    state.waiting = kept;
    if handled > 0 {
        if let Err(e) = save_state(&app.store, &state).await {
            warn!("move: the state of the account move could not be saved ({e})");
        }
        info!(
            "move: {} brought over, {} given up, {} still waiting",
            state.brought_over,
            state.given_up,
            state.waiting.len()
        );
    }
    handled
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scraper::MediaKind;
    use crate::store::OwnedStatus;

    /// An owned record of the `kind` title `tmdb_id`, for the request's `episode` (season 1) when
    /// given, supplying `provides`, `Verified`, listed by Alex.
    pub(super) fn owned(
        kind: MediaKind,
        tmdb_id: u64,
        episode: Option<u32>,
        provides: &[(u32, u32)],
    ) -> OwnedRecord {
        let media_type = crate::tasks::media_type_of(kind);
        OwnedRecord {
            request: AcquireRequest {
                imdb_id: format!("tt{tmdb_id:07}"),
                tmdb_id,
                kind,
                season: episode.map(|_| 1),
                episode,
                original_language: Some("en".into()),
                spoken_languages: Some(vec!["en".into()]),
                metadata: crate::vfs::MediaMetadata {
                    title: format!("Title {tmdb_id}"),
                    year: Some("2001".into()),
                    media_type,
                    external_id: Some(format!("tmdb:{tmdb_id}")),
                },
            },
            origin: Origin::Fetched,
            added_at: 5,
            status: OwnedStatus::Verified,
            provides: provides.to_vec(),
            quality: None,
        }
    }

    /// Rule 30: each copy becomes an item with its release, its title and the episodes it supplies;
    /// two copies of one title are both kept; a copy of a title that is leaving is left out, and a
    /// film and a show sharing an id are told apart. A season pack recorded with no episode in its
    /// request (an account-mirror copy) is asked for by its first episode, so `observe` can check
    /// it.
    #[test]
    fn every_copy_becomes_an_item_except_those_of_a_leaving_title() {
        let mut mirror_pack = owned(MediaKind::Series, 7, None, &[(2, 1), (1, 2), (1, 1)]);
        mirror_pack.origin = Origin::AddedDirectly;
        let quality = crate::release::QualitySummary {
            resolution: 2160,
            unverified: true,
            ..Default::default()
        };
        let first = OwnedRecord {
            quality: Some(quality.clone()),
            ..owned(MediaKind::Movie, 1, None, &[])
        };
        let owned_records = vec![
            ("AAAA".to_string(), first),
            ("bbbb".to_string(), owned(MediaKind::Movie, 1, None, &[])),
            ("cccc".to_string(), owned(MediaKind::Movie, 2, None, &[])),
            (
                "dddd".to_string(),
                owned(MediaKind::Series, 2, Some(3), &[(1, 3)]),
            ),
            ("eeee".to_string(), mirror_pack),
        ];
        let leaving: HashSet<(MediaType, u64)> = [(MediaType::Movie, 2)].into();

        let items = plan(&owned_records, &leaving, &HashSet::new()).items;

        let hashes: Vec<&str> = items.iter().map(|i| i.hash.as_str()).collect();
        assert_eq!(hashes, ["aaaa", "bbbb", "dddd", "eeee"]);
        assert_eq!(items[0].request.tmdb_id, 1);
        assert_eq!(items[0].request.kind, MediaKind::Movie);
        assert_eq!(items[0].origin, Origin::Fetched);
        assert!(items[0].provides.is_empty());
        assert_eq!(items[0].quality, Some(quality), "the old record's quality");
        assert_eq!(items[1].quality, None);
        let episode = &items[2];
        assert_eq!(episode.request.kind, MediaKind::Series);
        assert_eq!(
            (episode.request.season, episode.request.episode),
            (Some(1), Some(3))
        );
        assert_eq!(episode.provides, [(1, 3)]);
        let pack = &items[3];
        assert_eq!(
            (pack.request.season, pack.request.episode),
            (Some(1), Some(1))
        );
        assert_eq!(pack.provides, [(2, 1), (1, 2), (1, 1)]);
        assert_eq!(pack.origin, Origin::AddedDirectly);
    }

    /// C-I1 of the final review: a film's copy whose release holds several films (`collections`)
    /// is left out of the plan and counted, since the new account's check would reject it as a
    /// pack and replace it with one film. A show's pack among `collections` is noted as any copy
    /// is, and a copy of several films whose title is leaving is left out as a leaving one, not
    /// counted.
    #[test]
    fn the_plan_leaves_a_copy_of_several_films_out_and_counts_it() {
        let owned_records = vec![
            ("COLL".to_string(), owned(MediaKind::Movie, 1, None, &[])),
            ("film".to_string(), owned(MediaKind::Movie, 2, None, &[])),
            (
                "pack".to_string(),
                owned(MediaKind::Series, 3, None, &[(1, 1), (1, 2)]),
            ),
            ("gone".to_string(), owned(MediaKind::Movie, 4, None, &[])),
        ];
        let leaving: HashSet<(MediaType, u64)> = [(MediaType::Movie, 4)].into();
        let collections: HashSet<String> = ["coll", "pack", "gone"].map(String::from).into();

        let planned = plan(&owned_records, &leaving, &collections);

        let hashes: Vec<&str> = planned.items.iter().map(|i| i.hash.as_str()).collect();
        assert_eq!(hashes, ["film", "pack"]);
        assert_eq!(planned.several_films, 1);
        assert_eq!(
            plan(&owned_records, &leaving, &HashSet::new()).several_films,
            0,
            "a library with no copy of several films"
        );
    }

    /// A switch waits for the runs in flight, holds off a run that starts while it waits, and gives
    /// up after its bound with nothing held. The waiting flag is set only while it waits, also when
    /// its future is dropped mid-wait.
    #[tokio::test(start_paused = true)]
    async fn a_switch_waits_for_the_runs_in_flight_and_gives_up_after_its_bound() {
        let gate = std::sync::Arc::new(RunGate::default());
        assert!(!gate.switch_waiting());
        let run = gate.run().await;
        let switching = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.switch(Duration::from_secs(5)).await.is_some() })
        };
        tokio::task::yield_now().await;
        assert!(gate.switch_waiting(), "a switch waits");
        let late = {
            let gate = gate.clone();
            tokio::spawn(async move {
                let _run = gate.run().await;
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !late.is_finished(),
            "a run that starts now waits behind the switch"
        );
        drop(run);
        assert!(switching.await.unwrap(), "the switch takes the gate");
        late.await.unwrap();
        assert!(!gate.switch_waiting());

        let run = gate.run().await;
        assert!(gate.switch(Duration::from_secs(60)).await.is_none());
        assert!(
            !gate.switch_waiting(),
            "a switch that gave up waits no more"
        );
        let dropped = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.switch(Duration::from_secs(600)).await.is_some() })
        };
        tokio::task::yield_now().await;
        assert!(gate.switch_waiting());
        dropped.abort();
        let _ = dropped.await;
        assert!(!gate.switch_waiting(), "a dropped switch waits no more");
        drop(run);
    }

    /// A stored state with fields missing reads with their defaults, and an item that names
    /// nothing reads as one with no release.
    #[tokio::test]
    async fn a_stored_state_reads_back_and_one_missing_fields_reads_with_defaults() {
        let store = Store::in_memory();
        assert!(load_state(&store).await.unwrap().is_none());
        let state = MoveState {
            waiting: vec![MoveItem {
                hash: "aaaa".into(),
                ..MoveItem::default()
            }],
            brought_over: 2,
            given_up: 1,
            several_films_left: 3,
        };
        save_state(&store, &state).await.unwrap();
        let back = load_state(&store).await.unwrap().unwrap();
        assert_eq!(back.waiting.len(), 1);
        assert_eq!(back.waiting[0].hash, "aaaa");
        assert_eq!((back.brought_over, back.given_up), (2, 1));
        assert_eq!(back.several_films_left, 3);

        // A state stored before the count of copies of several films reads with none.
        store
            .set_ui_setting(MOVE_KEY, r#"{"waiting":[{}],"given_up":4}"#.into())
            .await
            .unwrap();
        let back = load_state(&store).await.unwrap().unwrap();
        assert_eq!(back.waiting[0].hash, "");
        assert_eq!((back.brought_over, back.given_up), (0, 4));
        assert_eq!(back.several_films_left, 0);
    }

    /// A stored item keeps the version 9 shape: a `provenance` key and no `origin` key, and an
    /// item written by an earlier build reads back as `Fetched` or `AddedDirectly` by its entries.
    #[tokio::test]
    async fn a_stored_item_keeps_writing_a_provenance_key() {
        let store = Store::in_memory();
        let state = MoveState {
            waiting: vec![
                MoveItem {
                    hash: "fetched".into(),
                    origin: Origin::Fetched,
                    ..MoveItem::default()
                },
                MoveItem {
                    hash: "direct".into(),
                    origin: Origin::AddedDirectly,
                    ..MoveItem::default()
                },
            ],
            ..MoveState::default()
        };
        save_state(&store, &state).await.unwrap();
        let row = store.raw_ui_setting_row(MOVE_KEY).unwrap();
        let text: String = serde_json::from_slice(&row).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        for item in raw["waiting"].as_array().unwrap() {
            assert!(item.get("origin").is_none(), "{item}");
        }
        assert_eq!(
            raw["waiting"][0]["provenance"],
            serde_json::json!({"entries": [{"Watchlist": {"user": ""}}]})
        );
        assert_eq!(
            raw["waiting"][1]["provenance"],
            serde_json::json!({"entries": []})
        );

        let legacy = r#"{"waiting":[
            {"hash":"a","provenance":{"entries":[{"Watchlist":{"user":"u"}}]}},
            {"hash":"b","provenance":{"entries":["Manual"]}},
            {"hash":"c"}]}"#;
        store.set_ui_setting(MOVE_KEY, legacy.into()).await.unwrap();
        let back = load_state(&store).await.unwrap().unwrap();
        let origins: Vec<Origin> = back.waiting.iter().map(|i| i.origin).collect();
        assert_eq!(
            origins,
            [
                Origin::Fetched,
                Origin::AddedDirectly,
                Origin::AddedDirectly
            ]
        );
    }

    // ── start ────────────────────────────────────────────────────────────────

    use crate::acquire::{Prober, TitleCheck, TitleValidator};
    use crate::probe::{ProbeError, Track};
    use crate::provider::{DebridProvider, MockProvider};
    use crate::rd_client::{Torrent, TorrentFile, TorrentInfo};
    use crate::settings::Settings;
    use crate::tasks::test_support::list;
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::watchlist::EntryOrigin;
    use std::sync::Arc;

    /// [`start`] confirmed against the provider group the record holds now, as a confirmation sent
    /// with no save in between is. The test of a confirmation after another save calls [`start`]
    /// itself.
    async fn start_against_stored(
        app: &AppState,
        debrid: DebridSettings,
        account: String,
    ) -> Result<Started, AppError> {
        let against = crate::settings::load(&app.store)
            .await
            .unwrap()
            .map(|s| s.debrid)
            .unwrap_or_default();
        super::start(app, debrid, account, against).await
    }

    /// The settings record of the test apps' own connections (TorBox's token `tb` and the TMDB key
    /// `k`), whose account is `acct-old`.
    fn old_record() -> Settings {
        let mut s = Settings::default();
        s.debrid.provider = Some("torbox".into());
        s.debrid.token = Some("tb".into());
        s.tmdb.api_key = Some("k".into());
        s.identity.debrid_account = Some("acct-old".into());
        s
    }

    /// The new account's debrid values: TorBox's token `tok-new`.
    fn new_debrid() -> DebridSettings {
        DebridSettings {
            provider: Some("torbox".into()),
            token: Some("tok-new".into()),
            ..Default::default()
        }
    }

    /// An app after setup over `store`, on the old account's `provider`, with [`old_record`]
    /// stored, whose clients built from now on send to `account` (a loopback server).
    async fn app_on(
        store: Store,
        provider: Arc<dyn DebridProvider>,
        account: Option<&Loopback>,
    ) -> AppState {
        let app = crate::tasks::test_support::test_app(store, provider, None, false).await;
        crate::settings::save(&app.store, &old_record())
            .await
            .unwrap();
        app.connections
            .send_to(account.map(|a| a.base.as_str()), None);
        app
    }

    /// A fake TorBox account for the new token, at a loopback server: its listing holds `listed`
    /// (torrent id and hash), each a downloaded film with one video file, which `mylist?id=` gives
    /// too. Every other request answers 404.
    async fn new_account(listed: &'static [(u64, &'static str)]) -> Loopback {
        let item = |(id, hash): &(u64, &str)| {
            format!(
                r#"{{"id":{id},"hash":"{hash}","name":"Film.{id}","download_finished":true,"files":[{{"id":0,"name":"Film.{id}/Film.{id}.mkv","size":900000000}}]}}"#
            )
        };
        serve_fn(move |req| {
            let not_found = || {
                Reply::json(
                    404,
                    r#"{"success":false,"error":"NOT_FOUND","detail":"","data":null}"#,
                )
            };
            let target = req.split(' ').nth(1).unwrap_or_default();
            if let Some(rest) = target.strip_prefix("/torrents/mylist?id=") {
                let id: u64 = rest
                    .split('&')
                    .next()
                    .unwrap_or_default()
                    .parse()
                    .unwrap_or(0);
                return match listed.iter().find(|(i, _)| *i == id) {
                    Some(t) => {
                        Reply::json(200, format!(r#"{{"success":true,"data":{}}}"#, item(t)))
                    }
                    None => not_found(),
                };
            }
            if target.starts_with("/torrents/mylist") {
                let items: Vec<String> = if target.contains("offset=0") {
                    listed.iter().map(item).collect()
                } else {
                    Vec::new()
                };
                return Reply::json(
                    200,
                    format!(r#"{{"success":true,"data":[{}]}}"#, items.join(",")),
                );
            }
            not_found()
        })
        .await
    }

    /// The old account's provider: `inner`, counting every call made to it. With `hold`, its
    /// listing number `held_listing` (0 for the first) signals the first `Notify` as it starts, then
    /// waits for the second.
    #[derive(Debug, Default)]
    struct OldAccount {
        inner: MockProvider,
        calls: AtomicUsize,
        hold: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        held_listing: usize,
        listings: AtomicUsize,
    }

    impl OldAccount {
        fn count(&self) {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl DebridProvider for OldAccount {
        fn name(&self) -> &'static str {
            "old"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.count();
            let listing = self.listings.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = &self.hold {
                if listing == self.held_listing {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.count();
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.count();
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, id: &str, files: &str) -> Result<(), reqwest::Error> {
            self.count();
            self.inner.select_files(id, files).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.count();
            self.inner.delete_torrent(id).await
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, AppError> {
            self.count();
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.count();
            self.inner.invalidate(loc).await
        }
        async fn account_id(&self) -> Result<String, AppError> {
            self.count();
            self.inner.account_id().await
        }
    }

    /// Put `tmdb_id` (a movie, or a show for `kind` Series) on Alex's list.
    async fn listed(store: &Store, kind: MediaKind, tmdb_id: u64) {
        list(
            store,
            "alex",
            crate::tasks::media_type_of(kind),
            tmdb_id,
            EntryOrigin::Ui,
            1,
        )
        .await;
    }

    /// Whether the served tree holds any file.
    fn holds_a_file(node: &crate::vfs::VfsNode) -> bool {
        match node {
            crate::vfs::VfsNode::Directory { children } => children.values().any(holds_a_file),
            _ => true,
        }
    }

    /// The film `hash` downloaded, with one video file, as the provider describes it.
    fn film_info(hash: &str) -> TorrentInfo {
        TorrentInfo {
            id: hash.into(),
            filename: format!("Film.{hash}.2001.1080p"),
            hash: hash.into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 1,
                path: format!("/Film.{hash}.2001.1080p.mkv"),
                bytes: 900_000_000,
                selected: 1,
            }],
            ..Default::default()
        }
    }

    /// The listing entry of the downloaded torrent `hash`, whose id is its hash.
    fn listing_entry(hash: &str) -> Torrent {
        Torrent {
            id: hash.into(),
            filename: format!("Film.{hash}"),
            hash: hash.into(),
            progress: 100.0,
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// Rules 30 and 31: a move notes every copy but those of a leaving title, forgets the old
    /// account's copies and switches to the new account in one step. The record holds the new
    /// account's values and id, with every other group as it was; the provider holder holds the new
    /// account's client; the configuration is the new one; the served tree is empty; the account
    /// counts as changed and the scan loop is woken. The next provider listing is not suspect,
    /// though every copy the library knew is gone from it. The users' lists are untouched.
    #[tokio::test]
    async fn a_move_notes_the_copies_forgets_them_and_switches_to_the_new_account() {
        let store = Store::in_memory();
        let account = new_account(&[]).await;
        let old: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app_on(store.clone(), old.clone(), Some(&account)).await;
        let mut record = old_record();
        record.quality.prefer_hdr = true;
        crate::settings::save(&store, &record).await.unwrap();
        listed(&store, MediaKind::Movie, 1).await;
        store
            .put_owned("AAAA".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        store
            .put_owned("bbbb".into(), owned(MediaKind::Movie, 2, None, &[]))
            .await
            .unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 2)], 5)
            .await
            .unwrap();
        store
            .put_matches(vec![(
                "t1".into(),
                film_info("aaaa"),
                owned(MediaKind::Movie, 1, None, &[]).request.metadata,
            )])
            .await
            .unwrap();
        *app.vfs.write().await = crate::vfs::DebridVfs::build(
            vec![(
                film_info("aaaa"),
                owned(MediaKind::Movie, 1, None, &[]).request.metadata,
            )],
            &crate::vfs::SelectionMap::new(),
        );
        assert!(holds_a_file(&app.vfs.read().await.root));
        let scan_woken = app.scan_nudge.subscribe();
        let changes = app.connections.account_changes();

        start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap();

        assert!(
            !store.has_owned().await.unwrap(),
            "the old copies are forgotten"
        );
        let state = load_state(&store).await.unwrap().unwrap();
        let noted: Vec<&str> = state.waiting.iter().map(|i| i.hash.as_str()).collect();
        assert_eq!(noted, ["aaaa"], "the leaving title's copy is not noted");
        assert_eq!((state.brought_over, state.given_up), (0, 0));
        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.debrid, new_debrid());
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("acct-new"));
        assert!(
            stored.quality.prefer_hdr,
            "the other groups are as they were"
        );
        let held = app.connections.provider.get().unwrap();
        assert!(
            !Arc::ptr_eq(&held, &old),
            "the new account's client is in place"
        );
        assert_eq!(held.name(), "torbox");
        assert_eq!(
            app.config.get().provider,
            Some((crate::provider::ProviderKind::TorBox, "tok-new".into()))
        );
        assert!(
            !holds_a_file(&app.vfs.read().await.root),
            "the tree is empty"
        );
        assert_eq!(app.connections.account_changes(), changes + 1);
        assert!(scan_woken.has_changed().unwrap(), "the scan loop is woken");
        assert!(!crate::tasks::listing_is_suspect(&store, &[]).await);
        assert_eq!(
            store.all_list_entries().await.len(),
            1,
            "the lists are kept"
        );
        assert!(
            account.heads().is_empty(),
            "nothing is sent while the move switches"
        );
    }

    /// Decision 1: a token for the account the record already names moves nothing: the values are
    /// saved as any other, and the library, the scan state and the move's state are as they were.
    #[tokio::test]
    async fn a_token_for_the_account_the_record_names_saves_the_values_and_moves_nothing() {
        let store = Store::in_memory();
        let account = new_account(&[]).await;
        let app = app_on(
            store.clone(),
            Arc::new(MockProvider::default()),
            Some(&account),
        )
        .await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let changes = app.connections.account_changes();

        start_against_stored(&app, new_debrid(), "acct-old".into())
            .await
            .unwrap();

        assert!(store.get_owned("aaaa".into()).await.is_some());
        assert!(load_state(&store).await.unwrap().is_none());
        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.debrid.token.as_deref(), Some("tok-new"));
        assert_eq!(app.connections.account_changes(), changes);
    }

    /// Decision 1: before setup is finished a move brings nothing over, since no list exists yet,
    /// and the old account's records are forgotten all the same.
    #[tokio::test]
    async fn before_setup_a_move_notes_nothing_and_forgets_the_old_account() {
        let store = Store::in_memory();
        let app = crate::tasks::test_support::app_before_setup(
            store.clone(),
            Arc::new(MockProvider::default()),
            None,
            false,
        )
        .await;
        crate::settings::save(&store, &old_record()).await.unwrap();
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();

        start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap();

        assert!(!store.has_owned().await.unwrap());
        let state = load_state(&store).await.unwrap().unwrap();
        assert!(state.waiting.is_empty());
        assert_eq!(
            crate::settings::load(&store)
                .await
                .unwrap()
                .unwrap()
                .identity
                .debrid_account
                .as_deref(),
            Some("acct-new")
        );
    }

    /// What the running service and its store hold, for a check that a move changed nothing.
    async fn as_it_is(app: &AppState) -> (Arc<dyn DebridProvider>, String, String) {
        (
            app.connections.provider.get().unwrap(),
            format!(
                "{:?}",
                app.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY)
            ),
            format!(
                "{:?} {:?}",
                app.store.all_owned().await,
                app.store.raw_ui_setting_row(MOVE_KEY)
            ),
        )
    }

    /// Asserts `app` still runs as `before` says, its configuration is `config`, and no account
    /// change was counted.
    async fn unchanged(
        app: &AppState,
        before: &(Arc<dyn DebridProvider>, String, String),
        config: &Arc<crate::config::Config>,
    ) {
        let now = as_it_is(app).await;
        assert!(Arc::ptr_eq(&now.0, &before.0), "the provider client");
        assert_eq!(now.1, before.1, "the settings record");
        assert_eq!(now.2, before.2, "the owned records and the move's state");
        assert!(Arc::ptr_eq(&app.config.get(), config), "the configuration");
        assert_eq!(app.connections.account_changes(), 0);
    }

    /// B-M1 of the final review: a confirmation sent after another save of the provider group
    /// (here the release search's interval, from another tab) moves nothing and saves nothing, so
    /// the move cannot put back the group as the form saw it up to ten minutes earlier.
    #[tokio::test]
    async fn a_confirmation_after_another_save_of_the_provider_group_moves_nothing() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let against = old_record().debrid;
        let mut saved_meanwhile = old_record();
        saved_meanwhile.debrid.scraper_min_interval_ms = 4_000;
        crate::settings::save(&store, &saved_meanwhile)
            .await
            .unwrap();
        let before = as_it_is(&app).await;
        let config = app.config.get();

        let started = super::start(&app, new_debrid(), "acct-new".into(), against)
            .await
            .unwrap();

        assert_eq!(started, Started::ChangedMeanwhile);
        unchanged(&app, &before, &config).await;
        assert_eq!(
            crate::settings::load(&store).await.unwrap(),
            Some(saved_meanwhile)
        );
    }

    /// Decision 2: while a run holds the gate past the bound, the move gives up and changes
    /// nothing, and the library counts as busy.
    #[tokio::test(start_paused = true)]
    async fn a_move_gives_up_after_the_bound_and_changes_nothing() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let before = as_it_is(&app).await;
        let config = app.config.get();
        let run = app.run_gate.run().await;

        let started = tokio::time::Instant::now();
        let e = start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap_err();

        assert!(matches!(e, AppError::LibraryBusy), "{e}");
        assert!(started.elapsed() >= SWITCH_BOUND);
        assert!(!app.run_gate.switch_waiting());
        unchanged(&app, &before, &config).await;
        drop(run);
    }

    /// Asserts that `app` has made the whole switch to `acct-new`: the record names it, the holder
    /// holds the new account's client and not `old`, the old copy is forgotten, and the account
    /// counts as changed once.
    async fn switched_whole(app: &AppState, store: &Store, old: &Arc<dyn DebridProvider>) {
        let stored = crate::settings::load(store).await.unwrap().unwrap();
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("acct-new"));
        assert_eq!(stored.debrid, new_debrid());
        let held = app.connections.provider.get().unwrap();
        assert!(!Arc::ptr_eq(&held, old), "the holder holds the new client");
        assert_eq!(held.name(), "torbox");
        assert!(!store.has_owned().await.unwrap());
        assert_eq!(app.connections.account_changes(), 1);
    }

    /// Finding 1 of the review: the switch runs in a task of its own, so a caller that goes away
    /// while it waits for the gate (an admin's request the browser or a proxy dropped) does not cut
    /// it short. It goes on, and once the runs in flight end it is made in whole: the store and the
    /// holder's client name the same account.
    #[tokio::test]
    async fn a_caller_dropped_while_its_switch_waits_leaves_the_switch_whole() {
        let store = Store::in_memory();
        let old: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app_on(store.clone(), old.clone(), None).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let run = app.run_gate.run().await;
        let caller = {
            let app = app.clone();
            tokio::spawn(async move {
                start_against_stored(&app, new_debrid(), "acct-new".into()).await
            })
        };
        until("the switch waits for the gate", || {
            app.run_gate.switch_waiting()
        })
        .await;
        caller.abort();
        let _ = caller.await;
        drop(run);
        until("the switch is made", || {
            app.connections.account_changes() == 1
        })
        .await;
        switched_whole(&app, &store, &old).await;
    }

    /// Finding 1 of the review: a caller dropped while the store commits the switch's transaction
    /// leaves no half-made switch: the switch goes on in its own task once the commit ends, and
    /// the store and the holder's client name the same account.
    #[tokio::test]
    async fn a_caller_dropped_while_the_transaction_commits_leaves_the_switch_whole() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let old: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app_on(store.clone(), old.clone(), None).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        switch.hold_commits();
        let caller = {
            let app = app.clone();
            tokio::spawn(async move {
                start_against_stored(&app, new_debrid(), "acct-new".into()).await
            })
        };
        until("the switch's transaction is committing", || {
            switch.commit_held()
        })
        .await;
        caller.abort();
        let _ = caller.await;
        switch.release_commits();
        until("the switch is made", || {
            app.connections.account_changes() == 1
        })
        .await;
        switched_whole(&app, &store, &old).await;
    }

    /// Decision 1: a client that cannot be built, or a transaction the store refuses, changes
    /// nothing: the clients, the configuration, the record, the copies and the move's state are as
    /// they were.
    #[tokio::test]
    async fn a_move_that_cannot_build_or_save_changes_nothing() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let before = as_it_is(&app).await;
        let config = app.config.get();
        let mut unusable = new_debrid();
        unusable.scraper_proxy_url = Some("socks5://user:pa55word@proxy:1080".into());
        let e = start_against_stored(&app, unusable, "acct-new".into())
            .await
            .unwrap_err();
        assert!(!e.to_string().contains("pa55word"), "{e}");
        unchanged(&app, &before, &config).await;

        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let provider = app.connections.provider.get().unwrap();
        let config = app.config.get();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(0, per_commit);
        assert!(start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .is_err());
        switch.disarm();
        assert!(Arc::ptr_eq(
            &app.connections.provider.get().unwrap(),
            &provider
        ));
        assert!(Arc::ptr_eq(&app.config.get(), &config));
        assert_eq!(app.connections.account_changes(), 0);
        let reopened = switch.reopen();
        assert!(reopened.get_owned("aaaa".into()).await.is_some());
        assert!(load_state(&reopened).await.unwrap().is_none());
        assert_eq!(
            crate::settings::load(&reopened).await.unwrap(),
            Some(old_record())
        );
    }

    /// Rule 36: a second move made while one runs starts again from the copies the library holds
    /// then and the releases still waiting, each once, leaving out those of a leaving title, and
    /// counts afresh.
    #[tokio::test]
    async fn a_second_move_starts_from_the_copies_held_then_and_the_releases_still_waiting() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        for id in [1, 3] {
            listed(&store, MediaKind::Movie, id).await;
        }
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 4)], 5)
            .await
            .unwrap();
        for (hash, id) in [("aaaa", 1), ("bbbb", 6)] {
            store
                .put_owned(hash.into(), owned(MediaKind::Movie, id, None, &[]))
                .await
                .unwrap();
        }
        let item = |hash: &str, id| MoveItem {
            hash: hash.into(),
            request: owned(MediaKind::Movie, id, None, &[]).request,
            ..MoveItem::default()
        };
        save_state(
            &store,
            &MoveState {
                waiting: vec![
                    item("aaaa", 1),
                    MoveItem {
                        on_no_list: true,
                        ..item("cccc", 3)
                    },
                    item("dddd", 4),
                ],
                brought_over: 7,
                given_up: 2,
                several_films_left: 4,
            },
        )
        .await
        .unwrap();

        start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap();

        let state = load_state(&store).await.unwrap().unwrap();
        let noted: Vec<(&str, bool)> = state
            .waiting
            .iter()
            .map(|i| (i.hash.as_str(), i.on_no_list))
            .collect();
        assert_eq!(
            noted,
            [("aaaa", false), ("bbbb", true), ("cccc", true)],
            "a copy of a title on no list is noted so; a release carried over keeps its mark"
        );
        assert_eq!((state.brought_over, state.given_up), (0, 0));
        assert_eq!(state.several_films_left, 0, "counted afresh");
    }

    /// The requests `account` has had that start with `head` (such as `POST /torrents/controltorrent`).
    fn requests(account: &Loopback, head: &str) -> usize {
        account
            .heads()
            .iter()
            .filter(|h| h.starts_with(head))
            .count()
    }

    /// Wait up to ten seconds until `done` holds.
    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} within ten seconds"));
    }

    /// Decision 2: a scan tick in flight when a move starts holds the run gate, so the move waits
    /// for it; the tick sees the move waiting and ends at its next stage, before the switch. It sends
    /// nothing to either account and records nothing after it: the same-hash duplicate the old
    /// listing shows is deleted in neither account, and nothing it listed is identified or owned.
    /// The tick after the switch lists the new account.
    #[tokio::test]
    async fn a_scan_tick_in_flight_ends_before_the_switch_and_acts_on_nothing_after_it() {
        let store = Store::in_memory();
        let account = new_account(&[]).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let duplicate = |id: &str| Torrent {
            id: id.into(),
            ..listing_entry("aaaa")
        };
        let old = Arc::new(OldAccount {
            inner: MockProvider {
                torrents: vec![duplicate("t1"), duplicate("t2")],
                torrent_info: Some(film_info("aaaa")),
                ..MockProvider::default()
            },
            hold: Some((entered.clone(), release.clone())),
            ..OldAccount::default()
        });
        let app = app_on(store.clone(), old.clone(), Some(&account)).await;
        listed(&store, MediaKind::Movie, 1).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        store
            .put_authoritative(
                "aaaa".into(),
                owned(MediaKind::Movie, 1, None, &[]).request.metadata,
            )
            .await
            .unwrap();
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let scan = tokio::spawn(crate::tasks::run_scan_loop(app.clone(), shutdown));
        entered.notified().await;

        let moving = {
            let app = app.clone();
            tokio::spawn(async move {
                start_against_stored(&app, new_debrid(), "acct-new".into()).await
            })
        };
        until("the move waits for the tick", || {
            app.run_gate.switch_waiting()
        })
        .await;
        assert!(
            !moving.is_finished(),
            "the switch waits for the tick in flight"
        );
        release.notify_one();
        moving.await.unwrap().unwrap();
        until("the tick after the switch lists the new account", || {
            requests(&account, "GET /torrents/mylist?bypass_cache") > 0
        })
        .await;
        stop.send(true).unwrap();
        scan.await.unwrap();

        assert!(
            old.inner.deleted.lock().unwrap().is_empty(),
            "nothing deleted in the old account"
        );
        assert_eq!(requests(&account, "POST /torrents/controltorrent"), 0);
        assert!(
            store.load_all_matches().await.is_empty(),
            "nothing identified after the switch"
        );
        assert!(!store.has_owned().await.unwrap());
        assert_eq!(
            old.calls(),
            1,
            "the tick listed the old account once, before the switch"
        );
    }

    /// Decision 2: another account's token saved over an empty library changes the account as a
    /// move does. A scan tick in flight then ends before the switch; the tick after it starts from
    /// an empty scan state, so a torrent of the new account that has the id of one the old account
    /// listed is asked about afresh, not taken for the old one. The old account's leftovers are
    /// forgotten, and a finished move's counts start afresh. (While a move still waits for a
    /// release, the save is a move to confirm instead: C-M4 of the final review,
    /// `a_save_over_an_empty_library_is_a_move_while_a_move_waits`.)
    #[tokio::test]
    async fn a_token_saved_over_an_empty_library_switches_as_a_move_does() {
        let store = Store::in_memory();
        let account = new_account(&[(7, "bbbb")]).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let old = Arc::new(OldAccount {
            inner: MockProvider {
                torrents: vec![Torrent {
                    id: "7".into(),
                    ..listing_entry("aaaa")
                }],
                torrent_info: Some(film_info("aaaa")),
                ..MockProvider::default()
            },
            hold: Some((entered.clone(), release.clone())),
            held_listing: 1,
            ..OldAccount::default()
        });
        let app = app_on(store.clone(), old.clone(), Some(&account)).await;
        save_state(
            &store,
            &MoveState {
                brought_over: 4,
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        assert!(store.claim_staging_intent("dddd".into(), 1).await.unwrap());
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let scan = tokio::spawn(crate::tasks::run_scan_loop(app.clone(), shutdown));
        until("the first tick lists the old account", || old.calls() >= 2).await;
        app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
        entered.notified().await;

        let saving = {
            let app = app.clone();
            tokio::spawn(async move {
                save_over_empty_library(&app, |s| {
                    s.debrid = new_debrid();
                    s.identity.debrid_account = Some("acct-new".into());
                    Ok::<(), ()>(())
                })
                .await
            })
        };
        until("the save waits for the tick", || {
            app.run_gate.switch_waiting()
        })
        .await;
        assert!(!saving.is_finished());
        release.notify_one();
        assert!(matches!(saving.await.unwrap(), EmptyLibrarySave::Saved));
        until(
            "the tick after it asks the new account about torrent 7",
            || requests(&account, "GET /torrents/mylist?id=7") > 0,
        )
        .await;
        stop.send(true).unwrap();
        scan.await.unwrap();

        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.debrid, new_debrid());
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("acct-new"));
        let state = load_state(&store).await.unwrap().unwrap();
        assert!(waiting(&store).await.is_empty(), "nothing to bring over");
        assert_eq!(
            state.brought_over, 0,
            "the finished move's count starts afresh"
        );
        assert!(
            store.all_staging_intents().await.is_empty(),
            "the leftovers are forgotten"
        );
        assert_eq!(app.connections.account_changes(), 1);
        assert!(old.inner.deleted.lock().unwrap().is_empty());
    }

    /// C-M4 of the final review: under the gate, a release a stored move still waits for counts as
    /// a copy the library holds, so the save is a move to confirm and saves nothing. A finished
    /// move, with nothing waiting, counts as no copy.
    #[tokio::test]
    async fn a_save_over_an_empty_library_is_a_move_while_a_move_waits() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        let record = store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        save_state(
            &store,
            &MoveState {
                waiting: vec![film_item("aaaa", 1)],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        let other_account = |s: &mut Settings| {
            s.debrid = new_debrid();
            s.identity.debrid_account = Some("acct-new".into());
            Ok::<(), ()>(())
        };
        assert!(matches!(
            save_over_empty_library(&app, other_account).await,
            EmptyLibrarySave::HoldsCopy
        ));
        assert_eq!(
            store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            record
        );
        assert!(holds_copies(&store).await.unwrap());
        save_state(
            &store,
            &MoveState {
                brought_over: 1,
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        assert!(!holds_copies(&store).await.unwrap());
    }

    /// Decision 2: a copy found under the gate turns the save into a move to confirm, saving
    /// nothing; a library that stays busy past the bound saves nothing; and a token for the account
    /// the record already names is saved as any other value, switching nothing.
    #[tokio::test]
    async fn a_save_over_an_empty_library_is_a_move_when_a_copy_arrived_and_waits_at_most_the_bound(
    ) {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        let record = store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        let other_account = |s: &mut Settings| {
            s.debrid = new_debrid();
            s.identity.debrid_account = Some("acct-new".into());
            Ok::<(), ()>(())
        };
        assert!(matches!(
            save_over_empty_library(&app, other_account).await,
            EmptyLibrarySave::HoldsCopy
        ));
        assert_eq!(
            store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            record
        );
        store.remove_owned("aaaa".into()).await.unwrap();

        let same_account = |s: &mut Settings| {
            s.debrid.token = Some("tb2".into());
            Ok::<(), ()>(())
        };
        assert!(matches!(
            save_over_empty_library(&app, same_account).await,
            EmptyLibrarySave::Saved
        ));
        assert_eq!(
            app.connections.account_changes(),
            0,
            "the same account: no switch"
        );
        assert!(load_state(&store).await.unwrap().is_none());

        tokio::time::pause();
        let run = app.run_gate.run().await;
        let record = store.raw_ui_setting_row(crate::settings::SETTINGS_KEY);
        assert!(matches!(
            save_over_empty_library(&app, other_account).await,
            EmptyLibrarySave::Busy
        ));
        assert_eq!(
            store.raw_ui_setting_row(crate::settings::SETTINGS_KEY),
            record
        );
        drop(run);
    }

    /// Decision 8: a finished move's line stays until an admin dismisses it, and a move still
    /// running is not dismissed.
    #[tokio::test]
    async fn only_a_finished_move_is_dismissed() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        assert!(!dismiss_finished(&app).await.unwrap(), "no move");
        let running = MoveState {
            waiting: vec![film_item("aaaa", 1)],
            brought_over: 1,
            ..MoveState::default()
        };
        save_state(&store, &running).await.unwrap();
        assert!(!dismiss_finished(&app).await.unwrap());
        assert!(is_shown(&load_state(&store).await.unwrap().unwrap()));
        save_state(
            &store,
            &MoveState {
                brought_over: 1,
                given_up: 1,
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        assert!(dismiss_finished(&app).await.unwrap());
        assert!(!is_shown(&load_state(&store).await.unwrap().unwrap()));
    }

    /// R3 of the residual review: a dismissal is one unit that outlives its caller and holds the
    /// saves lock from its read of the move to the end of its write. A caller dropped while the
    /// write commits, as `POST /ui/settings/move-seen` is when the browser drops the request,
    /// leaves the move dismissed once the commit ends, and a save sent meanwhile waits for it and
    /// is then made.
    #[tokio::test]
    async fn a_dismissal_dropped_while_it_commits_is_made_whole_and_a_save_waits_for_it() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        let finished = MoveState {
            brought_over: 2,
            ..MoveState::default()
        };
        save_state(&store, &finished).await.unwrap();

        switch.hold_commits();
        let caller = {
            let app = app.clone();
            tokio::spawn(async move { dismiss_finished(&app).await })
        };
        until("the dismissal is committing", || switch.commit_held()).await;
        caller.abort();
        let _ = caller.await;
        // Observed while the commit is held, and asserted once it is let go: a test that fails
        // with a commit held would wait for it for ever.
        let lock_held = app.connections.try_lock_saves().is_none();
        let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let save = {
            let (app, changed) = (app.clone(), changed.clone());
            tokio::spawn(async move {
                app.change_settings(move |s| {
                    changed.store(true, Ordering::SeqCst);
                    s.library.removal_delay_secs = 1;
                    Ok::<(), ()>(())
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waited = !changed.load(Ordering::SeqCst) && !save.is_finished();
        switch.release_commits();
        assert!(lock_held, "the dismissal still holds the saves lock");
        assert!(waited, "the save waits for the dismissal");
        save.await.unwrap().unwrap();

        let state = load_state(&store).await.unwrap().unwrap();
        assert!(!is_shown(&state), "the move is dismissed");
        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.library.removal_delay_secs, 1, "the save is made");
    }

    /// Decision 2 and rule 31: once a move has switched, the old account's client gets no call
    /// from any job of the service, the scan, the reconcile run, the episode monitor, the upgrade
    /// pass and the move's own runs, so nothing in the old account is deleted. Each of them lists
    /// the new account instead.
    #[tokio::test]
    async fn after_a_move_no_job_calls_the_old_account() {
        let store = Store::in_memory();
        let account = new_account(&[]).await;
        let old = Arc::new(OldAccount::default());
        let app = app_on(store.clone(), old.clone(), Some(&account)).await;
        listed(&store, MediaKind::Movie, 1).await;
        listed(&store, MediaKind::Series, 5).await;
        store
            .put_owned("aaaa".into(), owned(MediaKind::Movie, 1, None, &[]))
            .await
            .unwrap();
        app.provider.get_torrents().await.unwrap();
        assert_eq!(
            old.calls(),
            1,
            "a call through the holder reaches the old account"
        );

        start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap();
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let jobs = tokio::spawn(crate::scheduler::run(app.clone(), shutdown));
        until(
            "every job has listed the new account and the move asked for its release",
            || {
                requests(&account, "GET /torrents/mylist?bypass_cache") >= 5
                    && requests(&account, "POST /torrents/createtorrent") > 0
            },
        )
        .await;
        stop.send(true).unwrap();
        jobs.await.unwrap();

        assert_eq!(
            old.calls(),
            1,
            "the old account got no call after the switch"
        );
        assert!(old.inner.deleted.lock().unwrap().is_empty());
    }

    // ── run_once ─────────────────────────────────────────────────────────────

    /// A title check that answers `Match` whatever it is asked.
    struct Matches;

    #[async_trait::async_trait]
    impl TitleValidator for Matches {
        async fn validate(
            &self,
            _file: &str,
            _torrent: &str,
            _tmdb_id: u64,
            _kind: MediaKind,
            _season: Option<u32>,
            _episode: Option<u32>,
        ) -> TitleCheck {
            TitleCheck::Match
        }
    }

    /// A probe that finds a file whose address names `corrupt` corrupt, and reads no track from
    /// any other (`observe` then accepts the copy, flagged unchecked).
    struct Probe;

    #[async_trait::async_trait]
    impl Prober for Probe {
        async fn probe(&self, url: &str) -> Result<Vec<Track>, ProbeError> {
            if url.contains("corrupt") {
                Err(ProbeError::Corrupt)
            } else {
                Ok(Vec::new())
            }
        }
    }

    /// `app` on the new account `provider`, with an engine whose title check passes and whose
    /// probe is [`Probe`].
    fn on_new_account(app: &mut AppState, provider: MockProvider) {
        app.connections.provider.set(Some(Arc::new(provider)));
        app.engine = Arc::new(crate::acquire::AcquisitionEngine::new(
            app.provider.clone(),
            app.scraper.clone(),
            Arc::new(Matches),
            Arc::new(Probe),
            app.store.clone(),
            app.config.clone(),
        ));
    }

    /// A new account that supplies each of `supplies` (a film whose torrent id is its hash), lists
    /// `holds` already, and resolves every file to an address named after its torrent.
    fn supplying(supplies: &[&str], holds: &[&str]) -> MockProvider {
        let mut account = MockProvider {
            torrents: holds.iter().map(|h| listing_entry(h)).collect(),
            resolved_url: Some("http://cdn.invalid/file".into()),
            ..MockProvider::default()
        };
        for hash in supplies {
            account
                .torrent_info_by_id
                .insert(hash.to_string(), film_info(hash));
            account
                .resolved_url_by_torrent_id
                .insert(hash.to_string(), format!("http://cdn.invalid/{hash}"));
        }
        account
    }

    /// The waiting item of the copy `hash` of the movie `tmdb_id`.
    fn film_item(hash: &str, tmdb_id: u64) -> MoveItem {
        let rec = owned(MediaKind::Movie, tmdb_id, None, &[]);
        MoveItem {
            hash: hash.into(),
            request: rec.request,
            origin: rec.origin,
            provides: rec.provides,
            ..MoveItem::default()
        }
    }

    /// The hashes still waiting.
    async fn waiting(store: &Store) -> Vec<String> {
        load_state(store)
            .await
            .unwrap()
            .unwrap()
            .waiting
            .into_iter()
            .map(|i| i.hash)
            .collect()
    }

    /// C-I1 of the final review, over a whole move: a film's copy whose release holds several
    /// films is not noted at the switch, and the move's job sends the new account no add for it,
    /// while a film's copy of one film is asked for. The state counts the copy left out, and its
    /// title does not wait, so the list rules fetch it as any listed title the library lacks.
    #[tokio::test]
    async fn a_move_sends_no_add_for_a_copy_of_several_films_and_counts_it() {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        for id in [1, 2] {
            listed(&store, MediaKind::Movie, id).await;
        }
        for (hash, id) in [("coll", 1), ("film", 2)] {
            store
                .put_owned(hash.into(), owned(MediaKind::Movie, id, None, &[]))
                .await
                .unwrap();
        }
        let mut collection = film_info("coll");
        collection.files.push(TorrentFile {
            id: 2,
            path: "/Film.coll.Part.2.2003.1080p.mkv".into(),
            bytes: 900_000_000,
            selected: 1,
        });
        assert!(crate::tasks::is_multi_feature_collection(&collection));
        let metadata = |id| owned(MediaKind::Movie, id, None, &[]).request.metadata;
        store
            .put_matches(vec![
                ("coll".into(), collection, metadata(1)),
                ("film".into(), film_info("film"), metadata(2)),
            ])
            .await
            .unwrap();

        start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap();

        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(waiting(&store).await, ["film"]);
        assert_eq!(state.several_films_left, 1);
        assert!(!waiting_titles(&store)
            .await
            .unwrap()
            .contains(&(MediaType::Movie, 1)));
        let account = supplying(&["coll", "film"], &[]);
        let added = account.added.clone();
        on_new_account(&mut app, account);
        assert_eq!(run_once(&app).await, 1);
        assert_eq!(
            *added.lock().unwrap(),
            ["film"],
            "no add for the copy of several films"
        );
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.several_films_left, 1, "the count is kept");
        assert!(store.get_owned("coll".into()).await.is_none());
    }

    /// Minor M3 of the review: the listing is read before the lists. A release the new account
    /// already holds counts as brought over though its title is on no list now, since the account
    /// mirror adopts it; nothing is added.
    #[tokio::test]
    async fn a_release_already_in_the_new_account_counts_as_brought_over_off_every_list() {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        let account = supplying(&[], &["held"]);
        let added = account.added.clone();
        on_new_account(&mut app, account);
        save_state(
            &store,
            &MoveState {
                waiting: vec![film_item("held", 3)],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(run_once(&app).await, 1);

        assert!(added.lock().unwrap().is_empty(), "nothing is added");
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!((state.brought_over, state.given_up), (1, 0));
        assert!(state.waiting.is_empty());
    }

    /// Rules 32 to 34. A release the new account supplies is added and recorded `Pending`, as a
    /// fetched copy is, with its title, its origin and the episodes it had; `observe` checks it,
    /// and once settled it counts as brought over. One the account refuses is given up at once, and
    /// one whose check fails is given up once `observe` has rejected it; neither is asked for again.
    /// One already in the new account counts as brought over with no add. A show pack keeps its
    /// episodes.
    #[tokio::test]
    async fn a_run_brings_over_what_the_new_account_supplies_and_gives_up_the_rest() {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        for id in 1..=4 {
            listed(&store, MediaKind::Movie, id).await;
        }
        listed(&store, MediaKind::Series, 5).await;
        let mut account = supplying(&["film", "corrupt", "pack"], &["held"]);
        let mut pack = film_info("pack");
        pack.filename = "Show.S01.1080p".into();
        pack.files = vec![
            TorrentFile {
                id: 1,
                path: "/Show.S01E01.1080p.mkv".into(),
                bytes: 900_000_000,
                selected: 1,
            },
            TorrentFile {
                id: 2,
                path: "/Show.S01E02.1080p.mkv".into(),
                bytes: 900_000_000,
                selected: 1,
            },
        ];
        account.torrent_info_by_id.insert("pack".into(), pack);
        account.add_magnet_status.insert("refused".into(), 400);
        let (added, deleted) = (account.added.clone(), account.deleted.clone());
        on_new_account(&mut app, account);
        let pack_record = owned(MediaKind::Series, 5, None, &[(1, 1), (1, 2)]);
        let mut pack_item = plan(
            &[("pack".to_string(), pack_record.clone())],
            &HashSet::new(),
            &HashSet::new(),
        )
        .items
        .remove(0);
        pack_item.origin = Origin::AddedDirectly;
        let film_quality = crate::release::QualitySummary {
            resolution: 1080,
            source_tier: 3,
            ..Default::default()
        };
        save_state(
            &store,
            &MoveState {
                waiting: vec![
                    MoveItem {
                        quality: Some(film_quality.clone()),
                        ..film_item("film", 1)
                    },
                    film_item("refused", 2),
                    film_item("held", 3),
                    film_item("corrupt", 4),
                    pack_item,
                ],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(run_once(&app).await, 5);

        assert_eq!(
            *added.lock().unwrap(),
            ["film", "refused", "corrupt", "pack"],
            "nothing adds a hash already in the account"
        );
        assert_eq!(waiting(&store).await, ["film", "corrupt", "pack"]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!((state.brought_over, state.given_up), (1, 1));
        let film = store.get_owned("film".into()).await.unwrap();
        assert_eq!(film.status, crate::store::OwnedStatus::Pending);
        assert_eq!(film.request.tmdb_id, 1);
        assert_eq!(film.origin, Origin::Fetched);
        assert_eq!(
            film.quality,
            Some(film_quality.clone()),
            "the quality its old record held"
        );
        assert_eq!(
            store.authoritative_meta("film".into()).await.unwrap().title,
            "Title 1"
        );
        assert!(store.all_staging_intents().await.is_empty());
        let recorded_pack = store.get_owned("pack".into()).await.unwrap();
        assert_eq!(recorded_pack.provides, [(1, 1), (1, 2)]);
        assert_eq!(recorded_pack.origin, Origin::AddedDirectly);
        assert!(
            store.get_owned("held".into()).await.is_none(),
            "left to the mirror"
        );

        let listing: Vec<Torrent> = ["film", "corrupt", "pack", "held"]
            .iter()
            .map(|h| listing_entry(h))
            .collect();
        app.engine.observe(&listing).await;
        let film = store.get_owned("film".into()).await.unwrap();
        assert_eq!(film.status, crate::store::OwnedStatus::Verified);
        let checked = film.quality.expect("the quality is kept");
        assert_eq!(checked.resolution, film_quality.resolution);
        assert!(
            checked.unverified,
            "the check could read no track, and says so"
        );
        // Rule 34: the account mirror adopts the release the new account already held.
        crate::tasks::record_mirror_owned(
            &store,
            &app.tmdb_client,
            &app.config.get().acquisition.prefs,
            &[(
                film_info("held"),
                owned(MediaKind::Movie, 3, None, &[]).request.metadata,
            )],
            crate::now_unix_secs(),
            &|| false,
        )
        .await;
        let held = store.get_owned("held".into()).await.expect("adopted");
        assert_eq!(held.status, crate::store::OwnedStatus::Verified);
        assert_eq!(
            held.origin,
            Origin::AddedDirectly,
            "as a copy added directly"
        );
        assert!(store.get_owned("corrupt".into()).await.is_none());
        assert_eq!(*deleted.lock().unwrap(), ["corrupt"]);
        let verified_pack = store.get_owned("pack".into()).await.unwrap();
        assert_eq!(verified_pack.status, crate::store::OwnedStatus::Verified);
        assert_eq!(
            verified_pack.provides,
            [(1, 1), (1, 2)],
            "the same episodes"
        );

        assert_eq!(run_once(&app).await, 3);
        let state = load_state(&store).await.unwrap().unwrap();
        assert!(state.waiting.is_empty());
        assert_eq!((state.brought_over, state.given_up), (3, 2));
        assert_eq!(run_once(&app).await, 0, "nothing waits");
        assert_eq!(added.lock().unwrap().len(), 4, "nothing is asked for twice");
    }

    /// Rule 32's pacing: a run asks the new account for no more than [`RELEASES_PER_RUN`]
    /// releases, while the ones it asked for wait for their check. The state survives a restart
    /// (rule 36): a new `AppState` over the same store goes on, settling the checked copies, which
    /// costs no request and so counts against no limit, and asking for the rest.
    #[tokio::test]
    async fn a_run_asks_for_no_more_than_its_limit_and_a_restart_goes_on() {
        let store = Store::in_memory();
        let hashes: Vec<String> = (0..RELEASES_PER_RUN + 2)
            .map(|i| format!("h{i:02}"))
            .collect();
        let supplies: Vec<&str> = hashes.iter().map(String::as_str).collect();
        let mut waiting_items = Vec::new();
        for (i, hash) in hashes.iter().enumerate() {
            listed(&store, MediaKind::Movie, i as u64 + 1).await;
            waiting_items.push(film_item(hash, i as u64 + 1));
        }
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        let account = supplying(&supplies, &[]);
        let added = account.added.clone();
        on_new_account(&mut app, account);
        save_state(
            &store,
            &MoveState {
                waiting: waiting_items,
                ..MoveState::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(run_once(&app).await, RELEASES_PER_RUN);
        assert_eq!(added.lock().unwrap().len(), RELEASES_PER_RUN);

        let mut restarted = crate::tasks::test_support::test_app(
            store.clone(),
            Arc::new(MockProvider::default()),
            None,
            false,
        )
        .await;
        let account = supplying(&supplies, &[]);
        let added_after = account.added.clone();
        on_new_account(&mut restarted, account);
        for hash in &hashes[..RELEASES_PER_RUN] {
            store
                .mark_verified_if_present(hash.clone(), None, false)
                .await
                .unwrap();
        }
        assert_eq!(run_once(&restarted).await, RELEASES_PER_RUN + 2);
        assert_eq!(*added_after.lock().unwrap(), hashes[RELEASES_PER_RUN..]);
        assert_eq!(waiting(&store).await, hashes[RELEASES_PER_RUN..]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.brought_over as usize, RELEASES_PER_RUN);
    }

    /// A busy provider (TorBox at its active-download limit) ends the run with the release still
    /// waiting, neither brought over nor given up; a release whose title is on no list now is given
    /// up without being asked for, and so is one whose show request names no episode.
    #[tokio::test]
    async fn a_busy_account_ends_the_run_and_a_release_no_list_wants_is_given_up() {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        listed(&store, MediaKind::Movie, 1).await;
        listed(&store, MediaKind::Series, 5).await;
        let mut account = supplying(&["film", "unlisted", "pack"], &[]);
        account.add_magnet_busy = true;
        let added = account.added.clone();
        on_new_account(&mut app, account);
        let mut pack = film_item("pack", 5);
        pack.request = owned(MediaKind::Series, 5, None, &[]).request;
        save_state(
            &store,
            &MoveState {
                waiting: vec![film_item("unlisted", 2), pack, film_item("film", 1)],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(run_once(&app).await, 2);
        assert_eq!(*added.lock().unwrap(), ["film"]);
        assert_eq!(waiting(&store).await, ["film"]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!((state.brought_over, state.given_up), (0, 2));
        assert!(store.all_staging_intents().await.is_empty());
    }

    /// Only an answer that refuses the release, a 4xx other than 408 and 429, gives it up at once
    /// (rule 33). An add that fails otherwise (a 5xx, a 408, no answer at all) counts as asked for,
    /// since it cost a request, and leaves the release waiting; its third such failure gives it up,
    /// so a move always ends.
    #[tokio::test]
    async fn only_a_refusal_gives_a_release_up_at_once_and_three_failed_adds_give_it_up() {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        for id in 1..=4 {
            listed(&store, MediaKind::Movie, id).await;
        }
        let mut account = supplying(&[], &[]);
        account.add_magnet_status.insert("refused".into(), 404);
        account.add_magnet_status.insert("down".into(), 503);
        account.add_magnet_status.insert("slow".into(), 408);
        account.fail_add_magnet_hashes.insert("lost".into());
        let added = account.added.clone();
        on_new_account(&mut app, account);
        save_state(
            &store,
            &MoveState {
                waiting: vec![
                    film_item("refused", 1),
                    film_item("down", 2),
                    film_item("slow", 3),
                    film_item("lost", 4),
                ],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(run_once(&app).await, 4, "each add cost a request");
        assert_eq!(waiting(&store).await, ["down", "slow", "lost"]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.given_up, 1, "the refusal");
        assert!(state.waiting.iter().all(|i| i.failed_adds == 1));
        for _ in 1..MAX_FAILED_ADDS {
            assert_eq!(run_once(&app).await, 3);
        }
        let state = load_state(&store).await.unwrap().unwrap();
        assert!(state.waiting.is_empty(), "{:?}", state.waiting);
        assert_eq!(state.given_up, 4);
        assert_eq!(
            added.lock().unwrap().len(),
            1 + 3 * MAX_FAILED_ADDS as usize
        );
        assert!(store.all_staging_intents().await.is_empty());
    }

    /// An app on a new account that supplies `supplies` and answers the add of each hash in
    /// `statuses` with its status, with a move waiting for the films `items` (hash and tmdb id),
    /// in that order, each on a list: the store, the app and the hashes of the adds the account
    /// received.
    async fn moving(
        supplies: &[&str],
        statuses: &[(&str, u16)],
        items: &[(&str, u64)],
    ) -> (Store, AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        let mut account = supplying(supplies, &[]);
        for (hash, status) in statuses {
            account.add_magnet_status.insert(hash.to_string(), *status);
        }
        let added = account.added.clone();
        on_new_account(&mut app, account);
        let mut waiting = Vec::new();
        for (hash, tmdb_id) in items {
            listed(&store, MediaKind::Movie, *tmdb_id).await;
            waiting.push(film_item(hash, *tmdb_id));
        }
        save_state(
            &store,
            &MoveState {
                waiting,
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        (store, app, added)
    }

    /// The failed adds of each waiting release, in order.
    async fn failed_adds(store: &Store) -> Vec<u32> {
        let state = load_state(store).await.unwrap().unwrap();
        state.waiting.iter().map(|i| i.failed_adds).collect()
    }

    /// Points 3 and 5 of the rule for a 401 or a 403: two releases refused in a run with no add
    /// taken yet end the asking for that run (a subscription that lapsed, a limit of the plan,
    /// TorBox's passing `AUTH_ERROR`). The rest of the list is walked with no add, and since
    /// another release needs one, nothing is counted. One warning says so. Both refused releases
    /// move behind the rest, so the next run asks for the other release first; it is taken, and
    /// then both refusals count.
    #[tokio::test]
    async fn two_refusals_with_no_add_taken_end_the_asking_and_count_nothing() {
        for status in [401, 403] {
            let (store, app, added) = moving(
                &["after"],
                &[("denied", status), ("also", status)],
                &[("denied", 1), ("also", 2), ("after", 3)],
            )
            .await;

            let (_, logs) =
                crate::test_log::capture_async(tracing::Level::INFO, run_once(&app)).await;

            assert_eq!(*added.lock().unwrap(), ["denied", "also"], "{status}");
            assert_eq!(
                waiting(&store).await,
                ["after", "denied", "also"],
                "{status}"
            );
            assert_eq!(failed_adds(&store).await, [0, 0, 0], "{status}");
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(state.given_up, 0, "{status}");
            let warned: Vec<&str> = logs
                .lines()
                .filter(|l| l.contains("refused two adds in this run and took none"))
                .collect();
            assert_eq!(warned.len(), 1, "{status}: {logs}");
            assert!(warned[0].contains("WARN"), "{status}: {}", warned[0]);
            assert!(!logs.contains("failed adds"), "{status}: {logs}");
            run_once(&app).await;
            assert_eq!(
                *added.lock().unwrap(),
                ["denied", "also", "after", "denied", "also"],
                "{status}: the other release is asked for first"
            );
            assert_eq!(failed_adds(&store).await, [0, 1, 1], "{status}");
        }
    }

    /// Point 2: after a 401 or a 403, an add the account takes says the account takes adds, so the
    /// refusal was about the release. It counts one failed add, logged at info with the hash, the
    /// status and the count, the run went on to the next release, and the refused release moves
    /// behind it (point 5).
    #[tokio::test]
    async fn a_refusal_then_an_add_taken_counts_a_failed_add_and_the_run_goes_on() {
        for status in [401, 403] {
            let (store, app, added) = moving(
                &["after"],
                &[("denied", status)],
                &[("denied", 1), ("after", 2)],
            )
            .await;

            let (_, logs) =
                crate::test_log::capture_async(tracing::Level::INFO, run_once(&app)).await;

            assert_eq!(*added.lock().unwrap(), ["denied", "after"], "{status}");
            assert_eq!(waiting(&store).await, ["after", "denied"], "{status}");
            assert_eq!(failed_adds(&store).await, [0, 1], "{status}");
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(state.given_up, 0, "{status}");
            let line = logs
                .lines()
                .find(|l| l.contains("failed adds"))
                .unwrap_or_else(|| panic!("{status}: {logs}"));
            assert!(line.contains("INFO") && line.contains("denied"), "{line}");
            assert!(line.contains(&status.to_string()), "{line}");
            assert!(
                line.contains(&format!("1 of {MAX_FAILED_ADDS} failed adds")),
                "{line}"
            );
            assert!(!logs.contains("refused two adds"), "{logs}");
        }
    }

    /// The same pair over [`MAX_FAILED_ADDS`] runs. In the first, the add taken for the second
    /// release decides; in the next two, the second release's copy waits for its check, so no
    /// other release needs an add (point 4) and the refusal counts again. The third gives the
    /// first release up, and the move goes on with the rest until it ends.
    #[tokio::test]
    async fn a_release_refused_with_a_403_in_three_runs_is_given_up_and_the_move_goes_on() {
        let (store, app, added) = moving(
            &["after"],
            &[("denied", 403)],
            &[("denied", 1), ("after", 2)],
        )
        .await;
        for run in 1..MAX_FAILED_ADDS {
            run_once(&app).await;
            assert_eq!(failed_adds(&store).await, [0, run], "run {run}");
        }
        let (_, logs) = crate::test_log::capture_async(tracing::Level::INFO, run_once(&app)).await;
        assert_eq!(waiting(&store).await, ["after"]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.given_up, 1);
        assert!(
            logs.contains(&format!(
                "{MAX_FAILED_ADDS} of {MAX_FAILED_ADDS} failed adds; given up"
            )),
            "{logs}"
        );
        assert_eq!(
            *added.lock().unwrap(),
            ["denied", "after", "denied", "denied"]
        );

        store
            .mark_verified_if_present("after".into(), None, false)
            .await
            .unwrap();
        run_once(&app).await;
        let state = load_state(&store).await.unwrap().unwrap();
        assert!(state.waiting.is_empty(), "{:?}", state.waiting);
        assert_eq!((state.brought_over, state.given_up), (1, 1));
        assert_eq!(added.lock().unwrap().len(), 4, "nothing more was asked for");
    }

    /// Point 2 with an add refused for its own release: after a 401 or a 403, a 404 for the next
    /// release says the account judged that release on its own, so the first refusal was about
    /// its release and counts a failed add, and the second release is given up as refused.
    #[tokio::test]
    async fn a_refusal_then_a_refusal_of_the_next_release_counts_a_failed_add() {
        for status in [401, 403] {
            let (store, app, added) = moving(
                &[],
                &[("denied", status), ("refused", 404)],
                &[("denied", 1), ("refused", 2)],
            )
            .await;

            run_once(&app).await;

            assert_eq!(*added.lock().unwrap(), ["denied", "refused"], "{status}");
            assert_eq!(waiting(&store).await, ["denied"], "{status}");
            assert_eq!(failed_adds(&store).await, [1], "{status}");
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(
                state.given_up, 1,
                "{status}: the release refused for itself"
            );
        }
    }

    /// Point 4: the one release left waiting, refused with a 403, has nothing to be compared with,
    /// so each run counts a failed add, and the third gives it up: the move ends.
    #[tokio::test]
    async fn the_last_release_refused_with_a_403_is_given_up_after_three_runs() {
        let (store, app, added) = moving(&[], &[("denied", 403)], &[("denied", 1)]).await;
        for run in 1..MAX_FAILED_ADDS {
            run_once(&app).await;
            assert_eq!(failed_adds(&store).await, [run], "run {run}");
        }
        run_once(&app).await;
        let state = load_state(&store).await.unwrap().unwrap();
        assert!(state.waiting.is_empty(), "{:?}", state.waiting);
        assert_eq!(state.given_up, 1);
        assert_eq!(run_once(&app).await, 0, "the move has ended");
        assert_eq!(
            added.lock().unwrap().len(),
            MAX_FAILED_ADDS as usize,
            "one add a run"
        );
    }

    /// Point 4, cut short by the run's limit: a 403 for the last add the limit allows, after adds
    /// that failed with no refusal and so are no proof, counts nothing, since the release after it
    /// still needs an add. It moves behind that release (point 5), so the next run asks for that
    /// release before it, and the limit is reached again before the refused one comes round.
    #[tokio::test]
    async fn a_refusal_at_the_runs_limit_counts_nothing_and_the_next_run_asks_for_the_others_first()
    {
        let down: Vec<String> = (1..RELEASES_PER_RUN).map(|i| format!("d{i:02}")).collect();
        let mut statuses: Vec<(&str, u16)> = down.iter().map(|h| (h.as_str(), 500)).collect();
        statuses.push(("denied", 403));
        let mut items: Vec<(&str, u64)> = down
            .iter()
            .zip(1u64..)
            .map(|(hash, id)| (hash.as_str(), id))
            .collect();
        items.push(("denied", 100));
        items.push(("later", 101));
        let (store, app, added) = moving(&["later"], &statuses, &items).await;

        run_once(&app).await;
        let asked = added.lock().unwrap().clone();
        assert_eq!(asked.len(), RELEASES_PER_RUN);
        assert_eq!(asked.last().map(String::as_str), Some("denied"));
        let order = waiting(&store).await;
        assert_eq!(order[order.len() - 2..], ["later", "denied"], "{order:?}");
        let state = load_state(&store).await.unwrap().unwrap();
        let denied = state.waiting.iter().find(|i| i.hash == "denied").unwrap();
        assert_eq!(denied.failed_adds, 0, "nothing counted at the limit");

        run_once(&app).await;
        let asked = added.lock().unwrap().clone();
        assert_eq!(asked.len(), 2 * RELEASES_PER_RUN);
        assert_eq!(
            asked.last().map(String::as_str),
            Some("later"),
            "the release behind which the refused one moved is asked for first"
        );
        let state = load_state(&store).await.unwrap().unwrap();
        let denied = state.waiting.iter().find(|i| i.hash == "denied").unwrap();
        assert_eq!(denied.failed_adds, 0, "not asked for in this run");
        assert_eq!(state.given_up, 0);
    }

    /// Point 6: after a 403, an add that fails with no refusal (a 500) is no proof, and its
    /// release needs an add again, so the first release counts nothing; it moves behind the rest
    /// (point 5). The 500 counts against its own release as before.
    #[tokio::test]
    async fn a_refusal_then_an_add_that_fails_leaves_it_undecided() {
        let (store, app, added) = moving(
            &[],
            &[("denied", 403), ("down", 500)],
            &[("denied", 1), ("down", 2)],
        )
        .await;

        run_once(&app).await;

        assert_eq!(*added.lock().unwrap(), ["denied", "down"]);
        assert_eq!(waiting(&store).await, ["down", "denied"]);
        assert_eq!(failed_adds(&store).await, [1, 0]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.given_up, 0);
    }

    /// Point 6 when the 500 is its release's last failure, which gives it up: then nothing else
    /// needs an add, so the 403 counts (point 4).
    #[tokio::test]
    async fn a_refusal_counts_when_the_add_that_failed_after_it_gave_its_release_up() {
        let (store, app, added) = moving(
            &[],
            &[("denied", 403), ("down", 500)],
            &[("denied", 1), ("down", 2)],
        )
        .await;
        let mut state = load_state(&store).await.unwrap().unwrap();
        state.waiting[1].failed_adds = MAX_FAILED_ADDS - 1;
        save_state(&store, &state).await.unwrap();

        run_once(&app).await;

        assert_eq!(*added.lock().unwrap(), ["denied", "down"]);
        assert_eq!(waiting(&store).await, ["denied"]);
        assert_eq!(failed_adds(&store).await, [1]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.given_up, 1, "the release whose third add failed");
    }

    /// I1 of round 1: two releases the account refuses for their own sake hold no move up. The
    /// list is `[x, a, y, b01..b20]`, more than one run's limit, with x and y refused for good
    /// and everything else supplied, each copy checked after the run that asked for it. Every
    /// other release is asked for, x and y are given up, and the move ends in four runs: the first
    /// asks for x, a, y and b01 to b07, the second b08 to b17, the third b18 to b20 and x and y
    /// (counted at once after the adds taken), the fourth only x and y, which, with nothing else
    /// needing an add, count their third failed add and are given up.
    #[tokio::test]
    async fn two_releases_refused_for_their_own_sake_hold_no_move_up() {
        for status in [401, 403] {
            let others: Vec<String> = std::iter::once("a".to_string())
                .chain((1..=20).map(|i| format!("b{i:02}")))
                .collect();
            let supplies: Vec<&str> = others.iter().map(String::as_str).collect();
            let mut items: Vec<(&str, u64)> = vec![("x", 1), (supplies[0], 2), ("y", 3)];
            items.extend(supplies[1..].iter().zip(4u64..).map(|(h, id)| (*h, id)));
            let (store, app, added) =
                moving(&supplies, &[("x", status), ("y", status)], &items).await;

            let mut runs = 0;
            while !waiting(&store).await.is_empty() {
                runs += 1;
                assert!(runs <= 10, "{status}: the move does not end");
                run_once(&app).await;
                for hash in &others {
                    store
                        .mark_verified_if_present(hash.clone(), None, false)
                        .await
                        .unwrap();
                }
            }

            assert_eq!(runs, 4, "{status}");
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(state.given_up, 2, "{status}: X and Y");
            assert_eq!(state.brought_over as usize, others.len(), "{status}");
            let asked = added.lock().unwrap().clone();
            for hash in &others {
                assert_eq!(
                    asked.iter().filter(|h| *h == hash).count(),
                    1,
                    "{status}: {hash} is asked for once"
                );
            }
            for hash in ["x", "y"] {
                assert_eq!(
                    asked.iter().filter(|h| *h == hash).count(),
                    MAX_FAILED_ADDS as usize,
                    "{status}: {hash}"
                );
            }
        }
    }

    /// x and y refused for their own sake at the head of the list: the first run asks for the two
    /// and ends its asking, the second starts with the others, and the move ends with x and y
    /// given up.
    #[tokio::test]
    async fn two_refused_releases_at_the_head_let_the_others_be_asked_for_next_run() {
        for status in [401, 403] {
            let (store, app, added) = moving(
                &["a", "b", "c"],
                &[("x", status), ("y", status)],
                &[("x", 1), ("y", 2), ("a", 3), ("b", 4), ("c", 5)],
            )
            .await;

            run_once(&app).await;
            assert_eq!(*added.lock().unwrap(), ["x", "y"], "{status}");
            assert_eq!(waiting(&store).await, ["a", "b", "c", "x", "y"], "{status}");
            assert_eq!(failed_adds(&store).await, [0; 5], "{status}");

            run_once(&app).await;
            assert_eq!(
                *added.lock().unwrap(),
                ["x", "y", "a", "b", "c", "x", "y"],
                "{status}: the second run starts with the others"
            );
            assert_eq!(failed_adds(&store).await, [0, 0, 0, 1, 1], "{status}");

            let mut runs = 2;
            while !waiting(&store).await.is_empty() {
                for hash in ["a", "b", "c"] {
                    store
                        .mark_verified_if_present(hash.into(), None, false)
                        .await
                        .unwrap();
                }
                runs += 1;
                assert!(runs <= 10, "{status}: the move does not end");
                run_once(&app).await;
            }
            assert_eq!(runs, 4, "{status}");
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!((state.brought_over, state.given_up), (3, 2), "{status}");
        }
    }

    /// An account that refuses every add, with five releases waiting, over six runs: each run
    /// sends two adds and ends its asking, no release counts a failed add, nothing is given up,
    /// and the list turns, so each run asks for the two the last run did not reach.
    #[tokio::test]
    async fn an_account_that_refuses_every_add_gives_up_none_of_five_and_turns_the_list() {
        let hashes = ["r1", "r2", "r3", "r4", "r5"];
        let statuses: Vec<(&str, u16)> = hashes.iter().map(|h| (*h, 403)).collect();
        let items: Vec<(&str, u64)> = hashes.iter().copied().zip(1u64..).collect();
        let (store, app, added) = moving(&[], &statuses, &items).await;
        let expected = [
            ["r1", "r2"],
            ["r3", "r4"],
            ["r5", "r1"],
            ["r2", "r3"],
            ["r4", "r5"],
            ["r1", "r2"],
        ];
        for (run, pair) in expected.iter().enumerate() {
            let before = added.lock().unwrap().len();
            run_once(&app).await;
            let asked = added.lock().unwrap()[before..].to_vec();
            assert_eq!(asked, pair, "run {}", run + 1);
            assert_eq!(failed_adds(&store).await, [0; 5], "run {}", run + 1);
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(state.given_up, 0, "run {}", run + 1);
        }
        assert_eq!(waiting(&store).await, ["r3", "r4", "r5", "r1", "r2"]);
    }

    /// An account that refuses every add, with two releases waiting: with nothing else needing an
    /// add, each run counts a failed add against both, and three runs give both up.
    #[tokio::test]
    async fn an_account_that_refuses_every_add_gives_up_the_last_two_after_three_runs() {
        for status in [401, 403] {
            let (store, app, added) =
                moving(&[], &[("x", status), ("y", status)], &[("x", 1), ("y", 2)]).await;
            for run in 1..MAX_FAILED_ADDS {
                run_once(&app).await;
                assert_eq!(failed_adds(&store).await, [run, run], "{status}: run {run}");
                assert_eq!(waiting(&store).await, ["x", "y"], "{status}");
            }
            run_once(&app).await;
            let state = load_state(&store).await.unwrap().unwrap();
            assert!(state.waiting.is_empty(), "{status}: {:?}", state.waiting);
            assert_eq!(state.given_up, 2, "{status}");
            assert_eq!(
                added.lock().unwrap().len(),
                2 * MAX_FAILED_ADDS as usize,
                "{status}"
            );
        }
    }

    /// Point 2, proof before the refusal: after an add the account took in the same run, a 401 or
    /// a 403 counts at once. Two of them since that add end the asking (round 2), so the release
    /// after them is not asked for in this run, and both refused releases move behind it.
    #[tokio::test]
    async fn a_refusal_after_an_add_taken_in_the_same_run_counts_at_once() {
        let (store, app, added) = moving(
            &["a", "z"],
            &[("x", 403), ("y", 403)],
            &[("a", 1), ("x", 2), ("y", 3), ("z", 4)],
        )
        .await;

        run_once(&app).await;

        assert_eq!(*added.lock().unwrap(), ["a", "x", "y"]);
        assert_eq!(waiting(&store).await, ["a", "z", "x", "y"]);
        assert_eq!(failed_adds(&store).await, [0, 0, 1, 1]);
    }

    /// Round 2: an account that takes two adds and then refuses every one, with eight more
    /// releases waiting, gets exactly two more adds in the run. Those two releases count one
    /// failed add each, and the other six are not asked for and count nothing, so a release among
    /// them that already had two failed adds is still waiting.
    #[tokio::test]
    async fn a_lapse_in_the_middle_of_a_run_counts_against_two_releases_at_most() {
        for status in [401, 403] {
            let refused: Vec<String> = (1..=8).map(|i| format!("r{i}")).collect();
            let statuses: Vec<(&str, u16)> = refused.iter().map(|h| (h.as_str(), status)).collect();
            let mut items: Vec<(&str, u64)> = vec![("a", 1), ("b", 2)];
            items.extend(refused.iter().zip(3u64..).map(|(h, id)| (h.as_str(), id)));
            let (store, app, added) = moving(&["a", "b"], &statuses, &items).await;
            // r5 has two failed adds already, from two earlier server errors.
            let mut state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(state.waiting[6].hash, "r5");
            state.waiting[6].failed_adds = MAX_FAILED_ADDS - 1;
            save_state(&store, &state).await.unwrap();

            let (_, logs) =
                crate::test_log::capture_async(tracing::Level::INFO, run_once(&app)).await;

            assert_eq!(
                *added.lock().unwrap(),
                ["a", "b", "r1", "r2"],
                "{status}: two more adds"
            );
            let warned: Vec<&str> = logs
                .lines()
                .filter(|l| {
                    l.contains(
                        "refused two adds in this run since it last took an add or refused one \
                         for its release",
                    )
                })
                .collect();
            assert_eq!(warned.len(), 1, "{status}: {logs}");
            assert!(warned[0].contains("WARN"), "{status}: {}", warned[0]);
            assert_eq!(
                waiting(&store).await,
                ["a", "b", "r3", "r4", "r5", "r6", "r7", "r8", "r1", "r2"],
                "{status}"
            );
            assert_eq!(
                failed_adds(&store).await,
                [0, 0, 0, 0, 2, 0, 0, 0, 1, 1],
                "{status}: r5 is still waiting with its two"
            );
            let state = load_state(&store).await.unwrap().unwrap();
            assert_eq!(state.given_up, 0, "{status}");
        }
    }

    /// Round 2: an add taken between two refusals starts their count again, so `[x, a, y, b, z,
    /// c]`, with x, y and z refused and a, b and c taken, is all asked for in one run, and x, y
    /// and z count one failed add each.
    #[tokio::test]
    async fn an_add_taken_between_refusals_starts_their_count_again() {
        let (store, app, added) = moving(
            &["a", "b", "c"],
            &[("x", 403), ("y", 403), ("z", 403)],
            &[("x", 1), ("a", 2), ("y", 3), ("b", 4), ("z", 5), ("c", 6)],
        )
        .await;

        run_once(&app).await;

        assert_eq!(*added.lock().unwrap(), ["x", "a", "y", "b", "z", "c"]);
        assert_eq!(waiting(&store).await, ["a", "b", "c", "x", "y", "z"]);
        assert_eq!(failed_adds(&store).await, [0, 0, 0, 1, 1, 1]);
    }

    /// Round 3: an add the account refuses for its own release also starts the count of refusals
    /// again, so `[x, r, y, z]`, with x and y refused with a 403, r refused with a 404 and z taken,
    /// is all asked for in one run. r is given up as refused, and x and y count one failed add
    /// each.
    #[tokio::test]
    async fn an_add_refused_for_its_own_release_between_refusals_starts_their_count_again() {
        let (store, app, added) = moving(
            &["z"],
            &[("x", 403), ("r", 404), ("y", 403)],
            &[("x", 1), ("r", 2), ("y", 3), ("z", 4)],
        )
        .await;

        run_once(&app).await;

        assert_eq!(*added.lock().unwrap(), ["x", "r", "y", "z"]);
        assert_eq!(waiting(&store).await, ["z", "x", "y"]);
        assert_eq!(failed_adds(&store).await, [0, 1, 1]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!(state.given_up, 1, "r, refused for itself");
    }

    /// Round 2's cost: two releases refused for their own sake behind an add taken both count,
    /// and end the asking for the run, so the releases after them are asked for in the next run,
    /// before the two refused ones come round again.
    #[tokio::test]
    async fn two_refusals_after_an_add_taken_end_the_asking_and_the_next_run_asks_for_the_rest() {
        let (store, app, added) = moving(
            &["a", "b", "c"],
            &[("x", 403), ("y", 403)],
            &[("a", 1), ("x", 2), ("y", 3), ("b", 4), ("c", 5)],
        )
        .await;

        run_once(&app).await;
        assert_eq!(*added.lock().unwrap(), ["a", "x", "y"]);
        assert_eq!(waiting(&store).await, ["a", "b", "c", "x", "y"]);
        assert_eq!(failed_adds(&store).await, [0, 0, 0, 1, 1]);

        run_once(&app).await;
        assert_eq!(
            *added.lock().unwrap(),
            ["a", "x", "y", "b", "c", "x", "y"],
            "the releases after them first"
        );
        assert_eq!(failed_adds(&store).await, [0, 0, 0, 2, 2]);
    }

    /// Point 4, cut short: a run that a busy provider ends, or a switch that waits, with a release
    /// set aside counts nothing, and the refused release has moved behind the rest, those the run
    /// did not reach included.
    #[tokio::test]
    async fn a_run_cut_short_counts_nothing_and_the_refused_release_moves_behind() {
        let (store, app, added) = moving(
            &["c"],
            &[("x", 403), ("b", 429)],
            &[("x", 1), ("b", 2), ("c", 3)],
        )
        .await;
        run_once(&app).await;
        assert_eq!(
            *added.lock().unwrap(),
            ["x", "b"],
            "the busy add ends the run"
        );
        assert_eq!(waiting(&store).await, ["b", "c", "x"]);
        assert_eq!(failed_adds(&store).await, [0, 0, 0]);

        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        for id in [1, 2] {
            listed(&store, MediaKind::Movie, id).await;
        }
        let mut account = supplying(&["a"], &[]);
        account.add_magnet_status.insert("x".into(), 403);
        let added = account.added.clone();
        app.connections.provider.set(Some(Arc::new(SwitchDuringAdd {
            inner: account,
            gate: app.run_gate.clone(),
            hash: "x",
        })));
        app.engine = Arc::new(crate::acquire::AcquisitionEngine::new(
            app.provider.clone(),
            app.scraper.clone(),
            Arc::new(Matches),
            Arc::new(Probe),
            store.clone(),
            app.config.clone(),
        ));
        save_state(
            &store,
            &MoveState {
                waiting: vec![film_item("x", 1), film_item("a", 2)],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        run_once(&app).await;
        assert_eq!(
            *added.lock().unwrap(),
            ["x"],
            "the waiting switch ends the run"
        );
        assert_eq!(waiting(&store).await, ["a", "x"]);
        assert_eq!(failed_adds(&store).await, [0, 0]);
    }

    /// M6 of round 1: an add the account took whose record the store could not write is an add
    /// asked for ([`Handled::Asked`]), which counts against the run's limit and is proof that the
    /// account takes adds. The intent and its torrent id are written; the record is not.
    #[tokio::test]
    async fn an_add_taken_whose_record_is_not_written_counts_as_asked_for() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        on_new_account(&mut app, supplying(&["h"], &[]));
        let reads = RunReads {
            owned: HashMap::new(),
            listed: HashSet::from([(MediaType::Movie, 1)]),
            leaving: HashSet::new(),
            present: HashSet::new(),
        };
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(2, per_commit);

        let handled = handle(&app, &film_item("h", 1), &reads, true).await;

        switch.disarm();
        assert!(matches!(handled, Handled::Asked));
        assert!(switch.reopen().get_owned("h".into()).await.is_none());
    }

    /// A provider that answers as `inner`, and makes a switch wait for `gate` while the add of
    /// `hash` runs.
    struct SwitchDuringAdd {
        inner: MockProvider,
        gate: Arc<RunGate>,
        hash: &'static str,
    }

    impl std::fmt::Debug for SwitchDuringAdd {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("SwitchDuringAdd")
        }
    }

    #[async_trait::async_trait]
    impl DebridProvider for SwitchDuringAdd {
        fn name(&self) -> &'static str {
            "new"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            if magnet.ends_with(self.hash) {
                let gate = self.gate.clone();
                tokio::spawn(async move {
                    let _ = gate.switch(Duration::from_secs(10)).await;
                });
                while !self.gate.switch_waiting() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, id: &str, files: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(id, files).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, AppError> {
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.inner.invalidate(loc).await
        }
        async fn account_id(&self) -> Result<String, AppError> {
            self.inner.account_id().await
        }
    }

    /// A provider that answers as `inner`, and takes the film `tmdb_id` off Alex's list while the
    /// add of `hash` runs.
    struct LeavesDuringAdd {
        inner: MockProvider,
        store: Store,
        hash: &'static str,
        tmdb_id: u64,
    }

    impl std::fmt::Debug for LeavesDuringAdd {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("LeavesDuringAdd")
        }
    }

    #[async_trait::async_trait]
    impl DebridProvider for LeavesDuringAdd {
        fn name(&self) -> &'static str {
            "new"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            if magnet.ends_with(self.hash) {
                unlist(&self.store, self.tmdb_id).await;
            }
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, id: &str, files: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(id, files).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, AppError> {
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.inner.invalidate(loc).await
        }
        async fn account_id(&self) -> Result<String, AppError> {
            self.inner.account_id().await
        }
    }

    /// Take the film `tmdb_id` off Alex's list, which starts it leaving.
    async fn unlist(store: &Store, tmdb_id: u64) {
        store
            .apply_list_changes(
                vec![crate::watchlist::ListChange::Remove {
                    user_id: "alex".into(),
                    media_type: MediaType::Movie,
                    tmdb_id,
                    reason: crate::watchlist::LeftReason::Removed,
                }],
                crate::now_unix_secs(),
            )
            .await
            .unwrap();
    }

    /// Rules 30 and 32 at the time of a run. A title on no list and with no leaving time when the
    /// move started is asked for, and starts no leaving time once its copy is recorded, so the list
    /// maintenance gives it to the designated user. A title whose last entry left after the move
    /// started is given up unasked, unless the new account already holds its release, which the
    /// mirror adopts. A title whose last entry leaves while its add runs starts leaving, as after
    /// any fetch.
    #[tokio::test]
    async fn a_title_on_no_list_is_asked_for_only_when_it_was_on_none_when_the_move_started() {
        let store = Store::in_memory();
        let mut app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        for id in [2, 3, 4] {
            listed(&store, MediaKind::Movie, id).await;
        }
        for (hash, id) in [("unlisted", 1), ("left", 2), ("held", 3), ("leaves", 4)] {
            store
                .put_owned(hash.into(), owned(MediaKind::Movie, id, None, &[]))
                .await
                .unwrap();
        }
        start_against_stored(&app, new_debrid(), "acct-new".into())
            .await
            .unwrap();
        let state = load_state(&store).await.unwrap().unwrap();
        let on_no_list: Vec<bool> = state.waiting.iter().map(|i| i.on_no_list).collect();
        assert_eq!(
            on_no_list,
            [false, false, false, true],
            "held, leaves, left and unlisted, in key order"
        );
        unlist(&store, 2).await;
        unlist(&store, 3).await;
        let account = supplying(&["unlisted", "left", "leaves"], &["held"]);
        let added = account.added.clone();
        app.connections.provider.set(Some(Arc::new(LeavesDuringAdd {
            inner: account,
            store: store.clone(),
            hash: "leaves",
            tmdb_id: 4,
        })));
        app.engine = Arc::new(crate::acquire::AcquisitionEngine::new(
            app.provider.clone(),
            app.scraper.clone(),
            Arc::new(Matches),
            Arc::new(Probe),
            store.clone(),
            app.config.clone(),
        ));

        assert_eq!(run_once(&app).await, 4);

        let mut asked = added.lock().unwrap().clone();
        asked.sort();
        assert_eq!(asked, ["leaves", "unlisted"]);
        let state = load_state(&store).await.unwrap().unwrap();
        assert_eq!((state.brought_over, state.given_up), (1, 1));
        let mut waits: Vec<String> = state.waiting.iter().map(|i| i.hash.clone()).collect();
        waits.sort();
        assert_eq!(waits, ["leaves", "unlisted"]);
        assert_eq!(
            store.try_leaving_since(MediaType::Movie, 1).await.unwrap(),
            None,
            "left for the list maintenance to give to the designated user"
        );
        assert!(
            store
                .try_leaving_since(MediaType::Movie, 4)
                .await
                .unwrap()
                .is_some(),
            "its last entry left while the add ran"
        );
    }

    /// A stored move that reads but does not decode counts as no move: the watchlist jobs fetch as
    /// if none ran, nothing is dismissed, and each read logs one error that names no value.
    #[tokio::test]
    async fn a_move_state_that_does_not_decode_counts_as_no_move() {
        for row in [
            &b"\"{\\\"waiting\\\":\\\"s3cr3t\\\"}\""[..],
            &b"s3cr3t garbage"[..],
        ] {
            let store = Store::in_memory();
            let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
            store.put_raw_ui_setting_row(MOVE_KEY, row);
            let (read, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
                load_state(&store).await
            })
            .await;
            assert!(read.unwrap().is_none());
            assert_eq!(logs.matches("ERROR").count(), 1, "{logs}");
            assert!(logs.contains("does not decode"), "{logs}");
            assert!(!logs.contains("s3cr3t"), "{logs}");
            assert!(waiting_titles(&store).await.unwrap().is_empty());
            assert!(!dismiss_finished(&app).await.unwrap());
        }
    }

    /// The move's job checks that the service is ready as the other jobs do: with no provider set
    /// a run asks nothing and warns of nothing of its own, and with no move waiting it does not
    /// even ask whether the service is ready.
    #[tokio::test]
    async fn a_run_asks_nothing_while_the_service_is_not_ready() {
        let store = Store::in_memory();
        let app = app_on(store.clone(), Arc::new(MockProvider::default()), None).await;
        app.connections.provider.set(None);
        let checks = app.connections.ready_checks();
        let (handled, logs) =
            crate::test_log::capture_async(tracing::Level::WARN, run_once(&app)).await;
        assert_eq!(handled, 0);
        assert_eq!(app.connections.ready_checks(), checks, "no move waits");
        assert!(logs.is_empty(), "{logs}");

        listed(&store, MediaKind::Movie, 1).await;
        save_state(
            &store,
            &MoveState {
                waiting: vec![film_item("aaaa", 1)],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        let (handled, logs) =
            crate::test_log::capture_async(tracing::Level::WARN, run_once(&app)).await;
        assert_eq!(handled, 0);
        assert_eq!(app.connections.ready_checks(), checks + 1);
        assert_eq!(app.connections.provider.refused_calls(), 0, "nothing asked");
        assert!(!logs.contains("move:"), "{logs}");
        assert_eq!(waiting(&store).await, ["aaaa"]);
    }

    /// Decision 7: after a move the reconcile run fetches a listed title whose release was given
    /// up, as any listed title the library lacks (rule 33), and does not fetch one whose release
    /// still waits.
    #[tokio::test]
    async fn the_reconcile_run_fetches_a_given_up_title_and_not_a_waiting_one() {
        let store = Store::in_memory();
        crate::tasks::test_support::finish_setup(&store).await;
        for id in [1, 2] {
            listed(&store, MediaKind::Movie, id).await;
            store
                .put_title(
                    MediaType::Movie,
                    id,
                    crate::titles::TitleRecord {
                        title: format!("Title {id}"),
                        imdb_id: Some(format!("tt{id:07}")),
                        fetched_at: crate::now_unix_secs(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        save_state(
            &store,
            &MoveState {
                waiting: vec![film_item("aaaa", 1)],
                given_up: 1,
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        let scraper = Arc::new(crate::scraper::MockScraper::default());
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let details = r#"{"title":"Some Title","release_date":"2001-01-01","original_language":"en","spoken_languages":[]}"#;
        let server = crate::test_loopback::routes::spawn(vec![
            (
                "/movie/1?api_key=k",
                crate::test_loopback::routes::Reply::json(details),
            ),
            (
                "/movie/2?api_key=k",
                crate::test_loopback::routes::Reply::json(details),
            ),
        ])
        .await;
        let tmdb = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), server.base_url.clone())
                .unwrap(),
        );
        let config = crate::tasks::test_support::default_config();
        let engine = crate::acquire::AcquisitionEngine::new(
            provider.clone(),
            scraper.clone(),
            Arc::new(Matches),
            Arc::new(Probe),
            store.clone(),
            crate::config::ConfigHandle::new((*config).clone()),
        );
        crate::tasks::reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &Arc::new(crate::read_activity::ReadActivity::without_startup_grace()),
            Duration::from_secs(60),
            crate::tasks::WatchlistRun {
                now: crate::now_unix_secs(),
                config: &config,
                gate: &RunGate::default(),
            },
        )
        .await;

        assert_eq!(scraper.asked(), ["tt0000002"]);
    }
}
