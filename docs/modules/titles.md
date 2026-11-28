# `titles.rs`

The details of a title that the UI shows, cached from TMDB.
`TitleRecord` holds the title, year, show status (`None` for a movie), overview, poster path, IMDB id, episode count (`None` for a movie) and `fetched_at`.
`Store` keeps one record per title in the `titles` table (see `store.md`).
`TITLE_MAX_AGE_SECS` is seven days.
`ensure_title` returns the cached record while it is younger than that, and otherwise fetches a fresh one with `TmdbClient::title_card` and stores it.
A failed fetch returns the stale record, or `None` when there is none.
When TMDB returns no IMDB id and the stored record has one, the stored id is kept.
`refresh_titles` fetches only the titles whose record is absent or at least `TITLE_MAX_AGE_SECS` old.
A permanent failure (`tmdb_client::error_is_permanent`, a 4xx other than 401, 403 and 429, such as a 404 for a title TMDB has removed) skips that title, and the pass goes on to the next.
Any other failure ends the pass.
A failed fetch goes through the client's retries, so an outage costs one title's retry budget per pass instead of one per title.
`refresh_titles` returns the number of records refreshed.
The scan loop's daily maintenance calls it for every owned and every listed title.
