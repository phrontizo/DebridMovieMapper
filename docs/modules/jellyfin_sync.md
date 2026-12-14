# `jellyfin_sync.rs`

Copies each linked user's Jellyfin watch state into the store.
The list rules (`watchlist::maintain_lists`) and the watchlist jobs read the stored state.
`WEBHOOK_SECRET` (`webhook_secret`) is the `ui_settings` key of the secret the Jellyfin webhook URL carries; first-start setup generates it (`setup.md`), and nothing logs it.
Events from Jellyfin's Webhook plugin re-read one user's item at once (`apply_event`, below).
First-start setup also folds `updates_for` over each linked user's items to read their watch state without storing it, and `users::link_jellyfin_with_reading` folds it over a user's items to take their first reading with a link.
The writing of the stored state to a new server and the move to another server are in `jellyfin_move.rs`, with their tests, among them the ones this page names for decisions 3 and 9 and rule 41; `jellyfin_move.md` describes them and the Jellyfin gate.

`titles_of_item` maps a Jellyfin item to the titles and `(season, episode)` items it stands for.
It first tries the item's path.
The path must lie under the mount path as a whole path prefix, so `/media` covers `/media/Movies/...` and not `/mediafiles/Movies/...`, and a trailing slash on the mount does not matter.
The first folder below the mount is `Movies` (for a movie) or `Shows` (for an episode), and the next folder name must end in exactly ` [tmdbid-N]`, the form `vfs.rs` writes for an identified title.
A name with text after the bracket, a non-digit in the id or no title before the suffix does not match.
A show's file name goes through `vfs::parse_se_all`, so a double episode yields two items.
A file a person corrected to another episode is served under a name that gives the corrected episode, under either episode naming (`vfs.md`), so a play of it counts for that episode (`titles_by_path_reads_the_corrected_episode_from_the_served_name`).
When the path gives no mapping, the item falls back to Jellyfin's TMDB id (a movie's own, a series' for an episode) with its season and episode.
An item with neither is left out.

`updates_for` builds one `WatchUpdate` per title item.
When several Jellyfin items map to the same title item, it folds them into one report first, so the result does not depend on the order Jellyfin lists them in.
A played or started report beats an unplayed one, then the later `last_played_at` wins (a dated report beats an undated one), then a report with a resume position beats one without.
The rules below apply to the folded report.
An item that is neither played nor started is left out when the store holds no state for it, because applying it would change nothing.
When the store does hold state for it, the update is kept, which is how marking an item unplayed in Jellyfin clears it.
An item with no `last_played_at` that is played or has a resume position keeps the stored time when its played mark and position are unchanged, and otherwise takes the time the caller gives for an undated change.
A sync gives the time of the pass; a Jellyfin link (`users::link_jellyfin_with_reading`) gives none, so such a play is stored with no time.
A stored time that is empty stays empty: a play an earlier build's first-start setup imported from Trakt has no time, and the same state reported again is no news, so it never counts as a play after an entry's `counts_from` or as the user just starting the title.
A report of an item whose play a correction moved to another title gives no update unless Jellyfin dates it later than the correction (rule 26 of the re-match design, `TitleWatch::moved_away_at`).
It is judged on the date Jellyfin sent, before an undated report is given the caller's time, because a sync's time is always later than the correction and would let the mark Jellyfin still holds bring the play back.
The first report dated later is an update, and storing it ends the cut-off (`a_report_of_an_item_a_correction_moved_away_counts_only_when_dated_later`).

`sync_user` takes a full reading of the user (`full_reading`): it reads the user's items from Jellyfin first, holding no lock.
It then takes the user-changes lock (`users::user_changes_guard`) and reads the user again from the store (`store_reading`).
When the user is gone, or is no longer linked to the Jellyfin account just read, the reading is discarded and `sync_user` returns 0, so a link moved during a pass never has the old account's state written over the new account's.
A user record that cannot be read counts as gone, since `Store::get_user` logs the failure and returns nothing.
Otherwise, still holding the lock, it reads the stored state of the titles the items map to (`stored_state_of`, which `users::link_jellyfin_with_reading` uses too), works out the updates and calls `Store::merge_reading` once, with the id of the server the settings record names.
`stored_state_of` reads through `Store::try_watch_of_titles`, and a read that fails fails the reading, which then stores nothing: taken for no state, it would let Jellyfin's old mark of a title whose play a correction moved away end the cut-off and put the play back (`a_reading_whose_stored_state_cannot_be_read_puts_no_moved_play_back`).
`merge_reading` first reckons every row of the user against that server (`TitleWatch::reckon_against`, `watch_state.md`), the rows the reading does not cover too.
A row with no server recorded, as every row from before this was kept, counts as in step with it: the id is recorded and nothing is marked, so a deployment that never moves and never links a user anew sends Jellyfin nothing but GET requests (decision 3, `a_deployment_that_never_moves_sends_jellyfin_only_get_requests`).
A row of another server has every item marked as still to be written to this one (rule 44).
Each update then goes through `TitleWatch::take_report`, so an item still unwritten keeps its mark against a report that it is unplayed and takes the merge of rule 42 (rule 41, `an_unplayed_report_clears_a_stored_mark_only_once_it_is_written`).
With no server named, or no record, it is `merge_watch`, and a record that cannot be read fails the sync and writes nothing.
`merge_reading` writes only the titles whose state changed, so a reading that repeats the store writes nothing, and `store_reading` and `sync_user` return how many titles' items changed.
Such a reading, its rows reckoned against the server already, opens no write transaction either, since `merge_reading` works the merge out in a read transaction first (`store.md`, `a_reading_that_changes_nothing_opens_no_write_transaction`).
The lock is never held across a Jellyfin request.
A link reads Jellyfin holding no lock too, and writes its removals, its reading and the user record in one transaction under the lock, so `store_reading` sees a link either whole or not at all.
A caller must not hold it, since the lock is a `tokio` mutex that one task cannot take twice; neither `sync_all` nor the users page's add does.
A failed Jellyfin read, a failed `Store::has_watch_state` and a failed write return their error and write nothing.
On a user's first reading, when the store holds no watch state for them at all (`Store::has_watch_state`), an undated item is timed one second before their `tracking_since`, or before the sync when that is unset.
The `tracking_since` is the one in the user record read under the lock.
Everything a first reading reports happened before tracking began, and an undated item timed at the sync would count as the user having just started the title, putting it on their list.
When `has_watch_state` cannot read the table, the sync fails and writes nothing.
Linking an existing user takes their first reading with the link instead (`users::link_jellyfin_with_reading`, `users.md`), and adding a user with a link in the UI calls `sync_user` once straight away (`ui.md`).
A title Jellyfin no longer reports keeps its stored state.

