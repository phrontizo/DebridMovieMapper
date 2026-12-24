# Points an admin sets: design

Status: approved by the owner on 21 December 2026, and built.

This is stage 2, part 5 of `2026-11-28-watchlists-web-ui-design.md`, which the owner added on 21 December 2026.
It is built after part 4 (`2026-12-21-checking-unread-files-design.md`) and uses what that part stores.

## Why

DMM ranks releases by points that are fixed in the code.
An admin can only switch two of them on or off: HEVC (+5,000) and HDR (+3,000), and HDR and Dolby Vision count as one thing.

The owner watched *Gattaca* on a player that showed its Dolby Vision copy in bad colours, and had no way to tell DMM to prefer another kind.
Changing the points would not have been enough either, because they mostly order the releases DMM may fetch.
A copy in the library is replaced only by a higher resolution, or a higher source at the same resolution, that also has more points, and which of two copies stays is decided by resolution and then by source.

Counted by file name on hydra on 21 December 2026, 124 films hold 5 files in Dolby Vision, each with an HDR picture beside it, and 2 in HDR alone.
Episode files carry a name DMM gives them, so theirs cannot be counted this way.

## Goals

- An admin gives points, positive or negative, to each resolution, source, codec and kind of picture.
- The same points decide which release is fetched, which copy serves, which copy is replaced and which duplicate goes.
- An admin can rule a kind out.
- With the points DMM starts with, the library is treated almost as it is today.
- A mistyped number can be put back before it costs a copy.

## Non-goals

- Points per user, per title or per show.
- Points for sound formats, file size, seeders or release groups.
- Converting a picture. DMM serves the file as it is.
- Finding out what a player or a television supports.
- Points in the environment. `PREFER_HEVC` and `PREFER_HDR` go on seeding a new database, and no variable is added.

## Anti-goals

- A copy that is fetched for its points and then deleted by another rule, every day.
- A change of settings that replaces most of the library at once.
- A film with no copy at all, because its only copy is of a kind that was ruled out.

## Approaches

The owner was shown the choice between points for new releases only and points for the library too, and agreed to the second on 21 December 2026.

1. One total for everything (chosen). Every place that compares two copies or releases compares their points.
   It replaces the fixed order of resolution and source, so all the places that compare must change together.
2. Points for new releases only. It is a small change, but a copy already in the library stays whatever the admin sets.
3. The fixed order, with switches to avoid HDR and Dolby Vision. It would have solved *Gattaca* and nothing else the owner asked for.

Where a rule below says "my call", the owner has not decided it.
A ruling named by a number was made while the plan (`docs/superpowers/plans/2026-12-21-points.md`) was built, and the owner has not decided it either.

## The design

### The points

1. The Settings page has a group "Points", after "Quality".
   It has a whole number from -10,000 to 10,000 and a tick "Never" for each of these kinds:

   | | Kinds, with the points DMM starts with |
   |---|---|
   | Resolution | 2160p 2,160; 1440p 1,440; 1080p 1,080; 720p 720; 576p 576; 480p and lower 480 |
   | Source | Remux 80; BluRay 60; WEB 30; HDTV 10 |
   | Codec | HEVC 15; AV1 0; H.264 0; another 0 |
   | Picture | SDR 0; HDR10 0; HDR10+ 0; HLG 0; Dolby Vision with an HDR10 picture 0; Dolby Vision only 0 |

   2160p and 1440p start on "Never" (rule 26).

2. The group also holds "Replace a copy when another scores at least this much more", a whole number from 1 to 10,000 that starts at 20.
   The rules below call it the step.
3. The points of a release or a copy are the sum of its four kinds.
4. These numbers differ from the example the owner saw (HEVC 50, a step of 100), under which a BluRay would never have been replaced by a Remux.
   With HEVC at 15 and a step of 20, a better source replaces a copy of the same codec, and HEVC alone replaces nothing, as today (my call).
   Two things change:
   - When DMM fetches a title, a better source now comes before HEVC. Today a WEB release in HEVC comes before a BluRay in H.264, a BluRay in HEVC before a Remux in H.264, and HDTV in HEVC before WEB in H.264. New titles will therefore more often be Remuxes, which are large files.
   - A copy in HEVC is no longer replaced by one in H.264 of the next better source. Size and seeders can bring that about today.

   An admin who wants HEVC first gives it 35, and DMM then also replaces H.264 copies with HEVC ones of the same source.
