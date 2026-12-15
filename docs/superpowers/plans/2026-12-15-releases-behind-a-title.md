# The releases behind a title: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An admin can see every release a search finds for a film or an episode, pick one and have the pick stick, mark a copy or one episode file of it as bad, and turn a release away for good.

**Architecture:** Three new tables (`turned_away`, `pick_requests`, `slot_picks`) hold what an admin decided. A new module `releases.rs` searches once when asked and marks each line; `turned_away.rs` answers whether a release is refused for a title or an episode, and every site of rule 29 asks it. A pick is a request that a job in `picking.rs` carries out through the fetch path (`acquire::add_release`, then `observe`) or the upgrade staging head (`upgrade::stage_pick`), and swaps in through `upgrade::swap_in_pick`, which writes each slot's pick mark before it repoints the slot. A mark is live while its slot holds its hash; the upgrade pass, dedup and the repoint read the live marks.

**Tech stack:** Rust, tokio, redb through `Store`, serde_json, maud, Playwright in Docker for the browser suite. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md`. Read it before any task; its numbered rules are cited below as "rule N", and its "Calls made while writing this" bind as the rules do. "Part 2" is `docs/superpowers/specs/2026-12-13-re-match-design.md`.

## Who builds what

The owner's rule of 13 December 2026: Opus for every subagent, at high effort for work that needs judgement and at low effort for mechanical work, never Fable. Every dispatch names its model and its effort.

| Work | Implementer | Task review |
|---|---|---|
| Tasks 1 to 8 | Opus, high | Opus, high |
| A fix round that only renames, reformats or moves text, and a run that only regenerates `docs/clickthrough.md` | Opus, low | Opus, low |
| The whole-branch review at the end | | Opus, high |
| Task 9 | the controller, by hand | |

Task 1 comes first.
Two lanes then run side by side, each in a worktree of its own, and are merged into the branch before Task 6 starts: Task 2 (the search, in `release.rs`, `vfs.rs` and the new `releases.rs`), and Tasks 3, 4 and 5 one after another (they share `acquire.rs`, `tasks.rs` and `upgrade.rs`).
Tasks 6, 7 and 8 follow one after another: 7 and 8 share the browser fixture, the specs and `DESIGN.md`, and only one browser suite runs at a time.
The scripts that keep several worktrees from starving the browser suite are in `.superpowers/sdd/lane-tools/`.

## Global constraints

- Branch `releases`, in a worktree from `v2`, with its own `target/` (never a shared `CARGO_TARGET_DIR`). No push. hydra gets nothing until the owner says so.
- Test first: see each test fail before the code that passes it.
- The gate before every commit is `bash /home/ralph/dev/DebridMovieMapper/.superpowers/sdd/lane-tools/gate.sh` with no argument, from the worktree's root: lint (`cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings`), the unit suite with blank tokens, and the browser tests of the pages the commit alters (`docs/development.md`, the owner's rule of 14 December 2026). The tree that passed the gate is the tree that is committed. The whole browser suite and the live binaries run only before a merge, and only by the controller.
- No subagent runs a live test binary, runs `cargo run`, reads the debrid account, calls Torrentio, TMDB or Jellyfin, or touches hydra. Every test fakes them (`MockScraper`, `test_loopback`).
- All database access goes through `Store`. A stored struct gains a field only with `#[serde(default)]`, and no existing stored enum gains a variant. The schema stays at version 10: the new tables are created when the database is opened (`ensure_schema`, as `corrections` was).
- No `#[allow(...)]`. No new dependency. No existing assertion is weakened; one that states a rule this plan changes is changed with the rule, and the task's report names it.
- `release::score`, `release::rank`, `release::rank_key` and the `DebridProvider` and `Scraper` traits do not change (spec, "Constraints").
- Logs, pages, errors and `Debug` output never carry a token, a token-bearing address or a CDN address. A log names a release by the first eight characters of its hash.
- A member's page never carries a release name, a hash, a copy's address or a control of this part (rules 33 and 36).
- Page wording follows `DESIGN.md`: DMM acts, "the library", "the debrid service", "film", "a release", "a copy" and its "files", "ready" for what the debrid service has at once. A page never says "torrent", "cached", "the provider", "movie" or "download".
- The pages work without the script, as every page does. A screen has at most one filled button.
- Each sentence added to `DESIGN.md` is marked "(added with the build of 15 December 2026; the owner has not read it on the pages)".
- Documents in the same commit as the code: the module's page under `docs/modules/` (a new module gets one, and a row in `docs/architecture.md`), the `docs/design/` page that covers the behaviour, `README.md` for what a user can see, and `CLAUDE.md` only for a new module, table or cross-module rule, in a line. British English, one sentence per line under `docs/`.
- UI work loads the antislop skills in "during" mode and reads `DESIGN.md` first. The headless browser runs in Docker only.
- A subagent dispatches no subagent, never uses `git stash`, never amends, never pushes, edits hand-written files with Edit or Write only, and invokes the humanizer skill itself before it writes a document or a commit message.
- A commit a subagent makes ends with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Decisions the spec left to the builder

