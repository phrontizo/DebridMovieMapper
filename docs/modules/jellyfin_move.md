# `jellyfin_move.rs`

Moves the service to another Jellyfin server (`move_to_server`), and writes to a new server the stored watch state still to be written to it after a move or a link there (`write_outstanding`), which `jellyfin_sync::sync_all` runs from each user's reading.
`sync_all`, `updates_for`, `full_read_due` and `apply_event`, named below, are in `jellyfin_sync.rs` (`jellyfin_sync.md`).

## Writing the stored watch state to a new server

After a move to another server, or a link on a server other than the one a user's state was read from, the user's stored marks are noted as still to be written (`TitleWatch::unwritten`, `watch_state.md`).
`sync_all` writes them (rules 39 to 43 of the settings design): for each user it reads, once that reading is stored, `write_outstanding` writes from it to the server the settings record names, read once at the start of the run.
The writes need Jellyfin 10.9 or later (`jellyfin_client::WRITES_FROM`, `jellyfin_client.md`), and the Settings page refuses a move to an older server (`ui.md`).
`write_outstanding` is the only caller of `JellyfinClient::mark_played` and `JellyfinClient::set_resume`, and it never marks an item unplayed or deletes anything on the server.
It sends no read of its own, and nothing with no server named in the record or for a user with nothing unwritten for that server (`Store::unwritten_items`).
When the user's stored watch state cannot be read it sends nothing for that user in that run, and says so at warn.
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
So after a run that wrote anything, the job's next wake reads in full whatever events arrived, also when another user's read failed in that run, and once a run writes nothing the back-off applies as before (`a_wake_after_a_run_that_wrote_reads_in_full_whatever_events_arrived`, `a_run_that_wrote_forgets_its_last_full_read_though_a_read_failed`, `scheduler.md`).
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
   It also sets `AppState::jellyfin_events` to none, since the events applied so far were the old server's, and notes the move (`Connections::note_server_move`).
   The Jellyfin job's next wake takes the note and forgets its last full read, so it reads the new server in full, whatever it remembers of that read and whatever events the new server sent since the move (`after_a_move_the_next_wake_reads_the_new_server`, `the_wake_after_a_move_reads_the_new_server_whatever_the_job_remembered`).

It sends no request while it holds a lock, and nothing to either server: the writing is the sync's, from the next run on (`a_move_links_users_again_notes_their_marks_and_switches_to_the_new_server`).
A sync run in flight when the move is confirmed holds the gate, so the move waits for it: the run finishes the user in hand, stops before the next, and nothing it read from the old server is written after the switch (`a_sync_in_flight_ends_before_the_switch_and_writes_nothing_after_it`).

### The Jellyfin gate

`AppState::jellyfin_gate` is a second `account_move::RunGate` (`account_move.md`), for the Jellyfin server.
It is held for reading by every run that reads the server and then writes the store, or reads the store and then writes the server: the Jellyfin job's run (`scheduler::jellyfin_job`, from before it takes the client to the list rules' last write, its readings and the writes made from them included), `apply_event` (from its read to its last write), the users page's link and add of a linked user, and setup's confirmation, from its watch reading to its store write (`ui.md`).
The reading a write is made from and the write are under that one hold, and the run takes the client once under it, so no move comes between them and no reading of one server is written through another's client.
A page that only reads the server's users, such as the users page drawing its link forms or the Settings page testing a connection, does not hold it.
While a move waits, `RunGate::switch_waiting` is true, and `sync_all` stops at its next user, and its writing before its next item's writes; an event or a link does its one read and write.
Once a move waits, a run holds the gate for at most the read of the user in hand, which on a large server can take minutes, or the requests of the item in hand, then stores what it read and runs the list rules; when that is longer than the bound the move gives up with nothing changed.
No holder takes the gate twice.
No holder waits for the saves lock while it holds the gate, since a move holds both: the readings and the writing take the user-changes lock, read the settings record with `settings::load`, which takes no lock, and write through `Store`.
