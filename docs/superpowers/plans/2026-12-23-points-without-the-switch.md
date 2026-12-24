# Points without the downgrade switch: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A copy above the highest resolution is compared by its points like any other, and the eight faults left over from the points are fixed.

**Architecture:** The switch and every branch that asks it go, so `points.rs` alone ranks a copy whatever its resolution.
`max_resolution` stays a filter on candidates.
The other fixes are local: what a name or file says, the order of a title's copies, and what one upgrade pass spends its adds on.

**Tech stack:** Rust, tokio, redb through `Store`, serde, maud, Playwright in Docker.

**Spec:** `docs/superpowers/specs/2026-12-21-points-design.md`, rules 12, 13, 14, 17, 20, 22, 26 and 28 as amended on 23 December 2026. The owner approved the changes that day.

## Global constraints

- Those of `docs/superpowers/plans/2026-12-21-points.md` hold: branch `points`, test first, `gate.sh` before a commit, no new dependency, environment variable or `#[allow]`, schema version 10, no merge, push or deploy.
- A settings record written by either build is read by the other. `UpgradeSettings` is `#[serde(default)]`, so the field can go.
- No release above `max_resolution` is ever staged or fetched, except by a pick.
- A file with the wrong sound, a kept file, a turned-away release and the day after a changed setting come before points, as they do now.
- A pick above the highest resolution is replaced by any release within it that is not ruled out and was not passed over, whatever the points (rule 12), and never at the cost of a better copy of the title (`points::stays_above`).
- An assertion that states the switch's behaviour changes with rule 26, and the report names each such test. No other assertion is weakened.

## Review focus

- A film with a 2160p and a 1080p copy under a limit of 1080p: the slot, dedup and the upgrade pass must name the same copy, for starting points, for 2160p at "Never" and for 2160p below 1080p.
- A season whose old pack is above the limit and whose singles are within it: no episode may lose points, and a second pass must change nothing.
- A pick above the limit beside a copy within it: the pick goes once, and no loop follows.
- A settings form posted from a page opened before the update, which still carries `allow_resolution_downgrade`: it saves as before, without the field.
- A pass in which every add is refused: no release is remembered as failing.

### Task 1: compare a copy above the highest resolution by its points

**Files:** `src/points.rs`, `src/upgrade.rs`, `src/selection.rs`, `src/tasks.rs`, `src/settings.rs`, `src/config.rs`, `src/ui/pages/settings.rs`, `src/ui/pages/settings/points.rs`, `src/ui/pages/setup/connections.rs`, `src/ui/browser.rs`, `ui-tests/specs/settings.spec.js`, `ui-tests/specs/title.spec.js`, `docs/clickthrough.md` (generated), `compose.yml`, `README.md`, `DESIGN.md`, `CLAUDE.md`, and the pages under `docs/` that name the switch.

**Produces:** `points::improvement(current, candidate, prefs)` without a case for a `current` above the limit; a pick above it handled as a copy of a ruled-out kind is. No `allow_resolution_downgrade` or `DeletingSwitch::ResolutionDowngrade` is left in `src/`.

- [ ] Write failing tests for the first four lines of the review focus, at the planners: `selection`, `tasks` (dedup) and `upgrade`.
- [ ] Remove the switch, `RepointRules` where nothing else needs it, `served_slot_is_retained_over_ceiling`, the exclusion in `supersede_hashes`, and `correct_over_ceiling_packs` where the ordinary pack path now covers it. Keep what rule 12 needs for picks.
- [ ] Let `bar`, `set_no_bar`, `best_within` and `is_unknown_quality` rank a copy above the limit by its points.
- [ ] Give the hint of the highest resolution these words: "It limits what DMM fetches. When you raise it, the upgrade engine can replace copies with ones of a higher resolution, and deletes the copies it replaces. When you lower it, the copies you have above the new limit are still compared by their points, so they stay until a release within the limit scores enough more. To have them replaced, set their resolution to Never under the points."
- [ ] Say in `docs/configuration.md` and `README.md` that `ALLOW_RESOLUTION_DOWNGRADE` is no longer read and what to set instead.
- [ ] Run the simulation of the final review (`.superpowers/sdd/2026-12-21-points/final-B-simulation.rs`) without its exception for JB3. Expected: every named seed and 300 fresh libraries settle, with no copy deleted that ranks above the one kept.
- [ ] Gate, commit.

### Task 2: say what a name and a file say

**Files:** `src/release.rs`, `src/languages.rs`, `src/ui/pages/releases.rs`, `src/ui/pages/copy.rs`, their pages under `docs/modules/`, `DESIGN.md` where it quotes a sentence.

- [ ] A release of 1200p or 4320p names one resolution in its facts line, in its score and in the filter's words. Test all three together, read and unread.
- [ ] `Show.S01.DV.BluRay/Show.S01E01.WEB-DL.mkv` has the picture `DolbyVisionOnly`; the same with `HDR` in either name, or with no source in the file's name, has `DolbyVisionWithHdr10`.
- [ ] A file read as HDR10 whose name says HDR10+ says "From the file itself, but the plus of HDR10+ from its name only." on both pages. With the codec from the name too it says both.
- [ ] Gate, commit.

### Task 3: put the copy that plays first

**Files:** `src/selection.rs`, `src/ui/pages/title.rs`, `src/vfs.rs`, `src/tasks.rs` where the VFS is built, their pages under `docs/modules/`.

- [ ] `CopyOrder` asks "one passed" for each slot: a show whose season 1 copy passed and whose season 2 copy is due does not put the season 2 copy behind.
- [ ] A dub by its name (`Candidate::is_a_dub`) comes after a copy that is none, as a slot would have it.
- [ ] A copy the instant repair hides (`RepairManager::hidden_torrent_ids`) comes after those that can play, and is still listed.
- [ ] Two files of a show shown under one name with no slot for either: the one of the greater `points::Rank` is shown, its reading and "Never" included; a slot's file still wins, and names in their original form still keep the larger torrent's.
- [ ] Gate, commit.

### Task 4: keep failing releases from holding back the others

**Files:** `src/upgrade.rs`, `src/app_state.rs`, `docs/modules/upgrade.md`.

- [ ] Remember in memory each release that failed in the upgrade pass, for the title it was tried for, for 30 days after its last failure or until it passes. The week of rule 17 stays as it is.
- [ ] One pass stages at most 20 such releases (`RETRIES_PER_PASS`), out of its 60. One over that is passed over for this visit, its title is not noted as searched in vain, and the title's other releases are tried.
- [ ] A 403 to an add counts as a momentary fault once the pass ends, and only when another add of the same pass was taken.
- [ ] Test: 240 films whose releases always fail, ahead of one with a good release, one pass a day. The good film is replaced within 7 passes, also when the failing ones are 240 episodes of one show and when they answer 403 while others are taken.
- [ ] Gate, commit.

### Task 5: the controller's checks

- [ ] One review of the whole range by a fresh reviewer, with the simulation.
- [ ] `gate.sh --whole`, and the four live binaries with hydra stopped, within the owner's leave.
- [ ] Report to the owner and wait for the word to merge.
