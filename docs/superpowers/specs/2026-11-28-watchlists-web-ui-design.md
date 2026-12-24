# Watchlists and web UI, stage 1: design

**Date:** 2026-11-28 · **Status:** approved · **Branch:** `v2`

## Why

Trakt's free tier limits the number of devices per account and tracks watched state for only 100 shows.
The service depends on Trakt for two things: each user's watchlist, and what each user has watched.

This work retires Trakt and moves both into the service.
Each user gets a watchlist that they manage in a web UI served by the service.
The service keeps its own record of watch state, and the players feed it.
Stage 1 reads it from Jellyfin where one is configured, and stage 3 adds Kodi directly.
Jellyfin is optional: a deployment without it has watchlists that change only in the UI.
Kodi and Jellyfin both keep working as players.
This is an evolution of v2: the existing reconcile core and jobs are changed in place.

## Stages

The full request is five projects, built in this order.
This document designs stage 1 and records what was agreed about the others.

1. Users, sign-in, first-start setup, watchlists, the watch-state store fed from Jellyfin, the library, watchlist, title and search pages, and the removal of Trakt.
2. Re-match of a wrongly identified movie, show or episode, and "mark as bad" to fetch a different copy.
3. A direct Kodi connection and writing watch state back to Kodi and Jellyfin.
   The service then keeps the two in step, in place of a script that copies Kodi's watches into Jellyfin.
4. Sign-in: a second factor (TOTP), the lock after failed attempts, and how failed attempts made through this service count towards Jellyfin's own lock.
5. Recommendations per user, from TMDB.

Agreed so far for the later stages:

- Stage 2 starts from a change of model, which the owner decided on 30 November 2026: a torrent is no longer one title's copy.
  A torrent holds files, and each file is a copy of a film or of an episode, or of nothing the service can place.
  The titles in one torrent need not be related.
  Today each torrent has one identification and one owned record, and a torrent that holds several films is identified as its largest one.
  The code works round that in several places: the exemption from removal of a film with such a copy, the upgrade engine's skip of its title, dedup's guard, the rejection of a pack at a fetch, the copies an account move leaves out and counts (`docs/modules/account_move.md`), and the protection of a show's copy that holds a file with no episode code.
  The new model takes the place of those special cases.
  It is the foundation the rest of the stage builds on, since a re-match and the placing of a file ask the same question of one file, and it goes into the stage's schema version step.
  A torrent can only be removed whole.
  So a title that nobody lists, whose copy shares a torrent with a title that is kept, stays in the library, and the library shows it with an attribution of where it came from.
  The stage's design settles what the attribution says.
  Until the stage is built, the special cases stay as they are.
- Stage 2 also gives a title's page the releases behind it: which ones are available, which one was chosen, and the scores that decided it.
  An admin can pick a particular release in place of the chosen one, and can blacklist a release from the same place.
  A picked release still takes part in upgrades, so it needs a record of its own kind and cannot reuse `Manual`.
  A blacklisting made by hand should not expire as the automatic ones do; the stage's design settles how long it lasts.
- Stage 2 removes the `Manual` kind of copy.
  Nothing creates one on purpose: an owned record written before the service recorded why it fetched something reads as `Manual` by default (`Default for Provenance` in `src/store.rs`).
  It still changes four things for a title that has one: dedup never removes that copy, the upgrade engine skips the whole title, `acquire` does not clear its record when the copy has lapsed, and setup suggests "keep forever".
  "Keep forever" on a list is how a title is protected now.
  The removal is a schema version step that rewrites each remaining `Manual` record as an ordinary one, then the four special cases and invariant M-1 go.
