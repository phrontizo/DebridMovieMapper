# Settings in the web UI: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move 30 of the service's 36 settings from the environment into one database record that an admin edits on a Settings page and chooses at first start, with every change taking effect without a restart.

**Architecture:** One settings record (JSON in `ui_settings`) is seeded from the environment the first time a database has none, and is the only source afterwards. `Config` becomes a value built from that record and held behind a handle every job reads at the start of each run. Each outbound connection (debrid provider, TMDB, Jellyfin, release search) sits in a holder whose client can be swapped, so the rest of the code keeps the types it has.

**Tech stack:** Rust 1.96, tokio, hyper 1, redb 3 through `Store`, reqwest 0.12, maud 0.27. No new dependency.

**Spec:** `docs/superpowers/specs/2026-11-29-settings-page-design.md`. Read it before any task; its numbered rules are cited below as "rule N".

**Research the plan rests on** (git-ignored, in `.superpowers/sdd/2026-11-28-watchlists-web-ui/`): `settings-research-1-parsers.md` (every variable's parser, default and limits), `settings-research-2-config-and-clients.md` (where each value and client is captured), `settings-research-3-setup-and-ui.md` (start-up order, setup's flow, the admin page pattern). An implementer reads the one its task names.

## Global constraints

- Branch `settings-page`, from `v2`. No push. Nothing here goes into the image under test.
- Test first: see each test fail before the code that passes it.
- The gate before every commit: `cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings`, then with `export RD_API_TOKEN=` the unit suite and the four live binaries, as `CLAUDE.md` gives them.
- All database access goes through `Store`.
- No stored enum gains a variant and no stored struct gains a field without `#[serde(default)]`: no schema version step in this plan. The settings record keeps each value in the form its environment variable takes (text, number or boolean), so an enum the code parses it into can change later without one.
- A secret is never logged and never rendered: the provider token, the TMDB key, the Jellyfin key, the proxy address and the release search address. An error message shown on a page or logged must not contain one either.
- No default and no limit of any setting changes, with one exception the owner decided: `dedup_remove_duplicates` defaults to `true`. A record seeded from an environment that sets `DEDUP_REMOVE_DUPLICATES` keeps the value set there. Task 1 makes the change, with `docs/configuration.md`, the README table and `CLAUDE.md` saying so in the same commit.
- The variables that stay in the environment, exactly: `DB_PATH`, `PORT`, `RUST_LOG`, `UI_ALLOWED_HOSTS`, `RESET_PASSWORD_USER`, `RESET_PASSWORD`.
- Page wording follows the existing pages: "the library", never "torrent", "debrid" or "cached" for what the service holds. The Settings page may name the provider (Real-Debrid, TorBox) and say "token", since those are what the admin types.
- The Jellyfin settings in this checkout's `.env` point at the owner's real server. Tests use the fakes. A live test may only send it GET requests and never prints its address or key.
- No `#[allow(...)]`. No existing assertion weakened.
- Documents in the same commit as the code, British English, one sentence per line under `docs/`.

## Review focus

The inputs most likely to bite, each pinned by a test in the task named:

1. **A settings record that cannot be read or decoded at start-up.** The service must stop, not seed a new record from the environment over it. A record written by an older shape, with fields missing, must read with the defaults for those fields. (Task 1)
2. **A contradictory or half-set environment at the seed.** Both provider tokens set, or a proxy address that is not `http`, stops the first start with today's message. A Jellyfin group with two of its three values set seeds as "no Jellyfin", as today. A missing token is not an error. (Task 1)
3. **A save while a job is mid-run.** A run sees one configuration from start to end, never half of each. (Task 2)
4. **A secret in an error path.** A form shown again after a refused save, a failed connection test whose error text quotes a URL, a release search address that holds the token, a failed write to Jellyfin. (Tasks 7, 9 and 10)
5. **A token for another account, a provider that is down during the test, and a record with no identity yet.** A move must never start by accident, and a token for the same account must never start one. (Tasks 4, 7 and 8)

---

### Task 1: The settings record, seeded from the environment

**Files:**
- Create: `src/settings.rs`, `docs/modules/settings.md`
- Modify: `src/config.rs`, `src/main.rs`, `src/store.rs`, `src/mapper.rs`, `src/jellyfin_client.rs`, `docs/modules/config.md`, `docs/modules/main.md`, `docs/modules/store.md`
- Read first: `settings-research-1-parsers.md`