1. Three tables, none of them touched by an account move (`Store::begin_account_move` leaves them) and none expiring. `turned_away`: key `<hash>` for a release turned away for everything, `<hash>|<show>|<season>|<episode>` for one episode, the hash in lower case, value a `TurnedAwayRow`. `pick_requests`: key `PickScope::key()` (`m|<id>`, or `s|<id>|<season>|<episode>` for the episode searched), value a `PickRequest`. `slot_picks`: key the slot (`store::movie_slot`, `store::episode_slot`), value a `SlotPick`.
2. The pick mark sits beside the slot, in `slot_picks`, and not in `SelectionEntry` (114 literals) or on the record. A mark is live while the `selection` row of its slot names its hash. Every store write that puts another hash in a slot or removes the slot also removes the slot's mark, in the same transaction: `put_selection`, `write_selection_if`, the slot removals of `forget_torrent`, `mark_removed_and_forget` (both through `forget_torrent_in`) and `apply_correction`. So a pick ends exactly when it is replaced or its copy goes (rule 20), and cannot come back with the hash.
3. A `Pending` pick carries no new field on `TorrentRecord` (213 literals): it is the record of the hash an open `PickRequest` names in state `Fetching`. `observe` reads the open requests once per pass.
4. `observe` does not write the slots of a pick it passes. `record_verified` (acquire.rs:1897) computes the slot files as it does today and writes them to the request as `PickState::Passed { slot_files }`, then nudges the pick job; the job swaps. Otherwise a film's slot would be written at once without its mark, and an episode slot held by a better single would be refused by the overwrite gate (acquire.rs:2013-2077), which rule 13 overrides.
5. The job searches the scope once more before it fetches (through the shared limiter, outside `FETCH_BUDGET_PER_RUN`), to find the release's facts and whether it is ready now. A release the search no longer returns, or one that is now hard-filtered, fails the pick: "The search no longer offers this release."
6. A release the job finds ready goes through the upgrade staging head (`upgrade::stage_pick`). One that staging then finds not ready is deleted as staging deletes it and added at once in the same run as a `Pending` fetch (`AcquisitionEngine::add_release`).
7. One request per scope. A new pick of a scope replaces a request that is waiting or failed, and is refused while one is `Fetching`, `Checking` or `Passed`: "A pick of this is still being fetched. Pick again once it is done."
8. A turned-away release cannot be picked; its line offers "Allow again" in place of "Pick this release". Picking it would have rule 29 fight the pick at every site.
9. "DMM's choice" is the first ranked line that is not blacklisted for the title, not corrected away, not turned away, not of several seasons, and, for a film, not a set the search shows while a single-film line is left. This is `acquire`'s order with the steps it can only take after an add left out.
10. A whole-copy row records `titles`: the titles its record held when it was marked, and the title of the page for "Never fetch this". The title page lists a whole row under each of those titles (rule 31). Refusal ignores `titles`: such a row refuses the release for every title.
11. A `turned_away` row that does not decode refuses its hash for everything, as a corrections row does (ruling 9 of part 2). A read that fails as a whole: `acquire` and the staging sites search nothing for the title, the planners plan no fetch, and the repoint and dedup move and remove nothing that tick. The account mirror never reads the table (rule 30).
12. A release turned away for an episode is refused for a season pack of that season by consolidation and the over-ceiling pack correction, as `upgrade::refuses_season` refuses a corrected one; otherwise the pack would fill the turned-away slot again.
13. "Nothing else was found." (rule 26) is said on the copy page when a slot the copy still fills, and that a row turns it away from, has a fetch miss (`Store::all_fetch_misses`) whose `last_at` is at or after the row's `at`.
14. Routes. The list is `GET /ui/title/{m|s}/{id}?releases=1&season=S&episode=E`, as `?check=1` is for what can be fetched, so coming back to the page shows the button again (rule 9); `season` and `episode` without `releases` only fill in the episode chosen (rule 2). POSTs, admin only: `…/pick` (fields `hash`, `season`, `episode`, `passed`, the passed-over hashes joined by commas, at most 200), `…/never` (`hash`, `season`, `episode`), `…/allow` (`hash`, `scope`). The copy page gains `GET` and `POST /ui/copy/{id}/bad`, with `file=N` for one episode file.
15. A show's episode is chosen with two number fields, "Season" and "Episode", filled in as rule 2 says.
16. "all 10 episodes" counts the episodes TMDB's season answer lists (`TmdbClient::season_air_dates`), read within `Ctx::tmdb_wait` while the list is searched; when that gives nothing the line says "Season 2, every episode".
17. "How it scored" is a `details` element under each line whose body is one row per part, in `release::score` order, each a label and signed points: "Ready now +1,000,000", "1080p +108,000", "Audio in another language −50,000", "Source: BluRay", "HEVC", "HDR", "A container DMM can check", "Seeders", "Size", then "Score". A filtered line names its filter in place of the parts: "A camera recording", "Above the highest resolution (2160p)", "Not ready and no one shares it".
18. A failed pick stays on the title page for seven days (`LEFT_SHOWN_SECS`), or until the next pick of its scope. The job drops older ones.
19. The pick job is a task of its own, `periodic_or_nudged` on `WATCHLIST_SYNC_INTERVAL_SECS` and on a new `AppState::pick_nudge`; the POST and `observe` nudge it, and the reconcile job nudges it at the end of each run (rule 11). It does nothing until setup is finished (rule 34) or while `Connections::ready_to_run` is false.
20. A copy of an open pick (requested, its record in the library, not yet swapped in) is left alone by dedup and by the upgrade pass, which defers the title as it defers one with a `Pending` copy. A live mark makes its copy the best for its slot to dedup, so a copy a deferred prune left behind becomes a duplicate dedup removes.
21. A pick's prune: for a film, `upgrade::supersede_hashes` over the film's other copies, so an over-ceiling copy stays while downgrades are off; for episodes, the copies that served the slots it filled. Both through rule 40 (`prunable_after_swap`), `redundant_removal`, `torrents_idle` and `claim_for_removal`. A read in progress defers the swap with nothing changed and nothing rolled back; the next run tries again.
22. A title whose pick is on its way gets the ribbon "Fetching" (`TitleFacts::pick_on_its_way`, read in `model::status_of` before the listed checks); today a listed title with an available copy reads "Listed" (model.rs:162).
23. Default wording, which a builder may better within `DESIGN.md` and must then report: "Show the releases", "Searching…", "Pick this release", "Never fetch this", "Allow again", "Picking…", "This release holds several seasons, so it cannot be picked.", "Releases DMM never fetches for this title", "The pick failed: {why}. The library keeps the copy it had.", "Picks wait until setup is finished.", "Mark as bad", "Mark this episode as bad", "Marking…", "DMM fetches a replacement and keeps this copy until one passes its checks.", "Nothing is fetched, since nobody lists it.", "Nothing is fetched until setup is finished.", "Nothing else was found." The `{why}` of a failed pick comes from its blacklist reason (`picking::failure_words`): "it is another title", "its sound is not in the language set", "it lacks the episode", "the debrid service could not fetch it", "DMM could not check its sound", and "something went wrong" for any other.

