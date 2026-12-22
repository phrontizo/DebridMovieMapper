# Configuration

Every setting the service has, with its parser, limits and fallbacks: the six it reads from the environment at every start, and the thirty the settings record in the database holds.
The README's environment-variable table is the user-facing version.

## Where the settings are kept

Six variables are read from the environment at every start: `DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS`, `RESET_PASSWORD_USER` and `RESET_PASSWORD`.
The other 30 below (`settings::MOVED`) are kept in the database as one settings record, in the `ui_settings` table (`docs/modules/settings.md`).
The environment is read for them only when the database has no record yet, at the first start of this build on an existing database or on a new one.
That start writes the record from the environment and the defaults, through the parsers below, so a value a parser corrects is stored corrected.
A token or TMDB key that is missing is no error at that point: the record is written without it.
Both provider tokens set, or a `SCRAPER_PROXY_URL` that is not http(s), stops that start with the error given below, and nothing is written.
From then on the record is the only source, and changing one of these variables in the environment changes nothing.
Start-up logs one warning naming each of them that the environment sets to a value the record does not hold, compared as its parser reads it (`4k` is the same as `2160p`).
A record that cannot be read stops start-up, and the record is left as it is.
The record holds the provider token, the TMDB and Jellyfin keys, the release search address, which can hold the token, and the proxy address, which can hold a password, all as text, so a copy of `metadata.db` carries them.

After the first start, an admin changes the record on the Settings page, one group at a time, and first-start setup's connections and settings screens change it in the same way (`docs/modules/ui.md`).
A field takes what its variable takes, with the same limits and words, and refuses with the reason beside it what the variable's parser would clamp or replace (rule 7 of the settings design, `docs/modules/settings.md`).
The clamping and the fallbacks given below are what the seed does with a value from the environment.
A change applies without a restart, as rules 19 to 21 of the settings design set out (`docs/architecture.md`).

## Read from the environment at every start

`main` reads `RUST_LOG` itself when it sets up logging, and `config::EnvOnly::from_env` reads the other five before the store opens (`docs/modules/config.md`).
The Settings page does not hold them, and the environment's value is the one used at every start.

- `DB_PATH` (default: `metadata.db`) — path to the redb database file
- `PORT` (default: 8080) — WebDAV server listen port
- `RUST_LOG` (default: `info`) — log verbosity via a `tracing-subscriber` `EnvFilter` directive (the `env-filter` feature is enabled).
  Unset → `info` (unchanged behaviour); a malformed directive falls back to `info` rather than crashing startup.
  Scope it to this crate to avoid dependency noise, e.g. `RUST_LOG=debridmoviemapper=debug`, or target one module: `RUST_LOG=debridmoviemapper::acquire=debug,info`.
  Takes effect on (re)start.
  The acquisition lifecycle is instrumented for `debug`: `acquire` (scrape count, ranked top-3 with cached/resolution/source/seeders, the candidate added, idempotent/lapsed/NoAcceptableRelease outcomes), `observe` (per-tick reason a Pending torrent is still waiting — absent/no-files/selecting/downloading/probe-deferring — plus reaps at `warn` and `Verified` at `info`), `scraper` (candidate counts; never the token-bearing URL), and `tasks` (reconcile op counts).
  `dav_fs` playback resolves log at `trace`, since they fire on every file open (e.g. `RUST_LOG=debridmoviemapper::dav_fs=trace`; never the CDN URL).
- `UI_ALLOWED_HOSTS` (default: unset) — extra host names accepted in the `Host` header of the web UI, comma-separated, on top of IP literals, `localhost`/`*.localhost`, single-label names and `.local`/`.lan`/`.internal`/`.home.arpa` names.
  A port in an entry is ignored.
  Any other `Host` gets `421 Misdirected Request` (a DNS-rebinding guard, checked before the same-origin guard, for every method; a request with no `Host` header is allowed).
  A reverse proxy must also forward the browser's `Host` header unchanged, port included (nginx: `proxy_set_header Host $http_host;`).
  The same-origin guard compares it with the browser's `Origin` and evens out only a default port, so a rewritten Host gets every POST refused with 403.
  The guard's warn line logs the Origin, Host and Sec-Fetch-Site it compared.
  `config::parse_allowed_hosts` lowercases each entry, drops a port or a trailing dot, and warns about an entry that is not a bare host name; `WatchlistConfig` holds the result in `ui_allowed_hosts`.
