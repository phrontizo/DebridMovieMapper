# Checking the files nobody has read: design

Status: approved by the owner on 21 December 2026.

This is stage 2, part 4 of `2026-11-28-watchlists-web-ui-design.md` ("Every hand-added copy is fully adopted"), widened by the owner on 21 December 2026 to the packs DMM fetched.

## Why

DMM checks the sound and subtitle languages of a release before the library takes it, by reading the tracks from the start of one file.
Two kinds of file escape that check.

- A copy somebody added to the debrid account by hand is never checked. The account mirror records an MKV or MP4 as fine without reading it.
- A pack DMM fetched is checked by one of its files, and a film that came along in another title's torrent is not checked at all.

The owner has had both failures in shows: a full season pack in Russian, and single episodes with the wrong sound.
Counted on hydra on 21 December 2026:

| | Added by hand | Fetched by DMM |
|---|---|---|
| Torrents | 63 | 345 |
| Torrents with several copies | 36 | 188 |
| Film and episode files in MKV or MP4 | 352 | 3,108 |
| Film and episode files in other containers | 0 | 56 |

## Goals

- Every film and episode file DMM can read has its tracks read once, whoever added the torrent.
- A file with the wrong sound is replaced by a checked release in the right language, and only that file: the rest of its pack keeps serving.
- An admin can see on a copy's page which languages each file has and what is wrong with it, and can keep the copy anyway.
- The first wave neither floods the debrid service nor replaces a large part of the library in a day.

## Non-goals

- Checking a file a second time. A file's bytes never change under the same hash.
- Reading containers the probe cannot parse, such as AVI. Such a file stays marked unchecked, as today.
- Judging picture or sound quality from the tracks. Only languages are judged.
- A page that lists every failing file in the library, and any new setting.
- Fetching a release that is not ready. The upgrade engine takes only ready releases, and that stays.
- Checking again a fetched torrent with a single copy, which was checked when it was fetched.

## Anti-goals

- A copy deleted because of a failed check with no checked copy to take its place.
- A file judged wrong on weak evidence. Where the tracks do not say what language they are in, the file is not treated as having the wrong sound.
- A loop: a release that is staged, rejected and staged again each day, or a pack that is split and folded back.
- A setting changed by mistake that leaves a lasting mark on the library.

## Approaches

The owner chose between three ways to do the checking.

1. A background job of its own (chosen). It reads a fixed number of files at a time and writes down what it read, and the daily upgrade pass acts on it. The reading is paced apart from the replacing, and dedup and the pages can use the results.
2. Checking inside the daily upgrade pass, title by title. There is less to build, but the pass would take hours on its first day and break off whenever something is played.
3. Checking a file the first time it is played. Nothing is read that nobody watches, but the wrong language is found by the person watching it.

They also decided these points, each from two or more options:

- A hand-added copy with the wrong sound is replaced, and stays if nothing better is found.
- Every episode file of a pack is checked, and only the failing ones are replaced.
- The packs DMM fetched are checked too, after the hand-added copies.
- An admin can keep a copy that fails the check (rules 33 to 38). Without that, a dub added on purpose would be replaced each time.
- A language setting changed later applies to the copies the library already has, a day later and at most 20 releases a day (rules 14 and 29). The other choice was to let a copy that had passed once stay.

Where a rule below says "my call", the owner has not decided it.
A ruling named by a letter was made while the plan (`docs/superpowers/plans/2026-12-21-checking-unread-files.md`) was built, and the owner has not decided it either.

## The design

### What is read

1. A file is due a read when all of these hold:
   - it is placed as a film or on an episode, its record counts, is `Verified` and has its files read;
   - its container is MKV or MP4;
   - DMM has no stored reading of it;
   - its torrent was added by hand, or holds more than one copy.
2. A file a correction later places, or a scan places for the first time, becomes due the same way.
3. A file whose title is leaving the library is passed over while it is leaving, and so is a copy the instant repair hides, one the debrid service does not list as finished, and one whose corrections cannot be read.

