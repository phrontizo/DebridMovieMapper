# CLAUDE.md

This file is a summary and an index. The behaviour contracts, edge cases and incident history are in the pages under `docs/` listed below; read the ones for the code you are about to change.

## What this project does

DebridMovieMapper is a Rust async service that bridges a debrid service (Real-Debrid or TorBox) with media servers such as Jellyfin and Plex. It fetches the torrents in the configured debrid account, identifies them through TMDB, and serves them over WebDAV as a `Movies/` and `Shows/` tree whose media bytes are proxied from the provider's CDN on demand. The settings record names the provider in use. A web UI under `/ui` on the same port holds users and watchlists.

Each user's watchlist decides what the library holds: a listed title is fetched, and a title on no list is removed after `REMOVAL_DELAY_SECS`, unless a torrent that holds it is kept for another title. A title goes on a list when the user adds it or starts watching it, and comes off when they remove or finish it. Whatever the lists hold, the account mirror, dedup, the selection repoint and `observe`'s reap of dead or stuck torrents act on the whole account; the daily upgrade engine skips a title that is leaving, and a reap fetches no replacement for one.

## Commands

```bash
# Run locally; these seed only a new database. .env is loaded through dotenvy and an exported value wins, even a blank one.
RD_API_TOKEN=<token> TMDB_API_KEY=<key> cargo run
# Smoke run: a test account, a scratch database and the upgrade engine off.
rm -f target/smoke.db && RD_API_TOKEN= TORBOX_API_KEY=<test-account-key> TMDB_API_KEY=<key> DB_PATH=target/smoke.db UPGRADE_INTERVAL_SECS=0 cargo run

cargo test                       # unit tests, no API tokens needed
cargo test --lib identification -- --ignored   # live TMDB identification tests, read-only, TMDB_API_KEY only

docker compose up -d             # runs the published :latest image, not this checkout

# Release: bump `version` in Cargo.toml, run `cargo build`, commit, then push the matching tag.
git tag vX.Y.Z && git push origin vX.Y.Z
```

A local run is a full instance acting on the configured account: it mirrors every torrent, `observe` reaps and re-acquires, and once the `UPGRADE_IDLE_SECS` grace is over it deletes same-hash duplicates, dedup's redundant copies and the copies an upgrade replaces. Never run it against a debrid account another deployment manages.

Never run `cargo test -- --ignored` across all binaries. The ignored tests call live services, and several add and delete torrents on the configured debrid account.

## Configuration

Only `DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS` and the two reset variables stay in the environment. The rest live in a record (`settings.rs`) that the Settings page edits and the environment seeds only into a database without one; an unreadable record stops start-up. Setup asks for the provider token and TMDB key, and the jobs needing a missing one do nothing.

`docs/configuration.md` lists every setting. `RESET_PASSWORD_USER` with `RESET_PASSWORD` resets a lost admin password.

`ALLOW_RESOLUTION_DOWNGRADE` defaults to a dry run that only logs, and `DEDUP_REMOVE_DUPLICATES` to on. The upgrade engine is on by default and deletes the copies it replaces, user-added torrents included, except the torrents a swap keeps (`docs/modules/upgrade.md`). `UPGRADE_INTERVAL_SECS=0` turns it off.

A variable the service reads must also be passed through `compose.yml`: the test `compose_passes_every_setting_through_to_the_container` fails otherwise (`docs/modules/config.md` lists the exceptions).

## Architecture

The crate is a binary (`main.rs`) and a library (`mapper.rs` is the lib root). `main.rs` spawns `scheduler::run`, which runs these jobs over the shared `AppState`:

- Scan loop (`tasks::run_scan_loop`, every `SCAN_INTERVAL_SECS`). One tick fetches one provider listing, then runs `engine.observe`, the staging sweep, the same-hash duplicate deletion, identification of new torrents and the VFS update, the account mirror, dedup, the selection repoint and the daily maintenance.
- Reconcile job (`renumber::Refresher`, which keeps the `numbering` table's episode translations fresh, `watchlist::maintain_lists`, `Refresher::place_again`, which places a show's copies by a new translation before it comes into force, then `reconcile_wanted`, every `WATCHLIST_SYNC_INTERVAL_SECS`) and episode monitor (`monitor_episodes`, every `EPISODE_CHECK_INTERVAL_SECS`); a UI add runs both at once.
- Jellyfin watch sync (`scheduler::jellyfin_job`, every `JELLYFIN_SYNC_INTERVAL_SECS`), only when Jellyfin is configured.
- Upgrade job (`upgrade::run_upgrade_once`, every `UPGRADE_INTERVAL_SECS`). It re-scores owned titles, stages better cached releases, swaps the `selection` and prunes the copies they replace, and consolidates per-episode torrents into full-season packs.
- Account move job (`account_move::run_once`, every 15 minutes): brings a move's releases into the new debrid account.
- Reading job (`language_check::run_once`, every 15 minutes): reads the languages, the codec and the picture of files nobody has read them for, and deletes nothing.
- Pick job (`picking::run_once`, every `WATCHLIST_SYNC_INTERVAL_SECS` and on `AppState::pick_nudge`): fetches, checks and swaps in a release an admin picked.

