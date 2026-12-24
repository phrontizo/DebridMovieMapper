# `account_move.rs`

Moving the library to another debrid account, once an admin has confirmed it on the Settings page (rules 30 to 36 of the settings design, `docs/superpowers/specs/2026-11-29-settings-page-design.md`).
The move forgets the old account's copies and switches to the new account in one step, then asks the new account for the same releases, a few at a time.
It reads nothing from the old account, and after the switch the old account's client gets no call: nothing is deleted there.

## Starting a move

`start(app, debrid, account, against)` takes the provider group's new values, the id of the account the token belongs to and the stored provider group the decision was made against, as the Settings page's confirmation holds them (`ui.md`), and builds the record itself, so a save of another group made while the confirmation waited is kept.
It takes these steps in order:

1. It takes the run gate for writing (`RunGate::switch`), waiting at most `SWITCH_BOUND` (45 s) for the runs in flight to end.
   The bound is under the minute a reverse proxy commonly waits for an answer, so the admin gets the page's busy answer before the proxy's own error.
   When the runs do not end in time it returns `AppError::LibraryBusy` and nothing has changed (`a_move_gives_up_after_the_bound_and_changes_nothing`).
2. It takes the saves lock (`Connections::lock_saves`); the run gate always comes first and the saves lock second, and both are held to the end.
3. It loads the record as it is stored now (`AppState::stored_settings`).
   A record whose provider group is no longer `against`, the group the confirmed decision was made against, changes nothing and gives `Started::ChangedMeanwhile`, so a save of the release search made between the form and its confirmation is never put back (`a_confirmation_after_another_save_of_the_provider_group_moves_nothing`).
   Otherwise it puts `debrid` and `account` in it.
   When the record already names this provider and this account there is nothing to move, and the values are saved as `AppState::change_settings` saves them (`a_token_for_the_account_the_record_names_saves_the_values_and_moves_nothing`).
4. It builds the new clients (`AppState::build_settings`); a client that cannot be built changes nothing.
5. It makes the move's state (`next_state`): an item for each torrent of the library that is asked for (`plan`), and every release a move still running waits for and still asks for, each release once, counted afresh (rule 36, `a_second_move_starts_from_the_copies_held_then_and_the_releases_still_waiting`).
   A torrent is asked for when it holds a title that is on a list or that waits for the designated user, judged over the library's records and those of the releases a move still running waits for (`titles_that_wait`, which a run uses too), so a torrent that holds only titles that are leaving, or titles that came along in a torrent DMM fetched for another title, is left out (rule 44 of the torrent-holds-files design).
   Each item notes whether the torrent was asked for a title that waited for the designated user at that moment (`MoveItem::on_no_list`), and a release carried over from a move still running keeps the note it was given when that move noted it.
   Before first-start setup is finished the state notes nothing, since no list exists yet and setup's library step reads the new account; the old account's records are forgotten all the same (`before_setup_a_move_notes_nothing_and_forgets_the_old_account`).
6. In one store transaction (`Store::begin_account_move`, `store.md`) it stores the state, forgets everything the store keeps for the old account and saves the record; a failure changes nothing (`a_move_that_cannot_build_or_save_changes_nothing`).
   What it forgets includes since when each unfinished torrent has been stuck, so no time the old account's listings counted outlives the switch (`a_switch_leaves_no_stuck_time`).
7. It puts the new clients in place and sets the configuration (`AppState::put_built`), counts the account as changed and forgets what the engine and the repair manager keep by the old account's ids (`AppState::account_changed`), empties the served tree (`tasks::empty_vfs`), and nudges the scan loop and the move's job (`AppState::scan_nudge`).

No request is sent while either lock is held: the token was tested when the form was sent, and Jellyfin is told what went from a task of its own.

