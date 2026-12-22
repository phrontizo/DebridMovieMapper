# `releases.rs`

The release list of a title: one search for a film, or for one episode of a show, and the marks a title's page shows on each release it found.
The rule and decision numbers are those of the design `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md` and its plan.
The list is never stored, so the page searches again each time it is asked for (rule 9).

## The search

`search(scraper, prefs, req, numbering, readings)` makes one `Scraper::find` for what the `AcquireRequest` names, through the limiter every search shares, and counts against no fetch budget (rule 3).
An episode's search also returns the season packs that hold it (rule 2).
A show is searched one episode at a time, so a show request that names no episode is refused with `AppError::NoEpisode` before any search (`acquire::requests_no_episode`, `a_show_is_searched_one_episode_at_a_time`); the search would otherwise answer for the first episode, and every line would read as a film.
A hash the search gives twice is listed once, as its first result.
`req` names the episode by TMDB's number, and the scraper translates it (`scraper::NumberedScraper`).
`numbering` is the translation the show is searched by, if it has one, and the releases' names are read with it (`a_translated_show_lists_what_each_release_holds_at_tmdb`).
`prefs` is resolved against the title's original and spoken languages before anything is ranked, as `acquire` resolves it, so a release tagged in another language comes as late on the list as in a fetch.
`readings` is what DMM read of the releases' files, and a release it read before counts by its file (`languages::as_read`).

The answer is a `ReleaseList`.
`ranked` holds the releases `release::rank` keeps, in its order (rule 4), which is the order `acquire` fetches in (`the_order_of_the_list_is_the_order_dmm_fetches_in`).
`filtered` holds the ones a hard filter dropped, in the order the search gave them; each `Line` there carries its `HardFilter` in `filter`, which is `None` on a ranked one.
Nothing is left out for the blacklist, a correction or a turned-away row: those are marks.

A `Line` holds the parsed release (`ReleaseInfo`, with its name, which is empty for a result that names neither its release nor its file, so a page must give such a line words of its own), what it holds (`release::holds_of`), the TMDB season it holds only part of (`release::part_of`), the points of its four kinds (`Points::parts`), which a dropped one has too, whether the search result shows a release of several films (`release::search_result_shows_a_set`), and `settings_alone`, whether only the resolution cap or a ruled-out kind drops it (`release::dropped_by_settings_alone`).
For "How it scored" it also says the first of its kinds that is "Never" (`ruled_out`), whether its codec and picture come from its file (`kinds_from`, the answer of `languages::as_read`), and the two reasons `release::comes_last` knows for putting it after every other release as ready: `another_language` and `too_small`.

## The marks

`marks(line, req, facts, dmms_choice)` gives a line's marks for what `req` searched (rule 7), in this order; `dmms_choice` says whether the line is the one `dmms_choice` chose.
`Facts` holds what they are read from, every set keyed by lowercased hash.

- `InTheLibrary`: the library holds the release for what was searched (`Facts::held`).
- `DmmsChoice`: it is the release DMM would fetch now (the `dmms_choice` argument).
- `Picked`: a pick names it, by a live mark on a slot or an open pick request (`Facts::picked`).
- `NeverFetched { reason, at }`: a `turned_away` row refuses it for the film or the episode searched (`TurnedAway::refuses`), with that row's reason and time (`at: Some(..)`), the newest when several apply. A row that does not decode refuses its release with no reason or time to give, so the mark is `Reason::TurnedAway` with `at: None`, and a page shows no date for it.
- `FailedCheck { reason, at }`: the title's blacklist holds it, with the blacklist's reason and time. The blacklist drops an entry after 30 days, so this is a check failed within the last 30 days.
- `CorrectedAway`: a correction moved one of its files away from the film, or from the episode searched (`corrections::Away::refuses`). A release corrected away from one episode is marked only on that episode's list.

`dmms_choice(list, req, facts)` is decision 9: the first ranked line that is not blacklisted for the title, not corrected away, not turned away and not of several seasons, and, for a film, not one the search shows as a set while a release of the film alone is left.
With only sets left, it is the first of them.
This is `acquire`'s order without the steps it can take only after an add: the account listing, a file list that showed a set, and a release found to name no file after the film.

`pickable(line, marks)` answers how a line can be picked: `Pick::Plain` for a ranked line, `Pick::OverTheCap` for a line above the resolution cap (rule 17 of the numbering design, `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`), and `Pick::RuledOut(kind)` for one within it whose `kind` an admin ruled out (rule 32 of the points design, `a_ruled_out_release_can_be_picked_anyway`).
A line that is both above the cap and of a ruled-out kind is `OverTheCap`.
It refuses a camera recording and a release neither ready nor shared, whatever else drops them (`Filtered`, by `settings_alone`), one of several seasons (`SeveralSeasons`), one corrected away (`CorrectedAway`) and one turned away (`TurnedAway`, decision 8), in that order, above the cap as within it (`a_release_above_the_cap_is_pickable_anyway`).
A line that failed one of DMM's checks can be picked (rule 8).
The title page offers "Pick this release" on a `Plain` line and "Pick anyway" on an `OverTheCap` or a `RuledOut` line, and no pick on any other.

`passed_over(list, hash)` gives the lowercased hashes ranked above `hash`, best first: the releases a pick of it passes over (rule 10).
For a hash `ranked` does not hold, a release above the cap or of a ruled-out kind, it gives every hash `ranked` holds, so the stopgap is never replaced by one of them (rule 20 of the numbering design, `a_pick_above_the_cap_passes_over_every_ranked_release`).
Either way it gives at most `MOST_PASSED_OVER` (200), the most the pick form takes.
So on a list of more than 200 ranked releases, one ranked below the 200th is not passed over, and the upgrade engine may replace a stopgap with it; searches give far fewer.
