//! The kinds a release or a file can be of (its resolution, source, codec and picture), the points
//! an admin gives each kind, and their sum; and the one place where the quality of two copies is
//! compared. The rule numbers are those of the design
//! `docs/superpowers/specs/2026-12-21-points-design.md`. No I/O.

use crate::config::QualityPrefs;
use crate::release::{QualitySummary, ReleaseInfo};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::ops::RangeInclusive;

// Each enum lists its kinds in the order of the Settings page, and the derived `Ord` is that
// order: `P2160` sorts before `P480`, so the higher of two resolutions is their `min`.

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum Resolution {
    P2160,
    P1440,
    P1080,
    P720,
    P576,
    /// 480p and lower.
    P480,
}

impl Resolution {
    pub const ALL: [Self; 6] = [
        Self::P2160,
        Self::P1440,
        Self::P1080,
        Self::P720,
        Self::P576,
        Self::P480,
    ];

    /// The highest kind not above `height`, and `P480` for a height below them all. 0 is how a
    /// quality records a resolution nobody knows.
    pub fn of(height: u16) -> Option<Self> {
        match height {
            0 => None,
            2160.. => Some(Self::P2160),
            1440.. => Some(Self::P1440),
            1080.. => Some(Self::P1080),
            720.. => Some(Self::P720),
            576.. => Some(Self::P576),
            _ => Some(Self::P480),
        }
    }

    /// The height it is named after, which [`Self::of`] gives it back for.
    pub fn height(self) -> u16 {
        match self {
            Self::P2160 => 2160,
            Self::P1440 => 1440,
            Self::P1080 => 1080,
            Self::P720 => 720,
            Self::P576 => 576,
            Self::P480 => 480,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum Source {
    Remux,
    BluRay,
    Web,
    Hdtv,
}

impl Source {
    pub const ALL: [Self; 4] = [Self::Remux, Self::BluRay, Self::Web, Self::Hdtv];

    /// The source whose [`Self::tier`] is `tier`. 0 is a source nobody knows.
    pub fn of_tier(tier: i64) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.tier() == tier)
    }

    /// Its `release::Source::tier_score`, the form a quality records it in.
    pub fn tier(self) -> i64 {
        use crate::release::Source as Named;
        let named = match self {
            Self::Remux => Named::Remux,
            Self::BluRay => Named::BluRay,
            Self::Web => Named::Web,
            Self::Hdtv => Named::Hdtv,
        };
        named.tier_score()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum Codec {
    Hevc,
    Av1,
    H264,
    /// A codec that is stated and is none of the three.
    Another,
}

impl Codec {
    pub const ALL: [Self; 4] = [Self::Hevc, Self::Av1, Self::H264, Self::Another];
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum Picture {
    Sdr,
    Hdr10,
    Hdr10Plus,
    Hlg,
    /// Dolby Vision beside a picture that a player without Dolby Vision can show.
    DolbyVisionWithHdr10,
    DolbyVisionOnly,
}

impl Picture {
    pub const ALL: [Self; 6] = [
        Self::Sdr,
        Self::Hdr10,
        Self::Hdr10Plus,
        Self::Hlg,
        Self::DolbyVisionWithHdr10,
        Self::DolbyVisionOnly,
    ];
}

/// One kind of any row.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum AKind {
    Resolution(Resolution),
    Source(Source),
    Codec(Codec),
    Picture(Picture),
}

/// What a page calls `kind`.
pub(crate) fn kind_words(kind: AKind) -> &'static str {
    match kind {
        AKind::Resolution(Resolution::P2160) => "2160p",
        AKind::Resolution(Resolution::P1440) => "1440p",
        AKind::Resolution(Resolution::P1080) => "1080p",
        AKind::Resolution(Resolution::P720) => "720p",
        AKind::Resolution(Resolution::P576) => "576p",
        AKind::Resolution(Resolution::P480) => "480p and lower",
        AKind::Source(Source::Remux) => "Remux",
        AKind::Source(Source::BluRay) => "BluRay",
        AKind::Source(Source::Web) => "WEB",
        AKind::Source(Source::Hdtv) => "HDTV",
        AKind::Codec(Codec::Hevc) => "HEVC",
        AKind::Codec(Codec::Av1) => "AV1",
        AKind::Codec(Codec::H264) => "H.264",
        AKind::Codec(Codec::Another) => "Another codec",
        AKind::Picture(Picture::Sdr) => "SDR",
        AKind::Picture(Picture::Hdr10) => "HDR10",
        AKind::Picture(Picture::Hdr10Plus) => "HDR10+",
        AKind::Picture(Picture::Hlg) => "HLG",
        AKind::Picture(Picture::DolbyVisionWithHdr10) => "Dolby Vision with an HDR10 picture",
        AKind::Picture(Picture::DolbyVisionOnly) => "Dolby Vision only",
    }
}

/// What a page calls the four rows of [`Points::parts`]: each kind in its own words
/// ([`kind_words`]), a resolution or a source DMM does not know as "not known", since a name can
/// state a source that is none of the four, and a codec or a picture nothing says as "not stated".
/// A picture nothing says counts as SDR, and is called so, but not where the resolution or the
/// source is not known: every picture then counts as the lowest of its row (rules 6 and 7).
pub(crate) fn part_words(parts: &[(Option<AKind>, i64); 4]) -> [&'static str; 4] {
    let [resolution, source, codec, picture] = parts.map(|(kind, _)| kind);
    let no_picture = if resolution.is_some() && source.is_some() {
        "SDR (not stated)"
    } else {
        "Picture not stated"
    };
    [
        resolution.map_or("Resolution not known", kind_words),
        source.map_or("Source not known", kind_words),
        codec.map_or("Codec not stated", kind_words),
        picture.map_or(no_picture, kind_words),
    ]
}

/// What a release or a file is, as far as its name or the file says. `None` is a kind nothing says.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Kinds {
    pub resolution: Option<Resolution>,
    pub source: Option<Source>,
    pub codec: Option<Codec>,
    pub picture: Option<Picture>,
}

impl Kinds {
    /// Whether both the resolution and the source are known (rule 7).
    pub fn known(&self) -> bool {
        self.resolution.is_some() && self.source.is_some()
    }

    /// The four kinds in the order of the Settings page.
    fn stated(&self) -> [Option<AKind>; 4] {
        [
            self.resolution.map(AKind::Resolution),
            self.source.map(AKind::Source),
            self.codec.map(AKind::Codec),
            self.picture.map(AKind::Picture),
        ]
    }
}

/// The points a kind can have (rule 1).
pub(crate) const KIND_LIMITS: RangeInclusive<i64> = -10_000..=10_000;

/// What the step can be (rule 2).
pub(crate) const STEP_LIMITS: RangeInclusive<i64> = 1..=10_000;

/// The points of each HDR and Dolby Vision kind where the switch "HDR" was on (rule 5).
const HDR_ON: i32 = 4;

/// What an admin set for one kind: its points, and whether "Never" is ticked.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
pub struct Kind {
    pub points: i32,
    pub never: bool,
}

/// What an admin set for every kind, and the step: how many more points another copy needs to
/// replace one (rules 1 and 2). Decoding brings each number inside [`KIND_LIMITS`] or
/// [`STEP_LIMITS`], and fails only on a value that is no JSON object.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct Points {
    pub p2160: Kind,
    pub p1440: Kind,
    pub p1080: Kind,
    pub p720: Kind,
    pub p576: Kind,
    pub p480: Kind,
    pub remux: Kind,
    pub bluray: Kind,
    pub web: Kind,
    pub hdtv: Kind,
    pub hevc: Kind,
    pub av1: Kind,
    pub h264: Kind,
    pub another: Kind,
    pub sdr: Kind,
    pub hdr10: Kind,
    pub hdr10_plus: Kind,
    pub hlg: Kind,
    pub dolby_vision_with_hdr10: Kind,
    pub dolby_vision_only: Kind,
    pub step: u32,
}

/// One kind of [`Points`]: its name in the stored record, and its two fields in the Settings page's
/// form.
pub(crate) struct KindField {
    pub(crate) name: &'static str,
    pub(crate) points: &'static str,
    pub(crate) never: &'static str,
    pub(crate) of: fn(&mut Points) -> &mut Kind,
}

macro_rules! kind_fields {
    ($($kind:ident),* $(,)?) => {
        [$(KindField {
            name: stringify!($kind),
            points: concat!("points_", stringify!($kind)),
            never: concat!("never_", stringify!($kind)),
            of: |points| &mut points.$kind,
        }),*]
    };
}

/// Every kind, in the order of the Settings page.
pub(crate) const KIND_FIELDS: [KindField; 20] = kind_fields![
    p2160,
    p1440,
    p1080,
    p720,
    p576,
    p480,
    remux,
    bluray,
    web,
    hdtv,
    hevc,
    av1,
    h264,
    another,
    sdr,
    hdr10,
    hdr10_plus,
    hlg,
    dolby_vision_with_hdr10,
    dolby_vision_only,
];

impl<'de> Deserialize<'de> for Points {
    /// A record can be edited by hand or written by another build, so a kind that is missing or
    /// whose points are no number has the points DMM starts with, a "Never" that is neither true
    /// nor false is not ticked, and a fraction loses the part after its point.
    fn deserialize<D: Deserializer<'de>>(stored: D) -> Result<Self, D::Error> {
        let stored = serde_json::Map::<String, Value>::deserialize(stored)?;
        let number = |value: Option<&Value>, limits: RangeInclusive<i64>| {
            let value = value?;
            let whole = value
                .as_i64()
                .or_else(|| value.as_f64().map(|n| n as i64))?;
            Some(whole.clamp(*limits.start(), *limits.end()))
        };
        let mut points = Points::default();
        for field in &KIND_FIELDS {
            let Some(set) = stored.get(field.name) else {
                continue;
            };
            let kind = (field.of)(&mut points);
            if let Some(n) = number(set.get("points"), KIND_LIMITS) {
                kind.points = n as i32;
            }
            kind.never = set.get("never").and_then(Value::as_bool).unwrap_or(false);
        }
        if let Some(n) = number(stored.get("step"), STEP_LIMITS) {
            points.step = n as u32;
        }
        Ok(points)
    }
}

