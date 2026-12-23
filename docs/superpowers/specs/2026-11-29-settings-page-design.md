# Settings in the web UI: design

Status: for the owner's approval, 29 November 2026.

## Why

The service reads 36 settings from the environment, once at start-up.
Changing one means editing the deployment's environment and restarting the container, and a new install cannot start until two tokens are in place.
The owner wants the settings chosen in the web UI at first start and changed there afterwards, with the environment reduced to the few values the process needs before it has a database.

## Goals

- An admin changes every moved setting on a Settings page, and a change takes effect without a restart.
- First-start setup asks for the settings, filled in from the environment where a value is set there, and tells the admin which environment variables are no longer needed.
- A fresh install with an empty environment starts, serves the setup pages, and begins work once setup has the connections it needs.
- A deployment that is already set up behaves exactly as before after the upgrade, without anyone opening the page.

## Not goals

- Changing what any setting does, its default or its limits, with one exception the owner decided: removing duplicates (`DEDUP_REMOVE_DUPLICATES`) is on by default from this work on, because the service owns and curates the account.
  A record seeded from an environment that sets the variable keeps the value set there.
- Encrypting the database, or settings that differ per user.
- Copying anything out of the old debrid account when the service moves to another one. The move asks the new account for the same releases; it reads nothing from the old one.
- Keeping Jellyfin and other players in step with each other, which is stage 3 of the watchlists design. This work writes watch state to Jellyfin only where a change of server makes it necessary.

## What must not happen

- A secret shown back in a page, or written to a log.
- A saved change that starts deleting without the admin having read what it deletes.
- A change applied in part, such as a new provider token that the release search still does not use.
- A stream that is playing cut off because someone saved a setting.
- A save that locks every admin out of the UI.

## Which settings move

Everything moves except these, which stay in the environment:

- `DB_PATH`, `PORT` and `RUST_LOG`: the process needs them before it has a database.
- `UI_ALLOWED_HOSTS`: a wrong value would lock the admin out of the page they would correct it on.
- `RESET_PASSWORD_USER` and `RESET_PASSWORD`: they exist for when nobody can sign in.

The Settings page groups the rest:

- Debrid and release search: the provider and its token (`RD_API_TOKEN` or `TORBOX_API_KEY`), `SCRAPER_ADDON_URL`, `SCRAPER_PROXY_URL`, `SCRAPER_MIN_INTERVAL_MS`.
- TMDB: `TMDB_API_KEY`.
- Jellyfin: `JELLYFIN_URL`, `JELLYFIN_API_KEY`, `JELLYFIN_RCLONE_MOUNT_PATH`.
- Quality: `MAX_RESOLUTION`, `AUDIO_LANGUAGE`, `SUBTITLE_LANGUAGE`, `PREFER_HEVC`, `PREFER_HDR`.
- Library: `REMOVAL_DELAY_SECS`, `FETCH_BUDGET_PER_RUN`, `EPISODE_FILE_NAMES`.
- Upgrades and clean-up: `UPGRADE_INTERVAL_SECS`, `UPGRADE_BUDGET_PER_TICK`, `UPGRADE_IDLE_SECS`, `DEDUP_REMOVE_DUPLICATES`, `ALLOW_RESOLUTION_DOWNGRADE`.
- Advanced: `SCAN_INTERVAL_SECS`, `WATCHLIST_SYNC_INTERVAL_SECS`, `EPISODE_CHECK_INTERVAL_SECS`, `JELLYFIN_SYNC_INTERVAL_SECS`, `STALL_TIMEOUT_SECS`, `MAX_ACQUIRE_ATTEMPTS`, `ACQUIRE_DEAD_TIMEOUT_SECS`, `CDN_FIRST_READ_MB`.

## The rules

### Where a value comes from

1. The database holds one settings record.
2. At start-up, when the database has no settings record, the service writes one from the environment and the defaults. This is the only time the environment is read for a moved setting.
3. From then on the record is the only source. A moved variable whose environment value differs from the stored one is ignored, and start-up logs one warning that names those variables and says the Settings page holds them now. A variable set to the value the record already has is not named.
4. So a deployment that is already set up gets its record on the first start of the new build, from the values it runs with today, and nothing about it changes.
5. At that first start a value the old parser corrected is corrected the same way, and a value that is missing is no longer an error: the record is written without it. An environment that contradicts itself still stops the start with the old message, because the service would otherwise have to choose for the admin: both provider tokens set, or a proxy address that is not `http`.

### The page