- `RESET_PASSWORD_USER` and `RESET_PASSWORD` (default: unset) — recovery from a lost admin password (`config::parse_password_reset`, `users::reset_password_from_settings`).
  They act only when both are set and non-blank; the name is trimmed and matched as sign-in matches a typed name (`auth::find_user`), and the password is used as it is and needs at least 8 characters.
  With one and not the other, start-up warns that no password is reset.
  At every start while both are set, after the store opens and before the UI answers, the admin's password is set and their sessions end, with the warning "The password of admin {name} was set from RESET_PASSWORD. Remove RESET_PASSWORD_USER and RESET_PASSWORD from the environment and restart."
  A name no user has, a user who is not an admin, a password that is too short and an unfinished setup each change nothing and warn; the first two list the admins that exist.
  Nothing logs `RESET_PASSWORD`, and the warning for a name no user has leaves the value of `RESET_PASSWORD_USER` out, so swapping the two settings does not write the password to the log.
  The other warnings give the stored name of the user that was matched.
  None of these stops start-up.

## Kept in the settings record

The groups below are the Settings page's, in its order, and each value is kept in the form its variable takes (`docs/modules/settings.md`).
When the seed reads a value from the environment, a value below a minimum is raised to it without a warning, a value above a maximum (only `SCRAPER_MIN_INTERVAL_MS` and `CDN_FIRST_READ_MB` have one) is lowered to it in the same way, and an unparseable value falls back to the default with a warning in the log, except that `DEDUP_REMOVE_DUPLICATES` then falls back to `false`; the page refuses all of these.
The full descriptions are in the README's table.

### Provider and release search

- A debrid provider token, one of:
  - `RD_API_TOKEN` — Real-Debrid API token
  - `TORBOX_API_KEY` — TorBox API token

  Set one or the other, not both.
  Setting **both** stops the start that seeds the record, with "Set only one of RD_API_TOKEN or TORBOX_API_KEY, not both".
  The record keeps the provider and its token, whichever variable it came from, and the page names the provider and takes its token.
- `SCRAPER_ADDON_URL` (default: auto-templated from the provider token) — override the Torrentio/Stremio addon base URL.
  A pasted addon manifest URL (`…/manifest.json`) is accepted; `scraper::search_base_url` drops the suffix.
  The seed stores the address unchecked.
  A stored address that is not an http(s) address with a host (`scraper::check_search_address`) leaves the release search off at start, with the warning "The stored release search cannot be used (…), so no release search is set until it is changed", whose reason never holds the address (`Connections::new`, `docs/modules/connections.md`).
  The Settings page refuses such an address, typed or kept, so the admin changes or clears it there.
- `SCRAPER_PROXY_URL` (default: unset) — route ONLY the scraper's traffic through an HTTP(S) proxy; CDN/TMDB/provider stay direct.
  A non-http(s) scheme stops the start that seeds the record, with "SCRAPER_PROXY_URL must be an http(s) proxy URL like http://[user:pass@]host:port (socks is not supported)", which names no part of the address, and the Settings page refuses one.
  A stored one leaves the release search off at start, with the warning the address above gets.
- `SCRAPER_MIN_INTERVAL_MS` (default: 1000, clamped 100–60000) — minimum spacing between scraper requests.
  Torrentio sends no rate-limit headers and answered 429 once ~80–100 requests arrived within a minute (the hourly episode check can scrape 100–200 episodes back to back), so every scrape is paced through the scraper's own `AdaptiveRateLimiter`; a 429 doubles the interval (honouring `Retry-After`) and is retried, up to 3 requests per scrape, before surfacing as the retriable error.
  Lower it for a self-hosted addon.

### TMDB

- `TMDB_API_KEY` — TMDB API key

