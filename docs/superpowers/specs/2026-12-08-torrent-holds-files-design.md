# Stage 2, part 1: a torrent holds files

Status: approved by the owner, 10 December 2026.

## Why

Stage 2 of the watchlists design (`2026-11-28-watchlists-web-ui-design.md`, "Stages") starts from a change of model.
The owner decided it on 30 November 2026 and kept it first in the stage on 8 December 2026: "This is the correct design and matches the reality of torrents."

A torrent holds files.
Each file is a copy of a film, a copy of one or more episodes of a show, or a copy of nothing DMM can place.
The titles in one torrent need not be related.

Today DMM stores one identification and one owned record per torrent, so every torrent is one title's copy.
A torrent that holds several films is recorded as one of them.
The other films then sit in that film's folder, a play of any of them counts as a play of the recorded film, and a film DMM already holds inside such a torrent is fetched again when someone lists it.
The code works round the gap in the places that "What the model replaces" lists.

The rest of stage 2 is built on this part, because a re-match and the placing of a file ask the same question of one file.

## The parts of stage 2

Stage 2 is four parts, built in this order, each with a design of its own.

1. The model and its schema step, which this document designs.
2. Re-match of a wrongly placed file, film, show or episode.
3. The releases behind a title: the list, an admin's pick, a blacklisting by hand and "mark as bad".
4. The adoption of hand-added copies: their tracks read, their quality recorded and the first wave of upgrades paced.

The owner added a fifth part on 21 December 2026, the points an admin sets (`2026-12-21-points-design.md`).

This part is the largest of the four.
Every module that reads an owned record changes: the store, the scan and its mirror, identification, the tree, dedup, the list rules, the fetch and upgrade engines, the selection repoint, the account move, setup and the pages.

## Goals

- The stored record is the torrent: how it arrived, and what each of its files is a copy of.
- Every film in the library has a folder of its own under `Movies/`, whatever torrent its copy sits in, and a play counts for the film that was played.
- A title the library already holds inside another title's torrent is not fetched again.
- The rules for removal, dedup, upgrades, fetching and an account move are stated on the model, and the special cases go.
- DMM can fetch a film that is offered only inside a torrent of several films.
- One schema step carries the owner's database forward, and the tree it serves is the same after the step as before it.
- The same step removes the `Manual` kind of copy, the `InProgress` kind, the user name in a `Watchlist` entry and what is left of Trakt.

## Not goals

- Correcting a placement by hand, and a page for an item DMM could not place. That is part 2.
- The release list, a pick, a blacklisting by hand and "mark as bad", which are part 3. The blacklist stays as it is, except that the `MoviePack` reason goes.
- Reading the tracks of a hand-added copy and pacing its upgrades, which is part 4.
- A score or a threshold of confidence for an identification. Placing uses today's identification, and part 2 corrects what it gets wrong.
- Any kind of copy other than a film and an episode. The owner named music as a possible later addition; it would be a new kind of placement, and nothing here builds one.
- A change to how a season pack is upgraded or consolidated.

## What must not happen

- A torrent removed while it holds the only copy of a title that is kept.
- A title that only came along inside a fetched torrent put on a list by DMM, or a torrent kept for ever because of one.
- A file that plays today missing from the tree after the step, or a folder or file name changed for a torrent that holds one title.
- A hand-added torrent that holds a file DMM cannot place removed by dedup or by an upgrade.
- A database left half converted, or the old one lost.
- A torrent of several films fetched while a single-film release would do.
- One TMDB search per file of a season pack.

## The rules

### The record

1. DMM keeps one record for each torrent it counts as part of the library, under the torrent's hash.
   The record holds how the torrent arrived, when it was recorded, whether it is still coming in, and its video files.
2. A torrent arrived in one of two ways: DMM fetched it, or it was added at the debrid service directly.
   This takes the place of provenance.
   A torrent DMM fetched to replace a hand-added one is recorded as fetched, so a page no longer describes it as added directly.
