# `numbering.rs`

The translation between the two numberings of a show's episodes, and the reading of a release's file names by it.
DMM numbers episodes as TMDB does.
The release search and most release names follow IMDb's numbering, called "the search's" here and in the code.
The rules are 3 to 8 of `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`, as corrected by the plan `docs/superpowers/plans/2026-12-16-episode-numbering.md`.

The module does no I/O.
`renumber.rs` draws the translations and stores them (`renumber.md`).
Every search asks by them (`scraper::NumberedScraper`), and the release list and a pick read releases' names by them (`release::holds_of`).
Every place where a release's file names become episodes reads them through `read`: the placing (`schema_v10::show_placements`), the title check and `observe`'s slots (`acquire::read_release`), the upgrade's staging and pack checks, a pick's files and a correction to a whole show.
The `mapper` test `every_reading_of_file_names_goes_through_numbering` fails on a call of `vfs`'s own readers (`show_episode_files`, `codeless_episode`, `codeless_episode_files` and `parse_se_all`) outside `vfs.rs`, this module and the tests.
Its list of allowed callers holds those that read a name's codes and fill no slot: the title check, `release::named_seasons`, the upgrade's `is_single_episode_stream` and `is_pack_stream`, the Jellyfin sync's `titles_by_path` and the copy page's `episode_screen`; it fails too when one of them no longer calls a reader.

`NumberingRow` is what is stored of a show, and `Numberings` holds the translations in force, by a show's TMDB id (`of`) or IMDb id (`by_imdb`), with the IMDb id each was read under (`imdb_id_of`), which the upgrade pass and `observe`'s replacement search by.
A show with no translation in force is in neither.

## Drawing a translation

`same_counts` compares the episodes per season that Cinemeta lists with TMDB's counts.
Specials, seasons with no episode yet and an episode listed twice do not make a difference.

`draw` matches each episode of Cinemeta's list to the TMDB episode whose id it carries, and gives one of three answers:

- `Alike`: no episode has a different number at TMDB, even if some match nothing (`a_stale_id_in_a_show_numbered_alike_changes_nothing`).
- `Differs(Numbering)`: the translation.
  An episode whose id TMDB does not list, or that has no id, is in it with no counterpart.
- `Unusable(Problem)`: the lists do not fit together and give no translation.
  One read before them stays in use (`renumber.md`); without one, the show's numbers are used as they are.

| `Problem` | When |
|---|---|
| `SameEpisodeTwice` | Two of the search's episodes name one TMDB episode, or one number is listed for two TMDB episodes |
| `NothingMatches` | No episode names one TMDB lists |
| `AnotherShow(id)` | The record names another show's TMDB id; a record that names none is accepted |

Season 0 takes no part.
The search's specials are not in the translation, and neither are TMDB's, except one that a regular episode of the search's is: that episode maps to the special (`an_episode_tmdb_calls_a_special_maps_to_the_special`).
A `Numbering` is in episode order whatever the order of the two lists, so two reads that say the same compare equal.

Money Heist is the example the tests share (`numbering::fixtures::money_heist()`).

| The search | TMDB |
|---|---|
| S01 (13 episodes) and S02 (9) | none: Netflix's cut of what TMDB lists as S01's 15 episodes |
| S03E01 to E08 | S02E01 to E08 |
| S04E01 to E08 | S02E09 to E16 |
| S05E01 to E10 | S03E01 to E10 |

## Asking the search

`asked_as` gives the number to search for a TMDB episode by, or the episode's own number when the search has no counterpart of it (`has_counterpart`).
Money Heist's S03E09 is asked for as S05E09, and its S01E14 as S01E14.

`one_search_season` says whether one pack can hold a TMDB season.
It is false for Money Heist's season 2, which lies in two of the search's seasons, and true for a season with no counterpart at all.
The upgrade engine looks for no pack of a season for which it is false (`upgrade.md`).

## Reading a release

`read` takes a show's video files and reads all of them in one numbering.
A file's numbers are the codes in its name (`vfs::parse_se_all`), or the one `vfs::codeless_episode_files` maps it to.
A coded file in a directory of extras (`vfs::in_extras_dir`) has only the numbers no file outside such a directory is coded for, among the files read and those of its own name group (`a_file_among_extras_has_only_the_episodes_no_other_file_is_coded_for`).
So `Extras/Animatics - S01E01 Pilot.mkv` is no copy of the pilot beside `Show S01E01.mkv`, and an episode in the wrong folder still is one.
The names alone decide this, so where a person moved the show's own file to another episode, a new reading does not leave the first one to an extra.
The first of these that applies says whose numbers they are:

1. The show has no translation: TMDB's.
2. A file names an episode the search does not have, whether TMDB has it or not: TMDB's.
3. TMDB does not have one of the numbers, and one of them, the same or another, has a different number at TMDB: the search's, whatever the release was fetched for.
   Money Heist's S05E01 is both: TMDB has no S05E01, and the episode is S03E01 there.
4. The release was fetched for a TMDB episode the search has no counterpart of: TMDB's, since such an episode is searched for by TMDB's number.
5. Otherwise: the search's.

In the search's numbering each number is translated.

`read_by_name_group` reads a release whose names point to several titles one name group at a time (`placing::name_groups`) and joins the readings in the order of the files it was given.
The check (`acquire::read_release`) and `schema_v10::show_placements`, which the placing, a correction and the upgrade's pack weighing use, both read through it, so they give each file the same episodes.
With no translation it is `read`, since each file is then read on its own.

Step 3 comes before step 4 because of complete sets.
One of Money Heist fetched for S01E01, which the search has no counterpart of, holds seasons 4 and 5, which TMDB does not have.
Read in TMDB's numbering, its `S03` would be served as TMDB's season 3, which is the search's S05 (`a_set_with_an_episode_tmdb_lacks_is_translated_whatever_it_was_fetched_for`).
The files of its `S01` and `S02` have no episode.

Step 3 needs a file that translating would move.
A pack of another cut that only has more episodes than TMDB's puts no file in a wrong slot when it is read as named, and the owner chose to accept such packs (`a_pack_of_a_longer_cut_stays_as_named`).
Nor does a pack of a season numbered alike lose the episode it was fetched for because Cinemeta has a stale id for it (`a_stale_id_does_not_take_an_episode_from_its_pack`).

With no translation, `episode_files()` gives what `vfs::show_episode_files` gives (`with_no_numbering_a_release_reads_as_before`), except for a clip about an episode that is listed before it.
A file `selection::is_a_clip` takes for one does not have the episode (rulings 119 and 125 of the points plan, `a_clip_listed_first_does_not_have_the_episode`, `a_file_is_measured_by_what_it_holds_of_an_episode`), so no fetch or upgrade checks a release by a clip or puts a slot on one.
The slots ask the same function, but they also know which files an admin keeps or placed by a correction, and this module does not.
The caller sets a corrected file's episodes beside these (`acquire::episode_files_as_corrected`), and nobody keeps a file of a release that is still being fetched.
Where a kept file is left out all the same, a larger file of the episode is checked and gets the slot, and the next scan moves the slot to the kept one.

A special keeps its number and does not decide the numbering, and neither does a search for one.
A file that names no episode does not decide it either.

`numbering_of` says how a file's name was read:

| `FileNumbering` | The file's episodes |
|---|---|
| `AsNamed` | The ones its name gives, or none if it names none |
| `Translated` | Others than its name gives |
| `NotInTmdb` | None, because TMDB lists none of those its name gives |

A file of two episodes takes the ones TMDB has, and is `Translated` if that is one of them.
In a translated release, a file whose numbers are the same in both numberings is `AsNamed`, since its own name already gives TMDB's numbers.

`as_written` goes the other way: for a file and one of its TMDB episodes, it gives the number in the file's name.

## Reading a release's name

`named_seasons` makes the same choice from the seasons a release's name gives, and says which TMDB seasons the release holds.
The search has to have every season named, and steps 3 to 5 then take every episode it has in them.

| Name, for Money Heist found by S02E01 | Answer |
|---|---|
| `S03-S04` | `Whole(2)` |
| `S03` | `PartOf(2)` |
| `S05` | `Whole(3)` |
| `S03-S05` | `Several(2, 3)` |
| `S01-S05` | `Several(1, 3)` |
| `S02` | `NotInTmdb(2)` |

For a name read in the search's numbering, `Whole` needs every episode TMDB lists in the season.
A name read in TMDB's numbering is not checked, as today: one season gives `Whole` even when TMDB has no such season, so `S06` gives `Whole(6)`.
A season none of whose episodes TMDB lists counts as a season of its own: `S01-S02` is `Several(1, 2)`.
Alone it is `NotInTmdb`, with the number in the name, and the release holds nothing of the TMDB season of that number.
Found by S01E01, which the search has no counterpart of, `S01` is TMDB's season and gives `Whole(1)`, while `S05`, a season TMDB does not have, still gives `Whole(3)`.
The numbers of `Several` are TMDB's.
`S02-S03` would give 2 for both, the search's own season 2 and TMDB's, so there they are the name's.
Specials among a season's episodes do not make it several seasons.
