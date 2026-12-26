# `languages.rs`

What the sound and subtitle languages of a file in the library mean.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`.
The module does no I/O: it takes the tracks `probe.rs` parsed and answers how the file counts.
Each check of a fetch stores the tracks it read (`acquire.md`), and the reading job stores those of the files no fetch checked (`language_check.md`).
The job counts what it finds for its log line.
The selection repoint, dedup, `observe`'s pack gate and an upgrade's prune ask what each file counts as before they compare quality (`selection.md`, `tasks.md`, `acquire.md`, `upgrade.md`).

## A reading

A `Reading` holds the tracks read from one file, when they were read (`at`), the file's size (`bytes`), when the upgrade engine last searched for a replacement and found nothing (`searched_at`), and what was read of its picture (`video`, `probe.md`).
`video` is `None` in a reading written before DMM read the picture.
Its tracks stay valid, so the file counts as before until it is read once more (rule 16 of the points design, `a_reading_from_before_is_still_judged_for_its_languages`).
`sound_read` says whether the tracks were read for the format and the channels of the sound too.
It is false in a reading written before DMM read those, whose tracks and video stay valid the same way until the file is read once more (rule 39 of the points design).
Such a second read that finds the same tracks leaves `at` as it was, since the languages were known from then on, and stores its own time in `last_read_at`.
`Reading::last_read` answers that time, or `at` where there is none, as in every row of 99f926c.
`commentary_read` says whether the tracks were read for which of them is a commentary (`probe.md`).
It is false in a reading written before DMM read that, and `Reading::may_hide_a_commentary` says whether the file is therefore read once more: an MKV with two sound tracks or more is.
A read for this that marks a track finds other tracks than before, so `at` becomes the time of that read, and an admin has the day from then to keep a dub that had passed by its commentary (`a_reading_for_a_commentary_starts_the_day_again_only_when_it_finds_one`).
`streams_read` says whether the streams were read for what the container leaves out: whether DD+ is Atmos, and the picture of HEVC (`probe.md`).
It is false in a reading written before DMM read them, and `Reading::may_hide_atmos` says whether the file is therefore read once more: an MKV with a DD+ track is, whatever its name says.
Until then a comparison waits for the file only while DD+ and DD+ Atmos have different points or one of them alone is on "Never" (`a_file_whose_dd_plus_may_be_atmos_is_read_again_and_waits_only_while_that_matters`).
So is an HEVC file whose reading holds no picture (`Reading::may_hide_its_picture`), and no comparison waits for that, since few of them are anything but SDR (`a_file_that_may_hide_its_picture_is_read_again_and_holds_nothing_back`).
The day an admin has to keep a dub goes by `at` (`Judged::settled_at`).
Whether the reading job is still going through a torrent, and which of two readings of one file is the newer, go by the last read.
A reading holds the tracks and not a verdict, so a changed setting, or a correction that moves the file to another title, needs no new read (rule 14).
A file whose tracks could not be parsed in three runs of the reading job in a row has a reading with no tracks (`language_check.md`).
The store keeps the readings in its `file_languages` table (`store.md`), and `Readings` is all of them, by lowercased hash, then path.
A row that does not decode is `None` there, and its file is `Due`.

## Which files are read

`files_to_read` gives the files of a torrent's record that the reading job reads for their languages, whether it has read them yet or not (rule 1).
Each is an MKV or MP4 placed as a film or on an episode, in a `Verified` record that counts and whose files are read.
A torrent DMM fetched that holds a single copy has none, because the check of its fetch read that copy.
When a reading of such a torrent does not decode and it has no other of that copy, the copy is read again (rule 11, `a_fetched_copy_whose_reading_does_not_decode_is_due`).
The copies are counted before the container is looked at, so in a fetched pack of one MKV and one AVI the MKV is read.

`files_to_see` gives those the job still has to read for their picture or their sound (rules 16 and 39 of the points design).
They are the same files and the single copies DMM fetched, each with no reading or with one that has no `video` or no `sound_read` (`a_file_is_due_for_its_picture_until_it_was_read_for_it`).
A file due for its sound alone holds a comparison back only while the sound can make a difference (`kinds_due`, below).
A file is never `Due` for its picture or its sound alone, so a fetched single counts as its fetch left it until the job reads it.
Then its languages are stored too, and it is judged by them like any other file.
It also gives the files whose DD+ may be Atmos and those that may hide a commentary or their picture.
Those hold back nothing, whatever the points are: until the read such a file counts by the reading it has, with every sound track as a sound of the film (`a_file_that_may_hide_a_commentary_is_read_again_and_holds_nothing_back`).
A release the upgrade pass has only staged is not in the library, and such a reading does not pass it (`Reading::judges_a_staged_file`, `upgrade.md`).

## A decision to keep a file

A `Keep` is an admin's decision to keep one file whatever its languages are (rules 33 to 37): the admin's id and name, when they decided, the file's size, the slots the decision has ended for (`ended_for`), and the slots its file was placed on when it was kept (`slots`, empty for none).
A pick ends a decision of a copy with no record by `slots`, since no record places the file (ruling AH, `upgrade.md`).
The store keeps them in its `kept_files` table, and `Keeps` is all of them, by lowercased hash, then path.
A row that does not decode is `None` there, and holds nothing: its file is judged as if nobody kept it, it holds back no pick and takes no slot, and a copy's page draws the file as one nobody keeps and says that whether it is kept could not be read (ruling AG of the unread-files plan, as refined).
Only the end of the decision deletes such a row.

`keep` is the one place that makes such a decision, from a copy's page.
It answers what it did (`KeepAnswer`): a copy the debrid service no longer lists, as the last scan cached its listing, and one with no record are kept by nothing, and nothing is written (`NotHeld`, ruling AI).
It holds `AppState::redundant_removal` from its reads to its last write, as dedup and the prunes after a swap hold it from their read of the keeps to their last delete, so no keep is written between such a read and its delete (`a_keep_waits_for_a_dedup_pass_that_is_deleting`).
A keep that waited for a pass which deleted the copy then finds no record and keeps nothing; otherwise the next pass reads the keep.
A mark as bad is written under the same lock, so under it `keep` reads the turned-away releases again and keeps no file the copy is now turned away for, as a whole or for every episode the file is placed on (rule 37, `a_keep_that_waited_keeps_no_file_marked_meanwhile`); with no file left it keeps nothing and answers `Marked`.
It writes a row for each file, with the admin's name, the time, the file's size and the slots it is placed on, and then gives each file the slots of its film or episodes (rule 34).
The rows come first, so a failure between the two is put right by the next selection repoint, which gives a kept file its slots too.
`slots_to_take` says which slots a keep takes, and the confirming screen draws from it too.
It takes none of a copy the library cannot serve from, by the selection repoint's own test: the record must be `Verified` with its files read (`selection::gives_servable_copies`), and the cached listing must hold the torrent, not hidden by repair, not lost at the debrid service and with a corrections row that decodes (`selection::servable_torrents`); a corrections table that cannot be read fails the call (`a_keep_takes_no_slot_it_cannot_serve_from`).
Nor does it take a slot of a title the record holds no copy of.
Nor does it take a slot the copy is turned away for, or one that names the copy already; for a film, a slot naming any file of the copy counts as the copy's.
`keep` writes an empty slot with `create_selection_if_absent` and moves a taken one with `repoint_selection_if`, so a slot that changed since it was read is left alone.
A slot whose copy was read within the idle window is left to the repoint, which waits for an idle library.
Only a row that cannot be written fails the call; a slot that cannot be read or written is logged at warn.
The slots move in the day after a language setting changed too, when no other slot moves, as a pick's do: a keep is an admin's decision, and not a judgement of languages.

`Judged::standing_unkept` is what a file counts as with no decision to keep it, which a page says beside a kept file and which it is judged by again once the decision ends (rule 37).

## How a file counts

`judge` takes the tracks, the language requirement of the title the file is placed on, and whether that title's languages were never fetched (`AcquisitionEngine::audio_unchecked`).
It runs `probe::verify`, the check a fetch gets, and turns the answer into a `Standing` (rule 12):

| Standing | When |
|---|---|
| `Passed { stated: true }` | the check passes and a sound track states a wanted language, or no sound language is asked for |
| `Passed { stated: false }` | the check passes only by a sound track that states no language, or by an assumed one |
| `WrongSound` | every sound track states a language the probe knows, and none is wanted |
| `Unchecked(Tracks)` | no track was read, or none of them is a sound track and a sound language is wanted |
| `Unchecked(LanguageUnknown)` | the title's languages were never fetched |
| `Unchecked(AssumedSound)` | no sound track passes, and at least one has an assumed language or a tag that names no language the probe knows |
| `Unchecked(Subtitles)` | the sound passes and the wanted subtitles are missing |

A file for which several rows hold gets `Unchecked(LanguageUnknown)` first, unless it has no tracks at all, and then the failure of its sound before that of its subtitles.

An assumed language is the English an MKV track has when it carries no language element (`Track::assumed`, `probe.md`).
Many old rips leave the element out whatever the language is, so such a track never makes the sound wrong (rule 13).

A tag names a language the probe knows when `probe::is_known_language_code` knows it and it is not `mul` (several languages), `und` (undetermined) or `zxx` (no speech).
Any other tag may stand for the wanted language: `fil` on a film TMDB lists as `tl`, the withdrawn `scr` for Croatian, `eng-us` in the old MKV element, or a private code such as `qaa`.
One such track is enough to leave a failing file unchecked, so a Russian dub with a music track tagged `zxx` is unchecked too, and so is a dub in a rare language outside the probe's tables, such as `haw`.
A fetch is stricter: `verify` still rejects a release for these tags.

A sound track in this table is one the film can be watched by (`Track::is_sound`).
A commentary is not, so its language neither makes a dub pass nor makes a file fail, and one that names no language leaves no dub in doubt (`a_commentary_says_nothing_of_the_language_of_the_film`).

`stated` is about the sound only: a subtitle track with no language passes, as it does for a fetch, and changes nothing else.

A silent title (TMDB's `xx`) asks for no sound language, so none of its copies has the wrong sound, whatever its tracks say.
The same holds for a title whose languages were fetched and which has none at TMDB.
Its copies pass with `stated: true`, because a fetch passes them too: counted as unchecked, a release that had just passed would be replaced again the next day.

`judge` never answers the other three standings.
`Due` is a file the job can read and has not (rule 16), `Kept` is one an admin keeps (rule 34), and `Unjudged` is one in a container the probe cannot parse, whose stored `quality.unverified` decides.

## Which sound track counts

`counted_track` picks the sound track a file's two rows of sound are taken from (rule 38 of the points design, `the_wanted_track_with_the_most_points_counts_for_the_file`, `a_file_counts_by_the_sound_of_its_wanted_track`).
Which one it is depends on the points, so it is picked again whenever a file is weighed, and nothing keeps the answer.
`Wanted` holds what the choice needs beside the tracks: the languages wanted of the title, from its request, its record or settings already resolved for it, and the points.
It looks at the tracks that state a wanted language, by the test `judge` uses for `stated`.
Where none does, it looks at those that state no language, an assumed one and a tag the probe does not know among them, and where there are none of those either, at all of them.
Of these the one with the most points for its format and its channels together counts, one with neither on "Never" before any other, and the first of equal ones.
What a format and a channel count are worth comes from `Points::of_a_track` (`points.md`).
A commentary is never looked at, so an AAC one keeps no DTS file from being ruled out (`a_commentary_has_no_points`).

A track counts as what the file says, with what the names add (rule 37, `a_name_adds_to_a_track_only_what_the_file_leaves_out`).
A track of TrueHD, DD+ or DTS is Atmos, DTS:X or DTS-HD MA when the names say so and the track does not deny it, and a track whose format or channels the file does not say has those of the names.
A name never turns one basic format into another.
Where a track of the file has the basic format the names give, they speak of that track, and add nothing to one of another format: with `TrueHD Atmos` in the name, a DD+ track beside the TrueHD one is DD+.
DTS is the exception, since names often give it beside TrueHD: `NamedSound::dts` keeps which kind of DTS they give, and every DTS track of the file is of that kind (`a_dts_track_is_of_the_kind_the_name_gives_beside_another_format`).
A track whose container says that it is DTS Express or DTS-HD HRA (`Track::plain_dts`) stays DTS.
A DD+ track whose sound says that it is no Atmos (`Track::plain_dd_plus`) stays DD+ in the same way (`the_sound_and_not_a_name_says_whether_dd_plus_is_atmos`).
The answer holds the track as it was read too, which says what came from a name.
A quality that has the sound of a track keeps what the names said beside it (`QualitySummary::named_sound`), so that judging it a second time picks the same track (`a_quality_judged_twice_counts_as_one_judged_once`).

## Which copy may replace which

`may_replace(new, old)` says whether a copy of standing `new` may make one of standing `old` redundant, quality aside.
The first line that applies decides:

1. A `WrongSound`, `Due` or `Kept` copy makes no other redundant (rules 16, 20 and 35).
2. Nothing makes a `Kept` copy redundant (rule 34).
3. Only a `Passed` copy makes a `WrongSound` one redundant (rule 18).
4. An `Unchecked` copy does not make a `Passed` one redundant, whatever their resolutions.
   Otherwise a 1080p file found to lack the wanted subtitles would cost the library a checked 720p copy.
5. A copy that passed with no stated language does not make one redundant whose wanted language is stated (rule 15).
6. Any other copy may.
   An `Unjudged` one, such as an AVI, may therefore still make a `Passed` one redundant, where the points say that a slot would leave the `Passed` one for it (`points::Weight::makes_redundant`, `tasks.md`).

## Which copy takes a slot

`takes_slot(new, cur)` says whether the standings of two files decide which of them serves a slot, and answers nothing when quality is to decide (`takes_slot_table`).
A `Kept` file takes the slot from any other and gives it to none (rule 34).
A `WrongSound` file takes no slot from another, and gives its own to any that is not `WrongSound` (rule 17).
A `Due` file takes no slot from a `Passed` one (rule 16).
Every other pair goes by quality, so a 1080p `Unchecked` copy takes the slot of a 720p `Passed` one, and `may_replace` keeps both.

## The library as judged

`Judged::of` judges every file of the counting records at once, from the stored readings, the decisions to keep and the current settings.
Each file is judged for the title it is placed on, with the languages of whichever copy of that title has the most of them, since the record of a torrent added by hand lacks them until they are fetched (`a_title_s_languages_come_from_any_copy_that_has_them`).

A file with a reading is judged by its tracks.
One without is judged by how it came:

- It is `Due` when `files_to_read` names it (`a_file_is_judged_by_its_tracks_and_is_due_without_a_reading`).
- The one copy of a torrent DMM fetched passed the check of its fetch, so it is `Passed { stated: true }`, or `Unchecked(Tracks)` when its quality is marked `unverified` (`a_file_the_job_does_not_read_is_judged_by_how_it_came`).
  A reading with no tracks says nothing against that check, so such a copy counts the same (`a_fetched_copy_read_with_no_tracks_counts_as_its_fetch_left_it`).
- Any other file is `Unjudged`.

The scan places the files of a new torrent a little after it arrives, and an upgrade's swap comes before that.
Until they are placed, a file with a reading is judged for the title the torrent was fetched for.
Every other MKV or MP4 in it is `Due`, unless the torrent was fetched for a film or a single episode and has no reading (`a_torrent_the_scan_has_not_placed_is_judged_by_what_was_read`).
So the files of a new pack that its check did not read cost no copy.

Under the sound setting `original`, a title with no `spoken_languages` has never had its languages fetched, and its record may lack a language it is spoken in.
`Judged` therefore counts a sound failure of such a title as `Unchecked(LanguageUnknown)`, and leaves a pass a pass (`a_sound_failure_waits_for_the_title_s_spoken_languages`).

A kept file is `Kept` for each slot its decision has not ended for, and is judged as any other for the rest (`a_kept_file_is_kept_for_the_slots_its_keep_has_not_ended_for`).
A decision to keep that does not decode keeps nothing, and its file is judged by its languages (ruling AG of the unread-files plan).
`holds_a_kept_file` answers for the whole torrent.
It also holds for a kept file placed on no title, so that its torrent is not removed.

`as_judged` gives a record whose files have `quality.unverified` set as their tracks say: false for `Passed`, true for `Unchecked`, and as recorded for the rest (rule 19).
The planners rank that copy of the record, and it is never written back (`as_judged_sets_only_what_the_tracks_answer`).
`file_as_judged` does the same for one file, which is how the files a torrent holds of one episode are weighed against each other (`selection::episode_file`, `selection.md`).
For that `Judged::with_slots` holds which of them each slot names, and `is_a_dub_by_its_path` which of them is a dub by its path.
`Judged::with_corrections` holds which files a person placed on their episodes, since the size of such a file says nothing of what it is (`is_placed_by_a_person`).

It also puts the kinds of `points.md` on each file's quality, a kept file's too (rules 14 and 15 of the points design):

- `codec` and `picture` are what was read from the file, and where the file says nothing what its own name, its folders' and the release's say, in that order (`the_file_wins_over_its_name`).
  Where neither its container nor its stream states a picture the file is SDR whatever its names say of HDR10, but for one whose names say Dolby Vision or HLG (`Video::unstated`, `a_stream_that_states_no_picture_is_sdr_but_for_what_it_can_leave_out`).
  A file that reads as HDR10 is HDR10+ when one of those names says so (`hdr10_is_hdr10_plus_when_the_name_says_so`).
- `sound` and `channels` are those of the track that counts (see "Which sound track counts").
  For a file that has no sound track or was not read they are what those names say, the nearest first (`a_quality_holds_the_sound_of_the_nearest_name`).
  `dts` always is what the names say.
- `image_resolution` is the resolution the size of the image stands for.
  `QualitySummary::kinds` counts it before the one of the names, which can be wrong, and so every comparison does, while `resolution` stays what a name gave (`the_size_of_the_picture_counts_before_the_resolution_of_a_name`).
- `kinds_due` is true for a file DMM still has to read for its picture (rule 19): one of `files_to_see` whose reading has no `video`, one of a `Pending` record, one placed since the standings were read, and a copy whose files are unread.
  While the points make a difference between two kinds of sound (`Points::sound_matters`), it is true as well for a file that was not read for its sound (rule 40, `a_file_waits_for_its_sound_only_while_that_can_make_a_difference`).
  While DD+ and DD+ Atmos differ (`Points::atmos_matters`), it is true for a file whose DD+ may be Atmos.
  `Reading::is_read_for` asks all of these of a reading.
  A file in a container DMM cannot read, and one it read and found nothing in, are not due.
  A file with no recorded quality keeps none while it is due, which counts as not read too (`points::Rank::due`), and gets one of unknown kinds once it is not, so it waits for nothing.

The points in this are those of the settings `Judged::of` was given.
`Judged::under` puts others in their place, for the screen that says what a change of the points does before it is saved (`ui.md`).

`as_the_file` gives the quality of one file of a torrent the scan has not placed yet, so that `observe` can weigh the file its check has just read (`acquire.md`).
`file_quality` gives that of a file of a release from its reading alone, for a staged release (`upgrade.md`).
A `FoundFile` keeps such a file with its reading, so that a release which was dropped for it is judged by the points of the day it is found again.
`as_read` gives a release a search found the kinds of its file, when DMM has read the release before (planning decision 9 and ruling 31 of the points plan, `a_release_found_again_counts_by_the_file_that_was_read`).
A search result that names a file takes the kinds of that file, or keeps those of its names when the file was not read: what DMM read of film A of a set says nothing of film B (`a_file_the_search_does_not_name_rules_nothing_out`).
One that names no file takes the codec and the picture of the files that were read when those are all alike, and its source stays its own (rule 15 of the points design).
It takes the resolution of their images when those are alike, and else keeps that of its name (`a_release_found_again_has_the_resolution_of_its_files`).
It takes the format and the channels of their sound in the same way, from the files read for that, whether or not their pictures are alike (`a_release_found_again_counts_by_the_sound_of_its_file`).
Its answer, a `KindsFrom`, says where those kinds come from, and `kinds_from` says the same of a file in the library; the pages show both (`ui.md`).
It has a `SaidBy` for the codec, the picture, the format of the sound and the channels:

- `TheFile`: DMM read it from the file.
- `TheFileInPart`: the file says it, and a name adds what the probe cannot tell: the plus of HDR10+ (rule 14 of the points design), or that TrueHD is Atmos and DTS is DTS:X or DTS-HD MA (rule 37). That DD+ is Atmos a name adds only where the file does not say whether it is: in an MKV not read for it or whose sound gave no answer, and in an MP4 without the flag.
- `TheName`: the file was not read for it, or left it out. An MKV can state its codec and nothing of its picture, and "Dolby Vision only" is then what its name says.
- `Nobody`: neither the file nor a name says it.

`sound_unread` says that the file was read, but by a build that did not read its sound (rule 39), so that a page says of its sound that it is not read yet and not that nothing states it.
Of several files of a release it holds only while none of them was read for its sound.
`has_the_file` is true when anything of the file counts, the size of the image among it.
Of several files that are all alike, what one of them leaves out counts as from its name.
`track_counted` gives the sound track a file of the library counts by, for its page, and `waits_for_its_sound_alone` whether the sound is all that is still to be read of it.

`states_the_language` is true for a file whose tracks state a wanted language, and the test of a file's name for a dub is then not made (rule 21).

`settled_at(now)` marks the files of torrents added by hand that were read with the wrong sound less than `SETTLE_SECS` (a day) before `now` (ruling AJ of the unread-files plan).
`newly_wrong` answers for one such file, and dedup and a swap's prune let no copy make it redundant until the day is over.
The copy's page offers "Keep this file anyway" only once the file is read, so the day gives an admin time to keep a dub somebody added on purpose.
Its slot still moves at once, and a copy DMM fetched is not held back.
`selection::DecidedTables::read` calls `settled_at`, and a `Judged` built without it holds nothing back.

`once_read` takes every file that waits to be read for one that was, of the kinds its names give and with languages that pass.
The Settings page uses it to say what can still happen to the library once the reading job is through it (ruling 64 of the points plan, `ui.md`), and the upgrade engine to ask whether a release would last before it is staged (`upgrade.md`); nothing is moved or removed by it.
For the same question `with_a_passed_release` adds the release to the standings, and `keep_only` leaves out the torrents that have no say in it.
`take_as` takes one file to be of a given codec, picture, sound or channel count, whatever was read of it, so the screen of the points can ask the scan's planner what plays once an unread file turns out to be of a kind on "Never".
`may_state_the_language` says whether a release may state a wanted language: it may, until DMM has read the file wanted and found that it passes without stating one.

## Waits

`settling` is true for `SETTLE_SECS` (a day) after the time it is given, that of a change of a language setting (rule 14) or of the points (`Store::settling` asks both).
`same_languages` says whether two sets of preferences want the same languages, and a save for which it says no stores the time of the change (`app_state.md`).
It compares the codes `probe::to_iso639_2` gives, so `en` and `eng` are one language while `zh` and `yue` are two, since a file that passes for `zh` can fail for `yue` (`a_change_of_the_code_is_a_change_of_language`).
`search_due` says whether a file with the wrong sound, or one read and found unchecked, is searched for again (rule 30, ruling AK of the unread-files plan): at once when it never was, `SEARCH_AGAIN_SECS` (a week) after a search that found nothing, or as soon as the day after a change is over.
A change counts only when its day was still running at the last search, or began after it: a later search already used the new setting.
`Judged::still_being_read` says whether the reading job is still going through a torrent: one of its files that nobody keeps is due a read, and one of its files was read last less than `HALF_READ_WAIT_SECS` (a day) ago (`a_file_of_a_pack_read_a_second_time_waits_for_the_rest`).
The upgrade pass then replaces none of its files for its sound, so a pack in the wrong language throughout is replaced by one pack (planning decision 3 of the unread-files plan, `a_torrent_is_still_being_read_for_a_day_after_its_newest_reading`).
`still_being_read_for_its_kinds` counts a file due for its picture alone too, or for its sound alone while that can make a difference, and the pass asks it for a file of a ruled-out kind (ruling 54 of the points plan, `upgrade.md`).
`was_read` says whether a file has a reading at all.

`languages::fixtures`, for tests only, builds the tracks and the readings the tests of other modules share.
