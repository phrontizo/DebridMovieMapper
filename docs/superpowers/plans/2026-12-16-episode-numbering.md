# Episode numbering and picks above the cap: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** DMM searches for a show's episodes in the search's numbering, reads release file names in the numbering they use, puts hydra's Money Heist files in the right slots, finds missing IMDb ids, and lets an admin pick a release above the resolution cap as a stopgap.

**Architecture:** `cinemeta.rs` reads a show's episode list, `numbering.rs` holds the pure translation and the reading of a release, and `renumber.rs` refreshes the translations and places copies again.
The translation lives in a new `numbering` table, held in memory by `Store`, and is used nowhere until the show's copies have been placed by it.
Searches are translated by a `NumberedScraper` around the one scraper every caller shares, and everything outside that wrapper keeps TMDB's numbers.

**Tech stack:** Rust, tokio, reqwest, redb through `Store`, serde_json, maud, Playwright in Docker for the browser suite. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`. Read it before any task; its rules are cited below as "rule N". "Part 3" is `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md`.

## Who builds what

The owner's rule of 13 December 2026: Opus for every subagent, never Fable. Every dispatch names its model and its effort.

| Work | Implementer | Task review |
|---|---|---|
| Tasks 1 to 9 | Opus, high | Opus, high |
| A fix round that only renames, reformats or moves text, and a run that only regenerates `docs/clickthrough.md` | Opus, low | Opus, low |
| The whole-branch review | | Opus, high |
| Task 10 | the controller, by hand | |

The tasks run one after another: 3 to 6 and 8 share `tasks.rs`, `acquire.rs` and `upgrade.rs`.
Nothing is merged before Task 6, because a translated search without a translated reading would reject and blacklist good releases.

## Global constraints

- Branch `numbering`, worktree `.worktrees/num`, its own `target/`. No push, no merge and no deploy without the owner's word.
- Test first: see each test fail before the code that passes it.
- The gate before every commit is `bash /home/ralph/dev/DebridMovieMapper/.superpowers/sdd/lane-tools/gate.sh` with no argument, from the worktree's root. The tree that passed is the tree that is committed. Only the controller runs the whole browser suite and the live binaries.
- No subagent runs a live test binary or `cargo run`, reads the debrid account, calls Cinemeta, Torrentio, TMDB or Jellyfin, or touches hydra. Tests use `MockScraper`, `test_loopback` and the fixtures below.
- The schema stays at version 10: a stored struct gains a field only with `#[serde(default)]`, no existing stored enum gains a variant, and the new table is created on open (`ensure_schema`).
- No `#[allow(...)]`, no new dependency, no weakened assertion. An assertion that states a rule this plan changes is changed with the rule, and the task's report names it.
- `vfs::parse_se_all` stays the one parser of episode codes. The `Scraper` and `TitleValidator` traits do not change.
- Every destructive rule in CLAUDE.md's "Rules that hold across modules" holds. Placing copies again deletes nothing.
- A log names a release by `short_hash` and carries no token.
- A page never says IMDb, Cinemeta, "torrent", "cached" or "download". Pages say "the search", "the library", "the debrid service", "film". Each sentence added to `DESIGN.md` is marked "(added with the build of 16 December 2026; the owner has not read it on the pages)".
- Documents go in the same commit as the code: the module's page under `docs/modules/`, a row in `docs/architecture.md` for a new module, the `docs/design/` page that covers the behaviour, `README.md` for what a user sees, `CLAUDE.md` in a line for a new module, table or cross-module rule. British English, one sentence per line under `docs/`.
- UI work loads the antislop skills in "during" mode and reads `DESIGN.md` first. Browsers run in Docker only.
- A subagent dispatches no subagent, never uses `git stash`, never amends or pushes, edits hand-written files with Edit or Write only, and invokes the humanizer skill before it writes a document or a commit message. Its commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Decisions made while planning

Decisions 1 to 5 settle something the spec got wrong or left unsaid in a way the owner would notice. The rest are the builder's.

