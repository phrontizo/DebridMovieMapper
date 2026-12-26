//! The kinds a release or a file can be of (its resolution, source, codec, picture, sound and
//! channels), the points an admin gives each kind, and their sum; and the one place where the
//! quality of two copies is compared. The rule numbers are those of the design
//! `docs/superpowers/specs/2026-12-21-points-design.md`. No I/O.

use crate::config::{MaxResolution, QualityPrefs};
use crate::release::QualitySummary;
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

/// The format of a sound track (rule 35).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum Sound {
    TrueHdAtmos,
    DdPlusAtmos,
    DtsX,
    TrueHd,
    DtsHdMa,
    /// FLAC, PCM and the other formats that lose nothing.
    Lossless,
    DdPlus,
    Dts,
    Dd,
    Aac,
    /// A format that is stated and is none of the others.
    Another,
}

impl Sound {
    pub const ALL: [Self; 11] = [
        Self::TrueHdAtmos,
        Self::DdPlusAtmos,
        Self::DtsX,
        Self::TrueHd,
        Self::DtsHdMa,
        Self::Lossless,
        Self::DdPlus,
        Self::Dts,
        Self::Dd,
        Self::Aac,
        Self::Another,
    ];
}

/// How many channels a sound track has (rule 35).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum Channels {
    /// 7.1 or more.
    SevenOne,
    FiveOne,
    Stereo,
    Mono,
}

impl Channels {
    pub const ALL: [Self; 4] = [Self::SevenOne, Self::FiveOne, Self::Stereo, Self::Mono];

    /// The kind of a track of `count` channels, the one for low sounds counted: 6 for 5.1. A count
    /// of 0 says nothing.
    pub fn of(count: u32) -> Option<Self> {
        match count {
            0 => None,
            1 => Some(Self::Mono),
            2..=5 => Some(Self::Stereo),
            6..=7 => Some(Self::FiveOne),
            8.. => Some(Self::SevenOne),
        }
    }
}

/// One kind of any row.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub enum AKind {
    Resolution(Resolution),
    Source(Source),
    Codec(Codec),
    Picture(Picture),
    Sound(Sound),
    Channels(Channels),
}

/// The six rows of [`Points::parts`], in the order of the Settings page: each one's kind, `None`
/// where nothing says it, with the points it counts as.
pub(crate) type Parts = [(Option<AKind>, i64); 6];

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
        AKind::Sound(Sound::TrueHdAtmos) => "TrueHD Atmos",
        AKind::Sound(Sound::DdPlusAtmos) => "DD+ Atmos",
        AKind::Sound(Sound::DtsX) => "DTS:X",
        AKind::Sound(Sound::TrueHd) => "TrueHD",
        AKind::Sound(Sound::DtsHdMa) => "DTS-HD MA",
        AKind::Sound(Sound::Lossless) => "FLAC or PCM",
        AKind::Sound(Sound::DdPlus) => "DD+",
        AKind::Sound(Sound::Dts) => "DTS",
        AKind::Sound(Sound::Dd) => "DD",
        AKind::Sound(Sound::Aac) => "AAC",
        AKind::Sound(Sound::Another) => "Another sound format",
        AKind::Channels(Channels::SevenOne) => "7.1 or more",
        AKind::Channels(Channels::FiveOne) => "5.1",
        AKind::Channels(Channels::Stereo) => "Stereo",
        AKind::Channels(Channels::Mono) => "Mono",
    }
}

/// What a page calls the six rows of [`Points::parts`]: each kind in its own words
/// ([`kind_words`]), a resolution or a source DMM does not know as "not known", since a name can
/// state a source that is none of the four, and any other kind nothing says as "not stated". A
/// picture nothing says counts as SDR, and is called so, but not where the resolution or the
/// source is not known: every picture then counts as the lowest of its row (rules 6 and 7). Of a
/// file read but not for its sound yet, `sound_unread`, a sound the names leave out is "not read
/// yet" (rule 40).
pub(crate) fn part_words(parts: &Parts, sound_unread: bool) -> [&'static str; 6] {
    let [resolution, source, codec, picture, sound, channels] = parts.map(|(kind, _)| kind);
    let no_picture = if resolution.is_some() && source.is_some() {
        "SDR (not stated)"
    } else {
        "Picture not stated"
    };
    let (no_sound, no_channels) = if sound_unread {
        ("Sound not read yet", "Channels not read yet")
    } else {
        ("Sound not stated", "Channels not stated")
    };
    [
        resolution.map_or("Resolution not known", kind_words),
        source.map_or("Source not known", kind_words),
        codec.map_or("Codec not stated", kind_words),
        picture.map_or(no_picture, kind_words),
        sound.map_or(no_sound, kind_words),
        channels.map_or(no_channels, kind_words),
    ]
}

/// What a release or a file is, as far as its name or the file says. `None` is a kind nothing says.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Kinds {
    pub resolution: Option<Resolution>,
    pub source: Option<Source>,
    pub codec: Option<Codec>,
    pub picture: Option<Picture>,
    /// The format of the sound track that counts for the file (rule 38), and its channels.
    pub sound: Option<Sound>,
    pub channels: Option<Channels>,
}

impl Kinds {
    /// Whether both the resolution and the source are known (rule 7).
    pub fn known(&self) -> bool {
        self.resolution.is_some() && self.source.is_some()
    }

    /// The six kinds in the order of the Settings page.
    fn stated(&self) -> [Option<AKind>; 6] {
        [
            self.resolution.map(AKind::Resolution),
            self.source.map(AKind::Source),
            self.codec.map(AKind::Codec),
            self.picture.map(AKind::Picture),
            self.sound.map(AKind::Sound),
            self.channels.map(AKind::Channels),
        ]
    }

    /// These without what they say of the sound.
    pub(crate) fn but_the_sound(self) -> Kinds {
        Kinds {
            sound: None,
            channels: None,
            ..self
        }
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
    pub truehd_atmos: Kind,
    pub dd_plus_atmos: Kind,
    pub dts_x: Kind,
    pub truehd: Kind,
    pub dts_hd_ma: Kind,
    pub lossless: Kind,
    pub dd_plus: Kind,
    pub dts: Kind,
    pub dd: Kind,
    pub aac: Kind,
    pub another_sound: Kind,
    pub seven_one: Kind,
    pub five_one: Kind,
    pub stereo: Kind,
    pub mono: Kind,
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
pub(crate) const KIND_FIELDS: [KindField; 35] = kind_fields![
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
    truehd_atmos,
    dd_plus_atmos,
    dts_x,
    truehd,
    dts_hd_ma,
    lossless,
    dd_plus,
    dts,
    dd,
    aac,
    another_sound,
    seven_one,
    five_one,
    stereo,
    mono,
];

/// The kinds of [`KIND_FIELDS`] in the rows "Sound" and "Channels", its last.
pub(crate) fn sound_fields() -> &'static [KindField] {
    let every: &'static [KindField] = &KIND_FIELDS;
    &every[every.len() - Sound::ALL.len() - Channels::ALL.len()..]
}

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
        let never = |points| Kind {
            points,
            never: true,
        };
        Points {
            p2160: never(2_160),
            p1440: never(1_440),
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
            truehd_atmos: of(0),
            dd_plus_atmos: of(0),
            dts_x: of(0),
            truehd: of(0),
            dts_hd_ma: of(0),
            lossless: of(0),
            dd_plus: of(0),
            dts: of(0),
            dd: of(0),
            aac: of(0),
            another_sound: of(0),
            seven_one: of(0),
            five_one: of(0),
            stereo: of(0),
            mono: of(0),
            step: 20,
        }
    }
}

