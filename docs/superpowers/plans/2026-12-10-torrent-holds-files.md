# A torrent holds files: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the torrent the stored record, with each of its video files placed on a film, on episodes or on nothing, and state removal, dedup, fetching, upgrades, the account move and the pages on that model.

**Architecture:** One `TorrentRecord` per hash, in a new `torrents` table, takes the place of `owned_hashes`, `authoritative_ids` and the identification kept in `matches`. Schema 10 is reached by one step that converts everything in the transaction that stamps the version, after saving a copy of the old file. "The copies of a title" is a view worked out from the records. The build goes module by module: the store keeps today's per-title calls as a thin layer over the new table until each module reads the records itself, and each special case of "one torrent is one title's copy" goes in the task that moves its module.

**Tech stack:** Rust 1.100, tokio, redb 3.1.3 through `Store`, serde_json, maud. No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`. Read it before any task; its numbered rules are cited below as "rule N".

**Research the plan rests on** (git-ignored, in `.superpowers/recon/2026-12-08-stage-2/`): `1-data-model.md` (every table, the schema ladder, the owned record, provenance, the Trakt leftovers), `2-torrent-title-assumption.md` (every place that assumes one torrent is one title's copy, with its tests and documents) and `4-hydra-shape.txt` (what the owner's database holds). Line numbers there and here are those of commit `2bfb60e`; find the code by name when a line has moved.

## Who builds what

The owner's rule: Sonnet for mechanical work, Opus for work that needs judgement, never Fable. Every dispatch names its model.

| Tasks | Implementer | Task review |
|---|---|---|
| 3, 20 | Sonnet | Opus |
| 1, 2, 4 to 19 | Opus | Opus |
| A fix round that only renames, reformats or moves text | Sonnet | Sonnet |
| The whole-branch review at the end | | Opus |
| 21 | the controller, by hand | |

## Global constraints

- Branch `torrent-holds-files`, in a worktree of its own from `v2`, with its own `target/` (never a shared `CARGO_TARGET_DIR`). No push. hydra gets nothing until the owner says so.
- Test first: see each test fail before the code that passes it.
- The gate before every commit: `cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings`, then with `export RD_API_TOKEN=` the unit suite (`cargo test --locked`), then the browser suite (`cargo test --lib ui::browser -- --ignored --show-output`, which needs only Docker). `cargo audit --deny warnings` when `Cargo.lock` changes, which this plan gives no reason for.
- No subagent runs a live test binary (`lifecycle_test`, `probe_integration_test`, `repair_integration_test`, `integration_test`), runs `cargo run`, or touches hydra. The controller runs the live binaries, only while hydra's stack is stopped, after Task 15 and in Task 21.
- All database access goes through `Store`. A stored struct gains a field only with `#[serde(default)]`.
- No `#[allow(...)]`. No new dependency. No edit to `about.toml`.
- No existing assertion is weakened. A test of a special case this plan removes is deleted or rewritten as a test of the rule that replaces it, and the task's report lists each such test with that rule's number.
- Logs, pages, errors and `Debug` output never carry a token, a token-bearing address or a CDN address. The step logs a row it skips by its key only.
- Page wording follows `DESIGN.md`: DMM acts, "the library", "the debrid service", "film". A page never says "torrent", "cached", "the provider", "movie" or "download". A torrent that holds more than one title is "a set".
- Documents in the same commit as the code: the module's page under `docs/modules/`, the `docs/design/` page that covers the behaviour, `README.md` for what a user can see, and `CLAUDE.md` only for a new module, table or cross-cutting rule. British English, one sentence per line under `docs/`.
- A subagent dispatches no subagent, never uses `git stash`, never amends, never pushes, edits hand-written files with Edit or Write only, and invokes the humanizer skill itself before it writes a document or a commit message.
- A commit a subagent makes ends with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` (or `Claude Sonnet 5.5`) and `Claude-Session: https://claude.ai/code/session_017cpGXzKFwd4F3dbBBcBWkB`.

## How the build stays whole

Tasks 1 to 3 clear away what the step would otherwise have to carry: the `Manual` cases, the Trakt code and provenance. Tasks 4 to 6 add the record, the step and the store's calls. From Task 6 on, the only stored record is the `TorrentRecord`.

`OwnedRecord` stays, as the view of one torrent as one title's copy (rule 5), with today's six fields and `origin` in place of `provenance`. `Store::all_owned` returns one `(hash, OwnedRecord)` for each title a counting record holds, so a torrent of several titles appears once per title. `put_owned`, `put_owned_if_absent`, `get_owned`, `mark_verified_if_present` and the other per-title calls keep working over the new table, and a record written through them holds one title with its files unread. A module that has not moved yet therefore behaves as it does today for a torrent that holds one title, and keeps its own special cases for the others. Each of Tasks 9 to 19 moves one module's production code onto the records and removes that module's special cases. Task 20 removes what is left of the layer and renames the view `TitleCopy`.

Between Task 9, which starts recording several titles per torrent, and the task that moves a module, that module is wrong for such a torrent. This is why hydra gets the build only when the part is whole.

## Decisions the spec left to the builder

1. The record is `TorrentRecord`, a file's is `FileRecord` with a `Placement`, and how it arrived is `Origin`. A title's IMDB id and languages stay on the torrent's record, per held title (`HeldTitle`), because the title cache can be empty and the engines need them.
2. A torrent that counts for nothing (rule 7) has a record with `shown_only` set. The views leave such a record out, and the tree shows it.
3. The step runs inside the write transaction that stamps version 10, so a crash leaves version 9. The saved copy is `<DB_PATH>.v<N>`, where N is the version the file held (`metadata.db.v9` for the owner).
4. Rule 35 reads a search result through `release::search_result_shows_a_set`, and otherwise the file list once the add returns it. The engine remembers the hashes it found to be sets in memory (`known_sets`) for the life of the process.
5. In a torrent a move brought over, `observe` checks the largest placed copy of the first title on a list that the torrent holds.
6. Rule 38 fetches the title the torrent was fetched for at once, as today, and wakes the reconcile job for the others.
7. The order of the modules is the order of the tasks.
8. The pages keep their layout. The new text takes the place of the lines it replaces.

The plan adds five rulings of its own:

9. A torrent DMM removed that the listing still shows for a moment is never placed afresh. It is shown only while the scan still remembers its placements.
10. A set is "a set of N films" when every title in it is a film, and "a set of N titles" otherwise. N counts every title the torrent holds.
11. A version 9 row that does not decode is not carried over. Version 9 could not read it either.
12. A setup draft stored at the Trakt step reads as the Library step.
13. A fetched torrent whose files the scan has not placed yet is settled by `observe` with its files still unread, and the scan places them on its next tick.

Further rulings were made while the plan was built:

14. A record keeps in `fetched_for` the season and episode its stored request named, whatever its origin. `TorrentRecord::single_title` and `schema_v10::convert_owned` fill it when the origin is `Fetched`, and also whenever the request names a season or an episode; today only an account move writes such a request for a torrent added directly. Whether DMM fetched a torrent is read from `origin` alone, never from `fetched_for` being set.
15. A show with no file placed on its episodes has the quality of the largest file placed beside it (rule 42). `quality_of` falls back to that file, and placing gives the files beside a show a quality when the torrent places none on an episode of it.
16. The step (Task 6) does not carry every stored identification that has no owned record. It leaves out one whose torrent lists no emittable video, one whose hash has a removal mark, and one whose hash has an open staging intent: these are the mirror's refusals that rule 7 keeps, and such a torrent gets its record, or none, from the scan and the staging sweep as today. One that is carried and has a TMDB id is `shown_only`, as Task 5 builds it; the scan makes it count when its hash is not blacklisted (Task 9, step 6), and that is when its titles go on a list, as the mirror's adoption did.
17. A torrent is split into several titles only when its names tell at least two titles apart for certain (rule 10). A file's key is its cleaned title, cut at an episode code, with its year; for a file with an episode code the year counts only where it stands before the code. A file whose name gives neither a year nor an episode code is weak. The files that are not weak are grouped by key. When they make no group or one, the whole torrent is one group, the weak files with it, and it is identified exactly as today, by `identify_torrent` itself: a film with its extras, a pack with an uncoded special, an anime batch, a pack named by episode titles, a disc of streams and a set of undated films are all read as today reads them. When they make two groups or more, each group is searched by its key's name and never by the torrent's; a weak file of at least `acquire::FEATURE_MIN_BYTES` is a group of its own, searched by its own name only, the same name once; a smaller weak file is placed on nothing without a search. No number is cut out of a title, and no folder's name stands in for a file's name beyond what `identification_name` does today. In the group that holds the file a fetch checked, that file is the film's copy (rule 13).
18. `place_torrent` takes the record's whole `Placed` as `known` (`known: &Placed`) and returns a whole `Placed`: every file with its placement, and every title a returned file is placed on or beside, a known title keeping its stored name. A known file stays while its path is in the listing, whether or not the service can serve it at that moment, and it goes only when the listing has files and no longer names it. A new file of a film the torrent already holds a copy of sits beside the film.
19. The step always saves the file it is about to convert. A copy that already exists is kept; when the file's tables and rows differ from the newest copy, the file is saved too, under the next free name (`<DB_PATH>.v<N>.1`, then `.2`). The two are compared by what they hold and not byte for byte, because the database rewrites its file's header each time it is opened. The copy with the highest number is the newest, and the README says so.
20. A failure inside the step fails the start and leaves the file at the version it held. It is never taken for a damaged file: the path that moves a damaged database aside and starts an empty one does not run for an error of the step.
21. A title that is on no list and has no leaving time waits for the designated user when a counting torrent holds it as a torrent added directly (rule 26), and also when a counting torrent DMM fetched holds it as the title it was fetched for. Only a title that came along in a torrent fetched for another title waits for nobody (rule 27). `keeping::waiting_for_the_designated_user` reads it so.
22. With no slot, the tree tries a film's torrents by the bytes each holds of that film: a torrent of one title counts with its whole size, which is today's order, and a torrent of several titles counts with the size of its copy of the film (rule 17: "the largest copy is served"). Task 13 builds this in `DebridVfs::build_placed`, because Task 8 kept today's order by the torrent's size for every torrent, under which a large set wins a film's folder over a larger single copy. The planners of Task 13 move a slot a film has and make none for a film without one.
23. A set DMM cannot split is kept as a collection is today. Ruling 17 reads a hand-added torrent of several films whose names carry no year as one film, with the other films beside it. Such a torrent (added directly, read as a film, and holding another video of at least `acquire::FEATURE_MIN_BYTES` that is a copy of nothing and whose name does not show it to be the film itself) is never removed by dedup, by an upgrade or by the list rule, and its film's page says that it stays because the set holds other films DMM could not tell apart. This is today's exemption of a film with a multi-film copy, kept for the one class the new model cannot split. A name shows a file to be the film itself only when it reads as the film's own title and carries the film's year. So a second cut named with the film's title and year does not make an unsplit set, and rule 31's torrent that holds its film twice can still be replaced and removed, while a file with an undated name, or the dated name of another film, does. A task of its own builds it once Tasks 11, 12 and 19 are on the branch.
24. The quality backfill fills a copy that has no quality whatever its torrent's origin, and whether or not the torrent's files are read. Task 10's brief kept the backfill to torrents added directly whose files are read, and that left two copies unknown to the upgrade engine, which can then replace and prune a copy above the resolution ceiling with `ALLOW_RESOLUTION_DOWNGRADE` off: a torrent added directly whose files are unread (carried by the step with no file list, or waiting for TMDB), and a fetched copy the step carried with a null quality. So the backfill reads a record with unread files as today, from its torrent's largest video file, and writes the `Unread` quality; and it fills a read copy with no quality on a fetched torrent too. Only the heal of an untagged quality stays with torrents added directly, read or unread. (Task 10)
25. A move brings a torrent's record over with its files named as the new account lists them. Rule 45 says "its files as they were", and the two services list one torrent's files under different paths, while the tree matches a placement by its exact path. So each placed file is matched to the new account's listing by its path, and failing that by its name and size, and its path is rewritten to the listing's; a file the new listing does not hold loses its placement, as any file no longer listed does. And a torrent that came over in a move is never set aside as a set, whether DMM had fetched it or not: the old account had accepted it, it may hold other kept titles by now, and the design is silent on judging it again. `observe` checks it and keeps it. (Task 18)
26. After an upgrade's swap, whether a replaced torrent is still needed (rule 40) is judged with the upgraded title left out of the kept titles: the new copy has passed its check and holds the slot, so the replaced torrent stays only when another kept title needs it, or when it is protected. Task 16's brief had it judged with the title left in. But a staged copy's files are unread at the swap and an unread copy serves nothing in `needed_torrents`, so every swap would keep its old torrent, and under `ALLOW_RESOLUTION_DOWNGRADE` the copy above the ceiling would stay and dedup would later remove the new one. One carve-out: a torrent added directly whose files are still unread is pruned only when its cached listing shows a single feature-sized video. With more than one, or with no listing that can be read, it stays, since the scan has not yet said what it holds (rule 50). A torrent counts as serving a title only when dedup would count it so: one the repair hides, or a lapsed entry that lists no video, serves nothing. And every torrent the pass deletes, a candidate it discards or a torrent it prunes, gets a removal mark (ruling 9). (Tasks 16 and 17)
27. Dedup and an upgrade's prune never judge at the same time. Each decides that a torrent can go because another torrent serves its titles, the scan's tick and the upgrade job both hold only the shared side of `AppState::run_gate`, and so each could delete the torrent the other one's judgement rests on: an upgrade prunes a set because another copy holds its second film while dedup removes that copy as the set's duplicate, and the film is gone. One lock in `AppState` is held by `dedup_owned` from its read of the records to its last delete, and by the upgrade pass from `prunable_after_swap`'s read to the last delete of the swap; each reads the records after it has the lock. (Tasks 16 and 17)
28. A title on no list that a set keeps is told that it leaves when the set does. Rule 57 gave the sentence as "leaves when that does" for a set with one other kept title, and "leaves once none of them is on a list" for a larger set. Both are false in a case the design's other rules create: a title that only came along keeps nothing (rule 27), so dedup removes the set once its kept title has a copy as good elsewhere, and an upgrade of that title prunes it (ruling 26), while the kept title stays. Both forms of the sentence now end "and leaves when the set does", the card's line is unchanged, and the README says when a set leaves. (The whole-branch review)
29. An upgrade is not staged when the torrent it would replace has to stay and dedup would then remove the new copy. Rule 40 keeps a replaced torrent that another kept title needs or that is protected. Dedup ranks copies by what their files show and knows nothing of why the upgrade preferred the new one, so where the upgrade adopts a copy dedup ranks no higher (a checked copy in place of an unchecked one of a higher tier, a copy within the resolution ceiling in place of one above it, a pack equal to the singles it gathers), dedup deletes the new copy and the next pass fetches it again, every day. Before the film pass, the single-episode phase and consolidation stage a candidate they ask what pack correction already asks: would the replaced torrent stay, and would dedup rank its copy at least as high as the candidate's. When both hold, the candidate is not staged. (The whole-branch review)