1. An IMDb episode whose `moviedb_id` TMDB does not list has no TMDB counterpart. Rule 3 as first written would have called Money Heist's translation inconsistent, because Cinemeta gives its 22 Netflix-cut episodes ids that TMDB does not have. Two IMDb episodes naming one TMDB episode still make a translation inconsistent, and so does a list where nothing matches TMDB.
2. A show counts as numbered alike when no episode maps to a different number, even if some map to none. Otherwise one stale id in an ordinary show would stop its files being placed.
3. The tree does not show a file placed on nothing because TMDB lacks its episode. Served under its own name, hydra's Part 2 file `S02E01` would be taken by Jellyfin for Part 3's first episode, which is the fault being fixed. The copy stays in the account and the title's page says what it is.
4. A copy left with no episode goes with its show when the show itself leaves the lists and its delay is over, as every copy whose episodes DMM cannot read does today. Leaving it behind would put the show back on the designated user's list. Dedup and the upgrade never remove it.
5. A show numbered differently is read again every day, and others every 7 days, so that a new episode of such a show is searched under the right number within a day.
6. The translation has its own table, `numbering`, keyed by the show's TMDB id, beside the title's record. `titles::store_card` rewrites the whole title record on every fetch and would drop it.
7. A translation is used only once the show's copies are placed by it. A row holds `read` (what the last read gave) and `in_force`; `Numberings` gives only what is in force. Otherwise a pack fetched under the new numbers could make an old copy that still sits in the wrong slot look redundant, and dedup would delete it.
8. Placing again waits while the library is being read (`ReadActivity::all_idle`), while a copy of the show is `Pending`, and while a pick of the show is open. A copy being checked was searched for under the old numbers and would be rejected.
9. Season 0 takes no part: its numbers are kept as they are and do not decide which numbering a release uses. An IMDb episode TMDB lists as a special maps to that special.
10. A file's `FileRecord` says how its name was read, in a field `numbering: FileNumbering` (`AsNamed`, `Translated`, `NotInTmdb`). The tree, the episode monitor and the title page need it, and none of them can work it out from the placement.
11. The Cinemeta addresses are constants, as TMDB's is. No setting is added.

## Review focus

1. Cinemeta is down or answers nonsense for days: the stored translation stays in use, and the reconcile run is not held up by it. (Task 3)
2. A release holds Parts 3 to 5 and a special, `S00E01`: the special does not push the release into TMDB's numbering. (Task 2)
3. Someone is watching an episode when its show is to be placed again: nothing moves under the player, and the next run tries again. (Task 6)
4. One file carries two episodes, `S03E08E09`-style, and they land in different TMDB seasons or one has no counterpart: the file takes the episodes that exist. (Task 2)
5. An over-cap pick when the only release within the cap is one the admin passed over: the picked copy stays until another turns up. (Task 8)

## Fixture every task shares

`numbering::fixtures::money_heist() -> Numbering` (test-only, made in Task 2): TMDB has seasons of 15, 16 and 10; IMDb has 13, 9, 8, 8 and 10.
IMDb S01 and S02 map to none; S03E01..08 map to TMDB S02E01..08; S04E01..08 to S02E09..16; S05E01..10 to S03E01..10.
Its TMDB id is 71446 and its IMDb id `tt6468322`.

### Task 1: the Cinemeta client and TMDB's episode ids

**Files:**
- Create: `src/cinemeta.rs`, `docs/modules/cinemeta.md`
- Modify: `src/tmdb_client.rs`, `src/connections.rs`, `src/app_state.rs`, `src/mapper.rs`, `docs/architecture.md`, `docs/modules/tmdb_client.md`, `CLAUDE.md`

**Interfaces:**
- Produces:
```rust
// cinemeta.rs
pub struct CinemetaClient { /* http, meta_base, catalogue_base, pacing */ }
impl CinemetaClient {
    pub fn new() -> Result<Self, AppError>;                       // 10 s timeout
    #[cfg(test)] pub(crate) fn with_base_urls(meta: &str, catalogue: &str) -> Self;
    #[cfg(test)] pub(crate) async fn offline() -> Self;           // 404 to everything
    pub async fn show(&self, imdb_id: &str) -> Result<Option<CinemetaShow>, CinemetaError>; // 404 is None
    pub async fn search(&self, kind: MediaKind, name: &str) -> Result<Vec<String>, CinemetaError>; // IMDb ids, in order
    pub async fn tmdb_id(&self, kind: MediaKind, imdb_id: &str) -> Result<Option<u64>, CinemetaError>;
}
pub struct CinemetaShow { pub tmdb_id: Option<u64>, pub episodes: Vec<CinemetaEpisode> }
pub struct CinemetaEpisode { pub season: u32, pub episode: u32, pub tmdb_episode_id: Option<u64> }
pub enum CinemetaError { Unavailable(String), Undecodable }       // the String holds no address
// tmdb_client.rs
pub struct SeasonEpisode { pub id: u64, pub season: u32, pub episode: u32 }
pub async fn season_episodes(&self, tmdb_id: u64, season: u32) -> Result<Vec<SeasonEpisode>, reqwest::Error>;
pub async fn show_season_counts(&self, tmdb_id: u64) -> Result<Vec<(u32, u32)>, reqwest::Error>; // season 0 included
```
- `AppState` gains `pub cinemeta: Arc<CinemetaClient>`; test apps get `offline()`.

The addresses are `https://cinemeta-live.strem.io/meta/{movie|series}/{imdb}.json` and `https://v3-cinemeta.strem.io/catalog/{movie|series}/top/search={name}.json`.
Build the path with `Url::path_segments_mut` so a name is percent-encoded, follow redirects, refuse an id `is_well_formed_imdb_id` refuses without a request, and cap a body at 8 MiB as `poster` caps an image.
Pace and retry as `TmdbClient::fetch_with_retry` does, `Retry-After` included, sharing its code where that needs no key.
A video's episode number is `episode`, else `number`; one with neither, or with episode 0, is left out.

