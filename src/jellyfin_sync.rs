//! Keeps each linked user's Jellyfin watch state in the store.
//!
//! Each item Jellyfin reports is mapped to a title, by the library path the VFS writes or else by
//! Jellyfin's own TMDB id, and written for that user with [`Store::merge_watch`].
//! A title Jellyfin stops reporting keeps its stored state. Besides the periodic full read
//! ([`sync_all`]), an event from Jellyfin's Webhook plugin re-reads one user's item at once
//! ([`apply_event`]).

use crate::app_state::AppState;
use crate::error::AppError;
use crate::jellyfin_client::{same_id, JellyfinClient, JellyfinItem, JellyfinKind};
use crate::store::Store;
use crate::users::UserRecord;
use crate::vfs::{parse_se_all, MediaType};
use crate::watch_state::{ItemWatch, TitleWatch, WatchUpdate, MOVIE_ITEM};
use std::collections::{HashMap, HashSet};
use tracing::{debug, info, warn};

/// The `ui_settings` key of the secret the Jellyfin webhook URL carries. First-start setup
/// generates it.
pub const WEBHOOK_SECRET: &str = "webhook_secret";

/// A title and the `(season, episode)` of the item within it.
type MappedItem = (MediaType, u64, (u32, u32));

/// The id in a folder name of the form the VFS writes for an identified title, `Title [tmdbid-N]`.
/// Anything after the closing bracket, a non-digit in the id or a missing title does not match.
fn folder_tmdb_id(folder: &str) -> Option<u64> {
    let inner = folder.strip_suffix(']')?;
    let (title, id) = inner.rsplit_once(" [tmdbid-")?;
    if title.is_empty() || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// The titles and items a Jellyfin item stands for. A double episode yields two entries. Empty when it cannot be mapped.
pub(crate) fn titles_of_item(item: &JellyfinItem, mount_path: &str) -> Vec<MappedItem> {
    if let Some(mapped) = item
        .path
        .as_deref()
        .and_then(|p| titles_by_path(item.kind, p, mount_path))
    {
        return mapped;
    }
    let Some(tmdb_id) = item.tmdb_id else {
        return Vec::new();
    };
    match item.kind {
        JellyfinKind::Movie => vec![(MediaType::Movie, tmdb_id, MOVIE_ITEM)],
        JellyfinKind::Episode => match (item.season, item.episode) {
            (Some(s), Some(e)) => vec![(MediaType::Show, tmdb_id, (s, e))],
            _ => Vec::new(),
        },
    }
}

/// The mapping by library path, or `None` when the path does not give one.
fn titles_by_path(kind: JellyfinKind, path: &str, mount_path: &str) -> Option<Vec<MappedItem>> {
    let below = path
        .strip_prefix(mount_path.trim_end_matches('/'))?
        .strip_prefix('/')?;
    let mut segments = below.split('/');
    let section = segments.next()?;
    let tmdb_id = folder_tmdb_id(segments.next()?)?;
    match (section, kind) {
        ("Movies", JellyfinKind::Movie) => Some(vec![(MediaType::Movie, tmdb_id, MOVIE_ITEM)]),
        ("Shows", JellyfinKind::Episode) => {
            let file = below.rsplit('/').next()?;
            let codes = parse_se_all(file);
            (!codes.is_empty()).then(|| {
                codes
                    .into_iter()
                    .map(|se| (MediaType::Show, tmdb_id, se))
                    .collect()
            })
        }
        _ => None,
    }
}

/// One update per mapped item. `previous` is the user's stored state, used to time an undated
/// report: one that matches the stored item's played mark and position keeps the stored time,
/// even when that is empty, and any other active one takes `undated`. A sync passes the time it
/// gives a change it has just seen; a Jellyfin link passes `None`, so a play with no date is
/// stored with no time.
pub(crate) fn updates_for(
    items: &[JellyfinItem],
    mount_path: &str,
    previous: &HashMap<(MediaType, u64), TitleWatch>,
    undated: Option<u64>,
) -> Vec<WatchUpdate> {
    // Fold the reports for one title item first, so the result does not depend on the order
    // Jellyfin lists them in. An active report beats an inactive one, then the later time wins
    // (a dated report beats an undated one), then a resume position beats none.
    type Key = (MediaType, u64, u32, u32);
    let rank = |i: &JellyfinItem| {
        (
            i.played || i.position_secs > 0,
            i.last_played_at,
            i.position_secs > 0,
        )
    };
    let mut order: Vec<Key> = Vec::new();
    let mut folded: HashMap<Key, &JellyfinItem> = HashMap::new();
    for item in items {
        for (media_type, tmdb_id, (season, episode)) in titles_of_item(item, mount_path) {
            let key = (media_type, tmdb_id, season, episode);
            match folded.get(&key) {
                Some(best) if rank(best) >= rank(item) => {}
                Some(_) => {
                    folded.insert(key, item);
                }
                None => {
                    order.push(key.clone());
                    folded.insert(key, item);
                }
            }
        }
    }
    let mut updates = Vec::new();
    for key in order {
        let item = folded[&key];
        let (media_type, tmdb_id, season, episode) = key;
        let active = item.played || item.position_secs > 0;
        let stored = previous.get(&(media_type.clone(), tmdb_id)).and_then(|w| {
            w.items
                .iter()
                .find(|i| i.season == season && i.episode == episode)
        });
        if !active && stored.is_none() {
            continue;
        }
        // An undated report of the state the store already holds is no news: it keeps the stored
        // time, an empty one included (a play setup imported from Trakt has none). Timed at the
        // sync, it would count as a play made now. A changed state takes `undated`.
        let last_played_at = match item.last_played_at {
            Some(at) => Some(at),
            None if active => match stored
                .filter(|s| s.played == item.played && s.position_secs == item.position_secs)
            {
                Some(same) => same.last_played_at,
                None => undated,
            },
            None => None,
        };
        updates.push(WatchUpdate {
            media_type,
            tmdb_id,
            item: ItemWatch {
                season,
                episode,
                played: item.played,
                position_secs: item.position_secs,
                last_played_at,
            },
        });
    }
    updates
}

/// The user's stored watch state of each title `items` map to: the state [`updates_for`] times an
/// undated change against. A title with no stored state is left out.
pub(crate) async fn stored_state_of(
    store: &Store,
    user_id: &str,
    items: &[JellyfinItem],
    mount_path: &str,
) -> HashMap<(MediaType, u64), TitleWatch> {
    let titles: HashSet<(MediaType, u64)> = items
        .iter()
        .flat_map(|i| titles_of_item(i, mount_path))
        .map(|(mt, id, _)| (mt, id))
        .collect();
    let mut stored = HashMap::new();
    for (media_type, tmdb_id) in titles {
        if let Some(w) = store
            .get_watch(user_id.to_string(), media_type.clone(), tmdb_id)
            .await
        {
            stored.insert((media_type, tmdb_id), w);
        }
    }
    stored
}

/// The time an undated item takes in a sync at `now`. On the user's first reading, when the store
/// holds no watch state for them at all, everything Jellyfin reports happened before tracking
/// began, so it is timed one second before `tracking_since` (or before `now` when that is unset).
/// Timed at the sync, it would count as the user having just started the title. Afterwards an
/// undated item is new since the last sync and takes the time of the sync.
fn undated_stamp(user: &UserRecord, first_reading: bool, now: u64) -> u64 {
    if first_reading {
        user.tracking_since.unwrap_or(now).saturating_sub(1)
    } else {
        now
    }
}

/// Store `items`, read from Jellyfin for the account `jellyfin_user_id`, as user `user_id`'s
/// watch state, returning how many titles' stored state changed. `None` when the reading was
/// discarded, because the user is gone or is no longer linked to that account. A user record that cannot be
/// read counts as gone (`Store::get_user` logs the failure and returns nothing).
///
/// It holds the user-changes lock ([`crate::users::user_changes_guard`]) while it reads the user
/// again, works out the updates against the stored state and writes them, so a link moved in the
/// meantime never has the old account's state written over the new one. A link
/// (`users::link_jellyfin_with_reading`) writes its removals, its reading and the user record in
/// one transaction under the same lock, so this sees a link either whole or not at all. The caller
/// reads Jellyfin before and holds no lock, and so does a link, so no holder of the lock makes a
/// Jellyfin request.
///
/// The reading is from the server the settings record names (the caller holds
/// `AppState::jellyfin_gate`, or reads with no move possible), and it is stored with
/// `Store::merge_reading`: every row of the user is first reckoned against that server, so a state
/// with none recorded is recorded as in step with it (decision 3) and a state of another server
/// has every item marked unwritten (rule 44), and an item still unwritten keeps its mark against an
/// unplayed report (rule 41). A record that cannot be read fails it, and it writes nothing.
async fn store_reading(
    store: &Store,
    mount: &str,
    user_id: &str,
    jellyfin_user_id: &str,
    items: &[JellyfinItem],
    now: u64,
) -> Result<Option<usize>, AppError> {
    let _guard = crate::users::user_changes_guard().await;
    let Some(user) = store.get_user(user_id.to_string()).await else {
        return Ok(None);
    };
    if user.jellyfin_user_id.as_deref() != Some(jellyfin_user_id) {
        return Ok(None);
    }
    let server = record_server(store).await?;
    let first_reading = !store.has_watch_state(user.id.clone()).await?;
    let previous = stored_state_of(store, &user.id, items, mount).await;
    let stamp = undated_stamp(&user, first_reading, now);
    let updates = updates_for(items, mount, &previous, Some(stamp));
    if updates.is_empty() && server.is_none() {
        return Ok(Some(0));
    }
    // The titles whose stored state changed; a reading that repeats the store changes none.
    let changed = store
        .merge_reading(user.id.clone(), server, updates)
        .await?;
    Ok(Some(changed))
}

/// The id of the Jellyfin server the settings record names, `None` with no record or none named.
/// A record that cannot be read is the error.
async fn record_server(store: &Store) -> Result<Option<String>, AppError> {
    Ok(crate::settings::load(store)
        .await?
        .and_then(|s| s.identity.jellyfin_server))
}

/// A full reading of the Jellyfin account `account` for user `user_id`: every item Jellyfin holds
/// for it, read holding no lock, then stored by [`store_reading`]. [`sync_user`] reads a user this
/// way, and so does [`apply_event`] when the user has no stored watch state yet.
async fn full_reading(
    store: &Store,
    jellyfin: &JellyfinClient,
    user_id: &str,
    account: &str,
    now: u64,
) -> Result<Option<usize>, AppError> {
    let items = jellyfin.user_items(account).await?;
    store_reading(store, jellyfin.mount_path(), user_id, account, &items, now).await
}

/// Write one user's Jellyfin watch state to the store, returning how many titles' stored state
/// changed. Jellyfin is read first, holding no lock ([`full_reading`]); the reading is then written by
/// [`store_reading`]. A failed Jellyfin read, a failed check of whether the user has watch state
/// (`Store::has_watch_state`) and a failed write return their error and write nothing. The reading
/// is discarded, and 0 returned, when the user is gone, their record cannot be read, or they are no
/// longer linked to the account read.
///
/// The caller must not hold the user-changes lock, which `store_reading` takes.
pub async fn sync_user(
    store: &Store,
    jellyfin: &JellyfinClient,
    user: &UserRecord,
    now: u64,
) -> Result<usize, AppError> {
    let Some(jellyfin_user_id) = user.jellyfin_user_id.as_deref() else {
        return Ok(0);
    };
    let written = full_reading(store, jellyfin, &user.id, jellyfin_user_id, now).await?;
    Ok(written.unwrap_or(0))
}

/// Whether `id` has the form of a Jellyfin id: 32 hex digits, or the same with the four dashes of
/// a GUID (8-4-4-4-12). An event's ids go into a Jellyfin request, so nothing else is let through.
pub(crate) fn is_jellyfin_id(id: &str) -> bool {
    let hex =
        |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit());
    match id.split('-').collect::<Vec<_>>().as_slice() {
        [whole] => hex(whole, 32),
        [a, b, c, d, e] => hex(a, 8) && hex(b, 4) && hex(c, 4) && hex(d, 4) && hex(e, 12),
        _ => false,
    }
}

/// Applies one event: re-reads that user's item and stores its state. Ok(false) when the user or item is unknown.
///
/// `jellyfin_user_id` and `item_id` are the event's `UserId` and `ItemId`. An id that is not a
/// Jellyfin id ([`is_jellyfin_id`]) is unknown and Jellyfin is not asked. The user is the one linked
/// to that Jellyfin account, the ids compared without dashes or case, and the lookup names the
/// account by the id the user record holds. A user list that cannot be read (`Store::all_users`
/// logs the failure and returns nothing) finds no user.
///
/// When the user has no stored watch state, the event is their first reading, and the whole account
/// is read and stored as [`sync_user`] does ([`full_reading`]); the item the event names is part of
/// it. Storing that one item alone would make the next full read a later reading, which times every
/// undated item at that read, as if the user had just started it. Otherwise only the item is read.
/// Either way Jellyfin is read holding no lock and the reading is stored by [`store_reading`], with
/// the same timing rule, and a reading for an account the user is no longer linked to is discarded
/// and gives Ok(false). The list rules run ([`crate::watchlist::maintain_lists`]) only after a
/// reading that stored an update; a failed list write is logged at warn, and the event still
/// counts as applied. A failed Jellyfin read, a failed `Store::has_watch_state` and a failed write
/// return their error and write nothing.
///
/// The caller must not hold the user-changes lock, which `store_reading` takes. It holds
/// `AppState::jellyfin_gate` for reading from its read to its write, so no move to another server
/// comes between them.
pub async fn apply_event(
    app: &AppState,
    jellyfin_user_id: &str,
    item_id: &str,
    now: u64,
) -> Result<bool, AppError> {
    if !is_jellyfin_id(jellyfin_user_id) || !is_jellyfin_id(item_id) {
        return Ok(false);
    }
    let _run = app.jellyfin_gate.run().await;
    let Some(jellyfin) = app.jellyfin_client.get() else {
        return Ok(false);
    };
    let store = &app.store;
    let linked = store.all_users().await.into_iter().find_map(|u| {
        let account = u.jellyfin_user_id?;
        same_id(&account, jellyfin_user_id).then_some((u.id, account))
    });
    let Some((user_id, account)) = linked else {
        return Ok(false);
    };
    let stored = if store.has_watch_state(user_id.clone()).await? {
        let Some(item) = jellyfin.user_item(&account, item_id).await? else {
            return Ok(false);
        };
        let items = std::slice::from_ref(&item);
        store_reading(store, jellyfin.mount_path(), &user_id, &account, items, now).await?
    } else {
        full_reading(store, &jellyfin, &user_id, &account, now).await?
    };
    let Some(count) = stored else {
        return Ok(false);
    };
    debug!("Jellyfin event applied for user {user_id}: {count} title(s) changed");
    if count > 0 {
        if let Err(e) = crate::watchlist::maintain_lists(store, now).await {
            warn!("Watchlist maintenance after a Jellyfin event failed: {e}");
        }
    }
    Ok(true)
}

/// While the Webhook plugin's events arrive, the periodic full read runs at most this often.
const EVENT_BACKOFF_SECS: u64 = 3600;

