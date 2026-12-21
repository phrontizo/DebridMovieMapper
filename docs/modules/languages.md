# `languages.rs`

What the sound and subtitle languages of a file in the library mean.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`.
The module does no I/O: it takes the tracks `probe.rs` parsed and answers how the file counts.
Each check of a fetch stores the tracks it read (`acquire.md`), and the reading job stores those of the files no fetch checked (`language_check.md`).
The job counts what it finds for its log line, and nothing else judges the stored tracks yet.

## A reading

A `Reading` holds the tracks read from one file, when they were read (`at`), the file's size (`bytes`) and when the upgrade engine last searched for a replacement and found nothing (`searched_at`).
It holds the tracks and not a verdict, so a changed setting, or a correction that moves the file to another title, needs no new read (rule 14).
A file whose tracks could not be parsed in three runs of the reading job in a row has a reading with no tracks (`language_check.md`).
The store keeps the readings in its `file_languages` table (`store.md`), and `Readings` is all of them, by lowercased hash, then path.

## Which files are read

`files_to_read` gives the files of a torrent's record that the reading job reads, whether it has read them yet or not (rule 1).
Each is an MKV or MP4 placed as a film or on an episode, in a `Verified` record that counts and whose files are read.
A torrent DMM fetched that holds a single copy has none, because the check of its fetch read that copy.
The copies are counted before the container is looked at, so in a fetched pack of one MKV and one AVI the MKV is read.

## A decision to keep a file

A `Keep` is an admin's decision to keep one file whatever its languages are (rules 33 to 37): the admin's id and name, when they decided, the file's size, and the slots the decision has ended for (`ended_for`).
The store keeps them in its `kept_files` table, and `Keeps` is all of them, by lowercased hash, then path.
A row that does not decode is `None` there, and its file counts as kept.
No page makes such a decision yet.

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

`stated` is about the sound only: a subtitle track with no language passes, as it does for a fetch, and changes nothing else.

A silent title (TMDB's `xx`) asks for no sound language, so none of its copies has the wrong sound, whatever its tracks say.
The same holds for a title whose languages were fetched and which has none at TMDB.
Its copies pass with `stated: true`, because a fetch passes them too: counted as unchecked, a release that had just passed would be replaced again the next day.

`judge` never answers the other three standings.
`Due` is a file the job can read and has not (rule 16), `Kept` is one an admin keeps (rule 34), and `Unjudged` is one in a container the probe cannot parse, whose stored `quality.unverified` decides.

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
   An `Unjudged` one, such as an AVI, may therefore still make a `Passed` one redundant.

## Waits

`settling` is true for `SETTLE_SECS` (a day) after a language setting changed (rule 14).
`same_languages` says whether two sets of preferences want the same languages, and a save for which it says no stores the time of the change (`app_state.md`).
It compares the codes `probe::to_iso639_2` gives, so `en` and `eng` are one language while `zh` and `yue` are two, since a file that passes for `zh` can fail for `yue` (`a_change_of_the_code_is_a_change_of_language`).
`search_due` says whether a file with the wrong sound is searched for again (rule 30): at once when it never was, `SEARCH_AGAIN_SECS` (a week) after a search that found nothing, or as soon as the day after a change is over.
A change counts only when its day was still running at the last search, or began after it: a later search already used the new setting.

`languages::fixtures`, for tests only, builds the tracks and the readings the tests of other modules share.