impl Default for Points {
    /// The points DMM starts with (rule 1).
    fn default() -> Self {
        let of = |points| Kind {
            points,
            never: false,
        };
        Points {
            p2160: of(2_160),
            p1440: of(1_440),
            p1080: of(1_080),
            p720: of(720),
            p576: of(576),
            p480: of(480),
            remux: of(80),
            bluray: of(60),
            web: of(30),
            hdtv: of(10),
            hevc: of(15),
            av1: of(0),
            h264: of(0),
            another: of(0),
            sdr: of(0),
            hdr10: of(0),
            hdr10_plus: of(0),
            hlg: of(0),
            dolby_vision_with_hdr10: of(0),
            dolby_vision_only: of(0),
            step: 20,
        }
    }
}

impl Points {
    /// The points of a database whose switches "HEVC" and "HDR" stood as given: 0 for HEVC where it
    /// was off, and 4 for each HDR and Dolby Vision kind where HDR was on, so that HEVC and HDR
    /// together stay under the step (rule 5).
    pub fn seeded(prefer_hevc: bool, prefer_hdr: bool) -> Points {
        let mut points = Points::default();
        if !prefer_hevc {
            points.hevc.points = 0;
        }
        if prefer_hdr {
            for kind in points.hdr_kinds() {
                kind.points = HDR_ON;
            }
        }
        points
    }

    /// The kinds of picture the switch "HDR" stood for.
    fn hdr_kinds(&mut self) -> [&mut Kind; 5] {
        [
            &mut self.hdr10,
            &mut self.hdr10_plus,
            &mut self.hlg,
            &mut self.dolby_vision_with_hdr10,
            &mut self.dolby_vision_only,
        ]
    }

    /// The two switches these points stand for, HEVC and HDR, in that order: on while HEVC, or any
    /// HDR or Dolby Vision kind, has more than 0 points. A build without the points reads them.
    pub(crate) fn switches(&self) -> (bool, bool) {
        let hdr = self.clone().hdr_kinds().iter().any(|kind| kind.points > 0);
        (self.hevc.points > 0, hdr)
    }

    /// Turn each switch these points stand for the other position of. HEVC gets the points
    /// [`Points::seeded`] gives it. HDR turned off takes every HDR and Dolby Vision kind above 0 to
    /// 0, and turned on every one at 0 to 4: a number below 0 is one an admin gave to avoid a kind,
    /// and stays, even where that leaves no kind for the switch to turn on. "Never" stays too.
    pub(crate) fn turn_switches(&mut self, prefer_hevc: bool, prefer_hdr: bool) {
        let (hevc, hdr) = self.switches();
        if hevc != prefer_hevc {
            self.hevc.points = Points::seeded(prefer_hevc, prefer_hdr).hevc.points;
        }
        if hdr != prefer_hdr {
            for kind in self.hdr_kinds() {
                kind.points = match kind.points {
                    0 if prefer_hdr => HDR_ON,
                    1.. if !prefer_hdr => 0,
                    points => points,
                };
            }
        }
    }

    /// The sum of the points of the four kinds (rules 3, 6 and 7), as [`Points::parts`] counts them.
    pub fn total(&self, kinds: &Kinds) -> i64 {
        self.parts(kinds).iter().map(|(_, points)| points).sum()
    }

    /// The first kind `kinds` states that is "Never". A kind nothing says rules nothing out
    /// (rule 8).
    pub fn ruled_out(&self, kinds: &Kinds) -> Option<AKind> {
        kinds
            .stated()
            .into_iter()
            .flatten()
            .find(|kind| self.of(*kind).never)
    }

    /// Whether "Never" is ticked for `kind`.
    pub(crate) fn is_never(&self, kind: AKind) -> bool {
        self.of(kind).never
    }

    /// Whether a change to `new` can let a release beat a copy that kept its points: the step is
    /// smaller, a kind has more points, or a "Never" is gone.
    pub(crate) fn lets_more_win(&self, new: &Points) -> bool {
        let (mut was, mut is) = (self.clone(), new.clone());
        new.step < self.step
            || KIND_FIELDS.iter().any(|field| {
                let (was, is) = ((field.of)(&mut was), (field.of)(&mut is));
                is.points > was.points || (was.never && !is.never)
            })
    }

    /// Each row's kind, `None` where nothing says it, with the points it counts as.
    ///
    /// A codec nothing says counts as the lowest of its row, and a picture nothing says as SDR
    /// (rule 6). Where the resolution or the source is not known, every row counts as its lowest
    /// but the one of those two that is known, so a stated codec or picture then keeps its name
    /// here and not its points (rule 7).
    pub fn parts(&self, kinds: &Kinds) -> [(Option<AKind>, i64); 4] {
        let known = kinds.known();
        let [resolution, source, codec, picture] = kinds.stated();
        let points = |kind: AKind| i64::from(self.of(kind).points);
        let lowest_resolution = || self.lowest(Resolution::ALL.map(AKind::Resolution));
        let lowest_source = || self.lowest(Source::ALL.map(AKind::Source));
        let lowest_codec = || self.lowest(Codec::ALL.map(AKind::Codec));
        let lowest_picture = || self.lowest(Picture::ALL.map(AKind::Picture));
        let picture_points = if known {
            points(picture.unwrap_or(AKind::Picture(Picture::Sdr)))
        } else {
            lowest_picture()
        };
        [
            (
                resolution,
                resolution.map_or_else(lowest_resolution, points),
            ),
            (source, source.map_or_else(lowest_source, points)),
            (
                codec,
                codec.filter(|_| known).map_or_else(lowest_codec, points),
            ),
            (picture, picture_points),
        ]
    }

    /// The fewest points among `row`, the kinds of one row.
    fn lowest<const N: usize>(&self, row: [AKind; N]) -> i64 {
        row.into_iter()
            .map(|kind| i64::from(self.of(kind).points))
            .min()
            .unwrap_or(0)
    }

    /// What the admin set for `kind`.
    fn of(&self, kind: AKind) -> Kind {
        match kind {
            AKind::Resolution(Resolution::P2160) => self.p2160,
            AKind::Resolution(Resolution::P1440) => self.p1440,
            AKind::Resolution(Resolution::P1080) => self.p1080,
            AKind::Resolution(Resolution::P720) => self.p720,
            AKind::Resolution(Resolution::P576) => self.p576,
            AKind::Resolution(Resolution::P480) => self.p480,
            AKind::Source(Source::Remux) => self.remux,
            AKind::Source(Source::BluRay) => self.bluray,
            AKind::Source(Source::Web) => self.web,
            AKind::Source(Source::Hdtv) => self.hdtv,
            AKind::Codec(Codec::Hevc) => self.hevc,
            AKind::Codec(Codec::Av1) => self.av1,
            AKind::Codec(Codec::H264) => self.h264,
            AKind::Codec(Codec::Another) => self.another,
            AKind::Picture(Picture::Sdr) => self.sdr,
            AKind::Picture(Picture::Hdr10) => self.hdr10,
            AKind::Picture(Picture::Hdr10Plus) => self.hdr10_plus,
            AKind::Picture(Picture::Hlg) => self.hlg,
            AKind::Picture(Picture::DolbyVisionWithHdr10) => self.dolby_vision_with_hdr10,
            AKind::Picture(Picture::DolbyVisionOnly) => self.dolby_vision_only,
        }
    }
}

// ---- Comparing two copies ----
//
// Every comparison of the quality of two copies is here, so that dedup, the selection repoint,
// `observe` and the upgrade engine agree on which is better. They go by the points of a copy's
// kinds (`QualitySummary::kinds`), what is ruled out, whether its resolution and source are known,
// and whether its tracks were checked. The languages of a file, a kept file, a pick and a release
// an admin turned away are asked first, by the callers. The VFS alone weighs two files itself, by
// the tags of their names, when both would be shown under one name (`vfs::ShownCopy::beats`).

/// A copy's place among the copies of its film or episode; the greater serves (rules 20 and 22).
/// The derived `Ord` goes field by field. Two copies of equal rank are as good as each other, and
/// nothing moves or goes for the difference. The highest resolution plays no part: replacing a copy
/// above it is the upgrade engine's job, under `ALLOW_RESOLUTION_DOWNGRADE`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Rank {
    /// None of its kinds is ruled out.
    allowed: bool,
    points: i64,
    /// Both its resolution and its source are known (rule 7).
    known: bool,
    /// Its tracks were checked, so it is not `unverified`.
    checked: bool,
}

impl Rank {
    /// Whether a copy of quality `q` still has to be read for its picture, so that its points must
    /// not cost or move a copy yet (rule 19). One with no quality has not even been judged by its
    /// name, and counts as not read.
    pub fn due(q: Option<&QualitySummary>) -> bool {
        q.is_none_or(|q| q.kinds_due)
    }
}

/// The [`Rank`] of a copy of quality `q`. One with none recorded ranks as a copy that nothing is
/// known of and that was not checked, above a copy of a ruled-out kind alone.
pub fn rank(q: Option<&QualitySummary>, prefs: &QualityPrefs) -> Rank {
    let kinds = q.map(QualitySummary::kinds).unwrap_or_default();
    Rank {
        allowed: prefs.points.ruled_out(&kinds).is_none(),
        points: prefs.points.total(&kinds),
        known: kinds.known(),
        checked: q.is_some_and(|q| !q.unverified),
    }
}

/// What decides whether a copy may stand in for another of its film or episode: the slot asks
/// [`Self::takes_slot_from`], and dedup and the prune after a swap ask [`Self::makes_redundant`],
/// so that the three never disagree about the better copy (ruling 37 of the points plan).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Weight {
    rank: Rank,
    /// The points of its resolution alone.
    of_the_resolution: i64,
    /// It still has to be read for its picture ([`Rank::due`]).
    due: bool,
}

impl Weight {
    /// The weight of a copy of quality `q`.
    pub fn of(q: Option<&QualitySummary>, prefs: &QualityPrefs) -> Weight {
        let kinds = q.map(QualitySummary::kinds).unwrap_or_default();
        Weight {
            rank: rank(q, prefs),
            of_the_resolution: prefs.points.parts(&kinds)[0].1,
            due: Rank::due(q),
        }
    }

    /// The weight once the copy has been read, taking its kinds for what they are now.
    pub fn once_read(self) -> Weight {
        Weight { due: false, ..self }
    }

