# `account_move.rs`

Moving the library to another debrid account, once an admin has confirmed it on the Settings page (rules 30 to 36 of the settings design, `docs/superpowers/specs/2026-11-29-settings-page-design.md`).
The move forgets the old account's copies and switches to the new account in one step, then asks the new account for the same releases, a few at a time.
It reads nothing from the old account, and after the switch the old account's client gets no call: nothing is deleted there.

## Starting a move

`start(app, debrid, account)` takes the provider group's new values and the id of the account the token belongs to, as the Settings page's confirmation holds them (`ui.md`), and builds the record itself, so a save of another group made while the confirmation waited is kept.
It takes these steps in order:

1. It takes the run gate for writing (`RunGate::switch`), waiting at most `SWITCH_BOUND` (60 s) for the runs in flight to end.
   When they do not end in time it returns `AppError::LibraryBusy` and nothing has changed (`a_move_gives_up_after_the_bound_and_changes_nothing`).
2. It takes the saves lock (`Connections::saves`); the run gate always comes first and the saves lock second, and both are held to the end.
3. It loads the record as it is stored now (`AppState::stored_settings`) and puts `debrid` and `account` in it.
   When the record already names this provider and this account there is nothing to move, and the values are saved as `AppState::change_settings` saves them (`a_token_for_the_account_the_record_names_saves_the_values_and_moves_nothing`).
4. It builds the new clients (`AppState::build_settings`); a client that cannot be built changes nothing.
5. It makes the move's state (`next_state`): every owned record as an item (`plan`), and every release a move still running waits for, each release once, less those of a title that is leaving, counted afresh (rule 36, `a_second_move_starts_from_the_copies_held_then_and_the_releases_still_waiting`).
   Before first-start setup is finished the state notes nothing, since no list exists yet and setup's library step reads the new account; the old account's records are forgotten all the same (`before_setup_a_move_notes_nothing_and_forgets_the_old_account`).
6. In one store transaction (`Store::begin_account_move`, `store.md`) it stores the state, forgets everything the store keeps for the old account and saves the record; a failure changes nothing (`a_move_that_cannot_build_or_save_changes_nothing`).
7. It puts the new clients in place and sets the configuration (`AppState::put_built`), counts the account as changed and forgets what the engine and the repair manager keep by the old account's ids (`AppState::account_changed`), empties the served tree (`tasks::empty_vfs`), and nudges the scan loop and the move's job (`AppState::scan_nudge`).

No request is sent while either lock is held: the token was tested when the form was sent, and Jellyfin is told what went from a task of its own.
`plan(owned, leaving)` turns each owned record into a `MoveItem`: its hash (lowercased), its request, its provenance and the episodes it supplies, in the order the records are read, leaving out a copy whose title is leaving (rule 30); two copies of one title are both noted.
A show request that names no episode, as an account-mirror season pack's does, names the first episode the copy supplies instead, since `observe` checks a show's copy by the file of its requested episode (`every_copy_becomes_an_item_except_those_of_a_leaving_title`).

After the switch the record holds the new values and the new account's id, the provider holder holds the new account's client, and the tree holds no file, so a read between the switch and the next scan finds no file of the old account and starts no repair (`a_move_notes_the_copies_forgets_them_and_switches_to_the_new_account`).
A file that was already open keeps the address it holds; if it has to ask again, the usual repair adds its release to the new account, and `run_once` later finds it there and counts it as brought over.
The scan loop's next tick finds the account changed (`Connections::account_changes`) and starts from an empty scan state, as a fresh process would (`tasks.md`).
With the old identifications forgotten, its first listing of the new account is not suspect, though every copy the library knew is gone from it.
A media server is told the files went, and told of each one again as it comes back.

## The run gate

