# Identification

## Identification scoring

`identification.rs` cleans filenames extensively before TMDB lookup.
A ` - NN` episode number that ends the name (the anime form `Show - 12 (1080p)`, `Show.Name - 101`, optionally `Ep`-prefixed or `v2`-suffixed, never a 19xx/20xx year, a single digit, or a number followed by a bracketed release year: `Prefix - 21 (2008)` is a numeric film title, kept with its year) and an `Ep01`/`Ep 5` marker end the title, so the episode number never reaches the TMDB query.
Shows vs. movies are guessed from file structure (`is_show_guess`): an episode marker (SxxEyy, NxM, `Season N`, the trailing ` - NN` / ` - EpNN` episode number `trailing_episode_number` reads, as in `[Group] Show - 12 (1080p).mkv`, …) in any selected file name makes it a show, otherwise more than one selected video of at least 100 MB does, so a sample or extra doesn't count.
Names are tried in order (`identification_names`): the largest selected video file's name when it names a title of its own (`names_a_title`), else its nearest folder that names one, else the torrent name (`identification_name`, shared with the acquisition title check); then the torrent name; then the file name.
A file name with no title of its own (`S04E09 - Episode Title.mkv`) is searched last because what `clean_name` leaves of it is the episode title.
A torrent identified under the earlier first-name rule keeps that title while its record names it (until the torrent leaves the account).
A short all-digit title that comes with a release year (`9.2009.1080p.BluRay.mkv`) is searched (`is_generic_title_given_year`), and the short-title rule accepts only an exact title of that year; a bare `1.mkv` stays generic.
`Series N`, `Staffel N`, `Stagione N`, `Sezon N`, `Seizoen N`, `Temporada N` and `Saison N` open no title, nor does `Season One` (`LEADING_NUMBERING_RE`), and a name that is only `Series N`, `Staffel N` and the like is generic (`GENERIC_RE`).
The show guess reads a dotted `Season.2` as a marker, and a channel layout glued to its codec (`DD5.1x264`, `vfs::is_channel_layout_codec_at`) as no `NxM` marker.
The marker check and the choice of the largest file read only the selected files (`served_files`; every file counts while none is selected, e.g. a Real-Debrid torrent waiting for its file selection), because Real-Debrid lists unselected files too and the VFS never shows one, so a partly selected collection is named after the film it serves.
A torrent keeps the placements it was given: since schema v10 the cache (`torrent_infos`) holds the torrent's listing alone, the torrent's record holds what each of its files is placed on, and the scan never places a placed file again (rule 16 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`).
The guess helps pick between TMDB's TV and movie results when neither is an exact title-and-year match, and it is the media type of an unidentified torrent (`fallback_metadata`).
A TMDB search returns a `SearchOutcome` that distinguishes a genuine empty result (a real "no such title") from a **failed** request (`Unavailable` — a transport error, a 429 or 5xx after the retry budget, another 4xx, or an undecodable body).
During a TMDB outage `identify_name` short-circuits its multi-stage fallback ladder (CamelCase split / prefix strip / after-dash / no-year retry) on the first `Unavailable` rather than re-issuing a full ~2.5-min retry cycle per stage (which would burn ~10 min of doomed retries on one unidentifiable torrent); a genuine empty result still drives the whole ladder.
`identify_name` returns `Identification::{Identified, NoMatch, Unavailable}`.
`Unavailable` means a TMDB search failed (an outage past the client's retry budget, or a 4xx such as a rejected API key), whether or not something matched: with one half of the joined TV/movie search missing, or the ladder cut short, the best pick among the remaining results can be an unrelated title, so it is no verdict on the name (the scan loop places none of the torrent's files and the title check defers instead of rejecting).
`identify_torrent` skips the torrent-name retry once TMDB is unreachable and returns the name-derived fallback (`external_id: None`).
A torrent for which a TMDB search FAILED while its files were placed is neither recorded nor cached, even when the search for another of its titles succeeded (rule 15): the scan loop shows it with nothing placed and places its files again after 15 minutes (`TMDB_RETRY_AFTER`).
A genuine no-match places the files of its group on nothing, and the torrent is recorded as any other is.
Within one scan tick, the first placing that a failed search cuts short trips a circuit breaker (`tmdb_down`, which `placing::place_torrent` reads and sets, shared by the file-less refreshes, the repair replacements and the batch of torrents to place): every later placing of the tick stops at the first group it would search, without asking TMDB.
A placing that needs no search still runs: one whose files are all known, a fetched torrent's checked file, which takes the fetched title without one (rule 13), and a file of a set too small to be a film, which is placed on nothing unsearched.
A torrent left unplaced is shown under its record's title, or with no record under `identification::fallback_metadata` (the title a TMDB no-match yields, so the folder isn't renamed when TMDB answers); a skipped refresh stays out of the VFS; both are placed again after 15 min, so an outage costs one TMDB retry budget per tick, not one per due retry.
A due retry keeps its place in the VFS until its new result replaces it in place.

## Identifying the files of one torrent

`placing::place_torrent` places each video file of a torrent on a film, on episodes of a show or on nothing (`docs/modules/placing.md`); the scan tick calls it for every complete torrent whose files no record holds placed (`docs/modules/tasks.md`).
A file a person has corrected (`docs/modules/corrections.md`) is placed as the correction says before its name is read, so nothing below applies to it, and TMDB is not asked about it (rule 6 of `docs/superpowers/specs/2026-12-13-re-match-design.md`).
The other files of the torrent are grouped and searched as below, and a film a correction places counts as one the torrent holds.
An admin makes or removes a correction, and any user makes one of a title on their list that they started, through `correcting::apply`, which writes the row with the record as the correction leaves it, in one transaction, so the record holds the corrected placements and titles before the scan places the torrent again (`docs/modules/correcting.md`).
A scan tick that cannot read the corrections table places no torrent and leaves the tree as it was.
A release whose own row does not decode has none of its files placed or served, and is placed by the first tick that reads the row again.
A release with corrections that is not placed yet is not shown by the tree's fallback, which would name its files by their own names.
A release one of whose corrections finds no listed file, while TorBox lists a file of the corrected file's name with no size yet, is placed once the size is listed; until then its files are fetched again on the backoff a torrent listed with no files has.
A file's key is the title `clean_name` reads from its `identification_name`, cut before an episode code `clean_name` leaves in (a run-on code such as `S01E02E03`), with the name's year; no number is cut out of a title.
In a name with an episode code, only a year before the code counts, and a year inside a title counts as a year (`1917`).
A name that gives neither a year nor an episode code is weak.
The files whose names are not weak are grouped by key, and those groups are the torrent's keys.
With one key or none, the whole torrent is one group, weak files included, and is identified by `identify_torrent` itself, exactly as above: a film with its extras, an anime batch, a season pack with an uncoded special and a Blu-ray folder are each identified once, and no weak file is searched on its own.
With two or more, each key is searched by its name; a weak file of feature length (`acquire::FEATURE_MIN_BYTES`) is searched by its own name, and a smaller one is placed on nothing.
A group falls back only to its largest file's bare name, the show guess reads only the group's files, and one name with one show guess is searched once per torrent.
The torrent's name is no fallback there, though `identification_name` gives it as the own name of a weak file whose name and folders name no title.

What is not told apart, and what it costs:

- Films whose names carry no year, in a torrent of no key, are one group, placed on the title today's identification gives the torrent.
- An undated film in a torrent of exactly one key is taken for an extra of the title its largest file names, as today.
- In a torrent of two keys or more, size alone tells an undated film from an extra.
  An undated file of 700 MB or more is searched by its own name, so a large extra can land on a film its name finds.
  A codeless pack of episodes that large is searched once per episode, the one exception to "one TMDB search per season pack".
  An undated film under 700 MB is placed on nothing.
- One title is counted as two keys when its names differ in more than an episode marker: a show dated on some names only, or an edition word before the year.
  That costs a search, and the result is right when both keys find the same title, since the files of one title are placed together.

A group that matches nothing is placed on nothing, and a search that fails places none of the torrent's files.

## Episode numbers in file names

TMDB's episode numbers are the ones DMM uses, but the release search and most release names follow IMDb's, and for some shows the two differ.
Money Heist's last part is season 3 at TMDB and `S05` in most file names.
`numbering.rs` draws the translation from Cinemeta's list, which gives each of IMDb's episodes the id of the TMDB episode it is, and reads all of a release's files in one numbering (`docs/modules/numbering.md`).
A release is read in IMDb's numbering when IMDb has every episode its files name.
The exception is a release found by TMDB's own number, for an episode IMDb does not have: it is read in TMDB's numbering, unless TMDB does not have one of its files' numbers and one of them, the same or another, has a different number there.
A release that names an episode IMDb does not have is read in TMDB's numbering, as is every release of a show with no translation.
The reconcile job keeps each show's translation stored and fresh (`docs/modules/renumber.md`).
The placing, the checks of a fetched or staged release and the tree all read a file's episodes by it.
A file whose name was translated is served under the name DMM writes for its TMDB episode, in either naming, and a file whose name gives only episodes TMDB does not list is not served, though its torrent stays in the account.
A release is read for the episode it was fetched for, so the check and the placing read it alike.

A translation cannot turn one cut of a season into another.
Netflix cut Money Heist's first two parts into 22 episodes where TMDB lists the 15 of the Spanish broadcast, so those 22 have no TMDB episode, and a file of one read in IMDb's numbering has no episode.
