# The faults left for later: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the small faults that the reviews of the points found and that were left until after the deploy.

**Architecture:** Every fix is local to the upgrade engine, dedup or the reading of a release.
`foresee(..).lasts(..)` in `src/upgrade.rs` stays the only question asked before anything is staged.

**Spec:** `docs/superpowers/specs/2026-12-21-points-design.md`; rule 12 is amended for item 2.

## Global constraints

- Those of `docs/superpowers/plans/2026-12-21-points.md` hold: test first, `gate.sh` before a commit, no new dependency, environment variable or `#[allow]`, schema version 10, no merge, push or deploy.
- Nothing is deleted, replaced or moved that the build on the live server (99f926c) would keep, except the picked copy of item 2.
- A pass asks the search no more often than now.
- Where an item turns out to be no fault, or its fix would cost more than it gives, the report says so with the evidence and the item is left.

### Task 1: the upgrade engine (branch `faults`)

**Files:** `src/upgrade.rs`, `src/tasks.rs`, `src/selection.rs`, `src/points.rs`, `src/languages.rs`, their pages under `docs/`.

- [ ] 1. The loop that replaces a pack's files with the wrong sound asks `lasts` before it stages, as the five other places do. In seed 31118 two releases are added and dropped every week. A file with the wrong sound is still replaced by any allowed release that would last.
- [ ] 2. A better copy beside a pick, as rule 12 now says. In seed 30117 a copy of 1,160 points goes beside a pick that a release of 1,110 points then replaces. Test a pick of an allowed kind and one of a kind on "Never"; a single, a pack and a film beside it; the copy there before the pick and after it; the pick's own swap whose delete was put off; a copy the pick passed over, which never takes the slot; and a neighbour that is unread, unchecked, a dub, of the wrong sound, turned away or itself on "Never", none of which takes the slot.
- [ ] 3. The pass asks about one candidate at a time, stops at the first it takes, and gives the runtime's thread back between two questions. The review's worst case (200 picked episodes on "Never" in 400 torrents) took 68 s in a release build against 4.4 s before, and held a thread for 0.5 s. Aim for a hold under 50 ms, and share what is worked out for one show between its episodes where that is simple. Report the numbers before and after.
- [ ] 4. The question uses the candidate's own hash, so a tie at equal points is decided as dedup decides it.
- [ ] 5. The question uses the size the search gives, so a clip in another torrent cannot seem to protect its own.
- [ ] 6. A release that turns out to state no language, and is dropped for a copy that stays, is not added again week after week: once its reading is stored, the question counts it as stating none.
- [ ] 7. A single or a film that the debrid service refuses with a 403 waits a week, as a pack does.
- [ ] 8. An unchecked file that only waits its week no longer holds its pack back when a pack is asked for, as a file of a ruled-out kind no longer does. `an_episode_left_out_for_another_reason_keeps_the_pack` cites ruling 53, which speaks of files whose slot is elsewhere; keep that part.
- [ ] Run the simulation (`simulation-second-run.rs`, `simulation-doubled-second-run.rs`, `simulation-left.rs`): the 13 named seeds, 11201, 20209, 30256, 30281, 30117 and 31118, and 200 fresh ones, half of them for 45 days.
- [ ] Gate, commit.

### Task 2: the smaller ones (branch `faults-b`, then onto `faults`)

**Files:** `src/tasks.rs`, `src/acquire.rs`, `src/upgrade.rs`, where each item leads, and their pages.

- [ ] 9. `copies_in` in `src/tasks.rs` never judges a torrent by a file the debrid service no longer lists, with TMDB down too. A torrent whose listed files are not known counts as unread and costs no copy its place.
- [ ] 10. A show whose search fails on every pass, and which has a turn for a release no longer offered, is not searched whole every day until the entry lapses. "Fix round 3" of the Task 4 review of 23 December names a cheap way out.
- [ ] 11. The log line about copies with nothing to replace them does not count releases that wait for their turn.
- [ ] 12. The line about waiting a day says "so no duplicate is deleted before" only when "Remove duplicates" is on.
- [ ] 13. The test that allows 8 days where 2 are needed allows 2.
- [ ] Gate, commit.

### Task 3: checks

- [ ] A review of both tasks, which asks what is now kept, moved or deleted that was not before.
- [ ] `gate.sh --whole` and the four live binaries, once the owner lets hydra stop.
