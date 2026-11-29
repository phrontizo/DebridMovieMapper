# `watchlist.rs`

The record types for per-user watchlists.
`EntryOrigin` says how an entry got onto a list: `Ui`, `StartedWatching`, `Trakt`, `Setup` or `DirectAdd`.
`ListEntry` is one title on one user's list: the user id, the media type and TMDB id, `added_at`, the origin, `keep_forever` and an optional `counts_from` time.
`LeftRecord` notes that a user's entry left, with the time and a `LeftReason` of `Removed` or `Finished`.
`ListChange` is one change to the lists: `Add`, `Remove`, `SetKeep`, `RemoveFinished` or `CountFrom`.
`Remove` is a removal the user asks for.
`RemoveFinished` takes an entry off because its user finished the title, and carries the `added_at` and `counts_from` of the entry the decision was made on.
The store applies it only while the stored entry still has those values and is not kept forever.
`CountFrom` makes an entry count watching from a time, because watch state the entry was made without would otherwise count against it: the reading a Jellyfin link brings (`users::link_jellyfin_with_reading`).
It carries the entry's `added_at` and the `counts_from` it had when the decision was made (`was`), and the store applies it only while the stored entry still has both, as it does for `RemoveFinished`.
It changes nothing else about the entry and never touches the leaving table.
`Store::apply_list_changes` applies a batch of them (see `store.md`).

The list rules are pure functions over data.
They take no store, no network and no clock.
`started_watching` is true when the newest watch time is strictly later than both `tracking_since` and the title's last `left_at`.
A watch with no activity time is never "started".
`movie_finished` is true when the movie's single item is played to the end, counting only marks at or after `counts_from` when one is set.
`movie_entry_finished` judges a movie entry with it.
An entry with origin `StartedWatching` counts the plays from its `counts_from` on, so a film the user started and then finishes comes off.
Any other entry counts only the plays at or after both its `added_at` and its `counts_from`, so a film added after it was played stays when a later reading stores that play.
`show_finished` needs an `Ended` show, a complete aired set with at least one regular episode, and every aired regular episode watched.
Specials are ignored.
`show_probably_finished` is the estimate used when an entry is created.
It is true when the show has ended, TMDB lists a non-zero `episode_count`, and at least that many regular episodes are watched with no `counts_from`.
`show_probably_finished_from` makes the same test over the regular episodes watched at or after a `counts_from`, and `show_probably_finished` is it with none.
The watchlist page judges a kept show by it, since the episode monitor counts only those plays once the mark is cleared (`ui.md`).
`probably_finished` is the estimate for either type: `movie_finished` with no `counts_from` for a movie, `show_probably_finished` for a show.
`counts_as_finished` decides whether an entry made or kept against a user's watch state counts from now: the title is `probably_finished`, or it is a show whose title record cannot tell (missing, or with no status or no episode count) and the user has watched one of its regular episodes.
First-start setup, a Jellyfin link made later, a UI add and a direct add share it.
`new_entry` builds a `ListEntry` with `counts_from` set to `now` exactly when the title is already finished.
`plan_list_changes` returns the entries to add because a user started watching a title the library holds, and the movie entries to remove because the user finished them.
An add needs a tracked user, no entry yet, and a start that is later than the last time the title left that user's list.
A movie the user has already finished gets no entry, and shows are never removed here because the episode monitor holds the aired set.
A movie entry is removed when `movie_entry_finished` holds for it and it is not kept forever, with a `RemoveFinished` built from that entry.
Watch rows for unknown users are ignored, and the changes come back sorted by user id, media type and TMDB id.

Two functions apply the rules to the store.
`maintain_lists` reads the users, entries, left records and watch state, and applies what `plan_list_changes` returns over the owned titles (`tasks::try_group_owned_by_tmdb`).
When the owned records cannot be read it returns the error and writes nothing, so an unread library never reads as an empty one.
It then runs the safety net, which reads the entries and leaving times again and gives every owned title that is on no list and has no leaving time to the designated user.
Because of that second read, a title whose last entry the planned changes took is leaving, and the safety net leaves it off.
`assign_direct_adds` takes the titles the account mirror found new to the library and gives each to the designated user with origin `DirectAdd`, unless it is already on any user's list or has a leaving time.
A title with a leaving time is one nobody lists, on its way out, so it is never put on a list here.
A completed removal clears the leaving time in the same reconcile run, so a copy the user adds back afterwards does go on the list.
Starting to watch is a separate rule: `plan_list_changes` puts a title a user starts on their list whether or not it is leaving, and the entry cancels the removal.
The designated user is the user whose id the `ui_settings` key `DIRECT_ADD_USER` (`direct_add_user`) holds.
When the key is absent, or names a user who no longer exists, it is the admin with the earliest `created_at` (the lower id on a tie).
`designated_among` holds that rule as a pure function over a list of users and the stored value, and the users page uses it to show who receives such titles now and who would once a user is removed.
With no admin, nothing is added and one warning is logged per call.
Each entry is built with `new_entry`, counting from now when `counts_as_finished` holds for that user's stored watch state, with the title record for a show.
A missing watch state counts as not finished, and a show whose title record is missing or cannot tell counts as finished once the user has watched one of its regular episodes.
The watch state is read with `Store::try_get_watch`.
A title whose watch state cannot be read is skipped with a warning and gets no entry this time; the safety net of a later list maintenance gives it to the designated user once the state reads again.
Both read the entries, left records and leaving times through `Store::list_snapshot`, the safety net's second read included.
When a read fails, because a table or a row cannot be read or decoded, the function returns the error and writes nothing more, so an unreadable list never makes titles look unlisted.
Both functions return how many changes they passed to the store, which skips one that no longer matches.
Both do nothing and return 0 until first-start setup is finished (`Store::setup_finished_at`).
The reconcile job runs `maintain_lists` before it reconciles, the Jellyfin job runs it after each sync, and the scan tick passes the mirror's new titles to `assign_direct_adds`.
