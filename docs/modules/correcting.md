# `correcting.rs`

What a person's correction of a copy changes, and the one write that makes it.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-13-re-match-design.md`; decisions and rulings are those of its plan, `docs/superpowers/plans/2026-12-13-re-match.md`.
A correction is kept in the store's `corrections` table (`corrections.md`).

## Asking

A `Subject` says what is corrected: one file of a copy (`File`, by the release's hash and the file's path as the record holds it), every file of a copy shown as a title or beside it (`Title`), a title a member started (`Mine`), or the removal of a file's correction (`Undo`).
A `Target` says what it is: a film, a show, episodes `first` to `last` of one season of a show, or nothing.
Only an admin corrects a copy (rule 28); a member, and `Mine`, are refused with `Refused::NotAllowed`.

## Planning

`plan(app, by, subject, target, now, tmdb_wait)` gives a `Plan` and writes nothing.
It reads the copy's record, the release's corrections (`Store::corrections_of`), the release's cached listing when that lists every file of the record as the record holds it (else the record's own files stand for it), and the selection slots.
It refuses, with nothing changed:

- `NoSuchCopy` for a release with no record, a path the record does not hold, a title none of its files is shown as or beside, and a file DMM does not treat as a video (`vfs::is_video_file` is false, as for a sample or an extra; ruling 11), since neither placing nor the engines place such a file;
- `StillChecking` for a `Pending` copy that is not a lapsed copy added back (`re_added`), and `NotReadYet` for a copy whose files are unread (rule 18); an undo is refused the same way;
- `Unreadable` for a release whose corrections row does not decode, so no correction is made or removed on it, and when the selection cannot be read (`Store::try_all_selection`), since a plan made without it would leave slots naming a moved file;
- `TmdbUnavailable` when TMDB does not answer within `tmdb_wait`, or answers an error, for the title or for the season (rule 5);
- `NoSuchEpisode` for a season TMDB refuses (a 404) or an episode in the range it does not list, a range whose first episode is after its last included (rule 10);
- `NothingToChange` when the record and the row would say the same as before, whoever said it and whenever (the same correction again), and for an undo of a file with no correction.

The target's title is read from TMDB with its name, year, original and spoken languages, and IMDB id, which is empty when TMDB knows none (rule 4, decision 18).
A file corrected to a film is placed as the film, and to episodes on those episodes, season 0 included.
A file corrected to a show is placed as `schema_v10::show_placements` places it, by the episode codes of its name.
A file corrected to nothing is placed on nothing beside no title (rule 11); the tree still shows it beside the largest title its copy holds.
A correction to a whole title moves every video file shown as the title or beside it (rule 9): to a film, the largest is the film's copy and the others sit beside it (`schema_v10::film_placements`); to a show, each file is placed by `show_placements` over the listing, so a file with no code is placed as that function places one; to episodes, the largest carries them and the others sit beside the show; to nothing, every file is placed on nothing.
The files of the copy's other titles stay as they are.

Each moved file gets one `Correction`, of scope `File` or `Title`, by the user's id and name at `now`, holding the title it is placed on or beside.
A file with no correction yet keeps in it what DMM showed it as (`was`, `was_title`) and how the copy had arrived (`origin`, `fetched_for`).
A file corrected again keeps those of its first correction (decision 4), and so does a new correction on a release a correction already made added directly.
Every file of the record is paired with the row's corrections at once (`corrections::by_listed_path` over the record's files, ruling 4), not file by file.

An undo (rule 13) takes the file's correction off the row, and with it, for a correction of scope `Title`, every correction of that act: scope `Title`, the same user and the same time (decision 3).
Each of their files is placed as its correction's `was`, and `was_title` comes back among the titles.
The row is removed with its last correction.