- Stage 2 also takes what an audit of leftovers found on 29 November 2026, which goes into the same schema step.
  Nobody but the owner runs a `v2` build, so their database is the only one that has to be carried forward.
  A hand-added copy whose files carry no episode code, such as an anime numbered straight through or a special, gets those files mapped to episodes as a fetched copy does, so that dedup can judge it.
  Every hand-added copy is fully adopted, as the owner decided: its audio and subtitle tracks are read, its quality is recorded, and it is then upgraded like any other copy.
  The stage's design settles only how that first wave of checks and upgrades is paced.
  The exception is a hand-added copy that still holds a file the service cannot place: dedup does not remove it and no upgrade replaces it, because the owner decided that what the service did not add and cannot identify stays in the account.
  Stage 2 widens what can be placed by reading such a copy's files as it reads a fetched copy's, and changes nothing else for them.
  The copy still leaves with its title once nobody lists the title, like any other.
  The Trakt tables, their stored types, setup's import step and the `Trakt` origin of an entry go, and so do the `InProgress` kind of provenance and the user name a `Watchlist` entry records, which nothing reads.
  A release the service fetched to replace a hand-added copy is shown as "added directly" on the title's page; the record of how a copy arrived is corrected with the rest.
- Stage 2 is built in parts, each with a design of its own, which `2026-12-08-torrent-holds-files-design.md` lists under "The parts of stage 2".
  Parts 1 to 5 are built.
  Part 4 (`2026-12-21-checking-unread-files-design.md`) reads the tracks of every film and episode file DMM can read, the packs DMM fetched included, as the owner widened it on 21 December 2026, and replaces the files with the wrong sound.
  Part 5, the points an admin sets (`2026-12-21-points-design.md`), was added by the owner on 21 December 2026 (`docs/superpowers/plans/2026-12-21-points.md`).
  It lets an admin give points to each resolution, source, codec and kind of picture, and those points decide what DMM fetches, serves, replaces and removes.
- A release picked above `MAX_RESOLUTION` stays while `ALLOW_RESOLUTION_DOWNGRADE` is off, which remains the default.
  It takes part in upgrades again when the limit is raised to cover it, or when downgrades are allowed.
  Superseded on 23 December 2026 by rules 12 and 26 of the points design (`2026-12-21-points-design.md`): the setting is gone.
- Stage 3 uses Kodi's built-in JSON-RPC interface, with no add-on.
  The service keeps a TCP connection to each box (port 9090), receives `Player.OnStop` and `VideoLibrary.OnUpdate`, reads the one item that changed, and does one full read on every connect.
  Kodi items are matched by file path.
  Each box, or Kodi profile, is assigned to one user.
  When both sides changed, a watched mark is never undone by a sync and the newest resume position wins.
- Stage 4 was added after stage 1's final review: until then a user is locked for one minute after five failed sign-ins, with no second factor.
- Stage 5 uses TMDB's per-title recommendation lists. Torrentio has nothing comparable.
- The recommendation pages reuse the shared title list described below.

Future work outside the five stages:

- A direct swap of a season pack for a better season pack within `MAX_RESOLUTION`, for example a 720p pack for a 1080p one.
  The upgrade pass has no such step: it moves the pack's episodes to better cached single-episode releases, and folds those into a cached season pack when one is at least as good.
  A pack therefore stays when the better release is cached only as a season pack.
  `docs/modules/upgrade.md` describes the two steps.
- Ratings for a title, from TMDB and from Rotten Tomatoes, which the owner asked for on 30 November 2026.
  The service already reads TMDB's vote average and vote count with its search results (`src/tmdb_client.rs`), where they help to score a match (`src/identification.rs`), and no page shows them.
  TMDB does not carry Rotten Tomatoes' figures, so the design has to settle where those come from, and where a rating is shown.
- A show's seasons and the episodes of each, with their air dates, those still to come included, which the owner asked for on 30 November 2026.
  A title's page shows only the next episode's date today (`next_episode_text` in `src/ui/pages/title.rs`).

## Goals for stage 1

- Users sign in to the UI, with a local password, Jellyfin credentials, or both.
- Each user has one watchlist. Titles are added and removed in the UI, added automatically when the user starts watching, and removed automatically when the user finishes.
- The library is kept by the watchlists: a title on no list leaves after a delay, and the UI shows it leaving.
- Watch state is read from Jellyfin and stored by the service.
- Search finds titles on TMDB and adds them to the user's watchlist, and the service fetches them through the existing acquisition engine.
- First-start setup works from a v1 database, from a v2 database with Trakt data, and from a fresh install.
- The Trakt client, the enrolment page, the Trakt jobs and the Trakt settings are removed.

## Non-goals for stage 1