/// Whether the periodic full read should run now. It always runs when there has been none, and
/// every time the job wakes while no event has been applied in the last hour. While events arrive,
/// it runs once the last full read is an hour old.
pub fn full_read_due(last_full_read: Option<u64>, last_event: Option<u64>, now: u64) -> bool {
    let Some(last_full_read) = last_full_read else {
        return true;
    };
    let events_arriving = last_event.is_some_and(|at| now.saturating_sub(at) < EVENT_BACKOFF_SECS);
    !events_arriving || now.saturating_sub(last_full_read) >= EVENT_BACKOFF_SECS
}

/// How many linked users a pass synced, how many it could not read, how many it did not come to
/// because a switch to another server waited, and how many items it wrote to the server.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    pub synced: usize,
    pub failed: usize,
    pub skipped: usize,
    pub written: usize,
}

/// How many writes in a row, with none accepted between them, a run takes the server to refuse
/// before it ends: a refusal of one item is about that item, but a server older than 10.9 has no
/// route for the writes and refuses them all.
pub const REFUSALS_THAT_END_A_RUN: usize = 3;

/// Sync every user linked to a Jellyfin user: read their items, store the reading, then write to
/// the server what is still to be written from that same reading ([`write_outstanding`], rules 39
/// to 43), so the writing sends no read of its own. A user whose read fails counts as failed,
/// keeps their stored state and gets no writing. While a switch to another server waits for `gate`
/// (decision 9), it stops at its next user, and the users it did not come to count as skipped.
///
/// The writes go to the server the settings record names, read once at the start; the caller
/// holds `gate` for reading throughout, so that server and `jellyfin`'s are one until the run ends.
/// A record that cannot be read, or one that names no server, writes nothing.
pub async fn sync_all(
    store: &Store,
    jellyfin: &JellyfinClient,
    gate: &crate::account_move::RunGate,
    now: u64,
) -> SyncOutcome {
    let mut outcome = SyncOutcome::default();
    let server = record_server(store).await.unwrap_or_else(|e| {
        warn!("No stored watch state is written to Jellyfin in this run: the settings could not be read ({e})");
        None
    });
    let mut run = server
        .as_deref()
        .map(|server| WriteRun::new(store, jellyfin, gate, server, now));
    for user in store
        .all_users()
        .await
        .into_iter()
        .filter(|u| u.jellyfin_user_id.is_some())
    {
        if gate.switch_waiting() {
            outcome.skipped += 1;
            continue;
        }
        let Some(account) = user.jellyfin_user_id.as_deref() else {
            continue;
        };
        let read = async {
            let items = jellyfin.user_items(account).await?;
            let stored =
                store_reading(store, jellyfin.mount_path(), &user.id, account, &items, now).await?;
            Ok::<_, AppError>((items, stored))
        };
        match read.await {
            Ok((items, stored)) => {
                debug!(
                    "Jellyfin watch state synced for user {}: {} items",
                    user.id,
                    stored.unwrap_or(0)
                );
                outcome.synced += 1;
                // A reading discarded for a link moved meanwhile gets no writing.
                if let (Some(run), Some(_)) = (run.as_mut(), stored) {
                    if let Err(e) = write_outstanding(run, &user, account, &items).await {
                        warn!(
                            "The stored watch state of user {} was not written to Jellyfin: {e}",
                            user.id
                        );
                    }
                }
            }
            Err(e) => {
                warn!("Jellyfin watch state not synced for user {}: {e}", user.id);
                outcome.failed += 1;
            }
        }
    }
    outcome.written = run.map_or(0, |run| run.written);
    if outcome.written > 0 {
        info!(
            "Wrote {} item(s) of stored watch state to Jellyfin",
            outcome.written
        );
    }
    outcome
}

/// The Jellyfin job's sync: [`sync_all`], then the list rules over the stored watch state
/// ([`crate::watchlist::maintain_lists`], which does nothing until first-start setup is finished).
/// A user whose read failed keeps their previous state, so no list changes on the strength of a
/// failed read. A failed list write is logged and the outcome of the sync is returned all the same.
/// The caller holds `gate` for reading throughout.
pub async fn sync_and_maintain_lists(
    store: &Store,
    jellyfin: &JellyfinClient,
    gate: &crate::account_move::RunGate,
    now: u64,
) -> SyncOutcome {
    let outcome = sync_all(store, jellyfin, gate, now).await;
    if let Err(e) = crate::watchlist::maintain_lists(store, now).await {
        warn!("Watchlist maintenance after the Jellyfin sync failed: {e}");
    }
    outcome
}

// ── writing the stored watch state to a new server ───────────────────────────

/// How many items [`write_outstanding`] writes at most in one run of the sync, of all users
/// together (decision 4). An item costs one or two requests for each server item that stands for
/// it, so a film the server holds twice costs up to four. The rest wait for the next run. An item
/// the server needs nothing written for is settled with no request and does not count.
pub const WRITES_PER_RUN: usize = 100;

/// One request an item needs, to the item's id on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Write {
    /// A played mark, with its time or none.
    Played(Option<u64>),
    /// The resume position, in seconds (0 for none), with the time it was reached or none.
    Resume(u64, Option<u64>),
}

/// The writes that bring `on_server`, the server's state of an item, to `merged`: a played mark
/// with the merged time, when `merged` is played and the server's is not, and the merged position
/// when the server's differs. Never an unplayed mark: a played mark is never undone (rule 42).
fn writes_for(merged: &ItemWatch, on_server: &JellyfinItem) -> Vec<Write> {
    let mut writes = Vec::new();
    if merged.played && !on_server.played {
        writes.push(Write::Played(merged.last_played_at));
    }
    if merged.position_secs != on_server.position_secs {
        writes.push(Write::Resume(merged.position_secs, merged.last_played_at));
    }
    writes
}

/// An item of a user's that a run works out: its title, its stored state, what the stored state
/// and the server's come to (`watch_state::merged`), and the requests that take the server there,
/// each with the server's id of the item it goes to.
struct Planned {
    media_type: MediaType,
    tmdb_id: u64,
    stored: ItemWatch,
    merged: ItemWatch,
    writes: Vec<(String, Write)>,
}

/// The writing of one run of the sync, across its users: what it writes with (the store, the
/// client the run took, the gate the run holds, the server the record names and the run's time),
/// and what it has done so far: the items it may still write ([`WRITES_PER_RUN`]), how many writes
/// in a row the server refused for their item, whether the writing has ended for the run, and how
/// many items it wrote.
struct WriteRun<'a> {
    store: &'a Store,
    jellyfin: &'a JellyfinClient,
    gate: &'a crate::account_move::RunGate,
    server: &'a str,
    now: u64,
    budget: usize,
    refused_in_a_row: usize,
    ended: bool,
    written: usize,
}

impl<'a> WriteRun<'a> {
    fn new(
        store: &'a Store,
        jellyfin: &'a JellyfinClient,
        gate: &'a crate::account_move::RunGate,
        server: &'a str,
        now: u64,
    ) -> Self {
        Self {
            store,
            jellyfin,
            gate,
            server,
            now,
            budget: WRITES_PER_RUN,
            refused_in_a_row: 0,
            ended: false,
            written: 0,
        }
    }
}

/// Whether `e`, a write's failure, is the server refusing that item: a 4xx other than 401 and 403
/// (the key), 408 (a timeout) and 429 (too many requests). A 404 for an item the server deleted
/// after the reading is the ordinary case; a server older than 10.9 answers 404 to every write.
fn refused_for_its_item(e: &AppError) -> bool {
    use reqwest::StatusCode;
    matches!(e, AppError::UpstreamStatus { status, .. }
        if status.is_client_error()
            && ![
                StatusCode::UNAUTHORIZED,
                StatusCode::FORBIDDEN,
                StatusCode::REQUEST_TIMEOUT,
                StatusCode::TOO_MANY_REQUESTS,
            ]
            .contains(status))
}

/// Whether the user `user_id` is still linked to the Jellyfin account `account`.
async fn still_linked(store: &Store, user_id: &str, account: &str) -> bool {
    store
        .get_user(user_id.to_string())
        .await
        .is_some_and(|u| u.jellyfin_user_id.as_deref() == Some(account))
}

/// Rules 39 to 43 for one user: write to the run's server the user's stored watch state that is
/// still unwritten for it, from `items`, the reading of the account `account` that [`sync_all`]
/// has just stored. It sends no read of its own, and nothing when the user has nothing unwritten
/// for that server (`Store::unwritten_items`).
///
/// For each unwritten item the reading holds, the stored state and the server's come to their
/// merge (rule 42, the server's reports folded and timed as the sync folds and times them, with
/// `updates_for`), and the requests that take the server there are sent
/// (`JellyfinClient::mark_played`, `JellyfinClient::set_resume`), each to every server item that
/// stands for it. An item whose requests all succeed, or which needs none, is settled under the
/// user-changes lock while the user is still linked to `account` (`Store::settle_written`): it
/// takes the merge and is no longer unwritten. An item the reading does not hold has nothing sent
/// and stays unwritten until a reading holds it (rule 40).
///
/// Before each item's writes it stops for the run while a move to another server waits for the
/// run's gate (decision 9), and stops for this user once the user's record no longer links to
/// `account`. A write the server refuses for its item (`refused_for_its_item`) leaves that item
/// unwritten and goes on with the next; [`REFUSALS_THAT_END_A_RUN`] such refusals in a row, across
/// the run's users with no write accepted between them, end the writing for the run with one
/// warning. Any other failure ends it at once. Nothing is settled or cleared for an item whose
/// write failed (rule 43). At most [`WRITES_PER_RUN`] items are written in a run. A log line names a
/// user by their id in the service and gives the request's error, which holds neither the key nor
/// the address; never the server's id. A store read that fails is the error.
async fn write_outstanding(
    run: &mut WriteRun<'_>,
    user: &UserRecord,
    account: &str,
    items: &[JellyfinItem],
) -> Result<(), AppError> {
    if run.ended {
        return Ok(());
    }
    let (store, jellyfin) = (run.store, run.jellyfin);
    let unwritten = store
        .unwritten_items(user.id.clone(), run.server.to_string())
        .await?;
    if unwritten.is_empty() {
        return Ok(());
    }
    let planned = plan(
        store,
        jellyfin.mount_path(),
        user,
        items,
        unwritten,
        run.now,
    )
    .await;
    let mut settled = Vec::new();
    'items: for item in planned {
        if !item.writes.is_empty() {
            if run.budget == 0 {
                continue;
            }
            if run.gate.switch_waiting() {
                run.ended = true;
                break;
            }
            if !still_linked(store, &user.id, account).await {
                break;
            }
            run.budget -= 1;
        }
        for (item_id, write) in &item.writes {
            let sent = match *write {
                Write::Played(at) => jellyfin.mark_played(account, item_id, at).await,
                Write::Resume(position, at) => {
                    jellyfin.set_resume(account, item_id, position, at).await
                }
            };
            let Err(e) = sent else {
                run.refused_in_a_row = 0;
                continue;
            };
            if !refused_for_its_item(&e) {
                warn!(
                    "A write of user {}'s stored watch state to Jellyfin failed ({e}); no more \
                     are sent in this run, and it is tried again at the next sync",
                    user.id
                );
                run.ended = true;
                break 'items;
            }
            debug!(
                "Jellyfin refused a write of user {}'s stored watch state ({e}); the item is tried \
                 again at the next sync",
                user.id
            );
            run.refused_in_a_row += 1;
            if run.refused_in_a_row >= REFUSALS_THAT_END_A_RUN {
                warn!(
                    "Jellyfin refused {REFUSALS_THAT_END_A_RUN} writes in a row, so no more are \
                     sent in this run. Writing what users have watched needs Jellyfin {}.{} or \
                     later.",
                    crate::jellyfin_client::WRITES_FROM.0,
                    crate::jellyfin_client::WRITES_FROM.1
                );
                run.ended = true;
                break 'items;
            }
            continue 'items;
        }
        if !item.writes.is_empty() {
            run.written += 1;
        }
        settled.push((item.media_type, item.tmdb_id, item.stored, item.merged));
    }
    if settled.is_empty() {
        return Ok(());
    }
    let _guard = crate::users::user_changes_guard().await;
    if still_linked(store, &user.id, account).await {
        if let Err(e) = store
            .settle_written(user.id.clone(), run.server.to_string(), settled)
            .await
        {
            warn!(
                "The writes of user {}'s stored watch state were sent to Jellyfin, but the \
                 service could not record them ({e}); the next run settles them",
                user.id
            );
        }
    }
    Ok(())
}

/// What [`write_outstanding`] works out for each of `user`'s `unwritten` items that `items`, the
/// reading, holds: the merge of the stored state and the server's, and the requests that take each
/// server item standing for it there.
async fn plan(
    store: &Store,
    mount: &str,
    user: &UserRecord,
    items: &[JellyfinItem],
    unwritten: Vec<(MediaType, u64, ItemWatch)>,
    now: u64,
) -> Vec<Planned> {
    let mut holding: HashMap<MappedItem, Vec<&JellyfinItem>> = HashMap::new();
    for item in items {
        for mapped in titles_of_item(item, mount) {
            holding.entry(mapped).or_default().push(item);
        }
    }
    let previous = stored_state_of(store, &user.id, items, mount).await;
    let reports: HashMap<MappedItem, ItemWatch> = updates_for(items, mount, &previous, Some(now))
        .into_iter()
        .map(|u| {
            (
                (u.media_type, u.tmdb_id, (u.item.season, u.item.episode)),
                u.item,
            )
        })
        .collect();
    let mut planned = Vec::new();
    for (media_type, tmdb_id, stored) in unwritten {
        let key = (media_type.clone(), tmdb_id, (stored.season, stored.episode));
        let Some(on_server) = holding.get(&key) else {
            continue;
        };
        let merged = reports.get(&key).map_or_else(
            || stored.clone(),
            |r| crate::watch_state::merged(&stored, r),
        );
        let writes: Vec<(String, Write)> = on_server
            .iter()
            .flat_map(|i| {
                writes_for(&merged, i)
                    .into_iter()
                    .map(|w| (i.id.clone(), w))
            })
            .collect();
        planned.push(Planned {
            media_type,
            tmdb_id,
            stored,
            merged,
            writes,
        });
    }
    planned
}

// ── the move to another server ────────────────────────────────────────────────

/// What a move to another `what` is, in [`crate::account_move::in_own_task`]'s error line.
const JELLYFIN_SERVER: &str = "Jellyfin server";