    /// Whether a slot may leave the copy `cur` for this one: for a greater [`Rank`], once both were
    /// read (rule 19), and off a checked copy only as [`Self::may_displace`] says.
    pub fn takes_slot_from(&self, cur: &Weight) -> bool {
        self.rank > cur.rank && self.may_displace(cur)
    }

    /// Whether this copy may cost `other` its place in the library, quality alone asked: its rank
    /// is as high, both were read (rule 19), and `other` is no checked copy that a slot would not
    /// leave for this one ([`Self::may_displace`]).
    pub fn makes_redundant(&self, other: &Weight) -> bool {
        self.rank >= other.rank && self.may_displace(other)
    }

    /// Whether a slot may leave the copy `cur` for this one though this one ranks lower, where `cur`
    /// is above the highest resolution and is to be replaced, and this one is within it. This one
    /// must be of no ruled-out kind, and the rest is as for any move ([`Self::may_displace`]).
    pub fn may_correct(&self, cur: &Weight) -> bool {
        self.rank.allowed && self.may_displace(cur)
    }

    /// Whether both copies were read, and this one is checked or `other` is not. An unchecked copy
    /// displaces a checked one only when its resolution has more points (rule 20), since the
    /// upgrade engine takes a checked release of equal points in place of an unchecked copy and no
    /// pass may undo that, or when the checked one alone is ruled out (rule 22).
    fn may_displace(&self, other: &Weight) -> bool {
        let (to, from) = (&self.rank, &other.rank);
        !self.due
            && !other.due
            && (to.checked
                || !from.checked
                || (to.allowed && !from.allowed)
                || self.of_the_resolution > other.of_the_resolution)
    }
}

/// Whether a slot may leave the copy of quality `cur` for the one of quality `new`
/// ([`Weight::takes_slot_from`]). [`crate::languages::takes_slot`] is asked before this one.
pub fn takes_slot(
    new: Option<&QualitySummary>,
    cur: Option<&QualitySummary>,
    prefs: &QualityPrefs,
) -> bool {
    Weight::of(new, prefs).takes_slot_from(&Weight::of(cur, prefs))
}

/// Whether the resolution and the source of `q` are tagged by a name, in that order.
pub fn tagged(q: &QualitySummary) -> (bool, bool) {
    (q.resolution != 0, q.source_tier != 0)
}

/// Whether the resolution of `q`, a name's or else its image's, is above `highest`
/// (`MAX_RESOLUTION` as a height).
pub fn is_above(q: &QualitySummary, highest: u16) -> bool {
    // The higher resolution sorts first.
    let limit = Resolution::of(highest);
    let of_it = q.kinds().resolution;
    of_it.zip(limit).is_some_and(|(of_it, limit)| of_it < limit)
}

/// Whether a copy of quality `q` is of a ruled-out kind and does not wait to be read, so that any
/// release [`improvement`] lets through takes its place, whatever the points (rules 19 and 22).
pub fn is_ruled_out(q: &QualitySummary, prefs: &QualityPrefs) -> bool {
    !q.kinds_due && prefs.points.ruled_out(&q.kinds()).is_some()
}

/// The kinds a copy of quality `q` counts as with their points ([`Points::parts`]), and the one of
/// them that is ruled out, for its page (rule 33). Comparing two copies is for the functions above.
pub(crate) fn shown_parts(
    q: &QualitySummary,
    points: &Points,
) -> ([(Option<AKind>, i64); 4], Option<AKind>) {
    let kinds = q.kinds();
    (points.parts(&kinds), points.ruled_out(&kinds))
}

/// What a change of the points does to one copy, for the screen that asks before it is saved
/// (rule 29).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Revalued {
    /// The new points rule its kind out and the old ones do not.
    pub ruled_out: bool,
    /// Its points under the new set against those under the old one: `Less` when it loses some.
    pub points: std::cmp::Ordering,
}

/// What a change from `old` to `new` does to a copy of quality `q`. Its kinds are those known now,
/// from the file or, while that waits to be read, from its names ([`Rank::due`] says which).
pub fn revalued(q: Option<&QualitySummary>, old: &Points, new: &Points) -> Revalued {
    let kinds = q.map(QualitySummary::kinds).unwrap_or_default();
    Revalued {
        ruled_out: new.ruled_out(&kinds).is_some() && old.ruled_out(&kinds).is_none(),
        points: new.total(&kinds).cmp(&old.total(&kinds)),
    }
}

/// Whether the resolution or the source of `q` is not known. Such a copy counts as the lowest in
/// the other rows (rule 7), and any known release of at least its points replaces it
/// ([`improvement`]). A copy above `ceiling` (`MAX_RESOLUTION`) never counts as unknown: its
/// resolution is known and higher than anything DMM would fetch, so replacing it is a corrective
/// downgrade, under `ALLOW_RESOLUTION_DOWNGRADE`, whatever its source.
pub fn is_unknown_quality(q: &QualitySummary, ceiling: u16) -> bool {
    !is_above(q, ceiling) && !q.kinds().known()
}

/// The direction of a beneficial swap under the current prefs, or `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Improvement {
    None,
    Upgrade,
    Downgrade,
}

/// Whether replacing the copy of quality `current` by the release of quality `candidate` is worth
/// it under `prefs` (rules 18 to 22 and 26), and in which direction. The upgrade engine adopts only
/// a release whose probe passes, so a `candidate` counts as checked.
///
/// A `Downgrade` corrects a copy above the highest resolution, whatever the points. Within it an
/// `Upgrade` always has a greater [`Rank`] than the copy it replaces: the step more points, or the
/// same points and what the copy lacks, a check or a known resolution and source, or a kind that is
/// not ruled out. Such a swap is therefore not undone later, by another one, by dedup or by a
/// repoint (`every_improvement_ranks_higher`). A pack that gathers a season ([`may_gather`]) is no
/// `Upgrade`, and this says nothing of it.
///
/// A `current` above the highest resolution gives only `Downgrade`s and any other only `Upgrade`s,
/// which `upgrade::rank_changes` relies on.
pub fn improvement(
    current: &QualitySummary,
    candidate: &QualitySummary,
    prefs: &QualityPrefs,
) -> Improvement {
    let highest = prefs.max_resolution.height();
    let points = &prefs.points;
    let (cur, cand) = (current.kinds(), candidate.kinds());
    if !candidate.cached
        || candidate.kinds_due
        || is_above(candidate, highest)
        || points.ruled_out(&cand).is_some()
    {
        return Improvement::None;
    }
    if is_above(current, highest) {
        // A release that gives no resolution may be above the limit too, and the copy it would
        // delete is known.
        return match cand.resolution {
            Some(_) => Improvement::Downgrade,
            None => Improvement::None,
        };
    }
    if current.kinds_due {
        return Improvement::None;
    }
    let worth_it = if points.ruled_out(&cur).is_some() {
        true
    } else if !cand.known() {
        false
    } else if !cur.known() || current.unverified {
        points.total(&cand) >= points.total(&cur)
    } else {
        gains_the_step(current, candidate, prefs)
    };
    if worth_it {
        Improvement::Upgrade
    } else {
        Improvement::None
    }
}

/// The copy that sets the bar among several: the one a release has to improve on when a swap
/// deletes them all. `None` as a quality is a copy with none recorded, which counts as
/// [`QualitySummary::unknown`], and the answer is `None` when there is no copy.
///
/// It is the copy of the greatest [`Rank`] within the highest resolution, the first of equal ones,
/// so that a release that improves on it improves on every other. Where all are above the highest
/// resolution it is the one that is over by most. The bar counts as not read while any of the
/// copies does, since the swap would delete that one too (rule 19).
///
/// Each copy carries a `T` beside its quality, such as its torrent or what its file counts as, and
/// the bar comes with what the copy that sets it carries.
pub fn bar<T: Clone>(
    prefs: &QualityPrefs,
    copies: impl IntoIterator<Item = (Option<QualitySummary>, T)>,
) -> Option<(QualitySummary, T)> {
    let highest = prefs.max_resolution.height();
    let mut due = false;
    let mut best: Option<(QualitySummary, T)> = None;
    for (q, carried) in copies {
        due |= Rank::due(q.as_ref());
        let q = q.unwrap_or_else(QualitySummary::unknown);
        let sets_it = best.as_ref().is_none_or(|(b, _)| {
            match (is_above(&q, highest), is_above(b, highest)) {
                (false, true) => true,
                (true, false) => false,
                (false, false) => rank(Some(&q), prefs) > rank(Some(b), prefs),
                // The higher resolution sorts first.
                (true, true) => q.kinds().resolution < b.kinds().resolution,
            }
        });
        if sets_it {
            best = Some((q, carried));
        }
    }
    best.map(|(q, carried)| {
        let bar = QualitySummary {
            kinds_due: due,
            ..q
        };
        (bar, carried)
    })
}

/// Whether `candidate` has at least the step more points than `current` (rule 18), whatever else
/// speaks for or against it ([`improvement`]).
pub fn gains_the_step(
    current: &QualitySummary,
    candidate: &QualitySummary,
    prefs: &QualityPrefs,
) -> bool {
    let points = &prefs.points;
    let gains = points.total(&candidate.kinds()) - points.total(&current.kinds());
    gains >= i64::from(points.step)
}

/// Which of `copies`, those of one film, set no bar for a release while they do not serve the film
/// (rulings 43 and 50 of the points plan): those that rank above the best checked copy within the
/// highest resolution, though a slot would not leave that one for them ([`Weight::may_displace`]),
/// such as an AVI of the same resolution. Beside a checked copy that serves, such a copy gets no
/// slot and costs that one nothing, so it must not hold back its replacement. Whether it is the
/// copy that serves is the caller's to ask, and that one always sets the bar. One that still has to
/// be read is not among them: it holds back every swap ([`bar`]).
pub fn set_no_bar(prefs: &QualityPrefs, copies: &[Option<QualitySummary>]) -> Vec<bool> {
    let highest = prefs.max_resolution.height();
    // The weight of each copy within the highest resolution. One above it sets no bar beside them.
    let weights: Vec<Option<Weight>> = copies
        .iter()
        .map(|q| {
            let within = q.as_ref().is_some_and(|q| !is_above(q, highest));
            within.then(|| Weight::of(q.as_ref(), prefs))
        })
        .collect();
    let checked = weights.iter().flatten().filter(|w| w.rank.checked);
    let best_checked = checked.max_by_key(|w| w.rank);
    let sets_none = |copy: &Option<Weight>| {
        copy.zip(best_checked.copied()).is_some_and(|(copy, best)| {
            !copy.due && !best.due && copy.rank > best.rank && !copy.may_displace(&best)
        })
    };
    weights.iter().map(sets_none).collect()
}

