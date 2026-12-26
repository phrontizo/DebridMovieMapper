# `points.rs`

The kinds a release or a file can be of, the points an admin gives each kind, and their sum, and the one place where the quality of two copies is compared.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-points-design.md`.
The module does no I/O.
The settings record holds the points an admin set (`settings.md`), and the running configuration carries them as `QualityPrefs::points`.
Search results are ranked by them (`release.md`), and so is every copy, by the comparisons below.
An admin sets them on the Settings page (`ui.md`).

## The kinds

| Row | Kinds, in the order of the Settings page |
|---|---|
| `Resolution` | `P2160`, `P1440`, `P1080`, `P720`, `P576`, `P480` (480p and lower) |
| `Source` | `Remux`, `BluRay`, `Web`, `Hdtv` |
| `Codec` | `Hevc`, `Av1`, `H264`, `Another` (stated, and none of the three) |
| `Picture` | `Sdr`, `Hdr10`, `Hdr10Plus`, `Hlg`, `DolbyVisionWithHdr10`, `DolbyVisionOnly` |
| `Sound` | `TrueHdAtmos`, `DdPlusAtmos`, `DtsX`, `TrueHd`, `DtsHdMa`, `Lossless` (FLAC, PCM and the like), `DdPlus`, `Dts`, `Dd`, `Aac`, `Another` |
| `Channels` | `SevenOne` (or more), `FiveOne`, `Stereo`, `Mono` |

`Sound` and `Channels` are those of one sound track of the file, which `languages::counted_track` picks (rule 38, `languages.md`), or what the names say until the file is read.
A commentary is never that track, so it has no points and no "Never".
`Channels::of` gives the kind of a count of channels, with the one for low sounds counted: eight or more are `SevenOne`, six and seven `FiveOne`, two to five `Stereo` (rule 35, `a_channel_count_is_of_the_kind_it_reaches`).

The derived order of each enum is this one, so of two resolutions the higher is the `min`.
`ALL` lists the kinds of a row, and `AKind` is one kind of any row.

`Resolution::of` takes the highest kind that is not above a height: 1200 is `P1080`, 540 and 360 are `P480`, and 0, which is how a quality records an unknown resolution, is `None`.
`Source::of_tier` gives back the source whose `release::Source::tier_score` a quality stored.
A camera recording and an untagged source both have tier 0 and are `None`.

`kind_words` gives each of the 35 kinds the words the pages use for it, and `part_words` those of the six rows of `Points::parts`, a resolution or a source DMM does not know being "not known", and any other kind that nothing says "not stated" (`every_kind_has_words`).
For a file not read for its sound yet the two rows of the sound are "not read yet" in its place.

`Kinds` holds one kind of each row, with `None` for a kind that nothing says.
`release::ReleaseInfo::kinds` gives those of a release's name, or of its file when DMM read the release before (`languages::as_read`), and `release.md` says how a name is read.
`release::QualitySummary::kinds` gives those of a copy's file: of its names as the quality is stored, and of the file itself on a record `languages::Judged::as_judged` hands out (`languages.md`).
`Kinds::known` is true when both the resolution and the source are known.

## The points

`Points` holds a `Kind` for each of the 35 kinds, which is its points and whether "Never" is ticked, and the step, which is how many more points another copy needs to replace one.
`Points::default` is the table DMM starts with (rules 1 and 35), with a step of 20, with "Never" on 2160p and 1440p (rule 26) and with every kind of the sound and the channels at 0.
`Points::seeded` is that table for a database whose switches HEVC and HDR and whose highest resolution stood as given: 0 for HEVC where it was off, 4 for each HDR and Dolby Vision kind where HDR was on (rule 5), and "Never" on every resolution above the highest.
`Points::switches` goes the other way and says how the two switches stand for some points, and `turn_switches` sets the points of a switch that an older build turned (`settings.md`).

`Points::limit` says in the same way which highest resolution the points stand for: the greatest of 720p, 1080p and 2160p that is not above the highest allowed resolution, and 720p where that is lower or every resolution is on "Never" (`the_limit_is_the_greatest_not_above_what_is_allowed`).
`Points::turn_limit` applies one that an older build turned.
Nothing changes where the points stand for it already.
Otherwise every resolution above the new one goes on "Never", those between the highest allowed one and the new one come off it, and the resolutions below keep what they have, a "Never" on 480p among them (`a_limit_that_is_turned_takes_the_resolutions_between_with_it`, `a_limit_that_is_turned_is_the_one_the_points_stand_for`).
`KIND_FIELDS` names each kind as the record writes it, with its two fields in the Settings page's form.

A kind has from -10,000 to 10,000 points and the step is from 1 to 10,000 (`KIND_LIMITS`, `STEP_LIMITS`).
`Points` decodes itself and keeps to them: a number outside its limits becomes the nearest one inside, and a fraction loses the part after its point (`stored_points_are_brought_inside_their_limits`).
A kind that is missing, or whose points are no number, has the points DMM starts with, and a "Never" that is neither true nor false is not ticked.
Only a value that is no JSON object does not decode.

`Points::total` is the sum of the six rows, and `Points::parts` gives each row's kind with the points it counts as.
A codec, a format of sound or a channel count that nothing says counts as the lowest points of its row, and a picture that nothing says counts as SDR (rules 6 and 36, `a_name_that_gives_no_sound_counts_as_the_lowest`).

When the resolution or the source is not known, every row counts as its lowest points, except the one of those two that is known (rule 7).
Any other stated kind then keeps its name in `parts` and loses its own points.
A known copy therefore never has fewer points than an unknown one of the same resolution, whatever the points are (`a_known_copy_never_has_fewer_points_than_an_unknown_one_of_its_resolution`).

`Points::ruled_out` gives the first stated kind that is "Never", in the order of the rows.
A kind that nothing says rules nothing out, though it counts as the lowest or as SDR (rule 8).
A stated kind rules a copy out even when its resolution or source is not known.

### The sound and the channels

`Points::sound_matters` says whether the two rows can make a difference between two copies: two kinds of one row have different points, or one of either row is on "Never" (rule 40, `the_sound_matters_once_two_kinds_of_a_row_differ_or_one_is_never`).
While it is false no file waits to be read for its sound, and with every kind at 0 no sound changes a comparison (`a_sound_at_0_changes_no_comparison`, and at the planners `a_sound_at_0_moves_no_slot` and `a_sound_at_0_changes_nothing_dedup_deletes`).
`Points::atmos_matters` says the same of DD+ and DD+ Atmos alone, for the files read before DMM read which of the two they are (`languages.md`).
`Points::of_a_track` gives what one sound track is worth, by which the track that counts is picked.

`Points::names_no_sound` says of stored points that a build without the two rows wrote them, and `Points::take_the_sound_of` gives the two rows what they have in other points.
Start-up uses both when this build comes back after such a build (rule 43, `settings.md`).

### A change of the points

`revalued` says what a change from one set of points to another does to one copy, for the screen that asks before the change is saved (rule 29, `ui.md`).
It takes the copy's quality under each of the two, since another of its sound tracks can count under the new points.
It says whether the new points alone rule its kind out, and whether its total falls, rises or stays (`a_change_rules_a_copy_out_once_and_moves_its_points_either_way`).
`Points::lets_more_win` says whether a change can let a release beat a copy that kept its points: the step falls, a kind's number rises, or a "Never" is taken off.

## Comparing two copies

Dedup, the selection repoint, `observe`'s pack gate, the upgrade engine and the pages ask the functions of this module which of two copies is better.
All of them read the six kinds through `QualitySummary::kinds`, so the size of the image counts wherever no name gives a resolution, for a "Never" on a resolution too (`the_size_of_the_image_counts_in_every_comparison`).
A test in `mapper.rs` (`only_points_compares_two_copies`) fails when a `source_tier` or a `resolution` is compared or used as the key of an order anywhere else, or the points of a copy are taken there.
Only `release.rs`, which ranks search results, takes a total too, and `releases.rs` the points of each kind, which the release list shows.
A copy's page shows those of a file and the kind of it that is ruled out, and takes them from `shown_parts`, which nothing else may call.
A resolution may be held against 0, which says that no name gives it.
The test also fails when it finds no comparison in `points.rs` itself, since it then reads nothing.
It cannot see a comparison of values copied out of a quality first.
The VFS still weighs two files itself, by the resolution and source their names tag, while both would be shown under one name and no slot names either (`ShownCopy::beats`).
Once they are read the selection pass gives such an episode a slot, by `rank` (`selection.md`).
The languages of a file, a kept file, a pick and a turned-away release come before the points, and the callers ask about them first (`languages.md`, `selection.md`).

### The rank of a copy

`rank` gives a copy its `Rank` among the copies of its film or episode, and the greater one serves.
A `Rank` compares four things in this order: no kind of the copy is ruled out, its points, its resolution and source are both known, and its tracks were checked (rules 20 and 22).
A copy with no recorded quality ranks as one of which nothing is known.

No resolution stands above another by itself, only by its points: an admin who gives 1080p more than 2160p has the 1080p copy served, kept and fetched (`a_lower_resolution_wins_when_the_points_say_so`).
With the starting points no lower resolution ever wins, whatever the other kinds (`no_lower_resolution_wins_with_the_starting_points`).

### Files not read yet

A copy whose file still has to be read for its picture neither takes a slot nor loses one, makes no copy redundant, and is neither replaced nor deleted for its points (rule 19).
The same goes for one that still has to be read for its sound, while the sound can make a difference (rule 40).
`Rank::due` says so of a quality: one with `kinds_due` set, or none at all.
`takes_slot`, `Weight::makes_redundant`, `improvement`, `bar` and `may_gather` ask it themselves.
`languages.md` says which files count as not read.

### Moving a slot

`takes_slot` says whether a slot may leave one copy for another.
It may for a greater rank once both files were read, and it stays at an equal one, so two equal copies never trade a slot.
A slot leaves a checked copy for an unchecked one only when the unchecked one's resolution has more points, or when the checked one alone is ruled out (`a_slot_moves_to_a_higher_rank_and_off_a_checked_copy_only_for_the_resolution`, `a_ruled_out_copy_ranks_below_every_other_and_gives_its_slot_to_any`).
`languages::takes_slot` is another function, which the callers ask before it.
A film with no slot asks `takes_slot` too, against the copy the tree shows (`selection.md`).

A `Weight` holds what the question needs of a copy: its rank, the points of its resolution, and whether it still has to be read.
`Weight::makes_redundant` answers whether one copy may cost another its place, for dedup, for the prune after a swap and for the test before a release is staged.
It asks for a rank that is as high, and lets an unchecked copy cost a checked one only where a slot would leave the checked one for it.
Dedup and the slot therefore never disagree about the better copy (ruling 37 of the points plan, `a_copy_makes_another_redundant_only_where_a_slot_would_leave_it`).

### Replacing a copy

`improvement` says whether a release improves on a copy, as `None` or `Upgrade`.
The first line that applies decides:

| The release or the copy | Answer |
|---|---|
| The release is not ready, still has to be read or is of a ruled-out kind | `None` |
| The copy still has to be read | `None` |
| The copy is of a ruled-out kind | `Upgrade` |
| The release's resolution or source is not known | `None` |
| The copy's resolution or source is not known, or its tracks were not checked | `Upgrade` for at least as many points |
| Any other | `Upgrade` for at least the step more points |

The first line alone is `may_be_taken`.
A copy of a resolution on "Never" is of a ruled-out kind, so any release the first line lets through replaces it, one of a lower resolution or of none that is known too (rules 22 and 26, `a_copy_of_a_resolution_on_never_gives_way_to_any_release_that_is_not`).

An `Upgrade` always has a greater rank than the copy it replaces, since the upgrade engine adopts only a release that passes its check (`every_improvement_ranks_higher`).
No such swap is therefore undone by another one, by dedup or by a repoint.
A pack that gathers a season is no `Upgrade` (see Packs below).
`gains_the_step` asks for the step alone, and `is_ruled_out` says that a copy which was read is of a ruled-out kind, which is how the upgrade engine finds the copies any allowed release replaces (`upgrade.md`).
Each better source replaces a copy of the same codec with the starting points, and HEVC alone replaces nothing (`each_better_source_replaces_a_copy_of_the_same_codec`, `hevc_alone_replaces_nothing`).

`is_unknown_quality` says that the resolution or the source of a copy is not known.
`tagged` says which of the two a name gave, for the quality backfill.

`bar` picks the copy a release has to improve on when a swap deletes several (`the_bar_is_the_best_copy_a_swap_would_delete`).
It is the one of the greatest rank, the first of equal ones.
It counts as not read while any of the copies does, since the swap would delete that one too (`one_unread_copy_of_a_film_holds_back_the_swap_that_would_delete_it`).
`set_no_bar` says which copies of a film are left out before `bar` is asked, unless they are the one that serves: those that rank above the best checked copy but may not displace it (`a_copy_that_could_not_take_the_slot_from_a_checked_one_sets_no_bar`, `upgrade.md`).
The film pass leaves out a dub too, which it tells by the names and the tracks.

### Packs

`may_gather` asks whether an episode may go into a pack: when it loses less than the step, and always when only its present copy is of a ruled-out kind (rule 23).
The pack's resolution and source must be known, and both files must have been read.
A pack gives an episode up for a single only for an `Upgrade`.
Gathering allows less than the step and splitting asks for all of it, so no episode goes round between one pack and one single (`no_episode_goes_round_between_a_pack_and_a_single`).
That holds for the pair alone.
When the single's torrent stays after the gathering, because it holds another title or a file DMM could not place, and it ranks above the pack, consolidation leaves the episode's slot on it (`upgrade::left_to_better_copies`, ruling 38 of the points plan).
With three copies, each step can be allowed though the last one ends where the first began.
Consolidation leaves a season alone once a pack holds it, until a new episode airs, so this does not repeat from day to day and no copy is lost.
A pack replaces a pack whole when every episode gains the step at its own file or is of a ruled-out kind there (rule 24, `upgrade::a_better_pack`, which asks `improvement`, `is_ruled_out` and `gains_the_step`).
`keeps_the_source` compares the points of the two sources alone, for a file that is unchecked only for its languages (`upgrade.md`).