/// What a confirmed move to another Jellyfin server did.
#[derive(Debug)]
pub enum ServerMove {
    /// The service moved: who was linked again and who was left unlinked.
    Moved(crate::users::Relinked),
    /// The record already named that server, so the values were saved as any other.
    Saved,
    /// Rule 38: an admin has no local password, so nothing changed. The sentence to show.
    Refused(&'static str),
}

/// Move the service to another Jellyfin server once an admin has confirmed it (rules 37 to 39 of
/// the settings design): `jellyfin` is the Jellyfin group's new values, `server` the new server's
/// id, and `accounts` the new server's users, which the caller read with no lock held through a
/// client built for it. In order, in a task of its own ([`crate::account_move::in_own_task`]), so a
/// request dropped at any moment leaves the move not made or made whole:
///
/// 1. Take `AppState::jellyfin_gate` for writing, waiting at most `account_move::SWITCH_BOUND` for
///    the runs in flight: a sync and its list rules, [`write_outstanding`], an event, a link. When
///    they do not end in time it is `AppError::LibraryBusy`, and nothing has changed.
/// 2. Take the saves lock (always after the gate), load the record as it is stored now, and take
///    the user-changes lock.
/// 3. Decide with `settings::jellyfin_change` against the record and the users as they are now: rule
///    38's refusal changes nothing; a record that already names this server saves the values as
///    `AppState::change_settings` would, and moves nothing.
/// 4. Build the clients the record needs, work out the links again (`users::relink_by_name`), and
///    in one store transaction (`Store::begin_server_move`) save the record with the new values and
///    id, write the users, and note every stored mark of every user as still to be written to the
///    new server. A failure in any of them changes nothing.
/// 5. Put the clients in place and set the configuration (`AppState::put_built`).
///
/// No request is sent while it holds a lock, and it writes nothing to either server: the writing is
/// [`write_outstanding`]'s, from the next run on.
pub async fn move_to_server(
    app: &AppState,
    jellyfin: crate::settings::JellyfinSettings,
    server: String,
    accounts: Vec<crate::jellyfin_client::JellyfinUser>,
    now: u64,
) -> Result<ServerMove, AppError> {
    let app = app.clone();
    crate::account_move::in_own_task(JELLYFIN_SERVER, async move {
        move_in(&app, jellyfin, server, accounts, now).await
    })
    .await
    .unwrap_or_else(|| {
        Err(AppError::Task(crate::account_move::switch_stopped(
            JELLYFIN_SERVER,
        )))
    })
}

/// [`move_to_server`]'s work, in its own task.
async fn move_in(
    app: &AppState,
    jellyfin: crate::settings::JellyfinSettings,
    server: String,
    accounts: Vec<crate::jellyfin_client::JellyfinUser>,
    now: u64,
) -> Result<ServerMove, AppError> {
    use crate::settings::{jellyfin_change, JellyfinChange};
    let bound = crate::account_move::SWITCH_BOUND;
    let Some(_switch) = app.jellyfin_gate.switch(bound).await else {
        info!(
            "The Jellyfin sync stayed busy for {}s, so the service did not move to another \
             Jellyfin server",
            bound.as_secs()
        );
        return Err(AppError::LibraryBusy);
    };
    let saves = app.connections.saves.lock().await;
    let mut record = app.stored_settings(&saves).await?;
    let _users = crate::users::user_changes_guard().await;
    let an_admin_has_no_password = app
        .store
        .try_all_users()
        .await?
        .iter()
        .any(|u| u.role == crate::users::Role::Admin && u.password_hash.is_none());
    let change = jellyfin_change(
        &record.identity,
        &record.jellyfin,
        Some(&server),
        an_admin_has_no_password,
    );
    record.jellyfin = jellyfin;
    record.identity.jellyfin_server = Some(server.clone());
    match change {
        Err(sentence) => return Ok(ServerMove::Refused(sentence)),
        Ok(JellyfinChange::Same) => {
            app.put_settings(&saves, record).await?;
            return Ok(ServerMove::Saved);
        }
        Ok(JellyfinChange::Move) => {}
    }
    let built = app.build_settings(&saves, &record)?;
    let relinked = crate::users::relink_by_name(&app.store, &accounts, now).await?;
    app.store
        .begin_server_move(&record, relinked.records.clone(), server)
        .await?;
    app.put_built(&saves, built);
    // The events applied so far were the old server's; with none, the Jellyfin job's next wake
    // reads the new server in full, whatever it remembers of its last full read.
    app.jellyfin_events
        .store(0, std::sync::atomic::Ordering::SeqCst);
    info!(
        "The service moved to another Jellyfin server: {} user(s) linked again, {} left unlinked",
        relinked.linked.len(),
        relinked.unlinked.len()
    );
    Ok(ServerMove::Moved(relinked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin_client::{JellyfinClient, JellyfinItem, JellyfinKind};
    use crate::store::Store;
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::users::{Role, UserRecord};
    use crate::vfs::MediaType;
    use crate::watch_state::{ItemWatch, TitleWatch, MOVIE_ITEM};
    use std::collections::HashMap;

    fn item(
        kind: JellyfinKind,
        path: Option<&str>,
        tmdb_id: Option<u64>,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> JellyfinItem {
        JellyfinItem {
            id: "item".to_string(),
            kind,
            path: path.map(str::to_string),
            tmdb_id,
            season,
            episode,
            played: false,
            position_secs: 0,
            last_played_at: None,
        }
    }

    fn played_item_without_date(media_type: MediaType, tmdb_id: u64) -> JellyfinItem {
        let kind = match media_type {
            MediaType::Movie => JellyfinKind::Movie,
            MediaType::Show => JellyfinKind::Episode,
        };
        let mut i = item(kind, None, Some(tmdb_id), Some(1), Some(1));
        i.played = true;
        i
    }

    fn user(id: &str, jellyfin: Option<&str>) -> UserRecord {
        UserRecord {
            id: id.to_string(),
            name: id.to_string(),
            role: Role::User,
            password_hash: None,
            jellyfin_user_id: jellyfin.map(str::to_string),
            jellyfin_username: None,
            created_at: 0,
            tracking_since: None,
            credentials_version: 0,
        }
    }

    /// [`user`] `id` linked to `jellyfin`, put in `store`: `sync_user` writes only for a user the
    /// store holds.
    async fn stored_user(store: &Store, id: &str, jellyfin: &str) -> UserRecord {
        let u = user(id, Some(jellyfin));
        store.put_user(u.clone()).await.unwrap();
        u
    }

    fn played_movie(tmdb_id: u64) -> WatchUpdate {
        WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id,
            item: ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(500),
            },
        }
    }

    /// A fake Jellyfin whose movie pages hold `items` (JSON objects) and whose second page
    /// answers 500 when `fail_second_page` is set. Its series listing is empty.
    async fn jellyfin_with(items: Vec<serde_json::Value>, fail_second_page: bool) -> Loopback {
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            let query = target.split_once('?').map_or("", |(_, q)| q);
            if query.contains("includeItemTypes=Series") {
                return Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#);
            }
            if !query.contains("startIndex=0") {
                return Reply::json(500, "");
            }
            // One more record than the page holds makes the client ask for a second page.
            let total = items.len() + usize::from(fail_second_page);
            let body = serde_json::json!({"Items": items, "TotalRecordCount": total});
            Reply::json(200, body.to_string())
        })
        .await
    }

    fn client(server: &Loopback) -> JellyfinClient {
        JellyfinClient::new(
            server.base.clone(),
            "test-key".to_string(),
            "/mnt/media".to_string(),
        )
        .unwrap()
    }

    fn movie_json(tmdb: u64, played: bool, ticks: u64) -> serde_json::Value {
        serde_json::json!({
            "Id": "m1", "Type": "Movie",
            "ProviderIds": {"Tmdb": tmdb.to_string()},
            "UserData": {"PlaybackPositionTicks": ticks, "Played": played}
        })
    }

    #[test]
    fn the_full_read_backs_off_to_hourly_while_events_arrive() {
        assert!(full_read_due(None, None, 10_000));
        assert!(full_read_due(Some(9_700), None, 10_000)); // no events: read every time the job wakes
        assert!(!full_read_due(Some(9_700), Some(9_900), 10_000)); // an event 100 s ago, a full read 300 s ago
        assert!(full_read_due(Some(6_400), Some(9_900), 10_000)); // the full read is an hour old
        assert!(full_read_due(Some(9_700), Some(6_399), 10_000)); // the last event is over an hour old
    }

    #[test]
    fn an_item_under_the_mount_maps_by_its_folder_and_file_name() {
        let ep = item(JellyfinKind::Episode, Some("/mnt/media/Shows/Game of Thrones [tmdbid-1399]/Season 01/Game of Thrones (2011) - S01E01-E02.mkv"), None, None, None);
        assert_eq!(
            titles_of_item(&ep, "/mnt/media"),
            vec![
                (MediaType::Show, 1399, (1, 1)),
                (MediaType::Show, 1399, (1, 2))
            ]
        );
        let film = item(
            JellyfinKind::Movie,
            Some("/mnt/media/Movies/Sintel [tmdbid-45745]/Sintel.mkv"),
            None,
            None,
            None,
        );
        assert_eq!(
            titles_of_item(&film, "/mnt/media"),
            vec![(MediaType::Movie, 45745, MOVIE_ITEM)]
        );
    }

    #[test]
    fn an_item_outside_the_mount_maps_by_its_provider_id() {
        let film = item(
            JellyfinKind::Movie,
            Some("/data/films/Sintel.mkv"),
            Some(45745),
            None,
            None,
        );
        assert_eq!(
            titles_of_item(&film, "/mnt/media"),
            vec![(MediaType::Movie, 45745, MOVIE_ITEM)]
        );
        let ep = item(
            JellyfinKind::Episode,
            Some("/data/tv/x.mkv"),
            Some(1399),
            Some(1),
            Some(2),
        );
        assert_eq!(
            titles_of_item(&ep, "/mnt/media"),
            vec![(MediaType::Show, 1399, (1, 2))]
        );
        let unknown = item(
            JellyfinKind::Movie,
            Some("/data/films/x.mkv"),
            None,
            None,
            None,
        );
        assert!(titles_of_item(&unknown, "/mnt/media").is_empty());
    }

    #[test]
    fn the_mount_is_compared_as_a_whole_path_prefix() {
        let path = "/media/Movies/Sintel [tmdbid-45745]/Sintel.mkv";
        let under = item(JellyfinKind::Movie, Some(path), None, None, None);
        assert_eq!(titles_of_item(&under, "/media").len(), 1);
        assert_eq!(
            titles_of_item(&under, "/media/").len(),
            1,
            "a trailing slash does not matter"
        );
        let sibling = item(
            JellyfinKind::Movie,
            Some("/mediafiles/Movies/Sintel [tmdbid-45745]/Sintel.mkv"),
            None,
            None,
            None,
        );
        assert!(titles_of_item(&sibling, "/media").is_empty());
    }

    #[test]
    fn a_folder_that_only_looks_like_the_identified_form_does_not_map_by_path() {
        for folder in [
            "Sintel [tmdbid-45745] extra",
            "Sintel [tmdbid-45745x]",
            "Sintel [tmdbid-]",
            "Sintel [tmdbid-12-34]",
            "Sintel [tmdbid-45745](1)",
            "[tmdbid-45745] Sintel",
            "Sintel[tmdbid-45745]",
            "Sintel [tmdbid-45745] (1)",
        ] {
            let path = format!("/mnt/media/Movies/{folder}/Sintel.mkv");
            let by_path_only = item(JellyfinKind::Movie, Some(&path), None, None, None);
            assert!(
                titles_of_item(&by_path_only, "/mnt/media").is_empty(),
                "{folder}"
            );
            let with_id = item(JellyfinKind::Movie, Some(&path), Some(7), None, None);
            assert_eq!(
                titles_of_item(&with_id, "/mnt/media"),
                vec![(MediaType::Movie, 7, MOVIE_ITEM)],
                "{folder} falls back to the provider id"
            );
        }
    }

    // Review Focus 1
    #[test]
    fn a_played_item_with_no_date_is_timed_when_first_seen_and_keeps_that_time() {
        let played = played_item_without_date(MediaType::Movie, 45745);
        let first = updates_for(
            std::slice::from_ref(&played),
            "/mnt/media",
            &HashMap::new(),
            Some(1000),
        );
        assert_eq!(first[0].item.last_played_at, Some(1000));
        let mut stored = HashMap::new();
        stored.insert(
            (MediaType::Movie, 45745),
            TitleWatch {
                items: vec![first[0].item.clone()],
                ..Default::default()
            },
        );
        let second = updates_for(
            std::slice::from_ref(&played),
            "/mnt/media",
            &stored,
            Some(2000),
        );
        assert_eq!(
            second[0].item.last_played_at,
            Some(1000),
            "an unchanged item keeps its first time"
        );
        let mut started = played;
        started.played = false;
        started.position_secs = 90;
        let third = updates_for(&[started], "/mnt/media", &stored, Some(3000));
        assert_eq!(
            third[0].item.last_played_at,
            Some(3000),
            "a changed item is timed afresh"
        );
    }

