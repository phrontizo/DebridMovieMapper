# CLAUDE.md

Guidance for Claude Code in this repository. This file is a summary and an index. The behaviour contracts, edge cases and incident history are in the pages under `docs/` listed below; read the ones for the code you are about to change.

## What this project does

DebridMovieMapper is a Rust async service that bridges a debrid service (Real-Debrid or TorBox) with media servers such as Jellyfin and Plex. It fetches the torrents in the configured debrid account, identifies them through TMDB, and serves them over WebDAV as a `Movies/` and `Shows/` tree whose media bytes are proxied from the provider's CDN on demand. Exactly one provider is active per deployment, chosen at startup by which token is set. A web UI under `/ui` on the same port holds users and watchlists.

Each user's watchlist decides what the library holds: a listed title is fetched, and a title on no list is removed after `REMOVAL_DELAY_SECS`. A title goes on a list when the user adds it or starts watching it, and comes off when they remove or finish it. Until an admin finishes first-start setup, nothing is fetched, and nothing is removed but what `observe` and the staging sweep finish of work already in flight. Whatever the lists hold, the account mirror, dedup, the selection repoint, the daily upgrade engine and `observe`'s reap of dead torrents act on the whole account.

## Commands

```bash
cargo build --release

# Run locally. .env is loaded through dotenvy and an exported value wins, even a blank one.
RD_API_TOKEN=<token> TMDB_API_KEY=<key> cargo run
# Smoke run: a test account, a scratch database and the upgrade engine off.
RD_API_TOKEN= TORBOX_API_KEY=<test-account-key> TMDB_API_KEY=<key> DB_PATH=target/smoke.db UPGRADE_INTERVAL_SECS=0 cargo run

cargo test                 # unit tests, no API tokens needed
cargo test <test_name>     # a single test

# Live tests run one binary at a time (the full set is the test gate below).
cargo test --test lifecycle_test -- --ignored --show-output
cargo test --lib -- --ignored    # live TMDB identification tests, read-only, TMDB_API_KEY only
INTEGRATION_TEST_LIMIT=10 cargo test --test integration_test -- --ignored    # read-only

docker build -t debridmoviemapper .
docker compose up -d       # runs the published :latest image, not this checkout

# Release: bump `version` in Cargo.toml, run `cargo build`, commit, then push the matching tag.
git tag vX.Y.Z && git push origin vX.Y.Z
```

A local run is a full instance acting on the configured account: it mirrors every torrent, `observe` reaps and re-acquires, and once the `UPGRADE_IDLE_SECS` grace is over it deletes same-hash duplicates and the copies an upgrade replaces. Never run it against a debrid account another deployment manages.

Never run `cargo test -- --ignored` across all binaries. The ignored tests call live services, and several add and delete torrents on the configured debrid account.

`docs/development.md` has the annotated commands: the `.env` rules, running this checkout under compose, and what a release tag publishes.

## Configuration

Required: `TMDB_API_KEY`, and exactly one of `RD_API_TOKEN` or `TORBOX_API_KEY`. Setting both, or neither, is a startup error.

Optional:

- Service: `SCAN_INTERVAL_SECS`, `DB_PATH`, `PORT`, `CDN_FIRST_READ_MB`, `EPISODE_FILE_NAMES`, `RUST_LOG`
- Jellyfin: `JELLYFIN_URL`, `JELLYFIN_API_KEY`, `JELLYFIN_RCLONE_MOUNT_PATH`
- Acquisition: `MAX_RESOLUTION`, `AUDIO_LANGUAGE`, `SUBTITLE_LANGUAGE`, `PREFER_HEVC`, `PREFER_HDR`, `STALL_TIMEOUT_SECS`, `MAX_ACQUIRE_ATTEMPTS`, `ACQUIRE_DEAD_TIMEOUT_SECS`, `SCRAPER_ADDON_URL`, `SCRAPER_PROXY_URL`, `SCRAPER_MIN_INTERVAL_MS`
- Watchlists and the UI: `WATCHLIST_SYNC_INTERVAL_SECS`, `EPISODE_CHECK_INTERVAL_SECS`, `REMOVAL_DELAY_SECS`, `FETCH_BUDGET_PER_RUN`, `JELLYFIN_SYNC_INTERVAL_SECS`, `UI_ALLOWED_HOSTS`, and `RESET_PASSWORD_USER` with `RESET_PASSWORD` (a lost admin password)
- Upgrades and cleanup: `UPGRADE_INTERVAL_SECS`, `UPGRADE_BUDGET_PER_TICK`, `UPGRADE_IDLE_SECS`, `DEDUP_REMOVE_DUPLICATES`, `ALLOW_RESOLUTION_DOWNGRADE`