impl Points {
    /// The points of a database whose switches "HEVC" and "HDR" and whose highest resolution stood
    /// as given: 0 for HEVC where it was off, and 4 for each HDR and Dolby Vision kind where HDR was
    /// on, so that HEVC and HDR together stay under the step (rule 5), and "Never" on every
    /// resolution above `limit` (rule 26).
    pub fn seeded(prefer_hevc: bool, prefer_hdr: bool, limit: MaxResolution) -> Points {
        let mut points = Points::default();
        points.turn_limit(limit);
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
            let seeded = Points::seeded(prefer_hevc, prefer_hdr, self.limit());
            self.hevc.points = seeded.hevc.points;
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

    /// The highest resolution that is not "Never", as a height; 0 where every one is.
    fn highest_allowed(&self) -> u16 {
        let allowed = |of: &Resolution| !self.is_never(AKind::Resolution(*of));
        let mut best_first = Resolution::ALL.into_iter();
        best_first.find(allowed).map_or(0, Resolution::height)
    }

    /// The highest resolution these points stand for, for a build without the points, which has a
    /// setting for it: the greatest it can hold that is not above the highest resolution without
    /// "Never", or 720p where there is none (rule 26).
    pub(crate) fn limit(&self) -> MaxResolution {
        let allowed = self.highest_allowed();
        [MaxResolution::P2160, MaxResolution::P1080]
            .into_iter()
            .find(|limit| limit.height() <= allowed)
            .unwrap_or(MaxResolution::P720)
    }

    /// Turn the highest resolution these points stand for to `to`, as an admin set it in a build
    /// without the points: "Never" on every resolution above `to`, and on none from the highest
    /// allowed one up to it, nor on `to` itself. The resolutions below keep what they have, and
    /// nothing changes where the points stand for `to` already.
    pub(crate) fn turn_limit(&mut self, to: MaxResolution) {
        if self.limit() == to {
            return;
        }
        let allowed = self.highest_allowed();
        for of in Resolution::ALL {
            if of.height() > to.height() {
                self.resolution_mut(of).never = true;
            } else if of.height() > allowed {
                self.resolution_mut(of).never = false;
            }
        }
        // Lowered to a resolution that was itself on "Never" (ruling 171).
        if let Some(of) = Resolution::of(to.height()) {
            self.resolution_mut(of).never = false;
        }
    }

    fn resolution_mut(&mut self, of: Resolution) -> &mut Kind {
        match of {
            Resolution::P2160 => &mut self.p2160,
            Resolution::P1440 => &mut self.p1440,
            Resolution::P1080 => &mut self.p1080,
            Resolution::P720 => &mut self.p720,
            Resolution::P576 => &mut self.p576,
            Resolution::P480 => &mut self.p480,
        }
    }

    /// Whether the sound can make a difference between two copies: two kinds of the row "Sound" or
    /// of the row "Channels" have different points, or one is "Never" (rule 40). While it cannot,
    /// nothing waits for a file to be read for its sound.
    pub fn sound_matters(&self) -> bool {
        self.sound_rows_that_matter().contains(&true)
    }

    /// Whether it can make a difference between two copies that the DD+ of one is Atmos: the two kinds
    /// have different points, or one alone is on "Never". While it cannot, nothing waits for a file to
    /// be read for it.
    pub fn atmos_matters(&self) -> bool {
        self.of(AKind::Sound(Sound::DdPlus)) != self.of(AKind::Sound(Sound::DdPlusAtmos))
    }

    /// Whether each of the rows "Sound" and "Channels" can make a difference.
    fn sound_rows_that_matter(&self) -> [bool; 2] {
        let sound = Sound::ALL.map(|kind| self.of(AKind::Sound(kind)));
        let channels = Channels::ALL.map(|kind| self.of(AKind::Channels(kind)));
        let differs = |row: &[Kind]| {
            row.iter()
                .any(|kind| kind.never || kind.points != row[0].points)
        };
        [differs(&sound), differs(&channels)]
    }

    /// A kind of the sound or the channels that was allowed and that `new` puts on "Never".
    pub(crate) fn rules_out_another_sound(&self, new: &Points) -> Option<AKind> {
        let sounds = Sound::ALL.map(AKind::Sound).into_iter();
        self.rules_out_another(new, sounds.chain(Channels::ALL.map(AKind::Channels)))
    }

    /// A resolution, a codec or a kind of picture that was allowed and that `new` puts on "Never".
    pub(crate) fn rules_out_another_kind_of_video(&self, new: &Points) -> Option<AKind> {
        let resolutions = Resolution::ALL.map(AKind::Resolution).into_iter();
        let codecs = Codec::ALL.map(AKind::Codec);
        let kinds = resolutions.chain(codecs);
        self.rules_out_another(new, kinds.chain(Picture::ALL.map(AKind::Picture)))
    }

    /// DD+ or DD+ Atmos, when it was allowed and `new` puts it on "Never".
    pub(crate) fn rules_out_another_dd_plus(&self, new: &Points) -> Option<AKind> {
        let either = [Sound::DdPlusAtmos, Sound::DdPlus].map(AKind::Sound);
        self.rules_out_another(new, either)
    }

    /// The first of `kinds` that was allowed and that `new` puts on "Never".
    fn rules_out_another(
        &self,
        new: &Points,
        kinds: impl IntoIterator<Item = AKind>,
    ) -> Option<AKind> {
        let mut kinds = kinds.into_iter();
        kinds.find(|kind| new.is_never(*kind) && !self.is_never(*kind))
    }

    /// Whether the sound or the channels start to make a difference under `new`, so that a file not
    /// read for its sound holds back what is compared with it from then on (rule 29).
    pub(crate) fn starts_to_weigh_the_sound(&self, new: &Points) -> bool {
        let (was, is) = (self.sound_rows_that_matter(), new.sound_rows_that_matter());
        was.into_iter().zip(is).any(|(was, is)| is && !was)
    }

    /// Whether neither the format nor the channel count of a sound track is "Never", and how many
    /// points the two have together, for the choice between the tracks of a file (rule 38). What
    /// the track does not say counts as the lowest of its row, as in [`Points::parts`].
    pub(crate) fn of_a_track(
        &self,
        sound: Option<Sound>,
        channels: Option<Channels>,
    ) -> (bool, i64) {
        let of_them = Kinds {
            sound,
            channels,
            ..Kinds::default()
        };
        let points = |kind: AKind| i64::from(self.of(kind).points);
        let sound = sound.map_or_else(
            || self.lowest(Sound::ALL.map(AKind::Sound)),
            |kind| points(AKind::Sound(kind)),
        );
        let channels = channels.map_or_else(
            || self.lowest(Channels::ALL.map(AKind::Channels)),
            |kind| points(AKind::Channels(kind)),
        );
        (self.ruled_out(&of_them).is_none(), sound + channels)
    }

    /// Give the kinds of the sound and the channels what they have in `kept` (rule 43).
    pub(crate) fn take_the_sound_of(&mut self, kept: &Points) {
        let mut kept = kept.clone();
        for field in sound_fields() {
            *(field.of)(self) = *(field.of)(&mut kept);
        }
    }

    /// Whether `stored`, points as a record holds them, names no kind of the sound or the channels:
    /// a build without the two rows wrote it (rule 43).
    pub(crate) fn names_no_sound(stored: &Value) -> bool {
        sound_fields()
            .iter()
            .all(|field| stored.get(field.name).is_none())
    }

    /// The sum of the points of the six kinds (rules 3, 6 and 7), as [`Points::parts`] counts them.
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
    /// A codec, a sound format or a channel count nothing says counts as the lowest of its row, and
    /// a picture nothing says as SDR (rules 6 and 36). Where the resolution or the source is not
    /// known, every row counts as its lowest but the one of those two that is known, so any other
    /// stated kind then keeps its name here and not its points (rule 7).
    pub fn parts(&self, kinds: &Kinds) -> Parts {
        let known = kinds.known();
        let [resolution, source, codec, picture, sound, channels] = kinds.stated();
        let points = |kind: AKind| i64::from(self.of(kind).points);
        let lowest_resolution = || self.lowest(Resolution::ALL.map(AKind::Resolution));
        let lowest_source = || self.lowest(Source::ALL.map(AKind::Source));
        let lowest_codec = || self.lowest(Codec::ALL.map(AKind::Codec));
        let lowest_picture = || self.lowest(Picture::ALL.map(AKind::Picture));
        let lowest_sound = || self.lowest(Sound::ALL.map(AKind::Sound));
        let lowest_channels = || self.lowest(Channels::ALL.map(AKind::Channels));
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
            (
                sound,
                sound.filter(|_| known).map_or_else(lowest_sound, points),
            ),
            (
                channels,
                channels
                    .filter(|_| known)
                    .map_or_else(lowest_channels, points),
            ),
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
            AKind::Sound(Sound::TrueHdAtmos) => self.truehd_atmos,
            AKind::Sound(Sound::DdPlusAtmos) => self.dd_plus_atmos,
            AKind::Sound(Sound::DtsX) => self.dts_x,
            AKind::Sound(Sound::TrueHd) => self.truehd,
            AKind::Sound(Sound::DtsHdMa) => self.dts_hd_ma,
            AKind::Sound(Sound::Lossless) => self.lossless,
            AKind::Sound(Sound::DdPlus) => self.dd_plus,
            AKind::Sound(Sound::Dts) => self.dts,
            AKind::Sound(Sound::Dd) => self.dd,
            AKind::Sound(Sound::Aac) => self.aac,
            AKind::Sound(Sound::Another) => self.another_sound,
            AKind::Channels(Channels::SevenOne) => self.seven_one,
            AKind::Channels(Channels::FiveOne) => self.five_one,
            AKind::Channels(Channels::Stereo) => self.stereo,
            AKind::Channels(Channels::Mono) => self.mono,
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
// the tags of their names, while both would be shown under one name and no slot names either
// (`vfs::ShownCopy::beats`); once they are read the repoint gives the episode a slot.

/// A copy's place among the copies of its film or episode; the greater serves (rules 20 and 22).
/// The derived `Ord` goes field by field. Two copies of equal rank are as good as each other, and
/// nothing moves or goes for the difference.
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
    /// Whether a copy of quality `q` still has to be read for its picture, or for its sound while
    /// that can make a difference, so that its points must not cost or move a copy yet (rules 19
    /// and 40). One with no quality has not even been judged by its name, and counts as not read.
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
    /// It still has to be read ([`Rank::due`]).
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

    /// Whether the copy still has to be read ([`Rank::due`]).
    pub fn is_due(&self) -> bool {
        self.due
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

/// Whether a copy of quality `q` is of a ruled-out kind and does not wait to be read, so that any
/// release [`improvement`] lets through takes its place, whatever the points (rules 19 and 22).
pub fn is_ruled_out(q: &QualitySummary, prefs: &QualityPrefs) -> bool {
    !q.kinds_due && prefs.points.ruled_out(&q.kinds()).is_some()
}

/// The kinds a copy of quality `q` counts as with their points ([`Points::parts`]), and the one of
/// them that is ruled out, for its page (rule 33). Comparing two copies is for the functions above.
pub(crate) fn shown_parts(q: &QualitySummary, points: &Points) -> (Parts, Option<AKind>) {
    let kinds = q.kinds();
    (points.parts(&kinds), points.ruled_out(&kinds))
}

/// What a change of the points does to one copy, for the screen that asks before it is saved
/// (rule 29).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Revalued {
    /// The new points rule its kind out and the old ones do not.
    pub ruled_out: bool,
    /// The new points rule its kind out, whatever the old ones do.
    pub on_never: bool,
    /// Its points under the new set against those under the old one: `Less` when it loses some.
    pub points: std::cmp::Ordering,
}

/// What a change of the points does to a copy, whose quality and the points it counts under are
/// given before and after: another points set can have another of its sound tracks count (rule 38).
/// The kinds are those known now, from the file or, while that waits to be read, from its names
/// ([`Rank::due`] says which).
pub fn revalued(
    (was, old): (Option<&QualitySummary>, &Points),
    (is, new): (Option<&QualitySummary>, &Points),
) -> Revalued {
    let [was, is] = [was, is].map(|q| q.map(QualitySummary::kinds).unwrap_or_default());
    let on_never = new.ruled_out(&is).is_some();
    Revalued {
        ruled_out: on_never && old.ruled_out(&was).is_none(),
        on_never,
        points: new.total(&is).cmp(&old.total(&was)),
    }
}

/// Whether the resolution or the source of `q` is not known. Such a copy counts as the lowest in
/// the other rows (rule 7), and any known release of at least its points replaces it
/// ([`improvement`]).
pub fn is_unknown_quality(q: &QualitySummary) -> bool {
    !q.kinds().known()
}

/// Whether the upgrade engine may take a release of quality `candidate` at all: it is ready, it was
/// read or has nothing to be read, and none of its kinds is ruled out, its resolution among them
/// (rule 26).
pub fn may_be_taken(candidate: &QualitySummary, prefs: &QualityPrefs) -> bool {
    candidate.cached && !candidate.kinds_due && prefs.points.ruled_out(&candidate.kinds()).is_none()
}

/// What a swap under the current prefs would be worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Improvement {
    None,
    Upgrade,
}

/// Whether replacing the copy of quality `current` by the release of quality `candidate` is worth
/// it under `prefs` (rules 18 to 22). The upgrade engine adopts only a release whose probe passes, so
/// a `candidate` counts as checked.
///
/// An `Upgrade` always has a greater [`Rank`] than the copy it replaces: the step more points, or
/// the same points and what the copy lacks, a check or a known resolution and source, or a kind
/// that is not ruled out. Such a swap is therefore not undone later, by another one, by dedup or by
/// a repoint (`every_improvement_ranks_higher`). A pack that gathers a season ([`may_gather`]) is no
/// `Upgrade`, and this says nothing of it.
pub fn improvement(
    current: &QualitySummary,
    candidate: &QualitySummary,
    prefs: &QualityPrefs,
) -> Improvement {
    let points = &prefs.points;
    let (cur, cand) = (current.kinds(), candidate.kinds());
    if !may_be_taken(candidate, prefs) || current.kinds_due {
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
/// It is the copy of the greatest [`Rank`], the first of equal ones, so that a release that improves
/// on it improves on every other. The bar counts as not read while any of the copies does, since
/// the swap would delete that one too (rule 19).
///
/// Each copy carries a `T` beside its quality, such as its torrent or what its file counts as, and
/// the bar comes with what the copy that sets it carries.
pub fn bar<T: Clone>(
    prefs: &QualityPrefs,
    copies: impl IntoIterator<Item = (Option<QualitySummary>, T)>,
) -> Option<(QualitySummary, T)> {
    let mut due = false;
    let mut best: Option<(QualitySummary, T)> = None;
    for (q, carried) in copies {
        due |= Rank::due(q.as_ref());
        let q = q.unwrap_or_else(QualitySummary::unknown);
        let ranks_higher = |b: &QualitySummary| rank(Some(&q), prefs) > rank(Some(b), prefs);
        if best.as_ref().is_none_or(|(b, _)| ranks_higher(b)) {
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
/// (rulings 43 and 50 of the points plan): those that rank above the best checked copy, though a
/// slot would not leave that one for them ([`Weight::may_displace`]), such as an AVI of the same
/// resolution. Beside a checked copy that serves, such a copy gets no
/// slot and costs that one nothing, so it must not hold back its replacement. Whether it is the
/// copy that serves is the caller's to ask, and that one always sets the bar. One that still has to
/// be read is not among them: it holds back every swap ([`bar`]).
pub fn set_no_bar(prefs: &QualityPrefs, copies: &[Option<QualitySummary>]) -> Vec<bool> {
    let weigh = |q: &Option<QualitySummary>| Weight::of(q.as_ref(), prefs);
    let checked = copies.iter().map(weigh).filter(|w| w.rank.checked);
    let Some(best) = checked.max_by_key(|w| w.rank) else {
        return vec![false; copies.len()];
    };
    let sets_none =
        |copy: Weight| !copy.due && !best.due && copy.rank > best.rank && !copy.may_displace(&best);
    copies.iter().map(weigh).map(sets_none).collect()
}

/// Whether an episode may go from the copy `owned` into a pack that serves it at `pack` (rule 23):
/// when it loses less than the step, or when `owned` alone is ruled out. The resolution and the
/// source of `pack` must be known, and neither may still have to be read (rule 19).
///
/// A pack gives an episode up for a single only for an `Upgrade` ([`improvement`]), so for the whole
/// step. One pack and one single therefore never trade an episode in turn. That promise is for the
/// pair: a third copy can lead back to the first in steps that are each allowed. It does not
/// repeat, since consolidation leaves a season that a pack holds alone. A single that stays beside
/// the pack with more points keeps its slot (`upgrade::left_to_better_copies`).
pub fn may_gather(pack: &QualitySummary, owned: &QualitySummary, prefs: &QualityPrefs) -> bool {
    let points = &prefs.points;
    let (into, from) = (pack.kinds(), owned.kinds());
    if points.ruled_out(&into).is_some() || pack.kinds_due || owned.kinds_due {
        return false;
    }
    points.ruled_out(&from).is_some()
        || (into.known() && points.total(&from) - points.total(&into) < i64::from(points.step))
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

    /// The starting points with no resolution on "Never".
    fn all_allowed() -> Points {
        Points::seeded(true, false, MaxResolution::P2160)
    }

    /// `ALL` of a row and "nothing says", for the rows a known copy may leave out.
    fn or_none<T: Copy>(all: &[T]) -> Vec<Option<T>> {
        all.iter().copied().map(Some).chain([None]).collect()
    }

    /// Every combination of the kinds, those with a kind that nothing says among them, but of a sound
    /// that nothing says: with those too there would be 60 times as many ([`every_sound`]).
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
                            ..Kinds::default()
                        });
                    }
                }
            }
        }
        every
    }