`sync_all` takes the store, the client and the caller's hold of a gate for reading (an `account_move::RunHold`), so a caller with no hold does not compile, and it syncs every user with a `jellyfin_user_id`.
The hold must be the Jellyfin gate's (`AppState::jellyfin_gate.run()`); the type does not tell that gate from the run gate, and the one caller, the Jellyfin job, passes the Jellyfin gate's.
For each user it reads the items, stores the reading as `sync_user` does, then writes to the server what is still to be written from that same reading (`jellyfin_move::write_outstanding`, `jellyfin_move.md`), so the writing sends no read of its own.
A user whose read fails counts as failed, none of their state changes, and they get no writing; nor does a user whose reading was discarded for a link moved meanwhile.
While a move to another server waits for the gate, it stops at its next user, and the users it does not come to count as skipped (decision 9, `a_run_stops_at_its_next_user_while_a_switch_waits`).
It returns a `SyncOutcome` of `synced`, `failed`, `skipped` and `written` counts, the last the items written to the server.
Log lines name a user by id and give counts, never a title, a path or an item name.
`sync_user` reads and stores one user and writes nothing; the users page's add of a linked user uses it.

`sync_and_maintain_lists` is the body of the Jellyfin job's sync: `sync_all`, then `watchlist::maintain_lists` over the stored state, and it takes the job's hold of the gate in the same way, which lasts throughout (`scheduler.md`).
A user whose read failed keeps their previous state, so no list changes on the strength of a failed read.
A failed list write is logged at warn, and the sync's outcome is returned all the same.
Before first-start setup is finished the sync still stores watch state, and `maintain_lists` changes nothing.

## Events from the Webhook plugin

`apply_event(app, jellyfin_user_id, item_id, now)` applies one event from Jellyfin's Webhook plugin, which the route `POST /ui/api/jellyfin/webhook/{secret}` passes to it (`ui.md`).
It returns `Ok(true)` when it stored the item's state, and `Ok(false)` when the user or the item is unknown.
Each id must be a Jellyfin id (`is_jellyfin_id`: 32 hex digits, or the same with the four dashes of a GUID), and any other id counts as unknown, with no request to Jellyfin.
The user is the one linked to that Jellyfin account, the ids compared without dashes or case (`jellyfin_client::same_id`).
A user list that cannot be read finds no user, since `Store::all_users` logs the failure and returns nothing.
When the user has no stored watch state, the event is their first reading, and `apply_event` takes a full reading of the account (`full_reading`, as `sync_user` does), which holds the item the event names.
The first write of a user's watch state is therefore always a full first reading.
Stored alone, the one item would make the next full read a later reading, which times every undated played or started item at that read, so the user's history from before the link would count as just started and put titles on their list.
When the user has stored watch state, only the item is read (`JellyfinClient::user_item`), naming the account by the id the user record holds and the item by the id the event gives, and an item Jellyfin does not hold for that account is unknown.
Either way it asks Jellyfin holding no lock and stores the reading through `store_reading`, with the same steps under the user-changes lock and the same first-reading rule for an undated item.
A reading for an account the user is no longer linked to is discarded and gives `Ok(false)`.
It runs `watchlist::maintain_lists` only after a reading that changed a title's stored state; a failed list write is logged at warn, and the event still counts as applied.
A failed Jellyfin read, a failed `Store::has_watch_state` and a failed write return their error and write nothing.
The same rule about the lock applies: a caller must not hold it.
Once the ids pass, it holds `AppState::jellyfin_gate` for reading from its read to its last write, so no move to another server comes between them, and it takes the client after the gate.

`full_read_due(last_full_read, last_event, now)` says whether the Jellyfin job's full read should run now.
It is true when there has been no full read, and when no event has been applied in the last hour.
While events arrive, it is true once the last full read is an hour old (`EVENT_BACKOFF_SECS`).
The job keeps the time of its last full read itself, and `AppState::jellyfin_events` holds the time of the last event applied (`scheduler.md`).
