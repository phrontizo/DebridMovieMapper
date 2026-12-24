# Development

The lint gate and the test gate commands are in `CLAUDE.md`, under "Development process".
This page holds the notes behind them, and the annotated commands.

## Commands

```bash
# Build
cargo build --release

# Run locally. The binary loads .env from the working directory (or a parent) through dotenvy, and
# an exported value wins, even a blank one. Setting both provider tokens stops a start that seeds
# a database with no settings, so with a TorBox key in .env, blank RD_API_TOKEN or use the
# TORBOX_API_KEY form below. With no token and no key at all the service starts too, and setup at
# http://localhost:8080/ui asks for them.
# A .env value containing spaces must be quoted (SOME_SETTING="two words"): a line dotenvy
# can't parse stops startup with a Configuration error.
# A local run is a full instance acting on the configured account: it mirrors every torrent, observe
# reaps and re-acquires, and once the UPGRADE_IDLE_SECS grace is over the same-hash duplicate
# deletion, dedup (DEDUP_REMOVE_DUPLICATES defaults to true) and the upgrade pass delete torrents
# (the upgrade pass stages releases and prunes the copies they replace). Never run it against a
# debrid account another deployment manages. For a smoke run use a test account,
# UPGRADE_INTERVAL_SECS=0 and a scratch DB_PATH under target/ (or named metadata.db*), where
# .gitignore covers it: the file holds the account's library, the users' lists and the settings,
# with the tokens, the keys and the release search and proxy addresses. Every setting but DB_PATH,
# PORT, RUST_LOG, UI_ALLOWED_HOSTS and the two RESET_PASSWORD ones is read from the environment
# only into a database that has no settings yet, so a DB_PATH used before keeps the settings of
# its first run (docs/modules/settings.md).
RD_API_TOKEN=<token> TMDB_API_KEY=<key> cargo run
RD_API_TOKEN= TORBOX_API_KEY=<test-account-key> TMDB_API_KEY=<key> DB_PATH=target/smoke.db UPGRADE_INTERVAL_SECS=0 cargo run

# Run unit tests (no API tokens needed)
cargo test

# Run a single test
cargo test <test_name>

# Live integration tests: run them per binary, as in the merge gate in CLAUDE.md.
# Never run `cargo test -- --ignored` across all binaries: #[ignore] tests call live services, several
# add and delete torrents on the configured debrid account, and some scan the whole library.
# They need TMDB_API_KEY plus RD_API_TOKEN and/or TORBOX_API_KEY; a test whose provider token is unset
# or blank skips. Blank the token of a provider whose account is inactive, e.g. prefix them with
# RD_API_TOKEN= (see the gate). --show-output prints a passing test's stderr, where a cleanup WARNING goes.
cargo test --test lifecycle_test -- --ignored --show-output

# Live-TMDB identification regression tests in the library crate (read-only; TMDB_API_KEY only).
# Name the module: the library's other ignored test is the browser suite below, which starts Docker.
cargo test --lib identification -- --ignored

# The browser suite: the web UI's pages in Chromium, Firefox and WebKit, with Playwright in Docker
# (see "Browser suite" below). It needs Docker and nothing else. A commit runs a part of it, and the
# whole of it is the merge gate's last step.
cargo test --lib ui::browser -- --ignored --show-output

# Read-only live identification and VFS test against every configured provider
# (INTEGRATION_TEST_LIMIT, read only by integration_test, caps the torrents identified per account)
INTEGRATION_TEST_LIMIT=10 cargo test --test integration_test -- --ignored

# Read-only live test of the Jellyfin reads (JELLYFIN_URL and JELLYFIN_API_KEY; not part of the gate).
# Its one write skips unless JELLYFIN_LIVE_WRITE=1 is set, so this command stays read-only.
cargo test --test jellyfin_live_test -- --ignored --show-output

# Acquisition is driven by the watchlists in the database (the temporary --acquire CLI was removed
# in SP2): the reconcile job fetches listed movies and the episode monitor the episodes of listed
# shows. A torrent is removed once a title it holds has been on no list for REMOVAL_DELAY_SECS and
# no title it holds is kept, and a title a hand-added torrent holds that is on no list with no
# leaving time goes on the designated user's list. The account mirror, dedup, the
# selection repoint and the upgrade engine (unless UPGRADE_INTERVAL_SECS=0) act on what is already
# in the account, and observe replaces a torrent the debrid service reports dead, or one that has
# not finished and has had nothing arrive for STALL_TIMEOUT_SECS, when its record names a movie or
# an episode (such an account-mirror show torrent, whose record names no episode, is deleted with
# no replacement).
# Until first-start setup is finished nothing is fetched, and the list rules, the upgrade pass,
# dedup removals, the same-hash duplicate deletion and observe's reap of a dead or stuck checked
# copy wait. Only
# observe's settling of an acquisition in flight (a rejected one is deleted, not replaced) and the
# staging sweep still delete. Open http://localhost:8080/ui to run setup on a scratch DB_PATH, and
# sign in there afterwards.

# Docker (single platform, local)
docker build -t debridmoviemapper .

# Release: bump `version` in Cargo.toml to X.Y.Z, run `cargo build` (it refreshes Cargo.lock), commit,
# then push a matching tag. release.yml rejects a tag that differs from Cargo.toml's version. It builds
# and pushes to ghcr.io (and to Docker Hub when its secret is set); a pre-release tag (vX.Y.Z-rc.N)
# publishes only its own version tag, never moves :latest, and creates a GitHub pre-release that is
# never marked Latest. Pushes to main / v2 publish :edge / :v2edge.
git tag vX.Y.Z && git push origin vX.Y.Z

# Start full stack (WebDAV + rclone + Jellyfin)
mkdir -p rclone && chown 65534:65534 rclone
# compose.yml runs the published :latest image (the last release tag), not the image built above.
# To run this checkout, add a compose.override.yml (git-ignored) with
# `services: { debridmoviemapper: { build: ., image: debridmoviemapper } }` and run
# `docker compose up -d --build`. To run the published v2 development build instead, override only
# `image:` there, with ghcr.io/phrontizo/debridmoviemapper:v2edge.
docker compose up -d
```

## Lint gate

