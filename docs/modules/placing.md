# `placing.rs`

The placing of a torrent's video files, each on a film, on episodes of a show or on nothing, and the file a fetch checks.
The scan tick calls `place_torrent` for every complete torrent whose files no record holds placed (`tasks.md`); the fetch will call it too.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`, and the rulings those of the plan's header.

## Placing a torrent's files

`place_torrent` takes the torrent's listing, what its record holds (`known`, a whole `Placed`) and the release's corrections, and returns a whole `Placed` (rule 9).
It gives `Placing::Done` with every file and its placement and every title a file is placed on or beside, or `Placing::TmdbUnavailable` when a TMDB search failed (rule 15), or `Placing::SizesUnknown` while a correction waits for a file's size (below).
A search that fails anywhere places nothing, so the caller records nothing and tries the torrent again later.
The caller reads that from the result.
It also takes a circuit breaker (`tmdb_down`) that the caller shares among its placings: a failed search sets it, and while it is set a placing gives `Placing::TmdbUnavailable` at the first group it would search, without asking TMDB.
A placing that searches nothing is not stopped: one whose files are all known, the group of the file a fetch checked, and a weak file too small to be a film in a torrent of several groups.
A torrent that is one group is searched inside a `tmdb_client::track_search_failures` scope of placing's own, so a scope the caller has open does not see that failure.

### Corrections

A correction is what a person said one file of a release is (`corrections.md`), and the rules here are those of the re-match design, `docs/superpowers/specs/2026-12-13-re-match-design.md`.
Each correction finds its file in the listing through `corrections::by_listed_path`, which pairs the whole listing: the file at the correction's path, else one of its name and size at the closest path.
A corrected file is placed as its correction says before anything else is read (rule 6).
The scan does not call `place_torrent` for a release whose corrections row does not decode, so none of its files is placed by its name (`tasks.md`).
Its name, the fetch request and what `known` holds of it are not read, and TMDB is not asked about it.
It keeps the quality `known` holds of it, since the quality is the file's whatever it is a copy of.
The torrent holds the title the correction names as the correction stores it, with its IMDB id and languages (rule 4), ahead of the record's own titles and those a search found.
A file corrected to nothing is placed on nothing and beside nothing unless the correction stores a title to sit beside (rule 11).

The other files are placed as they would be with no correction (rule 7).
The groups are made from all the video files, and a corrected file then leaves its group as a known file does, so a set whose one film is corrected still has its other film searched by that film's own name.
When the file a fetch checked is corrected, the other files of its group stay under the fetch request with no search, as they would be with no correction (ruling 7 of the re-match work).
None of them becomes the request's copy in the corrected file's place, so a sample or an extra is never taken for the film.
Each is placed as the request places a file other than the one it checked: a film's sit beside the film (`the_other_files_of_a_fetched_group_stay_under_the_request`), and a show's go on their own episodes (`the_other_episodes_of_a_fetched_pack_keep_their_own_episodes`).
A film a correction places counts among the films the torrent holds, so a new file of that film sits beside the corrected copy.

TorBox lists a file at 0 bytes until it knows its size.
In that window a correction made under another service's paths cannot find its file by name and size, and the file would be placed by its name.
So while a correction of the release finds no listed file and a video file no correction names is listed at 0 bytes under the corrected file's name, at a path `torrents::closeness` accepts, `place_torrent` places nothing, reads no name and gives `Placing::SizesUnknown`.
That is the test `pair_with_listing` applies, less the size.
A 0-byte file of another name is placed by its name at once (`a_correction_that_finds_no_file_does_not_wait_for_an_unrelated_size`).
A release with no correction is placed whatever sizes it lists.
`waits_for_sizes` asks the same question without placing anything, so the scan tick can keep a waiting release on the refresh's backoff (`tasks.md`).

### What is kept

A known file keeps its record whole, placement and quality, while the listing names its path, and TMDB is not asked about it again (rule 16).
That holds whether or not the debrid service can serve the file at that moment: a Real-Debrid listing names every file of the torrent, selected or not, and one that names files with no selected video changes nothing.
A known file goes only when the listing has files and no longer names it.
A listing with no file at all, as a lapsed TorBox entry gives, returns `known` unchanged.
The other video files `vfs::emittable_video_files` lists are placed, so a torrent whose files are all known asks TMDB nothing.

The result lists the files in the order the debrid service lists them.
Its titles are those a returned file is placed on or beside, each once: a title a correction names keeps what the correction stores, a title of `known` keeps the name, year, IMDB id and languages the record stores (rule 8), and a title no returned file names any more is left out.
`titles_placed_on` works these titles out, and `correcting.rs` rewrites a corrected record's titles with it, so the two agree (`correcting.md`).

### Groups

`named_groups` groups the video files by the title their names point to (rule 10 and ruling 17), each group with how it is searched; `name_groups` projects it to the groups of file indexes, for `numbering::read_by_name_group` and the tests.
A file's name is `identification::identification_name`: its own name when that names a title, else its nearest titled folder, else the torrent's name.

Its key is the title `clean_name` reads from that name, normalised by `normalize_title`, with the name's year.
An episode code `clean_name` leaves in the title, one that runs on into a second episode or a version (`S01E02E03`, `S01E04v2`, `1x05v2`, `E01E02`, `E01v2`, `Ep01v2`), is cut from it, so a double episode falls in its pack's group.
No number is cut out of a title.
In a name with an episode code (`vfs::episode_code_span`, the forms `vfs::parse_se_all` reads), only a year that stands before the code counts: `Doctor Who (2005) S01E01` is dated 2005, and `Show - S01E05 - 1984`, whose episode is titled `1984`, has no year.
A year inside a title counts as a year: `1917.mkv` is dated 1917, and an iTunes episode named `21 1969.m4v` reads as `21` of 1969.

A name is weak when it gives neither a year nor an episode code.
`names_the_film` says whether a file's name shows it to be a given film: the key placing reads from it is that film's own title, normalised as a key is, with the film's year (ruling 23).
A name with no year never does, and nor does any name for a film whose year is not given.
It reads a path without the torrent's name, which a record does not keep, so a path none of whose parts names a title is read by its file name there, where placing reads the torrent's name.
Such a file name that opens with numbering (`05.mkv`, `Part 2 (1999).mkv`) reads as a film's own title only for a film called by a bare number or part.
One that opens with a release tag (`Criterion.Seven.Samurai.1954.mkv`, `1080p.Skyfall.2012.mkv`) reads as the title after the tag, so it shows the film only when it is that film.
So the difference keeps a torrent placing would let go, and loses one only for a film called by a bare number or part.
`keeping::is_unsplit_set` asks it of a file beside a film.
The files whose names are not weak are grouped by key, and the number of those groups, the torrent's keys, decides the rest.
A name that is not weak but gives nothing to search, such as a generic word with a year, counts with the weak ones.

An extra of an episode the torrent holds in another file (`vfs::coded_extras`) counts for no key, though its name can read as a title of its own (`Extras/Animatics - S01E01 Pilot.mkv`).
It joins the group its own key names when another file gives that key, and else the group of the episode's file, the one that shares the most of its folders (`an_extra_in_a_pack_of_two_shows_goes_with_its_folders_show`).
So it is placed beside the show and its name is searched for no title (`an_extra_with_the_code_of_an_episode_the_pack_holds_sits_beside_the_show`).

With one group or none, the whole torrent is one group, every weak file with it.
That is how a film with its undated extras, a coded pack with an uncoded special or one whose episode title reads as a year, an anime batch (`[Group] Some Show 01 [1080p].mkv`), a pack numbered `Some.Show.101`, a pack named by episode titles (`Some Show/Season 1/01 Pilot.m4v`), the streams of a Blu-ray folder (`00001.m2ts`) and a set of undated films are read.
The weak files are then placed as the title's own rules place them: beside a film, or by rule 12 for a show.

With two groups or more, those groups stay apart, and each weak file is a group of its own.
One of at least `acquire::FEATURE_MIN_BYTES` is searched by its own name, and a smaller one is placed on nothing without a search.
Dated films stay apart however their titles begin: `Ocean's 11 (2001)` and `Ocean's 12 (2004)`, and also `Infernal Affairs 2 (2003)` and `Infernal Affairs 3 (2003)`.

### What is not told apart, and what it costs

Films whose names carry no year are not told apart in a torrent of no key: `Toy.Story.2.mkv` and `Toy.Story.3.mkv` alone in a torrent are one group, placed on the title today's identification gives the torrent, with the largest file as its copy and the other beside it.

An undated film in a torrent of exactly one key is not told apart from that title either, as today.
The torrent is read as the title its largest file names, so `Alien 3.mkv` beside a larger `Alien (1979).mkv` sits beside Alien, and beside a coded show it sits beside the show.
When the undated film is the larger file, it names the title and the dated film sits beside it.

Only a second key splits a torrent: a second dated film, a coded show beside a dated film, or a second coded show.
In a torrent of two keys or more, size alone tells an undated film from an extra:

- An undated file of 700 MB or more (`acquire::FEATURE_MIN_BYTES`) is searched by its own name.
  An extra that large, such as a 1080p `Behind the Scenes.mkv` loose beside the films, is placed on whatever film its name finds.
- A codeless pack of episodes that large (`[Group] Some Show 01 [1080p].mkv`, or one named by episode titles) is searched once per episode, each with only its own file for the show guess.
  This is the one exception to "one TMDB search per season pack".
  A pack numbered with a dash (`[Group] Some Show - 01`) reads one name for every episode and is searched once.
- An undated film under 700 MB, such as a small x265 encode, is placed on nothing without a search.

One title is counted as two keys when its names differ in more than an episode marker: a show dated on some names only (`Doctor.Who.2005.S01E01` beside `Doctor.Who.S11E01`), or an edition word before the year (`Skyfall.Directors.Cut.2012` beside `Skyfall.2012`).
Each key is searched, which costs a search, and the result is right when both find the same title, since the files of one title are placed together.
When one of them finds another title or nothing, its files land there, and the torrent's name is no fallback for them.

### Searching a group

When the whole torrent is one group, it is identified by `identification::identify_torrent` itself, exactly as today: the largest file's name, then the torrent's name, then the largest file's bare name, with the whole torrent's files for the show guess.
No weak file is searched on its own; the largest file's name is searched, as today, weak or not.

With several groups, each group that holds a file to place is searched with its own files for the show guess, so a torrent of two films is not taken for a show.
A group of names that are not weak is searched by its key's name, the title and year read from its largest file.
A weak file of feature length is searched by its own name, its `identification_name`, and a smaller one is not searched.
On no match, only the bare name of the group's largest file is tried.
The torrent's name is no fallback then, since it would place the group on whatever the whole torrent is called, though `identification_name` gives it as the own name of a weak file whose name and folders name no title.
Within one torrent a name is searched once with one show guess: a name that reads the same as one searched already, for this group or another, takes that search's answer.
Weak files that read their folder's name, as `Bond.Collection/01 - Dr. No (1962).mkv` does, therefore share one search.

With `fetched`, the group that holds the file `fetch_target` gives for the request is the requested title, with no search (rule 13), whether or not it is the whole torrent, and whether or not a correction names that file.
`fetched` is whatever request the caller passes.
A torrent added directly can have one too, since an account move of an earlier build noted a stored request for it, so `fetched` says nothing about who fetched the torrent.

### Placements

The new files of every group identified as the same film are placed together (rule 11).
The largest is the film's copy and the others sit beside the film; of equally large files the last one listed is the copy, as in `schema_v10::film_placements`.
In the group that holds the file a fetch checked, that file is the film's copy whatever its size, and the other files sit beside the film (rule 13); they still do when a correction moves the checked file away.
When the torrent already holds a copy of the film, a correction places one, or a correction moved the file a fetch for the film checked away, every new file of it sits beside the film, however large (rule 16), so a torrent has one copy of each film.
That last case covers every group, so a file of another group that a search places on the fetched film sits beside it too, and the torrent then holds no copy of the film (`a_file_of_another_group_does_not_take_the_corrected_file_s_place`).

The files of a show are placed by `schema_v10::show_placements`, the code that also places the files of a version 9 record (rule 12).
A file with episode codes is a copy of those episodes, a file with none is a copy of the episode `vfs::codeless_episode_files` maps it to, and any other sits beside the show.
`show_placements` reads the names through `numbering::read` (rules 8 and 9 of the episode numbering design), with the translation in force for the show (`numberings`, read once per scan).
Under a translation it reads the files of each name group apart (`numbering::read_by_name_group`), as the check reads them, so a file whose name gives no title is read alone even when TMDB identifies it as the show of the titled files (`a_file_in_a_name_group_of_its_own_is_read_as_the_check_reads_it`).
A show's new files are read together with the files the record keeps on or beside it, since a release's files choose its numbering together, and only the new files take what the reading gives.
A file a correction names takes no part in the reading.
When `fetched` names the show, the reading is for the episode it names, as the check of a fetched release reads it, so the two place the release alike (`a_release_fetched_for_an_episode_the_search_lacks_is_read_as_named`).
Each file record keeps how its name was read (`FileRecord::numbering`).
A file whose name gives only episodes TMDB does not list sits beside the show, `NotInTmdb` (`a_netflix_cut_file_added_directly_is_placed_on_nothing`).
Without a translation every file is read on its own, as before.
Two shows in one release are read each in its own numbering (`two_shows_in_one_release_are_each_read_in_their_own_numbering`).
The files of a group identified as nothing are copies of nothing, beside no title (rule 14).

A title a search found has no IMDB id or languages, and the title `fetched` names takes the request's.
A newly placed file has no quality, and the caller gives it one.
The caller also owes a quality to the files beside a show none of whose files is placed on an episode: such a torrent is a copy of unknown coverage (rule 42), and those files take the copy's quality.

## The file a fetch checks

`fetch_target` gives the file of a torrent that a fetch for a request checks (rule 34).
For a show it is the file of the requested episode (`acquire::requested_episode_file`), as today, read in the show's translation when it has one.
The scan takes the file the check took: with a translation, the release is read without its corrected files (`acquire::named_target`).
When that reading has no file for the requested episode, the fetch names no file, and the release is identified by its names (`the_fetched_file_is_found_without_the_corrected_files`).
For a film it is the largest video while the torrent holds at most one video of feature length (`acquire::count_feature_videos`), whatever its name, as today.
In a torrent of several such videos it is the feature-length video whose name gives the requested title, and its year when the name and the request both give one.
Of several such videos it is the largest, and it is none when no name gives the title.
