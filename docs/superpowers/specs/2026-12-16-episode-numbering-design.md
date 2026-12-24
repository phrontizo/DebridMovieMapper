# Episode numbering and picks above the cap: design

Status: approved by the owner on 16 December 2026.

## Why

DMM numbers a show's episodes as TMDB does, because Jellyfin's Shows library takes its seasons and episodes from TheMovieDb and the pages, the watch sync and the slots all follow it.
The release search (Torrentio) and most release names follow IMDb's numbering instead, which is Netflix's for shows Netflix carries.
Where the two disagree, DMM searches for the wrong episode and places files in the wrong slots.

Money Heist shows both failures.
TMDB has 3 seasons of 15, 16 and 10 episodes; IMDb has 5 seasons of 13, 9, 8, 8 and 10.
A search for TMDB's S03E09 (Part 5, episode 9) asks Torrentio for S03E09, which in IMDb's numbering does not exist, and finds one complete-series pack instead of the dozens of releases filed under S05E09.
Hydra serves Money Heist as S01 (15 files), S02 (9 files) and S03 (8 files): the S02 and S03 files are probably Netflix's Parts 2 and 3, sitting in the TMDB slots of Part 3 and Part 4's first half.

The owner also wants an admin to be able to pick a release above the resolution cap when nothing within it will do, as a stopgap the upgrade engine replaces later.

## Goals

- A search for a show's episode uses the numbering the search uses, wherever DMM can know it.
- Episode numbers read from release file names are turned into TMDB's numbering before they become slots, wherever DMM can tell which numbering a release uses.
- Copies already in the library are placed again once a show's translation is known, so hydra's Money Heist ends up in the right slots.
- A title TMDB gives no IMDb id can still be searched, when Cinemeta can name its IMDb id with certainty.
- An admin can pick a release that is above the resolution cap and is dropped for nothing else, and the upgrade engine replaces that copy with a release within the cap once one turns up.

## Non-goals

