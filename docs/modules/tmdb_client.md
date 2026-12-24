# `tmdb_client.rs`

TMDB search for movies and TV shows; `details` → `TitleDetails { title, year, original_language, spoken_languages }` (`spoken_languages[].iso_639_1`, lowercased, empties dropped) feeds `build_acquire_request` and the upgrade pass's spoken-language backfill; also exposes `show_status` (Ended/Returning/Other), per-season episode air dates, and season enumeration — feeding the SP2 episode monitor + finish lifecycle.
Requests are built on `base_url` (default `https://api.themoviedb.org/3`; tests use `with_base_url` / `offline()`, a loopback 404 server, so unit tests never reach TMDB) and paced by a fixed 100 ms interval (`MIN_REQUEST_INTERVAL`).
`PacedRequests` holds the pacing and the retries and knows no key, so the Cinemeta client holds one of its own (`cinemeta.md`).
It is built with a budget (`Retries`): the number of attempts, and the longest `Retry-After` it accepts.
In `send`, a 429, 502, 503 or 504 waits as `Retry-After` says (1 s without one), and another 5xx or a request that fails waits longer each time.
A `Retry-After` longer than the budget accepts ends the request at once, with that status as its error.
TMDB's budget is ten attempts and any `Retry-After`, of which it waits out 300 s at most (`a_long_retry_after_waits_five_minutes_and_a_refusal_is_logged_with_its_attempt`); Cinemeta's is smaller.
`send` hands any other answer back at once, a 4xx included, with the number of the attempt, and `fetch_with_retry`, which adds the key and decodes the answer, logs that 4xx and makes it the error.
`read_up_to(response, limit)` reads a body up to a limit in bytes, for a poster and for a Cinemeta answer.
`addresses`, in a test, reads the API root and the image host a client sends to, so a test can check both before it sends anything.
The key sits behind a lock, and `set_api_key(Option<String>)` replaces it in place, keeping the client and its pacing; a `None` or blank key leaves the client with none, and nothing about the key is logged.
`new` with a blank key gives a client with none, and `has_api_key` says whether one is set.
A request reads the key once, as it starts, so every attempt of its retry budget sends the same key and a request in flight finishes with the key it started with.
With no key, every request that needs one fails at once without a request, with a 401 whose reason is "no TMDB key is set": `error_is_permanent` counts it as transient, and a search gives `SearchOutcome::Unavailable` and counts as failed for `track_search_failures`, so nothing caches "no such title" (`a_request_with_no_key_fails_without_a_request`).
`poster` sends no key and is unaffected.
`check_key` is `GET /authentication`, the request TMDB documents for testing a key, which changes nothing: a 2xx is `Ok`, and a rejected key is the error's 401, which is not retried (`check_key_asks_the_authentication_endpoint_with_the_key`).
It is what `Connections::test_tmdb` sends.
`search_page(kind, query, year, page)` asks for one page of a search for films or shows, with `year` in the kind's own filter (`primary_release_year` for a film, `first_air_date_year` for a show), and gives a `SearchPage`: the page's results in TMDB's order, TMDB's `total_pages` and `total_results`, each 0 when the answer gives none, or `None` when the request failed, as `SearchOutcome::Unavailable` is (`a_search_page_reads_tmdbs_totals_and_asks_for_a_later_page_by_number`).
The first page is asked for with no page number and a later one with `page`, so `search_movie` and `search_tv`, which ask for the first page through it, send what identification has always sent.
The search page reads up to five pages of each of its searches through it.
`find_title_by_imdb` makes the same one request to TMDB's find as `find_by_imdb` and gives the title found as a search result, with its name, date, poster and overview, the first of `movie_results`, else the first of `tv_results`; `Ok(None)` when TMDB knows no title for the number, and, without a request, for a malformed one (`find_title_by_imdb_gives_the_title_a_number_names`).
The search page draws a card from it with no other request.
When neither holds a row, the number may be an episode's or a season's, which TMDB's find answers under `tv_episode_results` or `tv_season_results` with the id of its show (`show_id`): `find_title_by_imdb` then reads that show, `/tv/{id}` with no appended answers, as a search result, one request more, and gives it as a show (finding 46 of the follow-up).
A show TMDB refuses for good (`error_is_permanent`, such as a 404) gives `Ok(None)`, and any other failure of that read is the error.
TMDB's reference for the find documents the five arrays of its answer and not the fields of their rows; the page's tests shape an episode's and a season's row as TMDB sends them, each with its `show_id`.
`track_search_failures` reports whether a search inside a future failed; `is_well_formed_imdb_id` (`pub(crate)`) also guards the scraper; `error_is_permanent` = a 4xx other than 401, 403 and 429 (a rejected key fails every request until it is fixed, so it counts as transient: the upgrade language backfill defers, `backfill_missing_imdb_ids` stops, and the mirror's IMDB lookup trips its breaker)
`title_card` makes one request, `/movie/{id}` or `/tv/{id}` with `append_to_response=external_ids,videos`, and `parse_title_card` turns the answer into a `TitleCard`.
For a show the card carries the next episode, from `next_episode_to_air`, when that has a season, an episode and a real date.
It carries the YouTube id of a trailer from the appended videos: the first YouTube trailer TMDB marks official, else the first YouTube trailer, in TMDB's order.
A key that is not made of a YouTube id's characters, or is longer than 20, is passed over (`is_youtube_key`), because the key goes into a link.
For a film it carries the collection the film is in, a `CollectionRef` with TMDB's id and name, from `belongs_to_collection` when that has both (`parse_title_card_reads_the_collection_of_a_film`).
A movie's year comes from `release_date` and a show's from `first_air_date`.
A movie has no status, no episode count and no aired count.
A show's `episode_count` is the sum of `seasons[].episode_count` over seasons numbered above 0, and `None` when the response lists no seasons.
Its `aired_episode_count` is how many of those have aired, from the same response: `parse_last_aired` reads `last_episode_to_air` once, and `aired_episode_count` counts from it.
Every episode of the seasons above 0 before the last episode's season has aired, and so have that season's episodes up to the last one's number.
A show numbered straight through gives a later season's episodes numbers above that season's count, and then the episode number is the count.
That reading needs the number to be above the episodes of the seasons before its own too, so episode 8 of a season of 5, after a season of 20, is read season by season (`numbered_straight_through`).
The count is never more than `episode_count`, and a show with no last episode has aired none.
A last episode in season 0, a special, says nothing of the regular episodes, so the count then runs to the episode before `next_episode_to_air`: that episode counted as a last one would be, less one, never above the total (`parse_title_card_counts_past_a_special_and_reads_straight_through_numbers_with_care`).
A last episode with no season or episode number, a special with no next regular episode that has both, and a response that lists no seasons give no aired count (`parse_title_card_counts_the_regular_episodes_that_have_aired`).
From the same reading, `last_season` (a `LastSeason`) holds the season of the last episode to air, whether TMDB lists more episodes of that season than have aired, and whether its list of seasons holds the season after it (`next_season_listed`).
The episodes aired in that season are the last one's number, or, for a show numbered straight through, that number less the episodes of the seasons before it.
A show with nothing aired gives season 0 with none more to air, and the season after it is season 1.
`last_season` is `None` when the aired count is, when the last episode was a special, and when the last episode's season is not in the response's `seasons` or is listed there with no episode count (`parse_title_card_reads_the_season_of_the_last_episode_to_air`).
`season_episodes(id, season)` gives each episode of a season as a `SeasonEpisode`: TMDB's id of the episode, its season and its number, skipping an entry with no id or no number (`season_episodes_reads_the_ids`).
`show_season_counts(id)` gives (season, episode count) for every season TMDB lists, in order, with season 0, which `show_season_numbers` leaves out (`show_season_counts_keeps_the_specials`).
A season listed with no count counts 0.
For both, an answer with no list in it is an error that `error_is_permanent` counts as transient, so it never passes for a season or a show with nothing in it, and an empty list is an empty answer (`an_answer_with_no_list_is_an_error_and_an_empty_list_is_not`).
Cinemeta names episodes by these ids, and `renumber.rs` calls both functions to draw a show's translation (`renumber.md`).
`collection(id)` reads `/collection/{id}` into a `Collection`: its name, overview and poster path, and its films as search results.
The films come in order of release, those with no date last, and films TMDB gives the same date, or none, keep its order (`a_collections_films_come_in_order_of_release`).
A part that does not decode, has no name or is marked as a show is left out, and so is a film listed a second time (`a_part_with_no_name_a_repeat_or_a_show_is_left_out`).
`error_is_permanent` holds for the 404 TMDB answers a number it has no collection for (`a_collection_tmdb_does_not_know_is_a_permanent_error`).
`search_collections(words)` gives the first page of `/search/collection` as `CollectionFound`s, in TMDB's order: the id, name and poster path of each, leaving out one with no id or no name (`a_search_for_collections_reads_its_first_page`).
TMDB does not say there how many films a collection has.
A failed search for collections is an error to its caller and does not count for `track_search_failures`.
For both reads an answer with no list in it is a transient error, as for a season (`a_collection_answer_with_no_list_is_an_error_and_an_empty_list_is_not`).
`poster(size, file)` fetches an image from the image host (`image_base`, default `https://image.tmdb.org/t/p`) with a plain GET.
It does not use the API's pacing or retry budget, and any non-2xx status is an error.
It returns an error without a request when `size` or `file` is empty or contains `/`, `\`, `..`, `?`, `#` or `%`.
An image larger than `MAX_POSTER_BYTES` (2 MiB) is an error too: `PosterError::TooLarge`, where every other failure is `PosterError::Request`.
It is refused on its `Content-Length` when it has one, and otherwise as soon as the body read so far passes the limit.
`TmdbSearchResult` also carries the optional `poster_path` and `overview`.
