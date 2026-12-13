# What My watchlist has not got yet: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** My watchlist counts and filters the titles a person cannot watch yet, a show counts when an aired episode is missing, and DMM replaces a copy the debrid service has stopped getting for 24 hours.

**Architecture:** The scan reads the seeders and the speed from each listing, and a new module (`unfinished.rs`) keeps since when each unfinished torrent has been stuck, stored in a new `stuck_since` table. `observe` replaces a copy that has been stuck for `STALL_TIMEOUT_SECS`, whose default becomes 24 hours. The episode monitor stores the episodes it planned to fetch for each show (a new `episode_plans` table); the pages' shared model (`ui/model.rs`) reads it, gives each missing episode a state, and My watchlist filters its cards by those states. The plan also carries the fix the owner deferred from the torrent-holds-files build.

**Tech stack:** Rust, tokio, redb through `Store`, serde_json, maud, Playwright in Docker for the browser suite. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`. Read it before any task; its numbered rules are cited below as "rule N".

## Who builds what

The owner's rule: Sonnet for mechanical work, Opus for work that needs judgement, never Fable. Every dispatch names its model.

| Tasks | Implementer | Task review |
|---|---|---|
| 1 to 8 | Opus | Opus |
| A fix round that only renames, reformats or moves text | Sonnet | Sonnet |
| The whole-branch review at the end | | Opus |
| 9 | the controller, by hand | |

Tasks 1 to 4 touch different code and are built side by side, each in a worktree of its own, and merged into the branch before Task 5 starts.
Tasks 5 to 8 follow one after another.
The scripts that keep several worktrees from starving the browser suite are in `.superpowers/sdd/lane-tools/`.

## Global constraints

- Branch `watchlist-fetch-states`, in a worktree from `v2`, with its own `target/` (never a shared `CARGO_TARGET_DIR`). No push. hydra gets nothing until the owner says so.
- Test first: see each test fail before the code that passes it.
- The gate before every commit: `cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings`, then with `export RD_API_TOKEN=` and `export TORBOX_API_KEY=` the unit suite (`cargo test --locked`), then the browser suite (`cargo test --lib ui::browser -- --ignored --show-output`, which needs only Docker).
- No subagent runs a live test binary, runs `cargo run`, reads the debrid account or touches hydra.
- All database access goes through `Store`. A stored struct gains a field only with `#[serde(default)]`. The schema stays at version 10: a new table is created when the database is opened, as the version 9 tables were.
- No `#[allow(...)]`. No new dependency. No existing assertion is weakened; an assertion of the old default (1800) or of the old stall rule changes with the rule it states, and the task that changes it says so in its report.
- Logs, pages, errors and `Debug` output never carry a token, a token-bearing address or a CDN address.
- Page wording follows `DESIGN.md`: DMM acts, "the library", "the debrid service", "film". A page never says "torrent", "cached", "the provider", "movie" or "download".
- A page sends no request to TMDB or to the debrid service to draw a state.
- Documents in the same commit as the code: the module's page under `docs/modules/`, the `docs/design/` page that covers the behaviour, `README.md` for what a user can see, and `CLAUDE.md` only for a new module, table or cross-cutting rule. British English, one sentence per line under `docs/`.
- A change to `DESIGN.md` is marked "(added with the build of 12 December 2026; the owner has not read it on the pages)", as earlier builds marked theirs.
- UI work loads the antislop skills in "during" mode and reads `DESIGN.md` first. The headless browser runs in Docker only.
- A subagent dispatches no subagent, never uses `git stash`, never amends, never pushes, edits hand-written files with Edit or Write only, and invokes the humanizer skill itself before it writes a document or a commit message.
- A commit a subagent makes ends with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` (or `Claude Sonnet 5.5`).

## Decisions the spec left to the builder

1. The address's parameter is `show`, as on the Library page: `/ui/watchlist?show=fetching`, `waiting`, `not-found`, `cannot-fetch`. Any other value, or none, shows the whole list.
2. The sentences of an empty filter: "Nothing on your list is being fetched.", "Nothing on your list is waiting to be fetched.", "DMM has found everything on your list that it searched for." and "Nothing on your list has incomplete details.", each followed by the link "Show the whole list."
   The last was "DMM can fetch everything on your list." until the review of the whole branch, which found it claimed more than DMM knows.
3. The tables are `episode_plans`, keyed by the show's TMDB id in decimal with a JSON `EpisodePlan` as its value, and `stuck_since`, keyed by the torrent's hash in lower case with a JSON `StuckSince`. The schema's version does not change.
4. A torrent is complete when its status is `"downloaded"`, the test the scan already uses.
5. `Unfinished` belongs to the fetch engine, which makes it in `AcquisitionEngine::new` and gives it out by `unfinished()`, so no caller of `new` changes. The scan notes each listing in it before `observe` runs, and writes the changes it returns to the table. `forget_account` empties it, and the account change empties the table.
6. Times are unix seconds handed in by the caller, so a test needs no waiting, and a test of `observe` sets a torrent's time with `restore`.
7. The one raise of rule 4 is remembered by a row `stall_timeout_raised` in the `ui_settings` table. `settings::load_or_seed` writes it when it seeds a new record, so a value the environment seeded stays; for a record that was there without it, it raises a stored value below 86 400 to 86 400, saves, logs the old value and the new one at warn, and writes the row (`raised`, or `kept` for a value of 86 400 or more).
   Until the review of the whole branch it raised a stored 1800 alone.
8. The Settings page's hint for the stall timeout becomes these two strings, which the page joins into one paragraph: "How long a copy may go with nothing of it arriving at the debrid service. A copy that is still arriving, however slowly, is left alone. When the time passes, the copy is deleted and another release is fetched in its place." and "No other release is fetched for a title that is leaving the library, or before first-start setup is finished. A copy stays when its title's details are incomplete, and a copy that was ready to watch stays until first-start setup is finished."
   The controller made the hint name the two cases in which the copy stays during Task 5, after the first version left them out.
   After the review of the whole branch, the first string became the one the other fields that can delete use (rule 10 of the Settings design): "A change can bring a deletion forward. The stall timeout is how long a copy may go with nothing of it arriving at the debrid service. A copy that is still arriving, however slowly, is left alone. When the time passes, the copy is deleted and another release is fetched in its place. A copy added at the debrid service can be deleted too. Shortening it brings forward the deletion of every copy of which nothing is arriving."
9. The line of rule 14 takes the place of a title's state words, so every rule that joins those words to whose list the title is on applies to it unchanged.
10. A filter says its count after its name, "Fetching 2", as plain text inside the link.

## Review focus

- An upgrade over a database whose settings say 1800: no settled copy may be deleted 30 minutes after the first start. The raise of Task 3 runs when the settings are loaded, before any scan. Tested in Task 3, and in Task 5 by a copy stuck for 1801 seconds that stays under a timeout of 86 400.
- A listing that is empty while the library is not (`tasks::listing_is_suspect`): what the scan remembered must stay, or every stuck torrent's time would start again. Tested in Task 1.
- A torrent that is stuck for twenty hours, moves in one listing and stops again: it must not be replaced until a whole further `STALL_TIMEOUT_SECS` has passed. Tested in Task 1.
- A restart while a torrent is partway through its time: the time already counted must stand when nothing has arrived since, and must not when something has. Tested in Task 1.
- A stuck copy before first-start setup is finished, and one whose title has no IMDB id: both stay. Tested in Task 5.
- A show whose available pack names no episode codes: its card must name no episode. Tested in Task 7.
- TMDB down during an episode run: the shows' stored plans must stay. Tested in Task 2.
- A filter named in the address that no longer holds a title, after a list change made under it: the page must say so and link back. Tested in Task 8.

---

### Task 1: Since when a torrent has been stuck

**Files:**
- Create: `src/unfinished.rs`, `docs/modules/unfinished.md`
- Modify: `src/rd_client.rs` (`Torrent`), `src/torbox_client.rs` (`TbTorrent`, `to_torrent`), `src/store.rs`, `src/acquire.rs` (only `new`, `forget_account` and the new `unfinished()`), `src/app_state.rs` (start-up and `account_changed`), `src/tasks.rs` (`scan_tick`), `src/mapper.rs`, `docs/modules/store.md`, `docs/design/database.md`, `docs/modules/rd_client.md`, `docs/modules/torbox_client.md`, `docs/modules/tasks.md`, `docs/architecture.md` (module table, tables that can be rebuilt), `docs/design/providers.md`, `CLAUDE.md` (module list)

**Interfaces:**
- Produces:
  - `rd_client::Torrent` gains `pub seeders: Option<u64>` and `pub speed: Option<u64>`, both `#[serde(default)]` and both in its hand-written `Debug`.
  - In `unfinished.rs`: `pub struct StuckSince { pub since: u64, pub progress: f64 }` (serde, `Debug`, `Clone`, `PartialEq`) and `pub(crate) enum StuckChange { Put(String, StuckSince), Remove(String) }`.
  - `pub struct Unfinished` with `pub fn new() -> Self`, `pub(crate) fn restore(&self, stored: HashMap<String, StuckSince>)`, `pub(crate) fn note_listing(&self, torrents: &[Torrent], now: u64) -> Vec<StuckChange>`, `pub(crate) fn stuck_since(&self, hash: &str) -> Option<u64>`, `pub(crate) fn is_unfinished(&self, hash: &str) -> bool` (the last noted listing showed it not complete), `pub(crate) fn clear(&self)`. Hashes are compared in lower case.
  - `Store::all_stuck_since(&self) -> HashMap<String, StuckSince>`, `Store::apply_stuck_changes(&self, changes: Vec<StuckChange>) -> Result<(), AppError>` (one transaction); `Store::begin_account_move` empties the table in the switch's own transaction.
  - `AcquisitionEngine::unfinished(&self) -> &Arc<Unfinished>`.