## Review focus

The inputs most likely to bite, each pinned by a test in the task named:

1. **A file list that changes after the torrent was placed.** A repair re-adds the torrent under a new id, a lapsed TorBox entry lists no file, a file appears later. Placements are kept by path: an empty list drops nothing, a new file is placed, a file no longer listed is dropped, and nothing placed is placed again. (Tasks 7 and 9)
2. **TMDB failing half way through a torrent of several titles.** Nothing is recorded, the torrent is shown from memory under its own name, and the scan tries again later. A half-placed torrent is never stored as placed. (Tasks 7 and 9)
3. **Torrents that duplicate each other across several titles.** Two sets that each hold the only copy of a different kept title both stay. Of two that duplicate each other, exactly one goes. Whether a copy is needed is judged against the torrents that remain, never against the ones a pass has already marked. (Task 12)
4. **A step that is cut short, or run twice.** A crash, a full disk while the copy is written, a row that does not decode, one hash under two cached listings, a copy that already exists from an earlier attempt. The file opens as version 9 until the step has finished, and the old file is never lost. (Tasks 5 and 6)
5. **A torrent whose files stay unread for a long time.** Its listing never shows a file, or TMDB stays down. Its title stays in the library and is not fetched again, the list rule and dedup leave it while it is in the account, and its record is forgotten once the torrent is gone and its title is removed. (Task 11)

---

### Task 1: `Manual` is no longer special

Rule 56. hydra holds no `Manual` record, so this changes nothing there.

**Files:**
- Modify: `src/tasks.rs`, `src/upgrade.rs`, `src/acquire.rs`, `src/setup.rs`, `src/ui/pages/setup.rs`, `src/store.rs` (doc comments), `CLAUDE.md`, `docs/design/watchlists.md`, `docs/design/account-mirror.md`, `docs/modules/tasks.md`, `docs/modules/upgrade.md`, `docs/modules/acquire.md`, `docs/modules/setup.md`
- Read first: `1-data-model.md`, "The four `Manual` special cases" and "Invariant M-1"

**Interfaces:**
- Consumes: nothing new.
- Produces: `Provenance::has_manual_entry` is gone. `setup::suggest` no longer takes or returns anything about a manual copy, and the per-title `has_manual_copy` field is gone. `Provenance::default()` stays until Task 3.

- [ ] **Step 1: Write the failing tests.** Each takes the place of the test that pinned the special case:
  - `src/tasks.rs`: `dedup_removes_a_worse_duplicate_whatever_way_it_arrived` (a film copy written with `Provenance::manual()` that ranks below another copy is in `remove`), and the same for a show pack that a better pack covers in full.
  - `src/upgrade.rs`: `the_pass_visits_a_title_whose_copy_has_manual_provenance`.
  - `src/acquire.rs`: `a_lapsed_record_is_reaped_whatever_way_it_arrived` (`reap_lapsed_superseded`).
  - `src/setup.rs`: `no_title_is_suggested_keep_forever_because_of_how_its_copy_arrived`.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Remove the four cases (`tasks.rs:2817-2822`, the `has_manual_entry` clause at `tasks.rs:2901-2903`, `upgrade.rs:265-273`, `acquire.rs:2107-2109`, `setup.rs:341-345` and `447`) and every citation of M-1 in code and documents. The show `unremovable` test keeps its other two clauses until Task 12.
- [ ] **Step 4: Run the gate.**
- [ ] **Step 5: Commit** `refactor: treat a copy with manual provenance like any other`.

### Task 2: The Trakt leftovers leave the code

Rules 53, 59 and 60, except the rows and tables on disk, which Task 6's step handles.

**Files:**
- Modify: `src/setup.rs`, `src/ui/pages/setup.rs`, `src/ui/pages/setup/connections.rs`, `src/ui/mod.rs`, `src/store.rs`, `src/watchlist.rs`, `src/ui/pages/watchlist.rs`, `src/ui/browser.rs`, the comments in `src/titles.rs`, `src/scheduler.rs`, `src/jellyfin_sync.rs` and `src/users.rs`, `docs/design/watchlists.md`, `docs/modules/setup.md`, `docs/modules/ui.md`, `docs/modules/store.md`, `README.md`, `docs/clickthrough.md` (generated by the browser suite)
- Read first: `1-data-model.md`, section 8

**Interfaces:**
- Produces:
  - `SetupStep` is `Admin`, `Users`, `Library`, `Confirm`. `Library` carries `#[serde(alias = "Trakt")]`.
  - `SetupDraft` has no `trakt_map`. `SetupSnapshot` has no `wanted` and no `trakt_names`.
  - Gone from `src/store.rs`: `WantedRecord`, `WantedSources`, `WatchedState`, `TraktTokens`, `wanted_key`, `trakt_usernames`, `usernames_in`, `all_wanted`, `put_wanted`, `get_wanted`, `remove_wanted`, `put_trakt_tokens`, `SetupTable::Wanted`, `SetupTable::TraktTokens`, and the `TRAKT_TOKENS_TABLE` and `WANTED_TABLE` constants with their uses in `ensure_schema`, `commit_setup` and `setup_snapshot_in`. The version 3 and 4 step that clears `wanted` names the table itself. Delete a type only when nothing else uses it.
  - Gone from setup: `Known::OnTraktList`, `trakt_listers`, `SetupInputs.wanted`, `mapped_rows`, `trakt_watched`, `with_trakt`, the Trakt page, `POST /ui/setup/trakt` and the "Next: Trakt lists" button.
  - `EntryOrigin::Trakt` stays for reading until Task 6. Setup makes `Setup` entries only.
  - `ui::pages::watchlist::origin_text` gives "added when DMM was set up" for `Trakt` and for `Setup`.
  - The start-up warning for a `TRAKT_*` variable (`config.rs:549-570`) stays.

- [ ] **Step 1: Write the failing tests:**
  - `src/setup.rs`: `the_step_after_users_is_the_library`; `a_draft_stored_at_the_trakt_step_reads_as_the_library_step` (decode `{"step":"Trakt"}` with the draft's real field name).
  - `src/ui/pages/watchlist.rs`: `an_entry_from_trakt_reads_added_when_dmm_was_set_up`.
  - `src/ui/pages/setup.rs`: `the_setup_pages_name_no_trakt_step` (no page links to `/ui/setup/trakt`, and that path answers 404).
  - `src/store.rs`: `a_database_that_still_holds_the_trakt_tables_opens_and_leaves_them` (raw `trakt_tokens` and `wanted` tables with a row each, stamped 9). Rewrite `migrates_v8_db_to_v9_keeping_owned_and_wanted` to assert only what is still read.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Follow section 8 of the research for the full list of places.
- [ ] **Step 4: Run the gate.** The browser suite walks setup without the Trakt step and regenerates `docs/clickthrough.md`.
- [ ] **Step 5: Commit** `refactor(setup): remove the Trakt import and its tables' code`.

### Task 3: Fetched or added directly, in place of provenance

Rule 2, in memory only. The file on disk keeps the version 9 shape until Task 6. This task is mechanical except where the steps say otherwise.

**Files:**
- Create: `src/torrents.rs` (holding `Origin` only; Task 4 fills it), and add `pub mod torrents;` to `src/mapper.rs`
- Modify: `src/store.rs`, `src/tasks.rs`, `src/acquire.rs`, `src/upgrade.rs`, `src/account_move.rs`, `src/selection.rs`, `src/setup.rs`, `src/watchlist.rs`, `src/jellyfin_sync.rs`, `src/scheduler.rs`, `src/connections.rs`, `src/ui/model.rs`, `src/ui/pages/title.rs`, `src/ui/browser.rs`, any other file the compiler names, `tests/lifecycle_test.rs` (it must still compile; do not run it), and the pages under `docs/modules/` that describe provenance

**Interfaces:**
- Produces:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)] pub enum Origin { Fetched, AddedDirectly }` in `src/torrents.rs`.
  - `OwnedRecord.origin: Origin` and `MoveItem.origin: Origin`, each stored under the old name through a private module `store::v9_provenance`: `#[serde(rename = "provenance", with = "v9_provenance", default = "v9_provenance::missing")]`. Reading: a row whose entries hold a `Watchlist` or an `InProgress` is `Fetched`; one with `Manual` only, no entry or no key is `AddedDirectly`. Writing: `Fetched` as `{"entries":[{"Watchlist":{"user":""}}]}`, `AddedDirectly` as `{"entries":[]}`.
  - Gone: `Provenance`, `ProvenanceEntry`, `tasks::provenance_from_listers`, `OwnedGroup.provenance`, `upgrade::superseded_provenance`, and the provenance parameter of `AcquisitionEngine::acquire`, `acquire_under`, `add_release`, `reject`, `fail_and_reacquire` and `upgrade::record_staged`.
  - Every record DMM writes at a fetch, a re-fetch or an upgrade is `Origin::Fetched`. The mirror's is `Origin::AddedDirectly`. A move keeps the item's.