3. The video files of a torrent are the files that can be shown today (`vfs::emittable_video_files`): held by the debrid service, a video, and no sample, trailer or extra.
   Each has one placement:
   - a copy of a film;
   - a copy of one or more episodes of a show;
   - a copy of nothing.
     Such a file can still belong beside a title, as a show's special that maps to no episode does, and the record then names that title.
4. Quality is recorded per copy.
   The films of one torrent no longer share one reading taken from the largest file.
5. A torrent holds a title when one of its files is a copy of the title or belongs beside it.
   The copies of a title are worked out from the records: every file placed on the film, or on an episode of the show, in any torrent.
   A title is in the library when a torrent in the account holds it.
6. A torrent DMM fetched records the title it was fetched for, and for a show the episode.
   Until the debrid service has all of it, it counts as a copy coming in for that title and for no other, and its files have no placement.
   Once it is complete its files are placed (rule 9) and the tree shows it while `observe` still checks it, as today.
   A copy `observe` has not settled counts for the list rules and for the pages as a `Pending` copy does today.
7. Every complete torrent the scan can read is placed and shown.
   One of which DMM can place no file gets a record too, and the pages show it as "Unmatched", as today.
   A hash that is blacklisted for any title and was added back by hand is shown as today and counts for nothing, as today: no rule fetches less because of it, and none removes it.
   The mirror's other refusals stay as they are: a hash removed within the listing's lag, one with an open staging intent, and a torrent that lists no video file.
8. A record keeps the name and year of each title it holds, so the tree builds from the records with TMDB out of reach and the cache of title records empty.

### Placing files

9. One routine places the files of every torrent, fetched or hand-added, when the scan first sees the torrent complete.
10. Files whose names point to the same title are identified together, with one TMDB search for the group.
    A file's name is taken as today (`identification::identification_name`): its own name when that names a title, else its nearest titled folder, else the torrent's name.
    The search and its scoring are today's.
    When every video file of a torrent falls in one group, the group is identified exactly as the torrent is today, with the same fallbacks: the torrent's name, then the bare file name (`identification::identification_names`).
    With several groups, a group whose own name finds nothing tries only its bare file name, because the torrent's name would place it on whatever the whole torrent is called.
11. Among the files of one torrent identified as the same film, the largest is the film's copy and the others are shown beside it.
12. Among the files identified as the same show, a file with episode codes is a copy of those episodes (`vfs::parse_se_all`).
    A file with no code is mapped to an episode as a fetched copy's is today (`vfs::codeless_episode_files`), in every torrent, so a hand-added copy is read the same way.
    A file that maps to nothing is shown beside the show.
13. For a torrent DMM fetched, the file it checked at the fetch is a copy of the title it was fetched for, whatever its name says, and so is every file whose name points to the same title as that file.
    This takes the place of the `authoritative_ids` table.
14. A file whose name identifies as nothing is a copy of nothing.
15. When a TMDB search fails while a torrent is being placed, the torrent is not recorded, and the scan tries again as it does today.
    Until then the scan shows it from memory, under a name taken from the torrent, as today.
16. Once DMM has placed a file it does not place it again.
    It reads a torrent's file list again only where it does today: when the cached list shows no video, and after a repair.
    A list that comes back empty changes nothing, so a lapsed TorBox entry keeps its placements.
    In a list that has files, a file not seen before is placed and one no longer listed is dropped.

### The tree

17. A film's folder shows the film's served copy, and the files shown beside that film in the same torrent.
    The `selection` slot of a film names a torrent and a file, and the tree now serves that file; today it reads only the torrent.
    With no slot the largest copy is served, as today.
18. A show's folder is built per file as today, from the placements.
    A file of another show in the same torrent goes under its own show.
19. A file that is a copy of nothing and belongs beside no title is shown in the folder of the largest placed file's title in its torrent.
    When no file of the torrent is placed, the torrent is shown as today, under a folder named from its own name.
20. For a torrent that holds one title the tree is the same as today's, folder for folder and file name for file name.
21. A play still counts for the title whose folder holds the file (`jellyfin_sync::titles_by_path`), which is now the film that was played.

