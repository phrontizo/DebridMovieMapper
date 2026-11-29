# Watchlists and Web UI (Stage 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the Trakt integration with per-user watchlists managed in a web UI served under `/ui`, with watch state read from Jellyfin and stored by the service.

**Architecture:** New redb tables hold users, sessions, watchlist entries, watch state and title details (schema v9). The pure reconcile core in `wanted.rs` and the jobs in `tasks.rs` are changed in place to read those tables: a title is fetched while it is on a list and removed `REMOVAL_DELAY_SECS` after it leaves its last one. Pages are rendered by the service with `maud` and a small script, behind sign-in, and nothing is fetched or removed until first-start setup is confirmed.

**Tech Stack:** Rust 1.96, tokio, hyper 1, redb 3, reqwest 0.12. New direct dependencies: `maud` (HTML with escaping by default), `argon2` (password hashing), `http-body-util` and `form_urlencoded` (reading form posts).

**Spec:** `docs/superpowers/specs/2026-11-28-watchlists-web-ui-design.md`. Read it before starting any task.

## Global Constraints

- Test-driven: write the failing test first, then the minimum code. `cargo test` after every change.
- **The gate, before every commit** (from `CLAUDE.md`): `cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings`, then the full test gate listed there, with `export RD_API_TOKEN=` first while that account is inactive. Do not commit on a failing test. A `WARNING: live-test cleanup may have left a torrent behind` line means the named torrent must be deleted by hand.
- A commit that changes `Cargo.lock` also runs `cargo audit --deny warnings` and regenerates `THIRD-PARTY-NOTICES` with cargo-about 0.9.3: `cargo about generate --offline --locked -o THIRD-PARTY-NOTICES about.hbs`.
- All database access goes through `Store`. No module opens a transaction itself.
- Logs never carry a password, a session token, the webhook secret, a provider token or a CDN URL.
- Everything the UI serves is under `/ui`. The WebDAV tree at `/` is untouched.
- Page wording says "the library". It never says "account", "torrent", "debrid" or "cached".
- Setting names and defaults, exactly: `REMOVAL_DELAY_SECS` 604800, `JELLYFIN_SYNC_INTERVAL_SECS` 300, `FETCH_BUDGET_PER_RUN` 60, `WATCHLIST_SYNC_INTERVAL_SECS` 900, `EPISODE_CHECK_INTERVAL_SECS` 3600, `UI_ALLOWED_HOSTS` empty.
- Every setting the service reads is passed through `compose.yml`; the test `compose_passes_every_setting_through_to_the_container` enforces it. That test finds a setting only when it is read as `env::var("NAME")` or `flag("NAME")` in `config.rs`, `main.rs` or `jellyfin_client.rs`.
- Documentation changes go in the same commit as the code: the module's page under `docs/modules/`, `docs/configuration.md` and the README table for a setting. Pages under `docs/` keep one sentence per line.
- A title is `(crate::vfs::MediaType, u64)`: the media type and the TMDB id. A movie and a show can share a numeric id, so every key carries the type.
- The commits of Tasks 11 to 15 must not be deployed. From Task 11 the Trakt sync no longer runs, and setup cannot be finished until Task 16.

## Review Focus

1. Jellyfin reports an item as played with no `LastPlayedDate` (a script marked it). It must still count as watched and as new activity: the sync stamps the time it first saw the change. Pinned in Task 7.
2. A title leaves the library while a user is partway through it, so Jellyfin stops reporting its items. The stored watch state and the list entry must survive. Pinned in Task 7.
3. Setup is confirmed twice, or the library changed after the table was rendered. The second confirmation must change nothing, and a title missing from the submitted table must get its suggested list and must not start leaving. Pinned in Task 16.
4. A form post that is too large, malformed, or names a title id that is not a number. It must answer 413 or 400 and change nothing. Pinned in Tasks 14 and 19.
5. A user whose only credential is Jellyfin signs in while Jellyfin is unreachable. The page must say that Jellyfin could not be reached, and an admin's local password must still work. Pinned in Task 14.

---

## File structure

New library modules, each declared in `src/mapper.rs`:

| File | Responsibility |
|---|---|
| `src/users.rs` | `UserRecord`, `Role`, `SessionRecord`, and the rules for adding, removing, linking and changing users |
| `src/auth.rs` | Password hashing, session tokens, the sign-in throttle, `sign_in` |
| `src/watch_state.rs` | `ItemWatch`, `TitleWatch`, `WatchUpdate` and how a report changes stored state |
| `src/jellyfin_sync.rs` | Mapping Jellyfin items to titles, the per-user read, the webhook event handler |
| `src/titles.rs` | `TitleRecord` and the cache of title details and poster paths |
| `src/watchlist.rs` | `ListEntry`, `ListChange`, the pure list rules, and the list-maintenance step |
| `src/fetch_pacing.rs` | `FetchMiss`, the per-run budget and the back-off after a search that finds nothing |
| `src/setup.rs` | Setup suggestions, the draft, the Trakt import and the single-transaction commit |
| `src/ui/mod.rs` | `UiService`: routing, the guards, session resolution |
| `src/ui/http.rs` | Host allowlist, same-origin check, response builders, form reading, cookies |
| `src/ui/html.rs` | Page layout and the shared title list |
| `src/ui/pages/*.rs` | One file per page: `signin`, `setup`, `users`, `library`, `watchlist`, `title`, `search` |
| `src/ui/static/app.css`, `app.js` | Styles, the grid/rows switch, the availability loader |

Changed: `store.rs`, `config.rs`, `wanted.rs`, `tasks.rs`, `scheduler.rs`, `app_state.rs`, `main.rs`, `jellyfin_client.rs`, `tmdb_client.rs`, `release.rs`, `acquire.rs`, `upgrade.rs`, `test_loopback.rs`, `mapper.rs`, `compose.yml`, `Cargo.toml`.

Deleted in Task 11: `tests/trakt_integration_test.rs` and `tests/trakt_smoke_test.rs`, which call the sync that task removes. Deleted in Task 15: `src/trakt_client.rs`, `src/enrolment.rs` and `tests/fixtures/trakt/`.

---

### Task 1: Settings

**Files:**
- Modify: `src/config.rs`, `compose.yml`, `docs/configuration.md`, `README.md` (settings table and `.env` block), `docs/modules/config.md`

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct WatchlistConfig {
      pub sync_interval_secs: u64,          // WATCHLIST_SYNC_INTERVAL_SECS, default 900, min 60
      pub episode_check_interval_secs: u64, // EPISODE_CHECK_INTERVAL_SECS, default 3600, min 300
      pub removal_delay_secs: u64,          // REMOVAL_DELAY_SECS, default 604800, min 0
      pub fetch_budget_per_run: usize,      // FETCH_BUDGET_PER_RUN, default 60, min 1
      pub jellyfin_sync_interval_secs: u64, // JELLYFIN_SYNC_INTERVAL_SECS, default 300, min 60
      pub ui_allowed_hosts: Vec<String>,    // UI_ALLOWED_HOSTS, lowercased, no port
  }
  impl WatchlistConfig {
      pub fn from_parts(sync: Option<String>, episode: Option<String>, delay: Option<String>,
          budget: Option<String>, jellyfin: Option<String>, hosts: Option<String>) -> Self;
      pub fn from_env() -> Self;
  }
  // on Config:
  pub watchlist: WatchlistConfig,
  ```
- Consumes: `parse_num` (`config.rs:77`) and `parse_allowed_hosts` (`config.rs:404`), unchanged.

The Trakt settings stay as they are until Task 13.

- [ ] **Step 1: Write the failing tests** in `config.rs` `mod tests`:

```rust
#[test]
fn watchlist_config_defaults() {
    let c = WatchlistConfig::from_parts(None, None, None, None, None, None);
    assert_eq!(c.sync_interval_secs, 900);
    assert_eq!(c.episode_check_interval_secs, 3600);
    assert_eq!(c.removal_delay_secs, 604_800);
    assert_eq!(c.fetch_budget_per_run, 60);
    assert_eq!(c.jellyfin_sync_interval_secs, 300);
    assert!(c.ui_allowed_hosts.is_empty());
}

#[test]
fn watchlist_config_clamps_to_its_minimums_and_allows_a_zero_delay() {
    let s = |v: &str| Some(v.to_string());
    let c = WatchlistConfig::from_parts(s("5"), s("5"), s("0"), s("0"), s("5"), s("Media.Example.com:8080, tv"));
    assert_eq!(c.sync_interval_secs, 60);
    assert_eq!(c.episode_check_interval_secs, 300);
    assert_eq!(c.removal_delay_secs, 0);
    assert_eq!(c.fetch_budget_per_run, 1);
    assert_eq!(c.jellyfin_sync_interval_secs, 60);
    assert_eq!(c.ui_allowed_hosts, vec!["media.example.com".to_string(), "tv".to_string()]);
}
```

- [ ] **Step 2: Run** `cargo test --lib watchlist_config` and confirm both fail to compile.
- [ ] **Step 3: Implement** `WatchlistConfig` and add `watchlist` to `Config`, its manual `Debug` and `from_env`. Read each variable with a literal `std::env::var("NAME")` so the compose test finds it.
- [ ] **Step 4: Add the six settings** to `compose.yml` under a new banner `# ── Watchlists and web UI ──`, to `docs/configuration.md` under a new heading `## Optional — Watchlists and web UI`, and to the README table and `.env` block.
- [ ] **Step 5: Run** `cargo test --lib config::` and confirm it passes, including `compose_passes_every_setting_through_to_the_container`.
- [ ] **Step 6: Run the gate and commit** as `feat(config): settings for watchlists and the web UI`.

---

### Task 2: Schema v9, users, sessions and UI settings

**Files:**
- Create: `src/users.rs`
- Modify: `src/store.rs`, `src/mapper.rs`, `docs/modules/store.md`, `docs/design/database.md`; create `docs/modules/users.md`

