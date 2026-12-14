# `watchlist.rs`

The record types for per-user watchlists.
`EntryOrigin` says how an entry got onto a list: `Ui`, `StartedWatching`, `Setup` or `DirectAdd`.
An earlier build's setup made a `Trakt` entry from a stored Trakt list; the v9 to v10 step rewrites each such entry as `Setup`, and the variant is gone (rule 53).
`ListEntry` is one title on one user's list: the user id, the media type and TMDB id, `added_at`, the origin, `keep_forever` and an optional `counts_from` time.
`LeftRecord` notes that a user's entry left, with the time, a `LeftReason` of `Removed` or `Finished`, and the entry as it was (`entry`).
An `Add` of that entry puts it back on the list as it was, origin, `added_at`, `keep_forever` and `counts_from` included.
A row written by an earlier build has no `entry`, nor has one whose stored entry did not decode when it left.
`ListChange` is one change to the lists: `Add`, `Remove`, `SetKeep`, `RemoveFinished` or `Drop`.
It and `ListEntry` derive `Serialize`, so a planned batch of changes can be fingerprinted.
`Remove` is a removal the user asks for.
`RemoveFinished` takes an entry off because its user finished the title, and carries the `added_at` and `counts_from` of the entry the decision was made on.
The list rules, the episode monitor and a Jellyfin link (`users::link_jellyfin_with_reading`) use it.
The store applies it only while the stored entry still has those values and is not kept forever.
`Drop` takes an entry off with no record of its leaving, so the title is not among those that left the user's list.
It writes no `list_left` row, keeps any row the user already has for the title, and otherwise acts as a `Remove`.
It is for a correction of what a copy is, which drops an entry that exists only because of that copy (rule 23 of `docs/superpowers/specs/2026-12-13-re-match-design.md`).
It carries the entry's `added_at` and `counts_from` as the correction read them, and the store applies it only while the stored entry still has those values and is not kept forever, as it applies `RemoveFinished`; a correction drops no entry kept forever.
A correction plans its list changes in `correcting.rs`.
It drops a `DirectAdd` entry once no record holds the title as its own (added directly or fetched for it, with a file placed on it), and a `StartedWatching` entry once every play its user had of the title moved.
It puts an entry that came off as finished back as it was, with an `Add` of the row's entry, when the play that finished it moved; a `DirectAdd` entry only while a record holds the title as its own.
For a title a user's plays moved to, it adds a `StartedWatching` entry made at the correction's time, since `started_watching` reads only plays later than `tracking_since` (see `correcting.md`).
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
The episode monitor gives it `AiredEpisodes::complete`, which a season TMDB answers 404 for leaves false, so such a season never makes a user count as finished, though the monitor's plan counts it as holding no aired episode (`docs/modules/tasks.md`).
Specials are ignored.
`show_probably_finished` is the estimate used when an entry is created.
It is true when the show has ended, TMDB lists a non-zero `episode_count`, and at least that many regular episodes are watched with no `counts_from`.
`show_probably_finished_from` makes the same test over the regular episodes watched at or after a `counts_from`, and `show_probably_finished` is it with none.
Only the tests call it with a `counts_from`; the watchlist page's note on a kept title follows the card's group instead (`ui.md`).
`probably_finished` is the estimate for either type: `movie_finished` with no `counts_from` for a movie, `show_probably_finished` for a show.
`users::finished_by_history`, the judgement a Jellyfin link makes, calls it and adds nothing.
`counts_as_finished` decides whether an entry made or kept against a user's watch state counts from now: the title is `probably_finished`, or it is a show whose title record cannot tell (missing, or with no status or no episode count) and the user has watched one of its regular episodes.
First-start setup, a UI add and a direct add share it.
A Jellyfin link made later does not set `counts_from`: it takes an entry whose title the history shows finished off the list (`users.md`).
`has_started` is true when a user's watch state of a title holds any item, played or with a resume position; first-start setup sorts its users into started, partway and finished by it.

`offered_as_finished` is the rule of the "Finished titles" screen, which an admin uses to take finished titles off the lists, on its own page and as a screen of setup (`ui.md`).
It offers a title when all of these hold:

1. At least one of the entries it is given is for the title; entries for other titles are ignored.
2. None of the title's entries is kept forever.
3. Every one of them was made at setup (`Setup`), and its user has finished the title by their whole watch history, whatever the entry's `added_at` and `counts_from`.
4. No user who does not list the title is partway through it: has started it (`has_started`) and has not finished it.

"Finished" is `users::finished_by_history`, the judgement a Jellyfin link makes: a film the user has played, whenever that was, or a show `show_probably_finished` judges done from its title record.
A show that is still running is never finished.
The list rules take an entry off when its user finishes the title, so an entry of any other origin that is still on a list is unfinished or a deliberate re-add of a finished title, and a title with one is never offered.
The rule takes the entries, a lookup of each user's watch state of the title, the title record and the ids of every user, and reads no store.

`new_entry` builds a `ListEntry` with `counts_from` set to `now` exactly when the title is already finished.
`plan_list_changes` returns the entries to add because a user started watching a title the library holds, and the movie entries to remove because the user finished them.
An add needs a tracked user, no entry yet, and a start that is later than the last time the title left that user's list.
A movie the user has already finished gets no entry, and shows are never removed here because the episode monitor holds the aired set.
A movie entry is removed when `movie_entry_finished` holds for it and it is not kept forever, with a `RemoveFinished` built from that entry.
Watch rows for unknown users are ignored, and the changes come back sorted by user id, media type and TMDB id.

Two functions apply the rules to the store.
`maintain_lists` reads the users, entries, left records and watch state, and applies what `plan_list_changes` returns over the titles in the library: every title a counting torrent record holds (`Store::try_all_torrents`).
When the records cannot be read it returns the error and writes nothing, so an unread library never reads as an empty one.
It then runs the safety net, which reads the entries and leaving times again and gives the designated user exactly the titles `keeping::waiting_for_the_designated_user` names: those on no list and with no leaving time that a torrent added directly holds, or that a torrent DMM fetched was fetched for (rule 26 of the torrent-holds-files design, and ruling 21 of its plan).
A hand-added set therefore puts every title it holds on the designated user's list, and a fetched title whose leaving time was never written goes there too.
A title that is in the library only through torrents DMM fetched for other titles goes on nobody's list and gets no leaving time (rule 27), though a user who starts watching it gets it on their list by `plan_list_changes`.
Because of that second read, a title whose last entry the planned changes took is leaving, and the safety net leaves it off.
`assign_direct_adds` takes the titles new to the library that the torrents the account mirror recorded as added directly hold, every title of each (rule 26), and gives each to the designated user with origin `DirectAdd`, unless it is already on any user's list or has a leaving time.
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