    /// Every format with every channel count, those that nothing says among them.
    fn every_sound() -> Vec<(Option<Sound>, Option<Channels>)> {
        let mut every = Vec::new();
        for sound in or_none(&Sound::ALL) {
            for channels in or_none(&Channels::ALL) {
                every.push((sound, channels));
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
                ..all_allowed()
            },
            Points {
                web: kind(-4_000),
                av1: kind(-10_000),
                h264: kind(-5),
                hlg: kind(-3),
                dolby_vision_with_hdr10: kind(-200),
                dolby_vision_only: kind(-10_000),
                ..all_allowed()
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
            ("TrueHD Atmos", p.truehd_atmos, 0),
            ("DD+ Atmos", p.dd_plus_atmos, 0),
            ("DTS:X", p.dts_x, 0),
            ("TrueHD", p.truehd, 0),
            ("DTS-HD MA", p.dts_hd_ma, 0),
            ("FLAC or PCM", p.lossless, 0),
            ("DD+", p.dd_plus, 0),
            ("DTS", p.dts, 0),
            ("DD", p.dd, 0),
            ("AAC", p.aac, 0),
            ("another format", p.another_sound, 0),
            ("7.1", p.seven_one, 0),
            ("5.1", p.five_one, 0),
            ("stereo", p.stereo, 0),
            ("mono", p.mono, 0),
        ] {
            assert_eq!(kind.points, points, "{name}");
            assert_eq!(kind.never, ["2160p", "1440p"].contains(&name), "{name}");
        }
        assert_eq!(p.step, 20);
    }

    /// Rule 35: the count includes the channel for low sounds, and `ALL` is in the order the derived
    /// one has.
    #[test]
    fn a_channel_count_is_of_the_kind_it_reaches() {
        use Channels::{FiveOne, Mono, SevenOne, Stereo};
        let kinds: Vec<_> = (0..=9).map(Channels::of).collect();
        let (stereo, five_one, seven_one) = (Some(Stereo), Some(FiveOne), Some(SevenOne));
        #[rustfmt::skip]
        assert_eq!(kinds, [
            None, Some(Mono),
            stereo, stereo, stereo, stereo,
            five_one, five_one,
            seven_one, seven_one,
        ]);
        assert_eq!(Channels::of(u32::MAX), seven_one);
        assert!(Channels::ALL.is_sorted());
        assert!(Sound::ALL.is_sorted());
    }

    /// Rule 5: HEVC and HDR together stay under the step.
    #[test]
    fn the_switches_give_points_that_replace_nothing_by_themselves() {
        for (hevc, hdr) in [(false, false), (false, true), (true, false), (true, true)] {
            let p = Points::seeded(hevc, hdr, MaxResolution::P1080);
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
            ..all_allowed()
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
            ..all_allowed()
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
                ..all_allowed()
            };
            p.turn_switches(on, false);
            assert_eq!(p.hevc.points, becomes, "{points} {on}");
        }
    }