The record afterwards is the record with those placements.
It keeps `added_at` and `first_written`, since the copy is the same copy in the library, so its stay in the library does not start again.
Its titles are those its files are placed on or beside, taken as `placing::place_torrent` takes them: first the titles the row's corrections store, in the order of the files, then those an undo brings back, then the record's own (`placing::titles_placed_on`).
So the record a correction writes and the record placing gives from the same row agree on the corrected files and the titles.
A copy DMM fetched that no longer holds what it was fetched for becomes one added directly, with no `fetched_for` (rule 17).
What it holds is the film's copy for a fetch of a film and the episode for a fetch of one episode.
A copy fetched for a whole season, or for a whole show, holds it while any one episode of that season or show is placed on a file, and becomes added directly only when none is (ruling 13).
Only a file placed on the film or on an episode holds what the copy was fetched for, so a show copy left with only extras beside the show, or a film copy left with only a file beside the film, becomes added directly.
One that still holds it stays fetched, and so does one that did not hold it before the correction either.
A copy a correction made added directly, whose row says DMM had fetched it, is fetched again with its `fetched_for` once it holds that again, whether by an undo or by a later correction (ruling 14).
That holds for a record the account mirror adopted again, as added directly, after DMM forgot it: the corrections row outlives the record and is what remembers that DMM fetched the release.

The plan clears the selection slots that name the release and no longer serve what they are for (rule 15, ruling 12).
An episode's slot is cleared when the file it names is not placed on the episode afterwards, even when another file of the release now is, because the tree checks an episode's slot by its file: two episodes of one pack swapped by two corrections would otherwise leave the slot of one on the other's file, and the tree would hide it.
A film's slot is cleared only when no file of the release is placed on the film afterwards, and a file shown beside the film does not count.
While one is, the slot stays as it is, path included, because the tree serves a film by the release its slot names.
Nothing creates a film slot again before an upgrade or a fetch writes one, and until then the tree serves the copy that holds most of the film, so clearing a slot the release still serves would drop the choice of copy for a film with several.
An episode whose slot is cleared gets one again from the selection pass only when two or more present copies supply it (`selection.md`); until then the tree shows it by its fallback.
The store clears a slot only while it still holds the entry the plan read, the same release and the same file.

A `Plan` holds one `CopyChange` per copy (its hash, the record and the row it was drawn from, the record and the row afterwards, and the slots to clear), the list changes, the play moves and the titles to fetch again, which are empty until the lists and plays follow a correction, the titles the files were shown as (`from`), the title they are corrected to (`to`, none for nothing) and the time.
`Plan::fingerprint` is a hash of the plan as JSON, as 16 hex digits, made with the hasher the Settings page uses (decision 17).
It leaves out the times the plan sets to when it was made, by their fields: the plan's own `at`, the `at` of each correction it makes (one not in the row it was drawn from) and that of each play move.
Every other time counts, a record's `added_at` included, even when it is the same second.
A plan made again later for the same change has the same fingerprint; one drawn from another record, another row or another answer from TMDB has another.
A plan that does not encode has the empty string for a fingerprint, which matches no confirming screen.

## Making

`apply(app, by, subject, target, drawn, now, tmdb_wait)` plans again at `now` and refuses with `Changed` when the plan's fingerprint is not `drawn`, the one the confirming screen was drawn with (rule 38).
When the plan made again does not encode, it refuses with `Unsaved` and logs the release's first eight characters at warn.
It then writes the plan with `Store::apply_correction` in one transaction, which refuses with nothing written when a record or a corrections row is no longer the one the plan was drawn from (`Changed`); a write the store fails is `Unsaved`.
A correction made is logged at info with the user's name, the release's first eight characters, and the titles before and after, named with their years; an undo is logged as the removal of a correction (rule 40).
No path is logged.
It then wakes the scan (`AppState::scan_nudge`), so the tree and Jellyfin follow at once (rule 8).
Once written, the copy counts as a copy of what it now is, for dedup, upgrades, the list rule and an account move (rule 19), as `tasks::try_group_owned_by_tmdb` and `keeping::is_unsplit_set` read the record.
