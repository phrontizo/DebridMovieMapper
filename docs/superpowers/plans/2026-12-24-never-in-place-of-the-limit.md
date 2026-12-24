# "Never" in place of the highest resolution: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The setting for the highest resolution goes, and a resolution DMM should not fetch is on "Never" under the points.

**Architecture:** The start turns a stored limit into "Never" for the resolutions above it, the way it already turns the HEVC and HDR switches into points.
After that a release or copy above the old limit is one of a ruled-out kind, and every branch that asks about the limit goes.
Picks above the limit lose their own rules, sleeping marks included, and follow those of a pick of a ruled-out kind.

**Tech stack:** Rust, tokio, redb through `Store`, serde, maud, Playwright in Docker.

**Spec:** `docs/superpowers/specs/2026-12-21-points-design.md`, rules 1, 5, 9, 12, 22, 26 and 32 as amended on 24 December 2026. The owner approved the change that day.

## Global constraints

- Those of `docs/superpowers/plans/2026-12-21-points.md` hold: branch `points`, test first, `gate.sh` before a commit, no new dependency, environment variable or `#[allow]`, schema version 10, no merge, push or deploy.
- hydra runs a9f0de3. Its record has a limit, no points, and perhaps marks and pick requests with `over_the_cap`. The first start must read all of them.
- A settings record written by this build is read by a9f0de3, and the other way round, as often as an admin changes between them.
- The first start changes nothing DMM fetches: every resolution above the stored limit is on "Never", and no other kind is.
- The first start still counts as a change of the points, so for a day no copy is replaced, deleted or moved out of its slot for its points (rule 27).
- An assertion that states the limit's behaviour changes with rule 26, and the report names each such test. No other assertion is weakened.
- Page wording follows `DESIGN.md`.

## Review focus

- A record from a9f0de3 with the limit 720p, 1080p, 2160p or a word nobody knows, with setup finished and not: the resolutions on "Never", and that a second start changes nothing.
- A record that goes to a9f0de3, has its limit raised or lowered there, and comes back, with a "Never" an admin set on 480p meanwhile kept.
- A library with a film at 2160p alone, one at 2160p and 1080p, and a season pack at 2160p that was added by hand: nothing goes on the first day, and afterwards the slot, dedup and the upgrade pass name the same copy.
- A live pick above the limit made on a9f0de3, and a pick request still on its way: the first is replaced by an allowed release it did not pass over, and the second is still fetched.
- A Settings page opened before the update and saved after it: no language or limit is lost without a word.

### Task 1: turn the limit into "Never"

**Files:** `src/points.rs`, `src/config.rs`, `src/settings.rs`, `src/release.rs`, `src/releases.rs`, `src/picking.rs`, `src/upgrade.rs`, `src/ui/pages/settings.rs`, `src/ui/pages/settings/points.rs`, `src/ui/pages/setup/connections.rs`, `src/ui/pages/releases.rs`, `src/ui/pages/title.rs`, `src/ui/browser.rs`, the specs under `ui-tests/` that name the limit, `docs/clickthrough.md` (generated), `README.md`, `DESIGN.md`, `CLAUDE.md`, `compose.yml` comments, and the pages under `docs/` that name `MAX_RESOLUTION`.

**Produces:**
- `Points::seeded(prefer_hevc: bool, prefer_hdr: bool, limit: MaxResolution) -> Points`; `Points::default()` has "Never" on 2160p and 1440p.
- `Points::limit(&self) -> MaxResolution`, the limit rule 26 says the points stand for, and `Points::turn_limit(&mut self, to: MaxResolution)`.
- `QualityPrefs` without `max_resolution`. `QualitySettings::max_resolution` stays in the record and is written from `Points::limit`, as `prefer_hevc` and `prefer_hdr` are from `Points::switches`.
- No `HardFilter::AboveMaxResolution`, `Pick::OverTheCap`, `points::is_above` or `upgrade::is_stopgap`.

- [ ] Write failing tests for `limit` and `turn_limit`: 2160p on "Never" and 1440p not gives 1080p; only 480p allowed gives 720p; 1080p on "Never" and 2160p not gives 2160p; `limit` after `turn_limit(x)` is `x`; `turn_limit` to the limit the points stand for changes nothing; "Never" on 720p and below is left alone unless the limit is raised past it.
- [ ] Write failing tests for the start: the first two lines of the review focus, and a record with points and a limit they do not stand for, which counts as a change of the points.
- [ ] Remove the limit from the filter, the ranking, `may_be_taken`, `best_to_be_had` and the upgrade engine, with the code that replaces a picked pack above the limit where the path of ruled-out packs covers it. Test the third and fourth line of the review focus at the planners.
- [ ] A pick with "Pick anyway" of a resolution on "Never" goes the way of any other ruled-out kind, on the page, in `picking` and in the engine. A form that still sends `over` is accepted.
- [ ] Take the field off Settings and Setup. The group it leaves holds the two languages, so its heading becomes "Languages". Setup says: "DMM does not fetch 2160p or 1440p until you take them off Never under the points on the Settings page, after setup." Where the seeded points say otherwise, the sentence names the resolutions that are on "Never", or is left out when none is.
- [ ] The text above the points no longer names a highest resolution. Beside the resolutions it says: "A resolution on Never is not fetched, and DMM replaces the copies it has of it."
- [ ] `docs/configuration.md` and `README.md` say that `MAX_RESOLUTION` sets only the points a new database starts with, and what to set instead. `env_differing` treats it as it treats `PREFER_HEVC`.
- [ ] Gate, commit.

### Task 2: remove the sleeping marks

**Files:** `src/picking.rs`, `src/store.rs`, `src/upgrade.rs`, `src/selection.rs`, `src/tasks.rs`, `src/account_move.rs`, their pages under `docs/`.

**Consumes:** Task 1, after which nothing sets or asks `over_the_cap` but the store.

- [ ] Remove `over_the_cap` from `PickRequest` and `SlotPick`, `take_pick_as_plain`, and the sleeping of marks (rulings 131, 141 to 144, 158, 159 and 161). A mark ends when its slot is written with another release or removed, as it did in a9f0de3. Compare with `git show a9f0de3:src/store.rs`, and keep what later commits fixed for every pick.
- [ ] A stored mark or request with `over_the_cap` in it still reads. Test both with the bytes a9f0de3 writes.
- [ ] Search `src/` and `docs/` for what is left of the limit: "above the limit", "highest resolution", "the cap", "over the cap", "stopgap". What remains is history or `MAX_RESOLUTION` as a seed.
- [ ] Run the simulation (`simulation.rs` and `simulation-doubled.rs` in `.superpowers/sdd/2026-12-23-points-without-the-switch/`, changed copies in this plan's workspace) with the limit as "Never" on 2160p and 1440p, no exception for picks above the limit, and libraries that hold picks of ruled-out kinds. Expected: the 13 named seeds, 11201, 20209 and 200 fresh libraries settle, no copy is deleted that ranks above the one kept, and nothing goes on the first day.
- [ ] Gate, commit.

### Task 3: check the whole branch

- [ ] One review of 202a4c7 to the head on two questions: what is moved or deleted, and the way from a9f0de3 and back with a real database.
- [ ] Fix what it finds, in one wave.
- [ ] `gate.sh --whole`, then the four live binaries once the owner lets hydra stop.
