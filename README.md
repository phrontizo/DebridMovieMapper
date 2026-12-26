# DebridMovieMapper

DebridMovieMapper (DMM) is a Rust service that maps your debrid torrent library (**Real-Debrid or TorBox**) to a Jellyfin/Plex-compatible WebDAV endpoint with automatic media identification via TMDB.

I created this project as:
* I was using the various arrs, and found it cumbersome, plus I ran out of storage space, meaning I needed to use a Debrid service of some kind
* Zurg didn't work for me as I needed the folder structure for Jellyfin

I previously used Debrid Media Manager to keep Real-Debrid populated; that acquisition role is now built into DMM (see the Acquisition section below).

Note that this is still a work in progress and is provided as-is for educational purposes only.

Future work:
* Correct a wrongly identified title from the web UI (the UI currently shows what the library holds and manages watchlists)

Acquisition (populate your debrid account from the users' lists and newly aired episodes, plus automatic removal) is now built in — see the Acquisition section below.

This was 100% vibe coded using a mix of Claude and Junie as further AI experimentation.
## Features

- **Media Identification**: Automatically identifies films and TV shows using TMDB metadata based on torrent filenames.
- **Jellyfin/Plex Structure**: Organizes your library into a clean `Movies/` and `Shows/` directory structure.
- **Season Grouping**: Automatically groups TV show episodes into `Season XX` folders.
- **Real-Debrid *and* TorBox**: One codebase, either provider. First-start setup asks which one and for its token, and everything else works the same.
- **WebDAV Endpoint**: Exposes a WebDAV server (port 8080) serving proxied media files with real file sizes and extensions. Media bytes are fetched on demand from the provider's CDN. Mount via rclone for use with Jellyfin/Plex.
- **On-Demand Repair**: Detects unavailable files at playback time (any failure to resolve a file other than a bad token or throttling, such as a 5xx, a transport failure or a stale-link 404 from Real-Debrid or an uncached/expired file on TorBox, plus a persistent CDN 5xx on the byte fetch) and attempts instant synchronous repair by re-adding the torrent. For cached content, playback continues after a ~1-2s delay; otherwise a fresh download is started automatically.
- **Persistent State**: An embedded database (`redb`) caches media identifications, which reduces API calls and speeds up restarts. It also holds DMM's own state: the settings, the users, their watchlists and watch state, what it acquired and for whom, the copy chosen for each title or episode, and the release blacklist. Keep it and back it up, because that state can't be rebuilt from your debrid account. The settings include the provider token, the TMDB and Jellyfin keys, the release search address, which can hold the provider token, and the proxy address, which can hold a user name and password, so keep a copy of the file as private as the tokens themselves.
- **Settings in the web UI**: First-start setup asks for the connections and the settings, and an admin changes any of them later on the Settings page, the scan interval included, without a restart. Six values stay in the environment (see [Configuration](#configuration)).
- **Robust Identification Logic**: Handles complex torrent naming conventions, including CamelCase splitting, technical metadata stripping, and multi-strategy TMDB fallbacks (separate film and TV searches, year-less retry).
- **Watchlists and a web UI**: Each user has a watchlist that they manage in a web UI under `/ui`. A listed title is fetched, and a title that is on no list is removed after a delay. See [Watchlists and the web UI](#watchlists-and-the-web-ui).
- **Jellyfin Notifications**: Optionally notifies Jellyfin when content changes so new episodes and films appear immediately without waiting for a full library scan.

## Prerequisites

- A **Real-Debrid** *or* **TorBox** account and API token.
- A **TMDB** API Key (The Movie Database).

First-start setup asks for both, so neither has to be in the environment.

## Configuration

Most settings are kept in DMM's database. [First-start setup](#first-start-setup) asks for the connections and the settings, and an admin changes them later on the Settings page of the web UI, so DMM starts with no `.env` at all. Six variables stay in the environment and are read at every start. Every other variable is read once, the first time the database has no settings, and fills in what setup then shows; after that it is ignored, and you can remove it from `.env`. This README names each setting after its variable; once the database holds the settings, change one on the Settings page. A `.env` file in the project root can hold any of them:

```env
# Read at every start (all optional)
DB_PATH=metadata.db         # Path to the redb database file (default: metadata.db)
PORT=8080                   # WebDAV server listen port (default: 8080); with the compose file it sets only the published host port
RUST_LOG=info               # Log verbosity (default: info). e.g. RUST_LOG=debridmoviemapper=debug
# UI_ALLOWED_HOSTS=                  # extra host names the web UI answers for, e.g. a reverse proxy's name
# RESET_PASSWORD_USER=               # recovery only: an admin's name, set with RESET_PASSWORD
# RESET_PASSWORD=                    # recovery only: that admin's new password (at least 8 characters)

# Read once, the first time the database has no settings, and ignored afterwards: the Settings
# page holds them from then on. All optional: setup asks for the provider token and the TMDB key.

# Debrid provider: at most one of RD_API_TOKEN or TORBOX_API_KEY (setting both stops the first start)
# RD_API_TOKEN=<token>
# TORBOX_API_KEY=<token>
# TMDB_API_KEY=<key>
# SCAN_INTERVAL_SECS=60       # How often to scan for new torrents (default: 60, minimum: 10)

# Jellyfin integration (all three required to enable)
# JELLYFIN_URL=http://jellyfin:8096
# JELLYFIN_API_KEY=<key>
# JELLYFIN_RCLONE_MOUNT_PATH=/media

# Watchlists
# WATCHLIST_SYNC_INTERVAL_SECS=900   # watchlist sync cadence (default: 900, minimum: 60)
# EPISODE_CHECK_INTERVAL_SECS=3600   # episode check cadence (default: 3600, minimum: 300)
# REMOVAL_DELAY_SECS=604800          # delay before an unwanted title is removed (default: 7 days; 0 = at once)
# FETCH_BUDGET_PER_RUN=60            # most searches per watchlist or episode run (default: 60, minimum: 1)
# JELLYFIN_SYNC_INTERVAL_SECS=300    # Jellyfin sync cadence (default: 300, minimum: 60)

# Auto-upgrade engine (on by default; set UPGRADE_INTERVAL_SECS=0 to disable)
# UPGRADE_INTERVAL_SECS=86400    # how often to run the quality-upgrade + consolidation pass (default: daily; 0 or off = disabled)
# UPGRADE_BUDGET_PER_TICK=       # cap on titles re-scored per pass (default: unset = the whole library)
# UPGRADE_IDLE_SECS=300          # seconds without a read before a copy may be swapped or removed (default: 300)
# ACQUIRE_DEAD_TIMEOUT_SECS=600  # seconds before an unresolved Pending torrent is reaped + re-scraped (default: 600)
# DEDUP_REMOVE_DUPLICATES=true   # delete redundant duplicate torrents (default: true; false = dry-run / log only)

# Acquisition preferences (see Acquisition section below)
# SCRAPER_ADDON_URL=https://torrentio.strem.fun/realdebrid=TOKEN   # override scraper URL
# SCRAPER_PROXY_URL=http://user:pass@proxy:8080   # proxy the scraper (Torrentio) traffic only
# SCRAPER_MIN_INTERVAL_MS=1000   # minimum spacing between scraper requests (backs off further on 429)
# MAX_RESOLUTION=1080        # 720 | 1080 | 2160: those above it start on "Never" in a new database
# AUDIO_LANGUAGE=original    # original | eng | ...
# SUBTITLE_LANGUAGE=         # none (default) | eng | ...
# PREFER_HEVC=true
# PREFER_HDR=false
# STALL_TIMEOUT_SECS=86400
# MAX_ACQUIRE_ATTEMPTS=5
```

Run outside a container, DMM reads this `.env` itself (from the working directory or a parent), and an exported variable wins over it. In that file, quote a value that contains spaces (e.g. `SOME_SETTING="two words"`) and list `UI_ALLOWED_HOSTS` without spaces after the commas. Wrap a value that contains `$` in single quotes, e.g. `SCRAPER_PROXY_URL='http://user:pa$word@host:3128'`: a native run and Docker Compose both expand `$NAME` in an unquoted or double-quoted `.env` value, so that password would silently lose `$word`. A line the parser can't read stops a native start with a `Configuration error`; the line itself isn't printed, since it may hold a token. A native run also listens on every interface (`0.0.0.0:PORT`), and there is no setting to bind it to one address. The WebDAV endpoint is unauthenticated, so run it only on a trusted network or firewall the port. With the compose file, a `.env` value reaches the container only through the variables compose.yml lists. It lists every setting below with an empty default, which means the documented default; `JELLYFIN_URL`, `JELLYFIN_RCLONE_MOUNT_PATH` and `DB_PATH` are fixed there, and `PORT` sets only the published host port. Compose reads `.env` when it creates the container, so after editing it run `docker compose up -d`: `docker compose restart` keeps the old environment.

### Environment Variables

Only `DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS`, `RESET_PASSWORD_USER` and `RESET_PASSWORD` are read from the environment at every start. Every other variable below is read only while the database holds no settings yet (at the first start of this version, or with a new database), and that start stores it in the database. From then on the environment is not read for it, and a value set there that differs from the stored one is ignored, with a warning in the log. The table's Read column says which: every start, or once. The stored settings include the tokens and keys and the release search and proxy addresses, so a copy of `metadata.db` carries them. A database whose stored settings cannot be read stops start-up, and they are left as they are.

DMM needs a debrid provider token and a TMDB key to do anything. Setup's connections step asks for both and tests them before it goes on, and the Settings page changes them later. Without them DMM still starts and serves the web UI, but it doesn't scan the debrid account, fetch or upgrade anything until both are set. In the environment, set at most one of `RD_API_TOKEN` or `TORBOX_API_KEY`: setting both stops the first start. The stored token selects the active provider, and both Real-Debrid and TorBox are fully supported.

| Variable                     | Read     | Default | Description                                                          |
|------------------------------|----------|---------|----------------------------------------------------------------------|
| `RD_API_TOKEN`               | Once\*   | -              | Your Real-Debrid API token                                           |
| `TORBOX_API_KEY`             | Once\*   | -              | Your TorBox API token                                                |
| `TMDB_API_KEY`               | Once     | -              | Your TMDB (The Movie Database) API key                               |
| `SCAN_INTERVAL_SECS`         | Once     | 60             | Interval between torrent library scans in seconds (minimum: 10, runs immediately on startup) |
| `DB_PATH`                    | Every start | `metadata.db`  | Path to the redb database file. If the file is genuinely corrupt/unreadable (bad header, truncated, redb repair aborted), it is automatically moved aside to `<DB_PATH>.corrupt` (or `<DB_PATH>.corrupt.<n>` if that name already exists) and recreated, so a corrupt file never crash-loops DMM. The old file is kept, but the new database starts without the users, watchlists, watch state, acquisition history (how each torrent arrived) and chosen copies, and setup runs again. Its settings are seeded from the environment again, which may no longer hold them, and the file moved aside can still hold the old settings, with the tokens, the keys, the release search address (which can hold the provider token) and the proxy address (which can hold a user name and a password). A DB written by a **newer** build, an **older or newer** redb on-disk format, or a transient/operational error (permission/lock/disk) instead **fails startup**, leaving the intact file in place rather than discarding its non-regenerable authoritative tables. |
| `PORT`                       | Every start | 8080           | WebDAV server listen port                                            |
| `CDN_FIRST_READ_MB`          | Once     | 8              | Size (MB) of the FIRST read-ahead fetch when a media file is opened — front-loads the container header + early index so a player's open/ffprobe burst needs fewer cold CDN round-trips before playback starts. Later reads use the normal 2 MB window. Clamped to 2–16 MB; set `2` to disable the enlargement. |
| `EPISODE_FILE_NAMES`         | Once     | `canonical`    | How episode files are named in the library. `canonical` names each one from the episode DMM reads it as, `Show (Year) - S01E02.mkv` (`S01E01-E02` for a double episode), so every media server and player reads the same episode: Kodi's default rules otherwise read more episodes out of an episode title (an extra titled `Inside the Episode: S2 E1` as episode S02E01 too, `S03E03.4-5-1` as three episodes). Copies of an episode share the name, so one is shown. `original` keeps the torrents' own file names, except an episode file someone corrected to an episode its name does not give: that one gets the `canonical` name, in the season folder of the episode it was corrected to, so your media server reads the corrected episode. A file DMM can't number keeps its own name either way. Changing it renames every episode file: your media server sees them as new files, and Kodi, which tracks watched state by file path, loses its watched marks unless it syncs them (for example through a Kodi add-on that syncs watched state). The default is `canonical`, so upgrading from a version without this setting renames your episode files once; set `original` before upgrading to keep the old names. A change renames nothing while anything in the library has been read in the last `UPGRADE_IDLE_SECS`, or in the first `UPGRADE_IDLE_SECS` after DMM starts, so a file that is playing keeps its name; the first scan after that renames the files and tells Jellyfin about every renamed folder. |
| `RUST_LOG`                   | Every start | `info`         | Log verbosity (`tracing-subscriber` `EnvFilter` directive). Scope it to avoid dependency noise, e.g. `debridmoviemapper=debug`, or target a module: `debridmoviemapper::acquire=debug,info`. A malformed value falls back to `info`. Takes effect on (re)start; under compose, when the container is recreated (`docker compose up -d`). |
| `JELLYFIN_URL`               | Once     | -              | Jellyfin server URL for library update notifications                 |
| `JELLYFIN_API_KEY`           | Once     | -              | Jellyfin API key for authentication                                  |
| `JELLYFIN_RCLONE_MOUNT_PATH` | Once     | -              | rclone mount path as seen by Jellyfin (e.g. `/media`)                |
| `SCRAPER_ADDON_URL`          | Once     | *(auto)*       | Override the Torrentio scraper base URL. Defaults to a URL auto-built from your provider token (`https://torrentio.strem.fun/<provider>=<token>`). A pasted addon manifest URL (`…/manifest.json`) is accepted; the suffix is dropped. |
| `SCRAPER_PROXY_URL`          | Once     | -              | Route the **scraper's** requests (Torrentio / custom addon) through an HTTP(S) proxy — e.g. `http://[user:pass@]host:port`. Applies **only** to scraper traffic; the debrid CDN media reads, TMDB, and provider APIs stay direct. A set-but-invalid value (non-http(s) scheme; socks is not supported) stops the first start rather than falling back silently to a direct connection, and the Settings page refuses one. |
| `SCRAPER_MIN_INTERVAL_MS`    | Once     | `1000`         | Minimum spacing between scraper requests, in milliseconds (clamped 100–60000). Torrentio publishes no rate limit and starts answering `429 Too Many Requests` when a burst of scrapes (e.g. the hourly episode check) arrives at once, so requests are paced; a `429` slows the pace further (honouring `Retry-After`) and the scrape is tried up to 3 times in all (2 retries). Lower it if you run your own addon. |
| `MAX_RESOLUTION`             | Once     | `1080`         | The highest resolution a new database starts with: `720`, `1080`, `2160` (each also accepted with a `p` suffix, e.g. `1080p`), or the `2160` synonyms `4k` / `uhd` (case-insensitive). It sets only which resolutions start on "Never" under the points: every one above it. To change them afterwards, tick or untick "Never" beside a resolution under "Points" on the Settings page (see [How DMM compares releases and copies](#how-dmm-compares-releases-and-copies)). |
| `AUDIO_LANGUAGE`             | Once     | `original`     | Required audio language for acquisition: a 2- or 3-letter ISO code (e.g. `eng` or `en`) or `original` (uses the title's languages from TMDB: its original language **plus** its listed spoken languages — a release in any of them is accepted, so a film whose TMDB original language isn't its main audio, e.g. a `fi`-original, mostly-English film, isn't rejected for correct English releases; a title with no spoken languages listed uses the original language alone). A value that is not a language code (a full name like `english`, a locale like `pt-BR`, a 2-letter code that isn't ISO 639-1 such as `xy`, or `off`/`any`/`all`) is rejected back to `original` with a warning. So are `und` and `mul`: no track is tagged with either (an `und` track reads as untagged, and a multi-audio release tags each track with its own language), so taken as written they would reject every release whose tracks are all tagged. A 3-letter code DMM doesn't know (e.g. `egn`) is used as written, with a warning, since rare valid ISO 639-2 codes such as `haw` aren't in its tables; a misspelt code therefore matches no audio track, and every release is rejected and blacklisted for 30 days. `no` is Norwegian: it is accepted with a warning (write `nor` to silence it). `na` is Nauruan (not "N/A"): it is accepted with a warning too (write `nau` to silence it). TMDB's non-ISO codes are understood too: `cn` (Cantonese) accepts Chinese-tagged tracks, `sh` (Serbo-Croatian) accepts Croatian, Serbian and Bosnian ones, and `xx` (no language: a silent or dialogue-free title) puts no requirement on the audio. |
| `SUBTITLE_LANGUAGE`          | Once     | *(none)*       | Required subtitle language for acquisition: a 2- or 3-letter ISO code, or omit / set to `none` (or `off`) to skip the check. A value that is not a language code (a full name, a locale, a 2-letter code that isn't ISO 639-1, or `any`/`all`) is rejected back to `none` with a warning. So are `und`/`mul` and TMDB's `xx` (no language), also written `zxx`: no subtitle track is tagged with any of them, so taken as written they would reject every release. TMDB's other non-ISO codes are accepted: `cn` (Cantonese) and `sh` (Serbo-Croatian). A 3-letter code DMM doesn't know is used as written, with a warning, so a misspelt one matches no subtitle track and every release is rejected and blacklisted for 30 days. `no` means Norwegian and `na` Nauruan, not `none`; each is accepted with a warning (write `nor` or `nau` to silence it). |
| `PREFER_HEVC`                | Once     | `true`         | Whether HEVC/H.265 encodes earn points in a new database (see [How DMM compares releases and copies](#how-dmm-compares-releases-and-copies)). The Settings page sets the points of every kind afterwards. |
| `PREFER_HDR`                 | Once     | `false`        | Whether HDR and Dolby Vision encodes earn points in a new database. |
| `STALL_TIMEOUT_SECS`         | Once     | `86400` (min 3600) | How long (seconds) a copy may go with nothing of it arriving at the debrid service before DMM deletes it and fetches another release, whether DMM fetched the copy or you added it yourself. A copy that is still arriving, however slowly, is left alone, and so is one you paused at TorBox. Shortening it brings forward the deletion of every copy of which nothing is arriving. DMM fetches no other release for a title that is leaving the library, or before first-start setup is finished. A copy stays when its title's details are incomplete (no IMDB id, which a search needs), and a copy that was ready to watch stays until first-start setup is finished. After an upgrade from a version whose default was `1800`, the first start raises a stored value below `86400` to `86400` once, and says so in the log at warn with the old value, since the setting now also times copies that were ready to watch and copies you added yourself; a stored value of `86400` or more stays, and so does any value you set afterwards. |
| `MAX_ACQUIRE_ATTEMPTS`       | Once     | `5` (min 1)    | How many failed adds one acquisition pass allows before it gives up. It moves to the next candidate when the add itself fails, and, for a film, when the release turns out to hold several films while a single-film release is untried or to have no file named after the film; such a release is deleted again and counts as no attempt. An add the provider reports busy (TorBox at the account's active-download limit, or throttling that outlasts the retries) stops the acquisition instead, and the reconcile or episode check adds nothing more until its next run. A release that is later rejected (wrong title or audio, corrupt, stalled or dead) is blacklisted and the next-best candidate is tried, so over time every non-blacklisted candidate may be tried. |
| `UPGRADE_INTERVAL_SECS`      | Once     | `86400`        | How often (seconds) to run the quality-upgrade + full-season consolidation pass. `0` (or `off`/`false`/`no`, in any case) disables the upgrade engine entirely. Any other value that isn't a number keeps the daily default, with a warning that the engine is on. Default is daily (86 400 s); minimum 600 when non-zero. |
| `UPGRADE_BUDGET_PER_TICK`    | Once     | unset          | Cap on the owned titles looked at per upgrade pass (minimum: 1). Unset, every pass covers the whole library; a pass over ~300 titles makes roughly 500 Torrentio requests (about 8 minutes at the default `SCRAPER_MIN_INTERVAL_MS`). With a cap, titles holding a copy with the wrong sound, of a kind marked "Never", or of unknown or unchecked quality, get half of it and the rest rotates through the library, least recently checked first. |
| `WATCHLIST_SYNC_INTERVAL_SECS` | Once   | `900`          | How often (seconds) the reconcile job runs: it applies the list rules, fetches listed films and removes titles nobody lists once their delay is over (minimum: 60). An add in the web UI runs it at once. |
| `EPISODE_CHECK_INTERVAL_SECS` | Once    | `3600`         | How often (seconds) the episode check runs: it fetches the aired episodes of listed shows and takes a finished show off the lists of the users who finished it (minimum: 300). |
| `REMOVAL_DELAY_SECS`         | Once     | `604800`       | How long (seconds) a title stays in the library after it left its last list. `0` removes it at the next reconcile run. A title that shares a torrent with a title still on a list, or still in its own delay, stays while that torrent does (see "In a set" under [The library and your watchlist](#the-library-and-your-watchlist) for when a set leaves). |
| `FETCH_BUDGET_PER_RUN`       | Once     | `60`           | The most searches (one per film or episode) that one watchlist sync or episode check starts (minimum: 1). Titles added in the web UI go first; the rest wait for a later run. |
| `JELLYFIN_SYNC_INTERVAL_SECS` | Once    | `300`          | How often (seconds) the Jellyfin sync runs (minimum: 60). While events arrive from Jellyfin's Webhook plugin (see [Jellyfin Webhook Plugin](#jellyfin-webhook-plugin)), it reads everything only once an hour. |
| `UI_ALLOWED_HOSTS`           | Every start | unset          | Comma-separated extra host names the web UI answers for, e.g. a reverse proxy's FQDN. A port is ignored. The proxy must forward the browser's `Host` header unchanged, port included (nginx: `proxy_set_header Host $http_host;`), or every POST is refused as cross-origin with 403. IP addresses, `localhost`/`*.localhost`, single-label names and `.local`/`.lan`/`.internal`/`.home.arpa` names always work. A request whose `Host` is anything else gets `421 Misdirected Request`, which guards against DNS rebinding. |
| `RESET_PASSWORD_USER`        | Every start | unset          | Recovery only. The name of an admin whose password `RESET_PASSWORD` sets at start-up, matched as sign-in matches a typed name (case and surrounding spaces don't matter, and a linked admin's Jellyfin user name works too). It does something only when both are set and non-blank. See [If you lose the admin password](#if-you-lose-the-admin-password). |
| `RESET_PASSWORD`             | Every start | unset          | Recovery only. The new password for the admin `RESET_PASSWORD_USER` names, at least 8 characters, used exactly as written. While both are set it is applied at every start, and each time it ends that admin's sessions, so remove both once you have signed in. |
| `UPGRADE_IDLE_SECS`          | Once     | `300`          | Seconds without a proxy read before a copy may be swapped, pruned or removed (minimum: 30). Prevents swapping or deleting a file that is being streamed. The upgrade engine waits only for the copies a swap changes, so a film or show being watched is skipped for that pass while the rest of the library is still upgraded; duplicate-dedup removals and list-driven removals wait until nothing in the library has been read for this long. Read activity is tracked in memory only, so for the **first `UPGRADE_IDLE_SECS` after DMM starts** the library counts as **not idle** (a start-up grace): none of the idle-gated swaps, prunes or removals happen on the first ticks after a restart, giving a player that was streaming time to reconnect. Some deletions wait neither for the grace nor for idle: a torrent the provider reports dead, one that has not finished and has had nothing arrive for `STALL_TIMEOUT_SECS`, an acquisition that fails its checks or never resolves (a downloaded one is already in the library while it is being checked, so it can be playing when it is rejected), and an upgrade or acquisition candidate that a previous run added but never recorded (cut off by a restart). The first upgrade pass after a start therefore waits until the grace is over (it then runs every `UPGRADE_INTERVAL_SECS` as usual), so restarting DMM never postpones upgrades by a whole interval. |
| `ACQUIRE_DEAD_TIMEOUT_SECS`  | Once     | `600`          | Seconds an optimistically-added `Pending` torrent may remain unresolved before `observe` reaps it as dead, blacklists its hash, and re-scrapes (minimum: 120). |
| `DEDUP_REMOVE_DUPLICATES`    | Once     | `true`         | When `true`, the duplicate-dedup pass **deletes** redundant torrents (a title covered by more than one torrent → keep the best, remove the rest). A torrent is always removed whole, and only when every film or episode in it that is still wanted (its title is on a list, inside its `REMOVAL_DELAY_SECS`, or about to go on the designated user's list; see [How a title gets on and off a list](#how-a-title-gets-on-and-off-a-list)) is also held by a torrent that stays, at the **same or better quality**, so a better copy is never removed because a worse one covers it. Each film or episode counts at the quality of the file a torrent would play for it, so a pack whose file for one episode is a low-quality one never makes a better copy of that episode redundant. A torrent you added yourself that holds a video file DMM could not place (one it identifies as nothing, or a show's file with no episode it can read, such as an OVA or a special) is never removed by this pass. A torrent you added yourself that DMM reads as one film, with another video of 700 MB or more beside it whose file name is not the film's own title and year (as when it holds several films whose file names give no year), is never removed by this pass either, nor by the list rules or the upgrade engine; only one the debrid service reports dead, or one that has had nothing arrive for `STALL_TIMEOUT_SECS` before it finished, goes (see [The library and your watchlist](#the-library-and-your-watchlist)). A torrent DMM added has no such protection, and a second copy of a film beside the film's own copy doesn't count. A torrent that holds a show only through files DMM couldn't match to an episode stays while that show is still wanted, whatever else it holds. Titles are grouped by DMM's own identification, so a torrent the library shows under the wrong title competes with real copies of that title and can be deleted in their favour (see [Auto-upgrades & consolidation](#auto-upgrades--consolidation) for checking a new deployment). Quality decides first: the copy with more points (see [How DMM compares releases and copies](#how-dmm-compares-releases-and-copies)), then one whose resolution and source are known, then a checked copy before one whose tracks couldn't be checked. Between equal copies the one the library currently serves stays; copies already in your account before DMM found them get no other special treatment. A copy whose torrent, file or folder names tag only audio languages other than the title's (`AUDIO_LANGUAGE`, resolved per title) never makes a copy in the right language redundant, however it ranks: both are kept. The sound and subtitle tracks DMM has read count before quality. A file whose sound is in the wrong language never makes another copy redundant, and goes once a copy that passed the language check is there, even one at a lower resolution. An MKV or MP4 file DMM still has to read makes no other copy redundant, and is not removed for its quality either. A file DMM cannot read, such as an AVI, makes a checked copy redundant only when its resolution has more points. For a day after you change a language setting, or after the points change, nothing is removed, so you can change it back. A torrent that holds several films is compared film by film: a separate copy of one of its films goes when the torrent holds that film at the same or better quality, and the torrent itself goes once every film in it that is still wanted has a copy at least as good elsewhere. A film nobody wants doesn't keep a torrent. Of two torrents that duplicate each other, one goes. The upgrade engine replaces a film inside such a torrent like any other film's copy, and keeps the torrent while another title in it is still wanted and has no copy as good elsewhere. A copy DMM is still downloading or checking, one whose files DMM hasn't read yet, or one the library can't serve this scan (not downloaded, hidden by a repair, no video file listed, or its details couldn't be fetched), is left alone until it can be served and never counts against a playable copy. Set `false` for a dry run that logs the plan only. The default was `false` in the v2 builds before the settings moved into the database, and a database that gets its settings from an environment that leaves this unset or empty gets `true`; one that sets it to a word that is not a boolean gets `false`, as those builds read it (see [Settings move into the database](#settings-move-into-the-database) for what that means after an upgrade). The dry run doesn't keep several copies of a film, though: when the upgrade engine adopts a better release of a film, it deletes every other copy of it, except a torrent it keeps for another title in it and one you added that holds a video file DMM could not place or that DMM could not split into its films (set `UPGRADE_INTERVAL_SECS=0` to stop that). Idle-gated like upgrades (including the start-up grace), so it never interrupts an active stream. Independently of this flag, a second torrent entry for the very same release (same infohash) is always removed, once nothing has been read for `UPGRADE_IDLE_SECS`. Until first-start setup is finished, the pass only logs and the second entry is kept. |

\* Set at most one of `RD_API_TOKEN` / `TORBOX_API_KEY`: setting both stops the first start. With neither, setup asks for the debrid service and its token.

Boolean options (`PREFER_HEVC`, `PREFER_HDR`, `DEDUP_REMOVE_DUPLICATES`) accept `true`/`1`/`yes`/`on` and `false`/`0`/`no`/`off`, in any case. Any other non-empty value is logged as a warning and the default is used, except that `DEDUP_REMOVE_DUPLICATES` then reads as `false`, the dry run; an empty value is the same as unset.

The settings `TRAKT_CLIENT_ID`, `TRAKT_CLIENT_SECRET`, `TRAKT_SYNC_INTERVAL_SECS`, `TRAKT_EPISODE_CHECK_INTERVAL_SECS`, `TRAKT_CATCHUP_LOOKBACK`, `TRAKT_ENROL_ALLOWED_HOSTS` and `REMOVE_FINISHED_SHOWS` are retired. Each is ignored, and start-up logs one warning naming any that is still set when DMM runs with the variable in its own environment. When `REMOVE_FINISHED_SHOWS` is among them, the warning adds that a finished title now comes off its user's list and leaves the library after `REMOVAL_DELAY_SECS`, and that marking it "Keep forever" in the web UI keeps it. Under the shipped `compose.yml` a retired setting is not passed into the container at all, so the warning does not appear. [Upgrading from a Trakt setup](#upgrading-from-a-trakt-setup) says what took the place of each.

`ALLOW_RESOLUTION_DOWNGRADE` is no longer read either, and start-up names it in the same warning. It let the upgrade engine replace copies above the highest resolution. The engine now replaces every copy of a resolution that is on "Never" under "Points" on the Settings page.

Whatever the lists hold, DMM works on everything already in your account. It records those torrents as owned (the account mirror), switches titles it has already chosen a copy for to the best copy present, removes a second torrent entry for the same release, and runs the duplicate-dedup pass, which removes redundant copies by default (`DEDUP_REMOVE_DUPLICATES=false` makes it a dry run). The daily upgrade engine also runs (unless `UPGRADE_INTERVAL_SECS=0`): it adds better cached releases and deletes the copies they replace, including torrents you added yourself, unless such a torrent holds a video file DMM could not place or another title in it is still wanted and has no copy as good elsewhere. The upgrade engine and the dedup pass act on DMM's own identification of each torrent. A torrent the library shows under the wrong title is upgraded and pruned as that title (and, with `DEDUP_REMOVE_DUPLICATES` on, deduplicated against real copies of it), so it can be deleted in favour of a release of the title it was mistaken for. Nothing re-identifies a torrent once it has been matched; see [Auto-upgrades & consolidation](#auto-upgrades--consolidation) for how to check a new deployment first. If you don't want DMM to replace or remove copies already in your account, set `UPGRADE_INTERVAL_SECS=0` and `DEDUP_REMOVE_DUPLICATES=false`, in `.env` before the first start, or on setup's settings step while setup is not finished (for a deployment already set up, see [Settings move into the database](#settings-move-into-the-database)). The watchlists still remove a torrent, one you added yourself included, once a title it holds has been on no list for `REMOVAL_DELAY_SECS` and no other title it holds is still on a list or in its own delay (see [How a title gets on and off a list](#how-a-title-gets-on-and-off-a-list)), so keep each title you want on someone's list. Apart from that, DMM then removes only a second entry for the same torrent, and a torrent whose IMDB id is known that Real-Debrid reports as dead (`magnet_error`, `dead`, `error` or `virus`) or that has not finished and has had nothing arrive for `STALL_TIMEOUT_SECS` (24 hours by default). A stuck torrent is replaced as a dead one is. A dead torrent DMM acquired or upgraded is replaced at once with the next-best release of the film or episode it was fetched for (for a season pack it consolidated, the first episode only). A dead torrent found in your account is deleted with nothing added in its place at once. For every other title a dead torrent held, DMM wakes the reconcile job and the episode monitor, which fetch the ones on someone's list: a title nobody lists is not fetched, and a show's other episodes come back only while a user's list wants the show.

## Running with Docker

The easiest way to run DMM is with Docker. Pre-built multi-platform images are available via the GitHub Container Registry.

> Until the v2 line is released, `:latest` is the 1.x release. It has no list-driven acquisition, upgrade engine or duplicate-dedup pass, so it ignores those settings. It has no web UI or setup either, so it reads every setting from the environment and needs `RD_API_TOKEN` (or `TORBOX_API_KEY`) and `TMDB_API_KEY` there. To run what this README describes, use the `:v2edge` tag (`ghcr.io/phrontizo/debridmoviemapper:v2edge`) in place of `:latest` in the commands below.

### 1. Pull the image

Images are available from both GitHub Container Registry and Docker Hub:
```bash
# GitHub Container Registry
docker pull ghcr.io/phrontizo/debridmoviemapper:latest

# Docker Hub
docker pull phrontizo/debridmoviemapper:latest
```

**Available tags:**
- `:latest` — latest stable release (updated on release tags like `v1.0.7`; a pre-release tag such as `v1.1.0-rc.1` publishes only `:1.1.0-rc.1` and never moves `:latest`)
- `:edge` — latest build from `main` branch (may be unstable)
- `:v2edge` — latest build from the `v2` development branch (may be unstable; CI publishes a per-branch rolling tag)
- `:1.0.7` pins that exact release
- `:1.0` and `:1` follow the latest 1.0.x and 1.x release (a pre-release tag never moves them)

### 2. Run the container
```bash
docker run -d \
  --name debridmoviemapper \
  -p 127.0.0.1:8080:8080 \
  -v debridmoviemapper-metadata:/data \
  ghcr.io/phrontizo/debridmoviemapper:latest
```

Until v2 is released, `:latest` in this example is the 1.x image, which has no `/ui` and does not start without its tokens: use `:v2edge`, as the note at the start of [Running with Docker](#running-with-docker) says.

Then open `http://localhost:8080/ui`. [First-start setup](#first-start-setup) asks for an admin, then for the debrid service (Real-Debrid or TorBox) and its token, the TMDB key and, if you want it, Jellyfin, and later for the rest of the settings.

> ⚠️ Until setup is finished, anyone who can reach the port can run it and type tokens and addresses into it: a Jellyfin address DMM then sends requests to, and a release search address and proxy that every release search uses after setup until you change them. The example publishes the port on `127.0.0.1` only; finish setup before you make the port reachable from anywhere else.

> ⚠️ The WebDAV endpoint is **unauthenticated** and proxies media fetches, so the example binds it to `127.0.0.1` (host-local only). Do not expose it to an untrusted network — if a remote consumer needs access, put it behind a reverse proxy with authentication, or restrict it to a private network.

A setting can also be passed with `-e` at the first start, such as `-e TMDB_API_KEY=<key>`, and setup then shows it filled in. Apart from the six variables [Configuration](#configuration) lists, each is read once, the first time the database has no settings, and ignored afterwards: from then on, change it on the Settings page.

### Building from source (Optional)
Build locally for your current architecture:
```bash
docker build -t debridmoviemapper .
```

To run it without Docker, build it with Rust 1.96 or newer:
```bash
cargo build --release
```
Then run `target/release/debridmoviemapper` from the directory that holds your `.env`. Its database is `metadata.db` in that directory unless `DB_PATH` is set.

Multi-platform images are built and pushed automatically by GitHub Actions. Release tags (`git tag vX.Y.Z && git push origin vX.Y.Z`) update `:latest` and the semver tags (a pre-release tag updates only its own version tag, and its GitHub Release is a pre-release, never marked Latest). Bump `version` in `Cargo.toml` to `X.Y.Z` first and run `cargo build` so `Cargo.lock` picks it up: the release workflow rejects a tag that doesn't match. Pushes to `main` update `:edge`, and pushes to the `v2` development branch update `:v2edge`.

*Note: The named volume holds DMM's database: the TMDB identification cache plus its own state (the settings, the users, their watchlists and watch state, what it acquired and for whom, the copy chosen for each title or episode, and the release blacklist). Keep it across container recreations and back it up. Deleting it loses that state. The settings hold the provider token, the TMDB and Jellyfin keys, the release search address, which can hold the token, and the proxy address, which can hold a password, as plain text, so a backup carries them: keep it as private as the tokens.*

**Upgrading from a bind-mounted `metadata.db`:** If you previously used `-v $(pwd)/metadata.db:/metadata.db`, switch to a named volume. The image keeps its database at `/data/metadata.db` and never reads a file mounted at `/metadata.db`, so with only the old mount the container starts an empty database, which is lost when the container is recreated. To move your existing file into the volume, stop the old container and run, from the directory holding `metadata.db`:

```bash
docker run --rm -v debridmoviemapper-metadata:/data -v "$PWD":/src busybox \
  sh -c 'cp /src/metadata.db /data/metadata.db && chown -R 65534:65534 /data'
```

Then start the new container. DMM runs as uid 65534 and the image has no shell, so the copy has to hand the file to that user: a file copied in another way (e.g. `docker cp`) is usually owned by root, and DMM then can't open it and fails to start. Under Docker Compose, run `docker compose create` first so compose creates the volume, and use its name in place of `debridmoviemapper-metadata` (`<project>_metadata`, shown by `docker volume ls`). You can instead keep the bind mount and add `-e DB_PATH=/metadata.db`, with the file owned by uid 65534. Starting from an empty database is lossless only for a database from a version before acquisition, which held nothing but TMDB identifications. A newer one also holds the record of what DMM acquired, and an empty database loses it. A database this version has run on also holds the settings, the tokens, keys and release search and proxy addresses among them, so the file and any copy of it carry those.

**Upgrading from sled (pre-redb):** If you previously ran an older version that used sled, your `metadata.db` will be a directory. Remove it before starting the new version: `rm -rf metadata.db`. The redb database will be recreated automatically.

## Docker Compose Setup with Jellyfin

The recommended way to use DMM with Jellyfin is via Docker Compose with rclone mounting the WebDAV endpoint.

A complete [`compose.yml`](compose.yml) file is provided in the repository that includes:
- DMM itself
- rclone for mounting the WebDAV endpoint
- Jellyfin for media playback

compose.yml runs the `:latest` image, which until the v2 release is the 1.x line (see [Running with Docker](#running-with-docker)); that image has no setup, so it needs its tokens in `.env`. To run the v2 development build, put a `compose.override.yml` (git-ignored) next to it containing `services: { debridmoviemapper: { image: ghcr.io/phrontizo/debridmoviemapper:v2edge } }`. To run your own checkout instead, make it `services: { debridmoviemapper: { build: ., image: debridmoviemapper } }` and start with `docker compose up -d --build`.

### Setup Steps

1. Create the rclone mount directory:
   ```bash
   mkdir -p rclone && chown 65534:65534 rclone
   ```

2. For any setting you want to give through the environment, create a `.env` file next to compose.yml or export the variable in your shell. With the v2 image the stack starts without one, since setup asks for the provider token, the TMDB key and the Jellyfin API key. Any setting from the [Configuration](#configuration) section can go there, and compose.yml passes each one through. `DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS` and the two `RESET_PASSWORD` variables are read at every start. Every other variable is read once, the first time the database has no settings, and is ignored afterwards: from then on the Settings page holds it, and you can remove it from `.env`. After changing `.env`, run `docker compose up -d` again to recreate the container (`docker compose restart` keeps the old values).

   Point only one instance at a debrid account. A second one (another deployment, or a `cargo run` in a checkout, which reads the same `.env`) mirrors, upgrades and prunes the same account with its own database, so each deletes torrents the other is tracking.

3. Start the services:
   ```bash
   docker compose up -d
   ```

4. Access Jellyfin at `http://localhost:8096` and add `/media` as a library path. For instant library updates and Jellyfin's watch history, also create an API key in Jellyfin's dashboard (optional)

5. With the v2 image (the `compose.override.yml` above; the 1.x image behind `:latest` has no web UI), open `http://localhost:8080/ui` and run first-start setup (see [First-start setup](#first-start-setup)). It asks for an admin, then for the debrid service and its token, the TMDB key and the Jellyfin API key, if you made one: the Jellyfin address and library folder come filled in from compose.yml. Until setup is finished, anyone who can reach the port can run it and type tokens and addresses into it, among them a Jellyfin address DMM sends requests to and a release search address and proxy that it keeps using after setup; compose.yml publishes the port on `127.0.0.1` only, so finish setup before you change that. Before then, DMM fetches nothing and removes nothing, apart from finishing work it already had in flight

### Notes

- The WebDAV server runs on port 8080 (bound to `127.0.0.1:8080` on the host by the compose file, so it is reachable only from the local machine; adjust the port mapping if a trusted LAN needs access)
- On `docker compose up`, healthchecks order the start: rclone waits for the WebDAV server and Jellyfin waits for rclone's mount. The Docker daemon ignores that ordering when it restarts the containers after a host reboot. Jellyfin's `rslave` bind (below) then lets it see the mount rclone makes once it is up
- DMM's database (settings with their tokens, keys, release search address and proxy address, identification cache, users and watchlists, acquisition history) is persisted in a named Docker volume (`metadata`). `docker compose down -v` deletes it, so leave out `-v`
- rclone mounts the WebDAV endpoint to `./rclone` on the host via a bind mount with `rshared` propagation (required for FUSE mounts to be visible to other containers)
- Jellyfin binds `./rclone` with `rslave` propagation so that it sees a mount rclone makes after Jellyfin has started, and its `depends_on: rclone` sets `restart: true` (Docker Compose 2.17 or later) so that compose restarts Jellyfin whenever it recreates or restarts rclone (for example `docker compose pull && docker compose up -d`). Without that restart, Jellyfin keeps rclone's old, dead mount. If rclone crashes and the Docker daemon restarts it while Jellyfin keeps running, Jellyfin still holds the dead mount (reads under `/media` fail with "Transport endpoint is not connected"); run `docker compose restart jellyfin`
- Jellyfin reads from `/media` which is bind-mounted from `./rclone`
- Files appear as real media files (`.mkv`, `.mp4`, etc.) with correct file sizes — media bytes are proxied from the debrid provider's CDN on demand
- Each title folder also holds a generated `movie.nfo` or `tvshow.nfo` with the title, the year and, once TMDB has identified the title, its TMDB id, so Jellyfin matches the title without a search of its own. It sets `lockdata` off, so Jellyfin still fetches the full metadata from TMDB
- Jellyfin probes and plays content normally as if the files were local

## Usage

Once running, the WebDAV server will be available at `http://localhost:8080`. Mount it with rclone and point your media server at the mount:

- **Jellyfin** (via rclone mount - see Docker Compose example above)
- **Plex** (via rclone mount)
- **Kodi** (expected to work via the rclone mount; untested)

Infuse (iOS/tvOS/macOS) and other WebDAV clients can connect to the WebDAV URL directly. The examples bind the port to `127.0.0.1`, so a client on another device needs the port mapping changed for a trusted LAN (the endpoint is unauthenticated).

## Watchlists and the web UI

Each user has a watchlist, and the lists decide what the library holds.
A title on a list is fetched, and a title on no list leaves after a delay.
Users manage their lists in a web UI that DMM serves on its own port, at `/ui`.

### Opening the UI

With the compose file running the v2 image (see [Docker Compose Setup with Jellyfin](#docker-compose-setup-with-jellyfin)), open `http://localhost:8080/ui`.
The compose file publishes the port on `127.0.0.1` only, so change the port mapping to reach the UI from another device on your network.
The WebDAV tree at `/` stays as it was, unauthenticated.
Everything under `/ui` asks for a sign-in, once setup is finished.

### First-start setup

The first visit leads to setup, and so does every later visit until an admin confirms it.
Anyone who can reach the page can run setup, so run it before you expose the port to anyone you do not trust.
The steps are:

1. The admin: a name and a password, and optionally a Jellyfin account to link.
2. The connections: the Real-Debrid or TorBox token, the TMDB key and, optionally, Jellyfin. A value set in the environment is filled in, and the token and the key are tested before setup goes on. Until setup is finished, anyone who can reach the page can enter these.
3. Other users: each needs a password, a Jellyfin account or both. Without Jellyfin the step says each user needs a password of their own, its table has no Jellyfin column, and the password field is "Password". The field is "Password" too while Jellyfin cannot be read, and "Password (optional with a Jellyfin account)" while a Jellyfin account can be chosen, as on the users page.
4. The library: every title already in it, with what DMM knows about the title, a suggested list and a "Keep forever" tick. While the library is read for the first time, the step shows how far the read has got.
5. Finished titles, shown only when there are any: the titles that every user you put them with has already finished, and nobody else is partway through, each ticked to go on no list.
6. The settings: quality, the library, upgrades and clean-up, and the advanced values. The screen ends with the environment variables that are set and no longer needed.
7. The confirmation: how many titles go on a list, how many leave and on what date, and how many episodes of the listed shows DMM will start fetching. Every title setup lists is already in the library, so no film is fetched.

On every step after the first, "Back" stands below the step's own button and returns to the step before.
The connections and the settings are saved when you send their screens, and a token for another account makes DMM forget the copies of the old one. While setup waits, DMM also reads the library and records the titles it finds. The users, their lists and your choices are written only when you confirm, in one step.
A half-finished setup survives a restart.
Until you confirm, DMM fetches nothing and removes nothing, except for two things that only finish what an earlier build began.
It still checks the copies that build was fetching, and deletes one that fails its checks without fetching another in its place.
It also deletes a copy that build added and never recorded, which a restart cut off in the middle of a fetch or an upgrade.
A fresh install has neither, and a database from the build that used Trakt can hold both.
While setup waits, the log warns at start-up and once a day that it is not finished.
If you change nothing, every title in the library goes on the lists suggested for it, and the titles the finished titles screen then offers leave, because that screen shows them ticked.
A title leaves only when you set its row to no list, or leave it ticked on the finished titles screen, which never lists a row marked "Keep forever" or a show that is still running.
Untick a title there to keep it on its lists.
"Put everything with no list on mine" puts every row with no list back on yours.

DMM suggests a list for each title: the list of each user who started watching the title and has not finished it.
A title that everyone who started it has finished is suggested for the lists of the users who finished it, which need not include yours, and the finished titles screen then offers it unless it is kept forever.
A title nobody has started is suggested for the admin's list.
Watch history comes from Jellyfin, for users linked to a Jellyfin account; without Jellyfin nobody has started anything, so the finished titles screen does not appear.
A finished title you keep counts only what the user watches from then on, so it stays on their list until they watch it again or remove it.
For a finished show of which the library holds only some episodes, DMM therefore fetches the rest, and the confirmation page counts them.
Setup will not show the library step or let you confirm while Jellyfin cannot be read for a linked user, or while the library cannot be read.
If you change a choice in one tab after another tab drew the summary, the confirmation asks you to look again.

### If you lose the admin password

Set `RESET_PASSWORD_USER` to the admin's name and `RESET_PASSWORD` to a new password of at least 8 characters, then restart DMM (under compose, `docker compose up -d`).
At start-up, before the web UI answers, DMM sets that admin's password, ends their sessions and logs a warning: "The password of admin {name} was set from RESET_PASSWORD. Remove RESET_PASSWORD_USER and RESET_PASSWORD from the environment and restart."
Do that once you have signed in, because while both settings are there the reset runs at every start and ends that admin's sessions each time.
When no user has the name you gave, the warning says nobody's password was changed and lists the admins that exist, and when the name is that of a user who is not an admin, it says so and lists them too.
The first of those warnings leaves out the name you gave, so a password put in `RESET_PASSWORD_USER` by mistake stays out of the log.
Nothing logs `RESET_PASSWORD`.
Before setup is finished there are no users, and the reset changes nothing.
An admin linked to a Jellyfin account can also sign in with their Jellyfin password, which gives a second way in.

### Signing in

Sign in with the name and password of a user.
A user can have a local password, a link to a Jellyfin account or both, and a linked user can sign in with their Jellyfin password.
Five wrong passwords for a user within 15 minutes, whichever of their names is typed, lock that user out of sign-in for a minute, and anyone who can reach the page can cause that lock.
At least one admin always keeps a local password, so a Jellyfin outage cannot lock everyone out.
A session lasts 30 days.
Changing or clearing a user's password ends that user's other sessions, and so does removing their Jellyfin link or moving it to another account.

Passwords travel in plain HTTP on the local network, as the Jellyfin API key and the WebDAV traffic do.
For access from outside the local network, put a TLS reverse proxy in front.
Have it forward only `/ui/`, never `/`: the WebDAV tree shares the port and asks for no credentials, so a proxy for the whole host publishes the library.
Keep the address you give Jellyfin's Webhook plugin on the internal network as well, rather than the proxy's.
Set `UI_ALLOWED_HOSTS` to its host name, have it forward the browser's `Host` header unchanged (see `UI_ALLOWED_HOSTS` in the table above) and send `X-Forwarded-Proto: https`, which makes the session cookie `Secure`.

### The library and your watchlist

Signing in, opening `/ui` and finishing setup take you to My watchlist.
The navigation has My watchlist, Library, Search and, for an admin, Users, Finished titles and Settings.
On a phone, and in any window up to 48 rem (768 pixels) wide, the bar is one row: My watchlist, Library, Search and "Menu", which opens the admin's pages, your name and "Sign out" below it.
Every page names DMM: at the start of the bar on a wider screen, at the foot of the page on a phone, and above the heading of the sign-in page and setup's screens; each browser tab's title ends with "· DMM".

- My watchlist lists your entries in four groups, in this order: "Continue watching" (a show with an aired episode you have watched and one you have not, a show you stopped partway through an episode, or a film you stopped partway through), "Up to date" (a running show with every aired episode watched), "Not started" and "Watched" (a film you have watched, or a show that has ended that you watched to the end).
  Under "Continue watching" and "Watched" the title you played most recently comes first, under "Up to date" the show whose next episode or season airs soonest, and under "Not started" the title you put on your list most recently.
  A title with nothing to order it by comes after the others, and titles that tie are in alphabetical order; a group with nothing in it is left out.
  Every title there is yours, so a card names only the others who list it, such as "Also on Jo's list", after the title's state when it has one, such as "Kept forever, also on Jo's list", "Not found yet. DMM looks again on 7 Dec. Also on Jo's list." or "Cannot be fetched: its details are incomplete. Also on Jo's list.", and shows their initials and not yours.
  A title someone else keeps forever and you do not says whose keep it is: "Also on Jo's list, where it is kept forever", "Also on James's and Jo's lists, kept forever by Jo" or "… kept forever by both".
  A title nobody else lists and with no state to report has no such line.
  A title you keep forever that is under "Watched" says "Kept forever", or, while the library has no copy of it ready, "It stays because it is kept forever."
  When your progress cannot be read, the page says so and lists your entries without groups.
  Below the groups are the titles that left your list in the last 7 days.
  With nothing on your list, it says so and links to Search.
  When something on your list cannot be watched yet, filters under the heading show how many titles are in each state, and pressing one shows only those: "All 40", "Fetching 2", "Waiting 1", "Not found yet 3", "Cannot be fetched 1".
  A show missing episodes in two states counts under both, and a state with nothing in it has no filter.
  A filter lists its titles in the page's order without the groups' headings, its address can be kept as a bookmark, and a change you make to your list under it comes back to it.
  Under a filter the titles that left your list are not shown; a line at the end says how many left in the last 7 days and links to the whole list, where you can put one back.
- Library lists every title the library holds and every listed title, with the filters "Films", "Shows", "On my list" and "Leaving".
  A library or a filter with nothing to show says why, and where a search is the next step it links to Search.
  Each card shows a poster, a status, the reason, which names the users who list the title (such as "On your list and Jo's, being fetched", "On your list and on James's and Jo's" with two others or more, or "On your list and Jo's, kept forever by Jo" for a title Jo keeps and you do not), and their initials; in rows it also shows the quality of the best copy.
  The poster and the name, with its year, both open the title's page.
  A switch changes between a grid of posters and rows, and the browser remembers the choice.
- On a phone, every button, field, filter and tick, and every link that stands on its own outside a sentence, is at least 44 pixels high, and two buttons side by side stand 8 pixels apart.
  A tick's box has an edge you can see against the page in every browser, the iPhone's included, light or dark.
  A card's name is as high as its words, since the poster above it or beside it opens the same page and is at least 44 by 44 pixels.
  A title's page puts its name, a small poster and "Add to my list" on the first screen, and the users page and setup's tables of users and titles show a box for each user or title.
- On every card of a title you list, on My watchlist, in the library and in the search results, the first line under the name is your progress: "Not started", "Partway through", "Partway through S01E01" (for a show with no episode finished, which names the episode you stopped in), "4 of 10 watched", "4 watched" (for a show whose record gives no episode count) or "Watched".
  On My watchlist a card leaves the line out when its group's heading already says the same, as under "Not started", and keeps it under a filter, which has no headings.
  A card of a show you are partway through then says where you stopped, unless its first line already says it: "Partway through S01E07" when you stopped partway through the episode you played last, or "Last watched S01E06".
  A card of a running show you are up to date with, or have not started, says what is coming next instead, such as "S01E05 airs on 30 Nov 2026" or "Season 2 coming on 14 Jan 2027".
  A card never shows anyone else's progress, and shows none on a title you do not list.
- A film's page says which collection the film is in, such as "Part of The Cairo Trilogy", and links to it.
- A title's page says under its kind how far you have got, when you list the title or have watched any of it.
  It also shows, under "Who lists it", who lists it, since when and how each entry got on its list, then what the library holds and, for a title it does not hold, what can be fetched.
  A copy still being fetched says so, with how far it had got when the last scan saw it coming in, such as "being fetched (42%)".
  A copy whose files the debrid service has lost says "The debrid service no longer has its files.", and that DMM fetches another copy if they do not come back, where it will.
  Once it is in, a copy says how it arrived: "fetched for a list" when DMM fetched it for this title, "came with Quantum of Solace" when DMM fetched it for another title, and "added directly" when someone added it at the debrid service.
  A copy whose torrent holds several titles, which the pages call a set, says so first, such as "Film · 1080p BluRay · part of a set of 24 films · came with Quantum of Solace".
  A listed title the library holds no copy of yet says DMM looks for it at its next run, unless a search has already found nothing for it or it has no IMDB id to search by.
  A listed title DMM cannot fetch says so once, under its name, and has no box of what can be fetched.
  A listed title for which DMM's runs have recorded nothing yet, and whose details from TMDB give no IMDB id, is drawn the same way from its first view, and its card says "Cannot be fetched" on every page; a check of what can be fetched that finds no IMDB id draws the page so too.
  The page records nothing: DMM's next run asks TMDB for the id itself, finds none, starts no search and marks the title.
  When the page could not read the title from TMDB and the check a moment later finds no IMDB id, that one view still says "Waiting" above the box that gives the check's answer; loaded again within ten minutes, the page says "Cannot be fetched", and the card says so once DMM has read the title's details or a run has tried it.
  A show's page says whether the show has ended or is still running and, when TMDB lists one, when its next episode airs.
  Between two seasons of a running show it says which season is coming and when, such as "season 2 coming on 14 Jan 2027", or "season 2 coming soon" when TMDB lists that season with no date yet.
  A title with a trailer on TMDB links to it on YouTube.
  Any signed-in user can open any title's page, and every signed-in user sees there who lists the title and how far each of them has got.
  An admin can add the title to, or take it off, another user's list from there.
- Search finds films and shows on TMDB and adds one to your list from the results.
  It searches as you type: once you stop typing for a moment, with at least two characters in the box, the results appear without a press of Search, and the address changes to that search, so a reload shows it again.
  Search and Enter still work, and without JavaScript a search is made by pressing them.
  The results come in TMDB's own order, films and shows taken in turn, and nothing TMDB returns is left out.
  TMDB matches the words of a title and nothing else, so an obscure title with a common name can be far down its list.
  To reach such a title:
  - Add the year it came out after the name, as "Family 2024" or "Aval (2026)".
    DMM then also searches for the name in that year and shows those results first, followed by what the words as typed find, so a title that ends in a year, such as "Wonder Woman 1984", is still found.
    The hint under the box says it: "A year after the title narrows the search: Dune 2021."
  - Type or paste the title's IMDB id, such as `tt30334316`, or its IMDB address.
    The page then shows that one title.
    The id or address of an episode or of a season shows its show.
  - Press "More results" under the list, which reads TMDB's next page of 20 films and 20 shows, up to five pages, and says "Searching…" while it does.
    The line above it says how many titles TMDB has for the search, such as "Showing 40 of 3,004 titles that match.".
    It lands on the last title before the new ones; with a year in the search, while there are more titles of that year, that is the last of them, in the middle of the list, the new ones of that year follow it, and what the words alone found comes again below them, with any new ones of those at the end.
  When nothing matches, the page says "Nothing matches that. Check the spelling, or try the title in its original language.", or, when the search ends in a year, "Nothing matches that. Try it without the year, or in its original language."; an IMDB id TMDB knows no title for gets "Nothing matches that number. Try the title's name."
  A search, an add, a title's page, its check of what can be fetched and a collection's page each wait for TMDB 15 seconds at most, and then answer as they do when TMDB fails; setup's library step, its finished titles screen and "Finish setup" read TMDB for every title and have no such limit.
  When TMDB gives no answer, the search asks you to try again in a minute; when it gives no answer for a later page, the list keeps the pages it read, says so above the count, and "More results" asks again.
  Above the films and shows stand up to three TMDB collections whose name holds every word you typed, each with how many films it has and their years: a search for "cairo trilogy" finds The Cairo Trilogy, "Collection · 3 films, 2017 to 2025".
  A year at the end of the search is left out for them, and a collection of one film is not shown.
- A collection's page lists the films TMDB groups together, such as the three of The Cairo Trilogy, in order of release.
  You get there from the page of any film in it, or from a search for the collection's name.
  It shows TMDB's summary, how many films there are and their years, and you can add each film to your list from its card.
  "Add the 2 films not on your list" adds the rest with one press, without asking you to confirm, and DMM looks for them at once.
  It leaves out a film you have watched and no longer list, and then says "Add the 2 films you have not watched or listed"; to watch such a film again, add it from its card.
  DMM asks TMDB each time the page opens, so it always shows the films TMDB lists now; when TMDB gives no answer, the page says so and offers to try again.
- Finished titles, for an admin, lists the titles that are on the lists only of users who have already finished them, with nobody else partway through.
  Every list entry of such a title was made at setup, and an entry made at setup counts only plays made after setup, so the title would otherwise stay.
  A title someone keeps forever, or a show that is still running, is never listed.
  "Take these off the lists" takes the ticked ones off, and those the library holds leave it after the removal delay unless someone puts one back from its page.
- Settings, for an admin, edits the settings DMM keeps in its database, each group with its own Save.
  A token for another debrid account, or for the other debrid service, moves the library there once you confirm it.
  DMM then forgets the copies in the present account and deletes nothing there, and asks the new account for the same releases, about 40 an hour.
  A release the new account cannot supply (it refuses the add, fails it three times, or the copy fails its check) is given up, and a title still on a list is searched for again; the page says how many were brought over, how many given up and how many still wait.
  An add refused with a 401 or 403 can be about the token or the account (such as a lapsed subscription) or about the release, so the run's other adds decide: when the account takes another add in the same run, or refuses one for its own release, the refusal counts as one of that release's three failed adds.
  Two such refusals since the account last took an add in the run or refused one for its own release, or in a run where it did neither, end the run's asking, and every refused release moves to the back of the list, so releases the account refuses for their own sake hold up the others one run for every two of them, once.
  An account that refuses every add loses no release while three or more still need an add, and the move asks again at its next run, about 15 minutes later; with one or two left, three runs give them up.
  A torrent that holds several titles is asked for once and comes over as it was, with each file's title and quality, while any title it holds is on a list or waits to go on the designated user's list.
  One the new account already holds, as after a move back to the old account, is not added again.
  If DMM had fetched it, it gets its record back and is checked like any torrent the move brings.
  If you had added it yourself, it is taken up as it is, and DMM does not check it.
  Its files take the names the new service lists them under, so a set moved between Real-Debrid and TorBox keeps a folder for each film.
  When the move adds a torrent you had added at the debrid service, DMM checks it by the first of its titles that is on a list; one it has nothing to check by, such as a season pack whose files name no episode, comes over unchecked.
  While a move waits for releases, a token for yet another account asks for a confirmation too.
  When the library stays busy for 45 seconds, nothing is moved or saved and the page asks you to save again.
  A Jellyfin address and key that lead to another Jellyfin server move DMM to it once you confirm, which you cannot do while an admin has no password of their own, nor to a server older than Jellyfin 10.9.
  Each user is linked again to the new server's account of the same Jellyfin user name, and the page lists who was linked and who was not; link the others on the users page.
  DMM then writes what each linked user has watched to the new server, a played mark with its date and a resume position with its date, up to 100 items at each sync, which needs Jellyfin 10.9 or later.
  When the server refuses three writes in a row, DMM stops writing until the next sync and logs a warning that says so.
  An item the new server does not hold yet is written once it appears there, and until an item is written, the new server reporting it unplayed does not clear what DMM holds.
  A played mark is never undone on either server, and of two resume positions the later one wins.
- About, linked from the foot of every page once you are signed in, gives the version and the credits: TMDB's logo and notice, the other services the UI relies on, and where the licences of the built-in libraries are.
- A button whose form waits on another service says what it is doing until the answer comes, such as "Searching…" while TMDB is asked or "Testing the connections…" on setup's connections screen, growing to fit those words if it must, and a second press sends nothing.
  If no page comes within a minute, as when you stop the request in the browser, the button goes back to its own words and can be pressed again, though the first request may still be running; setup's library step, finished titles screen and "Finish setup" wait as long as their reading takes.
  "More results" on the search page does the same.
  A title's page says "Checking what can be fetched…" while it asks, and if the check fails, "DMM could not check. Try again." beside the link that checks again.
- A change on the users page, a save on the Settings page, "Take these off the lists" on the Finished titles page and a change to a list come back with a line under the page's heading that says what it did, in green when it was done and plain when nothing changed.
  A change to a list made from a card, or with "Put back", comes back to that card instead, wherever it is on the page, with the line in the card under its buttons, near the bottom of the window, and as much of the card above it as fits; when the change took the card off the page, as removing a title does on My watchlist, the page comes back at its top with the line under the heading.
  A save on the Settings page that would change nothing saves nothing and says so, and one that names another debrid account or another Jellyfin server first asks you to confirm the move. A change of the [points](#how-dmm-compares-releases-and-copies) that reaches copies in the library asks first too.
  The line of a list change or of the users page is shown only while it is still true, so a reload or the back button after a later change, or a link someone sends you, does not say a title is on your list when it has left it.
  A change to a list, from a card, a title's page or "Put back", names the title: "Northern Lights is on your list.", "Northern Lights is back on your list.", "Northern Lights is off your list.", "Northern Lights is kept forever." or "Northern Lights is no longer kept forever.", with "Jo's list" in place of "your list" when an admin changes Jo's; one that changed nothing says "Northern Lights was already on your list, so nothing changed.", "Northern Lights is not on your list, so nothing changed.", "Northern Lights was already kept forever, so nothing changed." or "Northern Lights was not kept forever, so nothing changed.".
  On the users page: "Jo is added.", "The user is removed, with their watchlist.", "Jo is now an admin." or "Jo is now a user.", "Jo's role was not changed.", "Jo's password is set.", "Jo's password is cleared, so they sign in with their Jellyfin password.", "Titles added at the debrid service now go on Jo's list.", "Nothing was changed: titles added at the debrid service still go on Jo's list.", "Jo is linked to Jellyfin.", "Jo is no longer linked to a Jellyfin account." and "Jo's Jellyfin account was not changed.".
  A change to a user who has been removed says "That user no longer exists.", and a change to a user whose stored record cannot be read is refused with "That user's record could not be read, so nothing was changed." and changes nothing; the page that asks to confirm removing such a user says "That user's record could not be read." and offers no button.
  An admin who makes themselves a user lands on their own watchlist, which says "You are now a user.".

A title shows one status: on a list, kept forever, leaving on a date, waiting, fetching, not found yet, cannot be fetched, in a set, unmatched or set aside.
"Waiting" means the title is on a list and the library holds no copy yet; DMM looks for it at its next run.
"Fetching" means a copy is coming in, also when a copy that had arrived is no longer complete at the debrid service.
"Not found yet" means the title is on a list and the last search found no usable copy; DMM tries again a day later, then weekly.
For a film the card says on which day, such as "On your list, not found yet. DMM looks again on 7 Dec.", when that day is after today.
A film whose next search is due today, was due before or falls on a day that cannot be told, and every show, say "DMM keeps looking." instead: DMM goes on to a show's other episodes, which it can search sooner than any one miss says.
"Cannot be fetched" means the title is on a list and has no IMDB id anywhere, which every search needs, so the card says "On your list, cannot be fetched: its details are incomplete".
A run marks such a title when it tries it; until then every page reads it from the title's details as TMDB gave them, and a title whose details gain an IMDB id says "Waiting" again.
The pages do not ask Cinemeta, Stremio's free public catalogue (it needs no key and is not configurable), but a run does: when TMDB gives a title no IMDB id, the run looks the title up by name in Cinemeta's catalogue, so a title the pages call "Cannot be fetched" before any run has tried it may still be fetched at the next run.
When neither gives one, DMM asks TMDB and Cinemeta again a day later, then weekly, and spends none of a run's searches on the title in between.
"Not found yet" and "Cannot be fetched" are red: a listed title has no copy and DMM is not getting one.
A show on a list that has a copy to watch can still miss aired episodes, and then its card names them by state, such as "On your list, S02E05 not found yet, S02E06 and S02E07 waiting to be fetched. DMM keeps looking.", and counts them beyond three, such as "5 episodes waiting to be fetched".
When the show has no IMDB id, its line ends with the reason, such as "S02E01 cannot be fetched. The show's details are incomplete.".
Its ribbon is the first of "Cannot be fetched", "Not found yet", "Fetching" and "Waiting" that any of those episodes is in, also on a show you keep forever, and its page says the same line.
The episodes come from what the episode monitor planned to fetch at its last run and from the copies on their way; a show whose copy's episodes DMM could not read from its file names shows none.
"In a set" marks a title on no list that stays because of a torrent holding it, a set: one that also holds a title that is on a list, about to go on the designated user's list, or still in its removal delay at the moment this title would leave, or one DMM could not split (below).
For the first, the card of such a title names the title that keeps it, "In a set with Quantum of Solace, so it stays", or gives the set's size when the set holds several such titles, "In a set of 24 films, so it stays" (or "of 3 titles" when the set holds a show).
Its page says it leaves when the set does.
A set whose titles DMM told apart leaves once no title in it is kept (on a list, in its removal delay, or about to go on the designated user's list), or once DMM holds a copy at least as good of each kept title in another torrent, as it does after upgrading that title: the upgrade engine, and dedup while `DEDUP_REMOVE_DUPLICATES` is on, then remove the set, and a title that only came along in it leaves with it.
A set you added yourself that also holds a video DMM could not place is not removed by dedup or the upgrade engine, and leaves only once no title in it is kept.
A set DMM could not split stays until the debrid service reports it dead, or until it has had nothing arrive for `STALL_TIMEOUT_SECS` before it finished (below).
When every title of a set has left the lists, those that left last are leaving on the day their delay runs out, and the others say they stay in the set until then.
"In a set DMM could not split, so it stays" marks a film on no list whose copy is in a torrent added at the debrid service that holds several films DMM could not tell apart, as when their file names give no year.
DMM then reads the torrent as one film with the others beside it, and it never removes such a torrent unless the debrid service reports it dead or it is stuck, with nothing of it arriving for `STALL_TIMEOUT_SECS` before it finished: the film stays, and its page says why.
A torrent added there keeps this protection for good whenever it holds, beside its film, a video of 700 MB or more whose file name is undated, or dated with a title or a year that differs from TMDB's for the film, and also whenever TMDB gives the film no date.
A second cut of the film whose file name gives TMDB's title and year for the film does not.
If you delete such a torrent at the debrid service, its film reads "Leaving on" a day already past for up to a day and one scan, until DMM is sure the torrent is gone.
"Unmatched" marks something DMM could not identify, which it leaves alone.

### How a title gets on and off a list

A title goes on your list when you add it ("Add to my list", on the library, search and title pages), and by itself when you start watching a title the library holds.
A title someone adds at the debrid service, outside DMM, goes on the list of the designated user, who is the first admin until another is chosen on the users page; a torrent added there that holds several titles puts each of them on that list.
A title that only came along inside a torrent DMM fetched for another title goes on nobody's list: you can play it, and starting to watch it puts it on your list.
Adding a title starts the fetch at once.

A title comes off your list when you remove it, and by itself when you finish it.
A film is finished once it is played to the end.
A show is finished once it has ended and every aired regular episode is played.
Specials do not count.
If you add a title you have already finished, DMM counts only what you watch from then on, so it stays on your list until you watch it again or remove it.

Starting an episode of a show you have finished puts the show back on your list, but unlike an add, your earlier plays still count.
When that episode ends, every episode is watched again, so the show comes off your list at the next episode check and starts leaving.
To re-watch the whole show, mark it unwatched in Jellyfin first, or while the first episode is playing.
The show then stays on your list until every episode has been watched again.
Marking a show unwatched does not by itself put it back on a list: if the show has already come off, start an episode or press "Put back" before its leaving date.
DMM learns of the change from Jellyfin, at once with the Webhook plugin and otherwise at the next read.

A title that is on no list is leaving.
It stays in the library for `REMOVAL_DELAY_SECS` after it left its last list, 7 days by default, and then DMM removes it, whoever added it.
DMM removes a torrent whole, so a title that shares a torrent with a title still on a list, or still in its own delay, stays while that torrent does ("In a set" above says when a set leaves).
A torrent you added at the debrid service that DMM could not split into its films is never removed this way (see "In a set DMM could not split" above).
During the delay the title shows as "Leaving" with its date, and "Put back" on your watchlist page puts it on your list again, which cancels the removal.
Removal waits until nothing in the library has been read for `UPGRADE_IDLE_SECS`, so it never interrupts a stream.
A title that is on another user's list is not leaving.

When someone corrects what a file is, your watch history and your list follow the file.
A play of the title the file was shown as moves to the title it is when that file was the library's only copy, the play is dated, it happened while this copy was in the library, and you have no later play there.
A show corrected as a whole moves each episode's play to the same episode of the other show.
If the moved play is what put the old title on your list, the entry goes, and if you finished the old title by that play, it comes back to your list as it was.
The title the file is now goes on your list as one you started, unless it is a film you watched to the end or you took it off your list after that play.
A title you added yourself stays on your list, and DMM looks for it again at its next run if the library no longer holds a copy of it, or, for a show, of an episode the corrected file was.
With Jellyfin linked, DMM clears the old title's played mark and position there, and writes your play to the new title at the next read: played if you had watched it to the end, and otherwise the point you had reached.

### Keeping a title forever

"Keep forever" stops an entry coming off by itself when you finish the title.
Removing it yourself still works.
A kept title is restored if a copy lapses, including episodes you have already watched.
"Stop keeping" on a title you have finished lets it come off: a film the next time the list rules run (at most `WATCHLIST_SYNC_INTERVAL_SECS` later), and a show at the next episode check.
While you keep a title you have watched, it is under "Watched" on My watchlist, and its card says "Kept forever", or, while the library has no copy of it ready, "It stays because it is kept forever."

### Correcting what a copy is

A copy is one torrent in your debrid account.
An admin can say what a copy's files really are when DMM read them wrong.
Every copy has a page of its own, which only admins see: on a title's page, each line under "What the library holds" leads to it, and so does the card of an item DMM could not identify.
The page lists every file the debrid service holds for the copy, with its size and what DMM shows it as: a film, episodes of a show, a file beside a title, or nothing.
Under each film or episode file it says which sound and subtitle languages DMM read in it, such as "Sound: English, Russian. Subtitles: English.", or that DMM has not checked them yet.
A file whose sound is not in the language `AUDIO_LANGUAGE` asks for, or that lacks the subtitles `SUBTITLE_LANGUAGE` asks for, says so, and says that DMM replaces it when it finds a better release. When DMM will not look for one, the page says only what is wrong: with the upgrade engine off, for a title that is leaving or that only came along inside a torrent fetched for another title, and while the watchlists cannot be read.
Each video file has "Change", which searches TMDB for the film or show it really is, as you type, as Search does, and "Not a film or an episode"; each title the copy holds has both as well, for all its files at once.
A show chosen for one file asks for the season and the episode, filled in from the file's name, and a range when the file holds more than one episode.
Before anything changes, a screen says what the change does: what the files become, which titles come off or go on whose list, whether DMM fetches the old title again, and whose plays move.
"Change it" makes the change, and the copy's page then says what the file now is.
A corrected file says who corrected it, when, and what DMM showed it as before, with "Remove this correction", which confirms the same way and puts the file back to DMM's own reading.
While DMM is still checking a copy, or has not read its files yet, the page says so and offers no change.
If the library changed while the screen was open, or TMDB does not answer, nothing is changed and the page says why.
A copy whose every video file was said to be nothing shows in the library as "Set aside", and its card leads admins to its page.
A show's copy holding no episode TMDB lists puts none of its episodes in the library; on an admin's title page, its line under "What the library holds" says so and leads to its page, where you can correct it.

Anyone can correct a title on their own list once they have started it.
On the title's page, under "What the library holds", "This is not Skyfall?" leads to the same search and confirming screen, and a show's page also has "One episode is something else?", which lists the episodes they started, so that one episode can be corrected alone.
These screens never show the name of a file or a release.
When DMM cannot tell which file in the library they watched, it says so and leaves the change to an admin.

### Picking a release, and turning one away

An admin can see every release the search finds for a title and choose the one DMM fetches.
At the end of a title's page, "Show the releases" searches once and lists them best first; on a show's page, choose the season and episode first.
Each release says what it holds, its quality, its size and the language of its sound, whether the debrid service has it ready, and its points.
"How it scored" shows what its resolution, source, codec, picture, sound and channels earned, whether they come from the file itself because DMM read that release before, and why a release comes last when its points are not the reason: its name gives only other languages, or its file is under 50 MB.
Marks say which release the library holds, which one DMM would choose, which one an admin picked, which ones failed a check or were turned away, and which ones a correction moved to another title.
A release DMM would never fetch, such as a camera recording or one of a kind marked "Never", a resolution included, is greyed at the end of the list with the reason; one of a kind marked "Never" still shows its points.
When the search numbers a show's episodes differently from TMDB, the list says which number the search knows the episode by.

"Pick this release" asks DMM to fetch that release and swap it in for the copy the library holds.
The page answers at once, and the picked release's line under "What the library holds" says how far the pick has got: waiting to be fetched, being fetched, or being checked.
A pick of the copy the library already holds is checked where it is, so its line says it is being checked from the start.
A pick that passed says the same until DMM swaps it in.
DMM checks a picked release as it checks any other, and swaps it in only when it passes; after that, the upgrade engine never replaces it with one of the releases that ranked above it when you picked.
A better copy that is or comes into your account beside a pick is not deleted for it. Once a release turns up that could replace the pick, DMM fetches nothing but plays that better copy, and the pick ends, unless the copy is of a release that ranked above the pick when you picked.
If the pick fails, the title's page says why for seven days, and the library keeps the copy it had.
A release that only a kind marked "Never" keeps out can still be picked with "Pick anyway": DMM fetches it and replaces it once a release of kinds you allow turns up.
A release that holds several seasons cannot be picked.
Nothing can be picked for a title that is leaving, for one that is in the library only because it came inside a release fetched for another title, or for one nobody lists that the library does not hold as its own.
A pick of a title that starts leaving before DMM takes it up fails, and the page says nobody lists the title.
Picks made before setup is finished wait until it is.

"Never fetch this" turns a release away for every title it holds: DMM never fetches it again for any title, from a list, an upgrade or a move.
When the library holds that release, the page says what DMM does next, as it does after a copy is marked as bad.
The releases turned away for a title are listed at the end of its page, with who turned each away and when, and "Allow again" undoes it.
Members do not see any of this.

### Marking a copy as bad

When a copy in the library plays badly, such as the wrong language, poor picture or sound, or the wrong cut, an admin can mark it as bad from its page.
"Mark as bad" under the copy's facts marks the whole copy, and "Mark this episode as bad" beside an episode's file marks that episode alone, so the rest of a season pack stays as it is.
The form asks why, from five reasons, and says what DMM will do before anything is written.
DMM never fetches that release again: for anything it holds when the whole copy is marked, or for that episode when one file is.
It then fetches a replacement as it fetches anything missing, on the next run of the reconcile job for a film or of the episode monitor for an episode.
The marked copy keeps playing until a replacement passes DMM's checks, and is removed only once it fills nothing any more.
When the search finds nothing, the copy stays, and its page says "Nothing else was found."
Nothing is fetched for a title nobody lists, for a special, for an episode everyone who lists the show has watched, or before setup is finished, and the page says so.
After marking an episode, a link on the copy's page leads to that episode's releases on the show's page, where you can pick another one.
The mark is listed with the title's releases turned away, and "Allow again" there undoes it.
On an admin's title page the copy's line under "What the library holds" ends "marked as bad".
Members do not see any of this.

### Keeping a file whatever its languages

A file whose sound is not in your language set, or that lacks the subtitles you ask for, is one the daily pass replaces.
When you want it anyway, "Keep this file anyway" under the file on the copy's page keeps it, and "Keep this copy anyway" keeps every such file of the copy at once.
A confirming screen says what the keep does before anything is written.
DMM then no longer judges the file by its languages, no upgrade replaces it, and the library plays it for its film or episodes in place of another copy, once nothing is being played.
The copy still leaves the library when nobody lists its title, as any copy does.
The decision outlives the copy: a copy removed and added back is still kept.
"Stop keeping it" ends the decision, and DMM judges the file again by what it already read of it.
Marking the copy as bad, or "Never fetch this" on its release, ends every decision to keep a file of it, marking an episode ends the one for that file, and picking another release for an episode ends it for that episode alone.
A copy the debrid service no longer lists cannot be kept until it is back.
Members do not see any of this.

### Linking Jellyfin

With `JELLYFIN_URL`, `JELLYFIN_API_KEY` and `JELLYFIN_RCLONE_MOUNT_PATH` set, an admin can link a user to a Jellyfin account on the users page.
DMM then reads what that user has played and is partway through, and keeps it as its own record, which survives a title leaving the library.
The link reads the account's history at once, and the link is refused when Jellyfin cannot be read.
The history counts as the truth: a title on the user's list that it shows finished comes off at the link, and leaves the library after the removal delay if nobody else lists it.
An entry kept forever stays.
So does an entry made on purpose for a title the user had already finished, such as one kept at setup or added again in the UI to watch it again: it counts only what they watch after it was made.
Any other show on the list stays, and the next episode check decides whether it is finished.
The users page then says how many titles came off the list, and how many of them are in the library and now on no list, with the date their removal delay ends.
One Jellyfin account links to one user, and a user's name may not equal another user's Jellyfin user name.
Without Jellyfin DMM learns of no new plays, so nothing goes on a list by being watched, and nothing comes off by being finished except on the strength of watch history it already holds: what an earlier build's setup imported from a Trakt setup, or what it read from Jellyfin while Jellyfin was configured.
Lists still change when you add or remove a title, and when someone adds a title at the debrid service (see above).
Jellyfin's Webhook plugin makes DMM pick up a change at once, as the [Jellyfin Webhook Plugin](#jellyfin-webhook-plugin) section describes.

## Upgrading from an earlier v2 build

The first start of this version converts the database to schema version 10, which keeps one record per torrent with what each of its files is a copy of, and logs "Migrated the database from schema v9 to v10".
Before it changes anything, it saves a copy of the file beside it, named after the schema version the file had: `metadata.db.v9` for a v2 build with the web UI, which is `/data/metadata.db.v9` in the Docker volume.
The step converts the whole file or none of it. When it fails, DMM does not start, says so in its log, and leaves the file at schema version 9 as it was; the next start runs the step again.
When the copy cannot be written, for instance on a full disk, DMM does not start either and leaves the file as it was.
A copy saved by an earlier start is kept. When the file has changed since then, say because you went back to the earlier build for a while, the next start saves it again as `metadata.db.v9.1`, then `.v9.2`, so the copy with the highest number is the newest.
An earlier build refuses to start on the converted file, so the newest copy is the way back to it: stop DMM and move that copy into the file's place, rather than copy it. Nothing is lost by moving it, since a later start of this version saves the file again before it converts it.
DMM never deletes a copy. Delete them yourself once this version runs as you want and you will not go back.
Like the database, every copy holds the settings, with the tokens, keys and addresses.

## Upgrading from v1

Copy `metadata.db` before you upgrade, and keep the copy.
The first start of this version adds its tables to the file and stamps it with schema version 10, logging "The database had no schema version; it is now at schema v10", so the copy is the one record of the database as 1.x left it.
A 1.x file has no schema version, so DMM saves no copy of it itself.

A v1 database opens under this version, and the upgrade itself removes nothing.
DMM starts with no users and no lists, so the web UI shows setup.
Until an admin confirms setup, DMM removes nothing and fetches nothing: no list removals, no upgrade pass, no dedup removal, no same-hash duplicate deletion and no reaping of dead or stuck torrents.
A 1.x database holds no fetch in flight, so the two exceptions under [First-start setup](#first-start-setup) do not arise.
DMM still scans the account, identifies and mirrors what is there, and serves the library.
Some things change at the first start even so:

- `EPISODE_FILE_NAMES` did not exist in 1.x and defaults to `canonical`, so once nothing has been read for `UPGRADE_IDLE_SECS` after the start, the next scan renames every episode file and your media server sees new files. Set `EPISODE_FILE_NAMES=original` before you upgrade to keep the old names.
- 1.x deleted a second torrent entry for the same release at once. This version keeps it until setup is finished, and hides it from the library meanwhile.

Setup shows every title in the library, each suggested for the admin's list when nobody has started it, for a user's list when that user started it and has not finished it, and otherwise for the lists of the users who finished it.
A title leaves only when you set it to no list, in the table or by leaving it ticked on the finished titles screen, which ticks every title it offers, and it then leaves 7 days after you confirm.
Confirming wakes the reconcile job and the episode monitor at once.
The upgrade engine's first pass comes at its next scheduled run, up to `UPGRADE_INTERVAL_SECS` (a day by default) after you confirm, or about five minutes after DMM next starts.
On a first deployment over an existing library, read [Auto-upgrades & consolidation](#auto-upgrades--consolidation) before that pass.

### Settings move into the database

Version 1, and the v2 builds before this one, read every setting from the environment at every start.
This version reads only `DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS`, `RESET_PASSWORD_USER` and `RESET_PASSWORD` that way.

- The first start of this version copies the values of the other settings from the environment into the database, so DMM keeps the settings it ran with. Apart from the default below, nothing changes until an admin changes a setting on the Settings page.
- After that start, a value changed in `.env` or the environment is ignored, and each start logs a warning that names the variable. Change the setting on the Settings page instead; you can then remove the variable from `.env`.
- Removing duplicates (`DEDUP_REMOVE_DUPLICATES`) is on by default now. Version 1 had no duplicate-dedup pass, and the v2 builds before this one defaulted the setting to `false`, a dry run that only logs. A deployment that never set the variable, or set it empty, which includes every one that runs the shipped `compose.yml` unchanged, has `true` stored at the first start of this version. A value that is set but is none of the boolean words (`dry-run`, say, or a typo such as `flase`) is stored as `false`, as the earlier builds read it, with a warning in the log.
  - A deployment whose setup is already finished (a v2 build with the web UI) starts removing redundant copies at the first scan that finds the library idle, no sooner than `UPGRADE_IDLE_SECS` after that start: 300 seconds, five minutes, unless it is set otherwise. To keep the dry run, set `DEDUP_REMOVE_DUPLICATES=false` in `.env` or the environment before the first start of this version. Turning off "Remove duplicates" on the Settings page afterwards stops further removals, and brings back nothing already removed.
  - A database whose setup is not finished, such as one from version 1 or from a Trakt setup, removes no duplicate until setup is confirmed, so turning off "Remove duplicates" on setup's settings step is enough.
- From that start on, `metadata.db` holds the provider token, the TMDB and Jellyfin keys, the release search address, which can hold the provider token, and the proxy address, which can hold a user name and password. A copy of the file made afterwards carries them all.

## Upgrading from a Trakt setup

An earlier v2 build synced users' Trakt watchlists and removed titles by Trakt's watch history.
That integration is gone, and DMM never contacts Trakt.

Before it changes anything, the first start of this version saves a copy of `metadata.db` beside it as `metadata.db.v<N>`, where N is the schema version your build had (`metadata.db.v8` for one from 11 July 2026 on), as [Upgrading from an earlier v2 build](#upgrading-from-an-earlier-v2-build) describes.
It then stamps the file with schema version 10 and logs "Migrated the database from schema v8 to v10" (or from the version your build had).
A build that used Trakt then can't use the file: one from 11 July 2026 on (late schema v7, and v8) refuses to start on it, and an earlier one (schema v3 to early v7) takes it for a corrupt file, moves it to `metadata.db.corrupt` and starts with an empty database.
The newest copy is the only way back to that build, so keep it.

Your database may still hold the Trakt names that build stored, with their tokens, lists and watched episodes.
This version does not read them: the first start deletes them from the file, and the copy keeps them.
Setup has no step for them: the library step's table decides who lists each title the library holds, and a title on a Trakt list that the library does not hold is not listed at all.
Add such a title on the search page once setup is finished.
What a user has watched comes from Jellyfin alone, for the users you link to a Jellyfin account.
A setup you began under an earlier version that stopped at its Trakt step resumes at the library step.

If an earlier v2 build already finished setup and carried a Trakt list over, the entries it made now say they were "added when DMM was set up", where they said "added from Trakt" before.

Until an admin confirms setup, no title is fetched, and nothing is removed apart from the two exceptions under [First-start setup](#first-start-setup), which a database from that build can hold.
The removal rules change with the confirmation: a title now leaves when it is on no list, a copy you added yourself is removed with its title like any other copy, and the rules that finished and abandoned titles by Trakt's watch history are gone.
As in [Upgrading from v1](#upgrading-from-v1), the upgrade engine's first pass after you confirm comes at its next scheduled run, up to `UPGRADE_INTERVAL_SECS` later, or about five minutes after DMM next starts.
The settings move into the database at the first start as they do for a v1 deployment (see [Settings move into the database](#settings-move-into-the-database)).
`DEDUP_REMOVE_DUPLICATES`, which the Trakt build defaulted to `false`, now defaults to `true`; setup is not finished on a database from that build, so turning off "Remove duplicates" on setup's settings step keeps the dry run.

The retired settings are `TRAKT_CLIENT_ID`, `TRAKT_CLIENT_SECRET`, `TRAKT_SYNC_INTERVAL_SECS`, `TRAKT_EPISODE_CHECK_INTERVAL_SECS`, `TRAKT_CATCHUP_LOOKBACK`, `TRAKT_ENROL_ALLOWED_HOSTS` and `REMOVE_FINISHED_SHOWS`.
A retired setting is ignored.
When the variable reaches DMM, start-up logs a warning that names it.
Under the shipped `compose.yml` the variable never reaches DMM, because the file no longer passes it, so the warning does not appear.
`WATCHLIST_SYNC_INTERVAL_SECS` and `EPISODE_CHECK_INTERVAL_SECS` take the place of the two Trakt intervals, and `UI_ALLOWED_HOSTS` that of `TRAKT_ENROL_ALLOWED_HOSTS`.
`TRAKT_CLIENT_ID`, `TRAKT_CLIENT_SECRET` and `TRAKT_CATCHUP_LOOKBACK` have no replacement.

`REMOVE_FINISHED_SHOWS` was a safety switch: left at its default, a finished show was only logged as one DMM would remove, and nothing was removed.
Now a finished title comes off its user's list and leaves the library `REMOVAL_DELAY_SECS` after it left its last list.
"Keep forever" keeps a title on its list when it is finished.
`REMOVAL_DELAY_SECS` has no upper limit, so a very large value, such as `3153600000` (about a hundred years), in effect stops the lists from removing anything.

## Acquisition

The acquisition engine lets DMM find and add content to your debrid account automatically, using Torrentio as a scraper. It is driven by the library reconciler — there is no manual trigger.

### How Acquisition Works

Acquisition uses an **optimistic-add** model: the engine adds the best candidate and records it `Pending` immediately, then resolves it asynchronously so slow-to-seed torrents are not judged prematurely.

1. **Scrape**: Given an IMDB id and media type, `TorrentioScraper` queries a Stremio-compatible addon (default: Torrentio, URL auto-built from your provider token; override with `SCRAPER_ADDON_URL`) for candidate torrents. The IMDB id comes from the id stored with the title, from TMDB's external ids, or, when TMDB has none, from Cinemeta's catalogue, searched by the title's name: DMM takes the id of the first of three results whose record names the title's TMDB id, stores it with the title and searches by it in the same run (a new show first waits for its episode numbers to be read). A title with no IMDB id anywhere can't be scraped (Torrentio is IMDB-keyed): DMM marks it, shows it as "Cannot be fetched", and asks TMDB and Cinemeta again a day later, then weekly, spending none of a run's searches on it in between.
2. **Score and rank**: Candidates are parsed for resolution, codec, HDR, file size, seeder count, and cached status. A release of a kind marked "Never", such as a resolution you don't want, is excluded. The rest are ranked by these, in this order: a cached release before one that is not, a name in a wanted language before one that tags only others, more **points** before fewer (see [How DMM compares releases and copies](#how-dmm-compares-releases-and-copies)), and a tagged source before an untagged one. Between releases equal in all of that, a container DMM can check, a larger size and more seeders decide. A release DMM has read before is ranked by its file and not by its name. One whose file is under 50 MB comes last with those in other languages and never replaces a copy, since a file that small is a sample or a fake. Uncached zero-seeder releases are hard-filtered (undownloadable), and so are cam, telesync and screener releases. When a name has a year, episode code or `Season N`, a bare marker such as `Cam` or `TS` counts only after it, and after an episode code only from the resolution/source tags on (or inside brackets), or, on a file line with no such tags, only as a lone tag right after the code (`S01E01.CAM.mkv`, but not an episode title such as `S01E05 - Cam Girl.mkv`), so a title word like *Body Cam*, or an episode title like *Hidden Cam*, doesn't exclude every release of that title. A release whose name or Torrentio flags (e.g. `Rus`, `ITA`, `VFF`, 🇷🇺) tag only audio languages other than the required `AUDIO_LANGUAGE` (for `original`: any of the title's TMDB original/spoken languages) comes after every other release that is as ready — it is not excluded, since a flag can also name a subtitle language; the file probe is the real check. Subtitle-only markers (`VOSTFR`, `Multi Subs`) never count as an audio language, and neither does a language written next to a subtitle marker (`[ENG SUB]`, `Eng.Subs`, `SUB.ITA`). A title that itself contains a language word (*The Italian Job*, *The Danish Girl*) is tagged with it on every release — a known limitation, shared by all of that title's releases.
3. **Optimistic add**: The top non-blacklisted candidate is added to your debrid account by hash, recorded as `Pending`, and control returns immediately — no synchronous wait. Nothing is fetched for a title the library already holds, even when its copy sits in a torrent DMM fetched for another title or one you added yourself. The engine reads the provider listing first and skips a candidate whose torrent is already in your account, whatever it holds, or that the library records for another title, instead of adding it again; if the listing can't be read, or comes back empty while torrents were known and the scan has not yet accepted the account as empty (see the Scan Task under [Background Tasks](#background-tasks)), nothing is added this time. For a film, a release that holds several films is used only when no single-film release is left, because every one is past the ranking's limits or was rejected. DMM tells such a release from Torrentio's result, which then names the film's own file inside a bigger torrent, or from the torrent's file list once it is added: one found that way while single-film releases are still untried is deleted from your account again and kept for last, without being blacklisted. A release of several films with no file named after the film is never used for it. When one is used, Real-Debrid keeps only the film's own file, and TorBox keeps every file, so the other films come along.
4. **Asynchronous resolve** (`observe`, runs every scan tick): once the torrent's files appear, a film's release whose file list only now shows several films is judged as in step 3 (while a single-film release is untried it is deleted again and kept for last, without being blacklisted), and the file to check is picked. For a film that is the film's own file, which in a release of several films is the one named after it, and the library then serves that file. For a show it is the file supplying the requested episode: the first selected video carrying the episode's code, else a file with no code that names the episode by an episode word (`E09`, `Episode 9`), as a part of a total (`Doc.2of4.mkv`, `Part 2 of 4`; a spaced `1 of 2` without `Part`, as in `Finale (1 of 2)`, is read as part of the title) or by a trailing number (the anime form `[Group] Show - 12 (1080p)`). In a single-file release such a file counts in the season its name or folder gives, season 1 by default. In a multi-file pack it counts only under a season its folder (`Season 04/E09 - Title.mkv`) or its name (`[Group] Show S2 - 05.mkv`) names (not a season range such as `Show (Season 1-2)` or `Show.S01-S03`), or, for parts of a total, in season 1 when nothing names a season and every code-less file in the pack is a different part of the same total, and the pack is then recorded as supplying every episode its files name. If another file in the pack names the same episode as a file with no code, none of the pack's code-less files count. A multi-file pack named only by absolute numbers with no season, or an absolute number past season 1, therefore matches no episode, so the release is rejected once `ACQUIRE_DEAD_TIMEOUT_SECS` has passed since the add, even while it is still downloading, and the next candidate is tried. Once the torrent has finished downloading (at once for cached content), the deferred gates run: strict title validation (the file name must identify to the requested TMDB id and media type. A file name that carries no title, such as `Season 04/E09 - Title.mkv` or `S01E05.mkv`, is identified by its nearest folder that names one, else the torrent name. For a show the file must also name the requested episode. Two mismatches in a row get the release blacklisted, and when TMDB can't be reached the release just stays `Pending` and is checked again on a later tick) → file probe (the first 4 MB is checked for required audio/subtitle languages — a non-faststart MP4, whose track index (`moov`) sits at the end of the file, is read at that index's exact offset, and an MKV whose track list lies past the first 4 MB (behind large attachments, for example) gets one larger read of up to 8 MB; corrupt/wrong-language probes are blacklisted). While the torrent is still downloading, apart from these file checks and the dead-timeout reaps of step 5, only the check for a stuck torrent (step 6) runs. On pass — marked `Verified`, `provides` (which episodes the hash covers) and a quality snapshot are recorded, and the `selection` entry is written. A release whose tracks can't be read at all (e.g. an `.avi`, or a file carrying no track metadata) is still accepted when nothing better was found, but recorded as *unchecked* so the upgrade pass replaces it with a checked copy when one exists. The exception is an unreadable release whose torrent or file name tags only audio languages the title doesn't have (a `Rus` dub of an English-language show): it is blacklisted like a probed wrong-language release and the next candidate is tried. A language word that is part of the title itself (`Russian Doll`) doesn't count as a tag. On fail (corrupt/wrong-language) — hash is blacklisted and the next candidate is tried. If the probe can't even fetch (the CDN is momentarily unavailable, returning a *transient* result), the release stays `Pending` and is re-probed — every tick for a short burst, then hourly — but is **never accepted unverified**, so a wrong-language release can't slip in unchecked; if a re-probe still can't fetch it after 24 h (and it has been deferred for at least 2 of them), it is treated as broken and replaced, and never without that fresh failed probe. A deferred probe also drops the cached CDN URL, so the next attempt resolves a fresh one.
5. **Dead-torrent reaping**: if a `Pending` torrent remains unresolved beyond `ACQUIRE_DEAD_TIMEOUT_SECS` (default 600 s), `observe` reaps it, blacklists the hash, and re-scrapes for the next-best candidate. A torrent Real-Debrid reports in a terminal error state (`magnet_error`, `dead`, `error` or `virus`) is reaped the same way even after it was verified, as long as something of it can be searched for again: when DMM searches again at once for the film or episode it checked the torrent for, that title has an IMDB id; when it searches for nothing at once (a torrent you added yourself and DMM has finished checking), any title the torrent holds has one. A torrent whose files turned out to hold other titles only, and not the one it was fetched for, is always reaped. TorBox has no such state, so there a torrent that never resolves is reaped by the dead timeout while it is `Pending`, and one that stops arriving by the stall timeout of step 6, checked or not. A dead torrent found in your account (one you added yourself) was fetched for no title, so it is deleted and its hash blacklisted with nothing added in its place at once. When a dead torrent held titles DMM does not re-scrape for at once (every title of one you added yourself, and the other films of a release of several films), DMM wakes the reconcile job and the episode monitor, which fetch the ones on someone's list, so a show's episodes come back only while a user's list wants the show. DMM records the title of a torrent you added yourself with no TMDB language information until the daily upgrade pass fills it in, and a copy DMM fetches to replace such a torrent keeps that record of the title. So with `AUDIO_LANGUAGE=original` the engine looks up the title's original and spoken languages on TMDB before it replaces such a copy; the replacement is ranked and probed against them and keeps them. If that lookup fails and the replacement's probe has no language to check, the replacement is recorded as *unchecked*, so the upgrade pass replaces it with a checked copy. A rejected or dead torrent is deleted under every entry your account lists for it, and its hash is blacklisted only once every delete has succeeded. If a delete fails, the record is kept and the delete is retried on a later scan before anything is added in its place.
6. **Stuck torrents**: a torrent DMM holds a record of that has not finished is replaced once nothing of it has arrived at the debrid service for `STALL_TIMEOUT_SECS` (24 hours by default). `observe` deletes it, blacklists the hash and fetches the next unblacklisted candidate, as for a dead torrent and with the same exceptions: until first-start setup is finished a checked copy stays, a torrent nothing of which could be searched for again stays, and nothing is fetched for a title that is leaving the library. This holds whether DMM fetched the torrent or you added it yourself, and whether or not DMM had checked it. A torrent counts as arriving while more of it arrives from one scan to the next, or while the debrid service reports a download speed above 0, whatever it says of seeders, and such a torrent is left alone however slowly it comes in. A torrent you paused at TorBox (its status begins with "paused") is never stuck. DMM stores when a torrent stopped arriving, with the torrent's id at the debrid service, so a restart does not start the time again; the same release removed and added again, or one that shows less arrived than before, starts it afresh. A torrent DMM holds no record of is never touched, however long it is stuck. A finished torrent whose files TorBox says it has lost is replaced after the same time, once TorBox also refuses a link to it.
7. **Outcome**: `Acquired` (a candidate is already owned and present, so nothing is added; it may still be resolving), `Pending` (a candidate was added and `observe` resolves it), `NoAcceptableRelease` (no non-blacklisted candidate that the filters let through could be added), `TemporarilyUnavailable` (the scraper or the provider listing is unreachable; retry later), or `ProviderBusy` (TorBox queued the add at the account's active-download limit, or throttling outlasted the retries; the reconcile or episode check adds nothing more until its next run).

Blacklist entries expire after 30 days, after which a rejected release may be tried again. The blacklist covers the release itself, whoever adds it: if you add a blacklisted release back to your account yourself, the library shows it, but it isn't recorded as owned until the entry expires. Until then it isn't upgraded or deduplicated, and a wanted title or episode it holds is acquired again in another release.

### What triggers acquisition

Acquisition is triggered by the users' lists. The reconcile job (every `WATCHLIST_SYNC_INTERVAL_SECS`) acquires the missing films on them and removes titles nobody lists once their delay is over. Every show episode comes from the episode monitor, so show acquisition follows `EPISODE_CHECK_INTERVAL_SECS` (hourly by default). Outside the lists, DMM acquires in two cases. When Real-Debrid reports a torrent DMM acquired or upgraded dead (step 5), or nothing more of such a torrent arrives for `STALL_TIMEOUT_SECS` (step 6), it re-acquires the film or episode the torrent was fetched for; when the torrent's files turned out to hold other titles only, the reconcile job and the episode monitor fetch that title instead. For a season pack the upgrade engine consolidated, that is the pack's first episode only, and the season's other episodes stay missing until the episode monitor fills them. A reap also wakes the reconcile job and the episode monitor for any other title the dead or stuck torrent held, and they fetch only what a list holds. The other case is the upgrade engine adding a better copy of something you own. (An earlier development build had a temporary `--acquire` command-line trigger; it has been removed.)

### How DMM compares releases and copies

DMM gives points to the resolution, the source, the codec, the picture, the sound and the channels of a release or a copy, and the sum says which of two is better. It fetches, serves, replaces and removes copies by it.
An admin sets the points on the Settings page, under "Points". A new database starts with these:

| Kind | Points |
|---|---|
| 2160p, 1440p, 1080p, 720p, 576p, 480p and lower | 2,160, 1,440, 1,080, 720, 576, 480 |
| Remux, BluRay, WEB, HDTV | 80, 60, 30, 10 |
| HEVC | 15, or 0 with `PREFER_HEVC=false` |
| Every other codec | 0 |
| SDR | 0 |
| HDR10, HDR10+, HLG, Dolby Vision | 0, or 4 with `PREFER_HDR=true` |
| TrueHD Atmos, DD+ Atmos, DTS:X, TrueHD, DTS-HD MA, FLAC or PCM, DD+, DTS, DD, AAC, another sound format | 0 |
| 7.1 or more, 5.1, stereo, mono | 0 |

With these a higher resolution always wins, then a better source, and HEVC and HDR decide between copies that are otherwise alike.

- One copy replaces another when it has at least 20 more points, so HEVC or HDR alone replaces nothing. The Settings page sets that number too.
- "Never" beside a kind keeps DMM from fetching it. A copy you already have of such a kind is replaced by any allowed release, whatever its points, and stays until there is one. That goes for a release you picked yourself with "Pick anyway" too. A title with no other release stays without a copy until one appears.
- 2160p and 1440p start on "Never" in a new database, or every resolution above `MAX_RESOLUTION` where you set that. There is no other highest resolution. To have DMM fetch 2160p, take it off "Never".
- When you upgrade from a version that had a highest resolution as a setting, the first start puts every resolution above it on "Never". DMM fetches what it fetched before, and a day later it starts to replace the copies you have above it, and deletes one that has an allowed copy beside it. To keep them, take their resolution off "Never" within that day; DMM then fetches it as well.
- What a name leaves out counts as the lowest of its row, except that a picture it doesn't mention counts as SDR. A name without a resolution or a source gets the fewest points of every other row.
- A search result is judged by its name. Once DMM has read the file of a release or a copy, the resolution, the codec, the picture, the sound and the channels come from the file, so a 2160p file named 1080p counts as 2160p. The first start of the version that brought this counts as a change of the points, so for a day no copy is replaced or removed as a duplicate. A file that doesn't state one of them keeps what its name says for it. The copy's page shows an admin what each file counts as and its points, and says which of them only its name gave, which of several sound tracks counts, and that the sound is not read yet where that is so.
- One sound track counts for a file: of those in a language you want (`AUDIO_LANGUAGE`), the one with the most points for its format and its channels together. In a file with none, that is one of the tracks that state no language, or else of all. A Russian TrueHD track says nothing for a film you want in English. A file is ruled out for its sound only when each of the wanted tracks is of a kind on "Never".
- A commentary counts as no sound of the film: a dub with an English commentary has the wrong sound where you want English, and the commentary has no points. DMM knows one by the mark in an MKV or by the word "commentary" in the track's name, and the copy's page calls it "English (commentary)". An MKV with two or more sound tracks that an earlier version read is read once more for this, after everything else DMM still has to read, and counts as it did until then.
- DMM reads from the sound of an MKV whether its DD+ is Atmos, whatever its name says. Files seldom say that TrueHD is Atmos, or that DTS is DTS:X or DTS-HD MA, so DMM takes those from the name, for a track whose basic format fits.
- An HEVC file is SDR when neither it nor its video says anything else, even if its name says HDR. A name that says Dolby Vision or HLG still counts, unless the file says otherwise. HEVC files of which an earlier version found no picture are read once more for this, and count as they did until then.
- MKVs with DD+ that an earlier version read are read once more for Atmos. If you give DD+ and DD+ Atmos different points, or put one of them on "Never", no such file is replaced or removed for its points before that.
- An MKV or MP4 file DMM still has to read is not replaced or removed for its points, and no other copy is for it. That goes for a file read by a version that didn't read the sound, too, once you give two kinds of sound or channels different points or put one on "Never". DMM reads a few files at a time, so after an upgrade from a version without points most copies wait until it has been through the library. The first start after such an upgrade counts as a change of the points, so for its first day no copy is replaced or removed as a duplicate.
- Before you go back to a version without points, turn off "Remove duplicates" and set the upgrade interval to 0, both on the Settings page. That version compares copies by its own rules and starts deleting by them as soon as nothing is being played, and coming forward again brings none of those copies back. Its setting `ALLOW_RESOLUTION_DOWNGRADE` is then off, whatever it was before you came to this version.
- A version that has points but none for the sound and the channels ignores those you set, and compares copies by the other four. This version takes them back when you return to it, and that counts as a change of the points.
- The languages of a file, a file you keep, a release you picked and one you turned away all count before the points.

The languages are settings of their own.

A kind can have from -10,000 to 10,000 points. When a change reaches copies in the library, or lets other releases beat them, the page first says what it does: how many copies are of a kind you rule out and how many of those DMM may replace, how many lose or gain points, how many titles will be played from another copy and how many duplicates will be deleted. The last two include what an earlier change is still waiting to do. For files DMM hasn't read yet it says how much more can happen once it has. It can't say how many copies the daily pass replaces, since that depends on the releases each search finds. A saved change counts at once for what DMM fetches. The copies in the library stay as they are for a day, so you can put a mistyped number back.

### Shows numbered differently

Torrentio and release names number episodes as IMDb does, and the library numbers them as TMDB does. For most shows the two agree. For some they do not: Netflix's Money Heist has five parts at IMDb and three seasons at TMDB, so IMDb's S05E01 is TMDB's S03E01. DMM reads each show's episode list from Cinemeta and TMDB, searches by IMDb's numbers and files each episode under TMDB's.

When a show's numbering changes, the reconcile job first moves the show's copies already in the library to the episodes the new numbering gives, then starts searching by it. It waits while a copy of the show is still being checked or a pick of it is open, and moves nothing while one of the show's torrents has been read in the last `UPGRADE_IDLE_SECS`; watching something else doesn't hold it back. A show that has waited a day says so once in the log. Until then the show's missing episodes are not searched for. Nothing is deleted. An episode whose copy moved away is fetched again. A copy whose file names give only episodes TMDB doesn't list (Netflix's cut of Money Heist's first two parts, for example) stays in your account with no episode, and goes when the show leaves the library.

## Auto-upgrades & consolidation

The upgrade engine runs a quality-improvement pass over your library **once a day by default** (controlled by `UPGRADE_INTERVAL_SECS`, default 86 400 s). It is on by default for every owned title, including copies that were already in your account; set `UPGRADE_INTERVAL_SECS=0` to disable it entirely. Only copies still in your debrid account are upgraded. A title whose torrents have all left the account (deleted by you, or lapsed) isn't re-scraped, and a copy that has left is never added back, even one you delete while the pass is running: just before a swap replaces anything, the pass checks the account again and drops the staged release if every copy it would replace is gone. If the account listing fails or comes back empty while titles are known, the pass skips that run.

The engine works from DMM's own identification of each torrent, and nothing re-identifies a torrent once it has been matched. A torrent the library shows under the wrong title is therefore upgraded and pruned as that title: when a better cached release of the title it was mistaken for exists, that release is added and the torrent is deleted from your debrid account. The engine does nothing until first-start setup is finished. A pass runs about five minutes after every start (once the `UPGRADE_IDLE_SECS` grace is over) and then every `UPGRADE_INTERVAL_SECS`, so the first one after you confirm setup comes at the next of those runs, up to a day later by default, or sooner if DMM restarts. That can be before you have looked at the library. On a first deployment over an existing library, start with `UPGRADE_INTERVAL_SECS=0` and `DEDUP_REMOVE_DUPLICATES=false` (in `.env` before the first start, or on setup's settings step), check the `Movies/` and `Shows/` folders (and the titles in their `.nfo` files) for wrong matches, and delete those torrents from your debrid account before you turn the upgrade engine on. A re-added copy of the same torrent is usually matched the same way, so add a different release of the title instead.

Each pass covers every owned title (`UPGRADE_BUDGET_PER_TICK` can cap it), with these exceptions:

- A title DMM is still settling waits. While one particular copy of it (the first by infohash) is still downloading or being checked, the whole title is skipped, so a show with one pending episode gets no upgrades until that episode settles.
- A title with nothing left in your account is skipped (see above) and takes no place under the cap.
- A title with a copy being streamed is skipped for that pass and tried again on the next (see the end of this section).
- A title that is in your library only because it came along in a release DMM fetched for another title, such as the other films of a set, isn't upgraded while nobody lists it.
- With `AUDIO_LANGUAGE=original`, a title with no language on record is left alone until TMDB supplies one (see *Quality upgrades* below).

One pass replaces at most 20 copies, whatever the reason, and adds at most 60 releases to try for them. At most 20 of those 60 are releases that failed for the same title in the last 30 days, so titles whose releases keep failing don't hold back the others. A season pack counts as one, a release you pick yourself doesn't count, and the next pass starts with the titles that are left. After a changed setting, or for a library DMM reads for the first time, the replacements are therefore spread over several days.

Titles holding a copy with the wrong sound that is still in your account are visited first, then those holding a copy of a kind marked "Never", then those holding a copy of unknown or unchecked quality (see below). Under a cap these titles get half of it (rounded down) and the rest goes to the least recently checked titles, so attention titles that never find a better copy can't crowd out the others.

- **The best copy you already have is the one served:** when your account holds more than one copy of an episode or film and the library is showing a worse one, it switches to the better copy (the one with more points; between equal ones a copy whose tracks could be checked beats one that couldn't) on the next scan, once DMM has read both files and nothing is playing — e.g. REMUX seasons you add yourself replace the BluRay pack's files for those seasons, while the pack keeps serving the seasons only it has. This doesn't wait for the daily pass, deletes nothing, and never switches between copies of equal quality. Copies are compared on the file each would serve, using the quality its file name tags, or the nearest folder's when the file name tags none: a pack whose best files are 1080p BluRay doesn't take the slot when its file for this episode is a 480p `.avi` or sits in a `Season 5 [480p DVDRip]` folder. A file whose name shows a standard-definition source but no resolution counts as standard definition: a DVD rip (`show.s05e01.dvdrip.xvid-grp.avi`) or a PDTV, SDTV, DSR, TV or VHS rip, which also count as the lowest source, and an `HDTV.XviD`-style scene release (`show.s01e01.hdtv.xvid-lol.avi`). A folder named only with the word Web (`Web of Lies/`) isn't read as a WEB source. A film's copy inside a torrent holding several titles is switched to, or away from, like any other copy, compared on the film's own file. It never switches to a copy whose torrent name, file name or folders tag only audio languages other than the title's required one (`AUDIO_LANGUAGE`, resolved per title as for acquisition), the same check the upgrade engine applies before adopting a release. A copy whose sound tracks DMM has read and found in the wrong language comes last: the library switches from it to any other copy, a lower resolution too, and never switches to it unless you turned away the copy being played. For a day after you change a language setting, or after the points change, it switches nothing. It applies to titles and episodes DMM has already chosen a copy for (ones it acquired or upgraded), and to an episode two or more copies in your account hold: one with no chosen copy is given the best of them, so it isn't listed once per copy. A pack given episodes this way is then a pack the library plays from, so the upgrade pass may split it into better single-episode releases like any other. A film that exists only as copies found in your account is played from the copy with more points too, once DMM has read both files. Until then, and between equal copies, it is played from the streamable torrent that holds the most of it: a torrent holding several titles counts with the size of the film's file, and a torrent holding only this film with its whole size. An episode only one such copy holds shows that copy's file, and when that copy holds the episode twice and both files would get the same name, the one with more points, once DMM has read both and nothing is playing. A release you picked is treated the same way: the better of its two files is played. A file less than a quarter as large as the other one, such as a clip about the episode, is never chosen unless you keep it or placed it on the episode yourself. For a file of several episodes, what counts is its size divided by their number. To keep it from undoing the upgrade engine, a checked copy is switched to an unchecked one only for a resolution with more points. (Jellyfin sees the switched episodes as new files.)
- **Quality upgrades (films, and shows per-episode):** re-scrapes the title (or, for a show, each owned episode individually) with Torrentio and checks whether a meaningfully-better **cached** release exists, trying ranked candidates in order until one is usable (so a structurally-unusable top candidate — e.g. a mislabeled pack — doesn't block the upgrade). "Meaningfully-better" means at least 20 more points (see [How DMM compares releases and copies](#how-dmm-compares-releases-and-copies)). That is a higher resolution, or a better source at the same resolution and codec (e.g. WEB→BluRay/REMUX). With the points DMM starts with, HEVC alone never replaces a copy, and a better source is **not** chased if it would cost resolution. A copy is not replaced before DMM has read its file, which is when its codec and picture are known for certain. A release whose name or Torrentio flags tag only other audio languages than `AUDIO_LANGUAGE` (for `original`: the title's TMDB original/spoken languages — e.g. `Rus` or 🇷🇺 on an English-original show) never replaces a copy. Once a release has been added and read, it is judged again by its file: one worth less than its name said is deleted, and is not tried again for its name. A staged candidate goes through the same file probe as acquisition, with the same audio rule — but an upgrade only adopts a release whose tracks the probe could actually **check**: a candidate whose tracks can't be read is dropped (not blacklisted), and one whose reported file is a container the probe can't read (e.g. `.avi`) isn't even staged, so an upgrade never swaps a checked copy for an unchecked one. Conversely, an owned copy recorded as *unchecked* (accepted without a track check, or found in your account as a non-MKV/MP4 file) is replaced by a checked cached release of the **same or better** quality, with as many points or more. **Unknown quality counts as the lowest quality:** a copy whose resolution or source isn't known (e.g. `The Matrix (1999).mkv`, `Show.S01E01.1080p.mkv`; the size of the image, once DMM has read the file, stands in for a missing resolution) is replaced by any cached release of **known** quality and of kinds you allow that has as many points, passes the probe and isn't tagged only with other audio languages (the best-ranked one is tried first). With the points DMM starts with, that is never a lower resolution than the copy's name does show, so `Show.S01E01.1080p.mkv` is only replaced by a 1080p-or-better release — and is never "replaced" by another unknown one; once replaced, the new copy's quality is known, so the next run leaves it alone. A copy whose file name shows a resolution counts as one of that resolution, whatever else its name leaves out. (Quality is read from the file name, with anything it leaves out filled from the torrent name — `Show (S02) (1080p) (WebDL)` holding `S02E01.mkv` counts as 1080p WEB. Copies found in your account by an older version, recorded without a quality, have it worked out once this way. So does a copy found in your account whose resolution or source an older version couldn't read from an underscore-separated name, such as `Movie_2019_2160p_UHD_BluRay`: it is re-read once and corrected.) When upgrading from an older version, the database migration flags once the copies the engine acquired and serves from a non-MKV/MP4 file; copies found in your account that an older version had already recorded are **not** flagged retroactively — only ones found from this version on. A title owned from before the `original` = original-plus-spoken-languages rule, or found already in your debrid account, has its TMDB languages fetched once — at the start of the first upgrade pass, before any file is judged or probed, for every owned copy and episode of the title (a copy found in your account also gets its TMDB original language, which it never had). If TMDB is temporarily unreachable the title is skipped until the next upgrade run rather than checked against the original language alone; if TMDB refuses the lookup outright (e.g. the title no longer exists there), the languages already on record are used, and with `AUDIO_LANGUAGE=original` a title with none on record (a copy found in your account) is left alone until TMDB answers, since nothing could check a replacement's audio. A rejected `TMDB_API_KEY` counts as TMDB being unreachable. When a better release is found it is staged (added to the debrid account — a release whose torrent is already in your account, e.g. under another title or added by hand, is never staged, so the upgrade pass can't delete it when it rejects it) and the VFS `selection` for the title (or episode) is swapped, but only while nothing has read the copies the swap changes for `UPGRADE_IDLE_SECS` (default 5 minutes), re-checked immediately before the swap so staging latency can't catch a stream that started meanwhile. If TorBox says a torrent the pass has just staged doesn't exist (a 404, which it sometimes answers right after the add), the pass looks again after 1, 2, 4 and 8 seconds before giving that candidate up. The superseded torrent is then pruned. For a film that means every other copy of it, so an adopted upgrade leaves one copy of a film whatever `DEDUP_REMOVE_DUPLICATES` says (set `UPGRADE_INTERVAL_SECS=0` to keep several, such as a dub next to the original; the library shows only one copy of a film either way). Where the replaced copy is one you picked, a better copy beside it stays. Three kinds of torrent stay, and only the film's slot moves to the new copy: one that holds several titles while another title in it is still wanted and has no copy as good elsewhere, one you added yourself that holds a video file DMM could not place, and one you added yourself that DMM could not split into its films (see "In a set DMM could not split" above). When such a torrent would stay with a copy the duplicate cleanup ranks at least as high as the new release, the release is not added at all: the cleanup would delete the new copy, and the next run would add it again. A film inside a release of several films is upgraded like any other, judged on its own file, but an upgrade never adds a release of several films: one found to hold several after it was added is deleted again, without being blacklisted. The replacement takes over the standing of the copy it replaced. A copy DMM is still downloading or checking is left alone until it settles. A show's owned singleton episodes are re-scored before that season's pack handling runs, so an episode upgraded this tick can still be folded into a pack later the same tick. A single episode is compared against the better of its own quality and the copy that episode currently plays from (e.g. a better season pack you also have), so an upgrade never moves an episode off a better pack. For an episode, a better release can be a single-file one named only by its absolute number (`[Group] Show - 05 (1080p WEB)`), which acquisition also accepts.
- **Copies with the wrong sound (films and single episodes):** when DMM has read the sound tracks of a file and none is in a language you want (`AUDIO_LANGUAGE`), the daily pass replaces the file with the best cached release of kinds you allow that passes its check. If you hold no other copy of the film or episode, a lower resolution will do: a 1080p film in Russian gives way to a 720p release in English. A copy of a resolution on "Never" is replaced this way too. In a pack, each file with the wrong sound is replaced by a single-episode release, and the pack stays while you still need another file in it. A file that has the right sound but lacks the subtitles you ask for (`SUBTITLE_LANGUAGE`) is replaced only by a release that has them, with as many points and no worse a source, or by any allowed release that has them when the file is of a kind marked "Never". When nothing suitable is found for a file with the wrong sound, one of a kind marked "Never", or one DMM read and found without the subtitles, DMM looks again after a week. A release that can't be checked on three passes, because the debrid service fails or gives no answer about it, is skipped for that title for a week, and the next one is tried. A release your debrid service refuses, or turns out not to hold ready, or whose tracks can't be read, is skipped for that title for a week. So is one that turns out not to be the film or the single episode it was added for, though a release of several episodes can still be taken as a pack. A copy you added yourself whose sound is wrong stays for a day after DMM read it, though the library plays another copy at once, so you can keep it on its page ("Keep this file anyway") if you added the dub on purpose. For a day after you change a language setting, or after the points change, the pass upgrades nothing, so you can put a mistake back. A copy being played waits for the next pass.
- **Episodes served from a multi-episode pack (shows):** an episode the library currently plays from a multi-episode pack (e.g. an SD foreign-dub `S01E01-E04` pack grabbed on an air date while the season's other episodes are 1080p singles) is re-scored against the quality of the pack's file for that episode and, when a meaningfully-better **cached single-episode** release exists (or the pack is *unchecked* and a checked one of the same or better quality exists), moved to it — staged, probed and idle-gated exactly like a per-episode upgrade. The single must have at least 20 more points than that file, as for any other upgrade, and full-season consolidation (below) takes an episode into a pack only when it loses fewer than 20, so a pack and the singles it was split into are not swapped back and forth: a 1080p WEB x264 pack split into 1080p BluRay x264 singles stays split. The pack itself is deleted only when it no longer serves any episode **and** every episode it contains is held by another settled copy that is still **present** on your debrid account (a copy whose torrent has lapsed off the provider doesn't count); otherwise it is kept. No show upgrade deletes a torrent you added yourself that holds a video file DMM could not place on an episode (an OVA, a `Season 02/E01 - Title.mkv` it cannot match), nor a torrent that another title staying in the library still needs: the episode moves to the new copy, consolidation leaves that torrent in place, and a pack of either kind is never replaced whole by another pack. A torrent DMM fetched itself has no such protection for its unplaced files. A torrent that holds another show too counts for each show with that show's episodes only, and one whose files all sit beside the show, with no episode read from any of them, is never replaced or deleted by that show's upgrades. Each episode is judged by the file it plays from, as the duplicate cleanup judges it. To bound the cost, the episode whose file in the pack is worst is tried first; if nothing found for it is better, the same results are checked against the pack's other files, and only an episode they would improve is searched as well, so a pack those results improve nowhere costs one search per run, and one they would improve costs one more search for each episode they would improve. When the results hold a season pack in which every episode has at least 20 more points than the file it replaces, that pack replaces the old one whole. Files of a kind marked "Never" need no more points for that, so a pack of a resolution you no longer want goes whole when a cached pack covers it, and one episode at a time otherwise. A release whose name shows it holds several episodes (`S01E01-10`, `Show.S01.1080p`) is never tried for a single episode, and one that only turns out to be a pack when it is staged is tried once a week for the whole show rather than once per episode. The duplicate cleanup (`DEDUP_REMOVE_DUPLICATES=true`) cooperates: it only removes a torrent in favour of copies of the same or better quality, so better single episodes are kept even when the pack is still kept as the only copy of some other episode. A lower-quality full-season pack can end up split into better single episodes; consolidation folds them back into a pack once one exists in which each of them loses fewer than 20 points, judged by its name and, for each episode, by the file it would play from and the file the duplicate cleanup would judge it by — never the pack they were split from, except an *unchecked* pack split into equal-quality checked singles, which consolidation may fold back once if its own probe now checks out (it is then recorded as checked and not split again). When the single episodes' files are tagged lower than their release names, the pack they were split from can come back once after each restart of DMM and is split again on the next run.
- **Full-season consolidation (shows, runs after the per-episode pass):** when scattered per-episode torrents exist for a season, the engine looks for a **cached** full-season pack that covers every aired episode (per TMDB) and in which no episode loses 20 points or more (a candidate below that isn't even staged). If one is found, the season's episode `selection` slots are repointed to the pack and the individual episode torrents are pruned — idle-gated in the same way. A season waits while DMM still has to read the file of one of its episodes, and a pack whose resolution or source isn't tagged replaces no episode. An episode whose better copy stays in your account keeps playing from that copy. Partial-season packs are never adopted, and a single-episode release is never tried as a pack. A candidate that turns out to span several seasons, to miss an aired episode, or to hold an episode file that would lose those points isn't tried again until DMM restarts. Consolidation never adopts a pack tagged only with audio languages other than `AUDIO_LANGUAGE`. Nor does it add a pack no better than the single episodes when every one of them would stay after it (each one you added yourself with a video file DMM could not place, say): the duplicate cleanup would delete the pack again.

A swap or prune waits while a player is reading one of the copies it changes (a read within the last `UPGRADE_IDLE_SECS`). A title being watched is skipped for that pass and retried on the next one, and the pass carries on with the other titles, so a stream of another title, or Jellyfin reading a file a swap has just added, holds nothing back. Read activity is kept in memory, so after a service restart the library counts as **not idle** for the first `UPGRADE_IDLE_SECS` (start-up grace) — no idle-gated swap, prune or removal happens until then.

## Technical Details

- **Language**: Rust (2021 edition)
- **Libraries**: 
  - `dav-server`: WebDAV protocol implementation.
  - `tokio`: Async runtime.
  - `reqwest`: HTTP client with `rustls`.
  - `redb`: Embedded ACID key-value store.
  - `serde`: Serialization/Deserialization.
  - `regex`: Filename parsing and cleaning.

## Project Structure

- `src/main.rs`: Entry point — loads the settings record (or seeds one from the environment on a database that has none), initialises shared state, starts the scheduler and the listener that serves WebDAV and routes `/ui` to the web UI.
- `src/provider.rs`: The `DebridProvider` trait and `FileLocator`; the provider selection a first start's seed uses (`choose_provider`).
- `src/scheduler.rs`: Spawns the cooperating background jobs, every one of them always: the scan loop, the reconcile job, the episode monitor, the Jellyfin watch sync (which reads while Jellyfin is configured), the upgrade job (which runs a pass unless `UPGRADE_INTERVAL_SECS=0`), the account move and the reading job.
- `src/tasks.rs`: Background jobs — the scan loop (polls the active provider, identifies new torrents, updates the VFS) plus the reconcile job and the episode monitor (`reconcile_wanted`, `monitor_episodes`).
- `src/acquire.rs`: The `AcquisitionEngine` — optimistic add (`acquire`) plus the asynchronous resolver (`observe`) that selects, validates, probes, and finalises each candidate.
- `src/upgrade/`: Daily quality-upgrade + full-season consolidation engine (the whole library each pass, copies with the wrong sound first, then those of unknown or unchecked quality; a swap or prune waits while a copy it changes is being read).
- `src/reacquire.rs`: `materialise` add→poll→select primitive — used by the instant-repair path (the acquisition engine instead adds optimistically in `acquire` and resolves the verdict later in `observe`).
- `src/scraper.rs`: `Scraper` trait + `TorrentioScraper` — queries a Stremio-compatible addon for candidate streams, paced (`SCRAPER_MIN_INTERVAL_MS`) and backing off on `429`.
- `src/selection.rs`: switches a library slot to a better copy already in the account (the scan loop runs it after dedup).
- `src/release.rs`: Parses candidates into `ReleaseInfo` and ranks them.
- `src/points.rs`: The points of each kind of release, and every comparison of two copies.
- `src/probe.rs`: Hand-rolled MKV/MP4 track reader — fetches the first 4 MB of a CDN URL to verify audio/subtitle languages and to read the codec, the picture and the format and channels of the sound, plus one targeted read when the track list lies further in: a trailing MP4 `moov` at its exact offset (falling back to the file's last 4 MB when that read fails), or up to 8 MB from the start of an MKV whose `Tracks` element runs past the first 4 MB.
- `src/languages.rs`: What a file's sound and subtitle languages count as against the current settings.
- `src/language_check.rs`: The reading job, which reads the languages, the picture and the sound of the library's files that nobody has read.
- `src/read_activity.rs`: In-memory proxy read-activity tracker, per torrent, that holds back swaps, prunes and removals while a file is being read (with a start-up grace).
- `src/wanted.rs`: Pure reconcile-core — diffs each title's listers against owned content and emits acquire/remove decisions (the removal lifecycle rules).
- `src/watchlist.rs`: The watchlist entry types and the pure list rules (started watching, finished), plus `maintain_lists` and `assign_direct_adds`, which apply them to the store.
- `src/watch_state.rs`: What each user has watched: the played mark, resume position and last-played time of each film or episode.
- `src/fetch_pacing.rs`: The per-run search budget and the back-off after a search that finds nothing.
- `src/titles.rs`: TMDB details of each title (name, year, status, overview, poster, IMDB id), cached for the pages.
- `src/users.rs`: Users, roles, sessions and the Jellyfin link, with the rules that keep one admin able to sign in.
- `src/auth.rs`: Password hashing (Argon2id), session tokens, the sign-in limit and sign-in itself.
- `src/setup.rs`: First-start setup: the draft, the suggestion for each title in the library and the confirmation.
- `src/jellyfin_sync.rs`: Copies each linked user's Jellyfin watch state into the store and applies events from Jellyfin's Webhook plugin.
- `src/jellyfin_move.rs`: Moves DMM to another Jellyfin server, and writes the stored watch state to a new server after a move or a link there.
- `src/ui/`: The web UI under `/ui`: the request guards, the page frame, the model the pages share and the pages (library, watchlist, title, search, users, finished titles, settings, setup, sign-in and about).
- `src/rd_client.rs`: Real-Debrid implementation of `DebridProvider` (1-hour unrestrict cache).
- `src/torbox_client.rs`: TorBox implementation of `DebridProvider` (mylist / requestdl / createtorrent / controltorrent).
- `src/ratelimit.rs`: Adaptive token-bucket rate limiter, one instance each for the Real-Debrid (paced at 250 ms), TorBox (100 ms) and scraper clients. TMDB has its own fixed 100 ms pacer.
- `src/tmdb_client.rs`: TMDB API client for media metadata.
- `src/repair.rs`: Torrent repair state machine with provider-neutral instant repair for cached content.
- `src/vfs.rs`: Virtual File System logic for library organisation.
- `src/dav_fs.rs`: WebDAV filesystem — resolves a `FileLocator` to a CDN URL via the provider; attempts instant repair when a file is unavailable.
- `src/identification.rs`: Smart media identification and filename cleaning logic.
- `src/config.rs`: The running configuration (`Config`, plus the always-present `UpgradeConfig`/`AcquisitionConfig`), `EnvOnly` for five of the six variables read at every start (`main` reads `RUST_LOG` itself), and the parser each setting is read with.
- `src/settings.rs`: The settings record in the database: its seed from the environment, load and save, and the checks of the Settings page's forms.
- `src/connections.rs`: The provider, TMDB, Jellyfin and release search connections, each in a holder whose client a save can replace.
- `src/account_move.rs`: Moves the library to another debrid account, and the run gate that keeps a run from acting across a switch.
- `src/app_state.rs`: `AppState` — the cloneable bundle of shared handles carried by the scheduler's jobs.
- `src/store.rs`: Owns the redb database (schema + migrations, self-healing open) and all typed table accessors.
- `src/error.rs`: Unified error type (`AppError`) using `thiserror`.
- `src/jellyfin_client.rs`: Optional Jellyfin client: library update notifications, the user list, each user's played items and the sign-in check.
- `src/mapper.rs`: Library root (module declarations and the shared `now_unix_secs` helper).

## How It Works

### Background Tasks

A scheduler spawns cooperating periodic jobs. Each runs immediately on startup and then on its own interval, except the upgrade job, which first waits out the `UPGRADE_IDLE_SECS` start-up grace:

1. **Scan Task**: Polls the active debrid provider for new/updated torrents and updates the virtual filesystem
   - Repeats every `SCAN_INTERVAL_SECS` (default: 60 seconds)
   - Builds the VFS consulting the persisted `selection` table (un-managed torrents keep the pre-selection behaviour: a film's streamable torrent that holds the most of it, counting a torrent of several titles by the film's file, every distinct file name of a show episode, which under canonical episode names is one file per episode)
   - Also runs `observe` to resolve in-flight acquisitions (deferred gates, provides recording, reaping of dead and stuck torrents)
   - A finished torrent whose cached file list holds no video file (TorBox can list one with no files, briefly or after its cache lapsed) has its files fetched again, 5 minutes after the scan first notices it and then hourly, and its files are placed once they are back; a file DMM placed before keeps its placement. While TMDB can't be reached it waits, still out of the library, and is tried again 15 minutes later
   - Also records torrents already in your account as owned, each with every film or show its files are placed on, and each file's quality read from its own name (the account mirror; a torrent listing no video file to play, such as a lapsed TorBox entry or an archive-only torrent, isn't recorded, so a wanted title it holds is acquired as if it were missing, and a lapsed entry is recorded once its files are back; a release DMM blacklisted in the last 30 days is shown and counts for nothing, so a wanted title it holds is acquired too, until its blacklisting lapses), removes a second torrent entry for the same release (same infohash) once first-start setup is finished, runs the duplicate-dedup pass (it removes redundant copies by default, and is always a dry run before setup is finished), switches library slots to better copies already present, and once a day notes the records of torrents found in your account that have left it, and drops them when the next scan still doesn't list them (records of content DMM acquired are kept, so a title that is still wanted is re-acquired)
   - A provider listing that comes back empty while torrents were known is not trusted until it has been seen three times in a row and has stayed empty for at least 10 minutes, whatever `SCAN_INTERVAL_SECS` is. Until then only `observe` runs and the library is left as it was, while the reconcile job and the episode monitor treat owned titles as still present and remove nothing, so a provider glitch can't empty the library or trigger removals
2. **Reconcile Job**: Applies the list rules (a title goes on a list when a user starts it and comes off when a user finishes a film), then reconciles the library against the lists: acquires or re-acquires listed films and removes titles nobody has listed for `REMOVAL_DELAY_SECS`. Repeats every `WATCHLIST_SYNC_INTERVAL_SECS` (default: 900 seconds), and at once when a title is added in the web UI
3. **Episode Monitor**: Acquires every missing aired episode of a listed show (a newly added show's whole run and new airings), and takes a show off the list of each user who has finished it. Repeats every `EPISODE_CHECK_INTERVAL_SECS` (default: 3600 seconds). Each run of the reconcile job and the episode monitor starts at most `FETCH_BUDGET_PER_RUN` searches, titles added in the web UI first, and a search that found nothing is not repeated for a day (a week after a second miss)
4. **Jellyfin Watch Sync** *(only when Jellyfin is configured)*: Reads what each linked user has played, then applies the list rules. Repeats every `JELLYFIN_SYNC_INTERVAL_SECS` (default: 300 seconds), or hourly while the Webhook plugin sends events
5. **Upgrade Engine** *(on by default; disable with `UPGRADE_INTERVAL_SECS=0`)*: Re-scores owned titles and upgrades them to meaningfully-better cached releases; consolidates scattered per-episode torrents into full-season cached packs. Idle-gated — never swaps or prunes a file being actively streamed. Repeats every `UPGRADE_INTERVAL_SECS` (default: 86 400 seconds / daily)
6. **Reading Job**: Reads the sound and subtitle languages, the codec, the kind of picture (SDR, HDR or Dolby Vision) and the format and channels of the sound of the MKV and MP4 files in the library, each file once. The files whose languages DMM has not checked come first, which are those of torrents you added yourself and the other files of a pack it fetched. The single films and episodes it fetched follow, with the files an older version read for less than that, which are read once more. It reads at most 30 files every 15 minutes, for most of them the first 4 MB, and changes nothing in the library itself. The next scan uses what it found to choose the copy to play and the duplicates to remove, and one line in the log sums it up

### On-Demand Repair

There is no background repair loop. Instead, repair is triggered synchronously at playback time:

- When a media file is read, `dav_fs` resolves it through the provider for a fresh CDN URL (a per-file resolution cache makes this free when the content is healthy)
- If resolution reports the file is unavailable (`AppError::Unavailable`), `try_instant_repair` runs synchronously: re-adds the torrent by hash, matches the same file by path, and checks whether the replacement is already cached. Every resolve failure counts as unavailable except a bad or expired API token (401/403) or throttling (429), which fail the read without triggering repair. On Real-Debrid that covers a 5xx, a transport-level failure (timeout/connect, no HTTP status) and a stale or expired-link 404 or other 4xx on unrestrict; on TorBox, any other `requestdl` failure, such as an uncached or expired file. The resolve call fails fast (a small bounded retry budget, a 10s connect timeout and a 15s per-request timeout) rather than retrying for minutes
- A persistent CDN **5xx on the byte fetch** (the file resolved but is broken on the provider) also escalates to the same instant repair, once per read, when the first fetch and its same-URL retry (no re-resolve) both return 5xx. A 5xx that follows another failure (a connection or body error, or a stale-URL re-resolve) is retried once on the same URL; if that retry returns a 5xx too, the read fails without a repair, and the next read can still escalate. So a broken file doesn't cause an endless player retry-storm
- **Cached content** (most common): repair completes in ~1-2 seconds and the replacement file is resolved inline — playback continues after a brief delay. Real-Debrid re-adds the torrent under a new id, so until the next scan rebuilds the library, later opens of any file of that torrent (the same file again, or a sibling episode) go straight to the repaired copy
- A repair that hasn't finished within 30 seconds is abandoned for that read. The torrent stays visible and a later read retries once the 30s cooldown, counted from when the repair was abandoned, is over, so a provider outage can't hold a read for minutes
- **Non-cached content** (Real-Debrid, where the re-add mints a new id): the file returns an error, the old torrent is deleted, and the new torrent is left to download (the scan loop picks it up automatically). On TorBox the re-add by hash returns the **same** torrent, which is left in place and not hidden by the repair. While TorBox reports it as re-downloading it drops out of the library listing, and the scan loop shows it again once the download finishes
- A torrent in the `Broken` state (on the Real-Debrid new-id replacement path, this is the superseded old id) is hidden from WebDAV until the scan loop swaps in its replacement. A torrent mid-repair (`Repairing`) stays listed, and other reads of it fail until the repair settles (a few seconds, at most 30), so a scan that runs mid-repair doesn't remove its files from the library or tell Jellyfin they were deleted. The TorBox same-id re-download is kept `Healthy` (not hidden by the repair), as noted above
- On Real-Debrid each cached re-add carries the repair count over to the new torrent id. A file whose replacement still can't be read is marked `Failed` after 3 such re-adds in a row and hidden from WebDAV until DMM restarts or the torrent leaves the provider listing (e.g. you replace it). A successful read resets the count, and a timed-out repair, a transient provider error or a dropped read doesn't add to it. On TorBox the re-add returns the same torrent and resets the count every time, so a torrent is never hidden this way: a read that keeps failing re-adds it at most once per 30s cooldown

### Jellyfin Notifications

When `JELLYFIN_URL`, `JELLYFIN_API_KEY`, and `JELLYFIN_RCLONE_MOUNT_PATH` are all set, DMM notifies Jellyfin of specific changed paths after each VFS update. This uses Jellyfin's `POST /Library/Media/Updated` API to trigger targeted scans of only the affected folders (e.g. a single season directory for a new episode), avoiding full library rescans. Changes from all sources — new torrents, deletions, repairs — are detected automatically.

The client authenticates with the `Authorization: MediaBrowser Token="<JELLYFIN_API_KEY>"` header. Newer Jellyfin releases accept only this scheme by default (they disable the legacy `X-Emby-Token` header and the `api_key` query parameter), and Jellyfin 10.x accepts it too. An API key containing a double quote, backslash or comma is rejected at startup, and notifications then stay disabled.

### Jellyfin Webhook Plugin

With Jellyfin configured, DMM reads what each user linked to a Jellyfin account has played every `JELLYFIN_SYNC_INTERVAL_SECS`. Jellyfin's official Webhook plugin can tell it about a change at once: each event makes DMM read that user's item again, and while events keep arriving the full read drops to once an hour. The plugin is optional. To set it up:

1. In Jellyfin's dashboard, install the Webhook plugin from the plugin catalogue and restart Jellyfin.
2. Sign in to the web UI as an admin and open Users. The Jellyfin webhook section at the bottom shows the URL to use, built from the address you opened the page at. When the secret that first-start setup stored for it cannot be read, the section says so in place of the URL; reload the page to read it again. If a reload does not help, the secret is missing or damaged and nothing in the web UI makes a new one, so the webhook stays off and DMM reads Jellyfin at each sync. Jellyfin must be able to reach DMM by that address, and the host name must be one the web UI accepts (an IP address, a single-label name, or a name in `UI_ALLOWED_HOSTS`). With the compose file, open the page at `http://localhost:8080` and replace `localhost` in the URL with `debridmoviemapper`, DMM's name on the Docker network, so the URL starts `http://debridmoviemapper:8080/ui/api/jellyfin/webhook/`.
3. In the plugin's settings, set "Server Url" to Jellyfin's own address, for example `http://jellyfin:8096`. Then add a Generic destination, give it a name, and set its webhook URL to the address from the users page.
4. Under the notification types, tick "Playback Stop" and "User Data Saved", and leave "Playback Progress" unticked. A new destination has every item type ticked already: leave "Movies" and "Episodes" ticked, and untick the others if you like.
5. Tick "Send All Properties (ignores template)", which is off by default, so the plugin sends each event as JSON with its `UserId` and `ItemId`. No request header needs adding: DMM reads the body as JSON whatever content type the plugin declares. Save the destination.

The URL carries a secret DMM generated at first-start setup, so keep it private like a password. DMM answers 204 to an event it accepts, 400 to one without a `UserId` and an `ItemId`, and 404 to a wrong secret. An event that names someone not linked to a Jellyfin account in the web UI changes nothing. Jellyfin saves a user's data about every ten seconds while they watch, and the plugin sends a "User Data Saved" event for each save; DMM answers those with a `SaveReason` of `PlaybackProgress` and does nothing else with them, since the "Playback Stop" event and the save when playback ends carry what matters. An event that cannot be applied, for example because Jellyfin cannot be reached, is logged and does not count as an arriving event, so once an hour passes with no event applied, the full read runs every `JELLYFIN_SYNC_INTERVAL_SECS` again.

### Archive-Only Torrents

Some torrents deliver their video inside RAR/ZIP archives rather than as plain `.mkv`/`.mp4` files. Debrid services do not extract these archives, so the contents cannot be streamed. DMM detects archive-only torrents (covering `.rar`, `.zip`, `.7z`, `.tar`, `.gz`/`.bz2`, and split-volume `.r00…`/`.s00…` parts) and handles them differently depending on where the torrent came from:

- **Engine-acquired content: handled automatically — no manual action needed.** An archive-only release never resolves a streamable video file, so the acquisition resolver (`observe`) treats it like any other dead torrent: once it has stayed unresolved for `ACQUIRE_DEAD_TIMEOUT_SECS` (default 600 s) it is reaped, its hash is **blacklisted** (so the same release isn't tried again for 30 days), and the next-best candidate is acquired in its place. (Archive-ness isn't detected at scrape time — a Stremio stream object carries no such signal — so the engine can still *pick* an archive release, but it is caught and replaced here rather than lingering.)
- **Content you added yourself, or that pre-existed in your debrid account: needs manual resolution.** An archive-only torrent has no video file to play, so the account mirror doesn't record it as owned, and it is never blacklisted for being archive-only. A warning is logged once per torrent (later scans log it at debug level):

  ```
  WARN Torrent 'Movie.Name.1080p.BluRay' contains only archive files (RAR/ZIP) and cannot be streamed — replace it with a non-archive version on your debrid service
  ```

  Since DMM doesn't own the torrent, the upgrade engine leaves it alone. A title that a user's list wants counts as missing and is acquired in a streamable release, but the archive torrent stays in your account until you delete it. To fix one, delete the torrent from your debrid account and add an alternative release whose video files are stored directly (`.mkv`, `.mp4`, etc.).

### Error Handling

- **Unavailable file** (any resolve failure except a bad token (401/403) or throttling (429): a 5xx, a transport failure or a stale-link 404 from Real-Debrid on unrestrict, or an uncached/expired file on TorBox): Triggers synchronous instant repair — succeeds inline for cached content, fails for non-cached
- **429 Rate Limit**: Adaptive token bucket rate limiter shared across the provider's API calls — on 429, the global request interval doubles (max 30s between requests) and Retry-After headers are respected; on success, the interval **halves** back toward the client's baseline (multiplicative recovery, so a throttle burst doesn't leave later requests crawling): 250 ms between requests for Real-Debrid, which documents a limit of 250 requests per minute, and 100 ms for TorBox. A 429 that persists through an on-read resolve fails that read without triggering repair
- **404 Not Found** (Real-Debrid): Treated as success for delete operations (idempotent). TorBox reports a delete of an already-removed torrent as an error. A delete that a record removal depends on targets a torrent in the current listing, or the id its add returned when DMM added the torrent itself in the same upgrade pass (a staged copy it rolls back after recording it, or a copy consolidation folds into a season pack before a lagging listing shows it). If TorBox rejects that delete, the record is kept, so nothing is forgotten while the torrent may still be in the account. The other deletes (rolling back an add before it was recorded, or one an interrupted staging left behind) are retried on a later pass or given up harmlessly
- **TorBox at its download limit**: when the account is at its active-download limit, TorBox queues an add instead of starting it. DMM deletes the queued entry and adds nothing else for the rest of that reconcile, episode check or upgrade pass (removals still run), then tries again on the next one
- **Playback Errors**: WebDAV read failures on an unavailable file (or a persistent CDN 5xx) trigger instant repair (at most one per torrent per 30s cooldown). On Real-Debrid a torrent is hidden after 3 cached re-adds in a row that didn't fix the file, until DMM restarts or the torrent leaves the provider listing. On TorBox it stays visible and a failing read is retried at most once per cooldown

### Caching

- **Resolved CDN URLs**: cached to reduce API load — ~1 hour for Real-Debrid, ~3 hours for TorBox (matching each provider's link lifetime)
- **TMDB metadata**: Persisted in the embedded database (`metadata.db`) while the torrent stays in your account, and dropped once it leaves. DMM places each video file of a torrent on a film, on episodes of a show or on nothing, with one TMDB search for each group of files whose names point to the same title, so a torrent of several films gets a folder for each film. A torrent for which a TMDB search failed (rather than finding nothing) isn't cached or recorded, even when another of its searches succeeded: it is shown under a name taken from the torrent and its files are placed again after 15 minutes. Once one placing in a scan (or of a torrent whose files came back) finds TMDB unreachable, the rest of that scan's torrents skip TMDB and wait for the same 15-minute retry, so an outage doesn't stall the scan on one long TMDB retry per torrent. A file whose name carries no title of its own (`S04E09 - Episode Title.mkv`, `E09 - Episode Title.mkv`) is identified by its nearest folder that names one, else by the torrent name. A file DMM has placed keeps its placement for as long as its torrent stays in your account

## Licence

MIT (see LICENCE). The Docker image also ships THIRD-PARTY-NOTICES, which holds the licence texts of the third-party crates compiled into the binary; it is generated with cargo-about (see CLAUDE.md).

The TMDB logo in `src/ui/static/tmdb.svg` belongs to TMDB and is not under this project's licence. The web UI shows it on its About page because TMDB's API terms of use require it. This product uses TMDB and the TMDB APIs but is not endorsed, certified, or otherwise approved by TMDB.