    /// Points with "Never" on the resolutions `ruled_out` alone.
    fn never_on(ruled_out: &[Resolution]) -> Points {
        let mut points = Points::default();
        for of in Resolution::ALL {
            points.resolution_mut(of).never = ruled_out.contains(&of);
        }
        points
    }

    /// The resolutions that are "Never" in `points`.
    fn ruled_out_in(points: &Points) -> Vec<Resolution> {
        let never = |of: &Resolution| points.is_never(AKind::Resolution(*of));
        Resolution::ALL.into_iter().filter(never).collect()
    }

    /// Every set of resolutions an admin can put on "Never".
    fn every_set_of_resolutions() -> impl Iterator<Item = Vec<Resolution>> {
        (0..1 << Resolution::ALL.len()).map(|set: u32| {
            let in_the_set = |i: &usize| set & (1 << i) != 0;
            let of = (0..Resolution::ALL.len()).filter(in_the_set);
            of.map(|i| Resolution::ALL[i]).collect()
        })
    }

    /// Rule 26: the greatest limit a build before can hold that is not above the highest resolution
    /// without "Never".
    #[test]
    fn the_limit_is_the_greatest_not_above_what_is_allowed() {
        use MaxResolution::{P1080 as To1080, P2160 as To2160, P720 as To720};
        use Resolution::*;
        for (ruled_out, limit) in [
            (vec![], To2160),
            (vec![P2160], To1080),
            (vec![P2160, P1440], To1080),
            (vec![P1080], To2160),
            (vec![P2160, P1080], To1080),
            (vec![P2160, P1440, P1080], To720),
            (vec![P2160, P1440, P1080, P720], To720),
            (vec![P2160, P1440, P1080, P720, P576], To720),
            (Resolution::ALL.to_vec(), To720),
        ] {
            assert_eq!(never_on(&ruled_out).limit(), limit, "{ruled_out:?}");
        }
    }