- [ ] **Step 1: Tests of the two clients' mapping.** In `torbox_client.rs`: `maps_seeds_and_speed_of_an_unfinished_torrent` decodes `{"id":1,"hash":"h","download_finished":false,"download_state":"incomplete","seeds":0,"download_speed":0}` and asserts `to_torrent(&t).seeders == Some(0)` and `.speed == Some(0)`; a row with neither key gives `None` for both; `"seeds":"3"` and `"download_speed":null` decode to `Some(3)` and `None`. In `rd_client.rs`: a listing row with `"seeders":4,"speed":1200` decodes to `Some(4)` and `Some(1200)`, and one without them to `None`.
- [ ] **Step 2: See them fail, add the two fields and map them.** TorBox's keys are `seeds` and `download_speed`; decode them leniently into `Option`, so a missing key and a `null` are both `None`.
- [ ] **Step 3: Tests of `Unfinished`** (rules 1 and 2), with a helper `t(hash, status, progress, seeders, speed) -> Torrent`:
  - `a_torrent_is_stuck_from_the_first_listing_that_shows_it_so`: `t("a","incomplete",40.0,Some(0),Some(0))` noted at 1000 and at 50 000: `stuck_since("a") == Some(1000)` after each; the first note returns `[Put("a", StuckSince { since: 1000, progress: 40.0 })]` and the second returns nothing.
  - `no_seeders_or_no_speed_is_stuck`: `(Some(0), Some(500))` and `(Some(3), Some(0))` each give `Some(1000)`.
  - `seeders_and_speed_are_moving`: `(Some(2), Some(900))` with the same progress twice gives `None`.
  - `a_torrent_that_moves_starts_again`: stuck at 1000, `(Some(2), Some(900))` at 40 060 (which returns `[Remove("a")]`), stuck again at 40 120: `stuck_since == Some(40_120)`.
  - `more_of_it_arriving_is_moving`: stuck at 1000 with progress 40.0; at 50 000 still `(Some(0), Some(0))` with progress 41.0: the note returns `[Remove("a")]` and `stuck_since` is `None`; the same figures and progress at 50 060 give `Some(50_060)`.
  - `a_torrent_that_gives_neither_figure_is_judged_by_what_arrives`: `(None, None)` with progress 10.0 at 1000 and 2000 gives `Some(1000)`; with progress 11.0 at 3000 gives `None`.
  - `a_restored_time_stands_when_nothing_has_arrived`: after `restore({"a": StuckSince { since: 1000, progress: 40.0 }})`, a stuck listing at 90 000 with progress 40.0 returns nothing and `stuck_since("a") == Some(1000)`.
  - `a_restored_time_falls_when_something_has_arrived`: the same with progress 55.0 returns `[Remove("a")]`.
  - `a_restored_torrent_the_listing_no_longer_shows_is_removed`: the first listing without the hash returns `[Remove("a")]`.
  - `a_complete_or_absent_torrent_is_forgotten`: a `"downloaded"` row, and a listing without the hash, each end `is_unfinished` and `stuck_since`.
  - `is_unfinished_holds_for_a_moving_torrent_too`, `hashes_are_kept_in_lower_case`, and `clear_forgets_everything`.