## Review focus

- The next upgrade pass, dedup or the repoint puts back the release the admin passed over, or moves a slot off a pick to a better-ranked copy. Tested in Tasks 4 and 5.
- A release marked bad comes back for what it was marked bad for: by a later fetch, an upgrade, the repoint, dedup's keeper or an account move. Tested in Task 3 and Task 4.
- Marking one episode of a season pack bad deletes the pack while it is the only copy of other kept episodes. Tested in Task 4.
- A copy marked bad is deleted before a replacement has passed, or when nothing passes, so the title has nothing to play. Tested in Task 4 and Task 8.
- A turned-away set, or a release turned away for one episode, is dropped by the account mirror or an account move for its other titles. Tested in Task 3.

---

### Task 1: The tables and their records

**Files:**
- Create: `src/turned_away.rs`, `src/picking.rs` (the stored types only), `docs/modules/turned_away.md`, `docs/modules/picking.md`
- Modify: `src/store.rs`, `src/release.rs` (`Holds`), `src/mapper.rs`, `docs/modules/store.md`, `docs/design/database.md`, `docs/architecture.md` (module table, the tables), `CLAUDE.md` (module list, the authoritative tables)

**Interfaces:**
- Produces, in `release.rs`: `pub enum Holds { Film, ThisEpisode, Season(u32), Seasons(u32, u32), Unknown }`, serde, `Clone`, `Copy`, `Debug`, `PartialEq`.
- Produces, in `turned_away.rs`:
  - `pub enum Reason { WrongLanguage, PoorPicture, PoorSound, WrongVersion, SomethingElse, TurnedAway }` with `pub fn words(self) -> &'static str` ("Wrong language", "Poor picture", "Poor sound", "Wrong version or cut", "Something else", "Turned away") and `pub fn from_form(s: &str) -> Option<Reason>`.
  - `pub enum Scope { Everything, Episode { show: u64, season: u32, episode: u32 } }`.
  - `pub struct TurnedAwayRow { pub hash: String, pub name: Option<String>, pub scope: Scope, pub titles: Vec<TitleRef>, pub reason: Reason, pub by: String, pub by_name: String, pub at: u64 }`, serde.
  - `pub struct TurnedAway` (rows by lowercased hash, and the hashes whose row does not decode) with `pub fn refuses(&self, hash: &str, kind: MediaKind, tmdb_id: u64, episodes: &[(u32, u32)]) -> bool`, `pub fn refuses_season(&self, hash: &str, show: u64, season: u32) -> bool`, `pub fn strip(&self, copies: Vec<(String, TitleCopy)>) -> Vec<(String, TitleCopy)>`, `pub fn for_title(&self, kind: MediaKind, tmdb_id: u64) -> Vec<&TurnedAwayRow>`, `pub fn of(&self, hash: &str) -> &[TurnedAwayRow]`.
- Produces, in `picking.rs`: `pub struct PickScope { pub title: TitleRef, pub episode: Option<(u32, u32)> }` with `pub fn key(&self) -> String`; `pub enum PickState { Waiting, Fetching { since: u64 }, Checking, Passed { slot_files: Vec<(String, String)> }, Failed { reason: String, at: u64 } }`; `pub struct PickRequest { pub scope: PickScope, pub hash: String, pub holds: Holds, pub passed_over: Vec<String>, pub by: String, pub by_name: String, pub at: u64, pub state: PickState }`; `pub struct SlotPick { pub hash: String, pub passed_over: Vec<String>, pub by: String, pub at: u64 }`. All serde, `Clone`, `Debug`, `PartialEq`.
- Produces, in `store.rs`: `turn_away(&self, rows: Vec<TurnedAwayRow>) -> Result<(), AppError>` (one transaction); `allow_again(&self, hash: String, scope: Scope) -> Result<bool, AppError>`; `try_turned_away(&self) -> Result<TurnedAway, AppError>`; `blacklist_entries_for(&self, kind: MediaKind, tmdb_id: u64) -> HashMap<String, (String, u64)>` (reason and `at`, read as `blacklisted_hashes_for` reads); `blacklist_remove(&self, kind: MediaKind, tmdb_id: u64, hash: String) -> Result<(), AppError>`; `put_pick_request(&self, req: PickRequest) -> Result<bool, AppError>` (decision 7; `false` and nothing written when one is in flight); `try_pick_requests(&self) -> Result<Vec<PickRequest>, AppError>`; `set_pick_state(&self, scope: PickScope, from: PickState, to: PickState) -> Result<bool, AppError>` (compare-and-set); `remove_pick_request(&self, scope: PickScope) -> Result<(), AppError>`; `put_slot_picks(&self, marks: Vec<(String, SlotPick)>) -> Result<(), AppError>`; `try_live_slot_picks(&self) -> Result<HashMap<String, SlotPick>, AppError>` (only marks whose slot names their hash).

- [ ] **Step 1: Tests in `turned_away.rs`:**
  - `a_release_turned_away_for_everything_is_refused_for_any_title`: refused for film 7, show 9 at `[(1, 2)]`, and a film request with no episodes.
  - `a_release_turned_away_for_one_episode_is_refused_for_that_episode_only`: row for show 9, (2, 3): refuses `[(2, 3)]` and `[(2, 2), (2, 3)]`, not `[(2, 2)]`, not show 8's `[(2, 3)]`, not film 9.
  - `refuses_season_takes_any_episode_of_the_season`: the row above refuses season 2 of show 9, not season 1.
  - `an_unreadable_row_refuses_its_hash_for_everything` (decision 11).
  - `strip_drops_a_whole_copy_and_the_turned_away_episodes_of_a_pack`: a pack providing (2, 1) to (2, 3) with (2, 3) turned away keeps (2, 1) and (2, 2); a single whose only episode is turned away is dropped, never left with an empty `provides`, which would read as unknown coverage.
  - `for_title_lists_whole_rows_by_their_titles_and_episode_rows_by_their_show`.