- [ ] **Step 1: Write the failing tests:**
  - `src/store.rs`: `a_v9_row_with_a_watchlist_or_an_in_progress_entry_reads_as_fetched`; `a_v9_row_with_manual_or_no_provenance_reads_as_added_directly`; `a_record_is_written_in_the_v9_shape` (the bytes hold a `provenance` key and no `origin` key).
  - `src/upgrade.rs`: `a_replacement_of_a_hand_added_copy_is_recorded_as_fetched`. It takes the place of the test that expects an empty provenance on such a replacement.
  - `src/acquire.rs`: `a_refetch_after_a_rejection_is_recorded_as_fetched`.
  - `src/ui/pages/title.rs`: `a_copy_dmm_fetched_reads_fetched_for_a_list` on an `Origin::Fetched` record.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Replace, file by file,** letting the compiler find each place:

  | Today | Becomes |
  |---|---|
  | `provenance: Provenance::watchlist(..)`, `Provenance::in_progress(..)` | `origin: Origin::Fetched` |
  | `provenance: Provenance { entries: vec![] }` | `origin: Origin::AddedDirectly` |
  | `provenance: Provenance::default()`, `Provenance::manual()` | `origin: Origin::AddedDirectly` |
  | `.provenance.entries.is_empty()` (`tasks.rs:1712`, `1851`, `2210`, `2253`) | `.origin == Origin::AddedDirectly` |
  | a merge of provenances, or a provenance passed on to a new record | removed |
  | the title page's test for "fetched for a list" (`ui/pages/title.rs:533-541`) | `origin == Origin::Fetched` |

  A test whose only subject is which users a provenance names, or how two provenances merge, is deleted and listed in the report. A test that uses provenance as a fixture keeps its assertions.
- [ ] **Step 4: Run the gate.**
- [ ] **Step 5: Commit** `refactor: record how a copy arrived as fetched or added directly`.

### Task 4: The record and its views

Rules 1 to 5 and 8, as types and pure functions. Nothing reads them yet.

**Files:**
- Modify: `src/torrents.rs`, `docs/architecture.md` (module table)
- Create: `docs/modules/torrents.md`

**Interfaces:**
- Consumes: `Origin` (Task 3); `store::{AcquireRequest, OwnedRecord, OwnedStatus}`; `release::QualitySummary`; `scraper::MediaKind`; `vfs::{MediaType, MediaMetadata}`.
- Produces, all in `src/torrents.rs` and all `Debug + Clone + PartialEq + Serialize + Deserialize` unless said:

  ```rust
  pub struct TitleRef { pub kind: MediaKind, pub tmdb_id: u64 }

  /// A title a torrent holds, with what the tree and the engines need of it (rule 8).
  pub struct HeldTitle {
      pub kind: MediaKind,
      pub tmdb_id: u64,
      pub title: String,
      pub year: Option<String>,
      #[serde(default)] pub imdb_id: String,
      #[serde(default)] pub original_language: Option<String>,
      #[serde(default)] pub spoken_languages: Option<Vec<String>>,
  }

  /// The title, and for a show the episode, DMM fetched the torrent for (rule 6).
  pub struct FetchedFor { pub kind: MediaKind, pub tmdb_id: u64, pub season: Option<u32>, pub episode: Option<u32> }

  pub enum Placement {
      Film { tmdb_id: u64 },
      Episodes { tmdb_id: u64, episodes: Vec<(u32, u32)> },   // never empty
      Nothing { #[serde(default)] beside: Option<TitleRef> },
  }

  pub struct FileRecord {
      pub path: String,
      pub bytes: u64,
      pub placement: Placement,
      #[serde(default)] pub quality: Option<QualitySummary>,
  }

  pub enum Files {
      /// Not read yet: what the torrent is taken to supply of its one title meanwhile (rules 6 and 50).
      Unread { #[serde(default)] episodes: Vec<(u32, u32)>, #[serde(default)] quality: Option<QualitySummary> },
      Read(Vec<FileRecord>),
  }

  pub struct TorrentRecord {
      pub origin: Origin,
      pub added_at: u64,
      pub status: OwnedStatus,
      #[serde(default)] pub fetched_for: Option<FetchedFor>,
      #[serde(default)] pub shown_only: bool,
      #[serde(default)] pub titles: Vec<HeldTitle>,
      pub files: Files,
  }

  /// What placing a torrent's files gives: the titles and the placed files.
  pub struct Placed { pub titles: Vec<HeldTitle>, pub files: Vec<FileRecord> }
  ```

  Methods on `TorrentRecord`:
  - `counts(&self) -> bool`: not `shown_only`.
  - `files_read(&self) -> bool`.
  - `holds(&self, kind: MediaKind, tmdb_id: u64) -> bool` and `title_keys(&self) -> Vec<(MediaType, u64)>`, both over `titles`.
  - `film_copy(&self, tmdb_id: u64) -> Option<&FileRecord>`: the file placed as that film.
  - `episode_files(&self, tmdb_id: u64) -> Vec<(u32, u32, &FileRecord)>`, in file order, one entry per episode a file carries.
  - `episodes_of(&self, tmdb_id: u64) -> Vec<(u32, u32)>`: sorted and without repeats; for unread files, the `Unread` episodes when the record's one title is that show.
  - `quality_of(&self, kind: MediaKind, tmdb_id: u64) -> Option<&QualitySummary>`: the film copy's, or the quality of the largest file placed on the show's episodes (when none is, of the largest file placed beside the show), or the `Unread` quality.
  - `holds_unplaced_file(&self) -> bool` (rule 31): a file placed on nothing with no title beside it, or beside a show. A file beside a film does not count.
  - `primary(&self) -> Option<&HeldTitle>`: the title it was fetched for when it holds it, else its first title.
  - `copy_of(&self, kind: MediaKind, tmdb_id: u64) -> Option<OwnedRecord>`: the view. `request` is built from the `HeldTitle`, with `season` and `episode` from `fetched_for` when that names the same title and `metadata.external_id` as `tmdb:<id>`; `provides` is `episodes_of` for a show and empty for a film; `quality` is `quality_of`.
  - `copies(&self) -> Vec<OwnedRecord>`: one per title in `titles` order, and none for a record that does not count.
  - `TorrentRecord::single_title(rec: &OwnedRecord) -> TorrentRecord`: one title from the request, `Files::Unread { episodes: rec.provides, quality: rec.quality }`, and `fetched_for` from the request when the origin is `Fetched` or the request names a season or an episode.
  - `placed(&self) -> Option<Placed>`: the titles and files of a record whose files are read.

  Free functions: `copies(records: &[(String, TorrentRecord)]) -> Vec<(String, OwnedRecord)>` and `HeldTitle::from_request(req: &AcquireRequest) -> HeldTitle`, `HeldTitle::metadata(&self) -> MediaMetadata`.

  Test fixtures in `#[cfg(test)] pub(crate) mod fixtures`: `film(tmdb_id, title, year) -> HeldTitle`, `show(tmdb_id, title, year) -> HeldTitle`, `film_file(path, bytes, tmdb_id) -> FileRecord`, `episode_file(path, bytes, tmdb_id, &[(u32, u32)]) -> FileRecord`, `beside(path, bytes, kind, tmdb_id) -> FileRecord`, `unplaced(path, bytes) -> FileRecord`, `added_directly(titles, files) -> TorrentRecord` (verified, files read) and `fetched(for_title: &HeldTitle, titles, files) -> TorrentRecord`.

- [ ] **Step 1: Write the failing tests** in `src/torrents.rs`:
  - `a_record_round_trips_through_json`, and `a_record_written_without_the_later_fields_reads_with_their_defaults` (decode a record with no `fetched_for`, `shown_only` or `titles`).
  - `a_torrent_of_two_films_gives_a_copy_per_film` and `each_film_has_the_quality_of_its_own_file` (rule 4).
  - `the_view_of_a_single_title_torrent_equals_the_record_it_was_made_from`: `TorrentRecord::single_title(&rec).copy_of(..)` equals `rec`, for a film, a show pack with episodes and a fetched episode.
  - `a_show_copy_provides_the_episodes_its_files_are_placed_on`, with a file that carries two codes.
  - `a_file_beside_a_film_is_not_an_unplaced_file_and_one_beside_a_show_is` (rule 31).
  - `a_record_that_is_only_shown_gives_no_copy` and `a_record_with_no_title_gives_no_copy` (rule 7).
  - `the_primary_title_is_the_one_it_was_fetched_for`.
- [ ] **Step 2: See them fail, implement, run the gate.**
- [ ] **Step 3: Commit** `feat(torrents): add the torrent's record, its placements and the per-title view`.

### Task 5: From version 9 rows to records

Rules 48 to 51, 53, 54 and 55 as pure functions over JSON. Nothing calls them yet.

**Files:**
- Create: `src/schema_v10.rs` (with `mod schema_v10;` in `src/mapper.rs`), `docs/modules/schema_v10.md`
- Read first: `1-data-model.md`, sections 2 to 6

**Interfaces:**
- Consumes: Task 4's types; `rd_client::TorrentInfo`; `vfs::{emittable_video_files, parse_se_all, codeless_episode_files, MediaMetadata}`; `acquire::FEATURE_MIN_BYTES`.
- Produces, all `pub(crate)`:
  - `fn place_by_v9_reading(info: &TorrentInfo, title: &HeldTitle, quality: Option<&QualitySummary>) -> Vec<FileRecord>` (rule 49). A film: the largest file `vfs::emittable_video_files` gives is the copy, and the others sit beside the film. A show: a file with codes is a copy of every episode `parse_se_all` reads from its base name; a file with none that `codeless_episode_files` maps is a copy of that episode; any other sits beside the show. Each copy takes `quality`.
  - `fn placed_as_v9(info: &TorrentInfo, metadata: &MediaMetadata) -> Placed`: the same for a stored identification; one with no TMDB id gives no title and every file placed on nothing.
  - `fn holds_several_films(info: &TorrentInfo) -> bool` (rule 36, for a torrent in the account): more than one selected video of at least `FEATURE_MIN_BYTES`.
  - `fn convert_owned(row: &serde_json::Value, has_authoritative_row: bool, info: Option<&TorrentInfo>) -> Option<TorrentRecord>` (rules 48 to 50). `None` for a row that does not hold a request, a status and a time. The origin is `Fetched` when the row's provenance holds a `Watchlist` or an `InProgress` entry or `has_authoritative_row` is set, else `AddedDirectly`. The files are `Files::Unread` with the row's `provides` and `quality` when `info` is `None`, lists no emittable video, or is a film's and `holds_several_films`; otherwise `Files::Read(place_by_v9_reading(..))`.
  - `fn carry_unowned(info: &TorrentInfo, metadata: &MediaMetadata) -> TorrentRecord` (rule 50, the third kind): added directly, verified, `placed_as_v9`, and `shown_only` when the identification has a TMDB id.
  - `fn film_slot_path(rec: &TorrentRecord, tmdb_id: u64) -> Option<String>` (rule 51): the film copy's path.
  - `fn convert_list_entry(row: &serde_json::Value) -> Option<serde_json::Value>`: `Some` with `"origin":"Setup"` for a row whose origin is `Trakt`, else `None`.
  - `fn is_movie_pack_row(row: &serde_json::Value) -> bool` (rule 54).
  - `fn convert_move(state: &serde_json::Value) -> Option<serde_json::Value>` (rule 55): each waiting item's `provenance` becomes `"origin"` by the same reading as an owned row with no authoritative row.

- [ ] **Step 1: Write the failing tests** in `src/schema_v10.rs`. Build each row as version 9 wrote it, as JSON text, never through today's types:
  - `a_fetched_film_becomes_a_record_with_its_largest_video_as_the_copy`.
  - `a_show_pack_places_each_file_on_its_episodes`, with a double episode and a special that maps to nothing.
  - `a_hand_added_copy_with_a_codeless_file_is_read_as_a_fetched_copy_is` (rule 12).
  - `a_manual_row_and_a_row_with_no_provenance_are_added_directly`; `an_in_progress_row_is_fetched`; `an_empty_provenance_with_an_authoritative_row_is_fetched` (rule 48).
  - `a_record_with_no_file_list_keeps_its_title_and_episodes_unread`; `a_film_record_whose_torrent_holds_several_films_is_left_unread` (rule 50).
  - `an_identification_with_no_owned_record_is_carried_as_shown_only`, and `one_with_no_tmdb_id_as_a_record_with_no_title`.
  - `the_view_of_a_converted_record_equals_the_v9_record`: request, provides, quality, status and time, for the film, the pack and the hand-added copy.
  - `a_row_that_does_not_decode_gives_nothing` (Review focus 4).
  - `a_trakt_entry_becomes_a_setup_entry_and_any_other_is_left`; `a_movie_pack_row_is_told_from_the_others`; `a_stored_move_keeps_its_items_and_gains_their_origin`.