### What keeps a torrent

22. A torrent is removed only whole.
23. A title is kept while it is on a list, while its delay after leaving its last list is still running, or while it waits to go on the designated user's list (rule 26).
24. The list rule removes a torrent when a title it holds has run out its delay and it holds no title that is kept.
    A title nobody lists therefore stays while a torrent that holds it is kept for another title, and the pages say so (rule 57).
    This takes the place of the exemption of a film with a multi-film copy.
25. A torrent that is in the debrid account and whose files DMM has not read yet is not removed by the list rule or by dedup.
    The record of a torrent that is no longer in the account is forgotten when the list rule removes a title it holds, as today.
26. When a torrent added directly brings into the library a title that is on no list and has no leaving time, the title goes on the designated user's list as today (`watchlist::assign_direct_adds`).
    This now holds for every title the torrent holds, so a hand-added torrent of 24 films makes 24 entries.
27. A title that is in the library only through torrents DMM fetched for other titles goes on nobody's list and gets no leaving time.
    It can be played, listing it fetches nothing, and starting to watch it puts it on that user's list by the existing rule.
    It keeps no torrent, and DMM fetches and upgrades nothing for it while nobody lists it.

### Dedup

28. Dedup compares the copies of one title as today, by quality, score, which is served and whether a copy is a dub.
    A film's copy inside a torrent of several films competes with a single-film copy like any other, and the better one is served.
29. A copy is needed when its title is kept and no kept copy in another torrent serves that film or episode at least as well.
30. Dedup removes a torrent when it holds a duplicate and none of its copies is needed.
    So a single-film copy goes when a torrent of several films serves its film at least as well, and that torrent goes once no kept title needs any of its copies.
31. A torrent that was added directly and holds a file DMM could not place is not removed by dedup, and it stays when an upgrade replaces one of its copies.
    Such a file is one whose name identifies as nothing (rule 14), or a show's file that maps to no episode (rule 12).
    A smaller file of a film that sits beside the film's copy (rule 11) is not one.
    The torrent still leaves by rule 24.
    This is the owner's rule that what DMM did not add and cannot identify stays in the account.
    A torrent DMM fetched has no such protection.

### Fetching

32. A title that is in the library is not fetched, whatever torrent holds its copy.
33. A release that holds several films is fetched for a film only when no single-film release will do: none passes the ranking's limits, or each that does was tried and rejected.
    An upgrade never fetches one.
34. When DMM fetches such a release it checks the listed film's file as it checks any fetched copy.
    That file is the one whose name identifies as the film, and `acquire` and `observe` must pick the same one; today both take the largest video.
    On TorBox the debrid service holds every file, so the other films come along: rule 9 places them and rule 27 covers their titles.
    On Real-Debrid DMM chooses which files the service holds, and a film fetch selects the listed film's file alone, as it selects one video today, so nothing comes along there.
35. DMM tells that a release holds several films from the search result where that shows it, and otherwise from the torrent's file list after the add.
    A release found to hold several films while single-film releases are still untried is removed from the debrid service again and set aside as a last resort.
    It is not refused for the title, as the `MoviePack` rejection refuses it today.
36. Whether a release holds several films is judged on its whole file list, before DMM selects anything: more than one feature-sized video.
    A torrent already in the account is judged by the files the debrid service holds of it.
    So on Real-Debrid a release of several films fetched under rule 34 is a single-film torrent once it is in the account.
    Today the two tests answer one question differently; here each answers its own.
37. A candidate whose torrent is already in the account is skipped as today.
    When that torrent holds a copy of the title, rule 32 has already answered.
38. When a settled torrent is found dead and reaped, every listed title that loses its only copy with it is fetched again, as the one recorded title is today.
    Nothing is fetched for a title nobody lists.

### Upgrades and the served copy

39. The upgrade pass works title by title as today, against the best copy of the title.
    A film whose copy sits in a torrent of several films is upgraded like any other film.
