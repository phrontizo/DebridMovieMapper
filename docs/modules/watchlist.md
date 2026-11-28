# `watchlist.rs`

The record types for per-user watchlists.
`EntryOrigin` says how an entry got onto a list: `Ui`, `StartedWatching`, `Trakt`, `Setup` or `DirectAdd`.
`ListEntry` is one title on one user's list: the user id, the media type and TMDB id, `added_at`, the origin, `keep_forever` and an optional `counts_from` time.
`LeftRecord` notes that a user's entry left, with the time and a `LeftReason` of `Removed` or `Finished`.
`ListChange` is one change to the lists: `Add`, `Remove`, `SetKeep` or `RemoveFinished`.
`Remove` is a removal the user asks for.
`RemoveFinished` takes an entry off because its user finished the title, and carries the `added_at` and `counts_from` of the entry the decision was made on.
The store applies it only while the stored entry still has those values and is not kept forever.
`Store::apply_list_changes` applies a batch of them (see `store.md`).

The rest of the module is pure rules over data.
They take no store, no network and no clock.
`started_watching` is true when the newest watch time is strictly later than both `tracking_since` and the title's last `left_at`.
A watch with no activity time is never "started".
`movie_finished` is true when the movie's single item is played to the end, counting only marks at or after `counts_from` when one is set.
`show_finished` needs an `Ended` show, a complete aired set with at least one regular episode, and every aired regular episode watched.
Specials are ignored.
`show_probably_finished` is the estimate used when an entry is created.
It is true when the show has ended, TMDB lists a non-zero `episode_count`, and at least that many regular episodes are watched with no `counts_from`.
`new_entry` builds a `ListEntry` with `counts_from` set to `now` exactly when the title is already finished.
`plan_list_changes` returns the entries to add because a user started watching a title the library holds, and the movie entries to remove because the user finished them.
An add needs a tracked user, no entry yet, and a start that is later than the last time the title left that user's list.
A movie the user has already finished gets no entry, and shows are never removed here because the episode monitor holds the aired set.
A movie entry is removed when it is finished and not kept forever, with a `RemoveFinished` built from that entry.
Watch rows for unknown users are ignored, and the changes come back sorted by user id, media type and TMDB id.
