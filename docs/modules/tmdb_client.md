# `tmdb_client.rs`

TMDB search for movies and TV shows; `details` → `TitleDetails { title, year, original_language, spoken_languages }` (`spoken_languages[].iso_639_1`, lowercased, empties dropped) feeds `build_acquire_request` and the upgrade pass's spoken-language backfill; also exposes `show_status` (Ended/Returning/Other), per-season episode air dates, and season enumeration — feeding the SP2 episode monitor + finish lifecycle.
Requests are built on `base_url` (default `https://api.themoviedb.org/3`; tests use `with_base_url` / `offline()`, a loopback 404 server, so unit tests never reach TMDB) and paced by a fixed 100 ms interval (`MIN_REQUEST_INTERVAL`).
`track_search_failures` reports whether a search inside a future failed; `is_well_formed_imdb_id` (`pub(crate)`) also guards the scraper; `error_is_permanent` = a 4xx other than 401, 403 and 429 (a rejected key fails every request until it is fixed, so it counts as transient: the upgrade language backfill defers, `backfill_missing_imdb_ids` stops, and the mirror's IMDB lookup trips its breaker)
`title_card` makes one request, `/movie/{id}` or `/tv/{id}` with `append_to_response=external_ids,videos`, and `parse_title_card` turns the answer into a `TitleCard`.
For a show the card carries the next episode, from `next_episode_to_air`, when that has a season, an episode and a real date.
It carries the YouTube id of a trailer from the appended videos: the first YouTube trailer TMDB marks official, else the first YouTube trailer, in TMDB's order.
A key that is not made of a YouTube id's characters, or is longer than 20, is passed over (`is_youtube_key`), because the key goes into a link.
A movie's year comes from `release_date` and a show's from `first_air_date`.
A movie has no status and no episode count.
A show's `episode_count` is the sum of `seasons[].episode_count` over seasons numbered above 0, and `None` when the response lists no seasons.
`poster(size, file)` fetches an image from the image host (`image_base`, default `https://image.tmdb.org/t/p`) with a plain GET.
It does not use the API's pacing or retry budget, and any non-2xx status is an error.
It returns an error without a request when `size` or `file` is empty or contains `/`, `\`, `..`, `?`, `#` or `%`.
An image larger than `MAX_POSTER_BYTES` (2 MiB) is an error too: `PosterError::TooLarge`, where every other failure is `PosterError::Request`.
It is refused on its `Content-Length` when it has one, and otherwise as soon as the body read so far passes the limit.
`TmdbSearchResult` also carries the optional `poster_path` and `overview`.
