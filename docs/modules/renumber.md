# `renumber.rs`

Reads each show's translation between the search's episode numbers (IMDb's) and TMDB's, stores it and keeps it fresh, and places a show's copies again when the translation they are placed by changes.
What a translation is and how it is drawn is in `numbering.md`, and Cinemeta's client in `cinemeta.md`.
The rules are 1 to 4 and 10 to 12 of `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`, as changed by the decisions in `docs/superpowers/plans/2026-12-16-episode-numbering.md`.
Every search asks by the translation in force (`scraper.md`), and so does the placing of a release's files (`placing.md`).

## When it runs

`Refresher::run` is the first step of each reconcile run (`scheduler::reconcile_run`).
It runs before the run takes `AppState::run_gate`: it lists and deletes nothing in the debrid account, and a switch to another account is not to wait for Cinemeta (`a_reconcile_run_refreshes_the_numberings_first`).
What it reads comes into force later in the run, under the gate, when the show's copies are placed again (below).
Until first-start setup is finished it reads nothing (`nothing_is_read_before_setup_is_finished`).

It looks at each show that is on a list or that a counting record holds.
The show's IMDb id is the one a fetch searches by, which `tasks::stored_imdb_id` gives both: an owned copy's, else the title record's (`a_show_is_asked_for_by_the_imdb_id_dmm_has`).
With another order here, a search could ask for an id that no translation is stored under.
A copy turned away for everything counts as any other does, here and in the episode monitor (`a_turned_away_copy_gives_the_imdb_id`, `the_monitor_takes_the_imdb_id_of_a_turned_away_copy`).
A show with no such id, or with one that is not well formed, is left out.

A show is read when:

- it has no row, or its row does not decode;
- its IMDb id is another than the row's (`a_changed_imdb_id_is_read_again`);
- its row is a day old and holds a translation, in `read` or in `in_force`, or seven days old and holds none (`a_differing_show_is_read_daily_and_another_weekly`).

A listed show with no row goes first, so that a show just added is soon searched for by the right numbers (`a_listed_show_with_no_row_is_read_first`).
The others follow from the one read longest ago, and one never read counts as the oldest.
A show left out of one pass is therefore ahead of those that pass read, and it is reached in the end (`the_show_that_waited_longest_is_read_first`).

## A new show waits for its first read

A show fetched before its numbers are read could get the wrong episodes.
So the episode monitor leaves a show alone while it has no row and no pass has tried it since start-up (`Refresher::holds_back`).
The scheduler gives the monitor the reconcile job's own `Refresher`, which keeps in memory which shows it has tried.
With a second one, the monitor would never learn of a try and would hold a new show back until the process ends.
The reconcile job fetches only films, so it needs no such check.

One try is enough, whatever came of it (`a_show_is_held_back_until_it_was_tried`).
An outage that ends a pass counts as a try of every show that was due in it.
While the next pass is put off, no show is held back, and one the monitor asks about then is not held back later either.
A show added while the failed pass was under way can already be held back without being among the shows that pass counted.
The next run, which is put off, counts it as tried and wakes the two jobs for it (`a_run_that_is_put_off_lets_go_of_the_shows_held_back`).
A show fetched after a failed try is searched for by TMDB's numbers (`a_cinemeta_outage_holds_a_new_show_back_for_one_try`).

A show the two-minute limit left out has not been tried, so it waits for the next pass.
One with no stored IMDb id, or with one that is not well formed, is never read and never waits.

When a pass has tried a show the monitor held back, it wakes the two watchlist jobs (`AppState::reconcile_nudge`), so the show does not wait for the monitor's next run as well (`a_new_show_is_searched_for_once_its_numbers_are_read`).
Each such show wakes them once.
A show whose read waits to come into force is left to placing again, which wakes the jobs when it brings the show into force (below).
A fetch an admin asks for by hand, from the release list or as a pick, does not wait.

## Reading a show

1. Cinemeta gives the show's episodes.
   A show Cinemeta does not have gives no translation.
   Neither does a record that names another show's TMDB id, which is looked at before the counts because two shows can have the same ones; a record that names none is accepted (`a_record_of_another_show_is_refused_whatever_its_counts`).
2. TMDB gives the number of episodes in each season.
   When each regular season has as many at both, the show is numbered alike and no season is read (`a_show_with_the_same_counts_reads_no_season`).
3. Otherwise every season TMDB lists is read, the specials too, and `numbering::draw` gives the translation.

A season from 1 up that holds fewer episodes than TMDB's count says is an answer cut short, and the show is put off.
More episodes than the count is accepted, since TMDB's counts can be behind its seasons, and specials are not compared (`a_count_behind_its_season_holds_nothing_back`).

Lists that do not fit together give no translation, and the row records the `Problem`.
It is logged at warn when it differs from the one the row had (`a_problem_is_logged_once`).

A `Problem`, or a show Cinemeta does not have, changes no translation the row holds under the same IMDb id: `read` and `in_force` stay, the problem and the time are stored, and the show is read again in a day (`a_bad_answer_keeps_a_good_translation`).
Dropping the translation would move the show's files back to the wrong slots over one bad answer.
Under another IMDb id the translation may be another show's, so `read` becomes none, and placing again then puts the show's copies back by TMDB's numbers (`a_bad_answer_keeps_nothing_read_under_another_imdb_id`).

## The row

The `numbering` table holds a `numbering::NumberingRow` for each show, under its TMDB id (`store.md`).

- `read` is what the last read gave, or what one before it gave when the last answer was bad.
- `in_force` is the translation in use, the only one `Store::numberings` gives.

A read writes `read` and leaves `in_force` as it was, whether or not a record holds the show (ruling 17, `a_held_show_keeps_the_translation_in_force_when_another_is_read`).
Only placing again, below, moves `in_force` on, once the show's copies are placed by what was read (decision 7).
A show no record holds has nothing to move, so it comes into force at the next placing, later in the same reconcile run (`a_show_nothing_holds_takes_its_numbering_at_the_placing`).
The refresher writes back the `in_force` it read when its pass began, which is safe only while the reconcile job, which runs the two one after the other, is the table's one writer.

The row of a show that has left the library and the lists stays, and the show is read again when it comes back and the row is due.

## Placing copies again

`Refresher::place_again` runs in each reconcile run after `watchlist::maintain_lists` and before `reconcile_wanted`, under `AppState::run_gate`, since it writes slots, and only once setup is finished (`placing_again_waits_for_setup`).
It also holds `AppState::redundant_removal`, so neither dedup nor an upgrade's prune judges copies while they move.
It looks at each show whose `read` differs from its `in_force`, and brings it into force once (`placing_again_runs_once_per_change`).

A show waits for a later run:

- while a copy of it is `Pending`, since that copy was searched for by the old numbers and would be judged by the new ones; the upgrade engine and `observe`'s replacement fetch do not wait for a show's first read, so this covers them (`placing_again_waits_for_a_pending_copy`);
- while a pick of it is open, for the same reason (`placing_again_waits_for_an_open_pick`);
- while a torrent that holds the show was read within `UPGRADE_IDLE_SECS` (`ReadActivity::torrents_idle`, as an upgrade swap checks the torrents it changes), when a copy of it would move, so nothing moves under a player (ruling 25, `placing_again_waits_while_a_torrent_of_the_show_is_read`).

A read of another title's torrent holds nothing back, so a library that is read all day does not keep a show's fetches waiting (`a_read_of_another_shows_torrent_does_not_hold_the_placing_back`).
A torrent of the show whose own files stay where they are still counts, since the show's slots can move off it.
A show none of whose copies moves comes into force even while its torrents are being read.

The refresher keeps in memory since when each show has waited.
The first run that finds a show has waited a day logs one line at info, with the last reason it waited, and no run after it does until the show comes into force (`a_show_that_has_waited_a_day_says_so_once`).
A restart starts the count again.

Otherwise every record that holds the show with its files read is drawn, counting or only shown.
Each video file on or beside the show that no correction names is read again in one numbering, by `schema_v10::show_placements` under the new translation and for the episode the copy was fetched for, from the release's cached listing or the record's files as one (`correcting::listing_among`).
Each file keeps its quality.
A corrected file stays where its correction put it, and its correction is not read again (ruling 22, `a_corrected_file_is_not_placed_again`).
A release whose corrections row does not decode is left as it is, and the show still comes into force (ruling 2, `a_copy_whose_corrections_cannot_be_read_is_left_out`).

All the records that change are written in one `Store::apply_correction`, with their corrections rows, the lists and the plays as they were.
The same write clears each slot of the show that names a file no longer placed on its episode, and the mark of a pick of that release goes with its slot (`a_pick_ends_when_its_slot_is_cleared`).
A sleeping mark goes too when none of its release's files is on the episode any more.
The repoint and the episode monitor fill a cleared slot as they fill any empty one.
Plays, turned-away rows and the marks of searches that found nothing stay on their episode (rule 11, `watch_state_turned_away_rows_and_fetch_marks_stay`).
Nothing is deleted.

The row, with `in_force` set to `read`, goes in the same transaction (`CorrectionWrite::numbering`), so no record is ever placed by numbers that are not in force; when nothing changed, the row is written alone.
When a record changed between the draw and the write, or the write fails, nothing is written and the show and its translation are left for the next run (`a_record_changed_meanwhile_is_left_for_the_next_run`, `a_failed_write_of_the_row_moves_no_copy`).
A show whose new read is no translation has its copies placed back by TMDB's numbers the same way (`a_show_that_becomes_alike_is_placed_back`).

A scan tick shares the run gate, so it can place a torrent by the old numbers while a show is placed again, or after a show no record held came into force.
Once the row is written, the show's records are drawn again and any that still differ are written (rulings 3 and 17, `a_copy_placed_meanwhile_by_the_old_numbers_is_placed_again`, `a_copy_recorded_as_an_unheld_show_comes_into_force_is_placed_again`).
A copy that came to be checked after the first draw does not stop this second one, since the translation is in force by then and the copy is checked by it; the log line says so (`a_copy_checked_after_the_first_draw_does_not_stop_the_second`).
When the second write is refused because a record changed after it was drawn, as when `observe` settles such a copy, the records are drawn and written once more, and only a second refusal logs a warning (`a_copy_settled_before_the_second_write_is_drawn_again`).
A scan tick that writes after the second draw does not write by the old numbers: its placing write (`Store::write_placing`) checks that the numberings it read are still in force, under the same lock as the write that brings one into force, and otherwise leaves the torrent for its next tick (ruling 23, `tasks.md`).
The account mirror's write of a torrent with no record (`Store::put_torrent_if_absent_by`) makes the same check (ruling 24, `tasks.md`).
So does the account move, which first places each record it writes by the numberings in force with `placed_by_numbers_in_force`, as `placed_again` places a copy (ruling 26, `account_move.md`).

Each show brought into force logs one line at info with how many copies moved and how many of them were left with no episode.
A show that waits logs at debug, apart from the one line after a day.
When copies moved, the run wakes the scan (`AppState::scan_nudge`), so the tree serves them by the new numbers at once (`copies_placed_again_wake_the_scan`).
When a show came into force, it wakes the two watchlist jobs (`AppState::reconcile_nudge`).

Until the show comes into force, the search and the placing use the translation in force before it (`a_numbering_is_not_used_before_its_copies_are_placed`, which places a release as a scan tick does).
The episode monitor fetches nothing of a show whose `read` differs from its `in_force`, by either numbering, until placing again brings it into force and wakes it (`a_show_read_is_not_searched_for_until_its_numbers_are_in_force`).
So a read that waits to come into force wakes no job: the monitor would leave the show anyway.

### Copies left with no episode

Placing again leaves a copy whose files name only episodes TMDB does not list with no episode of the show: `TorrentRecord::lost_its_episodes` (`torrents.md`).
Hydra's Money Heist singles of Netflix's Part 2 end that way (`hydras_money_heist_ends_in_the_right_slots`).
Such a copy stays in the account and supplies no episode: its view names no episode it was fetched for, so the episode monitor fetches what is missing, and `acquire` does not take it as covering an episode.
Dedup, a per-episode swap, pack correction and a pick's swap keep it through `keeping::protected` (`keeping.md`); consolidation never counts it among the copies a pack supersedes, as it supplies no episode (`upgrade.md`).
It goes with its show when the list rule removes the show (decision 4).

A copy that placing again leaves with no episode because its file names give none at all is one of unknown coverage, as before (rule 42), and dedup keeps it too (`a_copy_left_with_no_episode_by_its_name_is_kept`).

## When a read fails

A failed read writes nothing, so the stored translation stays in use (`a_failed_read_keeps_the_stored_translation`).

| What failed | What happens |
|---|---|
| Cinemeta's answer does not decode, TMDB refuses the request for good (a 404), or a season is cut short | The show is put off for a day, and the pass goes on (`an_undecodable_answer_puts_off_that_show_alone`) |
| Cinemeta does not answer, TMDB fails in a way that may pass, the show is not read within two minutes, or the row cannot be written | The pass ends, and the next starts an hour later at the earliest (`an_outage_costs_one_attempt_an_hour`) |

The reconcile run goes on in either case (`a_cinemeta_outage_does_not_stop_the_reconcile_run`).
A Cinemeta that does not answer therefore holds up one reconcile run an hour, for about 35 seconds, or a minute and a half at most (`cinemeta.md`).
TMDB's own retries can wait 45 minutes in one call, so reading a show is cut off after two minutes (`a_show_is_cut_off_after_two_minutes`).

A pass that has run for two minutes starts no further show (`a_pass_starts_no_show_after_two_minutes`).
Nothing is put off then, and the next run goes on with the shows left, so the first pass over a large library can take several runs.
Together the two limits keep a pass to about four minutes.

A service can also fail on one show alone.
A show that ended a pass goes after all the others in the next one, behind any that ended a pass before it, until it has been read (`a_show_that_ends_a_pass_goes_last_in_the_next`).

What is put off is kept in memory, so a restart tries everything again.