5. The switches "HEVC" and "HDR" leave the page.
   A database where HEVC was off starts with 0 for it, and one where HDR was on starts with 4 for each HDR and Dolby Vision kind, so that HEVC and HDR together still stay under the step.
   The setting for the highest resolution leaves the page as well (rule 26).

### Kinds that are not known

6. A release whose name gives no codec counts as the lowest points of that row.
   One whose name says nothing of its picture counts as SDR until its file is read.
7. A copy or release whose resolution or source is not known counts as the lowest points in every row but the one of the two that is known (my call).
   A known one of the same resolution therefore never has fewer points, and at equal points the known one comes first.
   An unknown one never replaces a copy whose resolution and source are both known, as today.
8. "Never" rules out only what a name or a file says. A name that says nothing is not ruled out.

### What comes before the points

9. These stay as they are and are asked first: camera recordings, releases an admin turned away, the language checks of part 4, files an admin keeps, and whether a release is ready at the debrid service.
   A ready release is still taken before one that is not, whatever their points.
10. Among releases that are equally ready, one whose name gives only other languages comes after every one that does not, where today it loses 50,000 points (my call).
    So does a release whose file is under 50 MB, which also never replaces a copy; it is not dropped, since a short film can be that small (ruling 33).
11. Between releases of equal points, a known source comes first, and then today's sum decides: 2,000 for a file DMM can check, up to 3,000 for size and up to 2,000 for seeders.
    That sum never decides a replacement.
12. A pick is replaced as today: only by a release that was not passed over when it was picked, and then under rule 18.
    A pick of a kind ruled out is replaced by any such release that is not ruled out, whatever the points.
    The owner chose that for picks above the highest resolution, and I have applied it to every ruled-out kind (my call).
    A pick costs no better copy its place in the library once it has been swapped in (24 December 2026; the owner asked for the fault to be fixed, and the way is my call).
    The swap that brings a pick in removes the copies it replaces, as before.
    Afterwards neither dedup nor an upgrade deletes, on the ground that the pick holds the film or episode, a copy that would serve before the pick if there were no pick.
    When a release turns up that may replace the pick, and such a better copy is there already, DMM fetches nothing: the better copy takes the slot, the pick ends, and the picked copy can go as its duplicate.
    A better copy that the pick passed over stays as well, and it never takes the slot (my call).
    A copy that nobody has read yet is kept until it is read, and then judged (my call).

### Finding out the kind

13. Before DMM has a file, the kinds come from the release's name.
    Dolby Vision without a mention of HDR counts as "only" for a WEB release, and as "with an HDR10 picture" for a BluRay or Remux, whose discs always carry one (my call).
    A file whose own name gives no source or no mention of HDR takes them from its folder, then from its release (rulings 5 and 13).
    The source that decides it is the file's: a WEB file in a release named `DV BluRay` counts as "only", unless a name mentions HDR.
14. When DMM reads a file's tracks (part 4), it also reads the codec, the picture and the size of the image from the same bytes, at no extra request, and stores them with the languages.
    For Dolby Vision that is its profile and whether another picture is in the file.
    HDR10+ is not in the part DMM reads, so a file that reads as HDR10 is HDR10+ when its name says so, and its page then says that the plus came from the name.
15. What the file says wins over its name for the codec and the picture.
    A file that says nothing about them is judged by its own name, then its folders', then the release's.
    Resolution and source are found as today, from the release and the file's own name, whichever is lower. The size of the image is used only when no name gives a resolution (my call).
16. A file read before this build has no picture stored.
    It is read once more, and so is a fetched torrent with a single copy, both after every file that was never read (my call).
    That takes as many days in the background as the files due divided by 2,880: three to four for a library with season packs.
    A file due for its languages keeps its place before these until three tries got no answer, so one busy file cannot hold the pictures back (ruling 16).
    The languages stored for such a file stay valid meanwhile, so part 4 goes on as before.
