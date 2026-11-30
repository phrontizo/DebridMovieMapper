# `jellyfin_sync.rs`

Copies each linked user's Jellyfin watch state into the store.
The list rules (`watchlist::maintain_lists`) and the watchlist jobs read the stored state.
`WEBHOOK_SECRET` (`webhook_secret`) is the `ui_settings` key of the secret the Jellyfin webhook URL carries; first-start setup generates it (`setup.md`), and nothing logs it.
Events from Jellyfin's Webhook plugin re-read one user's item at once (`apply_event`, below).
First-start setup also folds `updates_for` over each linked user's items to read their watch state without storing it, and `users::link_jellyfin_with_reading` folds it over a user's items to take their first reading with a link.

`titles_of_item` maps a Jellyfin item to the titles and `(season, episode)` items it stands for.
It first tries the item's path.
The path must lie under the mount path as a whole path prefix, so `/media` covers `/media/Movies/...` and not `/mediafiles/Movies/...`, and a trailing slash on the mount does not matter.
The first folder below the mount is `Movies` (for a movie) or `Shows` (for an episode), and the next folder name must end in exactly ` [tmdbid-N]`, the form `vfs.rs` writes for an identified title.
A name with text after the bracket, a non-digit in the id or no title before the suffix does not match.
A show's file name goes through `vfs::parse_se_all`, so a double episode yields two items.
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
A stored time that is empty stays empty: a play first-start setup imported from Trakt has no time, and the same state reported again is no news, so it never counts as a play after an entry's `counts_from` or as the user just starting the title.

`sync_user` takes a full reading of the user (`full_reading`): it reads the user's items from Jellyfin first, holding no lock.
It then takes the user-changes lock (`users::user_changes_guard`) and reads the user again from the store (`store_reading`).
When the user is gone, or is no longer linked to the Jellyfin account just read, the reading is discarded and `sync_user` returns 0, so a link moved during a pass never has the old account's state written over the new account's.
A user record that cannot be read counts as gone, since `Store::get_user` logs the failure and returns nothing.
Otherwise, still holding the lock, it reads the stored state of the titles the items map to (`stored_state_of`, which `users::link_jellyfin_with_reading` uses too), works out the updates and calls `Store::merge_reading` once, with the id of the server the settings record names.
`merge_reading` first reckons every row of the user against that server (`TitleWatch::reckon_against`, `watch_state.md`), the rows the reading does not cover too.
A row with no server recorded, as every row from before this was kept, counts as in step with it: the id is recorded and nothing is marked, so a deployment that never moves and never links a user anew sends Jellyfin nothing but GET requests (decision 3, `a_deployment_that_never_moves_sends_jellyfin_only_get_requests`).
A row of another server has every item marked as still to be written to this one (rule 44).
Each update then goes through `TitleWatch::take_report`, so an item still unwritten keeps its mark against a report that it is unplayed and takes the merge of rule 42 (rule 41, `an_unplayed_report_clears_a_stored_mark_only_once_it_is_written`).
With no server named, or no record, it is `merge_watch`, and a record that cannot be read fails the sync and writes nothing.
`merge_reading` writes only the titles whose state changed, so a reading that repeats the store writes nothing, and `store_reading` and `sync_user` return how many titles' items changed.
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

`sync_all` takes the store, the client and the Jellyfin gate (`AppState::jellyfin_gate`), and syncs every user with a `jellyfin_user_id`.
For each user it reads the items, stores the reading as `sync_user` does, then writes to the server what is still to be written from that same reading (`write_outstanding`, below), so the writing sends no read of its own.
A user whose read fails counts as failed, none of their state changes, and they get no writing; nor does a user whose reading was discarded for a link moved meanwhile.
While a move to another server waits for the gate, it stops at its next user, and the users it does not come to count as skipped (decision 9, `a_run_stops_at_its_next_user_while_a_switch_waits`).
It returns a `SyncOutcome` of `synced`, `failed`, `skipped` and `written` counts, the last the items written to the server.
Log lines name a user by id and give counts, never a title, a path or an item name.
`sync_user` reads and stores one user and writes nothing; the users page's add of a linked user uses it.

`sync_and_maintain_lists` is the body of the Jellyfin job's sync: `sync_all`, then `watchlist::maintain_lists` over the stored state, the job holding the gate for reading throughout (`scheduler.md`).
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

## Writing the stored watch state to a new server

