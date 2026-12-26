# Architecture

## What this project does

DebridMovieMapper is a Rust async service that bridges a debrid service — **Real-Debrid or TorBox** — with media servers like Jellyfin and Plex.
It fetches torrents from the configured debrid account, identifies them via TMDB metadata, and exposes a WebDAV endpoint serving proxied media files (the actual `.mkv`/`.mp4` bytes are fetched from the provider's CDN on demand).
At most one provider is active at a time: the one whose token the settings record holds (seeded from `RD_API_TOKEN` or `TORBOX_API_KEY`; `docs/modules/settings.md`), held in a holder whose client can be replaced while the service runs (`docs/modules/connections.md`).

A web UI under `/ui`, on the same listener as the WebDAV tree, is where users sign in, search, and manage their watchlists, and where an admin manages users and runs first-start setup.
The users' watchlists, kept in the service's own database, decide what the library holds.
A listed movie the library lacks is fetched, and a listed show gets every aired regular episode that some listing user has not watched.
A title on no list is leaving, and `REMOVAL_DELAY_SECS` (a week by default) after it left its last list the reconcile job removes each torrent that holds it, whoever added it, unless the torrent also holds a title that is kept or is in the account with its files not read yet (`keeping.rs`).
A torrent is removed only whole.
A title with no leaving time, such as one in a database where nobody has a list yet, is never due for removal.
The account mirror, dedup and the best-copy selection repoint run over everything already in the account, and so does the daily upgrade engine, except a title that is leaving.
`observe` also still deletes and blacklists any owned torrent Real-Debrid reports as `magnet_error`/`dead`/`error`/`virus` (copies added directly included, provided something of it could be searched for again, by an IMDB id, and always when its record no longer holds the title it was fetched for: `docs/modules/acquire.md`) and replaces it with a freshly scraped release when DMM fetched it or it was still being checked, its record still holds the title it was checked for and names a movie or an episode, and the title is known not to be leaving: it has no leaving time, or, when that time cannot be read, a user lists it.
It deletes, blacklists and replaces in the same way, and with the same exceptions, a torrent with a record that has not finished and of which nothing has arrived for `STALL_TIMEOUT_SECS`, on either debrid service (`docs/modules/acquire.md`).
For any other title the torrent held, and for every title of a copy added directly, it wakes the reconcile job and the episode monitor, which fetch only the listed ones (rule 38).
None of these fetches or removals happen before first-start setup is finished, apart from the two deletions the setup gate below names.

The project is structured as both a binary (`main.rs`) and a library (`mapper.rs` as lib root).

## Modules

Each module has a page under `docs/modules/`, named after it.

| Module | Purpose |
|--------|---------|
| `main.rs` | Start-up (`.env` loading, the settings record's load or seed), the accept loop (connection limit, keepalive, `/ui` routing), `--healthcheck`, shutdown |
| `config.rs` | `Config`, `EnvOnly` and the parsers every setting is read with, `WatchlistConfig`, `load_dotenv` |
| `settings.rs` | The settings record: its seed from the environment, load and save, `to_config`, the Settings page's form functions, and the decisions whether a new connection is the same account or server or a move (`debrid_change`, `jellyfin_change`) |
| `app_state.rs` | `AppState`: the shared handles the jobs carry; `AppState::build` for start-up and `change_settings`, the save of the settings record |
| `connections.rs` | The provider, TMDB, Jellyfin and release search connections, each in a holder whose client can be replaced or absent |
| `scheduler.rs` | `periodic_or_nudged`, and `run`, which spawns the jobs |
| `tasks.rs` | Scan loop (`scan_tick`), account mirror, dedup, reapers and backfills; `reconcile_wanted`, `monitor_episodes` |
| `provider.rs` | `DebridProvider` trait, `FileLocator`, provider selection, `MockProvider` |
| `rd_client.rs` | Real-Debrid client |
| `torbox_client.rs` | TorBox client |
| `ratelimit.rs` | `AdaptiveRateLimiter` |
| `identification.rs` | File-name cleaning and TMDB scoring that identify a torrent |
| `placing.rs` | Placing each video file of a torrent on a film, on episodes or on nothing, one TMDB search per group of names; `fetch_target`, the file a fetch checks |
| `tmdb_client.rs` | TMDB search, details, show status, air dates, episode ids; `PacedRequests`, the pacing and retries Cinemeta's client shares |
| `cinemeta.rs` | Cinemeta client: a show's episodes in IMDb's numbering with TMDB's id of each, and IMDb ids found by a title's name |
| `numbering.rs` | The translation between the search's episode numbers (IMDb's) and TMDB's, and the reading of a release's file names by it; no I/O |
| `renumber.rs` | `Refresher`, which reads each show's translation from Cinemeta and TMDB when it is due and stores it, then places a show's copies by a new translation and brings it into force (`Refresher::place_again`) |
| `vfs.rs` | In-memory `Movies/` and `Shows/` tree, built from each video file's placement; episode names, `parse_se_all` |
| `dav_fs.rs` | WebDAV view of the VFS; proxies CDN bytes; triggers repair |
| `repair.rs` | Repair state machine and instant repair |
| `reacquire.rs` | `materialise`, for the instant repair only |
| `read_activity.rs` | `ReadActivity`: the in-memory read tracker behind the idle gates and the start-up grace |
| `scraper.rs` | `Scraper` trait, `TorrentioScraper`, and `NumberedScraper`, which asks for an episode by the search's number |
| `release.rs` | Release-name parser, the hard filters and the one order of search results (`rank`), and the quality recorded for a copy (`QualitySummary`) |
| `points.rs` | The kinds a release can be of (resolution, source, codec, picture, sound and channels), the points of each, their sum and "Never", and every comparison of two copies' quality (`rank`, `improvement`); no I/O |
| `releases.rs` | The release list of a title: one search for a film or an episode, every release found in `rank`'s order with the hard-filtered ones after, the marks a title's page shows on each, DMM's choice, and whether a release can be picked |
| `probe.rs` | MKV/MP4 reader that checks audio and subtitle languages, and gives the codec, the picture and the size of the image, the format and the channels of each sound track, and which of them is a commentary |
| `languages.rs` | What the tracks read from a file in the library count as against the current language settings (`judge`), which files are to be read (`files_to_read`, and `files_to_see` for their picture and their sound), which sound track counts for a file (`counted_track`), which copy may replace which for it (`may_replace`), and the kinds of a file on the records planners rank (`Judged::as_judged`); no I/O |
| `language_check.rs` | The reading job: reads the tracks, the picture and the sound of the files nobody has read for them (`run_once`), a few per run |
| `acquire.rs` | `AcquisitionEngine`: optimistic `acquire`, and `observe`, which settles `Pending` torrents |
| `unfinished.rs` | `Unfinished`: the torrents the last listing showed unfinished, and since when each has been stuck |
| `selection.rs` | Points `selection` slots at the best copy present |
| `upgrade/` | Daily upgrade and season consolidation; staging and the staging-intent sweep; `docs/modules/upgrade.md` lists its files |
| `account_move.rs` | Moving the library to another debrid account: `start`, `run_once`, the move's state and the `RunGate` |
| `wanted.rs` | Pure core of what the watchlist jobs fetch: `reconcile_title` |
| `keeping.rs` | What keeps a torrent: `kept_titles`, `list_rule_removals`, `waiting_for_the_designated_user` |
| `watchlist.rs` | List entries, list rules, `maintain_lists` |
| `watch_state.rs` | Per-user watch state |
| `fetch_pacing.rs` | Search budget and back-off |
| `titles.rs` | Cached TMDB details of a title |
| `users.rs` | Users, roles, sessions, Jellyfin link |
| `auth.rs` | Passwords, sessions, sign-in |
| `setup.rs` | First-start setup |
| `jellyfin_sync.rs` | Jellyfin watch state, Webhook events |
| `jellyfin_move.rs` | The move to another Jellyfin server, and writing the stored watch state to a new server |
| `ui/` | The web UI under `/ui`: a module for each page in `ui/pages/`, and what several of them share, such as the search for titles (`title_search.rs`) and the TMDB collections a search shows (`collection_search.rs`) |
| `jellyfin_client.rs` | Optional Jellyfin client |
| `torrents.rs` | `TorrentRecord`: a torrent's record, the placements of its files and the view of it as one title's copy, `TitleCopy`; `Origin` |
| `corrections.rs` | `Correction`: what a person said a file of a release is, found again in either debrid service's listing; what a release's corrections moved away from a title (`away_from`) |
| `correcting.rs` | Making and removing a correction: `plan` works out what it changes (the copy's record, its corrections row and its slots, the lists' entries, the plays, and the Jellyfin marks to clear), and `apply` writes that in one transaction (`Store::apply_correction`) |
| `turned_away.rs` | `TurnedAwayRow`: a release an admin turned away, for everything or for one episode, with the reason; `TurnedAway` answers whether a release is refused for a title or an episode, and strips the turned-away copies and episodes from a list of copies |
| `picking.rs` | A pick of a release: `PickRequest`, its `PickScope` and how far it has got (`PickState`), `SlotPick`, the mark of a pick on a slot it filled, and the pick job, which fetches, checks and swaps in a release an admin picked |
| `schema_v10.rs` | The rows of a version 9 database read as torrent records, list entries and an account move of version 10, for the schema step |
| `store.rs` | `Store`: redb tables, schema v10 and migrations, the records of torrents and the copies they give (`all_copies`), typed accessors |
| `error.rs` | `AppError` (`thiserror`) |
| `mapper.rs` | Library root, `now_unix_secs()` |
| `test_log.rs`, `test_loopback.rs` | Test-only log capture and loopback HTTP server |
| `ui/browser.rs` | Test-only scenarios the browser suite in `ui-tests/` loads, and the ignored test that runs it in Docker |

## Background tasks (the scheduler model, SP2)

`main.rs` spawns `scheduler::run`, which spins up cooperating independent jobs over the shared `AppState`.
The periodic jobs are driven by `scheduler::periodic_or_nudged` (run immediately, then `interval` after each tick completes, a fixed-delay cadence, until shutdown).
The reconcile job and the episode monitor use `periodic_or_nudged`, which also runs the job at once when `AppState::reconcile_nudge` changes.
The pick job (`picking::run_once`) uses it too, every `WATCHLIST_SYNC_INTERVAL_SECS` and at once on `AppState::pick_nudge`, which a pick, `observe` once a pick's copy passed, and the end of each reconcile run send; it fetches, checks and swaps in a release an admin picked (`docs/modules/picking.md`).
The upgrade job uses `scheduler::upgrade_schedule`, which passes only while the engine is on and whose first pass waits out the read-activity start-up grace.
The scan loop instead runs under `supervise` with its own internal cadence and shutdown-aware awaits.

The jobs get their settings from `AppState::config`, a `config::ConfigHandle` over the running `Config`.
Each run takes one snapshot of it when it starts (`ConfigHandle::get`) and uses that snapshot to its end, helpers included, so a change applies from the next run: the scan tick, the reconcile run, the episode monitor's run and the upgrade pass (`upgrade::UpgradePass`) each take theirs.
A run hands its snapshot to the acquisition engine too: the scan tick's `observe`, the fetches of the reconcile run and the episode monitor's run, and a title page's check all go through the engine's `_under` forms (`observe_under`, `acquire_under`, `rank_candidates_under`), which take the caller's configuration.
The engine holds the same handle, and its `acquire`, `observe` and `rank_candidates` read it once when they start, for a caller that is not inside a run.
A save never starts an upgrade pass: the end of the start-up grace is fixed when the upgrade job starts, and after a change that turns the engine on, the first pass comes one interval later, or when the start-up grace ends if that is later.
The daily prune tick of the scan loop is timed by the clock, so a change of the scan interval does not move it either.
Each schedule reads its interval before each wait, and a change of the configuration wakes a waiting job: when its interval now reads differently it waits the new one out from that moment, without running early, and otherwise it goes on waiting as it was.
The WebDAV file system reads `CDN_FIRST_READ_MB` from the handle each time it opens a file, and the web UI reads the handle once per request, and every value a page shows from the configuration comes from that reading.
The Settings page shows the stored record instead, and a title page's answer of what could be fetched is kept for a while under the preferences it was worked out with (`docs/modules/ui.md`).
`AppState::change_settings` is how the configuration and the connections change at run time, and the two switches to another debrid account or Jellyfin server use its parts (`docs/modules/app_state.md`).
The Settings page and setup save through it: it changes the record as it is stored when the save runs, in a task its request cannot cut short.

The jobs:

- **Scan loop** = `run_scan_loop` (behaviour-preserving): it loads the cached listings with the placements the torrents' records hold, pre-populates the VFS from them (in the episode naming the previous process served, `prepopulate_vfs`) and then calls `scan_tick` every `SCAN_INTERVAL_SECS` (the tests drive `scan_tick` directly).
  On a prune tick the blacklist and `upgrade_checks` cursor prune runs first.
  One tick then fetches one provider listing (a re-acquisition `observe` triggers fetches its own) and runs, in order: the noting of each unfinished torrent's stuck time from the listing (`unfinished.rs`, written to `stuck_since`; a suspect empty listing is not noted), acquisition verification (`engine.observe`), the staging sweep (`upgrade::sweep_staging_intents`), the same-hash duplicate deletion (`dedup_torrents_by_hash`), the re-fetch of cached listings that show no video file (`refresh_fileless_infos`: 5 min after a torrent is first noticed, then hourly, at most 10 per tick), the placing of the files of each torrent no record holds placed (`placing::place_torrent`, through TMDB) + `update_vfs`, `record_mirror_owned` (which records each torrent with no record as added directly, and whose titles new to the library go to `watchlist::assign_direct_adds`), `dedup_owned`, `selection::repoint_to_better_copies`, and the daily maintenance (the mirror reaper and `backfill_missing_imdb_ids`).
  A suspect empty listing stops the tick after `observe`.
  See `docs/modules/tasks.md`.
  Implemented in `tasks.rs`.
- **Reconcile job** = `scheduler::reconcile_job` (every `WATCHLIST_SYNC_INTERVAL_SECS`, or at once on a nudge).
  It first reads the episode numberings that are due (`renumber::Refresher`), before it takes the run gate; a Cinemeta or a TMDB that does not answer ends that read and not the run.
  It applies the list rules (`watchlist::maintain_lists`), then places again the copies of each show whose newly read translation is not yet in force and brings it into force (`renumber::Refresher::place_again`), then `reconcile_wanted` fetches listed movies and, once the library is idle, removes each torrent that holds a title nobody has listed for `REMOVAL_DELAY_SECS` and no title that is kept (`keeping.rs`).
  Last, it starts a pass on its own task, one at a time, that fetches the record of each listed title whose record is missing or has no name (`scheduler::TitleNamer`), so a listed title is named on the cards without waiting for the scan loop's daily pass, unless TMDB refuses it permanently or answers without a name.
  The pass's wait on a slow TMDB holds up no run, though a run's own fetches still ask TMDB as they go, and a run that finds a pass still going starts none and has that pass take the lists once more before it ends.
- **Episode monitor** = `monitor_episodes` (every `EPISODE_CHECK_INTERVAL_SECS`, or at once on a nudge).
  It fetches the aired episodes of listed shows, and takes a show off the list of each user who has finished it.
  For each listed show it reaches with an aired set complete but for seasons TMDB answers 404 for, it writes the episodes it planned to fetch to `episode_plans`, which the pages read for each episode's state.
  It leaves a new show alone until the reconcile job's `renumber::Refresher` has tried once to read its episode numbers, and that read then wakes it.
  It removes no library content.
  Each run of either job starts at most `FETCH_BUDGET_PER_RUN` searches, titles added in the UI first.
- **Jellyfin watch sync** = `scheduler::jellyfin_job`, which runs `jellyfin_sync::sync_and_maintain_lists` (every `JELLYFIN_SYNC_INTERVAL_SECS`, dropping to once an hour while events from Jellyfin's Webhook plugin arrive).
  Always spawned (`scheduler::jellyfin_schedule`): it runs while the Jellyfin holder has a client, at once when a change sets one, and waits for a change while it has none.
  It stores each linked user's watch state, then applies the list rules (`watchlist::maintain_lists`).
  After a move to another Jellyfin server, or a link on another server, it also writes from each user's reading the stored watch state still to be written to that server (`jellyfin_move::write_outstanding`), the only requests besides its notifications and the sign-in check that the service sends Jellyfin and that are not a GET.
  An event, at `POST /ui/api/jellyfin/webhook/{secret}`, re-reads one user's item at once (`jellyfin_sync::apply_event`).
  Implemented in `jellyfin_sync.rs`, and the writing in `jellyfin_move.rs`.
- **Upgrade job** = `run_upgrade_once` (every `UPGRADE_INTERVAL_SECS`, default 86400s/daily, the first pass once the `UPGRADE_IDLE_SECS` start-up grace is over; it passes only while `UPGRADE_INTERVAL_SECS > 0`, waits for a change of the configuration while it is 0, and after a change that turns it on waits an interval before its first pass): re-scores every eligible owned title (not one that is leaving, which takes no budget slot, nor one whose representative record is still `Pending`; while the leaving times cannot be read the pass searches for and stages nothing; a title with no owned copy left in the provider listing is skipped with its cursor stamped and takes no budget slot, and a title with a copy being read is skipped for that pass with its cursor unchanged; see `docs/modules/upgrade.md`) (copies with the wrong sound first, then those of a ruled-out kind, then those of unknown or unchecked quality; `UPGRADE_BUDGET_PER_TICK` caps it, and a pass ends once it has adopted 20 releases) — including copies with the **wrong sound**, which any release that passes the probe replaces, whatever its resolution, copies of a **ruled-out kind**, which any allowed release that passes the probe replaces, whatever its points, and **unknown-quality** copies (an untagged resolution/source tier), which a known-quality cached release of no ruled-out kind and at least as many points replaces when it passes the probe — stages meaningfully-better CACHED releases (trying ranked candidates in order until one is usable — in-tick fall-through, like the pack/consolidation paths), and performs a swap of the `selection` (held back while a player reads a copy it changes) + prune of the superseded torrents (for a movie, every owned copy of the film; for shows: per singleton episode, and per episode a multi-episode pack serves); also consolidates scattered per-episode torrents into full-season cached packs (no quality regression).
  Disable by setting `UPGRADE_INTERVAL_SECS=0`.
  Implemented in `upgrade/`.
- **Account move** = `account_move::run_once` (every 15 minutes, or at once on `AppState::scan_nudge`, which a switch to another debrid account sends): while a move waits for releases, it asks the new account for at most ten of them per run and settles those whose check has ended (`docs/modules/account_move.md`).
- **Reading job** = `language_check::run_once` (every 15 minutes): it reads the sound and subtitle tracks, with the format and the channels of the sound, the codec and the picture of at most thirty files that nobody has read for them, and stores them.
  It deletes and replaces nothing (`docs/modules/language_check.md`).

The scan tick, the reconcile run, the episode monitor's run, the upgrade pass, the account move's run, the reading job's run and an instant repair a WebDAV read starts each hold `AppState::run_gate` for reading from start to end, and a switch to another debrid account takes it for writing, so no run lists one account and acts after the switch to another; while a switch waits, the runs stop at their next title, episode, candidate, copy, file or stage, and an instant repair waits for the gate within its own 30 s bound.
The reconcile run's reading of episode numberings comes before its hold, since it reads nothing of the account.

Every job always runs: the upgrade job passes only while `UPGRADE_INTERVAL_SECS` is not 0, and the Jellyfin watch sync reads only while a Jellyfin client is set.
The scan tick, the reconcile run, the episode monitor's run, the upgrade pass and the reading job's run each ask `Connections::ready_to_run` first, and do nothing while no provider or no TMDB key is set.
The service starts without them and serves the web UI and the library as the database last held it, which is empty on a fresh install; while no provider is set none of its files can be read, and a read fails without starting a repair (`docs/modules/connections.md`).
A stored token or release search that no client can be built from counts as missing, and the log says which, never its value.

## The setup gate

The database records when first-start setup was finished (`Store::setup_finished_at`).
Until it is, the service fetches nothing, and removes nothing from the library except in the two cases below that finish work the engine had already begun, so no title is removed for being on no list before an admin has finished setup.
`watchlist::maintain_lists`, `watchlist::assign_direct_adds`, `reconcile_wanted`, `monitor_episodes`, `run_upgrade_once`, `renumber::Refresher::run` and `renumber::Refresher::place_again` return at once.
At start-up and once a day the scan tick warns that setup is not finished, and the upgrade engine's start-up line says it waits for setup.
The scan tick reads the record on every tick.
While setup is not finished, it turns the engine's fetching off right before `observe` (`AcquisitionEngine::set_fetching_enabled`), so `acquire` adds nothing and `observe` reaps no dead or stuck `Verified` copy.
It also skips the same-hash duplicate deletion and runs `dedup_owned` as a dry run whatever `DEDUP_REMOVE_DUPLICATES` says.
Two things still delete, because they only finish work the engine had already begun.
`observe` settles acquisitions that were in flight, deleting a copy it rejects (a dead or stuck one included) without replacing it.
The staging sweep deletes torrents the engine added and never recorded.
The scan, identification, the VFS, WebDAV, repair on read, the account mirror with its reapers and backfills, the selection repoint, the daily title refresh with its prune of title records nothing names, session pruning, and the Jellyfin read run as normal.
Once setup is finished, the reconcile job and the episode monitor turn fetching back on at the start of their next run, which the confirmation wakes at once, and the next scan tick whose listing comes back does too.
From then on nothing is held back: the list rules and both watchlist jobs run in full, the scan tick deletes same-hash duplicates and, with `DEDUP_REMOVE_DUPLICATES`, dedup's redundant copies, and `observe` reaps dead and stuck copies and fetches replacements for the titles they were fetched for that are not leaving.
The upgrade job's first full pass is its next scheduled one, up to `UPGRADE_INTERVAL_SECS` after the confirmation, since each pass before it returned at once.

## The web UI

`main.rs` sends every path under `/ui` to `ui::UiService`, and every other path to WebDAV, which is unchanged and unauthenticated.
The UI renders its pages as HTML on the server, with a little plain JavaScript and a stylesheet compiled into the binary, and loads nothing from other sites: posters are fetched from TMDB by the service and served from `/ui/posters`.
Every UI route is guarded by the `Host` allowlist, the same-origin check on POST and a refusal to be framed.
Until first-start setup is finished, every route but the static files and the Jellyfin webhook (which answers 404 until then) leads to setup.
After that, every route but sign-in, the static files and the Jellyfin webhook needs a session.
When the service cannot read whether setup is finished, or a session's user, the route answers 500 and signs nobody out.
The pages are the library, the watchlist, a title's page with a member's change of what a title on their list is, search and, for an admin, users, the finished titles, the settings and a copy's page with its changes.
The UI changes the database only through `Store` and the `users`, `watchlist`, `setup` and `correcting` modules.
No page sets a watched mark or a resume position by hand.
A correction moves a play from the title a file was shown as to the title it is, and clears the old title's played mark and position at Jellyfin (`docs/modules/correcting.md`).
Otherwise watch state comes from Jellyfin, through the sync, the webhook's events, the reading a link takes and the reading setup takes for the users it links (which `setup::confirm` writes), and from the played marks an earlier build's setup imported from a Trakt setup, which the store keeps.
`docs/design/watchlists.md` gives the rules the pages show and `docs/modules/ui.md` the routes.

## On-demand (synchronous, during WebDAV file reads)

- **Repair:** Triggered when a media file is read and `provider.resolve_url` returns `AppError::Unavailable` (RD maps every unrestrict failure except a 401/403 or a 429 to it: a 5xx, a transport failure, a stale-link 4xx such as 404, or a missing link), **or** when the CDN returns a persistent **5xx** on the byte fetch (the file resolved but is broken on the provider, not just a stale URL — once the first fetch and its same-URL retry (no re-resolve) both 5xx (a 5xx that follows another failure, a connection or body error or a stale-URL re-resolve, is retried once on the same URL; if that retry 5xxs too, the read fails without a repair, since no attempt is left for a repaired URL, and the next read can still escalate), the byte-fetch path escalates to the same instant repair, once per read, bounded by the repair cooldown).
  For cached torrents, repair completes inline (~1-2s delay); for non-cached torrents, the file fails and a new torrent is left to download.
  A persistent 5xx is no longer an endless player retry-storm.
  A 429 on resolve fails the read without repair.
  The whole inline repair is bounded to 30 s (`repair::INSTANT_REPAIR_TIMEOUT`): its provider calls use the background retry budgets, so during an outage it could otherwise hold the read for minutes.
  A timed-out repair returns `RepairFailure::Deferred` and leaves the torrent visible with its attempt budget reset and its 30 s cooldown restarted when the repair is abandoned (`RepairManager::note_abandoned_repair`; the timeout equals the cooldown, so a cooldown counted from the start would already be over and the next read would run another 30 s repair at once).
  So does a repair cut short by a dropped read.
  In either case a new-id torrent the repair added but had not adopted is deleted in the background.

## Data flow for playback

1. Jellyfin/player opens a media file via WebDAV
2. `dav_fs.rs` resolves the file's `FileLocator` to a CDN URL via `provider.resolve_url(&FileLocator)` (cached).
   Real-Debrid resolves via the locator's restricted `link` (1h cache); TorBox resolves by `(torrent_id, file_id)` via `requestdl` (no per-file link; ~3h cache).
3. `ProxiedMediaFile` fetches bytes from the CDN URL with a 2MB read-ahead buffer (the FIRST fetch per open uses the larger `CDN_FIRST_READ_MB` window) and serves them to the player.
   A bounded `206` body is read to its natural end so reqwest returns the TCP+TLS connection to the keep-alive pool — the next window reuses it instead of re-handshaking; a Range-ignoring `200` (whole-object) is still read window-bounded then dropped (we can't drain gigabytes).

## Persistence

Embedded `redb` database (`metadata.db`), created automatically on first run.
Some tables can be rebuilt: `torrent_infos` (what the scan caches of each listed torrent), `blacklist` (TTL'd; losing it only lets rejected releases be tried again), `upgrade_checks` (the upgrade cursor), `sessions` (losing it signs everyone out), `titles` (TMDB's details of each title, fetched again, except an IMDB id an earlier build's setup imported from Trakt that TMDB does not return, which is lost with the table; the daily maintenance drops a record nothing names unless it holds an IMDB id), `fetch_misses` (losing it lets a search that found nothing run again), `episode_plans` (the episodes the episode monitor last planned to fetch for each listed show; its next run writes them again), `numbering` (each show's translation between the search's episode numbers and TMDB's, `renumber.rs`; the reconcile job reads a show with no row again), `file_languages` (the sound and subtitle languages read from each file, `languages.rs`; a file with no row counts as unread), `staging` (open staging intents of upgrade candidates and acquisitions; losing it only forgets adds cut off before they were checked or recorded, which the account mirror may then adopt), `removed_hashes` (the hashes the reconcile job, a fetch, dedup or `observe` removed in the last day; losing it only lets the mirror adopt a deleted copy from a listing fetched before its removal) and `stuck_since` (since when each unfinished torrent has been stuck, `unfinished.rs`; losing it starts each one's time again from the next listing).
The rest are authoritative and exist nowhere else: `torrents` (each torrent's record: how it arrived, the titles it holds, what each of its files is a copy of, with its quality), `corrections` (what a person said a release's files are, by its hash; it outlives the record and a move to another debrid account keeps it), `turned_away` (the releases an admin turned away, for everything or for one episode), `pick_requests` (the picks of releases, one per film or episode searched), `slot_picks` (the mark of a pick on each slot it filled, live while the slot names its release), `kept_files` (the files an admin keeps whatever their languages are), `selection`, `users`, `watchlist`, `list_left`, `leaving`, `watch_state`, `ui_settings` (the settings record, the setup draft, the designated user, the webhook secret, the times a language setting and the points last changed, a second copy of the record's points (`points_kept`) and the `stall_timeout_raised` row, which records the stall timeout's one raise) and the time setup finished in `meta`.
`turned_away`, `pick_requests`, `slot_picks` and `kept_files` never expire, and a move to another debrid account keeps them, as it keeps `corrections` and `file_languages`, but for the marks in `slot_picks` whose slot names another release when it begins, or whose release it does not wait for any more.
Schema v10 holds the torrent's record in place of the `owned_hashes`, `authoritative_ids` and `matches` tables of version 9, and a start on a version 9 file converts it in one step after saving a copy of it as `metadata.db.v9` (`docs/design/database.md`).
Deleting the file loses the users, the watchlists, the leaving times, the watch state, how each torrent arrived (the record of which copies DMM fetched) and the settings, which the next start seeds from the environment again.
The settings record holds the provider token, the TMDB and Jellyfin keys, the release search address, which can hold the token, and the proxy address, which can hold a password, all as text, so a copy of the file carries them (`docs/design/database.md`).
Every copy is re-adopted as a mirror record added directly, and setup runs again, so the service fetches and removes nothing until an admin has finished it.
Managed selections fall back to the VFS default.
All `redb` access goes through `store.rs` (the `Store` type); modules never open transactions inline.

## Static linking / scratch Docker image

The Dockerfile builds with musl targets (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) producing a minimal final image on `scratch`.
The runtime image's `/etc/ssl/certs/ca-certificates.crt` is unused today (reqwest's `rustls-tls` trusts the compiled-in webpki-roots); it is copied only so a later switch to native roots keeps working on scratch.