17. A stored reading belongs to the release, so it is used wherever that release turns up again, in a search too.
    A release that is fetched or staged, read, and found to be of a ruled-out kind or not worth the step is dropped.
    From then on it is ranked by what its file says, so it is not fetched again for a name that promised more.
    Nothing is written on a list of bad releases, and when an admin changes the points it is judged by the new ones.
    A search result that names a file takes that file's reading; one that names none takes a codec and picture only where every reading of the release agrees (ruling 31).
    The upgrade engine passes over a release it could not use for the title for a week: one that was not ready, could not be read, was refused by the debrid service, or did not hold what was wanted (rulings 51, 55 and 57).
    A momentary fault counts only from the third time (rulings 61 and 62).
    A release dropped because removing duplicates would delete it again is tried again after a week too (ruling 78).
    A refusal of the release itself (403) counts as such a fault in a pass in which the debrid service took another release.
    These are kept in memory, so a restart clears them, and neither a pick nor the fetch of a missing title asks them.

### In the library

18. A copy is replaced by a ready release that passes its checks and scores at least the step more, whatever the two resolutions are.
    With the points DMM starts with, a lower resolution never wins: a step down costs at least 96 points, and the other kinds together give at most 85, or 89 where HDR was on.
19. No copy is replaced, deleted or moved out of its slot for its points before its own file and the other one have been read for their picture, or have been found unreadable (my call).
    A file in a container DMM cannot read, such as AVI, is judged by its name.
    So for the first three to four days after this build, few copies are replaced and few duplicates go.
    A copy with the wrong sound does not wait for this.
    The files of a copy still being checked, and one with no quality on record, count as not read (rulings 14 and 17).
    A file that never answers therefore holds its film back; the reading job's log counts such files (ruling 72).
20. A slot is served from the copy with the most points, and removing duplicates keeps that copy.
    At equal points a known copy comes before an unknown one, and then a checked one before an unchecked one.
    A slot leaves a checked copy for an unchecked one only when the unchecked one's resolution has more points, as today.
    Removing duplicates follows the same line: a file no check can pass, such as an AVI, costs a checked copy its place only where a slot would leave that copy for it (ruling 37, which narrows ruling H of part 4).
    A film no slot names is served by its points too (ruling 39), and an episode that one release holds twice gets a slot, so it is served by its points too.
    A file that holds less than a quarter as much of the episode as another one of its release, such as a clip about it, is never chosen, unless an admin keeps it or placed it there (rulings 119 and 125).
    It still keeps its release from being deleted for a copy it is better than and not far smaller than (ruling 126).
    A pick names the release, so its slot moves to a better file of that release (ruling 123).
    A copy that can never serve sets no bar for the release that replaces it, such as an AVI beside a checked copy, or a dub that was read (rulings 43 and 78); the copy that plays always does (ruling 50).
21. An unchecked copy is replaced by a checked release with at least as many points, and so is a copy whose resolution or source is not known by one with both known.
22. A copy of a ruled-out kind serves only when no other copy can, except one with the wrong sound or one an admin turned away, which rank below it.
    It sets no bar for the release that replaces it: any checked release that is not ruled out will do, and the copy stays until there is one.
    It still counts as owned, so its title is not fetched as missing.
23. Single episodes are gathered into a pack when no episode loses as much as the step, episodes of a ruled-out kind left aside.
    Splitting an episode off again needs the whole step, so a pack is not gathered and split in turn.
    An episode whose other copy ranks above the pack keeps its slot (ruling 38), and no episode goes to a worse source (ruling 41).
    No pack is searched for while a file of the season is still to be read (ruling 73).
24. A pack is replaced by another pack when every episode it serves either gains the step or is of a ruled-out kind.
    Otherwise its episodes are looked at one by one, as today.
    An episode whose slot names another copy in the account does not hold the pack back (ruling 53).
    The old pack then stays while its own file of that episode is unread or better than the copies left (ruling 76).
    A ruled-out file waits up to a day for the files of its pack that are still to be read (ruling 54).