The service needs a provider token and a TMDB key to do anything, but it starts without them.
While the settings record holds no token or no TMDB key, it serves the web UI and the library as the database last held it, and the library scan, the watchlist jobs and the upgrade pass do nothing; the log says once what is missing (`docs/modules/connections.md`).
With no provider, no file in that library can be read.
A stored token or release search that no client can be built from counts as missing, and the log says which, never its value.
First-start setup's connections screen asks for the provider, its token and the TMDB key, tests each one it saves, and does not go on without both (rule 12, `docs/modules/ui.md`); the Settings page changes them later.
The first start writes the record whatever it lacks, so after a start that lacked one, adding it to the environment changes nothing: setup or the Settings page is where it goes, and only a new database is seeded again.

### Jellyfin

- `JELLYFIN_URL` — Jellyfin server URL (e.g. `http://jellyfin:8096`)
- `JELLYFIN_API_KEY` — Jellyfin API key
- `JELLYFIN_RCLONE_MOUNT_PATH` — rclone mount path as seen by Jellyfin (e.g. `/media`)

  All three must be set to enable Jellyfin.
  Without them there are no library notifications, no Jellyfin reading of watch state, no sign-in with Jellyfin credentials and no Jellyfin link on a user.
  Nothing then goes on a list by being watched, and only watch history already stored (imported from a Trakt setup by an earlier build's setup, or read from Jellyfin while it was configured) can take a title off as finished (`docs/design/watchlists.md`).

### Quality

- `MAX_RESOLUTION` (default: `1080`) — hard resolution ceiling for acquisition (`720`/`1080`/`2160`, each also accepted with a `p` suffix, or the `2160` synonyms `4k`/`uhd`); candidates above it are excluded.
- `AUDIO_LANGUAGE` (default: `original`) — required audio language: a 2-/3-letter ISO code or `original` (TMDB's original language **plus its listed `spoken_languages`** — any of them is acceptable, for both ranking and the probe; a title with no spoken languages listed behaves exactly as before, original only.
  An explicit ISO code ignores spoken languages entirely).
  A value that is not a language code (a full name, a locale, a 2-letter code `probe::is_known_language_code` doesn't know, `off`/`any`/`all`, or `und`/`mul`, which the probe knows but no parsed track carries: `config::NO_TRACK_CODES`) falls back to `original` with a warning.
  An unknown 3-letter code is used as written, with a warning (`config::parse_lang_code`), so a misspelt one gets every release rejected and blacklisted for 30 days.
  `no` is Norwegian and `na` is Nauruan; each is kept, with a warning that names the 3-letter code (`nor`, `nau`) to write instead (`config::MISREADABLE_CODES`).
- `SUBTITLE_LANGUAGE` (default: unset = `none`) — required subtitle language (ISO code), or `none`/`off`/unset to skip the check.
  Any other value goes through the same validation as `AUDIO_LANGUAGE`, and a rejected one falls back to `none`.
  A no-language code (`xx`/`zxx`, `probe::is_no_language`) is refused too and falls back to `none` with a warning (`SubReq::parse`).
  For the audio it turns the check off, but the probe's subtitle check has no such exemption, so taken as written it would reject and blacklist every release.
- `PREFER_HEVC` (default: `true`) / `PREFER_HDR` (default: `false`) — whether HEVC and HDR/Dolby-Vision encodes earn points.
  They seed the points of a new database: `PREFER_HEVC=false` gives HEVC 0 points where it otherwise has 15, and `PREFER_HDR=true` gives each HDR and Dolby Vision kind 4 where it otherwise has 0 (`Points::seeded`).
  The points decide which release is fetched and which copy is served, replaced and removed (`docs/modules/points.md`), and no variable sets any other of them.
  An admin sets them all in the group "Points" of the Settings page, each from -10,000 to 10,000 with a tick "Never", and the step, from 1 to 10,000 (`docs/modules/ui.md`).
  The start-up warning that names variables the stored settings differ from leaves these two out, since they say only what a new database starts with (`settings::env_differing`).

### Library

- `REMOVAL_DELAY_SECS` (default `604800`, a week; `0` is allowed) — how long a title stays in the library after it left its last list.
  `0` removes it at the next reconcile run, once the library is idle.
  A torrent is removed only whole, and a title that shares one with a title still on a list or in its delay stays while the torrent does (`docs/design/watchlists.md`).
  Dedup and the upgrade engine can remove such a set sooner, once each kept title in it has a copy at least as good in another torrent (ruling 28 of the torrent-holds-files plan).
  There is no upper limit; the reconcile core adds the delay with `checked_add` (`wanted::removal_due`), so a value too large to add is never due.
- `FETCH_BUDGET_PER_RUN` (default `60`, minimum `1`) — the most searches, one per movie or episode, that one run of the reconcile job or of the episode monitor starts.
  Titles added in the UI go first, and the rest wait for a later run.
- `EPISODE_FILE_NAMES` (default: `canonical`) — how the VFS names episode files.
  `canonical` serves `Show (Year) - S01E02.mkv`, built from the episode the service reads the file as (see `docs/modules/vfs.md`), so Kodi, Jellyfin and Plex read the same episode; Kodi's default rules otherwise read more episodes out of an episode title such as `Inside the Episode S2 E1`.
  `original` serves the torrents' own file names, except an episode file someone corrected to an episode its name does not give: that one gets the `canonical` name, in the season folder of the episode it was corrected to, so the media server reads the corrected episode (rule 14 of `docs/superpowers/specs/2026-12-13-re-match-design.md`).
  A file the service can't number keeps its own name either way.
  Switching renames the library's episode files: every media server sees them as new files, and Kodi, which keys watched state by path, loses its watched marks unless it syncs them (for example through a Kodi add-on that syncs watched state).
  Parsed by `config::parse_episode_file_names` (anything else falls back to `canonical` with a warning).
  Because the default is `canonical`, upgrading a deployment from a version without it renames its episode files once; set `EPISODE_FILE_NAMES=original` before upgrading to keep the old names.
  The database records the naming the VFS last served (`Store::served_episode_names`, a `meta` key; none recorded reads as original names), and a restart pre-populates the VFS in it (`tasks::prepopulate_vfs`).
  A change of naming is applied by the first scan that finds the library idle (`ReadActivity::all_idle` under `UPGRADE_IDLE_SECS`, its start-up grace included), so a file being played keeps its name (`tasks::tick_episode_names`).
  That scan diffs every renamed folder, records the new naming, and then tells Jellyfin which folders changed.
  A tree that holds no file has nothing to rename and takes the configured naming at once.

### Upgrades and clean-up

- `UPGRADE_INTERVAL_SECS` (default: 86400 = daily; `0`, or the boolean off-words `off`/`false`/`no`, disables; minimum 600 when non-zero; any other non-number keeps the daily default and warns that the engine is on, `config::parse_upgrade_interval`) — how often to run the quality-upgrade + full-season consolidation pass.
  On by default; set to `0` to disable entirely.
- `UPGRADE_BUDGET_PER_TICK` (default: unset = no cap, minimum: 1) — cap on the owned titles looked at per upgrade pass.
  Unset, every pass visits every eligible title (see `docs/modules/upgrade.md` for the titles it skips): measured on the live library (312 titles), that is ~490 scrapes (~8 min at the 1 s scraper pacing), up to ~2,300 only if every multi-episode pack's sample episode had a better single-episode release, or had results that would improve each of the pack's other files (a season pack listed under the sample's query doesn't count: phases (1) and (2) drop a stream whose name plainly names several episodes before ranking, `upgrade::is_pack_stream`, and one that only turns out to be a pack when staged is staged once and the rest of the pack is skipped).
  A pack the sample's results improve nowhere costs one scrape; one whose sample's results promise an improvement costs one more for each episode they promise it to.
  The default used to be 20, which put a full rotation at ~16 days, so a copy the pass would replace (e.g. an SD Russian-dub pack serving an English show's episode) waited up to two weeks for its turn.
  Either way titles needing attention go first (`upgrade::Attention`, judged on the `Verified` copies still in the provider account: first a file with the wrong sound, then a file of a ruled-out kind the pass may replace, then an unchecked file, or a copy with no recorded quality or an unknown one, `points::is_unknown_quality`), each group least-recently-checked first; under a cap they get half of it (rounded down) and the rest goes to the least-recently-checked remaining titles (`upgrade::upgrade_batch`), so attention titles that never find a better copy can't starve the others.
  A title with no copy left in the account is stamped and takes no slot.
- `UPGRADE_IDLE_SECS` (default: 300, minimum: 30) — seconds without a proxy read before a copy may be swapped, pruned or removed.
  The upgrade engine checks only the torrents a step changes (`ReadActivity::torrents_idle`): a swap or prune waits while a player has read, within the window, a torrent it deletes or takes an episode away from (`upgrade::copies_serving`: every owned copy of the affected episodes, or of the film, plus what their selection slots point at), and a title with a copy being read is skipped for that pass (cursor unchanged) while the pass moves on to the next title.
  It used to check the whole library, so on 2026-11-12 Jellyfin probing the file a swap had just added (about 75 s after the swap's notification) stopped the rest of the daily pass.
  Dedup removals, `execute_remove`, the scan loop's same-hash duplicate deletion and `selection::repoint_to_better_copies` still check the whole library (`all_idle`).
  A change of `EPISODE_FILE_NAMES` waits on the same check (`tasks::tick_episode_names`).

  **Start-up grace:** read activity is in-memory only, so right after a (re)start there is no read history — for the first `UPGRADE_IDLE_SECS` after the process starts the library counts as **not idle**, so every idle-gated deletion defers instead of firing on the first tick (a redeploy once deleted 81 torrents 34 s after start-up).
  The upgrade job therefore waits out the grace before its first pass (`scheduler::upgrade_schedule` with `upgrade_first_run_delay`), rather than running a start-up pass that would defer every title and leave the next one a full `UPGRADE_INTERVAL_SECS` away (a service restarted at least daily would otherwise never upgrade).
- `DEDUP_REMOVE_DUPLICATES` (default: `true`) — when `true`/`1`/`yes`/`on`, the duplicate-dedup pass actually **deletes** redundant torrents from the provider.
  `false`/`0`/`no`/`off` is a **dry-run** that only logs the plan (`dedup: …` lines) so it can be reviewed first.
  The default was `false` until the settings moved into the database; the record of an environment that leaves the variable unset or blank now holds `true`, and one that sets it keeps the value set (`settings::Settings::seed`).
  A value that is set and is no boolean word seeds `false`, the dry run the builds before fell back to, with a warning that says so; for this variable alone the fallback is not the default.
  Removal is additionally idle-gated (`UPGRADE_IDLE_SECS`, incl. its start-up grace) so it never interrupts an active stream.
  A torrent is removed whole, and only when every film or episode of a kept title that it holds is also served by another torrent at the **same or better quality** (as many points or more, then a known resolution and source before an unknown one, then checked before unchecked; see `docs/modules/tasks.md`).
  A file that DMM still has to read for its codec and picture costs no other copy and is not removed for its quality.
  The languages read from the files come before quality: a copy with the wrong sound, or one nobody has read, makes no other redundant, and for a day after a language setting or the points changed nothing is removed (`docs/modules/languages.md`, `docs/modules/settings.md`).
  A copy added directly gets no protection, unless its torrent holds a file DMM could not place (rule 31 of the torrent-holds-files design) or is a set DMM could not split (ruling 23 of its plan).
  Only settled (`Verified`) copies whose files DMM has read take part (rule 25): a `Pending` acquisition, or a torrent whose files are unread, is neither removed nor allowed to displace one.
  A torrent that holds a title with a record added within `UPGRADE_IDLE_SECS` (`tasks::fresh_dedup_groups`, e.g. an upgrade stage in flight) is left out of the plan, dry-run log included, until the window passes.
  This flag doesn't govern the scan loop's same-hash duplicate deletion, which is always on (see `docs/modules/tasks.md`).
  Nor does the dry run keep several copies of a film: an adopted movie upgrade replaces every within-ceiling owned copy of the film (`upgrade::supersede_hashes`), editions and dubs under the same TMDB id included, whatever this flag says.
  It prunes each torrent that held one unless rule 40 keeps it: a torrent another kept title needs, one added directly that holds a file DMM could not place or is a set DMM could not split, or one added directly whose files are unread unless its listing shows a single film (ruling 26, `upgrade::prunable_after_swap`).
  Only `UPGRADE_INTERVAL_SECS=0` stops that.
- `ALLOW_RESOLUTION_DOWNGRADE` (default unset/`false`) — when `true`/`1`/`yes`/`on`, the upgrade engine may perform a **corrective downgrade**: when `MAX_RESOLUTION` is lowered below an owned copy, it replaces that above-ceiling copy with a ceiling-conforming CACHED release and prunes the higher-res copy (idle-gated, and only when such a replacement exists — a sole over-ceiling copy with no conforming cached release is kept).
  It applies to engine-acquired copies (acquired under a previously-higher ceiling) and pre-existing account-mirror copies alike: a mirrored over-ceiling file has its real resolution recorded (older mirror records stored `quality: None` and are re-derived from their file names — see `docs/design/account-mirror.md`), so it is **never treated as unknown-lowest quality** — replacing it is always this gated corrective downgrade, except that a film or single episode with the wrong sound is replaced whatever this says (`docs/modules/upgrade.md`).
  Default is a **dry-run** that only logs the planned downgrades (`upgrade: … would downgrade …`).
  Pure quality upgrades are unaffected by this flag.
  When the title already has a good copy within the ceiling, that copy plays, whether the engine is on or not, and the one above it stays in the account until a better release turns up (`docs/modules/selection.md`).
  For a movie or a singleton episode it never takes a release that ranks below a copy within the ceiling that the title already owns, a copy whose source is untagged included (`upgrade::within_ceiling_floor`): owning a 2160p copy and an untagged 1080p copy under a 1080p ceiling, with the starting points only a cached 1080p release replaces them, never a 720p one.
  An over-ceiling season pack (`correct_over_ceiling_packs`) has no such floor: it is replaced by the best cached within-ceiling pack covering its episodes, whatever else the show owns.
  Only the old pack is pruned, and the scan loop's selection repoint then moves a slot to any better within-ceiling copy the show already owns for that episode.
  An over-ceiling pack the correction could not prune (`upgrade::prunable_after_swap`) is not corrected at all: one added directly that holds a file DMM could not place (rule 31), or one that holds a copy of another kept title (rule 40).
  Pack correction skips it before scraping, since keeping it beside a replacement would stage another pack on every visit.
  A pack DMM fetched that holds no other kept title is corrected like any other, a file DMM could not place included.

### Advanced

- `SCAN_INTERVAL_SECS` (default: 60, minimum: 10) — how often to poll the active debrid provider
- `WATCHLIST_SYNC_INTERVAL_SECS` (default `900`, minimum `60`) — how often the reconcile job runs.
  It applies the list rules, fetches listed movies and removes titles nobody lists once their delay is over.
  An add in the UI runs it at once.
- `EPISODE_CHECK_INTERVAL_SECS` (default `3600`, minimum `300`) — how often the episode monitor runs.
  It fetches the aired episodes of listed shows and takes a finished show off the lists of the users who finished it.
- `JELLYFIN_SYNC_INTERVAL_SECS` (default `300`, minimum `60`) — how often the Jellyfin sync runs.
  While events from Jellyfin's Webhook plugin arrive, the job still wakes this often but does its full read once an hour (`scheduler.md`).
- `STALL_TIMEOUT_SECS` (default: 86400, which is 24 hours, minimum: 3600) — how long, in seconds, a copy may go with nothing of it arriving at the debrid service, whether DMM fetched it or it was added directly.
  The floor is an hour, so a copy is stuck for an hour at least before it counts; a lower value in the environment is raised to it, and the Settings page refuses one.
  When the time passes, DMM deletes the copy and fetches another release in its place.
  Shortening it brings forward the deletion of every copy of which nothing is arriving.
  It fetches no other release for a title that is leaving the library, or before first-start setup is finished.
  A copy stays when its title's details are incomplete, for want of the IMDB id a search needs, and a checked copy (`Verified`, ready to watch) stays until first-start setup is finished, as a dead one does (`docs/modules/acquire.md`).
  A copy that is still arriving, however slowly, is left alone: one whose listing shows more arrived than the listing before, or a speed above 0, whatever it says of seeders.
  A torrent whose status begins with "paused", which only TorBox gives, is never stuck (`docs/modules/unfinished.md`).
  The default was 1800 before the build of 12 December 2026, when the timeout timed only a copy DMM was still fetching.
  A record that holds a value below 86400 is raised to 86400 at the first start of that build, once, with a warning in the log that names the old value, and a stored value of 86400 or more stays (`settings::load_or_seed`, `docs/modules/settings.md`).
  An admin who sets a lower value afterwards keeps it.
- `ACQUIRE_DEAD_TIMEOUT_SECS` (default: 600, minimum: 120) — seconds an optimistically-added `Pending` torrent may remain unresolved before `observe` reaps it as dead, blacklists the hash, and re-scrapes.
- `MAX_ACQUIRE_ATTEMPTS` (default: 5, minimum: 1) — how many failed adds one acquisition pass allows, moving to the next candidate when the add itself fails (an add the provider reports busy, e.g. TorBox at its active-download limit, stops the acquisition instead; see `docs/modules/acquire.md`).
  For a film it also moves on when the added release holds several films while a single-film release is untried, or names no file after the film; such a release is deleted again and spends no attempt.
  A release later rejected by `observe` (wrong title or audio, corrupt, stalled, dead) is blacklisted and the next-best candidate is tried, so over time every non-blacklisted candidate may be tried.
- `CDN_FIRST_READ_MB` (default: 8, clamped 2–16) — size (MB) of the FIRST read-ahead CDN fetch when a media file is opened.
  Front-loads the container header + early index so a player's open/ffprobe burst is served from one cold fetch instead of several round-trips (the dominant on-demand-streaming startup cost).
  Subsequent reads use the normal `BUFFER_SIZE` (2 MB) window.
  Set `2` to disable the enlargement (= prior behaviour).
  `DebridFileSystem` reads it from the configuration handle that `with_config` gives it, each time it opens a file (`open`).

## Retired settings

`config::RETIRED_SETTINGS` names seven settings that are no longer read: `TRAKT_CLIENT_ID`, `TRAKT_CLIENT_SECRET`, `TRAKT_SYNC_INTERVAL_SECS`, `TRAKT_EPISODE_CHECK_INTERVAL_SECS`, `TRAKT_CATCHUP_LOOKBACK`, `TRAKT_ENROL_ALLOWED_HOSTS` and `REMOVE_FINISHED_SHOWS`.
Each is ignored.
Start-up logs one warning that names those of them set to a non-blank value, and carries on (`config::warn_retired_settings`).
When `REMOVE_FINISHED_SHOWS` is among them, the warning adds "A finished title now comes off its user's list and leaves the library after REMOVAL_DELAY_SECS; mark it Keep forever in the web UI to keep it."
Under the shipped `compose.yml` none of them is passed into the container, so the warning does not appear there.
`WATCHLIST_SYNC_INTERVAL_SECS` and `EPISODE_CHECK_INTERVAL_SECS` take the place of the two Trakt intervals, and `UI_ALLOWED_HOSTS` that of `TRAKT_ENROL_ALLOWED_HOSTS`.
Nothing replaces `TRAKT_CLIENT_ID`, `TRAKT_CLIENT_SECRET` or `TRAKT_CATCHUP_LOOKBACK`.
`REMOVE_FINISHED_SHOWS` was a safety switch whose default, `false`, only logged the finished shows the Trakt build would remove.
Its place is taken by the list rules: a finished title comes off its user's list and leaves after `REMOVAL_DELAY_SECS`, "Keep forever" keeps it, and since `REMOVAL_DELAY_SECS` has no upper limit, a very large value in effect stops removal by the lists.