After a move to another server, or a link on a server other than the one a user's state was read from, the user's stored marks are noted as still to be written (`TitleWatch::unwritten`, `watch_state.md`).
`sync_all` writes them (rules 39 to 43 of the settings design): for each user it reads, once that reading is stored, `write_outstanding` writes from it to the server the settings record names, read once at the start of the run.
The writes need Jellyfin 10.9 or later (`jellyfin_client::WRITES_FROM`, `jellyfin_client.md`), and the Settings page refuses a move to an older server (`ui.md`).
`write_outstanding` is the only caller of `JellyfinClient::mark_played` and `JellyfinClient::set_resume`, and it never marks an item unplayed or deletes anything on the server.
It sends no read of its own, and nothing with no server named in the record or for a user with nothing unwritten for that server (`Store::unwritten_items`).
A user the run did not read (the read failed, the run stopped for a waiting move, or no full read was due) gets no writing in that run (`the_writing_reads_nothing_of_its_own_over_whole_runs_of_the_job`).

For each unwritten item the reading holds, the stored state and the server's come to their merge (`watch_state::merged`, rule 42), the server's reports folded and timed as the sync folds and times them (`updates_for`, with the run's time for an undated change).
It then sends what takes the server there: a played mark with the merged time when the merge is played and the server's is not, and the merged position with the merged time when the server's position differs, 0 clearing an older one there.
Each goes to every server item that stands for that title item.
An item whose requests all succeed, or which needs none, is settled under the user-changes lock while the user is still linked to the account read (`Store::settle_written`): it takes the merge and is no longer unwritten (`write_outstanding_writes_each_mark_the_new_server_holds_and_keeps_the_rest`).
A played mark on the server is never undone, a stored played mark is written though the server has none, and of two resume positions the later one wins on both sides, with its time (`where_the_new_server_has_state_no_played_mark_is_undone_and_the_later_position_wins`).
An item the reading does not hold has nothing sent and stays unwritten, and the first run whose reading holds it writes it (rule 40).
After the write, a report that the item is unplayed clears it as before: the user marked it unplayed there (rule 41).

Before each item's writes it checks two things.
While a move to another server waits for the gate, the writing ends for the run, so the move waits for one item's requests and not for a whole budget (decision 9, `a_move_that_waits_while_a_run_writes_gets_the_gate_after_the_item_in_hand`).
When the user's record no longer links to the account read, as when an admin corrects a link on the users page during the run, nothing more is sent for that user, and what was written for them settles only while the link stands (`a_link_changed_while_a_write_is_in_flight_ends_that_users_writing`).

A write that fails leaves its item unwritten and its stored state as it was, for the next run, whatever the failure (rule 43, `a_write_that_fails_changes_nothing_and_is_tried_again_at_the_next_run`).
A 4xx other than 401, 403, 408 and 429 is about the item, as a 404 for an item the server deleted after the reading is, and the writing goes on with the next item (`a_write_refused_for_its_item_skips_that_item_and_the_run_goes_on`).
`REFUSALS_THAT_END_A_RUN` (3) such answers in a row, with no write accepted between them and counted across the run's users, end the writing for the run with one warning that the server refuses the writes and that they need Jellyfin 10.9 or later (`a_server_that_refuses_every_write_gets_three_writes_and_one_warning`).
Any other failure (a 401, 403, 408 or 429, a 5xx, a timeout, no connection) ends the writing for the run at once, with one warning (`a_write_refused_for_the_server_or_unanswered_ends_the_run_at_once`).
The sync goes on reading the other users either way.
A refusal of one item is logged at debug, and a warning names the user by their id in the service and gives the request's error, which holds neither the key nor the address; no line holds the server's id.
When the writes were sent and only the store's record of them failed, the warning says so, and the next run settles them, since the server then needs nothing more for them.

At most `WRITES_PER_RUN` (100) items are written in a run, of all users together; an item settled with no request does not count.
An item costs one or two requests for each server item that stands for it, so a film the server holds twice costs up to four.
Each write makes Jellyfin save the user's data for the item, which its Webhook plugin reports as a "User Data Saved" event, and events back the full read off to once an hour (`full_read_due`).
So after a run that wrote anything, the job's next wake reads in full whatever events arrived, and once a run writes nothing the back-off applies as before (`a_wake_after_a_run_that_wrote_reads_in_full_whatever_events_arrived`, `scheduler.md`).
At the default `JELLYFIN_SYNC_INTERVAL_SECS` of 300, 3,000 marks the new server holds are written in 30 runs, about two and a half hours, with or without the Webhook plugin.

The run's state is a `WriteRun`, held for one run of `sync_all`: what it writes with (the store, the client, the gate, the server's id and the run's time), the budget left, the refusals in a row and whether the writing has ended.
The reading it writes from is the one user's items `sync_all` has just read, held until that user's writing ends and then dropped, so one user's listing is in memory at a time.

## The move to another server

`move_to_server(app, jellyfin, server, accounts, now)` moves the service to another Jellyfin server once an admin has confirmed it on the Settings page (rules 37 to 39, `ui.md`): `jellyfin` is the Jellyfin group's new values, `server` the new server's id, and `accounts` the new server's users, which the page read with no lock held through a client built for those values.
It does its work in a task of its own (`account_move::in_own_task`), so a request dropped at any moment leaves the move not made or made whole (`a_caller_dropped_while_its_move_waits_leaves_the_move_whole`, `a_move_dropped_or_failing_while_it_commits_is_whole_or_not_made`).
In order:

1. It takes `AppState::jellyfin_gate` for writing, waiting at most `account_move::SWITCH_BOUND` (45 s) for the runs in flight; when they do not end in time it returns `AppError::LibraryBusy` and nothing has changed (`a_move_gives_up_after_the_bound_and_changes_nothing`).
2. It takes the saves lock, always after the gate, loads the record as it is stored now (`AppState::stored_settings`), and takes the user-changes lock.
3. `settings::jellyfin_change` decides against that record and the users as they are now.
   Rule 38's refusal, while an admin has no local password, changes nothing and gives `ServerMove::Refused` with the sentence; a record that already names this server saves the values as `AppState::change_settings` would, moves nothing and gives `ServerMove::Saved` (`a_move_is_refused_while_an_admin_has_no_password_and_the_same_server_moves_nothing`).
4. It builds the clients the record needs (`AppState::build_settings`), works out the links again (`users::relink_by_name`, `users.md`), and in one store transaction (`Store::begin_server_move`) saves the record with the new values and id, writes the users, and notes every stored mark of every user as still to be written to the new server.
   A user left unlinked then has their marks written once an admin links them there.
   A failure in any of these changes nothing.
5. It puts the clients in place and sets the configuration (`AppState::put_built`), and gives `ServerMove::Moved` with who was linked and who was not.
   It also sets `AppState::jellyfin_events` to none, since the events applied so far were the old server's, so the Jellyfin job's next wake reads the new server in full, whatever it remembers of its last full read (`after_a_move_the_next_wake_reads_the_new_server`).

It sends no request while it holds a lock, and nothing to either server: the writing is the sync's, from the next run on (`a_move_links_users_again_notes_their_marks_and_switches_to_the_new_server`).
A sync run in flight when the move is confirmed holds the gate, so the move waits for it: the run finishes the user in hand, stops before the next, and nothing it read from the old server is written after the switch (`a_sync_in_flight_ends_before_the_switch_and_writes_nothing_after_it`).

### The Jellyfin gate

`AppState::jellyfin_gate` is a second `account_move::RunGate` (`account_move.md`), for the Jellyfin server.
It is held for reading by every run that reads the server and then writes the store, or reads the store and then writes the server: the Jellyfin job's run (`scheduler::jellyfin_job`, from before it takes the client to the list rules' last write, its readings and the writes made from them included), `apply_event` (from its read to its last write) and the users page's link and add of a linked user (`ui.md`).
The reading a write is made from and the write are under that one hold, and the run takes the client once under it, so no move comes between them and no reading of one server is written through another's client.
A page that only reads the server's users, such as the users page drawing its link forms or the Settings page testing a connection, does not hold it.
While a move waits, `RunGate::switch_waiting` is true, and `sync_all` stops at its next user, and its writing before its next item's writes; an event or a link does its one read and write.
Once a move waits, a run holds the gate for at most the read of the user in hand, which on a large server can take minutes, or the requests of the item in hand, then stores what it read and runs the list rules; when that is longer than the bound the move gives up with nothing changed.
No holder takes the gate twice.
No holder waits for the saves lock while it holds the gate, since a move holds both: the readings and the writing take the user-changes lock, read the settings record with `settings::load`, which takes no lock, and write through `Store`.