`RunGate` is an async read-write lock on `AppState::run_gate`.
Each run that reads the debrid account and then writes records or sends deletes holds it for reading from its start to its end, and a switch takes it for writing, so no run lists one account and acts after the switch to another (`a_scan_tick_in_flight_ends_before_the_switch_and_acts_on_nothing_after_it`).
The holders are a scan tick (`tasks::run_scan_loop`), a reconcile run and an episode run (`scheduler::reconcile_job`, `scheduler::episode_job`), an upgrade pass (`upgrade::run_upgrade_once`), `run_once`, and an instant repair a WebDAV read starts (`dav_fs`, around `RepairManager::try_instant_repair` only); a WebDAV read itself does not hold it.
While a switch waits, `RunGate::switch_waiting` is true: the upgrade pass, the reconcile run, the episode run and `run_once` stop at their next title or release, and a scan tick ends at its next stage, so the switch waits only for the work in hand (`an_upgrade_pass_stops_at_its_next_title_when_a_move_is_waiting`).
The lock queues fairly, so a run that asks for it while a switch waits waits behind the switch, and no holder asks for it a second time while it holds it.
Nothing that holds it for reading waits for the saves lock: the scan tick's `AppState::record_identity` only tries that lock.
A task a run spawned and left behind is not held: a detached delete (the scan tick's same-hash duplicate, the delete of a torrent an instant repair replaced) or a notification of Jellyfin.
Such a delete that runs after a switch goes to the new account with the old account's id, and fails there.

A switch waits at most a minute, and in ordinary running no holder keeps it waiting that long.
A scan tick holds the gate for its identity read (10 s at most), its listing, and then each stage up to the next check: after the listing, after `observe`, between two identifications, before the account mirror and before the daily maintenance.
The longest of those stages are `observe` over the copies still being checked (a lookup, a title check and a probe of a few MB each), one identification (one TMDB retry budget during an outage, after which the tick asks TMDB no more), and the daily maintenance, the tick's last stage, which asks TMDB about every owned and listed title whose record is a week old.
Once a switch waits, the reconcile run and the episode run hold it for one title's removal or fetch at most: a fetch is a search, a listing and an add.
The upgrade pass holds it for one title's work: its staging, whose lookups wait up to 15 s and whose wait for a cached copy up to 10 s more per candidate, and its probes.
`run_once` holds it for one release: a blacklist read, an add, a lookup and a selection.
An instant repair holds it for the repair alone, which is bounded to 30 s.

## Another account's token over an empty library

While the library holds no copy, a token for another account is saved with no confirmation (rule 14), but the save changes the account, so `save_over_empty_library(app, change)` guards it as a move is.
It takes the run gate for writing within `SWITCH_BOUND` (`EmptyLibrarySave::Busy` otherwise), asks `Store::has_owned` under it (`HoldsCopy` when a copy arrived, for the page to ask for a confirmation), then under the saves lock applies `change` to the record as stored now.
When the record then names another provider or account than it did, the save is a switch as `start` makes it, with the state `next_state` makes, so the old account's leftovers (open staging intents, identifications, removal marks) are forgotten in the same transaction and the releases a move still running waits for are carried over; otherwise it is saved as any other value (`a_token_saved_over_an_empty_library_switches_as_a_move_does`, `a_save_over_an_empty_library_is_a_move_when_a_copy_arrived_and_waits_at_most_the_bound`).

## Bringing the releases over

The move's state, a `MoveState` of the releases still waiting with how many were brought over and how many given up, is one JSON value under the `ui_settings` key `MOVE_KEY` (`load_state`, `save_state`), every field of it and of `MoveItem` read with its default when it is missing.
A move therefore goes on after a restart: a new `AppState` over the same store goes on with the releases still waiting (rule 36).

`run_once(app)` holds the run gate for reading, reads the state, the owned records, the lists and the new account's listing, and goes through the waiting releases in the order they were noted.
It settles each release whose outcome the store or the listing shows, which costs no request, and asks the new account for at most `RELEASES_PER_RUN` (10) of the rest; it returns how many releases it handled, settled or asked for (`a_run_asks_for_no_more_than_its_limit_and_a_restart_goes_on`).
When one of the reads fails, or the listing is a suspect empty one (`tasks::listing_is_suspect`), it handles nothing and the next run tries again.
The scheduler runs it every `RUN_EVERY` (15 minutes), and at once after a switch (`scheduler.md`).
Each release it asks for costs one add, one lookup and one selection, so a move asks for at most 40 releases an hour: two thirds of TorBox's `createtorrent` limit of about 60 a window (`docs/design/providers.md`), leaving the rest to the watchlist jobs' own fetches, and far below Real-Debrid's 250 requests a minute.
A move of 500 releases takes 50 runs to ask for them all, the first at the switch and the last about twelve hours later, and each is then checked as any fetched copy is.

For each waiting release, against what the library holds (rules 32 to 34, `a_run_brings_over_what_the_new_account_supplies_and_gives_up_the_rest`):

- A release whose copy is `Verified` counts as brought over, and one whose copy is still `Pending` waits for its check and is not handled.
- A release that names nothing, or a show request that names no episode, cannot be checked and is given up.
- A release whose title is on no list now is given up, since no list wants it.
- A release on its title's blacklist is given up: `observe` rejected its copy, deleted it in the new account and blacklisted it (`acquire.md`), and fetched another release for the title unless it is leaving.
- A release the new account already holds counts as brought over with no add, for the account mirror to adopt like any copy added to the library directly (rule 34, `account-mirror.md`).
- Any other release is added through the path a fetched copy takes (`AcquisitionEngine::add_release`): the listing read first, so nothing adds a hash already in the account, a staging intent claimed, and a `Pending` copy recorded with the release's request, provenance and episodes, which `observe` checks and settles as any fetched copy (rule 32).
  As after any fetch, a title whose last entry left while the add ran starts leaving.
  One the account refuses is given up, and is not asked for again (rule 33).
  An add the provider reports busy ends the run with the release still waiting.

A release is given up once and leaves the state; its title, still on a list, is then fetched by the list rules as any listed title the library lacks.
While a release waits, the reconcile run does not fetch its title and the episode monitor does not fetch its show (`waiting_titles`, `tasks.md`, `the_reconcile_run_fetches_a_given_up_title_and_not_a_waiting_one`).
A copy recorded `Pending` has no quality yet; the quality backfill derives it from the file names once the copy is `Verified` (`tasks::backfill_owned_quality`).
The state is written back only when the run handled something.
A write that fails leaves the next run to find the same outcomes again in the store, except that a release the account refused is asked for once more.

## The Settings page

`is_shown` says whether a state is a move to show: one with releases waiting, or a finished one that brought something over or gave something up.
`dismiss_finished`, under the saves lock, replaces a finished move with one that shows nothing, and leaves a move still running as it is (`only_a_finished_move_is_dismissed`).
The page's line and its button are `ui.md`'s.

## Logging

The module logs counts, release hashes and TMDB ids, never a token, an address or an account id.
A switch logs at info how many releases wait, and each run that handled something how many were brought over, given up and still wait.

## Tests

`after_a_move_no_job_calls_the_old_account` runs every job of the service after a switch, the scan, the reconcile run, the episode monitor, the upgrade pass and the move's own run, until each has listed the new account, and finds that the old account's client got no call after the switch.
The live test `lifecycle_move_brings_sintel_over_*` (`development.md`) runs `run_once` against the account in `.env` with one waiting release, Sintel's.