- [ ] **Step 1: Write the failing tests** against `test_loopback::routes`:
  - `show_reads_each_episode_with_its_tmdb_id`: two videos, one with `"moviedb_id": null`, give `Some(id)` and `None`, and `tmdb_id` is the record's `moviedb_id`.
  - `show_gives_none_for_a_404`, `an_answer_that_does_not_decode_is_undecodable`, `a_5xx_is_retried_and_then_unavailable`, `a_429_waits_as_retry_after_says`.
  - `search_encodes_the_name`: `search(Series, "¿Qué? A/B")` requests one path segment `search=...json` holding `%2F`, and returns the ids in the answer's order.
  - `a_malformed_imdb_id_makes_no_request`.
  - In `tmdb_client.rs`: `season_episodes_reads_the_ids`, `show_season_counts_keeps_the_specials`.
- [ ] **Step 2: Run them** with `bash …/lane-tools/cargo.sh test --lib cinemeta` and `… tmdb_client`. Expected: they do not compile, then fail.
- [ ] **Step 3: Implement**, and build the client in `AppState` beside `tmdb_client`.
- [ ] **Step 4: Run them again.** Expected: PASS.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(numbering): read a show's episodes from Cinemeta`.

### Task 2: the translation and the reading of a release

**Files:**
- Create: `src/numbering.rs`, `docs/modules/numbering.md`
- Modify: `src/mapper.rs`, `src/vfs.rs` (visibility only), `docs/architecture.md`, `docs/design/identification.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: `CinemetaShow`, `SeasonEpisode`.
- Produces (pure, no I/O):
```rust
pub type Ep = (u32, u32);
/// A show numbered differently by the search. Never built for one numbered alike.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Numbering { search: Vec<(Ep, Option<Ep>)>, tmdb: Vec<Ep> }
pub enum Drawn { Alike, Differs(Numbering), Unusable(Problem) }
#[derive(Serialize, Deserialize, ...)]
pub enum Problem { SameEpisodeTwice, NothingMatches, AnotherShow(u64) }
pub fn same_counts(show: &CinemetaShow, tmdb: &[(u32, u32)]) -> bool;     // seasons 1 and up
pub fn draw(show: &CinemetaShow, tmdb_id: u64, tmdb: &[SeasonEpisode]) -> Drawn;
impl Numbering {
    pub fn asked_as(&self, ep: Ep) -> Ep;                       // rule 5
    pub fn has_counterpart(&self, ep: Ep) -> bool;              // of a TMDB episode
    pub fn one_search_season(&self, tmdb_season: u32) -> bool;  // rule 6
    pub fn named_seasons(&self, first: u32, last: u32, searched: Option<Ep>) -> NamedSeasons;
}
pub enum NamedSeasons { Whole(u32), PartOf(u32), Several(u32, u32) }
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum FileNumbering { #[default] AsNamed, Translated, NotInTmdb }
pub struct Reading { /* one entry per video */ }
/// Rule 8. `videos` are the files of the one show; `searched` is the TMDB episode the release was fetched for.
pub fn read(info: &TorrentInfo, videos: &[&TorrentFile], numbering: Option<&Numbering>, searched: Option<Ep>) -> Reading;
impl Reading {
    pub fn episodes_of(&self, path: &str) -> &[Ep];
    pub fn numbering_of(&self, path: &str) -> FileNumbering;
    pub fn episode_files(&self) -> Vec<(u32, u32, String)>;     // as vfs::show_episode_files orders and de-duplicates
    pub fn as_written(&self, path: &str, placed: Ep) -> Ep;     // the number the file's name gives for `placed`
}
```
With `numbering` `None`, `episode_files()` equals `vfs::show_episode_files(info)` for every input and every file is `AsNamed`.
The raw numbers of a file are its `parse_se_all` codes, else its `codeless_episode_files` one.
A file with one code translated and one without a counterpart takes the translated one and is `Translated`; with none translated it is `NotInTmdb` and has no episodes.
In `named_seasons` the same choice of numbering is made from the season numbers; a season whose episodes have no counterpart counts as a season of its own, and `Whole(s)` needs every TMDB episode of `s` covered.

- [ ] **Step 1: Write the failing tests** on `fixtures::money_heist()`:
  - `draw_gives_money_heists_translation` (from `CinemetaShow` and `SeasonEpisode` lists with 22 ids TMDB lacks), `draw_refuses_one_tmdb_episode_named_twice`, `draw_refuses_a_record_of_another_show`, `draw_refuses_a_list_where_nothing_matches`, `a_stale_id_in_a_show_numbered_alike_changes_nothing`, `an_episode_tmdb_calls_a_special_maps_to_the_special`.
  - `asked_as`: `(3, 9) -> (5, 9)`, `(2, 1) -> (3, 1)`, `(2, 9) -> (4, 1)`, `(1, 14) -> (1, 14)`.
  - `one_search_season`: 3 is true, 2 is false, 1 is true (none of its episodes has a counterpart).
  - `named_seasons`: `(3, 4, Some((2, 1))) -> Whole(2)`, `(3, 3, ..) -> PartOf(2)`, `(5, 5, ..) -> Whole(3)`, `(1, 5, ..) -> Several(..)`, `(1, 1, Some((1, 1))) -> Whole(1)`.
  - `read`, one test per line of rule 8: a pack of `S03E01..08` gives TMDB `(2, 1)..(2, 8)`; a single `S02E01` fetched for `(2, 1)` is `NotInTmdb`; a single `S01E01` fetched for `(1, 1)` stays `(1, 1)`; a pack of `S01E01..15` stays as named; a pack with `S03E09` in it stays as named; `S05E11` (in neither) stays as named.
  - `a_special_does_not_choose_the_numbering`: `S03E01..08` with `S00E01` translates the eight and leaves the special `(0, 1)`.
  - `a_file_of_two_episodes_takes_those_tmdb_has`: with a numbering that maps `(1, 1)` to none and `(1, 2)` to `(1, 1)`, `S01E01E02` gives `[(1, 1)]`.
  - `as_written`: for `S05E09.mkv` read as `(3, 9)` gives `(5, 9)`.
  - `with_no_numbering_a_release_reads_as_before`: over the listings of the existing `show_episode_files` tests.
- [ ] **Step 2: Run** `cargo.sh test --lib numbering`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run again.** Expected: PASS.
- [ ] **Step 5: Documents, gate, commit** `feat(numbering): translate between the search's numbering and TMDB's`.

### Task 3: storing the translations and keeping them fresh

**Files:**
- Create: `src/renumber.rs`, `docs/modules/renumber.md`
- Modify: `src/store.rs`, `src/scheduler.rs`, `src/mapper.rs`, `docs/architecture.md`, `docs/modules/store.md`, `docs/modules/scheduler.md`, `CLAUDE.md`

**Interfaces:**
- Produces:
```rust
// numbering.rs
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct NumberingRow {
    pub imdb_id: String, pub fetched_at: u64,
    pub read: Option<Numbering>, pub in_force: Option<Numbering>, pub problem: Option<Problem>,
}
#[derive(Default)] pub struct Numberings { /* by show, and by IMDb id; only what is in force */ }
impl Numberings {
    pub fn of(&self, show: u64) -> Option<&Numbering>;
    pub fn by_imdb(&self, imdb_id: &str) -> Option<&Numbering>;
}
// store.rs
pub fn numberings(&self) -> Arc<Numberings>;                      // from memory, never fails
pub async fn numbering_rows(&self) -> Result<Vec<(u64, NumberingRow)>, AppError>;
pub async fn put_numbering(&self, show: u64, row: NumberingRow) -> Result<(), AppError>; // replaces the snapshot after its commit
// renumber.rs
pub(crate) struct Refresher { /* in memory: when each show, and the whole pass, may be tried again */ }
impl Refresher { pub(crate) async fn run(&self, app: &AppState, now: u64) -> usize; }
```
`Store` holds the snapshot as `Arc<RwLock<Arc<Numberings>>>`, filled when the database is opened. A row that does not decode counts as absent and is read again.

`Refresher::run` is called at the start of `reconcile_run`, after `ready_to_run` and before the run gate is taken, since it lists and deletes nothing.
It takes each show that is listed or held by a counting record and has an IMDb id (its title record's, else a held title's), listed shows with no row first.
A show is due when it has no row, its IMDb id changed, or its row is 7 days old, or a day old when `read` holds a translation.
It reads Cinemeta, then `show_season_counts`; with `same_counts` the result is alike, otherwise it reads every TMDB season, 0 included, and draws the translation.
A show Cinemeta does not have is stored as alike.
Any failure writes nothing. An undecodable answer puts off that show for a day; `Unavailable`, or a transient TMDB failure, ends the pass and puts off the next for an hour.
`read` is written with `in_force` unchanged (Task 6 moves it), except that a show no counting record holds takes it into force at once.
A problem is logged at warn only when it differs from the row's.

- [ ] **Step 1: Write the failing tests:**
  - Store: `a_numbering_is_served_from_memory_and_after_a_reopen`, `only_what_is_in_force_is_served`, `a_row_that_does_not_decode_is_absent`.
  - Renumber: `a_show_with_the_same_counts_reads_no_season` (assert the requests made), `a_show_numbered_differently_is_read_and_waits_for_its_copies`, `a_show_nothing_holds_takes_its_numbering_at_once`, `a_failed_read_keeps_the_stored_translation`, `an_outage_costs_one_attempt_an_hour`, `an_undecodable_answer_puts_off_that_show_alone`, `a_changed_imdb_id_is_read_again`, `a_differing_show_is_read_daily_and_another_weekly`, `a_problem_is_logged_once` (with `test_log`).
  - Scheduler: `a_reconcile_run_refreshes_the_numberings_first`, and `a_cinemeta_outage_does_not_stop_the_reconcile_run`.
- [ ] **Step 2: Run** `cargo.sh test --lib renumber`, `… store`, `… scheduler`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run again.** Expected: PASS.
- [ ] **Step 5: Documents, gate, commit** `feat(numbering): store each show's translation and refresh it`.

### Task 4: searching in the search's numbering

**Files:**
- Modify: `src/scraper.rs`, `src/app_state.rs`, `src/release.rs`, `src/releases.rs`, `src/picking.rs`, `src/upgrade.rs`, `src/ui/pages/releases.rs` (the callers of `releases::search` and `facts_text`), `docs/modules/{scraper,release,releases,upgrade}.md`, `docs/design/acquisition.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: `Store::numberings`, `Numbering::{asked_as, one_search_season, named_seasons}`.
- Produces:
```rust
// scraper.rs
pub struct NumberedScraper { pub inner: Arc<dyn Scraper>, pub store: Store }   // impl Scraper: asks for asked_as((season, episode))
// release.rs
pub(crate) fn holds_of(c: &RawCandidate, searched: Option<(u32, u32)>, numbering: Option<&Numbering>) -> Holds;
// releases.rs
pub(crate) async fn search(scraper: &dyn Scraper, prefs: &QualityPrefs, req: &AcquireRequest, numbering: Option<&Numbering>) -> Result<ReleaseList, AppError>;
// Line gains: pub part_of: Option<u32>   // the TMDB season it holds only part of; `holds` is then Unknown
```
`AppState::new` wraps `connections.scraper` in `NumberedScraper` once, and everything that searches uses `AppState::scraper` or an engine built from it, so no caller translates.
`correct_over_ceiling_packs` and the consolidation of a season skip a season for which `one_search_season` is false, with a debug line, before they search.
`facts_text` says "Part of season 2" for `part_of`.

- [ ] **Step 1: Write the failing tests:**
  - `numbered_scraper_asks_for_the_searchs_episode`: TMDB `(3, 9)` of `tt6468322` reaches the inner mock as `(5, 9)`; a film, a show with no numbering and `(1, 14)` reach it unchanged.
  - `every_search_of_the_app_is_translated`: build an `AppState` with a recording mock and Money Heist in force, then run an acquire, a release list, a pick's search, an upgrade search and the title page's availability check, and assert no untranslated number arrived.
  - `a_name_of_two_search_seasons_can_be_one_season`: `S03-S04` searched for `(2, 1)` gives `Holds::Season(2)`; `S03` gives `Unknown` with `part_of == Some(2)`; `S01-S05` gives `Seasons`.
  - `a_season_split_by_the_search_is_not_consolidated` and `… _is_not_corrected_as_a_pack`: the mock records no search and nothing is staged.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run again** with the existing `releases`, `release`, `picking` and `upgrade` tests. Expected: PASS.
- [ ] **Step 5: Documents, gate, commit** `feat(numbering): search for an episode by the search's number`.

### Task 5: reading file names in the numbering they use

**Files:**
- Modify: `src/torrents.rs` (`FileRecord::numbering`), `src/schema_v10.rs`, `src/placing.rs`, `src/acquire.rs`, `src/upgrade.rs`, `src/correcting.rs`, `src/ui/pages/copy.rs`, `src/vfs.rs`, `src/tasks.rs`, `docs/modules/{placing,acquire,upgrade,vfs,torrents,correcting}.md`, `docs/design/identification.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: `numbering::read`, `Reading`, `Store::numberings`.
- Produces:
```rust
// torrents.rs: FileRecord gains
#[serde(default, skip_serializing_if = "FileNumbering::is_as_named")] pub numbering: FileNumbering;
// schema_v10.rs
pub(crate) fn show_placements(info, videos, tmdb_id, numbering: Option<&Numbering>, searched: Option<Ep>) -> Vec<(Placement, FileNumbering)>;
// placing.rs: place_torrent gains `numberings: &Numberings`; fetch_target gains `numbering: Option<&Numbering>`
// acquire.rs: requested_episode_file, named_target and episode_files_as_corrected gain `numbering: Option<&Numbering>`;
//             episode_files_as_corrected also gains `searched: Option<Ep>`
```
Each site reads the numbering once from `store.numberings().of(tmdb_id)` and passes it down.
`place_by_v9_reading` always passes `None`: it reads an old database as version 9 did.
`upgrade::staged_episode_quality` calls it today for a pack being staged; move that to `show_placements` with the show's numbering, or a translated pack is weighed against the wrong episodes.
`searched` is the record's `fetched_for` when it names this show, or the request a check runs against.
A title check passes `TitleValidator::validate` the number `Reading::as_written` gives, so the trait and `title_check` stay as they are.
Corrections still come first (rule 9): a corrected file is `AsNamed` and is left out of the reading, so it does not choose the release's numbering.

In `vfs.rs`, `renumbered` is also true for a `Translated` file, so it is served under the name DMM builds from its placement in both naming modes.
A `NotInTmdb` file is not emitted and is not in `present_files` (decision 3).
After this task the only callers of `vfs::show_episode_files` and `vfs::codeless_episode` outside `vfs.rs`, `numbering.rs` and tests are `acquire::title_check` and code that reads no slot; a source-scanning test like `log_lines_cut_every_hash_to_eight_characters` holds that.

- [ ] **Step 1: Write the failing tests** (Money Heist in force):
  - Placing: `a_pack_of_part_5_is_placed_on_season_3`, `a_netflix_cut_file_added_directly_is_placed_on_nothing`, `a_release_fetched_for_an_episode_the_search_lacks_is_read_as_named`, `a_correction_outranks_the_translation`, `two_shows_in_one_release_are_each_read_in_their_own_numbering`.
  - Acquire, end to end with the mocks: `an_episode_found_under_the_searchs_number_is_verified_and_slotted`: a request for `(3, 9)` fetches a file `S05E09`, the validator is asked for `(5, 9)`, the slot `e|71446|3|9` is written and nothing is blacklisted.
  - Upgrade: the same for `stage_episode_candidate`, a season pack `S05` consolidating season 3, and `stage_pick`; `a_translated_pack_is_weighed_against_the_episodes_it_replaces` for `staged_episode_quality`.
  - VFS: `a_translated_file_is_served_by_its_placement_in_both_naming_modes`: `Season 03/… S03E09….mkv`; `a_file_tmdb_has_no_episode_for_is_not_served`; `a_served_translated_name_parses_to_its_placement` (what the Jellyfin sync reads).
  - Stored rows: `a_file_record_without_the_field_reads_as_named`.
  - `every_reading_of_file_names_goes_through_numbering`.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement**, letting the compiler find each `FileRecord` literal and each caller.
- [ ] **Step 4: Run** `cargo.sh test --locked`. Expected: PASS, with no existing expectation changed.
- [ ] **Step 5: Documents, gate, commit** `feat(numbering): read release file names in the numbering they use`.

### Task 6: placing copies again, and copies left with no episode

**Files:**
- Modify: `src/renumber.rs`, `src/scheduler.rs`, `src/torrents.rs`, `src/acquire.rs`, `src/tasks.rs`, `docs/modules/{renumber,acquire,tasks,keeping,upgrade}.md`, `docs/design/{acquisition,watchlists}.md`, `README.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: `NumberingRow`, `show_placements`, `Store::apply_correction(CorrectionWrite)`, `correcting::listing_for`.
- Produces:
```rust
// renumber.rs
pub(crate) async fn place_again(app: &AppState, now: u64) -> usize;   // shows brought into force
// torrents.rs
pub fn lost_its_episodes(&self, tmdb_id: u64) -> bool; // files read, none on an episode of the show, one of them NotInTmdb
```
`place_again` runs in `reconcile_run` under the run gate, after `maintain_lists` and before `reconcile_wanted`, only once setup is finished.
It also holds `AppState::redundant_removal`, so neither dedup nor a prune runs beside it.
For each row where `read != in_force` it defers the show per decision 8. Otherwise it draws every counting or shown-only record that holds the show and whose files are read: each uncorrected file on or beside the show goes through `show_placements` again and keeps its quality.
It writes all the show's changed records in one `apply_correction`, with the corrections rows unchanged, no list change and no play, and in `slots` each slot of the show naming a file no longer placed on its episode; a pick's mark goes with its slot.
When that answers `Ok(true)`, or nothing changed, it writes the row with `in_force = read`. `Ok(false)` or an error leaves the show for the next run.
It logs one line per show at info: how many copies moved and how many were left with no episode.

For a copy that `lost_its_episodes`:
- `TorrentRecord::copy_of` gives a request with no season and episode, so `tasks::supplied_episodes` counts nothing and the episode monitor fetches what is missing.
- `acquire::supplies_request` answers false for an episode.
- Dedup keeps it (`WeighedTorrent::uncopied` already does), and so does every prune of the upgrade. The tests prove both.

- [ ] **Step 1: Write the failing tests:**
  - `hydras_money_heist_ends_in_the_right_slots`: 15 singles `S01E01..15`, 9 singles `S02E01..09` and 8 singles `S03E01..08`, each fetched for its own number and slotted there. Afterwards season 1 is unchanged, the nine hold no episode, the eight supply `(2, 1)..(2, 8)`, slots `(2, 1)..(2, 9)` and `(3, 1)..(3, 8)` are cleared, the missing episodes of seasons 2 and 3 are planned for fetching, and the provider mock saw no delete.
  - `placing_again_runs_once_per_change`, `… waits_for_an_idle_library`, `… waits_for_a_pending_copy`, `… waits_for_an_open_pick`, `… waits_for_setup`.
  - `a_numbering_is_not_used_before_its_copies_are_placed`: between the refresh and the pass, the search and the placing use TMDB's numbers.
  - `a_corrected_file_is_not_placed_again`, `a_pick_ends_when_its_slot_is_cleared`, `a_record_changed_meanwhile_is_left_for_the_next_run`, `a_show_that_becomes_alike_is_placed_back`.
  - `watch_state_turned_away_rows_and_fetch_marks_stay`.
  - `dedup_keeps_a_copy_that_lost_its_episodes` and one test per prune path of the upgrade (film-style supersede does not apply): the per-episode swap, the pack correction, the consolidation and a pick's swap, each beside a better copy of every episode.
  - `a_copy_that_lost_its_episodes_leaves_with_its_show` (decision 4).
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo.sh test --locked`. Expected: PASS.
- [ ] **Step 5: Documents, gate, commit** `feat(numbering): place a show's copies again when its translation changes`.

### Task 7: finding a missing IMDb id

**Files:**
- Modify: `src/titles.rs`, `src/tasks.rs`, `src/renumber.rs`, `docs/modules/{titles,tasks}.md`, `docs/design/acquisition.md`, `README.md`

**Interfaces:**
- Consumes: `CinemetaClient::{search, tmdb_id}`.
- Produces:
```rust
// titles.rs
pub(crate) async fn find_imdb_id(store: &Store, cinemeta: &CinemetaClient, kind: MediaKind, tmdb_id: u64, name: &str) -> Result<Option<String>, CinemetaError>;
```
It searches by name, reads the records of the first three results in order, and takes the first whose TMDB id is `tmdb_id`. A hit is stored in the title's record and in every record that holds the title with none (`set_title_imdb_id_if_empty`).
Two jobs call it: `execute_acquire`, when `build_acquire_request` gives `None`, before it records `record_no_imdb_id`; and the daily `backfill_missing_imdb_ids`. Pages never call it; they read what is stored.
In `execute_acquire` a hit builds the request again in the same run and clears the mark (`clear_no_imdb_id`); an error ends that title's attempt as a TMDB failure does and records nothing.
A title with no name is not searched for.

- [ ] **Step 1: Write the failing tests:** `an_id_is_taken_only_from_a_record_naming_this_title` (the first result names another TMDB id, the second this one), `no_more_than_three_records_are_read`, `a_found_id_is_stored_and_the_title_is_fetched_in_the_same_run`, `the_cannot_be_fetched_mark_goes`, `a_cinemeta_failure_records_nothing`, `the_daily_backfill_asks_cinemeta_when_tmdb_has_none`, `the_found_id_survives_a_title_refresh`, and `a_record_naming_another_show_is_logged_once_and_tmdbs_id_kept` (rule 16, through `Problem::AnotherShow`).
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run again.** Expected: PASS.
- [ ] **Step 5: Documents, gate, commit** `feat(titles): find an IMDb id TMDB does not give`.

### Task 8: picks above the cap, in the engine

**Files:**
- Modify: `src/release.rs`, `src/releases.rs`, `src/picking.rs`, `src/upgrade.rs`, `src/ui/pages/releases.rs` (the callers of `pickable` and `MOST_PASSED_OVER`), `docs/modules/{release,releases,picking,upgrade}.md`, `docs/design/acquisition.md`, `CLAUDE.md` (the "Unknown quality" rule's last clause)

**Interfaces:**
- Produces:
```rust
// release.rs
pub(crate) fn dropped_for_the_cap_alone(r: &ReleaseInfo, prefs: &QualityPrefs) -> bool; // score_parts passes once the cap is lifted
// releases.rs
pub(crate) enum Pick { Plain, OverTheCap }
pub(crate) fn pickable(line: &Line, marks: &[Mark]) -> Result<Pick, Unpickable>;
// Line gains: pub cap_alone: bool
// picking.rs
PickRequest { #[serde(default)] pub over_the_cap: bool, .. }
SlotPick    { #[serde(default)] pub over_the_cap: bool, .. }
// upgrade.rs
fn is_stopgap(decided: &DecidedTables, slot: &str, hash: &str) -> bool; // a live mark of `hash` on `slot` with over_the_cap
```
`passed_over` gives every ranked hash, best first, for a line that is not ranked, cut to the 200 the pick form takes (`MOST_PASSED_OVER`, moved to `releases.rs`).
`take_up` looks in `list.filtered` too when the request says `over_the_cap`, and takes a line only if it is `cap_alone`; one the cap no longer drops is taken as a plain pick. Every other check of `take_up` stays.
A copy above the cap is recorded with `QualitySummary::of_owned`, in `stage_pick` and in the fetch path, so it keeps its resolution. Check what `QualitySummary::of` gives there first, and what `observe` and `put_owned` do with such a copy: neither may reject it for its resolution.

The upgrade treats a stopgap as it treats an over-ceiling copy with `ALLOW_RESOLUTION_DOWNGRADE` on, for that copy and slot only: `downgrade_allowed_or_log`, `served_slot_is_retained_over_ceiling` and `supersede_hashes` ask `is_stopgap`, and so do the per-episode phases and `correct_over_ceiling_packs` (a pack counts when every slot it serves holds its stopgap mark).
A copy of the same title that is above the cap and is no stopgap keeps today's rule.
The replacement is ready, passes its probe and is none of the passed-over releases, as rule 17 of part 3 already has it. The mark ends with the swap.

- [ ] **Step 1: Write the failing tests:**
  - `only_the_cap_makes_a_release_pickable_anyway`: 2160p under a 1080p cap is `OverTheCap`; a 2160p camera recording, a 2160p release neither ready nor shared, one of several seasons, and a turned-away or corrected one are refused.
  - `a_pick_above_the_cap_passes_over_every_ranked_release`.
  - `the_job_takes_a_release_the_cap_alone_drops`, `… refuses_one_now_dropped_for_something_else` (fails `NOT_OFFERED`), `a_plain_pick_never_takes_a_filtered_release`.
  - `a_picked_copy_above_the_cap_keeps_its_resolution`, for a ready release and for a fetched one that `observe` settles.
  - `the_upgrade_replaces_a_stopgap_with_downgrades_off`, for a film, a single episode and a season pack, each asserting the slot moved and the old copy pruned.
  - `a_stopgap_stays_while_only_passed_over_releases_are_within_the_cap`, `… while_the_candidate_is_not_ready`, `… when_the_candidate_fails_its_probe`.
  - `a_pick_above_a_cap_lowered_later_stays` (the existing `a_pick_above_the_ceiling_stays_while_downgrades_are_off` unchanged).
  - `another_copy_above_the_cap_is_not_pruned_with_the_stopgap`, `dedup_and_the_repoint_keep_a_stopgap_in_its_slot`.
  - `a_stored_pick_without_the_field_is_plain`.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo.sh test --locked`. Expected: PASS.
- [ ] **Step 5: Documents, gate, commit** `feat(picking): pick a release above the cap until one within it turns up`.

### Task 9: the pages

**Files:**
- Modify: `src/ui/pages/releases.rs`, `src/ui/pages/title.rs`, `src/ui/pages/copy.rs`, `src/ui/browser.rs` (fixture), `ui-tests/specs/` (the releases and title specs), `DESIGN.md`, `README.md`, `docs/clickthrough.md` (regenerated), `docs/modules/ui.md`

**Interfaces:**
- Consumes: `Pick::OverTheCap`, `Line::{cap_alone, part_of}`, `Numbering::asked_as`, `TorrentRecord::lost_its_episodes`, `FileNumbering`.

Wording, exact:
- A line the cap drops: `2160p, above the 1080p limit set in Settings` (the release's resolution, then `prefs.max_resolution.height()`).
- Its button: `Pick anyway`, in the actions row, not filled, with the fields "Pick this release" posts and `over=1`. Beside it: `DMM replaces it when a release within the limit turns up.`
- Above the list, when `asked_as` differs from the episode asked for: `The search knows this episode as S05E09.`
- On the title page and the copy page, once for a copy that lost its episodes: `None of the episodes in this copy is one TMDB lists, so the library does not show them. Correct it if you know which they are.` An admin gets the link to the copy page; a member sees nothing of it.

`POST …/pick` with `over=1` records `over_the_cap`, admin only; without it a release the cap drops is refused as today by the job.
A line the cap drops also gets "Never fetch this", as ranked lines do; other filtered lines stay without buttons.

- [ ] **Step 1: Write the failing page tests:** one per sentence above with its exact text, one per control that a member never sees, `a_camera_recording_has_no_pick_anyway`, `an_episode_numbered_alike_says_nothing_of_the_search`, `pick_anyway_records_that_it_goes_over_the_cap`, `a_copy_that_lost_its_episodes_is_listed_once`.
- [ ] **Step 2: Run** `cargo.sh test --lib ui::pages`. Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run again.** Expected: PASS.
- [ ] **Step 5: Extend the browser fixture and specs**: a release above the cap that is picked with the keyboard and with the script off, the sentence of rule 22, and the copy with no episode at a phone's width. Regenerate `docs/clickthrough.md` with the suite.
- [ ] **Step 6: Documents, gate, commit** `feat(ui): pick a release above the cap, and say how the search numbers an episode`.

### Task 10: the merge gate and the report (the controller)

- [ ] **Step 1:** Add an ignored, read-only test `cinemeta_live_money_heist` to `tests/integration_test.rs` (it needs `TMDB_API_KEY` only): the drawn translation maps `(5, 9)` to `(3, 9)` and 26 episodes in all. Run it alone, and commit it through the gate.
- [ ] **Step 2:** Run the whole-branch review (Opus, high) with this plan's Review focus, then one fix wave.
- [ ] **Step 3:** Run `gate.sh --whole` on the final tree. Expected: 0 failed, clean tree.
- [ ] **Step 4:** Ask the owner before stopping hydra for the live binaries; run them with `RD_API_TOKEN=` blank, check for a cleanup WARNING, and start hydra again.
- [ ] **Step 5:** Report: what was built, what ran and its results, the rulings made on the way, and the new `DESIGN.md` sentences. Merge, push and deploy each wait for the owner's word.
- [ ] **Step 6, after a deploy:** read the first tick's `dedup:` plan within five minutes, then the `renumber` line for Money Heist, and check that its slots are right and nothing was deleted.
