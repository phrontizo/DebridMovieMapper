# `languages.rs`

What the sound and subtitle languages of a file in the library mean.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`.
The module does no I/O: it takes the tracks `probe.rs` parsed and answers how the file counts.
No job uses it yet.

## A reading

A `Reading` holds the tracks read from one file, when they were read (`at`), the file's size (`bytes`) and when the upgrade engine last searched for a replacement and found nothing (`searched_at`).
It holds the tracks and not a verdict, so a changed setting, or a correction that moves the file to another title, needs no new read (rule 14).
A file whose tracks could not be parsed has a reading with no tracks.

## How a file counts

`judge` takes the tracks, the language requirement of the title the file is placed on, and whether that title's languages were never fetched (`AcquisitionEngine::audio_unchecked`).
It runs `probe::verify`, the check a fetch gets, and turns the answer into a `Standing` (rule 12):

| Standing | When |
|---|---|
| `Passed { stated: true }` | the check passes and a sound track states a wanted language, or no sound language is asked for |
| `Passed { stated: false }` | the check passes only by a sound track that states no language, or by an assumed one |
| `WrongSound` | every sound track states a language, and none is wanted |
| `Unchecked(Tracks)` | no track was read, or none of them is a sound track and a sound language is wanted |
| `Unchecked(LanguageUnknown)` | the title's languages were never fetched |
| `Unchecked(AssumedSound)` | no sound track passes, and at least one has an assumed language |
| `Unchecked(Subtitles)` | the sound passes and the wanted subtitles are missing |

A file for which several rows hold gets `Unchecked(LanguageUnknown)` first, unless it has no tracks at all, and then the failure of its sound before that of its subtitles.

An assumed language is the English an MKV track has when it carries no language element (`Track::assumed`, `probe.md`).
Many old rips leave the element out whatever the language is, so such a track never makes the sound wrong (rule 13).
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
4. A copy that passed with no stated language does not make one redundant whose wanted language is stated (rule 15).
5. Any other copy may.

## Waits

`settling` is true for `SETTLE_SECS` (a day) after a language setting changed (rule 14).
`search_due` says whether a file with the wrong sound is searched for again (rule 30): at once when it never was, `SEARCH_AGAIN_SECS` (a week) after a search that found nothing, or as soon as the day after a change is over.
A change counts only when its day was still running at the last search, or began after it: a later search already used the new setting.

`languages::fixtures`, for tests only, builds the tracks and the readings the tests of other modules share.