`start` does all of this in a task of its own (`in_own_task`), so a request that the browser or a proxy drops leaves the switch either not made or made in whole.
`in_own_task` takes what the work is, which its error line names: a switch to another debrid account or Jellyfin server, a save of the settings record, a record of a connection's identity, or a dismissal of a finished move.
The move to another Jellyfin server runs in it too (`jellyfin_move::move_to_server`, `jellyfin_move.md`), and so do every other write of the record (`AppState::change_settings` and `AppState::record_identity`, `app_state.md`) and `dismiss_finished` (below).
The task logs through its caller's subscriber, so what a switch logs goes where its request's lines go.
When the request goes while its switch still waits for the gate, the switch carries on, since the admin asked for it, and is made or given up within the bound; a switch already writing finishes the swap and the rest (`a_caller_dropped_while_its_switch_waits_leaves_the_switch_whole`, `a_caller_dropped_while_the_transaction_commits_leaves_the_switch_whole`).
A task that panics answers as a save that failed, and the panic is logged at error.

`plan(records, asked_for)` gives a `MoveItem` for each counting torrent in `records` that holds a title in `asked_for`, in the order the records are read: its hash (lowercased) and its whole record as the old account holds it (`MoveItem::record`).
A torrent is noted once, whatever it holds, so a set of several films is one release to ask for and one to count (rule 43, `the_plan_notes_a_set_once_whatever_it_holds`, `a_set_is_asked_for_once_and_counted_once`); two torrents of one title are both noted.
The item's request names the first title the torrent holds that is asked for: a film, or a show by the first episode the torrent holds of it, and the item's origin, episodes and quality are those of that title's copy (`every_copy_becomes_an_item_except_those_of_a_leaving_title`, `a_torrent_is_asked_for_when_it_holds_one_listed_title_among_leaving_ones`, `a_torrent_that_holds_only_leaving_titles_is_not_asked_for`).
An item stored by an earlier build has no record, and is handled as a torrent of the one title its request names, its files unread with the item's episodes and quality (`MoveItem::record_to_write`, `an_item_stored_before_this_build_still_runs`).

After the switch the record holds the new values and the new account's id, the provider holder holds the new account's client, and the tree holds no file, so a read between the switch and the next scan finds no file of the old account and starts no repair (`a_move_notes_the_copies_forgets_them_and_switches_to_the_new_account`).
A file that was already open keeps the address it holds.
If it has to ask again, the instant repair first asks the new account about the old account's torrent id, which names nothing there, and gives up as `Failed`, so nothing is added (`repair.md`); the file comes back once `run_once` brings its release over and the scan serves it.
The scan loop's next tick finds the account changed (`Connections::account_changes`) and starts from an empty scan state, as a fresh process would (`tasks.md`).
With the old identifications forgotten, its first listing of the new account is not suspect, though every copy the library knew is gone from it.
A media server is told the files went, and told of each one again as it comes back.

## The run gate

