# `titles.rs`

The details of a title that the UI shows, cached from TMDB.
`TitleRecord` holds the title, year, show status (`None` for a movie), overview, poster path, IMDB id, episode count (`None` for a movie) and `fetched_at`.
`Store` keeps one record per title in the `titles` table (see `store.md`).
`TITLE_MAX_AGE_SECS` is seven days.
`ensure_title` returns the cached record while it is younger than that, and otherwise fetches a fresh one with `TmdbClient::title_card` and stores it.
A failed fetch returns the stale record, or `None` when there is none.
When TMDB returns no IMDB id and the stored record has one, the stored id is kept.
`refresh_titles` fetches only the titles whose record is absent or at least `TITLE_MAX_AGE_SECS` old.
It stops at the first failed fetch and returns the number refreshed, so a TMDB outage costs one request a day instead of one per title.
The scan loop's daily maintenance calls it for every owned and every listed title.