/// The copy of the greatest [`Rank`] among `copies` within the highest resolution whose kinds are
/// not ruled out: what a corrective downgrade must not go below ([`drop_downgrades_below`]). `None`
/// when there is none; a copy with no quality is passed over.
pub fn best_within(
    prefs: &QualityPrefs,
    copies: impl IntoIterator<Item = Option<QualitySummary>>,
) -> Option<QualitySummary> {
    let highest = prefs.max_resolution.height();
    copies
        .into_iter()
        .flatten()
        .filter(|q| !is_above(q, highest) && rank(Some(q), prefs).allowed)
        .max_by_key(|q| rank(Some(q), prefs))
}

/// Whether the change `imp` to a release of quality `candidate` is no corrective downgrade that
/// ranks below `floor`, the title's [`best_within`]. Where a pick above the highest resolution sets
/// the bar alone, every release within the limit corrects it, one worse than another copy of the
/// title too, and the swap would delete that copy with the pick.
pub fn stays_above(
    floor: Option<&QualitySummary>,
    imp: Improvement,
    candidate: &QualitySummary,
    prefs: &QualityPrefs,
) -> bool {
    imp != Improvement::Downgrade
        || floor.is_none_or(|floor| rank(Some(candidate), prefs) >= rank(Some(floor), prefs))
}

/// Drop the corrective downgrades of `ranked` that go below `floor` ([`stays_above`]).
pub fn drop_downgrades_below(
    ranked: &mut Vec<(ReleaseInfo, Improvement)>,
    floor: Option<&QualitySummary>,
    prefs: &QualityPrefs,
) {
    ranked.retain(|(r, imp)| stays_above(floor, *imp, &QualitySummary::of_candidate(r), prefs));
}

/// Whether an episode may go from the copy `owned` into a pack that serves it at `pack` (rule 23):
/// when it loses less than the step, or when `owned` alone is ruled out. The resolution and the
/// source of `pack` must be known, and neither may still have to be read (rule 19). A copy above
/// the highest resolution is never gathered: replacing one is a corrective downgrade.
pub fn may_gather(pack: &QualitySummary, owned: &QualitySummary, prefs: &QualityPrefs) -> bool {
    let points = &prefs.points;
    let (into, from) = (pack.kinds(), owned.kinds());
    if points.ruled_out(&into).is_some()
        || pack.kinds_due
        || owned.kinds_due
        || is_above(owned, prefs.max_resolution.height())
    {
        return false;
    }
    points.ruled_out(&from).is_some()
        || (into.known() && points.total(&from) - points.total(&into) < i64::from(points.step))
}

/// Whether a pack that serves an episode at `served` may give it up for `single` (rule 23): only
/// for an `Upgrade`, so for the whole step, where gathering the episode again needs a loss of less
/// than it. One pack and one single therefore never trade an episode in turn. That promise is for
/// the pair: a third copy can lead back to the first in steps that are each allowed. It does not
/// repeat, since consolidation leaves a season that a pack holds alone. A single that stays beside
/// the pack with more points keeps its slot (`upgrade::left_to_better_copies`).
pub fn may_split(single: &QualitySummary, served: &QualitySummary, prefs: &QualityPrefs) -> bool {
    improvement(served, single, prefs) == Improvement::Upgrade
}