- Re-match, mark-as-bad, the Kodi connection, write-back to players and recommendations (stages 2, 3 and 5).
- A second factor at sign-in and changes to the lock after failed sign-ins (stage 4).
- Changing watch state in the service's UI. The players are the only place a watched mark or resume position is changed.
- Importing from Trakt's API. Setup carries over the lists the service already stores.
- A JavaScript framework or a Node toolchain.
- TLS in the service. A reverse proxy provides it where needed.
- Authentication on the WebDAV tree, which stays as it is.
- An admin "remove now" that skips the delay.
- Starting playback from the UI. A link into Jellyfin's web interface and a "Play on" command for Jellyfin apps and Kodi boxes were considered and dropped.

## Anti-goals

- An upgrade from v1 or v2 that deletes anything before an admin has finished setup and seen what will leave.
- A second per-user list, such as a "following" list, or any lifecycle control outside the watchlist.
- Page wording that assumes the reader knows about debrid accounts or torrents. Pages say "the library".

## The model

A title is a media type and a TMDB id, as everywhere else in the code.

### Watchlist entries

A watchlist entry belongs to one user and one title, and records:

- when it was added;
- how it got there: added in the UI, added when the user started watching, imported from Trakt, added at setup, or added to the library directly;
- a "keep forever" mark;
- an optional "counts from" time, explained under re-watching.

### The rules

1. A title is kept while it is on at least one user's watchlist.
2. A title goes on a user's list when the user adds it in the UI, or by itself when the user starts watching it.
3. A title comes off a user's list when the user removes it in the UI, or by itself when the user finishes it.
   A movie is finished once it is played.
   A show is finished once it has ended and every aired regular episode is played.
   Specials are ignored, as they are today.
4. "Keep forever" stops an entry coming off by itself. Removing it in the UI still works.
5. A title in the library that is on no list is leaving.
   It is removed `REMOVAL_DELAY_SECS` after it left its last list (default 7 days), whoever added its copies and whatever anyone's progress on it.
   Going back on any list cancels the removal.
6. A torrent the service cannot identify has no title to list. It is left alone and shown as "Unmatched" until stage 2 can re-match it.
7. A torrent that holds several films (`tasks::is_multi_feature_collection`) is never removed by rule 5.
   The mirror records it as one film's copy, so removing that film would delete the others with it.
   Dedup and the upgrade engine already leave such a torrent alone for the same reason.
   Its title is shown as "Collection" in place of "Leaving" until stage 2 can give each film its own title.

Rule 5 replaces Trigger A, Trigger B, `REMOVE_FINISHED_SHOWS` and the rule that a torrent the user added is never removed by the lifecycle.

### Starting to watch

"Started watching" applies only to a title the library holds.
One Jellyfin server can serve media that does not come from this service, for example films in a folder on a local disk, and the API key reports watch state for those too.
Playing one of them adds nothing to a list, so the service never fetches a copy of something that server already has.

It means the watch source reports a played mark or a resume position on one of the title's items that is newer than both of these:

- the time the user's watch state started being tracked;
- the time this title last left this user's list.

The second condition stops old progress putting a title straight back after the user removed it.
Watching more of it afterwards does put it back.
A user who finishes a title in one sitting without it being on their list gets no entry.

### Re-watching

When an entry is created for a title the user has already finished, its "counts from" time is set to the moment it was added.
Watch marks older than that time are ignored for this entry, both for "finished" and for which episodes to fetch.
The entry therefore stays until the user watches the title again or removes it.
This applies to every way an entry is created, including setup.

### Titles added to the library directly

A torrent added to the debrid account outside the UI appears through the account mirror, as it does today.
When that brings a title into the library that was not there before and is on no list, the title goes on one designated user's list.
The designated user is the first admin by default and can be changed on the users page.
A direct add of another copy of a title already in the library changes no list.

### Which episodes are fetched

A movie on a list is fetched when the library has no present copy, as today.

A show on a list gets every aired regular episode that no present or pending copy covers, except the episodes every listing user has already watched.
The rule is the same however the entry was made, so a show that enters through setup, a direct add or "started watching" is completed like one added in the UI.
This is today's catch-up rule, applied to every listed show.
It replaces today's watchlist rule, which fetched the whole run including watched episodes.
An entry with a "counts from" time ignores older watch marks, so a re-watch fetches the whole run.

