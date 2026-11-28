# `watchlist.rs`

The record types for per-user watchlists.
`EntryOrigin` says how an entry got onto a list: `Ui`, `StartedWatching`, `Trakt`, `Setup` or `DirectAdd`.
`ListEntry` is one title on one user's list: the user id, the media type and TMDB id, `added_at`, the origin, `keep_forever` and an optional `counts_from` time.
`LeftRecord` notes that a user's entry left, with the time and a `LeftReason` of `Removed` or `Finished`.
`ListChange` is one change to the lists: `Add`, `Remove` or `SetKeep`.
`Store::apply_list_changes` applies a batch of them (see `store.md`); this module has no logic of its own yet.
