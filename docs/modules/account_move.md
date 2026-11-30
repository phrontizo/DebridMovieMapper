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
5. It makes the move's state (`next_state`): every owned record as an item (`plan`), and every release a move still running waits for, each release once, less those of a title that is leaving, counted afresh (rule 36, `a_second_move_starts_from_the_copies_held_then_and_the_releases_still_waiting`).
   Each item an owned record gives notes whether its title is on no list at that moment (`MoveItem::on_no_list`), and a release carried over from a move still running keeps the note it was given when that move noted it.
   A film's copy whose release holds several films is left out and counted (`MoveState::several_films_left`), as `plan` below describes; the stored identifications that tell such a release are read here, before the transaction forgets them (`Store::try_all_matches`).
   Before first-start setup is finished the state notes nothing, since no list exists yet and setup's library step reads the new account; the old account's records are forgotten all the same (`before_setup_a_move_notes_nothing_and_forgets_the_old_account`).
6. In one store transaction (`Store::begin_account_move`, `store.md`) it stores the state, forgets everything the store keeps for the old account and saves the record; a failure changes nothing (`a_move_that_cannot_build_or_save_changes_nothing`).
7. It puts the new clients in place and sets the configuration (`AppState::put_built`), counts the account as changed and forgets what the engine and the repair manager keep by the old account's ids (`AppState::account_changed`), empties the served tree (`tasks::empty_vfs`), and nudges the scan loop and the move's job (`AppState::scan_nudge`).

No request is sent while either lock is held: the token was tested when the form was sent, and Jellyfin is told what went from a task of its own.

`start` does all of this in a task of its own (`in_own_task`), so a request that the browser or a proxy drops leaves the switch either not made or made in whole.
`in_own_task` takes what the work is, which its error line names: a switch to another debrid account or Jellyfin server, a save of the settings record, a record of a connection's identity, or a dismissal of a finished move.
The move to another Jellyfin server runs in it too (`jellyfin_move::move_to_server`, `jellyfin_move.md`), and so do every other write of the record (`AppState::change_settings` and `AppState::record_identity`, `app_state.md`) and `dismiss_finished` (below).
The task logs through its caller's subscriber, so what a switch logs goes where its request's lines go.
When the request goes while its switch still waits for the gate, the switch carries on, since the admin asked for it, and is made or given up within the bound; a switch already writing finishes the swap and the rest (`a_caller_dropped_while_its_switch_waits_leaves_the_switch_whole`, `a_caller_dropped_while_the_transaction_commits_leaves_the_switch_whole`).
A task that panics answers as a save that failed, and the panic is logged at error.

`plan(owned, leaving)` turns each owned record into a `MoveItem`: its hash (lowercased), its request, its provenance, the episodes it supplies and its quality, in the order the records are read, leaving out a copy whose title is leaving (rule 30); two copies of one title are both noted.
A show request that names no episode, as an account-mirror season pack's does, names the first episode the copy supplies instead, since `observe` checks a show's copy by the file of its requested episode (`every_copy_becomes_an_item_except_those_of_a_leaving_title`).

A film's copy whose release holds several films (more than one selected video of feature size, `tasks::multi_feature_hashes` over the stored identifications) is left out of the plan and counted (`Plan::several_films`).
The account mirror records such a copy as one film's copy, and the rest of the service protects it: the watchlist rule exempts its film from removal, and the upgrade engine keeps it out of the movie path.
Brought over, it would be added to the new account and checked there, and `observe` would reject it as a pack of several films, delete it there, blacklist it for the one recorded film and fetch a single film in its place, so the other films would leave the library.
The move therefore adds nothing, deletes nothing, blacklists nothing and fetches nothing for such a copy, and it stays in the old account, which a move never deletes from.
An admin can add it to the new account by hand, and the account mirror then takes it up as it takes up anything already in an account.
The film it was recorded for has no copy in the new account and does not wait in the move, so while it is on a list the list rules fetch it as any listed title the library lacks.
A show's copy is never left out for this, since a season pack holds several feature-sized files by nature, and a copy of several films whose title is leaving is left out as a leaving one and not counted (`the_plan_leaves_a_copy_of_several_films_out_and_counts_it`, `a_move_sends_no_add_for_a_copy_of_several_films_and_counts_it`).
`several_films_left_out` gives the count a move made now would leave out, for the confirmation page (`ui.md`).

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

The move's state, a `MoveState` of the releases still waiting with how many were brought over, how many given up and how many copies of several films were left in the old account, is one JSON value under the `ui_settings` key `MOVE_KEY` (`load_state`, `save_state`), every field of it and of `MoveItem` read with its default when it is missing.
A move therefore goes on after a restart: a new `AppState` over the same store goes on with the releases still waiting (rule 36).
A row that is read but does not decode counts as no move, so it stops neither watchlist job nor the page, and the next move writes over it; each reading logs one error that names no value of it (`a_move_state_that_does_not_decode_counts_as_no_move`).
A read that fails is still an error, and ends the run that asked.

`run_once(app)` holds the run gate for reading and reads the state.
While no move waits it returns at once and logs nothing; while no provider or no TMDB key is set it does nothing more, as every job that needs the provider (`Connections::ready_to_run`, `a_run_asks_nothing_while_the_service_is_not_ready`).
Otherwise it reads the owned records, the lists with the titles leaving, and the new account's listing, and goes through the waiting releases in the order they were noted.
It settles each release whose outcome the store or the listing shows, which costs no request, and asks the new account for at most `RELEASES_PER_RUN` (10) of the rest; it returns how many releases it handled, settled or asked for (`a_run_asks_for_no_more_than_its_limit_and_a_restart_goes_on`).
When one of the reads fails, or the listing is a suspect empty one (`tasks::listing_is_suspect`), it handles nothing and the next run tries again.
The scheduler runs it every `RUN_EVERY` (15 minutes), and at once after a switch (`scheduler.md`).
Each release it asks for costs one add, one lookup and one selection, so a move asks for at most 40 releases an hour: two thirds of TorBox's `createtorrent` limit of about 60 a window (`docs/design/providers.md`), leaving the rest to the watchlist jobs' own fetches, and far below Real-Debrid's 250 requests a minute.
A move of 500 releases takes 50 runs to ask for them all, the first at the switch and the last about twelve hours later, and each is then checked as any fetched copy is.