`docs/configuration.md` gives each variable's default, limits, parser and fallback; the README table is the user-facing version. `DEDUP_REMOVE_DUPLICATES` and `ALLOW_RESOLUTION_DOWNGRADE` default to a dry run that only logs. The upgrade engine is on by default and deletes the copies it replaces, user-added torrents included; `UPGRADE_INTERVAL_SECS=0` turns it off.

A variable the service reads must also be passed through `compose.yml`: the test `compose_passes_every_setting_through_to_the_container` fails otherwise (`docs/modules/config.md` lists the exceptions).

## Architecture

The crate is a binary (`main.rs`) and a library (`mapper.rs` is the lib root). `main.rs` spawns `scheduler::run`, which runs these jobs over the shared `AppState`:

- Scan loop (`tasks::run_scan_loop`, every `SCAN_INTERVAL_SECS`). One tick fetches one provider listing, then runs `engine.observe`, the staging sweep, the same-hash duplicate deletion, identification of new torrents and the VFS update, the account mirror, dedup, the selection repoint and the daily maintenance.
- Reconcile job (`watchlist::maintain_lists`, then `reconcile_wanted`, every `WATCHLIST_SYNC_INTERVAL_SECS`) and episode monitor (`monitor_episodes`, every `EPISODE_CHECK_INTERVAL_SECS`); a UI add runs both at once.
- Jellyfin watch sync (`scheduler::jellyfin_job`, every `JELLYFIN_SYNC_INTERVAL_SECS`), only when Jellyfin is configured.
- Upgrade job (`upgrade::run_upgrade_once`, every `UPGRADE_INTERVAL_SECS`). It re-scores owned titles, stages better cached releases, swaps the `selection` and prunes the copies they replace, and consolidates per-episode torrents into full-season packs.

On a WebDAV read, `dav_fs.rs` resolves the file's `FileLocator` to a CDN URL (`provider.resolve_url`) and proxies the bytes through a read-ahead buffer. When the resolve returns `AppError::Unavailable`, or the CDN keeps answering 5xx, a synchronous instant repair (`repair.rs`, bounded to 30 s) re-adds the torrent by hash.

State is an embedded redb database (`metadata.db`). All access goes through `store.rs` (`Store`); modules never open transactions inline. The `owned_hashes`, `authoritative_ids`, `selection`, `users`, `watchlist`, `list_left`, `leaving`, `watch_state` and `ui_settings` tables are authoritative and exist nowhere else.

`docs/architecture.md` describes the jobs, the repair path, playback and persistence in full.