The service only knows an episode is watched if a watch source reported it, so an episode that was never in the library counts as unwatched and is fetched.
A cached copy costs no storage and no download, which is why this is acceptable.
The two guards below keep the volume of searches in check.

### Pacing the fetches

Setup, or a direct add of one season, can make thousands of episodes wanted at once.

- Each run of the reconcile job and of the episode monitor starts at most `FETCH_BUDGET_PER_RUN` searches (default 60).
  Titles a user added in the UI are taken first, oldest entry first, and the rest follow.
  What does not fit waits for a later run.
- A search that finds no acceptable copy is not repeated for a day, and after a second miss it is repeated weekly.
  The service records this per movie and per episode, and the record survives a restart.
  It covers only `NoAcceptableRelease`. A search that could not run, or a busy provider, is retried on the next run as today.
  Removing an entry and adding it again clears the record for that title.

A kept-forever title is restored when a copy lapses, including episodes that are already watched.
This is the behaviour the reconcile core has today for a title with manual provenance.

Legacy records with `Manual` provenance are no longer exempt from removal by the lifecycle.
Setup suggests "keep forever" for them, which gives the same protection in a form the UI shows.
Dedup still never removes a `Manual` copy and the upgrade engine still skips their titles (invariant M-1), both unchanged.

### IMDB ids

Torrentio is keyed by IMDB id.
Today the id Trakt supplies is preferred over TMDB's, because TMDB's mapping is missing for some titles.
With Trakt gone, the id comes from an owned record of the title when one exists, and otherwise from TMDB's external ids.
Setup carries over the IMDB id stored with each Trakt row, so a title that depends on it stays fetchable.

### Removal

Removal deletes every copy of the title, engine-acquired and account-mirror alike, through the existing `execute_remove`.
The existing guards still apply: the library must be idle (`ReadActivity::all_idle`), and a suspect provider listing plans no removal.
A removal that is deferred is retried on a later tick.

## Watch state

### The store

The service keeps watch state per user and title.
For a movie it holds a played mark, a resume position and a last-played time.
For a show it holds the same three per episode.

The store is the service's own record.
Jellyfin stops reporting an item when its title leaves the library, and the service keeps what it knew.
Only a report about an item Jellyfin still holds changes the stored state, and that includes a user marking it unplayed.

An item with a resume position counts as in progress whether or not it is also marked played.

The store has no source-specific fields, so stage 3 can feed it from Kodi through the same interface.

### Reading Jellyfin

Watch state is read only when `JELLYFIN_URL` and `JELLYFIN_API_KEY` are set, and only for users linked to a Jellyfin account.
The API key already has access to every user's data.

- The service does a full read of each linked user's played and in-progress movies and episodes at start-up and every `JELLYFIN_SYNC_INTERVAL_SECS` (default 300).
- The service also accepts events from Jellyfin's official Webhook plugin, which is optional.
  An event makes the service re-read that user's item at once.
  While events are arriving, the periodic read drops to once an hour.
- The webhook URL carries a secret the service generates. The users page shows the URL to the admin.
- A read that fails keeps the previous state, and nothing is added to or removed from a list on the strength of it.

Jellyfin's own event socket is not used.
It sends play-state changes only to the affected user's signed-in sessions, so a connection using the API key never receives them.

An item is mapped to a title by its path under `JELLYFIN_RCLONE_MOUNT_PATH`: the `[tmdbid-N]` folder gives the title and `vfs::parse_se_all` gives the episode.
When the path does not resolve, or the item sits outside the mount in another of the server's media folders, the item's TMDB provider id and its season and episode numbers are used.
Watch marks on such an item are recorded, because Jellyfin keeps one watch state per title whichever copy was played.
They never add a title to a list unless the library holds it.

Without Jellyfin, no watch state exists. Lists change only in the UI, and nothing comes off a list by itself.

## Users and sign-in

Every user is a service user with a name and a role, admin or user.
A local password and a link to a Jellyfin account are optional attachments, and a user can have both.

- Sign-in is one form with a name and a password.
  The service checks the local password if one is set, and otherwise checks the password against Jellyfin for a linked user.