**Interfaces:**
- Consumes: the parsers in `src/config.rs` (`parse_num`, `MaxResolution::try_parse`, `AudioReq::parse`, `SubReq::parse`, `parse_bool`, `parse_upgrade_interval`, `parse_upgrade_budget`, `parse_cdn_first_read_bytes`, `parse_episode_file_names`, `choose_provider`), `JellyfinClient::from_values`, `Store::ui_setting` / `set_ui_setting`.
- Produces:
  - `pub const SETTINGS_KEY: &str = "settings";`
  - `pub struct Settings { pub debrid: DebridSettings, pub tmdb: TmdbSettings, pub jellyfin: JellyfinSettings, pub quality: QualitySettings, pub library: LibrarySettings, pub upgrades: UpgradeSettings, pub advanced: AdvancedSettings, pub identity: Identity }`, every struct `#[serde(default)]` with `Default` giving the documented defaults.
  - `DebridSettings { provider: Option<String>, token: Option<String>, scraper_addon_url: Option<String>, scraper_proxy_url: Option<String>, scraper_min_interval_ms: u64 }` (`provider` is `"realdebrid"` or `"torbox"`).
  - `TmdbSettings { api_key: Option<String> }`; `JellyfinSettings { url, api_key, rclone_mount_path: Option<String> }`.
  - `QualitySettings { max_resolution: String, audio_language: String, subtitle_language: String, prefer_hevc: bool, prefer_hdr: bool }`.
  - `LibrarySettings { removal_delay_secs: u64, fetch_budget_per_run: u64, episode_file_names: String }`.
  - `UpgradeSettings { upgrade_interval_secs: u64, upgrade_budget_per_tick: Option<u32>, upgrade_idle_secs: u64, dedup_remove_duplicates: bool, allow_resolution_downgrade: bool }` (interval 0 is off).
  - `AdvancedSettings { scan_interval_secs, watchlist_sync_interval_secs, episode_check_interval_secs, jellyfin_sync_interval_secs, stall_timeout_secs, acquire_dead_timeout_secs: u64, max_acquire_attempts: u32, cdn_first_read_mb: u64 }`.
  - `Identity { debrid_account: Option<String>, jellyfin_server: Option<String> }`.
  - `Settings::seed(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Settings, AppError>`
  - `settings::load(store: &Store) -> Result<Option<Settings>, AppError>` and `settings::save(store: &Store, s: &Settings) -> Result<(), AppError>`
  - `pub struct EnvOnly { pub db_path: String, pub port: u16, pub ui_allowed_hosts: Vec<String>, pub password_reset: Option<PasswordReset> }` with `EnvOnly::from_env()`
  - `Settings::to_config(&self, env: &EnvOnly) -> Config`
  - `settings::MOVED: [&str; 30]`, `settings::env_differing(s: &Settings, lookup) -> Vec<&'static str>`, `settings::env_set(lookup) -> Vec<&'static str>`
  - `Store::try_ui_setting(&self, key: &'static str) -> Result<Option<String>, AppError>`
  - `Config` loses `provider_kind`, `provider_token` and a required `tmdb_api_key`, and gains `provider: Option<(ProviderKind, String)>`, `tmdb_api_key: Option<String>` and `jellyfin: Option<JellyfinConfig>` (`url`, `api_key`, `mount_path`). `JellyfinClient` is built from `Config`, no longer from the environment.

- [ ] **Step 1: Write the failing tests** in `src/settings.rs`:
  - `seed_from_an_empty_environment_gives_every_default`: each field equals the default in `docs/configuration.md` (for example `removal_delay_secs == 604_800`, `max_resolution == "1080p"`, `upgrade_interval_secs == 86_400`, `scraper_min_interval_ms == 1000`), and no token. The one default that changes: `dedup_remove_duplicates == true`.
  - `seed_keeps_a_dedup_switch_the_environment_set`: `DEDUP_REMOVE_DUPLICATES=false` seeds `false`, and `=true` seeds `true`.
  - `seed_reads_each_moved_variable_as_the_old_parser_did`: one case per variable in `MOVED`, including a clamp (`SCAN_INTERVAL_SECS=1` seeds 10), a fallback (`MAX_RESOLUTION=banana` seeds `"1080p"`), an off-word (`UPGRADE_INTERVAL_SECS=off` seeds 0) and megabytes kept as megabytes.
  - `seed_stops_on_a_contradictory_environment`: both tokens set gives the error "Set only one of RD_API_TOKEN or TORBOX_API_KEY, not both"; a proxy of `socks5://x` gives today's proxy error; neither message contains the token or the address.
  - `seed_without_a_token_or_a_tmdb_key_is_not_an_error`.
  - `a_jellyfin_group_with_one_value_missing_seeds_no_jellyfin`.
  - `a_record_with_fields_missing_reads_with_their_defaults` (decode `{"quality":{"prefer_hdr":true}}`).
  - `to_config_of_a_seeded_record_equals_the_config_the_environment_gave`: for a table of environments, `Settings::seed(env)?.to_config(&env_only)` equals what `Config::from_env` built before this task, field by field.
  - `env_differing_names_only_the_variables_whose_value_differs`: a variable set to the stored value is not named; one set to another value is; a secret's value never appears in the result.
  - `the_debug_of_settings_shows_no_secret`.
  - In `src/store.rs`: `try_ui_setting_reports_a_row_it_cannot_decode`.
  - Start-up, as a test of a function `main` calls (`settings::load_or_seed(store, lookup) -> Result<Settings, AppError>`): `a_database_with_no_record_gets_one_from_the_environment`, `a_database_with_a_record_ignores_the_environment`, `a_record_that_cannot_be_read_stops_the_start_and_is_not_written_over`.