- [ ] **Step 4: Write `Unfinished`.** A `std::sync::Mutex` over a map from hash to the progress last seen and the start of the present run, never held across an await.
- [ ] **Step 5: The table.** Store tests: changes applied and read back; a `Remove` of an absent hash is `Ok`; `Store::begin_account_move` empties it; a database opened by this build has the table and still says version 10. Then write `stuck_since` and its two calls.
- [ ] **Step 6: Feed it from the scan.** `scan_tick` calls `engine.unfinished().note_listing(&torrents, now)` once per tick, before `observe`, on the listing it fetched unless that listing is a suspect empty one, and writes the changes with `apply_stuck_changes`; a failed write is logged at warn and the tick goes on. Start-up restores the stored times. `forget_account` calls `clear`, and the switch's transaction in `Store::begin_account_move` empties the table. Tests in `tasks.rs`: `a_scan_notes_an_unfinished_torrent_and_stores_its_time`, `a_suspect_empty_listing_keeps_what_the_scan_remembered`; in `app_state.rs`: a start restores the stored times, and an account change empties both.
- [ ] **Step 7: Documents, gate, commit** (`feat(scan): keep since when an unfinished torrent has been stuck`).

### Task 2: The episode monitor stores its plan

**Files:**
- Modify: `src/store.rs`, `src/tasks.rs` (`monitor_episodes`), `docs/modules/store.md`, `docs/modules/tasks.md`, `docs/design/watchlists.md` (the tables), `docs/design/database.md` and `docs/architecture.md` (the tables that can be rebuilt)