- The admin links or unlinks any user, including themselves, to a Jellyfin account chosen from the list Jellyfin returns.
  One Jellyfin account links to at most one user.
- Linking starts the watch-state read for that user. What Jellyfin reports is merged into anything the store already holds.
- At least one admin must have a local password, so a Jellyfin outage cannot lock everyone out. The last admin cannot be removed or demoted.
- Removing a user removes their entries. Titles that are then on no list start leaving, and the confirmation page says how many.
- Local passwords are stored as salted hashes from a memory-hard function (Argon2id).
- A session is a random token in an `HttpOnly`, `SameSite=Strict` cookie, held server-side with an expiry.
- Repeated failed sign-ins for a name are slowed down.

What each role can do:

| Action | User | Admin |
|---|---|---|
| Browse the library, open a title, search | yes | yes |
| Add to, remove from and mark "keep forever" on their own list | yes | yes |
| "Put back" a leaving title, which adds it to their own list | yes | yes |
| See who lists a title | yes | yes |
| Change another user's list | no | yes |
| Users page, linking, the designated user, the webhook URL | no | yes |
| First-start setup | n/a | yes |

The guards on today's Trakt page stay on every UI route: the `Host` allowlist, the same-origin check on POST and the refusal to be framed.
`TRAKT_ENROL_ALLOWED_HOSTS` becomes `UI_ALLOWED_HOSTS`.

Passwords travel over plain HTTP on the local network, as the Jellyfin API key and the WebDAV traffic already do.
The README says to put a TLS proxy in front for access from outside.

## First-start setup

The database records whether setup is finished.
Until it is, every UI route leads to setup, and anyone who can reach the page can run it, as with most self-hosted services.

Until setup is finished the service removes nothing from the library and starts no new fetch:

- no watchlist removals;
- no upgrade engine pass;
- no dedup removal and no same-hash duplicate deletion;
- no reap of dead torrents by `observe`;
- no new acquisition.

Two things still run, because they only finish work the engine had already begun.
`observe` settles acquisitions that were in flight when the service was upgraded, and a copy it rejects is not replaced until setup is finished.
The staging sweep deletes torrents the engine added and never recorded.

The scan, identification, the account mirror and its bookkeeping, the selection pass, the VFS, WebDAV and repair on read run as normal.
A v1 install that is upgraded and left alone therefore keeps behaving as v1 did.

The steps:

1. Admin: a name and password, and optionally a Jellyfin link.
2. Users: the admin adds users, each with a password, a Jellyfin link, or both.
3. Trakt lists, shown only when the database holds any.
   Each Trakt name is given to a user or skipped, and its titles become that user's entries.
   Titles Trakt had as in progress are included.
   The watched movies and episodes stored with those rows become that user's watch state, so episodes Trakt knew were watched are not fetched again.
4. Existing library: every title in the library, with what is known about it, a suggested list and a "keep forever" tick.
5. Confirm: a summary of how many titles go on a list, how many leave and on what date, and how many movies and episodes the service will start fetching.
   Nothing is written until this step is confirmed, and it is written in one transaction.

The suggestion in step 4:

| What is known | Suggested |
|---|---|
| On a Trakt list that step 3 gave to a user | That user's list |
| A user is partway through it | That user's list |
| Nobody has started it | The admin's list |
| Everyone who started it has finished it | The admin's list |
| It has a legacy `Manual` copy | The admin's list, kept forever |

Since 29 November 2026 a title everyone who started it has finished is suggested for the lists of the users who finished it instead of the admin's (`docs/design/watchlists.md`, "First-start setup").

The admin can change any row to other users or to "no list".
Two bulk actions exist: "put everything with no list on mine" and "let the finished titles leave".
A "Finished titles" screen between this step and the confirmation replaced the second one on 29 November 2026 (`docs/design/watchlists.md`, "Finished titles").
By default nothing leaves; since that screen, which shows every title it offers ticked, the titles it offers leave unless the admin unticks them.
A title on no list at confirmation starts its delay at that moment.

After confirmation the stored Trakt tokens and wanted rows are deleted.

## Pages