- [ ] **Step 2: Run them and see them fail** (`cargo test --locked --lib settings::`).
- [ ] **Step 3: Implement.** `main` opens the store before it builds a `Config`: `EnvOnly::from_env()`, `Store::open`, `load_or_seed`, `to_config`. It then logs one warning naming `env_differing(...)` and saying the Settings page holds those values now, only when the list is not empty. Until Task 3, `main` still exits with today's two messages when the record has no provider or no TMDB key. `Config::from_env` goes; `from_parts` stays for the tests that build a `Config`.
- [ ] **Step 4: Run the tests and the whole unit suite.** The compose test must still pass: the moved variables are still read by name in `src/config.rs`, `src/main.rs` or `src/jellyfin_client.rs` as `env::var("NAME")` or `flag("NAME")`. If the seed reads them through a lookup closure, keep one literal read per name where the test's scan finds it, and say so in the report.
- [ ] **Step 5: Commit** `feat(settings): keep the settings in one database record, seeded from the environment`.

### Task 2: A configuration every job reads afresh

**Files:**
- Modify: `src/config.rs`, `src/app_state.rs`, `src/scheduler.rs`, `src/tasks.rs`, `src/acquire.rs`, `src/upgrade.rs`, `src/dav_fs.rs`, `src/main.rs`, `src/ui/**` where `app.config` is read, and the matching pages under `docs/modules/`, `docs/architecture.md`
- Read first: `settings-research-2-config-and-clients.md`, section 1

**Interfaces:**
- Consumes: `Config` from Task 1.
- Produces:
  - `#[derive(Clone)] pub struct ConfigHandle`, with `ConfigHandle::new(config: Config) -> Self`, `get(&self) -> Arc<Config>`, `set(&self, config: Config)`, `changed(&self) -> tokio::sync::watch::Receiver<u64>`.
  - `AppState.config: ConfigHandle`.
  - `scheduler::periodic`, `periodic_or_nudged` and `periodic_after` take the interval as `impl Fn() -> Duration + Send` and read it before each wait.
  - `AcquisitionEngine::new` takes a `ConfigHandle` in place of the preferences, the attempt count and the two timeouts.
  - `DebridFileSystem` reads the first-read size from the handle when a file is opened.

