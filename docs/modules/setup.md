# `setup.rs`

First-start setup: the draft the setup pages keep, the suggestion for each title already in the library, the watch reading the suggestions come from, and the confirmation that finishes setup.
The pages are in `ui/pages/setup.rs`, and the connections and settings screens in `ui/pages/setup/connections.rs` (see `ui.md`).

Until setup is finished the service fetches nothing, and removes nothing but what `observe` and the staging sweep finish of work already begun (`tasks.md`), and only `confirm` sets `setup_finished_at`.
If the admin changes nothing, every title in the library goes on the lists suggested for it, and the titles the finished titles screen then offers go on no list, because that screen shows them ticked.
A title starts leaving only when its row comes to no list, in the library table or on the finished titles screen.

## The draft

`SetupDraft` is kept as JSON under the `ui_settings` key `SETUP_DRAFT` (`setup_draft`), so setup survives a restart and resumes at the step it was on.
It holds the step (`SetupStep`: `Admin`, `Users`, `Library` or `Confirm`), the users to create and the admin's row choices.
`SetupStep::next` gives the step a step's own button leads to, and `SetupStep::previous` the one "Back" leads to: the users step leads on to the library step, and the library step back to the users step.
A draft stored at the Trakt step, which earlier builds had between the users and the library, reads as the library step (`#[serde(alias = "Trakt")]`), and the Trakt mapping such a draft holds is ignored.
Its `revision` is a fresh random value on every save, which binds a confirmation to the summary it was sent from (`ui.md`).
`finished_submitted` says whether the finished titles screen was sent since the library table was last sent and the draft's users last changed; that screen is no `SetupStep`, since a new variant would need a schema version step, so the draft is at `Confirm` while it shows (`ui.md`).
A draft stored before the field existed reads it as `false`.
`connections_done` and `settings_done` say whether the connections screen and the settings screen were sent and accepted; neither screen is a `SetupStep` either (`ui.md`).
A draft stored before they existed reads both as `false`, so an admin who was part-way through setup when the service was upgraded lands on the connections screen and keeps the rest of the draft.
`jellyfin_server` is the id of the Jellyfin server the draft's links were made on, which the confirmation checks the settings record still names.
It is never shown or logged, and the draft's `Debug` says only whether it is set.
`changing` (a `Changing`: `account`, `server`) marks a change the connections screen's save is making that the draft must follow; the save stores it before the change and clears it with the store that follows (`ui.md`).
`links_taken` says that a change of the Jellyfin connection took links away since the users step was last sent, and the users step says so while it is set.
A draft stored before these fields existed reads them as unset.
A `DraftUser` has a 16-hex-character id, a name, a role, an Argon2id hash when the user has a password, and an optional Jellyfin link as (Jellyfin id, user name).
Its `Debug` prints the hash as `<redacted>`.
The first user is the admin.
`rows` maps a `title_key` to a `RowChoice`: the users whose lists the title goes on (empty for no list) and whether those entries are kept forever.
A title with no row takes its suggestion.

`SetupDraft::remove_user` removes any user but the first and takes their id out of every row.
A row that loses its last user that way is deleted, so its title takes its suggestion again instead of going on no list.
A row the admin had already set to no list stays as it is.
A row that names a user the draft does not have is ignored, both in the table and at the confirmation, and its title takes its suggestion.

Two changes made on the connections screen while setup is open change the draft too.
`SetupDraft::library_changed`, after a switch to another debrid account, drops `rows` and `finished_submitted`, and a draft past the library step goes back to it, since the answers were about the old account's titles.
`SetupDraft::jellyfin_changed(server)`, after a change to another Jellyfin server or a clear, names `server` as the server the draft's links are made on, whether or not the draft held a link, and takes every link out of the draft, because each was to an account of the old server.
A user other than the first who is then left with neither a password nor a link is taken out with `remove_user`; the first user is the admin and always has a password.
A draft that held a link goes back to the users step, its finished titles screen is due again, and `links_taken` is set.

`SetupDraft::finish_interrupted` finishes what a save cut short left marked in `changing`, for a caller that knows no save is in flight: `library_changed` for an account, `jellyfin_changed(None)` for a server, and only those, whether or not the switch itself was made, since at worst the admin passes a step again.
It clears the mark and says whether one was set.
`finish_interrupted_change(store)` runs it at the start of the process, before the UI answers (`main.md`): a stored draft with a mark is finished and stored again with a fresh revision, and a draft with none, one that does not decode, or none at all is left as it is.
A setup POST runs it too, once it holds the draft lock (`ui.md`).

## Suggestions

`suggest(admin_id, part_way, finished)` picks the lists like this:

| What is known (`Known`) | Suggested lists |
|---|---|
| `PartWay`: some user started it and has not finished | those users' |
| `AllFinished`: everyone who started it has finished | the lists of the users who finished it |
| `NobodyStarted`: nobody has started it | the admin's |

The rows are checked in that order.
A title only other users finished therefore goes on their lists and not on the admin's, so the finished titles screen can offer it: every user who lists it has finished it.
The table names them, as "Jo has finished it" or "Jo and Kim have finished it".
A suggestion never marks a title "keep forever".
A suggestion is never no list.