### The job

4. The job runs every 15 minutes and reads at most 30 files a run, one after another, through the same steps as a check of a fetch: resolve the address, read the start of the file, parse the tracks.
   On hydra the hand-added files take about 3 hours and the whole library about 29.
5. Files in hand-added torrents come first, then those of fetched torrents, the newest torrent first, so that a pack fetched today is read before it is watched (the order within fetched torrents is my call).
6. A read that gives no answer (the address does not resolve, the read is cut short) says nothing about the file.
   It is tried again on a later run, after the files not tried yet, and after three such tries it waits a day between tries.
   These counts need not survive a restart.
   A busy debrid service ends the run.
   A busy answer from the CDN (429) moves its file behind those not asked yet and counts for nothing else, and three files in a row with no answer end the run (rulings P and Q).
   A file whose tracks cannot be parsed is stored as a reading with no tracks only once three reads in three runs found that; until then it stays due, since one failed request inside the probe can look like a file without tracks (ruling O).
7. The job waits for the setup gate, does nothing on a suspect empty listing or while the debrid service or TMDB is not set up, holds `AppState::run_gate` for reading, and ends at its next file while an account move waits.
   It adds and deletes nothing, so it does not wait for an idle library, and its reads do not count as playback.
8. Each run that read something logs one line at info: how many files it read, how many have the wrong sound, how many lack the subtitles, and how many are still due.

### What is kept

9. A reading is kept under the torrent's hash and the file's path: when it was read, the language of each sound track and each subtitle track, and whether a sound track's language was stated or only assumed (rule 13).
   It lives in a table of its own, because a record is rewritten by corrections, by placing copies again and by account moves, and what a file holds outlives all three (my call).
   Real-Debrid and TorBox list one torrent's files under different paths, so an account move renames the readings as it already matches the files, by name and size.
   The account mirror renames them too, before it writes the record of a torrent added by hand to the new account, and leaves the torrent for its next pass while the decisions to keep cannot be renamed (ruling K).
   A decision to keep whose row does not decode keeps its old path, since it has no size to match by (ruling L).
