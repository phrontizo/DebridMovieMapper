//! The kinds a release or a file can be of (its resolution, source, codec and picture), the points
//! an admin gives each kind, and their sum. The rule numbers are those of the design
//! `docs/superpowers/specs/2026-12-21-points-design.md`. No I/O.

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

    /// The source whose `release::Source::tier_score` is `tier`, the form a quality records it in.
    /// 0 is a source nobody knows.
    pub fn of_tier(tier: i64) -> Option<Self> {
        use crate::release::Source as Named;
        [
            (Named::Remux, Self::Remux),
            (Named::BluRay, Self::BluRay),
            (Named::Web, Self::Web),
            (Named::Hdtv, Self::Hdtv),
        ]
        .into_iter()
        .find_map(|(named, source)| (named.tier_score() == tier).then_some(source))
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
}
