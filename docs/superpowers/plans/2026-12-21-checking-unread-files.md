# Checking the files nobody has read: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** DMM reads the sound and subtitle languages of every film and episode file it can parse, replaces the files with the wrong sound, says on a copy's page what each file holds, and lets an admin keep a copy anyway.

**Architecture:** A background job reads the start of 30 files every 15 minutes and stores what it finds under the torrent's hash and the file's path.
`languages.rs` judges those stored languages against the current settings each time they are used, and the judgement travels in `selection::Decided`, which the repoint, dedup, the prunes and the upgrade engine already read.
The daily upgrade pass does the replacing, at most 20 files or packs a pass.

**Tech stack:** Rust, tokio, redb through `Store`, serde_json, maud, Playwright in Docker for the browser suite. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`. Read it before any task; its rules are cited below as "rule N".

## Who builds what

The owner's rule of 13 December 2026: Opus for every subagent, never Fable. Every dispatch names its model and its effort.

| Work | Implementer | Task review |
|---|---|---|
| Tasks 1 to 8 | Opus, high | Opus, high |
| A fix round that only renames, reformats or moves text, and a run that only regenerates `docs/clickthrough.md` | Opus, low | Opus, low |
| The whole-branch review | | Opus, high |
| Task 9 | the controller, by hand | |

The tasks run one after another, since most of them share `selection.rs`, `tasks.rs` and `upgrade.rs`.
Nothing is merged before Task 8: with the ranking of Task 4 and no replacing, a wrong-sound copy would lose its slots and nothing would be fetched for it, and without Task 8 a dub added on purpose could not be protected.

## Global constraints

- Branch `languages`, worktree `.worktrees/lang`, its own `target/`. No push, no merge and no deploy without the owner's word.
- Test first: see each test fail before the code that passes it.
- The gate before every commit is `bash /home/ralph/dev/DebridMovieMapper/.superpowers/sdd/lane-tools/gate.sh` with no argument, from the worktree's root. The tree that passed is the tree that is committed. Only the controller runs the whole browser suite and the live binaries.
- No subagent runs a live test binary or `cargo run`, reads the debrid account, calls Torrentio, TMDB, Cinemeta or Jellyfin, or touches hydra. Tests use the mock provider, prober and scraper that the module's tests already use.
- The schema stays at version 10. New tables are created on open (`ensure_schema`), a stored struct gains a field only with `#[serde(default)]`, and no existing stored enum gains a variant.
- No `#[allow(...)]`, no new dependency, no new setting, no weakened assertion. An assertion that states a rule this plan changes is changed with the rule, and the task's report names it.
- The numbers are constants: 15 minutes, 30 files a run, 3 tries and then a day (`language_check.rs`); a day after a setting changes, 7 days between searches (`languages.rs`); 20 replacements a pass (`upgrade.rs`).
- Every destructive rule in CLAUDE.md's "Rules that hold across modules" holds: nothing adds a hash already in the account, every delete claims its release first, destructive passes wait for an idle library, and the upgrade engine adopts only `VerifyResult::Pass`.
- Checks of a release DMM is about to take keep their verdicts (rule 13): `probe::verify` does not change its answers.
- A log names a release by `short_hash` and carries no token and no CDN address.
- A page never says "torrent", "cached" or "download". It says "DMM", "the library", "the debrid service", "film". Each sentence added to `DESIGN.md` is marked "(added with the build of 21 December 2026; the owner has not read it on the pages)".
- Documents go in the same commit as the code: the module's page under `docs/modules/`, a row in `docs/architecture.md` for a new module, the `docs/design/` page that covers the behaviour, `README.md` for what a user sees, `CLAUDE.md` in a line for a new module, table, job or cross-module rule. British English, one sentence per line under `docs/`.
- UI work loads the antislop skills in "during" mode and reads `DESIGN.md` first. Browsers run in Docker only.
- A subagent dispatches no subagent, never uses `git stash`, never amends or pushes, edits hand-written files with Edit or Write only, and invokes the humanizer skill before it writes a document or a commit message. Its commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Decisions made while planning

The owner would notice decisions 1 to 5. The rest are the builder's.

1. For the day after a language setting changes, dedup removes nothing, no slot moves, and the upgrade pass stages nothing. Rule 14 asks only that nothing is replaced or deleted *for its languages*, but an ordinary upgrade or an ordinary duplicate removal made under a mistaken language could cost a copy too. A pick an admin makes that day still goes through, and the copy it replaces is left for dedup.
2. The limit of 20 a pass counts every replacement of an unchecked file, so it also covers the files in containers DMM cannot read (56 on hydra), which today have no limit.
3. A pack is not replaced for its sound while one of its files is still due a read and its newest reading is under a day old. The daily pass could otherwise land in the middle of reading a Russian season and replace it episode by episode, using up the day's 20, where one pack would do.
4. A release that passes with no stated language takes the slot of a copy whose wanted language is stated, as an upgrade does today, but that older copy is no longer deleted (rule 15). The library then holds both.
5. The two sentences on the Settings page that warn about language changes are rewritten in Task 7, because a change now also reaches the copies the library already has.
6. A `Track` gains `assumed: bool`, true only for an MKV track with no language element. `verify` ignores it.
7. A reading and a decision to keep each store the file's size, so an account move can rename them even when no record is left (`torrents::pair_with_listing`).
8. The week of rule 30 is a field of the reading, `searched_at`, since only a file with a reading can have the wrong sound.
9. Readings are never removed. A row is a few hundred bytes, and a release that comes back needs no new read.
10. A file whose tracks passed with the language stated is no dub, whatever its name says, so `copy_tags_wrong_audio` is not asked of it.
11. A corrupt file already in the library is stored as a reading with no tracks and counts as unchecked. A corrupt release being fetched is rejected, as today.
12. A pick's mark on a slot whose file has the wrong sound is dropped in `DecidedTables::read`, so every reader of the marks agrees (rule 22).