40. After a swap, the torrent that held the replaced copy is removed only when none of its copies is needed (rule 29) and rule 31 does not protect it.
    Otherwise only the slot moves.
41. The selection repoint may move a film's slot onto a file in a torrent of several films, and off one.

### A show whose episodes cannot be read

42. A torrent whose files are placed beside a show, with no episode read from any of them, is taken to supply the episodes DMM asks it for, as a copy of unknown coverage is today (`acquire::supplies_request`, `tasks::AssumedCoverage`).
    It holds the show (rule 5), so the show is in the library and the torrent leaves with it.
    Rule 12 leaves fewer such torrents, and part 2 lets an admin place their files.

### A move to another debrid account

43. A move asks the new account for a torrent once, whatever it holds, and counts it once.
    The count of copies of several films left in the old account goes, with its line on the Settings page.
44. A torrent is asked for when it holds a title that is on a list or waits for the designated user.
    This is today's rule that a leaving title's copy is not moved.
45. The record in the new account keeps how the torrent arrived and the placements and qualities it had, since the same hash holds the same files.
    While the new account is still bringing it in, it counts as a copy coming in for every title it holds, as a moved copy's episodes do today.
    `observe` checks it as it checks a fetched copy (rule 32 of the Settings design).
    A torrent with no copy to check is brought over unchecked; today it is given up.

### The schema step

46. One step takes a database from version 9 to version 10.
    It converts everything or nothing: after a crash at any point the database opens as version 9 and the step runs again from the start.
47. Before the step writes anything, DMM saves a copy of the version 9 file beside it.
    When the copy cannot be made, start-up fails and the file is left as it was.
    DMM never deletes the copy; the README says where it is and when it can go.
48. Each owned record becomes a torrent's record.
    It is recorded as fetched, for the title its request names, when its provenance holds a `Watchlist` or an `InProgress` entry, or when its hash has an `authoritative_ids` row.
    Only a fetch and an upgrade write that row, so a record with the row and an empty provenance is a replacement DMM fetched for a hand-added copy, which today reads as added directly.
    Every other record is recorded as added directly.
    A copy that an account move brought over has the row too, so a hand-added copy that was moved would be recorded as fetched; the owner's database holds no record of a move.
49. Its files come from the identification stored for the torrent, and they are placed by today's reading, so that rule 20 holds without a TMDB search.
    For a film's record the largest video is the film's copy and the others are beside it.
    For a show's record rule 12 places the files.
    Each copy takes the record's quality.
50. Two kinds of record are carried over with the title and the episodes the old record named and with their files unread, and the scan places their files by rule 9 when it next sees them.
    One is a record whose torrent has no stored file list; eight of the 409 records in the owner's database had none on 8 December 2026.
    The other is a film's record whose torrent holds several films (rule 36); the owner's database had none.
    A stored identification with no owned record, which is an unmatched torrent or one rule 7 says counts for nothing, is carried over as well, so the torrent stays in the tree.
    The owner's database had none of those either.
51. A film's slot that names a file other than the film's copy in its torrent is rewritten to name the copy.
52. The `owned_hashes` and `authoritative_ids` tables go.
    What the scan caches of a listed torrent stays under the provider's torrent id, without an identification.
53. The Trakt leftovers go: the `trakt_tokens` and `wanted` tables with their types, setup's import step and its page, and the `Trakt` origin of a list entry.
    An entry with that origin is rewritten as `Setup`; `watchlist::offered_as_finished` already treats the two alike.
    The warning at start-up for a `TRAKT_*` variable that is still set stays.
54. The `MoviePack` rows of the blacklist are deleted.
55. A stored account move is converted with the records.
56. With `Manual` gone, its four special cases go, and so does every citation of invariant M-1: dedup's keep, the upgrade pass's skip of the title, `acquire`'s kept record of a lapsed copy, and setup's suggestion of "keep forever".

### The pages

The pages never say "torrent".
They call a torrent that holds more than one title "a set".

