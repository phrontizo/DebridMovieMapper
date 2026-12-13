# `corrections.rs`

What a person said a file of a release is.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-13-re-match-design.md`.
The store keeps a release's corrections in its `corrections` table, as a JSON list under the release's lowercased hash, apart from the torrent's record, so a correction outlives the record (rule 2, `store.md`).

## A correction

A `Correction` names its file by the path it had when the correction was made and by its size (rule 3).
`to` is the `Placement` the file gets, so placing it again computes nothing, and `title` is the `HeldTitle` that placement names or sits beside, read from TMDB when the correction was made (rule 4).
`was` and `was_title` are what DMM showed the file as before it was first corrected, and `origin` and `fetched_for` are how the torrent had arrived and what it was fetched for then, so removing the correction goes back to DMM's own reading.
`by` is the id of the user who made it, `by_name` their name then, and `at` when.
`scope` is `File` for a correction of one file, and `Title` for one of the corrections a correction to a whole title makes, one per file, all with the same user and time.

## Finding a correction's file

`by_listed_path(corrections, info)` gives each correction under the path of the file of a debrid service's listing it names.
A file at the correction's path is its file; otherwise the file of its name and size at the closest path is.
Real-Debrid lists a torrent's files without the torrent's own folder and TorBox with it, so a correction made for `/Skyfall.mkv` finds `Bond/Skyfall.mkv`, and the other way round (`a_correction_finds_its_file_under_the_other_services_folders`).
The pairing is `torrents::pair_with_listing`, the one that names a record's files as another service lists them (`torrents.md`): the closest pairs first, and each listed file to one correction at most.
So two files of one name and size in two seasons' folders each keep their own correction, whatever order the listing gives them in (`two_files_of_one_name_and_size_each_keep_their_own_correction`).
A file of another name or another size has no correction; a file listed under another name at the same size is not found.
`placing::place_torrent` places each file `by_listed_path` pairs as its correction says, before it reads any name (rule 6, `placing.md`).
The scan's tree build takes the files it pairs as the corrected ones, which the tree names by their placement (rule 14, `tasks::corrected_files`, `vfs.md`).

`of_file(corrections, path, bytes)` is the correction of one of a record's files: the one made at its path, else the closest of those made for a file of its name and size.
It looks at the one file alone, as `torrents::listed_file` does, and keeps no account of the files other corrections took.
So where two files of one name and size both lie close to a correction, it can give that correction to a file `by_listed_path` pairs with another correction, or give one correction to both files; a caller that has the whole listing uses `by_listed_path`.

## What the fetch and the check ask

`away_from(corrections, kind, tmdb_id)` says what a release's corrections moved away from a title (rule 20), as an `Away`.
A file that was shown as the film gives `Whole`.
A file that was shown as episodes of the show gives `Whole` when its correction is part of a correction to the whole show, and those episodes, as `Episodes`, otherwise.
What the same corrections place on the title again does not count: a release whose film was only moved to another of its files, or two of whose episodes were swapped, is not refused for them (`a_title_the_corrections_place_on_another_file_is_not_moved_away`).
A show corrected as a whole that a later correction places a file on again gives the episodes moved and not placed again, as `Episodes`.
A file that was beside a title or on nothing moved nothing away, and a release that moved nothing away from the title gives `None`.
`Away::refuses(wanted)` says whether a request for the episodes `wanted` (none for a film) is refused: `Whole` refuses any request, and `Episodes` one that asks for any of its episodes, so a season's request that holds one of them is refused too.
`Store::corrected_away_from` reads it for every release.

`checked_file(corrections, info, req)` is the file of a listing that the corrections place as the film a request names, or on the episode it names (rule 16): the largest such file, found as `by_listed_path` finds it.
A request for a show that names no episode, and a title no correction places a file on, give none.

Tests elsewhere in the crate make corrections with `fixtures::correction`.