For each waiting release, against what the library holds (rules 32 to 34, `a_run_brings_over_what_the_new_account_supplies_and_gives_up_the_rest`):

- A release whose copy is `Verified` counts as brought over, and one whose copy is still `Pending` waits for its check and is not handled.
- A release that names nothing is given up.
- A release on its title's blacklist is given up: a check rejected it, either before the move or as `observe` checked its copy in the new account, deleted it there and blacklisted it (`acquire.md`), fetching another release for the title unless it is leaving.
- A release the new account already holds counts as brought over with no add, whatever the lists hold now, for the account mirror to adopt like any copy added to the library directly (rule 34, `account-mirror.md`, `a_release_already_in_the_new_account_counts_as_brought_over_off_every_list`).
- A show request that names no episode cannot be checked and is given up.
- A release whose title is on no list now is given up when its title was on a list when the move noted it (its last entry has left since) or has a leaving time now.
  One whose title was on no list when the move noted it, and has no leaving time, is asked for: the list maintenance gives such a title to the designated user (`watchlists.md`), so the library keeps it as it did before the move (`a_title_on_no_list_is_asked_for_only_when_it_was_on_none_when_the_move_started`).
- Any other release is added through the path a fetched copy takes (`AcquisitionEngine::add_release`): the listing read first, so nothing adds a hash already in the account, a staging intent claimed, and a `Pending` copy recorded with the release's request, provenance, episodes and quality, which `observe` checks and settles as any fetched copy (rule 32).
  As after any fetch, a title whose last entry left while the add ran starts leaving; a title that was on no list when the move noted it starts none.
  An add the account refuses for the release, a 4xx other than 401, 403, 408 and 429 (`ConnectionFailure::Refused`), gives the release up at once, and it is not asked for again (rule 33).
  An add that fails with no refusal (a 5xx, a 408, no answer) leaves the release waiting, counts against the run's limit and counts one failed add, as a 401 or a 403 counted against the release does (below); the release's `MAX_FAILED_ADDS`th (3) failed add gives it up (`only_a_refusal_gives_a_release_up_at_once_and_three_failed_adds_give_it_up`).
  An add the provider reports busy or throttled ends the run with the release still waiting.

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

A release is given up once and leaves the state; its title, if still on a list, is then fetched by the list rules as any listed title the library lacks.
While a release waits, the reconcile run does not fetch its title and the episode monitor does not fetch its show (`waiting_titles`, `tasks.md`, `the_reconcile_run_fetches_a_given_up_title_and_not_a_waiting_one`).
The upgrade pass does not visit its title either, since upgrading the copies that have arrived would make the ones still to come redundant (`upgrade.md`, `a_title_whose_release_waits_in_a_move_is_not_visited`).
A copy is recorded `Pending` with the quality its old record held, since it is the same release with the same files, and `observe` keeps the check's `unverified` mark on it when it records the copy `Verified` (`a_run_brings_over_what_the_new_account_supplies_and_gives_up_the_rest`).
The state is written back only when the run handled something.
A write that fails leaves the next run to find the same outcomes again in the store, except that a release the account refused is asked for once more, and a failed add is not counted.

## The Settings page

`is_shown` says whether a state is a move to show: one with releases waiting, or a finished one that brought something over, gave something up or left a copy of several films in the old account.
`dismiss_finished`, under the saves lock, replaces a finished move with one that shows nothing, and leaves a move still running as it is (`only_a_finished_move_is_dismissed`).
It takes the lock and hands the hold to a task of its own (`in_own_task`), which reads the move and writes it, so a request the browser drops while the write commits still leaves the move dismissed, and a save or a switch sent meanwhile waits for the write (`a_dismissal_dropped_while_it_commits_is_made_whole_and_a_save_waits_for_it`).
The page's line and its button are `ui.md`'s.

## Logging

The module logs counts, release hashes and TMDB ids, never a token, an address or an account id.
A switch logs at info how many releases wait, and each run that handled something how many were brought over, given up and still wait.
`AcquisitionEngine::add_release` already logs at warn every add that fails, refused or not (`acquire.md`).
Besides that, a 401 or a 403 logs a line at debug here, and one counted against its release a line at info with the release's hash, the status and its count of failed adds out of `MAX_FAILED_ADDS`, adding "given up" at the last.
When a second add is refused with a 401 or a 403 since the run's last add taken or refused for its own release, one warning says that the new account refused two adds in this run since it last took an add or refused one for its release ("and took none" when the run had neither), that this points to the token or the account, and that no more adds are sent this run.

## Tests

`after_a_move_no_job_calls_the_old_account` runs every job of the service after a switch, the scan, the reconcile run, the episode monitor, the upgrade pass and the move's own run, until each has listed the new account, and finds that the old account's client got no call after the switch.
The live test `lifecycle_move_brings_sintel_over_*` (`development.md`) runs `run_once` against the account in `.env` with one waiting release, Sintel's.
The holder holds the test's one client wrapped in `OwnAddsOnlyProvider`, which records the id of every add, so the cleanup deletes Sintel by id whatever a listing shows.
