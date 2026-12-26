# `torrents.rs`

The record of one torrent, the placements of its video files, and the view of a torrent as one title's copy.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.
The store keeps one `TorrentRecord` per torrent in its `torrents` table, and gives the modules that still work title by title the view of a record as one title's copy, `TitleCopy`, which `Store::all_copies` and `Store::try_all_copies` return (`store.md`).

`Origin` says how a torrent arrived (rule 2).
`Fetched` is a torrent DMM fetched for a title on a list, or to replace a copy of one.
`AddedDirectly` is one a user added at the debrid service, which the account mirror recorded.
The record and its view, `TitleCopy`, hold it in place of provenance (`store.md`).

## The record

`TorrentRecord` is one torrent (rule 1): its `Origin`, when it was recorded, whether `observe` has settled it (`OwnedStatus`), the title DMM fetched it for (`FetchedFor`, rule 6), whether it is `shown_only`, the titles it holds and its files.
Each title is a `HeldTitle` with its name and year (rule 8), its IMDB id and its TMDB languages, so the tree and the engines need neither TMDB nor the cache of title records.
A torrent that counts for nothing (rule 7) has `shown_only` set: the tree shows it, and the per-title view leaves it out.

For a torrent added directly, `fetched_for` holds only the episode a stored request named.
An item an earlier build stored for an account move names one: it noted a pack added directly with the pack's first episode in its request, because `observe` checks such a pack by the file of that episode.
Otherwise a move writes each torrent's record as it was, and invents no `fetched_for` (`account_move.md`).
Whether DMM fetched a torrent is read from `origin`, never from `fetched_for`.

`added_at` is when the torrent was last added, and the checks of an add time from it.
`first_written` is when the record was first written, which rule 25 of the re-match design (`docs/superpowers/specs/2026-12-13-re-match-design.md`) reads as the start of the release's stay in the library.
`written_again(now)` sets `added_at` to `now` and keeps `first_written`, and the three writers that write a record over one already there call it: `acquire`'s re-add of a lapsed copy and the record a move brings over (`record_added`), a move's record of a torrent DMM fetched that the new account holds already, and the account mirror when a record that was only shown starts to count.
`record_added` calls it for a new fetch's record too, so that record carries in `first_written` the time `acquire` began, a little before it was written.
`in_library_since` is `first_written`, else `added_at`.
A time of 0 counts as no time, so a record whose `added_at` is 0, as a move of an earlier build stored it, reads as first written when it is written again.
The field is not written while it is unset, and a record written before it existed reads with none.

`re_added` is set while the record is a lapsed copy `acquire` added back, still `Pending`: it holds the status the lapsed record had (`acquire.md`).
`observe` never sets such a torrent aside as a set, and settles one added directly that was `Verified` without checking it again; the settle drops the note.
It is not written when it is unset, so a record without it is stored as before.

Its files are `Files::Unread` until they are read.
That variant holds the episodes and the quality the torrent is taken to supply of its one title meanwhile (rules 6 and 50).
`Files::Read` lists the video files in the order the debrid service lists them.
Each is a `FileRecord` with its path, its size, its own quality (rule 4) and a `Placement` (rule 3): a copy of a film, a copy of one or more episodes of a show, or a copy of nothing.
A show's file also says how its name was read (`numbering`, a `numbering::FileNumbering`): as named, translated to TMDB's numbers, or naming only episodes TMDB does not list, which places it beside the show.
A file read as named is stored without the field, so a record written before translations reads the same (`a_file_record_without_the_field_reads_as_named`).
`FetchedFor::episode_of` gives the episode a record was fetched for when it names the show, the one its names are read against.
A copy of nothing can name the title it is shown beside: a smaller file of a film (rule 11) or a show's file that maps to no episode (rule 12).

A record that lacks `first_written`, `fetched_for`, `shown_only`, `titles` or `re_added` reads with none, none, `false`, no title and none.
A `HeldTitle` that lacks its IMDB id or languages reads with an empty id and none, a `FileRecord` without a quality reads with none, a copy of nothing that names no title reads as beside nothing, and an `Unread` without its episodes or quality reads with none.

## What a record answers