- [ ] **Step 2: Store tests:**
  - rows put and read back; `allow_again` deletes only the row of its scope and answers whether one was there; the hash is lowered;
  - a row that does not decode lands among the unreadable, and the others read;
  - `blacklist_entries_for` gives each hash's reason and `at` for the title only; `blacklist_remove` removes one title's entry and leaves another title's;
  - `put_pick_request` replaces a `Waiting` or `Failed` request of the scope and answers `false` for a `Fetching`, `Checking` or `Passed` one;
  - `set_pick_state` writes only while the stored state is `from`;
  - `a_mark_is_live_while_its_slot_holds_its_hash`;
  - `a_slot_written_with_another_hash_drops_its_mark`, through `put_selection`, `repoint_selection_if`, `forget_torrent`, `mark_removed_and_forget` and `apply_correction`; a write of the same hash keeps it (decision 2);
  - `a_database_opened_by_this_build_has_the_tables_and_still_says_version_10`; `begin_account_move` leaves all three tables.
- [ ] **Step 3: See them fail, then write the modules, the tables and the accessors.**
- [ ] **Step 4: Documents, gate, commit** (`feat(store): tables for turned-away releases, pick requests and picked slots`).

### Task 2: The release list

**Files:**
- Create: `src/releases.rs`, `docs/modules/releases.md`
- Modify: `src/release.rs` (`ReleaseInfo::name`, `parse`, `score_parts`, `holds_of`), `src/vfs.rs` (`season_span`), `src/upgrade.rs` (only to make `is_pack_stream` and `is_single_episode_stream` `pub(crate)`), `src/mapper.rs`, `docs/modules/release.md`, `docs/architecture.md`, `CLAUDE.md` (module list)

**Interfaces:**
- Consumes: `Holds`, `TurnedAway`, `Reason` (Task 1); `corrections::Away`.
- Produces, in `release.rs`:
  - `ReleaseInfo::name: String`: the first line of the result's description (Torrentio's name of the release), else `RawCandidate::name`.
  - `pub(crate) enum HardFilter { Cam, AboveMaxResolution(u16), NotReadyNoSeeders }`; `pub(crate) enum Part { Ready, Resolution(u16), WrongAudio, Source(Source), Hevc, Hdr, Container, Seeders(u32), Size(u64) }`; `pub(crate) struct ScorePart { pub part: Part, pub points: i64 }`.
  - `pub(crate) fn score_parts(r: &ReleaseInfo, prefs: &QualityPrefs) -> Result<Vec<ScorePart>, HardFilter>`, written beside `score`, which stays as it is.
  - `pub(crate) fn holds_of(c: &RawCandidate, searched: Option<(u32, u32)>) -> Holds`: `Film` with no episode searched; `Seasons(a, b)` when `vfs::season_span` reads a range; `ThisEpisode` for a single (`is_single_episode_stream`); `Season(s)` for a pack (`is_pack_stream`) whose season token is `s`; `Unknown` otherwise.
- Produces, in `vfs.rs`: `pub(crate) fn season_span(name: &str) -> Option<(u32, u32)>`, the first and last season of a range `SEASON_RANGE_RE` reads.
- Produces, in `releases.rs`:
  - `pub(crate) struct Line { pub info: ReleaseInfo, pub holds: Holds, pub parts: Result<Vec<ScorePart>, HardFilter>, pub score: Option<i64>, pub shows_a_set: bool }` and `pub(crate) struct ReleaseList { pub ranked: Vec<Line>, pub filtered: Vec<Line> }`.
  - `pub(crate) async fn search(scraper: &dyn Scraper, prefs: &QualityPrefs, req: &AcquireRequest) -> Result<ReleaseList, AppError>`: one `find`, each hash once (its first result), `prefs` resolved against the request's languages as `scrape_and_rank` resolves them, `ranked` in `release::rank`'s order, `filtered` in the scraper's order. Nothing is left out for the blacklist, a correction or a turned-away row: those are marks.
  - `pub(crate) enum Mark { InTheLibrary, DmmsChoice, Picked, NeverFetched { reason: Reason, at: u64 }, FailedCheck { reason: String, at: u64 }, CorrectedAway }` and `pub(crate) enum Unpickable { Filtered, SeveralSeasons, CorrectedAway, TurnedAway }`.
  - `pub(crate) struct Facts<'a> { pub held: &'a HashSet<String>, pub picked: &'a HashSet<String>, pub turned_away: &'a TurnedAway, pub blacklist: &'a HashMap<String, (String, u64)>, pub corrected_away: &'a HashMap<String, Away> }`.
  - `pub(crate) fn marks(line: &Line, req: &AcquireRequest, facts: &Facts<'_>, dmms_choice: bool) -> Vec<Mark>`, `pub(crate) fn dmms_choice(list: &ReleaseList, req: &AcquireRequest, facts: &Facts<'_>) -> Option<usize>` (decision 9), `pub(crate) fn pickable(line: &Line, marks: &[Mark]) -> Result<(), Unpickable>`, `pub(crate) fn passed_over(list: &ReleaseList, hash: &str) -> Vec<String>` (the hashes ranked above it).

- [ ] **Step 1: Tests in `release.rs`:**
  - `parse_keeps_the_release_name`: a description `"Dune.2021.2160p.UHD.BluRay.x265\n👤 12 💾 40 GB"` gives that first line; an empty description gives `name`.
  - `the_parts_add_up_to_the_score`: over the fixtures the module's tests already use (cached and not, 480p to 2160p, HEVC, HDR, a size under 50 MB and one over 80 GB, a wrong-language tag), `score_parts(r).map(|p| p.iter().map(|x| x.points).sum())` equals `score(r)` for each.
  - `the_parts_come_in_the_order_score_adds_them`: `[Ready, Resolution(1080), Source(BluRay), Hevc, Container, Seeders(12), Size(_)]` for a ready 1080p BluRay x265 MKV with 12 seeders.
  - `each_hard_filter_is_named`: a CAM release is `Cam`, 2160p under a 1080 ceiling is `AboveMaxResolution(2160)`, not ready with 0 seeders is `NotReadyNoSeeders`, and each gives `score == None`.
  - `holds_of_reads_what_a_release_holds`: `Show.S02E03.1080p` is `ThisEpisode`, `Show.S02.1080p` is `Season(2)`, `Show.S01-S04.1080p` and `Show Seasons 1 to 4` are `Seasons(1, 4)`, a film is `Film`.