## Review focus

1. A film TMDB lists as silent (`xx`), or one whose languages TMDB does not know: none of its copies is ever said to have the wrong sound. (Task 1)
2. The language is set to French by mistake at noon and back to English in the evening: no copy, slot or stored reading has changed. (Task 4)
3. The debrid service lists a pack again under a new id, or the pack leaves the account, between the start of a run and the read of its file: the run goes on with the next file, and the file counts neither as read nor as wrong. (Task 3)
4. One file carries two episodes and has the wrong sound: each episode is replaced on its own, and the file's torrent goes only when both are served by checked copies. (Task 5)
5. A kept copy leaves the account and another copy of the film exists: the other copy is served and can be upgraded, and the kept one takes the film back if it returns. (Task 8)

## Fixture every task shares

`languages::fixtures` (test-only, made in Task 1) has `mkv(sound: &[&str], subtitles: &[&str]) -> Vec<Track>`, where `"?"` is a track with no stated language and `"eng*"` an assumed one, and `reading(sound, subtitles) -> Reading` with `at` 1.
Unless a test says otherwise the settings are sound `original`, subtitles `en`, and the title's languages are `en`.

### Task 1: what a reading means

**Files:**
- Create: `src/languages.rs`, `docs/modules/languages.md`
- Modify: `src/probe.rs`, `src/mapper.rs`, `tests/probe_integration_test.rs`, every test that builds a `Track`, `docs/modules/probe.md`, `docs/architecture.md`, `CLAUDE.md`

**Interfaces:**
- Produces (pure, no I/O):
```rust
// probe.rs: TrackKind and Track derive Serialize, Deserialize
pub struct Track { pub kind: TrackKind, pub language: Option<String>, #[serde(default)] pub assumed: bool }
/// The sound languages `req` takes; None when it asks for none (nothing known, or a silent title).
pub(crate) fn wanted_sound(req: &LangReq) -> Option<Vec<String>>;   // `verify` uses it too
// languages.rs
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Reading { pub at: u64, pub bytes: u64, pub tracks: Vec<Track>, #[serde(default)] pub searched_at: Option<u64> }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Standing {
    Passed { stated: bool },
    WrongSound,
    Unchecked(Why),
    /// Readable, and no reading yet (rule 16).
    Due,
    Kept,
    /// Nothing to judge it by: a container the probe cannot parse. Its stored `unverified` decides, as today.
    Unjudged,
}
pub enum Why { Subtitles, AssumedSound, Tracks, LanguageUnknown }
pub fn judge(tracks: &[Track], req: &LangReq, language_unknown: bool) -> Standing;
/// Whether a copy of standing `new` may make one of standing `old` redundant, quality aside.
pub fn may_replace(new: Standing, old: Standing) -> bool;
pub const SETTLE_SECS: u64 = 86_400;
pub const SEARCH_AGAIN_SECS: u64 = 7 * 86_400;
pub fn settling(changed_at: Option<u64>, now: u64) -> bool;
pub fn search_due(searched_at: Option<u64>, changed_at: Option<u64>, now: u64) -> bool;
```
`language_unknown` is what `AcquisitionEngine::audio_unchecked` answers today.
`may_replace` answers, in this order: a `new` of `WrongSound`, `Due` or `Kept` never; an `old` of `Kept` never; an `old` of `WrongSound` only for `Passed`; an `old` of `Passed { stated: true }` never for a `new` of `Passed { stated: false }`; anything else yes.
`search_due` is true with no search yet, once 7 days have gone, and once the settling day of a change made after the search, or less than a day before it, is over.