| Module | Purpose |
|--------|---------|
| `main.rs` | Start-up, `.env` loading, the accept loop (connection limit, keepalive, `/ui` routing), `--healthcheck`, shutdown |
| `config.rs` | `Config`: env parsing and validation, `WatchlistConfig`, `load_dotenv` |
| `app_state.rs` | `AppState`: the shared handles the jobs carry |
| `scheduler.rs` | `periodic` / `periodic_after`, and `run`, which spawns the jobs |
| `tasks.rs` | Scan loop (`scan_tick`), account mirror, dedup, reapers and backfills; `reconcile_wanted`, `monitor_episodes` |
| `provider.rs` | `DebridProvider` trait, `FileLocator`, provider selection, `MockProvider` |
| `rd_client.rs` | Real-Debrid client |
| `torbox_client.rs` | TorBox client |
| `ratelimit.rs` | `AdaptiveRateLimiter` |
| `identification.rs` | File-name cleaning and TMDB scoring that identify a torrent |
| `tmdb_client.rs` | TMDB search, details, show status, air dates |
| `vfs.rs` | In-memory `Movies/` and `Shows/` tree, episode names, `parse_se_all` |
| `dav_fs.rs` | WebDAV view of the VFS; proxies CDN bytes; triggers repair |
| `repair.rs` | Repair state machine and instant repair |
| `reacquire.rs` | `materialise`, for the instant repair only |
| `read_activity.rs` | `ReadActivity`: the in-memory read tracker behind the idle gates and the start-up grace |
| `scraper.rs` | `Scraper` trait and `TorrentioScraper` |
| `release.rs` | Release-name parser, `score` / `rank`, `quality_rank`, `is_target_improvement` |
| `probe.rs` | MKV/MP4 track reader that checks audio and subtitle languages |
| `acquire.rs` | `AcquisitionEngine`: optimistic `acquire`, and `observe`, which settles `Pending` torrents |
| `selection.rs` | Points `selection` slots at the best copy present |
| `upgrade.rs` | Daily upgrade, corrective downgrade and season consolidation; staging and the staging-intent sweep |
| `wanted.rs` | Pure reconcile core: `reconcile_title` |
| `watchlist.rs` | List entries, list rules, `maintain_lists` |
| `watch_state.rs` | Per-user watch state |
| `fetch_pacing.rs` | Search budget and back-off |
| `titles.rs` | Cached TMDB details of a title |
| `users.rs` | Users, roles, sessions, Jellyfin link |
| `auth.rs` | Passwords, sessions, sign-in |
| `setup.rs` | First-start setup |
| `jellyfin_sync.rs` | Jellyfin watch state, Webhook events |
| `ui/` | The web UI under `/ui` |
| `jellyfin_client.rs` | Optional Jellyfin client |
| `store.rs` | `Store`: redb tables, schema v9 and migrations, typed accessors |
| `error.rs` | `AppError` (`thiserror`) |
| `mapper.rs` | Library root, `now_unix_secs()` |
| `test_log.rs`, `test_loopback.rs` | Test-only log capture and loopback HTTP server |

## Where the detail lives

- `docs/modules/<module>.md`: one page per source module in the table above.
- `docs/design/providers.md`: the provider abstraction, TorBox specifics, `FileLocator`, rate limiting and retry budgets.
- `docs/design/repair.md`: instant repair, and when a broken torrent is hidden.
- `docs/design/identification.md`: how file names become TMDB matches, and TMDB outages.
- `docs/design/acquisition.md`: the acquisition engine, `observe`, fetch pacing and the upgrade engine.
- `docs/design/watchlists.md`: the list rules, watch state, users, first-start setup and the tables.
- `docs/design/account-mirror.md`: how pre-existing torrents become owned records, and what may remove them.
- `docs/design/database.md`: which open failures recreate the database and which fail startup.
- `docs/architecture.md`, `docs/configuration.md`, `docs/development.md`: as referenced above.

`docs/plans/` and `docs/superpowers/` hold the plans and specs of past work.

## Rules that hold across modules