57. A title that is on no list and stays because of rule 24 says why, in place of "Collection" and of "Leaving".
    Its card:

    ```
    Skyfall (2012)
    In a set with Quantum of Solace, so it stays
    ```

    When more than one other title of the set is kept, the card names none: "In a set of 24 films, so it stays".
    The title's page and the watchlist page say it as a sentence: "It is on no list, but stays: it is part of a set with Quantum of Solace, and leaves when that does."
    With several: "It is on no list, but stays: it is part of a set of 24 films, and leaves once none of them is on a list."
    A set that holds films and shows is "a set of 3 titles".
58. "What the library holds" on a title's page gives each copy a line as today, and adds what the record now knows:

    ```
    Film · 1080p WEB · fetched for a list
    Film · 1080p BluRay · part of a set of 24 films · came with Quantum of Solace
    Film · 1080p BluRay · part of a set of 24 films · added directly
    ```

    "fetched for a list" is said of a copy in a torrent DMM fetched for this title, "came with" of one in a torrent DMM fetched for another title, and "added directly" of one in a torrent added at the debrid service.
    Today the line of a hand-added copy ends after its quality.
59. A list entry that read "added from Trakt" reads "added when DMM was set up".
60. Setup loses its Trakt step.
    `DESIGN.md` gains the word "set" in its wording rules, marked as this design's until the owner has read the pages.

## What the model replaces

Line numbers are those of commit `2bfb60e`.

| Today | Where | Under the model |
|---|---|---|
| A film with a multi-film copy is never removed, and no title is while a listed copy of it is unidentified | `tasks.rs:3271-3298` | Rules 24 and 25 |
| The upgrade pass skips a film that has a multi-film copy | `upgrade.rs:1588-1597` | Rules 39 and 40 |
| Dedup keeps every multi-film copy and never lets one replace a single | `tasks.rs:2789-2816` | Rules 28 to 30 |
| A fetched release of several films is rejected as `MoviePack` | `acquire.rs:1537-1541`, `upgrade.rs:1794-1808` | Rules 33 to 36 |
| A move leaves a copy of several films out and counts it, and gives up a show copy with no episode known | `account_move.rs:201-221`, `694-700` | Rules 43 to 45 |
| A show copy that holds a file with no episode code is never removed or pruned | `tasks.rs:2007-2029`, `2845-2855`, `2898-2903`, `upgrade.rs:2722-2758` | Rules 12 and 31 |
| A film's slot never moves onto a multi-film copy or off one | `selection.rs:137-146`, `173-179` | Rule 41 |
| A film's folder shows one torrent and every video in it | `vfs.rs:848-911` | Rule 17 |
| The "Collection" status and its sentences | `ui/model.rs:960-963`, `ui/pages/watchlist.rs:823` | Rule 57 |
| The mirror's log line for a copy of several films | `tasks.rs:2331`, `2404-2409` | Gone |
| A candidate owned under another title is skipped as a possible misidentification | `acquire.rs:827-835` | Rules 32 and 37 |
| Several large videos with no episode code make a torrent "probably a show" | `identification.rs:1098-1121` | Rule 10: each group of names is judged by itself |
| A play is counted for the folder's title, which can be another film | `jellyfin_sync.rs:60-81` | Rule 21 |
| A mirror copy's quality is read from the largest file | `tasks.rs:1618-1674` | Rule 4 |
| Two tests of "several films" | `tasks.rs:1995`, `acquire.rs:415-422` | Rule 36 |
| A dead torrent's reap fetches one title again | `acquire.rs:1425-1452` | Rule 38 |
| The four `Manual` cases | `tasks.rs:2817-2822`, `2901-2903`, `upgrade.rs:265-273`, `acquire.rs:2107-2109`, `setup.rs:447` | Rule 56 |

The rule that a show copy with no episode read supplies whatever is asked of it stays, as rule 42.

## Approaches

### How the model is stored

1. One record per torrent, with its files inside. Chosen by the owner.
   The record is written and removed whole, as the torrent is, and "the copies of a title" becomes a view worked out from the records, which is how the code groups records today.