- [ ] **Step 1: Write the failing tests:**
  - `probe.rs`: `an_mkv_track_with_no_language_element_is_assumed_english` (`Some("eng")`, `assumed: true`); `an_mkv_track_tagged_eng_is_stated`; `an_mkv_track_tagged_und_is_neither`; `an_mp4_track_is_never_assumed`.
  - `judge`, one test a row:

    | Sound, subtitles | Standing |
    |---|---|
    | `rus`, `eng` | `WrongSound` |
    | `rus`, none | `WrongSound` |
    | `rus` `eng`, `eng` | `Passed { stated: true }` |
    | `rus` `?`, `eng` | `Passed { stated: false }` |
    | `eng*`, `eng` | `Passed { stated: false }` |
    | `eng`, `rus` | `Unchecked(Subtitles)` |
    | none, `eng` | `Unchecked(Tracks)` |
    | no tracks at all | `Unchecked(Tracks)` |
    | `eng*`, `eng`, title in Japanese | `Unchecked(AssumedSound)` |
    | `rus`, `eng`, `language_unknown` | `Unchecked(LanguageUnknown)` |

  - Review focus 1: `a_silent_title_never_has_the_wrong_sound`: languages `xx`, sound `rus`, subtitles `eng`, and again with no sound track: `Passed { stated: true }` both times.
  - `may_replace_table`: all 36 pairs of `Passed(true)`, `Passed(false)`, `WrongSound`, `Unchecked`, `Due`, `Kept` against the order above, and `Unjudged`, which counts as today (ruling H): it may make a `Passed` copy redundant, where an `Unchecked` one may not.
  - `the_day_after_a_change_is_settling`: true at 86,399 seconds, false at 86,400, false with no change.
  - `a_search_waits_a_week_or_for_a_changed_setting`.
  - `tests/probe_integration_test.rs`: the *Sintel* read also asserts that `judge` does not answer `Unchecked(Tracks)`. It is run in Task 9 only.