- [ ] **Step 2: Tests in `releases.rs`,** with a `MockScraper`:
  - `the_list_is_ranked_as_rank_ranks_and_the_filtered_come_last`: five results, two filtered; `ranked` equals `release::rank` of the same five, `filtered` holds the two with their filters.
  - `a_hash_given_twice_is_listed_once`.
  - `the_search_is_one_find`: `call_count() == 1`.
  - `the_marks`: a held hash is `InTheLibrary`; a hash with a live mark or an open request is `Picked`; a turned-away hash is `NeverFetched` with its reason and time; a blacklist entry of 1000 seconds ago is `FailedCheck` with its reason; a release corrected away from the film is `CorrectedAway`, and one corrected away from (1, 2) is so only on the list of (1, 2).
  - `dmms_choice_skips_what_acquire_would_skip`: blacklisted, corrected away, turned away, several seasons, and a film's set while a single is left; with only a set left, the set.
  - `pickable_refuses_filtered_several_seasons_corrected_and_turned_away_lines`, and a blacklisted line is pickable (rule 8).
  - `passed_over_is_every_hash_ranked_above`.
- [ ] **Step 3: See them fail, then write it.**
- [ ] **Step 4: Documents, gate, commit** (`feat(releases): search the releases of a film or an episode and mark each one`).

### Task 3: A turned-away release is not fetched

**Files:**
- Modify: `src/acquire.rs` (`scrape_and_rank`, the holding checks of `acquire_under`, `record_verified`'s episodes), `src/upgrade.rs` (`rank_changes`, `correct_over_ceiling_packs`, `consolidate_show_seasons`, `try_upgrade_movie`'s baseline), `src/tasks.rs` (`plan_reconcile_ops`, `monitor_episodes`), `src/account_move.rs` (`handle`), `docs/modules/acquire.md`, `docs/modules/upgrade.md`, `docs/modules/tasks.md`, `docs/modules/account_move.md`, `docs/design/acquisition.md`, `docs/design/account-mirror.md`, `CLAUDE.md` (the rule of what is never taken, in a line)

**Interfaces:**
- Consumes: `Store::try_turned_away`, `TurnedAway::{refuses, refuses_season, strip}` (Task 1).
- Produces: `RankError::TurnedAway(AppError)`, read by every caller of `scrape_and_rank` as `RankError::Corrections` is read.

- [ ] **Step 1: Tests in `acquire.rs`:**
  - `a_release_turned_away_for_a_film_is_not_fetched_for_it`: the scraper offers it first and another second; `acquire` adds the second.
  - `a_release_turned_away_for_one_episode_is_still_fetched_for_another`.
  - `a_film_whose_only_copy_is_turned_away_is_fetched`: the copy counts, is in the listing and holds the film; today rule 32 answers `Acquired` before any search (acquire.rs:1127-1148); now the search runs and a new release is added.
  - `an_episode_only_a_turned_away_pack_supplies_is_fetched`, and an episode the same pack supplies that is not turned away is not.
  - `a_turned_away_read_that_fails_searches_nothing`: `TemporarilyUnavailable`, `call_count() == 0`.
  - `observe_writes_no_slot_of_an_episode_its_pack_is_turned_away_for`: a pack fetched for (1, 1), turned away for (1, 3): settled, slots of (1, 1) and (1, 2), none of (1, 3).
- [ ] **Step 2: Tests in `upgrade.rs`:**
  - a better release turned away for the film is not staged; one turned away for (1, 2) is not staged for that slot and is for (1, 4);
  - consolidation and the pack correction do not stage a pack turned away for any episode of the season (decision 12);
  - `a_turned_away_copy_does_not_set_the_bar`: a 2160p copy turned away and a 1080p copy; a 2160p candidate is staged against the 1080p.
- [ ] **Step 3: Tests of the planners in `tasks.rs`:** `plan_reconcile_ops` plans `AcquireMovie` for a listed film whose only copy is turned away; `monitor_episodes` plans (1, 3) for a show whose pack is turned away for (1, 3) and nothing else; a failed read of the table plans no fetch and is logged at warn.
- [ ] **Step 4: Tests in `account_move.rs`** (rule 30):
  - `a_release_turned_away_for_everything_it_holds_and_filling_no_slot_is_given_up`;
  - `a_turned_away_release_that_still_fills_a_slot_is_brought_over`;
  - `a_set_turned_away_for_one_film_is_brought_over_for_the_others`, which a row of scope `Everything` with `titles` of one film does not do: its slot decides;
  - `a_pack_turned_away_for_one_episode_is_brought_over`;
  - the blacklist reading at account_move.rs:722-735 is unchanged (its tests stay as they are).
- [ ] **Step 5: A test in `tasks.rs`:** `the_mirror_takes_in_a_turned_away_release`: a hash with a whole row, added at the debrid service with no record, is recorded as added directly.
- [ ] **Step 6: See them fail, then write it.** The table is read once per run where the blacklist is read once per title; `strip` is applied to the copies `plan_reconcile_ops` groups and to the groups `monitor_episodes` reads (tasks.rs:5145).
- [ ] **Step 7: Documents, gate, commit** (`feat(acquire): a turned-away release is never fetched for what it was turned away for`).

### Task 4: The repoint and dedup honour picks and give up turned-away slots

**Files:**
- Modify: `src/selection.rs` (`plan_selection_repoints`, `plan_missing_episode_slots`, `repoint_to_better_copies`), `src/tasks.rs` (`plan_dedup`, `CopyTable`, `dedup_owned`), `src/acquire.rs` (the overwrite gate of `record_verified`), `docs/modules/selection.md`, `docs/modules/tasks.md`, `docs/design/acquisition.md`