**Interfaces:**
- Produces, in `store.rs`:
  - `pub struct EpisodePlan { pub episodes: Vec<(u32, u32)>, pub planned_at: u64 }` (serde, `Debug`, `Clone`, `PartialEq`).
  - `Store::put_episode_plan(&self, tmdb_id: u64, plan: EpisodePlan) -> Result<(), AppError>`
  - `Store::remove_episode_plan(&self, tmdb_id: u64) -> Result<(), AppError>`
  - `Store::keep_episode_plans(&self, shows: HashSet<u64>) -> Result<(), AppError>`, which removes every row whose show is not in `shows`.
  - `Store::all_episode_plans(&self) -> HashMap<u64, EpisodePlan>`, which skips and logs a row that does not decode.
  - `pub fn episode_of_slot(slot: &str) -> Option<(u64, u32, u32)>`, the reverse of `episode_slot`.

- [ ] **Step 1: Store tests**: a plan put and read back; a second put replaces the first; `remove_episode_plan` of an absent show is `Ok`; `keep_episode_plans({7})` leaves show 7 and removes show 8; a database opened by this build has the table (`ensure_schema` creates it) and still says version 10; `episode_of_slot(&episode_slot(7, 1, 2)) == Some((7, 1, 2))`, and a film's slot and a malformed one give `None`.
- [ ] **Step 2: See them fail, write the table and the calls, see them pass.**
- [ ] **Step 3: Monitor tests**, beside `monitor_episodes_only_fetches_for_listed_shows_and_removes_nothing`:
  - `the_monitor_stores_the_episodes_it_planned`: a listed show with aired S01E01 to S01E03, the library holding E01, a budget of 1: after the run the stored plan is `[(1, 2), (1, 3)]`, with `planned_at` the run's `now`.
  - `a_show_with_nothing_to_fetch_loses_its_plan`: a stored plan, then a run in which every aired episode is held, leaves none.
  - `a_show_on_no_list_loses_its_plan`.
  - `an_incomplete_aired_set_leaves_the_plan_as_it_was`: TMDB fails one season's air dates; the stored plan is unchanged (rule 9).
  - `a_run_that_ends_early_leaves_the_other_shows_plans`: a switch to another account starts waiting during the first show's first search, so the run ends before it reaches the second show; the second show's stored plan is unchanged.
  - `a_busy_provider_still_records_the_plans_of_the_shows_after_it`: the provider is busy at the first show's add; the run still reaches the second show, and its plan is written from this run.
