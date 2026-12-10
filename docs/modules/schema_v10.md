# `schema_v10.rs`

The rows of a version 9 database read as version 10 records.
The functions take the stored JSON, and the `TorrentInfo` and `MediaMetadata` of a stored identification, and return what version 10 keeps.
They touch no table, and only `carry_unowned` reads the clock.
The schema step from version 9 to version 10 (`Store::convert_v9`, `store.md`) calls them, and the store's `put_matches` and `replace_match` call `carry_unowned` for a torrent that has no record.
The tree reads each identification the scan pairs with a listing through `placed_as_v9` (`vfs.md`).
The rule numbers are those of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.

## An owned record

`convert_owned` turns an `owned_hashes` row into a `TorrentRecord` (rules 48 to 50).
A row that does not decode as version 9 wrote it gives nothing, since version 9 could not read it either: one that lacks its request, its status or its time, or holds a field of the wrong shape.
The record is `Fetched` when the row's provenance holds a `Watchlist` or an `InProgress` entry, or when the hash has an `authoritative_ids` row, and `AddedDirectly` otherwise (rule 48).
A `Manual` entry, an empty list of entries and no provenance at all read as added directly.
`fetched_for` comes from the row's request when the record is fetched, and also when the request names a season or an episode.
The per-title view then gives back the request the row held, which matters for a pack an account move brought over: the move wrote it with its first episode in the request, whatever its origin.
The record holds the one title its request names, with the request's IMDB id and languages.

Its files are placed from the stored identification's file list by `place_by_v9_reading` (rule 49), with the row's quality on each copy.
They stay `Files::Unread`, with the row's `provides` and quality, when there is no stored file list, when the list holds no video file that can be shown, or when the record is a film's and its torrent holds several films (rule 50).

## Placing files as version 9 read them

`place_by_v9_reading` places the video files `vfs::emittable_video_files` lists, in the order the debrid service lists them, for one title.
For a film the largest is the copy, and the others sit beside the film (rule 11).
Of equally large files the last one listed is the copy, as version 9's selection repoint took the largest and the account mirror takes it.
For a show, a file whose base name carries episode codes is a copy of every episode `vfs::parse_se_all` reads there, a file with none is a copy of the episode `vfs::codeless_episode_files` maps it to, and any other sits beside the show (rule 12).
A hand-added copy therefore supplies the episodes its code-less files name, where version 9 read its episode codes alone.
Each copy takes the quality it is given, and a file beside the title takes none.
When no file of a show's torrent is placed on an episode, the files beside the show take the quality too.
Such a torrent is a copy of unknown coverage (rule 42), and version 9 gave it the quality of its largest file.

`placed_as_v9` does the same for a stored identification.
Its title is `held_title_of` the identification: its name, year and TMDB id, and no IMDB id or languages.
The store uses it too, for the title it keeps for an identified listing with no video file (`Store::put_matches`) and for the title `put_authoritative` writes.
The torrent holds the title when it lists a video file (rule 5).
An identification with no TMDB id gives no title, and each of its files is a copy of nothing, beside no title.

`holds_several_films` is rule 36 for a torrent in the account: more than one selected video of at least `acquire::FEATURE_MIN_BYTES`.
It repeats `tasks::is_multi_feature_collection` on purpose, so that a later change to the scan cannot change how an old database is read.

## A torrent with no owned record

`carry_unowned` carries a stored identification that has no owned record, so the torrent stays in the tree (rule 50).
That is an unmatched torrent, or one that counts for nothing (rule 7).
The schema step decides whether an identification is carried at all.
It leaves out one whose torrent lists no video file that can be shown, and one whose hash has a removal mark or an open staging intent.
Those are the account mirror's refusals that rule 7 keeps, and the scan gives such a torrent its record, or none, as it does today.
A carried record is added directly and settled, with its files placed by `placed_as_v9`, and it takes the time of the conversion, as the account mirror records a torrent when it adopts it.
It is `shown_only` when the identification has a TMDB id, and the scan will make it count once it finds the hash is not blacklisted.
That is when its titles go on a list, as the mirror's adoption puts them there today.
With no TMDB id it holds no title, so it gives no copy of anything.

## Where a record's view differs from the version 9 row

The per-title view of a converted record (`TorrentRecord::copy_of`) gives back the row's request, episodes, quality, status and time, except in these cases, which the design means.
Once the files are placed, the view follows the stored file list and not the row's `provides`.

- The episodes are sorted, where version 9 kept them in the order of the files.
- A hand-added copy supplies the episodes its code-less files name (rule 12), where the account mirror read episode codes alone.
- A Real-Debrid file with no link at its place among the selected files is not a video file of the record (rule 3), so its episodes drop out; version 9's tree never showed that file, though `observe` counted its episodes.
- A stored list that no longer holds a file the row named drops that file's episodes (rule 49), since the stored list is what version 9's tree showed.
- A `Pending` row DMM fetched named only the episode it was fetched for, but a stored list means the torrent is complete, so its files are placed (rule 6) and the view supplies every episode they carry; a `Pending` row an account move wrote already holds the old record's episodes.

The request's metadata is rebuilt from the held title, as `tmdb:<id>` with the media type of its kind, which is what every known version 9 row holds.

## Film slots

`film_slot_path` gives the path of the file a record places as the film, which the film's `selection` slot is to name (rule 51).
It gives nothing when the record places no file as that film, which is so while its files are unread.

## The other rows

`convert_list_entry` gives a `watchlist` row whose origin is `Trakt` back with the origin `Setup`, and nothing for any other row (rule 53).
`is_movie_pack_row` tells a `blacklist` row whose reason is `MoviePack` (rule 54).
`convert_move` converts the stored account move (rule 55).
Each waiting item's `provenance` is read as an owned row's is when the hash has no `authoritative_ids` row, and written as `origin`; the rest of the state is kept as it was.
A state version 9 could not read gives nothing: one that is not an object, whose `waiting` is not a list, or with an item that is not an object or whose provenance does not decode.
