# Points for sound and channels: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An admin gives points, or "Never", to sound formats and channel counts, and DMM ranks releases and copies by them too.

**Architecture:** `probe.rs` reads the format and the channels of each sound track, and `release.rs` finds both in names.
`languages.rs` picks the track that counts, since it knows the wanted languages, and hands its two kinds to the quality that `points.rs` compares.
`points.rs` gains two rows and stays the only place that compares.

**Tech stack:** Rust, tokio, redb through `Store`, serde, maud, Playwright in Docker.

**Spec:** `docs/superpowers/specs/2026-12-21-points-design.md`, rules 35 to 43, with rules 3, 6 to 8, 16, 19, 27, 29, 31 and 33. The owner approved it on 24 December 2026.

## Global constraints

- Those of `docs/superpowers/plans/2026-12-21-points.md` hold: test first, `gate.sh` before a commit, no new dependency, environment variable or `#[allow]`, schema version 10, no merge, push or deploy.
- Branch `sound`, started from `faults` once that is finished.
- With every new kind at 0 and none on "Never", no release is ranked, and no copy is replaced, moved, deleted or held back, in another way than before.
- The probe asks for no more bytes and no more requests than now.
- Records, readings and settings written by this build are read by 99f926c, and the other way round.
- Page wording follows `DESIGN.md`. New sentences there carry "(added with the build of 24 December 2026; the owner has not read it on the pages)".

## Review focus

- A film with a Russian TrueHD 7.1 track and an English DD stereo one, where English is wanted: it counts as DD and stereo.
- A file with a DTS track on "Never" beside an AAC track in the same language: it counts as AAC and is not ruled out.
- `HDTS`, `S05.1`, `DDP5.1`, `DDP5 1`, `AAC2 0`, `H.265.5.1`, `5.1.2024` and a title such as "Area 5.1" in names: only a real format or channel count is taken.
- A reading stored by 99f926c: its languages stay valid, `at` stays as it was after the second read, and the file is due for its sound.
- An admin who gives 7.1 its first points on a library that is half read: for a day nothing moves, and after it only read files are replaced or deleted for points.

### Task 1: read sound and channels from names and files

**Files:** `src/points.rs` (the two enums only), `src/release.rs`, `src/probe.rs`, `src/languages.rs`, `src/language_check.rs`, `src/store.rs`, `src/acquire.rs` where a check stores its tracks, their pages under `docs/`.

**Produces:**
- In `points.rs`: `enum Sound { TrueHdAtmos, DdPlusAtmos, DtsX, TrueHd, DtsHdMa, Lossless, DdPlus, Dts, Dd, Aac, Another }` and `enum Channels { SevenOne, FiveOne, Stereo, Mono }`, each with `ALL` in this order, and `Channels::of(count: u32) -> Option<Channels>`.
- `ReleaseInfo` and `QualitySummary` with `sound: Option<Sound>` and `channels: Option<Channels>`, `#[serde(default)]` in what is stored.
- `Track` with the format and the channel count the container gives, and a `Reading` that says whether it was read for its sound.
- `languages::counted_track(..)`, which rule 38 describes, given the points.

- [ ] Write failing tests for the names: a table of every format and channel count in the spellings found in the account (`EAC3 5.1`, `DDP5.1`, `DDP5 1`, `DD  5 1`, `DTS-HD.MA.5.1`, `DTS-HD-MA 5 1`, `TrueHD7 1`, `TrueHD.7.1.Atmos`, `DDPA5.1`, `AAC2 0`, `FLAC 2.0`, `Opus 5 1`, `AC3`, `6CH`), and of the names in the review focus that give none.
- [ ] Write failing tests for the files: MKV codec ids `A_AC3`, `A_EAC3`, `A_TRUEHD`, `A_DTS` with its variants, `A_AAC` with its variants, `A_FLAC`, `A_PCM/…`, `A_OPUS`, `A_MPEG/L3`; the `Channels` element, which is 1 when left out; MP4 entries `ac-3`, `ec-3` with its Atmos flag, `mp4a`, `alac`, `fLaC`, `Opus`; a track cut short.
- [ ] Write failing tests for rule 38 and for the fourth line of the review focus.
- [ ] Write the code. The reading job reads a file for its picture and its sound in one go.
- [ ] Gate, commit. Nothing compares by the new kinds yet.

### Task 2: count them

**Files:** `src/points.rs`, `src/settings.rs`, `src/release.rs`, `src/languages.rs`, `src/selection.rs`, `src/tasks.rs`, `src/upgrade.rs`, `src/ui/pages/settings/points.rs`, `src/ui/pages/releases.rs`, `src/ui/pages/copy.rs`, `src/ui/pages/title.rs`, `src/ui/browser.rs`, the specs under `ui-tests/` that name the points, `docs/clickthrough.md` (generated), `README.md`, `DESIGN.md`, `docs/configuration.md` and the pages under `docs/`.

**Consumes:** what Task 1 produces.

**Produces:** `Points` with fifteen more kinds, `Kinds` with `sound` and `channels`, `Points::parts` with six rows, and `Points::sound_matters(&self) -> bool` for rule 40.

- [ ] Write failing tests at the planners (slot, dedup, upgrade) for the review focus and for the third global constraint, the last over every kind that existed before.
- [ ] Write failing tests for rules 40, 41 and 43.
- [ ] Write the code. A release that was read is ranked by the track that counts, and one that promised more than its file holds is not fetched again (rule 17).
- [ ] The pages of rule 42. The group must stay usable on a phone with fifteen more rows and without a script.
- [ ] Run the simulation with sound and channels on names and files, at 0 and with points: the named seeds and 200 fresh libraries.
- [ ] Gate, commit.

### Task 3: checks

- [ ] A review of the branch, one part on what is moved or deleted and one on settings, readings and pages.
- [ ] `gate.sh --whole` and the four live binaries, once the owner lets hydra stop.
- [ ] A read of the sound of a few files in the owner's account by the probe, read-only, to compare format and channels with their names.