    /// Setup imports a Trakt play with no time. Jellyfin reporting the same state with no date is
    /// no news: the item keeps its empty time, so it never counts as a play after an entry's
    /// `counts_from` or as the user just starting the title. A changed state is still timed at the
    /// sync.
    #[test]
    fn an_undated_report_of_the_stored_undated_state_keeps_the_time_empty() {
        let played = played_item_without_date(MediaType::Movie, 45745);
        let mut stored = HashMap::new();
        stored.insert(
            (MediaType::Movie, 45745),
            TitleWatch {
                items: vec![ItemWatch {
                    season: 0,
                    episode: 0,
                    played: true,
                    position_secs: 0,
                    last_played_at: None,
                }],
                ..Default::default()
            },
        );
        let same = updates_for(
            std::slice::from_ref(&played),
            "/mnt/media",
            &stored,
            Some(2000),
        );
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].item.last_played_at, None);
        let mut started = played;
        started.played = false;
        started.position_secs = 90;
        let changed = updates_for(&[started], "/mnt/media", &stored, Some(3000));
        assert_eq!(changed[0].item.last_played_at, Some(3000));
    }

    #[test]
    fn an_item_neither_played_nor_started_is_left_out_unless_the_store_holds_state_for_it() {
        let idle = item(JellyfinKind::Movie, None, Some(45745), None, None);
        assert!(updates_for(
            std::slice::from_ref(&idle),
            "/mnt/media",
            &HashMap::new(),
            Some(1000)
        )
        .is_empty());
        let mut stored = HashMap::new();
        stored.insert(
            (MediaType::Movie, 45745),
            TitleWatch {
                items: vec![played_movie(45745).item],
                ..Default::default()
            },
        );
        let updates = updates_for(&[idle], "/mnt/media", &stored, Some(1000));
        assert_eq!(updates.len(), 1);
        assert!(!updates[0].item.played && updates[0].item.position_secs == 0);
    }

    fn movie_report(played: bool, position_secs: u64, at: Option<u64>) -> JellyfinItem {
        let mut i = item(JellyfinKind::Movie, None, Some(45745), None, None);
        i.played = played;
        i.position_secs = position_secs;
        i.last_played_at = at;
        i
    }

    /// Run `updates_for` and apply the result to the stored state, as one sync pass does.
    fn pass(items: &[JellyfinItem], stored: &mut HashMap<(MediaType, u64), TitleWatch>, now: u64) {
        for u in updates_for(items, "/mnt/media", stored, Some(now)) {
            stored
                .entry((u.media_type, u.tmdb_id))
                .or_default()
                .apply(u.item);
        }
    }

    #[test]
    fn two_reports_for_one_item_give_the_same_state_in_either_order_on_every_pass() {
        let played = movie_report(true, 0, None);
        let unplayed = movie_report(false, 0, None);
        for items in [
            [played.clone(), unplayed.clone()],
            [unplayed.clone(), played.clone()],
        ] {
            let mut stored = HashMap::new();
            pass(&items, &mut stored, 1000);
            let first = stored[&(MediaType::Movie, 45745)].clone();
            assert_eq!(first.watched(None), vec![MOVIE_ITEM]);
            pass(&items, &mut stored, 2000);
            assert_eq!(stored[&(MediaType::Movie, 45745)], first);
            assert_eq!(first.items[0].last_played_at, Some(1000));
        }
    }

    #[test]
    fn of_two_active_reports_for_one_item_the_later_time_wins() {
        let early = movie_report(true, 0, Some(100));
        let late = movie_report(true, 0, Some(900));
        let undated = movie_report(true, 0, None);
        for items in [[early.clone(), late.clone()], [late.clone(), early.clone()]] {
            let updates = updates_for(&items, "/mnt/media", &HashMap::new(), Some(5000));
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].item.last_played_at, Some(900));
        }
        for items in [[undated.clone(), late.clone()], [late, undated]] {
            let updates = updates_for(&items, "/mnt/media", &HashMap::new(), Some(5000));
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].item.last_played_at, Some(900));
        }
    }

    #[test]
    fn a_resume_position_is_not_lost_to_a_played_report_with_the_same_time() {
        let played = movie_report(true, 0, Some(700));
        let started = movie_report(false, 120, Some(700));
        for items in [[played.clone(), started.clone()], [started, played]] {
            let updates = updates_for(&items, "/mnt/media", &HashMap::new(), Some(5000));
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].item.position_secs, 120);
        }
    }

    // Review Focus 2
    #[tokio::test]
    async fn state_for_a_title_jellyfin_no_longer_reports_is_kept() {
        let store = Store::in_memory();
        let show = WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: 1399,
            item: ItemWatch {
                season: 1,
                episode: 1,
                played: true,
                position_secs: 0,
                last_played_at: Some(500),
            },
        };
        store.merge_watch("u1".into(), vec![show]).await.unwrap();
        let jo = stored_user(&store, "u1", "jf1").await;
        let server = jellyfin_with(vec![movie_json(45745, false, 0)], false).await;
        sync_user(&store, &client(&server), &jo, 2000)
            .await
            .unwrap();
        assert_eq!(
            store
                .get_watch("u1".into(), MediaType::Show, 1399)
                .await
                .unwrap()
                .watched(None),
            vec![(1, 1)]
        );
    }

    #[tokio::test]
    async fn marking_an_item_unplayed_in_jellyfin_clears_it() {
        let store = Store::in_memory();
        store
            .merge_watch("u1".into(), vec![played_movie(45745)])
            .await
            .unwrap();
        let jo = stored_user(&store, "u1", "jf1").await;
        let server = jellyfin_with(vec![movie_json(45745, false, 0)], false).await;
        sync_user(&store, &client(&server), &jo, 2000)
            .await
            .unwrap();
        assert!(store
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .is_none_or(|w| w.items.is_empty()));
    }

    #[tokio::test]
    async fn a_played_movie_is_written_for_the_user_and_counted() {
        let store = Store::in_memory();
        let jo = stored_user(&store, "u1", "jf1").await;
        let server = jellyfin_with(vec![movie_json(45745, true, 0)], false).await;
        let n = sync_user(&store, &client(&server), &jo, 2000)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let w = store
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .unwrap();
        assert_eq!(w.watched(None), vec![MOVIE_ITEM]);
        // The user's first reading, with no tracking time set: an undated play is timed one
        // second before the sync.
        assert_eq!(w.items[0].last_played_at, Some(1999));
    }

    #[tokio::test]
    async fn a_failed_read_changes_nothing_and_is_counted() {
        let store = Store::in_memory();
        store
            .merge_watch("u1".into(), vec![played_movie(45745)])
            .await
            .unwrap();
        let before = store.all_watch().await;
        let server = jellyfin_with(vec![movie_json(45745, false, 0)], true).await;
        store.put_user(user("u1", Some("jf1"))).await.unwrap();
        store.put_user(user("u2", None)).await.unwrap();
        assert_eq!(
            sync_all(&store, &client(&server), &RunGate::default(), 2000).await,
            SyncOutcome {
                synced: 0,
                failed: 1,
                skipped: 0,
                written: 0
            }
        );
        assert_eq!(store.all_watch().await, before);
    }

    /// The Jellyfin job stores what it read and then applies the list rules: once setup is
    /// finished, a library movie a linked user has started goes on their list. Before setup the
    /// watch state is stored all the same, and no list changes.
    #[tokio::test]
    async fn a_sync_puts_a_started_library_movie_on_the_users_list_once_setup_is_finished() {
        use crate::scraper::MediaKind;
        use crate::store::{AcquireRequest, OwnedRecord, OwnedStatus, Provenance};
        use crate::vfs::MediaMetadata;
        use crate::watchlist::EntryOrigin;
        for setup in [false, true] {
            let store = Store::in_memory();
            if setup {
                crate::tasks::test_support::finish_setup(&store).await;
            }
            let mut linked = user("u1", Some("jf1"));
            linked.tracking_since = Some(1);
            store.put_user(linked).await.unwrap();
            let request = AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: 45745,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: None,
                metadata: MediaMetadata {
                    title: "Sintel".into(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: Some("tmdb:45745".into()),
                },
            };
            let copy = OwnedRecord {
                request,
                provenance: Provenance { entries: vec![] },
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            };
            store.put_owned("h1".into(), copy).await.unwrap();
            // Ten minutes into the film, not played to the end, at 1500: after tracking began. (A
            // first reading's undated item counts as before tracking began, and starts nothing.)
            let mut started = movie_json(45745, false, 6_000_000_000);
            started["UserData"]["LastPlayedDate"] = serde_json::json!("1970-01-01T00:25:00Z");
            let server = jellyfin_with(vec![started], false).await;

            let outcome =
                sync_and_maintain_lists(&store, &client(&server), &RunGate::default(), 2000).await;

            assert_eq!(
                outcome,
                SyncOutcome {
                    synced: 1,
                    failed: 0,
                    skipped: 0,
                    written: 0
                }
            );
            assert!(store
                .get_watch("u1".into(), MediaType::Movie, 45745)
                .await
                .is_some());
            let entries: Vec<_> = store
                .all_list_entries()
                .await
                .into_iter()
                .map(|e| (e.user_id, e.tmdb_id, e.origin))
                .collect();
            let expected = if setup {
                vec![("u1".to_string(), 45745, EntryOrigin::StartedWatching)]
            } else {
                vec![]
            };
            assert_eq!(entries, expected, "{setup}");
        }
    }

    /// An item with no date, played to the end or `ticks` into it.
    fn undated_json(
        id: &str,
        kind: &str,
        tmdb: Option<u64>,
        path: Option<&str>,
        ticks: u64,
    ) -> serde_json::Value {
        let mut item = serde_json::json!({
            "Id": id, "Type": kind,
            "UserData": {"PlaybackPositionTicks": ticks, "Played": ticks == 0}
        });
        if let Some(tmdb) = tmdb {
            item["ProviderIds"] = serde_json::json!({"Tmdb": tmdb.to_string()});
        }
        if let Some(path) = path {
            item["Path"] = serde_json::json!(path);
        }
        item
    }

    // Task 17 notes, ruling 5a
    #[tokio::test]
    async fn a_first_reading_times_an_undated_item_before_tracking_began_and_starts_nothing() {
        use crate::setup::test_support::own;
        // Jo was linked at 1000 and has no watch state yet. Jellyfin reports, with no dates, a
        // library movie played, a library movie half watched and an episode of a library show
        // played. All of it happened before the link.
        let store = Store::in_memory();
        crate::tasks::test_support::finish_setup(&store).await;
        let mut jo = user("u1", Some("jf1"));
        jo.tracking_since = Some(1000);
        store.put_user(jo.clone()).await.unwrap();
        own(&store, MediaType::Movie, 1).await;
        own(&store, MediaType::Movie, 2).await;
        own(&store, MediaType::Show, 3).await;
        let episode = "/mnt/media/Shows/Three [tmdbid-3]/Season 01/Three - S01E01.mkv";
        let server = jellyfin_with(
            vec![
                undated_json("i1", "Movie", Some(1), None, 0),
                undated_json("i2", "Movie", Some(2), None, 6_000_000_000),
                undated_json("i3", "Episode", None, Some(episode), 0),
            ],
            false,
        )
        .await;

        assert_eq!(
            sync_user(&store, &client(&server), &jo, 5000)
                .await
                .unwrap(),
            3
        );
        crate::watchlist::maintain_lists(&store, 5000)
            .await
            .unwrap();

        let entries = store.all_list_entries().await;
        assert!(
            entries.is_empty(),
            "nothing the user did before the link puts a title on their list: {entries:?}"
        );
        let times: Vec<(u64, Option<u64>)> = store
            .all_watch()
            .await
            .into_iter()
            .map(|(_, _, id, w)| (id, w.items[0].last_played_at))
            .collect();
        assert_eq!(times, vec![(1, Some(999)), (2, Some(999)), (3, Some(999))]);
    }

    // Task 17 notes, ruling 5a
    #[tokio::test]
    async fn once_a_user_has_watch_state_an_undated_new_item_is_timed_at_the_sync() {
        let store = Store::in_memory();
        let mut jo = user("u1", Some("jf1"));
        jo.tracking_since = Some(1000);
        store.put_user(jo.clone()).await.unwrap();
        store
            .merge_watch("u1".into(), vec![played_movie(45745)])
            .await
            .unwrap();
        let server =
            jellyfin_with(vec![undated_json("i1", "Movie", Some(7), None, 0)], false).await;
        sync_user(&store, &client(&server), &jo, 5000)
            .await
            .unwrap();
        let w = store
            .get_watch("u1".into(), MediaType::Movie, 7)
            .await
            .unwrap();
        assert_eq!(w.items[0].last_played_at, Some(5000));
    }

    /// Wait until `server` has been asked anything.
    async fn until_asked(server: &Loopback) {
        for _ in 0..500 {
            if !server.heads().is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("Jellyfin was never asked");
    }

    // Task 22 notes, ruling 6
    #[tokio::test]
    async fn a_user_moved_to_another_account_during_a_sync_gets_nothing_written() {
        let store = Store::in_memory();
        let jo = user("u1", Some("jf1"));
        store.put_user(jo.clone()).await.unwrap();
        let server = jellyfin_with(vec![movie_json(45745, true, 0)], false).await;
        let jellyfin = std::sync::Arc::new(client(&server));

        // The user changes wait while the test holds their lock, so the link moves between the
        // read and the write.
        let guard = crate::users::user_changes_guard().await;
        let sync = {
            let (store, jellyfin, jo) = (store.clone(), jellyfin.clone(), jo.clone());
            tokio::spawn(async move { sync_user(&store, &jellyfin, &jo, 2000).await })
        };
        until_asked(&server).await;
        store.put_user(user("u1", Some("jf2"))).await.unwrap();
        drop(guard);

        assert_eq!(sync.await.unwrap().unwrap(), 0);
        assert!(
            store.all_watch().await.is_empty(),
            "jf1's reading is not written for a user now linked to jf2"
        );

        // A user removed in the meantime gets nothing written either.
        let guard = crate::users::user_changes_guard().await;
        let sync = {
            let (store, jellyfin, jo) = (store.clone(), jellyfin.clone(), jo.clone());
            tokio::spawn(async move { sync_user(&store, &jellyfin, &jo, 2000).await })
        };
        store.remove_user("u1".into(), 2000).await.unwrap();
        drop(guard);
        assert_eq!(sync.await.unwrap().unwrap(), 0);
        assert!(store.all_watch().await.is_empty());
    }

    // ── events ───────────────────────────────────────────────────────────────

    /// Jellyfin ids, as the Webhook plugin's events name them.
    const JF1: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
    const JF2: &str = "b2b2c3d4e5f60718293a4b5c6d7e8f90";
    const IT1: &str = "c3b2c3d4e5f60718293a4b5c6d7e8f90";

    /// A fake Jellyfin on which the account `account` sees `items` (JSON objects with an `Id`). A
    /// lookup by id finds an item when it names that account and the item's `Id`, compared
    /// without dashes or case. The account's item listing holds every item, and its series
    /// listing none. Any other request finds nothing.
    async fn jellyfin_holding(account: &'static str, items: Vec<serde_json::Value>) -> Loopback {
        serve_fn(move |req| {
            let target = req.split(' ').nth(1).unwrap_or_default();
            let query = target.split_once('?').map_or("", |(_, q)| q);
            let param = |name: &str| {
                query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
                    .map(str::to_string)
            };
            let seen: Vec<serde_json::Value> = match (param("userId"), param("ids")) {
                (Some(user), Some(ids)) if user == account => items
                    .iter()
                    .filter(|i| {
                        crate::jellyfin_client::same_id(&ids, i["Id"].as_str().unwrap_or_default())
                    })
                    .cloned()
                    .collect(),
                (Some(user), None) if user == account => items.clone(),
                _ => vec![],
            };
            let body = serde_json::json!({"Items": seen, "TotalRecordCount": seen.len()});
            Reply::json(200, body.to_string())
        })
        .await
    }

    /// An app after setup over `store`, with a client for the fake Jellyfin `server`.
    async fn app_with(store: &Store, server: &Loopback) -> crate::app_state::AppState {
        let provider: std::sync::Arc<dyn crate::provider::DebridProvider> =
            std::sync::Arc::new(crate::provider::MockProvider::default());
        let app = crate::tasks::test_support::test_app(store.clone(), provider, None, false).await;
        app.jellyfin_client
            .set(Some(std::sync::Arc::new(client(server))));
        app
    }

    /// Movie `tmdb` as item `IT1`, `ticks` into it and last played at `at` seconds after the epoch.
    fn started_movie(tmdb: u64, ticks: u64, at: Option<u64>) -> serde_json::Value {
        let mut item = movie_json(tmdb, false, ticks);
        item["Id"] = serde_json::json!(IT1);
        if let Some(at) = at {
            let date = chrono::DateTime::from_timestamp(at as i64, 0).unwrap();
            item["UserData"]["LastPlayedDate"] = serde_json::json!(date.to_rfc3339());
        }
        item
    }

    #[tokio::test]
    async fn an_event_updates_that_item_and_can_put_the_title_on_the_watchers_list() {
        use crate::watchlist::EntryOrigin;
        // u1 is linked to JF1 and tracked since 100. Movie 45745 is owned. Jellyfin returns item
        // IT1 with a resume position, last played 500.
        let store = Store::in_memory();
        let mut u1 = user("u1", Some(JF1));
        u1.tracking_since = Some(100);
        store.put_user(u1).await.unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 45745).await;
        let server =
            jellyfin_holding(JF1, vec![started_movie(45745, 6_000_000_000, Some(500))]).await;
        let app = app_with(&store, &server).await;

        assert!(apply_event(&app, JF1, IT1, 600).await.unwrap());

        assert_eq!(
            store.all_list_entries().await[0].origin,
            EntryOrigin::StartedWatching
        );
        let w = store
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .unwrap();
        assert_eq!(
            (w.items[0].position_secs, w.items[0].last_played_at),
            (600, Some(500))
        );
        // u1 had no watch state, so the event was their first reading: the account's whole
        // listing was read (its items, then the series), and no single item.
        let heads = server.heads();
        assert_eq!(heads.len(), 2, "{heads:#?}");
        assert!(
            heads[0].contains(&format!("userId={JF1}")) && !heads[0].contains("ids="),
            "{heads:#?}"
        );
        // A later event makes one lookup of that item, for that account.
        assert!(apply_event(&app, JF1, IT1, 700).await.unwrap());
        let heads = &server.heads()[2..];
        assert_eq!(heads.len(), 1, "{heads:#?}");
        assert!(
            heads[0].contains(&format!("ids={IT1}")) && heads[0].contains(&format!("userId={JF1}")),
            "{heads:#?}"
        );
    }

    #[tokio::test]
    async fn an_event_for_an_unknown_user_changes_nothing() {
        let store = Store::in_memory();
        store.put_user(user("u1", Some(JF1))).await.unwrap();
        store.put_user(user("u2", None)).await.unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 45745).await;
        let server =
            jellyfin_holding(JF2, vec![started_movie(45745, 6_000_000_000, Some(500))]).await;
        let app = app_with(&store, &server).await;

        assert!(!apply_event(&app, JF2, IT1, 600).await.unwrap());
        assert!(server.heads().is_empty(), "Jellyfin is not asked");
        assert!(store.all_watch().await.is_empty());
        assert!(store.all_list_entries().await.is_empty());

        // An item Jellyfin does not hold for a linked user is unknown too. (u1 has watch state
        // already, so only the item is looked up; a first reading would read the whole account.)
        store
            .merge_watch("u1".into(), vec![played_movie(7)])
            .await
            .unwrap();
        let before = store.all_watch().await;
        assert!(!apply_event(&app, JF1, IT1, 600).await.unwrap());
        assert_eq!(server.heads().len(), 1);
        assert_eq!(store.all_watch().await, before);
    }

    /// An event for a user who already has watch state reads only its one item. When the user's
    /// link moves to another account while that item is read, the reading is discarded: the event
    /// is not applied and the stored state is as it was.
    #[tokio::test]
    async fn an_events_item_read_for_a_link_that_moved_meanwhile_is_discarded() {
        let store = Store::in_memory();
        let u1 = user("u1", Some(JF1));
        store.put_user(u1.clone()).await.unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 45745).await;
        store
            .merge_watch("u1".into(), vec![played_movie(7)])
            .await
            .unwrap();
        let before = store.all_watch().await;
        let server =
            jellyfin_holding(JF1, vec![started_movie(45745, 6_000_000_000, Some(500))]).await;
        let app = app_with(&store, &server).await;

        let guard = crate::users::user_changes_guard().await;
        let event = tokio::spawn({
            let app = app.clone();
            async move { apply_event(&app, JF1, IT1, 600).await }
        });
        let read = async {
            while !server
                .heads()
                .iter()
                .any(|h| h.contains(&format!("ids={IT1}")))
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .expect("the event reads its item");
        let mut moved = u1;
        moved.jellyfin_user_id = Some(JF2.into());
        store.put_user(moved).await.unwrap();
        drop(guard);

        assert!(!event.await.unwrap().unwrap(), "not applied");
        assert_eq!(store.all_watch().await, before);
        assert!(store.all_list_entries().await.is_empty());
    }

    // Task 22 notes, ruling 2
    #[tokio::test]
    async fn an_event_whose_ids_are_not_jellyfin_ids_asks_jellyfin_nothing() {
        let store = Store::in_memory();
        store.put_user(user("u1", Some(JF1))).await.unwrap();
        // u1 has watch state already, so an event looks its one item up.
        store
            .merge_watch("u1".into(), vec![played_movie(7)])
            .await
            .unwrap();
        let server =
            jellyfin_holding(JF1, vec![started_movie(45745, 6_000_000_000, Some(500))]).await;
        let app = app_with(&store, &server).await;
        let with_comma = format!("{IT1},{IT1}");
        for (account, item) in [
            (JF1, "it1"),
            (JF1, with_comma.as_str()),
            (JF1, ""),
            ("jf1", IT1),
        ] {
            assert!(
                !apply_event(&app, account, item, 600).await.unwrap(),
                "{account} {item}"
            );
        }
        assert!(server.heads().is_empty(), "{:#?}", server.heads());
        // The same ids written as GUIDs, with dashes and in upper case, are Jellyfin ids.
        let guid = |id: &str| {
            let id = id.to_uppercase();
            format!(
                "{}-{}-{}-{}-{}",
                &id[..8],
                &id[8..12],
                &id[12..16],
                &id[16..20],
                &id[20..]
            )
        };
        assert!(apply_event(&app, &guid(JF1), &guid(IT1), 600)
            .await
            .unwrap());
        assert_eq!(store.all_watch().await.len(), 2);
        let lookup = server.heads().pop().unwrap();
        assert!(lookup.contains("ids="), "{lookup}");
    }

    #[test]
    fn a_jellyfin_id_is_32_hex_digits_with_or_without_the_dashes_of_a_guid() {
        for id in [
            "a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "A1B2C3D4E5F60718293A4B5C6D7E8F90",
            "a1b2c3d4-e5f6-0718-293a-4b5c6d7e8f90",
        ] {
            assert!(is_jellyfin_id(id), "{id}");
        }
        for id in [
            "",
            "jf1",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "a1b2c3d4e5f60718293a4b5c6d7e8f900",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9g",
            "a1b2c3d4-e5f6-0718-293a-4b5c6d7e8f9",
            "a1b2c3d4e-5f6-0718-293a-4b5c6d7e8f90",
            "a1b2c3d4-e5f6-0718-293a4b5c6d7e8f90",
            "-a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "a1b2c3d4e5f60718293a4b5c6d7e8f90,a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "../../Users",
            "a1b2c3d4e5f60718293a4b5c6d7e8f9\u{0660}",
        ] {
            assert!(!is_jellyfin_id(id), "{id:?}");
        }
    }

    // Task 22 notes, ruling 5
    #[tokio::test]
    async fn an_event_on_a_first_reading_times_an_undated_item_before_tracking_began() {
        // Jo was linked at 1000 and has no watch state yet. The event's item is a library movie
        // half watched, with no date.
        let store = Store::in_memory();
        let mut jo = user("u1", Some(JF1));
        jo.tracking_since = Some(1000);
        store.put_user(jo).await.unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 45745).await;
        let server = jellyfin_holding(JF1, vec![started_movie(45745, 6_000_000_000, None)]).await;
        let app = app_with(&store, &server).await;

        assert!(apply_event(&app, JF1, IT1, 5000).await.unwrap());

        let w = store
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .unwrap();
        assert_eq!(w.items[0].last_played_at, Some(999));
        assert!(
            store.all_list_entries().await.is_empty(),
            "what happened before the link puts nothing on the list"
        );
    }

    // Task 22 notes, ruling 6
    #[tokio::test]
    async fn a_user_moved_to_another_account_during_an_event_gets_nothing_written() {
        let store = Store::in_memory();
        store.put_user(user("u1", Some(JF1))).await.unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 45745).await;
        let server =
            jellyfin_holding(JF1, vec![started_movie(45745, 6_000_000_000, Some(500))]).await;
        let app = app_with(&store, &server).await;

        let guard = crate::users::user_changes_guard().await;
        let event = {
            let app = app.clone();
            tokio::spawn(async move { apply_event(&app, JF1, IT1, 600).await })
        };
        until_asked(&server).await;
        store.put_user(user("u1", Some(JF2))).await.unwrap();
        drop(guard);

        assert!(!event.await.unwrap().unwrap(), "the reading is discarded");
        assert!(store.all_watch().await.is_empty());
        assert!(store.all_list_entries().await.is_empty());
    }

    /// A second item for the event tests.
    const IT2: &str = "d4b2c3d4e5f60718293a4b5c6d7e8f90";

    /// Movie `tmdb` as item `id`: played to the end when `ticks` is 0, else `ticks` into it, and
    /// last played at `at` seconds after the epoch when given.
    fn movie_item(id: &str, tmdb: u64, ticks: u64, at: Option<u64>) -> serde_json::Value {
        let mut item = movie_json(tmdb, ticks == 0, ticks);
        item["Id"] = serde_json::json!(id);
        if let Some(at) = at {
            let date = chrono::DateTime::from_timestamp(at as i64, 0).unwrap();
            item["UserData"]["LastPlayedDate"] = serde_json::json!(date.to_rfc3339());
        }
        item
    }

    // Fix round 1, finding 1
    #[tokio::test]
    async fn an_event_on_a_users_first_reading_takes_the_whole_account_as_that_reading() {
        // Jo was linked at 1000 and has no watch state yet. On Jellyfin she played movie 1 (item
        // IT1) at 1500, after the link, and is halfway through movie 2 (item IT2), with no date:
        // from before the link. Both are in the library.
        let store = Store::in_memory();
        let mut jo = user("u1", Some(JF1));
        jo.tracking_since = Some(1000);
        store.put_user(jo.clone()).await.unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 1).await;
        crate::setup::test_support::own(&store, MediaType::Movie, 2).await;
        let server = jellyfin_holding(
            JF1,
            vec![
                movie_item(IT1, 1, 0, Some(1500)),
                movie_item(IT2, 2, 6_000_000_000, None),
            ],
        )
        .await;
        let app = app_with(&store, &server).await;

        // The event names movie 1, and comes before Jo's first full read.
        assert!(apply_event(&app, JF1, IT1, 5000).await.unwrap());
        sync_user(&store, &client(&server), &jo, 6000)
            .await
            .unwrap();
        crate::watchlist::maintain_lists(&store, 6000)
            .await
            .unwrap();

        let two = store
            .get_watch("u1".into(), MediaType::Movie, 2)
            .await
            .unwrap();
        assert_eq!(
            two.items[0].last_played_at,
            Some(999),
            "movie 2 is part of Jo's first reading, from before the link"
        );
        let entries = store.all_list_entries().await;
        assert!(
            entries.iter().all(|e| e.tmdb_id != 2),
            "Jo did not start movie 2 after the link: {entries:?}"
        );
        assert!(store
            .get_watch("u1".into(), MediaType::Movie, 1)
            .await
            .is_some());
    }

    // Fix round 1, finding 4
    #[tokio::test]
    async fn an_event_that_stores_nothing_runs_no_list_rules() {
        // u1, the only admin, already has watch state. Movie 99 is in the library on no list, so
        // the list rules would give it to u1. Item IT1 (movie 45745) is neither played nor
        // started, and the store holds nothing for it, so its reading stores nothing.
        let store = Store::in_memory();
        let mut u1 = user("u1", Some(JF1));
        u1.role = Role::Admin;
        store.put_user(u1).await.unwrap();
        store
            .merge_watch("u1".into(), vec![played_movie(7)])
            .await
            .unwrap();
        crate::setup::test_support::own(&store, MediaType::Movie, 99).await;
        let mut idle = movie_item(IT1, 45745, 0, None);
        idle["UserData"]["Played"] = serde_json::json!(false);
        let server = jellyfin_holding(JF1, vec![idle, movie_item(IT2, 46, 0, Some(500))]).await;
        let app = app_with(&store, &server).await;

        assert!(apply_event(&app, JF1, IT1, 600).await.unwrap());
        assert!(
            store.all_list_entries().await.is_empty(),
            "the list rules did not run"
        );

        // An event that stores something runs them.
        assert!(apply_event(&app, JF1, IT2, 700).await.unwrap());
        let entries: Vec<u64> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| e.tmdb_id)
            .collect();
        assert_eq!(entries, vec![99]);
    }

    #[tokio::test]
    async fn only_linked_users_are_synced() {
        let store = Store::in_memory();
        let server = jellyfin_with(vec![movie_json(45745, true, 0)], false).await;
        store.put_user(user("u1", Some("jf1"))).await.unwrap();
        store.put_user(user("u2", None)).await.unwrap();
        assert_eq!(
            sync_all(&store, &client(&server), &RunGate::default(), 2000).await,
            SyncOutcome {
                synced: 1,
                failed: 0,
                skipped: 0,
                written: 0
            }
        );
        assert!(store
            .get_watch("u2".into(), MediaType::Movie, 45745)
            .await
            .is_none());
        assert!(store
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .is_some());
    }

    // ── writing to a new server, and the move to it ─────────────────────────

    use crate::account_move::{RunGate, SWITCH_BOUND};
    use std::sync::{Arc, Mutex};

    /// The servers' ids, as `GET /System/Info` gives them.
    const SRV_A: &str = "aaaa0000aaaa0000aaaa0000aaaa0000";
    const SRV_B: &str = "bbbb0000bbbb0000bbbb0000bbbb0000";
    /// Accounts on the new server.
    const SAM_B: &str = "5a5b0000000000000000000000000001";
    const KIM_B: &str = "5a5b0000000000000000000000000002";

    /// The item id the fake gives movie `tmdb`.
    fn item_id(tmdb: u64) -> String {
        format!("{tmdb:032x}")
    }

    /// Movie `tmdb` on a server, with the account's user data: played or not, `position_secs` in,
    /// last played at `at`.
    fn on_server(
        tmdb: u64,
        played: bool,
        position_secs: u64,
        at: Option<u64>,
    ) -> serde_json::Value {
        let mut data = serde_json::json!({
            "Played": played,
            "PlaybackPositionTicks": position_secs * 10_000_000,
        });
        if let Some(at) = at {
            let date = chrono::DateTime::from_timestamp(at as i64, 0).unwrap();
            data["LastPlayedDate"] = serde_json::json!(date.to_rfc3339());
        }
        serde_json::json!({
            "Id": item_id(tmdb), "Type": "Movie",
            "ProviderIds": {"Tmdb": tmdb.to_string()},
            "UserData": data
        })
    }

    /// What the fake server holds and how it answers.
    #[derive(Default)]
    struct Fake {
        /// `GET /Users`: each account's id and name.
        accounts: Vec<(String, String)>,
        /// Each account's movies, with its user data, which a write changes.
        items: std::collections::HashMap<String, Vec<serde_json::Value>>,
        /// What a write answers when it is not 200.
        write_status: Option<u16>,
        /// What a write to one item answers instead of 200, by item id.
        refuse: std::collections::HashMap<String, u16>,
        /// Close the connection of every write, unanswered.
        drop_writes: bool,
        /// A request whose line holds this waits until the receiver reads `true`.
        hold: Option<(String, tokio::sync::watch::Receiver<bool>)>,
    }

    /// A query parameter of a request line's target.
    fn param(line: &str, name: &str) -> Option<String> {
        let target = line.split(' ').nth(1)?;
        let (_, query) = target.split_once('?')?;
        query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    }

    /// The fake's answer to `req`: the account list, an account's items (by listing or by id),
    /// no series, and the two writes, applied to the item's user data as Jellyfin 10.11 applies
    /// them (only the fields sent change).
    fn answer(fake: &Mutex<Fake>, req: &str) -> Reply {
        let (head, body) = req.split_once("\r\n\r\n").unwrap_or((req, ""));
        let line = head.split("\r\n").next().unwrap_or_default();
        let path = line
            .split(' ')
            .nth(1)
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap_or_default();
        let mut fake = fake.lock().unwrap();
        if line.starts_with("GET /Users ") {
            let users: Vec<_> = fake
                .accounts
                .iter()
                .map(|(id, name)| serde_json::json!({"Id": id, "Name": name}))
                .collect();
            return Reply::json(200, serde_json::Value::Array(users).to_string());
        }
        if line.starts_with("POST /UserItems/") {
            if let Some(status) = fake.write_status {
                return Reply::json(status, "");
            }
            let item = path
                .trim_start_matches("/UserItems/")
                .trim_end_matches("/UserData");
            if let Some(&status) = fake.refuse.get(item) {
                return Reply::json(status, "");
            }
            let account = param(line, "userId").unwrap_or_default();
            let fields: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let Some(found) = fake
                .items
                .get_mut(&account)
                .and_then(|items| items.iter_mut().find(|i| i["Id"] == item))
            else {
                return Reply::json(404, "");
            };
            for (field, value) in fields.as_object().unwrap() {
                found["UserData"][field] = value.clone();
            }
            return Reply::json(200, found["UserData"].to_string());
        }
        if param(line, "includeItemTypes").as_deref() == Some("Series") {
            return Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#);
        }
        let account = param(line, "userId").unwrap_or_default();
        let mut items = fake.items.get(&account).cloned().unwrap_or_default();
        if let Some(ids) = param(line, "ids") {
            items.retain(|i| i["Id"] == ids.as_str());
        }
        let body = serde_json::json!({"Items": items, "TotalRecordCount": items.len()});
        Reply::json(200, body.to_string())
    }

    /// A fake Jellyfin server over `fake`, which records each request it reads, and answers one
    /// that `Fake::hold` names only once that hold is released.
    async fn fake_server(fake: Arc<Mutex<Fake>>) -> Loopback {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Loopback {
            base: format!("http://{}", listener.local_addr().unwrap()),
            connections: Default::default(),
            requests: Default::default(),
        };
        let log = server.requests.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (fake, log) = (fake.clone(), log.clone());
                tokio::spawn(async move {
                    let req = crate::test_loopback::read_request(&mut sock).await;
                    log.lock().unwrap().push(req.clone());
                    let line = req.lines().next().unwrap_or_default().to_string();
                    let hold = fake
                        .lock()
                        .unwrap()
                        .hold
                        .clone()
                        .filter(|(holds, _)| line.contains(holds.as_str()));
                    if let Some((_, mut released)) = hold {
                        let _ = released.wait_for(|go| *go).await;
                    }
                    if line.starts_with("POST ") && fake.lock().unwrap().drop_writes {
                        return;
                    }
                    let reply = answer(&fake, &req);
                    crate::test_loopback::write_reply(&mut sock, &reply).await;
                });
            }
        });
        server
    }

    /// A fake server whose account `account`, named `name`, holds `items`.
    async fn new_server(
        account: &str,
        name: &str,
        items: Vec<serde_json::Value>,
    ) -> (Loopback, Arc<Mutex<Fake>>) {
        let fake = Arc::new(Mutex::new(Fake {
            accounts: vec![(account.into(), name.into())],
            items: [(account.to_string(), items)].into(),
            ..Fake::default()
        }));
        (fake_server(fake.clone()).await, fake)
    }

    /// Each request's line and body that is not a GET.
    fn not_gets(server: &Loopback) -> Vec<(String, serde_json::Value)> {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !r.starts_with("GET "))
            .map(|r| {
                let (head, body) = r.split_once("\r\n\r\n").unwrap_or((r, ""));
                (
                    head.lines().next().unwrap_or_default().to_string(),
                    serde_json::from_str(body).unwrap_or_default(),
                )
            })
            .collect()
    }

    /// The write the request line `line` sends for movie `tmdb`.
    fn write_line(tmdb: u64, account: &str) -> String {
        format!(
            "POST /UserItems/{}/UserData?userId={account} HTTP/1.1",
            item_id(tmdb)
        )
    }

    /// An app after setup over `store`, whose settings record names the Jellyfin server `server`
    /// at `jellyfin`, with the key `test-key` and the mount `/mnt/media`, and whose holder holds
    /// a client for it.
    async fn app_on_server(store: &Store, jellyfin: &Loopback, server: &str) -> AppState {
        let app = app_with(store, jellyfin).await;
        let mut record = crate::settings::Settings::default();
        // The test app's own provider token and TMDB key, so a move builds no other client.
        record.debrid.provider = Some("torbox".into());
        record.debrid.token = Some("tb".into());
        record.tmdb.api_key = Some("k".into());
        record.jellyfin.url = Some(jellyfin.base.clone());
        record.jellyfin.api_key = Some("test-key".into());
        record.jellyfin.rclone_mount_path = Some("/mnt/media".into());
        record.identity.jellyfin_server = Some(server.into());
        crate::settings::save(store, &record).await.unwrap();
        app
    }

    /// The Jellyfin client `app`'s holder holds.
    fn app_client(app: &AppState) -> Arc<JellyfinClient> {
        app.jellyfin_client.get().expect("a Jellyfin client")
    }

    /// User `id`, named `name`, linked to `account` under the Jellyfin user name `name` lowercased,
    /// with a password, put in `store`.
    async fn linked(store: &Store, id: &str, name: &str, account: &str) -> UserRecord {
        let mut u = user(id, Some(account));
        u.name = name.into();
        u.jellyfin_username = Some(name.to_lowercase());
        u.password_hash = Some("$argon2id$hash".into());
        u.tracking_since = Some(10);
        store.put_user(u.clone()).await.unwrap();
        u
    }

    /// Store `marks` (tmdb id, played, position, time) as `user`'s, read from the server `from`.
    async fn marks_from(
        store: &Store,
        user: &str,
        from: Option<&str>,
        marks: &[(u64, bool, u64, Option<u64>)],
    ) {
        let updates = marks
            .iter()
            .map(|&(tmdb, played, position_secs, at)| WatchUpdate {
                media_type: MediaType::Movie,
                tmdb_id: tmdb,
                item: ItemWatch {
                    season: 0,
                    episode: 0,
                    played,
                    position_secs,
                    last_played_at: at,
                },
            })
            .collect();
        store
            .merge_reading(user.into(), from.map(str::to_string), updates)
            .await
            .unwrap();
    }

    /// `user`'s stored state of movie `tmdb`: (played, position, time, unwritten).
    async fn stored(
        store: &Store,
        user: &str,
        tmdb: u64,
    ) -> Option<(bool, u64, Option<u64>, bool)> {
        let w = store.get_watch(user.into(), MediaType::Movie, tmdb).await?;
        let i = w.item(0, 0)?;
        Some((
            i.played,
            i.position_secs,
            i.last_played_at,
            w.is_unwritten(0, 0),
        ))
    }

    /// Rules 39 and 40: for each item the new server holds, a stored played mark is written with
    /// its date and a stored resume position is written, and the item is no longer unwritten. A
    /// title the server does not hold has nothing sent and stays unwritten, and it is written by
    /// the first run after the server reports it.
    #[tokio::test]
    async fn write_outstanding_writes_each_mark_the_new_server_holds_and_keeps_the_rest() {
        let store = Store::in_memory();
        let (server, fake) = new_server(
            SAM_B,
            "sam",
            vec![on_server(1, false, 0, None), on_server(2, false, 0, None)],
        )
        .await;
        let app = app_on_server(&store, &server, SRV_B).await;
        linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(
            &store,
            "u1",
            Some(SRV_A),
            &[
                (1, true, 0, Some(1_794_000_000)),
                (2, false, 600, Some(700)),
                (3, true, 0, Some(800)),
            ],
        )
        .await;
        let jellyfin = app_client(&app);
        let run = |now| sync_all(&store, &jellyfin, &app.jellyfin_gate, now);

        assert_eq!(run(5000).await.written, 2);

        assert_eq!(
            not_gets(&server),
            [
                (
                    write_line(1, SAM_B),
                    serde_json::json!({"Played": true, "LastPlayedDate": "2026-11-06T21:20:00Z"})
                ),
                (
                    write_line(2, SAM_B),
                    serde_json::json!({
                        "PlaybackPositionTicks": 6_000_000_000_i64,
                        "LastPlayedDate": "1970-01-01T00:11:40Z"
                    })
                ),
            ]
        );
        assert_eq!(
            stored(&store, "u1", 1).await,
            Some((true, 0, Some(1_794_000_000), false))
        );
        assert_eq!(
            stored(&store, "u1", 2).await,
            Some((false, 600, Some(700), false))
        );
        assert_eq!(
            stored(&store, "u1", 3).await,
            Some((true, 0, Some(800), true))
        );

        // The server comes to hold film 3: the next run writes it, and nothing else.
        fake.lock()
            .unwrap()
            .items
            .get_mut(SAM_B)
            .unwrap()
            .push(on_server(3, false, 0, None));
        assert_eq!(run(6000).await.written, 1);
        assert_eq!(not_gets(&server).len(), 3);
        assert_eq!(not_gets(&server)[2].0, write_line(3, SAM_B));
        assert_eq!(
            stored(&store, "u1", 3).await,
            Some((true, 0, Some(800), false))
        );
        assert_eq!(run(7000).await.written, 0);
        assert_eq!(not_gets(&server).len(), 3, "nothing is written twice");
    }

    /// Rule 41, the trap: the new server reports a film unplayed while its stored mark is still to
    /// be written, and the mark stays. Once written, the user marking it unplayed there clears it.
    #[tokio::test]
    async fn an_unplayed_report_clears_a_stored_mark_only_once_it_is_written() {
        let store = Store::in_memory();
        let (server, fake) = new_server(SAM_B, "sam", vec![on_server(1, false, 0, None)]).await;
        let app = app_on_server(&store, &server, SRV_B).await;
        let sam = linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(&store, "u1", Some(SRV_A), &[(1, true, 0, Some(500))]).await;

        sync_user(&store, &client(&server), &sam, 5000)
            .await
            .unwrap();
        assert_eq!(
            stored(&store, "u1", 1).await,
            Some((true, 0, Some(500), true))
        );

        let written = sync_all(&store, &app_client(&app), &app.jellyfin_gate, 5000).await;
        assert_eq!(written.written, 1);
        sync_user(&store, &client(&server), &sam, 5100)
            .await
            .unwrap();
        assert_eq!(
            stored(&store, "u1", 1).await,
            Some((true, 0, Some(500), false))
        );

        fake.lock().unwrap().items.get_mut(SAM_B).unwrap()[0] = on_server(1, false, 0, None);
        sync_user(&store, &client(&server), &sam, 5200)
            .await
            .unwrap();
        assert_eq!(
            stored(&store, "u1", 1).await,
            None,
            "the user marked it unplayed there"
        );
    }

    /// Rule 42: where the new server already has state for an item, a played mark there is kept
    /// though the store has none, a stored played mark is written though the server has none, and
    /// of two resume positions the later one wins on both sides. Nothing is ever marked unplayed.
    #[tokio::test]
    async fn where_the_new_server_has_state_no_played_mark_is_undone_and_the_later_position_wins() {
        let store = Store::in_memory();
        let (server, fake) = new_server(
            SAM_B,
            "sam",
            vec![
                on_server(1, true, 0, Some(300)),
                on_server(2, false, 0, None),
                on_server(3, false, 1200, Some(900)),
                on_server(4, false, 600, Some(100)),
                on_server(5, false, 900, Some(400)),
            ],
        )
        .await;
        let app = app_on_server(&store, &server, SRV_B).await;
        let sam = linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(
            &store,
            "u1",
            Some(SRV_A),
            &[
                (2, true, 0, Some(400)),
                (3, false, 600, Some(100)),
                (4, false, 1200, Some(900)),
                (5, true, 0, Some(300)),
            ],
        )
        .await;

        sync_all(&store, &app_client(&app), &app.jellyfin_gate, 5000).await;
        sync_user(&store, &client(&server), &sam, 5100)
            .await
            .unwrap();

        assert_eq!(
            stored(&store, "u1", 1).await,
            Some((true, 0, Some(300), false)),
            "the server's mark is kept"
        );
        assert_eq!(
            stored(&store, "u1", 2).await,
            Some((true, 0, Some(400), false))
        );
        assert_eq!(
            stored(&store, "u1", 3).await,
            Some((false, 1200, Some(900), false)),
            "the server's later position"
        );
        // The store's later position, written with its time, so the next reading keeps both.
        assert_eq!(
            stored(&store, "u1", 4).await,
            Some((false, 1200, Some(900), false)),
            "the store's later position"
        );
        assert_eq!(
            stored(&store, "u1", 5).await,
            Some((true, 900, Some(400), false)),
            "played, at the later position"
        );
        let data = |tmdb: u64| {
            let fake = fake.lock().unwrap();
            let i = fake.items[SAM_B]
                .iter()
                .find(|i| i["Id"] == item_id(tmdb).as_str())
                .unwrap()
                .clone();
            (
                i["UserData"]["Played"].clone(),
                i["UserData"]["PlaybackPositionTicks"].as_i64(),
            )
        };
        assert_eq!(data(1), (serde_json::json!(true), Some(0)));
        assert_eq!(data(2), (serde_json::json!(true), Some(0)));
        assert_eq!(data(3), (serde_json::json!(false), Some(12_000_000_000)));
        assert_eq!(data(4), (serde_json::json!(false), Some(12_000_000_000)));
        assert_eq!(data(5), (serde_json::json!(true), Some(9_000_000_000)));
        let sent = not_gets(&server);
        assert!(
            sent.iter().all(|(_, body)| body["Played"] != false),
            "{sent:?}"
        );
        assert!(
            !sent
                .iter()
                .any(|(line, _)| line.contains(&item_id(1)) || line.contains(&item_id(3))),
            "{sent:?}"
        );
    }

    /// Rule 43 and decision 6: a write that fails leaves the item unwritten and the stored state as
    /// it was, and the next run tries it again. No line the service logs about it holds the key,
    /// the server's address or the server's id.
    #[tokio::test]
    async fn a_write_that_fails_changes_nothing_and_is_tried_again_at_the_next_run() {
        let store = Store::in_memory();
        let (server, fake) = new_server(SAM_B, "sam", vec![on_server(1, false, 0, None)]).await;
        let app = app_on_server(&store, &server, SRV_B).await;
        let sam = linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(&store, "u1", Some(SRV_A), &[(1, true, 0, Some(500))]).await;
        sync_user(&store, &client(&server), &sam, 5000)
            .await
            .unwrap();
        let before = store.all_watch().await;
        fake.lock().unwrap().write_status = Some(500);

        let jellyfin = app_client(&app);
        let (written, logs) = crate::test_log::capture_async(
            tracing::Level::TRACE,
            sync_all(&store, &jellyfin, &app.jellyfin_gate, 5000),
        )
        .await;

        assert_eq!(written.written, 0);
        assert_eq!(store.all_watch().await, before);
        assert_eq!(not_gets(&server).len(), 1);
        let ours: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains(" debridmoviemapper::"))
            .collect();
        assert!(
            ours.iter().any(|l| l.contains("WARN")),
            "the failure is logged: {ours:#?}"
        );
        let address = server.base.trim_start_matches("http://");
        for line in &ours {
            for secret in ["test-key", address, SRV_B, SRV_A] {
                assert!(!line.contains(secret), "{line}");
            }
        }

        fake.lock().unwrap().write_status = None;
        let again = sync_all(&store, &jellyfin, &app.jellyfin_gate, 6000).await;
        assert_eq!(again.written, 1);
        assert_eq!(
            stored(&store, "u1", 1).await,
            Some((true, 0, Some(500), false))
        );
    }

    /// Decision 3: a deployment that never moves and never links a user anew sends Jellyfin
    /// nothing but GET requests. Its users' stored marks, from before the server was recorded,
    /// count as in step with the server the record names: the first sync records it and nothing
    /// is unwritten, over two whole runs of the Jellyfin job.
    #[tokio::test]
    async fn a_deployment_that_never_moves_sends_jellyfin_only_get_requests() {
        let store = Store::in_memory();
        let (server, _) = new_server(
            SAM_B,
            "sam",
            vec![
                on_server(1, true, 0, Some(500)),
                on_server(2, false, 0, None),
                on_server(3, false, 600, Some(700)),
            ],
        )
        .await;
        let app = app_on_server(&store, &server, SRV_A).await;
        linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(
            &store,
            "u1",
            None,
            &[
                (1, true, 0, Some(500)),
                (2, true, 0, Some(600)),
                (4, true, 0, None),
            ],
        )
        .await;

        let last_full_read = std::sync::atomic::AtomicU64::new(0);
        crate::scheduler::jellyfin_job(&app, &last_full_read, 5000).await;
        crate::scheduler::jellyfin_job(&app, &last_full_read, 5400).await;

        let methods: std::collections::BTreeSet<String> = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.split(' ').next().unwrap_or_default().to_string())
            .collect();
        assert_eq!(methods, ["GET".to_string()].into());
        assert!(server.requests.lock().unwrap().len() >= 4, "both runs read");
        for (user, _, _, w) in store.all_watch().await {
            assert_eq!(
                (user.as_str(), w.server.as_deref(), w.unwritten.len()),
                ("u1", Some(SRV_A), 0)
            );
        }
    }

    /// Decision 9: while a switch to another server waits, a sync run stops at its next user and
    /// before its next item's writes: the reading in hand is stored, nothing is written from it,
    /// and the next user is not read.
    #[tokio::test]
    async fn a_run_stops_at_its_next_user_while_a_switch_waits() {
        let store = Store::in_memory();
        let (go, released) = tokio::sync::watch::channel(false);
        let fake = Arc::new(Mutex::new(Fake {
            accounts: vec![(SAM_B.into(), "sam".into()), (KIM_B.into(), "kim".into())],
            items: [
                (SAM_B.to_string(), vec![on_server(1, false, 0, None)]),
                (KIM_B.to_string(), vec![on_server(1, false, 0, None)]),
            ]
            .into(),
            hold: Some((format!("userId={SAM_B}"), released)),
            ..Fake::default()
        }));
        let server = fake_server(fake.clone()).await;
        let app = app_on_server(&store, &server, SRV_B).await;
        linked(&store, "u1", "Sam", SAM_B).await;
        linked(&store, "u2", "Kim", KIM_B).await;
        for u in ["u1", "u2"] {
            marks_from(&store, u, Some(SRV_A), &[(1, true, 0, Some(500))]).await;
            // Both users' marks are to be written to server B.
            marks_from(&store, u, Some(SRV_B), &[]).await;
        }
        let asked = |account: &str| {
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.contains(&format!("userId={account}")))
                .count()
        };

        let gate = &app.jellyfin_gate;
        let jellyfin = client(&server);
        let mut sync = Box::pin(async {
            // As the Jellyfin job holds the gate around its sync.
            let _run = gate.run().await;
            sync_all(&store, &jellyfin, gate, 5000).await
        });
        let held = tokio::time::timeout(std::time::Duration::from_millis(300), &mut sync).await;
        assert!(held.is_err(), "the run waits on Sam's read");
        let switch = gate.switch(std::time::Duration::from_secs(30));
        let (outcome, switched) = tokio::join!(
            async {
                while !gate.switch_waiting() {
                    tokio::task::yield_now().await;
                }
                go.send_replace(true);
                sync.await
            },
            switch
        );
        assert!(switched.is_some());
        assert_eq!(asked(KIM_B), 0, "Kim is not read once the switch waits");
        assert_eq!(
            (outcome.synced, outcome.skipped, outcome.written),
            (1, 1, 0)
        );
        assert!(not_gets(&server).is_empty(), "nothing is written");
        for user in ["u1", "u2"] {
            assert_eq!(
                stored(&store, user, 1).await,
                Some((true, 0, Some(500), true)),
                "{user}"
            );
        }
    }

    /// How many times `server` was asked for the first page of `account`'s items.
    fn listings(server: &Loopback, account: &str) -> usize {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains(&format!("userId={account}")) && r.contains("startIndex=0"))
            .count()
    }

    /// Sam, linked to `SAM_B`, holding played films `films` read from server A, which `server`
    /// (whose id is `SRV_B`, the one the record names) holds unplayed.
    async fn sam_with_films(films: &[u64]) -> (Store, Loopback, Arc<Mutex<Fake>>, AppState) {
        let store = Store::in_memory();
        let (server, fake) = new_server(
            SAM_B,
            "sam",
            films
                .iter()
                .map(|&f| on_server(f, false, 0, None))
                .collect(),
        )
        .await;
        let app = app_on_server(&store, &server, SRV_B).await;
        linked(&store, "u1", "Sam", SAM_B).await;
        let marks: Vec<_> = films.iter().map(|&f| (f, true, 0, Some(500 + f))).collect();
        marks_from(&store, "u1", Some(SRV_A), &marks).await;
        (store, server, fake, app)
    }

    /// Finding 1 of the review: an answer of 4xx other than 401, 403, 408 and 429 is about its
    /// item. That item stays unwritten with its stored state as it was, the run goes on with the
    /// next, and the next run tries it again.
    #[tokio::test]
    async fn a_write_refused_for_its_item_skips_that_item_and_the_run_goes_on() {
        let (store, server, fake, app) = sam_with_films(&[1, 2, 3, 4, 5]).await;
        fake.lock().unwrap().refuse = [(item_id(2), 404), (item_id(4), 400)].into();
        let jellyfin = app_client(&app);

        let first = sync_all(&store, &jellyfin, &app.jellyfin_gate, 5000).await;

        assert_eq!(first.written, 3);
        assert_eq!(not_gets(&server).len(), 5, "every item was tried");
        for film in [1, 3, 5] {
            assert_eq!(
                stored(&store, "u1", film).await,
                Some((true, 0, Some(500 + film), false))
            );
        }
        for film in [2, 4] {
            assert_eq!(
                stored(&store, "u1", film).await,
                Some((true, 0, Some(500 + film), true)),
                "film {film} is refused and stays as it was"
            );
        }

        fake.lock().unwrap().refuse.clear();
        let second = sync_all(&store, &jellyfin, &app.jellyfin_gate, 6000).await;
        assert_eq!(second.written, 2);
        for film in [2, 4] {
            assert_eq!(
                stored(&store, "u1", film).await,
                Some((true, 0, Some(500 + film), false))
            );
        }
    }

    /// Finding 1: a server that refuses every write, as one older than 10.9 does with a 404, gets
    /// `REFUSALS_THAT_END_A_RUN` (3) writes in a run, counted across its users, and one warning
    /// that names the version the writes need. Nothing is settled or cleared.
    #[tokio::test]
    async fn a_server_that_refuses_every_write_gets_three_writes_and_one_warning() {
        assert_eq!(REFUSALS_THAT_END_A_RUN, 3);
        let store = Store::in_memory();
        let fake = Arc::new(Mutex::new(Fake {
            accounts: vec![(SAM_B.into(), "sam".into()), (KIM_B.into(), "kim".into())],
            items: [
                (
                    SAM_B.to_string(),
                    vec![on_server(1, false, 0, None), on_server(2, false, 0, None)],
                ),
                (
                    KIM_B.to_string(),
                    (3..=5).map(|f| on_server(f, false, 0, None)).collect(),
                ),
            ]
            .into(),
            write_status: Some(404),
            ..Fake::default()
        }));
        let server = fake_server(fake).await;
        let app = app_on_server(&store, &server, SRV_B).await;
        let sam = linked(&store, "u1", "Sam", SAM_B).await;
        let kim = linked(&store, "u2", "Kim", KIM_B).await;
        marks_from(
            &store,
            "u1",
            Some(SRV_A),
            &[(1, true, 0, Some(5)), (2, true, 0, Some(6))],
        )
        .await;
        marks_from(
            &store,
            "u2",
            Some(SRV_A),
            &[
                (3, true, 0, Some(7)),
                (4, true, 0, Some(8)),
                (5, true, 0, Some(9)),
            ],
        )
        .await;
        for u in [&sam, &kim] {
            sync_user(&store, &client(&server), u, 5000).await.unwrap();
        }
        let before = store.all_watch().await;
        let jellyfin = app_client(&app);

        let (outcome, logs) = crate::test_log::capture_async(
            tracing::Level::DEBUG,
            sync_all(&store, &jellyfin, &app.jellyfin_gate, 5100),
        )
        .await;

        assert_eq!(outcome.written, 0);
        assert_eq!(not_gets(&server).len(), 3);
        assert_eq!(store.all_watch().await, before);
        let warnings: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains(" debridmoviemapper::") && l.contains("WARN"))
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(warnings[0].contains("10.9"), "{}", warnings[0]);
    }

    /// Finding 1: a write refused for the server rather than the item (a 401 here), and a write
    /// that gets no answer, end the run at that write, with nothing settled.
    #[tokio::test]
    async fn a_write_refused_for_the_server_or_unanswered_ends_the_run_at_once() {
        for unanswered in [false, true] {
            let (store, server, fake, app) = sam_with_films(&[1, 2, 3]).await;
            if unanswered {
                fake.lock().unwrap().drop_writes = true;
            } else {
                fake.lock().unwrap().write_status = Some(401);
            }
            let run = sync_all(&store, &app_client(&app), &app.jellyfin_gate, 5000).await;
            assert_eq!(run.written, 0, "{unanswered}");
            assert_eq!(not_gets(&server).len(), 1, "{unanswered}");
            for film in [1, 2, 3] {
                assert_eq!(
                    stored(&store, "u1", film).await,
                    Some((true, 0, Some(500 + film), true)),
                    "{unanswered}"
                );
            }
        }
    }

    /// Finding 7: a link an admin changes while a write is in flight ends that user's writing in
    /// the run. No further write goes to the account they were unlinked from, and the write in
    /// flight is not settled, since the link no longer stands.
    #[tokio::test]
    async fn a_link_changed_while_a_write_is_in_flight_ends_that_users_writing() {
        let (go, released) = tokio::sync::watch::channel(false);
        let (store, server, fake, app) = sam_with_films(&[1, 2]).await;
        fake.lock().unwrap().hold = Some((format!("POST /UserItems/{}/", item_id(1)), released));
        let jellyfin = app_client(&app);
        let run = {
            let (store, jellyfin, gate) =
                (store.clone(), jellyfin.clone(), app.jellyfin_gate.clone());
            tokio::spawn(async move { sync_all(&store, &jellyfin, &gate, 5000).await })
        };
        until("the first write is sent", || !not_gets(&server).is_empty()).await;
        let mut moved = store.get_user("u1".into()).await.unwrap();
        moved.jellyfin_user_id = Some("5a5b0000000000000000000000000009".into());
        store.put_user(moved).await.unwrap();
        go.send_replace(true);
        let outcome = run.await.unwrap();

        assert_eq!(not_gets(&server).len(), 1, "no second write");
        assert_eq!(outcome.written, 1, "the write in flight was made");
        for film in [1, 2] {
            assert_eq!(
                stored(&store, "u1", film).await,
                Some((true, 0, Some(500 + film), true)),
                "film {film}"
            );
        }
    }

    /// Finding 2: the writing sends no read of its own. A user whose only unwritten mark is for a
    /// title the server does not hold has their listing read once in each whole run of the job, by
    /// the sync, and the server gets no write.
    #[tokio::test]
    async fn the_writing_reads_nothing_of_its_own_over_whole_runs_of_the_job() {
        let store = Store::in_memory();
        let (server, _) = new_server(SAM_B, "sam", vec![on_server(1, false, 0, None)]).await;
        let app = app_on_server(&store, &server, SRV_B).await;
        linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(&store, "u1", Some(SRV_A), &[(3, true, 0, Some(800))]).await;
        let last_full_read = std::sync::atomic::AtomicU64::new(0);
        for (run, now) in [5000, 5400].into_iter().enumerate() {
            crate::scheduler::jellyfin_job(&app, &last_full_read, now).await;
            assert_eq!(listings(&server, SAM_B), run + 1, "run {run}");
        }
        assert!(not_gets(&server).is_empty());
        assert_eq!(
            stored(&store, "u1", 3).await,
            Some((true, 0, Some(800), true))
        );
    }

    /// Finding 4: each write comes back as a webhook event, so a wake after a run that wrote reads
    /// in full whatever events arrived, and writes what the last run left. Once a run writes
    /// nothing, the back-off to an hourly read applies again.
    #[tokio::test]
    async fn a_wake_after_a_run_that_wrote_reads_in_full_whatever_events_arrived() {
        let films: Vec<u64> = (1..=WRITES_PER_RUN as u64 + 1).collect();
        let (_store, server, _, app) = sam_with_films(&films).await;
        let last_full_read = std::sync::atomic::AtomicU64::new(0);
        let wake = |now| crate::scheduler::jellyfin_job(&app, &last_full_read, now);

        wake(10_000).await;
        assert_eq!(
            (listings(&server, SAM_B), not_gets(&server).len()),
            (1, WRITES_PER_RUN)
        );
        app.jellyfin_events
            .store(10_000, std::sync::atomic::Ordering::SeqCst);
        wake(10_300).await;
        assert_eq!(
            (listings(&server, SAM_B), not_gets(&server).len()),
            (2, WRITES_PER_RUN + 1),
            "the wake after a run that wrote reads and writes"
        );
        wake(10_600).await;
        assert_eq!(
            listings(&server, SAM_B),
            3,
            "and again after a run that wrote one"
        );
        app.jellyfin_events
            .store(10_600, std::sync::atomic::Ordering::SeqCst);
        wake(10_900).await;
        assert_eq!(
            (listings(&server, SAM_B), not_gets(&server).len()),
            (3, WRITES_PER_RUN + 1),
            "a run that wrote nothing is followed by a skipped wake"
        );
    }

    /// Decision 3 with a record that names no server: two runs of the job and an applied webhook
    /// event send Jellyfin nothing but GET requests, and note no mark as unwritten.
    #[tokio::test]
    async fn a_deployment_with_no_server_recorded_sends_jellyfin_only_get_requests() {
        let store = Store::in_memory();
        let (server, _) = new_server(
            SAM_B,
            "sam",
            vec![
                on_server(1, true, 0, Some(500)),
                on_server(2, false, 0, None),
            ],
        )
        .await;
        let app = app_on_server(&store, &server, SRV_A).await;
        let mut record = crate::settings::load(&store).await.unwrap().unwrap();
        record.identity.jellyfin_server = None;
        crate::settings::save(&store, &record).await.unwrap();
        linked(&store, "u1", "Sam", SAM_B).await;
        marks_from(
            &store,
            "u1",
            None,
            &[(1, true, 0, Some(500)), (2, true, 0, Some(600))],
        )
        .await;

        let last_full_read = std::sync::atomic::AtomicU64::new(0);
        crate::scheduler::jellyfin_job(&app, &last_full_read, 5000).await;
        crate::scheduler::jellyfin_job(&app, &last_full_read, 5400).await;
        assert!(apply_event(&app, SAM_B, &item_id(1), 5500).await.unwrap());

        let requests = server.requests.lock().unwrap().clone();
        assert!(requests.len() >= 5, "both runs and the event read");
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:#?}"
        );
        for (_, _, _, w) in store.all_watch().await {
            assert_eq!((w.server.as_deref(), w.unwritten.len()), (None, 0));
        }
    }

    // The move itself.

    /// An app on server A (`old`, whose id is `SRV_A`) after setup, with Sam linked to A's `sam`
    /// and Pat to A's `pat`, each holding a played film, and Lee, with no link, holding one too.
    async fn on_server_a(store: &Store, old: &Loopback) -> AppState {
        let app = app_on_server(store, old, SRV_A).await;
        linked(store, "u1", "Sam", "a0000000000000000000000000000001").await;
        linked(store, "u2", "Pat", "a0000000000000000000000000000002").await;
        let mut lee = user("u3", None);
        lee.name = "Lee".into();
        lee.password_hash = Some("$argon2id$hash".into());
        store.put_user(lee).await.unwrap();
        for u in ["u1", "u2", "u3"] {
            marks_from(store, u, Some(SRV_A), &[(1, true, 0, Some(500))]).await;
        }
        app
    }

    /// Server B's Jellyfin values in the settings record, at `new`.
    fn values_of(new: &Loopback) -> crate::settings::JellyfinSettings {
        crate::settings::JellyfinSettings {
            url: Some(new.base.clone()),
            api_key: Some("key-b".into()),
            rclone_mount_path: Some("/mnt/media".into()),
        }
    }

    fn accounts_b() -> Vec<crate::jellyfin_client::JellyfinUser> {
        vec![crate::jellyfin_client::JellyfinUser {
            id: SAM_B.into(),
            name: "Sam".into(),
        }]
    }

    /// What the store and the service hold, for a check that a move changed nothing.
    async fn as_it_is(app: &AppState) -> (String, String, String) {
        (
            format!(
                "{:?}",
                app.store.raw_ui_setting_row(crate::settings::SETTINGS_KEY)
            ),
            format!("{:?}", app.store.all_users().await),
            format!("{:?}", app.store.all_watch().await),
        )
    }

    /// Rules 37 and 39: a confirmed move links each user again by name, notes every stored mark
    /// as still to be written to the new server, saves the record with the new values and id,
    /// and puts a client for the new server in place. Who was linked and who was not comes back.
    #[tokio::test]
    async fn a_move_links_users_again_notes_their_marks_and_switches_to_the_new_server() {
        let store = Store::in_memory();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![on_server(1, false, 0, None)]).await;
        let app = on_server_a(&store, &old).await;
        let held = app.jellyfin_client.get().unwrap();
        let changed = app.config.changed();

        let moved = move_to_server(&app, values_of(&new), SRV_B.into(), accounts_b(), 7000)
            .await
            .unwrap();

        let ServerMove::Moved(relinked) = moved else {
            panic!("a move")
        };
        assert_eq!(
            (relinked.linked, relinked.unlinked),
            (vec!["Sam".to_string()], vec!["Pat".to_string()])
        );
        let record = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(record.jellyfin, values_of(&new));
        assert_eq!(record.identity.jellyfin_server.as_deref(), Some(SRV_B));
        let sam = store.get_user("u1".into()).await.unwrap();
        assert_eq!(
            (sam.jellyfin_user_id.as_deref(), sam.tracking_since),
            (Some(SAM_B), Some(7000))
        );
        assert_eq!(
            store.get_user("u2".into()).await.unwrap().jellyfin_user_id,
            None
        );
        for (_, _, _, w) in store.all_watch().await {
            assert_eq!(
                (w.server.as_deref(), w.unwritten.clone()),
                (Some(SRV_B), vec![(0, 0)])
            );
        }
        let now_held = app.jellyfin_client.get().unwrap();
        assert!(!Arc::ptr_eq(&held, &now_held));
        assert!(changed.has_changed().unwrap(), "the configuration is set");
        now_held.users().await.unwrap();
        assert!(
            !new.requests.lock().unwrap().is_empty(),
            "the new client reaches the new server"
        );
        assert!(
            not_gets(&old).is_empty() && not_gets(&new).is_empty(),
            "the move sends nothing"
        );

        // The first run after it writes Sam's mark to the new server.
        let first = sync_all(&store, &now_held, &app.jellyfin_gate, 7100).await;
        assert_eq!(first.written, 1);
        assert_eq!(not_gets(&new)[0].0, write_line(1, SAM_B));
    }

    /// Rule 38 when the move is confirmed: an admin with no local password refuses it with the rule's
    /// sentence, and nothing changes. A record that already names the new server moves nothing:
    /// the values are saved, and no link and no mark changes.
    #[tokio::test]
    async fn a_move_is_refused_while_an_admin_has_no_password_and_the_same_server_moves_nothing() {
        let store = Store::in_memory();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![]).await;
        let app = on_server_a(&store, &old).await;
        let mut sam = store.get_user("u1".into()).await.unwrap();
        sam.role = crate::users::Role::Admin;
        sam.password_hash = None;
        store.put_user(sam).await.unwrap();
        let before = as_it_is(&app).await;
        let held = app.jellyfin_client.get().unwrap();

        let refused = move_to_server(&app, values_of(&new), SRV_B.into(), accounts_b(), 7000)
            .await
            .unwrap();
        assert!(
            matches!(refused, ServerMove::Refused(s) if s == crate::settings::JELLYFIN_CHANGE_REFUSED)
        );
        assert_eq!(as_it_is(&app).await, before);
        assert!(Arc::ptr_eq(&held, &app.jellyfin_client.get().unwrap()));

        let same = move_to_server(
            &app,
            values_of(&new),
            SRV_A.to_uppercase(),
            accounts_b(),
            7000,
        )
        .await
        .unwrap();
        assert!(matches!(same, ServerMove::Saved));
        let after = as_it_is(&app).await;
        assert_eq!(
            (&after.1, &after.2),
            (&before.1, &before.2),
            "no link and no mark changed"
        );
        assert_eq!(
            crate::settings::load(&store)
                .await
                .unwrap()
                .unwrap()
                .jellyfin,
            values_of(&new)
        );
    }

    /// Decision 9: while a run holds the Jellyfin gate past the bound, the move gives up with
    /// nothing changed.
    #[tokio::test(start_paused = true)]
    async fn a_move_gives_up_after_the_bound_and_changes_nothing() {
        let store = Store::in_memory();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![]).await;
        let app = on_server_a(&store, &old).await;
        let before = as_it_is(&app).await;
        let held = app.jellyfin_client.get().unwrap();
        let run = app.jellyfin_gate.run().await;

        let started = tokio::time::Instant::now();
        let e = move_to_server(&app, values_of(&new), SRV_B.into(), accounts_b(), 7000)
            .await
            .expect_err("busy");
        assert!(matches!(e, AppError::LibraryBusy), "{e}");
        assert!(started.elapsed() >= SWITCH_BOUND);
        assert_eq!(as_it_is(&app).await, before);
        assert!(Arc::ptr_eq(&held, &app.jellyfin_client.get().unwrap()));
        drop(run);
    }

    /// Asserts that the move to server B was made whole: the record names B, Sam is linked to
    /// B's account, his mark is noted for B, and the holder's client is not `old`.
    async fn moved_whole(app: &AppState, old: &Arc<JellyfinClient>) {
        let record = crate::settings::load(&app.store).await.unwrap().unwrap();
        assert_eq!(record.identity.jellyfin_server.as_deref(), Some(SRV_B));
        let sam = app.store.get_user("u1".into()).await.unwrap();
        assert_eq!(sam.jellyfin_user_id.as_deref(), Some(SAM_B));
        assert_eq!(
            stored(&app.store, "u1", 1).await,
            Some((true, 0, Some(500), true))
        );
        assert!(!Arc::ptr_eq(old, &app.jellyfin_client.get().unwrap()));
    }

    /// Wait up to ten seconds until `done` holds.
    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} within ten seconds"));
    }

    /// Decision 2: a caller dropped while the move waits for the gate does not cut it short; once
    /// the run in flight ends the move is made whole.
    #[tokio::test]
    async fn a_caller_dropped_while_its_move_waits_leaves_the_move_whole() {
        let store = Store::in_memory();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![]).await;
        let app = on_server_a(&store, &old).await;
        let held = app.jellyfin_client.get().unwrap();
        let run = app.jellyfin_gate.run().await;
        let caller = {
            let (app, values) = (app.clone(), values_of(&new));
            tokio::spawn(async move {
                move_to_server(&app, values, SRV_B.into(), accounts_b(), 7000).await
            })
        };
        until("the move waits for the gate", || {
            app.jellyfin_gate.switch_waiting()
        })
        .await;
        caller.abort();
        let _ = caller.await;
        drop(run);
        until("the move is made", || {
            app.jellyfin_client
                .get()
                .is_some_and(|c| !Arc::ptr_eq(&c, &held))
        })
        .await;
        moved_whole(&app, &held).await;
    }

    /// Decision 2: a caller dropped while the move's transaction commits leaves no half-made move:
    /// it goes on in its own task once the commit ends. A transaction that fails changes nothing.
    #[tokio::test]
    async fn a_move_dropped_or_failing_while_it_commits_is_whole_or_not_made() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![]).await;
        let app = on_server_a(&store, &old).await;
        let held = app.jellyfin_client.get().unwrap();
        let before = as_it_is(&app).await;
        let config = app.config.get();

        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(0, per_commit);
        assert!(
            move_to_server(&app, values_of(&new), SRV_B.into(), accounts_b(), 7000)
                .await
                .is_err()
        );
        switch.disarm();
        assert!(Arc::ptr_eq(&held, &app.jellyfin_client.get().unwrap()));
        assert!(Arc::ptr_eq(&config, &app.config.get()));
        let reopened = switch.reopen();
        let app_reopened = AppState {
            store: reopened.clone(),
            ..app.clone()
        };
        assert_eq!(as_it_is(&app_reopened).await, before);

        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let app = on_server_a(&store, &old).await;
        let held = app.jellyfin_client.get().unwrap();
        switch.hold_commits();
        let caller = {
            let (app, values) = (app.clone(), values_of(&new));
            tokio::spawn(async move {
                move_to_server(&app, values, SRV_B.into(), accounts_b(), 7000).await
            })
        };
        until("the move's transaction is committing", || {
            switch.commit_held()
        })
        .await;
        caller.abort();
        let _ = caller.await;
        switch.release_commits();
        until("the move is made", || {
            app.jellyfin_client
                .get()
                .is_some_and(|c| !Arc::ptr_eq(&c, &held))
        })
        .await;
        moved_whole(&app, &held).await;
    }

    /// Decision 9: a sync run in flight when the move is confirmed holds the gate, so the move
    /// waits for it; the run finishes the user in hand, stops before the next, and nothing it read
    /// from the old server is written after the switch. The old server gets no write.
    #[tokio::test]
    async fn a_sync_in_flight_ends_before_the_switch_and_writes_nothing_after_it() {
        let store = Store::in_memory();
        let (go, released) = tokio::sync::watch::channel(false);
        let old_fake = Arc::new(Mutex::new(Fake {
            accounts: vec![],
            items: [
                (
                    "a0000000000000000000000000000001".to_string(),
                    vec![
                        on_server(1, true, 0, Some(500)),
                        on_server(2, true, 0, Some(900)),
                    ],
                ),
                (
                    "a0000000000000000000000000000002".to_string(),
                    vec![on_server(3, true, 0, Some(900))],
                ),
            ]
            .into(),
            hold: Some(("userId=a0000000000000000000000000000001".into(), released)),
            ..Fake::default()
        }));
        let old = fake_server(old_fake).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![on_server(1, false, 0, None)]).await;
        let app = on_server_a(&store, &old).await;

        let job = {
            let app = app.clone();
            tokio::spawn(async move {
                let last_full_read = std::sync::atomic::AtomicU64::new(0);
                crate::scheduler::jellyfin_job(&app, &last_full_read, 6000).await;
            })
        };
        until("the sync reads Sam", || {
            !old.requests.lock().unwrap().is_empty()
        })
        .await;
        let mover = {
            let (app, values) = (app.clone(), values_of(&new));
            tokio::spawn(async move {
                move_to_server(&app, values, SRV_B.into(), accounts_b(), 7000).await
            })
        };
        until("the move waits", || app.jellyfin_gate.switch_waiting()).await;
        go.send_replace(true);
        let moved = mover.await.unwrap().unwrap();
        assert!(matches!(moved, ServerMove::Moved(_)));
        job.await.unwrap();

        let asked_pat = old
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains("userId=a0000000000000000000000000000002"))
            .count();
        assert_eq!(asked_pat, 0, "the run stopped before Pat");
        assert!(not_gets(&old).is_empty(), "the old server gets no write");
        // Sam's reading from A was stored before the switch, and is noted for B with the rest.
        assert_eq!(
            stored(&store, "u1", 2).await,
            Some((true, 0, Some(900), true))
        );
        assert_eq!(
            stored(&store, "u2", 3).await,
            None,
            "nothing of Pat's was read"
        );
        for (_, _, _, w) in store.all_watch().await {
            assert_eq!(w.server.as_deref(), Some(SRV_B));
        }
    }

    /// A third server, and Sam's account on it.
    const SRV_C: &str = "cccc0000cccc0000cccc0000cccc0000";
    const SAM_C: &str = "5a5c0000000000000000000000000001";

    /// Finding 2: the reading and the writes made from it are under one hold of the Jellyfin gate.
    /// A move that waits while a run writes gets the gate after the item in hand: the run sends
    /// no further write, and nothing is written through the new server's client from the old
    /// server's reading.
    #[tokio::test]
    async fn a_move_that_waits_while_a_run_writes_gets_the_gate_after_the_item_in_hand() {
        let (go, released) = tokio::sync::watch::channel(false);
        let (store, old, fake, app) = sam_with_films(&[1, 2]).await;
        fake.lock().unwrap().hold = Some((format!("POST /UserItems/{}/", item_id(1)), released));
        let (new, _) = new_server(
            SAM_C,
            "Sam",
            vec![on_server(1, false, 0, None), on_server(2, false, 0, None)],
        )
        .await;
        let job = {
            let app = app.clone();
            tokio::spawn(async move {
                let last_full_read = std::sync::atomic::AtomicU64::new(0);
                crate::scheduler::jellyfin_job(&app, &last_full_read, 6000).await;
            })
        };
        until("the first write is sent", || !not_gets(&old).is_empty()).await;
        let mover = {
            let (app, values) = (app.clone(), values_of(&new));
            let accounts = vec![crate::jellyfin_client::JellyfinUser {
                id: SAM_C.into(),
                name: "Sam".into(),
            }];
            tokio::spawn(
                async move { move_to_server(&app, values, SRV_C.into(), accounts, 7000).await },
            )
        };
        until("the move waits", || app.jellyfin_gate.switch_waiting()).await;
        go.send_replace(true);
        assert!(matches!(
            mover.await.unwrap().unwrap(),
            ServerMove::Moved(_)
        ));
        job.await.unwrap();

        assert_eq!(
            not_gets(&old).len(),
            1,
            "the run stopped after the item in hand"
        );
        assert!(not_gets(&new).is_empty(), "nothing through the new client");
        for film in [1, 2] {
            let w = store
                .get_watch("u1".into(), MediaType::Movie, film)
                .await
                .unwrap();
            assert_eq!(
                (w.server.as_deref(), w.is_unwritten(0, 0)),
                (Some(SRV_C), true),
                "film {film} waits for the new server"
            );
        }
    }

    /// Finding 5: after a move, the job's next wake reads the new server in full, whatever its
    /// memory of the old server's last full read and events says.
    #[tokio::test]
    async fn after_a_move_the_next_wake_reads_the_new_server() {
        let store = Store::in_memory();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![on_server(1, false, 0, None)]).await;
        let app = on_server_a(&store, &old).await;
        let last_full_read = std::sync::atomic::AtomicU64::new(0);
        crate::scheduler::jellyfin_job(&app, &last_full_read, 10_000).await;
        assert_eq!(listings(&old, "a0000000000000000000000000000001"), 1);
        app.jellyfin_events
            .store(10_050, std::sync::atomic::Ordering::SeqCst);

        let moved = move_to_server(&app, values_of(&new), SRV_B.into(), accounts_b(), 10_060)
            .await
            .unwrap();
        assert!(matches!(moved, ServerMove::Moved(_)));
        crate::scheduler::jellyfin_job(&app, &last_full_read, 10_100).await;

        assert_eq!(listings(&new, SAM_B), 1, "the wake read the new server");
    }
}