2. One row per file and a small row per torrent.
   A change to one file's placement is one small write, but a torrent's state is spread over many rows, and every add and removal has to keep them in step.
3. One record per torrent and title.
   It is the smallest change to today's code, since each record still names one title.
   The torrent itself has no record, its status is repeated per title, and a file placed on nothing has nowhere to live.

### A release of several films at a fetch

1. Fetched only when no single-film release will do. Chosen by the owner, who added that dedup then removes the single-film copies the torrent serves.
2. Ranked like any release, by the quality of the film's own file.
   It is the simplest rule, but listing one film can bring in 25 when such a release happens to score highest.
3. Still refused at a fetch.
   The model would then cover only what is added by hand.

### How it gets built

1. The schema step first, then one module at a time. Chosen by Claude.
   Until a module has moved it reads the per-title view of rule 5, and each special case goes in the commits that move its module, with the gate passing at every commit.
2. Both sets of tables kept in step while the modules move.
   A reviewer could compare old and new at each step, but two sources of truth can disagree, and the code that keeps them in step is thrown away at the end.
3. One change for the whole part.
   It cannot be reviewed task by task.

## Constraints

- redb 3.1.3 and no new dependency.
  A stored value is JSON with a default for every field added later, so parts 2 to 4 can add a field without a version step.
- A schema step runs at start-up on the raw database, before any `Store` exists, synchronously and without the network (`store::run_migrations`).
  The step cannot ask TMDB anything.
- Version 9 has never been in a release tag, and nobody but the owner runs a `v2` build, so the owner's database is the only version 9 one to carry forward.
  An older database climbs the existing ladder first.
- The part is built on its own branch from `v2` by subagents, Sonnet for mechanical work and Opus for work that needs judgement.
  It is built test first, with the gate before every commit and the documents in the same commit.
  hydra gets the build when the owner says so, once the part is whole.
- Three of the live test binaries add and delete torrents in the debrid account hydra uses, so the four live binaries run from this machine only while hydra's stack is stopped.
  A stop takes Jellyfin down too, so they do not run before every commit.
  They run after each task that changes what they exercise, and once more before the branch is merged.
  Every other commit gets the rest of the gate: the lint gate, `cargo test --locked` and the browser suite.
  This part changes what `lifecycle_test` exercises.
- Page wording follows `DESIGN.md`.

## How it is checked

- A test per rule, written first.
- A migration test that builds a version 9 file from raw tables, as the version 8 step's test does (`migrates_v7_db_flags_unverifiable_selected_files`).
  It holds a film, a show pack, a hand-added copy with a code-less file, a `Manual` record, an `InProgress` record, a `Trakt` entry, a `MoviePack` row and a record with no file list.
- A test that a step cut short leaves a database that opens as version 9.
- Rule 20 on a copy of the owner's database: the tree DMM builds from it before the step and after it is the same, path for path.
  The copy holds secrets, so it stays in a scratch folder and is deleted after the comparison.
- Fixtures for a torrent of several films added directly, one fetched for a single film, a torrent that holds episodes of two shows, and a film beside a file placed on nothing.
- The browser suite covers the new lines of the pages.

## What the later parts need from this one

- Part 2 needs the routine of rule 9 to place one file on a title an admin names.
  Every torrent has a record (rule 7), so an unmatched one can have a page.
  A placement made by hand must survive rule 16, and the record gains a mark for that then.
- Part 3 needs the copies of a title with their torrent and file (rule 5).
  A pick needs a mark on the torrent's record that dedup, the repoint and the upgrade pass honour.
  How a torrent arrived no longer passes to its replacement (rule 2), so such a mark cannot spread the way provenance did.
  The blacklist is per title and hash, and the mirror refuses a hash blacklisted for any title, which a blacklisting by hand of a torrent that holds several titles has to settle.
- Part 4 reads from rule 2 which torrents DMM never checked.
  A film that came along in a fetched torrent was not checked either (rule 34).

## Calls made while writing this