    /// Rule 26: the resolutions between the limit the points stand for and the one an older build was
    /// given follow the new one, and the points, the step and every other "Never" stay.
    #[test]
    fn a_limit_that_is_turned_takes_the_resolutions_between_with_it() {
        use MaxResolution::{P1080 as To1080, P2160 as To2160, P720 as To720};
        use Resolution::*;
        for (was, to, becomes) in [
            // Raised: none up to the new one.
            (vec![P2160, P1440], To2160, vec![]),
            (vec![P2160, P1440, P1080], To1080, vec![P2160, P1440]),
            (vec![P2160, P1440, P720, P480], To2160, vec![P720, P480]),
            (vec![P2160, P1080], To2160, vec![P1080]),
            // Raised past resolutions below the lowest limit there is.
            (
                vec![P2160, P1440, P1080, P720, P576],
                To1080,
                vec![P2160, P1440],
            ),
            // Lowered: "Never" above the new one.
            (vec![], To1080, vec![P2160, P1440]),
            (vec![P480], To720, vec![P2160, P1440, P1080, P480]),
            (vec![P2160], To720, vec![P2160, P1440, P1080]),
            // The new limit itself is allowed (ruling 171).
            (vec![P720], To720, vec![P2160, P1440, P1080]),
            (
                vec![P2160, P1440, P720, P576, P480],
                To720,
                vec![P2160, P1440, P1080, P576, P480],
            ),
            (vec![P1080, P720], To1080, vec![P2160, P1440, P720]),
        ] {
            let mut points = never_on(&was);
            points.p1440.points = -7;
            points.hevc.never = true;
            points.step = 45;
            points.turn_limit(to);
            assert_eq!(ruled_out_in(&points), becomes, "{was:?} to {to:?}");
            let kept = (points.p1440.points, points.hevc.never, points.step);
            assert_eq!(kept, (-7, true, 45), "{was:?} to {to:?}");
        }
    }