`counts` is false for a `shown_only` record.
`files_read` says whether its files are read.
`holds` and `title_keys` look at its titles (rule 5).
`film_copy` is the file placed as a film; should several files be placed as the same film, it is the largest of them (rule 11).
`episode_files` lists each episode of a show a file is placed on, with the file, in file order, so a file that carries two episodes gives two entries.
`episodes_of` gives a show's episodes sorted and without repeats.
While the files are unread it gives the `Unread` episodes, and only when the show is the record's one title.
`quality_of` gives the quality of a film's copy, or of the largest file placed on a show's episodes.
When no file is placed on a show's episodes, it gives the quality of the largest file placed beside the show.
Such a torrent is a copy of unknown coverage (rule 42), which keeps the quality the account mirror reads from its largest file (`tasks::mirror_quality`).
`quality_files` names, by index, the files `quality_of` chooses from, and the store's quality calls write to those same files, so the quality written and the quality read cannot part ways (`quality_files_names_the_files_quality_of_reads`).
A file beside a film gives the film no quality.
While the files are unread it gives the `Unread` quality, again only for the record's one title.
`holds_unplaced_file` is the test of rule 31: a file placed on nothing that names no title or names a show.
A smaller file of a film, shown beside the film's copy, does not count, nor does a file at one of the paths it is given as placed by a person (`keeping::placed_by_a_person`), and nor does anything while the files are unread.
Nor does an extra beside a show whose episode the torrent holds in another file (`vfs::extras_beside_their_show`), so setting an extra beside its show does not begin to keep a torrent added directly from dedup.
`without_extras` sets a file in a directory of extras beside its show when listed files outside one are placed on every episode of the same show it is placed on, and says which file has each (`tasks.md`).
The torrent supplies the same episodes of the same shows afterwards.
`episode_files_but_extras` gives the episodes with their files as `episode_files` does, less an extra's where a file outside the directories of extras has the episode.
`primary` is the title `fetched_for` names when the torrent holds it, and otherwise its first title.
`placed` gives the titles and files of a record whose files are read, as a `Placed`.

`name_files_as_listed` names a record's read files as a debrid service's listing of the torrent names them (ruling 25), for a torrent a move brought over: Real-Debrid lists a torrent's files without the torrent's own folder and TorBox with it, and the tree matches a placement to a listed file by its exact path.
Each file is matched by its path, else by its name and size, the exact paths first and each listed file to one recorded file at most.
Among the pairs of a recorded file and a listed file of one name and size, the closest are paired first: the pair whose paths end in the most of the same folders, then the pair whose paths are nearest in depth, so a file at the torrent's root is not taken for one of the same name in a folder.
So the episodes of two seasons with one file name and size each keep their own placement, whatever order the record and the listing give them in (`files_of_one_name_and_size_are_told_apart_by_their_folders`, `the_closest_paths_are_paired_first`).
A file still unmatched then is the one listed file of its size whose name differs only in "and" for "&", as TorBox writes it once it has fetched a torrent again (`a_file_listed_with_and_for_an_ampersand_is_found`).
The pairing is `pair_with_listing`, which `corrections::by_listed_path` also uses to find each correction's file in a listing (`corrections.md`).
`listed_file`, which the acquisition engine uses to find one recorded file in a listing, looks for that file alone: the file at its path, else, of the files of its name and size, the closest by the same measure (`closeness`), else the one listed with "and" for "&".
It keeps no account of the files other recorded files took, so two recorded files of one name, size and folders can find the same listed file.
A matched file takes the listed path and keeps its placement and quality (`a_record_takes_the_paths_the_new_listing_gives_its_files`).
A file the listing does not hold is dropped with its placement, as a file no longer listed is (rule 16), and a title no file left is placed on or beside goes with it; a listing with no video file changes nothing (`a_recorded_file_the_new_listing_does_not_hold_is_dropped`).
When the listing holds none of the files, or none of those it holds is placed on or beside a title, they become unread, holding what the copy of the record's one title had, so the scan places the listed files afresh and the record is never left holding no title (`a_record_none_of_whose_files_is_listed_has_them_read_afresh`, `a_record_whose_listed_files_hold_no_title_has_them_read_afresh`).
It returns whether anything changed.

## The per-title view

`copy_of` is the torrent as a copy of one title it holds (rule 5), in the shape of a `TitleCopy`.
Its request is built from the `HeldTitle`, with `tmdb:<id>` as the external id, and with the season and episode of `fetched_for` when that names the same title (`request_for`).
A copy that lost its episodes (`lost_its_episodes`: its files are read, none is placed on an episode of the show, and one has a name that gives only episodes TMDB does not list) has a request with no season and no episode, so nothing counts it as supplying the episode it was fetched for (`a_copy_that_lost_its_episodes_names_no_episode`).
Placing a show again under a new translation leaves such copies (`renumber.md`).
The scan places a fetched torrent's files with the same request, which `request_for` gives whether the record counts or not, so placing and `observe` pick the same checked file (rule 34).
Its `provides` is `episodes_of` for a show and empty for a film, and its quality is `quality_of`.
It has the record's origin, time of recording and status.
`copy_of` gives nothing for a title the record does not hold, nor for a record that does not count.
`TorrentRecord::copies` gives one copy per title, in the order of `titles`.
The free function `copies` gives one `(hash, copy)` for each title of each record, so a torrent of several titles appears once per title.

`TorrentRecord::single_title` goes the other way.
From a `TitleCopy` it makes the record of a torrent that holds that one title, with `Files::Unread` holding the old record's episodes and quality.
It fills `fetched_for` from the request when the copy was fetched, and also when the request names a season or an episode, so a pack added directly that a move of an earlier build noted keeps the episode `observe` checks it by.
The copy of that title is then the record it was made from, as long as the request's metadata has the request's kind and `tmdb:<id>`, and its episodes are sorted and without repeats.

Tests elsewhere in the crate build records with the helpers in `fixtures`: `film`, `show`, `film_file`, `episode_file`, `beside`, `unplaced`, `added_directly` and `fetched`.