/// Whether the source of `candidate` has at least the points of the source of `current`, whatever
/// their other kinds. The upgrade pass asks it for a file unchecked only for its languages
/// (`upgrade::keeps_the_tier`), so nobody loses picture to gain subtitles.
pub fn keeps_the_source(
    candidate: &QualitySummary,
    current: &QualitySummary,
    prefs: &QualityPrefs,
) -> bool {
    let of_the_source = |q: &QualitySummary| prefs.points.parts(&q.kinds())[1].1;
    of_the_source(candidate) >= of_the_source(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(points: i32) -> Kind {
        Kind {
            points,
            never: false,
        }
    }

    fn never() -> Kind {
        Kind {
            points: 0,
            never: true,
        }
    }

    /// `ALL` of a row and "nothing says", for the rows a known copy may leave out.
    fn or_none<T: Copy>(all: &[T]) -> Vec<Option<T>> {
        all.iter().copied().map(Some).chain([None]).collect()
    }

    /// Every combination of the kinds, those with a kind that nothing says among them.
    fn every_kinds() -> Vec<Kinds> {
        let mut every = Vec::new();
        for resolution in or_none(&Resolution::ALL) {
            for source in or_none(&Source::ALL) {
                for codec in or_none(&Codec::ALL) {
                    for picture in or_none(&Picture::ALL) {
                        every.push(Kinds {
                            resolution,
                            source,
                            codec,
                            picture,
                        });
                    }
                }
            }
        }
        every
    }

    /// The starting points, points that turn every row upside down, and points where the kinds an
    /// admin likes least are far below the rest.
    fn three_sets() -> [Points; 3] {
        [
            Points::default(),
            Points {
                p2160: kind(-10_000),
                p1080: kind(50),
                p480: kind(10_000),
                remux: kind(-80),
                hdtv: kind(80),
                hevc: kind(-15),
                another: kind(300),
                sdr: kind(-7),
                dolby_vision_only: kind(900),
                ..Points::default()
            },
            Points {
                web: kind(-4_000),
                av1: kind(-10_000),
                h264: kind(-5),
                hlg: kind(-3),
                dolby_vision_with_hdr10: kind(-200),
                dolby_vision_only: kind(-10_000),
                ..Points::default()
            },
        ]
    }

    #[test]
    fn the_starting_points_are_the_designs() {
        let p = Points::default();
        for (name, kind, points) in [
            ("2160p", p.p2160, 2_160),
            ("1440p", p.p1440, 1_440),
            ("1080p", p.p1080, 1_080),
            ("720p", p.p720, 720),
            ("576p", p.p576, 576),
            ("480p", p.p480, 480),
            ("Remux", p.remux, 80),
            ("BluRay", p.bluray, 60),
            ("WEB", p.web, 30),
            ("HDTV", p.hdtv, 10),
            ("HEVC", p.hevc, 15),
            ("AV1", p.av1, 0),
            ("H.264", p.h264, 0),
            ("another codec", p.another, 0),
            ("SDR", p.sdr, 0),
            ("HDR10", p.hdr10, 0),
            ("HDR10+", p.hdr10_plus, 0),
            ("HLG", p.hlg, 0),
            ("Dolby Vision with HDR10", p.dolby_vision_with_hdr10, 0),
            ("Dolby Vision only", p.dolby_vision_only, 0),
        ] {
            assert_eq!(kind.points, points, "{name}");
            assert!(!kind.never, "{name}");
        }
        assert_eq!(p.step, 20);
    }

    /// Rule 5: HEVC and HDR together stay under the step.
    #[test]
    fn the_switches_give_points_that_replace_nothing_by_themselves() {
        for (hevc, hdr) in [(false, false), (false, true), (true, false), (true, true)] {
            let p = Points::seeded(hevc, hdr);
            assert_eq!(p.switches(), (hevc, hdr));
            for picture in Picture::ALL {
                let on = hdr && picture != Picture::Sdr;
                let of = p.of(AKind::Picture(picture));
                assert_eq!(of.points, if on { 4 } else { 0 }, "{picture:?}");
                assert!(p.hevc.points + of.points < p.step as i32, "{picture:?}");
            }
        }
        // Points below 0, and those of SDR, turn neither switch on.
        let p = Points {
            hevc: kind(-1),
            hlg: kind(-1),
            sdr: kind(9),
            ..Points::default()
        };
        assert_eq!(p.switches(), (false, false));
    }

    /// Ruling 22 of the points plan: a number below 0 is one an admin gave to avoid a kind, and no
    /// switch raises it.
    #[test]
    fn a_switch_that_is_turned_leaves_a_negative_number() {
        let was = Points {
            hdr10: kind(4),
            hlg: kind(9),
            dolby_vision_only: kind(-500),
            sdr: kind(3),
            ..Points::default()
        };
        let mut p = was.clone();
        p.turn_switches(true, true);
        assert_eq!(p, was, "neither is turned");
        p.turn_switches(true, false);
        let off = Points {
            hdr10: kind(0),
            hlg: kind(0),
            ..was.clone()
        };
        assert_eq!(p, off);
        p.turn_switches(true, true);
        let on = Points {
            hdr10: kind(4),
            hdr10_plus: kind(4),
            hlg: kind(4),
            dolby_vision_with_hdr10: kind(4),
            ..was.clone()
        };
        assert_eq!(p, on);
        // HEVC is one kind, whatever its number was.
        for (points, on, becomes) in [
            (35, false, 0),
            (-7, true, 15),
            (-7, false, -7),
            (35, true, 35),
        ] {
            let mut p = Points {
                hevc: kind(points),
                ..Points::default()
            };
            p.turn_switches(on, false);
            assert_eq!(p.hevc.points, becomes, "{points} {on}");
        }
    }

    /// Decoding never gives a number beyond the limits, whatever wrote it.
    #[test]
    fn stored_points_are_brought_inside_their_limits() {
        for (stored, points) in [
            ("10000", 10_000),
            ("-10000", -10_000),
            ("10001", 10_000),
            ("-10001", -10_000),
            ("9223372036854775808", 10_000),
            ("-1e30", -10_000),
            ("12.9", 12),
        ] {
            let text = format!(r#"{{"web": {{"points": {stored}, "never": true}}}}"#);
            let read: Points = serde_json::from_str(&text).unwrap();
            assert_eq!(
                read.web,
                Kind {
                    points,
                    never: true
                },
                "{stored}"
            );
            assert_eq!(
                read.remux,
                kind(80),
                "a missing kind has its starting points"
            );
        }
        for (stored, step) in [("0", 1), ("-7", 1), ("0.4", 1), ("1", 1), ("70000", 10_000)] {
            let read: Points = serde_json::from_str(&format!(r#"{{"step": {stored}}}"#)).unwrap();
            assert_eq!(read.step, step, "{stored}");
        }
        assert_eq!(
            serde_json::from_str::<Points>(r#"{"step": "x"}"#).unwrap(),
            Points::default()
        );
        assert!(serde_json::from_str::<Points>("7").is_err());
    }

    #[test]
    fn stored_points_read_back_as_they_were() {
        for points in three_sets() {
            let text = serde_json::to_string(&points).unwrap();
            assert_eq!(serde_json::from_str::<Points>(&text).unwrap(), points);
        }
    }

    /// Each kind of a copy reads its own number, and no other.
    #[test]
    fn a_copy_has_the_points_of_its_four_kinds() {
        let p = Points {
            p2160: kind(1),
            p1440: kind(2),
            p1080: kind(3),
            p720: kind(4),
            p576: kind(5),
            p480: kind(6),
            remux: kind(10),
            bluray: kind(20),
            web: kind(30),
            hdtv: kind(40),
            hevc: kind(100),
            av1: kind(200),
            h264: kind(300),
            another: kind(400),
            sdr: kind(1_000),
            hdr10: kind(2_000),
            hdr10_plus: kind(3_000),
            hlg: kind(4_000),
            dolby_vision_with_hdr10: kind(5_000),
            dolby_vision_only: kind(6_000),
            step: 20,
        };
        for (r, resolution) in Resolution::ALL.into_iter().enumerate() {
            for (s, source) in Source::ALL.into_iter().enumerate() {
                for (c, codec) in Codec::ALL.into_iter().enumerate() {
                    for (i, picture) in Picture::ALL.into_iter().enumerate() {
                        let kinds = Kinds {
                            resolution: Some(resolution),
                            source: Some(source),
                            codec: Some(codec),
                            picture: Some(picture),
                        };
                        let total = (i + 1) * 1_000 + (c + 1) * 100 + (s + 1) * 10 + r + 1;
                        assert_eq!(p.total(&kinds), total as i64, "{kinds:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_name_that_gives_no_codec_counts_as_the_lowest() {
        let p = Points {
            hevc: kind(15),
            h264: kind(-5),
            ..Points::default()
        };
        let kinds = Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(Source::Web),
            codec: None,
            picture: Some(Picture::Hdr10),
        };
        assert_eq!(p.total(&kinds), 1_080 + 30 - 5);
    }

    #[test]
    fn no_picture_counts_as_sdr() {
        let p = Points {
            sdr: kind(7),
            hlg: kind(-30),
            ..Points::default()
        };
        let kinds = Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(Source::Web),
            codec: Some(Codec::H264),
            picture: None,
        };
        assert_eq!(p.total(&kinds), 1_080 + 30 + 7);
    }

    #[test]
    fn an_unknown_source_counts_as_the_lowest_in_every_other_row() {
        let p = Points {
            dolby_vision_only: kind(-500),
            ..Points::default()
        };
        let kinds = Kinds {
            resolution: Some(Resolution::P1080),
            source: None,
            codec: Some(Codec::Hevc),
            picture: Some(Picture::Hdr10),
        };
        assert!(!kinds.known());
        assert_eq!(p.total(&kinds), 1_080 + 10 - 500);
    }

    #[test]
    fn an_unknown_resolution_does_too() {
        let p = Points {
            dolby_vision_only: kind(-500),
            ..Points::default()
        };
        let kinds = Kinds {
            resolution: None,
            source: Some(Source::Remux),
            codec: Some(Codec::Hevc),
            picture: None,
        };
        assert!(!kinds.known());
        assert_eq!(p.total(&kinds), 480 + 80 - 500);
        assert_eq!(p.total(&Kinds::default()), 480 + 10 - 500);
    }

    #[test]
    fn a_known_copy_never_has_fewer_points_than_an_unknown_one_of_its_resolution() {
        let every = every_kinds();
        for p in three_sets() {
            for resolution in Resolution::ALL.map(Some) {
                let of_it = |known: bool| {
                    every
                        .iter()
                        .filter(move |k| k.resolution == resolution && k.known() == known)
                        .map(|k| p.total(k))
                };
                let lowest_known = of_it(true).min().unwrap();
                let highest_unknown = of_it(false).max().unwrap();
                assert!(
                    lowest_known >= highest_unknown,
                    "{resolution:?}: {lowest_known} against {highest_unknown}"
                );
            }
        }
    }

    #[test]
    fn never_rules_out_only_what_is_stated() {
        let p = Points {
            p480: never(),
            hdtv: never(),
            av1: never(),
            sdr: never(),
            dolby_vision_only: never(),
            ..Points::default()
        };
        // A name that says nothing is not ruled out, though it counts as SDR and as the lowest.
        assert_eq!(p.ruled_out(&Kinds::default()), None);
        let allowed = Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(Source::Web),
            codec: Some(Codec::Hevc),
            picture: Some(Picture::DolbyVisionWithHdr10),
        };
        assert_eq!(p.ruled_out(&allowed), None);
        // A stated kind rules a copy out also when its resolution or source is not known.
        let only = Kinds {
            picture: Some(Picture::DolbyVisionOnly),
            ..Kinds::default()
        };
        assert_eq!(
            p.ruled_out(&only),
            Some(AKind::Picture(Picture::DolbyVisionOnly))
        );
        // Of several, the first in the page's order.
        let mut all = Kinds {
            resolution: Some(Resolution::P480),
            source: Some(Source::Hdtv),
            codec: Some(Codec::Av1),
            picture: Some(Picture::Sdr),
        };
        assert_eq!(p.ruled_out(&all), Some(AKind::Resolution(Resolution::P480)));
        all.resolution = Some(Resolution::P720);
        assert_eq!(p.ruled_out(&all), Some(AKind::Source(Source::Hdtv)));
        all.source = None;
        assert_eq!(p.ruled_out(&all), Some(AKind::Codec(Codec::Av1)));
        all.codec = None;
        assert_eq!(p.ruled_out(&all), Some(AKind::Picture(Picture::Sdr)));
    }

    /// Rule 31: each of the 20 kinds has words of its own on the pages, and a row nothing says is
    /// "not known" or "not stated". A picture nothing says is SDR only where it counts as SDR.
    #[test]
    fn every_kind_has_words() {
        let every = Resolution::ALL
            .map(AKind::Resolution)
            .into_iter()
            .chain(Source::ALL.map(AKind::Source))
            .chain(Codec::ALL.map(AKind::Codec))
            .chain(Picture::ALL.map(AKind::Picture));
        let words: Vec<&str> = every.map(kind_words).collect();
        assert_eq!(
            words,
            [
                "2160p",
                "1440p",
                "1080p",
                "720p",
                "576p",
                "480p and lower",
                "Remux",
                "BluRay",
                "WEB",
                "HDTV",
                "HEVC",
                "AV1",
                "H.264",
                "Another codec",
                "SDR",
                "HDR10",
                "HDR10+",
                "HLG",
                "Dolby Vision with an HDR10 picture",
                "Dolby Vision only",
            ]
        );
        let p = Points::default();
        let said = |kinds: Kinds| part_words(&p.parts(&kinds));
        let known = Kinds {
            resolution: Some(Resolution::P720),
            source: Some(Source::Web),
            ..Kinds::default()
        };
        assert_eq!(
            said(known),
            ["720p", "WEB", "Codec not stated", "SDR (not stated)"]
        );
        assert_eq!(
            said(Kinds {
                source: None,
                picture: Some(Picture::Hlg),
                ..known
            }),
            ["720p", "Source not known", "Codec not stated", "HLG"]
        );
        assert_eq!(
            said(Kinds::default()),
            [
                "Resolution not known",
                "Source not known",
                "Codec not stated",
                "Picture not stated",
            ]
        );
    }

    #[test]
    fn the_parts_add_up_to_the_total() {
        let p = Points {
            h264: kind(-5),
            sdr: kind(7),
            ..Points::default()
        };
        // A kind nothing says has no name, and the points it counts as.
        assert_eq!(
            p.parts(&Kinds {
                resolution: Some(Resolution::P1080),
                source: Some(Source::BluRay),
                codec: None,
                picture: None,
            }),
            [
                (Some(AKind::Resolution(Resolution::P1080)), 1_080),
                (Some(AKind::Source(Source::BluRay)), 60),
                (None, -5),
                (None, 7),
            ]
        );
        // With an unknown source the kinds that are stated keep their names and count as the lowest.
        assert_eq!(
            p.parts(&Kinds {
                resolution: Some(Resolution::P1080),
                source: None,
                codec: Some(Codec::Hevc),
                picture: Some(Picture::Sdr),
            }),
            [
                (Some(AKind::Resolution(Resolution::P1080)), 1_080),
                (None, 10),
                (Some(AKind::Codec(Codec::Hevc)), -5),
                (Some(AKind::Picture(Picture::Sdr)), 0),
            ]
        );
        for p in three_sets() {
            for kinds in every_kinds() {
                let sum: i64 = p.parts(&kinds).iter().map(|(_, points)| points).sum();
                assert_eq!(sum, p.total(&kinds), "{kinds:?}");
            }
        }
    }

    #[test]
    fn resolutions_between_the_kinds_take_the_lower_one() {
        for (height, resolution) in [
            (4320, Some(Resolution::P2160)),
            (2160, Some(Resolution::P2160)),
            (1440, Some(Resolution::P1440)),
            (1200, Some(Resolution::P1080)),
            (800, Some(Resolution::P720)),
            (576, Some(Resolution::P576)),
            (540, Some(Resolution::P480)),
            (360, Some(Resolution::P480)),
            (0, None),
        ] {
            assert_eq!(Resolution::of(height), resolution, "{height}");
        }
    }

    #[test]
    fn a_stored_tier_gives_back_its_source() {
        use crate::release::Source as Named;
        for (named, source) in [
            (Named::Remux, Some(Source::Remux)),
            (Named::BluRay, Some(Source::BluRay)),
            (Named::Web, Some(Source::Web)),
            (Named::Hdtv, Some(Source::Hdtv)),
            (Named::Cam, None),
            (Named::Other, None),
        ] {
            assert_eq!(Source::of_tier(named.tier_score()), source, "{named:?}");
        }
    }

    /// The preferences DMM starts with, with 1080p the highest resolution.
    fn prefs() -> QualityPrefs {
        QualityPrefs {
            max_resolution: crate::config::MaxResolution::P1080,
            ..crate::config::AcquisitionConfig::default().prefs
        }
    }

    fn q(resolution: u16, source_tier: i64) -> QualitySummary {
        QualitySummary {
            cached: true,
            source_tier,
            resolution,
            ..Default::default()
        }
    }

    fn unchecked(q: QualitySummary) -> QualitySummary {
        QualitySummary {
            unverified: true,
            ..q
        }
    }

    /// A ready copy of `kinds`, read for its picture and checked.
    fn copy(kinds: Kinds) -> QualitySummary {
        let q = QualitySummary {
            cached: true,
            resolution: kinds.resolution.map_or(0, Resolution::height),
            source_tier: kinds.source.map_or(0, Source::tier),
            codec: kinds.codec,
            picture: kinds.picture,
            ..Default::default()
        };
        assert_eq!(q.kinds(), kinds);
        q
    }

    /// A 1080p SDR copy.
    fn at_1080p(source: Source, codec: Codec) -> QualitySummary {
        copy(Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(source),
            codec: Some(codec),
            picture: Some(Picture::Sdr),
        })
    }

    /// The preferences with `points`, and no resolution too high.
    fn with(points: Points) -> QualityPrefs {
        QualityPrefs {
            max_resolution: crate::config::MaxResolution::P2160,
            points,
            ..prefs()
        }
    }

    /// Rules 4 and 18.
    #[test]
    fn each_better_source_replaces_a_copy_of_the_same_codec() {
        let prefs = with(Points::default());
        for codec in [Codec::H264, Codec::Hevc] {
            for (better, worse) in Source::ALL.iter().zip(&Source::ALL[1..]) {
                let (better, worse) = (at_1080p(*better, codec), at_1080p(*worse, codec));
                assert_eq!(
                    improvement(&worse, &better, &prefs),
                    Improvement::Upgrade,
                    "{better:?} for {worse:?}"
                );
                assert_eq!(improvement(&better, &worse, &prefs), Improvement::None);
            }
        }
    }

    /// Rule 4: 15 points are under the step.
    #[test]
    fn hevc_alone_replaces_nothing() {
        for hdr in [false, true] {
            let prefs = with(Points::seeded(true, hdr));
            for source in Source::ALL {
                let hevc = QualitySummary {
                    picture: Some(Picture::Hdr10),
                    ..at_1080p(source, Codec::Hevc)
                };
                let h264 = at_1080p(source, Codec::H264);
                assert!(rank(Some(&hevc), &prefs) > rank(Some(&h264), &prefs));
                assert_eq!(improvement(&h264, &hevc, &prefs), Improvement::None);
            }
        }
        // An admin who wants HEVC first gives it 35.
        let prefs = with(Points {
            hevc: kind(35),
            ..Points::default()
        });
        assert_eq!(
            improvement(
                &at_1080p(Source::Web, Codec::H264),
                &at_1080p(Source::Web, Codec::Hevc),
                &prefs
            ),
            Improvement::Upgrade
        );
    }

    /// Rule 4: the 20 points from BluRay to Remux are 5 against HEVC.
    #[test]
    fn h264_of_the_next_source_does_not_replace_hevc() {
        let prefs = with(Points::default());
        for (better, worse) in [(Source::Remux, Source::BluRay), (Source::Web, Source::Hdtv)] {
            let (h264, hevc) = (at_1080p(better, Codec::H264), at_1080p(worse, Codec::Hevc));
            assert!(rank(Some(&h264), &prefs) > rank(Some(&hevc), &prefs));
            assert_eq!(improvement(&hevc, &h264, &prefs), Improvement::None);
            assert_eq!(improvement(&h264, &hevc, &prefs), Improvement::None);
        }
    }

    /// Rule 18, over every pair of kinds that both have a resolution.
    #[test]
    fn no_lower_resolution_wins_with_the_starting_points() {
        let every: Vec<(Resolution, QualitySummary)> = every_kinds()
            .into_iter()
            .filter_map(|k| Some((k.resolution?, copy(k))))
            .collect();
        for hdr in [false, true] {
            let prefs = with(Points::seeded(true, hdr));
            for (higher, cur) in &every {
                for (lower, cand) in every.iter().filter(|(r, _)| r > higher) {
                    assert_eq!(
                        improvement(cur, cand, &prefs),
                        Improvement::None,
                        "{lower:?} for {higher:?}"
                    );
                    assert!(rank(Some(cur), &prefs) > rank(Some(cand), &prefs));
                }
            }
        }
    }

    /// Rules 7, 20 and 21.
    #[test]
    fn an_unknown_copy_gives_way_to_a_known_one_of_equal_points() {
        let prefs = with(Points::default());
        let unknown = QualitySummary {
            source_tier: 0,
            ..at_1080p(Source::Web, Codec::Hevc)
        };
        let known = at_1080p(Source::Hdtv, Codec::H264);
        let total = |q: &QualitySummary| prefs.points.total(&q.kinds());
        assert_eq!(total(&unknown), total(&known));
        assert!(rank(Some(&known), &prefs) > rank(Some(&unknown), &prefs));
        assert_eq!(improvement(&unknown, &known, &prefs), Improvement::Upgrade);
        assert_eq!(improvement(&known, &unknown, &prefs), Improvement::None);
    }

    /// Rule 7. An unknown copy also keeps its resolution from a known one of a lower.
    #[test]
    fn an_unknown_release_replaces_no_known_copy() {
        let prefs = with(Points::default());
        let no_source = QualitySummary {
            source_tier: 0,
            ..at_1080p(Source::Web, Codec::Hevc)
        };
        let known = copy(Kinds {
            resolution: Some(Resolution::P720),
            ..at_1080p(Source::BluRay, Codec::H264).kinds()
        });
        assert_eq!(improvement(&known, &no_source, &prefs), Improvement::None);
        assert_eq!(improvement(&no_source, &known, &prefs), Improvement::None);
        // Nor does it where the points would let it.
        let prefs = with(Points {
            hdtv: kind(9_000),
            remux: kind(9_000),
            bluray: kind(9_000),
            web: kind(9_000),
            ..Points::default()
        });
        assert_eq!(improvement(&known, &no_source, &prefs), Improvement::None);
    }

    /// Whole numbers that look random and are the same in every run.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, limit: u64) -> u64 {
            // The generator of Knuth's MMIX; its high bits are the good ones.
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % limit
        }

        /// Points for every kind, close together in some sets and far apart in others, with one
        /// kind in eight ruled out, and a step.
        fn points(&mut self) -> Points {
            let mut points = Points::default();
            let spread = [3, 40, 2_000, 10_000][self.below(4) as usize];
            for field in &KIND_FIELDS {
                *(field.of)(&mut points) = Kind {
                    points: self.below(2 * spread + 1) as i32 - spread as i32,
                    never: self.below(8) == 0,
                };
            }
            points.step = [1, 20, 10_000][self.below(3) as usize];
            points
        }
    }

    /// What keeps a swap from being undone the next day: whatever the points, a copy taken as an
    /// `Upgrade` has the greater rank, so nothing takes its slot or its place back.
    #[test]
    fn every_improvement_ranks_higher() {
        let mut numbers = Numbers(7);
        let copies: Vec<QualitySummary> = every_kinds().into_iter().map(copy).collect();
        let mut upgrades = 0;
        for _ in 0..24 {
            let prefs = with(numbers.points());
            for cur in &copies {
                // A third of the releases for each copy, another third each time.
                let from = numbers.below(3) as usize;
                for unverified in [false, true] {
                    let cur = QualitySummary {
                        unverified,
                        ..cur.clone()
                    };
                    let was = rank(Some(&cur), &prefs);
                    for cand in copies.iter().skip(from).step_by(3) {
                        if improvement(&cur, cand, &prefs) == Improvement::Upgrade {
                            upgrades += 1;
                            assert!(
                                rank(Some(cand), &prefs) > was,
                                "{cand:?} for {cur:?} under {:?}",
                                prefs.points
                            );
                            assert_eq!(improvement(cand, &cur, &prefs), Improvement::None);
                        }
                    }
                }
            }
        }
        assert!(upgrades > 100_000, "{upgrades}");
    }

    /// Rule 19, unless it is above the highest resolution, which does not go by the points.
    #[test]
    fn a_copy_not_read_for_its_picture_is_never_replaced() {
        let best = copy(Kinds {
            resolution: Some(Resolution::P1080),
            ..at_1080p(Source::Remux, Codec::Hevc).kinds()
        });
        let prefs = prefs();
        for held in every_kinds().into_iter().map(copy) {
            for unverified in [false, true] {
                let unread = QualitySummary {
                    kinds_due: true,
                    unverified,
                    ..held.clone()
                };
                let above = held.resolution > 1080;
                let expected = if above {
                    Improvement::Downgrade
                } else {
                    Improvement::None
                };
                assert_eq!(improvement(&unread, &best, &prefs), expected, "{unread:?}");
            }
        }
    }

    /// Rule 19: a swap of a film deletes each of its copies, so it waits for all of them.
    #[test]
    fn one_unread_copy_of_a_film_holds_back_the_swap_that_would_delete_it() {
        let prefs = with(Points::default());
        let read = at_1080p(Source::Web, Codec::H264);
        let unread = QualitySummary {
            kinds_due: true,
            ..at_1080p(Source::Hdtv, Codec::H264)
        };
        let remux = at_1080p(Source::Remux, Codec::H264);
        let bar_of = |copies: Vec<Option<QualitySummary>>| {
            bar(&prefs, copies.into_iter().map(|q| (q, ()))).unwrap().0
        };
        let alone = bar_of(vec![Some(read.clone())]);
        assert_eq!(improvement(&alone, &remux, &prefs), Improvement::Upgrade);
        // The worst copy, and one whose quality nobody has read off its name.
        for other in [Some(unread), None] {
            let both = bar_of(vec![Some(read.clone()), other]);
            assert_eq!(both.kinds(), read.kinds(), "the read copy sets the bar");
            assert_eq!(improvement(&both, &remux, &prefs), Improvement::None);
        }
    }

    /// A release whose name says nothing.
    fn unnamed() -> crate::release::ReleaseInfo {
        crate::release::parse(&crate::release::RawCandidate {
            name: String::new(),
            description: String::new(),
            info_hash: String::new(),
            file_idx: None,
            file_name: None,
        })
    }

    #[test]
    fn a_slot_moves_to_a_higher_rank_and_off_a_checked_copy_only_for_the_resolution() {
        let takes =
            |new: &QualitySummary, cur: &QualitySummary| takes_slot(Some(new), Some(cur), &prefs());
        let web = q(1080, 3_000);
        let hevc = QualitySummary {
            codec: Some(Codec::Hevc),
            ..web.clone()
        };
        for (new, cur, answer) in [
            (q(1080, 6_000), web.clone(), true),
            (web.clone(), web.clone(), false),
            // One point more is enough: the step is asked of a replacement alone.
            (hevc.clone(), web.clone(), true),
            (web.clone(), hevc, false),
            (q(720, 8_000), web.clone(), false),
            (web.clone(), unchecked(web.clone()), true),
            (unchecked(web.clone()), web.clone(), false),
            // A better source does not make up for the check, and a higher resolution does.
            (unchecked(q(1080, 8_000)), web.clone(), false),
            (unchecked(q(2160, 0)), web.clone(), true),
            (unchecked(q(1080, 6_000)), unchecked(web.clone()), true),
            // A checked copy of a lower source takes no slot from an unchecked one.
            (web.clone(), unchecked(q(1080, 6_000)), false),
        ] {
            assert_eq!(takes(&new, &cur), answer, "{new:?} from {cur:?}");
        }
        // Nothing recorded ranks as a copy that is unknown and unchecked.
        let none = rank(None, &prefs());
        assert_eq!(none, rank(Some(&unchecked(q(0, 0))), &prefs()));
        assert!(rank(Some(&q(0, 0)), &prefs()) > none);
    }

    /// Ruling 37: over all pairs of these copies, a copy makes another redundant exactly when a
    /// slot would leave the other for it or the two are of equal rank, so dedup never deletes the
    /// copy a slot stays on. That holds for the starting points, with 720p worth the most, and with
    /// Remux ruled out.
    #[test]
    fn a_copy_makes_another_redundant_only_where_a_slot_would_leave_it() {
        let mut copies = Vec::new();
        for resolution in [0, 720, 1080, 2160] {
            for tier in [0, 3_000, 8_000] {
                let copy = q(resolution, tier);
                let due = QualitySummary {
                    kinds_due: true,
                    ..copy.clone()
                };
                copies.extend([unchecked(copy.clone()), copy, due]);
            }
        }
        let never = |points: i32| Kind {
            points,
            never: true,
        };
        for points in [
            Points::default(),
            Points {
                p720: kind(3_000),
                ..Points::default()
            },
            Points {
                remux: never(80),
                ..Points::default()
            },
        ] {
            let prefs = with(points);
            let weigh = |q| Weight::of(Some(q), &prefs);
            for new in &copies {
                for old in &copies {
                    let equal = rank(Some(new), &prefs) == rank(Some(old), &prefs);
                    let either_due = new.kinds_due || old.kinds_due;
                    let expected =
                        takes_slot(Some(new), Some(old), &prefs) || (equal && !either_due);
                    let redundant = weigh(new).makes_redundant(&weigh(old));
                    assert_eq!(redundant, expected, "{old:?} beside {new:?}");
                }
            }
        }
    }

    /// Rule 19: whatever the ranks. A copy with no quality counts as not read (ruling 17).
    #[test]
    fn a_slot_stays_while_either_copy_is_due() {
        let (better, worse) = (q(1080, 8_000), q(1080, 3_000));
        let due = |q: &QualitySummary| QualitySummary {
            kinds_due: true,
            ..q.clone()
        };
        let takes = |new: Option<&QualitySummary>, cur: Option<&QualitySummary>| {
            takes_slot(new, cur, &prefs())
        };
        assert!(takes(Some(&better), Some(&worse)));
        assert!(!takes(Some(&due(&better)), Some(&worse)));
        assert!(!takes(Some(&better), Some(&due(&worse))));
        assert!(!takes(Some(&better), None));
        assert!(!takes(None, Some(&worse)));
    }

    /// Rule 29: a kind that was ruled out before is no news, and a copy nothing is known of loses
    /// points with the lowest of its rows (rule 7).
    #[test]
    fn a_change_rules_a_copy_out_once_and_moves_its_points_either_way() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        let old = Points::default();
        let mut new = old.clone();
        new.remux = Kind {
            points: 90,
            never: true,
        };
        new.hdtv.points = -5;
        let says = |q: Option<&QualitySummary>, from: &Points, to: &Points| {
            let change = revalued(q, from, to);
            (change.ruled_out, change.points)
        };
        let remux = q(1080, 8_000);
        assert_eq!(says(Some(&remux), &old, &new), (true, Greater));
        assert_eq!(says(Some(&remux), &new, &old), (false, Less));
        assert_eq!(says(Some(&remux), &new, &new), (false, Equal));
        assert_eq!(says(Some(&q(1080, 6_000)), &old, &new), (false, Equal));
        assert_eq!(says(None, &old, &new), (false, Less));
    }

    /// Rules 20 and 22: "Never" goes before the points, the check and what is known, and the
    /// points of a resolution, not its height, let an unchecked copy take a slot.
    #[test]
    fn a_ruled_out_copy_ranks_below_every_other_and_gives_its_slot_to_any() {
        let ruled = with(Points {
            remux: Kind {
                points: 9_000,
                never: true,
            },
            ..Points::default()
        });
        let remux = q(2160, 8_000);
        let nothing_known = unchecked(q(0, 0));
        assert!(rank(Some(&remux), &ruled) < rank(Some(&nothing_known), &ruled));
        assert!(rank(Some(&remux), &ruled) < rank(None, &ruled));
        assert!(takes_slot(Some(&nothing_known), Some(&remux), &ruled));
        assert!(!takes_slot(Some(&remux), Some(&nothing_known), &ruled));
        assert!(!takes_slot(Some(&remux), Some(&remux), &ruled));

        let lower_first = with(Points {
            p1080: kind(3_000),
            ..Points::default()
        });
        let (full_hd, uhd) = (q(1080, 3_000), q(2160, 8_000));
        assert!(takes_slot(
            Some(&unchecked(full_hd.clone())),
            Some(&uhd),
            &lower_first
        ));
        assert!(!takes_slot(
            Some(&unchecked(uhd)),
            Some(&full_hd),
            &lower_first
        ));
    }

    /// Rule 22: any checked release of a kind that is not ruled out replaces it.
    #[test]
    fn a_ruled_out_copy_sets_no_bar_and_a_ruled_out_release_replaces_nothing() {
        let prefs = with(Points {
            dolby_vision_only: Kind {
                points: 5_000,
                never: true,
            },
            ..Points::default()
        });
        let dolby_vision = QualitySummary {
            picture: Some(Picture::DolbyVisionOnly),
            ..at_1080p(Source::BluRay, Codec::Hevc)
        };
        let sd = q(480, 1_000);
        assert_eq!(
            improvement(&dolby_vision, &sd, &prefs),
            Improvement::Upgrade
        );
        assert_eq!(improvement(&sd, &dolby_vision, &prefs), Improvement::None);
        // Beside another copy that one sets the bar.
        let copies = [(Some(dolby_vision.clone()), 0), (Some(sd.clone()), 1)];
        assert_eq!(bar(&prefs, copies).unwrap().1, 1);
        // Above the highest resolution it is still under that switch.
        let above = QualitySummary {
            resolution: 2160,
            ..dolby_vision.clone()
        };
        let prefs = QualityPrefs {
            max_resolution: crate::config::MaxResolution::P1080,
            ..prefs
        };
        assert_eq!(improvement(&above, &sd, &prefs), Improvement::Downgrade);
        assert_eq!(
            improvement(&above, &dolby_vision, &prefs),
            Improvement::None
        );
    }

    /// Rules 19 and 22: a copy ruled out by its name is taken for one only once its file was read.
    /// Until then it neither asks for a visit nor counts as a stopgap.
    #[test]
    fn a_copy_not_read_yet_is_not_ruled_out_yet() {
        let mut prefs = with(Points::default());
        prefs.points.bluray.never = true;
        let read = at_1080p(Source::BluRay, Codec::H264);
        assert!(is_ruled_out(&read, &prefs));
        let due = QualitySummary {
            kinds_due: true,
            ..read
        };
        assert!(!is_ruled_out(&due, &prefs));
        assert!(!is_ruled_out(&at_1080p(Source::Web, Codec::H264), &prefs));
    }

    /// Rule 15 and ruling 12: the size of the image counts like a name's resolution, the check
    /// against the highest resolution included.
    #[test]
    fn the_size_of_the_image_counts_in_every_comparison() {
        let of_the_image = |resolution| QualitySummary {
            image_resolution: Some(resolution),
            ..q(0, 3_000)
        };
        let (above, within) = (
            of_the_image(Resolution::P2160),
            of_the_image(Resolution::P720),
        );
        let remux = q(1080, 8_000);
        assert!(is_above(&above, 1080));
        assert!(!is_above(&within, 1080));
        assert_eq!(
            improvement(&above, &remux, &prefs()),
            Improvement::Downgrade
        );
        assert_eq!(improvement(&remux, &above, &prefs()), Improvement::None);
        assert_eq!(improvement(&within, &remux, &prefs()), Improvement::Upgrade);
        assert_eq!(
            rank(Some(&within), &prefs()),
            rank(Some(&q(720, 3_000)), &prefs())
        );
        assert_eq!(
            bar(&prefs(), [(Some(above), 0), (Some(within), 1)])
                .unwrap()
                .1,
            1
        );
    }

    /// Ruling 43 of the points plan: a copy sets no bar where it ranks above the best checked copy
    /// and could not take the slot from it. A copy of more points for its resolution, one beside no
    /// checked copy, a lesser one, one still to be read and one above the highest resolution are
    /// judged as before.
    #[test]
    fn a_copy_that_could_not_take_the_slot_from_a_checked_one_sets_no_bar() {
        let (hdtv, web, remux) = (q(1080, 1_000), q(1080, 3_000), q(1080, 8_000));
        let unread = |q| QualitySummary {
            kinds_due: true,
            ..q
        };
        for (case, copies, expected) in [
            (
                "an AVI",
                vec![hdtv.clone(), unchecked(remux.clone())],
                [false, true],
            ),
            (
                "a lesser AVI",
                vec![web, unchecked(hdtv.clone())],
                [false, false],
            ),
            (
                "one of a higher resolution",
                vec![q(720, 8_000), unchecked(remux.clone())],
                [false, false],
            ),
            (
                "no checked copy",
                vec![unchecked(hdtv.clone()), unchecked(remux.clone())],
                [false, false],
            ),
            (
                "one still to be read",
                vec![hdtv.clone(), unread(unchecked(remux.clone()))],
                [false, false],
            ),
            (
                "one above the highest resolution",
                vec![hdtv, unchecked(q(2160, 8_000))],
                [false, false],
            ),
        ] {
            let copies: Vec<_> = copies.into_iter().map(Some).collect();
            assert_eq!(set_no_bar(&prefs(), &copies), expected, "{case}");
        }
        assert_eq!(set_no_bar(&prefs(), &[None, Some(remux)]), [false, false]);
    }

    #[test]
    fn the_bar_is_the_best_copy_a_swap_would_delete() {
        // Which of the copies, by its place, sets the bar.
        let bar_of = |copies: &[Option<QualitySummary>]| {
            let copies = copies.iter().cloned().zip(0..);
            bar(&prefs(), copies).map(|(_, at)| at)
        };
        let known = |resolution| Some(q(resolution, 3_000));
        for (copies, at) in [
            (vec![], None),
            (vec![None], Some(0)),
            // The first of equal copies.
            (vec![known(1080), known(1080)], Some(0)),
            (vec![None, None], Some(0)),
            (vec![known(720), known(1080)], Some(1)),
            // A known copy before an unknown one of its resolution, or of no more points.
            (vec![Some(q(1080, 0)), Some(q(1080, 1_000))], Some(1)),
            (vec![Some(q(0, 8_000)), known(720)], Some(1)),
            // An unknown copy of a higher resolution, which the swap would lose.
            (vec![known(720), Some(q(1080, 0))], Some(1)),
            // Among unknown copies the one of the most points, and then the first.
            (vec![Some(q(0, 8_000)), Some(q(720, 0)), None], Some(1)),
            (vec![Some(q(720, 0)), Some(q(720, 0))], Some(0)),
            // A checked copy before an unchecked one of its points.
            (vec![known(1080).map(unchecked), known(1080)], Some(1)),
            // A copy above the highest resolution never sets the bar beside one within it, known
            // or not.
            (vec![Some(q(2160, 8_000)), known(720)], Some(1)),
            (vec![Some(q(2160, 8_000)), Some(q(1080, 0)), None], Some(1)),
            (vec![Some(q(2160, 8_000)), None], Some(1)),
            // Of two above it, the one that is over by most.
            (vec![Some(q(1440, 8_000)), Some(q(2160, 1_000))], Some(1)),
        ] {
            assert_eq!(bar_of(&copies), at, "{copies:?}");
        }
        let (unknown, _) = bar(&prefs(), [(None, ())]).unwrap();
        assert_eq!(
            unknown,
            QualitySummary {
                kinds_due: true,
                ..QualitySummary::unknown()
            }
        );
    }

    /// Ruling 25: the floor goes by the points, so 1080p that an admin scored above 2160p is kept
    /// from a 2160p release, and the other way round with the starting points.
    #[test]
    fn a_downgrade_goes_below_no_copy_the_points_put_above_it() {
        let release = |resolution| crate::release::ReleaseInfo {
            resolution: Some(resolution),
            source: crate::release::Source::Web,
            ..unnamed()
        };
        let left = |points: Points, owned: u16| {
            let prefs = with(points);
            let floor = best_within(&prefs, [Some(q(owned, 3_000)), None]);
            let mut ranked: Vec<_> = [1080, 1440]
                .map(|r| (release(r), Improvement::Downgrade))
                .into();
            drop_downgrades_below(&mut ranked, floor.as_ref(), &prefs);
            let left = ranked.into_iter().filter_map(|(r, _)| r.resolution);
            left.collect::<Vec<u16>>()
        };
        let lower_first = Points {
            p1080: kind(3_000),
            ..Points::default()
        };
        assert_eq!(left(Points::default(), 1080), [1080, 1440]);
        assert_eq!(left(Points::default(), 1440), [1440]);
        assert_eq!(left(lower_first.clone(), 1080), [1080]);
        assert_eq!(left(lower_first, 1440), [1080, 1440]);
        // A copy that is ruled out keeps nothing off.
        let never_1440 = Points {
            p1440: never(),
            ..Points::default()
        };
        assert_eq!(left(never_1440, 1440), [1080, 1440]);
    }

    #[test]
    fn a_downgrade_goes_no_lower_than_a_copy_within_the_highest_resolution() {
        let floor = |copies: Vec<Option<QualitySummary>>| best_within(&prefs(), copies);
        assert_eq!(floor(vec![]), None);
        assert_eq!(floor(vec![None, Some(q(2160, 8_000))]), None);
        let untagged = q(1080, 0);
        assert_eq!(
            floor(vec![
                Some(q(720, 3_000)),
                Some(untagged.clone()),
                Some(q(2160, 8_000)),
            ]),
            Some(untagged.clone()),
            "a copy whose source is unknown counts"
        );

        let release = |resolution| crate::release::ReleaseInfo {
            resolution,
            ..unnamed()
        };
        let ranked = || {
            vec![
                (release(Some(1080)), Improvement::Downgrade),
                (release(Some(720)), Improvement::Downgrade),
                (release(None), Improvement::Downgrade),
                (release(Some(720)), Improvement::Upgrade),
                (release(None), Improvement::Upgrade),
            ]
        };
        let left = |floor: Option<&QualitySummary>| {
            let mut ranked = ranked();
            drop_downgrades_below(&mut ranked, floor, &prefs());
            let left = ranked.into_iter().map(|(r, imp)| (r.resolution, imp));
            left.collect::<Vec<_>>()
        };
        assert_eq!(
            left(Some(&untagged)),
            [
                (Some(1080), Improvement::Downgrade),
                (Some(720), Improvement::Upgrade),
                (None, Improvement::Upgrade),
            ]
        );
        assert_eq!(left(None).len(), 5);
    }

    /// Rule 23: into a pack for a loss of less than the step, and out of one for the whole step.
    #[test]
    fn an_episode_joins_a_pack_for_less_than_the_step_and_leaves_it_for_the_step() {
        let prefs = with(Points::default());
        let served = at_1080p(Source::BluRay, Codec::H264);
        let hevc = |source| at_1080p(source, Codec::Hevc);
        for (new, joins, leaves) in [
            (served.clone(), true, false),
            // 15 points either way are under the step.
            (hevc(Source::BluRay), true, false),
            (hevc(Source::Web), true, false),
            // 20 are the step.
            (at_1080p(Source::Remux, Codec::H264), true, true),
            (at_1080p(Source::Web, Codec::H264), false, false),
            (at_1080p(Source::Hdtv, Codec::Hevc), false, false),
            // Whatever the two rows are.
            (q(2160, 3_000), true, true),
            (q(720, 8_000), false, false),
            // An unknown row is the lowest.
            (q(0, 8_000), false, false),
            (q(1080, 0), false, false),
            (q(2160, 0), false, false),
        ] {
            assert_eq!(may_gather(&new, &served, &prefs), joins, "{new:?}");
            assert_eq!(may_split(&new, &served, &prefs), leaves, "{new:?}");
        }
        for served in [q(0, 3_000), q(720, 0), QualitySummary::unknown()] {
            let new = q(720, 3_000);
            assert!(may_gather(&new, &served, &prefs), "{served:?}");
            assert!(may_split(&new, &served, &prefs), "{served:?}");
        }
    }

    /// Rules 19, 22, 23 and 26 at the pack.
    #[test]
    fn a_pack_takes_no_unread_episode_none_above_the_limit_and_none_for_a_ruled_out_kind() {
        let step_more = q(1080, 8_000);
        let web = q(1080, 3_000);
        assert!(may_gather(&step_more, &web, &prefs()));
        let due = |q: &QualitySummary| QualitySummary {
            kinds_due: true,
            ..q.clone()
        };
        assert!(!may_gather(&step_more, &due(&web), &prefs()));
        assert!(!may_gather(&due(&step_more), &web, &prefs()));
        assert!(!may_split(&step_more, &due(&web), &prefs()));
        // With 1080p above 2160p in points, the pack would gain, and still takes no such copy.
        let mut lower_first = prefs();
        lower_first.points.p1080 = kind(3_000);
        assert!(!may_gather(&web, &q(2160, 3_000), &lower_first));
        let mut never_web = prefs();
        never_web.points.web = never();
        assert!(may_gather(&q(720, 1_000), &web, &never_web));
        assert!(!may_gather(&web, &q(720, 1_000), &never_web));
        assert!(!may_gather(&web, &web, &never_web));
    }

    /// Whatever the points and whichever the kinds, no episode goes into a pack and out again, or
    /// out and in again, once it was read and checked.
    #[test]
    fn no_episode_goes_round_between_a_pack_and_a_single() {
        let mut numbers = Numbers(11);
        let copies: Vec<QualitySummary> = every_kinds()
            .into_iter()
            .filter(Kinds::known)
            .map(copy)
            .collect();
        let mut split = 0;
        for _ in 0..12 {
            let prefs = with(numbers.points());
            for served in copies.iter().step_by(7) {
                for single in copies.iter().step_by(5) {
                    if may_split(single, served, &prefs) {
                        split += 1;
                        assert!(!may_gather(served, single, &prefs), "{served:?} {single:?}");
                    }
                }
            }
        }
        assert!(split > 1_000, "{split}");
    }

    /// Part 4, rule 24: by the points an admin gave the sources.
    #[test]
    fn a_source_is_kept_by_its_points() {
        let (web, bluray) = (q(720, 3_000), q(1080, 6_000));
        assert!(!keeps_the_source(&web, &bluray, &prefs()));
        assert!(keeps_the_source(&bluray, &web, &prefs()));
        assert!(keeps_the_source(&web, &web, &prefs()));
        assert!(!keeps_the_source(&q(1080, 0), &web, &prefs()));
        assert!(keeps_the_source(&web, &q(1080, 0), &prefs()));
        let mut web_first = prefs();
        web_first.points.web = kind(70);
        assert!(keeps_the_source(&web, &bluray, &web_first));
        assert!(!keeps_the_source(&bluray, &web, &web_first));
    }
}