On a WebDAV read, `dav_fs.rs` resolves the file's `FileLocator` to a CDN URL (`provider.resolve_url`) and proxies the bytes through a read-ahead buffer. When the resolve returns `AppError::Unavailable`, or the CDN keeps answering 5xx, a synchronous instant repair (`repair.rs`, bounded to 30 s) re-adds the torrent by hash. Only those two fail over to repair: a 401/403 or a 429 on resolve fails the read.

State is an embedded redb database (`metadata.db`). All access goes through `store.rs` (`Store`); modules never open transactions inline. The `torrents` (one `TorrentRecord` per torrent), `corrections` (what a person said a release's files are; it outlives the record), `turned_away` (releases an admin turned away), `pick_requests`, `slot_picks` (a pick's mark on a slot, live while the slot names its hash), `kept_files` (files an admin keeps whatever their languages are), `selection`, `users`, `watchlist`, `list_left`, `leaving`, `watch_state` and `ui_settings` tables are authoritative and exist nowhere else.

The modules, by area (`docs/architecture.md` has a table of what each holds):

- Start-up and jobs: `main.rs`, `config.rs`, `settings.rs`, `app_state.rs`, `connections.rs`, `scheduler.rs`, `tasks.rs`
- Providers: `provider.rs`, `rd_client.rs`, `torbox_client.rs`, `ratelimit.rs`
- Identification and serving: `identification.rs`, `placing.rs`, `corrections.rs`, `correcting.rs`, `turned_away.rs`, `tmdb_client.rs`, `cinemeta.rs`, `numbering.rs`, `renumber.rs`, `vfs.rs`, `dav_fs.rs`, `read_activity.rs`, `repair.rs`, `reacquire.rs`
- Acquisition and upgrades: `scraper.rs`, `release.rs`, `points.rs`, `releases.rs`, `probe.rs`, `languages.rs`, `language_check.rs`, `acquire.rs`, `selection.rs`, `upgrade.rs`, `fetch_pacing.rs`, `account_move.rs`, `unfinished.rs`, `picking.rs`
- Watchlists, users and the UI: `wanted.rs`, `keeping.rs`, `watchlist.rs`, `watch_state.rs`, `titles.rs`, `users.rs`, `auth.rs`, `setup.rs`, `ui/`
- Jellyfin: `jellyfin_client.rs`, `jellyfin_sync.rs`, `jellyfin_move.rs`
- Shared: `store.rs` (schema v10), `torrents.rs`, `schema_v10.rs`, `error.rs`, `mapper.rs`, and the test-only `test_log.rs` and `test_loopback.rs`

## Where the detail lives

- `docs/modules/<module>.md`: one page per source module listed above.
- `docs/architecture.md`: the module table, the jobs, the repair path, playback and persistence in full.
- `docs/configuration.md`: each variable's default, limits, parser and fallback. The README table is the user-facing version.
- `docs/development.md`: the annotated commands, the `.env` rules, running this checkout under compose, what a release tag publishes, each live test binary, the browser suite, the supplementary test files, the toolchain pins, the advisory audit workflow and the notices check.
- `docs/design/providers.md`: the provider abstraction, TorBox specifics, `FileLocator`, rate limiting and retry budgets.
- `docs/design/repair.md`: instant repair, and when a broken torrent is hidden.
- `docs/design/identification.md`: how file names become TMDB matches, and TMDB outages.
- `docs/design/acquisition.md`: the acquisition engine, `observe`, fetch pacing and the upgrade engine.
- `docs/design/watchlists.md`: the list rules, watch state, users, first-start setup and the tables.
- `docs/design/account-mirror.md`: how pre-existing torrents become owned records, and what may remove them.
- `docs/design/database.md`: which open failures recreate the database and which fail startup.
- `DESIGN.md`: the owner's direction for the web UI and its wording rules.
- `docs/clickthrough.md`: generated by the browser suite, never edited by hand: what each control of each page did when pressed once.
- `docs/superpowers/`: designs and plans of the watchlists web UI, whose "Stages" section records later stages, and of the Settings page, whose numbered rules the code cites; older ones are in git history.

## Rules that hold across modules