**Before every commit, run the lint gate (fmt + clippy, as in CI's `lint` job; that job also checks THIRD-PARTY-NOTICES, see below):**

The command is in `CLAUDE.md`, under "Development process".

CI runs these on the latest stable Rust (`dtolnay/rust-toolchain@stable`), and each new stable can add clippy lints — so keep your local toolchain current (`rustup update stable`), otherwise lint can pass locally yet fail in CI on a lint your older clippy doesn't have.
Cargo.toml's `rust-version` (1.96) matches the Dockerfile builder (`rust:1.96-slim`), so clippy's `incompatible_msrv` lint fails the lint job on a std API newer than the image's compiler.
CI's `msrv` job runs `cargo check --locked --all-targets` on that same toolchain (`dtolnay/rust-toolchain@1.96`), so a dependency or language feature newer than the builder fails the pull request, before it can break the post-merge Docker build.
Cargo.toml also sets `resolver = "3"`, so `cargo update` and Dependabot prefer dependency versions compatible with `rust-version`.
Bump the three together: `rust-version`, the Dockerfile `FROM` line and the `msrv` job's toolchain.
If `cargo fmt --check` fails, run `cargo fmt` to fix; do not hand-format around it.
When the commit touches Cargo.lock, also run the lint job's notices check (it writes to a scratch directory, never the repo):
```bash
cargo about generate --offline --locked -o "${TMPDIR:-/tmp}/THIRD-PARTY-NOTICES" about.hbs \
  && diff -u THIRD-PARTY-NOTICES "${TMPDIR:-/tmp}/THIRD-PARTY-NOTICES"
```

## Advisory audit

**Advisory audit:** `.github/workflows/audit.yml` runs `cargo audit --deny warnings` (RustSec vulnerabilities, yanked and unmaintained crates) on every push and pull request to main and v2, and weekly (Mondays 06:00 UTC).
The weekly run uses main's copy of the file, so it audits both lines' lockfiles only once the file is on main.
It is a separate workflow, so an advisory never blocks lint, test or publish.
Dependabot alerts cover only main's Cargo.lock, and dependabot.yml takes effect only from main.
Run `cargo audit --deny warnings` locally after a dependency change.
An advisory with no fix is ignored by id in `.cargo/audit.toml`, each entry with a comment that says why and when to remove it.
`RUSTSEC-2026-0543` (chrono is unmaintained) is listed there because `dav-server` depends on chrono, 0.12.0 included, so chrono stays in Cargo.lock whatever this crate uses for its own dates.

## Test gate

**Before every commit, run the commit gate: the unit suite and, when the commit changes the web UI, the browser tests of the pages it alters.**
**Before a merge into `v2` or `main`, run the merge gate once on the tree to be merged: the unit suite, the live integration binaries and the whole browser suite.**
The owner split the gate in two on 14 December 2026.
Until then the whole gate ran before every commit, and the browser suite took 22 to 25 minutes of each run.
"Which browser tests a commit runs", under "Browser suite" below, says how to pick a commit's tests.
The live binaries run for every configured provider.

Both commands are in `CLAUDE.md`, under "Development process".

Integration test binaries must run sequentially (not `-- --ignored` on all at once) because they share the live provider accounts and their rate limits, and the ignored set also holds full-library scans.
The live provider tests skip a provider whose token is unset or blank, so configure only the providers you hold a live account for and blank a lapsed token (dotenvy doesn't override an exported value).
They read every token and key from the environment and `.env` (`common::token`), never from a database's settings record, so a token kept only on a deployment's Settings page has to be in `.env` or the environment for the gate to test that provider.
A test that needs a settings record, such as the account move's in `lifecycle_test`, builds one in its own temporary store from the token it read.
`repair_integration_test` repairs live on both providers.
The `protect_id` path (a transient failure after a same-id re-add) is covered only by `MockProvider` unit tests in `repair.rs`.
The merge gate's last step is the whole browser suite (below), which reaches no live service and needs Docker.
Do not commit, and do not merge, if any test of its gate fails.
(CI and the Docker build run with `--locked` — if you bump `Cargo.toml`, run `cargo test --locked` / `cargo build --locked` locally too so a stale `Cargo.lock` is caught before CI rather than silently updated.)
- `lifecycle_test` is the cross-provider add→appears→delete→disappears check, plus per-provider `lifecycle_acquire_sintel_by_imdb_real_debrid` / `lifecycle_acquire_sintel_by_imdb_torbox` tests (sharing `run_acquire`) that exercise the SP1 `AcquisitionEngine` end-to-end against each live provider.
  With both tokens set, both providers' acquire tests run; they don't go through `choose_provider`, which refuses that combination.
  It runs against **both** Real-Debrid and TorBox, **modifying the live account** (adds and deletes a Creative-Commons *Sintel* torrent, cleaning up after itself).
  Each provider's sub-test **skips** if its token (`RD_API_TOKEN` / `TORBOX_API_KEY`) is unset or blank, so it is safe to run with only one provider configured.
  The binary's tests hold a shared mutex (`LIVE_ACCOUNT`), so the default parallel harness never has two of them adding and deleting Sintel in one account, and they clean up through `common::with_cleanup`, which also runs when an assertion fails.
  A cleanup first deletes the torrent ids the body recorded (`common::AddedIds`: `add_magnet`'s id, or for `run_acquire` and `run_watchlist` the ids of the listed torrents of its store's Sintel records), then sweeps by hash with up to 3 listings 2 s apart (`common::delete_ids_then_sweep`), so a lagging TorBox listing doesn't leave a Sintel copy behind.
  It never deletes a torrent twice: an id the body deleted itself (the lifecycle delete step, a release `observe` rejected, the original a Real-Debrid repair replaced, the copy the watchlist test's removing run deleted) is dropped from `AddedIds` (`common::forget_added_id`), and a torrent the cleanup deleted that a lagging listing still shows is only listed again, since TorBox answers a delete of an id already deleted with `500 DATABASE_ERROR`, which its client retries five times.
  It prints `WARNING: live-test cleanup may have left a torrent behind: …` on stderr naming any hash or id it couldn't confirm gone (one it deleted is marked "deleted but still listed").
  `probe_integration_test` and `repair_integration_test` use the same `cleanup_added`.
  Before it adds anything, each `lifecycle_test` test runs `common::preclean_sintel_candidates`.
  It scrapes Sintel (`common::SINTEL_IMDB`, tt1727587) with the provider's Torrentio scraper (or `SCRAPER_ADDON_URL`), lists the account, and deletes every torrent with `SINTEL_HASH` and every scraped Sintel release whose name mentions Sintel, naming each in a WARNING on stderr.
  A scraped release whose name does not mention Sintel is only named, never deleted.
  Without this, a Sintel release a killed acquire run left stayed in the shared account for good: the next run's fresh store does not own it, so its acquire skips it and adds another release.
  A failed scrape still deletes `SINTEL_HASH`, and a failed listing still sweeps it.
  The live gate adds and deletes Sintel in whatever account the token names, and a deployment sharing that account mirrors the copy (and notifies Jellyfin) while the tests run.
  If a cleanup WARNING appears, delete the named torrent by hand; that deployment's mirror reaper then drops its record on its next daily prune.
  A torrent that is also named in an `own-adds-only test provider: refused` line was not added by the test, so leave it in the account.
  Better still, run the gate against a separate test account. libtest captures a passing test's stderr, so these WARNINGs show only with `--show-output` (which the gate passes) or `--nocapture`.
  Each `lifecycle_acquire_sintel_by_imdb_*` test drives `observe` until it has settled the acquired torrent's record (`Store::get_torrent`) as `Verified`, and asserts that a selection slot names that torrent.
  It then builds its VFS from the acquired torrent alone and asserts that torrent is under `Movies/`; with a provider token set, a missing `TMDB_API_KEY` or a TMDB failure fails it.
  Right after an add, TorBox's backend can be briefly inconsistent: the listing may leave out a torrent whose own lookup already reports `downloaded` (the same lag behind its spurious `mylist?id=` 404s).
  So the "appears in get_torrents()" step polls the listing every 2 s for up to 30 s (`common::poll_until_listed`), and its failure message says whether the listings errored or left the torrent out; `find_ids_by_hash` returns the listing error instead of reading it as no torrent.
  `lifecycle_watchlist_sintel_real_debrid` / `lifecycle_watchlist_sintel_torbox` (sharing `run_watchlist`) test the watchlist path against each live provider.
  Each finishes setup with one admin in a new, empty temporary store, puts Sintel on the admin's list, and runs `tasks::reconcile_wanted`, which adds one Sintel release to the account.
  It drives `observe` until that torrent's record is `Verified` and takes the entry off the list.
  A run with a removal delay of 86,400 s then has to keep the copy: it stays owned and listed, and nothing is deleted.
  A last run with a removal delay of 0 (the `REMOVAL_DELAY_SECS` of `WatchlistRun::config`) deletes the copy.
  A removing run deletes every listed torrent whose record holds a title due for removal and no title that is kept, so the test never mirrors the account into its store and runs no scan tick, account mirror, dedup, upgrade or selection pass.
  Right before the removing run, a guard asserts that the store holds exactly one owned record (Sintel's, with the hash the first run fetched) and that the copy is listed under ids this run's adds returned.
  If the guard fails, the test panics before the removing run, and the cleanup deletes only Sintel's copies.
  Every call except the pre-clean's goes through `common::OwnAddsOnlyProvider`, which records the deletes it lets through and refuses to delete or select files on a torrent this run did not add.
  The test seeds it with one listing right after the pre-clean, and it remembers every id its listings show.
  An add that returns one of those ids (TorBox answers an add of a hash already in the account with that torrent's id) is recorded as adopted, and the torrent stays one this run may not change.
  So the engine, the three reconcile runs, the `observe` loop and the cleanup can delete or select files on only an id that an add of this run returned and that no listing had shown before that add.
  `execute_remove` deletes only what its own listing shows and forgets the record either way, so a later listing without the copy proves nothing on its own.
  The test therefore asserts that the removing run's deletes are exactly the copy's listed ids.
  It then waits up to 30 s for the listing to drop the copy (`common::poll_until_gone`), checks that the store no longer owns it, and asserts that the wrapper refused and adopted nothing.
  `lifecycle_move_brings_sintel_over_real_debrid` / `lifecycle_move_brings_sintel_over_torbox` (sharing `run_move`) test one run of a move to another debrid account (`account_move::run_once`) against each live provider, as though the account in `.env` were the move's new one.
  Each builds the service's `AppState` over a new, empty temporary store from a settings record holding the provider's token, which makes the one provider client the test uses, puts Sintel on a list, and stores a move's state with Sintel's release (`SINTEL_HASH`) waiting, noted by `account_move::plan` from Sintel's record as a copy DMM fetched.
  The holder (`connections.provider`) then holds that client wrapped in `common::OwnAddsOnlyProvider`, still the one client, which records the id of every add the run makes and refuses to delete anything the run did not add; the pre-clean and the cleanup go to the client itself.
  After the pre-clean, the run must handle that one release: it adds one torrent, Sintel is listed in the account and recorded as a copy still being checked (`Pending`), with no staging intent left open and the release still waiting for its check.
  The cleanup deletes every id the wrapper recorded, whatever a listing shows, then sweeps by Sintel's hash (`common::delete_added_then_sweep`); when it cannot confirm Sintel gone, including a recorded id none of whose deletes succeeded, it prints the usual `WARNING: live-test cleanup may have left a torrent behind` line.
  The test never starts a move, so it changes no record of the account's other copies, adds nothing but Sintel and deletes nothing but Sintel in its cleanup.
  The reconcile job removes no torrent in the account whose files DMM has not read yet (`keeping::list_rule_removals`), and only a scan tick places them.
  So the test places the files of its own copy and of no other torrent, as a tick would: `placing::place_torrent` with the request the copy was fetched for, which places the checked file on Sintel with no TMDB search, written with `Store::update_torrent`.
  The cleanup deletes by id the recorded torrents of the store's Sintel records, then sweeps the hashes of those records and the hash the first run fetched, since the removing run drops that copy's record.
  It never sweeps a record of another title.
  These tests take `LIVE_ACCOUNT` like the binary's other tests, so no other test adds or deletes Sintel in the account while they run.
- `repair_integration_test` runs against every configured provider (each provider's tests skip when its token is unset or blank) and **modifies the live account**.
  `test_instant_repair_of_sintel_real_debrid` / `_torbox` add the Creative-Commons *Sintel* torrent, wait until the listing shows it (`common::poll_until_listed`, since TorBox's listing lags an add and its re-add recovers an existing hash through the listing), mark it broken, instant-repair it and delete every Sintel copy afterwards, also when the test fails.
  On Real-Debrid the repair re-adds the hash under a new id, and the test checks that the original is deleted.
  On TorBox the re-add returns the existing torrent, and the test checks that the repaired torrent kept its id and still exists (its lookup retries TorBox's spurious `mylist?id=` 404).
  Neither test ever repairs one of the account's own torrents.
  `test_broken_torrents_hidden_from_webdav_real_debrid` / `_torbox` only read the account, through `common::ReadOnlyProvider`.
- `integration_test` runs against every configured provider (Real-Debrid with `RD_API_TOKEN`, TorBox with `TORBOX_API_KEY`; a blank token counts as unset) and needs `TMDB_API_KEY`; its tests of an account skip when neither token is set, and the three tests of the episode numbering at the end of this entry run either way.
  It only reads the account: every call goes through `common::ReadOnlyProvider`.
  `INTEGRATION_TEST_LIMIT=N` caps the torrents identified in each account.
  Each provider's identifications are cached through `Store` at `$CARGO_TARGET_TMPDIR/integration_test_cache_<provider>.redb` (`real-debrid` or `torbox`, since torrent ids are per provider), never in the service's `metadata.db`.
  A failed TMDB search (`tmdb_client::track_search_failures`) fails the run and is never cached, as in the scan loop, and a torrent cached as unidentified is identified again on every run, so a fallback cached during an outage heals.
  An identified torrent whose cached file list holds no streamable video file (a TorBox torrent cached while it listed `files: null`, or while its cache had lapsed) has its files looked up again on each run.
  A fresh list that holds one replaces the cached list, and the identification is kept.
  A lookup that fails or still lists none keeps the cached entry, so the completeness check never covers such a torrent with no files for good.
  A torrent lookup that answers 404 is retried after 1, 2 and 4 s (TorBox's spurious `mylist?id=` 404s).
  The checks then read each torrent as the scan shows one it has no record of: its files placed by `placing::place_torrent`, which searches TMDB afresh on every run, and the trees built by `DebridVfs::build_placed` (`placed_as_the_scan_places`); a TMDB search that fails while placing fails the run too.
  A torrent counts as identified when a file of it is placed on a title or beside one.
  Its `test_vfs_completeness` checks the VFS against what the build is meant to show with no managed selection: one copy per movie, and each distinct episode file name once per season folder of a show (the build it checks serves original names), each file in the folder of the title it is placed on or beside (`placed_group`).
  `test_vfs_canonical_names` builds the same library with canonical episode names and fails when an episode the original names show (by its first `SxxEyy` code) has no file in that season folder, or a canonical name's code names another season; the offline `canonical_names_lose_no_episode_of_the_sample_library` runs the same check.
  A copy counts as hidden only when the season folder it belongs in already shows a file of that name, so a build that drops `Season 02/01.mkv` is not excused by `Season 01/01.mkv`.
  The test restates the build's season rule in `season_folder`, and the offline `season_folder_agrees_with_the_build` pins it to the build's placement.
  Other copies count as hidden by design, and selected video files without a positional link (selected-file/link-count mismatch) are counted separately and tolerated up to 20%; a torrent with no links at all (TorBox, which resolves by id) counts as streamable.
  Any other missing file fails it.
  `check_completeness`, the cache rules and the 404 retry are unit-tested offline in the same file, against a fictional `FakeAccount`.
  `the_account_id_is_stable_across_two_reads` reads the account's id (`DebridProvider::account_id`) twice for each provider whose token is set and checks the two reads agree.
  The id names a person's account, so the test prints only "<provider>: ok" (such as "torbox: ok") and no message formats the id.
  While the gate runs with `RD_API_TOKEN` blank, on Real-Debrid only the loopback tests in `rd_client.rs` cover the read.
  Three tests of the episode numbering read no account and run whether or not a provider token is set.
  `cinemeta_live_money_heist` needs `TMDB_API_KEY`: it reads Money Heist's episodes from Cinemeta and TMDB, and checks that the translation drawn from them asks TMDB's S03E09 as the search's S05E09 and finds 26 episodes in both.
  `cinemeta_live_search_finds_money_heist_by_name` needs no key: it searches Cinemeta's catalogue for "Money Heist", as a title TMDB gives no IMDb id is looked up (rule 14), and checks that the results hold `tt6468322` and that its record names TMDB's 71446.
  `torrentio_live_answers_money_heist_by_the_searchs_number` needs `TMDB_API_KEY`: it draws the same translation, puts it in force in a scratch `Store`, and searches for TMDB's S03E09 through `NumberedScraper`.
  It checks that Torrentio is asked for S05E09 and answers with more than one release, at least one named S05E09.
  It searches through the configured provider's address (`SCRAPER_ADDON_URL`, or Torrentio with the provider's token) when a token is set, else through Torrentio's plain address, and adds nothing to any account.
- `probe_integration_test` probes a cached *Sintel* file through BOTH providers' CDNs and asserts the probe reaches a verdict without deferring, guarding the 206/200 range-response handling.
  It also asserts that a sound track was read, so that `languages::judge` can judge the file.
  It runs RD + TorBox, each skips if its token is unset or blank, and it cleans up after itself.

## Supplementary test files

**Additional integration test files** (all `#[ignore]`, require API tokens): `test_all_rd_torrents.rs`, `test_short_titles.rs`, `test_media_generation.rs`, `video_player_simulation.rs`, `sp1_live_test.rs` (live Torrentio scraper smoke, incl. `scraper_live_through_http_proxy` which validates `SCRAPER_PROXY_URL` against a real proxy — negative control + positive case, the latter skipped when the proxy isn't routable).
These are supplementary and part of neither gate.
`jellyfin_live_test.rs` checks `JellyfinClient` against the Jellyfin server in `JELLYFIN_URL`, with the key in `JELLYFIN_API_KEY`, and skips when either is unset or blank.
Its reads send only `GET /Users`, `GET /Items` and `GET /System/Info`, and it never signs in, so `authenticate` is covered by the loopback tests alone.
One test writes, `a_played_item_marked_played_again_with_its_own_date_reads_back_the_same`, and it skips with a line saying so unless `JELLYFIN_LIVE_WRITE=1` is set, so the command above runs every ignored test of the file and stays read-only.
Set the variable on the command line for that one test, never in `.env`: `JELLYFIN_LIVE_WRITE=1 cargo test --test jellyfin_live_test -- --ignored --exact a_played_item_marked_played_again_with_its_own_date_reads_back_the_same --show-output`.
For the first user the server lists, it takes an item that user has already played, with a date and no resume position, marks it played again with that date (`JellyfinClient::mark_played`), reads it back and checks it is still played with that date to the second; if it is not, it sends the date once more and fails.
The write can change only the part of a second the stored date had.
It is that narrow because the server may be a household's, reporting plays to a deployment in use: it never marks an unplayed item, which would take a film off its user's list there, never sets a position and never marks anything unplayed, and it skips when no such item exists.
It prints "ok" or its skip line, and nothing about the server.
`set_resume` has no live test; the loopback tests cover both writes.
`jellyfin_reads_users_and_the_first_users_items` lists the users and reads the first user's movies and episodes.
It checks that it read as many items as the server's `TotalRecordCount`, none of them twice, and that `user_item` agrees with the listing for one movie and one episode.
The server may be someone's home server, so the test prints counts only: users, and per kind how many items carry a TMDB id, a path, a path under `JELLYFIN_RCLONE_MOUNT_PATH`, a played mark, a resume position and a last-played time.
It never prints a name, a title, an id, a path, a date or the server's address, and its failure messages leave out the URL a request error would carry.
`the_server_id_is_stable_across_two_reads` reads the server's id (`JellyfinClient::server_id`) twice, checks the two reads agree, and prints "ok" alone; no message formats the id.
It is part of neither gate.
`cargo test --lib identification -- --ignored` runs the 10 live-TMDB identification regression tests in `src/identification.rs` (short-title disambiguation, collection-prefix stripping; the absolute-episode pack check is the offline `a_dash_coded_season_pack_is_identified_by_its_show_name`).
They are read-only and need only `TMDB_API_KEY` (they panic without it rather than skip); run them when changing `identification.rs`.
They load `.env` through `crate::config::load_dotenv()`, so a `.env` it can't load fails them.
The library holds one more ignored test, the browser suite's, so `cargo test --lib -- --ignored` with no name runs the suite in Docker as well as these.
`test_all_rd_torrents.rs` and `test_media_generation.rs` skip when `RD_API_TOKEN` is unset or blank.
`video_player_simulation.rs` only reads the account: every provider call goes through `common::ReadOnlyProvider`, which refuses `add_magnet`/`select_files`/`delete_torrent`, so the instant repair a failed read would trigger can't re-add (TorBox) or delete (Real-Debrid) a library torrent; such a read fails instead.
Helpers shared by the live test binaries (`SINTEL_HASH`, `SINTEL_IMDB`, `ReadOnlyProvider`, `load_env`, `token`, `tmdb_client`, `find_ids_by_hash`, `INFO_NOT_FOUND_BACKOFF` (the 1/2/4 s 404 retry passed to `torrent_info_retrying_not_found`), the per-provider `label`/`token_var`/`client`/`provider_token`/`provider` (the token lookup with its skip line, and the client construction), `poll_until_listed`, `cleanup_by_hash`/`delete_by_hashes`/`cleanup_added`/`delete_ids_then_sweep` (with `AddedIds`/`record_added_id`/`forget_added_id`), `with_cleanup`, `preclean_sintel_candidates` (with the pure `sintel_leftovers`), `add_sintel_downloaded`, which takes an `&AddedIds` and records the new id right after the add, `encode_path_preserve_slashes`) live in `tests/common/mod.rs`.
Every live test binary loads `.env` through `common::load_env` / `common::token` (enforced by `config::tests::live_tests_load_env_only_through_load_dotenv`, which also scans `src/*.rs` bar config.rs), so a `.env` line dotenvy can't parse fails the live tests instead of letting a test whose token sits below it skip and pass.

## Browser suite

`cargo test --lib ui::browser -- --ignored --show-output` loads the web UI's pages in real browsers.
It needs Docker on Linux and nothing else: Node, Playwright and the browsers live in an image, and none of them lands on the host or in the repository's tree.
The image runs with `--network host`, which reaches the host's loopback only on Linux.
The first run needs the network, to pull the base image (2.3 GB) and the two npm packages; later runs build from Docker's cache in seconds.
The ignored test `ui::browser::the_pages_work_in_real_browsers` first checks that the `docker` program runs and its daemon answers, and fails with one sentence when either does not.
It then serves the pages from fixtures on loopback, builds the image from `ui-tests/`, tagged `dmm-ui-tests`, and runs it by the id the build wrote to `target/ui-tests/image-id`, so two checkouts that run the suite at once each run their own specs.
The container runs with `--network host`, `--shm-size=1g` for Chromium, and as the invoking user, so the browsers reach the fixtures at `127.0.0.1` and everything the run writes belongs to that user.
The output of Docker and of Playwright passes through, and the test fails with one sentence that names the step and its exit status: the build, Docker starting the container (exit status 125 to 127), or the suite.
The image stays in Docker's store: `docker image rm dmm-ui-tests` removes the last build.
The earlier builds stay in the store untagged; `docker image prune` removes them, and with them every other untagged image on the machine, whatever made it.
`docs/modules/ui.md` describes the fixtures and what the specs check.

`ui-tests/` holds the `Dockerfile`, `package.json` and its lock, `playwright.config.js`, the shared helpers in `lib/` and the specs in `specs/`, all plain JavaScript modules with no build step.
The image is built from `mcr.microsoft.com/playwright:v1.65.1-noble`, pinned by its digest as well, and `package.json` pins `@playwright/test` to the same release, 1.65.1, beside `@axe-core/playwright` 4.14.1, which `npm ci --ignore-scripts` installs while the image builds.
To move to a newer Playwright, change the image's tag and digest and the version in `package.json` together, then write the lock again inside the new image: `docker run --rm -v "$PWD/ui-tests":/w -w /w --user "$(id -u):$(id -g)" -e HOME=/tmp mcr.microsoft.com/playwright:<tag> npm install --package-lock-only --ignore-scripts`.
`docker image inspect mcr.microsoft.com/playwright:<tag> --format '{{json .RepoDigests}}'` gives the digest of an image pulled by its tag.
The root `.dockerignore` leaves `ui-tests/` out of the product's build context, and the product's `Dockerfile` copies nothing from it.

Every spec runs in four projects.
`chromium` and `firefox` are desktops at 1280 by 800.
`iphone` is WebKit with Playwright's iPhone 13 profile: the phone's screen size, pixel density, touch input and Safari's user agent.
It is the nearest thing to Safari on an iPhone, but it is WebKit's Linux build, with no iOS system font, no iOS form controls and no Safari toolbar.
`android` is Chromium with Playwright's Pixel 10 profile, the newest Pixel profile of this release: an Android phone's screen size, pixel density, touch input and user agent.
It is Chrome's engine on Linux and not an Android device: there is no on-screen keyboard, no Android system font and no Android browser toolbar.
All four projects draw the pages in Liberation Sans, with its bold face for the weight of 600.
The pages ask for `system-ui`, and Chromium, Firefox and WebKit on Linux each resolve it by asking fontconfig for the generic sans-serif face.
In the Playwright image that face is WenQuanYi Zen Hei, which has no bold face, so `chromium` and `android` drew no weight of 600 at all, `iphone` thickened the strokes and `firefox` widened them.
`ui-tests/fonts.conf`, which the image copies to `/etc/fonts/local.conf`, puts Liberation Sans, already in the image, first for sans-serif; it needs no package and changes the image only, never the pages.
On a real device each browser draws the device's own face, so a measured height or width can be a pixel or two off a real phone's or desktop's.
WebKit also paints a select with a fill of its own that its computed style does not give, so on `iphone` the fill finding 2's spec reads for a select is not what is on screen; a select's edge there is its border, which it reads as on the other projects.
`app.js` listens for touches with a listener that does nothing, because Safari on an iPhone has shown a button's pressed state (`:active`) only on a page that does; no project can check that, since none is Safari on an iPhone, and no one has checked it on a device for these pages.

Everything the run writes goes under `target/ui-tests/` on the host.
`report/index.html` is Playwright's HTML report, with a trace and a screenshot of each test that failed; open it in a browser.
`results.json` holds the same in JSON, with the error of every test, also of one that failed as it was expected to.
`results/` holds the traces and the screenshots of failed tests that the report links.
`measure/<finding>-<project>.json` holds what the specs of the audit's findings measured: the failing colour pairs with their ratios, the nodes axe checked and those it could not by its reason, in each theme, and the lowest edge of each kind of control, the lowest height of each kind of control and the controls under 44 pixels on a phone or 32 on a desktop, the closest two buttons, what a phone shows of a title's page and how wide its poster is, the pages that scroll sideways and by how much, the controls a box that scrolls or clips sideways hides, the controls of the tables drawn as blocks that cannot be reached, how wide a window the users table needs, the fields of setup's connections screen, each page's filled buttons, how a button that waits looks and whether the page came back from the back-forward cache, the presses of setup's two-button form and of a title's add made before its page loaded, how many forms of each kind that waits were seen and any form on neither of the spec's lists, how much each waiting button grew at each width and where its edge moved or its row wrapped, each such button's width at rest with the script and without it, and on each page whether the page and its stylesheet had loaded, its pointer and width, and the button's padding, edge, face and whether it was hovered, held down or focused, what the availability line showed while it waited, when it was answered and when each kind of failure put its link back (`finding-7` and `finding-7-failures`), which pages showed a footer link and where it led (`finding-8` and `finding-8-signed-in`), how a button held down looks (`pressed-<project>.json`), how many rows of cards, names and years finding 41 of the follow-up measured and how many names it let through beside their posters, the space under a name of one line and of more by what comes under it, and any row whose names start at different heights, any name too low beside no poster of 44 by 44, any link wider than its words and any year outside its name (`followup-41`), each card name finding 3's specs let through beside its poster (`excused` in `finding-3` and `finding-3-desktop`), and where each landing of finding 42 put the card's notice, name and poster, where the notice should stand, how far the page could still scroll and the poster link's size (`followup-42-middle-*`, `followup-42-short-*` and `followup-42-rows`), with the height of each notice a card can carry after the household's longest name in a card 9 rem wide (`followup-42-room`).
For the follow-up's findings 35, 36 and 43 it also keeps each checkbox's edge, unticked and ticked, and its tick, among finding 2's lowest ratios; the landing on a low window of 740 by 340 (`followup-42-low-*`); the bar's height, rows and "Menu" at the project's width, the eight widths and 700, for an admin and a member (`followup-36-rows`), what "Menu" closed, open and closed again showed, with every control's box, the gaps between them and the current page's colour and weight (`followup-36-menu`), the bar above 48 rem on a desktop with the space after DMM's name (`followup-36-wide`), the bar on the two phones' first screens (`followup-36-first-screen`), the open group of a user with a name of 40 characters at 320 pixels, with the number of lines each control's words run on (`followup-36-long-name`), and what axe said of the bar, closed and open (`followup-36-axe`); a refused tick's box edge and its contrast (`followup-35-refused-box`), a box's focus ring (`followup-35-focus`) and its look under forced colours on chromium (`followup-35-forced`); every page's title with where DMM's name showed at each width (`followup-43-widths`) and on the pages drawn without the bar (`followup-43-no-bar`); and, with the clock the suite controls, how a stopped search and add stood when pressed, at 59 seconds and at 60.5 and whether a second press sent them (`followup-6-minute`), how setup's library step, marked to wait minutes, stood after two (`followup-6-long`), and a search's page as it arrived and two minutes later (`followup-6-arrived`).
For the second follow-up's findings 45 and 50 it keeps how "More results" stood at rest, waiting, when its press was sent, after each kind of `pageshow` and back in the history, with the boxes around it, the request it sent and its look in each theme (`followup-45`), how it stood stopped on its way at 59 and at 60.5 seconds and whether a second press was followed (`followup-45-minute`), and the space above and below a title's overview (`followup-50`).
`shots/<project>/<light|dark>/<page>.png` is a full-length screenshot of every page of the scenarios, in light and in dark, and on the two desktops `<page>-768.png` and `<page>-1024.png` are the two users pages, the Finished titles page and setup's library step at those widths; on `chromium` and `iphone`, `watchlist-rows.png` is the admin's My watchlist in the rows view, which no other screenshot shows; `<page>-notice.png` is each page that draws the notice of a change, with one (`library`, `library-kept`, `library-rows-kept` in the rows view, `library-short-kept` on a window of 360 by 560, `watchlist`, `watchlist-removed`, `search`, `title-listed` and `users`), and `<page>-notice-window.png` the same page as the window showed it where the browser landed, at the card the change was made from or at the top; `users-jellyfin-linking.png` is the window of the users page with Jellyfin while "Link" waits, and `search-more-searching.png` the window of the search page while "More results" waits; `collection-390.png`, `collection-rows-390.png`, `collection-added-390.png`, `collection-failing-390.png` and `collection-failing-notice-390.png` are a collection's page at a phone's width in every project, in the grid, in the rows, after its button added the rest of the films, and when TMDB gave no answer, without a notice and with one, so that a run in Chromium alone shows them, and `collection-added-1280.png` is the third at a desktop's width; `search-collection-*.png`, `search-collection-rows-*.png` and `title-in-a-collection-*.png` are a search that finds a collection, in the grid and in the rows, and the page of a film in one, at 1280 and 390 pixels in every project; and on `iphone`, `settings-box-focus.png` is a box of the Settings page with the keyboard's focus ring.
Those two screenshots are each taken on a page of its own, which the spec does not watch for violations of the content security policy: in WebKit, Playwright's screenshot adds a `<style>` element to the page, which the policy refuses, and the watch would report that refusal as the page's.
Every press the spec measures is made on a page it watches.
They are for people to look at with any image viewer, and nothing compares them with anything.
`image-id` is the id of the image the run built.
Each run first deletes the screenshots, the measurements and the record of every control pressed that the last run left.

`clickthrough.spec.js` is the walk the audit's finding 12 asked for, and `docs/modules/ui.md` says what it presses and what fails it.
It has a test for each page of the survey (`STOPS` in `lib/survey.js`), which presses every control of that page once, each from a scenario of its own.
Before each press it asks for every image of the page, a lazy one too, and waits until each has loaded or failed (`pageAtRest` in the spec, with `askForEveryImage` in `lib/survey.js`), and what goes wrong while it waits is the press's; if the images have not all done so five seconds after it asked, the press fails and names those still loading.
The wait is there because a press starts a navigation, which stops the posters still loading, among them the ones that scrolling the control into view has just asked for, and Firefox reports each one that holds part of its data as "Image corrupt or truncated" for the page left, which is no fault of the pages (task 11b of the follow-up).
It walks in light only: a theme changes nothing a press does, and the surveys look at every page in both themes.
The page's frame, the navigation with "Sign out" and the footer, is pressed on the first page of each scenario and person, and each other page of theirs is held to draw the same frame, by the words and addresses of its controls, rather than pressed again.
Each test keeps a part, `measure/clickthrough/<project>/NN-<page>.json`, where `NN` is the page's place in the survey, and once the run is over Playwright's global teardown, `lib/record.js`, joins each project's parts into `measure/clickthrough-<project>.json` and writes `target/ui-tests/clickthrough.md` from them.
For each press the file keeps the page, the control's kind, its whole words and what it stands beside, what was sent (the method, the path with a user's id as their name, and the names of the fields, never their values), the fields the walk typed in or chose, the status of each answer, where the browser ended up, with the fragment of the card a list change lands on, the page's heading, setup's step, notice and refusal there, the check the walk made and how the press ended, and how long it took.
The four projects' records must agree, so the page is one record for all of them; where one differs, the teardown writes `clickthrough-differences.txt`, which says where, and fails the run.

`docs/clickthrough.md` is that page, generated and never edited by hand.
It names no run, and writes each date a page shows as `{date}`, since such a date is reckoned from the day of the run, so it is the same from run to run.
It writes the dates first and then cuts a control's words to 80 characters and what it stands beside to 60, at the end of a word and with "…" where it cut, so a day of one digit or two moves no cut (`specs/record.spec.js`).
A whole run of the suite, with no `UI_TESTS_ARGS`, fails when its record differs from `docs/clickthrough.md`, and says how to see the difference and bring the page up to date; a run of a part of the suite says that it did not compare its record.
The check is in the browser suite, the Rust test's last step after Playwright's run, and not in the unit tests, which have no record to compare.
To make the page again, run the whole suite and copy the page it writes over the old one:

```bash
cargo test --lib ui::browser -- --ignored --show-output
diff -u docs/clickthrough.md target/ui-tests/clickthrough.md
cp target/ui-tests/clickthrough.md docs/clickthrough.md
```

To write it again from the joined files a run kept, without pressing anything, run the script in the suite's image:

```bash
docker run --rm --network none --user "$(id -u):$(id -g)" -v "$PWD":/w dmm-ui-tests node lib/record.js /w/target/ui-tests/measure /w/docs/clickthrough.md
```

Every browser of the suite sends what is not for 127.0.0.1 or localhost to a proxy on port 9 of loopback, where nothing listens (`use.proxy` in `playwright.config.js`), so a request to an outside address fails at once and never leaves the machine, in every spec.
`specs/loopback.spec.js` asks for 192.0.2.1, an address kept for documentation, and fails in any engine that does not answer with its own words for a proxy it cannot reach; `docs/modules/ui.md` gives those words.
If something on the machine listens on port 9, the suite's requests off loopback go to it instead.
The unit suite needs port 9 free as well: `test_loopback::closed_port()` and the tests that send to `http://127.0.0.1:9` use it as an address nothing answers on, so with a listener there those connection tests fail together.

### Which browser tests a commit runs

A commit runs the part of the suite its change can reach, and a merge runs all of it.
A commit that changes nothing under `src/ui/` or `ui-tests/`, and not `docs/clickthrough.md`, runs no browser test.

A commit that changes only a page's own file under `src/ui/pages/`, or a spec, runs the tests that name the page, in the four browsers: `UI_TESTS_ARGS='--grep=/(copy|title)/i'` for the copy's page and a title's.
Playwright matches the expression against the project's name, the spec file's name and the test's title together.
So `title` takes `title.spec.js` whole, the walk's test of every page whose name holds "title", each such page's load in `pages.spec.js`, and any other test whose title has the word.
A changed spec is named by its file, as in `lists\.spec`.
On 14 December 2026 `copy` chose 60 tests of the suite's 952 and `title` 364.

A commit that changes a file every page shares runs every test in Chromium alone, `UI_TESTS_ARGS=--project=chromium`.
Those files are `src/ui/model.rs`, `src/ui/html.rs`, `src/ui/http.rs`, the stylesheet and the script under `src/ui/static/`, the fixtures in `src/ui/browser.rs`, and anything under `ui-tests/lib/`.
A commit that adds a page changes several of them, so it runs this part.
On 14 December 2026 it ran 234 tests in 4.6 minutes, against 22 for the whole suite.
The tests that measure every page inside one test (contrast, sideways scrolling, the screenshots, the sizes of what a finger presses) have no page in their title, so they run here and in the whole suite, and not with one page's tests.
Firefox, the iPhone and the Android phone wait for the merge gate, and for CI, which runs the whole suite on every push to `v2`.

A run of a part of the suite does not compare its record with `docs/clickthrough.md`.
After a Chromium run the page it wrote, `target/ui-tests/clickthrough.md`, differs from a whole run's only in the line that names the browsers that walked, so comparing the two without that line shows whether the commit changed what a control does:

```bash
diff -u <(grep -v '^It walked in light in ' docs/clickthrough.md) <(grep -v '^It walked in light in ' target/ui-tests/clickthrough.md)
```

When the pages are meant to do what the new record says, write the page from it and keep the line that names the four browsers:

```bash
walked=$(grep -m1 '^It walked in light in ' docs/clickthrough.md)
awk -v walked="$walked" '/^It walked in light in / { print walked; next } { print }' target/ui-tests/clickthrough.md > docs/clickthrough.md.new \
  && mv docs/clickthrough.md.new docs/clickthrough.md
```

The merge gate's whole run then fails if the four browsers' records differ, or if the page is not the one it writes.

### A part of the suite

To run part of the suite while working, put Playwright's arguments in `UI_TESTS_ARGS`.
The value is split at spaces and no quotes are read, so each argument must hold no space.
`UI_TESTS_ARGS='--project=firefox lists.spec.js' cargo test --lib ui::browser -- --ignored --show-output` runs one spec in one browser, `UI_TESTS_ARGS=--project=iphone` one browser, and `UI_TESTS_ARGS=--grep=second.press` the tests whose title matches a regular expression, with a dot where the title has a space.
The whole suite runs in about 16 minutes on a machine of eight cores, six browsers at a time (15.3 minutes on 7 December 2026, after task 13 of the follow-up fixes), and its 776 tests, 19 of them skipped in a project they do not apply to, add up to about 89 minutes (5,351 seconds that day, the sum of each test's `duration` in `results.json`), of which the walk takes 2,462: 520 in `chromium`, 750 in `firefox`, 784 in `iphone` and 408 in `android`.
The tests are slower when six browsers share the cores, so that sum is no guide to two browsers at a time, which is what a machine of four cores, like a hosted CI runner, runs: on this machine `UI_TESTS_ARGS=--workers=2` ran the whole suite in 19.7 minutes on 7 December 2026, its tests adding up to 2,331 seconds, the walk's to 903.
Playwright stops a run that takes more than 45 minutes, which leaves room for a runner's cores to be about 2.3 times slower than this machine's.

The specs of the audit's findings 1, 2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13 and 22 carry the finding's number in their title; the walk, finding 12's, keeps the record above.
`cards.spec.js` holds the specs of findings 41 and 42 of the audit's follow-up, whose titles say "finding 41 of the follow-up" and "finding 42 of the follow-up", and `frame.spec.js` those of findings 36 and 43, the bar and DMM's name; `first-screen.spec.js` also holds finding 36's spec on the two phones, finding 2's spec measures the checkboxes of finding 35, `focus.spec.js` holds the specs of a box's focus ring and of its look under forced colours, and `settings.spec.js` that of a refused box's edge.
Each keeps what it measured and checks that it measured something before its final assertion.
Every one of those findings is mended, and no spec is marked as expected to fail.

The `browsers` job in `.github/workflows/ci.yml` runs the suite on every push to `main` and `v2` and on every pull request into either, stops after 60 minutes, which leaves the suite its 45 and the rest to building the test binary and the suite's image, and keeps `target/ui-tests/` for seven days as the run's `ui-tests` artifact.
`.github/workflows/release.yml` has the same job, run on every release tag.
The owner decided on 6 December 2026 that a red browser suite stops an image from being published, so in both files `build-and-push` needs `browsers`.
A push to `main` or `v2` publishes `:edge` or `:v2edge` only once `test`, `msrv` and `browsers` have passed, and a release tag publishes its image only once `version-check`, `lint`, `test` and `browsers` have; a pull request runs the jobs and publishes nothing.

## THIRD-PARTY-NOTICES

**THIRD-PARTY-NOTICES is generated, never hand-edited.** cargo-about (`cargo install --locked cargo-about@0.9.3 --features cli`, the version CI pins; see below) builds it from `about.toml` (accepted licences in preference order, the release targets x86_64/aarch64-unknown-linux-musl, dev-dependencies excluded, the crate itself skipped via `publish = false`) and the plain-text template `about.hbs`.
Regenerate it whenever Cargo.lock changes, including after a Dependabot cargo bump: `cargo about generate --offline --locked -o THIRD-PARTY-NOTICES about.hbs`.
CI enforces it: the `lint` job in ci.yml and release.yml installs cargo-about 0.9.3 (`taiki-e/install-action`), regenerates the file into `$RUNNER_TEMP` and `diff -u`s it against the committed one, so a Dependabot cargo PR fails until the regenerated file is pushed and a release with stale notices stops.
Regenerate with the same cargo-about version as the CI pin; when you upgrade cargo-about, bump the pin in both workflows and the install command above in the same commit.
It reproduces upstream licence files byte for byte, so `git diff --check` reports trailing whitespace and CRLF lines in it; that is expected.