- [ ] **Step 2: Run them** with `bash …/lane-tools/cargo.sh test --lib languages` and `… probe`. Expected: they do not compile, then fail.
- [ ] **Step 3: Implement.** Existing `Track` literals gain `assumed: false`.
- [ ] **Step 4: Run them again.** Expected: PASS, and every existing `verify` test unchanged.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(languages): judge a file by the tracks it holds`.

### Task 2: storing readings, decisions to keep and the time of a change

**Files:**
- Modify: `src/store.rs`, `src/languages.rs`, `src/acquire.rs`, `src/app_state.rs`, `docs/modules/store.md`, `docs/modules/acquire.md`, `docs/architecture.md`, `docs/design/account-mirror.md` (the move), `CLAUDE.md`

**Interfaces:**
- Consumes: `Reading`, `Track`.
- Produces:
```rust
// languages.rs
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Keep { pub by: String, pub by_name: String, pub at: u64, pub bytes: u64, #[serde(default)] pub ended_for: Vec<String> } // slots
/// By lowercased hash, then path.
pub type Readings = HashMap<String, HashMap<String, Reading>>;
/// `None` is a row that does not decode: the file counts as kept.
pub type Keeps = HashMap<String, HashMap<String, Option<Keep>>>;
// store.rs: tables `file_languages` and `kept_files`, both keyed "{hash}|{path}"
pub async fn put_reading(&self, hash: String, path: String, bytes: u64, tracks: Vec<Track>, at: u64) -> Result<(), AppError>;
pub async fn all_readings(&self) -> Readings;                 // a failed read is logged and empty (rule 11)
pub async fn note_searched(&self, hash: String, path: String, at: u64) -> Result<(), AppError>; // only where a reading is
pub async fn keep_files(&self, hash: String, files: Vec<(String, Keep)>) -> Result<(), AppError>;
pub async fn stop_keeping(&self, hash: String, path: Option<String>) -> Result<bool, AppError>; // None: every file of it
pub async fn end_keep_for(&self, hash: String, path: String, slot: String) -> Result<(), AppError>;
pub async fn try_all_keeps(&self) -> Result<Keeps, AppError>;
pub async fn name_languages_as_listed(&self, hash: String, info: TorrentInfo) -> Result<(), AppError>;
pub async fn languages_changed_at(&self) -> Result<Option<u64>, AppError>;
```
`put_reading` keeps the `searched_at` of a row it replaces.
`AcquisitionEngine::verify_file` calls it whenever the probe answered `Ok(tracks)`, before it judges, so `observe`, the upgrade's staging and a pick all store what they read; a failed write is logged and changes no verdict.
`AppState::put_settings` stamps the time in the same place as the record when `prefs.audio` or `prefs.subtitle` names another language than the running configuration's (`probe::lang_eq`, so `en` and `eng` are one); the first settings of a database stamp nothing.
`name_languages_as_listed` renames the rows of both tables in one transaction with `pair_with_listing`, leaves a row the listing does not hold as it is, and is called at the three places in `acquire.rs` that call `name_files_as_listed`.

- [ ] **Step 1: Write the failing tests:**
  - `a_reading_comes_back_under_its_hash_in_any_case_and_its_path`; `a_reading_that_does_not_decode_is_no_reading_and_is_written_over`; `reading_a_file_again_keeps_when_it_was_searched_for`.
  - `a_kept_row_that_does_not_decode_still_keeps_its_file`; `stop_keeping_with_no_path_ends_every_file_of_the_copy`; `ending_a_keep_for_its_only_slot_keeps_the_row_and_names_the_slot`.
  - `a_move_renames_readings_and_kept_files_by_name_and_size`: `Show/E01.mkv` of 100 bytes listed as `Show.S01/E01.mkv` of 100; and with no record left for the hash.
  - `a_fetch_check_stores_what_it_read`: `observe` verifies a release and `all_readings` has its file; the same for a staged upgrade that is then rejected as `BadAudio`; none for `ProbeError::Transient`.
  - `changing_a_language_notes_when`: `en` to `fr` stamps, `en` to `eng` does not, changing the resolution does not, and the first save of a new database does not.
  - `opening_a_v10_database_adds_the_two_tables`.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them again.** Expected: PASS.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(languages): keep what each check read`.

### Task 3: the reading job

**Files:**
- Create: `src/language_check.rs`, `docs/modules/language_check.md`
- Modify: `src/acquire.rs`, `src/upgrade.rs` (visibility of `LanguageBackfill`), `src/scheduler.rs`, `src/mapper.rs`, `docs/modules/scheduler.md`, `docs/architecture.md`, `docs/design/account-mirror.md`, `README.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: Task 2's store calls, `judge`.
- Produces:
```rust
// acquire.rs
pub(crate) enum TrackRead { Read(Vec<Track>), NoAnswer, Busy }     // Read(vec![]) for a file that cannot be parsed
impl AcquisitionEngine { pub(crate) async fn read_tracks(&self, locator: &FileLocator) -> TrackRead; } // stores what it read
// language_check.rs
pub const RUN_EVERY: Duration = Duration::from_secs(900);
pub const FILES_PER_RUN: usize = 30;
#[derive(Default)] pub struct Tries { /* per (hash, path): count, last try; in memory */ }
pub(crate) struct DueFile { pub hash: String, pub path: String, pub bytes: u64, pub kind: MediaKind, pub tmdb_id: u64 }
/// Rules 1 to 3, 5 and 6, in the order to read them. Pure.
pub(crate) fn due_files(records: &[(String, TorrentRecord)], readings: &Readings, serving: &HashMap<String, &TorrentInfo>,
    leaving: &HashSet<TitleKey>, unreadable_corrections: &HashSet<String>, tries: &Tries, now: u64) -> Vec<DueFile>;
pub async fn run_once(app: &AppState, tries: &Tries) -> usize;   // files read
```
`read_tracks` answers `Busy` for `AppError::RateLimited` and an HTTP 429, and `NoAnswer` for any other failed resolve and for `ProbeError::Transient`, after invalidating the address as `verify_file` does.
`Corrupt`, `Unsupported` and `TracksNotFound` are `Read(vec![])` (decision 11).
`serving` comes from `tasks::serving_torrents`, which already leaves out hidden and unfinished torrents.
A run works out what is due from the records first and asks for the provider's listing only when something is.
The order of the checks in `run_once` is that of `account_move::run_once`: `run_gate`, setup, `ready_to_run`, records, lists, corrections, listing, `listing_is_suspect`.

- [ ] **Step 1: Write the failing tests:**
  - `due_files`: `a_mirrored_mkv_is_due_and_a_fetched_single_is_not`; `every_file_of_a_fetched_pack_but_the_one_checked_is_due`; `an_avi_a_file_placed_on_nothing_and_a_pending_copy_are_not_due`; `a_leaving_title_a_hidden_copy_and_unreadable_corrections_are_passed_over`; `hand_added_files_come_first_then_the_newest_torrent`; `a_file_that_gave_no_answer_comes_after_those_not_tried_and_after_three_tries_waits_a_day`; `a_file_a_correction_places_becomes_due`.
  - `run_once`: `a_run_reads_thirty_files_one_after_another` (40 due: 30 readings, never two probes at once); `a_busy_service_ends_the_run`; `a_run_waits_for_setup_and_a_suspect_listing` (no probe); `a_waiting_move_ends_the_run_at_the_next_file`; `a_title_whose_languages_tmdb_cannot_give_waits` while another title's files are read; `a_read_does_not_count_as_playback`; `nothing_due_asks_the_provider_nothing`.
  - Review focus 3: `a_torrent_that_left_or_changed_its_id_does_not_stop_the_run`: the first file's resolve answers `Unavailable`; the second is read, and the first has no reading and one try.
  - `the_run_says_what_it_read`: `read 30 file(s): 4 with the wrong sound, 2 without the wanted subtitles; 322 still due`; no line when nothing was read.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement**, with the job in `scheduler::run` on `periodic_or_nudged`, as the account move's, and `Tries` in an `Arc` outside the closure.
- [ ] **Step 4: Run them again.** Expected: PASS.
- [ ] **Step 5: Write the documents** (`account-mirror.md`: an MKV or MP4 is assumed fine only until it is read), **run the gate, commit** `feat(languages): read the tracks of files nobody has read`.

### Task 4: a copy with the wrong sound ranks last

**Files:**
- Modify: `src/languages.rs`, `src/selection.rs`, `src/tasks.rs`, `src/acquire.rs` (`observe`'s pack gate), `src/upgrade.rs` (`prunable_after_swap`, `kept_after_swap`, `decided`), `docs/modules/{languages,selection,tasks,acquire,upgrade}.md`, `docs/design/acquisition.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: `Standing`, `may_replace`, `Readings`, `Keeps`, `settling`.
- Produces:
```rust
// languages.rs
#[derive(Clone, Default)] pub(crate) struct Judged { /* by (hash, path) */ }
impl Judged {
    pub(crate) fn of(records: &[(String, TorrentRecord)], readings: &Readings, keeps: &Keeps, prefs: &QualityPrefs) -> Judged;
    /// A kept file whose keep has ended for `slot` is judged as any other. A file it does not know is `Unjudged`.
    pub(crate) fn standing(&self, hash: &str, path: &str, slot: &str) -> Standing;
    /// `rec` with each file's `quality.unverified` as judged: false when it passed, true when it is unchecked. Never written back.
    pub(crate) fn as_judged(&self, hash: &str, rec: &TorrentRecord) -> TorrentRecord;
}
// selection.rs: Decided gains `judged: &Judged`, DecidedTables gains `judged: Judged, settling: bool`
pub(crate) async fn read(store: &Store, records: &[(String, TorrentRecord)], prefs: &QualityPrefs, now: u64) -> Result<DecidedTables, AppError>;
pub(crate) fn plan_missing_film_slots(records, selection, present, prefs, decided) -> Vec<SlotCreation>; // rule 23
// upgrade.rs: prunable_after_swap gains `staged: Option<&str>`, None before staging
```
`Judged::of` judges a file against the languages of the title it is placed on, taking them from any copy of the title that has them (`title_language_requests`).
With no reading: `Due` when rule 1 makes it due; `Passed { stated: true }` for a fetched torrent with one MKV or MP4 copy not marked unverified (rule 18); else `Unjudged`.
`DecidedTables::read` fails when the keeps or the time of the change cannot be read, so its callers move and delete nothing, as they do today for the turned-away releases.

How each reader uses it, with the order of rule 17 (kept, ordinary, wrong sound, turned away):
- `plan_selection_repoints`: a kept file takes its slot from anything and leaves it for nothing. A slot serving a wrong-sound file moves to the best other candidate whatever its rank, as `cur_refused` does. A wrong-sound file is a candidate only for a slot a turned-away copy serves. A `Due` file takes no slot from a `Passed` one. The executor moves nothing while `settling`; it still creates missing slots.
- `plan_missing_film_slots`: a film with no slot, whose copy with the most bytes has the wrong sound and which has a copy that does not, gets a slot on the best of those by `served_rank`, score, smallest hash.
- `plan_missing_episode_slots`: a wrong-sound file gets the slot only when no other supplier qualifies.
- `WeighedCopy` gains `standing`, and `serves_at_least_as_well_as` first asks `may_replace(self, mine)`. When `mine` has the wrong sound the rank and the dub are not compared. A kept copy counts as `picked` for its own torrent, which is then never removed. The dedup executor removes nothing while `settling`.
- `observe`'s pack gate asks the same before `takes_slot_from`: a wrong-sound holder gives way, a `Due` pack file does not displace a `Passed` holder.
- `prunable_after_swap` keeps a replaced torrent when one of its copies of the swapped title is kept, or is one that no present `Verified` copy outside `replaced` (the staged one included) `may_replace`, or while `settling`. Before staging, only the kept test applies. This one place covers the film swap, the pack prune, the pack correction and consolidation.

- [ ] **Step 1: Write the failing tests.** For the repoint, dedup, `observe`'s gate and `prunable_after_swap`, where it applies:
  - `a_1080p_russian_copy_gives_its_slot_to_a_720p_english_one`; `an_unchecked_copy_takes_the_slot_of_a_wrong_sound_one_and_does_not_delete_it`; `only_a_wrong_sound_and_a_turned_away_copy_the_wrong_sound_one_serves`.
  - `a_wrong_sound_copy_goes_once_a_checked_copy_is_there`; `a_wrong_sound_copy_alone_stays`; `a_pack_with_one_wrong_file_stays_while_it_alone_holds_another_episode`.
  - `an_unread_1080p_pack_deletes_no_checked_720p_copy_and_takes_no_slot_from_it`, then with its reading passed it does both.
  - `an_avi_deletes_what_it_deletes_today`.
  - `a_copy_that_passes_with_no_stated_language_deletes_no_copy_that_states_it`; `two_unread_copies_delete_neither`.
  - `tracks_that_state_the_language_outweigh_a_name_that_says_rus`.
  - `a_film_with_no_slot_gets_one_when_its_largest_copy_has_the_wrong_sound`; `…_and_none_when_the_largest_is_fine`.
  - `a_pick_does_not_hold_a_slot_with_the_wrong_sound`.
  - `a_kept_file_takes_its_slot_back_and_its_torrent_is_never_removed_nor_makes_another_redundant`.
  - `keeps_that_cannot_be_read_move_and_delete_nothing`; `readings_that_cannot_be_read_leave_a_hand_added_file_due`.
  - Rule 19: `a_film_owned_only_with_the_wrong_sound_is_not_fetched_as_missing`, for the reconcile planner and the episode monitor.
  - Review focus 2: `a_language_changed_and_put_back_within_the_day_changes_nothing`: English 720p and Russian 1080p copies of one film; the setting goes to `ru`; at +6 hours the repoint moves nothing, dedup plans nothing and a swap prunes nothing; the setting goes back; two days on, the English copy has its slot and the readings are byte for byte as they were.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.** Read the records before `DecidedTables::read` at each of its four callers.
- [ ] **Step 4: Run them again**, then the whole of `selection`, `tasks`, `acquire` and `upgrade`. Expected: PASS. Dedup tests with mirrored copies now need a passed reading in their setup; the report lists each.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(languages): rank a copy with the wrong sound last`.

### Task 5: replacing films and single episodes

**Files:**
- Modify: `src/upgrade.rs`, `docs/modules/upgrade.md`, `docs/design/acquisition.md`, `README.md`

**Interfaces:**
- Consumes: `Decided.judged`, `Store::note_searched`, `search_due`.
- Produces:
```rust
const LANGUAGE_SWAPS_PER_PASS: usize = 20;
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)] enum Attention { WrongSound, Unchecked, None }   // visiting order
fn upgrade_batch<T>(queue: Vec<(u64, Attention, T)>, budget: Option<usize>) -> Vec<T>;
impl UpgradePass<'_> {
    fn language_swaps_left(&self) -> bool;
    fn count_language_swap(&self);          // at the adoption, never at the staging
}
/// Rule 24's last sentence: whether `cand` keeps the source tier of a file unchecked only for its languages.
fn keeps_the_tier(cand: &ReleaseInfo, current: &QualitySummary, standing: Standing) -> bool;
```
The pass reads each copy through `Judged::as_judged` (`title_copy`, `copy_in`, `episode_quality`, `slot_copy`), so an unchecked file falls under today's unverified rule with no further change.

What changes on each path:
- The pass ends before its listing while `settling`, and `decided_since_the_pass_read` also defers a swap when a file it replaces was kept, or a language setting changed, since the pass read them.
- Films (`try_upgrade_movie`): a wrong-sound copy sets no bar and no `within_ceiling_floor`, is not one `served_slot_is_retained_over_ceiling` protects, and is always in `supersede_hashes`. When every copy that is not turned away has the wrong sound, the bar is `QualitySummary::unknown()`. A film whose slot a kept file holds is left alone.
- Phase (a), singletons: a wrong-sound singleton sets no bar, as a turned-away one, but with no other copy serving the episode the bar is unknown, where a turned-away one is skipped.
- Phase (a2), packs: the files with the wrong sound come first, each searched for, outside the sample shortcut and the cap checks, with an unknown bar. Then the rest as today. A file that is wrong or `Unchecked(Subtitles | AssumedSound)`, whose episode has no slot, or a slot naming a copy that is not present, counts as served by the pack when no other present copy holds the episode (rule 27); the pack's other files without a slot stay out.
- Every search for a wrong-sound file asks `search_due` first and calls `note_searched` when it ends with nothing adopted, except when it was deferred or the provider was busy.
- A target that is wrong, unchecked or marked unverified is skipped once 20 are done, before its search; other targets go on.

- [ ] **Step 1: Write the failing tests:**
  - `a_russian_1080p_film_is_replaced_by_an_english_720p_release`; `…_by_the_best_ready_release_within_the_cap` with 720p and 1080p on offer; `a_wrong_sound_film_with_nothing_on_offer_stays`.
  - `a_wrong_sound_copy_above_the_cap_is_replaced_with_downgrades_off`, for a film and for a file of a pack.
  - `a_film_without_its_subtitles_is_not_replaced_by_a_lower_tier_or_resolution`: WEB over BluRay at 1080p with a higher score is refused, BluRay is taken.
  - `a_failing_file_of_a_mirrored_pack_with_no_slot_is_replaced_and_the_slot_names_the_new_copy`, with the pack and its other nine episodes untouched and no slot made for them; `a_passing_file_of_such_a_pack_is_searched_for_never`.
  - `each_wrong_file_of_a_pack_is_searched_for_when_the_first_finds_nothing`.
  - `a_search_that_found_nothing_is_not_repeated_for_a_week`; `…_unless_the_language_changed`; `a_deferred_search_is_tried_again_the_next_day`.
  - `the_twenty_first_replacement_waits_and_an_ordinary_upgrade_after_it_goes_on`; `a_staged_release_that_fails_does_not_count`.
  - `titles_with_the_wrong_sound_are_visited_first`, with and without a budget.
  - `a_kept_film_and_a_kept_episode_are_not_upgraded`; `a_pass_in_the_day_after_a_change_searches_for_nothing`; `a_file_kept_while_the_pass_ran_is_not_replaced`.
  - `a_wrong_file_being_played_is_left_for_the_next_pass`; `a_title_nobody_lists_that_only_came_along_is_not_replaced`; `a_mirrored_torrent_with_an_unplaced_file_loses_the_slot_and_stays`.
  - Review focus 4: `a_file_with_two_episodes_goes_only_when_both_are_replaced`: `S01E01E02` in Russian; after a release for E01 the torrent stays and serves E02; after one for E02 it goes.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them again**, then `cargo.sh test --lib upgrade`. Expected: PASS.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(languages): replace films and episodes with the wrong sound`.