6. The page is for admins. Each group is its own form with its own Save.
7. A field accepts what the environment variable accepted, with the same limits. A value outside them is refused with the reason beside the field, and nothing in that form is saved.
8. A secret is never shown back: the provider token, the TMDB key, the Jellyfin key, the proxy address, and the release search address, which can hold the provider token. The page says whether each is set. Leaving the field empty keeps the stored one, and an optional one has a separate control to clear it.
9. Three switches delete: `DEDUP_REMOVE_DUPLICATES`, `ALLOW_RESOLUTION_DOWNGRADE` and the upgrade engine. Each carries a sentence saying what it deletes, and a save that turns one on needs a tick that says the admin has read it.
   Superseded for `ALLOW_RESOLUTION_DOWNGRADE` on 23 December 2026 by rule 26 of the points design (`2026-12-21-points-design.md`): that setting is gone, and two switches are left.
10. Fields that can bring a removal forward carry a sentence saying so, with no tick: the removal delay, the resolution limit, the two languages and the stall timeout (the stall timeout's added with the build of 12 December 2026, which also says that a copy added at the debrid service can be deleted).
11. `EPISODE_FILE_NAMES` carries a sentence saying that a change renames every episode file and that a media server reads the library again.

### Connections

12. A connection is tested before it is saved: the provider token with a read of the account, the TMDB key with a request, Jellyfin with a read of its users. A failed test shows the reason and saves nothing.
13. The release search address and proxy are checked for form only, because a real test costs a search.
14. The record keeps the identity of the debrid account the token belongs to. A token for the same account is saved as any other value. A token for another account, or for the other provider, is a move, and it is saved only after the admin confirms a page that says what a move does (rules 30 to 36). While the library holds no copy there is nothing to move, and no confirmation is asked.
15. The provider token and the release search are one form, saved together. When a release search address is set and the token changes, the form asks for the address again or for it to be cleared, because the address can hold the old token. The form asks the same when the proxy address changes while the stored release search address is not an https address, because the new proxy would see that address in full.
16. The record keeps the identity of the Jellyfin server. A new address or key for the same server is saved as any other value. A change to another server is a move, and it is saved only after the admin confirms a page that says what a move does (rules 37 to 44). When the address changes, the form asks for the key again, because the stored key would otherwise be sent to the new address.
17. Clearing or changing the Jellyfin connection is refused while an admin has no local password, because that admin signs in through Jellyfin.
18. A connection change replaces everything that depends on it in one step.

### When a change takes effect

19. Quality, library, upgrade and clean-up values apply from the next run of each job. An interval applies from the next wait.
20. A connection applies as soon as it is saved. A request already in flight finishes on the old one.
21. A change of episode file names is applied by the first scan that finds the library idle, as the other passes that wait for an idle library do.
22. Nothing that is playing is interrupted by a save.

### A start with no connections

23. With no provider token or no TMDB key in the record, the service still starts. It serves the web UI and the library as the database last held it, which is empty on a fresh install, and runs no job that needs what is missing. With no provider, a file in that library cannot be read. A stored connection that no client can be built from counts as missing: the log says which, never its value.
24. Setup then asks in this order: the admin, the connections, the users, the stored Trakt data when there is any, the library, the finished titles, the settings, the confirmation.
25. The library step needs the library read once. While that first read runs, the step says how far it has got and does not let the admin continue.
26. Setup is open to anyone who can reach it until it is finished, as it is today. That now includes entering tokens, which the page says.
27. The settings step shows the same sentences as the page for the switches that delete. The upgrade engine and the removal of duplicates keep their default, on, and going on from the step stands for the tick.
28. The settings step ends with the list of moved environment variables that are set, and says they are no longer needed.

### What the database now holds

29. The record is stored as text in the database, tokens included, so a copy of `metadata.db` carries them. The README says so where it tells the reader to copy the file.

### Moving to another debrid account

The owner decided this on 29 November 2026, in place of a refusal: it makes a move from Real-Debrid to TorBox, or back, possible.

30. On confirmation the service notes every copy the library holds: its release, its title and what it supplies. A copy whose title is leaving is not noted.
31. It then forgets the old account's copies and switches to the new account, in one step. From that moment the library is what the new account holds, and the old account is never touched again: nothing is deleted there.
32. A job asks the new account for each noted release in turn, paced by the provider's limits. A release the new account supplies is checked like any fetched copy and takes the place it had: the same title, the same episodes.
33. A release the new account cannot supply is given up. Its title is still on a list, so the list rules search for another release of it, as for any listed title the library lacks.
34. Whatever the new account already held is adopted like any hand-added copy.
35. The users, the lists and the watch state are untouched. Until a title's copy arrives it shows as being fetched, and a media server sees its files go and come back.
36. The noted releases survive a restart. The Settings page shows how far the move has got: how many were brought over, how many given up, how many still wait. A second move made while one is running starts again from what the library holds then and what was still waiting.

### Moving to another Jellyfin server

The owner decided this on 29 November 2026, in place of a refusal: "I want the new jellyfin server to get the watch state."
The service stores each user's watch state per film and episode: whether it was played, when, and a resume position.
Until this work it only reads that from Jellyfin, and a new server would do harm: it reports every item it holds as unplayed, and an unplayed report clears the stored mark.
Writing to players in general is stage 3 of the watchlists design; this brings forward the part a change of server needs.

37. Each user's link names an account of the old server, so on a move the links are made again. A user whose Jellyfin user name exists on the new server is linked to that account at once, and the page lists who was linked and who was not. A user with no match is left unlinked, for the admin to link on the users page.
38. Rule 17 still holds: the move is refused while an admin has no local password, because that admin might not be matched.
39. For each user linked to the new server, the service writes that user's stored watch state to it: a played mark with its date, and a resume position, for every item the new server holds.
40. A title the new server does not hold yet has nowhere to take the state, because Jellyfin keeps watch state per item of its own library. The service keeps the state and writes it when the server first reports that item.
41. Until an item's state has been written, an unplayed report for it from the new server does not clear the stored mark. After it has been written, an unplayed report means what it means today: the user marked the item unplayed there.
42. Where the new server already has state for an item, a played mark is never undone and the later resume position wins, which is the rule the watchlists design agreed for stage 3.
43. A failed write is tried again at the next sync, and nothing is cleared on a failure.
44. The same writing happens whenever a user is linked to an account on a server other than the one their stored state was read from, so unlinking a user and linking them on another server behaves the same way.

## Approaches to applying a change without a restart

1. Keep one current-settings handle that every job reads at the start of each run, and make each connection a holder whose client can be swapped. Chosen. A save touches only what changed, and a stream in flight keeps the client it started with.
2. Rebuild the whole application state and restart every job inside the process on each save. It is simple to reason about, since everything is built as at start-up, but it drops reads and repairs in flight, so saving a setting would cut off whoever is watching.
3. Save, and ask for a restart. It is the least code, but a container cannot restart itself dependably, and a start with no connections still needs a way to bring them in while running.

## Constraints

- The record goes in the existing `ui_settings` table as one JSON value, every field with a default, so no schema version step is needed and a later setting is a new field.
- `compose.yml` keeps passing the moved variables through, because they are still read at the first start, and the test that checks this stays true. Its `TMDB_API_KEY` line stops requiring a value, so compose starts with an empty environment. Its two fixed Jellyfin lines stay, so a fresh compose install has them filled in.
- The work is built on its own branch from `v2`, by Opus subagents, after the "Finished titles" screen lands. It is not part of the image under test now.
- The project's rules hold: test first, the gate before every commit, documents in the same commit.

## Calls made while writing this

A reviewer read the first draft as a builder and found places where a plan would have had to guess. These are the answers given, each of which the owner can overturn:

- Rule 5: a contradictory environment still stops the first start; a missing value does not.
- Rule 8: the release search address is treated as a secret.
- Rule 10: the fields that can bring a removal forward get a sentence and no tick.
- Rule 14 at first refused a token for another account once the library held a copy. The owner overturned that: see "Moving to another debrid account".
- Rule 30: a copy whose title is leaving is not moved.
- Rule 32: a moved release is checked like a fetched one, so a hand-added copy that was never checked is checked on the way.
- Rule 15: a token change asks for the release search address again when one is set.
- Rule 16 at first refused a change to another Jellyfin server while a user was linked. The owner overturned that: see "Moving to another Jellyfin server".
- Rule 17: clearing or changing Jellyfin is refused while an admin has no local password.
- Rule 37: users are linked again by their Jellyfin user name.
- Rule 40: state for a title the new server does not hold is kept and written when the item appears.
- Rule 21: a change of episode file names waits for an idle library.
- Rule 27: at setup the defaults that are on need no tick.

Decided by the owner after the first draft:

- Removing duplicates is on by default.
- A copy above `MAX_RESOLUTION` stays as it is while `ALLOW_RESOLUTION_DOWNGRADE` is off, which remains the default. It may be a release the admin picked on purpose (stage 2 of the watchlists design). It takes part in upgrades again once the limit is raised to cover it, or once downgrades are allowed.
  Superseded on 23 December 2026 by rule 26 of the points design (`2026-12-21-points-design.md`).
- Rule 3 and the constraint on `compose.yml`: the warning names only a variable whose value differs, so the two Jellyfin lines compose sets do not warn on every start.

## Left to the builder

- The names and shape of the settings record and of the holders.
- How each job re-reads its values, and how a waiting job learns that its interval changed.
- Which request identifies a debrid account and a Jellyfin server.
- The page's layout within the rules above, following the existing pages.
- How the library step shows the progress of the first read.
