//! What a change of Jellyfin server does: the move to another server ([`move_to_server`], rules 37
//! to 39 of the settings design), and the writing of the stored watch state that follows a move or
//! a link on another server ([`write_outstanding`], rules 39 to 43), which
//! `jellyfin_sync::sync_all` runs from each user's reading.

use crate::app_state::AppState;
use crate::error::AppError;
use crate::jellyfin_client::{JellyfinClient, JellyfinItem};
use crate::jellyfin_sync::{stored_state_of, titles_of_item, updates_for, MappedItem};
use crate::store::Store;
use crate::users::UserRecord;
use crate::vfs::MediaType;
use crate::watch_state::ItemWatch;
use std::collections::HashMap;
use tracing::{debug, info, warn};

/// How many writes in a row, with none accepted between them, a run takes the server to refuse
/// before it ends: a refusal of one item is about that item, but a server older than 10.9 has no
/// route for the writes and refuses them all.
pub const REFUSALS_THAT_END_A_RUN: usize = 3;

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
pub(crate) struct WriteRun<'a> {
    store: &'a Store,
    jellyfin: &'a JellyfinClient,
    gate: &'a crate::account_move::RunGate,
    server: &'a str,
    now: u64,
    budget: usize,
    refused_in_a_row: usize,
    ended: bool,
    pub(crate) written: usize,
}