25. In a pack that was added by hand and whose episodes have no slot, only episodes of a ruled-out kind are replaced, as part 4 does for the wrong sound.
    More points alone do not open such a pack, as today (my call).
    In a pack DMM fetched, an episode with no slot and no other copy counts as served by the pack, and is upgraded like the others (ruling 77).
26. There is no highest resolution any more: a resolution DMM should not fetch is on "Never" (the owner, 24 December 2026).
    The day before, the owner ended the switch "Replace copies above the highest resolution" (`ALLOW_RESOLUTION_DOWNGRADE`), so that such copies count by their points; a value still set or stored is ignored.
    The first start of this build sets every resolution above the stored limit to "Never", so DMM fetches what it fetched before.
    A new database takes the limit from `MAX_RESOLUTION`, which is read for nothing else, and without it starts with 2160p and 1440p on "Never".
    A copy of such a resolution is of a ruled-out kind, so rule 22 holds for it: any checked release that is allowed replaces it, a lower resolution too, and beside an allowed copy it goes as the duplicate.
    DMM can no longer keep the 2160p copies it has and fetch no new ones; the owner was told so and agreed.
    An admin who takes 2160p off "Never" and gives it fewer points than 1080p gets 1080p where it is ready, and 2160p where nothing else is.
    A resolution is ruled out by its kind, so a release named 1200p counts as 1080p, and one named 4320p as 2160p (my call).
    The record goes on holding a highest resolution for a build that goes back: the greatest of 720p, 1080p and 2160p that is not above the highest resolution without "Never", or 720p where there is none.
    A limit that differs from it when this build starts was set in the build before, and the resolutions between the two follow it: "Never" above the new limit, and none up to it.

### Changing the points

27. A change of the points, a "Never" or the step takes effect at once for what DMM fetches next.
    For a day, no copy in the library is replaced, deleted or moved out of its slot, as after a language change in part 4.
    Setting the old numbers back within the day leaves nothing behind.
    The first start of this build counts as such a change, since the order changes with it.
    Coming back to this build after an older one that saved the settings counts as one too, and a switch turned there is applied to the points kept: HDR off lowers only the HDR kinds above 0, and HDR on raises only those at 0 (rulings 19, 22 and 23).
28. From this build on, one upgrade pass replaces at most 20 copies for any reason, a pack counting as one (my call).
    Files with the wrong sound go first, then ruled-out kinds, then the other titles in the order of today, the one checked longest ago first.
    Part 4 limits only its own replacements. `UPGRADE_BUDGET_PER_TICK`, which limits how many titles a pass looks at, stays.
    A pass also stages at most 60 releases for any reason, adopted or not (ruling 1).
    At most 20 of them are releases that failed before, so that failing ones cannot hold back titles whose releases were never tried.
    A file of a ruled-out kind whose search found nothing waits a week, which a change of the points ends (ruling 3).
    Ordinary upgrades wait while there are 20 copies of the wrong sound or a ruled-out kind to replace each day (ruling 48).
29. Saving a change that affects copies in the library opens a confirming screen first. It says:
    - how many copies are of a kind now ruled out;
    - how many copies lose points, and how many gain;
    - how many titles will be served from another copy they already have, and how many duplicates will be deleted for it;
    - how many files have not been read yet and are counted by their names.

    It cannot say how many copies will be replaced, because that depends on the releases each search finds, and it says so.
    It counts what an earlier change still waits to do as well, and comes during the day of rule 27 whenever something will move or go (ruling 63).
    It says how much more can move or go once the unread files are read (ruling 64), and how many of the ruled-out copies DMM may replace (ruling 66).
    It also comes when a change can only raise what releases score, since DMM may then replace copies (ruling 65).
30. The points are never stored with a copy.
    They are worked out from its kinds whenever they are used, so no record needs rewriting after a change.

### On the pages

31. "How it scored" on a title's releases lists the four kinds with their points and the total, and says which kind rules a release out.
    A release with a stored reading says that its kinds come from the file.
    A ruled-out release keeps its points, with "(never)" at the kind (ruling 74), and its line of facts names the same kinds as the points (rulings 75 and 86).
