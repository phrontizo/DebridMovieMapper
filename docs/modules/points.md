# `points.rs`

The kinds a release or a file can be of, the points an admin gives each kind, and their sum.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-21-points-design.md`.
The module does no I/O.
The settings record holds the points an admin set (`settings.md`), and the running configuration carries them as `QualityPrefs::points`.
Nothing compares releases or copies by them yet: `release::score` still ranks releases (`release.md`), and no page shows the points.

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