A user started a title when their state in the watch reading holds any item for it (`watchlist::has_started`).
They finished it when `watchlist::movie_finished(watch, None)` holds for a movie, or `watchlist::show_probably_finished(watch, title_record)` for a show (`watchlist::probably_finished`).
The labels and the suggestions use that estimate as it is.
An entry gets `counts_from = now` from `watchlist::new_entry` when its user finished the title by that test, and also for a show whose title record is missing or has no status or no episode count (none or zero) when the user has watched at least one of its regular episodes.
The episode monitor judges such a show from fresh data on its first run, and an entry with no `counts_from` would then be taken off at once for plays made before setup.
That rule is `watchlist::counts_as_finished`, which a UI add and a direct add share; a Jellyfin link made after setup sets no `counts_from` and judges by `users::finished_by_history` instead, taking finished entries off (`users.md`).
Such a show still reads as partway through, so it stays on its watcher's list.

## The watch reading

`SetupWatch` maps a user id to the `TitleWatch` of each title.
`read_watch` builds one: for every draft user with a Jellyfin link, `JellyfinClient::user_items` folded through `jellyfin_sync::updates_for` with no previous state.
Jellyfin is the only source of watch history at setup, so without it nobody has started anything and the finished titles screen has nothing to offer.
A play Jellyfin reports with no date is stamped one second before the reading.
Stamped at the reading's own time, it would count as watched at the `counts_from` that a confirmation in the same second gives its entry, and the first list maintenance would take the entry off as finished.
`watched_shows` names the library's shows that some user in a reading has watched a regular episode of; the pages fetch those shows' title records when they take a reading (`ui.md`).
The reading fails as a whole when any linked user's read fails, or when a user is linked and Jellyfin is not configured.
A failed reading stops the library step, the finished titles screen and the confirmation.
Reading it as "nothing watched" would give a finished title an entry that the first list maintenance takes off as finished, and the title would then leave although the confirmation said it would stay.

## The plan

`plan` turns a draft, the library and the title records into what the confirmation writes.
`library_rows`, `finished_rows`, `summarise` and `confirm` each plan from what `gather` reads: `Store::setup_snapshot`, which holds the owned records and the title records from one read transaction (`store.md`), and the torrent records (`Store::try_all_torrents`).
The owned records are grouped into titles by `tasks::group_owned`, the grouping the reconcile plan, the episode monitor and the upgrade pass use.
The library leaves out a title that is in it only through torrents DMM fetched for other titles (`keeping::only_came_along`, rule 27 of the torrent-holds-files design), so setup gives such a title no row, no list and no leaving time.
The setup pages take the shows in the library for a watch reading from the same `gather`.
When either read fails, all four return the error, and nothing is planned or written.
A table read as empty would make every title look unowned or every finished show look unfinished, and a finished show given an entry with no `counts_from` would start leaving after the first list maintenance.
Setup reads nothing a Trakt setup stored: the step to schema v10 deletes the `trakt_tokens` and `wanted` tables that build filled.
Because all four go through `plan`, the table, the finished titles screen, the summary and the commit agree.

- A title in the library goes on exactly the lists of its row, or of its suggestion when the draft has no valid row for it.
- "Keep forever" on a row sets `keep_forever` on every entry that row creates.
- A title in the library whose row comes to no list starts leaving at the confirmation's `now`, and no title is both listed and leaving.
- Every entry is for a title in the library, and has origin `Setup`.
- Every entry is made with `new_entry`, so a title its user has already finished counts from `now`.
- The watch state written is the reading's for each draft user.
  No item it writes is timed at or after the confirmation's `now`: a later time is lowered to `now - 1`, so no item counts as watched at an entry's `counts_from = now`.

`library_rows` returns a `LibraryRow` for each title in the library, sorted by title, with its suggestion and the choice the confirmation would use.
The title and year come from the title record, else from what the owned copies were identified as, else "Title not known yet" (`titles::UNKNOWN_TITLE`), the name every page gives a title whose name is not known.

`finished_rows` returns a `FinishedRow` for each title in the library that the finished titles screen offers, sorted and named as `library_rows` sorts and names them, with the ids of its listers.
It applies `watchlist::offered_as_finished` to the entries the plan would make: the listers are the lists the table chose for the title, "keep forever" is its row's mark, and every entry has origin `Setup`.
The watch state is the plan's, and the users are the draft's.
It fails when the read the plan makes fails, as `library_rows` does.
`library_and_finished_rows` gives both from one read and one plan, for the library step, whose table and button come from the same reading.

`summarise` returns a `SetupSummary`: how many titles in the library go on a list, how many leave, when those are removed (`now` plus `REMOVAL_DELAY_SECS`), and what will be fetched.
Setup lists only titles in the library, so a listed film has nothing to fetch, and only shows are counted.
For a listed show with an `episode_count`, the episodes to fetch are that count less the regular episodes the library holds and those every lister has watched (counted from their entry's `counts_from`), never below zero.
Such a show counts in `shows_to_fetch` when it has episodes to fetch.
A listed show with no `episode_count` counts in `shows_to_fetch` only.

## Confirming

`confirm(store, draft, watch, now)` returns `Ok(false)` and changes nothing when setup is already finished.
It fails and writes nothing when the draft's first user is not an admin with a password hash, or when the read it plans from fails.
Otherwise it computes the plan from the library as it is at that moment, builds a `store::SetupCommit` and writes it with `Store::commit_setup`, in one transaction (`store.md`).
Users get `created_at = now`, and `tracking_since = now` when they are linked, as `users::add_user` would give them.
The first user becomes the designated user for titles added to the library directly, and the webhook secret is a new `auth::new_token()`.
The log line it writes holds counts only.

Setup never calls `users::add_user` or the Jellyfin sync, and it leaves the engine's fetch switch alone.
Before the confirmation it writes, besides the draft, the settings record from its connections and settings screens, and the title records of watched shows, which the pages fetch through `titles::refresh_titles` into the cache the scan loop fills.
The reconcile job and the episode monitor turn fetching on once they find setup finished, and the pages nudge both after a confirmation.