    /// Ruling 171, over every set of resolutions and each limit: points that are turned stand for
    /// the new limit, and that resolution is allowed. Points that stand for it already stay.
    #[test]
    fn a_limit_that_is_turned_is_the_one_the_points_stand_for() {
        let sets: Vec<_> = every_set_of_resolutions().collect();
        assert_eq!(sets.len(), 64);
        for ruled_out in sets {
            let was = never_on(&ruled_out);
            for (to, _) in crate::config::MAX_RESOLUTION_WORDS {
                let mut points = was.clone();
                points.turn_limit(to);
                assert_eq!(points.limit(), to, "{ruled_out:?} to {to:?}");
                if was.limit() == to {
                    assert_eq!(points, was, "{ruled_out:?}: nothing is turned");
                    continue;
                }
                let of = AKind::Resolution(Resolution::of(to.height()).unwrap());
                assert!(!points.is_never(of), "{ruled_out:?} to {to:?}");
            }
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
    fn a_copy_has_the_points_of_its_kinds() {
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
            ..Points::default()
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
                            ..Kinds::default()
                        };
                        let total = (i + 1) * 1_000 + (c + 1) * 100 + (s + 1) * 10 + r + 1;
                        assert_eq!(p.total(&kinds), total as i64, "{kinds:?}");
                    }
                }
            }
        }
        // The two rows of rule 35, each kind of a copy that is known with a number of its own.
        let p = Points {
            truehd_atmos: kind(1),
            dd_plus_atmos: kind(2),
            dts_x: kind(3),
            truehd: kind(4),
            dts_hd_ma: kind(5),
            lossless: kind(6),
            dd_plus: kind(7),
            dts: kind(8),
            dd: kind(9),
            aac: kind(10),
            another_sound: kind(11),
            seven_one: kind(100),
            five_one: kind(200),
            stereo: kind(300),
            mono: kind(400),
            ..Points::default()
        };
        for (f, sound) in Sound::ALL.into_iter().enumerate() {
            for (c, channels) in Channels::ALL.into_iter().enumerate() {
                let (sound, channels) = (Some(sound), Some(channels));
                let of_it = Kinds {
                    sound,
                    channels,
                    ..at_1080p(Source::Web, Codec::Hevc).kinds()
                };
                let total = (1_080 + 30 + 15 + (c + 1) * 100 + f + 1) as i64;
                assert_eq!(p.total(&of_it), total, "{of_it:?}");
                let of_the_track = ((c + 1) * 100 + f + 1) as i64;
                assert_eq!(p.of_a_track(sound, channels), (true, of_the_track));
            }
        }
    }

    /// Rules 8 and 36: a sound nothing says counts as the lowest of its row and is not ruled out, and
    /// so do the points of a stated one where the resolution or the source is not known (rule 7).
    #[test]
    fn a_name_that_gives_no_sound_counts_as_the_lowest() {
        let p = Points {
            aac: kind(-40),
            dts: never(),
            mono: never(),
            stereo: kind(-3),
            ..all_allowed()
        };
        let known = at_1080p(Source::Web, Codec::H264).kinds();
        assert_eq!(p.total(&known), 1_080 + 30 - 40 - 3);
        assert_eq!(p.of_a_track(None, None), (true, -43));
        assert_eq!(p.ruled_out(&known), None);
        let dts = Kinds {
            sound: Some(Sound::Dts),
            channels: Some(Channels::Mono),
            ..known
        };
        assert_eq!(p.total(&dts), 1_080 + 30);
        assert_eq!(p.ruled_out(&dts), Some(AKind::Sound(Sound::Dts)));
        assert_eq!(p.of_a_track(dts.sound, dts.channels), (false, 0));
        let mono = Kinds { sound: None, ..dts };
        assert_eq!(p.ruled_out(&mono), Some(AKind::Channels(Channels::Mono)));
        let no_source = Kinds {
            source: None,
            ..dts
        };
        let but_the_sound = p.total(&no_source.but_the_sound());
        assert_eq!(p.total(&no_source), but_the_sound);
        assert_eq!(
            p.parts(&no_source)[4..],
            [
                (Some(AKind::Sound(Sound::Dts)), -40),
                (Some(AKind::Channels(Channels::Mono)), -3),
            ]
        );
    }

    /// The third global constraint of the plan for sound and channels, over every kind that existed
    /// before: with each new kind at 0 and none on "Never", no sound changes how two copies compare,
    /// whatever the other points are.
    #[test]
    fn a_sound_at_0_changes_no_comparison() {
        let mut numbers = Numbers(35);
        let sounds = every_sound();
        let copies: Vec<QualitySummary> = every_kinds().into_iter().map(copy).collect();
        for _ in 0..8 {
            let mut points = numbers.points();
            points.take_the_sound_of(&Points::default());
            assert!(!points.sound_matters());
            let prefs = with(points);
            for held in &copies {
                let other = &copies[numbers.below(copies.len() as u64) as usize];
                let mut heard = |q: &QualitySummary| {
                    let (sound, channels) = sounds[numbers.below(sounds.len() as u64) as usize];
                    let sound = QualitySummary {
                        sound,
                        channels,
                        ..q.clone()
                    };
                    assert_eq!(
                        rank(Some(&sound), &prefs),
                        rank(Some(q), &prefs),
                        "{sound:?}"
                    );
                    assert_eq!(is_ruled_out(&sound, &prefs), is_ruled_out(q, &prefs));
                    assert_eq!(may_be_taken(&sound, &prefs), may_be_taken(q, &prefs));
                    let (parts, ruled_out) = shown_parts(&sound, &prefs.points);
                    let (before, was) = shown_parts(q, &prefs.points);
                    assert_eq!((&parts[..4], ruled_out), (&before[..4], was));
                    assert_eq!([parts[4].1, parts[5].1], [0, 0]);
                    sound
                };
                let held_heard = heard(held);
                for other in [other, held] {
                    let other_heard = heard(other);
                    let (a, b) = (&held_heard, &other_heard);
                    assert_eq!(improvement(a, b, &prefs), improvement(held, other, &prefs));
                    assert_eq!(may_gather(a, b, &prefs), may_gather(held, other, &prefs));
                    assert_eq!(
                        gains_the_step(a, b, &prefs),
                        gains_the_step(held, other, &prefs)
                    );
                    let weigh = |q| Weight::of(Some(q), &prefs);
                    let slot = weigh(b).takes_slot_from(&weigh(a));
                    assert_eq!(slot, weigh(other).takes_slot_from(&weigh(held)));
                    let redundant = weigh(b).makes_redundant(&weigh(a));
                    assert_eq!(redundant, weigh(other).makes_redundant(&weigh(held)));
                }
            }
        }
    }

    /// Rule 40.
    #[test]
    fn the_sound_matters_once_two_kinds_of_a_row_differ_or_one_is_never() {
        assert!(!Points::default().sound_matters());
        for field in sound_fields() {
            for (one, matters) in [(kind(1), true), (kind(-1), true), (never(), true)] {
                let mut points = Points::default();
                *(field.of)(&mut points) = one;
                assert_eq!(points.sound_matters(), matters, "{}", field.name);
            }
        }
        for field in &KIND_FIELDS[..20] {
            let mut points = Points::default();
            *(field.of)(&mut points) = Kind {
                points: 77,
                never: true,
            };
            assert!(!points.sound_matters(), "{}", field.name);
        }
        // Every kind of a row alike is no difference, whatever the other row has.
        let mut points = Points::default();
        for field in &sound_fields()[..Sound::ALL.len()] {
            (field.of)(&mut points).points = 50;
        }
        assert!(!points.sound_matters());
        points.stereo.points = 1;
        assert!(points.sound_matters());
    }

    #[test]
    fn a_name_that_gives_no_codec_counts_as_the_lowest() {
        let p = Points {
            hevc: kind(15),
            h264: kind(-5),
            ..all_allowed()
        };
        let kinds = Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(Source::Web),
            codec: None,
            picture: Some(Picture::Hdr10),
            ..Kinds::default()
        };
        assert_eq!(p.total(&kinds), 1_080 + 30 - 5);
    }

    #[test]
    fn no_picture_counts_as_sdr() {
        let p = Points {
            sdr: kind(7),
            hlg: kind(-30),
            ..all_allowed()
        };
        let kinds = Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(Source::Web),
            codec: Some(Codec::H264),
            picture: None,
            ..Kinds::default()
        };
        assert_eq!(p.total(&kinds), 1_080 + 30 + 7);
    }

    #[test]
    fn an_unknown_source_counts_as_the_lowest_in_every_other_row() {
        let p = Points {
            dolby_vision_only: kind(-500),
            ..all_allowed()
        };
        let kinds = Kinds {
            resolution: Some(Resolution::P1080),
            source: None,
            codec: Some(Codec::Hevc),
            picture: Some(Picture::Hdr10),
            ..Kinds::default()
        };
        assert!(!kinds.known());
        assert_eq!(p.total(&kinds), 1_080 + 10 - 500);
    }

    #[test]
    fn an_unknown_resolution_does_too() {
        let p = Points {
            dolby_vision_only: kind(-500),
            ..all_allowed()
        };
        let kinds = Kinds {
            resolution: None,
            source: Some(Source::Remux),
            codec: Some(Codec::Hevc),
            picture: None,
            ..Kinds::default()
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
            ..all_allowed()
        };
        // A name that says nothing is not ruled out, though it counts as SDR and as the lowest.
        assert_eq!(p.ruled_out(&Kinds::default()), None);
        let allowed = Kinds {
            resolution: Some(Resolution::P1080),
            source: Some(Source::Web),
            codec: Some(Codec::Hevc),
            picture: Some(Picture::DolbyVisionWithHdr10),
            ..Kinds::default()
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
            ..Kinds::default()
        };
        assert_eq!(p.ruled_out(&all), Some(AKind::Resolution(Resolution::P480)));
        all.resolution = Some(Resolution::P720);
        assert_eq!(p.ruled_out(&all), Some(AKind::Source(Source::Hdtv)));
        all.source = None;
        assert_eq!(p.ruled_out(&all), Some(AKind::Codec(Codec::Av1)));
        all.codec = None;
        assert_eq!(p.ruled_out(&all), Some(AKind::Picture(Picture::Sdr)));
    }

    /// Rules 31 and 42: each of the 35 kinds has words of its own on the pages, and a row nothing says
    /// is "not known" or "not stated". A picture nothing says is SDR only where it counts as SDR.
    #[test]
    fn every_kind_has_words() {
        let every = Resolution::ALL
            .map(AKind::Resolution)
            .into_iter()
            .chain(Source::ALL.map(AKind::Source))
            .chain(Codec::ALL.map(AKind::Codec))
            .chain(Picture::ALL.map(AKind::Picture))
            .chain(Sound::ALL.map(AKind::Sound))
            .chain(Channels::ALL.map(AKind::Channels));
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
                "TrueHD Atmos",
                "DD+ Atmos",
                "DTS:X",
                "TrueHD",
                "DTS-HD MA",
                "FLAC or PCM",
                "DD+",
                "DTS",
                "DD",
                "AAC",
                "Another sound format",
                "7.1 or more",
                "5.1",
                "Stereo",
                "Mono",
            ]
        );
        let no_sound = ["Sound not stated", "Channels not stated"];
        let p = Points::default();
        let said = |kinds: Kinds| part_words(&p.parts(&kinds), false);
        let known = Kinds {
            resolution: Some(Resolution::P720),
            source: Some(Source::Web),
            ..Kinds::default()
        };
        let words = said(known);
        assert_eq!(
            words[..4],
            ["720p", "WEB", "Codec not stated", "SDR (not stated)"]
        );
        assert_eq!(words[4..], no_sound);
        assert_eq!(
            said(Kinds {
                source: None,
                picture: Some(Picture::Hlg),
                sound: Some(Sound::DtsX),
                channels: Some(Channels::Mono),
                ..known
            }),
            [
                "720p",
                "Source not known",
                "Codec not stated",
                "HLG",
                "DTS:X",
                "Mono"
            ]
        );
        let words = said(Kinds::default());
        assert_eq!(
            words[..4],
            [
                "Resolution not known",
                "Source not known",
                "Codec not stated",
                "Picture not stated",
            ]
        );
        assert_eq!(words[4..], no_sound);
    }

    #[test]
    fn the_parts_add_up_to_the_total() {
        let p = Points {
            h264: kind(-5),
            sdr: kind(7),
            ..all_allowed()
        };
        // A kind nothing says has no name, and the points it counts as.
        assert_eq!(
            p.parts(&Kinds {
                resolution: Some(Resolution::P1080),
                source: Some(Source::BluRay),
                ..Kinds::default()
            }),
            [
                (Some(AKind::Resolution(Resolution::P1080)), 1_080),
                (Some(AKind::Source(Source::BluRay)), 60),
                (None, -5),
                (None, 7),
                (None, 0),
                (None, 0),
            ]
        );
        // With an unknown source the kinds that are stated keep their names and count as the lowest.
        assert_eq!(
            p.parts(&Kinds {
                resolution: Some(Resolution::P1080),
                source: None,
                codec: Some(Codec::Hevc),
                picture: Some(Picture::Sdr),
                ..Kinds::default()
            }),
            [
                (Some(AKind::Resolution(Resolution::P1080)), 1_080),
                (None, 10),
                (Some(AKind::Codec(Codec::Hevc)), -5),
                (Some(AKind::Picture(Picture::Sdr)), 0),
                (None, 0),
                (None, 0),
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

    /// The preferences DMM starts with, with 2160p and 1440p on "Never".
    fn prefs() -> QualityPrefs {
        crate::config::AcquisitionConfig::default().prefs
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
            sound: kinds.sound,
            channels: kinds.channels,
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
            ..Kinds::default()
        })
    }

    /// The preferences with `points`.
    fn with(points: Points) -> QualityPrefs {
        QualityPrefs { points, ..prefs() }
    }

    /// Rules 4 and 18.
    #[test]
    fn each_better_source_replaces_a_copy_of_the_same_codec() {
        let prefs = with(all_allowed());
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
            let prefs = with(Points::seeded(true, hdr, MaxResolution::P2160));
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
            ..all_allowed()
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
        let prefs = with(all_allowed());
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
            let prefs = with(Points::seeded(true, hdr, MaxResolution::P2160));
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
        let prefs = with(all_allowed());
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
        let prefs = with(all_allowed());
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
            ..all_allowed()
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
        // Each with one of the sounds, which the points weigh too.
        let sounds = every_sound();
        let with_a_sound = |kinds: Kinds| {
            let (sound, channels) = sounds[numbers.below(sounds.len() as u64) as usize];
            copy(Kinds {
                sound,
                channels,
                ..kinds
            })
        };
        let copies: Vec<QualitySummary> = every_kinds().into_iter().map(with_a_sound).collect();
        let mut upgrades = 0;
        for _ in 0..12 {
            let prefs = with(numbers.points());
            for cur in &copies {
                // One release in seven for each copy, others each time.
                let from = numbers.below(7) as usize;
                for unverified in [false, true] {
                    let cur = QualitySummary {
                        unverified,
                        ..cur.clone()
                    };
                    let was = rank(Some(&cur), &prefs);
                    for cand in copies.iter().skip(from).step_by(7) {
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

    /// Rule 19, for a copy of a resolution on "Never" too.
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
                let answer = improvement(&unread, &best, &prefs);
                assert_eq!(answer, Improvement::None, "{unread:?}");
            }
        }
    }

    /// Rules 22 and 26: a resolution on "Never" is ruled out as any kind is. No release of it is
    /// taken, a copy of it gives way to any other release, and a copy of an allowed one is judged as
    /// though nothing were on "Never".
    #[test]
    fn a_copy_of_a_resolution_on_never_gives_way_to_any_release_that_is_not() {
        let lower_first = Points {
            p2160: kind(900),
            ..all_allowed()
        };
        for points in [all_allowed(), lower_first] {
            let high = with(points);
            let mut low = high.clone();
            low.points.turn_limit(MaxResolution::P1080);
            let is_never = |q: &QualitySummary| {
                (q.kinds().resolution).is_some_and(|of| low.points.is_never(AKind::Resolution(of)))
            };
            for cur in every_kinds().into_iter().map(copy) {
                for cand in every_kinds().into_iter().map(copy).step_by(7) {
                    let expected = if is_never(&cand) {
                        Improvement::None
                    } else if is_never(&cur) {
                        Improvement::Upgrade
                    } else {
                        improvement(&cur, &cand, &high)
                    };
                    assert_eq!(improvement(&cur, &cand, &low), expected, "{cur:?} {cand:?}");
                }
            }
        }
        // Taken off "Never", 2160p is compared by its points.
        let (above, remux) = (q(2160, 3_000), q(1080, 8_000));
        let mut prefs = with(all_allowed());
        assert_eq!(improvement(&above, &remux, &prefs), Improvement::None);
        prefs.points.p2160 = kind(900);
        assert_eq!(improvement(&above, &remux, &prefs), Improvement::Upgrade);
        prefs.points.p2160 = never();
        let lesser = q(480, 1_000);
        assert_eq!(improvement(&above, &lesser, &prefs), Improvement::Upgrade);
    }

    /// Rule 19: a swap of a film deletes each of its copies, so it waits for all of them.
    #[test]
    fn one_unread_copy_of_a_film_holds_back_the_swap_that_would_delete_it() {
        let prefs = with(all_allowed());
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

    #[test]
    fn a_slot_moves_to_a_higher_rank_and_off_a_checked_copy_only_for_the_resolution() {
        let prefs = || with(all_allowed());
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
    /// copy a slot stays on. That holds for the starting points, with no resolution on "Never", with
    /// 720p worth the most, and with Remux ruled out.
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
            all_allowed(),
            Points {
                p720: kind(3_000),
                ..all_allowed()
            },
            Points {
                remux: never(80),
                ..all_allowed()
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
            let change = revalued((q, from), (q, to));
            (change.ruled_out, change.points)
        };
        let remux = q(1080, 8_000);
        assert_eq!(says(Some(&remux), &old, &new), (true, Greater));
        assert_eq!(says(Some(&remux), &new, &old), (false, Less));
        assert_eq!(says(Some(&remux), &new, &new), (false, Equal));
        let still = revalued((Some(&remux), &new), (Some(&remux), &new));
        assert!(still.on_never, "ruled out before the change too");
        assert_eq!(says(Some(&q(1080, 6_000)), &old, &new), (false, Equal));
        assert_eq!(says(None, &old, &new), (false, Less));

        // A file that counts by another of its tracks under the new points is ruled out by neither.
        let heard = |sound| QualitySummary {
            sound: Some(sound),
            ..q(1080, 6_000)
        };
        let mut never_dts = old.clone();
        never_dts.dts = never();
        never_dts.aac = kind(-3);
        let (was, is) = (heard(Sound::Dts), heard(Sound::Aac));
        let change = revalued((Some(&was), &old), (Some(&is), &never_dts));
        assert_eq!((change.ruled_out, change.points), (false, Less));
        let change = revalued((Some(&was), &old), (Some(&was), &never_dts));
        assert_eq!((change.ruled_out, change.points), (true, Equal));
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
            ..all_allowed()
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
            ..all_allowed()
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
            ..all_allowed()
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
        // With its resolution ruled out too (rule 26).
        let above = QualitySummary {
            resolution: 2160,
            ..dolby_vision.clone()
        };
        let mut prefs = prefs;
        prefs.points.turn_limit(MaxResolution::P1080);
        assert_eq!(improvement(&above, &sd, &prefs), Improvement::Upgrade);
        assert_eq!(
            improvement(&above, &dolby_vision, &prefs),
            Improvement::None
        );
    }

    /// Rules 19 and 22: a copy ruled out by its name is taken for one only once its file was read.
    /// Until then it asks for no visit.
    #[test]
    fn a_copy_not_read_yet_is_not_ruled_out_yet() {
        let mut prefs = with(all_allowed());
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

    /// Rule 15 and ruling 12: the size of the image counts like a name's resolution, "Never"
    /// included. A height a name gives has the kind of the resolution below it (ruling 164).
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
        assert!(is_ruled_out(&above, &prefs()) && !may_be_taken(&above, &prefs()));
        assert!(!is_ruled_out(&within, &prefs()) && may_be_taken(&within, &prefs()));
        for (height, highest, never) in [
            (1072, MaxResolution::P1080, false),
            (1080, MaxResolution::P1080, false),
            (1088, MaxResolution::P1080, false),
            (1200, MaxResolution::P1080, false),
            (1200, MaxResolution::P720, true),
            (1440, MaxResolution::P1080, true),
            (4320, MaxResolution::P1080, true),
            (4320, MaxResolution::P2160, false),
        ] {
            let mut prefs = prefs();
            prefs.points.turn_limit(highest);
            let ruled_out = is_ruled_out(&q(height, 3_000), &prefs);
            assert_eq!(ruled_out, never, "{height} and {highest:?}");
        }
        assert_eq!(improvement(&above, &remux, &prefs()), Improvement::Upgrade);
        assert_eq!(improvement(&remux, &above, &prefs()), Improvement::None);
        assert_eq!(improvement(&within, &remux, &prefs()), Improvement::Upgrade);
        assert_eq!(
            rank(Some(&within), &prefs()),
            rank(Some(&q(720, 3_000)), &prefs())
        );
        // Off "Never" the image's 2160p sets the bar, and on it the 720p copy does.
        let copies = [(Some(within), 0), (Some(above), 1)];
        assert_eq!(bar(&with(all_allowed()), copies.clone()).unwrap().1, 1);
        assert_eq!(bar(&prefs(), copies).unwrap().1, 0);
    }

    /// Ruling 43 of the points plan: a copy sets no bar where it ranks above the best checked copy
    /// and could not take the slot from it. A copy of more points for its resolution, one beside no
    /// checked copy, a lesser one, one still to be read and one of a resolution on "Never" are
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
                "one of a resolution on Never",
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
            // One of a resolution on "Never", as 1440p and 2160p are here, only beside no other
            // (rules 22 and 26).
            (vec![known(720), Some(q(2160, 8_000))], Some(0)),
            (vec![None, Some(q(1080, 0)), Some(q(2160, 8_000))], Some(1)),
            (vec![None, Some(q(2160, 8_000))], Some(0)),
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

    /// Whether a pack that serves an episode at `served` gives it up for `single`.
    fn may_split(single: &QualitySummary, served: &QualitySummary, prefs: &QualityPrefs) -> bool {
        improvement(served, single, prefs) == Improvement::Upgrade
    }

    /// Rule 23: into a pack for a loss of less than the step, and out of one for the whole step.
    #[test]
    fn an_episode_joins_a_pack_for_less_than_the_step_and_leaves_it_for_the_step() {
        let prefs = with(all_allowed());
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
    fn a_pack_takes_no_unread_episode_and_any_of_a_resolution_on_never() {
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
        // A copy of a resolution on "Never" goes into any pack, and off it where the pack has the
        // points.
        assert!(may_gather(&step_more, &q(2160, 3_000), &prefs()));
        let mut lower_first = with(all_allowed());
        assert!(!may_gather(&step_more, &q(2160, 3_000), &lower_first));
        lower_first.points.p1080 = kind(3_000);
        assert!(may_gather(&web, &q(2160, 3_000), &lower_first));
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