32. A release of a ruled-out kind can still be picked, with "Pick anyway" and the sentence that DMM replaces it later.
    While the upgrade engine is off, the page says that DMM does not replace it (ruling 79).
33. A copy's page shows each file's kinds and points, and says when a kind came from the name only.
    Where the file gave only one of the codec and the picture, the page says which of the two came from the name (ruling 79).
34. Beside "Never" the page says that a title with no other release stays without a copy until one appears.
    Beside AV1 it says that many players cannot play it.

### Sound and channels

The owner asked for these on 24 December 2026 and approved rules 35 to 37, 39 and 41 the same day. The other rules here are my call.

35. The points have two more rows, after "Picture":

    | | Kinds, all of which start with 0 points |
    |---|---|
    | Sound | TrueHD Atmos; DD+ Atmos; DTS:X; TrueHD; DTS-HD MA; FLAC or PCM; DD+; DTS; DD; AAC; another |
    | Channels | 7.1 or more; 5.1; stereo; mono |

    They are part of the sum of rule 3, and each kind has a "Never" like the others.
    Eight or more channels count as 7.1, six and seven as 5.1, two to five as stereo.
36. Before DMM has a file, both come from the release's name, or from the file's own name where that says it.
    "Atmos" with no other format counts as TrueHD Atmos for a BluRay or Remux and as DD+ Atmos for anything else, and so does "DD Atmos".
    "DTS-HD" alone counts as DTS-HD MA, and DTS-HD HRA as DTS.
    A name that gives several formats counts as the first of them in the order of the table.
    A name that says nothing of one of the two counts as the lowest points of that row, as a codec does (rule 6), and is not ruled out (rule 8).
37. When DMM reads a file's tracks, it also reads the format and the number of channels of each sound track, from the same bytes.
    The file decides the basic format and the channels.
    It seldom says Atmos, DTS:X or DTS-HD MA, so a track of TrueHD, DD+ or DTS is one of these when the name says so.
    A name never turns one basic format into another.
    This holds for each track: a name counts as the first of its formats only until the file is read (rule 36), so with `DTS-HD.MA.TrueHD.7.1.Atmos` in the name the file's DTS track is DTS-HD MA (ruling 3 of the plan for sound and channels).
38. One track counts for the file, and both rows are taken from that track.
    Only the tracks in a language the settings want are looked at, by the test part 4 uses. Where none states such a language, the tracks that state none are looked at, and where there are none of those either, all of them.
    Of these the track with the most points for the two rows together counts, one with no kind on "Never" before any that has one.
    A file is therefore ruled out for its sound only when every track that is looked at is.
39. A file read before this build has no sound stored, so it is read once more, in the order and at the pace of rule 16.
40. Until then the file counts by its names.
    It is not replaced, deleted or moved out of its slot for its points before it has been read for its sound, as rule 19 says for the picture, but only while the two rows can make a difference: while two kinds of a row have different points, or one is on "Never".
    With the points DMM starts with nothing waits for the sound.
41. The first start of this build changes no points and starts no day of rest (rule 27), since every kind starts at 0.
42. The pages show the two rows wherever they show the others: in the group "Points", in "How it scored", on a copy's page and in the counts of the confirming screen (rules 29, 31 and 33).
    A copy's page says which of the two came from the name only, and that Atmos, DTS:X or DTS-HD MA did.
43. A build that goes back drops the points of the two rows when it saves its settings.
    This build then takes them from the points it kept beside the record (rule 27), where those have them.

## Left to the builder

- The layout of the group, within `DESIGN.md`. It must be usable on a phone and without a script.
- How the kinds are stored, as long as no schema version is needed.
- What happens to the `score` stored in a copy's quality, which nothing may use for a comparison once this is built.
  It holds the number the build before would have worked out, so that going back to that build costs no better copy; this build never reads it (ruling 32).
- Which file's reading stands for a release that holds several, as long as an episode is judged by its own file where that one was read.
- The order of the work, as long as no build between tasks compares copies one way in one place and another way elsewhere.