impl<'a> WriteRun<'a> {
    pub(crate) fn new(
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
/// still unwritten for it, from `items`, the reading of the account `account` that
/// [`crate::jellyfin_sync::sync_all`] has just stored. It sends no read of its own, and nothing
/// when the user has nothing unwritten for that server (`Store::unwritten_items`).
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
pub(crate) async fn write_outstanding(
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
    let previous = match stored_state_of(store, &user.id, items, mount).await {
        Ok(previous) => previous,
        Err(e) => {
            warn!(
                "Jellyfin: the watch state of user {} could not be read, so nothing is written to the server this time: {e}",
                user.id
            );
            return Vec::new();
        }
    };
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

/// What a move to another server is, in [`crate::account_move::in_own_task`]'s error line.
const JELLYFIN_SERVER: &str = "switch to another Jellyfin server";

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
///    the runs in flight: a sync with its writing and its list rules, an event, a link. When they
///    do not end in time it is `AppError::LibraryBusy`, and nothing has changed.
/// 2. Take the saves lock (always after the gate), load the record as it is stored now, and take
///    the user-changes lock.
/// 3. Decide with `settings::jellyfin_change` against the record and the users as they are now: rule
///    38's refusal changes nothing; a record that already names this server saves the values as
///    `AppState::change_settings` would, and moves nothing.
/// 4. Build the clients the record needs, work out the links again (`users::relink_by_name`), and
///    in one store transaction (`Store::begin_server_move`) save the record with the new values and
///    id, write the users, and note every stored mark of every user as still to be written to the
///    new server. A failure in any of them changes nothing.
/// 5. Put the clients in place and set the configuration (`AppState::put_built`), and note the move
///    (`Connections::note_server_move`), so the Jellyfin job's next wake reads the new server in
///    full whatever it remembers of its last full read.
///
/// No request is sent while it holds a lock, and it writes nothing to either server: the writing is
/// part of the sync's run (`jellyfin_sync::sync_all`, through [`write_outstanding`]), from the
/// next run on.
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
        Err(AppError::Task(crate::account_move::stopped_part_way(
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
    let saves = app.connections.lock_saves().await;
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
    // The events applied so far, and the Jellyfin job's last full read, were the old server's. The
    // job learns of the move at its next wake and forgets that read, so the wake reads the new
    // server in full, whatever events the new server sends before it.
    app.jellyfin_events
        .store(0, std::sync::atomic::Ordering::SeqCst);
    app.connections.note_server_move();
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
    use crate::account_move::SWITCH_BOUND;
    use crate::jellyfin_sync::tests::{app_with, client, user};
    use crate::jellyfin_sync::{apply_event, sync_all, sync_user};
    use crate::test_loopback::{Loopback, Reply};
    use crate::watch_state::WatchUpdate;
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
        /// The accounts whose item listing answers 404.
        failing_reads: Vec<String>,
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
        if fake.failing_reads.contains(&account) {
            return Reply::json(404, "{}");
        }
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
            arrived: Default::default(),
        };
        let (log, arrived) = (server.requests.clone(), server.arrived.clone());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (fake, log, arrived) = (fake.clone(), log.clone(), arrived.clone());
                tokio::spawn(async move {
                    let req = crate::test_loopback::read_request(&mut sock).await;
                    log.lock().unwrap().push(req.clone());
                    arrived.notify_waiters();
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

    /// [`sync_all`] as the Jellyfin job calls it, holding `app`'s Jellyfin gate for reading
    /// throughout.
    async fn sync_held(
        app: &AppState,
        store: &Store,
        jellyfin: &JellyfinClient,
        now: u64,
    ) -> crate::jellyfin_sync::SyncOutcome {
        sync_all(store, jellyfin, &app.jellyfin_gate.run().await, now).await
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
        let run = |now| sync_held(&app, &store, &jellyfin, now);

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

        let written = sync_held(&app, &store, &app_client(&app), 5000).await;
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

        sync_held(&app, &store, &app_client(&app), 5000).await;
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
            sync_held(&app, &store, &jellyfin, 5000),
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
        let again = sync_held(&app, &store, &jellyfin, 6000).await;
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
            let held = gate.run().await;
            sync_all(&store, &jellyfin, &held, 5000).await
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

        let first = sync_held(&app, &store, &jellyfin, 5000).await;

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
        let second = sync_held(&app, &store, &jellyfin, 6000).await;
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
            sync_held(&app, &store, &jellyfin, 5100),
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
            let run = sync_held(&app, &store, &app_client(&app), 5000).await;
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
            tokio::spawn(async move { sync_all(&store, &jellyfin, &gate.run().await, 5000).await })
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

    /// Decision 5a of Task 11, item 2: a run that wrote forgets its last full read though another
    /// user's read failed in it, so the echo of its writes does not hold the next read back.
    #[tokio::test]
    async fn a_run_that_wrote_forgets_its_last_full_read_though_a_read_failed() {
        let (store, server, fake, app) = sam_with_films(&[1]).await;
        linked(&store, "u2", "Kim", KIM_B).await;
        fake.lock().unwrap().failing_reads = vec![KIM_B.to_string()];
        // A full read 300 s before the wake, which the job remembers.
        let last_full_read = std::sync::atomic::AtomicU64::new(10_000);
        let wake = |now| crate::scheduler::jellyfin_job(&app, &last_full_read, now);

        wake(10_300).await;
        assert_eq!(not_gets(&server).len(), 1, "Sam's mark is written");
        assert_eq!(listings(&server, KIM_B), 1, "Kim's read failed");
        assert_eq!(
            last_full_read.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the run wrote, so its last full read is forgotten"
        );
        // The write comes back as an event.
        app.jellyfin_events
            .store(10_300, std::sync::atomic::Ordering::SeqCst);
        wake(10_600).await;
        assert_eq!(
            listings(&server, SAM_B),
            2,
            "the wake after it reads in full"
        );
    }

    /// Decision 5a of Task 11, item 1: after a move to another server, the job's next wake reads
    /// the new server in full, though it remembers a full read of the old server from moments
    /// before and an event from the new server has been applied since the move.
    #[tokio::test]
    async fn the_wake_after_a_move_reads_the_new_server_whatever_the_job_remembered() {
        let store = Store::in_memory();
        let (old, _) = new_server("a0000000000000000000000000000001", "sam", vec![]).await;
        let (new, _) = new_server(SAM_B, "Sam", vec![on_server(1, false, 0, None)]).await;
        let app = on_server_a(&store, &old).await;
        let last_full_read = std::sync::atomic::AtomicU64::new(0);
        crate::scheduler::jellyfin_job(&app, &last_full_read, 10_000).await;
        assert_eq!(
            last_full_read.load(std::sync::atomic::Ordering::SeqCst),
            10_000,
            "a full read of the old server"
        );

        let moved = move_to_server(&app, values_of(&new), SRV_B.into(), accounts_b(), 10_050)
            .await
            .unwrap();
        assert!(matches!(moved, ServerMove::Moved(_)));
        // An event from the new server, applied as the webhook route applies one.
        assert!(apply_event(&app, SAM_B, &item_id(1), 10_100).await.unwrap());
        app.jellyfin_events
            .fetch_max(10_100, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(listings(&new, SAM_B), 0, "the event read one item");

        crate::scheduler::jellyfin_job(&app, &last_full_read, 10_300).await;
        assert_eq!(listings(&new, SAM_B), 1, "the wake reads the new server");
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
        let first = sync_held(&app, &store, &now_held, 7100).await;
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