- [ ] **Step 4: Write it.** At the start of the run, once the lists are read, `keep_episode_plans` with the listed shows. For each show, after `plan_episode_actions` and only when `aired.complete`, put the planned episodes or remove the row when there are none. A show that waits for an account move is left as it was. A failed write is logged at warn and does not end the run.
- [ ] **Step 5: Documents, gate, commit** (`feat(watchlist): store the episodes the monitor planned to fetch`).

### Task 3: The stall timeout becomes 24 hours

**Files:**
- Modify: `src/config.rs` (`STALL_TIMEOUT_SECS`), `src/settings.rs` (`load_or_seed`, and the tests that state the default), `src/ui/pages/settings.rs` (the field's hint), `docs/configuration.md`, `README.md` (the settings table), `docs/modules/config.md`, `docs/modules/settings.md`, `docs/clickthrough.md` (generated, if the hint is in it)

**Interfaces:**
- Produces: `config::STALL_TIMEOUT_SECS.default == 86_400` (the minimum stays 60, and became 3600 after the review of the whole branch); the `ui_settings` row `stall_timeout_raised` (decision 7).

- [ ] **Step 1: Tests in `settings.rs`.**
  - `a_new_database_seeds_24_hours`: no environment value gives `stall_timeout_secs == 86_400`, and the row `stall_timeout_raised` is written.
  - `a_stored_1800_is_raised_once`: a record stored with 1800 and no row loads as 86 400, is saved so, and the row is written.
  - `a_1800_chosen_after_the_raise_stays`: with the row there, a stored 1800 loads as 1800.
  - `any_other_stored_value_stays`: a stored 900 and a stored 7200, with no row, load unchanged, and the row is written.
  - `a_value_the_environment_seeds_stays`: a new database seeded with `STALL_TIMEOUT_SECS=1800` loads as 1800 on the next start.
- [ ] **Step 2: See them fail, then write it.** Confirm first that the stored record holds the value itself (the design says it does); if a record can lack the field, a missing field takes the new default and needs no raise.
- [ ] **Step 3: The Settings page's hint** (decision 8), with the page test that quotes the old hint changed to the new one.
- [ ] **Step 4: Documents.** `docs/configuration.md` and the README table give the new default and say what the setting now times: a copy, fetched by DMM or added directly, of which nothing arrives.
- [ ] **Step 5: Gate, commit** (`feat(settings): a copy may be stuck for 24 hours before it is replaced`).

### Task 4: A re-add of a lapsed copy takes over nothing

The owner deferred this from the torrent-holds-files build on 12 December 2026.
Its description is in `docs/superpowers/plans/2026-12-10-torrent-holds-files.md` under "To be fixed when the next part is built"; read that section and the rules it cites (31, 34 and 35 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`, and ruling 23 of that plan) before starting.

**Files:**
- Modify: `src/acquire.rs` (`acquire_under`, `record_added`, `discard_added`), `docs/modules/acquire.md`, `docs/design/acquisition.md`, `docs/superpowers/plans/2026-12-10-torrent-holds-files.md` (the "Left open" section says where it was fixed)

**Interfaces:**
- Produces: no new public name. When an add was made for a lapsed record (`Seen::Lapsed`), the record that is there keeps its `origin`, its titles and its files' placements, and the torrent is not deleted as a set.

- [ ] **Step 1: Tests in `acquire.rs`**, with a provider stub whose listing misses a torrent that is in the account and whose add returns that torrent's id, as TorBox does:
  - `a_lapsed_re_add_keeps_a_directly_added_record`: the record is `Origin::AddedDirectly`, `Verified`, with two titles; after `acquire` for one of them the record still has that origin, both titles and its placements, and the stub saw no delete.
  - `a_lapsed_re_add_of_a_set_is_not_deleted_as_a_set`: the returned torrent holds several films (rules 34 and 35 would discard it); the stub saw no delete and the record is still there.
  - `a_lapsed_re_add_of_a_torrent_that_really_left_is_recorded_as_today`: the add returns a new id for a torrent the account no longer held; the copy is recorded `Pending` and checked, as before.
- [ ] **Step 2: See the first two fail.**
- [ ] **Step 3: Write the fix** the whole-branch review proposed: when the add replaced a lapsed record, skip the set deletion of rules 34 and 35 and keep the lapsed record's origin and placements.
- [ ] **Step 4: Documents, gate, commit** (`fix(acquire): a re-add of a lapsed copy keeps the record that is there`).

### Task 5: `observe` replaces a copy that has been stuck too long

**Files:**
- Modify: `src/acquire.rs` (`observe_under`, `is_stalled` and the `progress` map, which go), `docs/modules/acquire.md`, `docs/design/acquisition.md`, `docs/design/account-mirror.md` (what may remove a torrent added directly), `README.md`, `CLAUDE.md` (the lines that name `observe`'s reap of dead torrents)

**Interfaces:**
- Consumes: `Unfinished::stuck_since`, `Unfinished::restore`, `AcquisitionEngine::unfinished()` (Task 1); the default of Task 3.
- Produces: no new public name. A torrent with a record, not complete, whose `stuck_since` is `stall_timeout_secs` or more before now, takes the path of a dead one with the reason `"Stalled"` (rule 5).

- [ ] **Step 1: Tests in `acquire.rs`**, each setting the torrent's time with `restore` and running `observe` over a listing that shows it `"incomplete"`:
  - `a_pending_copy_stuck_for_the_timeout_is_replaced`: deleted, blacklisted as `Stalled`, and the next candidate added.
  - `a_verified_copy_stuck_for_the_timeout_is_replaced`, and the same for a record with `Origin::AddedDirectly`, and for a set DMM could not split.
  - `a_copy_stuck_for_less_than_the_timeout_stays`: stuck for 1801 seconds under a timeout of 86 400: no delete, no add.
  - `a_copy_that_is_not_stuck_stays_however_long_it_takes`: `stuck_since` is `None` and the record is a week old.
  - `a_stuck_verified_copy_stays_until_setup_is_finished`, and `a_stuck_pending_copy_is_deleted_and_not_replaced_until_then`.
  - `a_stuck_copy_of_a_title_with_no_imdb_id_stays`.
  - `a_stuck_copy_of_a_leaving_title_is_deleted_and_not_replaced`.
  - `a_stuck_torrent_with_no_record_is_left_alone` (rule 6).
- [ ] **Step 2: See them fail.** The tests of the old rule (`is_stalled`: a `Pending` copy whose progress stood still for the timeout) are rewritten to set the time through `restore`; name each in the report.
- [ ] **Step 3: Write it.** One test of "stuck too long" before the branch on the record's status; the dead branch's three exceptions apply as they stand. `is_stalled` and the `progress` map are removed, with every place that cleared them.
- [ ] **Step 4: Documents.** The acquisition design says what counts as stuck and that the time survives a restart. `CLAUDE.md`'s lines on `observe`'s reap say "dead or stuck" where they say "dead", in the summary, the setup gate and the account-mirror rule.
- [ ] **Step 5: Gate, commit** (`feat(acquire): replace a copy the debrid service has stopped getting`).

### Task 6: Which copies count on a page

**Files:**
- Modify: `src/ui/model.rs`, `src/ui/pages/title.rs` (`copy_line`), `src/ui/browser.rs` (the household scenario), `docs/clickthrough.md` (generated), `docs/modules/ui.md`, `docs/design/watchlists.md`

**Interfaces:**
- Consumes: `Unfinished::is_unfinished` (Task 1).
- Produces, in `ui/model.rs`:
  - `pub(crate) enum CopyStanding { Available, OnItsWay, Gone }`
  - `pub(crate) fn copy_standing(status: OwnedStatus, in_details: bool, unfinished: bool) -> CopyStanding`: a `Pending` copy and an unfinished one are `OnItsWay`; a `Verified` copy among the stored details and shown complete is `Available`; any other is `Gone` (rules 7 and 8).
  - `read_library` keeps each copy's standing beside it, for Task 7.

- [ ] **Step 1: Tests in `model.rs`.** `copy_standing` for the eight combinations. Through `read_library`, with the engine's `Unfinished` fed by `note_listing`: a listed film whose only copy is `Verified`, among the stored details and shown unfinished is `Fetching`, where it is `Listed` today; with a second, available, copy it is `Listed`.
- [ ] **Step 2: Test in `title.rs`**: the copy line of a `Verified` copy shown unfinished says "being fetched", with the figure when the engine has one.
- [ ] **Step 3: See them fail, then write it.** `TitleFacts::available` is true when a copy's standing is `Available`.
- [ ] **Step 4: The household gains a listed film whose settled copy went back to unfinished**; the Rust test of the household asserts its "Fetching" ribbon. Run the browser suite and take the regenerated `docs/clickthrough.md`.
- [ ] **Step 5: Documents, gate, commit** (`fix(ui): a copy that is no longer complete is not one to watch`).

### Task 7: Missing episodes on a show's card

**Files:**
- Modify: `src/ui/model.rs`, `src/ui/html.rs`, `src/ui/pages/title.rs`, `src/ui/browser.rs`, `ui-tests/specs/cards.spec.js`, `ui-tests/specs/title.spec.js`, `docs/clickthrough.md` (generated), `DESIGN.md`, `README.md`, `docs/modules/ui.md`, `docs/design/watchlists.md`

**Interfaces:**
- Consumes: `Store::all_episode_plans`, `EpisodePlan`, `episode_of_slot` (Task 2); `CopyStanding` (Task 6).
- Produces, in `ui/model.rs`:
  - `pub(crate) enum FetchState { CannotBeFetched, NotFoundYet, Fetching, Waiting }`, declared in the order of rule 13, with `pub(crate) fn of_status(status: &CardStatus) -> Option<FetchState>` and `pub(crate) fn status(self) -> CardStatus` (`NotFoundYet` gives `NotFoundYet { again: None }`).
  - `pub(crate) struct ShowFacts<'a> { pub plan: Option<&'a [(u32, u32)]>, pub marked: bool, pub missed: &'a HashSet<(u32, u32)>, pub copies: &'a [(Vec<(u32, u32)>, CopyStanding)] }`
  - `pub(crate) fn episode_states(show: &ShowFacts) -> Vec<((u32, u32), FetchState)>`, sorted by episode.
  - `pub(crate) struct Missing { pub state: FetchState, pub episodes: Vec<(u32, u32)> }`, and `Card::missing: Vec<Missing>`, in the order of rule 13, empty for a film and for a show with no episode in a state.
  - `pub(crate) fn missing_words(missing: &[Missing]) -> String`.
  - `Card::states(&self) -> Vec<FetchState>`: the states of `missing` when it is not empty, and otherwise the card's own state when it has one.

- [ ] **Step 1: Tests of `episode_states`**, one for each line of rule 10 and for rules 11 and 12 (in every case but the last two, an `Available` copy holds season 1 apart from the episodes named):
  - the plan names (2, 5), no copy holds it, no miss, no mark: `Waiting`;
  - the same with a miss on (2, 5): `NotFoundYet`; with `marked`: `CannotBeFetched`, also for an episode with a miss;
  - an `OnItsWay` copy holds (2, 6), which the plan does not name: `Fetching`;
  - an `OnItsWay` copy holds (2, 5) and its slot holds a miss the plan still names: `NotFoundYet`;
  - an `Available` copy holds (2, 5) and the plan still names it: no state;
  - a `Gone` copy holds (3, 1) and the plan does not name it: no state;
  - an `Available` copy with no episodes (unknown coverage), a plan of three episodes: empty (rule 11);
  - no `Available` copy at all: empty (rule 12).
- [ ] **Step 2: Tests of `missing_words`**, with these exact results:
  - one episode not found: "S02E05 not found yet. DMM keeps looking."
  - two waiting: "S02E05 and S02E06 waiting to be fetched"
  - three being fetched: "S02E05, S02E06 and S02E07 being fetched"
  - five waiting: "5 episodes waiting to be fetched"
  - one not found and two waiting: "S02E05 not found yet, S02E06 and S02E07 waiting to be fetched. DMM keeps looking."
  - one that cannot be fetched: "S02E05 cannot be fetched. The show's details are incomplete."
  - one that cannot be fetched and one being fetched: "S02E01 cannot be fetched, S02E02 being fetched. The show's details are incomplete." (changed in the review of Task 7: the reason closes the line and names the show)
- [ ] **Step 3: Tests through `read_library`**: a listed show with an available season 1, a stored plan of (2, 1) and (2, 2), and a miss on (2, 1) has a card whose status is `NotFoundYet { again: None }`, whose `missing` holds the two groups, and whose line on the Library page is "On your list, S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking."; on My watchlist the same card's line has no "On your list". A kept show with a missing episode shows the episode's ribbon (rule 13). A show with no stored plan and no copy on its way reads as before.
- [ ] **Step 4: See them fail, then write it.** `read_library` reads the plans once and keeps a show's misses by episode. `card_of` sets `status` from the first state of `missing` when it is not empty, and the card's line uses `missing_words` where it uses `listed_state_words` today (decision 9).
- [ ] **Step 5: A title's page** says the same line as a sentence under the title, where a title's state is said today. Test: the page of the show of Step 3 contains "S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking."
- [ ] **Step 6: The household gains a show with an available season and one episode in each of the four states**, and a show whose only missing episode is being fetched. The Rust test of the household asserts each card's ribbon and line; `cards.spec.js` checks that the longest line fits its card at 320 pixels without a sideways scroll. Run the browser suite and take the regenerated `docs/clickthrough.md`.
- [ ] **Step 7: Documents, gate, commit** (`feat(ui): name a show's missing episodes on its card`).

### Task 8: Filters on My watchlist

**Files:**
- Modify: `src/ui/pages/watchlist.rs`, `src/ui/html.rs` (only if the filters' markup is shared with the Library page), `src/ui/static/` (only if the row needs a rule the Library's does not give), `src/ui/browser.rs`, `ui-tests/specs/watchlist.spec.js`, `ui-tests/specs/no-script.spec.js`, `ui-tests/specs/sideways.spec.js`, `docs/clickthrough.md` (generated), `DESIGN.md`, `README.md`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `FetchState`, `Card::states` (Task 7).
- Produces, in `watchlist.rs`: `enum Show { All, State(FetchState) }` with `from_value`, `value`, `label`, `href` and `empty`, after the Library page's `Filter`.

- [ ] **Step 1: Page tests in `watchlist.rs`**, over a library with one title in each state and two plain ones:
  - the page draws, under the heading, `nav.filters` with "All 6", "Fetching 1", "Waiting 1", "Not found yet 1" and "Cannot be fetched 1", in that order, "All" marked `aria-current="true"`;
  - a list with no title in any state draws no `nav.filters`;
  - a list with only a waiting title draws "All" and "Waiting" and no other;
  - `?show=waiting` draws only the waiting card, no `h2` of a group and no "Left your list in the last 7 days", with "Waiting" marked current;
  - under a filter, a title that left the list in the last 7 days gives a line at the end of the page, "1 title left your list in the last 7 days." (or "2 titles …") and the link "Show the whole list.", also under a filter with no title, after its sentence; with none that left, and on the whole list, there is no such line (rule 20, added after the review);
  - a show with one episode not found and one waiting is counted under both filters and drawn under each (rule 18);
  - `?show=fetching` on a list with no title being fetched draws "All" and "Fetching 0", the sentence "Nothing on your list is being fetched." and the link "Show the whole list." to `/ui/watchlist`;
  - `?show=nonsense` draws the whole list;
  - under `?show=waiting` a card's "Remove" form carries a way back that names `show=waiting`, and after the removal the page comes back under that filter with its notice under the heading;
  - when the progress cannot be read, `?show=waiting` still narrows the one list (rule 22).
- [ ] **Step 2: See them fail, then write it.** Under a filter the cards keep the order the grouped page gives them: the groups in their order, flattened.
- [ ] **Step 3: Browser specs.** `watchlist.spec.js`: each filter is pressed in the household and shows the cards its count says; the row fits at 320 pixels (`sideways.spec.js`); with scripts off the filters still work (`no-script.spec.js`); a filter meets the size and contrast rules the Library's filters are held to. Run the suite and take the regenerated `docs/clickthrough.md`.
- [ ] **Step 4: Documents.** `DESIGN.md` gains the filters of My watchlist, their order and the rule that a state with no title has no filter. `README.md` shows the filters where it describes My watchlist.
- [ ] **Step 5: Gate, commit** (`feat(ui): filter My watchlist by what is not in the library yet`).

### Task 9: The whole branch (the controller)

- [ ] Run the gate on the branch with every lane merged.
- [ ] Dispatch the whole-branch review on Opus, with the spec, this plan and the branch's diff, and one fix wave for what it finds.
- [ ] Read every sentence the build added to `DESIGN.md` and list them for the owner.
- [ ] With hydra's stack stopped (`ssh hydra-media "stop --for 30m"`), run the four live test binaries one after another, since Task 1 changes what both clients decode and Task 5 what `observe` deletes, then `start`.
- [ ] Report to the owner, with what the first day on hydra will do: the first start raises the stored 1800 to 86 400, and a copy that is stuck then is replaced 24 hours after the first scan sees it. Merge into `v2` only on the owner's word; push and deploy each on a word of their own.
