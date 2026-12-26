# `corrections.rs`

What a person said a file of a release is.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-13-re-match-design.md`.
The store keeps a release's corrections in its `corrections` table, as a JSON list under the release's lowercased hash, apart from the torrent's record, so a correction outlives the record (rule 2, `store.md`).
`correcting.rs` makes and removes corrections, and rewrites the record with the row in one transaction (`correcting.md`).

## A correction

A `Correction` names its file by the path it had when the correction was made and by its size (rule 3).
`to` is the `Placement` the file gets, so placing it again computes nothing, and `title` is the `HeldTitle` that placement names or sits beside, read from TMDB when the correction was made (rule 4).
`numbering` says how the file's name was read for `to` when a whole show's correction read it in the show's translation (`numbering::FileNumbering`); a file a person gave its episodes, film or nothing is as named, and a row stored without the field reads so (`a_correction_without_the_numbering_reads_as_named`).
The placing gives a corrected file this numbering with its placement, so the tree serves it as the reading said.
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
When TorBox renames a torrent's files, the scan gives a correction the new path of its file, which it can tell by the whole list (`tasks.md`, `Store::rename_files`).
`placing::place_torrent` places each file `by_listed_path` pairs as its correction says, before it reads any name (rule 6, `placing.md`).
The scan's tree build takes the files it pairs as the corrected ones, which the tree names by their placement (rule 14, `tasks::corrected_files`, `vfs.md`).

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

## A row that cannot be read

`AllCorrections` is every release's corrections as `Store::try_all_corrections` reads them: `by_hash`, the lists by lowercased hash, and `unreadable`, the hashes whose row does not decode.
`of(hash)` gives one release's list, matched case-insensitively, and an empty list for a release with none or whose row does not decode.
`has_any(hash)` is true for a release with at least one correction and for one whose row does not decode.

A row that does not decode fails its own release and no other.
That release is taken as corrected in a way DMM cannot read:

1. The scan places none of its files.
   Its listing is kept, it costs the debrid service no further call while it waits, and the first tick that reads its row again places it (`tasks.md`).
2. The tree serves none of its files, whether or not a record places them, and serves every other torrent as usual (`tasks.md`).
3. No fetch and no upgrade takes it for any title: `Store::corrected_away_from` gives it as `Away::Whole` for every title asked about.
4. No check rejects, deletes or blacklists a copy of it, as the wrong title, as a set or for a missing episode.
   `observe` leaves such a copy as it is for the tick and observes the other copies as usual; a dead or stuck copy is still reaped as any copy is (`acquire.md`).
5. `Store::corrections_of(hash)` still fails for it, so no correction can be made or removed on it.

Since the tree cannot serve such a copy, no other copy is removed or passed over because of it (ruling 10).
Dedup leaves it out: it makes no other copy redundant, and dedup does not remove it (`tasks.md`).
The selection repoint does not move a slot onto it (`selection.md`).

The cost is that a release with a damaged row is hidden and frozen until the row is repaired.
That cost is accepted, and it reaches past the tree.
A `Pending` copy of it stays `Pending`, since `observe` does not check it.
While its record holds a title, `acquire` answers `Acquired` for that title (rule 32, `acquire.md`), so no fetch takes another release for it, even when that copy was the title's only one and the tree serves nothing of it.
A move to another debrid account that brought such a release over waits for it, as for any `Pending` record (`account_move.md`).
The watchlist rule and an upgrade's swap and prune still treat its copy as any copy, since they go by the record, which was written in the same transaction as the correction.
What they can do is remove the hidden copy, which loses nothing the library serves.
Only a read that fails as a whole, when the table cannot be opened or read, stops every placing, every search and every build of the tree.

Tests elsewhere in the crate make corrections with `fixtures::correction`.