- [ ] **Step 1: Write the failing tests:**
  - `src/config.rs`: `set_is_seen_by_the_next_get_and_wakes_changed`.
  - `src/scheduler.rs`: `periodic_reads_its_interval_before_each_wait` (the second wait uses the value set during the first run); `a_waiting_job_wakes_when_the_configuration_changes_and_waits_the_new_interval`; `the_upgrade_job_starts_when_the_engine_is_turned_on_and_stops_when_it_is_turned_off`, with no restart.
  - `src/acquire.rs`: `the_engine_ranks_with_the_preferences_set_after_it_was_built`; `a_run_keeps_the_configuration_it_started_with` (Review focus 3: `set` in the middle of `acquire` does not change that call's preferences).
  - `src/tasks.rs`: `a_scan_tick_reads_the_dedup_switch_set_since_the_last_tick`; `the_daily_maintenance_tick_follows_a_changed_scan_interval`.
  - `src/upgrade.rs`: `an_upgrade_pass_keeps_one_configuration_from_start_to_end`.
  - `src/dav_fs.rs`: `a_file_opened_after_a_change_uses_the_new_first_read_size`.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Each job takes `let config = app.config.get();` once at the start of a run and uses that snapshot throughout. Remove every copy taken at construction or spawn that the research lists as ONCE. The upgrade job is always spawned and checks `enabled()` on each wake; while the engine is off it waits for `changed()`.
- [ ] **Step 4: Run the unit suite.**
- [ ] **Step 5: Commit** `refactor(config): hold the configuration behind a handle that every job reads at the start of a run`.

### Task 3: Connections that can be replaced, and a start with none

**Files:**
- Create: `src/connections.rs`, `docs/modules/connections.md`
- Modify: `src/app_state.rs`, `src/main.rs`, `src/tmdb_client.rs`, `src/scraper.rs`, `src/scheduler.rs`, `src/tasks.rs`, `src/jellyfin_sync.rs`, `src/auth.rs`, `src/setup.rs`, `src/users.rs`, `src/ui/**` where the Jellyfin client is read, `src/mapper.rs`, and the matching pages under `docs/modules/`, `docs/architecture.md`
- Read first: `settings-research-2-config-and-clients.md`, sections 2, 3 and 7

**Interfaces:**
- Consumes: `Config` (Task 1), `ConfigHandle` (Task 2).
- Produces:
  - `pub struct SwitchProvider`, implementing `DebridProvider` by handing each call to the client it holds at that moment; with none it returns an error that says no provider is set, and `name()` returns `"none"`.
  - `pub struct SwitchScraper`, implementing `Scraper` the same way.
  - `#[derive(Clone)] pub struct JellyfinHolder` with `get(&self) -> Option<Arc<JellyfinClient>>`.
  - `TmdbClient::set_api_key(&self, key: Option<String>)`; a request with no key fails without touching the network.
  - `pub struct Connections { pub provider: Arc<SwitchProvider>, pub tmdb: Arc<TmdbClient>, pub jellyfin: JellyfinHolder, pub scraper: Arc<SwitchScraper> }`, with `Connections::new(config: &Config) -> Result<Self, AppError>`, `apply(&self, config: &Config) -> Result<(), AppError>` and `ready(&self) -> bool` (a provider and a TMDB key are both set).
  - `AppState.connections: Arc<Connections>`; `AppState.jellyfin_client: JellyfinHolder`; `AppState.provider`, `.tmdb_client` and `.scraper` keep their types and are the holders.
  - `AppState::apply_settings(&self, new: Settings) -> Result<(), AppError>`: builds every new client first, then saves the record, then swaps the clients and sets the configuration. If building or saving fails, nothing has changed.

- [ ] **Step 1: Write the failing tests:**
  - `src/connections.rs`: `a_call_goes_to_the_client_set_most_recently`; `a_call_in_flight_finishes_on_the_client_it_started_with` (rule 20); `with_no_provider_every_call_fails_and_names_no_secret`; `apply_that_cannot_build_one_client_changes_none` (rule 18: a bad proxy address leaves the old provider, scraper and Jellyfin client in place); `a_new_token_reaches_the_release_search_in_the_same_apply` (rule 15's reason: with no address override the search URL holds the token).
  - `src/tmdb_client.rs`: `a_request_with_no_key_fails_without_a_request`.
  - `src/scheduler.rs` and `src/tasks.rs`: `a_scan_tick_with_no_provider_does_nothing_and_logs_once`; `the_jellyfin_job_runs_once_jellyfin_is_set_and_stops_when_it_is_cleared`, with no restart.
  - `src/app_state.rs` or `src/connections.rs`: `apply_settings_that_fails_to_save_leaves_the_running_service_as_it_was`.
  - `tests/` or `src/main.rs`'s start-up function: `the_service_starts_with_an_empty_record` (rule 23: the WebDAV root lists empty `Movies/` and `Shows/`, `/ui` redirects to setup, no job has called the provider or TMDB).
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Every place the research lists as branching on the Jellyfin client reads `app.jellyfin_client.get()`. The Jellyfin job is always spawned. `main` no longer exits when the record has no provider or no TMDB key. `RepairManager`, the engine, the DAV file system and the title validator are built with the holders, so none of them changes type.
- [ ] **Step 4: Run the unit suite.**
- [ ] **Step 5: Commit** `feat(connections): hold each connection in a holder whose client can be replaced, and start with none set`.

### Task 4: Whose account, and which server

**Files:**
- Modify: `src/provider.rs`, `src/rd_client.rs`, `src/torbox_client.rs`, `src/jellyfin_client.rs`, `src/connections.rs`, `src/settings.rs`, `src/store.rs`, `src/tasks.rs`, `tests/integration_test.rs`, `tests/jellyfin_live_test.rs`, and the matching pages under `docs/modules/`, `docs/development.md`

**Interfaces:**
- Consumes: Tasks 1 to 3.
- Produces:
  - `DebridProvider::account_id(&self) -> Result<String, AppError>`, on both clients, `MockProvider` and `SwitchProvider`.
  - `JellyfinClient::server_id(&self) -> Result<String, AppError>`.
  - `connections::test_debrid(kind: ProviderKind, token: &str) -> Result<String, AppError>` (the account id), `test_tmdb(key: &str) -> Result<(), AppError>`, `test_jellyfin(url: &str, key: &str, mount: &str) -> Result<String, AppError>` (the server id). Each has a form that takes a base address, for the tests.
  - `Store::has_owned(&self) -> Result<bool, AppError>`.
  - `pub enum DebridChange { Same, Move }` and `settings::debrid_change(stored: &Identity, old: &DebridSettings, new_provider: &str, new_account: &str, library: LibraryIn) -> DebridChange`, pure. `LibraryIn` is `Empty`, `HeldByNewAccount` or `NotHeldByNewAccount`: whether the library holds a copy and, if so, whether the new token's own listing has the library's copies.
  - `pub enum JellyfinChange { Same, Move }` and `settings::jellyfin_change(stored: &Identity, new_server: Option<&str>, an_admin_has_no_password: bool) -> Result<JellyfinChange, &'static str>`, pure. `Err` carries the sentence the page shows when rule 17 refuses.
  - `connections::library_in(store: &Store, kind: ProviderKind, token: &str) -> Result<LibraryIn, AppError>`, which lists the new token's account and compares it with the owned records (a pre-flight ruling: the page cannot work `LibraryIn` out from an account id).

- [ ] **Step 1: Find the two endpoints.** Check each provider's API documentation for the request that returns the account's own id, and Jellyfin's for one that returns the server's id without changing anything. The research names `GET /user` (Real-Debrid), `GET /user/me` (TorBox) and `GET /System/Info/Public` (Jellyfin) from memory only. Say in the report what you checked and where.
- [ ] **Step 2: Write the failing tests:**
  - Each client, against the loopback server: `account_id_reads_the_id_the_provider_returns`, `account_id_maps_a_401_to_an_error_that_names_no_token`.
  - `server_id_reads_the_servers_id`.
  - `settings::debrid_change` (rule 14): the same provider and account is `Same`. Another account, or the other provider, while the library holds a copy is `Move`. Either while the library is empty is `Same`, since there is nothing to move. With no stored identity (Review focus 5) the listing decides: a new token whose listing has the library's copies is `Same`, and one whose listing lacks them is `Move`. The caller records the new identity in every case.
  - `settings::jellyfin_change` (rules 16 and 17): the same server with a new address or key is `Same`. Another server is `Move`. No stored identity is `Same`, and the caller records the new one. Clearing Jellyfin, or a move, while an admin has no local password is `Err` with the sentence.
  - `src/tasks.rs`: `the_first_tick_with_a_working_connection_records_the_account_and_the_server_when_the_record_has_none`, and `a_provider_that_is_down_leaves_them_unset_and_tries_again_next_tick`.
  - Live, read-only: `tests/integration_test.rs` gains `the_account_id_is_stable_across_two_reads` for whichever provider is configured, printing only "ok"; `tests/jellyfin_live_test.rs` gains the same for `server_id`. Neither prints the id.
- [ ] **Step 3: See them fail, implement, run the unit suite.**
- [ ] **Step 4: Commit** `feat(connections): read the debrid account's and the Jellyfin server's identity, and keep them in the settings record`.

### Task 5: Episode file names change when nobody is watching

**Files:**
- Modify: `src/tasks.rs`, `docs/modules/tasks.md`, `docs/modules/vfs.md`

**Interfaces:**
- Consumes: `ConfigHandle` (Task 2), `ReadActivity::all_idle`, the stored record of the naming being served (`record_served_episode_names`).

- [ ] **Step 1: Write the failing tests** in `src/tasks.rs`:
  - `a_changed_naming_waits_while_an_episode_is_being_read`: the tree keeps the old names on every tick while a read is recent.
  - `a_changed_naming_is_applied_by_the_first_tick_that_finds_the_library_idle`, and the naming served is then recorded.
  - `a_start_serves_the_naming_last_served_until_the_library_is_idle`.
- [ ] **Step 2: See them fail, implement (rule 21), run the unit suite.**
- [ ] **Step 3: Commit** `fix(vfs): apply a change of episode file names only when the library is idle`.

### Task 6: The Settings page, without the connections

**Files:**
- Create: `src/ui/pages/settings.rs`
- Modify: `src/settings.rs`, `src/ui/pages/mod.rs`, `src/ui/html.rs`, `src/ui/static/app.css`, `docs/modules/ui.md`, `docs/modules/settings.md`
- Read first: `settings-research-3-setup-and-ui.md`, sections 4 and 5

**Interfaces:**
- Consumes: `Settings`, `AppState::apply_settings`.
- Produces:
  - `GET /ui/settings`; `POST /ui/settings/quality`, `/library`, `/upgrades`, `/advanced`. Admin only, refused as `/ui/users` refuses.
  - `Nav::Settings`, shown to admins after "Finished titles".
  - `pub struct FieldError { pub field: &'static str, pub message: String }`
  - `settings::quality_from_form(get: &dyn Fn(&str) -> Option<String>) -> Result<QualitySettings, Vec<FieldError>>`, and the same for `library`, `upgrades` and `advanced`. Each refuses what the environment parser would have clamped or replaced: the message gives the allowed range or words.
  - `pages::settings::group_fields(...)`: the markup of one group's fields, reused by setup in Task 8.

- [ ] **Step 1: Write the failing tests:**
  - `src/settings.rs`: for each of the four groups, a table of accepted and refused values. Examples: `scan_interval_secs` `"9"` is refused with a message naming 10; `max_resolution` `"8k"` is refused and the message lists the accepted words; `upgrade_interval_secs` `"off"` is accepted as 0; `cdn_first_read_mb` `"17"` is refused; a blank value takes the default.
  - `src/ui/pages/settings.rs`: a signed-out request goes to sign-in, a non-admin is refused, for GET and each POST; the page shows each group's current values; a valid save changes the record, the running configuration (`app.config.get()`) and redirects with a notice; a refused value answers 400, shows the message beside its field, keeps the other typed values, and changes nothing; turning on `dedup_remove_duplicates`, `allow_resolution_downgrade` or the upgrade engine without its tick is refused, and with it is saved (rule 9); turning one off needs no tick; the sentences of rules 9, 10 and 11 are on the page; values are escaped.
- [ ] **Step 2: See them fail, implement, run the unit suite.**
- [ ] **Step 3: Commit** `feat(ui): add a Settings page for the quality, library, upgrade and advanced settings`.

### Task 7: The connections on the Settings page

**Files:**
- Modify: `src/ui/pages/settings.rs`, `src/settings.rs`, `src/connections.rs`, `src/ui/static/app.css`, `docs/modules/ui.md`, `docs/modules/settings.md`, `docs/modules/connections.md`

**Interfaces:**
- Consumes: Tasks 3, 4 and 6.
- Produces: `POST /ui/settings/debrid`, `/tmdb`, `/jellyfin`.

- [ ] **Step 1: Write the failing tests** in `src/ui/pages/settings.rs`, each with a fake provider, TMDB or Jellyfin:
  - No response body ever contains a stored or a typed secret: after a valid save, after a refused save, and on the plain GET (Review focus 4). The page says "Set" or "Not set" for each.
  - A blank secret field keeps the stored one; the clear control removes an optional one.
  - A provider token that fails its test saves nothing and shows a reason that names no token; the same for the TMDB key and for Jellyfin.
  - A provider that does not answer during the test saves nothing and says the provider could not be reached (Review focus 5).
  - A token for another account while the library holds a copy is not saved: the page answers with a confirmation that says what a move does (rules 30 to 35), and no response contains the token. The same token with an empty library is saved at once and the account recorded.
  - The provider can be chosen at any time; choosing the other one is a move like any other.
  - The confirmation in this task only records the choice and hands over to Task 8; until Task 8 lands, confirming answers that the move is not available, and saves nothing.
  - A changed token while a release search address is set is refused until the address is typed again or cleared (rule 15), and a failed proxy address shows a message that does not contain the address.
  - A change to another Jellyfin server is not saved: the page answers with a confirmation that says what a move does (rules 37 to 43), and until Task 9 lands, confirming answers that the move is not available, and saves nothing.
  - Clearing Jellyfin, or moving it, while an admin has no local password is refused, and the sentence is shown (rule 17).
  - A saved connection is in use at once: the next call through `app.provider` reaches the new fake, with no restart.
- [ ] **Step 2: See them fail, implement, run the unit suite.**
- [ ] **Step 3: Commit** `feat(ui): edit and test the connections on the Settings page`.

### Task 8: Moving to another debrid account

**Files:**
- Create: `src/account_move.rs`, `docs/modules/account_move.md`
- Modify: `src/store.rs`, `src/acquire.rs`, `src/scheduler.rs`, `src/tasks.rs`, `src/app_state.rs`, `src/ui/pages/settings.rs`, `src/ui/pages/settings/connections.rs`, `src/mapper.rs`, `docs/modules/ui.md`, `docs/modules/store.md`, `docs/modules/scheduler.md`, `docs/design/account-mirror.md`, `docs/architecture.md`
- Read first: the spec's rules 30 to 36; `docs/design/account-mirror.md`; how instant repair adds a release by its hash (`src/reacquire.rs`) and how `acquire` records a `Pending` copy that `observe` settles (`docs/modules/acquire.md`).

**Interfaces:**
- Consumes: `AppState::apply_settings` (Task 3), `DebridChange::Move` (Task 4), the confirmation on the Settings page (Task 7), `Store::forget_owned`, `Store::try_all_owned`, the `leaving` table.
- Produces:
  - `pub struct MoveItem { pub hash: String, pub request: AcquireRequest, pub provenance: Provenance, pub provides: Vec<(u32, u32)> }`, and `pub struct MoveState { pub waiting: Vec<MoveItem>, pub brought_over: u32, pub given_up: u32 }`, stored as one JSON value under a `ui_settings` key, every field `#[serde(default)]`.
  - `account_move::plan(owned: &[(String, OwnedRecord)], leaving: &HashSet<(MediaType, u64)>) -> Vec<MoveItem>`, pure.
  - `Store::begin_account_move(state: MoveState, settings: &Settings) -> Result<(), AppError>`: in one write transaction it stores the state, forgets every owned record with what hangs on it (selection slots, authoritative ids, staging intents, removed-hash marks) and saves the settings record.
  - `account_move::start(app: &AppState, new: Settings) -> Result<(), AppError>`: builds the new clients, calls `begin_account_move`, then swaps the clients and sets the configuration. If building or saving fails nothing has changed.
  - `account_move::run_once(app: &AppState) -> usize`: brings over at most a fixed number of waiting releases per run and returns how many it handled. The scheduler runs it while any wait.

- [ ] **Step 1: Write the failing tests:**
  - `plan`: every owned copy becomes an item with its release, title and episodes; a copy whose title is leaving is left out (rule 30); two copies of one title are both kept.
  - `begin_account_move`: after it the store holds no owned record, no selection slot and no authoritative id, and holds the move state and the new settings; a failure part-way leaves all of it as it was.
  - `start`: the next provider listing is not treated as suspect, though every copy the library knew is gone from it (the rule on an empty listing in `CLAUDE.md`); nothing is deleted in the old account (the old fake provider sees no call after the switch).
  - `run_once`: a release the new account supplies becomes a copy of its title with the episodes it had, goes through the same check a fetched copy does, and counts as brought over (rule 32); a release the new account refuses or that fails its check counts as given up and is not tried again (rule 33); a release already in the new account is adopted and counts as brought over, with no second add (rule 34 and the rule in `CLAUDE.md` that nothing adds a hash already in the account); a run handles no more than its limit.
  - After a move, the reconcile job fetches a listed title whose release was given up, and does not fetch one whose release is still waiting.
  - The state survives a restart: a new `AppState` over the same store goes on with the waiting releases (rule 36).
  - A second move while one is running starts from the copies the library holds then and the releases still waiting (rule 36).
  - The Settings page shows how many were brought over, given up and still wait, and nothing once a move has finished and been seen.
  - Confirming the page of Task 7 now starts the move, where it answered that the move was not available.
- [ ] **Step 2: See them fail, implement, run the unit suite.** Before setup is finished there is no move: the library step of setup has not put anything on a list yet, so the connections screen saves a different account as any other value.
- [ ] **Step 3: Commit** `feat(account): move the library to another debrid account by asking it for the same releases`.

### Task 9: A new Jellyfin server gets the watch state

**Files:**
- Modify: `src/jellyfin_client.rs`, `src/jellyfin_sync.rs`, `src/watch_state.rs`, `src/store.rs`, `src/users.rs`, `src/ui/pages/settings.rs`, `src/ui/pages/settings/connections.rs`, `src/ui/pages/users.rs`, `docs/modules/jellyfin_client.md`, `docs/modules/jellyfin_sync.md`, `docs/modules/watch_state.md`, `docs/modules/users.md`, `docs/modules/ui.md`, `docs/design/watchlists.md`
- Read first: the spec's rules 37 to 44; `docs/design/watchlists.md`, "Watch state"; `docs/modules/jellyfin_sync.md`.

**Interfaces:**
- Consumes: `JellyfinChange::Move` (Task 4), the confirmation on the Settings page (Task 7), `AppState::apply_settings` (Task 3), `JellyfinClient::users`, `users::link_jellyfin_with_reading`.
- Produces:
  - `JellyfinClient::mark_played(&self, user_id: &str, item_id: &str, played_at: Option<u64>) -> Result<(), AppError>` and `JellyfinClient::set_resume(&self, user_id: &str, item_id: &str, position_secs: u64) -> Result<(), AppError>`.
  - In the watch state the store keeps for a user: a record of which stored marks have still to be written to the server the user is linked to, behind a field with `#[serde(default)]`, and the identity of the server the state was last in step with.
  - `users::relink_by_name(store: &Store, jellyfin_users: &[JellyfinUser], now: u64) -> Result<Relinked, AppError>`, with `Relinked { linked: Vec<String>, unlinked: Vec<String> }` holding user names.
  - `jellyfin_sync::write_outstanding(app: &AppState, now: u64) -> usize`, run by the Jellyfin job after each read, returning how many items it wrote.

- [ ] **Step 1: Find the two requests.** Check Jellyfin's API documents for the request that marks an item played for a user with a date, and the one that sets a resume position, for server version 10.11. Say in the report what you checked and where. The standing rule for the owner's real server is GET requests only: write no live test that sends either request, unless the dispatch for this task says the owner has allowed one.
- [ ] **Step 2: Write the failing tests:**
  - The client, against the loopback server: each request is sent as the documents give it, and a failure names no key.
  - `relink_by_name`: a user whose Jellyfin user name is on the new server is linked to that account; one whose name is not is left unlinked; two users never end up linked to one account (rule 37).
  - A move confirmed on the Settings page: the links are made again by name, the page lists who was linked and who was not, and each linked user's stored marks are noted as still to be written.
  - A move while an admin has no local password is refused (rule 38).
  - `write_outstanding`: for an item the new server holds, a stored played mark is written with its date and a stored resume position is written, and the item is no longer outstanding (rule 39); for a title the server does not hold, nothing is sent and the item stays outstanding, and it is written on the first sync that reports the item (rule 40).
  - The trap: an unplayed report from the new server for an item still outstanding does not clear the stored mark, and after the write an unplayed report clears it as today (rule 41).
  - Where the new server already has state: a played mark there is kept though the store has none, a stored played mark is written though the server has none, and of two resume positions the later wins on both sides (rule 42).
  - A write that fails leaves the item outstanding and the stored state untouched, and the next sync tries it again (rule 43).
  - A user unlinked and then linked on another server through the users page gets the same writing (rule 44), and a user linked again on the same server gets none.
  - No log line of a failed write carries the key or the address.
- [ ] **Step 3: See them fail, implement, run the unit suite.**
- [ ] **Step 4: Commit** `feat(jellyfin): write the stored watch state to a new Jellyfin server`.

### Task 10: Setup asks for the connections and the settings

**Files:**
- Modify: `src/setup.rs`, `src/ui/pages/setup.rs`, `src/ui/pages/settings.rs`, `src/app_state.rs`, `src/tasks.rs`, `docs/modules/setup.md`, `docs/modules/ui.md`, `docs/design/watchlists.md`
- Read first: `settings-research-3-setup-and-ui.md`, sections 2, 3 and 8

**Interfaces:**
- Consumes: Tasks 3, 4, 6 and 7.
- Produces:
  - `SetupDraft` gains `connections_done: bool` and `settings_done: bool`, both `#[serde(default)]`. `SetupStep` gains no variant.
  - `AppState.first_scan: Arc<FirstScan>`, with `FirstScan { done: AtomicBool, identified: AtomicUsize, total: AtomicUsize }`, set by the scan loop.
  - Setup's screens in order: the admin, the connections, the users, the stored Trakt data when there is any, the library, the finished titles, the settings, the confirmation (rule 24).

- [ ] **Step 1: Write the failing tests** in `src/ui/pages/setup.rs`:
  - The order: each screen leads to the next, the steps shown at the top list them, and the confirmation cannot be reached before the connections and the settings screens have been sent.
  - The connections screen: with an environment that set them, the fields say "Set" and going on needs nothing typed; with none, a provider token and a TMDB key that pass their tests are saved to the record and the scan starts; a failing one saves nothing; the screen says that anyone who can reach the page can enter these until setup is finished (rule 26); no response contains a secret.
  - The library step before the first read is done: it shows how far the read has got and has no way to go on (rule 25); after it, it shows the table as before.
  - The settings screen: it shows the four groups with the sentences for the switches that delete, needs no tick for the two defaults that are on, the upgrade engine and the removal of duplicates (rule 27), saves to the record, and ends with the list of moved variables that are set in the environment, saying they are no longer needed (rule 28); with none set it shows no list.
  - A finished setup: the settings and connections routes of setup redirect to the library, as its other routes do.
- [ ] **Step 2: See them fail, implement, run the unit suite.**
- [ ] **Step 3: Commit** `feat(setup): ask for the connections and the settings at first start`.

### Task 11: Compose, the README and the reference pages

**Files:**
- Modify: `compose.yml`, `README.md`, `CLAUDE.md`, `docs/configuration.md`, `docs/architecture.md`, `docs/development.md`, `docs/design/database.md`, `src/config.rs` (the compose test only if its rule must change)

- [ ] **Step 1: `compose.yml`.** The `TMDB_API_KEY` line stops requiring a value (`${TMDB_API_KEY:-}`) and the comment above it is corrected. The two fixed Jellyfin lines stay. The compose test passes unchanged; if it cannot, say why before changing it.
- [ ] **Step 2: `README.md`.** The quick start needs no token in `.env`: start the service, open `/ui`, and setup asks. The `.env` block and the settings table keep the six environment-only variables and say that each other variable is read once, the first time a database has no settings, and is ignored afterwards. Where the README tells the reader to copy `metadata.db`, it says the file now holds the tokens (rule 29).
- [ ] **Step 3: `docs/configuration.md`.** One section for the six environment-only variables, one for the settings the page holds, each with its default and limits as now, and how a first start seeds them.
- [ ] **Step 4: `CLAUDE.md`.** The configuration section is rewritten in the same space: where settings live, the six that stay, the rule that a record that cannot be read stops the start. Add `settings.rs` and `connections.rs` to the module list and the module table in `docs/architecture.md`. Keep `CLAUDE.md` at about 2,000 words.
- [ ] **Step 5: Check** with `git grep -n -E "RD_API_TOKEN|TORBOX_API_KEY|TMDB_API_KEY" -- README.md docs CLAUDE.md compose.yml` that no sentence still says the service cannot start without one.
- [ ] **Step 6: Commit** `docs: describe the Settings page, the first start with an empty environment, and what the environment still holds`.
