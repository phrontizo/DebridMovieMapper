# `unfinished.rs`

`Unfinished` keeps the torrents the last listing of the debrid account showed unfinished, and since when each has been stuck (rules 1 to 3 of `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`).
The fetch engine makes it in `AcquisitionEngine::new` and gives it out by `AcquisitionEngine::unfinished()`.
It holds a `std::sync::Mutex` over a map keyed by lowercased hash, and the lock is never held across an await.
Every time is in unix seconds and comes from the caller, so nothing here reads a clock.

## Stuck and moving

A torrent is complete when its status is `"downloaded"`, the test the scan already uses.
A listing shows an unfinished torrent moving when more of it has arrived than at the listing before, or when it gives seeders and a speed that are both above 0 (`Torrent::seeders`, `Torrent::speed`).
Any other listing shows it stuck: no seeders, a speed of 0, or neither figure with nothing more arrived.
A torrent seen for the first time has no listing before it, so one with no seeders, a speed of 0 or neither figure is stuck from that listing.
Real-Debrid gives the two figures only while a torrent downloads, so a torrent without them is judged by its progress alone.

`note_listing(torrents, now)` notes one listing.
A stuck torrent's run starts at the first listing that shows it stuck and goes on through each listing after it that shows it stuck.
A listing that shows it moving ends the run, and the next stuck listing starts a new one.
A torrent the listing shows complete, or does not show, is forgotten.
Two torrents with the same hash count as one: complete when either is, with the larger progress, and moving by their figures when either is.

`stuck_since(hash)` gives the start of the present run, and `None` for a torrent that moves, is complete or was not listed.
`observe` gives up a copy whose run started `STALL_TIMEOUT_SECS` or more before now (`acquire.md`).
`is_unfinished(hash)` says whether the last listing noted showed the torrent not complete, stuck or moving.
The pages' shared model reads it to give each copy its standing, so a settled copy whose torrent it names is on its way and not one to watch (rules 7 and 8, `ui.md`).
`clear()` forgets everything, the unwritten changes below included; `AcquisitionEngine::forget_account` calls it at a switch to another debrid account.

## What is stored

`note_listing` returns the changes to the `stuck_since` table as `StuckChange`s, the ended runs first: `Put(hash, StuckSince { since, progress })` for a run that started, or whose progress went down, and `Remove(hash)` for a run that ended.
The scan writes them with `Store::apply_stuck_changes`.
A moving torrent has no row.
A stuck torrent of which less has arrived than before keeps its run and stores the lower figure, so any rise above that figure, before or after a restart, ends the run (`a_stuck_torrent_whose_progress_falls_keeps_its_run`).

When a write fails, the scan hands its changes back to `keep_unwritten`, and `take_unwritten` gives them out again at the next tick, ahead of that tick's changes.
`keep_unwritten` keeps each hash's last change, in the order the changes came, so writing the kept changes leaves the table as writing each batch in turn would have.
A lost `Remove` would otherwise leave an old `since` in the table, which a restart would restore.
The kept changes are held in memory only, so this holds when a write succeeds before the restart; a restart before then restores what the table last held.

At start-up `AppState::build` hands the stored rows to `restore`.
Each counts as a torrent the last listing showed stuck, with the progress it had then.
So the first listing after a restart goes on with the run when nothing more of the torrent has arrived, and ends it when something has, or when the listing gives seeders and a speed above 0.
Until that listing a restored torrent counts as unfinished.
