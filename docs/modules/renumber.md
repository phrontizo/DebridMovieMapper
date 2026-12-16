# `renumber.rs`

Reads each show's translation between the search's episode numbers (IMDb's) and TMDB's, stores it and keeps it fresh.
What a translation is and how it is drawn is in `numbering.md`, and Cinemeta's client in `cinemeta.md`.
The rules are 1 to 4 of `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`, as changed by the decisions in `docs/superpowers/plans/2026-12-16-episode-numbering.md`.
Every search asks by the translation in force (`scraper.md`), and the placing of files does not use it yet.

## When it runs

`Refresher::run` is the first step of each reconcile run (`scheduler::reconcile_run`).
It runs before the run takes `AppState::run_gate`: it lists and deletes nothing in the debrid account, and a switch to another account is not to wait for Cinemeta (`a_reconcile_run_refreshes_the_numberings_first`).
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
Under another IMDb id the translation may be another show's, so `read` becomes none, and `in_force` follows the rule below (`a_bad_answer_keeps_nothing_read_under_another_imdb_id`).

## The row

The `numbering` table holds a `numbering::NumberingRow` for each show, under its TMDB id (`store.md`).

- `read` is what the last read gave, or what one before it gave when the last answer was bad.
- `in_force` is the translation in use, the only one `Store::numberings` gives.

While a counting record holds the show, a read writes `read` and leaves `in_force` as it was, because the show's copies are still placed by the old numbers (decision 7, `a_held_show_keeps_the_translation_in_force_when_another_is_read`).
Nothing yet moves such a show's `in_force` on.
When no counting record holds the show, there is nothing to place again and `in_force` becomes `read` at once (`a_show_nothing_holds_takes_its_numbering_at_once`).
The records are read again for this right before the write, since a torrent can be recorded while the show is read (`a_copy_that_comes_during_the_read_is_waited_for`).
If they cannot be read, the show counts as held.

The row of a show that has left the library and the lists stays, and the show is read again when it comes back and the row is due.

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