- Changing the numbering Jellyfin, the pages or the slots use: TMDB stays the numbering of record.
- Scene-numbering maps (TheXEM, Sonarr's services), absolute anime numbering and AniDB.
  TheXEM has no entry for Money Heist, and Sonarr's own TVDB numbering matches TMDB's here, so neither would help with the motivating case.
- Placing a different cut of a season.
  Netflix re-edited Money Heist's Parts 1 and 2 into 22 episodes where TMDB has the Spanish TV cut's 15, and no translation turns one cut into the other.
- Replacing Torrentio, or using Cinemeta for names, posters or anything a page shows.
- Using Torrentio's own file match (each stream names the file it matched) to decide a release's numbering.

## Anti-goals

- A translation that moves files into slots DMM cannot justify. Where the data is missing or a release fits no numbering cleanly, DMM does exactly what it does today.
- A deletion caused by placing copies again. A re-placing writes placements and slots and deletes nothing, and no pass deletes a copy because a re-placing left it holding no episode.
- Depending on Cinemeta being up. Cinemeta is Stremio's free public service, with no published terms and no guarantee; while it fails, DMM keeps the last translation it stored, or behaves as today if it has none.
- A page that mentions IMDb or Cinemeta (DESIGN.md). Pages say "the search".

## Approaches

The owner chose between three sources for the translation.

1. Cinemeta's per-episode TMDB ids (chosen).
   Cinemeta (`https://cinemeta-live.strem.io/meta/series/<imdb id>.json`) lists a show's episodes in IMDb's numbering, and each carries `moviedb_id`, the id of the TMDB episode it is.
   Checked on 16 December 2026 against TMDB for Money Heist: all 26 episodes of Parts 3 to 5 point to the right TMDB episode with the same air date, and none of the 22 Netflix-cut episodes of Parts 1 and 2 points to a TMDB episode, which is correct.
2. Matching by air date: weaker, because Netflix releases a whole season on one day, so only the order inside a season tells episodes apart.
3. TMDB's alternative orderings (episode groups): Money Heist has three of the same type ("Original Parts", "Netflix Parts (edited version)", "Italian Parts") and nothing says which the search follows.

For a season where the two numberings hold different cuts (Money Heist's Parts 1 and 2), the owner chose between fetching its episodes as today, accepting that a Netflix-cut episode fills the TMDB episode of the same number, and not fetching them one by one at all; they chose to fetch as today (rules 5 and 8).

For the pick above the cap the owner chose between keeping the copy until an admin picks again, and letting the upgrade engine replace it; they chose replacement.

## The design

### The translation

1. For a show with an IMDb id, DMM reads Cinemeta's episode list and keeps, for each IMDb episode, the TMDB episode it is, or none.
   TMDB episode ids are turned into TMDB (season, episode) from TMDB's season reads, which already fetch every episode of a season.
2. The translation is stored with the title's record and has its own fetched time.
   Cinemeta is read for every show with an IMDb id when its record is made and when it is refreshed (`titles.rs`, every 7 days and by the daily refresh): one read per show.
   TMDB's seasons are read for their episode ids only when Cinemeta's episode counts per season differ from TMDB's; when they match, the show is stored as numbered alike (rule 4) without those reads (the builder's check found the cost of reading every season of every show not worth it; my call).
   A failed Cinemeta read keeps the stored translation and is retried at the next refresh; a Cinemeta answer that does not decode is treated as a failed read.
   A show Cinemeta answers 404 for keeps a translation stored under the same IMDb id and is read again in a day (changed while building: a show does not vanish from Cinemeta, and dropping the translation would move its files).
   The IMDb id is the one a fetch searches by, an owned copy's before the title record's (settled while building: with two orders, the search and the reading of file names could follow different records).
3. A translation is used only if it is consistent: no two IMDb episodes name the same TMDB episode, and at least one names an episode TMDB has.
   An id TMDB does not list means the IMDb episode has no TMDB counterpart: Cinemeta gives Money Heist's 22 Netflix-cut episodes such ids (corrected while planning; the first wording would have refused Money Heist's own translation).
   An inconsistent translation is logged once at warn and not used.
   One stored before it under the same IMDb id stays in use, and the show is read again in a day (changed while building: one bad answer, such as an episode listed twice, would otherwise move the show's files back to the wrong slots).
   A record that names another show's TMDB id is refused before the season counts are compared, since two shows can have the same counts.
4. A show whose translation maps no IMDb episode to a different TMDB (season, episode) is the common case and changes nothing.

### Searching

5. Every search for an episode goes through one function that turns a TMDB (season, episode) into the numbers the search asks for: the IMDb episode whose TMDB episode it is, or the same numbers when the show has no usable translation or the TMDB episode has no IMDb counterpart.
   This covers the reconcile run, the episode monitor, the release list, the pick job, every upgrade search and the title page's availability check.
6. A search for a season (`(season, 1)` in the upgrade's pack searches) asks for the IMDb season that holds that TMDB season's first episode.
   A TMDB season whose episodes lie in more than one IMDb season cannot be filled by one pack: consolidation leaves such a season as it is, and the over-ceiling pack correction does not run for it.

### Reading file names

7. One function reads a release's episode numbers for a title, and every place where a release's file names become slots goes through it: the placing (`schema_v10::show_placements`), the title check (`acquire::title_check`), the upgrade's staging and pack checks, and the pick's files.
   `vfs::parse_se_all` stays the one parser of episode codes; this function decides what the parsed numbers mean.
   The tree serves a file whose numbers were translated under a name built from its placement, in TMDB's numbering, as it already serves a corrected file (`vfs.rs`, `renumbered`), whichever file-name setting is in force.
   The Jellyfin watch sync then reads TMDB's numbers from every served name and needs no translation of its own (my call, after the builder's check).
8. A release is read in one numbering for all its files, by the first of these that applies:
   - with no usable translation for the title, the numbers are TMDB's, as today;
   - if any file's numbers name an episode TMDB has and IMDb does not, the numbers are TMDB's;
   - if every file's numbers name an IMDb episode, TMDB does not have one of the numbers, and one of them (the same or another) has a different number at TMDB, the numbers are IMDb's, whatever the release was fetched for;
   - a release DMM fetched for a TMDB episode that has no IMDb counterpart (its record's `fetched_for`, or the request a check runs against) was found by a search in TMDB's numbers, so the numbers are TMDB's, as today;
   - if every file's numbers name an IMDb episode, the numbers are IMDb's;
   - otherwise the numbers are TMDB's, as today.

   In IMDb's numbering each number is translated, and a file whose IMDb episode has no TMDB counterpart is not placed.
   The files' own numbers come before what the release was fetched for because of complete sets (corrected while building; the first wording had them the other way round).
   A set of Money Heist fetched for S01E01, which has no IMDb counterpart, holds seasons 4 and 5, which TMDB does not have; read in TMDB's numbering, its Part 3 would be served as Part 5.
   They come first only when translating would move a file.
   A pack of another cut that only has more episodes than TMDB's puts no file in a wrong slot when it is read as named, and the owner chose to accept such packs.

   Where DMM has only a release's name (`release::holds_of`, the release list's season line and the "several seasons" refusal), the name's season numbers are read by the same rule, and "several seasons" is judged on the TMDB seasons they translate to: a Money Heist release named "S03-S04" is all in TMDB's season 2 and counts as one season (my call).
9. A correction outranks this reading, as it outranks file names today (`corrections::checked_file`).
   An admin fixes a misread release with "Correct" on its copy page.

### Placing copies again

10. When a show's translation is first stored, or changes, each copy holding that title is placed again from its stored file list, corrections first, in one pass.
11. A slot whose copy no longer supplies its episode is cleared, and the repoint and the episode monitor fill it as they fill any empty slot.
    Nothing keyed by a TMDB episode follows a moved file: watch state, turned-away rows and fetch marks stay on their episode, because each says something about that episode, and a turned-away row stays true when its release turns out to hold another episode.
    A pick whose slot is cleared this way ends, as a pick ends when its copy is removed (part 3, rule 20).
    The re-placing is a placement write and slot clears, not a correction (my call, after the builder's check).
12. A re-placing deletes nothing.
    A copy left holding no episode of a title stays in the account, and no pass removes it for that reason: the list rule, dedup and the upgrade's prunes treat it as they treat a copy that is not identified yet.
13. The title's page shows a copy that holds the title but no episode of it once, in a sentence of its own, so an admin can correct it.

### Missing IMDb ids

14. When TMDB gives a title no IMDb id, DMM searches Cinemeta's catalogue by the title's name (`https://v3-cinemeta.strem.io/catalog/<movie|series>/top/search=<name>.json`) and reads the record of up to the first three results.
    It takes an IMDb id only from a record whose `moviedb_id` is this title's TMDB id.
    Search results carry no TMDB id, so each candidate costs one record read.
15. An IMDb id found this way is stored as one TMDB gave would be, and ends the title's "Cannot be fetched" mark at the next run.
    A Cinemeta failure records nothing, as a TMDB failure does today.
16. When the IMDb id TMDB gives leads to a Cinemeta record naming a different TMDB id, DMM logs it once at warn and keeps TMDB's id.

### Picking above the cap

Superseded on 24 December 2026 by rules 26 and 32 of the points design (`2026-12-21-points-design.md`): there is no cap, and a release of a resolution on "Never" is picked as one of any other ruled-out kind.

17. A release the hard filters drop only for being above the resolution cap gets "Pick anyway" in the release list, for admins.
    A camera recording, a release with no seeders and a release holding several seasons stay unpickable.
18. The dropped line names both resolutions: "2160p, above the 1080p limit set in Settings", replacing "Above the highest resolution (2160p)", which named the release's resolution as if it were the limit.
19. The pick request records that it goes over the cap (a new `#[serde(default)]` field), and the pick job accepts the hash if the search that runs then still offers it and drops it for the cap alone.
    The probe must pass, as for every pick.
20. A picked copy above the cap is a stopgap.
    The upgrade engine replaces it with the best ready release within the cap that passes its checks, staged as the engine stages any upgrade, whether or not `ALLOW_RESOLUTION_DOWNGRADE` is on, and never with a release the pick passed over (ready only: my call, after the builder's check).
    This replaces rule 19 of the part 3 design for picks made with "Pick anyway"; a pick that went over the cap because the cap was lowered later keeps rule 19.
    Superseded where it names `ALLOW_RESOLUTION_DOWNGRADE` on 23 December 2026 by rule 26 of the points design (`2026-12-21-points-design.md`): that setting is gone.
21. Dedup and the repoint treat the copy as any pick (part 3, rule 18).

### Pages

22. When the search numbers the episode in view differently, the release list says so once: "The search knows this episode as S05E09."
23. Page wording follows DESIGN.md: DMM acts, "the library", "the search", no IMDb, no Cinemeta.

## Constraints

- Every rule in CLAUDE.md's "Rules that hold across modules", above all: nothing adds a hash already in the account; the idle rules for destructive passes; the setup gate; a suspect empty listing; a set DMM could not split is never removed.
- Schema v10 stays: new fields carry only `#[serde(default)]`, and a new table is created on open.
- No new dependency; the Cinemeta client is built as the TMDB client is, with a timeout, paced requests and retries that honour `Retry-After`, and a base URL a test can point at a loopback fixture.
- Logs name a release by its first eight characters (`mapper::short_hash`) and never carry a token; Cinemeta needs no key.
- Tests never call Cinemeta, TMDB or Torrentio; a live check of Money Heist's translation may be added as an ignored, read-only test.
- If a setting is added (for example the Cinemeta base URL), it goes through `settings.rs`, `compose.yml`, `docs/configuration.md` and the README table.

## Left to the builder

- Where the translation lives in the record and its exact shape, provided rules 2 to 4 hold.
- The module layout; a `cinemeta.rs` client and a numbering module are the obvious split.
- How the pass in rule 10 is scheduled, provided it runs once per changed translation, holds `run_gate` like the other runs that write slots, and waits for the setup gate.
- The release list's layout for "Pick anyway" and the sentence of rule 22, inside DESIGN.md.