All pages are rendered by the service as HTML, with a small amount of plain JavaScript.
They live under one path prefix, `/ui`, so the WebDAV tree at `/` is untouched.
The old `/trakt` routes are removed.

- The library page lists every title in the library, with filters for movies, shows, "on my list" and "leaving".
- The watchlist page lists the user's entries, each with progress, how it got on the list, "Keep forever" and "Remove".
  Below them it lists the titles that left the list in the last seven days, with "Put back" on any that are leaving.
- A title's page has the poster, year, status and overview.
  "Why it is here" names each user who lists it, how the entry got there and their progress, and says who finished it recently.
  "What the library holds" lists the copies with their quality and whether the service fetched each or it was added directly.
  For a title not yet in the library, the page shows what Torrentio has, for example "Available now, up to 4K".
- The search page shows results from TMDB, each saying whether it is in the library and on whose list, with "Add to my list".
- The sign-in, setup and users pages are described above.

The library, the watchlist and the search results share one title-list component with a grid view and a rows view.
The grid shows posters with a status ribbon and the initials of the listing users.
The rows show a small poster and the reason written out.
The switch between them is remembered per browser and applies to every page that uses the component.

Statuses shown on a title: on a list, kept forever, leaving on a date, fetching, not found yet, collection, and unmatched.
"Not found yet" means the title is on a list and the last search found no usable copy; the service keeps trying on its normal cycle.
A title with no IMDB id cannot be fetched, and its page says so.

Adding a title in the UI starts the fetch promptly, without waiting for the next reconcile interval.

Torrentio is asked about one title at a time, on that title's page, because the scraper is limited to one request a second.
For a show the check covers the first episode.

Posters come from TMDB.
The service stores each title's poster path with its name, year, status and overview, and serves the images through its own route with long-lived browser caching.
Pages therefore load nothing from other sites.
The footer links to an About page, which carries the logo and the attribution notice TMDB's terms require.

Mockups from the design conversation are in `.superpowers/brainstorm/2845883-1795881421/content/` (not committed).
Where a mockup differs from this document, the document is right: the mockups predate the "Collection" status, the wording "added in the UI", and the default, since replaced, that finished titles go on the admin's list.

## Settings

| Setting | Change |
|---|---|
| `TRAKT_CLIENT_ID`, `TRAKT_CLIENT_SECRET`, `TRAKT_CATCHUP_LOOKBACK`, `REMOVE_FINISHED_SHOWS` | Removed |
| `TRAKT_SYNC_INTERVAL_SECS` | Renamed `WATCHLIST_SYNC_INTERVAL_SECS` |
| `TRAKT_EPISODE_CHECK_INTERVAL_SECS` | Renamed `EPISODE_CHECK_INTERVAL_SECS` |
| `TRAKT_ENROL_ALLOWED_HOSTS` | Renamed `UI_ALLOWED_HOSTS` |
| `REMOVAL_DELAY_SECS` | New, default 604800 |
| `JELLYFIN_SYNC_INTERVAL_SECS` | New, default 300 |
| `FETCH_BUDGET_PER_RUN` | New, default 60 |

A removed or renamed setting that is still set logs one warning at start-up and is otherwise ignored.
Start-up does not fail on it, because compose files in use carry these names.
New settings are passed through `compose.yml`, which the existing test enforces.

## How it is built

### Approaches considered

For the pages:

1. Pages rendered by the service with a little plain JavaScript. Chosen.
   The build, the image, the audit and the licence notices stay Rust-only, and the loopback tests can cover every page.
   Richer behaviour has to be hand-written.
2. A JSON API with a React or Svelte front end embedded in the binary.
   The interface would be smoother, at the cost of Node in the build and CI, a second dependency tree to audit and license, and a second test stack.
3. A JSON API with hand-written static pages.
   The API would be reusable, but the page logic would sit in untyped JavaScript the Rust tests cannot reach.

For the lifecycle:

1. Evolve the existing core. Chosen.
   `wanted.rs` and the jobs in `tasks.rs` read watchlists and the watch-state store, and the Trakt-only rules are deleted.
   The tested paths for acquiring, re-acquiring and monitoring episodes are kept.
2. Rewrite it beside the old one.
   This would discard tests that pin behaviour the new model still needs.