10. The checks DMM already makes (`observe`, the upgrade's staging, a pick) store what they read in the same table, so a file is never read twice (my call).
    A torrent with a single copy fetched before this change has no reading and is not read for one.
11. A table that cannot be read, or a row that does not decode, counts as no reading.
    Nothing is deleted or replaced on the strength of it that run, and a row that does not decode is read again and rewritten.
    While the table cannot be read at all, no slot moves and dedup deletes nothing (ruling T).

### What a reading means

12. A file is judged as a fetch is (`probe::verify`), against the current sound and subtitle settings and the languages of the title it is placed on.
    Before it judges, the job fetches the title's languages from TMDB when they were never fetched, as the upgrade pass does; while TMDB cannot be reached, the title's files wait, and a title whose languages TMDB refuses is left unread and asked about daily (ruling N).

    | Result | When | What it counts as |
    |---|---|---|
    | Passed | the check passes | a checked copy, with the limit in rule 15 |
    | Wrong sound | every sound track states one language the probe knows, and none is wanted | below every other copy (rules 17 to 23) |
    | Unchecked | the wanted subtitles are missing; the sound fails only by an assumed language or by a track that names no one language; the file has no sound track, or its tracks cannot be parsed; or the wanted sound language is not known | an unchecked copy, as `quality.unverified` marks one today, with the limit in rule 16 |

    A file that fails for both sound and subtitles has the wrong sound.
    A track tagged `mul`, `mis`, `und` or `zxx`, or with a code the probe does not know, names no one language, so a sound failure beside one is unchecked; a check of a release DMM is about to take keeps its answers (ruling G).
    Under the sound setting `original`, a title whose languages were never fetched has no wanted sound language yet, and a title TMDB gives no language for passes with its language stated, as a fetch passes it (rulings F and I).
    An MKV or MP4 whose quality is marked unverified and that has no reading is unchecked too (ruling U).
13. An MKV sound track with no language element is English by the format's rule, and the probe reads it so.
    In a file already in the library that is weak evidence, since many old rips leave the element out whatever the language is.
    A file that fails only through such a track is therefore unchecked, and keeps its place until something at least as good turns up (my call).
    Checks of a release DMM is about to take are unchanged.
14. The stored languages are judged again whenever the result is used, against the settings and the title of that moment.
    So relaxing a setting lifts a failure at once, a file a correction moves to another title needs no new read, and a setting changed by mistake leaves nothing behind once it is put back.
    For a day after a language setting changes, nothing is replaced or deleted for its languages, so a mistake can be put back before it costs a copy.
    A change is one of the three-letter code, so `en` to `eng` is none and `zh` to `yue` is one (ruling J), and a change made before first-start setup is finished starts no day (ruling B).
15. The check passes a file when a sound track states no language, since the track may be the wanted one, and an MKV track with no language element passes as English.
    Such a copy stays a checked copy, or the engine would replace it daily with releases that pass the same way.
    It does not make a copy redundant whose wanted language is stated (my call, after the builder's check).
16. A file due a read, or one whose read has given no answer yet, keeps its rank of today with two limits (my call, after the builder's check).
    It makes no other copy redundant, and it takes no slot from a checked copy.
    Without them, dedup could delete a checked 720p copy in favour of a 1080p pack somebody just added, minutes before the job finds the pack is in Russian.
    An unchecked file never makes a checked copy redundant either, whatever their resolutions, though a higher resolution still takes the slot, so the library holds both until a checked copy replaces them (ruling H).
    A file the job never reads, such as an AVI, is not held back by this rule, and may still make a checked copy of a lower rank redundant, as today (ruling H).
    Part 5 narrows this: it does so only where a slot would leave the checked copy for it (ruling 37 in `2026-12-21-points-design.md`).

### A copy with the wrong sound

17. A film or episode copy with the wrong sound ranks below every other copy of that film or episode, whatever the resolutions, everywhere copies are compared: the selection repoint, dedup, the upgrade engine, a swap's prune and `observe`'s pack gate.
    It works there as a copy an admin turned away does, except in rules 18 and 19.
    A copy an admin turned away ranks below even this one, so a slot that only these two can serve goes to the wrong-sound copy.
18. It is deleted only when a checked copy of the same film or episode is present: one whose file passed a stored reading, or a fetched torrent with a single copy whose quality is not marked unverified.
    An unread or unchecked copy can take its slot and never makes it redundant.
    A whole torrent still goes only when none of its other copies is needed.
    A fetched torrent with a single copy and no stored reading counts as passed with its language stated.
    A copy in a torrent added by hand is deleted only once its reading is a day old, though its slot moves at once: rule 33 offers to keep a file only after it is read, and an admin needs that day to keep a dub somebody added on purpose (ruling AJ).
    After a swap, a copy other than the new one lets an old copy go only when it also serves the film or episode at least as well, as dedup compares them (ruling W).
19. It still counts as owned.
    The reconcile job and the episode monitor do not fetch the title or episode as missing: the upgrade engine replaces it.
20. It never makes another copy redundant, and it sets no bar for one: the upgrade engine compares a candidate with the title's other copies, or with a copy of unknown quality when there is none.
    So a 1080p file in Russian is replaced by a 720p release in the right language when that is the best one ready.
21. A copy above the resolution cap with the wrong sound is replaced whatever `ALLOW_RESOLUTION_DOWNGRADE` says, as a stopgap is.
    That setting protects a copy that is only too large (my call).
    Superseded on 23 December 2026 by rule 26 of the points design (`2026-12-21-points-design.md`): the setting is gone, and such a copy is compared by its points.
22. An admin's pick does not protect a file with the wrong sound: its mark holds nothing for that slot, as a mark on a turned-away copy holds nothing.
    A pick was checked by one file of its release, so this arises only for the other files of a picked pack (my call).
23. A film with no slot that several copies hold is served from the one with the most bytes.
    When that one has the wrong sound and another copy does not, DMM gives the film a slot on the best other copy.

### Replacing

24. The daily upgrade pass replaces files with the wrong sound, with the best ready release within the cap that passes its checks, staged as any upgrade is.
    A file that is unchecked is replaced by today's rule for unchecked copies: a checked release of at least the same score and resolution.
    When it is unchecked only for its subtitles or for an assumed language, the source tier may not drop either, so nobody loses picture to gain subtitles.
    A release that dedup would remove again for a copy the swap leaves is dropped after its check and before the swap, remembered for the title until a restart and not blacklisted, and the candidates after it are tried (ruling V).
    An episode with the wrong sound is not searched for when the selection repoint would move its slot to, or make it on, a file without the wrong sound, a file that carries it after another of its episodes included (rulings X and Y).
25. The pass visits titles with a wrong-sound file first, then the other titles needing attention, then the rest.
26. A pack whose every copy has the wrong sound is replaced by a pack first, along the path that replaces a pack above the cap.
    When no pack is ready, its episodes are replaced one at a time, as they are in any other pack.
    A pack that covers several seasons, and one that rule 31 keeps from being deleted, go one episode at a time from the start: after a swap such a pack is still there, and a new one would be staged for it every day.
    The shortcut that gives up on a pack when its worst file finds nothing better does not apply to files with the wrong sound: each is searched for.
27. An episode of a hand-added pack usually has no slot, because the mirror writes none, and the upgrade pass leaves such a pack alone today.
    A failing file whose episode has no slot counts as serving it, so it is replaced and the slot then names the new copy.
    The pack's other episodes are left as they are today: this opens the pack to no ordinary upgrade.
28. A pack that replaces or merges copies has every file it would put in a slot read before the swap, and every one must pass, as the one file read today must.
    This covers consolidation as well as rule 26.
    With one file read, consolidation could trade twenty checked episodes for a pack with one in Russian, which the job would then split again.
    A pack with a file that has the wrong sound or lacks the wanted subtitles is deleted and blacklisted, one with a file that cannot be parsed is deleted and not blacklisted, and a read that gives no answer defers the pack (my call).
    Every other file the pack places on an episode is read before the swap too, so nothing it brings stays due, but only the files in a slot must pass; one outside every slot that fails costs the pack nothing (ruling Z).
    A pack deleted for a file that cannot be parsed is not staged again for that season until a restart (ruling AA).
    A pack deferred for a read with no answer, or for a copy being played, waits alone: the visit goes on to its wrong files one at a time and to the show's other episodes (ruling AC).
    Consolidation takes no pack for a season whose every aired episode is kept, since a pack with no slots is a copy dedup never removes (ruling AB).
29. One pass adopts at most 20 releases in place of wrong-sound or unchecked files, a pack counting as one, and leaves the rest for the next day.
    Ordinary upgrades do not count towards it, and a pass that has reached it carries on with them.
    The adds have a cap of their own: a pass stages at most 60 releases for such files, adopted or not, since each candidate that fails is added and deleted (ruling AK).
30. A wrong-sound file whose search found nothing it could take is searched for again after a week, and as soon as the day in rule 14 is over when a language setting changes (my call; the pass runs daily, and hydra has no upgrade budget).
    So is a file read and found unchecked when it sets the bar of a film, of an episode held alone, or of an episode a pack serves; consolidation notes none (ruling AK).
    A release whose check gives no answer on three passes is passed over for the title until a restart, and the releases below it are tried; otherwise it would be added and deleted every day (ruling AL).
31. What protects a torrent today still does: one added by hand that holds a file DMM could not place, and a set DMM could not split, are never deleted by an upgrade or by dedup.
    Their slot moves and the torrent stays.
    A torrent being played is left alone, and a title nobody lists that only came along is not upgraded, though its file is read.
32. While the upgrade engine is off, files are read and slots still move between copies the library has, and nothing is fetched.

### Keeping a copy anyway

33. On a copy's page, an admin can keep a file that fails the check, or every failing file of the copy at once: "Keep this file anyway" and "Keep this copy anyway".
    Each opens a confirming screen that says what it does, as "Mark as bad" does, and is offered only for a file with the wrong sound or without the wanted subtitles.
34. A kept file is not judged for its languages, and it holds the slots of its film or episodes as a pick holds one, taking them from another copy if need be.
    The upgrade engine does not replace it, consolidation leaves its episodes out, and neither dedup nor a swap's prune deletes its torrent (my call: a kept dub in 720p would otherwise be replaced the next day by any 1080p release in the set language).
35. It makes no other copy redundant, so keeping a file deletes nothing.
36. The decision is stored with the admin's name and the date under the torrent's hash and the file's path, and outlives the record as a correction does, so a copy removed and added back is still kept.
    An account move renames it with the readings (rule 9).
    While the stored decisions cannot be read, no copy is replaced or deleted for its languages.
    A decision whose row does not decode keeps nothing, holds no pick back and no slot, and its file is judged by its languages (ruling AG).
37. "Stop keeping it" ends it, and the file is judged again from its stored languages.
    Picking another release for the film or episode ends it for that slot, and so does marking the file or the copy as bad, or turning the release away for that film or episode (ruling AF).
    A pick ends it only once the pick's slot is written, so a pick that failed costs no decision (ruling AE).
    A pick ends the decisions on the slots it takes whether or not the kept copy is in the account; a decision records the slots its file was placed on when it was written, for a copy that has no record (ruling AH).
38. The list rule is unchanged: a kept copy goes with its title once nobody lists it.

### Pages

39. On a copy's page, each film or episode file says what it holds: "Sound: English, Russian. Subtitles: English."
    A track with no stated language is "not stated", and a file with no subtitle tracks says "No subtitles."
    A file due a read says "DMM has not checked its languages yet."
    A file with two episodes is shown by what it counts as for its first slot that a decision to keep does not hold (ruling D).
40. A failing file says so in one more sentence, in the words the pages already use:
    - "Its sound is not in the language set. DMM replaces it when it finds a better release."
    - "It has no subtitles in the language set. DMM replaces it when it finds one with the same picture or better."
    - with the upgrade engine off, the first sentence of either alone, and so for a title the pass leaves alone for the lists (one that is leaving, or that only came along) and while the lists cannot be read (ruling AD);
    - for a kept file, "Kept by Alex on 3 Dec, though its sound is not in the language set." or "Kept by Alex on 3 Dec, though it has no subtitles in the language set."
    - for a file whose decision to keep does not decode, its lines as for a file not kept, then "Whether this file is kept could not be read." (rulings E and AG).
41. The wording follows DESIGN.md, and each new sentence there carries the "owner has not read it" mark.

## Constraints

- Every rule in CLAUDE.md's "Rules that hold across modules", above all: nothing adds a hash already in the account; destructive passes wait for an idle library; every delete claims its release first; the upgrade engine adopts only `VerifyResult::Pass`.
- Schema v10 stays. New tables are created on open, and any new field carries `#[serde(default)]`.
- No new dependency and no new setting. The numbers in rules 4, 6, 14, 29 and 30 are constants.
- Logs name a release by its first eight characters and never carry a token or a CDN address.
- Tests call no live service. The probe integration test may read one file of the *Sintel* torrent it already adds.
- `docs/design/account-mirror.md` says a mirrored MKV or MP4 "is assumed fine", because flagging it would churn the whole library. That changes with this build: it is assumed fine only until it is read.

## Left to the builder

- The names of the module and the tables, and the shape of a reading and of a decision to keep.
- How rule 17 reaches the comparing code: beside `selection::Decided`, which already carries the turned-away copies to all of it, is the obvious place.
- Whether a reading is removed when its torrent has been gone for a long time.
- How rule 30's waits are stored.
- Which existing functions of `observe` and the upgrade's staging hand over the tracks they read.
