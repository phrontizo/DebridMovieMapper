# Watchlists and the web UI

Each user has a watchlist.
The lists decide what the library holds: a listed title is fetched, and a title on no list leaves after a delay.
The service keeps its own record of what each user has watched, so that a title can go on a list when the user starts it and come off when the user finishes it.
Users manage their lists in a web UI served under `/ui`.
This page describes the rules, where each is implemented and the tables that hold them.
The module pages under `docs/modules/` give the detail of each module.

## The model

A title is a media type and a TMDB id, written `(MediaType, u64)` in the code and `<m|s>|<tmdb id>` as a key (`store::title_key`).
A movie and a show can share a numeric id, so every key carries the type.

A watchlist entry (`watchlist::ListEntry`) belongs to one user and one title.
It records when it was added, how it got there, a "keep forever" mark and an optional `counts_from` time.
`EntryOrigin` names how it got there: `Ui`, `StartedWatching`, `Trakt` (carried over at setup), `Setup` or `DirectAdd`.
Nothing but setup writes `EntryOrigin::Trakt`.
The page for a title says "Added in the UI" for every `Ui` entry, because an admin can add to another user's list and the entry does not record who added it.

## The rules

1. A title is kept while it is on at least one user's list.
2. A title goes on a user's list when the user adds it in the UI, or by itself when the user starts watching it.
3. A title comes off a user's list when the user removes it in the UI, or by itself when the user finishes it.
   A movie is finished once it is played to the end.
   A show is finished once it has ended and every aired regular episode is played.
   Specials are ignored.
4. "Keep forever" stops an entry coming off by itself.
   Removing it in the UI still works.
5. A title in the library that is on no list is leaving.
   It is removed `REMOVAL_DELAY_SECS` after it left its last list (a week by default), whoever added its copies and whatever anyone's progress on it.
   Going back on any list cancels the removal.
6. A torrent the service cannot identify has no title to list.
   It is left alone and shown as "Unmatched".
7. A title with a copy that holds several films (`tasks::is_multi_feature_collection`) is never removed by rule 5, its single-film copies included.
   The mirror records such a torrent as one film's copy, so removing that film would delete the others with it.
   A title is also kept while a copy of it in the provider listing has no persisted identification, since that copy might hold several films.
   The library shows a collection as "Collection" in place of "Leaving".

Rule 5 starts only from a title's last entry leaving.
A title in the library that is on no list and has no leaving time is not leaving: the next list maintenance gives it to the designated user (see "Titles added to the library directly").
A title with no leaving time is never removed.

### Where each rule is implemented

| Rule | Code |
|---|---|
| The entry and the list rules as pure functions | `watchlist.rs` (`started_watching`, `movie_finished`, `show_finished`, `plan_list_changes`) |
| Applying list changes, keeping the leaving table right | `Store::apply_list_changes`, `Store::remove_user` |
| Started and finished movies, and the safety net | `watchlist::maintain_lists`, run by the reconcile job and after each Jellyfin sync |
| A finished show coming off a list | `tasks::monitor_episodes` (`take_finished_listers_off`) |
| What to fetch and what to remove for a title | `wanted::reconcile_title`, `tasks::plan_reconcile_ops` |
| The removal itself | `tasks::reconcile_wanted`, through the idle-gated `execute_remove` |
| The multi-film exemption | `TitleView::exempt_from_removal`, set from `tasks::multi_feature_hashes` |

### Starting to watch

"Started watching" applies only to a title the library holds.
A Jellyfin server can serve media that does not come from this service, and playing one of those puts nothing on a list.
It means the user's watch state holds a played mark or a resume position on one of the title's items that is newer than both the time the user's tracking began (`tracking_since`) and the time the title last left this user's list.
The second condition stops old progress putting a title back after the user removed it.
Watching more of it afterwards does put it back.
A user who finishes a title in one sitting without it on their list gets no entry.

### Re-watching

An entry created for a title its user has already finished gets `counts_from` set to the moment it was added.
Watch marks older than that time are ignored for the entry, both for "finished" and for which episodes to fetch.
The entry therefore stays until the user watches the title again or removes it.
This holds for every way an entry is created, and `watchlist::counts_as_finished` decides it.
It also covers a show whose title record cannot say whether it is finished (no status, or no episode count) when the user has watched one of its regular episodes.

A kept title is a separate case.
"Stop keeping" on a title its user has finished lets the entry come off at the next list maintenance.
The page for the entry says "Finished. It stays because it is kept forever." beforehand.

### Which episodes are fetched

A listed movie is fetched when the library has no present copy.
A listed show gets every aired regular episode that no present or `Pending` copy covers, except the episodes every listing user has watched.
The rule is the same however the entry was made.
Where any lister keeps the title forever, an episode the library owned is fetched even if every lister has watched it, so a kept title is restored when a copy lapses.
An entry with a `counts_from` ignores older watch marks, so a re-watch fetches the whole run.
The service knows an episode is watched only if a watch source reported it, so an episode that was never in the library counts as unwatched and is fetched.
Specials are never fetched.