- [ ] **Step 2: See them fail, implement, run the gate.**
- [ ] **Step 3: Commit** `feat(store): convert version 9 rows to torrent records`.

### Task 6: The step, and the store on the new table

Rules 46, 47 and 52, with the store's calls. After this task no code reads `owned_hashes`, `authoritative_ids` or `matches`.

**Files:**
- Modify: `src/store.rs`, `src/watchlist.rs` (`EntryOrigin::Trakt` goes), `src/ui/pages/watchlist.rs`, `src/account_move.rs` (`MoveItem.origin` stored as `origin`), `tests/lifecycle_test.rs` and `tests/integration_test.rs` (compile only), `README.md` (where the saved copy is and when it can go), `docs/design/database.md`, `docs/modules/store.md`, `docs/architecture.md`, `docs/design/watchlists.md` (the tables), `CLAUDE.md` (schema v10 and the authoritative tables)
- Read first: `1-data-model.md`, section 2

**Interfaces:**
- Consumes: Tasks 3 to 5.
- Produces:
  - `pub const SCHEMA_VERSION: u64 = 10;`, tables `torrents` (hash to `TorrentRecord`) and `torrent_infos` (the provider's torrent id to `TorrentInfo`).
  - The step: `try_open` reads the version; for 1 to 9 it closes the file, copies it to `<path>.v<N>` (written as `<path>.v<N>.tmp`, synced, then renamed; a copy that already exists is kept), and opens it again. When the copy fails, `open` fails with `AppError::Config` and the file is as it was. `ensure_schema` then runs the older steps as today and, inside the transaction that stamps the version, `fn convert_v9(txn: &WriteTransaction) -> Result<(), redb::Error>`: every `matches` row's info goes to `torrent_infos`; every `owned_hashes` row becomes a `torrents` row through `schema_v10::convert_owned`, with the info found by hash (when two cached listings share a hash, the one that lists an emittable video); every identification with no owned row is carried through `carry_unowned`; film slots are rewritten (rule 51); `Trakt` list entries are rewritten; `MoviePack` rows are deleted; a stored move is converted; and `owned_hashes`, `authoritative_ids`, `matches`, `trakt_tokens` and `wanted` are deleted with `delete_table`. A database opened through `from_database` or in memory gets the step and no copy.
  - The calls on records: `put_torrent(hash: String, rec: TorrentRecord) -> Result<(), AppError>`; `put_torrent_if_absent(..) -> Result<bool, AppError>`, which also writes over a `shown_only` record when the new one counts; `get_torrent(hash: String) -> Option<TorrentRecord>`; `all_torrents() -> Vec<(String, TorrentRecord)>`; `try_all_torrents() -> Result<Vec<(String, TorrentRecord)>, AppError>`; `update_torrent(hash: String, f: impl FnOnce(&mut TorrentRecord) -> bool + Send + 'static) -> Result<bool, AppError>` (read, change and write in one transaction; `f` returns whether to write; `Ok(false)` when there is no record or nothing was written); `forget_torrent(hash: String) -> Result<Vec<String>, AppError>` (the record and every slot that names the hash, returning the slots, as `forget_owned` does).
  - The calls on the cache: `load_all_infos() -> HashMap<String, TorrentInfo>`, `get_info(id: String) -> Option<TorrentInfo>`, `put_infos(Vec<(String, TorrentInfo)>) -> Result<(), AppError>`, `remove_infos(Vec<String>) -> Result<(), AppError>`, `replace_info(old_id: String, new_id: String, info: TorrentInfo) -> Result<(), AppError>`.
  - The layer over them, with today's signatures: `all_owned` and `try_all_owned` are `torrents::copies` of every record; `get_owned(hash)` is the copy of the record's `primary` title; `put_owned` and `put_owned_if_absent` write `TorrentRecord::single_title`; `mark_verified_if_present(hash, provides, quality)` sets the status, and on unread files the episodes and the quality, on read files the quality of every copy of the primary title; `set_quality_if_unset`, `replace_quality_if_eq` and `set_provides_if_empty` act on the unread fields or on every copy of the primary title; `set_imdb_id_if_empty` and `backfill_title_languages_if_unset` act on the `HeldTitle` of that title in every record; `remove_owned`, `forget_owned`, `mark_removed_and_forget`, `has_owned` and `try_owned_hashes` act on `torrents`. `authoritative_meta(hash)` gives the metadata of the title a `Fetched` record was fetched for, and `put_authoritative` and `remove_authoritative` do nothing. `load_all_matches`, `try_all_matches`, `get_match` and `has_matches` pair each cached info with the metadata of its record's primary title, or with `identification::fallback_metadata(&info)` when the record holds no title; `put_matches` and `replace_match` write the info and, for a torrent with no record, a record made by `schema_v10::carry_unowned`; `remove_matches` removes the info.
  - `owned_title_keys` names every title a counting record holds, so `clear_leaving_where_unowned`, `prune_unnamed_titles`, `removal_preview`, `commit_link` and `prune_upgrade_checks_not_owned` follow.
  - `begin_account_move` empties `torrents` and `torrent_infos` where it emptied the three old tables.
  - `OwnedRecord` is no longer stored, so `store::v9_provenance` is gone from it; `MoveItem.origin` is stored as `origin`.
  - `EntryOrigin::Trakt` is gone, with its arms in `watchlist::offered_as_finished` and `ui::pages::watchlist::origin_text`.

- [ ] **Step 1: Write the failing tests** in `src/store.rs`:
  - `migrates_a_v9_file_to_torrent_records`, built from raw tables as `migrates_v7_db_flags_unverifiable_selected_files` is. It holds a fetched film with an authoritative row, a show pack, a hand-added copy with a code-less file, a `Manual` record, an `InProgress` record, a record with no cached listing, an identification with no owned record, a film slot that names a file other than the copy, a `Trakt` list entry, a `MoviePack` row beside another blacklist row, and a stored move. It asserts each record, the slot, the entry, the blacklist, the move, that the five old tables are gone, and the stamp 10.
  - `a_step_cut_short_leaves_a_version_9_file` (Review focus 4): make the step fail after it has written records, through a test-only switch; the file then reads as version 9 with every old row, and a second open converts it.
  - `when_two_cached_listings_share_a_hash_the_one_that_lists_a_video_is_used`; `a_row_that_does_not_decode_is_left_out_and_the_rest_is_converted` (Review focus 4).
  - `the_old_file_is_copied_before_the_step`: `<path>.v9` exists, opens as version 9 and holds the old rows. `a_copy_from_an_earlier_attempt_is_kept`. `when_the_copy_cannot_be_made_the_start_fails_and_the_file_is_untouched` (a directory in the copy's place).
  - `a_new_database_starts_at_version_10_with_no_copy`, and update the tests that hard-code 9 (`store.rs:5696`, `5737`, `5754`, `7226`, `8554`).
  - `the_per_title_calls_round_trip_a_single_title_record`: `put_owned` then `get_owned` and `all_owned` give the record back, and `mark_verified_if_present` changes what it did before.
  - `all_owned_gives_one_copy_per_title_of_a_set`; `a_record_that_is_only_shown_is_in_no_view`; `put_owned_if_absent_writes_over_a_record_that_is_only_shown`.
  - `forgetting_a_torrent_removes_every_slot_that_names_it`, with slots of two titles.
  - `owned_title_keys_names_every_title_a_torrent_holds`.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Keep every reader's rule that a row which does not decode is skipped and logged by key.
- [ ] **Step 4: Run the gate.** Every test of every module that has not moved must pass unchanged on the new table; a failure there is a fault in the layer, to be fixed in the layer.
- [ ] **Step 5: Commit** `feat(store): keep one record per torrent, and carry a version 9 database forward in one step`.

### Task 7: Placing files

Rules 9 to 14 and 16, and the file a fetch checks (rules 13 and 34). Nothing calls it yet.

**Files:**
- Create: `src/placing.rs` (with `pub mod placing;` in `src/mapper.rs`), `docs/modules/placing.md`
- Modify: `src/identification.rs` (visibility of the helpers named below), `docs/design/identification.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: `identification::{identification_name, identify_torrent, identify_name, clean_name, normalize_title, Identification}`; `tmdb_client::track_search_failures`; `vfs::{emittable_video_files, parse_se_all, codeless_episode_files, is_video_file}`; `acquire::{count_feature_videos, requested_episode_file}`; Task 4's types.
- Produces:
  - `pub enum Placing { Done(Placed), TmdbUnavailable }`.
  - `pub async fn place_torrent(info: &TorrentInfo, fetched: Option<&AcquireRequest>, known: &Placed, tmdb: &TmdbClient) -> Placing`.
  - `pub(crate) fn name_groups(info: &TorrentInfo) -> Vec<Vec<usize>>`: the indexes of the emittable video files, grouped by key, the cleaned and normalised title of `identification_name(path, torrent name)` cut at an episode code, with its year (before the code in a coded name); when the files whose names give a year or an episode code make at most one key the torrent is one group, otherwise each of their keys is a group and each weak file one of its own, groups in the order of their first file (ruling 17).
  - `pub(crate) fn fetch_target<'a>(info: &'a TorrentInfo, req: &AcquireRequest) -> Option<&'a TorrentFile>`. For a show request: `requested_episode_file`, as today. For a film: the largest video when the torrent has at most one feature-sized video (`count_feature_videos`), as today; otherwise the feature-sized video whose cleaned name equals the request's title, with the same year when both give one, the largest of several, and `None` when none matches.
- How `place_torrent` works:
  - `info` with no file returns `Done` with `known` unchanged. Otherwise a file whose path is in `known` keeps its placement, a path not in `info` is dropped, and only the other files are placed (rule 16).
  - One group: the title is what `identify_torrent(info, tmdb)` gives, so a torrent of one title is identified exactly as today (rule 10). An identification with no TMDB id means every file is placed on nothing.
  - Several groups: each is identified by `identify_name(group name, the group's files, tmdb)`, and on no match by the bare name of its largest file. The torrent's name is never tried.
  - With `fetched`: the group that holds `fetch_target(info, req)` is the requested title without a search (rule 13).
  - A group identified as a film: its largest file is the copy and the others sit beside the film (rule 11). As a show: rule 12, as `schema_v10::place_by_v9_reading` does it. As nothing: placed on nothing (rule 14).
  - Any search that comes back `Unavailable` makes the whole result `TmdbUnavailable` (rule 15).
  - `quality` is left `None`; the caller fills it.

- [ ] **Step 1: Write the failing tests** in `src/placing.rs`, against the loopback TMDB server the identification tests use, which records the searches it is sent:
  - `a_season_pack_is_one_group_and_one_search` (24 files; the server sees the searches of one name only).
  - `a_torrent_of_one_title_is_placed_on_what_identify_torrent_gives`, over a film, a pack, a torrent whose file name finds nothing and whose torrent name does, and one that matches nothing.
  - `two_films_get_a_placement_each`; `the_larger_of_two_files_of_one_film_is_the_copy`; `several_large_streams_of_one_film_are_one_film`.
  - `episodes_of_two_shows_go_to_their_own_shows`.
  - `a_file_with_no_code_is_mapped_as_a_fetched_copys_is`; `one_that_maps_to_nothing_sits_beside_its_show`.
  - `a_name_that_identifies_as_nothing_is_placed_on_nothing`.
  - `with_several_groups_the_torrents_name_is_never_tried`: a torrent named after a real title that holds `Skyfall (2012).mkv` and `xyzzy.mkv`; the second is placed on nothing.
  - `the_file_a_fetch_checked_is_a_copy_of_the_fetched_title_whatever_its_name_says`, and its group needs no search.
  - `a_failed_search_places_nothing` (Review focus 2): the second of two groups fails.
  - `a_placed_file_is_not_placed_again`; `an_empty_file_list_changes_nothing`; `a_new_file_is_placed_and_a_missing_one_dropped` (Review focus 1).
  - `fetch_target`: `the_only_feature_is_the_target`, `in_a_set_the_file_named_after_the_film_is_the_target`, `a_set_that_names_no_file_after_the_film_has_no_target`, `a_show_request_targets_its_episodes_file`.
- [ ] **Step 2: See them fail, implement, run the gate.**
- [ ] **Step 3: Commit** `feat(placing): place each file of a torrent on a film, on episodes or on nothing`.

### Task 8: The tree from placements

Rules 17 to 21. The scan still hands the tree one title per torrent until Task 9.

**Files:**
- Modify: `src/vfs.rs`, `src/jellyfin_sync.rs` (a test), `docs/modules/vfs.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: `Placed` (Task 4), `schema_v10::placed_as_v9` (Task 5).
- Produces:
  - `pub struct ShownTorrent { pub info: TorrentInfo, pub placed: Placed, pub fallback: MediaMetadata }`. `fallback` names the folder of a torrent with no placed file (rule 19); production passes `identification::fallback_metadata(&info)`.
  - `DebridVfs::build_placed(torrents: Vec<ShownTorrent>, selection: &SelectionMap, names: EpisodeNames) -> Self`.
  - `DebridVfs::build` and `build_with` keep their signatures and turn each `(TorrentInfo, MediaMetadata)` into a `ShownTorrent` with `placed_as_v9` and the metadata as the fallback. Every existing tree test therefore runs through `build_placed`, and passing unchanged is the check of rule 20.
- How the tree is built:
  - A title's folder is named from the `HeldTitle` with the smallest title and year among the torrents that hold it, as the group's metadata is chosen today.
  - A film's folder (rule 17): among the torrents with a copy of the film, the one the film's slot names by hash is served, else they are tried in today's order, and the first with a file the service can serve wins. The folder shows that torrent's copy, the files beside the film in it, and, when the copy is the torrent's largest placed file, its files placed on nothing with no title beside them (rule 19).
  - A show's folder (rule 18): every file placed on its episodes, in every torrent, by today's rules of season, name, hiding and collision; a file beside the show goes where a code-less file goes today.
  - A torrent with no placed file is grouped and shown by its `fallback`, as an unmatched torrent is today.

- [ ] **Step 1: Write the failing tests** in `src/vfs.rs`:
  - `each_film_of_a_set_has_a_folder_of_its_own`, with the file under its own name.
  - `a_films_folder_shows_its_copy_and_the_files_beside_it_and_no_other_film`.
  - `the_slot_chooses_the_torrent_a_films_folder_serves`; `with_no_slot_the_largest_copy_is_served`.
  - `the_other_films_of_a_set_stay_shown_when_a_single_copy_of_one_film_wins_its_folder`.
  - `episodes_of_two_shows_in_one_torrent_go_under_their_own_shows`, and `two_shows_files_with_the_same_code_no_longer_collide`.
  - `a_file_placed_on_nothing_is_shown_with_the_title_of_the_largest_placed_file`.
  - `a_torrent_with_no_placed_file_is_shown_under_its_own_name`.
  - `folder_names_come_from_the_records` (rule 8): two records name the title differently and the smaller name wins.
  - `src/jellyfin_sync.rs`: `a_play_of_a_film_in_a_set_counts_for_that_film` (rule 21), through `titles_by_path` on a tree built from a set.
- [ ] **Step 2: See them fail, implement, run the gate.** No existing test in `src/vfs.rs` changes.
- [ ] **Step 3: Commit** `feat(vfs): build the tree from each file's placement`.

### Task 9: The scan places and shows every torrent

Rules 6, 7, 9, 13, 15, 16 and 26, and rule 4 for a torrent added directly. From here a torrent can hold several titles.

**Files:**
- Modify: `src/tasks.rs` (the scan tick from `start_scan_state` to `update_vfs`, `refresh_fileless_infos`, `record_mirror_owned`, `mirror_quality`), `src/store.rs`, `src/watchlist.rs` (only the list of titles `assign_direct_adds` is given), `docs/design/account-mirror.md`, `docs/design/identification.md`, `docs/modules/tasks.md`, `docs/architecture.md`
- Read first: `2-torrent-title-assumption.md`, sections 1 and 6

**Interfaces:**
- Consumes: `placing::place_torrent` and `Placing` (Task 7), `ShownTorrent` and `DebridVfs::build_placed` (Task 8), the record and cache calls (Task 6).
- Produces:
  - `ScanState.seen_torrents: HashMap<String, (TorrentInfo, Placed)>`, and the tick's `current_data: Vec<ShownTorrent>`. `tmdb_retry` holds the info and when to try again.
  - `Store::place_unread(hash: String, placed: Placed) -> Result<bool, AppError>`: on a record with unread files, sets the titles and `Files::Read`, gives each copy of the title the record held the unread quality, and returns whether it wrote.
  - `Store::replace_files(hash: String, placed: Placed) -> Result<bool, AppError>`: for a re-read under rule 16.
  - `tasks::mirror_quality` reads one file: `fn mirror_quality(info: &TorrentInfo, file: &TorrentFile) -> QualitySummary`, with today's rules for filling an untagged axis from the torrent's name.
  - `MirrorPass.new_titles` names every title of every torrent the pass recorded as added directly.
- What a tick does with each complete torrent of the listing, in this order:
  1. Its info comes from memory, else from `torrent_infos`, else from the debrid service, as today.
  2. A record with read files: shown from the record. Nothing asks TMDB.
  3. A record with unread files (a fetch that has just completed, or one rule 50 carried over): its files are placed, with the record's `fetched_for` as the request when it has one, then `place_unread`. A copy of any other title gets `mirror_quality`. Its status does not change.
  4. No record: its files are placed. A hash with an open staging intent is left out before this, as today. A torrent that lists no video file gets no record, as today. One removed within the listing's lag is not placed afresh (ruling 9). One blacklisted for any title is recorded `shown_only`. Any other is recorded as added directly and verified, with `mirror_quality` on each copy, through `put_torrent_if_absent`; one of which no file was placed is recorded the same way with no title.
  5. `Placing::TmdbUnavailable`: nothing is recorded, the torrent is shown with every file placed on nothing, and it is tried again after `TMDB_RETRY_AFTER`, as today.
  6. A `shown_only` record whose hash is no longer blacklisted starts to count, and its titles go to `new_titles`.
  7. Rule 16: where the cached info shows no video (`refresh_fileless_infos`) and after a repair replaced the torrent's id, the info is read again and `place_torrent` runs with the record's files as `known`; `replace_files` writes the result when it differs.
- Gone: `resolve_metadata` and its read of the authoritative title, `staging_unrecorded`'s test for the authoritative row (a record is enough), the log line for a copy of several films (`tasks.rs:2331`, `2404-2409`) and `backfill_owned_provides` (step 3 does its work). `put_matches`, `get_match`, `replace_match` and `load_all_matches` have no caller left in `src/tasks.rs`.

- [ ] **Step 1: Write the failing tests** in `src/tasks.rs`, each driving `scan_tick` with the mock provider and the loopback TMDB server:
  - `a_hand_added_set_gets_a_placement_per_film_and_each_title_goes_to_the_designated_user` (three films, three entries with origin `DirectAdd`).
  - `a_hand_added_torrent_of_one_title_is_recorded_as_before`: its view has the request, episodes and quality the mirror wrote at `2bfb60e`.
  - `the_films_of_a_set_each_get_the_quality_of_their_own_file` (rule 4).
  - `a_torrent_of_which_nothing_can_be_placed_gets_a_record_with_no_title_and_is_shown`.
  - `a_blacklisted_hash_added_back_is_shown_and_counts_for_nothing`, and `it_counts_once_its_blacklisting_has_lapsed`.
  - `a_tmdb_outage_records_nothing_and_shows_the_torrent_from_memory`, and a later tick with TMDB back records it (Review focus 2).
  - `a_fetched_torrent_is_placed_when_first_seen_complete_and_stays_pending` (rules 6 and 13).
  - `an_unread_record_is_placed_when_its_files_are_first_read` (rule 50).
  - `a_restart_shows_the_same_tree_and_asks_tmdb_nothing`: a new `ScanState` on the same store; the server sees no search.
  - `a_repair_replacement_keeps_its_placements`; `a_lapsed_file_list_keeps_the_placements`; `a_file_that_appears_later_is_placed_then` (Review focus 1).
  - `a_torrent_dmm_just_removed_is_not_placed_afresh`.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Keep the tick's order of stages, its checkpoint tree builds and its progress counts.
- [ ] **Step 4: Run the gate.**
- [ ] **Step 5: Commit** `feat(scan): place the files of every torrent and record what each holds`.

### Task 10: The mirror's upkeep on the model

The daily and per-tick passes that kept mirror records in order.

**Files:**
- Modify: `src/tasks.rs` (`backfill_owned_quality`, `absent_mirror_records_to_reap`, `reap_absent_mirror_owned`, the phantom reaper and the drop of a record that lists no video inside `record_mirror_owned`, `backfill_missing_imdb_ids`), `src/store.rs`, `docs/design/account-mirror.md`, `docs/modules/tasks.md`

**Interfaces:**
- Produces:
  - `Store::set_copy_quality_if(hash: String, path: String, expected: Option<QualitySummary>, new: QualitySummary) -> Result<bool, AppError>`: writes one file's quality when it still holds `expected`.
  - `Store::set_title_imdb_id_if_empty(kind: MediaKind, tmdb_id: u64, imdb_id: String) -> Result<usize, AppError>`: in every record that holds the title.
  - `backfill_owned_quality` heals each copy of a torrent added directly whose files are read, one file at a time.
  - The three reapers act on a record whose origin is `AddedDirectly`, whatever it holds. A `shown_only` record is reaped when its torrent has left the listing.

- [ ] **Step 1: Write the failing tests** in `src/tasks.rs`:
  - `a_copys_quality_is_healed_without_touching_the_other_films`.
  - `a_fetched_torrents_copies_are_never_healed_from_names`.
  - `an_absent_hand_added_set_is_reaped_whole`; `a_record_that_is_only_shown_goes_when_its_torrent_does`.
  - `a_missing_imdb_id_is_filled_for_each_title_of_a_set`.
- [ ] **Step 2: See them fail, implement, run the gate.** The existing tests of these passes move to records built with `torrents::fixtures`.
- [ ] **Step 3: Commit** `refactor(scan): keep hand-added torrents in order copy by copy`.

### Task 11: What keeps a torrent

Rules 22 to 27, and rule 32 for the reconcile job and the episode monitor.

**Files:**
- Create: `src/keeping.rs` (with `pub mod keeping;` in `src/mapper.rs`), `docs/modules/keeping.md`
- Modify: `src/tasks.rs` (`plan_reconcile_ops`, `ReconcileOp`, `still_due_for_removal`, `execute_remove`, `group_owned`, the monitor's coverage), `src/wanted.rs`, `src/watchlist.rs` (`maintain_lists`, `give_to_designated_user`), `src/setup.rs` and `src/ui/pages/setup.rs` (their grouping of the library), `CLAUDE.md` (the watchlist rule), `docs/design/watchlists.md`, `docs/design/account-mirror.md`, `docs/modules/tasks.md`, `docs/modules/wanted.md`, `docs/modules/watchlist.md`, `docs/architecture.md`, `README.md`
- Read first: `2-torrent-title-assumption.md`, sections 3.1 and 5

**Interfaces:**
- Consumes: Task 4's record; `Store::try_all_torrents`; the lists and leaving times as today.
- Produces, in `src/keeping.rs`, all pure:
  - `pub type TitleKey = (MediaType, u64);`
  - `pub fn waiting_for_the_designated_user(records: &[(String, TorrentRecord)], listed: &HashSet<TitleKey>, leaving: &HashMap<TitleKey, u64>) -> BTreeSet<TitleKey>` (rule 26, ruling 21): every title on no list and with no leaving time that a counting torrent added directly holds, or that a counting torrent DMM fetched holds as the title it was fetched for.
  - `pub fn kept_titles(records: &[(String, TorrentRecord)], listed: &HashSet<TitleKey>, leaving: &HashMap<TitleKey, u64>, now: u64, removal_delay_secs: u64) -> HashSet<TitleKey>` (rule 23): listed, or leaving with the delay still running, or waiting for the designated user.
  - `pub struct ListRemoval { pub hash: String, pub in_account: bool, pub due: Vec<TitleKey> }` and `pub fn list_rule_removals(records: &[(String, TorrentRecord)], kept: &HashSet<TitleKey>, due: &HashSet<TitleKey>, present: &HashSet<String>) -> Vec<ListRemoval>` (rules 22, 24 and 25): a counting record that holds a due title and no kept title, and whose files are read or whose torrent is not in `present`.
  - `pub fn holders(records: &[(String, TorrentRecord)], key: &TitleKey) -> Vec<String>`: the hashes of the counting records that hold the title.
- In `src/tasks.rs`: `ReconcileOp::Remove { hash: String, due: Vec<TitleKey> }`, one per torrent. `still_due_for_removal` reads the lists again and requires every title in `due` still unlisted with the same leaving time, and no title of the torrent kept. `execute_remove` deletes one torrent and calls `mark_removed_and_forget`; a torrent that is not in the account has its record forgotten.
- `wanted::TitleView` loses `exempt_from_removal`, and `reconcile_title` plans no removal; removal is planned from `list_rule_removals`. A title's `Owned` is built from every torrent that holds the title, so `available` is true for a film held only inside another title's torrent (rule 32).
- `watchlist::maintain_lists` gives the designated user exactly `waiting_for_the_designated_user(..)` (rules 26 and 27).

- [ ] **Step 1: Write the failing tests:**
  - `src/keeping.rs`: `a_listed_title_a_title_inside_its_delay_and_one_waiting_for_the_designated_user_are_kept`; `a_title_past_its_delay_is_not`; `a_title_that_only_came_along_is_not_kept_and_does_not_wait` (rule 27); `a_torrent_goes_when_a_title_it_holds_is_due_and_none_is_kept`; `a_torrent_stays_while_it_holds_one_kept_title`; `a_torrent_that_holds_no_due_title_is_never_named`; `a_torrent_in_the_account_with_unread_files_is_not_removed_and_one_gone_from_it_is` (Review focus 5); `a_record_that_is_only_shown_keeps_nothing_and_is_never_removed`.
  - `src/tasks.rs`: `a_single_copy_of_a_due_film_goes_while_the_set_that_also_holds_it_stays`; `a_set_fetched_for_one_film_goes_with_that_film_whatever_else_it_holds`; `a_film_held_inside_another_titles_torrent_is_not_fetched`; `a_title_whose_files_are_unread_is_in_the_library_and_is_not_fetched_again` (Review focus 5); `a_removal_is_called_off_when_a_title_of_the_torrent_went_back_on_a_list_meanwhile`.
  - `src/watchlist.rs`: `a_title_that_only_came_along_goes_on_no_list_and_gets_no_leaving_time`; `every_title_of_a_hand_added_set_goes_to_the_designated_user`; `starting_to_watch_a_title_that_came_along_puts_it_on_that_users_list`.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Remove the exemption (`tasks.rs:3271-3298`, `wanted.rs:133-146`) with `plan_never_removes_a_title_that_has_a_multi_film_copy`, `plan_keeps_a_title_while_a_listed_copy_is_unidentified`, `an_exempt_title_is_never_removed` and the film half of `plan_removes_an_unlisted_show_held_as_a_pack_and_keeps_a_movie_collection`; rules 24 and 25 replace them. The suspect-listing rule, the idle rule, the setup gate and the failed-read rules stay as they are.
- [ ] **Step 4: Run the gate.**
- [ ] **Step 5: Commit** `feat(watchlist): remove a torrent only when no title it holds is kept`.

### Task 12: Dedup

Rules 28 to 31.

**Files:**
- Modify: `src/tasks.rs` (`plan_dedup`, `DedupPlan`, `fresh_dedup_groups`, `dedup_owned` and its call in the scan tick), `src/keeping.rs`, `docs/modules/tasks.md`, `docs/modules/keeping.md`, `docs/design/acquisition.md`
- Read first: `2-torrent-title-assumption.md`, sections 3.3, 3.6 and 7

**Interfaces:**
- Consumes: `keeping::kept_titles` (Task 11).
- Produces:
  - `keeping::protected(rec: &TorrentRecord) -> bool` (rule 31): added directly and `holds_unplaced_file()`.
  - `pub(crate) fn plan_dedup(records: &[(String, TorrentRecord)], kept: &HashSet<TitleKey>, present: &HashSet<String>, selection: &[(String, SelectionEntry)], files: &HashMap<String, &TorrentInfo>, prefs: &QualityPrefs) -> DedupPlan`, with `pub(crate) struct DedupPlan { pub remove: Vec<String> }` (hashes, each once).
  - `pub(crate) fn needed_torrents(records: &[(String, TorrentRecord)], kept: &HashSet<TitleKey>, without: &HashSet<String>, files: &HashMap<String, &TorrentInfo>, selection: &[(String, SelectionEntry)], prefs: &QualityPrefs) -> HashSet<String>` (rule 29): the torrents that hold a copy of a kept title which no torrent outside `without` serves at least as well. Tasks 16 and 17 use it for rule 40.
- How dedup decides: copies are compared per film and per episode by today's order (quality, score, which is served, dub), each at the rank of the file placed on that film or episode. A torrent is a candidate when it is verified, present, has read files, is not `protected`, and holds at least one copy that another torrent's copy matches or beats. Candidates are taken worst first, and one is removed only when it is not in `needed_torrents` with every torrent already marked passed as `without` (Review focus 3).

- [ ] **Step 1: Write the failing tests** in `src/tasks.rs`:
  - `a_single_film_copy_goes_when_a_set_serves_its_film_at_least_as_well`; `a_better_single_copy_stays_and_is_served` (rule 28).
  - `a_set_goes_once_no_kept_title_needs_any_of_its_copies`; `a_set_stays_while_one_kept_film_has_no_other_copy`.
  - `two_sets_that_each_hold_the_only_copy_of_a_kept_film_both_stay`; `of_two_sets_that_duplicate_each_other_exactly_one_goes` (Review focus 3).
  - `a_copy_of_a_title_nobody_keeps_is_never_needed`.
  - `a_hand_added_torrent_with_a_file_dmm_could_not_place_is_never_removed`; `one_that_holds_the_same_film_twice_can_be`; `a_fetched_pack_with_an_unplaced_file_can_be` (rule 31).
  - `a_torrent_with_unread_files_is_not_judged` (rule 25).
  - The show tests that exist today (complementary packs all stay, a better copy is never removed for a worse one, a dub is kept beside the original) pass on records built with `torrents::fixtures`.
- [ ] **Step 2: See them fail.**
- [ ] **Step 3: Implement.** Remove the collection guard (`tasks.rs:2789-2816`), the code-less guard and the empty-`provides` clause (`tasks.rs:2845-2855`, `2898-2903`), `holds_codeless_video` and `accounted_codeless_files` when nothing else uses them, and the `collections` parameter. Their tests (`plan_dedup_never_removes_a_multi_film_collection`, `dedup_is_given_the_ticks_multi_film_collections`, `plan_dedup_never_removes_a_show_pack_holding_a_file_with_no_episode_code`, `plan_dedup_removes_an_engine_codeless_single_but_keeps_a_mirror_one`, `plan_dedup_show_keeps_complementary_and_empty_provides`) become tests of rules 30 and 31. The idle rule, the setup gate and the dry-run switch stay.
- [ ] **Step 4: Run the gate.**
- [ ] **Step 5: Commit** `feat(dedup): remove a torrent only when none of its copies is needed`.

### Task 13: The served copy

Rule 41, and the film half of rule 17 for the planners.

**Files:**
- Modify: `src/selection.rs`, its call in `src/tasks.rs`, `docs/modules/selection.md`

**Interfaces:**
- Produces: `plan_selection_repoints` and `plan_missing_episode_slots` take `records: &[(String, TorrentRecord)]` in place of `owned`. A film's candidates are the film copy of each verified, present torrent that holds the film, and a slot they write names that copy's path. An episode's candidates are the files placed on that episode. `served_rank` for a film ranks the copy's file.

- [ ] **Step 1: Write the failing tests** in `src/selection.rs`:
  - `a_films_slot_moves_onto_a_better_copy_inside_a_set`, and `off_a_set_onto_a_better_single_copy`. They take the place of `a_movie_slot_never_moves_onto_or_off_a_multi_film_collection`.
  - `a_film_slot_always_names_the_films_own_file_in_the_torrent`.
  - `the_rank_of_a_film_in_a_set_is_its_own_files_and_not_the_largest_files`.
  - `an_episode_slot_is_made_only_for_a_file_placed_on_that_episode`, with a torrent that holds two shows.
- [ ] **Step 2: See them fail, implement, run the gate.** Remove the guard at `selection.rs:137-146`, `173-179` and `190`.
- [ ] **Step 3: Commit** `feat(selection): let a film's slot move onto a copy inside a set, and off one`.

### Task 14: Fetching

Rules 32 to 37.

**Files:**
- Modify: `src/acquire.rs` (`acquire_under`, `add_release`, `select_ids_for`, `supplies_request`), `src/release.rs`, `src/scraper.rs` only if a field must be passed on, `docs/design/acquisition.md`, `docs/modules/acquire.md`, `docs/modules/release.md`, `README.md`
- Read first: `2-torrent-title-assumption.md`, section 3.4; `3-title-page-releases.md` for what a search result carries

**Interfaces:**
- Consumes: `placing::fetch_target` (Task 7), the record calls (Task 6).
- Produces:
  - `release::search_result_shows_a_set(c: &RawCandidate) -> bool` (rule 35): true when the result names a file inside the torrent whose name and the torrent's name clean to different titles. Check what the release search returns for a film inside a set before writing it, pin it with a fixture taken from a real response, and say in the report what you checked.
  - `AcquisitionEngine.known_sets: Mutex<HashSet<String>>`, with `pub(crate) fn is_known_set(&self, hash: &str) -> bool` and `pub(crate) fn note_set(&self, hash: &str)`.
  - `fn select_ids_for(info: &TorrentInfo, req: &AcquireRequest) -> Vec<u32>`: for a film, the id of `fetch_target` alone (rule 34); for a show, every video, as today.
  - `add_release` writes a `TorrentRecord` (`Fetched`, pending, `fetched_for` from the request, one title, files unread) through `put_torrent_if_absent`.
- How a film is fetched:
  - Before any search: when a counting record whose torrent is in the account or still coming in holds the film, the outcome is `Acquired` with that hash (rule 32). `supplies_request` answers the same for an episode from the records, and keeps today's answer for a torrent whose files sit beside the show with no episode read (rule 42).
  - Candidates are tried in rank order, leaving out those `search_result_shows_a_set` or `is_known_set` marks. After an add, a film candidate whose whole file list holds more than one feature-sized video (`count_feature_videos`, before any selection: rule 36) is deleted again, noted with `note_set` and not blacklisted, while another candidate is still untried (rule 35).
  - When no single-film candidate is left, the sets are tried in rank order. One with no `fetch_target` for the film is skipped.
  - A candidate whose torrent is already in the account is skipped, as today (rule 37). The branch that skips one "owned under another title" (`acquire.rs:827-835`) goes.

- [ ] **Step 1: Write the failing tests** in `src/acquire.rs` and `src/release.rs`:
  - `a_film_held_inside_another_titles_torrent_is_not_fetched`; `an_episode_a_set_already_holds_is_not_fetched`.
  - `a_set_is_fetched_only_when_no_single_film_release_passes`.
  - `a_set_found_after_the_add_is_removed_again_while_singles_remain_and_is_not_blacklisted`; `it_is_used_once_every_single_was_rejected`.
  - `on_real_debrid_a_film_fetch_selects_the_listed_films_file_alone`; `on_torbox_the_whole_set_arrives`, each with the mock provider of that kind.
  - `the_record_of_a_fetched_set_names_the_film_it_was_fetched_for`.
  - `a_set_that_names_no_file_after_the_film_is_never_fetched_for_it`.
  - `a_search_result_that_names_a_file_of_another_title_than_its_torrent_shows_a_set`, and one for a single film.
  - `a_torrent_whose_files_sit_beside_the_show_supplies_what_is_asked_of_it` (rule 42).
- [ ] **Step 2: See them fail, implement, run the gate.**
- [ ] **Step 3: Commit** `feat(acquire): fetch a set only when no single-film release will do`.

### Task 15: `observe` on the model

Rules 6, 34, 36 and 38, and the end of the `MoviePack` rejection.

**Files:**
- Modify: `src/acquire.rs` (`observe_under`, `verify_file`, `record_verified`, `reject`, `fail_and_reacquire`, `reap_lapsed_superseded`), `src/store.rs`, `tests/lifecycle_test.rs`, `docs/design/acquisition.md`, `docs/modules/acquire.md`, `docs/development.md` (what `lifecycle_test` covers), `README.md`
- Read first: `2-torrent-title-assumption.md`, section 3.4 and the gap named at the end of 3.7

**Interfaces:**
- Consumes: `fetch_target` (Task 7), `known_sets` (Task 14), `AppState::reconcile_nudge`.
- Produces:
  - `Store::settle_fetched(hash: String, episodes: Vec<(u32, u32)>, quality: Option<QualitySummary>) -> Result<bool, AppError>`: sets the status to verified; on unread files it sets the episodes and the quality, and on read files the quality of every copy of the title the torrent was fetched for. It takes the place of `mark_verified_if_present`.
  - `observe` works from `Store::try_all_torrents`. For a pending record it checks `fetch_target(info, request)`, where the request is built from `fetched_for` and the record's title. A film's slot names that file.
  - A pending film torrent found to hold several films, which Task 14 could not tell at the add, is handled by rule 35: while a single-film candidate is untried it is deleted, noted and fetched again without a blacklisting; otherwise it is checked like any other.
  - No code writes the `MoviePack` reason.
  - A settled torrent found dead (`acquire.rs:1425-1452`): the record is forgotten and the hash blacklisted for the title it was fetched for, which is fetched again at once as today; then `reconcile_nudge` is sent so that every other listed title it held is fetched (rule 38). A dead torrent that was added directly gets the nudge alone.
  - `reap_lapsed_superseded` tells a film's record by its film copy or its one film title, where it tested for empty `provides`.

- [ ] **Step 1: Write the failing tests** in `src/acquire.rs`:
  - `observe_checks_the_listed_films_file_in_a_set_and_not_the_largest`.
  - `a_verified_film_in_a_set_gets_a_slot_that_names_its_own_file`.
  - `a_fetched_set_is_no_longer_rejected_as_a_pack`. It takes the place of `observe_movie_pack_guard_rejects_and_reacquires`.
  - `a_single_that_turns_out_to_be_a_set_is_set_aside_while_another_candidate_is_untried`.
  - `a_pending_torrent_counts_for_its_one_title_until_it_is_placed` (rule 6).
  - `observe_settles_a_torrent_the_scan_has_already_placed`, and one it has not (ruling 13).
  - `a_dead_set_is_fetched_again_for_the_film_it_was_fetched_for_and_the_reconcile_job_is_woken`; `nothing_is_fetched_for_a_title_nobody_lists` (rule 38), the second in `src/tasks.rs` through a reconcile run.
- [ ] **Step 2: See them fail, implement, run the gate.**
- [ ] **Step 3: Bring `tests/lifecycle_test.rs` onto the record calls,** keeping what each step asserts. Do not run it. Say in the report that the controller must.
- [ ] **Step 4: Commit** `feat(acquire): check the listed film's own file, and stop rejecting a set as a pack`.
- [ ] **Step 5 (the controller):** stop hydra's stack, run the four live binaries one after another as `CLAUDE.md` gives them, delete any leftover test torrent, and start the stack again whether they passed or not.

### Task 16: Upgrades of films

Rules 33, 39 and 40.

**Files:**
- Modify: `src/upgrade.rs` (`run_upgrade_once_with`'s queue, `try_upgrade_movie`, `best_owned_quality`, `within_ceiling_floor`, `supersede_hashes`, `served_slot_is_retained_over_ceiling`, `group_imdb_id`, `rank_changes`, `stage_and_verify`, `record_staged`, `apply_upgrade`, `prune_owned_hash_in`), `docs/modules/upgrade.md`, `docs/design/acquisition.md`, `README.md`
- Read first: `2-torrent-title-assumption.md`, sections 3.2 and 8

**Interfaces:**
- Consumes: `needed_torrents` and `keeping::protected` (Task 12), `keeping::kept_titles` (Task 11), `search_result_shows_a_set` and `known_sets` (Task 14), `fetch_target` (Task 7).
- Produces:
  - The pass works on the copies of a film from the records: its baseline is the best quality among the film's own files, whatever torrent holds them.
  - A title that is in the library only because it came along (rule 27), with nobody listing it, is not queued, film or show.
  - A candidate that `search_result_shows_a_set` or `is_known_set` marks is never staged. One found after the add to hold several films is deleted, noted and not blacklisted (rule 33).
  - `record_staged` writes a `Fetched` `TorrentRecord` with `fetched_for`.
  - After a swap, a replaced torrent is pruned only when it is not in `needed_torrents(.., without = the torrents this swap prunes, ..)` and is not `protected`. Otherwise only the slot moves (rule 40).

- [ ] **Step 1: Write the failing tests** in `src/upgrade.rs`:
  - `a_film_whose_copy_sits_in_a_set_is_upgraded_like_any_other`. It takes the place of `a_mirrored_multi_film_collection_is_never_upgraded`.
  - `after_a_swap_a_set_stays_while_another_kept_film_needs_it_and_only_the_slot_moves`.
  - `after_a_swap_a_set_goes_when_no_kept_title_needs_any_of_its_copies`.
  - `a_hand_added_torrent_with_a_file_dmm_could_not_place_stays_after_its_film_is_replaced`; `one_that_holds_the_film_twice_is_replaced_and_removed` (rule 31).
  - `an_upgrade_never_stages_a_set_and_does_not_blacklist_it`. It takes the place of `movie_upgrade_falls_through_pack_to_next_candidate`.
  - `the_baseline_of_a_film_in_a_set_is_its_own_files_quality`.
  - `a_film_that_only_came_along_is_not_upgraded_while_nobody_lists_it`.
- [ ] **Step 2: See them fail, implement, run the gate.** Remove the collection skip (`upgrade.rs:176-191`, `1588-1597`) and the `MoviePack` blacklisting (`upgrade.rs:1794-1808`).
- [ ] **Step 3: Commit** `feat(upgrade): upgrade a film inside a set, and keep the set while another title needs it`.

### Task 17: Upgrades of shows

Rules 31, 40 and 42. How a season pack is upgraded or consolidated does not change.

**Files:**
- Modify: `src/upgrade.rs` (the show phases: `upgrade_show_episodes_and_packs`, `upgrade_episode_slot`, `correct_over_ceiling_packs`, `consolidate_show_seasons`, `EpisodeSupersede::prune_plan`, `PackPrune`, `pack_prunable_after_repoint`, `other_owned_coverage`, `current_show_hashes`, `copies_holding_codeless_files`, `season_owned_quality`, `season_has_scatter`), `docs/modules/upgrade.md`, `docs/design/acquisition.md`
- Read first: `2-torrent-title-assumption.md`, section 3.6

**Interfaces:**
- Consumes: as Task 16.
- Produces:
  - Each phase reads the show's copies from the records: only the files placed on this show's episodes count as its coverage, so the other show of a torrent that holds two is left alone.
  - `copies_holding_codeless_files` and its four uses go. A torrent is kept from pruning when it is `protected` (rule 31) or in `needed_torrents` (rule 40); a fetched pack with a file placed on nothing can now be pruned.
  - A torrent whose files sit beside the show with no episode read is still never touched by any phase (rule 42).

- [ ] **Step 1: Write the failing tests** in `src/upgrade.rs`:
  - The four tests of the code-less guard (`pack_holding_a_file_with_no_episode_code_is_kept_after_its_last_slot_moves`, `consolidation_keeps_a_superseded_pack_holding_a_file_with_no_episode_code`, `over_ceiling_pack_holding_a_file_with_no_episode_code_is_not_corrected`, `singleton_holding_a_file_with_no_episode_code_is_kept_after_its_upgrade`) each become two: the torrent stays when it was added directly, and goes when DMM fetched it.
  - `a_pack_that_also_holds_another_kept_shows_episodes_stays_after_its_slots_move`.
  - `consolidation_counts_only_the_files_placed_on_this_show`.
  - `a_torrent_whose_files_sit_beside_the_show_is_never_upgraded_or_pruned`.
- [ ] **Step 2: See them fail, implement, run the gate.**
- [ ] **Step 3: Commit** `refactor(upgrade): judge a show's copies by the files placed on its episodes`.

### Task 18: The account move

Rules 43 to 45.

**Files:**
- Modify: `src/account_move.rs`, `src/acquire.rs` (`observe` for a pending record that was not fetched), `src/store.rs` (`begin_account_move`), `src/ui/pages/settings.rs` and `src/ui/pages/settings/` where the count of copies left behind is shown, `src/ui/browser.rs`, `docs/modules/account_move.md`, `docs/design/account-mirror.md`, `docs/modules/ui.md`, `README.md`
- Read first: `2-torrent-title-assumption.md`, section 3.5; rules 30 to 32 of `docs/superpowers/specs/2026-11-29-settings-page-design.md`

**Interfaces:**
- Consumes: `keeping::{kept_titles, waiting_for_the_designated_user}` (Task 11), the record calls.
- Produces:
  - `MoveItem { hash, request, record: Option<TorrentRecord>, origin, provides, quality, on_no_list, failed_adds }`, with `record` under `#[serde(default)]`. An item stored before this task has none, and is handled as a torrent of the one title its request names.
  - `pub fn plan(records: &[(String, TorrentRecord)], asked_for: &HashSet<TitleKey>) -> Plan`: one item per counting torrent that holds a title in `asked_for`, which is every title on a list or waiting for the designated user (rule 44). The item's request names the first such title: a film, or the first episode the torrent holds of a show. `Plan` and `MoveState` lose their counts of copies of several films, `several_films_left_out` goes, and so does the line on the Settings page (rule 43).
  - `handle` writes the item's record in the new account with the status pending and its files as they were (rule 45).
  - `observe`, for a pending record with read files and no `fetched_for`, checks the largest placed copy of the first listed title it holds (decision 5). One with no such copy is marked verified unchecked; today it is given up (`account_move.rs:694-700`).

- [ ] **Step 1: Write the failing tests:**
  - `src/account_move.rs`: `a_set_is_asked_for_once_and_counted_once`; `a_torrent_is_asked_for_when_it_holds_one_listed_title_among_leaving_ones`; `a_torrent_that_holds_only_leaving_titles_is_not_asked_for`; `the_new_record_keeps_how_it_arrived_its_placements_and_its_qualities`; `while_it_comes_in_it_counts_for_every_title_it_holds`; `a_torrent_with_no_copy_to_check_is_brought_over_unchecked`; `an_item_stored_before_this_build_still_runs`.
  - `src/acquire.rs`: `observe_checks_a_moved_torrents_copy_of_its_first_listed_title`.
  - `src/ui/pages/settings.rs`: `the_move_shows_no_count_of_copies_left_behind`.
- [ ] **Step 2: See them fail, implement, run the gate.** `the_plan_leaves_a_copy_of_several_films_out_and_counts_it` and `a_move_sends_no_add_for_a_copy_of_several_films_and_counts_it` become tests of rule 43.
- [ ] **Step 3: Commit** `feat(account-move): ask the new account for each torrent once, whatever it holds`.

### Task 19: The pages

Rules 57 and 58, and the wording rule of rule 60. This is UI work: load the antislop skills in "during" mode and read `DESIGN.md` first.

**Files:**
- Modify: `src/ui/model.rs` (`TitleFacts`, `status_of`, `CardStatus`, `read_library`, the unmatched list), `src/ui/pages/title.rs` (`holds_lines`, `copy_line`, `availability`), `src/ui/pages/watchlist.rs`, `src/ui/pages/library.rs`, `src/ui/html.rs` where a card's status is drawn, `src/ui/browser.rs`, `src/keeping.rs`, `DESIGN.md`, `docs/modules/ui.md`, `docs/modules/keeping.md`, `docs/design/watchlists.md`, `README.md`, `docs/clickthrough.md` (generated)
- Read first: `2-torrent-title-assumption.md`, the UI row of section 3.7; `3-title-page-releases.md` for the title page as it is

**Interfaces:**
- Consumes: `keeping::{kept_titles, holders}` (Task 11), the records.
- Produces:
  - `keeping::StaysWith { pub named: Option<TitleKey>, pub titles_in_set: usize, pub all_films: bool }` and `pub fn stays_with(key: &TitleKey, records: &[(String, TorrentRecord)], kept: &HashSet<TitleKey>, present: &HashSet<String>) -> Option<StaysWith>`: for a title that is not kept, the first torrent by hash, in the account, that holds it and a kept title. `named` is the one other kept title when there is exactly one.
  - `CardStatus::InASet(StaysWith)` in place of `CardStatus::Collection`, and `TitleFacts.stays_with` in place of `has_collection_copy`. It comes before `Leaving` in `status_of`, as `Collection` does.
  - The unmatched list reads the records that hold no title.
- The text, exactly:
  - Card, one other kept title: `In a set with Quantum of Solace, so it stays`.
  - Card, several: `In a set of 24 films, so it stays`, or `In a set of 3 titles, so it stays` when the set is not all films.
  - Sentence on the title's page and the watchlist page, one: `It is on no list, but stays: it is part of a set with Quantum of Solace, and leaves when that does.`
  - Sentence, several: `It is on no list, but stays: it is part of a set of 24 films, and leaves once none of them is on a list.` With `titles` for a mixed set.
  - A copy's line under "What the library holds" is today's line (kind, then quality) followed by `part of a set of N films` when its torrent holds more than one title, then one of `fetched for a list` (a torrent DMM fetched for this title), `came with <title>` (one DMM fetched for another title) or `added directly`.
  - `DESIGN.md` gains "a set" in its wording rules: what a page calls a torrent that holds more than one title, marked as this design's until the owner has read the pages.

- [ ] **Step 1: Write the failing tests:**
  - `src/keeping.rs`: `a_title_nobody_keeps_stays_with_the_one_kept_title_of_its_set`; `with_several_kept_titles_none_is_named`; `a_kept_title_and_a_title_in_no_kept_torrent_stay_with_nothing`; `a_set_of_films_and_shows_is_not_all_films`.
  - `src/ui/model.rs`: `a_film_that_stays_because_of_its_set_shows_that_before_leaving`. It takes the place of `a_leaving_title_a_collection_and_the_best_copys_quality_show_on_the_card` for the collection part.
  - `src/ui/pages/title.rs`: one test per line above, each asserting the whole line, and `a_hand_added_single_copy_ends_added_directly`.
  - `src/ui/pages/watchlist.rs`: the two sentences.
  - `src/ui/model.rs`: `a_torrent_that_holds_no_title_is_listed_as_unmatched`.
  - `src/ui/browser.rs`: a fixture library with a set of three films, one of them listed; the title page of an unlisted one shows its card text and its copy line in each browser.
- [ ] **Step 2: See them fail, implement, run the gate.** No page text contains "torrent" or "collection"; add that to the page-wording test the suite already has, if it has one, and say so in the report.
- [ ] **Step 3: Commit** `feat(ui): say which set keeps a title, and how each copy arrived`.

### Task 20: The layer over the old calls goes

Mechanical. No behaviour changes.

**Files:**
- Modify: `src/store.rs`, `src/torrents.rs`, every file that names `OwnedRecord` or a call below, `tests/*.rs` (compile only), `CLAUDE.md`, `docs/architecture.md`, every page under `docs/modules/` and `docs/design/` that a search below finds, `README.md`

- [ ] **Step 1: Find what still uses the layer.** Run `cargo check --all-targets` after marking each of these `#[cfg(test)]` in turn: `put_owned`, `put_owned_if_absent`, `get_owned`, `mark_verified_if_present`, `set_quality_if_unset`, `replace_quality_if_eq`, `set_provides_if_empty`, `remove_owned`, `put_authoritative`, `authoritative_meta`, `remove_authoritative`, `load_all_matches`, `try_all_matches`, `get_match`, `put_matches`, `replace_match`, `remove_matches`, `has_matches`. A production caller that is left is a fault in the task that should have moved it: stop and report it, do not move it here.
- [ ] **Step 2: Remove or narrow.** Delete each call that has no caller at all. Keep `put_owned`, `get_owned` and `put_owned_if_absent` as `#[cfg(test)]` fixtures where tests still use them. Delete `tasks::is_multi_feature_collection`, `multi_feature_hashes` and whatever else the compiler now reports as unused.
- [ ] **Step 3: Rename** `OwnedRecord` to `TitleCopy` and move it to `src/torrents.rs`; rename `Store::all_owned` to `all_copies`, `try_all_owned` to `try_all_copies`, `has_owned` to `has_torrents` and `try_owned_hashes` to `try_torrent_hashes`. Every caller of `forget_owned` calls `forget_torrent`, and `forget_owned` goes.
- [ ] **Step 4: Sweep the documents.** Search `CLAUDE.md`, `README.md` and `docs/` (not `docs/superpowers/`) for `owned_hashes`, `authoritative`, `provenance`, `M-1`, `MoviePack`, `multi-film`, `collection`, `Trakt` and `matches`, and bring each hit in line with the code. `CLAUDE.md` names the `torrents` table among the authoritative ones, schema v10, the new modules (`torrents.rs`, `placing.rs`, `keeping.rs`, `schema_v10.rs`), and the rules that changed under "Rules that hold across modules".
- [ ] **Step 5: Run the gate and commit** `refactor: remove the per-title layer over the torrent records, and rename the view`.

### Task 21: The checks before the branch is offered (the controller)

- [ ] **Step 1: Rule 20 on the owner's database.** Copy hydra's database out twice into the scratch folder. With a scratch crate that depends on a worktree at `2bfb60e`, open one copy and print every path of the tree it builds (`load_all_matches`, `all_selection`, the stored episode naming, `DebridVfs::build_with`), sorted. With the same crate pointed at this branch, open the other copy, which runs the step, and print the tree built from the records and the cache. The two lists must be the same line for line. Print counts and differing paths only, never a token or a setting. Delete both copies and the saved `.v9` file at once.
- [ ] **Step 2: The live binaries,** inside a stop of hydra's stack, as in Task 15.
- [ ] **Step 3: Tell the owner** what the two checks showed, and wait for the owner's word before any push or redeploy.

## Left open when the branch was merged

The branch was merged into `v2` on 11 December 2026 and deployed to the owner's library on 12 December.
Everything below was known at the merge or seen at the deploy, and was left as it is.
It is listed so that a later review can tell a known limit from a new finding.

### To be fixed when the next part is built

The owner decided on 12 December 2026 that this is fixed in the build of the next part of stage 2.

- A re-add of a lapsed copy can take over a torrent that is still in the account. `acquire_under` adds a candidate again when its counting record holds the title and its torrent is absent from the trusted listing (`Seen::Lapsed`, `src/acquire.rs` near 1172), and on TorBox an add of a hash that is present returns the torrent that is there. When the listing missed a present torrent, one of two things follows. Either `discard_added` deletes the torrent as a set and forgets its record (rules 34 and 35). Or `record_added` writes a fetched, `Pending` record of one title over its record, so that a torrent added directly loses its origin, the protection of rule 31 and ruling 23, and its other titles' standing as its own, and a failed check then deletes it. Either needs the scan to have accepted an empty listing (three over ten minutes), or two listings in a row that both miss the torrent. The whole-branch review proposed the fix: when the add replaced a lapsed record, skip the set deletion of rules 34 and 35, and keep the lapsed record's origin and placements.
  Fixed in the build of 12 December 2026 (plan `2026-12-12-watchlist-fetch-states.md`, Task 4) as proposed, in `acquire_under` and `record_added`.
  The lapsed record is written again as it was, made `Pending` and marked as added back (`TorrentRecord::re_added`), and the torrent is deleted neither as a set nor when that write fails (`docs/modules/acquire.md`).
  `observe` never sets it aside as a set.
  A lapsed copy added directly that was `Verified` is not checked again: once it is complete it is `Verified` as it was, so no failed check deletes it.
  A lapsed copy DMM fetched is checked as before.

### Limits that stand

- Ruling 23 keeps a hand-added torrent for good when it holds a second video of 700 MB or more whose name is undated, or dated with a title or year that differs from TMDB's (an article, a subtitle, an original-language title, a cut's own year), or which sits beside a film that TMDB gives no date. `observe` still reaps such a torrent when it dies at the debrid service, or when it has been stuck for `STALL_TIMEOUT_SECS` before it finished.
- Placing: in a torrent with a dated film, an undated file with no keyword such as "extras" is searched by its own name and can land on a title of that name. In a torrent of two or more certain titles, an undated extra of 700 MB or more is searched by its own name, a codeless pack of large episodes is searched once per episode, and a film under 700 MB with no year in its name is placed on nothing.
- The account move asks for no title that is past its delay, so an unsplit set kept only for such a title stays in the old account. A hash that the old account's record says DMM fetched, and that the user had also added by hand in the new account, comes back pending and is checked, and a failed check deletes it.
- The schema step saves no copy of a file with no version stamp (a 1.x database); the README's section on moving from version 1 tells the owner to copy the file first. Where a version 9 database's cached identification and its owned record disagree on a title's name, the step takes the name from the owned record (`src/schema_v10.rs`) and the title's folder changes. No database is known to hold the case.
- The reqwest clients of the test fixtures honour the `*_PROXY` variables, as they did before this plan.

### In the owner's `DESIGN.md`

- Line 213 still names the Trakt tables among those that fit at 320 pixels, and Task 2 removed them.
- Lines 49, 96 and 102 were changed by this build, and each says so: the word "set" and its sentences, the caution colour's line, which no longer names the page that confirms a move, and "In a set" in place of "Collection". The owner has not read them on the pages.

### Task sections above that the code has moved past

Where a section and a ruling differ, the ruling is what was built.

- Task 4, and "How the build stays whole": `all_owned`, `all_owned_gives_one_copy_per_title_of_a_set` and `OwnedRecord` became `all_copies`, `all_copies_gives_one_copy_per_title_of_a_set` and `TitleCopy` in Task 20.
- Task 7: `place_torrent` takes a fifth argument, `tmdb_down: &AtomicBool` (ruling 18).
- Task 11: `list_rule_removals` also leaves out a set DMM could not split (ruling 23).
- Task 16: the prune also leaves the swapped title out of `kept`, keeps ruling 26's carve-out for torrents whose files are unread, and takes ruling 27's lock.
- Task 18: the moved record's files are named as the new account lists them (ruling 25), where the section says they stay as they were.
- Task 19: `stays_with` takes `&TorrentsByTitle`, `&HashMap<TitleKey, Option<u64>>` and a moment `at`, and orders the torrents by how long their kept titles last. The section does not have `CardStatus::InAnUnsplitSet`.

### Seen on hydra at the deploy

- For up to one scan interval after dedup deletes a torrent, the tree still points at it, because a tick builds the tree before dedup runs. A read in that minute fails, and the instant repair does not find the torrent. The build before this plan ran a tick in the same order.
- At start-up the tree is built from the saved listings before the first scan, and they include torrents the debrid service no longer holds complete. The first scan drops those about two seconds later and tells Jellyfin of the change. Two torrents did this on 12 December 2026; whether the build before this plan did the same was not checked.
- Dedup counts a copy of the same rank as serving an episode as well, whatever its score (rule 29). On hydra it removed the pack that served 290 episodes of one show and kept an older pack whose files for them are the same size to the byte. The removed pack had the higher score, so the first upgrade pass after the removal shows whether ruling 29's question keeps DMM from fetching it again.