- Destructive passes wait for an idle library. Dedup removals, `execute_remove`, the same-hash duplicate deletion and selection repoints defer while any torrent was read within `UPGRADE_IDLE_SECS` (`ReadActivity::all_idle`); an upgrade swap or prune checks the torrents it changes (`torrents_idle`). For one window after start-up the library counts as not idle.
- A provider listing that comes back empty while torrents were known is suspect (`tasks::listing_is_suspect`). On one, the scan loop runs only `observe`, the watchlist jobs plan no removal and the upgrade pass does nothing.
- Nothing adds a hash that is already in the account. `acquire` and every upgrade staging site check a provider listing first, because on TorBox the add returns the existing torrent's id and a later rejection would delete that torrent. Each add also claims a staging intent (`Store::claim_staging_intent`), so the mirror never adopts a torrent that is still being checked and the staging sweep can delete one a cancelled job left behind.
- Account-mirror records (empty provenance: torrents the user added) are owned and upgradeable like engine copies, and the watchlist rule removes them with their title. Dedup, an upgrade that supersedes the copy and `observe`'s dead-status reap can also remove one. A `Manual` copy (legacy records only) is never removed by dedup, and the upgrade engine skips its whole title (invariant M-1).
- Unknown quality (none recorded, or an untagged resolution or source tier) ranks lowest, but a known resolution is a floor, and a copy above `MAX_RESOLUTION` is never unknown: replacing it is a corrective downgrade behind `ALLOW_RESOLUTION_DOWNGRADE`.
- The upgrade engine adopts only a release whose probe returns `VerifyResult::Pass`, so it never swaps a checked copy for an unchecked one.
- The watchlist rule: a title is kept while any user lists it, and one whose last entry left is removed `REMOVAL_DELAY_SECS` later, whoever added its copies. A title with no leaving time is never removed, and going back on a list cancels the removal. A film with a multi-film copy is exempt, and so is any title while a copy of it in the provider listing is not yet identified. A list read that fails (`Store::list_snapshot`), or an owned-records read that fails, ends the reconcile run before it removes anything.
- The setup gate: until `Store::setup_finished_at` is set, the list rules, both watchlist jobs, the upgrade pass, dedup removals, the same-hash duplicate deletion, every new fetch and `observe`'s reap of a dead `Verified` copy stay off. Only work already begun still deletes: `observe` settles `Pending` copies (one it rejects is deleted, not replaced), and the staging sweep deletes torrents added and never recorded.
- Fetches are paced: a reconcile or episode run starts at most `FETCH_BUDGET_PER_RUN` searches, UI-added titles first, and a search that found nothing waits a day, then a week.
- Episode codes are parsed in one place, `vfs::parse_se_all`, so the VFS and the engine agree on which file supplies which episode.
- A read fails over to repair only on `AppError::Unavailable` or a persistent CDN 5xx. A 401/403 or a 429 on resolve fails the read without repair.
- Logs never carry a token, the token-bearing scraper URL or a CDN URL.

## Development process

Test-driven development is required. For a feature or a bug fix, write a failing test first that captures the expected behaviour, write the minimum code to make it pass, refactor while the tests stay green, and run `cargo test` after every change.

Before every commit, run the lint gate:

```bash
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
```

If `cargo fmt --check` fails, run `cargo fmt`; do not hand-format around it. CI lints on the latest stable Rust, so keep the local toolchain current (`rustup update stable`). `rust-version` in Cargo.toml, the Dockerfile `FROM` line and the CI `msrv` job's toolchain are bumped together.

Then run the test gate. Do not commit if any test fails.

```bash
# Blank the token of a provider whose account is inactive first, e.g. `export RD_API_TOKEN=`
# (a blank exported value beats .env). A set token the provider rejects fails the gate.
# --show-output prints a passing test's stderr, so a cleanup WARNING (see below) is visible.
cargo test --locked \
  && cargo test --test lifecycle_test -- --ignored --show-output \
  && cargo test --test probe_integration_test -- --ignored --show-output \
  && cargo test --test repair_integration_test -- --ignored --show-output \
  && INTEGRATION_TEST_LIMIT=10 cargo test --test integration_test -- --ignored
```

The live binaries share the provider accounts and their rate limits, so they run one after another. `lifecycle_test`, `probe_integration_test` and `repair_integration_test` add and delete a Creative-Commons *Sintel* torrent in whatever account the token names and clean up after themselves; if a `WARNING: live-test cleanup may have left a torrent behind` line appears on stderr, delete the torrent it names by hand. `integration_test` only reads the account. A provider whose token is unset or blank is skipped.

When adding or changing a feature, update the integration tests to cover the new behaviour. They are the final gate before a commit.

When a commit changes Cargo.lock, run `cargo audit --deny warnings` and regenerate THIRD-PARTY-NOTICES with cargo-about 0.9.3, the version CI pins. The file is generated, never hand-edited, and CI diffs it:

```bash
cargo about generate --offline --locked -o THIRD-PARTY-NOTICES about.hbs
```

Keep the documentation current in the same commit as the code. A change a user can see goes in `README.md`. A behaviour change goes in the module's page under `docs/modules/` and, where one covers it, the `docs/design/` page. A setting goes in `docs/configuration.md` and the README table. This file is loaded into every session, so it stays a summary of about 2,000 words: change it only for a new module, page, command, setting or cross-cutting rule, in a line or two, and put the detail in `docs/`.

Don't share a `CARGO_TARGET_DIR` between git worktrees of this repo. The root package's artifacts get identical names, so one worktree's `cargo test` can run a test binary built from another worktree's sources.

`docs/development.md` describes each live test binary, the supplementary test files, the toolchain pins, the advisory audit workflow and the notices check.
