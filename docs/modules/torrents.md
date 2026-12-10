# `torrents.rs`

The record of one torrent, the placements of its video files, and the view of a torrent as one title's copy.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.
The store keeps one `TorrentRecord` per torrent in its `torrents` table, and gives the modules that still work title by title the view of a record as one title's copy, `OwnedRecord`, through its per-title calls (`store.md`).

`Origin` says how a torrent arrived (rule 2).
`Fetched` is a torrent DMM fetched for a title on a list, or to replace a copy of one.
`AddedDirectly` is one a user added at the debrid service, which the account mirror recorded.
The record and its view, `OwnedRecord`, hold it in place of provenance (`store.md`).

## The record

`TorrentRecord` is one torrent (rule 1): its `Origin`, when it was recorded, whether `observe` has settled it (`OwnedStatus`), the title DMM fetched it for (`FetchedFor`, rule 6), whether it is `shown_only`, the titles it holds and its files.
Each title is a `HeldTitle` with its name and year (rule 8), its IMDB id and its TMDB languages, so the tree and the engines need neither TMDB nor the cache of title records.
A torrent that counts for nothing (rule 7) has `shown_only` set: the tree shows it, and the per-title view leaves it out.

For a torrent added directly, `fetched_for` holds only the episode a stored request named.
An account move writes one: it records a pack added directly with the pack's first episode in its request, because `observe` checks a pack by the file of that episode.
Whether DMM fetched a torrent is read from `origin`, never from `fetched_for`.

Its files are `Files::Unread` until they are read.
That variant holds the episodes and the quality the torrent is taken to supply of its one title meanwhile (rules 6 and 50).
`Files::Read` lists the video files in the order the debrid service lists them.
Each is a `FileRecord` with its path, its size, its own quality (rule 4) and a `Placement` (rule 3): a copy of a film, a copy of one or more episodes of a show, or a copy of nothing.
A copy of nothing can name the title it is shown beside: a smaller file of a film (rule 11) or a show's file that maps to no episode (rule 12).

A record that lacks `fetched_for`, `shown_only` or `titles` reads with none, `false` and no title.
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
A smaller file of a film, shown beside the film's copy, does not count, and nor does anything while the files are unread.
`primary` is the title `fetched_for` names when the torrent holds it, and otherwise its first title.
`placed` gives the titles and files of a record whose files are read, as a `Placed`.

## The per-title view

`copy_of` is the torrent as a copy of one title it holds (rule 5), in the shape of an `OwnedRecord`.
Its request is built from the `HeldTitle`, with `tmdb:<id>` as the external id, and with the season and episode of `fetched_for` when that names the same title (`request_for`).
The scan places a fetched torrent's files with the same request, which `request_for` gives whether the record counts or not, so placing and `observe` pick the same checked file (rule 34).
Its `provides` is `episodes_of` for a show and empty for a film, and its quality is `quality_of`.
It has the record's origin, time of recording and status.
`copy_of` gives nothing for a title the record does not hold, nor for a record that does not count.
`TorrentRecord::copies` gives one copy per title, in the order of `titles`.
The free function `copies` gives one `(hash, copy)` for each title of each record, so a torrent of several titles appears once per title.

`TorrentRecord::single_title` goes the other way.
From an `OwnedRecord` it makes the record of a torrent that holds that one title, with `Files::Unread` holding the old record's episodes and quality.
It fills `fetched_for` from the request when the copy was fetched, and also when the request names a season or an episode, so a moved pack added directly keeps the episode `observe` checks it by.
The copy of that title is then the record it was made from, as long as the request's metadata has the request's kind and `tmdb:<id>`, and its episodes are sorted and without repeats.

Tests elsewhere in the crate build records with the helpers in `fixtures`: `film`, `show`, `film_file`, `episode_file`, `beside`, `unplaced`, `added_directly` and `fetched`.