Each of these is Claude's, and the owner can overturn it.
A reviewer read the first draft as a builder and found places where a plan would have had to guess; the answers given are marked "after the review".

- Rule 2: two ways of arriving take the place of provenance, and rule 48 records a `Manual` copy with no `authoritative_ids` row as added directly.
- Rule 5, after the review: a file that belongs beside a title ties its torrent to that title, so a show pack with no episode read still leaves with its show. The stage's notes already say such a copy leaves with its title.
- Rule 6: a fetched torrent keeps the title it was fetched for after it settles.
- Rule 7: an unmatched torrent gets a record. After the review: a torrent the mirror refuses is shown as today and counts for nothing.
- Rule 10, after the review: the torrent's name is a fallback only when all its files form one group.
- Rule 11: of several files of one film in a torrent, the largest is the copy.
- Rule 16, after the review: DMM reads a file list again only where it does today, and an empty list drops nothing.
- Rule 31, after the review: which files count as ones DMM could not place. A second file of the same film does not, so a hand-added torrent that holds a film twice can be replaced by an upgrade; today it counts as a collection and is never touched.
- Rule 34, after the review: on Real-Debrid a film fetch selects the listed film's file alone, so a release of several films brings nothing along there.
- Rule 48, after the review: the `authoritative_ids` row tells a replacement DMM fetched from a hand-added copy.
- Rule 19: where a file placed on nothing is shown.
- Rules 23 to 27: what keeps a torrent, and that a title which only came along keeps none.
- Rule 26: a hand-added torrent puts each of its titles on the designated user's list. The owner saw this on 8 December 2026 and did not correct it.
- Rule 31: a fetched torrent that holds a file placed on nothing can be removed. Today a fetched show pack with an unmapped code-less file is never pruned.
- Rule 33: an upgrade never fetches a release of several films.
- Rule 35: such a release found while single-film ones remain is removed again and kept as a last resort.
- Rule 42: unknown coverage stays as it is.
- Rule 45: a torrent with nothing to check is brought over unchecked.
- Rule 47: the copy of the old database.
- Rule 50: a torrent of several films recorded under one film is placed again by the scan.
- Rule 53: an entry from Trakt becomes one made at setup, so 186 entries on hydra change their line (rule 59).
- Rules 57 and 58: the word "set", the sentences, and "added directly" on a hand-added copy's line.
- The order of building, under "Approaches".
- How often the live binaries run, under "Constraints".

## Decided by the owner

- 30 November 2026: the model; a torrent is removed only whole; a title nobody lists stays while its torrent is kept, with an attribution; what DMM did not add and cannot identify stays in the account; `Manual`, the Trakt leftovers, `InProgress` and the `Watchlist` user name go in the same schema step.
- 8 December 2026: the model stays in stage 2 and is built first.
- 8 December 2026: a release of several films is fetched only when no single-film release will do, and dedup then removes the single-film copies it serves.
- 8 December 2026: one record per torrent, with its files inside.
- 9 December 2026: the live binaries run while hydra's stack is stopped, and the owner added a stop and a start to hydra's command wrapper for it.
- 10 December 2026: the design is approved, and subagents build it, Sonnet for mechanical work and Opus for work that needs judgement.
- 12 December 2026: the takeover of a torrent that a listing missed, which the plan lists under "Left open when the branch was merged", is fixed when the next part is built.

## Left to the builder

- The names and the shape of the record and of a placement, and whether a title's IMDB id and languages stay on the torrent's record or move to the title's own.
- Where the placements of a torrent that counts for nothing (rule 7) are kept: in a record with a mark, or in the scan's cache.
- How the step is made all or nothing, and what the saved copy is called.
- How rule 35 reads a search result; `scraper.rs` already takes each result's file name and its index inside the torrent.
- Which copy `observe` checks in a torrent a move brought over.
- Whether rule 38 fetches at once or leaves it to the next reconcile run.
- The order in which the modules move.
- How the pages lay the new lines out, within `DESIGN.md`.