### Task 6: replacing and merging packs

**Files:**
- Modify: `src/upgrade.rs`, `docs/modules/upgrade.md`, `docs/design/acquisition.md`, `CLAUDE.md`

**Interfaces:**
- Consumes: Task 5's bar, limit and waits.
- Produces:
```rust
/// Rule 28: `check_staged` for the first of `files`, then the staging probe for each other file the
/// swap would put in a slot, by its stored reading when it has one. Any failure discards the pack.
async fn check_staged_pack(app: &UpgradePass<'_>, staged: StagedCandidate<'_>, files: &[((u32, u32), String)],
    tmdb_id: u64, base: &AcquireRequest) -> Result<(), StagedReject>;
/// Rule 26, before phase (a): the packs all of whose copies have the wrong sound.
async fn replace_wrong_sound_packs(app, tmdb_id, owned, exclude_hashes, imdb_id, idle_window, adopted) -> PackCorrection;
```
A file that fails for its sound or subtitles deletes and blacklists the pack, one that cannot be parsed deletes it only, and one that gives no answer defers it.
`correct_over_ceiling_packs` and consolidation call `check_staged_pack` in place of `check_staged`.
Share the body of `correct_over_ceiling_packs` with `replace_wrong_sound_packs`: the second has an unknown bar, no `ALLOW_RESOLUTION_DOWNGRADE` gate, and takes only a pack of one season, `Verified`, prunable (`prunable_after_swap`, `Asked::BeforeStaging`), whose every episode it still serves (by its slot, or with no slot as in rule 27), whose files are all `WrongSound`, and one of which is `search_due`.
A pack it does not replace goes on to phase (a2) in the same visit, which notes the searches.
A pack with a file still `Due` and a newest reading under a day old is left alone by both (decision 3).
Consolidation keeps out a season's kept episodes: they neither count in the comparison nor give up their slots, and a kept torrent is not among those replaced.
A wrong-sound copy sets no bar in `season_owned_quality`.
A consolidation that replaces a wrong or unchecked file counts as one of the 20, and is skipped once they are used up.

