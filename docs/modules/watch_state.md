# `watch_state.rs`

The model of what a user has watched.
`ItemWatch` is the play state of one movie or episode: its season and episode (`MOVIE_ITEM`, `(0, 0)`, for a movie), whether it was played, the resume position in seconds and when it was last played.
`TitleWatch` holds the items of one title, sorted by season and episode.
`WatchUpdate` is one change to a user's state for a title, and `Store::merge_watch` applies a batch of them (see `store.md`).
`apply` replaces the state of one item and removes an item that is neither played nor started.
`watched` returns the items watched to the end, which means played with no resume position, and when `counts_from` is set only those last played at or after it.
`last_activity` returns the newest play time among items that are played or have a resume position.

`titles.rs` holds `TitleRecord`, the cached TMDB details of a title, and `fetch_pacing.rs` holds `FetchMiss`, the count and time of failed fetches for a slot.
Both hold only their type for now.