`RunGate` is an async read-write lock between the runs that read a connection's far side and then act on what they read, and a switch to another far side; its doc comment describes both of its uses.
`AppState::run_gate` is the debrid account's, which this section is about.
The second, `AppState::jellyfin_gate`, does the same for the Jellyfin server, between the runs that read the server and write the store, or the other way round, and a move to another server (`jellyfin_move.md`).
Each run that reads the debrid account and then writes records or sends deletes holds it for reading from its start to its end, and a switch takes it for writing, so no run lists one account and acts after the switch to another (`a_scan_tick_in_flight_ends_before_the_switch_and_acts_on_nothing_after_it`).
A run holds a gate through the `RunHold` that `RunGate::run` gives, until it drops it; `RunHold` is `#[must_use]`, so a bare `run().await;` statement, which would let the hold go at once, draws a warning.
`jellyfin_sync::sync_all` and `jellyfin_sync::sync_and_maintain_lists` take a hold, so a caller with no hold of a gate does not compile (`jellyfin_sync.md`).
The type does not tell one gate from the other, and their one caller, the Jellyfin job, passes its hold of the Jellyfin gate.
The other functions that must run under the run gate, such as `tasks::reconcile_wanted` and `tasks::monitor_episodes`, take the gate itself (`WatchlistRun::gate`), and the jobs that call them hold it.
The holders are a scan tick (`tasks::run_scan_loop`), a reconcile run and an episode run (`scheduler::reconcile_job`, `scheduler::episode_job`), an upgrade pass (`upgrade::run_upgrade_once`), `run_once`, and an instant repair a WebDAV read starts (inside `RepairManager::try_instant_repair`, `repair.md`); a WebDAV read itself does not hold it.
While a switch waits, `RunGate::switch_waiting` is true, and each holder stops at its next checkpoint, so the switch waits only for the work in hand (`an_upgrade_pass_stops_at_its_next_title_when_a_move_is_waiting`).
The lock queues fairly, so a run that asks for it while a switch waits waits behind the switch, and no holder asks for it a second time while it holds it.
Nothing that holds it for reading waits for the saves lock: the scan tick's `AppState::record_identity` only tries that lock.
A task a run spawned and left behind is not held: a detached delete (the scan tick's same-hash duplicate, the delete of a torrent an instant repair replaced) or a notification of Jellyfin.
Such a delete that runs after a switch goes to the new account with the old account's id, and fails there.
The ids of one account do not name torrents of another: TorBox numbers torrents across all its accounts, and Real-Debrid's ids are random strings.

A switch waits at most `SWITCH_BOUND` (45 s).
Once it waits, each holder does at most this much more before it lets go:

- A scan tick finishes the stage in hand.
  It checks after its listing, before each copy `observe` checks, after `observe`, between two identifications, before the account mirror, before each TMDB lookup of the account mirror, before the daily maintenance, and before each title of the maintenance's IMDB backfill and title refresh.
  The mirror's checkpoint matters on the first tick over an account that already holds hundreds of titles, such as the adoption after a move or setup's first read: it asks TMDB once for each new title, at least 100 ms apart.
  A mirror that stops ends the tick, once the titles it brought in are on a list, and the next tick adopts the rest (`tasks::record_mirror_owned`, `the_mirror_stops_before_its_next_lookup_once_a_switch_waits`).
  The longest stage is one copy's check in `observe` (a lookup, a title check and a probe of a few MB, and, for a copy it rejects, the replacement `fail_and_reacquire` fetches: a search, a listing and up to `MAX_ACQUIRE_ATTEMPTS` adds), one identification (one TMDB retry budget during an outage), or one TMDB lookup of the mirror or the maintenance.
  Three stretches have no checkpoint: the listing itself, the read of the missing account and server ids before it (at most 10 seconds), and `refresh_fileless_infos`, which fetches the files of listed torrents whose cached identification lists no video file.
  A maintenance a waiting switch cut short stays due, so the next tick runs it again rather than the next day (`a_maintenance_a_waiting_move_cuts_short_runs_again_at_the_next_tick`).
- A reconcile run finishes one title's removal or fetch, and an episode run one episode's fetch: a search, a listing and an add (`monitor_episodes_stops_before_its_next_episode_when_a_move_is_waiting`).
- An upgrade pass finishes the candidate in hand, whose staging lookups wait up to 15 s and whose wait for a cached copy up to 10 s more, and its probe.
  It checks before each candidate's add, and before each episode's, pack's or season's search, and then ends as for a busy provider, the title's cursor unstamped (`upgrade.md`).
- `run_once` finishes one release: a blacklist read, an add, a lookup and a selection.
- An instant repair waits for the gate and repairs within its own 30 s bound (`an_instant_repair_waits_for_the_gate_inside_its_bound`).

A wait on the provider's rate limiter (`ratelimit.rs`) cannot be cut short: a holder whose call waits there when the switch starts waiting keeps the gate until the limiter lets the call go.
When the work in hand takes longer than the bound, the switch gives up with nothing changed, and the admin gets the busy answer (`ui.md`).

## Another account's token over an empty library

While the library holds no copy, a token for another account is saved with no confirmation (rule 14), but the save changes the account, so `save_over_empty_library(app, change)` guards it as a move is.
`holds_copies` says whether the library counts as holding copies there: it holds an owned record, or a stored move still waits for a release (`waiting_hashes`).
Right after a switch every release waits and the library holds no copy, yet a token for a third account, or for the old one, would carry the waiting releases with it, so it is a move to confirm (`a_save_over_an_empty_library_is_a_move_while_a_move_waits`); the Settings page decides with the same function (`ui.md`), and `Connections::library_in` counts the waiting releases as copies when it lists a new token's account (`connections.md`).
`save_over_empty_library` runs in a task of its own, as `start` does, so `change` owns what it reads.
It takes the run gate for writing within `SWITCH_BOUND` (`EmptyLibrarySave::Busy` otherwise), asks `holds_copies` under it (`HoldsCopy` when a copy arrived or a move waits, for the page to ask for a confirmation), then under the saves lock applies `change` to the record as stored now.
When the record then names another provider or account than it did, the save is a switch as `start` makes it, with the state `next_state` makes, so the old account's leftovers (open staging intents, identifications, removal marks) are forgotten in the same transaction; otherwise it is saved as any other value (`a_token_saved_over_an_empty_library_switches_as_a_move_does`, `a_save_over_an_empty_library_is_a_move_when_a_copy_arrived_and_waits_at_most_the_bound`).

## Bringing the releases over

The move's state, a `MoveState` of the releases still waiting with how many were brought over and how many given up, is one JSON value under the `ui_settings` key `MOVE_KEY` (`load_state`, `save_state`, and `Store::put_move_state` at the end of a run), every field of it and of `MoveItem` read with its default when it is missing.
A state an earlier build stored with a count of copies of several films left in the old account reads without it (rule 43).
A move therefore goes on after a restart: a new `AppState` over the same store goes on with the releases still waiting (rule 36).
A row that is read but does not decode counts as no move, so it stops neither watchlist job nor the page, and the next move writes over it; each reading logs one error that names no value of it (`a_move_state_that_does_not_decode_counts_as_no_move`).
A read that fails is still an error, and ends the run that asked.

`run_once(app)` holds the run gate for reading and reads the state.
While no move waits it returns at once and logs nothing; while no provider or no TMDB key is set it does nothing more, as every job that needs the provider (`Connections::ready_to_run`, `a_run_asks_nothing_while_the_service_is_not_ready`).
Otherwise it reads the records, the lists with the titles leaving, and the new account's listing, and goes through the waiting releases in the order they were noted.
It settles each release whose outcome the store or the listing shows, which costs no request, and asks the new account for at most `RELEASES_PER_RUN` (10) of the rest; it returns how many releases it handled, settled or asked for (`a_run_asks_for_no_more_than_its_limit_and_a_restart_goes_on`).
When one of the reads fails, or the listing is a suspect empty one (`tasks::listing_is_suspect`), it handles nothing and the next run tries again.
The scheduler runs it every `RUN_EVERY` (15 minutes), and at once after a switch (`scheduler.md`).
Each release it asks for costs one add, one lookup and one selection, so a move asks for at most 40 releases an hour: two thirds of TorBox's `createtorrent` limit of about 60 a window (`docs/design/providers.md`), leaving the rest to the watchlist jobs' own fetches, and far below Real-Debrid's 250 requests a minute.
A move of 500 releases takes 50 runs to ask for them all, the first at the switch and the last about twelve hours later, and each is then checked as any fetched copy is.

For each waiting release, against what the library holds (rules 32 to 34, `a_run_brings_over_what_the_new_account_supplies_and_gives_up_the_rest`):

- A release whose torrent has a record that gives a copy counts as brought over when the record is `Verified`, and waits for its check, not handled, while it is `Pending`.
- A release that names nothing is given up.
- A release on the blacklist of a title its torrent holds is given up: a check rejected it, either before the move or as `observe` checked it in the new account, deleted it there and blacklisted it (`acquire.md`), fetching another release for the title unless it is leaving.
- A release the new account already holds, as after a move back to the old account, is not added, whatever the lists hold now.
  One DMM fetched gets the record its torrent had, `Pending` and added at that moment (rule 45, `a_release_already_in_the_new_account_gets_its_record_and_no_add_off_every_list`, `a_move_back_keeps_each_records_origin_and_placements`).
  It then waits for its check as one the move added does: `observe` names its files as the new account lists them and never sets it aside as a set, so the films that only came along in a set DMM fetched go on no list (`a_set_dmm_fetched_that_the_new_account_holds_keeps_its_came_along_films_off_every_list`).
  One added directly counts as brought over with no record, and the account mirror takes it up as added directly and unchecked, as before the move: it is the user's own, and a failed check would delete what may be their only copy (`a_hand_added_torrent_a_move_back_finds_is_taken_up_unchecked_and_never_deleted`).
  The account mirror records no release the move still waits for, so a scan tick that lists one before the run does leaves it alone, and a torrent the new account holds that the move did not ask for is the mirror's, as any copy added to the library directly is (`account-mirror.md`, `a_torrent_the_new_account_holds_that_the_move_did_not_ask_for_is_left_to_the_mirror`).
- An item an earlier build stored whose show request names no episode is given up, as that build gave it up.
  A torrent with a record is never given up for that.
- A release is given up when no title its torrent holds is on a list now, unless it was asked for a title that waited for the designated user and holds a title that still waits (`still_asked_for`).
  A title waits while it is on no list, has no leaving time, and a torrent holds it as its own: one in the new account or one the move still waits for (`titles_that_wait`).
  The move notes torrents by the same function, so a torrent noted for a title that only came along in it, while another torrent holds that title as its own, is asked for at the run too (`a_torrent_that_holds_a_title_waiting_in_another_is_asked_for_at_the_run`).
  Such a release is asked for, and the list maintenance gives the title to the designated user (`watchlists.md`), so the library keeps it as it did before the move (`a_title_on_no_list_is_asked_for_only_when_it_was_on_none_when_the_move_started`).
  An item noted for titles on a list only is given up once they have all left every list, though a title that left may have lost its leaving time while the library held no copy of it.
- A release an admin turned away is given up only when it is turned away for every slot it would fill and another copy fills each of them (rule 30 of the releases design, `turned_away_and_needed_nowhere`).
  Its slots are those of the titles it is still asked for, read as `still_asked_for` reads them: a film's, or each episode it holds of a show.
  Another copy fills a slot when its record in the new account is `Verified`, holds the slot and is not turned away for it, and the new account still lists its torrent (`a_turned_away_release_is_brought_over_when_the_other_copy_has_lapsed`).
  A release with no turned-away row is never given up by this check (`a_release_not_turned_away_is_never_given_up_as_turned_away`).
  A release that still fills a slot is brought over, since a turned-away copy keeps serving until a replacement passes (rule 25).
  The reading is per title and episode, so a pack turned away for one episode, or a set turned away for one film, is brought over for the others (`a_release_turned_away_for_everything_it_holds_and_filling_no_slot_is_given_up`, `a_turned_away_release_that_still_fills_a_slot_is_brought_over`, `a_set_turned_away_for_one_film_is_brought_over_for_the_others`, `a_pack_turned_away_for_one_episode_is_brought_over`).
  A release the new account already holds is handled above and never given up for this.
  A run reads the turned-away table once, and when the read fails it logs at warn and handles nothing until the next run (`a_run_handles_nothing_while_the_turned_away_releases_cannot_be_read`).
- Any other release is added through the path a fetched copy takes (`AcquisitionEngine::add_release`): the listing read first, so nothing adds a hash already in the account, and a staging intent claimed before the add, so the account mirror does not take the torrent up before its record is written.
  The record written is the torrent's record as the old account held it, `Pending` and added at that moment (rule 45, `the_new_record_keeps_how_it_arrived_its_placements_and_its_qualities`): how the torrent arrived, what DMM fetched it for, its titles, and each file with its placement and quality.
  Only the episodes of a show whose numbering changed since the switch are placed again (below).
  The same hash holds the same files, but Real-Debrid lists a torrent's files without the torrent's own folder and TorBox with it, while the tree matches a placement to a listed file by its exact path.
  So the record's files are named as the new account lists them (ruling 25, `TorrentRecord::name_files_as_listed`): at the add when it returns the file list, else when `observe` first has it (`a_set_moved_to_the_other_debrid_service_keeps_a_folder_for_each_film`, `a_moved_set_listed_only_after_the_add_is_named_as_listed_by_observe`).
  The readings and the kept files stored under the hash are named so at the same two moments (`Store::name_languages_as_listed`).
  Each file is matched by its path, else by its name and size, and keeps its placement and quality under the listed path; a file the new listing does not hold is dropped with its placement, as a file no longer listed is.
  Within one service the paths are the same, and nothing is renamed.
  The add selects the files the record holds, so on Real-Debrid the new account holds what the old one did, and `observe` selects the same files when the add's selection did not take.
  `observe` checks a torrent DMM fetched as any fetched copy, and one added directly by the largest copy of the first title it holds that is on a list (decision 5, `acquire.md`).
  A torrent the move brought over is never set aside as a set, whether DMM fetched it or not, since the old account had accepted it and it may hold other titles that are kept (ruling 25, `acquire::a_moved_set_dmm_fetched_is_checked_and_kept_while_a_single_is_untried`).
  A torrent with no copy to check, such as a season pack whose files all sit beside the show, is brought over unchecked: once the new account holds all of it, `observe` marks it `Verified` with the quality of its copy unchecked (`a_torrent_with_no_copy_to_check_is_brought_over_unchecked`).
  A pack whose files are unread is checked by the first episode its record knows it holds, else by the first its listing names, and is unchecked only when the listing names none (`acquire::observe_checks_a_moved_unread_pack_by_its_first_episode`).
  As after any fetch, a title that was on a list when the run read the lists and whose last entry left while the add ran starts leaving; a title that waits for the designated user, or that only came along, starts none.
  An add the account refuses for the release, a 4xx other than 401, 403, 408 and 429 (`provider::refused_for_the_release`), gives the release up at once, and it is not asked for again (rule 33).
  An add that fails with no refusal (a 5xx, a 408, no answer) leaves the release waiting, counts against the run's limit and counts one failed add, as a 401 or a 403 counted against the release does (below); the release's `MAX_FAILED_ADDS`th (3) failed add gives it up (`only_a_refusal_gives_a_release_up_at_once_and_three_failed_adds_give_it_up`).
  An add the provider reports busy or throttled ends the run with the release still waiting.

A release can wait in the move while a show it holds comes into force by other episode numbers (`renumber.md`), and the first deploy of the numbering build brings every show into force.
So before it writes a record, at the add or for a release the new account holds already, the run places the record's files of each show again by the numbering in force (ruling 26 of the episode numbering plan, `renumber::placed_by_numbers_in_force`).
It reads the numberings for each release it handles, so a translation that comes into force during a run places the run's later releases of that show, and none of their adds is deleted again (`a_translation_in_force_after_the_runs_first_item_places_the_next`).
It reads the files from the record as one listing, with the release's corrections, so a corrected file stays where its correction put it.
A record whose files are unread is written as it is, and the scan places its files.
When the release's corrections cannot be read, it waits for the next run.
The record is written through `Store::put_torrent_if_absent_by`, so it is written only while each of those numberings is still in force (`a_record_the_move_writes_is_placed_by_the_numbers_in_force`).
When one changes while the release's add runs, nothing is written: the add is deleted again as an add whose record was not written (`AcquisitionEngine::add_release_by`), and the release waits for the next run, which places it by the new numbers (`a_record_placed_by_numbers_no_longer_in_force_waits_for_the_next_run`).
A release the new account holds already is placed and written with no request between them, and a write refused all the same, with nothing added or deleted, leaves it for the next run too (`a_held_release_placed_by_numbers_no_longer_in_force_waits_for_the_next_run`).

A 401 or a 403 can be about the token or the account (a subscription that lapsed, a limit of the plan, TorBox's passing `AUTH_ERROR`) or about the release, and one answer does not say which.
The run therefore sets the release aside and goes on; the refused add counts against the run's limit, as any add does.
An add in the same run that the account takes, or refuses for its own release, shows that the account takes adds, whether it came before the refusal or after it, so the refusal was about the release and counts one failed add, at once when that add came first (`a_refusal_after_an_add_taken_in_the_same_run_counts_at_once`, `a_refusal_then_an_add_taken_counts_a_failed_add_and_the_run_goes_on`, `a_refusal_then_a_refusal_of_the_next_release_counts_a_failed_add`).
An add the account takes but whose record the store does not write counts as an add taken, and against the run's limit, since it cost a request (`an_add_taken_whose_record_is_not_written_counts_as_asked_for`).
Two adds refused with a 401 or a 403 since the run's last add taken or refused for its own release, or since its start when it had neither, end the asking for the run, and one warning says so; the rest of the list is still walked with no add, to learn whether another release needs one (`two_refusals_with_no_add_taken_end_the_asking_and_count_nothing`, `a_lapse_in_the_middle_of_a_run_counts_against_two_releases_at_most`, `an_add_taken_between_refusals_starts_their_count_again`, `an_add_refused_for_its_own_release_between_refusals_starts_their_count_again`).
An add that fails with no refusal (a 5xx, a 408, no answer) leaves that count as it is: it neither starts it again nor adds to it.
What a refusal counts does not depend on this: after an add taken or refused for its own release it counts at once, and with neither before it, it waits for one later in the run or for the run's end.
A run with no add taken or refused for its own release counts one failed add against each release set aside only when it walked the whole list and no other release needs an add, since nothing is left to compare them with (`the_last_release_refused_with_a_403_is_given_up_after_three_runs`, `an_account_that_refuses_every_add_gives_up_the_last_two_after_three_runs`).
Otherwise it counts nothing: when another release needs an add (one past the run's limit or the end of its asking, one whose add could not start, or one whose add failed with no refusal and was not given up by that failure), or when a busy provider or a waiting switch cut the run short (`a_refusal_then_an_add_that_fails_leaves_it_undecided`, `a_refusal_counts_when_the_add_that_failed_after_it_gave_its_release_up`, `a_refusal_at_the_runs_limit_counts_nothing_and_the_next_run_asks_for_the_others_first`, `a_run_cut_short_counts_nothing_and_the_refused_release_moves_behind`).
Every release a 401 or a 403 refused in the run, and still waiting at its end, then moves behind the rest of the list, in the order it was refused, whatever was decided about it, so the next run starts with the others.

What the rule gives:

- An account that refuses every add loses no release while three or more releases still need an add (`an_account_that_refuses_every_add_gives_up_none_of_five_and_turns_the_list`).
  With one or two left, three runs give them up.
- A lapse in the middle of a run counts a failed add against two releases at most (`a_lapse_in_the_middle_of_a_run_counts_against_two_releases_at_most`).
- In a run, an account that refuses adds is sent at most two that it refuses with a 401 or a 403 after the last add it took or refused for its own release, and at most two in a run with neither.
  An add that fails with no refusal does not count towards those two, so such adds can come between them.
- A release the account refuses for its own sake is given up after three runs in which the account took another add, or as one of the last two (`two_releases_refused_for_their_own_sake_hold_no_move_up`, `a_release_refused_with_a_403_in_three_runs_is_given_up_and_the_move_goes_on`).
- The cost: two releases refused for their own sake, one after the other, end the asking for that run, so the releases behind them are asked for one run later (`two_refusals_after_an_add_taken_end_the_asking_and_the_next_run_asks_for_the_rest`, `two_refused_releases_at_the_head_let_the_others_be_asked_for_next_run`).
  Several such releases met one after another hold the releases behind them up one run for every two, once, since they then move behind the rest.
- A move ends, except in one case: three or more releases are left and every add is refused.
  Then it waits, as it must for an account whose subscription lapsed.

While a release waits, the marks of its picks wait with it (ruling 159 of the points plan).
When another copy of the film or episode reaches the new account first and takes the slot, the pick ends, as it does whenever another release takes its slot.
A mark an older build made above its highest resolution stays stored and holds nothing (`store.md`), and a picked copy of a resolution on "Never" does not get the slot back from an allowed copy (`a_copy_that_arrives_before_a_pick_on_never_keeps_its_slot_in_another_account`).
The picks of a release that is given up end in the write that notes it (`Store::put_move_state`, `the_pick_of_a_release_the_move_gives_up_ends`).
A release is given up once and leaves the state; its title, if still on a list, is then fetched by the list rules as any listed title the library lacks.
While a release waits, it counts as a copy coming in for every title its torrent holds (rule 45): the reconcile run fetches none of them and the episode monitor none of its shows (`waiting_titles`, `tasks.md`, `the_reconcile_run_fetches_a_given_up_title_and_not_a_waiting_one`, `while_it_comes_in_it_counts_for_every_title_it_holds`).
Once it is added, its `Pending` record holds them all, so a fetch for any of them finds it and adds nothing.
The upgrade pass does not visit those titles either, since upgrading the copies that have arrived would make the ones still to come redundant (`upgrade.md`, `a_title_whose_release_waits_in_a_move_is_not_visited`).
A copy keeps the quality its old record held, since it is the same release with the same files.
When `observe` records the torrent `Verified`, the check's `unverified` mark reaches the copy of the record's primary title only: the title DMM fetched it for, else its first title.
When the title checked is the primary one, as for every torrent DMM fetched and every torrent of one title, that copy is marked cached and takes the check's mark (`a_run_brings_over_what_the_new_account_supplies_and_gives_up_the_rest`).
When a torrent added directly is checked by another title, the first one on a list, the primary title's copy is marked cached and keeps its own mark, and the checked title's copy keeps the quality it came with, its mark included, so the check's result is written nowhere.
A torrent settled unchecked has the primary title's copy marked unchecked, and its other copies keep their marks.
Which title a torrent added directly is checked by depends on the lists when `observe` reaches it: a torrent asked for only because a title it holds waits for the designated user is settled unchecked when `observe` reaches it before the list maintenance has put that title on a list, and checked by that title's copy when it reaches it after.
The state is written back only when the run handled something.
A write that fails leaves the next run to find the same outcomes again in the store, except that a release the account refused is asked for once more, and a failed add is not counted.

## The Settings page

`is_shown` says whether a state is a move to show: one with releases waiting, or a finished one that brought something over or gave something up.
`dismiss_finished`, under the saves lock, replaces a finished move with one that shows nothing, and leaves a move still running as it is (`only_a_finished_move_is_dismissed`).
It takes the lock and hands the hold to a task of its own (`in_own_task`), which reads the move and writes it, so a request the browser drops while the write commits still leaves the move dismissed, and a save or a switch sent meanwhile waits for the write (`a_dismissal_dropped_while_it_commits_is_made_whole_and_a_save_waits_for_it`).
The page's line and its button are `ui.md`'s.

## Logging

The module logs counts, the first eight characters of release hashes and TMDB ids, never a token, an address or an account id.
A switch logs at info how many releases wait, and each run that handled something how many were brought over, given up and still wait.
`AcquisitionEngine::add_release` already logs at warn every add that fails, refused or not (`acquire.md`).
Besides that, a 401 or a 403 logs a line at debug here, and one counted against its release a line at info with the first eight characters of the release's hash, the status and its count of failed adds out of `MAX_FAILED_ADDS`, adding "given up" at the last.
When a second add is refused with a 401 or a 403 since the run's last add taken or refused for its own release, one warning says that the new account refused two adds in this run since it last took an add or refused one for its release ("and took none" when the run had neither), that this points to the token or the account, and that no more adds are sent this run.

## Tests

`after_a_move_no_job_calls_the_old_account` runs every job of the service after a switch, the scan, the reconcile run, the episode monitor, the upgrade pass and the move's own run, until each has listed the new account, and finds that the old account's client got no call after the switch.
The live test `lifecycle_move_brings_sintel_over_*` (`development.md`) runs `run_once` against the account in `.env` with one waiting release, Sintel's.
The holder holds the test's one client wrapped in `OwnAddsOnlyProvider`, which records the id of every add, so the cleanup deletes Sintel by id whatever a listing shows.