- [ ] **Step 1: Write the failing tests:**
  - `a_russian_season_is_replaced_by_one_english_pack`: one adoption, ten slots, the old pack gone, one of the 20 used; `…_at_a_lower_resolution_and_with_downgrades_off`.
  - `with_no_pack_ready_its_episodes_are_replaced_one_at_a_time`; `a_pack_with_one_good_file_goes_one_at_a_time`; `a_pack_half_replaced_is_not_searched_for_as_a_pack`.
  - `a_pack_of_two_seasons_and_one_that_cannot_be_deleted_never_stage_a_pack`.
  - `a_pack_half_read_waits_a_day_for_the_rest`.
  - `a_pack_with_one_russian_file_is_not_taken`, for consolidation, for rule 26 and for a pack above the cap: deleted, blacklisted, the old copies untouched.
  - `a_pack_with_one_file_that_cannot_be_parsed_is_deleted_and_not_blacklisted`; `a_read_with_no_answer_defers_the_pack_and_the_next_visit_reads_only_what_is_missing`.
  - `a_pack_split_for_its_sound_is_not_folded_back`: two passes after the split change nothing.
  - `consolidation_leaves_a_kept_episode_alone`.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run them again**, then `cargo.sh test --lib upgrade`. Expected: PASS.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(languages): read every file of a pack before taking it`.

### Task 7: what a copy's page says

**Files:**
- Modify: `src/ui/pages/copy.rs`, `src/ui/pages/releases.rs` (share `language_name`), `src/ui/pages/settings.rs`, the browser fixture's copies, `ui-tests/lib/pages.js`, `DESIGN.md`, `README.md`, `docs/modules/ui.md`, `docs/clickthrough.md` (generated)

**Interfaces:**
- Consumes: `Judged::standing`, `Store::all_readings`, `Config::upgrade.enabled()`.
- Produces:
```rust
// copy.rs
/// "Sound: English, Russian. Subtitles: English." Each language once, in the order of the tracks.
fn languages_line(reading: &Reading) -> String;
fn standing_line(standing: Standing, engine_on: bool) -> Option<&'static str>;
```
A track whose language is assumed or missing is "not stated", a file with no subtitle track says "No subtitles.", one with no sound track "No sound.", and a reading with no tracks at all "DMM could not read its languages."
A code with no English name in `language_name` is shown as the code, in capitals.
A `Due` file says "DMM has not checked its languages yet.", and a file DMM never reads says nothing.
The two failing sentences are rule 40's, word for word; with the engine off, each stops after its first sentence.

The Settings sentences become:
- Sound: "A change also applies to the copies the library already has, a day after you make it. Until then no copy is replaced or removed as a duplicate, so you can put it back. After that, the upgrade engine replaces the copies whose sound is not in the new language, at most 20 a run. Each copy still being checked is checked against the new language at once, and one that fails is deleted."
- Subtitles: "A change also applies to the copies the library already has, a day after you make it. Until then no copy is replaced or removed as a duplicate, so you can put it back. After that, the upgrade engine replaces the copies without subtitles in the new language when it finds one with the same picture or better, at most 20 a run. Each copy still being checked is checked against the new language at once, and one that fails is deleted."

- [ ] **Step 1: Write the failing tests:** `the_line_names_each_language_once`, `an_assumed_language_is_not_stated`, `a_file_with_no_subtitles_says_so`, `a_code_without_a_name_is_shown_in_capitals`, `each_standing_has_its_sentence`, `with_the_engine_off_nothing_is_promised`, `a_file_placed_on_nothing_has_no_line`, `readings_that_cannot_be_read_leave_the_page_whole`, and in `settings.rs` that both fields carry their new sentence.
  In the browser fixture, the pack copy gains one file of each kind: passed, wrong sound, without its subtitles, not checked yet.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement**, with the antislop skills loaded, and the sentence under each file's "Shown as" line in the page's existing styles.
- [ ] **Step 4: Run them again.** Expected: PASS.
- [ ] **Step 5: Write the documents, run the gate** (it picks the browser tests), **commit** `feat(ui): say which languages a copy's files have`.

