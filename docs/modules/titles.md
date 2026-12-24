# `titles.rs`

The details of a title that the UI shows, cached from TMDB.
`TitleRecord` holds the title, year, show status (`None` for a movie), overview, poster path, IMDB id, episode count (every regular episode TMDB lists, `None` for a movie) and `fetched_at`.
It also holds how many of a show's regular episodes have aired (`aired_episode_count`, see `tmdb_client.md`), the season of its last episode to air with whether more of that season is to come and whether TMDB lists the season after it (`last_season`, a `tmdb_client::LastSeason`), a show's next episode (`tmdb_client::NextEpisode`: season, episode and air date), the YouTube id of the title's trailer, the TMDB collection a film is in (`collection`, a `tmdb_client::CollectionRef`: its id and name), and `details_version`.
Those six are `#[serde(default)]`, and so is `LastSeason::next_season_listed`, so a row written before them reads with none of them and needs no schema step (`a_row_written_before_the_field_reads_with_no_collection`).
The record holds nothing else of the collection, whose films are asked of TMDB when they are needed (`TmdbClient::collection`).
`details_version` is `TITLE_DETAILS_VERSION` (5) in a record fetched from TMDB, 4 in a row fetched before a film's collection was read, 3 in one fetched before TMDB's next season was read, 2 in one fetched before the last season, 1 in one fetched before the aired count, and 0 in an older row and in a record made without a fetch.
A title's page says from the last season and the next episode which season of a running show is coming (`ui.md`).
The pages count a user's watched episodes out of the aired count, while the list rules' finished estimate keeps the episode count (`watchlist::show_probably_finished_from`).
`Store` keeps one record per title in the `titles` table (see `store.md`).
`UNKNOWN_TITLE`, "Title not known yet", is the name a title has where neither its record nor a copy of it gives one: the pages and setup's tables show it in place of TMDB's number for the title (`ui.md`, `setup.md`).
`TITLE_MAX_AGE_SECS` is seven days.
`ensure_title` returns the cached record while it is younger than that, and otherwise fetches a fresh one with `TmdbClient::title_card` and stores it.
A failed fetch returns the stale record, or `None` when there is none.
`ensure_title_within` is `ensure_title` for a page, which waits for TMDB `wait` at most (`ui::pages::TMDB_WAIT`, 15 seconds) and, when TMDB has not answered by then, returns what a failed fetch returns, the stored record or `None`.
Only the read from TMDB is bounded: a card TMDB gave in time is stored whatever the time, and a read dropped at the bound keeps the place it reserved in the client's pacing.
A list add calls it (`ui.md`); the episode monitor's use of `ensure_title` is not bounded.
`ensure_title_for_page` is `ensure_title_within` for a title's own page, which needs the next episode, the season coming, the trailer, the aired episodes the watched count is out of and the collection a film is in.
It also fetches again a record whose `details_version` is below `TITLE_DETAILS_VERSION`, and one whose next episode has aired since the record was fetched (`current_for_page`, comparing dates in UTC).
A record fetched after that episode's day is kept, so a show TMDB has not moved on costs a single request however often its page is opened.
The list rules and the other pages use `ensure_title` or `ensure_title_within`, so neither rule costs them a request.
`says_no_imdb_id` says whether a record tells, as TMDB gave it, that the title has no IMDB id: fetched by this build with its external ids (`details_version` at `TITLE_DETAILS_VERSION`), younger than `TITLE_MAX_AGE_SECS`, and with no IMDB id in it; a search's stub, the record an earlier build's setup wrote for a Trakt row and an older record say nothing of it.
The library model reads it for every listed title no run has tried, so every card and the title's page say that such a title cannot be fetched, and nothing is written for it (`ui.md`, finding 49 of the follow-up).
When TMDB returns no IMDB id and the stored record has one, the stored id is kept.
`find_imdb_id` looks for the IMDB id of a title TMDB gives none, by its name (rule 14 of the episode numbering design).
It searches Cinemeta's catalogue for the name (`CinemetaClient::search`), reads the records of the first three results in order (`SEARCH_RESULTS_READ`), and takes the first whose TMDB id is the title's (`an_id_is_taken_only_from_a_record_naming_this_title`, `no_more_than_three_records_are_read`).
A record that cannot be read counts as one naming another title, and the next result's is read (`a_record_that_cannot_be_read_is_passed_over`).
A name that is blank after trimming is not searched for.
A hit is stored by `store_imdb_id`: in the title's record, created when there is none and left when it holds another id (`Store::fill_title_record_imdb_id`), and in every torrent record holding the title with none (`Store::set_title_imdb_id_if_empty`).
A refresh that gets no id from TMDB keeps it, as for any stored id (`the_found_id_survives_a_title_refresh`).
`find_and_store_imdb_id` does the same and also says how many torrent records it wrote, for the daily backfill.
A search that finds nothing stores nothing, so the next run asks again; a search or a record read that gets no answer, or a search answer that does not decode, is a `CinemetaError` and stores nothing either.
`tasks::execute_acquire` calls it when a fetch has no IMDB id from its copies, the title record or TMDB, and the daily `tasks::backfill_missing_imdb_ids` when TMDB answers that a held title has none; the pages never call it (`tasks.md`).
`refresh_titles` fetches only the titles whose record is absent, at least `TITLE_MAX_AGE_SECS` old, or below `TITLE_DETAILS_VERSION` however young (`refresh_titles_fetches_a_record_from_an_older_build_however_young`), so after an upgrade the watchlist page, which reads the stored record, has the new details from the next daily pass.
A permanent failure (`tmdb_client::error_is_permanent`, a 4xx other than 401, 403 and 429, such as a 404 for a title TMDB has removed) skips that title, and the pass goes on to the next.
Any other failure ends the pass.
A failed fetch goes through the client's retries, so an outage costs one title's retry budget per pass instead of one per title.
`refresh_titles` returns the number of records refreshed.
It asks its `stop` before each fetch and ends the pass when it holds (`refresh_titles_stops_at_its_next_title_when_told_to`).
The scan loop's daily maintenance calls it for every owned and every listed title, with a `stop` that holds while a switch to another debrid account waits (`tasks.md`); first-start setup and the naming pass hold no run gate and pass one that never holds.
`name_unnamed_titles` goes through the same loop, but fetches only the titles whose record is missing or has an empty name, and leaves a named record alone however old it is.
It returns how many records it fetched and the titles it passed over: those TMDB refused permanently, and those TMDB answered without a name.
The reconcile job's naming pass calls it for the listed titles (`scheduler::TitleNamer`).
Once setup is finished, each run whose list rules succeed starts a pass, or, while one is still going, has that pass take the lists once more before it ends.
So while TMDB answers, a listed title has a named record soon after it is listed, not up to a day later; a title TMDB refuses permanently, or answers without a name, is left to the daily pass.
An earlier build's setup wrote a title from a stored Trakt list a record with its IMDB id and no name, and a card shows "TMDB {id}" until the record is filled.
The setup pages call it for the watched shows in the library when they take a watch reading (`setup.md`).