**Interfaces:**
- Consumes: `TurnedAway`, `SlotPick`, `Store::try_live_slot_picks`, `Store::try_pick_requests` (Task 1).
- Produces: `pub(crate) struct Decided<'a> { pub turned_away: &'a TurnedAway, pub picks: &'a HashMap<String, SlotPick>, pub open_picks: &'a HashSet<String> }`, in `selection.rs`, a new last parameter of `plan_selection_repoints`, `plan_missing_episode_slots` and `plan_dedup`.

- [ ] **Step 1: Repoint tests** (rules 18, 25 and 29):
  - `a_picked_slot_is_never_moved`: the pick is 1080p and a 2160p copy is present; no repoint.
  - `a_slot_whose_mark_is_dead_moves_as_today`: the mark names another hash.
  - `no_slot_moves_onto_a_turned_away_copy`, and none is created on one.
  - `a_slot_served_by_a_turned_away_copy_moves_to_any_other_copy`: the turned-away copy is 2160p, the other 720p; the slot moves.
  - `a_slot_a_turned_away_copy_alone_can_serve_stays` (rule 25).
  - a failed read of either table moves nothing that tick.
- [ ] **Step 2: Dedup tests:**
  - `a_picked_copy_is_kept_over_a_better_one`, and the better one, holding only the picked slot's title, is removed (decision 20);
  - `a_copy_of_an_open_pick_is_never_removed`;
  - `a_turned_away_copy_makes_no_other_copy_redundant`;
  - `a_copy_marked_bad_stays_until_a_replacement_serves_its_slot`, then goes;
  - `a_pack_bad_for_one_episode_stays_while_it_is_the_only_copy_of_another_kept_episode`;
  - `a_set_turned_away_stays_while_another_kept_title_needs_it`.
- [ ] **Step 3: A test in `acquire.rs`:** `a_replacement_takes_an_episode_slot_from_a_turned_away_pack`: the pack is 2160p, the replacement 1080p; today the gate keeps the slot on the pack.
- [ ] **Step 4: See them fail, then write it.** A copy turned away for a slot ranks below every other copy of it (`served_rank` is not changed; the planners order on `(not turned away, rank)`), and a live mark makes its copy the only one that may serve its slot.
- [ ] **Step 5: Documents, gate, commit** (`feat(selection): a pick keeps its slot, and a copy marked bad gives its slots up as replacements pass`).

### Task 5: The upgrade pass honours a pick

**Files:**
- Modify: `src/upgrade.rs` (`rank_changes`, `try_upgrade_movie`, `upgrade_episode_slot`, `correct_over_ceiling_packs`, `consolidate_show_seasons`), `docs/modules/upgrade.md`, `docs/design/acquisition.md`

**Interfaces:**
- Consumes: `Store::try_live_slot_picks`, `Store::try_pick_requests` (Task 1).
- Produces: `rank_changes` gains `passed_over: &HashSet<String>`; no new public name.

- [ ] **Step 1: Tests** (rules 17, 19 and 20, decision 20), each with a live mark on the film's slot or an episode's slot:
  - `an_upgrade_never_takes_a_release_passed_over_for_the_slot`: the passed-over 2160p is offered ready and is not staged.
  - `a_new_release_better_than_the_pick_replaces_it`, and the swap writes the slot with no mark (the pick has ended).
  - `a_release_ranked_below_the_pick_that_is_better_now_replaces_it`.
  - `the_pick_is_judged_against_its_own_score`: a better copy rule 40 kept for another title is present; a candidate better than the pick and worse than that copy is staged.
  - `consolidation_does_not_take_a_pack_passed_over_for_a_picked_episode`.
  - `a_pick_above_the_ceiling_stays_while_downgrades_are_off`: ceiling lowered to 1080 under a 2160p pick: nothing staged; with `allow_resolution_downgrade` a 1080p release is staged, and a passed-over 1080p is not.
  - `a_title_with_an_open_pick_is_deferred`, as for a `Pending` copy.
  - a failed read of the marks defers the title.
- [ ] **Step 2: See them fail, then write it.**
- [ ] **Step 3: Documents, gate, commit** (`feat(upgrade): upgrade a pick, never to a release the admin passed over`).

### Task 6: The pick job

**Files:**
- Modify: `src/picking.rs` (the job), `src/upgrade.rs` (`stage_pick`, `swap_in_pick`), `src/acquire.rs` (`observe_under`, `record_verified`), `src/app_state.rs` (`pick_nudge`), `src/scheduler.rs` (the task, and the nudge at the end of `reconcile_job`), `docs/modules/picking.md`, `docs/modules/upgrade.md`, `docs/modules/acquire.md`, `docs/modules/scheduler.md`, `docs/modules/app_state.md`, `docs/architecture.md` (the jobs), `docs/design/acquisition.md`, `CLAUDE.md` (the job, in a line)

**Interfaces:**
- Consumes: Tasks 1 and 2 (`releases::search`, `release::holds_of`), Task 5's reads.
- Produces, in `picking.rs`:
  - `pub(crate) enum Requested { Recorded, InFlight, SetupNotFinished }` and `pub(crate) async fn request(app: &AppState, req: PickRequest) -> Result<Requested, AppError>`: writes the request, nudges the job, answers at once (rule 10).
  - `pub(crate) async fn run_once(app: &AppState)`.
  - `pub(crate) fn failure_words(reason: &str) -> &'static str` (decision 23).