### Task 8: keeping a copy anyway

**Files:**
- Modify: `src/ui/pages/copy.rs`, the router under `src/ui/`, `src/languages.rs`, `src/picking.rs`, `src/upgrade.rs` (`swap_in_pick`), `ui-tests/lib/pages.js`, a spec under `ui-tests/specs/`, `DESIGN.md`, `README.md`, `docs/modules/{ui,languages,picking}.md`, `docs/design/acquisition.md`, `docs/clickthrough.md` (generated)

**Interfaces:**
- Consumes: `Store::{keep_files, stop_keeping, end_keep_for, try_all_keeps}`, `Standing`.
- Produces: `copy_path(hash)` followed by `/keep` and `/unkeep`, GET for the confirming screen and POST to do it, admin only, each with `?file=N` for one file and without it for every failing file, or every kept one, of the copy; and
```rust
// languages.rs
/// Keep `paths` of the copy `hash`, and give each the slots of its film or episodes (rule 34).
pub(crate) async fn keep(app: &AppState, hash: &str, paths: &[String], by: &User, now: u64) -> Result<(), AppError>;
```
`keep` writes the rows before the slots, so a failure between the two is put right by the next repoint.
It takes no slot whose copy it cannot serve from: the record must be `Verified` and its torrent listed.
`swap_in_pick` calls `end_keep_for` for each slot it writes, for a kept file of another copy placed on that slot.
"Mark as bad" on the copy ends every keep of it, and on an episode that file's.
A POST for a file that no longer fails, or is no longer there, changes nothing and answers with the copy's page and "Nothing was changed: the file is no longer one DMM would replace."

