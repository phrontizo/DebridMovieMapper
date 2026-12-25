# `unfinished.rs`

`Unfinished` keeps the torrents the last listing of the debrid account showed unfinished, and since when each has been stuck (rules 1 to 3 of `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`).
The fetch engine makes it in `AcquisitionEngine::new` and gives it out by `AcquisitionEngine::unfinished()`.
It holds a `std::sync::Mutex` over a map keyed by lowercased hash, and the lock is never held across an await.
Every time is in unix seconds and comes from the caller, so nothing here reads a clock.

## Stuck and moving

A torrent is complete when its status is `"downloaded"`, the test the scan already uses.
One whose files the debrid service has lost (`Torrent::lost`) is not complete whatever its status says, and it is stuck from the first listing that shows it lost until its files are back (`a_lost_torrent_is_stuck_until_its_files_are_back`).
A listing shows an unfinished torrent moving when more of it has arrived than at the listing before, or when it gives a speed above 0, whatever it gives of seeders (`Torrent::speed`, `figures_moving`).
Any other listing shows it stuck: a speed of 0, or no speed, with nothing more arrived; seeders alone do not make it moving.
A torrent seen for the first time has no listing before it, so one with a speed of 0 or none is stuck from that listing.
Real-Debrid gives seeders only in some states (downloading, magnet conversion) and speed only in others (downloading, compressing, uploading), so a torrent without a speed is judged by its progress alone.

A torrent whose status begins with "paused", in any letter case, is never stuck (`paused`): the user holds it on purpose.
That covers TorBox's `paused` and any state word it starts with "paused"; Real-Debrid has no such status.
A paused torrent still counts as unfinished, so a page says "Fetching" of it, and its listings end its run as a moving one's do, so a run starts afresh once it is no longer paused.
A torrent the service itself holds, such as Real-Debrid's `queued`, `compressing` or `uploading`, is judged by its progress and speed like any other.

`note_listing(torrents, now)` notes one listing.
A stuck torrent's run starts at the first listing that shows it stuck and goes on through each listing after it that shows it stuck.
A listing that shows it moving ends the run, and the next stuck listing starts a new one.
A torrent the listing shows complete, or does not show, is forgotten.
A stuck listing that shows less of the torrent arrived than the listing before ends the run and starts a new one at that listing, whether the run was noted since start-up or restored: a torrent cannot lose what has arrived, so a lower figure is another add of the hash (`a_stuck_torrent_whose_progress_falls_starts_a_new_run`).
Each run keeps the torrent's id at the debrid service (`Torrent::id`), and a listing that shows the hash under another id ends the run and starts a new one, since the same hash removed and added again is another torrent (`a_hash_listed_under_another_id_starts_a_new_run`).
Both services keep a torrent's id for as long as the torrent is in the account.
Two torrents with the same hash count as one: complete when either is, with the larger progress, and moving when either is, by its speed or its status.
The run goes on while the id it keeps is one of theirs, and a new run takes the first one listed.

`stuck_since(hash)` gives the start of the present run, and `None` for a torrent that moves, is complete or was not listed.
`observe` gives up a copy whose run started `STALL_TIMEOUT_SECS` or more before now (`acquire.md`).
`shown(hash)` says how the last listing noted showed the torrent: `Whole` (complete, or not listed), `Unfinished` (not complete, stuck or moving) or `Lost` (finished, with its files lost).
A hash two torrents share is `Lost` only when both are (`a_lost_torrent_is_told_apart_from_an_unfinished_one`).
The pages' shared model reads it to give each copy its standing, so a settled copy of an unfinished torrent is on its way and not one to watch (rules 7 and 8, `ui.md`), and a copy of a lost one is neither.
The engine asks only `stuck_since`, which counts a lost torrent as stuck.
`lost_ids()` gives the ids of the torrents that listing showed lost, and none until a listing is noted (`the_lost_torrents_are_those_of_the_last_listing`).
The tree's build reads it to serve a whole copy before a lost one (`vfs.md`), and the pages' shared model to name the copy the library plays.
`clear()` forgets everything, the unwritten changes below included; `AcquisitionEngine::forget_account` calls it at a switch to another debrid account.

## What is stored

`note_listing` returns the changes to the `stuck_since` table as `StuckChange`s, the ended runs first: `Put(hash, StuckSince { since, progress, torrent_id })` for a run that started, a run that started again because less had arrived or the id changed, or a restored run that takes its id, and `Remove(hash)` for a run that ended.
The scan writes them with `Store::apply_stuck_changes`.
A moving torrent has no row.
A row written before the id was stored reads with an empty `torrent_id` (`#[serde(default)]`); the first listing that shows its hash gives it that listing's id and keeps its time, and writes the row again, so an upgrade does not start every run again (`a_time_stored_with_no_id_takes_the_listed_id_and_keeps_its_time`).

When a write fails, the scan hands its changes back to `keep_unwritten`, and `take_unwritten` gives them out again at the next tick, ahead of that tick's changes.
`keep_unwritten` keeps each hash's last change, in the order the changes came, so writing the kept changes leaves the table as writing each batch in turn would have.
A lost `Remove` would otherwise leave an old `since` in the table, which a restart would restore.
The kept changes are held in memory only, so this holds when a write succeeds before the restart; a restart before then restores what the table last held.

At start-up `AppState::build` hands the stored rows to `restore`.
Each counts as a torrent the last listing showed stuck, with the progress and the id it had then.
So the first listing after a restart goes on with the run when nothing more of the torrent has arrived under the same id, ends it when something has, when the listing gives a speed above 0 or when the torrent is paused, and starts a new one when less has arrived or the hash is listed under another id.
Until that listing a restored torrent counts as unfinished, a lost one too, since the row does not say which it was.