**Interfaces:**
- Produces, in `src/users.rs`:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub enum Role { Admin, User }

  #[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct UserRecord {
      pub id: String,                       // 16 hex characters, generated
      pub name: String,
      pub role: Role,
      pub password_hash: Option<String>,    // Argon2id PHC string
      pub jellyfin_user_id: Option<String>,
      pub jellyfin_username: Option<String>,
      pub created_at: u64,
      pub tracking_since: Option<u64>,      // when watch tracking began for this user
  }
  // Manual Debug that prints password_hash as "<redacted>".

  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct SessionRecord { pub user_id: String, pub expires_at: u64 }
  ```
- Produces, in `src/store.rs`:
  ```rust
  pub const SCHEMA_VERSION: u64 = 9;
  pub fn title_key(media_type: &crate::vfs::MediaType, tmdb_id: u64) -> String; // "<m|s>|<id>", the former upgrade_check_key
  pub async fn put_user(&self, user: UserRecord) -> Result<(), AppError>;
  pub async fn get_user(&self, id: String) -> Option<UserRecord>;
  pub async fn all_users(&self) -> Vec<UserRecord>;
  pub async fn put_session(&self, token: String, rec: SessionRecord) -> Result<(), AppError>;
  pub async fn get_session(&self, token: String) -> Option<SessionRecord>;
  pub async fn remove_session(&self, token: String) -> Result<(), AppError>;
  pub async fn prune_sessions_before(&self, now: u64) -> Result<usize, AppError>;
  pub async fn ui_setting(&self, key: &'static str) -> Option<String>;
  pub async fn set_ui_setting(&self, key: &'static str, value: String) -> Result<(), AppError>;
  pub async fn setup_finished_at(&self) -> Option<u64>;   // meta key "setup_finished_at"; None while 0 or absent
  #[cfg(test)] pub(crate) async fn mark_setup_finished(&self, at: u64) -> Result<(), AppError>; // production sets it in commit_setup (Task 16)
  ```
  Tables: `users` (key: user id), `sessions` (key: token), `ui_settings` (key: setting name, value: JSON string). All three are `BytesTable`.

The v8 to v9 step only creates tables, which `ensure_schema` already does for every table it lists, so `run_migrations` needs no new branch. Update the history comment above `SCHEMA_VERSION` and the per-step comment above `run_migrations`.

- [ ] **Step 1: Write the failing tests** in `store.rs` `mod tests`:

```rust
#[tokio::test]
async fn users_round_trip_and_list() {
    let st = Store::in_memory();
    let u = user_fixture("a1b2c3d4e5f60718", "Sam", Role::Admin);
    st.put_user(u.clone()).await.unwrap();
    assert_eq!(st.get_user(u.id.clone()).await, Some(u.clone()));
    assert_eq!(st.all_users().await, vec![u]);
}

#[tokio::test]
async fn sessions_expire_by_prune() {
    let st = Store::in_memory();
    st.put_session("old".into(), SessionRecord { user_id: "u".into(), expires_at: 100 }).await.unwrap();
    st.put_session("new".into(), SessionRecord { user_id: "u".into(), expires_at: 300 }).await.unwrap();
    assert_eq!(st.prune_sessions_before(200).await.unwrap(), 1);
    assert!(st.get_session("old".into()).await.is_none());
    assert!(st.get_session("new".into()).await.is_some());
}

#[tokio::test]
async fn setup_is_unfinished_on_a_fresh_database() {
    assert_eq!(Store::in_memory().setup_finished_at().await, None);
}

#[tokio::test]
async fn migrates_v8_db_to_v9_keeping_owned_and_wanted() {
    // Build a v8 file as migrates_v7_db_flags_unverifiable_selected_files does: TempDb::new("migrate_v8_v9"),
    // one owned_hashes row, one wanted row, one trakt_tokens row, meta schema_version = 8.
    // Open with Store::open, then:
    assert_eq!(Store::read_version(&db).unwrap(), 9);
    assert_eq!(store.all_owned().await.len(), 1);
    assert_eq!(store.all_wanted().await.len(), 1);
    assert_eq!(store.all_trakt_tokens().await.len(), 1);
    assert!(store.all_users().await.is_empty());
}
```

Also change the hard-coded `assert_eq!(SCHEMA_VERSION, 8)` at `store.rs:4610` to 9, and confirm `migrates_v1_db_to_current_preserving_matches` still passes unchanged.

- [ ] **Step 2: Run** `cargo test --lib store::tests::users_round_trip_and_list` and confirm it fails to compile.
- [ ] **Step 3: Implement** the types, tables and accessors with the existing `get_json` / `put_json` / `scan_json` / `remove_key` helpers. `setup_finished_at` reads the `meta` table.
- [ ] **Step 4: Run** `cargo test --lib store::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(store): schema v9 with users, sessions and UI settings`.

---

### Task 3: Watchlist entries, the record of entries that left, and leaving times

**Files:**
- Create: `src/watchlist.rs` (types only in this task), `docs/modules/watchlist.md`
- Modify: `src/store.rs`, `src/mapper.rs`, `docs/modules/store.md`

**Interfaces:**
- Produces, in `src/watchlist.rs`:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub enum EntryOrigin { Ui, StartedWatching, Trakt, Setup, DirectAdd }

  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct ListEntry {
      pub user_id: String,
      pub media_type: MediaType,
      pub tmdb_id: u64,
      pub added_at: u64,
      pub origin: EntryOrigin,
      pub keep_forever: bool,
      pub counts_from: Option<u64>,
  }

  #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub enum LeftReason { Removed, Finished }

  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct LeftRecord { pub user_id: String, pub media_type: MediaType, pub tmdb_id: u64, pub left_at: u64, pub reason: LeftReason }

  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum ListChange {
      Add(ListEntry),
      Remove { user_id: String, media_type: MediaType, tmdb_id: u64, reason: LeftReason },
      SetKeep { user_id: String, media_type: MediaType, tmdb_id: u64, keep: bool },
  }
  ```
- Produces, in `src/store.rs`:
  ```rust
  pub async fn all_list_entries(&self) -> Vec<ListEntry>;
  pub async fn all_left(&self) -> Vec<LeftRecord>;
  pub async fn all_leaving(&self) -> Vec<(MediaType, u64, u64)>;     // (type, tmdb id, since)
  pub async fn apply_list_changes(&self, changes: Vec<ListChange>, now: u64) -> Result<(), AppError>;
  pub async fn set_leaving_if_unlisted(&self, titles: Vec<(MediaType, u64)>, now: u64) -> Result<usize, AppError>;
  pub async fn clear_leaving(&self, media_type: MediaType, tmdb_id: u64) -> Result<(), AppError>;
  pub async fn remove_user(&self, id: String, now: u64) -> Result<Vec<(MediaType, u64)>, AppError>;
  ```
  Tables: `watchlist` and `list_left`, both keyed `"<user id>|<m|s>|<tmdb id>"`; `leaving`, a `TableDefinition<&str, u64>` keyed by `title_key`.

`apply_list_changes` runs in one write transaction and keeps this invariant: after it commits, a title touched by a change has a `leaving` row exactly when it has no entry left, and the row's value is the `now` of the call that removed its last entry. An `Add` also deletes that user's `list_left` row for the title. A `Remove` writes one. A `Remove` of an entry that does not exist changes nothing.

`remove_user` removes, in one transaction, the user, their sessions, their entries, their `list_left` rows and their watch state (the `watch_state` table arrives in Task 4; open it here by name once that task lands). It applies the same leaving invariant and returns the titles that started leaving.

- [ ] **Step 1: Write the failing tests** in `store.rs` `mod tests`:

```rust
#[tokio::test]
async fn the_last_entry_leaving_starts_the_clock_and_a_new_entry_stops_it() {
    let st = Store::in_memory();
    let e = |user: &str| entry_fixture(user, MediaType::Show, 1399);
    st.apply_list_changes(vec![ListChange::Add(e("u1")), ListChange::Add(e("u2"))], 100).await.unwrap();
    st.apply_list_changes(vec![remove("u1", MediaType::Show, 1399, LeftReason::Finished)], 200).await.unwrap();
    assert!(st.all_leaving().await.is_empty(), "u2 still lists it");
    st.apply_list_changes(vec![remove("u2", MediaType::Show, 1399, LeftReason::Removed)], 300).await.unwrap();
    assert_eq!(st.all_leaving().await, vec![(MediaType::Show, 1399, 300)]);
    assert_eq!(st.all_left().await.len(), 2);
    st.apply_list_changes(vec![ListChange::Add(e("u1"))], 400).await.unwrap();
    assert!(st.all_leaving().await.is_empty());
    assert_eq!(st.all_left().await.len(), 1, "re-adding drops that user's left record");
}

#[tokio::test]
async fn a_movie_and_a_show_with_one_tmdb_id_are_separate_titles() {
    let st = Store::in_memory();
    st.apply_list_changes(vec![
        ListChange::Add(entry_fixture("u1", MediaType::Movie, 550)),
        ListChange::Add(entry_fixture("u1", MediaType::Show, 550)),
    ], 100).await.unwrap();
    st.apply_list_changes(vec![remove("u1", MediaType::Movie, 550, LeftReason::Removed)], 200).await.unwrap();
    assert_eq!(st.all_leaving().await, vec![(MediaType::Movie, 550, 200)]);
    assert_eq!(st.all_list_entries().await.len(), 1);
}

#[tokio::test]
async fn removing_an_absent_entry_changes_nothing() {
    let st = Store::in_memory();
    st.apply_list_changes(vec![remove("u1", MediaType::Movie, 1, LeftReason::Removed)], 100).await.unwrap();
    assert!(st.all_leaving().await.is_empty());
    assert!(st.all_left().await.is_empty());
}

#[tokio::test]
async fn set_leaving_if_unlisted_skips_listed_titles_and_keeps_an_older_clock() {
    let st = Store::in_memory();
    st.apply_list_changes(vec![ListChange::Add(entry_fixture("u1", MediaType::Movie, 1))], 100).await.unwrap();
    let n = st.set_leaving_if_unlisted(vec![(MediaType::Movie, 1), (MediaType::Movie, 2)], 500).await.unwrap();
    assert_eq!(n, 1);
    st.set_leaving_if_unlisted(vec![(MediaType::Movie, 2)], 900).await.unwrap();
    assert_eq!(st.all_leaving().await, vec![(MediaType::Movie, 2, 500)]);
}

#[tokio::test]
async fn removing_a_user_starts_the_clock_on_titles_only_they_listed() {
    let st = Store::in_memory();
    st.put_user(user_fixture("u1", "Sam", Role::User)).await.unwrap();
    st.apply_list_changes(vec![
        ListChange::Add(entry_fixture("u1", MediaType::Movie, 1)),
        ListChange::Add(entry_fixture("u1", MediaType::Movie, 2)),
        ListChange::Add(entry_fixture("u2", MediaType::Movie, 2)),
    ], 100).await.unwrap();
    assert_eq!(st.remove_user("u1".into(), 200).await.unwrap(), vec![(MediaType::Movie, 1)]);
    assert!(st.get_user("u1".into()).await.is_none());
    assert_eq!(st.all_list_entries().await.len(), 1);
}
```

- [ ] **Step 2: Run** `cargo test --lib store::tests::the_last_entry` and confirm it fails to compile.
- [ ] **Step 3: Implement** the types and accessors. Model the transaction on `remove_trakt_account` (`store.rs:1831`), which already removes a key-prefix range inside one write transaction.
- [ ] **Step 4: Run** `cargo test --lib store::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(store): watchlist entries and leaving times`.

---

### Task 4: Watch state, title details and fetch misses

**Files:**
- Create: `src/watch_state.rs`, `src/titles.rs` (type only), `src/fetch_pacing.rs` (type only), `docs/modules/watch_state.md`
- Modify: `src/store.rs`, `src/mapper.rs`, `docs/modules/store.md`

**Interfaces:**
- Produces, in `src/watch_state.rs`:
  ```rust
  pub const MOVIE_ITEM: (u32, u32) = (0, 0);   // the single item of a movie

  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct ItemWatch { pub season: u32, pub episode: u32, pub played: bool, pub position_secs: u64, pub last_played_at: Option<u64> }

  #[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct TitleWatch { pub items: Vec<ItemWatch> }

  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct WatchUpdate { pub media_type: MediaType, pub tmdb_id: u64, pub item: ItemWatch }

  impl TitleWatch {
      /// Replace the state of `item`'s (season, episode). An item neither played nor started is removed.
      pub fn apply(&mut self, item: ItemWatch);
      /// Items watched to the end: played, no resume position, and last played at or after `counts_from` when it is set.
      pub fn watched(&self, counts_from: Option<u64>) -> Vec<(u32, u32)>;
      /// The newest `last_played_at` among items that are played or have a resume position.
      pub fn last_activity(&self) -> Option<u64>;
  }
  ```
- Produces, in `src/titles.rs`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct TitleRecord {
      pub title: String, pub year: Option<String>, pub status: Option<crate::tmdb_client::ShowStatus>,
      pub overview: String, pub poster_path: Option<String>, pub imdb_id: Option<String>,
      pub episode_count: Option<u32>,   // regular episodes TMDB lists for a show; None for a movie
      pub fetched_at: u64,
  }
  ```
- Produces, in `src/fetch_pacing.rs`:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct FetchMiss { pub misses: u32, pub last_at: u64 }
  ```
- Produces, in `src/store.rs`:
  ```rust
  pub async fn get_watch(&self, user_id: String, media_type: MediaType, tmdb_id: u64) -> Option<TitleWatch>;
  pub async fn all_watch(&self) -> Vec<(String, MediaType, u64, TitleWatch)>;
  pub async fn merge_watch(&self, user_id: String, updates: Vec<WatchUpdate>) -> Result<(), AppError>; // one transaction
  pub async fn get_title(&self, media_type: MediaType, tmdb_id: u64) -> Option<TitleRecord>;
  pub async fn put_title(&self, media_type: MediaType, tmdb_id: u64, rec: TitleRecord) -> Result<(), AppError>;
  pub async fn all_titles(&self) -> Vec<(MediaType, u64, TitleRecord)>;
  pub async fn all_fetch_misses(&self) -> std::collections::HashMap<String, FetchMiss>;
  pub async fn record_fetch_miss(&self, slot: String, now: u64) -> Result<(), AppError>;   // misses += 1, last_at = now
  pub async fn clear_fetch_miss(&self, slot: String) -> Result<(), AppError>;
  pub async fn clear_fetch_misses_for(&self, media_type: MediaType, tmdb_id: u64) -> Result<(), AppError>;
  ```
  Tables: `watch_state` keyed `"<user id>|<m|s>|<tmdb id>"`, `titles` keyed by `title_key`, `fetch_misses` keyed by the existing slot helpers `movie_slot` and `episode_slot` (`store.rs:159`).

- [ ] **Step 1: Write the failing tests.** In `watch_state.rs`:

```rust
#[test]
fn an_item_with_a_resume_position_is_not_watched_even_when_marked_played() {
    let mut w = TitleWatch::default();
    w.apply(ItemWatch { season: 1, episode: 1, played: true, position_secs: 600, last_played_at: Some(50) });
    w.apply(ItemWatch { season: 1, episode: 2, played: true, position_secs: 0, last_played_at: Some(60) });
    assert_eq!(w.watched(None), vec![(1, 2)]);
    assert_eq!(w.last_activity(), Some(60));
}

#[test]
fn counts_from_ignores_older_marks_and_marks_with_no_time() {
    let mut w = TitleWatch::default();
    w.apply(ItemWatch { season: 1, episode: 1, played: true, position_secs: 0, last_played_at: Some(50) });
    w.apply(ItemWatch { season: 1, episode: 2, played: true, position_secs: 0, last_played_at: None });
    w.apply(ItemWatch { season: 1, episode: 3, played: true, position_secs: 0, last_played_at: Some(150) });
    assert_eq!(w.watched(Some(100)), vec![(1, 3)]);
    assert_eq!(w.watched(None).len(), 3);
}

#[test]
fn applying_an_unplayed_unstarted_item_removes_it() {
    let mut w = TitleWatch::default();
    w.apply(ItemWatch { season: 1, episode: 1, played: true, position_secs: 0, last_played_at: Some(50) });
    w.apply(ItemWatch { season: 1, episode: 1, played: false, position_secs: 0, last_played_at: Some(70) });
    assert!(w.items.is_empty());
}
```

In `store.rs`:

```rust
#[tokio::test]
async fn merge_watch_changes_only_the_items_it_names() {
    let st = Store::in_memory();
    let up = |s, e, played| WatchUpdate { media_type: MediaType::Show, tmdb_id: 7, item: ItemWatch { season: s, episode: e, played, position_secs: 0, last_played_at: Some(10) } };
    st.merge_watch("u1".into(), vec![up(1, 1, true), up(1, 2, true)]).await.unwrap();
    st.merge_watch("u1".into(), vec![up(1, 2, false)]).await.unwrap();
    let w = st.get_watch("u1".into(), MediaType::Show, 7).await.unwrap();
    assert_eq!(w.watched(None), vec![(1, 1)]);
}

#[tokio::test]
async fn fetch_misses_count_up_and_clear_per_title() {
    let st = Store::in_memory();
    st.record_fetch_miss(episode_slot(7, 1, 1), 100).await.unwrap();
    st.record_fetch_miss(episode_slot(7, 1, 1), 200).await.unwrap();
    st.record_fetch_miss(movie_slot(7), 300).await.unwrap();
    assert_eq!(st.all_fetch_misses().await[&episode_slot(7, 1, 1)], FetchMiss { misses: 2, last_at: 200 });
    st.clear_fetch_misses_for(MediaType::Show, 7).await.unwrap();
    assert_eq!(st.all_fetch_misses().await.len(), 1, "the movie with the same id keeps its record");
}
```

- [ ] **Step 2: Run** `cargo test --lib watch_state::` and confirm it fails to compile.
- [ ] **Step 3: Implement** the types, `TitleWatch`'s three methods and the accessors. Finish `Store::remove_user` so it also removes the user's `watch_state` rows.
- [ ] **Step 4: Run** `cargo test --lib watch_state:: store::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(store): watch state, title details and fetch misses`.

---

### Task 5: Passwords, sessions and the user rules

**Files:**
- Create: `src/auth.rs`, `docs/modules/auth.md`
- Modify: `src/users.rs`, `src/mapper.rs`, `Cargo.toml` (add `argon2`), `THIRD-PARTY-NOTICES`, `docs/modules/users.md`

**Interfaces:**
- Consumes: `Store::{put_user, get_user, all_users, remove_user, put_session}` from Tasks 2 and 3.
- Produces, in `src/auth.rs`:
  ```rust
  pub const SESSION_TTL_SECS: u64 = 30 * 86_400;
  pub const MIN_PASSWORD_CHARS: usize = 8;
  pub fn hash_password(password: &str) -> Result<String, AppError>;   // Argon2id, PHC string, random salt
  pub fn verify_password(password: &str, phc: &str) -> bool;          // false on a malformed hash
  pub fn new_token() -> String;                                        // 32 random bytes as 64 hex characters
  pub struct SignInThrottle { /* per lowercased name */ }
  impl SignInThrottle {
      pub fn new() -> Self;
      /// Err(wait) once a name has 5 failures inside 15 minutes; the wait is 60 seconds from the last failure.
      pub fn check(&self, name: &str, now: std::time::Instant) -> Result<(), std::time::Duration>;
      pub fn record_failure(&self, name: &str, now: std::time::Instant);
      pub fn record_success(&self, name: &str);
  }
  ```
- Produces, in `src/users.rs`:
  ```rust
  #[derive(Debug, PartialEq, Eq)]
  pub enum UserError { NameInvalid, NameTaken, PasswordTooShort, NeedsCredential, JellyfinAccountTaken, LastAdmin, AdminNeedsLocalPassword, NotFound, Store(String) }
  pub struct NewUser { pub name: String, pub role: Role, pub password: Option<String>, pub jellyfin: Option<(String, String)> } // (id, username)
  pub async fn add_user(store: &Store, new: NewUser, now: u64) -> Result<UserRecord, UserError>;
  pub async fn remove_user(store: &Store, id: &str, now: u64) -> Result<Vec<(MediaType, u64)>, UserError>;
  pub async fn set_password(store: &Store, id: &str, password: Option<&str>) -> Result<(), UserError>;
  pub async fn set_role(store: &Store, id: &str, role: Role) -> Result<(), UserError>;
  pub async fn link_jellyfin(store: &Store, id: &str, jellyfin: Option<(String, String)>, now: u64) -> Result<(), UserError>;
  ```

Rules the tests pin: a name is 1 to 40 characters after trimming and unique without regard to case. A user needs a password or a Jellyfin link. A Jellyfin account links to one user. After any change, at least one admin has a local password. Linking sets `tracking_since` to `now` when it was `None`.

- [ ] **Step 1: Write the failing tests.** In `auth.rs`:

```rust
#[test]
fn a_hash_verifies_only_its_own_password_and_is_salted() {
    let a = hash_password("correct horse").unwrap();
    let b = hash_password("correct horse").unwrap();
    assert_ne!(a, b);
    assert!(a.starts_with("$argon2id$"));
    assert!(verify_password("correct horse", &a));
    assert!(!verify_password("wrong", &a));
    assert!(!verify_password("correct horse", "not-a-hash"));
}

#[test]
fn tokens_are_64_hex_characters_and_differ() {
    let (a, b) = (new_token(), new_token());
    assert_eq!(a.len(), 64);
    assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b);
}

#[test]
fn five_failures_lock_a_name_for_a_minute_whatever_its_case() {
    let t = SignInThrottle::new();
    let t0 = std::time::Instant::now();
    for _ in 0..5 { t.record_failure("Sam", t0); }
    assert!(t.check("sam", t0).is_err());
    assert!(t.check("sam", t0 + std::time::Duration::from_secs(61)).is_ok());
    assert!(t.check("jo", t0).is_ok());
}
```

In `users.rs`:

```rust
#[tokio::test]
async fn the_rules_for_adding_a_user() {
    let st = Store::in_memory();
    let new = |name: &str, pw: Option<&str>| NewUser { name: name.into(), role: Role::User, password: pw.map(Into::into), jellyfin: None };
    assert_eq!(add_user(&st, new("  ", Some("password1")), 1).await.unwrap_err(), UserError::NameInvalid);
    assert_eq!(add_user(&st, new("Sam", None), 1).await.unwrap_err(), UserError::NeedsCredential);
    assert_eq!(add_user(&st, new("Sam", Some("short")), 1).await.unwrap_err(), UserError::PasswordTooShort);
    let sam = add_user(&st, new("Sam", Some("password1")), 1).await.unwrap();
    assert_eq!(sam.id.len(), 16);
    assert_eq!(add_user(&st, new("sam", Some("password1")), 1).await.unwrap_err(), UserError::NameTaken);
}

#[tokio::test]
async fn the_last_admin_with_a_local_password_is_protected() {
    let st = Store::in_memory();
    let admin = add_user(&st, NewUser { name: "Sam".into(), role: Role::Admin, password: Some("password1".into()), jellyfin: None }, 1).await.unwrap();
    assert_eq!(remove_user(&st, &admin.id, 2).await.unwrap_err(), UserError::LastAdmin);
    assert_eq!(set_role(&st, &admin.id, Role::User).await.unwrap_err(), UserError::LastAdmin);
    assert_eq!(set_password(&st, &admin.id, None).await.unwrap_err(), UserError::AdminNeedsLocalPassword);
}

#[tokio::test]
async fn one_jellyfin_account_links_to_one_user_and_linking_starts_tracking() {
    let st = Store::in_memory();
    let mk = |n: &str| NewUser { name: n.into(), role: Role::User, password: Some("password1".into()), jellyfin: None };
    let a = add_user(&st, mk("A"), 1).await.unwrap();
    let b = add_user(&st, mk("B"), 1).await.unwrap();
    link_jellyfin(&st, &a.id, Some(("jf1".into(), "alice".into())), 50).await.unwrap();
    assert_eq!(st.get_user(a.id.clone()).await.unwrap().tracking_since, Some(50));
    assert_eq!(link_jellyfin(&st, &b.id, Some(("jf1".into(), "alice".into())), 60).await.unwrap_err(), UserError::JellyfinAccountTaken);
}
```

- [ ] **Step 2: Run** `cargo test --lib auth:: users::` and confirm it fails to compile.
- [ ] **Step 3: Add `argon2`** with `cargo add argon2`, then implement. Draw the salt and tokens from the `rand` crate already in the tree.
- [ ] **Step 4: Run** `cargo test --lib auth:: users::` and confirm it passes.
- [ ] **Step 5: Run** `cargo audit --deny warnings` and regenerate `THIRD-PARTY-NOTICES`.
- [ ] **Step 6: Run the gate and commit** as `feat(auth): password hashing, session tokens and the user rules`.

---

### Task 6: Jellyfin reads

**Files:**
- Modify: `src/jellyfin_client.rs`, `docs/modules/jellyfin_client.md`
- Create: `tests/jellyfin_live_test.rs`; modify `docs/development.md`

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct JellyfinUser { pub id: String, pub name: String }

  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum JellyfinKind { Movie, Episode }

  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct JellyfinItem {
      pub id: String,
      pub kind: JellyfinKind,
      pub path: Option<String>,
      pub tmdb_id: Option<u64>,        // a movie's own id; for an episode, its SERIES' id
      pub season: Option<u32>,
      pub episode: Option<u32>,
      pub played: bool,
      pub position_secs: u64,          // PlaybackPositionTicks / 10_000_000
      pub last_played_at: Option<u64>, // LastPlayedDate as unix seconds
  }

  impl JellyfinClient {
      pub fn mount_path(&self) -> &str;
      pub async fn users(&self) -> Result<Vec<JellyfinUser>, AppError>;
      /// Ok(Some(user id)) when the credentials are right, Ok(None) when Jellyfin answers 401, Err when it cannot be reached.
      pub async fn authenticate(&self, username: &str, password: &str) -> Result<Option<String>, AppError>;
      /// Every movie and episode the server holds, with this user's state. Fails as a whole if any page fails.
      pub async fn user_items(&self, user_id: &str) -> Result<Vec<JellyfinItem>, AppError>;
      pub async fn user_item(&self, user_id: &str, item_id: &str) -> Result<Option<JellyfinItem>, AppError>;
  }
  ```

Requests: `GET /Users`; `POST /Users/AuthenticateByName` with `{"Username","Pw"}`; `GET /Items?userId=…&recursive=true&includeItemTypes=Movie,Episode&fields=ProviderIds,Path&enableUserData=true&startIndex=…&limit=1000`, repeated until `startIndex` reaches `TotalRecordCount`; and one `GET /Items?recursive=true&includeItemTypes=Series&fields=ProviderIds` to map each episode's `SeriesId` to a TMDB id. These routes differ between Jellyfin versions. Before writing the parser, run the live test below against a real server and save two real responses (trimmed, names changed) as `tests/fixtures/jellyfin/items_page.json` and `series.json`; the unit tests parse those files.
If this machine has no `JELLYFIN_URL` and `JELLYFIN_API_KEY`, write the two fixtures by hand in the shape Jellyfin's API documents (`Items[]` with `Id`, `Type`, `Path`, `ProviderIds.Tmdb`, `SeriesId`, `ParentIndexNumber`, `IndexNumber`, and `UserData` with `Played`, `PlaybackPositionTicks`, `LastPlayedDate`; `TotalRecordCount` beside `Items`), and say in the report that they are unverified against a real server.

- [ ] **Step 1: Write the live test** in `tests/jellyfin_live_test.rs`, `#[ignore]`, read-only, skipped when `JELLYFIN_URL` or `JELLYFIN_API_KEY` is unset or blank: it lists the users, reads the first user's items and prints the counts by kind and how many carry a TMDB id. Run it with `cargo test --test jellyfin_live_test -- --ignored --show-output` and save the fixtures.
- [ ] **Step 2: Write the failing unit tests** in `jellyfin_client.rs`, each against `test_loopback::serve_fn`:

```rust
#[tokio::test]
async fn user_items_follows_every_page_and_maps_user_data() {
    // serve_fn answers startIndex=0 with 2 items and TotalRecordCount 3, startIndex=2 with the third,
    // and the Series listing with one series whose ProviderIds.Tmdb is "1399".
    let items = client.user_items("u1").await.unwrap();
    assert_eq!(items.len(), 3);
    let ep = items.iter().find(|i| i.kind == JellyfinKind::Episode).unwrap();
    assert_eq!((ep.tmdb_id, ep.season, ep.episode), (Some(1399), Some(1), Some(2)));
    assert_eq!(ep.position_secs, 600);                 // PlaybackPositionTicks 6_000_000_000
    assert_eq!(ep.last_played_at, Some(1_795_000_000)); // from LastPlayedDate
}

#[tokio::test]
async fn user_items_fails_as_a_whole_when_a_page_fails() {
    // startIndex=0 answers 200, startIndex=2 answers 500.
    assert!(client.user_items("u1").await.is_err());
}

#[tokio::test]
async fn authenticate_tells_a_wrong_password_from_an_unreachable_server() {
    assert_eq!(ok_client.authenticate("alice", "right").await.unwrap(), Some("jf1".to_string()));
    assert_eq!(ok_client.authenticate("alice", "wrong").await.unwrap(), None); // 401
    assert!(dead_client.authenticate("alice", "right").await.is_err());       // http://127.0.0.1:9
}

#[tokio::test]
async fn the_password_is_never_logged() {
    // Capture logs with test_log; authenticate with password "s3cret-pw" against a 500 server.
    assert!(!captured.contains("s3cret-pw"));
}
```

- [ ] **Step 3: Run** `cargo test --lib jellyfin_client::` and confirm the new tests fail.
- [ ] **Step 4: Implement** the four methods with the existing `auth_header`. Retry a transport failure, 429 and 5xx up to 3 times with a 2 second pause.
- [ ] **Step 5: Run** `cargo test --lib jellyfin_client::` and confirm it passes.
- [ ] **Step 6: Document** the live test in `docs/development.md` beside the other live binaries. It is not part of the gate.
- [ ] **Step 7: Run the gate and commit** as `feat(jellyfin): read users and per-user watch state`.

---

### Task 7: Jellyfin watch state into the store

**Files:**
- Create: `src/jellyfin_sync.rs`, `docs/modules/jellyfin_sync.md`
- Modify: `src/mapper.rs`, `src/scheduler.rs`, `docs/modules/scheduler.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: `JellyfinClient::{user_items, mount_path}` (Task 6), `Store::{merge_watch, all_watch, all_users}` (Tasks 2, 4), `vfs::parse_se_all`.
- Produces:
  ```rust
  /// The titles and items a Jellyfin item stands for. A double episode yields two entries. Empty when it cannot be mapped.
  pub(crate) fn titles_of_item(item: &JellyfinItem, mount_path: &str) -> Vec<(MediaType, u64, (u32, u32))>;
  /// One update per mapped item. `previous` is the user's stored state, used to time an undated change.
  pub(crate) fn updates_for(items: &[JellyfinItem], mount_path: &str,
      previous: &std::collections::HashMap<(MediaType, u64), TitleWatch>, now: u64) -> Vec<WatchUpdate>;
  pub async fn sync_user(store: &Store, jellyfin: &JellyfinClient, user: &UserRecord, now: u64) -> Result<usize, AppError>;
  #[derive(Debug, Default, PartialEq, Eq)]
  pub struct SyncOutcome { pub synced: usize, pub failed: usize }
  pub async fn sync_all(app: &AppState, now: u64) -> SyncOutcome;
  ```

Mapping, in order:
1. The item's path is under `mount_path`. The first segment below it is `Movies` or `Shows`, and the next folder name ends in `[tmdbid-N]`. For a show, `vfs::parse_se_all` on the file's base name gives the episodes. A movie maps to `MOVIE_ITEM`.
2. Otherwise the item's `tmdb_id`, with `season` and `episode` for an episode.
3. Otherwise nothing.

Timing an undated change: when an item is played or has a resume position and Jellyfin gave no `last_played_at`, keep the stored item's time if its played mark and position are unchanged, and use `now` otherwise.

`sync_all` reads only users with a `jellyfin_user_id`. A user whose read fails counts as failed and none of their state changes.

- [ ] **Step 1: Write the failing tests** in `jellyfin_sync.rs`:

```rust
#[test]
fn an_item_under_the_mount_maps_by_its_folder_and_file_name() {
    let ep = item(JellyfinKind::Episode, Some("/mnt/media/Shows/Game of Thrones [tmdbid-1399]/Season 01/Game of Thrones (2011) - S01E01-E02.mkv"), None, None, None);
    assert_eq!(titles_of_item(&ep, "/mnt/media"), vec![(MediaType::Show, 1399, (1, 1)), (MediaType::Show, 1399, (1, 2))]);
    let film = item(JellyfinKind::Movie, Some("/mnt/media/Movies/Sintel [tmdbid-45745]/Sintel.mkv"), None, None, None);
    assert_eq!(titles_of_item(&film, "/mnt/media"), vec![(MediaType::Movie, 45745, MOVIE_ITEM)]);
}

#[test]
fn an_item_outside_the_mount_maps_by_its_provider_id() {
    let film = item(JellyfinKind::Movie, Some("/data/films/Sintel.mkv"), Some(45745), None, None);
    assert_eq!(titles_of_item(&film, "/mnt/media"), vec![(MediaType::Movie, 45745, MOVIE_ITEM)]);
    let ep = item(JellyfinKind::Episode, Some("/data/tv/x.mkv"), Some(1399), Some(1), Some(2));
    assert_eq!(titles_of_item(&ep, "/mnt/media"), vec![(MediaType::Show, 1399, (1, 2))]);
    let unknown = item(JellyfinKind::Movie, Some("/data/films/x.mkv"), None, None, None);
    assert!(titles_of_item(&unknown, "/mnt/media").is_empty());
}

// Review Focus 1
#[test]
fn a_played_item_with_no_date_is_timed_when_first_seen_and_keeps_that_time() {
    let played = played_item_without_date(MediaType::Movie, 45745);
    let first = updates_for(&[played.clone()], "/mnt/media", &HashMap::new(), 1000);
    assert_eq!(first[0].item.last_played_at, Some(1000));
    let mut stored = HashMap::new();
    stored.insert((MediaType::Movie, 45745), TitleWatch { items: vec![first[0].item.clone()] });
    let second = updates_for(&[played], "/mnt/media", &stored, 2000);
    assert_eq!(second[0].item.last_played_at, Some(1000), "an unchanged item keeps its first time");
}

// Review Focus 2
#[tokio::test]
async fn state_for_a_title_jellyfin_no_longer_reports_is_kept() {
    // Store: user u1 has S01E01 of show 1399 played. The loopback Jellyfin now lists only movie 45745, unplayed.
    sync_user(&store, &client, &user, 2000).await.unwrap();
    assert_eq!(store.get_watch("u1".into(), MediaType::Show, 1399).await.unwrap().watched(None), vec![(1, 1)]);
}

#[tokio::test]
async fn marking_an_item_unplayed_in_jellyfin_clears_it() {
    // Store: movie 45745 played. Jellyfin lists it with Played false and position 0.
    sync_user(&store, &client, &user, 2000).await.unwrap();
    assert!(store.get_watch("u1".into(), MediaType::Movie, 45745).await.is_none_or(|w| w.items.is_empty()));
}

#[tokio::test]
async fn a_failed_read_changes_nothing_and_is_counted() {
    // Jellyfin answers 500 to the second page. u1 is linked, u2 is not.
    assert_eq!(sync_all(&app, 2000).await, SyncOutcome { synced: 0, failed: 1 });
    assert_eq!(store.all_watch().await, before);
}
```

- [ ] **Step 2: Run** `cargo test --lib jellyfin_sync::` and confirm it fails to compile.
- [ ] **Step 3: Implement** the four functions.
- [ ] **Step 4: Schedule it.** In `scheduler::run`, when `app.jellyfin_client` is set, spawn `periodic(Duration::from_secs(app.config.watchlist.jellyfin_sync_interval_secs), …)` calling `sync_all` and logging the outcome at debug, or at warn when `failed > 0`.
- [ ] **Step 5: Run** `cargo test --lib jellyfin_sync:: scheduler::` and confirm it passes.
- [ ] **Step 6: Run the gate and commit** as `feat(jellyfin): keep each linked user's watch state in the store`.

---

### Task 8: Title details, posters and quality labels

**Files:**
- Modify: `src/tmdb_client.rs`, `src/titles.rs`, `src/release.rs`, `src/tasks.rs` (daily maintenance), `docs/modules/tmdb_client.md`, `docs/modules/release.md`, `docs/modules/tasks.md`; create `docs/modules/titles.md`

**Interfaces:**
- Produces, in `src/tmdb_client.rs`:
  ```rust
  #[derive(Debug, Clone, Default, PartialEq, Eq)]
  pub struct TitleCard { pub title: String, pub year: Option<String>, pub status: Option<ShowStatus>, pub overview: String,
      pub poster_path: Option<String>, pub imdb_id: Option<String>, pub episode_count: Option<u32> }
  pub(crate) fn parse_title_card(v: &serde_json::Value, kind: MediaType) -> TitleCard;
  pub async fn title_card(&self, tmdb_id: u64, kind: MediaType) -> Result<TitleCard, reqwest::Error>; // /movie/{id} or /tv/{id}, append_to_response=external_ids
  pub async fn poster(&self, size: &str, file: &str) -> Result<bytes::Bytes, reqwest::Error>;         // {image base}/{size}/{file}
  // TmdbSearchResult gains two optional fields:
  pub poster_path: Option<String>,
  pub overview: Option<String>,
  ```
  The image base is `https://image.tmdb.org/t/p` and, like `base_url`, is replaceable in tests. `episode_count` is the sum of `seasons[].episode_count` over seasons numbered above 0.
- Produces, in `src/titles.rs`:
  ```rust
  pub const TITLE_MAX_AGE_SECS: u64 = 7 * 86_400;
  /// The cached record when it is younger than TITLE_MAX_AGE_SECS, otherwise a fresh one from TMDB.
  /// A failed fetch returns the stale record. An IMDB id already stored is kept when TMDB returns none.
  pub async fn ensure_title(store: &Store, tmdb: &TmdbClient, media_type: MediaType, tmdb_id: u64, now: u64) -> Option<TitleRecord>;
  pub async fn refresh_titles(store: &Store, tmdb: &TmdbClient, titles: &[(MediaType, u64)], now: u64) -> usize;
  ```
- Produces, in `src/release.rs`:
  ```rust
  impl QualitySummary { pub fn label(&self) -> String }
  ```

- [ ] **Step 1: Write the failing tests.**

```rust
// tmdb_client.rs
#[test]
fn parse_title_card_reads_a_show() {
    let v = serde_json::json!({"name":"Game of Thrones","first_air_date":"2011-04-17","status":"Ended","overview":"Nine noble families.",
        "poster_path":"/abc.jpg","external_ids":{"imdb_id":"tt0944947"},
        "seasons":[{"season_number":0,"episode_count":50},{"season_number":1,"episode_count":10},{"season_number":2,"episode_count":10}]});
    let c = parse_title_card(&v, MediaType::Show);
    assert_eq!((c.title.as_str(), c.year.as_deref(), c.status), ("Game of Thrones", Some("2011"), Some(ShowStatus::Ended)));
    assert_eq!((c.poster_path.as_deref(), c.imdb_id.as_deref(), c.episode_count), (Some("/abc.jpg"), Some("tt0944947"), Some(20)));
}

// titles.rs
#[tokio::test]
async fn ensure_title_fetches_once_then_serves_the_cache_until_it_is_a_week_old() {
    assert!(ensure_title(&store, &tmdb, MediaType::Movie, 45745, 1000).await.is_some());
    ensure_title(&store, &tmdb, MediaType::Movie, 45745, 1000 + TITLE_MAX_AGE_SECS - 1).await;
    assert_eq!(server.hits("/movie/45745"), 1);
    ensure_title(&store, &tmdb, MediaType::Movie, 45745, 1000 + TITLE_MAX_AGE_SECS).await;
    assert_eq!(server.hits("/movie/45745"), 2);
}

#[tokio::test]
async fn ensure_title_keeps_a_stored_imdb_id_tmdb_does_not_have_and_survives_an_outage() {
    // Store a record with imdb_id Some("tt7654321"), fetched_at 0. TMDB answers without external_ids.imdb_id.
    assert_eq!(ensure_title(&store, &tmdb, MediaType::Show, 9, 10_000_000).await.unwrap().imdb_id.as_deref(), Some("tt7654321"));
    // With TmdbClient::offline(), the stale record is still returned.
    assert!(ensure_title(&store, &offline, MediaType::Show, 9, 20_000_000).await.is_some());
}

// release.rs
#[test]
fn quality_labels() {
    let q = |resolution, source_tier| QualitySummary { resolution, source_tier, ..Default::default() };
    assert_eq!(q(2160, 8000).label(), "4K Remux");
    assert_eq!(q(1080, 6000).label(), "1080p BluRay");
    assert_eq!(q(720, 3000).label(), "720p WEB");
    assert_eq!(q(480, 1000).label(), "SD HDTV");
    assert_eq!(q(1080, 0).label(), "1080p");
    assert_eq!(q(0, 0).label(), "Unknown quality");
}
```

- [ ] **Step 2: Run** `cargo test --lib titles:: quality_labels parse_title_card` and confirm they fail.
- [ ] **Step 3: Implement.** Resolution: 2160 and above is "4K", 1080 "1080p", 720 "720p", any other non-zero "SD". Source tier: 8000 and above "Remux", 6000 "BluRay", 3000 "WEB", 1000 "HDTV".
- [ ] **Step 4: Call it daily.** In `scan_tick`'s maintenance branch (the `maintenance_due` block near `tasks.rs:877`), call `refresh_titles` for every owned and every listed title, and `store.prune_sessions_before(now)`.
- [ ] **Step 5: Run** `cargo test --lib` and confirm it passes.
- [ ] **Step 6: Run the gate and commit** as `feat(titles): cache title details and poster paths from TMDB`.

---

### Task 9: The pure list rules

**Files:**
- Modify: `src/watchlist.rs`, `docs/modules/watchlist.md`

**Interfaces:**
- Consumes: `TitleWatch` (Task 4), `UserRecord` (Task 2), `TitleRecord` (Task 4), `wanted::is_regular_episode`.
- Produces:
  ```rust
  /// New activity: the newest watch time is later than both `tracking_since` and `left_at`.
  pub fn started_watching(watch: &TitleWatch, tracking_since: u64, left_at: Option<u64>) -> bool;
  pub fn movie_finished(watch: Option<&TitleWatch>, counts_from: Option<u64>) -> bool;
  /// Ended, the aired set is complete and has a regular episode, and every aired regular episode is watched.
  pub fn show_finished(watch: Option<&TitleWatch>, counts_from: Option<u64>,
      status: Option<crate::tmdb_client::ShowStatus>, aired: &[(u32, u32)], aired_complete: bool) -> bool;
  /// The estimate used when an entry is created: Ended, and at least `episode_count` regular episodes watched.
  pub fn show_probably_finished(watch: Option<&TitleWatch>, title: Option<&TitleRecord>) -> bool;
  /// `counts_from` is `Some(now)` exactly when `already_finished`.
  pub fn new_entry(user_id: &str, media_type: MediaType, tmdb_id: u64, origin: EntryOrigin, now: u64, already_finished: bool) -> ListEntry;

  pub struct ListInputs<'a> {
      pub users: &'a [UserRecord],
      pub entries: &'a [ListEntry],
      pub left: &'a [LeftRecord],
      pub watch: &'a [(String, MediaType, u64, TitleWatch)],
      pub in_library: &'a std::collections::BTreeSet<(MediaType, u64)>,
  }
  /// Entries to add because a user started watching, and movie entries to remove because the user finished.
  /// Shows are finished by the episode monitor, which has the aired set (Task 12).
  pub fn plan_list_changes(inp: &ListInputs<'_>, now: u64) -> Vec<ListChange>;
  ```

- [ ] **Step 1: Write the failing tests** in `watchlist.rs`. Each builds a `ListInputs` through a small `Fixture` helper local to the test module.

```rust
#[test]
fn new_activity_on_a_library_title_adds_it_to_the_watchers_list() {
    let mut f = Fixture::with_user("u1", Some(100));          // tracking_since 100
    f.in_library(MediaType::Show, 1399);
    f.watch("u1", MediaType::Show, 1399, item(1, 1, false, 600, Some(150)));
    let changes = plan_list_changes(&f.inputs(), 200);
    assert_eq!(changes, vec![ListChange::Add(ListEntry { user_id: "u1".into(), media_type: MediaType::Show, tmdb_id: 1399,
        added_at: 200, origin: EntryOrigin::StartedWatching, keep_forever: false, counts_from: None })]);
}

#[test]
fn nothing_is_added_for_old_progress_a_title_outside_the_library_or_an_untracked_user() {
    let mut f = Fixture::with_user("u1", Some(100));
    f.in_library(MediaType::Show, 1);
    f.watch("u1", MediaType::Show, 1, item(1, 1, false, 600, Some(90)));    // before tracking began
    f.watch("u1", MediaType::Show, 2, item(1, 1, false, 600, Some(150)));   // not in the library
    f.user("u2", None);
    f.watch("u2", MediaType::Show, 1, item(1, 1, false, 600, Some(150)));   // u2 is not tracked
    assert!(plan_list_changes(&f.inputs(), 200).is_empty());
}

#[test]
fn removing_a_title_by_hand_holds_until_the_user_watches_more() {
    let mut f = Fixture::with_user("u1", Some(100));
    f.in_library(MediaType::Show, 1399);
    f.watch("u1", MediaType::Show, 1399, item(1, 1, false, 600, Some(150)));
    f.left("u1", MediaType::Show, 1399, 160, LeftReason::Removed);
    assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    f.watch("u1", MediaType::Show, 1399, item(1, 2, false, 300, Some(170)));
    assert_eq!(plan_list_changes(&f.inputs(), 200).len(), 1);
}

#[test]
fn a_finished_movie_leaves_the_list_unless_it_is_kept_forever() {
    let mut f = Fixture::with_user("u1", Some(100));
    f.in_library(MediaType::Movie, 1);
    f.in_library(MediaType::Movie, 2);
    f.entry("u1", MediaType::Movie, 1, false, None);
    f.entry("u1", MediaType::Movie, 2, true, None);                          // keep forever
    f.watch("u1", MediaType::Movie, 1, item(0, 0, true, 0, Some(150)));
    f.watch("u1", MediaType::Movie, 2, item(0, 0, true, 0, Some(150)));
    assert_eq!(plan_list_changes(&f.inputs(), 200),
        vec![ListChange::Remove { user_id: "u1".into(), media_type: MediaType::Movie, tmdb_id: 1, reason: LeftReason::Finished }]);
}

#[test]
fn a_rewatch_entry_ignores_the_old_watch_and_a_movie_finished_unlisted_gets_no_entry() {
    let mut f = Fixture::with_user("u1", Some(100));
    f.in_library(MediaType::Movie, 1);
    f.entry("u1", MediaType::Movie, 1, false, Some(180));                     // counts_from 180
    f.watch("u1", MediaType::Movie, 1, item(0, 0, true, 0, Some(150)));
    f.in_library(MediaType::Movie, 2);
    f.watch("u1", MediaType::Movie, 2, item(0, 0, true, 0, Some(190)));       // watched whole, never listed
    assert!(plan_list_changes(&f.inputs(), 200).is_empty());
}

#[test]
fn a_show_is_finished_only_when_ended_complete_and_every_regular_episode_is_watched() {
    let w = watch_of(&[(0, 1), (1, 1), (1, 2)]);                               // a special and two episodes, all watched
    let aired = [(0, 1), (1, 1), (1, 2)];
    assert!(show_finished(Some(&w), None, Some(ShowStatus::Ended), &aired, true));
    assert!(!show_finished(Some(&w), None, Some(ShowStatus::Returning), &aired, true));
    assert!(!show_finished(Some(&w), None, Some(ShowStatus::Ended), &aired, false));
    assert!(!show_finished(Some(&w), None, Some(ShowStatus::Ended), &[(1, 1), (1, 2), (1, 3)], true));
    assert!(!show_finished(Some(&w), None, Some(ShowStatus::Ended), &[(0, 1)], true), "no regular episode aired");
}

#[test]
fn new_entry_sets_counts_from_only_for_a_title_already_finished() {
    assert_eq!(new_entry("u1", MediaType::Movie, 1, EntryOrigin::Ui, 500, true).counts_from, Some(500));
    assert_eq!(new_entry("u1", MediaType::Movie, 1, EntryOrigin::Ui, 500, false).counts_from, None);
}
```

- [ ] **Step 2: Run** `cargo test --lib watchlist::` and confirm it fails to compile.
- [ ] **Step 3: Implement** the six functions.
- [ ] **Step 4: Run** `cargo test --lib watchlist::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(watchlist): the rules that add and remove list entries`.

---

### Task 10: Fetch pacing

**Files:**
- Modify: `src/fetch_pacing.rs`; create `docs/modules/fetch_pacing.md`

**Interfaces:**
- Consumes: `Store::{all_fetch_misses, record_fetch_miss, clear_fetch_miss}` (Task 4), `acquire::AcquireOutcome`.
- Produces:
  ```rust
  pub const FIRST_RETRY_SECS: u64 = 86_400;
  pub const LATER_RETRY_SECS: u64 = 7 * 86_400;
  /// One miss is due a day after it; two or more are due a week after the last.
  pub fn miss_due(miss: &FetchMiss, now: u64) -> bool;
  /// Stable sort: items with `Some(added_at)` first, oldest first, then the rest in their existing order.
  pub fn ui_first<T>(ops: &mut [T], ui_added_at: impl Fn(&T) -> Option<u64>);

  pub struct FetchPacer { /* budget left, the misses, now, a count of deferred slots */ }
  impl FetchPacer {
      pub async fn load(store: &Store, budget: usize, now: u64) -> Self;
      /// False when the slot's miss is not yet due, or the budget is spent. Admitting spends one unit.
      pub fn admit(&mut self, slot: &str) -> bool;
      /// NoAcceptableRelease records a miss. Acquired or Pending clears one. Any other outcome, or None, changes nothing.
      pub async fn settle(&mut self, store: &Store, slot: &str, outcome: Option<&AcquireOutcome>);
      pub fn deferred(&self) -> usize;
  }
  ```

- [ ] **Step 1: Write the failing tests.**

```rust
#[test]
fn a_first_miss_waits_a_day_and_later_misses_wait_a_week() {
    assert!(!miss_due(&FetchMiss { misses: 1, last_at: 1000 }, 1000 + 86_399));
    assert!(miss_due(&FetchMiss { misses: 1, last_at: 1000 }, 1000 + 86_400));
    assert!(!miss_due(&FetchMiss { misses: 2, last_at: 1000 }, 1000 + 604_799));
    assert!(miss_due(&FetchMiss { misses: 2, last_at: 1000 }, 1000 + 604_800));
}

#[test]
fn ui_added_titles_go_first_oldest_first_and_the_rest_keep_their_order() {
    let mut ops = vec![("a", None), ("b", Some(300)), ("c", None), ("d", Some(100))];
    ui_first(&mut ops, |o| o.1);
    assert_eq!(ops.iter().map(|o| o.0).collect::<Vec<_>>(), vec!["d", "b", "a", "c"]);
}

#[tokio::test]
async fn the_pacer_spends_its_budget_skips_recent_misses_and_records_new_ones() {
    let st = Store::in_memory();
    st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
    let mut p = FetchPacer::load(&st, 2, 2000).await;
    assert!(!p.admit(&movie_slot(1)), "missed 1000 seconds ago");
    assert!(p.admit(&movie_slot(2)));
    assert!(p.admit(&movie_slot(3)));
    assert!(!p.admit(&movie_slot(4)), "budget of 2 is spent");
    assert_eq!(p.deferred(), 2);
    p.settle(&st, &movie_slot(2), Some(&AcquireOutcome::NoAcceptableRelease)).await;
    p.settle(&st, &movie_slot(3), Some(&AcquireOutcome::TemporarilyUnavailable)).await;
    let misses = st.all_fetch_misses().await;
    assert_eq!(misses[&movie_slot(2)], FetchMiss { misses: 1, last_at: 2000 });
    assert!(!misses.contains_key(&movie_slot(3)));
}

#[tokio::test]
async fn a_miss_survives_a_reload_and_a_later_success_clears_it() {
    let st = Store::in_memory();
    st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
    let mut p = FetchPacer::load(&st, 5, 1000 + 86_400).await;
    assert!(p.admit(&movie_slot(1)));
    p.settle(&st, &movie_slot(1), Some(&AcquireOutcome::Pending("h".into()))).await;
    assert!(st.all_fetch_misses().await.is_empty());
}
```

- [ ] **Step 2: Run** `cargo test --lib fetch_pacing::` and confirm it fails to compile.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --lib fetch_pacing::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(fetch): a per-run budget and a back-off for searches that find nothing`.

---

### Task 11: Drive the reconcile core from the watchlists

This is the cut-over. After it, the Trakt sync is no longer scheduled and the `wanted` table is read only by setup (Task 16).

**Files:**
- Modify: `src/wanted.rs`, `src/tasks.rs`, `src/scheduler.rs`, `docs/modules/wanted.md`, `docs/modules/tasks.md`, `docs/modules/scheduler.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: `Store::{all_list_entries, all_watch, all_leaving, load_all_matches}`, `tasks::multi_feature_hashes`, `TitleWatch::watched`.
- Produces, in `src/wanted.rs` (replacing `WantedRecord` inputs, `RemoveReason`, both triggers and `Owned.provenance`):
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct Lister {
      pub user_id: String,
      pub watched_episodes: Vec<(u32, u32)>, // already filtered by the entry's counts_from
      pub keep_forever: bool,
      pub ui_added_at: Option<u64>,          // Some(added_at) when the entry's origin is Ui
  }
  pub struct Owned { pub hash: String, pub available: bool, pub owned_episodes: Vec<(u32, u32)>, pub covered_episodes: Vec<(u32, u32)> }
  pub struct TitleView {
      pub tmdb_id: u64, pub media_type: MediaType, pub listers: Vec<Lister>, pub owned: Option<Owned>,
      pub aired_episodes: Vec<(u32, u32)>, pub leaving_since: Option<u64>, pub exempt_from_removal: bool,
  }
  pub enum Action { AcquireMovie { tmdb_id: u64 }, AcquireEpisode { tmdb_id: u64, season: u32, episode: u32 }, Remove { tmdb_id: u64, hash: String } }
  pub fn removal_due(leaving_since: Option<u64>, now: u64, delay_secs: u64) -> bool;
  pub fn reconcile_title(title: &TitleView, now: u64, removal_delay_secs: u64) -> Vec<Action>;
  ```
  `SPECIALS_SEASON` and `is_regular_episode` stay.
- Produces, in `src/tasks.rs`:
  ```rust
  pub(crate) async fn group_listers_by_title(store: &Store) -> BTreeMap<(MediaType, u64), Vec<Lister>>;   // replaces group_wanted_by_tmdb
  pub(crate) fn provenance_from_listers(listers: &[Lister]) -> Provenance;                                // one Watchlist entry per user id
  pub(crate) enum ReconcileOp {
      Acquire { tmdb_id: u64, kind: MediaKind, season: Option<u32>, episode: Option<u32>, provenance: Provenance,
                imdb_id: Option<String>, ui_added_at: Option<u64> },
      Remove { media_type: MediaType, tmdb_id: u64, hashes: Vec<String> },
  }
  pub(crate) async fn plan_reconcile_ops(store: &Store, torrents: &[Torrent], now: u64, removal_delay_secs: u64) -> Vec<ReconcileOp>;
  pub async fn reconcile_wanted(engine: &AcquisitionEngine, provider: &Arc<dyn DebridProvider>, tmdb: &TmdbClient, store: &Store,
      read_activity: &Arc<ReadActivity>, idle_window: Duration, removal_delay_secs: u64, now: u64);
  fn plan_episode_actions(tmdb_id: u64, listers: &[Lister], owned_group: Option<&OwnedGroup>,
      present: &HashSet<String>, aired: &AiredEpisodes, listing_suspect: bool) -> Vec<crate::wanted::Action>;
  pub async fn monitor_episodes(engine: &AcquisitionEngine, provider: &Arc<dyn DebridProvider>, tmdb: &TmdbClient, store: &Store,
      assumed: &AssumedCoverage);
  ```
- Produces, in `src/scheduler.rs`:
  ```rust
  /// Like `periodic`, and also runs the job as soon as `nudge` is notified.
  pub async fn periodic_or_nudged<F, Fut>(interval: Duration, nudge: Arc<tokio::sync::Notify>, shutdown: watch::Receiver<bool>, job: F)
  where F: FnMut() -> Fut, Fut: std::future::Future<Output = ()>;
  ```
  and on `AppState`: `pub reconcile_nudge: Arc<tokio::sync::Notify>`.

The rules `reconcile_title` implements:

- No lister: `Remove` when the title is owned, not exempt, and `removal_due`. Otherwise nothing.
- A lister, movie: `AcquireMovie` when the title is not owned or not available.
- A lister, show: for each aired regular episode no present or pending copy covers, `AcquireEpisode` unless every lister has watched it. An episode the group owned is fetched even when watched if any lister has `keep_forever`.
- A title with a lister ignores `leaving_since`.

In `tasks.rs`:

- `plan_reconcile_ops` plans `Remove` for movies and shows alike and `Acquire` for movies. A removal takes every hash of the group (`OwnedGroup.hashes`). `exempt_from_removal` is true when any of the group's hashes is in `multi_feature_hashes` of `store.load_all_matches()`, as `upgrade.rs:124` computes it. A suspect listing still drops every `Remove`.
- `monitor_episodes` loops over listed shows and only acquires. It no longer removes anything, so it loses its `read_activity`, `idle_window` and `remove_finished_shows` parameters. `guard_removal_on_incomplete_aired` and `removal_hashes` are deleted.
- An `Acquire` carries `provenance_from_listers` merged with the group's provenance. Its `imdb_id` is the `titles` record's, and otherwise the first non-empty `request.imdb_id` in the owned group.
- Delete `sync_trakt`, `sync_trakt_user`, `build_wanted`, `mark_trakt_behind`, `finished_ended_candidates`, `shows_to_fold`, `SyncSummary`, `UserSync`, `REFRESH_BUFFER_SECS`, `imdb_hint_from_wanted`, `provenance_from_wanted`, `group_wanted_by_tmdb`, and the test module `trakt_sync_tests`.

In `scheduler.rs`: remove the Trakt cycle and `trakt_jobs_enabled`. Spawn, unconditionally, a reconcile job with `periodic_or_nudged` every `watchlist.sync_interval_secs` and the episode monitor with `periodic_or_nudged` every `watchlist.episode_check_interval_secs`, both on `app.reconcile_nudge`. `main.rs` still builds the Trakt client and the `/trakt` page until Task 15; they no longer drive anything.

Two consequences of removing the sync here, ahead of Task 15:

- `tests/trakt_integration_test.rs` and `tests/trakt_smoke_test.rs` call `sync_trakt`. Delete both files in this task.
- An item in `trakt_client.rs`, `enrolment.rs`, `config.rs` or `store.rs` that nothing uses any more is deleted in this task. Do not silence it with `#[allow(dead_code)]`.

- [ ] **Step 1: Replace the tests in `wanted.rs`** with these, each building a `TitleView` through local helpers `lister(user, watched)`, `owned(available, owned_eps, covered_eps)`:

```rust
#[test] fn listed_movie_not_owned_acquires()                 // [AcquireMovie]
#[test] fn listed_movie_owned_and_available_does_nothing()   // []
#[test] fn listed_movie_lapsed_reacquires()                  // available false → [AcquireMovie]

#[test]
fn an_unlisted_title_is_removed_only_once_the_delay_has_passed() {
    let mut t = movie_title(1, vec![], Some(owned(true, vec![], vec![])));
    t.leaving_since = Some(100);
    assert!(reconcile_title(&t, 100 + 604_799, 604_800).is_empty());
    assert_eq!(reconcile_title(&t, 100 + 604_800, 604_800), vec![Action::Remove { tmdb_id: 1, hash: "h1".into() }]);
    assert_eq!(reconcile_title(&t, 100, 0).len(), 1, "a zero delay removes at once");
}

#[test] fn an_unlisted_title_with_no_leaving_time_is_kept()  // leaving_since None → []
#[test] fn an_exempt_title_is_never_removed()                // exempt_from_removal → [] long after the delay
#[test] fn a_listed_title_ignores_a_stale_leaving_time()     // a lister + leaving_since far in the past → no Remove

#[test]
fn a_listed_show_fetches_what_some_lister_has_not_watched() {
    let t = show_title(7, vec![lister("a", &[(1, 1), (1, 2)]), lister("b", &[(1, 1)])], None, &[(0, 1), (1, 1), (1, 2), (1, 3)]);
    assert_eq!(reconcile_title(&t, 0, 604_800), vec![
        Action::AcquireEpisode { tmdb_id: 7, season: 1, episode: 2 },
        Action::AcquireEpisode { tmdb_id: 7, season: 1, episode: 3 },
    ]);
}

#[test] fn covered_episodes_are_not_fetched()                // (1,3) covered → only (1,2)
#[test]
fn keep_forever_restores_a_lapsed_episode_everyone_has_watched() {
    let mut l = lister("a", &[(1, 1)]);
    l.keep_forever = true;
    let t = show_title(7, vec![l], Some(owned(true, vec![(1, 1)], vec![])), &[(1, 1)]);
    assert_eq!(reconcile_title(&t, 0, 604_800), vec![Action::AcquireEpisode { tmdb_id: 7, season: 1, episode: 1 }]);
}
```

- [ ] **Step 2: Rewrite the planning tests in `tasks.rs`.** In `test_support`, replace `wanted_movie` and `wanted_show` with `async fn list(store: &Store, user: &str, media_type: MediaType, tmdb_id: u64, origin: EntryOrigin, added_at: u64)`. Rewrite `reconcile_wanted_tests` and `monitor_episodes_tests` to the new model, keeping every test whose behaviour still exists (lapsed re-acquire, per-episode coverage, the suspect-listing guard, the busy-provider stop, `AssumedCoverage`). Add:

```rust
#[tokio::test]
async fn plan_listed_movie_missing_acquires_with_the_stored_imdb_id() {
    let store = mem_store();
    list(&store, "u1", MediaType::Movie, 27205, EntryOrigin::Ui, 50).await;
    store.put_title(MediaType::Movie, 27205, title_with_imdb("tt1375666")).await.unwrap();
    assert_eq!(plan_reconcile_ops(&store, &[], 100, 604_800).await, vec![ReconcileOp::Acquire {
        tmdb_id: 27205, kind: MediaKind::Movie, season: None, episode: None,
        provenance: Provenance::watchlist("u1"), imdb_id: Some("tt1375666".into()), ui_added_at: Some(50) }]);
}

#[tokio::test]
async fn plan_removes_every_copy_of_an_unlisted_title_after_the_delay() {
    // Owned: "eng" with watchlist provenance and "mir" with empty provenance, both for movie 1. Leaving since 100.
    assert!(plan_reconcile_ops(&store, &torrents, 100 + 604_799, 604_800).await.is_empty());
    assert_eq!(plan_reconcile_ops(&store, &torrents, 100 + 604_800, 604_800).await,
        vec![ReconcileOp::Remove { media_type: MediaType::Movie, tmdb_id: 1, hashes: vec!["eng".into(), "mir".into()] }]);
}

#[tokio::test]
async fn plan_never_removes_a_title_that_has_a_multi_film_copy() {
    // The matches cache holds a TorrentInfo for "col" with two selected videos of 800 MB. Leaving since 100.
    assert!(plan_reconcile_ops(&store, &torrents, 10_000_000, 604_800).await.is_empty());
}

#[tokio::test]
async fn plan_keeps_a_listed_show_and_removes_an_unlisted_one() { /* one of each, both owned, both past the delay */ }
```

- [ ] **Step 3: Run** `cargo test --lib wanted:: tasks::` and confirm the new tests fail to compile.
- [ ] **Step 4: Implement** the core, the planning functions, the two jobs and the scheduler change. Add `reconcile_nudge: Arc::new(Notify::new())` wherever an `AppState` is built (`main.rs`, `scheduler::make_test_app`, `tasks::test_support::test_app`, `upgrade.rs:4442`).
- [ ] **Step 5: Run** `cargo test --lib` and confirm it passes.
- [ ] **Step 6: Run the gate and commit** as `feat(reconcile): fetch and remove by watchlist instead of Trakt`.

---

### Task 12: Pacing in the jobs, shows that finish, and cleaning up after a removal

**Files:**
- Modify: `src/tasks.rs`, `src/scheduler.rs`, `docs/modules/tasks.md`

**Interfaces:**
- Consumes: `FetchPacer`, `ui_first` (Task 10); `show_finished` (Task 9); `Store::{apply_list_changes, clear_leaving, clear_fetch_misses_for, get_title}`; `titles::ensure_title` (Task 8).
- Produces: `reconcile_wanted` and `monitor_episodes` each gain a `fetch_budget: usize` parameter, placed last. `monitor_episodes` also gains `now: u64` before it.
- Produces, on `scraper::MockScraper`, so tests can see what was searched: `pub fn asked(&self) -> Vec<String>` (the IMDB ids, in order) and `pub fn call_count(&self) -> usize`.

Behaviour:

- Both jobs order their acquires with `ui_first`, ask `FetchPacer::admit` with the op's slot (`movie_slot` or `episode_slot`) before `execute_acquire`, and `settle` afterwards. The existing `BusyProvider` stop stays. Each logs the pacer's `deferred()` count at debug.
- `monitor_episodes`, for each listed show with a complete aired set, removes the entry of every lister for whom `show_finished` holds and who has not `keep_forever`, through `apply_list_changes` with `LeftReason::Finished`. The status comes from `ensure_title`. It then skips that show's acquires for this run if no lister is left.
- `reconcile_wanted`, before planning, clears the `leaving` row and the fetch misses of every title that has a leaving row and no owned record left. This is how a removal that `execute_remove` completed, or deferred and completed later, is finished off.

- [ ] **Step 1: Write the failing tests** in `tasks.rs`:

```rust
#[tokio::test]
async fn reconcile_spends_at_most_its_budget_and_takes_ui_added_titles_first() {
    // Three listed movies, none owned, with IMDB ids tt0000001..3 in their title records:
    // 1 (Setup, added 10), 2 (Ui, added 30), 3 (Ui, added 20). Budget 2.
    reconcile_wanted(&engine, &provider, &tmdb, &store, &idle, WINDOW, 604_800, 1000, 2).await;
    assert_eq!(scraper.asked(), vec!["tt0000003".to_string(), "tt0000002".to_string()]);
}

#[tokio::test]
async fn a_search_that_finds_nothing_is_not_repeated_within_a_day() {
    // One listed movie, the scraper returns no candidate.
    reconcile_wanted(/* now = 1000 */).await;
    reconcile_wanted(/* now = 1000 + 86_399 */).await;
    assert_eq!(scraper.call_count(), 1);
    reconcile_wanted(/* now = 1000 + 86_400 */).await;
    assert_eq!(scraper.call_count(), 2);
}

#[tokio::test]
async fn the_monitor_takes_a_finished_ended_show_off_the_list_but_not_a_kept_one() {
    // Show 7, Ended, aired (1,1),(1,2). u1 and u2 have both watched both; u2's entry is keep_forever.
    monitor_episodes(&engine, &provider, &tmdb, &store, &assumed, 5000, 60).await;
    let users: Vec<String> = store.all_list_entries().await.into_iter().map(|e| e.user_id).collect();
    assert_eq!(users, vec!["u2".to_string()]);
    assert_eq!(store.all_left().await[0].reason, LeftReason::Finished);
    assert!(store.all_leaving().await.is_empty(), "u2 still lists it");
}

#[tokio::test]
async fn the_monitor_leaves_the_list_alone_when_the_aired_set_is_incomplete() { /* TMDB fails one season */ }

#[tokio::test]
async fn a_completed_removal_clears_the_leaving_time_and_the_fetch_misses() {
    // Movie 1 has a leaving row and a fetch miss, and no owned record.
    reconcile_wanted(/* … */).await;
    assert!(store.all_leaving().await.is_empty());
    assert!(store.all_fetch_misses().await.is_empty());
}
```

`MockScraper` (`src/scraper.rs:362`) records each `find` call's IMDB id behind those two methods.

- [ ] **Step 2: Run** `cargo test --lib tasks::` and confirm the new tests fail.
- [ ] **Step 3: Implement,** and pass `app.config.watchlist.fetch_budget_per_run` and `now_unix_secs()` from the scheduler.
- [ ] **Step 4: Run** `cargo test --lib` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(reconcile): pace fetches and take finished shows off the list`.

---

### Task 13: List maintenance, direct adds and the setup gate

**Files:**
- Modify: `src/watchlist.rs`, `src/tasks.rs`, `src/acquire.rs`, `src/upgrade.rs`, `src/scheduler.rs`, `src/jellyfin_sync.rs`, and the matching pages under `docs/modules/`

**Interfaces:**
- Consumes: `plan_list_changes`, `new_entry`, `movie_finished` (Task 9); `Store::{setup_finished_at, ui_setting, set_leaving_if_unlisted, apply_list_changes}`; `tasks::group_owned_by_tmdb`.
- Produces:
  ```rust
  // src/watchlist.rs
  pub const DIRECT_ADD_USER: &str = "direct_add_user";   // ui_settings key holding a user id
  /// Applies plan_list_changes, then gives every owned title that is on no list and has no leaving time to the designated user.
  /// Does nothing until setup is finished.
  pub async fn maintain_lists(store: &Store, now: u64) -> Result<usize, AppError>;
  /// Adds `titles` to the designated user's list with origin DirectAdd, unless a title is already on a list.
  pub async fn assign_direct_adds(store: &Store, titles: &[(MediaType, u64)], now: u64) -> Result<usize, AppError>;

  // src/tasks.rs: record_mirror_owned now returns the titles that were new to the library in this pass
  pub(crate) async fn record_mirror_owned(store: &Store, tmdb: &TmdbClient, prefs: &QualityPrefs,
      current_data: &[(TorrentInfo, MediaMetadata)]) -> Vec<(MediaType, u64)>;

  // src/acquire.rs
  impl AcquisitionEngine { pub fn set_fetching_enabled(&self, on: bool); }   // default true
  ```

Behaviour:

- `record_mirror_owned` reports a title when `put_owned_if_absent` returns `Ok(true)` (`tasks.rs:2549`) and no owned record of that title existed in the pass's `all_owned` snapshot nor was written earlier in the same pass. `scan_tick` passes the result to `assign_direct_adds`.
- The scheduler's reconcile job calls `maintain_lists` before `reconcile_wanted`, and the Jellyfin sync job calls it after `sync_all`.
- While `store.setup_finished_at()` is `None`:
  - `maintain_lists`, `assign_direct_adds`, `reconcile_wanted`, `monitor_episodes` and `upgrade::run_upgrade_once` return at once.
  - `scan_tick` skips the same-hash duplicate deletion (`tasks.rs:573-599`) and calls `dedup_owned` with removal off whatever `DEDUP_REMOVE_DUPLICATES` says.
  - `scan_tick` calls `engine.set_fetching_enabled(false)` before `observe`, and `true` once setup is finished.
- With fetching disabled, `AcquisitionEngine::acquire` returns `AcquireOutcome::TemporarilyUnavailable` without scraping, and `observe` skips the dead-status reap (`acquire.rs:1166`). `observe` still settles `Pending` records, and a copy it rejects is deleted and not replaced.
- The staging sweep, the account mirror, the selection pass, the VFS and repair on read are not gated.

- [ ] **Step 1: Write the failing tests.**

```rust
// watchlist.rs
#[tokio::test]
async fn nothing_is_maintained_before_setup_is_finished() {
    // A linked user with new activity on an owned title; setup_finished_at is None.
    assert_eq!(maintain_lists(&store, 500).await.unwrap(), 0);
    assert!(store.all_list_entries().await.is_empty());
}

#[tokio::test]
async fn an_owned_title_on_no_list_with_no_leaving_time_goes_to_the_designated_user() {
    // Setup finished; DIRECT_ADD_USER = "admin1"; movie 1 owned, unlisted, no leaving row;
    // movie 2 owned, unlisted, leaving since 100.
    maintain_lists(&store, 500).await.unwrap();
    let e = store.all_list_entries().await;
    assert_eq!((e.len(), e[0].tmdb_id, e[0].origin, e[0].user_id.as_str()), (1, 1, EntryOrigin::DirectAdd, "admin1"));
}

#[tokio::test]
async fn a_direct_add_of_a_title_someone_lists_changes_no_list() {
    // Movie 1 is on u2's list.
    assert_eq!(assign_direct_adds(&store, &[(MediaType::Movie, 1)], 500).await.unwrap(), 0);
}

// tasks.rs
#[tokio::test]
async fn the_mirror_reports_a_title_once_however_many_new_copies_it_has() {
    // Two new torrents of movie 1, one new torrent of show 2, and a new copy of movie 3 that is already owned.
    let new = record_mirror_owned(&store, &tmdb, &prefs, &current).await;
    assert_eq!(new, vec![(MediaType::Movie, 1), (MediaType::Show, 2)]);
}

#[tokio::test]
async fn before_setup_the_jobs_remove_and_fetch_nothing() {
    // A listed movie that is not owned, and an unlisted owned movie far past its delay.
    reconcile_wanted(/* … */).await;
    monitor_episodes(/* … */).await;
    assert_eq!(scraper.call_count(), 0);
    assert!(provider.deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn before_setup_the_scan_tick_deletes_no_duplicate_even_with_dedup_on() { /* test_app(.., remove_dupes = true) */ }

// acquire.rs
#[tokio::test]
async fn with_fetching_disabled_acquire_adds_nothing_and_observe_leaves_a_dead_torrent() {
    engine.set_fetching_enabled(false);
    assert_eq!(engine.acquire(req, Provenance::watchlist("u1")).await, AcquireOutcome::TemporarilyUnavailable);
    engine.observe(&[dead_torrent("d1", "deadhash")]).await;
    assert!(provider.deleted.lock().unwrap().is_empty());
    assert!(provider.added.lock().unwrap().is_empty());
}

// upgrade.rs
#[tokio::test]
async fn the_upgrade_pass_does_nothing_before_setup_is_finished() { /* the provider listing is never fetched */ }
```

Existing tests in `tasks.rs`, `acquire.rs`, `upgrade.rs` and `selection.rs` that exercise these jobs now need setup finished. Add `pub(crate) async fn finish_setup(store: &Store)` to `tasks::test_support` (it calls `Store::mark_setup_finished`) and call it from their fixtures.

- [ ] **Step 2: Run** `cargo test --lib` and confirm the new tests fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --lib` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(setup): nothing is fetched or removed until setup is finished`.

---

### Task 14: The UI service and sign-in

**Files:**
- Create: `src/ui/mod.rs`, `src/ui/http.rs`, `src/ui/html.rs`, `src/ui/pages/mod.rs`, `src/ui/pages/signin.rs`, `src/ui/static/app.css`, `src/ui/static/app.js`, `docs/modules/ui.md`
- Modify: `src/enrolment.rs`, `src/auth.rs`, `src/main.rs`, `src/mapper.rs`, `Cargo.toml` (add `maud`, `http-body-util`, `form_urlencoded`), `THIRD-PARTY-NOTICES`, `docs/modules/main.md`, `docs/modules/auth.md`

**Interfaces:**
- Consumes: `auth::{verify_password, new_token, SignInThrottle, SESSION_TTL_SECS}`, `JellyfinClient::authenticate`, `Store::{all_users, put_session, get_session, remove_session}`.
- Moves, from `src/enrolment.rs` into `src/ui/http.rs`, bodies unchanged and with the tests that exercise them (the allowlist table, the DNS-rebinding cases, the cross-origin cases):
  ```rust
  pub(crate) fn host_is_allowed(host: &str, extra: &[String]) -> bool;
  pub(crate) fn is_cross_origin<B>(req: &hyper::Request<B>) -> bool;
  // hostname_of and strip_default_port move with them and stay private.
  ```
  `enrolment.rs` imports the two public ones from `crate::ui::http` until Task 15 deletes it.
- Produces:
  ```rust
  // src/ui/mod.rs
  pub const SESSION_COOKIE: &str = "dmm_session";
  pub fn is_ui_path(p: &str) -> bool;                    // "/ui" or anything under "/ui/"
  #[derive(Clone)] pub struct UiService { /* app, throttle */ }
  impl UiService {
      pub fn new(app: AppState) -> Self;
      pub async fn handle<B>(&self, req: hyper::Request<B>) -> hyper::Response<dav_server::body::Body>
      where B: hyper::body::Body + Send + 'static, B::Data: bytes::Buf + Send, B::Error: std::error::Error + Send + Sync + 'static;
  }
  /// A signed-in request, handed to every page.
  pub(crate) struct Ctx { pub app: AppState, pub user: UserRecord, pub now: u64 }

  // src/ui/http.rs
  pub(crate) const MAX_FORM_BYTES: usize = 64 * 1024;
  pub(crate) const MAX_SETUP_FORM_BYTES: usize = 2 * 1024 * 1024;
  pub(crate) fn page(status: StatusCode, body: maud::Markup) -> Response<Body>;
  pub(crate) fn redirect(location: &str) -> Response<Body>;                    // 303
  #[derive(Debug, PartialEq, Eq)] pub(crate) enum FormError { TooLarge, Malformed }
  pub(crate) struct Form(Vec<(String, String)>);
  impl Form {
      pub fn get(&self, name: &str) -> Option<&str>;
      pub fn all(&self, name: &str) -> Vec<&str>;
      /// The `media_type` ("m" or "s") and `tmdb_id` fields as a title. None when either is missing or wrong.
      pub fn title(&self) -> Option<(MediaType, u64)>;
  }
  pub(crate) async fn read_form<B>(body: B, max_bytes: usize) -> Result<Form, FormError>;
  pub(crate) fn cookie<'a>(headers: &'a hyper::HeaderMap, name: &str) -> Option<&'a str>;
  /// A path the user may be sent back to: it must start with "/ui/". Anything else yields `fallback`.
  pub(crate) fn safe_back<'a>(candidate: Option<&'a str>, fallback: &'a str) -> &'a str;

  // src/ui/html.rs
  #[derive(Clone, Copy, PartialEq, Eq)] pub(crate) enum Nav { Library, Watchlist, Search, Users, None }
  pub(crate) fn layout(title: &str, user: Option<&UserRecord>, active: Nav, body: maud::Markup) -> maud::Markup;

  // src/auth.rs
  pub enum SignIn { Ok { user: UserRecord, token: String }, WrongCredentials, Throttled(std::time::Duration), JellyfinUnreachable }
  pub async fn sign_in(store: &Store, jellyfin: Option<&JellyfinClient>, throttle: &SignInThrottle, name: &str, password: &str, now: u64) -> SignIn;
  ```

How `handle` treats a request, in order:

1. A `Host` header that fails `host_is_allowed` (with `config.watchlist.ui_allowed_hosts`) answers 421.
2. A POST that `is_cross_origin` answers 403.
3. `GET /ui/static/app.css` and `/ui/static/app.js` are served from `include_str!`, with `Cache-Control: public, max-age=3600`.
4. `GET` and `POST /ui/signin`, and `POST /ui/signout`.
5. Everything else needs a session: the `dmm_session` cookie names a `sessions` row that has not expired. Without one, a GET is redirected to `/ui/signin?next=<path>` and a POST answers 401.
6. `GET /ui` redirects to `/ui/library`. An unknown path answers 404.

Every page response carries `Content-Security-Policy: default-src 'none'; style-src 'self'; script-src 'self'; img-src 'self'; form-action 'self'; frame-ancestors 'none'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: same-origin` and `Cache-Control: no-store`.

Sign-in: the name matches a user's `name` or `jellyfin_username`, without regard to case. A local hash that verifies signs in. Otherwise, for a linked user with Jellyfin configured, `authenticate(jellyfin_username, password)` decides, and an error there is `JellyfinUnreachable`. An unknown name still costs one `verify_password` call against a fixed dummy hash. A success creates a session of `SESSION_TTL_SECS` and sets `dmm_session=<token>; HttpOnly; SameSite=Strict; Path=/ui; Max-Age=2592000`, with `; Secure` when the request has `X-Forwarded-Proto: https`.

Page copy for sign-in, exactly: "Wrong name or password.", "Too many attempts. Try again in a minute.", "Jellyfin could not be reached, so your password could not be checked."

`layout` renders the navigation (Library, My watchlist, Search, and Users for an admin), the signed-in name with a sign-out button, and a footer with this exact sentence: "This product uses the TMDB API but is not endorsed or certified by TMDB."

- [ ] **Step 1: Write the failing tests** in `src/ui/mod.rs`, with helpers `get(path)`, `post(path, form)` and `with_session(req, token)` that build `hyper::Request<http_body_util::Full<bytes::Bytes>>` carrying `host: localhost:8080` and a matching `origin`, and `body_text(resp)`:

```rust
#[tokio::test] async fn a_foreign_host_is_refused_with_421_and_a_cross_origin_post_with_403()
#[tokio::test] async fn a_page_without_a_session_redirects_to_sign_in_with_the_path_to_return_to()   // GET /ui/library → 303 /ui/signin?next=%2Fui%2Flibrary
#[tokio::test] async fn a_post_without_a_session_answers_401()

#[tokio::test]
async fn signing_in_sets_a_session_cookie_that_opens_the_ui() {
    let resp = ui.handle(post("/ui/signin", "name=Sam&password=password1")).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let cookie = resp.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(cookie.starts_with("dmm_session=") && cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict") && cookie.contains("Path=/ui"));
    let token = cookie["dmm_session=".len()..].split(';').next().unwrap();
    assert_eq!(ui.handle(with_session(get("/ui/signin"), token)).await.headers()["location"], "/ui/library");
}

#[tokio::test] async fn a_wrong_password_shows_the_message_and_sets_no_cookie()        // body contains "Wrong name or password."
#[tokio::test] async fn the_sixth_attempt_after_five_failures_is_refused()              // "Too many attempts. Try again in a minute."
#[tokio::test] async fn an_expired_session_is_treated_as_none()
#[tokio::test] async fn signing_out_removes_the_session_row_and_clears_the_cookie()
#[tokio::test] async fn next_is_followed_only_when_it_is_a_ui_path()                    // next=https://evil.example → /ui/library

// Review Focus 5
#[tokio::test]
async fn an_unreachable_jellyfin_is_reported_as_such_and_a_local_password_still_works() {
    // Jo has only a Jellyfin link; Sam (admin) has a local password and a link. The Jellyfin client points at 127.0.0.1:9.
    let jo = body_text(ui.handle(post("/ui/signin", "name=Jo&password=whatever1")).await).await;
    assert!(jo.contains("Jellyfin could not be reached, so your password could not be checked."));
    assert!(!jo.contains("Wrong name or password."));
    assert_eq!(ui.handle(post("/ui/signin", "name=Sam&password=password1")).await.status(), StatusCode::SEE_OTHER);
}

// Review Focus 4
#[tokio::test]
async fn an_oversized_form_answers_413_and_a_malformed_one_400() {
    let big = format!("name={}&password=x", "a".repeat(MAX_FORM_BYTES));
    assert_eq!(ui.handle(post("/ui/signin", &big)).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(ui.handle(post_bytes("/ui/signin", &[0xff, 0xfe, b'=', 0xff])).await.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn a_form_title_needs_a_known_type_and_a_numeric_id() {
    assert_eq!(form("media_type=m&tmdb_id=27205").title(), Some((MediaType::Movie, 27205)));
    assert_eq!(form("media_type=s&tmdb_id=abc").title(), None);
    assert_eq!(form("media_type=x&tmdb_id=1").title(), None);
}

#[tokio::test] async fn every_page_carries_the_csp_and_refuses_framing()                // the five headers, exact values
#[tokio::test] async fn the_layout_escapes_the_user_name_and_carries_the_tmdb_notice()  // name "<b>Sam</b>" appears as &lt;b&gt;
```

In `main.rs`, add `route_sends_ui_paths_to_the_ui_and_the_rest_to_webdav` (`/ui`, `/ui/signin` to the UI; `/`, `/Movies/x.mkv`, `/uix` to WebDAV).

- [ ] **Step 2: Run** `cargo test --lib ui::` and confirm it fails to compile.
- [ ] **Step 3: Add the dependencies** with `cargo add maud http-body-util form_urlencoded`, then implement. `read_form` collects the body through `http_body_util::Limited`.
- [ ] **Step 4: Wire `main.rs`:** build one `UiService` and add a `ui: &UiService` argument to `route`, which sends `is_ui_path` requests to it. `route` keeps its `enrolment` argument until Task 15.
- [ ] **Step 5: Run** `cargo test --locked` and confirm it passes.
- [ ] **Step 6: Run** `cargo audit --deny warnings` and regenerate `THIRD-PARTY-NOTICES`.
- [ ] **Step 7: Run the gate and commit** as `feat(ui): the web UI service and sign-in`.

---

### Task 15: Remove Trakt

**Files:**
- Delete: `src/trakt_client.rs`, `src/enrolment.rs`, `tests/fixtures/trakt/`, `docs/modules/trakt_client.md`, `docs/modules/enrolment.md` (the two Trakt test files went in Task 11)
- Modify: `src/test_loopback.rs`, `src/config.rs`, `src/app_state.rs`, `src/main.rs`, `src/mapper.rs`, `src/store.rs`, `src/identification.rs`, `src/tmdb_client.rs`, `src/tasks.rs`, `src/scheduler.rs`, `compose.yml`, `README.md`, `docs/configuration.md`, `docs/development.md`, `docs/modules/*.md` that mention Trakt

**Interfaces:**
- Produces:
  ```rust
  // src/test_loopback.rs: the former trakt_client::test_http, moved unchanged
  pub(crate) mod routes { pub(crate) struct Reply; pub(crate) struct Server; pub(crate) async fn spawn(routes: Vec<(&str, Reply)>) -> Server; }
  // src/config.rs
  pub(crate) const RETIRED_SETTINGS: [&str; 7] = ["TRAKT_CLIENT_ID", "TRAKT_CLIENT_SECRET", "TRAKT_SYNC_INTERVAL_SECS",
      "TRAKT_EPISODE_CHECK_INTERVAL_SECS", "TRAKT_CATCHUP_LOOKBACK", "TRAKT_ENROL_ALLOWED_HOSTS", "REMOVE_FINISHED_SHOWS"];
  pub(crate) fn retired_settings_in_use(lookup: impl Fn(&str) -> Option<String>) -> Vec<&'static str>;
  // src/store.rs: what setup still needs from the Trakt tables
  pub async fn trakt_usernames(&self) -> Vec<(String, String)>;     // (slug, username); tokens are never returned
  pub async fn all_wanted(&self) -> Vec<WantedRecord>;               // unchanged
  pub async fn drop_trakt_data(&self) -> Result<(), AppError>;       // empties trakt_tokens and wanted in one transaction
  ```

Notes:

- `retired_settings_in_use` must read the names through `lookup`, never through a literal `env::var("TRAKT_…")`, so the compose test does not start requiring them. `main.rs` logs one warning naming the retired settings that are set to a non-blank value, and start-up continues.
- Remove `TraktConfig`, `Config.trakt`, `Config.remove_finished_shows`, `AppState.trakt_client`, `is_trakt_path`, the `enrolment` argument of `route`, and the Trakt entries in `compose.yml`.
- In `store.rs`, delete every Trakt-token writer and `replace_user_wanted_if_enrolled`, `remove_trakt_account`, `put_trakt_tokens`, `update_trakt_tokens_if_refresh_matches`, `get_trakt_tokens`, `all_trakt_tokens`. Keep the two table definitions, `WantedRecord`, `WatchedState`, `WantedSources` and `TraktTokens` (the last only so `trakt_usernames` can decode a row).
- `AppError::RateLimited` and `AppError::Upstream` stay; the Jellyfin reads use `Upstream`.
- The `/trakt` paths now reach the WebDAV handler like any other path.

- [ ] **Step 1: Write the failing tests.**

```rust
// config.rs
#[test]
fn retired_settings_are_reported_only_when_set_to_something() {
    let env = |name: &str| match name { "TRAKT_CLIENT_ID" => Some("abc".to_string()), "REMOVE_FINISHED_SHOWS" => Some("  ".to_string()), _ => None };
    assert_eq!(retired_settings_in_use(env), vec!["TRAKT_CLIENT_ID"]);
}

#[test]
fn compose_carries_no_retired_setting() {
    let compose = include_str!("../compose.yml");
    for name in RETIRED_SETTINGS { assert!(!compose.contains(name), "{name}"); }
}

// store.rs
#[tokio::test]
async fn trakt_usernames_lists_names_without_tokens_and_drop_trakt_data_empties_both_tables() {
    // Seed one trakt_tokens row and two wanted rows through the raw tables, as the migration tests do.
    assert_eq!(store.trakt_usernames().await, vec![("sam-trakt".to_string(), "Sam".to_string())]);
    store.drop_trakt_data().await.unwrap();
    assert!(store.trakt_usernames().await.is_empty());
    assert!(store.all_wanted().await.is_empty());
}
```

- [ ] **Step 2: Run** them and confirm they fail.
- [ ] **Step 3: Move `test_http`** into `test_loopback.rs` as `routes`, and update its users in `identification.rs`, `tmdb_client.rs` and `tasks.rs`. Change Task 2's test `migrates_v8_db_to_v9_keeping_owned_and_wanted` to read `trakt_usernames` in place of `all_trakt_tokens`.
- [ ] **Step 4: Delete and remove** everything listed above. Replace `route_answers_404_on_the_trakt_paths_when_enrolment_is_off` in `main.rs` with a test that `/trakt/accounts` is handed to WebDAV.
- [ ] **Step 5: Run** `cargo test --locked` and `grep -rn -i trakt src/ compose.yml`. What remains must be only: the two table names, the four kept types, `trakt_usernames`, `drop_trakt_data`, `RETIRED_SETTINGS`, `EntryOrigin::Trakt`, and comments that explain them.
- [ ] **Step 6: Run** `cargo audit --deny warnings` and regenerate `THIRD-PARTY-NOTICES` if `Cargo.lock` changed.
- [ ] **Step 7: Run the gate and commit** as `feat!: remove the Trakt integration`.

---

### Task 16: First-start setup

**Files:**
- Create: `src/setup.rs`, `src/ui/pages/setup.rs`, `docs/modules/setup.md`
- Modify: `src/store.rs`, `src/users.rs`, `src/ui/mod.rs`, `src/mapper.rs`, `docs/modules/store.md`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `Store::{trakt_usernames, all_wanted, drop_trakt_data}` (Task 15), `tasks::group_owned_by_tmdb`, `jellyfin_sync::updates_for`, `watchlist::{new_entry, movie_finished, show_probably_finished}`, `auth::hash_password`.
- Produces, in `src/users.rs`:
  ```rust
  /// The rules of add_user as a pure check against the users that already exist (name, Jellyfin id).
  pub fn validate_new(existing: &[(String, Option<String>)], new: &NewUser) -> Result<(), UserError>;
  ```
- Produces, in `src/setup.rs`:
  ```rust
  pub const SETUP_DRAFT: &str = "setup_draft";            // ui_settings key
  // and, in src/jellyfin_sync.rs, the key commit_setup writes the generated secret under:
  // pub const WEBHOOK_SECRET: &str = "webhook_secret";
  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct DraftUser { pub id: String, pub name: String, pub role: Role, pub password_hash: Option<String>, pub jellyfin: Option<(String, String)> }
  #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct RowChoice { pub lists: Vec<String>, pub keep_forever: bool }   // user ids; empty means no list
  #[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
  pub struct SetupDraft {
      pub users: Vec<DraftUser>,                           // the first is the admin
      pub trakt_map: BTreeMap<String, Option<String>>,     // Trakt slug → user id; None skips it
      pub rows: BTreeMap<String, RowChoice>,               // title_key → the admin's choice; absent means the suggestion
  }
  #[derive(Debug, Clone, Copy, PartialEq, Eq)] pub enum Known { OnTraktList, PartWay, NobodyStarted, AllFinished }
  #[derive(Debug, Clone, PartialEq, Eq)] pub struct Suggestion { pub known: Known, pub lists: Vec<String>, pub keep_forever: bool }
  pub fn suggest(admin_id: &str, trakt_listers: &[String], part_way: &[String], started: usize, has_manual_copy: bool) -> Suggestion;
  pub struct LibraryRow { pub media_type: MediaType, pub tmdb_id: u64, pub title: String, pub year: Option<String>, pub suggestion: Suggestion, pub choice: RowChoice }
  /// `watch` is each draft user's state: what Jellyfin reports now, plus the mapped Trakt rows.
  pub async fn library_rows(store: &Store, draft: &SetupDraft, watch: &SetupWatch) -> Vec<LibraryRow>;
  pub type SetupWatch = HashMap<String, HashMap<(MediaType, u64), TitleWatch>>;   // user id → title → state
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct SetupSummary { pub on_a_list: usize, pub leaving: usize, pub leaving_on: u64,
      pub movies_to_fetch: usize, pub shows_to_fetch: usize, pub episodes_to_fetch: usize }
  pub async fn summarise(store: &Store, draft: &SetupDraft, watch: &SetupWatch, now: u64, removal_delay_secs: u64) -> SetupSummary;
  /// Ok(false), with nothing changed, when setup was already finished.
  pub async fn confirm(store: &Store, draft: &SetupDraft, watch: &SetupWatch, now: u64) -> Result<bool, AppError>;
  ```
- Produces, in `src/store.rs`:
  ```rust
  pub struct SetupCommit { pub users: Vec<UserRecord>, pub entries: Vec<ListEntry>, pub watch: Vec<(String, WatchUpdate)>,
      pub imdb_ids: Vec<(MediaType, u64, String)>, pub leaving: Vec<(MediaType, u64)>, pub direct_add_user: String,
      pub webhook_secret: String, pub now: u64 }
  /// One write transaction: the users, entries, watch state, IMDB ids and leaving times, the designated user and webhook
  /// secret, `setup_finished_at = now`, the draft removed, and the Trakt tables emptied. Ok(false) if already finished.
  pub async fn commit_setup(&self, commit: SetupCommit) -> Result<bool, AppError>;
  ```

Rules:

- Setup needs no session. While `setup_finished_at` is `None`, `UiService::handle` redirects every path except `/ui/static/*` and `/ui/setup*` to `/ui/setup`. Once it is set, `/ui/setup*` redirects to `/ui/library`.
- Until confirmation the only thing written is the draft, under `SETUP_DRAFT`. Passwords in it are already hashed.
- The steps and their routes: `GET /ui/setup` shows the first unfinished step. `POST /ui/setup/admin`, `/ui/setup/users/add`, `/ui/setup/users/remove`, `/ui/setup/users/done`, `/ui/setup/trakt`, `/ui/setup/library`, `/ui/setup/confirm`, and `/ui/setup/back`. The Trakt step is skipped when `trakt_usernames()` is empty. The library form may be as large as `MAX_SETUP_FORM_BYTES`.
- `suggest`: the lists are the Trakt listers when there are any, otherwise the users partway through, otherwise the admin. `known` is `OnTraktList`, `PartWay`, `NobodyStarted` when `started == 0`, or `AllFinished`. `keep_forever` is `has_manual_copy`.
- The library step has two bulk buttons: "Put everything with no list on mine" and "Let the finished titles leave", which sets every `AllFinished` row to no list.
  A "Finished titles" screen after the library step replaced the second button on 29 November 2026 (`docs/design/watchlists.md`, "Finished titles").
- `confirm` computes the commit from the library as it is at that moment. A title in the library with no row in the draft gets its suggestion. A title with an empty `lists` starts leaving at `now`. Each mapped Trakt row becomes an entry with origin `Trakt`, including rows for titles not in the library. Other entries have origin `Setup`. Every entry is made with `new_entry`, so a title its user has already finished gets `counts_from = now`.
- Watch state written: what Jellyfin reported for each linked user, and for each mapped Trakt row its watched movie or episodes as played items with no time. Each Trakt row's `imdb_id` goes to `imdb_ids`.
- `summarise`: `movies_to_fetch` counts listed movies not in the library. For each listed show, the episodes to fetch are its `TitleRecord.episode_count` less the regular episodes the library holds and less those every lister has watched, never below zero. A show with no `episode_count` adds to `shows_to_fetch` only.

- [ ] **Step 1: Write the failing tests.** In `setup.rs`:

```rust
#[test]
fn the_suggestion_table() {
    let s = |trakt: &[&str], part: &[&str], started, manual| suggest("admin", &ids(trakt), &ids(part), started, manual);
    assert_eq!(s(&["u2"], &["u3"], 1, false), Suggestion { known: Known::OnTraktList, lists: ids(&["u2"]), keep_forever: false });
    assert_eq!(s(&[], &["u3"], 1, false), Suggestion { known: Known::PartWay, lists: ids(&["u3"]), keep_forever: false });
    assert_eq!(s(&[], &[], 0, false), Suggestion { known: Known::NobodyStarted, lists: ids(&["admin"]), keep_forever: false });
    assert_eq!(s(&[], &[], 2, false), Suggestion { known: Known::AllFinished, lists: ids(&["admin"]), keep_forever: false });
    assert_eq!(s(&[], &[], 0, true).keep_forever, true);
}

// Review Focus 3
#[tokio::test]
async fn confirming_twice_changes_nothing_the_second_time() {
    assert!(confirm(&store, &draft, &watch, 1000).await.unwrap());
    let before = (store.all_users().await, store.all_list_entries().await, store.all_leaving().await);
    assert!(!confirm(&store, &draft, &watch, 2000).await.unwrap());
    assert_eq!((store.all_users().await, store.all_list_entries().await, store.all_leaving().await), before);
    assert_eq!(store.setup_finished_at().await, Some(1000));
}

// Review Focus 3
#[tokio::test]
async fn a_title_that_appeared_after_the_table_was_drawn_gets_its_suggestion_not_a_leaving_time() {
    // The draft has a row for movie 1 only. Movie 2 is owned by the time of confirm and nobody has started it.
    confirm(&store, &draft, &watch, 1000).await.unwrap();
    assert!(store.all_list_entries().await.iter().any(|e| e.tmdb_id == 2 && e.user_id == admin_id && e.origin == EntryOrigin::Setup));
    assert!(store.all_leaving().await.is_empty());
}

#[tokio::test]
async fn a_failed_commit_writes_nothing() {
    let (store, switch) = fail_after_arm_store();
    // Seed owned records and the draft, then arm the switch so the commit fails.
    assert!(confirm(&store, &draft, &watch, 1000).await.is_err());
    switch.disarm();
    let store = switch.reopen();
    assert!(store.all_users().await.is_empty());
    assert!(store.all_list_entries().await.is_empty());
    assert_eq!(store.setup_finished_at().await, None);
}

#[tokio::test]
async fn trakt_lists_become_entries_watch_state_and_imdb_ids_and_the_trakt_tables_are_emptied() {
    // Slug "sam-trakt" → u1: wanted rows for movie 27205 (watchlist, not watched, imdb tt1375666, not owned)
    // and show 1399 (in progress, watched (1,1)). Slug "alexr" → None, with one row for movie 9.
    confirm(&store, &draft, &watch, 1000).await.unwrap();
    let e = store.all_list_entries().await;
    assert_eq!(e.iter().filter(|e| e.origin == EntryOrigin::Trakt && e.user_id == "u1").count(), 2);
    assert!(!e.iter().any(|e| e.tmdb_id == 9));
    assert_eq!(store.get_watch("u1".into(), MediaType::Show, 1399).await.unwrap().watched(None), vec![(1, 1)]);
    assert_eq!(store.get_title(MediaType::Movie, 27205).await.unwrap().imdb_id.as_deref(), Some("tt1375666"));
    assert!(store.trakt_usernames().await.is_empty() && store.all_wanted().await.is_empty());
}

#[tokio::test]
async fn an_entry_for_a_title_its_user_already_finished_counts_from_setup() {
    // Movie 5 is owned and the admin's Jellyfin state has it played at time 500. Confirm at 1000.
    assert_eq!(entry_for(&store, admin_id, MediaType::Movie, 5).await.counts_from, Some(1000));
}

#[tokio::test]
async fn letting_finished_titles_leave_starts_their_clock_at_confirmation_and_the_summary_counts_them() {
    // Three owned movies: one NobodyStarted, two AllFinished with rows set to no list. Delay 604_800.
    let s = summarise(&store, &draft, &watch, 1000, 604_800).await;
    assert_eq!((s.on_a_list, s.leaving, s.leaving_on), (1, 2, 1000 + 604_800));
    confirm(&store, &draft, &watch, 1000).await.unwrap();
    assert_eq!(store.all_leaving().await.len(), 2);
}

#[tokio::test]
async fn the_summary_counts_what_will_be_fetched() {
    // Listed: movie 27205 not owned; show 7 with episode_count 20, 8 regular episodes owned, 2 more watched by its only lister;
    // show 8 with no episode_count.
    let s = summarise(&store, &draft, &watch, 1000, 604_800).await;
    assert_eq!((s.movies_to_fetch, s.shows_to_fetch, s.episodes_to_fetch), (1, 2, 10));
}
```

In `src/ui/mod.rs`:

```rust
#[tokio::test] async fn before_setup_every_page_leads_to_setup_and_static_files_still_load()
#[tokio::test] async fn after_setup_the_setup_pages_lead_to_the_library()
#[tokio::test] async fn the_trakt_step_is_absent_when_no_trakt_lists_are_stored()
#[tokio::test] async fn the_draft_holds_a_hash_and_never_the_password()        // ui_setting(SETUP_DRAFT) contains "$argon2id$" and not "password1"
#[tokio::test] async fn setup_can_be_left_and_resumed_at_the_same_step()        // a new UiService over the same store shows step 2
#[tokio::test] async fn the_confirm_page_says_how_many_leave_and_how_many_are_fetched()
```

- [ ] **Step 2: Run** `cargo test --lib setup:: ui::` and confirm the new tests fail.
- [ ] **Step 3: Implement** `validate_new` (and have `add_user` use it), `setup.rs`, `commit_setup` and the pages. The pages hold the watch state read from Jellyfin in the `UiService`, refreshed when older than 5 minutes, so the table and the confirmation use the same reading.
- [ ] **Step 4: Run** `cargo test --lib` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(setup): first-start setup with the Trakt import`.

---

### Task 17: The users page

**Files:**
- Create: `src/ui/pages/users.rs`
- Modify: `src/ui/mod.rs`, `src/ui/pages/mod.rs`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `users::{add_user, remove_user, set_password, set_role, link_jellyfin, UserError}`, `JellyfinClient::users`, `watchlist::DIRECT_ADD_USER`.
- Produces routes, admin only: `GET /ui/users`; `POST /ui/users/add`; `GET` and `POST /ui/users/{id}/remove`; `POST /ui/users/{id}/password`, `/ui/users/{id}/role`, `/ui/users/{id}/link`; `POST /ui/users/direct-add`.
- Produces: `pub(crate) fn user_error_message(e: &UserError) -> &'static str`.

The table shows each user's name, role, whether a local password is set, the linked Jellyfin account and the size of their watchlist. The Jellyfin column and the link form appear only when Jellyfin is configured. The `GET` remove page says how many titles are on no other list and will start leaving. A non-admin gets 403 on every route here.

Messages, exactly: `NameInvalid` "A name needs 1 to 40 characters."; `NameTaken` "That name is already in use."; `PasswordTooShort` "A password needs at least 8 characters."; `NeedsCredential` "A user needs a password or a Jellyfin account."; `JellyfinAccountTaken` "That Jellyfin account is linked to another user."; `LastAdmin` "The last admin cannot be removed or demoted."; `AdminNeedsLocalPassword` "At least one admin must keep a password of their own."; `NotFound` "That user no longer exists."

- [ ] **Step 1: Write the failing tests** in `src/ui/pages/users.rs`:

```rust
#[tokio::test] async fn a_user_who_is_not_an_admin_gets_403_on_every_users_route()   // loop over all eight routes
#[tokio::test] async fn adding_a_user_shows_them_in_the_table()
#[tokio::test] async fn a_rule_that_fails_shows_its_message_and_changes_nothing()     // add a duplicate name → "That name is already in use."
#[tokio::test] async fn the_remove_page_says_how_many_titles_will_start_leaving()     // "3 titles are on no other list and will start leaving."
#[tokio::test] async fn removing_a_user_removes_their_entries_and_signs_them_out()
#[tokio::test] async fn linking_shows_the_accounts_jellyfin_returns_and_sets_tracking_since()
#[tokio::test] async fn the_jellyfin_column_is_absent_without_jellyfin()
#[tokio::test] async fn the_designated_user_can_be_changed()                           // ui_setting(DIRECT_ADD_USER) follows the form
```

- [ ] **Step 2: Run** `cargo test --lib ui::pages::users` and confirm it fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --lib ui::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(ui): the users page`.

---

### Task 18: The shared title list, the library page and posters

**Files:**
- Create: `src/ui/model.rs`, `src/ui/pages/library.rs`
- Modify: `src/ui/html.rs`, `src/ui/mod.rs`, `src/ui/static/app.css`, `src/ui/static/app.js`, `docs/modules/ui.md`

The mockups in `.superpowers/brainstorm/2845883-1795881421/content/` (`library-layout.html`, `pages-watchlist-title-search.html`) show the intended layout of the grid, the rows and the three pages. The spec wins where they differ.

**Interfaces:**
- Consumes: `tasks::{group_owned_by_tmdb, group_listers_by_title, multi_feature_hashes}`, `Store::{all_leaving, all_fetch_misses, all_titles, all_users, load_all_matches, all_owned}`, `QualitySummary::label`, `TmdbClient::poster`.
- Produces, in `src/ui/model.rs`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub(crate) enum CardStatus { Listed, Kept, Leaving { on: u64 }, Fetching, NotFoundYet, Collection, Unmatched, NotInLibrary }
  /// What is known about one title, enough to decide its status.
  pub(crate) struct TitleFacts { pub listed: bool, pub kept: bool, pub in_library: bool, pub available: bool,
      pub leaving_since: Option<u64>, pub has_collection_copy: bool, pub missed: bool }
  pub(crate) fn status_of(f: &TitleFacts, removal_delay_secs: u64) -> CardStatus;
  #[derive(Debug, Clone)]
  pub(crate) struct Card { pub title_ref: Option<(MediaType, u64)>, pub title: String, pub year: Option<String>, pub poster: Option<String>,
      pub status: CardStatus, pub lister_names: Vec<String>, pub reason: String, pub detail: Option<String>,
      pub on_my_list: bool, pub kept_by_me: bool }
  pub(crate) struct Library { /* every title in the library and every listed title, plus the unmatched torrents */ }
  pub(crate) async fn load_library(app: &AppState, now: u64) -> Library;
  impl Library {
      pub fn cards(&self, viewer: &UserRecord) -> Vec<Card>;                 // sorted by title
      pub fn card(&self, title: (MediaType, u64), viewer: &UserRecord) -> Option<Card>;
  }
  pub(crate) fn reason_text(status: &CardStatus, lister_names: &[String], viewer_is_lister: bool) -> String;
  pub(crate) fn short_date(unix: u64) -> String;                             // "3 Dec", local time
  ```
- Produces, in `src/ui/html.rs`:
  ```rust
  /// One list for both views. app.js switches the container between the classes "grid" and "rows".
  pub(crate) fn title_list(cards: &[Card], back: &str) -> maud::Markup;
  ```
- Produces routes: `GET /ui/library?show=all|movies|shows|mine|leaving`; `GET /ui/posters/{size}/{file}`.

`status_of`, first match wins:

1. Not listed, with a collection copy: `Collection`.
2. Not listed, with a leaving time: `Leaving { on: leaving_since + removal_delay_secs }`.
3. Not listed and not in the library: `NotInLibrary`.
4. Listed, and not in the library or with no available copy: `NotFoundYet` when `missed`, else `Fetching`.
5. Listed and kept: `Kept`. Otherwise `Listed`.

An unmatched torrent has no `TitleFacts`; its card has `title_ref: None` and status `Unmatched`.

`reason_text`, exactly:

| Status | Text |
|---|---|
| `Listed`, viewer only | "On your list" |
| `Listed`, viewer and others | "On your list and Jo's" / "On your list, Jo's and Alex's" |
| `Listed`, others only | "On Alex's list" / "On Alex's and Jo's lists" |
| `Listed`, nobody yet | "Being added to a list" |
| `Kept` | the `Listed` text followed by ", kept forever" |
| `Leaving` | "Leaving on 3 Dec" |
| `Fetching` | "Fetching" |
| `NotFoundYet` | "Not found yet. The library keeps looking." |
| `Collection` | "Collection: several films in one, so it stays" |
| `Unmatched` | "Unmatched: the library could not identify this" |
| `NotInLibrary` | "Not in the library" |

A card's `detail` is the best owned copy's `quality.label()`.

The poster route accepts `size` of `w185` or `w342` and a `file` that matches `^[A-Za-z0-9_-]+\.(jpg|png)$`, and answers 400 otherwise. It needs a session. It serves from an in-memory cache capped at 64 MB, and on a miss fetches through `TmdbClient::poster`. A success carries `Cache-Control: private, max-age=31536000, immutable`. A failed fetch answers 404, and the card then shows a plain block with the title.

`app.js` reads and writes the chosen view under the key `dmm-view` in `localStorage`, inside `try`/`catch`, and defaults to the grid.

- [ ] **Step 1: Write the failing tests.**

```rust
// model.rs
#[test]
fn status_precedence() {
    let base = TitleFacts { listed: false, kept: false, in_library: true, available: true, leaving_since: None, has_collection_copy: false, missed: false };
    assert_eq!(status_of(&TitleFacts { has_collection_copy: true, leaving_since: Some(100), ..base }, 604_800), CardStatus::Collection);
    assert_eq!(status_of(&TitleFacts { leaving_since: Some(100), ..base }, 604_800), CardStatus::Leaving { on: 604_900 });
    assert_eq!(status_of(&TitleFacts { in_library: false, available: false, ..base }, 604_800), CardStatus::NotInLibrary);
    assert_eq!(status_of(&TitleFacts { listed: true, in_library: false, available: false, ..base }, 604_800), CardStatus::Fetching);
    assert_eq!(status_of(&TitleFacts { listed: true, available: false, missed: true, ..base }, 604_800), CardStatus::NotFoundYet);
    assert_eq!(status_of(&TitleFacts { listed: true, kept: true, ..base }, 604_800), CardStatus::Kept);
    assert_eq!(status_of(&TitleFacts { listed: true, ..base }, 604_800), CardStatus::Listed);
}

#[test]
fn reason_texts() {
    let n = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(reason_text(&CardStatus::Listed, &n(&["Sam"]), true), "On your list");
    assert_eq!(reason_text(&CardStatus::Listed, &n(&["Sam", "Jo"]), true), "On your list and Jo's");
    assert_eq!(reason_text(&CardStatus::Listed, &n(&["Alex", "Jo"]), false), "On Alex's and Jo's lists");
    assert_eq!(reason_text(&CardStatus::Kept, &n(&["Sam"]), true), "On your list, kept forever");
    assert_eq!(reason_text(&CardStatus::NotFoundYet, &[], false), "Not found yet. The library keeps looking.");
}

#[test]
fn no_reason_uses_a_word_the_pages_must_not_use() {
    for status in every_status() {
        let text = reason_text(&status, &["Sam".to_string()], true).to_lowercase();
        for word in ["account", "torrent", "debrid", "cached"] { assert!(!text.contains(word), "{text}"); }
    }
}

#[tokio::test] async fn the_library_includes_listed_titles_that_are_not_owned_yet_and_unmatched_torrents()
#[tokio::test] async fn a_title_with_a_pending_copy_is_fetching_and_one_with_a_miss_is_not_found_yet()

// pages/library.rs
#[tokio::test] async fn the_library_page_lists_every_title_and_the_filters_narrow_it()
#[tokio::test] async fn a_title_named_like_markup_is_escaped()                            // "<script>alert(1)</script>" never appears raw
#[tokio::test] async fn the_poster_route_refuses_other_sizes_and_paths()                  // /ui/posters/original/a.jpg and /ui/posters/w342/..%2Fx → 400
#[tokio::test] async fn a_poster_is_fetched_once_then_served_from_memory_with_a_long_cache_header()
#[tokio::test] async fn a_poster_tmdb_cannot_supply_answers_404()
```

- [ ] **Step 2: Run** `cargo test --lib ui::` and confirm the new tests fail.
- [ ] **Step 3: Implement** the model, the list component, the page, the poster route, the styles and the view switch.
- [ ] **Step 4: Run** `cargo test --lib ui::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(ui): the library page and the shared title list`.

---

### Task 19: The watchlist page and the list actions

**Files:**
- Create: `src/ui/pages/watchlist.rs`
- Modify: `src/ui/mod.rs`, `src/ui/html.rs`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `Library` (Task 18), `watchlist::{new_entry, movie_finished, show_probably_finished}`, `titles::ensure_title`, `Store::{apply_list_changes, clear_fetch_misses_for, get_watch, all_left}`, `AppState.reconcile_nudge`.
- Produces routes: `GET /ui/watchlist`; `POST /ui/list/add`, `/ui/list/remove`, `/ui/list/keep`.
- Produces: `pub(crate) fn origin_text(entry: &ListEntry) -> String` and `pub(crate) fn progress_text(media_type: MediaType, watch: Option<&TitleWatch>, title: Option<&TitleRecord>) -> String`.

The three POSTs take `media_type`, `tmdb_id`, an optional `user_id`, and `back`; `keep` also takes `keep` of `0` or `1`. `user_id` defaults to the signed-in user. A user who is not an admin and names another user gets 403. After the change the response redirects to `safe_back(back, "/ui/watchlist")`.

- Add: fetch the title's details with `ensure_title` (404 if TMDB does not know it), work out `already_finished` from the user's stored watch state (`movie_finished` with no `counts_from`, or `show_probably_finished`), apply `ListChange::Add(new_entry(…, EntryOrigin::Ui, now, already_finished))`, clear the title's fetch misses and call `reconcile_nudge.notify_waiters()`. Adding a title that is already on that list changes nothing.
- Remove: `ListChange::Remove` with `LeftReason::Removed`.
- Keep: `ListChange::SetKeep`.

`origin_text`, exactly: `Ui` "Added by you, 2 Nov"; `StartedWatching` "Added when you started watching, 26 Nov"; `Trakt` "Imported from Trakt"; `Setup` "Added at setup"; `DirectAdd` "Added to the library directly, 27 Nov".

`progress_text`, exactly: a movie is "Watched", "Partway through" or "Not started". A show is "12 of 32 watched" when the title's `episode_count` is known, "12 watched" otherwise, and "Not started" with nothing watched. Specials are not counted.

Below the entries, the page lists what left this user's list in the last 7 days. Each line is "You finished it on 20 Nov." or "You removed it on 20 Nov.", followed by "It stays, because it is on Alex's list." or "It is on no list and leaves on 3 Dec." with a "Put back" button, which posts to `/ui/list/add`.

- [ ] **Step 1: Write the failing tests** in `src/ui/pages/watchlist.rs`:

```rust
#[tokio::test]
async fn adding_a_title_lists_it_as_a_ui_entry_and_wakes_the_reconcile_job() {
    let woken = app.reconcile_nudge.clone();
    let wait = tokio::spawn(async move { woken.notified().await });
    tokio::task::yield_now().await;
    let resp = ui.handle(as_user(post("/ui/list/add", "media_type=m&tmdb_id=27205&back=/ui/search?q=inception"), &sam)).await;
    assert_eq!(resp.headers()["location"], "/ui/search?q=inception");
    tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap().unwrap();
    let e = &store.all_list_entries().await[0];
    assert_eq!((e.origin, e.user_id.as_str(), e.counts_from), (EntryOrigin::Ui, sam.id.as_str(), None));
}

#[tokio::test] async fn adding_a_movie_the_user_has_already_watched_starts_a_rewatch()       // counts_from == Some(now)
#[tokio::test] async fn adding_clears_the_titles_fetch_misses()
#[tokio::test] async fn adding_twice_keeps_one_entry_and_its_first_added_time()
#[tokio::test] async fn a_user_cannot_change_another_users_list_but_an_admin_can()           // 403 and no entry; then the admin succeeds
#[tokio::test] async fn removing_records_why_and_starts_the_title_leaving_when_nobody_else_lists_it()
#[tokio::test] async fn keep_forever_can_be_set_and_cleared()
#[tokio::test] async fn put_back_cancels_the_leaving_time()
#[tokio::test] async fn a_back_path_outside_the_ui_falls_back_to_the_watchlist()             // back=https://evil.example → /ui/watchlist
#[tokio::test] async fn a_title_id_that_is_not_a_number_answers_400_and_changes_nothing()

#[test]
fn origin_and_progress_texts() {
    assert_eq!(origin_text(&entry(EntryOrigin::Trakt, NOV_2)), "Imported from Trakt");
    assert_eq!(origin_text(&entry(EntryOrigin::Setup, NOV_2)), "Added at setup");
    assert!(origin_text(&entry(EntryOrigin::Ui, NOV_2)).starts_with("Added by you, "));
    assert_eq!(progress_text(MediaType::Movie, None, None), "Not started");
    assert_eq!(progress_text(MediaType::Show, Some(&watch_of(&[(0, 1), (1, 1), (1, 2)])), Some(&title_with_episodes(32))), "2 of 32 watched");
    assert_eq!(progress_text(MediaType::Show, Some(&watch_of(&[(1, 1)])), None), "1 watched");
}

#[tokio::test] async fn the_page_lists_what_left_in_the_last_seven_days_and_why()
```

- [ ] **Step 2: Run** `cargo test --lib ui::pages::watchlist` and confirm it fails.
- [ ] **Step 3: Implement.** Add the "Add to my list", "Remove", "Keep forever" and "Stop keeping" buttons to `title_list`, each a small form carrying `back`.
- [ ] **Step 4: Run** `cargo test --lib ui::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(ui): the watchlist page and adding, removing and keeping titles`.

---

### Task 20: A title's page

**Files:**
- Create: `src/ui/pages/title.rs`
- Modify: `src/acquire.rs`, `src/ui/mod.rs`, `src/ui/static/app.js`, `docs/modules/acquire.md`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `Library::card`, `origin_text`, `progress_text`, `titles::ensure_title`, `tasks::build_acquire_request`, `QualitySummary::label`.
- Produces, in `src/acquire.rs`:
  ```rust
  /// The scrape, filter and rank that `acquire` starts with, on its own. `acquire` calls it.
  pub async fn rank_candidates(&self, req: &AcquireRequest) -> Result<Vec<crate::release::ReleaseInfo>, AppError>;
  ```
- Produces: `pub(crate) enum Availability { Available { best: String }, Nothing, NoImdbId, Unknown }` and `pub(crate) async fn availability(app: &AppState, media_type: MediaType, tmdb_id: u64) -> Availability`.
- Produces routes: `GET /ui/title/{m|s}/{tmdb id}` and `GET /ui/title/{m|s}/{tmdb id}/availability`, which returns an HTML fragment.

The page has the poster, title, year, status and overview, the add, remove and keep buttons, and two boxes.

- "Why it is here": one line per lister, "{Name}: on their list since 21 Nov. {origin_text}. {progress_text}.", with "You" for the viewer. Then one line per user whose entry left in the last 7 days: "{Name} finished it on 20 Nov, so it left their list." or "{Name} removed it on 20 Nov."
- "What the library holds": one line per owned copy. A movie copy reads "Movie · {label} · {source}". A show copy reads "{n} episodes, seasons {first} to {last} · {label} · {source}". `{source}` is "added directly" for a copy with empty provenance and "fetched automatically" otherwise. A copy still being checked adds " · being checked".

For a title that is not in the library the second box is replaced by availability, loaded by `app.js` from the fragment route, with a plain link to `?check=1` when scripts are off. A show is checked at season 1 episode 1. The fragment's text, exactly: "Available now, up to 4K Remux" (the best candidate's label), prefixed "First episode: " for a show; "Nothing available yet"; "This title cannot be fetched because it has no IMDB id"; "Could not check just now".

`build_acquire_request` becomes `pub(crate)` so the page can use it.

- [ ] **Step 1: Write the failing tests.**

```rust
// acquire.rs
#[tokio::test]
async fn rank_candidates_returns_what_acquire_would_try_in_order() {
    // Two candidates, 1080p and 2160p, MAX_RESOLUTION 2160: the 2160p one is first.
    let ranked = engine.rank_candidates(&req).await.unwrap();
    assert_eq!(ranked.iter().map(|r| r.info_hash.as_str()).collect::<Vec<_>>(), vec!["hash2160", "hash1080"]);
}

// pages/title.rs
#[tokio::test] async fn the_page_names_each_lister_and_who_finished_recently()
#[tokio::test] async fn each_copy_says_what_it_holds_its_quality_and_how_it_arrived()   // "fetched automatically", "added directly"
#[tokio::test] async fn a_title_tmdb_does_not_know_answers_404()

#[tokio::test]
async fn the_availability_fragment_texts() {
    assert_eq!(text_for(two_candidates_best_2160_remux()).await, "Available now, up to 4K Remux");
    assert_eq!(text_for(show_with_one_candidate_1080_web()).await, "First episode: Available now, up to 1080p WEB");
    assert_eq!(text_for(no_candidates()).await, "Nothing available yet");
    assert_eq!(text_for(title_without_an_imdb_id()).await, "This title cannot be fetched because it has no IMDB id");
    assert_eq!(text_for(scraper_that_fails()).await, "Could not check just now");
}

#[tokio::test] async fn a_title_in_the_library_is_never_checked_with_the_scraper()        // scraper.call_count() == 0
```

- [ ] **Step 2: Run** `cargo test --lib ui::pages::title acquire::tests::rank_candidates` and confirm they fail.
- [ ] **Step 3: Extract `rank_candidates`** from `acquire` without changing what `acquire` does, then implement the page and the fragment.
- [ ] **Step 4: Run** `cargo test --lib` and confirm it passes, including every existing `acquire` test.
- [ ] **Step 5: Run the gate and commit** as `feat(ui): a title's page with what the library holds and what is available`.

---

### Task 21: Search

**Files:**
- Create: `src/ui/pages/search.rs`
- Modify: `src/ui/mod.rs`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `TmdbClient::{search_movie, search_tv}`, `SearchOutcome`, `Library::card`, `title_list`, `Store::put_title`.
- Produces route: `GET /ui/search?q=…`.

The query is trimmed and cut to 100 characters. An empty query shows only the form. The page searches movies and shows, merges the two result sets by `popularity`, highest first, and shows the first 20 through `title_list`. For a result the library knows, the card is the library's. For any other, the status is `NotInLibrary`. A result with no stored `TitleRecord` gets one written from the search result (title, year, poster path, overview, `fetched_at: 0`) so that its page and poster work, and so that `ensure_title` refreshes it on first use. When either search is `Unavailable` the page says, exactly, "Search is unavailable just now." Each card's add button carries `back=/ui/search?q=<the query>`.

- [ ] **Step 1: Write the failing tests** in `src/ui/pages/search.rs`:

```rust
#[tokio::test] async fn an_empty_query_shows_the_form_and_asks_tmdb_nothing()
#[tokio::test] async fn results_from_both_searches_are_merged_by_popularity()             // show (popularity 90) before movie (popularity 40)
#[tokio::test] async fn a_result_already_on_a_list_says_whose()                           // "On Jo's list"
#[tokio::test] async fn a_result_not_in_the_library_says_so_and_offers_to_add_it()        // "Not in the library", a form to /ui/list/add
#[tokio::test] async fn a_tmdb_outage_shows_the_message()                                 // "Search is unavailable just now."
#[tokio::test] async fn the_query_is_escaped_in_the_page_and_capped_at_100_characters()
#[tokio::test] async fn a_new_result_gets_a_stub_title_record_that_the_next_use_refreshes()  // fetched_at == 0
```

- [ ] **Step 2: Run** `cargo test --lib ui::pages::search` and confirm it fails.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test --lib ui::` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(ui): search TMDB and add a title to a watchlist`.

---

### Task 22: Events from Jellyfin's Webhook plugin

**Files:**
- Modify: `src/jellyfin_sync.rs`, `src/ui/mod.rs`, `src/ui/pages/users.rs`, `src/app_state.rs`, `src/scheduler.rs`, `README.md`, `docs/modules/jellyfin_sync.md`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `JellyfinClient::user_item`, `updates_for`, `Store::merge_watch`, `watchlist::maintain_lists`, and `jellyfin_sync::WEBHOOK_SECRET`, the `ui_settings` key defined in Task 16 and written by `commit_setup`.
- Produces:
  ```rust
  /// Applies one event: re-reads that user's item and stores its state. Ok(false) when the user or item is unknown.
  pub async fn apply_event(app: &AppState, jellyfin_user_id: &str, item_id: &str, now: u64) -> Result<bool, AppError>;
  /// Whether the periodic full read should run now.
  pub fn full_read_due(last_full_read: Option<u64>, last_event: Option<u64>, now: u64) -> bool;
  // on AppState
  pub jellyfin_events: Arc<std::sync::atomic::AtomicU64>,   // unix time of the last accepted event; 0 for none
  ```
- Produces route: `POST /ui/api/jellyfin/webhook/{secret}`.

The route needs no session. A secret that does not match, compared in constant time, answers 404. The body is JSON of at most `MAX_FORM_BYTES` with the fields `UserId` and `ItemId`, which is what the plugin's generic destination sends for its "User Data Saved" and "Playback Stop" notifications. An accepted event stores the time in `jellyfin_events`, applies the event, runs `maintain_lists`, and answers 204. A body without both fields answers 400.

`full_read_due`: true when there has been no full read. With no event in the last hour, true. With an event in the last hour, true only when the last full read is an hour old or more. The scheduler's Jellyfin job still wakes every `JELLYFIN_SYNC_INTERVAL_SECS` and asks this before reading.

The users page shows the admin the full webhook URL and the two notification types to tick. The README gains the plugin's setup steps.

- [ ] **Step 1: Write the failing tests.**

```rust
// jellyfin_sync.rs
#[test]
fn the_full_read_backs_off_to_hourly_while_events_arrive() {
    assert!(full_read_due(None, None, 10_000));
    assert!(full_read_due(Some(9_700), None, 10_000));               // no events: read every time the job wakes
    assert!(!full_read_due(Some(9_700), Some(9_900), 10_000));       // an event 100 s ago, a full read 300 s ago
    assert!(full_read_due(Some(6_400), Some(9_900), 10_000));        // the full read is an hour old
    assert!(full_read_due(Some(9_700), Some(6_399), 10_000));        // the last event is over an hour old
}

#[tokio::test]
async fn an_event_updates_that_item_and_can_put_the_title_on_the_watchers_list() {
    // u1 is linked to "jf1" and tracked since 100. Movie 45745 is owned. Jellyfin returns item "it1" with a resume position, last played 500.
    assert!(apply_event(&app, "jf1", "it1", 600).await.unwrap());
    assert_eq!(store.all_list_entries().await[0].origin, EntryOrigin::StartedWatching);
}

#[tokio::test] async fn an_event_for_an_unknown_user_changes_nothing()   // Ok(false)

// ui/mod.rs
#[tokio::test] async fn the_webhook_refuses_a_wrong_secret_with_404_and_reads_nothing_from_jellyfin()
#[tokio::test] async fn the_webhook_accepts_an_event_without_a_session_and_answers_204()
#[tokio::test] async fn a_webhook_body_missing_a_field_answers_400_and_an_oversized_one_413()
#[tokio::test] async fn the_secret_is_never_logged()                      // test_log capture across a 404 and a 204
```

- [ ] **Step 2: Run** `cargo test --lib jellyfin_sync:: ui::` and confirm the new tests fail.
- [ ] **Step 3: Implement,** and add `jellyfin_events` wherever an `AppState` is built.
- [ ] **Step 4: Run** `cargo test --lib` and confirm it passes.
- [ ] **Step 5: Run the gate and commit** as `feat(jellyfin): accept events from the Webhook plugin`.

---

### Task 23: The live lifecycle test

**Files:**
- Modify: `tests/lifecycle_test.rs`, `tests/common/mod.rs`, `docs/development.md`

**Interfaces:**
- Consumes: `Store::{commit_setup, apply_list_changes, all_owned}`, `tasks::reconcile_wanted`, `ReadActivity::new`, and the helpers `acquire_on` already uses (`common::provider_token`, `client`, `tmdb_client`, `preclean_sintel_candidates`, `with_cleanup`, `delete_ids_then_sweep`, `poll_until_listed`).
- Produces: `lifecycle_watchlist_sintel_real_debrid` and `lifecycle_watchlist_sintel_torbox`, both `#[ignore]`, each calling `watchlist_on(kind)`.

`watchlist_on` follows `acquire_on` (`tests/lifecycle_test.rs:186`): it takes the `LIVE_ACCOUNT` lock, skips when the provider's token is unset or blank, and builds the same engine over a temporary store. Then:

1. Finish setup with `commit_setup`: one admin, no entries.
2. Resolve Sintel through `tmdb.find_by_imdb(common::SINTEL_IMDB)` and put it on the admin's list with `ListChange::Add`.
3. Run `reconcile_wanted` with a removal delay of 0, a fetch budget of 60 and an idle window of `Duration::ZERO`. Assert an owned record for Sintel exists.
4. Loop `get_torrents` → `observe`, as `run_acquire` does, until the record is `Verified`.
5. Remove the entry with `ListChange::Remove`. Assert a leaving time exists.
6. Run `reconcile_wanted` again. Poll the listing until Sintel's hash is gone, for at most 30 seconds, and assert the owned record is gone.
7. Clean up through `common::with_cleanup` with `delete_ids_then_sweep`, exactly as `run_acquire` does.

- [ ] **Step 1: Write the two tests and `watchlist_on`.**
- [ ] **Step 2: Run** `cargo test --test lifecycle_test -- --ignored --show-output` with `RD_API_TOKEN` blanked while that account is inactive. Confirm the new TorBox test passes and no `WARNING: live-test cleanup` line appears.
- [ ] **Step 3: Describe** the new tests in `docs/development.md` beside the existing lifecycle tests.
- [ ] **Step 4: Run the gate and commit** as `test(lifecycle): fetch by watchlist and remove after the delay, live`.

---

### Task 24: The documentation pass

**Files:**
- Create: `docs/design/watchlists.md`
- Delete: `docs/design/trakt.md`
- Modify: `README.md`, `CLAUDE.md`, `docs/architecture.md`, `docs/design/account-mirror.md`, `docs/design/acquisition.md`, `docs/design/database.md`, `docs/configuration.md`, `docs/development.md`

Each earlier task updated its own module pages. This task brings the pages that span modules into line.

- [ ] **Step 1: Write `docs/design/watchlists.md`** from the spec's sections "The model", "Watch state", "Users and sign-in" and "First-start setup", describing the code as built: the rules, where each is implemented, and the tables.
- [ ] **Step 2: README.** Replace the "Trakt Integration" section with "Watchlists and the web UI": opening `/ui`, first-start setup, how a title gets on and off a list, the 7-day delay, linking Jellyfin and setting up its Webhook plugin, and a note to put a TLS proxy in front for access from outside the local network. Add "Upgrading from v1" and "Upgrading from a Trakt setup", each saying what setup will show and that nothing is removed until it is confirmed. List the retired settings.
- [ ] **Step 3: `CLAUDE.md`.** Update "What this project does", the settings list, the module table, and the cross-module rules: remove the Trakt rules and the "never removed" rule for mirror copies, and add the watchlist rule, the setup gate, the multi-film exemption and the fetch pacing. Keep it near 2,000 words.
- [ ] **Step 4: The design pages.** `account-mirror.md`: a mirror copy is removed with its title when it leaves its last list, a direct add goes on the designated user's list, and a multi-film torrent is exempt. `acquisition.md`: the budget and the back-off. `database.md`: the new tables and which are authoritative (`users`, `watchlist`, `list_left`, `leaving`, `watch_state` exist nowhere else). `architecture.md`: the jobs as they now run.
- [ ] **Step 5: Check** with `grep -rn -i "trakt" README.md CLAUDE.md docs --include=*.md | grep -v "docs/superpowers\|docs/plans"`. What remains must be the upgrade notes, the retired-settings list and `EntryOrigin::Trakt`.
- [ ] **Step 6: Run the gate and commit** as `docs: watchlists and the web UI replace Trakt`.