### Pacing the fetches

Setup, or a direct add of one season, can make thousands of episodes wanted at once.
Two limits keep the number of searches down (`fetch_pacing.rs`).

- Each run of the reconcile job and of the episode monitor starts at most `FETCH_BUDGET_PER_RUN` searches (default 60).
  Titles added in the UI go first, oldest entry first, and the rest follow.
  What does not fit waits for a later run.
- A search that finds no acceptable release (`NoAcceptableRelease`) is not repeated for a day, and after a second miss it is repeated weekly.
  The record is kept per movie and per episode and survives a restart.
  A search that could not run, and a busy provider, change nothing and are retried on the next run.
  A new entry for a title clears its misses.

The budget counts searches started.
A title whose request cannot be built (no IMDB id anywhere, or a TMDB failure) still spends one unit per run.

### IMDB ids

The scraper is keyed by IMDB id.
The id comes from an owned copy of the title when one has it, else from the title's cached record, else from TMDB's external ids.
Setup carries over the IMDB id stored with each Trakt row, so a title that depends on it stays fetchable.

### Removal

Removal deletes every copy of the title, engine-acquired and account-mirror alike, through `execute_remove`.
It is idle-gated (`ReadActivity::all_idle`), so a removal never interrupts a stream, and a deferred removal is retried on a later run.
A suspect provider listing plans no removal.
The list rules read the lists through `Store::list_snapshot`, which fails on any table or row it cannot read, so an unreadable list never makes a title look unlisted.
When that read or a write of the rules fails, the reconcile job logs it and ends the run before it removes anything, and a failed clearing of leaving times does the same (`docs/modules/scheduler.md`, `docs/modules/tasks.md`).
Once a hash's delete has succeeded it is recorded in `removed_hashes` before its record is forgotten, so the account mirror does not adopt the copy again from a listing fetched before the delete.
A copy the user adds back afterwards goes on the designated user's list and is not removed again.

A copy with `Manual` provenance (legacy records only) is removed with its title like any other copy.
Setup suggests "keep forever" for a title that holds one.
Dedup never removes a `Manual` copy, and the upgrade engine still skips its title (invariant M-1).

### Titles added to the library directly

A torrent added to the debrid account outside the UI appears through the account mirror.
When that brings a title into the library that was not there before, and the title is on no list and has no leaving time, it goes on the designated user's list with origin `DirectAdd` (`watchlist::assign_direct_adds`).
The designated user is the user named by the `ui_settings` key `DIRECT_ADD_USER`, or the admin created first when the key is absent or names a user who no longer exists.
An admin changes it on the users page.
A direct add of another copy of a title already in the library changes no list.

## Watch state

The service keeps watch state per user and title (`watch_state.rs`).
For a movie it holds a played mark, a resume position and a last-played time, and for a show the same three per episode.
An item with a resume position counts as in progress whether or not it is also marked played.
The store has no source-specific fields.

The store is the service's own record.
Jellyfin stops reporting an item when its title leaves the library, and the service keeps what it knew.
Only a report about an item Jellyfin still holds changes the stored state, and that includes a user marking it unplayed.
Without Jellyfin no watch state exists, lists change only in the UI, and nothing comes off a list by itself.

### Reading Jellyfin

Watch state is read only when `JELLYFIN_URL` and `JELLYFIN_API_KEY` are set, and only for users linked to a Jellyfin account (`jellyfin_sync.rs`).

- A full read of each linked user's played and in-progress movies and episodes runs at start-up and every `JELLYFIN_SYNC_INTERVAL_SECS` (default 300).
- Jellyfin's Webhook plugin is optional.
  An event makes the service read that user's item at once, and while events are being applied the periodic read drops to once an hour.
  An event that fails does not count as applied.
- An event for a playback progress save is acknowledged and skipped.
  The stop event and the finishing save are applied.
- The first event for a user with no stored watch state makes the service read that user's whole Jellyfin history, as their first reading, so that history never counts as a title just started.
- The webhook URL carries a secret the service generates at setup, and the users page shows the URL to an admin.
- A read that fails keeps the previous state, and no list changes on the strength of it.
- A reading is never stored for a Jellyfin account its user is no longer linked to.

An item is mapped to a title by its path under `JELLYFIN_RCLONE_MOUNT_PATH`, using the `[tmdbid-N]` folder and `vfs::parse_se_all` for the episode.
When the path does not resolve, the item's own TMDB id with its season and episode is used.
Watch marks on such an item are recorded, but they put a title on a list only if the library holds it.

## Users and sign-in

Every user is a service user with a name and a role, admin or user.
A local password and a link to a Jellyfin account are optional attachments, and a user can have both (`users.rs`, `auth.rs`).

- Sign-in is one form with a name and a password.
  The service checks the local password if one is set, and otherwise checks the password against Jellyfin for a linked user.
  Failed sign-ins are limited per user, whichever of their names is typed.