- Produces, in `upgrade.rs`: `pub(crate) struct StagedPick { pub hash: String, pub slot_files: Vec<(String, String)> }`; `pub(crate) enum PickStaging { NotReady, Failed(String), Deferred(String), Busy }`; `pub(crate) async fn stage_pick(app: &AppState, req: &AcquireRequest, cand: &ReleaseInfo, holds: Holds) -> Result<StagedPick, PickStaging>` (`stage_and_await_cached`, `check_staged`, `record_staged`; neither `is_target_improvement`, consolidation's completeness nor the step-down rule; a pack whose files span seasons is `Failed`); `pub(crate) async fn swap_in_pick(app: &AppState, title: TitleKey, hash: &str, slot_files: &[(String, String)], marks: Vec<(String, SlotPick)>, idle_window: Duration) -> Result<(), String>`.
- Produces, in `app_state.rs`: `pub pick_nudge: tokio::sync::watch::Sender<u64>`.

- [ ] **Step 1: Tests in `picking.rs`,** over a store, a `MockScraper` and a provider stub:
  - `a_request_is_recorded_and_answered_at_once`: no scrape, no add, the nudge sent.
  - `a_request_before_setup_waits` (rule 34): `run_once` adds nothing.
  - `a_ready_pick_is_staged_checked_and_swapped_in_one_run`: the film's slot names the pick with a live mark whose `passed_over` is the request's, the copy it replaced is pruned, the request is gone, and the pick is not held to `is_target_improvement` (it is 720p against a 1080p copy).
  - `a_pick_the_job_finds_not_ready_is_left_pending` (rule 12): record `Pending`, `Origin::Fetched`, `fetched_for` the scope, state `Fetching`, nothing swapped; after `observe` passes it, state `Passed` with the slot files, no slot written by `observe`, and the next `run_once` swaps it.
  - `a_ready_release_that_staging_finds_not_ready_is_fetched_as_pending` (decision 6).
  - `a_picked_pack_fills_the_slots_of_the_episodes_it_holds`: a pack of (2, 1) to (2, 8) where (2, 9) and (2, 10) are held by singles: slots 1 to 8 move and carry marks, 9 and 10 do not; a single that served (2, 1) is pruned, one serving another title is not (rule 40).
  - `a_pick_that_fails_its_probe_is_blacklisted_and_says_why` (rule 15): state `Failed` with "BadAudio", the old copy and its slot as they were, the blacklist entry written.
  - `a_pending_pick_observe_rejects_fails_with_the_blacklists_reason`, and `observe` fetches nothing else for the title (rule 32 holds).
  - `a_pick_of_a_release_that_failed_a_check_clears_its_entry` (rule 8): the title's entry for the hash is removed before the add; another title's stays.
  - `a_release_the_search_no_longer_offers_fails_the_pick` (decision 5).
  - `a_new_pick_while_one_is_fetched_is_refused` (decision 7).
  - `a_read_in_progress_defers_the_swap_with_nothing_rolled_back` (decision 21): the pick's copy stays, its state stays `Passed`, and the next idle run swaps it.
  - `the_job_holds_the_run_gate_only_around_its_listing_and_writes`: while the scrape waits on the limiter, `run_gate.switch_waiting()` can be satisfied.
  - `a_failed_pick_older_than_seven_days_is_dropped` (decision 18).
  - `a_pick_does_not_put_the_title_on_a_list` (rule 20): the list tables are as they were.
- [ ] **Step 2: A scheduler test:** a `pick_nudge` runs the job at once, and the end of `reconcile_job` nudges it.
- [ ] **Step 3: See them fail, then write it.** A request found `Checking`, or `Fetching` with no record and no staging intent, at the start of a run goes back to `Waiting` once, for a process that stopped mid-pick.
- [ ] **Step 4: Documents, gate, commit** (`feat(picking): fetch, check and swap in a release an admin picked`).

### Task 7: The title page

**Files:**
- Create: `src/ui/pages/releases.rs` (the list box and the POSTs)
- Modify: `src/ui/pages/title.rs` (`Target`, `target`, `handle`, `show`, `holds_lines`, `copy_line`), `src/ui/pages/mod.rs`, `src/ui/model.rs` (`TitleFacts::pick_on_its_way`, `status_of`), `src/ui/browser.rs`, `src/ui/static/` (only what the list needs), `ui-tests/lib/pages.js`, `ui-tests/lib/survey.js`, `ui-tests/specs/clickthrough.spec.js`, `ui-tests/specs/busy.spec.js`, `ui-tests/specs/no-script.spec.js`, `ui-tests/specs/contrast.spec.js`, `ui-tests/specs/title.spec.js`, `docs/clickthrough.md` (generated), `DESIGN.md`, `README.md`, `docs/modules/ui.md`

**Interfaces:**
- Consumes: `releases::{search, marks, dmms_choice, pickable, passed_over}`, `picking::{request, failure_words}`, `Store::{try_turned_away, turn_away, allow_again, blacklist_entries_for, try_pick_requests, try_live_slot_picks}`, `tasks::build_acquire_request`.
- Produces: `Target::{Pick, Never, Allow}` and the routes of decision 14.

- [ ] **Step 1: Page tests of the list** (rules 1 to 9, 33):
  - `opening_the_page_searches_nothing`: the scraper's `call_count() == 0` for an admin and a member, a held title and one not held.
  - an admin's page has a box with "Show the releases", a GET form with `releases=1` whose button has `data-busy="Searching…"`; for a show, "Season" and "Episode" filled with the first episode of the latest season held, and with `season=2&episode=3` in the address, those;
  - `?releases=1` searches once and draws one line per release in rank order, then the filtered ones greyed, each with its filter and no button;
  - a line gives the name, resolution, source, codec, HDR, size, audio languages, "Ready now" or "Not ready: 14 sources", the score and "How it scored" with its parts in order; for a show "This episode", "Season 2, all 10 episodes", or "Seasons 1 to 4" with "This release holds several seasons, so it cannot be picked.";
  - each mark of rule 7 is drawn in its words, with the date for "Never fetched" and a failed check;
  - a pickable line has "Pick this release" and "Never fetch this"; a line corrected away has neither; a turned-away line has "Allow again" (decision 8);
  - a member's page has no box, no turned-away list, and a member's `?releases=1` searches nothing; each POST answers a member 403 and changes nothing;
  - the page names no hash and never says "torrent", "cached" or "download".
- [ ] **Step 2: Tests of the POSTs:** `…/pick` records the request with the passed-over hashes and answers 303 to the title page; a pick of a corrected-away, several-season or turned-away release, or one of more than 200 passed-over hashes, or a malformed hash, is refused with 409 or 400 and records nothing; a pick while one is fetched gives decision 7's sentence; `…/never` writes a row of scope `Everything`, reason `TurnedAway`, `titles` the title's and the record's, fetches nothing; `…/allow` removes the row and fetches nothing (rule 31); a title that is leaving or only came along shows no pick button and refuses the POST (rule 32); before setup the request is recorded and the page says "Picks wait until setup is finished." (rule 34).
- [ ] **Step 3: Tests of the pick's progress** (rule 21): "Picked: waiting to be fetched"; "Picked: being fetched (42%)" with `download_progress` at 42.7; "Picked: being checked" for `Checking` and `Passed`; a live mark's line ends "Picked"; a failed request says "The pick failed: its sound is not in the language set. The library keeps the copy it had."; the card's ribbon is "Fetching" while the pick is on its way and the title is held (decision 22).
- [ ] **Step 4: Tests of the turned-away list** (rule 31): under the list box, "Releases DMM never fetches for this title", each row with the release's name it was turned away with (the list line's, or the copy page's), else "A release turned away on {date}" (never its hash), its reason, who and when, and "Allow again"; an episode row names its episode.
- [ ] **Step 5: See them fail, then write it.**
- [ ] **Step 6: The household** gains, for the admin, a film whose copy is held with a scraper stub answering six results (one CAM, one above the ceiling, one turned away, one blacklisted) and a show with a pack. Stops: `title-releases` (the film's list), `title-releases-show` (an episode's), `title-picked` (a pick being fetched). `clickthrough.spec.js` gains a rule for each new POST; `busy.spec.js` adds the list form and the pick form; `no-script.spec.js` the list form; `contrast.spec.js` checks the greyed lines and the marks. Run the browser tests of the title page with `gate.sh` and take the regenerated `docs/clickthrough.md`.
- [ ] **Step 7: Documents.** `DESIGN.md` gains the release list, its marks, "How it scored", the pick's lines and the turned-away list, each marked. `README.md` says how an admin picks a release and turns one away.
- [ ] **Step 8: Gate, commit** (`feat(ui): the releases of a title, a pick and the releases turned away`).

### Task 8: Mark as bad

**Files:**
- Modify: `src/ui/pages/copy.rs` (`Step::Bad`, `route`, `handle`, `copy_page`), `src/ui/browser.rs`, `ui-tests/lib/pages.js`, `ui-tests/lib/survey.js`, `ui-tests/specs/clickthrough.spec.js`, `ui-tests/specs/busy.spec.js`, `ui-tests/specs/no-script.spec.js`, `ui-tests/specs/contrast.spec.js`, `docs/clickthrough.md` (generated), `DESIGN.md`, `README.md`, `docs/modules/ui.md`, `docs/design/watchlists.md` (what a mark leaves to the planners)

**Interfaces:**
- Consumes: `Store::{turn_away, try_turned_away, all_fetch_misses, setup_finished_at}`, `keeping::{only_came_along, listed_and_leaving}`, `Reason`.
- Produces: the routes of decision 14 under `/ui/copy/`.

- [ ] **Step 1: Page tests** (rules 22, 23, 25, 26, 32 to 34):
  - the copy page has "Mark as bad" for the copy, and "Mark this episode as bad" on each file placed on an episode; a film's file has none of its own;
  - `GET …/bad` and `…/bad?file=3` draw a form with the five reasons of rule 22 as radio buttons, one filled button "Mark as bad" with `data-busy="Marking…"`, and "Back to the copy";
  - `POST …/bad` writes one row of scope `Everything` with the record's titles; `…/bad?file=3` on a file placed on (2, 3) and (2, 4) writes one row per episode; both answer 303 to the copy page with a notice that says what DMM does next (decision 23), and for an episode a link to the title page with `season=2&episode=3`;
  - a member gets 403 for each address, GET and POST, and nothing is written;
  - a copy of a title that is leaving or only came along says "Nothing is fetched, since nobody lists it."; before setup "Nothing is fetched until setup is finished.";
  - `nothing_else_was_found_is_said_once_a_search_missed_after_the_mark` (decision 13), and not for a miss before the mark;
  - the copy marked bad keeps its slots after the POST (rule 25): the selection table is as it was;
  - the page never says "torrent", "cached" or "download".
- [ ] **Step 2: See them fail, then write it.**
- [ ] **Step 3: The household** gains a pack copy with one episode marked bad and a film copy marked bad whose search missed. Stops: `copy-bad-form`, `copy-marked-bad`. The specs gain what Task 7 gave them for these forms. Run the browser tests of the copy page with `gate.sh` and take the regenerated `docs/clickthrough.md`.
- [ ] **Step 4: Documents.** `DESIGN.md` gains "Mark as bad", its reasons and its sentences, marked. `README.md` says how an admin marks a copy or an episode as bad.
- [ ] **Step 5: Gate, commit** (`feat(ui): mark a copy, or one episode of it, as bad`).

### Task 9: The whole branch (the controller)

- [ ] Run `gate.sh --whole` on the branch with both lanes merged.
- [ ] Dispatch the whole-branch review on Opus at high effort, with the spec, this plan and the branch's diff, and one fix wave for what it finds.
- [ ] Read every sentence the build added to `DESIGN.md` and every new page string, and list them for the owner.
- [ ] With hydra's stack stopped (`ssh hydra-media "stop --for 30m"`, on the owner's word), run the four live test binaries one after another with `RD_API_TOKEN=` blank, since Tasks 3, 4 and 6 change what a fetch takes, what `observe` writes and what dedup removes, then `start`.
- [ ] Report to the owner, with what no test reaches before hydra: a pick of a release that is not ready, which only a real debrid service keeps `Pending` for hours, and the first tick's `dedup:` plan after a redeploy, which now honours marks. Merge into `v2` only on the owner's word; push and deploy each on a word of their own.