### What changes in the code

- `wanted.rs` stays the pure core. Its input becomes the title's list entries with each user's watched set, and its removal decision becomes rule 5.
- `tasks.rs`: `sync_trakt`, `sync_trakt_user`, `build_wanted` and the Trakt-only helpers go.
  `reconcile_wanted` and `monitor_episodes` keep their roles and read the new tables.
  A list-maintenance step applies "started watching" and "finished" after each watch-state update.
- `scheduler.rs` spawns the reconcile, episode and watch-state jobs unconditionally. They act only once setup is finished.
- `jellyfin_client.rs` gains the user list, the per-user played and in-progress reads, and the credential check used at sign-in.
- `store.rs` goes to schema v9 with tables for users, sessions, watchlist entries, the record of entries that left, leaving times, watch state and title details.
  The `wanted` and `trakt_tokens` tables stay readable until setup is confirmed, then are deleted.
  Opening a v1 database already works and stays tested.
- `trakt_client.rs` and `enrolment.rs` are deleted, with `trakt_integration_test.rs`, `trakt_smoke_test.rs` and `tests/fixtures/trakt/`.
  The `Host` allowlist, the same-origin guard and the HTML escaping helper are private to `enrolment.rs` today and move to the pages module.
  `trakt_client::test_http`, which the tests of `identification.rs`, `tmdb_client.rs` and `tasks.rs` use, moves to `test_loopback.rs`.
- `SyncSummary::removals_trustworthy` goes with the Trakt sync.
  The lists live in the service's own database, so the reconcile job needs no equivalent.
- New modules hold the users and sessions, the watch-state model, the setup flow and the pages. Their names and boundaries are the builder's.
- `main.rs` routes `/ui` to the pages and everything else to WebDAV.
- Provenance on owned records stays.
  The watchlist lifecycle no longer reads it, and the title page uses it to say whether the service fetched a copy or it was added directly.
  The code that tells an engine copy from an account-mirror copy by it is unchanged: the mirror's reapers and quality backfill, dedup's protection of `Manual` copies, and the upgrade engine (the M-1 skip, `superseded_provenance`, `reap_lapsed_superseded`).
  An acquisition therefore still records a non-empty provenance, one `Watchlist` entry per listing user.
  The `InProgress` variant remains only so that old records decode.

### Left to the builder

- The HTML templating approach, provided output is escaped by default, and the password-hashing crate.
  Any new dependency goes through `cargo audit` and the notices regeneration.
- Table layouts, key formats and module names.
- Session lifetime, the sign-in slow-down, and the exact Jellyfin routes, which differ between server versions and must be checked against a real server.
- Where "not found yet" is recorded.
- How setup keeps its place if the admin leaves it half-way. It must be safe to restart.
- Whether `AppError::RateLimited` and `AppError::Upstream`, which only the Trakt modules produce today, are reused for Jellyfin or removed.

## Testing

Tests are written first, as the project requires.

- Pure rules: started watching, finished, "counts from", keep forever, the leaving clock, the episodes fetched for a listed show, the multi-film exemption.
- Pacing: the per-run budget, UI-added titles first, and the back-off after a search that finds nothing, including across a restart.
- Store: the v8 to v9 migration, a v1 database opened by this build, and the single-transaction setup commit.
- Sign-in: hashing, sessions, role checks on every admin route, and the three browser guards.
- Pages: each route through the loopback harness, including escaping of titles and user names.
- Jellyfin: the reads and the credential check against a scripted loopback server, a failed read leaving state and lists untouched, and the webhook receiver.
- Setup gate: with setup unfinished, each destructive job does nothing.
- Live gate: `lifecycle_test` gains a watchlist-driven fetch and a removal after the delay, with the delay set to zero.

## Documentation

- `README.md`: the UI, setup, the settings table, and what upgrading from v1 or from a Trakt setup involves.
- `docs/design/trakt.md` is replaced by a watchlists page. The account-mirror page loses the "never removed" rule.
- `docs/modules/`: pages for the new modules, updates for the changed ones, and the Trakt pages removed.
- `docs/configuration.md` and `CLAUDE.md`: settings, modules and the cross-cutting rules that change.