The words:

| Where | Text |
|---|---|
| Links | "Keep this file anyway", "Keep this copy anyway" (only with two failing files or more), "Stop keeping it" |
| Heading and button | the link's words; "Keep it", which says "Keeping…"; "Stop keeping it", which says "Stopping…"; "Back to the copy" |
| What keeping does | "DMM no longer judges it by its languages, and no upgrade replaces it." "The library plays it for S02E03, in place of the copy it plays now." (only then) "It still goes when nobody lists Skyfall (2012)." |
| What stopping does | "DMM judges it by its languages again, and replaces it when it finds a better release." |
| Afterwards | "Kept." and "No longer kept." |
| On the file | rule 40's two "Kept by Alex on 3 Dec, …" sentences |

- [ ] **Step 1: Write the failing tests:**
  - `keeping_a_file_stores_who_and_when_and_takes_its_slot`; `keeping_the_copy_keeps_only_its_failing_files`; `a_file_that_passes_or_is_due_offers_nothing`; `a_member_is_given_neither_screen`; `the_screen_names_the_slot_only_when_another_copy_holds_it`.
  - `stopping_judges_it_by_its_stored_languages_with_no_new_read`.
  - `picking_another_release_ends_it_for_that_episode_only`, with a file of two episodes; `marking_the_copy_or_the_file_as_bad_ends_it`.
  - `a_kept_copy_leaves_with_its_title`; `a_kept_copy_removed_and_added_back_is_still_kept`.
  - Review focus 5: `a_kept_copy_that_left_the_account_holds_nothing_until_it_returns`.
  - In the browser: the confirming screens join `pages.js`, and one test keeps a file and stops keeping it.
- [ ] **Step 2: Run them.** Expected: FAIL.
- [ ] **Step 3: Implement** on `steps::{Confirm, Steps, Words}`, as "Mark as bad" and the undo of a correction do.
- [ ] **Step 4: Run them again.** Expected: PASS.
- [ ] **Step 5: Write the documents, run the gate, commit** `feat(ui): keep a copy that fails its language check`.

### Task 9: the merge gate and hydra, by the controller

- [ ] **Step 1:** The whole-branch review (Opus, high) and its one round of fixes.
- [ ] **Step 2:** `gate.sh --whole` on the final tree. The four live binaries run with hydra stopped, which needs the owner's word first.
- [ ] **Step 3:** Bring `docs/superpowers/specs/2026-11-28-watchlists-web-ui-design.md`'s "Stages" section and `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md` up to date with what was built.
- [ ] **Step 4:** Report to the owner, with the sentences they have not read, and ask before the merge, the push and the deploy, each on its own word.
- [ ] **Step 5:** After a deploy, read the first tick's `dedup:` plan within five minutes, then the job's first lines. Tell the owner how many hand-added files have the wrong sound once those are read, about 3 hours on, and check the first upgrade pass that follows: at most 20 replacements, and no copy deleted without a checked one in its place.
