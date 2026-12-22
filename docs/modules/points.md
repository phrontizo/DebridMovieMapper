# `points.rs`

The kinds a release or a file can be of, the points an admin gives each kind, and their sum, and the one place where the quality of two copies is compared.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-points-design.md`.
The module does no I/O.
The settings record holds the points an admin set (`settings.md`), and the running configuration carries them as `QualityPrefs::points`.
Nothing compares releases or copies by them yet: `release::score` still ranks releases (`release.md`), the comparisons below go by resolution, source and score, and no page shows the points.

## The kinds

| Row | Kinds, in the order of the Settings page |
|---|---|
| `Resolution` | `P2160`, `P1440`, `P1080`, `P720`, `P576`, `P480` (480p and lower) |
| `Source` | `Remux`, `BluRay`, `Web`, `Hdtv` |
| `Codec` | `Hevc`, `Av1`, `H264`, `Another` (stated, and none of the three) |
| `Picture` | `Sdr`, `Hdr10`, `Hdr10Plus`, `Hlg`, `DolbyVisionWithHdr10`, `DolbyVisionOnly` |

The derived order of each enum is this one, so of two resolutions the higher is the `min`.
`ALL` lists the kinds of a row, and `AKind` is one kind of any row.

`Resolution::of` takes the highest kind that is not above a height: 1200 is `P1080`, 540 and 360 are `P480`, and 0, which is how a quality records an unknown resolution, is `None`.
`Source::of_tier` gives back the source whose `release::Source::tier_score` a quality stored.
A camera recording and an untagged source both have tier 0 and are `None`.

`Kinds` holds one kind of each row, with `None` for a kind that nothing says.
`release::ReleaseInfo::kinds` gives those of a release's name, and `release.md` says how a name is read.
`release::QualitySummary::kinds` gives those of a copy's file: of its names as the quality is stored, and of the file itself on a record `languages::Judged::as_judged` hands out (`languages.md`).
`Kinds::known` is true when both the resolution and the source are known.

## The points

`Points` holds a `Kind` for each of the 20 kinds, which is its points and whether "Never" is ticked, and the step, which is how many more points another copy needs to replace one.
`Points::default` is the table DMM starts with (rule 1), with a step of 20.
`Points::seeded` is that table for a database whose switches HEVC and HDR stood as given: 0 for HEVC where it was off, and 4 for each HDR and Dolby Vision kind where HDR was on (rule 5).
`Points::switches` goes the other way and says how the two switches stand for some points, and `turn_switches` sets the points of a switch that is turned (`settings.md`).
`KIND_FIELDS` names each kind as the record writes it, with its two fields in the Settings page's form.

A kind has from -10,000 to 10,000 points and the step is from 1 to 10,000 (`KIND_LIMITS`, `STEP_LIMITS`).
`Points` decodes itself and keeps to them: a number outside its limits becomes the nearest one inside, and a fraction loses the part after its point (`stored_points_are_brought_inside_their_limits`).
A kind that is missing, or whose points are no number, has the points DMM starts with, and a "Never" that is neither true nor false is not ticked.
Only a value that is no JSON object does not decode.

`Points::total` is the sum of the four rows, and `Points::parts` gives each row's kind with the points it counts as.
A codec that nothing says counts as the lowest points of its row, and a picture that nothing says counts as SDR (rule 6).

When the resolution or the source is not known, every row counts as its lowest points, except the one of those two that is known (rule 7).
A stated codec or picture then keeps its name in `parts` and loses its own points.
A known copy therefore never has fewer points than an unknown one of the same resolution, whatever the points are (`a_known_copy_never_has_fewer_points_than_an_unknown_one_of_its_resolution`).

`Points::ruled_out` gives the first stated kind that is "Never", in the order of the rows.
A kind that nothing says rules nothing out, though it counts as the lowest or as SDR (rule 8).
A stated kind rules a copy out even when its resolution or source is not known.

## Comparing two copies

Dedup, the selection repoint, `observe`'s pack gate, the upgrade engine and the pages ask the functions of this module which of two copies is better.
A test in `mapper.rs` (`only_points_compares_two_copies`) fails when a `source_tier` is compared, or a quality's `score` read, anywhere else; only `release.rs`, which works the score out, reads it too.
It also fails when it finds no comparison in `points.rs` itself, since it then reads nothing.
The test cannot see a comparison of two resolutions, or one of values copied out of a quality first.
The VFS still weighs two files itself, by the resolution and source their names tag, when both would be shown under one name (`ShownCopy::beats`).
The languages of a file, a kept file, a pick and a turned-away release come before quality, and the callers ask about them first (`languages.md`, `selection.md`).
`rank`, `may_gather`, `may_split` and `keeps_the_source` take the `QualityPrefs` for the points they will read, and read nothing of them yet.

`rank` gives a copy its `Rank` among the copies of its film or episode: resolution, then source tier, then checked before `unverified`.
An untagged axis is 0 and a copy with no recorded quality ranks below everything, so an unknown copy is the lowest at its resolution, while a known resolution stays a floor (a 1080p copy with an untagged source outranks a 720p one).
The highest resolution and the score play no part in it.
`takes_slot` says whether a slot may leave one rank for another: for a greater one, but from a checked copy to an unchecked one only for a higher resolution (`a_slot_moves_to_a_higher_rank_and_off_a_checked_copy_only_for_the_resolution`).
`languages::takes_slot` is another function, which the callers ask before it.
`tie_break` orders copies of one rank where an order is needed, by the score.

`improvement` says whether a release improves on a copy, as `None`, `Upgrade` or `Downgrade`.
It follows the order of `release::score`, so upgrades stay consistent with acquisition: an `Upgrade` is a strict score gain with a higher resolution, or with a higher source tier at the same resolution.
It is never a lower tier at the same resolution, even one that out-scores the owned copy on the HEVC or bitrate bonuses, since consolidation could then fold such singles back into the lower-tier pack they were split from, every visit.
A copy whose tracks could not be checked (`unverified`) is also improved by any cached release with at least its score and at least its resolution, which happens once, because the upgrade pass adopts only a release that passes its probe.
`effective_score` puts a copy above `MAX_RESOLUTION` so far down that any cached release within it outscores the copy, which is how a corrective downgrade is recognised after the setting was lowered.
Such a copy is corrected by a release with a tagged resolution even when its source is untagged; `upgrade::rank_changes` orders tagged sources first, so that release is adopted only when no tagged one at its resolution qualifies.

A quality is unknown (`is_unknown_quality`) when its resolution or its source tier is untagged (`tagged`), and so is a copy with none recorded (`QualitySummary::unknown()`).
Within the ceiling any known cached release at or above the tagged resolution of an unknown copy is an `Upgrade` over it, whatever the scores, and an unknown release improves nothing.
A lower resolution is none, since that would be a downgrade without its switch.
A copy above the ceiling is never unknown, whatever its tier.

`bar` picks the copy a release has to improve on when a swap deletes several (`the_bar_is_the_best_copy_a_swap_would_delete`).
It is a known copy before an unknown one, then the highest `effective_score`, then the first given, but an unknown copy within the ceiling at a higher resolution than that one sets the bar instead.
`ceiling_floor` is the highest resolution within the ceiling that a title owns, and `drop_downgrades_below` drops the corrective downgrades below it.

`may_gather` asks whether an episode may go into a pack and `may_split` whether a pack may give it up for a single: both when neither the resolution nor the source tier gets lower, an untagged one being the lowest on either side.
`keeps_the_source` compares the source tier alone, for a file that is unchecked only for its languages (`upgrade.md`).