- A user's name may not equal another user's Jellyfin user name.
- One Jellyfin account links to at most one user.
- Linking a user reads that account's history as part of the link.
  The link is refused when Jellyfin cannot be read.
  Nothing that reading brings takes a title off the user's list, and the page says how many titles on their list the user has already finished.
- At least one admin must have a local password, so a Jellyfin outage cannot lock everyone out.
  The last such admin cannot be removed or demoted.
- Removing a user removes their entries.
  Titles then on no list start leaving, and the page that confirms the removal says how many.
- Changing or clearing a password ends that user's other sessions, and so does removing a Jellyfin link or moving it to another account.
- Passwords are stored as Argon2id hashes.
  A session is a random token in an `HttpOnly`, `SameSite=Strict` cookie, held server-side with an expiry of 30 days.

| Action | User | Admin |
|---|---|---|
| Browse the library, open a title, search | yes | yes |
| Add to, remove from and keep forever on their own list | yes | yes |
| Put back a leaving title, which adds it to their own list | yes | yes |
| See who lists a title | yes | yes |
| Change another user's list, from that title's page | no | yes |
| Users page, linking, the designated user, the webhook URL | no | yes |
| First-start setup | n/a | yes |

Every UI route carries three guards: the `Host` allowlist (`UI_ALLOWED_HOSTS` adds names to it), the same-origin check on POST, and the refusal to be framed.
Passwords travel over plain HTTP on the local network, as the Jellyfin API key and the WebDAV traffic do.
A TLS proxy in front is the way to reach the service from outside.

## First-start setup

The database records whether setup is finished (`Store::setup_finished_at`).
Until it is, every UI route leads to setup, and anyone who can reach the page can run it.
Only `setup::confirm` finishes it.

Until setup is finished the service removes nothing from the library and starts no new fetch.
The gate covers the watchlist removals, the upgrade pass, dedup removals, the same-hash duplicate deletion, the dead-torrent reap in `observe` and every new acquisition.
Two things still delete, because they only finish work the engine had already begun: `observe` settles acquisitions that were in flight (a copy it rejects is not replaced), and the staging sweep deletes torrents the engine added and never recorded.
The scan, identification, the account mirror, the selection pass, the VFS, WebDAV and repair on read run as normal.
A v1 install that is upgraded and left alone therefore keeps behaving as it did.
`docs/architecture.md` lists the jobs the gate stops.

The steps are:

1. The admin: a name and a password, and optionally a Jellyfin link.
2. The other users, each with a password, a Jellyfin link or both.
3. The lists a Trakt setup stored, shown only when the database holds any.
   Each stored name goes to a user or is skipped, and its titles become that user's entries.
   The watched movies and episodes stored with those rows become that user's watch state.
4. The titles already in the library, each with what is known about it, a suggested list and a "keep forever" tick.
5. The confirmation: how many titles go on a list, how many leave and on what date, and how many movies and episodes the service will start fetching.
   Nothing is written until this step is confirmed, and it is written in one transaction (`Store::commit_setup`).

The suggestion for a title in the library (`setup::suggest`) takes the first row that applies:

| What is known | Suggested list |
|---|---|
| A stored list that step 3 gave to a user has it | that user's |
| Some user started it and has not finished | those users' |
| Nobody has started it | the admin's |
| Everyone who started it has finished it | the admin's |

A title with a `Manual` copy is also suggested "keep forever".
A suggestion is never no list.

For a title in the library the table decides who lists it.
A stored list feeds the suggestion, and becomes an entry in its own right only for a title that is not in the library.
By default nothing leaves.
A title leaves only when the admin sets its row to no list, or presses "Let the finished titles leave", which leaves a row marked "Keep forever" alone.
A title on no list at confirmation starts its delay at that moment.

A finished title the admin keeps counts only plays made after setup.
For a finished show of which the library holds only some episodes, the service therefore fetches the rest, and the confirmation counts them.

Setup refuses to show the library step or to confirm while Jellyfin cannot be read for a linked user, or while the library cannot be read from the database.
The confirmation is bound to the summary it was drawn from, and asks the admin to look again when the choices changed in the meantime.
After a confirmation, setup removes the stored Trakt accounts and lists.

## Tables

`store.rs` holds the tables (schema v9, see `docs/design/database.md`).

| Table | Holds |
|---|---|
| `users` | `UserRecord`s by user id |
| `sessions` | `SessionRecord`s by token |
| `ui_settings` | the setup draft, the designated user and the webhook secret |
| `watchlist` | `ListEntry`s, keyed by user, media type and TMDB id |
| `list_left` | a `LeftRecord` for each entry that left, keyed the same way |
| `leaving` | the time a title's last entry left, while nobody lists it |
| `watch_state` | a `TitleWatch` per user and title, keyed the same way |
| `titles` | the cached `TitleRecord` of a title, from TMDB |
| `fetch_misses` | a `FetchMiss` per movie or episode slot |
| `removed_hashes` | the time the reconcile job removed each hash, for a day |

A title has a `leaving` row exactly while no user lists it.
The `users`, `watchlist`, `list_left`, `leaving` and `watch_state` tables exist nowhere else.
