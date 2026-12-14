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
use crate::jellyfin_move::{write_outstanding, WriteRun};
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
pub(crate) type MappedItem = (MediaType, u64, (u32, u32));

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
/// stored with no time. A report of an item whose play a correction moved away gives no update
/// unless Jellyfin dates it later than the correction (`TitleWatch::moved_away_at`).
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
        let row = previous.get(&(media_type.clone(), tmdb_id));
        // Rule 26 of the re-match design: once a correction moved this item's play away, a report
        // of it counts only when Jellyfin dates it later than the correction. It is judged on the
        // date Jellyfin sent, before an undated report is timed below, since that time is the
        // sync's and always later.
        if let Some(cut_off) = row.and_then(|w| w.moved_away_at(season, episode)) {
            if item.last_played_at.is_none_or(|at| at <= cut_off) {
                continue;
            }
        }
        let stored = row.and_then(|w| {
            w.items
                .iter()
                .find(|i| i.season == season && i.episode == episode)
        });
        if !active && stored.is_none() {
            continue;
        }
        // An undated report of the state the store already holds is no news: it keeps the stored
        // time, an empty one included (a play an earlier build's setup imported from Trakt has
        // none). Timed at the sync, it would count as a play made now. A changed state takes
        // `undated`.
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
/// undated change against and finds each cut-off in. A title with no stored state is left out. A
/// read that fails is the error (`Store::try_watch_of_titles`): taken for no state, it would let
/// an old mark end a cut-off.
pub(crate) async fn stored_state_of(
    store: &Store,
    user_id: &str,
    items: &[JellyfinItem],
    mount_path: &str,
) -> Result<HashMap<(MediaType, u64), TitleWatch>, AppError> {
    let titles: HashSet<(MediaType, u64)> = items
        .iter()
        .flat_map(|i| titles_of_item(i, mount_path))
        .map(|(mt, id, _)| (mt, id))
        .collect();
    store
        .try_watch_of_titles(user_id.to_string(), titles.into_iter().collect())
        .await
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
/// unplayed report (rule 41). A record, or a stored watch state, that cannot be read fails it, and
/// it writes nothing.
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
    let previous = stored_state_of(store, &user.id, items, mount).await?;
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
pub(crate) async fn record_server(store: &Store) -> Result<Option<String>, AppError> {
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

/// Sync every user linked to a Jellyfin user: read their items, store the reading, then write to
/// the server what is still to be written from that same reading
/// ([`crate::jellyfin_move::write_outstanding`], rules 39 to 43), so the writing sends no read of
/// its own. A user whose read fails counts as failed,
/// keeps their stored state and gets no writing. While a switch to another server waits for the
/// gate `held` holds (decision 9), it stops at its next user, and the users it did not come to
/// count as skipped.
///
/// The writes go to the server the settings record names, read once at the start. `held` is the
/// caller's hold of a gate for reading, which lasts the whole call, so a caller with no hold does
/// not compile. It must be `AppState::jellyfin_gate`'s, so that server and `jellyfin`'s are one
/// until the run ends; the type does not tell that gate from the run gate, and the one caller,
/// the Jellyfin job, passes the Jellyfin gate's. A record that cannot be read, or one that names no
/// server, writes nothing.
pub async fn sync_all(
    store: &Store,
    jellyfin: &JellyfinClient,
    held: &crate::account_move::RunHold<'_>,
    now: u64,
) -> SyncOutcome {
    let gate = held.gate();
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
/// `held` is the caller's hold of `AppState::jellyfin_gate` for reading, as for [`sync_all`]: the
/// type takes a hold of either gate.
pub async fn sync_and_maintain_lists(
    store: &Store,
    jellyfin: &JellyfinClient,
    held: &crate::account_move::RunHold<'_>,
    now: u64,
) -> SyncOutcome {
    let outcome = sync_all(store, jellyfin, held, now).await;
    if let Err(e) = crate::watchlist::maintain_lists(store, now).await {
        warn!("Watchlist maintenance after the Jellyfin sync failed: {e}");
    }
    outcome
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::account_move::RunGate;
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

    pub(crate) fn user(id: &str, jellyfin: Option<&str>) -> UserRecord {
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

    pub(crate) fn client(server: &Loopback) -> JellyfinClient {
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

    /// Rule 21: each film of a set has a folder of its own in the tree, so a play of its file
    /// counts for that film.
    #[test]
    fn a_play_of_a_film_in_a_set_counts_for_that_film() {
        use crate::vfs::test_support::{bond_set, dir, QUANTUM, SKYFALL};
        use crate::vfs::{DebridVfs, EpisodeNames, SelectionMap, VfsNode};

        let vfs = DebridVfs::build_placed(
            vec![bond_set()],
            &SelectionMap::new(),
            EpisodeNames::Original,
        );
        for (tmdb_id, path) in [(37724, SKYFALL), (10764, QUANTUM)] {
            let name = path.rsplit('/').next().unwrap();
            let folder = dir(&vfs.root, "Movies")
                .iter()
                .find_map(|(folder, node)| match node {
                    VfsNode::Directory { children } if children.contains_key(name) => Some(folder),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no folder holds {name}"));
            let played = format!("/mnt/media/Movies/{folder}/{name}");
            assert_eq!(
                titles_by_path(JellyfinKind::Movie, &played, "/mnt/media"),
                Some(vec![(MediaType::Movie, tmdb_id, MOVIE_ITEM)]),
                "{played}"
            );
        }
    }

    /// Rule 14 of the re-match design: a file whose name gives S01E05 and which a person corrected
    /// to S01E06 is served under a name that gives S01E06, under original names too, so a play of
    /// it counts for S01E06.
    #[test]
    fn titles_by_path_reads_the_corrected_episode_from_the_served_name() {
        use crate::torrents::fixtures::{episode_file, show};
        use crate::torrents::Placed;
        use crate::vfs::test_support::{dir, torrent_of, GB};
        use crate::vfs::{DebridVfs, EpisodeNames, MediaMetadata, SelectionMap, ShownTorrent};

        const FILE: &str = "Breaking.Bad.S01/Breaking.Bad.S01E05.mkv";
        let torrent = ShownTorrent {
            info: torrent_of("t", "h_corrected", &[(FILE, GB)]),
            placed: Placed {
                titles: vec![show(1396, "Breaking Bad", "2008")],
                files: vec![episode_file(FILE, GB, 1396, &[(1, 6)])],
            },
            fallback: MediaMetadata {
                title: "Breaking Bad".into(),
                year: None,
                media_type: MediaType::Show,
                external_id: None,
            },
        };
        let vfs = DebridVfs::build_corrected(
            vec![torrent],
            &SelectionMap::new(),
            EpisodeNames::Original,
            &[("h_corrected".to_string(), FILE.to_string())].into(),
        );
        let season = "Shows/Breaking Bad [tmdbid-1396]/Season 01";
        let names: Vec<&String> = dir(&vfs.root, season).keys().collect();
        let [name] = names[..] else {
            panic!("one file is served in {season}, not {names:?}");
        };
        let played = format!("/mnt/media/{season}/{name}");
        assert_eq!(
            titles_by_path(JellyfinKind::Episode, &played, "/mnt/media"),
            Some(vec![(MediaType::Show, 1396, (1, 6))]),
            "{played}"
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

    /// An earlier build's setup imported a Trakt play with no time. Jellyfin reporting the same
    /// state with no date is no news: the item keeps its empty time, so it never counts as a play
    /// after an entry's `counts_from` or as the user just starting the title. A changed state is
    /// still timed at the sync.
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

    /// Rule 26 of the re-match design: a correction at 5000 moved the film's play away, and its
    /// row holds only the cut-off. A report of the film counts only when dated later: one dated
    /// 4000 is no news, and so is one with no date, which the reading would otherwise time at the
    /// sync, 9000. One dated 6000 is an update, and taking it ends the cut-off. A report of
    /// another item of a title with a cut-off counts as ever.
    #[test]
    fn a_report_of_an_item_a_correction_moved_away_counts_only_when_dated_later() {
        use crate::watch_state::MovedAway;
        let moved = TitleWatch {
            moved_away: vec![MovedAway {
                season: 0,
                episode: 0,
                at: 5000,
            }],
            ..Default::default()
        };
        let stored = HashMap::from([((MediaType::Movie, 45745), moved.clone())]);
        let reports = |r: JellyfinItem| updates_for(&[r], "/mnt/media", &stored, Some(9000));
        assert!(reports(movie_report(true, 0, Some(4000))).is_empty());
        assert!(reports(movie_report(true, 0, None)).is_empty());
        assert!(reports(movie_report(false, 1200, None)).is_empty());

        let later = reports(movie_report(true, 0, Some(6000)));
        assert_eq!(later.len(), 1);
        let reported = ItemWatch {
            season: 0,
            episode: 0,
            played: true,
            position_secs: 0,
            last_played_at: Some(6000),
        };
        assert_eq!(later[0].item, reported);
        let mut merged = moved;
        merged.take_report(later[0].item.clone());
        assert_eq!(merged.moved_away_at(0, 0), None);
        assert_eq!(merged.items, vec![reported]);

        let show = TitleWatch {
            moved_away: vec![MovedAway {
                season: 1,
                episode: 1,
                at: 5000,
            }],
            ..Default::default()
        };
        let stored = HashMap::from([((MediaType::Show, 1399), show)]);
        let mut other = item(JellyfinKind::Episode, None, Some(1399), Some(1), Some(2));
        other.played = true;
        other.last_played_at = Some(4000);
        let updates = updates_for(&[other], "/mnt/media", &stored, Some(9000));
        assert_eq!(updates.len(), 1);
        assert_eq!(
            (
                updates[0].item.season,
                updates[0].item.episode,
                updates[0].item.last_played_at
            ),
            (1, 2, Some(4000))
        );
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

    /// Rule 26 of the re-match design: a reading whose read of the stored watch state fails stores
    /// nothing, so Jellyfin's old mark of a film whose play a correction moved away does not end
    /// the cut-off and put the play back.
    #[tokio::test]
    async fn a_reading_whose_stored_state_cannot_be_read_puts_no_moved_play_back() {
        let store = Store::in_memory();
        let old = WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: 45745,
            item: ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(500),
            },
        };
        store.merge_watch("u1".into(), vec![old]).await.unwrap();
        store
            .move_plays(vec![crate::store::PlayMove {
                user_id: "u1".into(),
                from: (MediaType::Movie, 45745, (0, 0)),
                to: (MediaType::Movie, 206647, (0, 0)),
                at: 1000,
                server: None,
                linked: false,
            }])
            .await
            .unwrap();
        let jo = stored_user(&store, "u1", "jf1").await;
        let server = jellyfin_with(vec![movie_item("m1", 45745, 0, Some(500))], false).await;
        store.fail_watch_reads(1);
        let _ = sync_user(&store, &client(&server), &jo, 2000).await;
        let row = store
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .unwrap();
        assert_eq!(row.item(0, 0), None, "the old mark does not count");
        assert_eq!(row.moved_away_at(0, 0), Some(1000));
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

    /// C-M5 of the final review: with a server named in the settings record, a reading whose rows
    /// are all reckoned to that server already, and which changes none, opens no write
    /// transaction. It does not wait for another writer whose commit is under way, which a write
    /// transaction would, and it succeeds while every write fails, storing nothing. The first
    /// reading, which has something to store, does write.
    #[tokio::test]
    async fn a_reading_that_changes_nothing_opens_no_write_transaction() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut record = crate::settings::Settings::default();
        record.identity.jellyfin_server = Some("aaaa0000aaaa0000aaaa0000aaaa0000".into());
        crate::settings::save(&store, &record).await.unwrap();
        let jo = stored_user(&store, "u1", "jf1").await;
        let server = jellyfin_with(vec![movie_json(45745, true, 0)], false).await;
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        assert_eq!(
            sync_user(&store, &client(&server), &jo, 2000)
                .await
                .unwrap(),
            1,
            "the first reading stores the played film"
        );

        switch.hold_commits();
        let writer = {
            let store = store.clone();
            tokio::spawn(async move { store.set_upgrade_checked(&MediaType::Movie, 1, 1).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !switch.commit_held() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("another writer's commit is under way");
        let repeated = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            sync_user(&store, &client(&server), &jo, 2500),
        )
        .await;
        switch.release_commits();
        writer.await.unwrap().unwrap();
        assert_eq!(
            repeated
                .expect("the reading does not wait for the writer")
                .unwrap(),
            0
        );

        switch.arm_after(0, per_commit);
        let repeated = sync_user(&store, &client(&server), &jo, 3000).await;
        switch.disarm();
        assert_eq!(repeated.unwrap(), 0, "a reading that changes nothing");
        let stored = switch
            .reopen()
            .get_watch("u1".into(), MediaType::Movie, 45745)
            .await
            .unwrap();
        assert_eq!(
            stored.server.as_deref(),
            Some("aaaa0000aaaa0000aaaa0000aaaa0000")
        );
        assert!(stored.items[0].played);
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
        let gate = RunGate::default();
        assert_eq!(
            sync_all(&store, &client(&server), &gate.run().await, 2000).await,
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
        use crate::store::{AcquireRequest, OwnedStatus};
        use crate::torrents::{Origin, TitleCopy};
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
            let copy = TitleCopy {
                request,
                origin: Origin::AddedDirectly,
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

            let gate = RunGate::default();
            let outcome =
                sync_and_maintain_lists(&store, &client(&server), &gate.run().await, 2000).await;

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
    pub(crate) async fn app_with(store: &Store, server: &Loopback) -> crate::app_state::AppState {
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
        let gate = RunGate::default();
        assert_eq!(
            sync_all(&store, &client(&server), &gate.run().await, 2000).await,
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
}