- Destructive passes wait for an idle library. Dedup removals, `execute_remove`, the same-hash duplicate deletion and selection repoints defer while any torrent was read within `UPGRADE_IDLE_SECS` (`ReadActivity::all_idle`); an upgrade swap or prune checks the torrents it changes (`torrents_idle`). For one window after start-up the library counts as not idle.
- An empty provider listing while torrents were known is suspect (`tasks::listing_is_suspect`). On one, the scan loop runs only `observe`, the watchlist jobs plan no removal and the upgrade pass only backfills quality.
- Nothing adds a hash that is already in the account. `acquire` and every upgrade staging site check a provider listing first, because on TorBox the add returns the existing torrent's id and a later rejection would delete that torrent. Each add also claims a staging intent (`Store::claim_staging_intent`), so the mirror never adopts a torrent that is still being checked and the staging sweep can delete one a cancelled job left behind.
- Account-mirror records (`Origin::AddedDirectly`: users' torrents; their replacements are `Fetched`) are owned and upgradeable like engine copies; the watchlist rule, dedup, a superseding upgrade and `observe`'s reap of a dead or stuck torrent can remove them.
- Two copies are compared by their points, and only in `points.rs`; search results are ordered in `release::rank_key` (a test in `mapper.rs` checks this; `docs/modules/points.md`). A copy whose file is due to be read is neither replaced nor removed for its points. An unknown resolution or source counts as the lowest, and a copy above `MAX_RESOLUTION` is never unknown: replacing it is a corrective downgrade behind `ALLOW_RESOLUTION_DOWNGRADE`, except for a stopgap, a copy an admin picked above the cap or of a ruled-out kind, and a film, episode or pack with the wrong sound, which the upgrade engine replaces whatever that setting says (`upgrade::is_stopgap`).
- The upgrade engine adopts only a release whose probe returns `VerifyResult::Pass`, so it never swaps a checked copy for an unchecked one.
- The watchlist rule (`keeping.rs`): a title is kept while any user lists it, while its `REMOVAL_DELAY_SECS` after its last entry left are running, or while it waits to go on the designated user's list: on no list with no leaving time, and held by a torrent added directly or by one DMM fetched for that title. A torrent is removed only whole, whoever added it, once a title it holds is past its delay and no title it holds is kept; one in the account whose files are unread stays. A set DMM could not split (`keeping::is_unsplit_set`) is never removed, by the list rule, dedup or an upgrade. A title with no leaving time is never due, going back on a list cancels the removal, and a title that only came along inside a torrent DMM fetched for another title goes on no list and keeps nothing. A list read that fails (`Store::list_snapshot`), or a records read that fails, ends the reconcile run before it removes anything. A correction moves the plays of a file that was a title's only copy, drops the list entries only that copy made, and writes both with the copy in one transaction (`docs/modules/correcting.md`).
- The setup gate: until `Store::setup_finished_at` is set, the list rules, both watchlist jobs, the upgrade pass, dedup removals, the same-hash duplicate deletion, every new fetch and `observe`'s reap of a dead or stuck `Verified` copy stay off. Only work already begun still deletes: `observe` settles `Pending` copies (one it rejects is deleted, not replaced), and the staging sweep deletes torrents added and never recorded.
- Nothing takes a release for a title a correction moved one of its files away from (`Store::corrected_away_from`, read where the blacklist is read by `acquire` and every upgrade staging site, and never written to the blacklist), and a check of a corrected copy reads its correction and not its file's name (`corrections::checked_file`). A release whose corrections row does not decode is not placed, served or fetched, and only a corrections table that cannot be read at all stops every search.
- Nothing fetches or stages a release for a title or episode an admin turned it away for (`Store::try_turned_away`). Acquire, every upgrade staging site, the reconcile and episode planners, `observe`'s slot writes, the account move, dedup and the selection repoint read the table; the account mirror does not. A read that fails fetches and stages nothing.
- A file's languages come before its quality (`languages::Judged`, read with the picks by `selection::DecidedTables::read`). A copy with the wrong sound serves only when no other can, and only a checked copy makes it redundant, a day after its read when it was added by hand. A file due to be read makes no copy redundant, and an unchecked one no checked copy. Neither dedup nor a swap removes a kept file's torrent. The upgrade pass replaces a file with the wrong sound, or a copy of a kind marked "Never", by any allowed release, whatever its points. A pass adopts at most 20 releases whatever for, a pack or a gathered season counting as one, stages at most 60, and takes a pack only once every file of it placed on an episode has been read and those the swap puts in a slot have passed. For a day after a language setting or the points (`points.rs`) changed no slot moves, the pass stages nothing and neither dedup nor a swap deletes.
- Fetches are paced: a reconcile or episode run starts at most `FETCH_BUDGET_PER_RUN` searches, UI-added titles first, and a search that found nothing waits a day, then a week.
- Runs that list the debrid account then write or delete hold `AppState::run_gate` for reading, new jobs too; `jellyfin_gate` does the same for Jellyfin. Dedup, the upgrade pass's prunes and a pick's swap also hold `AppState::redundant_removal` (ruling 27). Each removal claims its release right before its delete (`Store::claim_for_removal`): a correction of a claimed release is refused as changed, and a correction written during a pass puts off the rest of that pass's deletes.
- Episode codes are parsed in one place, `vfs::parse_se_all`, so the VFS and the engine agree on which file supplies which episode.
- Episodes are named by TMDB's number everywhere. Only `scraper::NumberedScraper` translates a search into the search's (IMDb's) numbering, and file names become episodes only through `numbering::read` (a test in `mapper.rs` checks the callers; `docs/modules/numbering.md`).
- A new translation comes into force only through `renumber::Refresher::place_again`, which places the show's copies by it, deletes nothing and waits while a torrent of the show is read. Until then the episode monitor and the upgrade pass fetch nothing of the show, and no scan, account mirror or account move writes a record by numbers no longer in force (`docs/modules/renumber.md`).
- Logs never carry a token, the token-bearing scraper URL or a CDN URL, and name a release by the first eight characters of its hash (`short_hash`; a test in `mapper.rs` checks every log call that names a hash).

## Development process

Test-driven development is required. For a feature or a bug fix, write a failing test first that captures the expected behaviour, write the minimum code to make it pass, refactor while the tests stay green, and run `cargo test` after every change.

Before every commit, run the lint gate:

```bash
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
```

If `cargo fmt --check` fails, run `cargo fmt`; do not hand-format around it. CI lints on the latest stable Rust, so keep the local toolchain current (`rustup update stable`). `rust-version` in Cargo.toml, the Dockerfile `FROM` line and the CI `msrv` job's toolchain are bumped together.

Then run the commit gate. Do not commit if any test fails.

```bash
cargo test --locked
# Only when the commit changes the web UI (src/ui/, ui-tests/, docs/clickthrough.md): the browser tests of the pages it alters.
# A page's own file under src/ui/pages/, or a spec: the tests that name the page, in the four browsers.
UI_TESTS_ARGS='--grep=/(copy|title)/i' cargo test --lib ui::browser -- --ignored --show-output
# A file every page shares (the model, the stylesheet, the fixtures, ui-tests/lib/): every test, in Chromium alone.
UI_TESTS_ARGS=--project=chromium cargo test --lib ui::browser -- --ignored --show-output
```

Before a merge into `v2` or `main`, run the merge gate once on the tree to be merged:

```bash
# Blank the token of a provider whose account is inactive first, e.g. `export RD_API_TOKEN=`.
# A set token the provider rejects fails the gate.
# --show-output prints a passing test's stderr, so a cleanup WARNING (see below) is visible.
cargo test --locked \
  && cargo test --test lifecycle_test -- --ignored --show-output \
  && cargo test --test probe_integration_test -- --ignored --show-output \
  && cargo test --test repair_integration_test -- --ignored --show-output \
  && INTEGRATION_TEST_LIMIT=10 cargo test --test integration_test -- --ignored \
  && cargo test --lib ui::browser -- --ignored --show-output
```

The owner split the gate in two on 14 December 2026, because the whole browser suite takes over 20 minutes; `docs/development.md` says which browser tests a commit runs.
The live binaries share the provider accounts and their rate limits, so they run one after another. `lifecycle_test`, `probe_integration_test` and `repair_integration_test` add and delete a Creative-Commons *Sintel* torrent in whatever account the token names and clean up after themselves; if a `WARNING: live-test cleanup may have left a torrent behind` line appears on stderr, delete the torrent it names by hand. `integration_test` only reads the account. A provider whose token is unset or blank is skipped. `ui::browser` loads the pages in real browsers and needs only Docker.

When adding or changing a feature, update the integration tests to cover the new behaviour. They are the final gate before a merge.

When a commit changes Cargo.lock, run `cargo audit --deny warnings` and regenerate THIRD-PARTY-NOTICES with cargo-about 0.9.3, the version CI pins. The file is generated, never hand-edited, and CI diffs it:

```bash
cargo about generate --offline --locked -o THIRD-PARTY-NOTICES about.hbs
```

Keep the documentation current in the same commit as the code. A change a user can see goes in `README.md`. A behaviour change goes in the module's page under `docs/modules/` and, where one covers it, the `docs/design/` page. A new module gets a page there and a row in the module table in `docs/architecture.md`. A setting goes in `docs/configuration.md` and the README table. This file is loaded into every session, so it stays a summary of about 2,000 words: change it only for a new module, page, command, setting or cross-cutting rule, in a line or two, and put the detail in `docs/`.

Don't share a `CARGO_TARGET_DIR` between git worktrees of this repo. The root package's artifacts get identical names, so one worktree's `cargo test` can run a test binary built from another worktree's sources.
