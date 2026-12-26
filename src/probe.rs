use crate::config::{AudioReq, SubReq};
use crate::points::{Codec, Picture, Resolution, Sound};
use serde::{Deserialize, Serialize};
use tracing::debug;

mod bits;
mod dd_plus;
mod hevc;

use bits::Bits;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TrackKind {
    Audio,
    Subtitle,
    Video,
    #[default]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Track {
    pub kind: TrackKind,
    pub language: Option<String>,
    /// An MKV track with no language element, which the format says is English. [`verify`] takes it
    /// as stated; `languages::judge` does not, since many files leave the element out whatever the
    /// language is.
    #[serde(default)]
    pub assumed: bool,
    /// The format of a sound track, as far as the container says it, which is seldom that it is
    /// DTS:X, DTS-HD MA or TrueHD with Atmos (rule 37 of the points design). Of the DD+ in an MKV
    /// the sound itself says whether it is Atmos. `None` where nothing is said, for any other track,
    /// and in a reading made before DMM read it (`languages::Reading::sound_read`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Sound>,
    /// How many channels a sound track has, the one for low sounds counted, and `None` as `format`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u32>,
    /// The container says that the DTS of a sound track is neither DTS-HD MA nor DTS:X, but HRA or
    /// Express, so a name that says one of the two does not speak of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plain_dts: bool,
    /// The sound of a DD+ track itself says that it is not Atmos, so a name that says Atmos does not
    /// speak of it. `false` where that was not read (`languages::Reading::streams_read`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plain_dd_plus: bool,
    /// A sound track that an MKV says is a commentary, by its flag or its name. It is no sound of
    /// the film ([`Self::is_sound`]). Never set on every sound track of a file, nor on a subtitle
    /// track. A reading from before DMM read it leaves it out (`languages::Reading::commentary_read`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub commentary: bool,
}

impl Track {
    /// Whether this is a sound track to watch the film by, and so one that its languages, its
    /// points and "Never" go by. A commentary is not.
    pub fn is_sound(&self) -> bool {
        self.kind == TrackKind::Audio && !self.commentary
    }

    /// Whether `other` is a track of the same kind in the same language, whatever the format and
    /// the channels of either. A commentary and a sound of the film are two kinds.
    pub fn same_language(&self, other: &Track) -> bool {
        self.kind == other.kind
            && self.commentary == other.commentary
            && self.language == other.language
            && self.assumed == other.assumed
    }
}

/// What the container says of the picture; each `None` where it says nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Video {
    pub codec: Option<Codec>,
    pub picture: Option<Picture>,
    /// `picture` is SDR because neither the container nor the stream says that it is another, as a
    /// player takes it. A name that says Dolby Vision or HLG still counts, which a file may hold
    /// without saying it where DMM reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unstated: bool,
    /// The size of the image in pixels, 0 by 0 when it is not known.
    pub width: u32,
    pub height: u32,
}

impl Video {
    /// This, with the picture the HEVC stream described by `config` states, where the container
    /// states none. It stays as it is when the stream is of another codec or cannot be read.
    fn or_by_its_stream(self, config: Option<&[u8]>) -> Video {
        let config = config.filter(|_| self.codec == Some(Codec::Hevc) && self.picture.is_none());
        match config.and_then(hevc::transfer) {
            // The two of BT.2020 without HDR are also what a stream in HLG gives to old players.
            Some(hevc::Transfer::Of(14 | 15) | hevc::Transfer::NotStated) => Video {
                picture: Some(Picture::Sdr),
                unstated: true,
                ..self
            },
            Some(hevc::Transfer::Of(transfer)) => Video {
                picture: picture_of(Some(transfer), None),
                ..self
            },
            None => self,
        }
    }

    /// The resolution the size of the image stands for: the higher of what its width and its height
    /// stand for, since a wide film is stored without its black bars (1920 by 802 is 1080p). A little
    /// less than the full height is enough, as some have bars on all four sides taken off.
    ///
    /// An image wider or higher than any film is one in 3D, with a picture for each eye side by side
    /// or one over the other, and has the resolution of one of them. One too small to watch is a
    /// broken size, which says nothing.
    pub fn resolution(&self) -> Option<Resolution> {
        let (width, height) = match (self.width, self.height) {
            (width, height) if width.max(height) < 64 => return None,
            (width, height) if height > 0 && width / height >= 3 => (width / 2, height),
            (width, height) if width > 0 && height > width => (width, height / 2),
            size => size,
        };
        let by_width = match width {
            3_000.. => Resolution::P2160,
            2_300.. => Resolution::P1440,
            1_700.. => Resolution::P1080,
            1_100.. => Resolution::P720,
            900.. => Resolution::P576,
            _ => Resolution::P480,
        };
        let by_height = match height {
            1_944.. => Resolution::P2160,
            1_296.. => Resolution::P1440,
            972.. => Resolution::P1080,
            648.. => Resolution::P720,
            520.. => Resolution::P576,
            _ => Resolution::P480,
        };
        // The higher resolution sorts first.
        Some(by_width.min(by_height))
    }

    fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// The video of a file with these video tracks, each `None` when it is a still image such as a
    /// cover: the one with the most pixels, the first of several. Nothing is said when one of them
    /// is broken, since it may be the one.
    fn of_tracks(tracks: Vec<Result<Option<Video>, ProbeError>>) -> Video {
        let tracks: Result<Vec<Option<Video>>, ProbeError> = tracks.into_iter().collect();
        tracks
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .reduce(|most, video| {
                if video.pixels() > most.pixels() {
                    video
                } else {
                    most
                }
            })
            .unwrap_or_default()
    }
}

/// The picture a track says it has, by the transfer characteristics of its colour (ISO/IEC 23091-2)
/// and the compatibility id of its Dolby Vision record ([`dolby_vision_compatibility`]).
fn picture_of(transfer: Option<u64>, dolby_vision: Option<u8>) -> Option<Picture> {
    match (dolby_vision, transfer) {
        (Some(0), _) => Some(Picture::DolbyVisionOnly),
        (Some(_), _) => Some(Picture::DolbyVisionWithHdr10),
        (None, Some(16)) => Some(Picture::Hdr10),
        (None, Some(18)) => Some(Picture::Hlg),
        (None, Some(1 | 4..=8 | 11 | 13..=15)) => Some(Picture::Sdr),
        (None, _) => None,
    }
}

/// The `dv_bl_signal_compatibility_id` of a Dolby Vision configuration record: which picture a
/// player without Dolby Vision can show, 0 for none.
fn dolby_vision_compatibility(record: &[u8]) -> Result<u8, ProbeError> {
    record.get(4).map(|b| b >> 4).ok_or(ProbeError::Corrupt)
}

/// What was read from one file.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Probed {
    pub tracks: Vec<Track>,
    pub video: Video,
}

/// Tracks from a container that says nothing of its picture.
#[cfg(test)]
impl From<Vec<Track>> for Probed {
    fn from(tracks: Vec<Track>) -> Self {
        Probed {
            tracks,
            video: Video::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    Mkv,
    Mp4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    Pass,
    FailAudio,
    FailSubtitle,
    Inconclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeError {
    /// Fetch failed (network / non-success HTTP) — retry/defer, never a verdict.
    Transient,
    /// The CDN could not be reached, or its answer is about the account (a 401 or a 402). A fetch
    /// and the reading job take it as `Transient`; the upgrade pass holds it against no release.
    NotReached,
    /// The CDN is throttling (429). A fetch defers on it as on `Transient`; the reading job ends
    /// its run.
    Busy,
    /// The CDN refuses the address (403, 404 or 410), so it may be stale. A fetch defers on it as
    /// on `Transient`; the reading job then has the address forgotten.
    Refused,
    /// Recognised container, definitively broken structure → treat as a bad release.
    Corrupt,
    /// Container we don't parse (AVI/TS/…) → accept-with-warning.
    Unsupported,
    /// Parsed OK but no track info located in the fetched bytes → accept-with-warning.
    TracksNotFound,
}

/// The resolved language requirement (from `QualityPrefs` + the title's TMDB original and spoken
/// languages).
#[derive(Debug, Clone)]
pub struct LangReq {
    pub audio: AudioReq,
    pub subtitle: SubReq,
    pub original_language: Option<String>,
    /// The title's TMDB spoken languages (empty when unknown / never fetched).
    pub spoken_languages: Vec<String>,
}

/// ISO 639-2/T (terminological) → /B (bibliographic) for the 20 languages whose B and T codes
/// differ. The rest of the pipeline (`ISO_639_1`, TMDB `original_language`) speaks /B; muxers like
/// ffmpeg emit /T (e.g. `deu`/`fra`/`zho`/`nld`), so without this a correct German/French/… release
/// is wrongly blacklisted by the probe. B==T codes (jpn, rus, spa, …) need no entry.
const ISO_639_2_T_TO_B: &[(&str, &str)] = &[
    ("sqi", "alb"),
    ("hye", "arm"),
    ("eus", "baq"),
    ("mya", "bur"),
    ("zho", "chi"),
    ("ces", "cze"),
    ("nld", "dut"),
    ("fra", "fre"),
    ("kat", "geo"),
    ("deu", "ger"),
    ("ell", "gre"),
    ("isl", "ice"),
    ("mkd", "mac"),
    ("mri", "mao"),
    ("msa", "may"),
    ("fas", "per"),
    ("ron", "rum"),
    ("slk", "slo"),
    ("bod", "tib"),
    ("cym", "wel"),
];

/// The complete ISO 639-1 → 639-2/B table. For the 20 languages whose /B and /T differ, this uses
/// the /B form (the /T 3-letter form is folded to /B by `ISO_639_2_T_TO_B`), so all three
/// representations of a language compare equal.
const ISO_639_1: &[(&str, &str)] = &[
    ("aa", "aar"),
    ("ab", "abk"),
    ("ae", "ave"),
    ("af", "afr"),
    ("ak", "aka"),
    ("am", "amh"),
    ("an", "arg"),
    ("ar", "ara"),
    ("as", "asm"),
    ("av", "ava"),
    ("ay", "aym"),
    ("az", "aze"),
    ("ba", "bak"),
    ("be", "bel"),
    ("bg", "bul"),
    ("bh", "bih"),
    ("bi", "bis"),
    ("bm", "bam"),
    ("bn", "ben"),
    ("bo", "tib"),
    ("br", "bre"),
    ("bs", "bos"),
    ("ca", "cat"),
    ("ce", "che"),
    ("ch", "cha"),
    ("co", "cos"),
    ("cr", "cre"),
    ("cs", "cze"),
    ("cu", "chu"),
    ("cv", "chv"),
    ("cy", "wel"),
    ("da", "dan"),
    ("de", "ger"),
    ("dv", "div"),
    ("dz", "dzo"),
    ("ee", "ewe"),
    ("el", "gre"),
    ("en", "eng"),
    ("eo", "epo"),
    ("es", "spa"),
    ("et", "est"),
    ("eu", "baq"),
    ("fa", "per"),
    ("ff", "ful"),
    ("fi", "fin"),
    ("fj", "fij"),
    ("fo", "fao"),
    ("fr", "fre"),
    ("fy", "fry"),
    ("ga", "gle"),
    ("gd", "gla"),
    ("gl", "glg"),
    ("gn", "grn"),
    ("gu", "guj"),
    ("gv", "glv"),
    ("ha", "hau"),
    ("he", "heb"),
    ("hi", "hin"),
    ("ho", "hmo"),
    ("hr", "hrv"),
    ("ht", "hat"),
    ("hu", "hun"),
    ("hy", "arm"),
    ("hz", "her"),
    ("ia", "ina"),
    ("id", "ind"),
    ("ie", "ile"),
    ("ig", "ibo"),
    ("ii", "iii"),
    ("ik", "ipk"),
    ("io", "ido"),
    ("is", "ice"),
    ("it", "ita"),
    ("iu", "iku"),
    ("ja", "jpn"),
    ("jv", "jav"),
    ("ka", "geo"),
    ("kg", "kon"),
    ("ki", "kik"),
    ("kj", "kua"),
    ("kk", "kaz"),
    ("kl", "kal"),
    ("km", "khm"),
    ("kn", "kan"),
    ("ko", "kor"),
    ("kr", "kau"),
    ("ks", "kas"),
    ("ku", "kur"),
    ("kv", "kom"),
    ("kw", "cor"),
    ("ky", "kir"),
    ("la", "lat"),
    ("lb", "ltz"),
    ("lg", "lug"),
    ("li", "lim"),
    ("ln", "lin"),
    ("lo", "lao"),
    ("lt", "lit"),
    ("lu", "lub"),
    ("lv", "lav"),
    ("mg", "mlg"),
    ("mh", "mah"),
    ("mi", "mao"),
    ("mk", "mac"),
    ("ml", "mal"),
    ("mn", "mon"),
    ("mr", "mar"),
    ("ms", "may"),
    ("mt", "mlt"),
    ("my", "bur"),
    ("na", "nau"),
    ("nb", "nob"),
    ("nd", "nde"),
    ("ne", "nep"),
    ("ng", "ndo"),
    ("nl", "dut"),
    ("nn", "nno"),
    ("no", "nor"),
    ("nr", "nbl"),
    ("nv", "nav"),
    ("ny", "nya"),
    ("oc", "oci"),
    ("oj", "oji"),
    ("om", "orm"),
    ("or", "ori"),
    ("os", "oss"),
    ("pa", "pan"),
    ("pi", "pli"),
    ("pl", "pol"),
    ("ps", "pus"),
    ("pt", "por"),
    ("qu", "que"),
    ("rm", "roh"),
    ("rn", "run"),
    ("ro", "rum"),
    ("ru", "rus"),
    ("rw", "kin"),
    ("sa", "san"),
    ("sc", "srd"),
    ("sd", "snd"),
    ("se", "sme"),
    ("sg", "sag"),
    ("si", "sin"),
    ("sk", "slo"),
    ("sl", "slv"),
    ("sm", "smo"),
    ("sn", "sna"),
    ("so", "som"),
    ("sq", "alb"),
    ("sr", "srp"),
    ("ss", "ssw"),
    ("st", "sot"),
    ("su", "sun"),
    ("sv", "swe"),
    ("sw", "swa"),
    ("ta", "tam"),
    ("te", "tel"),
    ("tg", "tgk"),
    ("th", "tha"),
    ("ti", "tir"),
    ("tk", "tuk"),
    ("tl", "tgl"),
    ("tn", "tsn"),
    ("to", "ton"),
    ("tr", "tur"),
    ("ts", "tso"),
    ("tt", "tat"),
    ("tw", "twi"),
    ("ty", "tah"),
    ("ug", "uig"),
    ("uk", "ukr"),
    ("ur", "urd"),
    ("uz", "uzb"),
    ("ve", "ven"),
    ("vi", "vie"),
    ("vo", "vol"),
    ("wa", "wln"),
    ("wo", "wol"),
    ("xh", "xho"),
    ("yi", "yid"),
    ("yo", "yor"),
    ("za", "zha"),
    ("zh", "chi"),
    ("zu", "zul"),
    // Not ISO 639-1, but used by TMDB's `original_language`/`spoken_languages`: Cantonese
    // (most Hong Kong films), "No Language" (a silent or dialogue-free title: ISO 639-2 "no
    // linguistic content") and the deprecated Serbo-Croatian (the ISO 639-3 macrolanguage;
    // see `MACROLANGUAGES`).
    ("cn", "yue"),
    ("xx", "zxx"),
    ("sh", "hbs"),
];

/// Normalise a language code to ISO 639-2/B (bibliographic). Maps the COMPLETE ISO 639-1 (2-letter)
/// set to /B (`ISO_639_1`) — TMDB's `original_language` is 2-letter and the default
/// `AudioReq::Original` compares it against a 3-letter track tag, so an incomplete map would
/// FailAudio-blacklist correctly-tagged foreign releases — and canonicalises the 20 ISO 639-2/T
/// (terminological) 3-letter codes to their /B equivalents (`ISO_639_2_T_TO_B`) so a /T-tagged
/// track unifies with a /B want. Also maps the non-ISO codes TMDB writes (`cn` Cantonese, `xx` No
/// Language) and the deprecated `sh` (Serbo-Croatian), which has no ISO 639-2 code. A 3-letter code
/// already in /B form, and any code neither table knows, passes through unchanged.
pub fn to_iso639_2(code: &str) -> String {
    let c = code.trim().to_ascii_lowercase();
    let table = if c.len() == 3 {
        ISO_639_2_T_TO_B
    } else {
        ISO_639_1
    };
    match table.iter().find(|(from, _)| *from == c) {
        Some((_, to)) => (*to).to_string(),
        None => c, // already /B, or an unknown code
    }
}

/// Macrolanguages whose tracks may carry a member language's code instead (all as `to_iso639_2`
/// returns them). A Chinese track is tagged `chi`/`zho` or, more precisely, Cantonese `yue` or
/// Mandarin `cmn`; a Serbo-Croatian one `hrv`/`srp`/`bos`/`cnr`; a Norwegian one `nob`/`nno`.
const MACROLANGUAGES: &[(&str, &[&str])] = &[
    ("chi", &["yue", "cmn"]),
    ("hbs", &["hrv", "srp", "bos", "cnr"]),
    ("nor", &["nob", "nno"]),
];

/// Whether `code` (any case, surrounding whitespace ignored) is a language code the probe knows: a
/// 2-letter code in `ISO_639_1` (every ISO 639-1 code, plus TMDB's `cn`/`xx`/`sh`), or a 3-letter
/// code that table maps to, a /T form, a macrolanguage or one of its members (`MACROLANGUAGES`),
/// `mul` (multiple languages) or `und` (undetermined). The 2-letter set is complete, so `false` for
/// one means it is no language. Rare ISO 639-2 codes with no 2-letter form (`haw`, Hawaiian) aren't
/// listed, so for a 3-letter code `false` means only that it is not one of these. `config` uses it
/// to vet `AUDIO_LANGUAGE` / `SUBTITLE_LANGUAGE`, and `languages::judge` to tell a sound track in
/// another language from one whose tag it cannot read.
pub fn is_known_language_code(code: &str) -> bool {
    let c = code.trim().to_ascii_lowercase();
    match c.len() {
        2 => ISO_639_1.iter().any(|(two, _)| *two == c),
        3 => {
            ISO_639_1.iter().any(|(_, b)| *b == c)
                || ISO_639_2_T_TO_B.iter().any(|(t, _)| *t == c)
                || MACROLANGUAGES
                    .iter()
                    .any(|(m, members)| *m == c || members.contains(&c.as_str()))
                || ["mul", "und"].contains(&c.as_str())
        }
        _ => false,
    }
}

/// Whether two language codes name the same language, in any of the forms `to_iso639_2` unifies.
/// A macrolanguage also matches each of its members (a `yue` track satisfies a `zh` want, a
/// `chi`-tagged track a Cantonese one), but two members never match each other: Cantonese is not
/// Mandarin, and Serbian is not Croatian. `pub` so `release::wrong_audio_language` compares exactly
/// as the probe does.
pub fn lang_eq(a: &str, b: &str) -> bool {
    let (a, b) = (to_iso639_2(a), to_iso639_2(b));
    let member_of = |umbrella: &str, member: &str| {
        MACROLANGUAGES
            .iter()
            .any(|(m, members)| *m == umbrella && members.contains(&member))
    };
    a == b || member_of(&a, &b) || member_of(&b, &a)
}

/// Whether `code` names no spoken language: ISO 639-2 `zxx` ("no linguistic content"), which TMDB
/// writes `xx` ("No Language") for a silent or dialogue-free title. Wanting it puts no constraint
/// on the audio, since such a title has no wrong audio language (its music track may be tagged
/// anything, and an MKV track with no Language element reads as `eng`).
pub fn is_no_language(code: &str) -> bool {
    to_iso639_2(code) == "zxx"
}

enum LangCheck {
    Pass,
    Fail,
    Inconclusive,
}

/// Does the requirement "any of the languages in `wants`" hold for `tracks`, those of one kind?
/// - `Pass`: a track is tagged with one of `wants`.
/// - `Inconclusive`: a track carries no determinable language (it *could* be wanted);
///   we only have positive evidence when a language is actually tagged, so don't reject.
/// - `Fail`: every track is tagged with a language outside `wants`, or there are none —
///   i.e. every wanted language is positively absent.
fn check_lang<'a>(tracks: impl Iterator<Item = &'a Track>, wants: &[String]) -> LangCheck {
    let mut has_untagged = false;
    for t in tracks {
        match &t.language {
            Some(l) if wants.iter().any(|w| lang_eq(l, w)) => return LangCheck::Pass,
            Some(_) => {}
            None => has_untagged = true,
        }
    }
    if has_untagged {
        LangCheck::Inconclusive
    } else {
        LangCheck::Fail
    }
}

/// The sound languages `req` takes: an explicit one, an explicit set, or, for the default
/// `Original`, the title's TMDB original language plus its spoken languages (the same set
/// `QualityPrefs::with_resolved_audio` ranks with). `None` when it asks for none: nothing is known,
/// or a language it takes is no language (TMDB `xx`: a dialogue-free title has no wrong audio
/// language).
pub(crate) fn wanted_sound(req: &LangReq) -> Option<Vec<String>> {
    let wanted = match &req.audio {
        AudioReq::Lang(l) => vec![l.clone()],
        AudioReq::AnyOf(v) => v.clone(),
        AudioReq::Original => crate::config::original_audio_languages(
            req.original_language.as_deref(),
            &req.spoken_languages,
        ),
    };
    (!wanted.is_empty() && !wanted.iter().any(|w| is_no_language(w))).then_some(wanted)
}

/// Verify parsed tracks against the requirement. Reject only on *positive* evidence of a
/// violation (a track tagged with a non-matching language, or the required track positively
/// absent). Untagged tracks (no language metadata) are inconclusive — not a failure — so a
/// correct-but-untagged release isn't wrongly rejected. This deliberately also accepts a
/// non-matching *tagged* track when an untagged track is present alongside it (the untagged one
/// could be the wanted language). A commentary is no sound to pass or fail by
/// ([`Track::is_sound`]). Note: MKV tracks that OMIT both the Language and LanguageBCP47
/// elements are pre-resolved to `eng` by the parser (Matroska's spec default); an MKV track tagged
/// `und`/empty (undetermined) or an MP4 untagged track resolves to `language: None` and reaches the
/// inconclusive branch.
pub fn verify(tracks: &[Track], req: &LangReq) -> Verify {
    if tracks.is_empty() {
        return Verify::Inconclusive;
    }
    if let Some(want_audio) = wanted_sound(req) {
        let sounds = tracks.iter().filter(|t| t.is_sound());
        if let LangCheck::Fail = check_lang(sounds, &want_audio) {
            return Verify::FailAudio;
        }
    }
    if let SubReq::Lang(want) = &req.subtitle {
        let subtitles = tracks.iter().filter(|t| t.kind == TrackKind::Subtitle);
        if let LangCheck::Fail = check_lang(subtitles, std::slice::from_ref(want)) {
            return Verify::FailSubtitle;
        }
    }
    Verify::Pass
}

/// Detect container by magic bytes. Returns `None` for anything we don't parse.
pub fn detect_container(buf: &[u8]) -> Option<ContainerKind> {
    if buf.len() >= 4 && buf[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some(ContainerKind::Mkv);
    }
    if buf.len() >= 8 && &buf[4..8] == b"ftyp" {
        return Some(ContainerKind::Mp4);
    }
    None
}

/// Classify an element/box whose declared extent runs past a boundary. If it runs past the
/// *fetched buffer* we simply under-fetched (a truncated ranged read under load) → `Transient`
/// (defer + retry), never a verdict. If it stays within the fetched bytes but violates a parent
/// boundary, the structure is genuinely broken → `Corrupt`.
fn overrun_error(declared_end: usize, buf_len: usize) -> ProbeError {
    if declared_end > buf_len {
        ProbeError::Transient
    } else {
        ProbeError::Corrupt
    }
}

// --- MKV (EBML) parser ---

/// Read an EBML element id (1..=4 bytes, marker bits retained). Advances `pos`.
///
/// Distinguishes a STRUCTURAL fault (an id wider than 4 bytes) → `Corrupt`, from an under-fetched
/// read where the id is split across the fetched-buffer boundary → `Transient` (defer + retry). The
/// previous `Option` return folded both into `None`, so a truncated header was wrongly blacklisted as
/// Corrupt — the same incomplete buffer was classified `Transient` (correct) or `Corrupt` (wrong)
/// depending only on whether the cut landed in a payload or a header. (See `overrun_error`.)
fn read_ebml_id(buf: &[u8], pos: &mut usize) -> Result<u32, ProbeError> {
    let first = *buf.get(*pos).ok_or(ProbeError::Transient)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return Err(ProbeError::Corrupt); // an id wider than 4 bytes is structurally invalid
    }
    if *pos + len > buf.len() {
        return Err(ProbeError::Transient); // the id is split by the under-fetched boundary
    }
    let mut id: u32 = 0;
    for i in 0..len {
        id = (id << 8) | buf[*pos + i] as u32;
    }
    *pos += len;
    Ok(id)
}

/// Read an EBML data size vint (marker stripped). All-ones → `u64::MAX` (unknown size). Like
/// `read_ebml_id`, a leading-zero byte or a >8-byte length is structural (`Corrupt`), while a vint
/// split across the fetched boundary is an under-fetch (`Transient`).
fn read_ebml_size(buf: &[u8], pos: &mut usize) -> Result<u64, ProbeError> {
    let first = *buf.get(*pos).ok_or(ProbeError::Transient)?;
    if first == 0 {
        return Err(ProbeError::Corrupt); // a leading 0 byte = invalid vint length octet
    }
    let len = first.leading_zeros() as usize + 1;
    // `first != 0` (rejected above), so `leading_zeros()` ∈ 0..=7 and `len` ∈ 1..=8. An 8-byte size
    // vint is the EBML maximum, so — unlike `read_ebml_id`'s reachable 4-byte id cap — there is no
    // over-length case to reject here; the invariant is asserted rather than checked at runtime.
    debug_assert!(
        len <= 8,
        "a non-zero octet yields a 1..=8 byte EBML size vint"
    );
    if *pos + len > buf.len() {
        return Err(ProbeError::Transient); // the size vint is split by the under-fetched boundary
    }
    let mut val: u64 = (first as u64) & (0xFF >> len);
    let mut all_ones = val == (0xFFu64 >> len);
    for i in 1..len {
        let b = buf[*pos + i];
        val = (val << 8) | b as u64;
        all_ones = all_ones && b == 0xFF;
    }
    *pos += len;
    if all_ones {
        Ok(u64::MAX)
    } else {
        Ok(val)
    }
}

/// `base + size` as a `usize`, or `None` on overflow. `usize::try_from` first so a declared `size`
/// (a `u64` read from untrusted bytes) larger than `usize::MAX` can't truncate on a 32-bit target
/// and silently wrap past the overrun guard (the deployment targets are 64-bit, where `try_from` is
/// always Ok, so this is hardening, not a behaviour change).
fn ebml_end(base: usize, size: u64) -> Option<usize> {
    usize::try_from(size).ok().and_then(|s| base.checked_add(s))
}

/// Parse an MKV's tracks and its video. `Corrupt` on a structurally-broken header, `TracksNotFound`
/// if no `Tracks` element is present in the buffer. Whatever is wrong inside the description of the
/// video costs only the video, and inside that of a sound only its format and its channels. Whether
/// a DD+ track is Atmos is read from the first of its sound, when `buf` goes that far.
pub fn parse_mkv_tracks(buf: &[u8]) -> Result<Probed, ProbeError> {
    if detect_container(buf) != Some(ContainerKind::Mkv) {
        return Err(ProbeError::Corrupt);
    }
    // The Segment is normally capped (it declares the size of the whole file): that is expected,
    // and its children are scanned within the buffer.
    let segment = find_ebml_child(buf, 0, buf.len(), 0x18538067)?;
    let (seg_start, seg_end, _) = match segment {
        Some(r) => r,
        None => return Err(ProbeError::TracksNotFound),
    };
    let tracks = find_ebml_child(buf, seg_start, seg_end, 0x1654AE6B)?;
    let (t_start, t_end, tracks_capped) = match tracks {
        Some(r) => r,
        None => return Err(ProbeError::TracksNotFound),
    };
    // A Tracks element that runs past the fetched buffer is incomplete even when the cut lands
    // exactly on a TrackEntry boundary (the scan below would then end cleanly): the entries after
    // the cut — possibly the wanted-language track — are missing, so a partial list could reject a
    // correct release. Defer instead; `probe_tracks` then fetches Tracks' declared extent
    // (`front_mkv_tracks_extent` reports it).
    if tracks_capped {
        return Err(ProbeError::Transient);
    }
    let mut tracks = Vec::new();
    let mut videos = Vec::new();
    // The place in `tracks` of each DD+ track, and what finds its sound.
    let (mut dd_plus, mut wanted) = (Vec::new(), Vec::new());
    let mut pos = t_start;
    while pos < t_end {
        let id = read_ebml_id(buf, &mut pos)?;
        let size = read_ebml_size(buf, &mut pos)?;
        let end = if size == u64::MAX {
            t_end
        } else {
            ebml_end(pos, size).ok_or(ProbeError::Corrupt)?
        };
        if end > buf.len() || end > t_end {
            return Err(overrun_error(end, buf.len()));
        }
        if id == 0xAE {
            let track = parse_mkv_track_entry(buf, pos, end)?;
            if track.kind == TrackKind::Video {
                videos.push(mkv_video(&buf[pos..end]));
            }
            if track.format == Some(Sound::DdPlus) && wanted.len() < dd_plus::MOST_TRACKS {
                if let Some(track) = dd_plus_to_look_for(&buf[pos..end]) {
                    dd_plus.push(tracks.len());
                    wanted.push(track);
                }
            }
            tracks.push(track);
        }
        pos = end;
    }
    let answers = dd_plus::is_atmos(buf, seg_start, &wanted);
    for (at, is_atmos) in dd_plus.into_iter().zip(answers) {
        match is_atmos {
            Some(true) => tracks[at].format = Some(Sound::DdPlusAtmos),
            Some(false) => tracks[at].plain_dd_plus = true,
            None => {}
        }
    }
    // A film is watched by one of its sound tracks, so they are not all commentaries.
    if !tracks.iter().any(Track::is_sound) {
        tracks.iter_mut().for_each(|track| track.commentary = false);
    }
    Ok(Probed {
        tracks,
        video: Video::of_tracks(videos),
    })
}

/// The `CodecID`s of still images, which an MKV holds as covers in a video track.
const MKV_STILL_IMAGES: [&str; 6] = ["V_MJPEG", "V_PNG", "V_GIF", "V_BMP", "V_WEBP", "V_TIFF"];

/// What the video TrackEntry with the payload `entry` says of its picture, or `None` when it holds
/// a still image. An error when any part of that is broken.
fn mkv_video(entry: &[u8]) -> Result<Option<Video>, ProbeError> {
    let mut video = Video::default();
    let (mut transfer, mut dolby_vision, mut config) = (None, None, None);
    for element in ebml_children(entry) {
        match element? {
            (0x86, id) => {
                let id = ebml_string(id).unwrap_or_default();
                if MKV_STILL_IMAGES.contains(&id) {
                    return Ok(None);
                }
                video.codec = match id {
                    "" => None,
                    "V_MPEGH/ISO/HEVC" => Some(Codec::Hevc),
                    "V_AV1" => Some(Codec::Av1),
                    "V_MPEG4/ISO/AVC" => Some(Codec::H264),
                    _ => Some(Codec::Another),
                };
            }
            (0x63A2, value) => config = Some(value),
            (0xE0, image) => {
                for element in ebml_children(image) {
                    match element? {
                        (0xB0, width) => video.width = ebml_pixels(width)?,
                        (0xBA, height) => video.height = ebml_pixels(height)?,
                        (0x55B0, colour) => {
                            for element in ebml_children(colour) {
                                if let (0x55BA, value) = element? {
                                    transfer = Some(ebml_uint(value)?);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            (0x41E4, mapping) => {
                let (mut kind, mut extra) = (None, None);
                for element in ebml_children(mapping) {
                    match element? {
                        (0x41E7, value) => kind = Some(ebml_uint(value)?),
                        (0x41ED, value) => extra = Some(value),
                        _ => {}
                    }
                }
                // The types are the four letters of the MP4 box that holds the same record.
                let dolby = [*b"dvcC", *b"dvvC"].map(|t| u64::from(u32::from_be_bytes(t)));
                if let (Some(kind), Some(record)) = (kind, extra) {
                    if dolby.contains(&kind) {
                        dolby_vision = Some(dolby_vision_compatibility(record)?);
                    }
                }
            }
            _ => {}
        }
    }
    video.picture = picture_of(transfer, dolby_vision);
    Ok(Some(video.or_by_its_stream(config)))
}

/// What a container says of the sound of one track; each `None` where it says nothing.
#[derive(Clone, Copy, Default)]
struct TrackSound {
    format: Option<Sound>,
    channels: Option<u32>,
    /// [`Track::plain_dts`].
    plain_dts: bool,
}

/// What the sound TrackEntry with the payload `entry` says of its sound. An error when any part of
/// that is broken.
fn mkv_sound(entry: &[u8]) -> Result<TrackSound, ProbeError> {
    let mut sound = TrackSound::default();
    for element in ebml_children(entry) {
        match element? {
            (0x86, id) => {
                let id = ebml_string(id).unwrap_or_default();
                sound.format = mkv_sound_format(id);
                sound.plain_dts = id == "A_DTS/EXPRESS";
            }
            (0xE1, audio) => {
                // An `Audio` element that leaves its `Channels` out has one.
                sound.channels = Some(1);
                for element in ebml_children(audio) {
                    if let (0x9F, value) = element? {
                        let count = u32::try_from(ebml_uint(value)?);
                        sound.channels = Some(count.map_err(|_| ProbeError::Corrupt)?);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(sound)
}

/// What finds the sound of the DD+ track with the TrackEntry payload `entry` in the blocks of the
/// file. `None` when the entry is broken, has no number, or says that the frames are compressed or
/// encrypted, but for the start they all share being left out.
fn dd_plus_to_look_for(entry: &[u8]) -> Option<dd_plus::Wanted<'_>> {
    let mut number = None;
    let mut encodings: &[u8] = &[];
    for element in ebml_children(entry) {
        match element.ok()? {
            (0xD7, value) => number = Some(ebml_uint(value).ok()?),
            (0x6D80, value) => encodings = value,
            _ => {}
        }
    }
    let mut left_out: &[u8] = &[];
    for (nth, encoding) in ebml_children(encodings).enumerate() {
        let (0x6240, encoding) = encoding.ok()? else {
            return None;
        };
        let (mut algorithm, mut start): (u64, &[u8]) = (0, &[]);
        for element in ebml_children(encoding) {
            if let (0x5034, compression) = element.ok()? {
                for element in ebml_children(compression) {
                    match element.ok()? {
                        (0x4254, value) => algorithm = ebml_uint(value).ok()?,
                        (0x4255, value) => start = value,
                        _ => {}
                    }
                }
            }
        }
        // 3 is header stripping. An encrypted track has no compression, and so reads as 0.
        if nth > 0 || algorithm != 3 {
            return None;
        }
        left_out = start;
    }
    Some(dd_plus::Wanted {
        number: number?,
        left_out,
    })
}

/// The format the `CodecID` `id` of a sound track stands for. Two of them say that another field
/// names it, which is not read.
fn mkv_sound_format(id: &str) -> Option<Sound> {
    let (codec, variant) = id.split_once('/').unwrap_or((id, ""));
    match codec {
        "" | "A_MS" | "A_QUICKTIME" => None,
        "A_TRUEHD" => Some(Sound::TrueHd),
        "A_EAC3" => Some(Sound::DdPlus),
        "A_AC3" => Some(Sound::Dd),
        "A_DTS" if variant == "LOSSLESS" => Some(Sound::DtsHdMa),
        "A_DTS" => Some(Sound::Dts),
        "A_AAC" => Some(Sound::Aac),
        "A_FLAC" | "A_ALAC" | "A_PCM" | "A_MLP" | "A_TTA1" | "A_WAVPACK4" => Some(Sound::Lossless),
        _ => Some(Sound::Another),
    }
}

/// The child elements of an element with the payload `data`, each its id and its payload. One that
/// is cut, has no size or runs past `data` is an error, and the last item.
fn ebml_children(data: &[u8]) -> impl Iterator<Item = Result<(u32, &[u8]), ProbeError>> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let element = first_ebml_element(rest);
        rest = element.map_or(&[], |(_, _, rest)| rest);
        Some(element.map(|(id, payload, _)| (id, payload)))
    })
}

/// The id and the payload of the element `data` starts with, and the bytes after it.
fn first_ebml_element(data: &[u8]) -> Result<(u32, &[u8], &[u8]), ProbeError> {
    let mut pos = 0;
    let id = read_ebml_id(data, &mut pos)?;
    let size = read_ebml_size(data, &mut pos)?;
    let end = ebml_end(pos, size).ok_or(ProbeError::Corrupt)?;
    let payload = data.get(pos..end).ok_or(ProbeError::Corrupt)?;
    Ok((id, payload, &data[end..]))
}

/// The value of an EBML unsigned integer element, which is 0 to 8 bytes long.
fn ebml_uint(value: &[u8]) -> Result<u64, ProbeError> {
    if value.len() > 8 {
        return Err(ProbeError::Corrupt);
    }
    Ok(value.iter().fold(0, |sum, b| (sum << 8) | u64::from(*b)))
}

/// [`ebml_uint`] of a width or a height.
fn ebml_pixels(value: &[u8]) -> Result<u32, ProbeError> {
    u32::try_from(ebml_uint(value)?).map_err(|_| ProbeError::Corrupt)
}

/// Find the first child element with `target_id` between [start,end). Returns its payload range,
/// capped to the buffer, and whether it WAS capped: a known-size element whose declared payload end
/// lies past the fetched bytes. (An unknown-size element spans to the end of the search region and is
/// not reported as capped.)
fn find_ebml_child(
    buf: &[u8],
    start: usize,
    end: usize,
    target_id: u32,
) -> Result<Option<(usize, usize, bool)>, ProbeError> {
    let mut pos = start;
    while pos < end {
        let id = read_ebml_id(buf, &mut pos)?;
        let size = read_ebml_size(buf, &mut pos)?;
        let payload_start = pos;
        let payload_end = if size == u64::MAX {
            end // unknown/streaming size → spans to the end of the search region
        } else {
            ebml_end(payload_start, size).ok_or(ProbeError::Corrupt)?
        };
        if id == target_id {
            // A matched container legitimately extends past the fetched window — the top-level MKV
            // Segment declares the size of the WHOLE (multi-GB) file, far beyond our 4 MB front
            // read. That is NOT a truncated read: return it capped to what we have and let the
            // caller scan its children within the buffer. (Checking this before the overrun guard
            // below is the fix for the probe deferring on every large MKV.) The caller decides
            // whether a capped match is expected (the Segment) or incomplete (Tracks).
            let capped = size != u64::MAX && payload_end > buf.len();
            return Ok(Some((payload_start, payload_end.min(buf.len()), capped)));
        }
        // Not the target: reaching the next sibling means skipping this whole element. If it runs
        // past the fetched buffer we genuinely can't — a truncated read (defer) or a broken size.
        if payload_end > end {
            return Err(overrun_error(payload_end, buf.len()));
        }
        pos = payload_end;
    }
    Ok(None)
}

/// If the MKV front-window parse deferred (`Transient`) because a Segment child declares an extent
/// PAST the fetched buffer — a large `Attachments`/`Void`/cover-art block placed BEFORE `Tracks`, or
/// a `Tracks` element itself larger than the window — return that first overrunning child's declared
/// end (absolute offset). `probe_tracks` uses it to issue ONE larger targeted fetch instead of
/// re-fetching the same 4 MB front forever (which would blacklist a valid release after the verify
/// deadline). Mirrors `front_moov_extent` on the MP4 path. A Segment child whose HEADER (id or size
/// vint) the end of the buffer cuts gets an extent just past the buffer: with a full front read the
/// cut comes from the file's layout and would repeat on every re-probe, so it needs the recovery
/// read as much as a payload overrun does. `None` when there is no Segment (or the buffer ends
/// before the Segment's header), an unknown-size child spans to the end, or a child header is
/// structurally invalid.
fn front_mkv_tracks_extent(buf: &[u8]) -> Option<u64> {
    // Locate the Segment payload start without erroring (a header split at the boundary → None).
    let mut pos = 0usize;
    let seg_payload_start = loop {
        if pos >= buf.len() {
            return None;
        }
        let id = read_ebml_id(buf, &mut pos).ok()?;
        let size = read_ebml_size(buf, &mut pos).ok()?;
        let payload_start = pos;
        if id == 0x18538067 {
            break payload_start; // Segment: scan its children below
        }
        // A non-Segment top-level element (e.g. the EBML header). If it declares an unknown size or
        // overruns the buffer we can't even reach the Segment → let the transient path handle it.
        if size == u64::MAX {
            return None;
        }
        let end = ebml_end(payload_start, size)?;
        if end > buf.len() {
            return None;
        }
        pos = end;
    };
    // Scan the Segment's children for the FIRST whose declared end runs past the fetched buffer.
    let mut cpos = seg_payload_start;
    while cpos < buf.len() {
        let size = match read_ebml_id(buf, &mut cpos).and_then(|_| read_ebml_size(buf, &mut cpos)) {
            Ok(size) => size,
            // The header runs past the buffer: any extent past it (within the cap) gets the
            // recovery read, which covers this header and what follows it.
            Err(ProbeError::Transient) => return Some(buf.len() as u64 + 1),
            Err(_) => return None, // a structurally invalid id or size vint
        };
        let payload_start = cpos;
        if size == u64::MAX {
            return None; // unknown/streaming size → no fixed extent to fetch
        }
        let end = ebml_end(payload_start, size)?;
        if end > buf.len() {
            return Some(end as u64);
        }
        cpos = end;
    }
    None
}

/// An EBML String element's value, trimmed; `None` when it isn't UTF-8. RFC 8794 §13 lets a writer
/// terminate or pad a String with NUL octets (an in-place edit that shortens a value keeps the
/// element's size), and a reader ignores the first NUL and everything after it, so the bytes are cut
/// there BEFORE decoding (garbage after the terminator can't fail the UTF-8 check). Without the cut,
/// a NUL-padded `jpn\0` would read as a 4-character code that matches no wanted language.
fn ebml_string(bytes: &[u8]) -> Option<&str> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).ok().map(str::trim)
}

fn parse_mkv_track_entry(buf: &[u8], start: usize, end: usize) -> Result<Track, ProbeError> {
    let mut kind = TrackKind::Other;
    let mut language: Option<String> = None;
    // Whether a Language element was present at all — distinguishes a genuinely-absent element (which
    // Matroska's spec defaults to "eng") from a present-but-`und`/empty one (inconclusive, NOT eng).
    let mut saw_language = false;
    // The LanguageBCP47 element (Matroska v4): `None` when absent, `Some(None)` when `und`/empty.
    // When present, the legacy Language element MUST be ignored (RFC 9559), so a track written with
    // LanguageBCP47 alone (`ru`) is not read as the `eng` default.
    let mut bcp47: Option<Option<String>> = None;
    let (mut flagged, mut named) = (false, false);
    let mut pos = start;
    while pos < end {
        let id = read_ebml_id(buf, &mut pos)?;
        let size = read_ebml_size(buf, &mut pos)?;
        if size == u64::MAX {
            return Err(ProbeError::Corrupt);
        }
        let p_end = ebml_end(pos, size).ok_or(ProbeError::Corrupt)?;
        if p_end > end {
            return Err(overrun_error(p_end, buf.len()));
        }
        match id {
            0x83 => {
                // Read the TrackType byte only from THIS element's payload. A spec-violating
                // zero-size TrackType (p_end == pos) would otherwise read the *next* element's
                // first byte and mis-classify the track; guard so it stays `Other`.
                kind = if pos < p_end {
                    match buf.get(pos).copied() {
                        Some(2) => TrackKind::Audio,
                        Some(17) => TrackKind::Subtitle,
                        Some(1) => TrackKind::Video,
                        _ => TrackKind::Other,
                    }
                } else {
                    TrackKind::Other
                };
            }
            0x22B59C => {
                saw_language = true;
                language = ebml_string(&buf[pos..p_end])
                    .map(str::to_string)
                    // "und" (ISO-639 *undetermined*) and empty are INCONCLUSIVE, not a positive
                    // tag — treat them like an absent code (`None`) so `check_lang` doesn't count
                    // them as a wrong-language match (mirrors the MP4 `parse_mdhd_language` path).
                    // They are deliberately NOT defaulted to "eng" below — only a genuinely-absent
                    // element is (the Matroska spec default). Case-insensitive on `und` for exact
                    // parity with the always-lowercased MP4 path (Matroska mandates lowercase, so a
                    // stray "UND" is non-spec but must not slip through as a wrong-language tag).
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("und"));
            }
            0x22B59D => {
                // Only the primary subtag names the language (`pt-BR` → `pt`, `zh-Hant-HK` → `zh`);
                // `und` and empty are inconclusive, exactly as for the legacy element.
                bcp47 = Some(
                    ebml_string(&buf[pos..p_end])
                        .and_then(|s| s.split('-').next())
                        .map(str::to_ascii_lowercase)
                        .filter(|s| !s.is_empty() && s != "und"),
                );
            }
            0x55AF => flagged = ebml_uint(&buf[pos..p_end]) == Ok(1),
            0x536E => named = ebml_string(&buf[pos..p_end]).is_some_and(names_a_commentary),
            _ => {}
        }
        pos = p_end;
    }
    let assumed = bcp47.is_none() && !saw_language;
    let sound = match kind {
        TrackKind::Audio => mkv_sound(&buf[start..end]).unwrap_or_default(),
        _ => TrackSound::default(),
    };
    Ok(Track {
        kind,
        // LanguageBCP47 wins when present. Otherwise, Matroska spec: a track with NO Language
        // element is "eng". A present-but-`und`/empty element stays `None` (inconclusive), so it is
        // never miscounted as a wrong-language tag nor wrongly auto-passed as "eng".
        language: match bcp47 {
            Some(tag) => tag,
            None if saw_language => language,
            None => Some("eng".to_string()),
        },
        assumed,
        format: sound.format,
        channels: sound.channels,
        plain_dts: sound.plain_dts,
        plain_dd_plus: false,
        commentary: kind == TrackKind::Audio && (flagged || named),
    })
}

/// Whether the name of a sound track holds the word "commentary", in any case.
fn names_a_commentary(name: &str) -> bool {
    name.split(|c: char| !c.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("commentary"))
}

// --- MP4 (ISO-BMFF) parser ---

/// Read a box header at `pos`: returns (box_type, payload_start, box_end).
fn read_box_header(buf: &[u8], pos: usize) -> Result<([u8; 4], usize, usize), ProbeError> {
    if pos + 8 > buf.len() {
        // The 8-byte box header straddles the fetched-buffer boundary: an under-fetch (truncated
        // ranged read), not a broken structure or "no tracks" → defer + retry (Transient), matching
        // the 64-bit-largesize guard below and this file's truncation→Transient convention. All
        // current callers gate their loops on `pos + 8 <= len`, so this is defensive; if a future
        // caller drops that guard, a truncated read must NOT be mis-accepted as TracksNotFound.
        return Err(ProbeError::Transient);
    }
    let size32 = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
    let typ = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
    let (payload_start, box_end) = if size32 == 1 {
        if pos + 16 > buf.len() {
            // The 16-byte 64-bit-largesize header straddles the fetched-buffer boundary: that is
            // an under-fetch (truncated ranged read), not a broken structure — defer + retry
            // (Transient) rather than blacklisting the release as Corrupt.
            return Err(overrun_error(pos + 16, buf.len()));
        }
        let big = u64::from_be_bytes(buf[pos + 8..pos + 16].try_into().unwrap());
        // A crafted 64-bit largesize must not overflow usize (input is untrusted CDN bytes).
        let end = ebml_end(pos, big).ok_or(ProbeError::Corrupt)?;
        (pos + 16, end)
    } else if size32 == 0 {
        (pos + 8, buf.len())
    } else {
        let end = pos
            .checked_add(size32 as usize)
            .ok_or(ProbeError::Corrupt)?;
        (pos + 8, end)
    };
    if box_end < payload_start {
        return Err(ProbeError::Corrupt);
    }
    Ok((typ, payload_start, box_end))
}

/// Walk top-level boxes for `moov`; parse its `trak`s. `TracksNotFound` if no `moov` here. As in
/// [`parse_mkv_tracks`], a broken description of the video or of a sound costs only that.
pub fn parse_mp4_tracks(buf: &[u8]) -> Result<Probed, ProbeError> {
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let (typ, p_start, b_end) = read_box_header(buf, pos)?;
        if b_end > buf.len() {
            if &typ == b"moov" {
                // moov declared past the fetched bytes → truncated read, not a broken file.
                return Err(ProbeError::Transient);
            }
            break;
        }
        if &typ == b"moov" {
            return parse_mp4_moov(buf, p_start, b_end);
        }
        pos = b_end;
    }
    Err(ProbeError::TracksNotFound)
}

/// If a top-level `moov` box is present at the front but its declared extent runs PAST the fetched
/// buffer (a faststart MP4 whose `moov` is larger than the front window), return that declared end
/// (absolute byte offset). `None` if no such moov is found — no moov here, the moov fits, or the
/// truncation is in an earlier box / the moov header itself (a genuine transient under-fetch). Lets
/// `probe_tracks` issue ONE targeted larger fetch instead of deferring on the same 4 MB front forever.
fn front_moov_extent(buf: &[u8]) -> Option<u64> {
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let (typ, _p_start, b_end) = read_box_header(buf, pos).ok()?;
        if &typ == b"moov" {
            // moov fully present → not the large-moov case (the normal parser handles it).
            return (b_end > buf.len()).then_some(b_end as u64);
        }
        // A pre-moov box truncated at the boundary, or a malformed/zero-advance size → let the normal
        // parser/transient path handle it.
        if b_end > buf.len() || b_end <= pos {
            return None;
        }
        pos = b_end;
    }
    None
}

/// For a non-faststart MP4 (no `moov` in the front window): walk the front's top-level boxes and
/// return the declared absolute end of the FIRST box that overruns the fetched buffer — normally the
/// `mdat`, whose end is exactly where the next top-level box (the trailing `moov`) starts. Lets
/// `probe_tracks` read the `moov` at its exact offset instead of hoping the 4 MB suffix happens to
/// start on a box boundary. `None` if nothing overruns, a header is split/malformed, a box is size 0
/// ("to EOF" — no next box), or the box is `moov` (the large-front-moov case is `front_moov_extent`).
fn front_mp4_next_box_offset(buf: &[u8]) -> Option<u64> {
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        if buf[pos..pos + 4] == [0, 0, 0, 0] {
            return None; // size 0: the box extends to EOF, so there is no next top-level box
        }
        let (typ, _p_start, b_end) = read_box_header(buf, pos).ok()?;
        if &typ == b"moov" || b_end <= pos {
            return None;
        }
        if b_end > buf.len() {
            return Some(b_end as u64);
        }
        pos = b_end;
    }
    None
}

fn parse_mp4_moov(buf: &[u8], start: usize, end: usize) -> Result<Probed, ProbeError> {
    let mut tracks = Vec::new();
    let mut videos = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let (typ, p_start, b_end) = read_box_header(buf, pos)?;
        if b_end > end {
            return Err(overrun_error(b_end, buf.len()));
        }
        if &typ == b"trak" {
            let track = parse_mp4_trak(buf, p_start, b_end)?;
            if track.kind == TrackKind::Video {
                videos.push(mp4_video(&buf[p_start..b_end]));
            }
            tracks.push(track);
        }
        pos = b_end;
    }
    Ok(Probed {
        tracks,
        video: Video::of_tracks(videos),
    })
}

/// The first sample entry of the track with the `trak` payload `trak`, or `None` when it has none.
fn first_sample_entry(trak: &[u8]) -> Result<Option<Mp4Box<'_>>, ProbeError> {
    let mut table = trak;
    for kind in [b"mdia", b"minf", b"stbl", b"stsd"] {
        match mp4_children(table).find(|child| !matches!(child, Ok((k, _)) if k != kind)) {
            Some(child) => table = child?.1,
            None => return Ok(None),
        }
    }
    // The table's version, its flags and the count of its entries come before them.
    let entries = table.get(8..).ok_or(ProbeError::Corrupt)?;
    mp4_children(entries).next().transpose()
}

/// The bytes of a visual sample entry before its child boxes: its width is at 24 and its height at
/// 26, 16 bits each.
const MP4_SAMPLE_ENTRY_HEAD: usize = 78;

/// What the video track with the `trak` payload `trak` says of its picture, by its first sample
/// entry, or `None` when it holds a still image. An error when any part of that is broken.
fn mp4_video(trak: &[u8]) -> Result<Option<Video>, ProbeError> {
    let Some((kind, entry)) = first_sample_entry(trak)? else {
        return Ok(Some(Video::default()));
    };
    let codec = match &kind {
        b"jpeg" | b"png " => return Ok(None),
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => Codec::Hevc,
        b"av01" | b"dav1" => Codec::Av1,
        b"avc1" | b"avc3" => Codec::H264,
        _ => Codec::Another,
    };
    let children = entry
        .get(MP4_SAMPLE_ENTRY_HEAD..)
        .ok_or(ProbeError::Corrupt)?;
    let (mut transfer, mut dolby_vision, mut config) = (None, None, None);
    for child in mp4_children(children) {
        match child? {
            (kind, colour) if &kind == b"colr" && colour.starts_with(b"nclx") => {
                transfer = Some(u64::from(be_u16(colour, 6)?));
            }
            (kind, record) if &kind == b"dvcC" || &kind == b"dvvC" => {
                dolby_vision = Some(dolby_vision_compatibility(record)?);
            }
            (kind, value) if &kind == b"hvcC" => config = Some(value),
            _ => {}
        }
    }
    let video = Video {
        codec: Some(codec),
        picture: picture_of(transfer, dolby_vision),
        width: be_u16(entry, 24)?.into(),
        height: be_u16(entry, 26)?.into(),
        ..Video::default()
    };
    Ok(Some(video.or_by_its_stream(config)))
}

/// The bytes of a sound sample entry before its child boxes: its version is at 8 and its channel
/// count at 16, 16 bits each.
const MP4_SOUND_ENTRY_HEAD: usize = 28;

/// What the sound track with the `trak` payload `trak` says of its sound, by its first sample
/// entry. An error when any part of that is broken.
///
/// The channel count of an entry is often 2 whatever the track has, so a box of the format's own
/// comes before it. Where that does not say them, a count of 1 or 2 says nothing for a format that
/// has more as a rule. The format is not stated for an encrypted track (`enca`), whose own is in
/// another box, nor for a type that is not known here: a name can still say it, and could not
/// correct a wrong one.
fn mp4_sound(trak: &[u8]) -> Result<TrackSound, ProbeError> {
    let Some((kind, entry)) = first_sample_entry(trak)? else {
        return Ok(TrackSound::default());
    };
    let mut sound = TrackSound {
        plain_dts: &kind == b"dtse",
        ..TrackSound::default()
    };
    sound.format = match &kind {
        b"ac-3" => Some(Sound::Dd),
        b"ec-3" => Some(Sound::DdPlus),
        b"mp4a" => Some(Sound::Aac),
        b"mlpa" => Some(Sound::TrueHd),
        b"dtsc" | b"dtse" | b"dtsh" => Some(Sound::Dts),
        b"dtsl" => Some(Sound::DtsHdMa),
        b"dtsx" | b"dtsy" => Some(Sound::DtsX),
        b"alac" | b"fLaC" | b"lpcm" | b"ipcm" | b"fpcm" | b"sowt" | b"twos" | b"in24" | b"in32"
        | b"fl32" | b"fl64" | b"raw " | b"NONE" => Some(Sound::Lossless),
        b"Opus" | b".mp3" | b"ac-4" | b"mha1" | b"mhm1" | b"samr" | b"sawb" => Some(Sound::Another),
        _ => None,
    };
    let version = be_u16(entry, 8)?;
    // QuickTime puts more numbers before the boxes of an entry of version 1 or 2.
    if version == 0 {
        let children = entry
            .get(MP4_SOUND_ENTRY_HEAD..)
            .ok_or(ProbeError::Corrupt)?;
        for child in mp4_children(children) {
            match child? {
                (kind, config) if &kind == b"dac3" => sound.channels = Some(dd_channels(config)?),
                (kind, config) if &kind == b"dec3" => {
                    let (count, atmos) = dd_plus_channels(config)?;
                    sound.channels = Some(count);
                    if atmos {
                        sound.format = Some(Sound::DdPlusAtmos);
                    }
                }
                (kind, config) if &kind == b"esds" => sound = mpeg4_sound(config)?,
                _ => {}
            }
        }
    }
    if sound.channels.is_none() && version < 2 {
        let count = be_u16(entry, 16)?;
        let is_kept = matches!(sound.format, Some(Sound::Lossless | Sound::Another));
        sound.channels = (is_kept || count > 2).then_some(count.into());
    }
    Ok(sound)
}

/// The channels of a coding mode of DD and DD+ (its `acmod`), with the one for low sounds when it
/// has that.
fn coded_channels(acmod: u8, low: bool) -> u32 {
    const OF_THE_MODE: [u32; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
    OF_THE_MODE[usize::from(acmod & 7)] + u32::from(low)
}

/// The channels a `dac3` box with the payload `config` says.
fn dd_channels(config: &[u8]) -> Result<u32, ProbeError> {
    let byte = config.get(1).ok_or(ProbeError::Corrupt)?;
    Ok(coded_channels(byte >> 3, byte & 4 != 0))
}

/// The channels a `dec3` box with the payload `config` says, those of its first programme, and
/// whether its flag for Atmos is set.
fn dd_plus_channels(config: &[u8]) -> Result<(u32, bool), ProbeError> {
    let programmes = config.get(1).ok_or(ProbeError::Corrupt)? & 7;
    let mut first = None;
    let mut rest = &config[2..];
    for _ in 0..=programmes {
        let &[_, mode, dependent, ..] = rest else {
            return Err(ProbeError::Corrupt);
        };
        let mut channels = coded_channels(mode >> 1, mode & 1 != 0);
        rest = &rest[3..];
        if (dependent >> 1) & 15 != 0 {
            let (&low, after) = rest.split_first().ok_or(ProbeError::Corrupt)?;
            rest = after;
            let further = u16::from(dependent & 1) << 8 | u16::from(low);
            // Bits 0, 1, 4, 5 and 6 each stand for a pair of channels.
            channels += further.count_ones() + (further & 0b0_0111_0011).count_ones();
        }
        first.get_or_insert(channels);
    }
    let atmos = rest.first().is_some_and(|flags| flags & 1 != 0);
    Ok((first.ok_or(ProbeError::Corrupt)?, atmos))
}

/// What an `esds` box with the payload `config` says of the sound: MPEG-4's description of a stream,
/// which can hold more formats than AAC.
fn mpeg4_sound(config: &[u8]) -> Result<TrackSound, ProbeError> {
    let broken = ProbeError::Corrupt;
    let stream = descriptor(3, config.get(4..).ok_or(broken)?)?;
    // The stream's id and its flags, which say which of three more fields follow.
    let flags = stream.get(2).ok_or(broken)?;
    let mut at = 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*stream.get(at).ok_or(broken)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let decoder = descriptor(4, stream.get(at..).ok_or(broken)?)?;
    let object = decoder.first().ok_or(broken)?;
    let format = match object {
        0x40 | 0x66..=0x68 => Some(Sound::Aac),
        0xA5 => Some(Sound::Dd),
        0xA6 => Some(Sound::DdPlus),
        // DTS, DTS-HD HRA and DTS Express; then DTS-HD MA.
        0xA9 | 0xAA | 0xAC => Some(Sound::Dts),
        0xAB => Some(Sound::DtsHdMa),
        // MP3, Opus, AC-4 and Vorbis.
        0x69 | 0x6B | 0xAD | 0xAE | 0xDD => Some(Sound::Another),
        _ => None,
    };
    let own = decoder.get(13..).ok_or(broken)?;
    let channels = if format == Some(Sound::Aac) && !own.is_empty() {
        aac_channels(descriptor(5, own)?)
    } else {
        None
    };
    Ok(TrackSound {
        format,
        channels,
        plain_dts: matches!(object, 0xAA | 0xAC),
    })
}

/// The payload of the MPEG-4 descriptor `data` starts with, which must be of the type `tag`. Its
/// length is written in up to four bytes of seven bits, the high bit of each saying that another
/// one follows.
fn descriptor(tag: u8, data: &[u8]) -> Result<&[u8], ProbeError> {
    if data.first() != Some(&tag) {
        return Err(ProbeError::Corrupt);
    }
    let mut length = 0;
    for at in 1..=4 {
        let byte = *data.get(at).ok_or(ProbeError::Corrupt)?;
        length = length << 7 | usize::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            let payload = data.get(at + 1..at + 1 + length);
            return payload.ok_or(ProbeError::Corrupt);
        }
    }
    Err(ProbeError::Corrupt)
}

/// The channels an AAC configuration (`AudioSpecificConfig`) says, and `None` where it leaves them
/// to the stream.
fn aac_channels(config: &[u8]) -> Option<u32> {
    let mut bits = config
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |at| u32::from(byte >> at & 1)));
    let mut take = |count: u32| (0..count).try_fold(0, |sum, _| Some(sum << 1 | bits.next()?));
    let kind = match take(5)? {
        31 => 32 + take(6)?,
        kind => kind,
    };
    // The sampling frequency: a line of a table, or the number itself.
    if take(4)? == 15 {
        take(24)?;
    }
    match take(4)? {
        // Parametric stereo: one channel that is played as two. HE-AAC (5) with one channel can
        // hold it too, and only the stream shows whether it does.
        1 if kind == 29 => Some(2),
        1 if kind == 5 => None,
        count @ 1..=6 => Some(count),
        7 | 12 | 14 => Some(8),
        11 => Some(7),
        _ => None,
    }
}

/// The big-endian 16-bit number at `at` in `data`.
fn be_u16(data: &[u8], at: usize) -> Result<u16, ProbeError> {
    match data.get(at..at + 2) {
        Some(&[high, low]) => Ok(u16::from_be_bytes([high, low])),
        _ => Err(ProbeError::Corrupt),
    }
}

/// The child boxes in `data`, each its type and its payload. One that runs past `data` or is smaller
/// than its head is an error, and the last item. Fewer bytes than a head at the end are passed over,
/// as QuickTime ends a list of boxes with four zeroes.
fn mp4_children(data: &[u8]) -> impl Iterator<Item = Result<Mp4Box<'_>, ProbeError>> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.len() < 8 {
            return None;
        }
        let child = first_mp4_box(rest);
        rest = child.map_or(&[], |(_, rest)| rest);
        Some(child.map(|(child, _)| child))
    })
}

/// A box's type and its payload.
type Mp4Box<'a> = ([u8; 4], &'a [u8]);

/// The box `data` starts with, and the bytes after it.
fn first_mp4_box(data: &[u8]) -> Result<(Mp4Box<'_>, &[u8]), ProbeError> {
    let (kind, start, end) = read_box_header(data, 0)?;
    let payload = data.get(start..end).ok_or(ProbeError::Corrupt)?;
    Ok(((kind, payload), &data[end..]))
}

fn parse_mp4_trak(buf: &[u8], start: usize, end: usize) -> Result<Track, ProbeError> {
    let mdia = find_mp4_child(buf, start, end, b"mdia")?;
    let (m_start, m_end) = match mdia {
        Some(r) => r,
        None => {
            return Ok(Track::default());
        }
    };
    let mut kind = TrackKind::Other;
    let mut language: Option<String> = None;
    let mut pos = m_start;
    while pos + 8 <= m_end {
        let (typ, p_start, b_end) = read_box_header(buf, pos)?;
        if b_end > m_end {
            return Err(overrun_error(b_end, buf.len()));
        }
        if &typ == b"hdlr" {
            if p_start + 12 <= b_end {
                let h = &buf[p_start + 8..p_start + 12];
                kind = match h {
                    b"soun" => TrackKind::Audio,
                    b"vide" => TrackKind::Video,
                    b"subt" | b"sbtl" | b"text" | b"clcp" => TrackKind::Subtitle,
                    _ => TrackKind::Other,
                };
            }
        } else if &typ == b"mdhd" {
            language = parse_mdhd_language(buf, p_start, b_end);
        }
        pos = b_end;
    }
    let sound = match kind {
        TrackKind::Audio => mp4_sound(&buf[start..end]).unwrap_or_default(),
        _ => TrackSound::default(),
    };
    Ok(Track {
        kind,
        language,
        assumed: false,
        format: sound.format,
        channels: sound.channels,
        plain_dts: sound.plain_dts,
        plain_dd_plus: false,
        commentary: false,
    })
}

fn find_mp4_child(
    buf: &[u8],
    start: usize,
    end: usize,
    target: &[u8; 4],
) -> Result<Option<(usize, usize)>, ProbeError> {
    let mut pos = start;
    while pos + 8 <= end {
        let (typ, p_start, b_end) = read_box_header(buf, pos)?;
        if b_end > end {
            return Err(overrun_error(b_end, buf.len()));
        }
        if &typ == target {
            return Ok(Some((p_start, b_end)));
        }
        pos = b_end;
    }
    Ok(None)
}

/// Decode the packed 3×5-bit ISO-639-2 language from an `mdhd` payload.
fn parse_mdhd_language(buf: &[u8], start: usize, end: usize) -> Option<String> {
    let version = *buf.get(start)?;
    let lang_off = if version == 1 { start + 32 } else { start + 20 };
    if lang_off + 2 > end {
        return None;
    }
    let packed = u16::from_be_bytes([buf[lang_off], buf[lang_off + 1]]);
    let c1 = ((packed >> 10) & 0x1F) as u8 + 0x60;
    let c2 = ((packed >> 5) & 0x1F) as u8 + 0x60;
    let c3 = (packed & 0x1F) as u8 + 0x60;
    let s: String = [c1 as char, c2 as char, c3 as char].iter().collect();
    if s == "und" || !s.chars().all(|c| c.is_ascii_lowercase()) {
        None
    } else {
        Some(s)
    }
}

// --- HTTP orchestration ---

/// Fetch the container header(s) over ranged GETs and extract the tracks and, from the same bytes,
/// the video. `Transient`, `NotReached`, `Busy` or
/// `Refused` on any fetch failure (caller re-resolves/retries), except that of the read of an MP4's
/// trailing `moov`, after which the suffix is read and gives the answer. Reuses the Range-header
/// pattern from `dav_fs`.
pub async fn probe_tracks(http: &reqwest::Client, cdn_url: &str) -> Result<Probed, ProbeError> {
    const FRONT: u64 = 4 * 1024 * 1024;
    let front = fetch_range(http, cdn_url, 0, FRONT - 1).await?;
    // A front read shorter than the container magic (8 bytes covers both the MKV EBML signature and
    // the MP4 `ftyp` box) can only be a truncated/empty transient read — no real media file is shorter
    // than its container signature. Defer + retry rather than letting `detect_container` return `None`
    // → `Unsupported`, which `acquire` maps to Accept (a wrong-language release would then be marked
    // Verified with no language check).
    if front.len() < 8 {
        return Err(ProbeError::Transient);
    }
    match detect_container(&front) {
        Some(ContainerKind::Mkv) => match parse_mkv_tracks(&front) {
            Err(ProbeError::Transient) => {
                // A Segment child BEFORE `Tracks` (a large Attachments/Void/cover-art block) — or a
                // `Tracks` element larger than the 4 MB window — declares an extent past the front
                // read, returning `Transient`; so does a Segment child header the window cuts.
                // Without this, re-probing fetches the same 4 MB and defers forever, blacklisting a
                // valid file after the verify deadline. Issue ONE larger fetch (up to
                // MAX_PROBE_FETCH) covering that element + the following Tracks and re-parse. If the
                // overrun is past the cap, accept (can't verify → unknown) rather than churn; no
                // extent to fetch (None: e.g. the front ends before the Segment's header) stays
                // `Transient` (defer). Mirrors the MP4 large-`moov` recovery below.
                match front_mkv_tracks_extent(&front) {
                    Some(end) if end <= MAX_PROBE_FETCH as u64 => {
                        // Fetch the full MAX_PROBE_FETCH window rather than exactly `[0, end)`: `end`
                        // is the extent of the FIRST overrunning Segment child, which for a large
                        // pre-`Tracks` block (Void/Attachments) is that block's end — `Tracks` follows
                        // it, so `[0, end)` would miss `Tracks` and defer again. Over-fetching to the
                        // cap covers both the pre-`Tracks` case and a large `Tracks` element in one
                        // request. (Unlike the MP4 path, whose `moov` extent CONTAINS the tracks.)
                        let bigger =
                            fetch_range(http, cdn_url, 0, MAX_PROBE_FETCH as u64 - 1).await?;
                        // The recovery fetch hits the SAME offset 0 whose front read just returned
                        // valid MKV magic, so a body that came back shorter than that front read is
                        // a transient CDN truncation, NOT a broken release. Guard it: on a
                        // truncated/garbled buffer `parse_mkv_tracks` returns `Corrupt`, which
                        // `acquire` treats as definitive and blacklists the hash for 30 days. Defer +
                        // retry instead. (The MP4 sibling is naturally safe here — a short recovery
                        // buffer yields `TracksNotFound`/accept, never `Corrupt`.)
                        if bigger.len() < front.len() {
                            return Err(ProbeError::Transient);
                        }
                        // A full window that still defers has `Tracks` past the cap (a second large
                        // pre-`Tracks` block, or `Tracks` straddling the 8 MB mark): every re-probe
                        // would repeat these two fetches, so accept as unknown rather than churn. A
                        // shorter body stays `Transient` (an under-fetch, or a file under 8 MB).
                        match parse_mkv_tracks(&bigger) {
                            Err(ProbeError::Transient) if bigger.len() >= MAX_PROBE_FETCH => {
                                Err(ProbeError::TracksNotFound)
                            }
                            r => r,
                        }
                    }
                    Some(_) => Err(ProbeError::TracksNotFound), // overrun > cap → accept, don't churn
                    None => Err(ProbeError::Transient),
                }
            }
            other => other,
        },
        Some(ContainerKind::Mp4) => match parse_mp4_tracks(&front) {
            Err(ProbeError::TracksNotFound) => {
                // No moov in the front: a non-faststart MP4 (`ftyp`, `free`, a huge `mdat`, then the
                // `moov` at EOF). The first front box that overruns the window (the `mdat`) declares
                // exactly where the next top-level box starts, so read `[off, off + MAX_PROBE_FETCH)`
                // there and parse it (a 206 shorter than requested is fine — the moov runs to EOF).
                // Any failure of that targeted read or parse (a moov larger than the cap → Transient,
                // a 416 because the mdat's size lies, garbage → Corrupt) falls through to the suffix
                // attempt below UNCHANGED, so this step can never introduce a defer-forever loop.
                if let Some(off) = front_mp4_next_box_offset(&front) {
                    let end = off.saturating_add(MAX_PROBE_FETCH as u64 - 1);
                    match fetch_range(http, cdn_url, off, end).await {
                        Ok(buf) => match parse_mp4_tracks(&buf) {
                            Ok(probed) => return Ok(probed),
                            Err(e) => debug!(
                                "probe: trailing moov at offset {off} unparseable ({e:?}); trying the suffix"
                            ),
                        },
                        Err(e) => debug!(
                            "probe: trailing moov read at offset {off} failed ({e:?}); trying the suffix"
                        ),
                    }
                }
                // Fallback: the moov is likely in the tail. The suffix rarely starts on a box
                // boundary, so this only parses when it happens to; otherwise the probe accepts with
                // a warning. A misaligned tail can make `parse_mp4_tracks` read a bogus box size and
                // return `Corrupt` — that is NOT evidence the release is broken, so map any
                // speculative-parse error down to `TracksNotFound` (accept) rather than blacklisting a
                // valid non-faststart MP4. (A transient *fetch* failure still propagates via `?` so it
                // defers/retries.)
                let tail = fetch_suffix(http, cdn_url, FRONT).await?;
                parse_mp4_tracks(&tail).or(Err(ProbeError::TracksNotFound))
            }
            Err(ProbeError::Transient) => {
                // A faststart `moov` at the FRONT whose declared extent runs past the 4 MB window
                // (common for long 4K titles with large sample tables) returns `Transient`. Without
                // this, re-probing fetches the same 4 MB front and defers forever — churning a valid
                // file after the verify deadline. Issue ONE targeted fetch covering the moov extent
                // (capped at MAX_PROBE_FETCH) and re-parse. If the moov is larger than the cap, accept
                // (can't verify language → unknown) rather than churn; if the truncation isn't a
                // front moov, it's a genuine under-fetch → propagate `Transient` (defer + retry).
                match front_moov_extent(&front) {
                    Some(end) if end <= MAX_PROBE_FETCH as u64 => {
                        let bigger = fetch_range(http, cdn_url, 0, end - 1).await?;
                        parse_mp4_tracks(&bigger)
                    }
                    Some(_) => Err(ProbeError::TracksNotFound), // moov > cap → accept, don't churn
                    None => Err(ProbeError::Transient),
                }
            }
            other => other,
        },
        None => Err(ProbeError::Unsupported),
    }
}

/// Cap on a single probe fetch. Callers request at most this much: the 4 MB (`FRONT`) front and
/// suffix reads, plus the up-to-8 MB recovery reads (the larger MKV `Tracks` / front-`moov` re-fetch
/// and the trailing-`moov` read at its exact offset); anything larger is refused. This is the hard
/// memory guarantee: a CDN that ignores `Range` (replying `200` with the whole multi-GB file) or
/// lies about a `206` length must never drive an unbounded allocation in the probe path.
const MAX_PROBE_FETCH: usize = 8 * 1024 * 1024;

/// Whether a probe fetch's response status is usable. `206 Partial Content` always is. A `200 OK`
/// means the CDN ignored the `Range` header and is streaming the whole object **from byte 0** —
/// usable ONLY for a front (offset-0) read, where the first window is exactly what we want; for a
/// suffix read a `200` returns the wrong bytes (the head, not the tail) so it's rejected. TorBox's
/// CDN does exactly this (replies `200`, ignoring `Range`) — without accepting it the probe defers
/// forever, even though playback works (`dav_fs::fetch_cdn_range` already accepts a `pos == 0` 200).
fn probe_status_ok(status: reqwest::StatusCode, accept_200_from_start: bool) -> bool {
    status == reqwest::StatusCode::PARTIAL_CONTENT
        || (status == reqwest::StatusCode::OK && accept_200_from_start)
}

/// What a response status that is not usable ([`probe_status_ok`]) says.
fn failed_status(status: reqwest::StatusCode) -> ProbeError {
    use reqwest::StatusCode;
    match status {
        StatusCode::TOO_MANY_REQUESTS => ProbeError::Busy,
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE => ProbeError::Refused,
        StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED => ProbeError::NotReached,
        _ => ProbeError::Transient,
    }
}

/// What a request that got no answer, or lost its connection halfway, says. A CDN that was reached
/// and took too long may do so for this file alone, so that is `Transient`.
fn failed_request(e: &reqwest::Error) -> ProbeError {
    if e.is_timeout() && !e.is_connect() {
        ProbeError::Transient
    } else {
        ProbeError::NotReached
    }
}

/// Read up to `want` bytes of a ranged response body for the probe. On a `200` (Range-ignoring CDN
/// streaming the whole multi-GB object) we stop and drop the connection as soon as we have `want`
/// bytes, so we never download more than a window. A status mismatch → [`failed_status`], and a read
/// error → [`failed_request`]: each is a failed fetch (defer + retry; we never blacklist a release merely
/// because a probe window couldn't be fetched).
/// The `MAX_PROBE_FETCH` cap is a defensive backstop on total allocation: every current caller
/// requests `want <= MAX_PROBE_FETCH` (4 MB front/suffix reads, up-to-8 MB recovery and
/// trailing-`moov` reads) so the `>= want` early-return fires first, but it bounds the buffer should
/// a future caller request a window larger than the cap.
async fn read_body(
    resp: reqwest::Response,
    want: usize,
    accept_200_from_start: bool,
) -> Result<Vec<u8>, ProbeError> {
    if !probe_status_ok(resp.status(), accept_200_from_start) {
        debug!(
            "probe: unusable response status {} (accept_200_from_start={})",
            resp.status(),
            accept_200_from_start
        );
        return Err(failed_status(resp.status()));
    }
    let mut resp = resp;
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        let failed = failed_request(&e);
        debug!("probe: body read error: {}", e.without_url());
        failed
    })? {
        buf.extend_from_slice(&chunk);
        if buf.len() >= want {
            buf.truncate(want);
            return Ok(buf); // got the window — drop the connection, don't drain the whole object
        }
        if buf.len() > MAX_PROBE_FETCH {
            // Defensive backstop only — unreachable while `want <= MAX_PROBE_FETCH` (the `>= want`
            // check above returns first). Guards against a future caller requesting a larger window.
            return Err(ProbeError::Transient);
        }
    }
    Ok(buf) // 206 whose range was shorter than `want` (e.g. a small file) — return what we got
}

async fn fetch_range(
    http: &reqwest::Client,
    url: &str,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, ProbeError> {
    let resp = http
        .get(url)
        .header("Range", format!("bytes={}-{}", start, end))
        .send()
        .await
        .map_err(|e| {
            let failed = failed_request(&e);
            debug!(
                "probe: fetch send error (range {start}-{end}): {}",
                e.without_url()
            );
            failed
        })?;
    // Saturating: all current callers pass start <= end (start = 0, or the trailing-moov read's
    // `off..=off + MAX_PROBE_FETCH - 1`, itself saturating), but harden against a future caller so
    // an inverted range can never underflow-panic (debug) / wrap (release).
    let want = end.saturating_sub(start).saturating_add(1) as usize;
    // Offset-0 (front) read: a Range-ignoring 200 streams from byte 0, which is exactly our window.
    read_body(resp, want, start == 0).await
}

async fn fetch_suffix(http: &reqwest::Client, url: &str, len: u64) -> Result<Vec<u8>, ProbeError> {
    let resp = http
        .get(url)
        .header("Range", format!("bytes=-{}", len))
        .send()
        .await
        .map_err(|e| {
            let failed = failed_request(&e);
            debug!("probe: suffix fetch send error: {}", e.without_url());
            failed
        })?;
    // A suffix read needs the TAIL; a Range-ignoring 200 gives the head → reject (206 only).
    read_body(resp, len as usize, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ebml_end_adds_and_guards_overflow() {
        assert_eq!(ebml_end(10, 5), Some(15));
        assert_eq!(ebml_end(0, 0), Some(0));
        // base + size overflowing usize → None (rejected as Corrupt by callers).
        assert_eq!(ebml_end(usize::MAX, 1), None);
        assert_eq!(ebml_end(usize::MAX - 2, 5), None);
    }

    #[test]
    fn probe_status_ok_accepts_206_always_and_200_only_from_start() {
        use reqwest::StatusCode;
        // 206 Partial Content is always usable (well-behaved CDN).
        assert!(probe_status_ok(StatusCode::PARTIAL_CONTENT, true));
        assert!(probe_status_ok(StatusCode::PARTIAL_CONTENT, false));
        // 200 OK = CDN ignored Range, streaming from byte 0 (TorBox): usable for a front read only.
        assert!(probe_status_ok(StatusCode::OK, true));
        assert!(!probe_status_ok(StatusCode::OK, false)); // suffix read → 200 is the wrong bytes
                                                          // Anything else (expired URL, error) → not usable → Transient.
        assert!(!probe_status_ok(StatusCode::NOT_FOUND, true));
        assert!(!probe_status_ok(StatusCode::FORBIDDEN, true));
        assert!(!probe_status_ok(StatusCode::INTERNAL_SERVER_ERROR, true));
    }

    fn vint(size: u64) -> Vec<u8> {
        for len in 1u32..=8 {
            let max = (1u64 << (7 * len)) - 1;
            if size < max {
                let marker = 1u64 << (7 * len);
                let val = marker | size;
                let bytes = val.to_be_bytes();
                return bytes[(8 - len as usize)..].to_vec();
            }
        }
        panic!("size too large for test");
    }
    fn id_bytes(id: u32) -> Vec<u8> {
        let b = id.to_be_bytes();
        let first = b.iter().position(|&x| x != 0).unwrap_or(3);
        b[first..].to_vec()
    }
    pub(super) fn ebml_elem(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = id_bytes(id);
        out.extend(vint(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }
    fn ebml_elem_sized(id: u32, declared_size: u64, payload: &[u8]) -> Vec<u8> {
        // Like `ebml_elem` but stamps an explicit (here: deliberately oversized) data size rather
        // than the payload's real length — models a top-level Segment whose size spans the whole
        // multi-GB file, far beyond the bytes actually fetched into the front window.
        let mut out = id_bytes(id);
        out.extend(vint(declared_size));
        out.extend_from_slice(payload);
        out
    }
    pub(super) fn ebml_elem_unknown_size(id: u32, payload: &[u8]) -> Vec<u8> {
        // Like `ebml_elem` but stamps the EBML "unknown size" data-size vint — the all-ones pattern,
        // which as a length-1 vint is the single byte 0xFF (`read_ebml_size` decodes it to u64::MAX).
        // Models a live/streaming Segment that declares no length; the parser treats its payload as
        // spanning to the end of the search region.
        let mut out = id_bytes(id);
        out.push(0xFF); // length-1 unknown-size vint (all-ones) → u64::MAX
        out.extend_from_slice(payload);
        out
    }
    fn mkv_with(audio_lang: &str, sub_lang: Option<&str>) -> Vec<u8> {
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2]));
        audio.extend(ebml_elem(0x22B59C, audio_lang.as_bytes()));
        let mut tracks = ebml_elem(0xAE, &audio);
        if let Some(sl) = sub_lang {
            let mut sub = Vec::new();
            sub.extend(ebml_elem(0x83, &[17]));
            sub.extend(ebml_elem(0x22B59C, sl.as_bytes()));
            tracks.extend(ebml_elem(0xAE, &sub));
        }
        let tracks_elem = ebml_elem(0x1654AE6B, &tracks);
        let segment = ebml_elem(0x18538067, &tracks_elem);
        // Minimal valid EBML header element (id 0x1A45DFA3 + size 0), then the Segment.
        let mut out = ebml_elem(0x1A45DFA3, &[]);
        out.extend(segment);
        out
    }
    fn mp4_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = size.to_be_bytes().to_vec();
        out.extend_from_slice(typ);
        out.extend_from_slice(payload);
        out
    }
    fn mdhd(lang_packed: u16) -> Vec<u8> {
        let mut p = vec![0u8; 4 + 16];
        p.extend_from_slice(&lang_packed.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        mp4_box(b"mdhd", &p)
    }
    fn mdhd_v1(lang_packed: u16) -> Vec<u8> {
        // version-1 (64-bit) mdhd: the version byte is 1 and creation/modification/duration are
        // 64-bit (timescale stays 32-bit), so the layout before the 2-byte packed language is
        // version(1)+flags(3) + creation(8)+modification(8)+timescale(4)+duration(8) = 32 bytes —
        // the packed language sits at payload offset 32 (vs 20 for version 0).
        let mut p = vec![0u8; 4 + 8 + 8 + 4 + 8];
        p[0] = 1; // version 1 → 64-bit time fields → language at payload offset 32
        p.extend_from_slice(&lang_packed.to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        mp4_box(b"mdhd", &p)
    }
    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 4 + 4];
        p.extend_from_slice(handler);
        p.extend_from_slice(&[0u8; 12]);
        mp4_box(b"hdlr", &p)
    }
    fn trak(handler: &[u8; 4], lang_packed: u16) -> Vec<u8> {
        let mut mdia = hdlr(handler);
        mdia.extend(mdhd(lang_packed));
        let mdia_box = mp4_box(b"mdia", &mdia);
        mp4_box(b"trak", &mdia_box)
    }
    fn mp4_with(tracks: &[(&[u8; 4], u16)]) -> Vec<u8> {
        let mut moov = Vec::new();
        for (h, l) in tracks {
            moov.extend(trak(h, *l));
        }
        let moov_box = mp4_box(b"moov", &moov);
        let mut out = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        out.extend(moov_box);
        out
    }
    fn packed(lang: &str) -> u16 {
        let b = lang.as_bytes();
        (((b[0] - 0x60) as u16) << 10) | (((b[1] - 0x60) as u16) << 5) | ((b[2] - 0x60) as u16)
    }

    #[test]
    fn mkv_audio_and_subtitle_languages() {
        let bytes = mkv_with("eng", Some("fre"));
        let tracks = parse_mkv_tracks(&bytes).expect("parse").tracks;
        assert!(tracks
            .iter()
            .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("eng")));
        assert!(tracks
            .iter()
            .any(|t| t.kind == TrackKind::Subtitle && t.language.as_deref() == Some("fre")));
    }
    #[test]
    fn mkv_known_size_segment_larger_than_buffer_parses() {
        // Regression: a real MKV's top-level Segment declares the size of the WHOLE (multi-GB)
        // file, which dwarfs our 4 MB front read — yet the Tracks header still sits inside the
        // fetched window. The parser must NOT mistake the oversized Segment for a truncated read
        // (`Transient`); it must cap the Segment to the buffer and find Tracks within it. Before
        // the fix this deferred essentially every large MKV (the overrun guard fired on the
        // Segment itself, before the id match).
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2]));
        audio.extend(ebml_elem(0x22B59C, b"eng"));
        let tracks = ebml_elem(0xAE, &audio);
        let tracks_elem = ebml_elem(0x1654AE6B, &tracks);
        // Segment claims ~8 GB — orders of magnitude beyond the bytes actually present.
        let segment = ebml_elem_sized(0x18538067, 8_000_000_000, &tracks_elem);
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);

        let parsed = parse_mkv_tracks(&bytes)
            .expect("oversized-Segment MKV must parse, not defer")
            .tracks;
        assert!(
            parsed
                .iter()
                .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("eng")),
            "expected the in-window audio track to be parsed from the oversized-Segment MKV"
        );
    }
    #[test]
    fn mkv_unknown_size_segment_spans_to_buffer_end() {
        // A Segment declared with the EBML "unknown size" vint (all-ones → u64::MAX) carries no
        // length — common for live/streaming muxes. `find_ebml_child` must treat its payload as
        // spanning to the end of the search region (capped to the buffer) and still locate Tracks
        // within it, rather than mis-parsing the size or deferring. All other fixtures use known
        // sizes, so this is the only exercise of the `size == u64::MAX` child branch.
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2]));
        audio.extend(ebml_elem(0x22B59C, b"eng"));
        let tracks = ebml_elem(0xAE, &audio);
        let tracks_elem = ebml_elem(0x1654AE6B, &tracks);
        let segment = ebml_elem_unknown_size(0x18538067, &tracks_elem);
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);

        let parsed = parse_mkv_tracks(&bytes)
            .expect("unknown-size Segment MKV must parse, not defer")
            .tracks;
        assert!(
            parsed
                .iter()
                .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("eng")),
            "expected the audio track to be parsed from the unknown-size Segment MKV"
        );
    }
    #[test]
    fn front_mkv_tracks_extent_reports_a_pre_tracks_overrun() {
        // A large Void (reserved space) placed BEFORE Tracks declares an extent past the front
        // window, so parse_mkv_tracks defers (Transient). front_mkv_tracks_extent must report that
        // element's declared end so probe_tracks can issue ONE larger fetch (mirroring the MP4
        // large-moov recovery) instead of re-fetching the same 4 MB forever and blacklisting a valid
        // file after the verify deadline.
        let void = ebml_elem_sized(0xEC, 5_000_000, &[0u8; 4]); // Void declaring ~5 MB (≤ 8 MB cap)
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2]));
        audio.extend(ebml_elem(0x22B59C, b"eng"));
        let tracks = ebml_elem(0xAE, &audio);
        let mut seg_payload = void;
        seg_payload.extend(ebml_elem(0x1654AE6B, &tracks));
        let segment = ebml_elem_sized(0x18538067, 8_000_000_000, &seg_payload);
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);

        assert!(
            matches!(parse_mkv_tracks(&bytes), Err(ProbeError::Transient)),
            "an overrunning pre-Tracks element defers the front-window parse"
        );
        let extent =
            front_mkv_tracks_extent(&bytes).expect("a pre-Tracks overrun must be reported");
        assert!(
            extent > bytes.len() as u64 && extent <= MAX_PROBE_FETCH as u64,
            "extent {extent} must exceed the buffer {} and fit the fetch cap",
            bytes.len()
        );

        // A fully-in-window layout has no overrun → no recovery extent.
        let small_void = ebml_elem(0xEC, &[0u8; 4]);
        let mut audio2 = Vec::new();
        audio2.extend(ebml_elem(0x83, &[2]));
        audio2.extend(ebml_elem(0x22B59C, b"eng"));
        let mut seg2 = small_void;
        seg2.extend(ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio2)));
        let segment2 = ebml_elem_sized(0x18538067, 8_000_000_000, &seg2);
        let mut bytes2 = ebml_elem(0x1A45DFA3, &[]);
        bytes2.extend(segment2);
        assert!(parse_mkv_tracks(&bytes2).is_ok());
        assert_eq!(
            front_mkv_tracks_extent(&bytes2),
            None,
            "no overrun → no recovery extent"
        );
    }

    #[test]
    fn mkv_tracks_cut_at_a_track_entry_boundary_is_transient_not_partial() {
        // A Tracks element straddling the fetched window whose cut lands EXACTLY after a complete
        // TrackEntry: the entries after the cut (here the wanted-language audio) are missing. It
        // must defer (Transient, so probe_tracks' recovery fetch runs), never return the partial
        // list — that would FailAudio and blacklist a correct release.
        let mut first = ebml_elem(0x83, &[2]);
        first.extend(ebml_elem(0x22B59C, b"fre"));
        let first = ebml_elem(0xAE, &first);
        let mut second = ebml_elem(0x83, &[2]);
        second.extend(ebml_elem(0x22B59C, b"eng"));
        let second = ebml_elem(0xAE, &second);
        // Tracks declares both entries; only the first is in the buffer.
        let tracks = ebml_elem_sized(0x1654AE6B, (first.len() + second.len()) as u64, &first);
        let segment = ebml_elem_sized(0x18538067, 8_000_000_000, &tracks);
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);

        assert!(
            matches!(parse_mkv_tracks(&bytes), Err(ProbeError::Transient)),
            "a Tracks element capped at the buffer must defer, not return a partial track list"
        );
        assert_eq!(
            front_mkv_tracks_extent(&bytes),
            Some((bytes.len() + second.len()) as u64),
            "the recovery fetch must be offered the Tracks element's declared end"
        );
    }

    #[test]
    fn front_mkv_tracks_extent_offers_a_recovery_read_for_a_header_cut_by_the_window() {
        // The Segment children before Tracks end a few bytes before the edge of the fetched window,
        // so the window cuts the next child's header (here Tracks' id or its size vint). With a full
        // front read the cut comes from the file's layout and repeats on every re-probe, so it must
        // be offered the recovery read like a payload overrun. `None` would defer the probe until
        // the verify deadline blacklists a valid release.
        let cut_after = |tail: &[u8]| {
            let mut seg = ebml_elem(0xEC, &[0u8; 16]);
            seg.extend_from_slice(tail);
            let mut bytes = ebml_elem(0x1A45DFA3, &[]);
            bytes.extend(ebml_elem_sized(0x18538067, 8_000_000_000, &seg));
            bytes
        };
        for (what, tail) in [
            ("id", &[0x16, 0x54][..]),
            ("size vint", &[0x16, 0x54, 0xAE, 0x6B, 0x10, 0x00][..]),
        ] {
            let bytes = cut_after(tail);
            assert!(
                matches!(parse_mkv_tracks(&bytes), Err(ProbeError::Transient)),
                "a Tracks {what} cut by the window defers the front-window parse"
            );
            let extent = front_mkv_tracks_extent(&bytes);
            assert!(
                matches!(extent, Some(e) if e > bytes.len() as u64 && e <= MAX_PROBE_FETCH as u64),
                "a Tracks {what} cut by the window must be offered the recovery read, got {extent:?}"
            );
        }

        // A size vint with a leading 0 octet is structurally invalid, not an under-fetch: no
        // recovery read.
        let bytes = cut_after(&[0x16, 0x54, 0xAE, 0x6B, 0x00]);
        assert!(matches!(parse_mkv_tracks(&bytes), Err(ProbeError::Corrupt)));
        assert_eq!(front_mkv_tracks_extent(&bytes), None);
    }

    #[test]
    fn mkv_truncated_is_transient() {
        // A truncated ranged read (an element declared past the fetched bytes) is an under-fetch
        // to defer, not a broken file to blacklist.
        let mut bytes = mkv_with("eng", None);
        bytes.truncate(bytes.len() - 3);
        assert!(matches!(
            parse_mkv_tracks(&bytes),
            Err(ProbeError::Transient)
        ));
    }

    #[test]
    fn ebml_header_read_split_by_buffer_boundary_is_transient_not_corrupt() {
        // An element id/size vint split across the under-fetched buffer boundary must classify
        // `Transient` (defer + retry), NOT `Corrupt` (blacklist a good release for 30 days). A
        // genuinely structural fault (id >4 bytes, size leading-0 / >8 bytes) stays `Corrupt`.
        // id: 0x10 → leading_zeros=3 → len=4, but only 1 byte present → split → Transient.
        let mut pos = 0;
        assert!(matches!(
            read_ebml_id(&[0x10], &mut pos),
            Err(ProbeError::Transient)
        ));
        // size: 0x10 → len=4, only 2 bytes present → split → Transient.
        let mut pos = 0;
        assert!(matches!(
            read_ebml_size(&[0x10, 0x00], &mut pos),
            Err(ProbeError::Transient)
        ));
        // pos at/past the end → nothing to read → under-fetch → Transient.
        let mut pos = 0;
        assert!(matches!(
            read_ebml_id(&[], &mut pos),
            Err(ProbeError::Transient)
        ));
        // STRUCTURAL faults remain Corrupt (precedence over the truncation check):
        // id wider than 4 bytes (leading 0 byte → len=9).
        let mut pos = 0;
        assert!(matches!(
            read_ebml_id(&[0x00, 1, 2, 3, 4, 5, 6, 7, 8, 9], &mut pos),
            Err(ProbeError::Corrupt)
        ));
        // size with a leading 0 length octet.
        let mut pos = 0;
        assert!(matches!(
            read_ebml_size(&[0x00], &mut pos),
            Err(ProbeError::Corrupt)
        ));
        // A complete, valid id still parses unchanged.
        let mut pos = 0;
        assert_eq!(read_ebml_id(&[0x83], &mut pos).unwrap(), 0x83);
        assert_eq!(pos, 1);
    }
    #[test]
    fn mp4_truncated_moov_is_transient() {
        let mut bytes = mp4_with(&[(b"soun", packed("eng"))]);
        bytes.truncate(bytes.len() - 4);
        assert!(matches!(
            parse_mp4_tracks(&bytes),
            Err(ProbeError::Transient)
        ));
    }
    #[test]
    fn front_moov_extent_reports_declared_end_of_a_truncated_front_moov() {
        // A faststart MP4 whose front `moov` runs past the fetched window must report its full
        // declared end so probe_tracks can issue ONE larger targeted fetch instead of deferring.
        let full = mp4_with(&[(b"soun", packed("eng"))]);
        let full_len = full.len() as u64;
        let mut truncated = full.clone();
        truncated.truncate(truncated.len() - 4); // ftyp intact, moov declared past the buffer
        assert_eq!(front_moov_extent(&truncated), Some(full_len));
        // A fully-present moov is handled by the normal parser → None.
        assert_eq!(front_moov_extent(&full), None);
        // A truncated PRE-moov box (ftyp) is a genuine under-fetch, not the large-moov case → None.
        let mut ftyp_partial = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        ftyp_partial.truncate(ftyp_partial.len() - 2);
        assert_eq!(front_moov_extent(&ftyp_partial), None);
    }
    /// A 32-byte `ftyp` + an 8-byte `free`: the top-level boxes before a non-faststart MP4's `mdat`
    /// (so the `mdat` header sits at absolute offset 40).
    fn ftyp32_free8() -> Vec<u8> {
        let mut out = mp4_box(b"ftyp", b"isom\0\0\x02\0isomiso2avc1mp41");
        assert_eq!(out.len(), 32);
        out.extend(mp4_box(b"free", &[]));
        assert_eq!(out.len(), 40);
        out
    }
    #[test]
    fn front_mp4_next_box_offset_reports_end_of_an_overrunning_mdat() {
        // Non-faststart MP4: the `mdat` declares an extent far past the 4 MB front window, and the
        // `moov` follows it. The declared end of that first overrunning box is exactly where the next
        // top-level box (the trailing `moov`) starts.
        let mut buf = ftyp32_free8();
        buf.extend_from_slice(&1_000_000u32.to_be_bytes());
        buf.extend_from_slice(b"mdat");
        buf.extend_from_slice(&[0u8; 16]);
        assert_eq!(front_mp4_next_box_offset(&buf), Some(40 + 1_000_000));
    }
    #[test]
    fn front_mp4_next_box_offset_handles_64bit_largesize_mdat() {
        // A >4 GiB `mdat` uses size field 1 + a 64-bit largesize (which includes the 16-byte header).
        let mut buf = ftyp32_free8();
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(b"mdat");
        buf.extend_from_slice(&5_000_000_000u64.to_be_bytes());
        buf.extend_from_slice(&[0u8; 16]);
        assert_eq!(front_mp4_next_box_offset(&buf), Some(40 + 5_000_000_000));
    }
    #[test]
    fn front_mp4_next_box_offset_none_for_size_zero_or_no_overrun() {
        // A size-0 box runs "to EOF": there is no next top-level box to target.
        let mut size0 = ftyp32_free8();
        size0.extend_from_slice(&0u32.to_be_bytes());
        size0.extend_from_slice(b"mdat");
        size0.extend_from_slice(&[0u8; 16]);
        assert_eq!(front_mp4_next_box_offset(&size0), None);
        // Complete boxes only (nothing overruns the buffer) → None.
        let mut complete = ftyp32_free8();
        complete.extend(mp4_box(b"mdat", &[0u8; 16]));
        assert_eq!(front_mp4_next_box_offset(&complete), None);
        // An overrunning FRONT `moov` is the large-front-moov case (`front_moov_extent`) → None.
        let mut big_moov = ftyp32_free8();
        big_moov.extend_from_slice(&1_000_000u32.to_be_bytes());
        big_moov.extend_from_slice(b"moov");
        big_moov.extend_from_slice(&[0u8; 16]);
        assert_eq!(front_mp4_next_box_offset(&big_moov), None);
        // A box header split by the buffer boundary carries no usable extent → None.
        let mut split = ftyp32_free8();
        split.extend_from_slice(&[0, 0, 0]);
        assert_eq!(front_mp4_next_box_offset(&split), None);
    }
    #[test]
    fn overrun_classifies_under_fetch_vs_malformed() {
        assert_eq!(overrun_error(120, 100), ProbeError::Transient); // past the fetched buffer
        assert_eq!(overrun_error(80, 100), ProbeError::Corrupt); // within buffer, past a parent
        assert_eq!(overrun_error(100, 100), ProbeError::Corrupt); // exactly at end, not past
    }
    #[test]
    fn read_box_header_truncated_largesize_is_transient() {
        // size32 == 1 signals a 64-bit largesize, but only 12 of the 16 header bytes were fetched
        // — an under-fetch (truncated ranged read), so this must defer (Transient), not blacklist.
        let mut buf = vec![0u8; 12];
        buf[0..4].copy_from_slice(&1u32.to_be_bytes());
        buf[4..8].copy_from_slice(b"moov");
        assert_eq!(read_box_header(&buf, 0), Err(ProbeError::Transient));
    }
    #[test]
    fn read_box_header_truncated_8byte_header_is_transient() {
        // Fewer than the 8 bytes of a basic box header were fetched: an under-fetch, which must
        // defer (Transient), NOT accept-as-TracksNotFound (which would wrongly pass a truncated
        // read instead of retrying). Mirrors the largesize-truncation classification above.
        let buf = vec![0u8; 4];
        assert_eq!(read_box_header(&buf, 0), Err(ProbeError::Transient));
        // A header that starts mid-buffer and straddles the end is likewise an under-fetch.
        let buf = vec![0u8; 10];
        assert_eq!(read_box_header(&buf, 6), Err(ProbeError::Transient));
    }
    #[test]
    fn mp4_tracks_front_moov() {
        let bytes = mp4_with(&[(b"soun", packed("eng")), (b"subt", packed("ger"))]);
        let tracks = parse_mp4_tracks(&bytes).expect("parse").tracks;
        assert!(tracks
            .iter()
            .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("eng")));
        assert!(tracks
            .iter()
            .any(|t| t.kind == TrackKind::Subtitle && t.language.as_deref() == Some("ger")));
    }
    #[test]
    fn mp4_mdhd_version1_uses_64bit_language_offset() {
        // A version-1 (64-bit) mdhd puts the packed language at payload offset 32 (vs 20 for
        // version 0), because creation/modification/duration are 64-bit. The default `mdhd` helper
        // only builds version-0 boxes, so this exercises the `version == 1` branch of
        // `parse_mdhd_language` — the language must still be decoded correctly.
        let mut mdia = hdlr(b"soun");
        mdia.extend(mdhd_v1(packed("fre")));
        let mdia_box = mp4_box(b"mdia", &mdia);
        let trak = mp4_box(b"trak", &mdia_box);
        let moov = mp4_box(b"moov", &trak);
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        bytes.extend(moov);
        let tracks = parse_mp4_tracks(&bytes).expect("parse").tracks;
        assert!(
            tracks
                .iter()
                .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("fre")),
            "version-1 mdhd language must be read at the 64-bit offset (start + 32)"
        );
    }
    #[test]
    fn mp4_no_moov_is_tracks_not_found() {
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        bytes.extend(mp4_box(b"mdat", &[0u8; 16]));
        assert!(matches!(
            parse_mp4_tracks(&bytes),
            Err(ProbeError::TracksNotFound)
        ));
    }
    #[test]
    fn mp4_bad_box_size_is_corrupt() {
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        bytes.extend_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(b"moov");
        assert!(matches!(parse_mp4_tracks(&bytes), Err(ProbeError::Corrupt)));
    }
    #[test]
    fn mp4_largesize_overflow_is_corrupt() {
        // 64-bit largesize (size==1) set to u64::MAX must be rejected, never panic/overflow.
        let mut bytes = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(b"moov");
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(matches!(parse_mp4_tracks(&bytes), Err(ProbeError::Corrupt)));
    }
    #[test]
    fn detect_container_by_magic() {
        assert_eq!(
            detect_container(&mkv_with("eng", None)),
            Some(ContainerKind::Mkv)
        );
        assert_eq!(
            detect_container(&mp4_with(&[(b"soun", packed("eng"))])),
            Some(ContainerKind::Mp4)
        );
        assert_eq!(detect_container(b"RIFF\0\0\0\0AVI LIST"), None);
    }

    #[tokio::test]
    async fn probe_tracks_defers_on_a_truncated_front_read() {
        // A "successful" 206 whose body is shorter than the container magic (a transient origin
        // hiccup on a still-broken/lapsed file) must DEFER (Transient), not be classified Unsupported
        // (which acquire maps to Accept → Verified with no language check).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = b"\x1a\x45"; // 2 bytes — below the 8-byte container-magic minimum
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1/1000000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body).await;
                let _ = sock.flush().await;
            }
        });
        let url = format!("http://{}/", addr);
        let result = probe_tracks(&reqwest::Client::new(), &url).await;
        assert!(
            matches!(result, Err(ProbeError::Transient)),
            "a sub-magic front read must defer, not accept as Unsupported; got {result:?}"
        );
    }
    #[tokio::test]
    async fn probe_tracks_mkv_recovery_truncated_refetch_defers_not_corrupt() {
        // The MKV large-/pre-`Tracks` recovery issues a SECOND (larger) fetch to offset 0. The front
        // read already returned valid MKV magic, so a truncated recovery body is a transient CDN
        // hiccup, NOT a broken release — it must DEFER (Transient), never be classified `Corrupt`
        // (a 30-day blacklist of a valid file).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Front body: valid EBML header + a Segment whose pre-`Tracks` Void declares a ~5 MB extent
        // past the front window, so the front parse defers and `front_mkv_tracks_extent` reports an
        // in-cap recovery end (same shape as `front_mkv_tracks_extent_reports_a_pre_tracks_overrun`).
        let void = ebml_elem_sized(0xEC, 5_000_000, &[0u8; 4]);
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2]));
        audio.extend(ebml_elem(0x22B59C, b"eng"));
        let mut seg_payload = void;
        seg_payload.extend(ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio)));
        let segment = ebml_elem_sized(0x18538067, 8_000_000_000, &seg_payload);
        let mut front_body = ebml_elem(0x1A45DFA3, &[]);
        front_body.extend(segment);
        assert!(
            front_body.len() > 8,
            "front body must exceed the container magic"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 1st request (front read): serve the overrunning-but-valid front body.
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/9000000000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    front_body.len() - 1,
                    front_body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&front_body).await;
                let _ = sock.flush().await;
            }
            // 2nd request (recovery read): serve a truncated 4-byte body (a transient origin hiccup),
            // shorter than the front read — the guard must map this to Transient, not Corrupt.
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = b"\x1a\x45\xdf\xa3"; // 4 bytes — shorter than the front body
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/9000000000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body).await;
                let _ = sock.flush().await;
            }
        });
        let url = format!("http://{}/", addr);
        let result = probe_tracks(&reqwest::Client::new(), &url).await;
        assert!(
            matches!(result, Err(ProbeError::Transient)),
            "a truncated MKV recovery re-fetch must defer, not blacklist as Corrupt; got {result:?}"
        );
    }

    #[tokio::test]
    async fn probe_tracks_mkv_recovery_refetch_succeeds_and_returns_tracks() {
        // The HAPPY path of the MKV pre-`Tracks` recovery: the front read defers (a Void declares more
        // than the truncated front body carries), then the SECOND (larger) fetch returns the full body
        // whose Void payload is present, so the re-parse skips it and reads the eng audio track. Guards
        // the recovery orchestration's success case (only the extent computation + the defer case were
        // covered), which a wrong second-fetch window would silently break (defer-forever → blacklist).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2])); // TrackType = audio
        audio.extend(ebml_elem(0x22B59C, b"eng")); // Language
        let tracks = ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio));

        // Front body: a pre-`Tracks` Void DECLARING 5000 bytes but carrying only 4 — overruns the tiny
        // front buffer → the front parse defers, and front_mkv_tracks_extent reports an in-cap extent.
        let build = |void: Vec<u8>| {
            let mut seg = void;
            seg.extend(tracks.clone());
            let segment = ebml_elem_sized(0x18538067, 8_000_000_000, &seg);
            let mut body = ebml_elem(0x1A45DFA3, &[]);
            body.extend(segment);
            body
        };
        let front_body = build(ebml_elem_sized(0xEC, 5000, &[0u8; 4]));
        // Recovery body: the SAME structure with the Void's full 5000-byte payload present → parseable.
        let recovery_body = build(ebml_elem_sized(0xEC, 5000, &[0u8; 5000]));
        assert!(recovery_body.len() >= front_body.len());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for body in [front_body, recovery_body] {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/9000000000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len() - 1,
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.flush().await;
                }
            }
        });
        let url = format!("http://{}/", addr);
        let tracks = probe_tracks(&reqwest::Client::new(), &url)
            .await
            .expect("recovery re-fetch must yield tracks")
            .tracks;
        assert!(
            tracks
                .iter()
                .any(|t| matches!(t.kind, TrackKind::Audio) && t.language.as_deref() == Some("eng")),
            "the recovered probe must report the eng audio track, got {tracks:?}"
        );
    }

    #[tokio::test]
    async fn probe_tracks_mkv_recovery_still_past_the_cap_accepts_not_defers() {
        // The first overrunning pre-`Tracks` Void ends within the 8 MB recovery window, but a second
        // one runs past it, so `Tracks` is still out of reach after the recovery fetch. Every
        // re-probe would repeat the same two fetches, so this must accept as unknown
        // (`TracksNotFound`) rather than defer (`Transient`) until the verify deadline replaces a
        // possibly valid release.
        let mut audio = ebml_elem(0x83, &[2]);
        audio.extend(ebml_elem(0x22B59C, b"eng"));
        let mut seg = ebml_elem(0xEC, &vec![0u8; 5_000_000]);
        seg.extend(ebml_elem(0xEC, &vec![0u8; 4_000_000]));
        seg.extend(ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio)));
        let mut file = ebml_elem(0x1A45DFA3, &[]);
        file.extend(ebml_elem(0x18538067, &seg));
        assert!(file.len() > MAX_PROBE_FETCH);
        let (url, log) = serve_ranges_logged(file).await;
        let result = probe_tracks(&reqwest::Client::new(), &url).await;
        assert!(
            matches!(result, Err(ProbeError::TracksNotFound)),
            "Tracks past the full recovery window must accept as unknown, got {result:?}"
        );
        assert_eq!(
            log.lock().unwrap().as_slice(),
            [
                format!("bytes=0-{}", 4 * 1024 * 1024 - 1),
                format!("bytes=0-{}", MAX_PROBE_FETCH - 1),
            ],
            "the front read, then one recovery read of the full window"
        );
    }

    #[tokio::test]
    async fn probe_tracks_mkv_front_window_cutting_the_tracks_header_recovers() {
        // A pre-Tracks Void sized so the 4 MB front window ends 2 bytes into Tracks' id. Every front
        // read cuts the header at the same place, so the probe must make its recovery read and parse
        // Tracks from it rather than defer on every re-probe until the verify deadline blacklists a
        // valid release.
        const FRONT: usize = 4 * 1024 * 1024;
        let mut audio = ebml_elem(0x83, &[2]);
        audio.extend(ebml_elem(0x22B59C, b"eng"));
        let tracks = ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio));
        let build = |void_len: usize| {
            let mut seg = ebml_elem(0xEC, &vec![0u8; void_len]);
            seg.extend(tracks.clone());
            let mut file = ebml_elem(0x1A45DFA3, &[]);
            file.extend(ebml_elem(0x18538067, &seg));
            file
        };
        // Size the Void so Tracks starts 2 bytes before the window edge. Both Void lengths take a
        // 4-byte size vint, so one correction lands it.
        let first = FRONT - 64;
        let tracks_at = build(first).len() - tracks.len();
        let file = build(first + (FRONT - 2) - tracks_at);
        assert_eq!(
            file.len() - tracks.len(),
            FRONT - 2,
            "Tracks' id must straddle the window edge"
        );
        let (url, log) = serve_ranges_logged(file).await;
        let found = probe_tracks(&reqwest::Client::new(), &url)
            .await
            .expect("the recovery read must yield the tracks")
            .tracks;
        assert!(
            found
                .iter()
                .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("eng")),
            "the recovered probe must report the eng audio track, got {found:?}"
        );
        assert_eq!(
            log.lock().unwrap().as_slice(),
            [
                format!("bytes=0-{}", FRONT - 1),
                format!("bytes=0-{}", MAX_PROBE_FETCH - 1),
            ],
            "the front read, then one recovery read of the full window"
        );
    }

    #[tokio::test]
    async fn probe_tracks_mp4_recovery_refetch_succeeds_and_returns_tracks() {
        // The HAPPY path of the MP4 large-`moov` recovery (sibling of the MKV recovery success test):
        // a faststart MP4 whose front `moov` declares an extent PAST the front window makes
        // `parse_mp4_tracks(&front)` defer (Transient), so `probe_tracks` reads `front_moov_extent`
        // and issues ONE larger targeted fetch (`fetch_range(0, end - 1)`) covering the whole moov,
        // then re-parses. This drives that re-fetch + re-parse WIRING through an HTTP fixture — only
        // the `front_moov_extent` unit helper was covered — so an off-by-one in the `end - 1` window
        // or a wrong-offset fetch (which would defer forever and blacklist a valid file after the
        // verify deadline) is caught.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Full faststart MP4: ftyp + a front moov carrying an eng audio + ger subtitle track.
        let full = mp4_with(&[(b"soun", packed("eng")), (b"subt", packed("ger"))]);
        // Front body: the same MP4 with the moov's tail cut off — the moov header still DECLARES the
        // full size (which now overruns the shortened body), so the front parse defers and
        // `front_moov_extent` reports the full declared end (same shape as
        // `front_moov_extent_reports_declared_end_of_a_truncated_front_moov`).
        let mut front_body = full.clone();
        front_body.truncate(front_body.len() - 4);
        let recovery_body = full;
        assert!(
            front_body.len() > 8,
            "front body must exceed the container magic"
        );
        assert!(recovery_body.len() > front_body.len());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // 1st request (front read): the overrunning-but-valid truncated moov → defer.
            // 2nd request (recovery read): the full moov → parseable.
            for body in [front_body, recovery_body] {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/9000000000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len() - 1,
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.flush().await;
                }
            }
        });
        let url = format!("http://{}/", addr);
        let tracks = probe_tracks(&reqwest::Client::new(), &url)
            .await
            .expect("MP4 recovery re-fetch must yield tracks")
            .tracks;
        assert!(
            tracks
                .iter()
                .any(|t| matches!(t.kind, TrackKind::Audio) && t.language.as_deref() == Some("eng")),
            "the recovered probe must report the eng audio track, got {tracks:?}"
        );
        assert!(
            tracks
                .iter()
                .any(|t| matches!(t.kind, TrackKind::Subtitle)
                    && t.language.as_deref() == Some("ger")),
            "the recovered probe must report the ger subtitle track, got {tracks:?}"
        );
    }

    /// Read one HTTP request's headers from `sock` and return its `Range` header value ("" when
    /// absent), or `None` when the client went away first.
    async fn read_range_header(sock: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut req = Vec::new();
        let mut chunk = [0u8; 2048];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => req.extend_from_slice(&chunk[..n]),
            }
        }
        let req = String::from_utf8_lossy(&req).to_string();
        Some(
            req.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("range")
                        .then(|| v.trim().to_string())
                })
                .unwrap_or_default(),
        )
    }

    /// Serve `file` over HTTP honouring `Range` like a real CDN: `bytes=a-b` / `bytes=a-` /
    /// `bytes=-n` → `206` with `Content-Range` + exact `Content-Length`; a start at/past EOF → `416`.
    /// Returns the base URL plus a log of every `Range` header received (in arrival order).
    async fn serve_ranges_logged(
        file: Vec<u8>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::AsyncWriteExt;
        let file = std::sync::Arc::new(file);
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_log = log.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let file = file.clone();
                let log = server_log.clone();
                tokio::spawn(async move {
                    let Some(range) = read_range_header(&mut sock).await else {
                        return;
                    };
                    log.lock().unwrap().push(range.clone());
                    let len = file.len() as u64;
                    let spec = range.strip_prefix("bytes=").unwrap_or("");
                    let (a, b) = spec.split_once('-').unwrap_or(("", ""));
                    let (start, end) = if a.is_empty() {
                        let n: u64 = b.parse().unwrap_or(0);
                        (len.saturating_sub(n), len.saturating_sub(1))
                    } else {
                        let start: u64 = a.parse().unwrap_or(0);
                        let end = b
                            .parse::<u64>()
                            .unwrap_or(u64::MAX)
                            .min(len.saturating_sub(1));
                        (start, end)
                    };
                    if start >= len {
                        let head = format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.flush().await;
                        return;
                    }
                    let body = &file[start as usize..=end as usize];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.flush().await;
                });
            }
        });
        (format!("http://{}/", addr), log)
    }
    async fn serve_ranges(file: Vec<u8>) -> String {
        serve_ranges_logged(file).await.0
    }

    /// Serve `file` like a CDN that IGNORES `Range` (TorBox's can): every request gets `200 OK` and
    /// the object from byte 0, whatever range it asked for. `Content-Length` declares a multi-GB
    /// object, but only `file` is sent and the connection is then held open, so a client that tried
    /// to read the whole body would hang instead of returning. Returns the base URL plus a log of
    /// every `Range` header received.
    async fn serve_ignoring_range(
        file: Vec<u8>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::AsyncWriteExt;
        let file = std::sync::Arc::new(file);
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_log = log.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let file = file.clone();
                let log = server_log.clone();
                tokio::spawn(async move {
                    let Some(range) = read_range_header(&mut sock).await else {
                        return;
                    };
                    log.lock().unwrap().push(range);
                    let head = "HTTP/1.1 200 OK\r\nContent-Length: 9000000000\r\n\r\n";
                    if sock.write_all(head.as_bytes()).await.is_ok()
                        && sock.write_all(&file).await.is_ok()
                    {
                        let _ = sock.flush().await;
                    }
                    // Hold the connection (and the unsent rest of the "body") open.
                    std::future::pending::<()>().await;
                });
            }
        });
        (format!("http://{}/", addr), log)
    }

    /// Run a probe call under a deadline: one that waits for the rest of a body never sent hangs.
    async fn within_deadline<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(20), fut)
            .await
            .expect("the probe must not wait for the rest of a Range-ignoring 200 body")
    }

    #[tokio::test]
    async fn probe_tracks_reads_the_front_window_of_a_range_ignoring_200() {
        // TorBox's CDN may answer the offset-0 probe with `200 OK`, streaming the whole object.
        // `read_body` must accept that for the front read, keep the first 4 MB and drop the
        // connection, and the MKV parse then finds the Tracks inside that window. Requiring a `206`
        // here once made every TorBox probe defer forever.
        let mut audio = ebml_elem(0x83, &[2]);
        audio.extend(ebml_elem(0x22B59C, b"jpn"));
        let mut seg = ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio));
        // A 6 MB Void after Tracks, so the body runs well past the 4 MB window.
        seg.extend(ebml_elem(0xEC, &vec![0u8; 6 * 1024 * 1024]));
        let mut file = ebml_elem(0x1A45DFA3, &[]);
        file.extend(ebml_elem_sized(0x18538067, 8_000_000_000, &seg));
        let (url, log) = serve_ignoring_range(file).await;
        let tracks = within_deadline(probe_tracks(&reqwest::Client::new(), &url))
            .await
            .expect("a Range-ignoring 200 at offset 0 is a usable front read")
            .tracks;
        assert!(
            tracks
                .iter()
                .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("jpn")),
            "got {tracks:?}"
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec![format!("bytes=0-{}", 4 * 1024 * 1024 - 1)],
            "one front read, no recovery fetch"
        );
    }

    /// Serve `file` as [`serve_ranges_logged`] does, except that the request numbered `at` (from 0)
    /// is answered with `status` and no body.
    async fn serve_ranges_failing(file: Vec<u8>, at: usize, status: u16) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (upstream, _) = serve_ranges_logged(file).await;
        let upstream = upstream
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut n = 0;
            while let Ok((mut sock, _)) = listener.accept().await {
                let range = read_range_header(&mut sock).await.unwrap_or_default();
                if n == at {
                    let head = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                } else {
                    let mut up = tokio::net::TcpStream::connect(&upstream).await.unwrap();
                    let request = format!("GET / HTTP/1.1\r\nHost: cdn\r\nRange: {range}\r\n\r\n");
                    up.write_all(request.as_bytes()).await.unwrap();
                    let mut answer = Vec::new();
                    up.read_to_end(&mut answer).await.unwrap();
                    let _ = sock.write_all(&answer).await;
                }
                let _ = sock.flush().await;
                n += 1;
            }
        });
        format!("http://{addr}/")
    }

    /// A 429 says the CDN is throttling, and a 403, 404 or 410 speaks against the address. Any
    /// other failed fetch says nothing.
    #[tokio::test]
    async fn a_failed_fetch_tells_a_busy_cdn_and_a_refused_address_from_the_rest() {
        for (status, want) in [
            (429, ProbeError::Busy),
            (403, ProbeError::Refused),
            (404, ProbeError::Refused),
            (410, ProbeError::Refused),
            // Ruling 135 of the points plan: these are about the account.
            (401, ProbeError::NotReached),
            (402, ProbeError::NotReached),
            (416, ProbeError::Transient),
            (500, ProbeError::Transient),
            (503, ProbeError::Transient),
        ] {
            let url = serve_ranges_failing(mkv_with("eng", None), 0, status).await;
            let http = reqwest::Client::new();
            assert_eq!(probe_tracks(&http, &url).await, Err(want), "{status}");
            let url = serve_ranges_failing(mkv_with("eng", None), 0, status).await;
            assert_eq!(fetch_suffix(&http, &url, 64).await, Err(want), "{status}");
        }
        let nobody = crate::test_loopback::closed_port().base;
        let http = reqwest::Client::new();
        let unreached = Err(ProbeError::NotReached);
        assert_eq!(probe_tracks(&http, &nobody).await, unreached);
        assert_eq!(
            fetch_suffix(&http, &nobody, 64).await.map(|_| ()),
            Err(ProbeError::NotReached)
        );
    }

    /// An MP4 whose read of the `moov` at the end is refused is still read by its last bytes, and
    /// the answer is the one those give, so that a fetch's verdict on it stays what it was.
    #[tokio::test]
    async fn a_refused_read_of_a_trailing_moov_leaves_the_answer_to_the_suffix() {
        let with_ftyp = mp4_with(&[(b"soun", packed("eng"))]);
        let ftyp_len = u32::from_be_bytes(with_ftyp[0..4].try_into().unwrap()) as usize;
        let moov = with_ftyp[ftyp_len..].to_vec();
        let payload = 5 * 1024 * 1024;
        let file = non_faststart_mp4((8 + payload) as u32, payload, &moov);
        for status in [429, 403, 503] {
            let url = serve_ranges_failing(file.clone(), 1, status).await;
            let result = probe_tracks(&reqwest::Client::new(), &url).await;
            assert_eq!(result, Err(ProbeError::TracksNotFound), "{status}");
        }
    }

    #[tokio::test]
    async fn fetch_rejects_a_range_ignoring_200_away_from_offset_zero() {
        // A `200` carries the object from byte 0, so it is the right bytes only for a read that
        // starts there: the front window is kept, anything else is the wrong bytes → Transient.
        let file: Vec<u8> = (0..=255u8).cycle().take(64 * 1024).collect();
        let (url, _log) = serve_ignoring_range(file.clone()).await;
        let http = reqwest::Client::new();
        let front = within_deadline(fetch_range(&http, &url, 0, 99)).await;
        assert_eq!(front.as_deref(), Ok(&file[..100]));
        let mid = within_deadline(fetch_range(&http, &url, 100, 199)).await;
        assert_eq!(mid, Err(ProbeError::Transient));
        let tail = within_deadline(fetch_suffix(&http, &url, 1024)).await;
        assert_eq!(tail, Err(ProbeError::Transient));
    }

    #[tokio::test]
    async fn probe_tracks_non_faststart_mp4_behind_a_range_ignoring_200_defers() {
        // A non-faststart MP4 needs a read away from offset 0 (the trailing moov at the mdat's end,
        // then the suffix). Behind a CDN that ignores Range both come back as `200` with the head,
        // which must never be parsed as the moov: the probe defers (Transient) for a later retry.
        let with_ftyp = mp4_with(&[(b"soun", packed("eng"))]);
        let ftyp_len = u32::from_be_bytes(with_ftyp[0..4].try_into().unwrap()) as usize;
        let moov = with_ftyp[ftyp_len..].to_vec();
        let payload = 5 * 1024 * 1024;
        let file = non_faststart_mp4((8 + payload) as u32, payload, &moov);
        let (url, log) = serve_ignoring_range(file).await;
        let result = within_deadline(probe_tracks(&reqwest::Client::new(), &url)).await;
        assert_eq!(result, Err(ProbeError::Transient));
        let ranges = log.lock().unwrap().clone();
        let target = format!("bytes={}-", 40 + 8 + payload);
        assert!(
            ranges.iter().any(|r| r.starts_with(&target)),
            "the targeted trailing-moov read was attempted: {ranges:?}"
        );
        assert!(
            ranges.contains(&format!("bytes=-{}", 4 * 1024 * 1024)),
            "the suffix read was attempted: {ranges:?}"
        );
    }
    /// A non-faststart MP4: `ftyp` + `free` + an `mdat` whose header DECLARES `mdat_declared` bytes
    /// (header included) but carries `payload` zero bytes, followed by `trailer` (the `moov`, or
    /// nothing). The front 4 MB lands entirely inside the `mdat`.
    fn non_faststart_mp4(mdat_declared: u32, payload: usize, trailer: &[u8]) -> Vec<u8> {
        let mut file = ftyp32_free8();
        file.extend_from_slice(&mdat_declared.to_be_bytes());
        file.extend_from_slice(b"mdat");
        file.resize(file.len() + payload, 0);
        file.extend_from_slice(trailer);
        file
    }

    #[tokio::test]
    async fn probe_tracks_mp4_reads_trailing_moov_at_exact_offset() {
        // Non-faststart shape: ftyp, free, a 5 MiB mdat, then the moov at EOF. The 4 MB front read sees
        // no moov, and the 4 MB SUFFIX starts mid-mdat (not on a box boundary), so before the fix the
        // probe accepted as TracksNotFound without ever checking the language. The mdat's declared
        // end is the exact offset of the trailing moov → ONE targeted read there must yield tracks.
        let with_ftyp = mp4_with(&[(b"soun", packed("eng")), (b"subt", packed("ger"))]);
        let ftyp_len = u32::from_be_bytes(with_ftyp[0..4].try_into().unwrap()) as usize;
        let moov = with_ftyp[ftyp_len..].to_vec();
        assert_eq!(&moov[4..8], b"moov");
        let payload = 5 * 1024 * 1024;
        let file = non_faststart_mp4((8 + payload) as u32, payload, &moov);
        let url = serve_ranges(file).await;
        let tracks = probe_tracks(&reqwest::Client::new(), &url)
            .await
            .expect("a trailing moov at the mdat's declared end must be probed")
            .tracks;
        assert!(
            tracks
                .iter()
                .any(|t| t.kind == TrackKind::Audio && t.language.as_deref() == Some("eng")),
            "the trailing-moov probe must report the eng audio track, got {tracks:?}"
        );
        assert!(
            tracks
                .iter()
                .any(|t| t.kind == TrackKind::Subtitle && t.language.as_deref() == Some("ger")),
            "the trailing-moov probe must report the ger subtitle track, got {tracks:?}"
        );
    }

    #[tokio::test]
    async fn probe_tracks_mp4_trailing_moov_failure_falls_back_to_accept() {
        // The mdat declares a size running PAST EOF, so the targeted read at its declared end gets a
        // 416. That must fall back to the existing suffix attempt (zero tail → TracksNotFound = accept),
        // NEVER surface as Transient (which would defer and re-probe the same layout forever).
        let payload = 5 * 1024 * 1024;
        let declared = 64 * 1024 * 1024u32;
        let file = non_faststart_mp4(declared, payload, &[]);
        let (url, log) = serve_ranges_logged(file).await;
        let result = probe_tracks(&reqwest::Client::new(), &url).await;
        assert!(
            matches!(result, Err(ProbeError::TracksNotFound)),
            "a failed targeted trailing-moov read must fall back to accept, got {result:?}"
        );
        let target = format!("bytes={}-", 40 + declared as u64);
        let ranges = log.lock().unwrap().clone();
        assert!(
            ranges.iter().any(|r| r.starts_with(&target)),
            "the targeted read at the mdat's declared end must have been attempted: {ranges:?}"
        );
        assert!(
            ranges
                .iter()
                .any(|r| r == &format!("bytes=-{}", 4 * 1024 * 1024)),
            "the suffix fallback must still run after the targeted read fails: {ranges:?}"
        );
    }

    #[tokio::test]
    async fn probe_tracks_mp4_trailing_moov_over_cap_falls_back_to_accept() {
        // A trailing moov LARGER than the MAX_PROBE_FETCH window: the targeted read parses as a
        // truncated moov (Transient). That must fall back to the suffix path (accept), not defer — a
        // re-probe would read the same window and defer forever.
        let payload = 5 * 1024 * 1024;
        let mut huge_moov = (9 * 1024 * 1024u32).to_be_bytes().to_vec();
        huge_moov.extend_from_slice(b"moov");
        huge_moov.extend_from_slice(&[0u8; 64]);
        let file = non_faststart_mp4((8 + payload) as u32, payload, &huge_moov);
        let url = serve_ranges(file).await;
        let result = probe_tracks(&reqwest::Client::new(), &url).await;
        assert!(
            matches!(result, Err(ProbeError::TracksNotFound)),
            "an over-cap trailing moov must fall back to accept, got {result:?}"
        );
    }

    #[test]
    fn verify_audio_original_and_subtitle_rules() {
        let tracks = vec![
            Track {
                kind: TrackKind::Audio,
                language: Some("jpn".into()),
                assumed: false,
                ..Default::default()
            },
            Track {
                kind: TrackKind::Subtitle,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            },
        ];
        let req = LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::Lang("eng".into()),
            original_language: Some("jpn".into()),
            spoken_languages: vec![],
        };
        assert_eq!(verify(&tracks, &req), Verify::Pass);
        let req2 = LangReq {
            audio: AudioReq::Lang("eng".into()),
            subtitle: SubReq::None,
            original_language: None,
            spoken_languages: vec![],
        };
        assert_eq!(verify(&tracks, &req2), Verify::FailAudio);
        let req3 = LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::Lang("ger".into()),
            original_language: Some("jpn".into()),
            spoken_languages: vec![],
        };
        assert_eq!(verify(&tracks, &req3), Verify::FailSubtitle);
        assert_eq!(verify(&[], &req), Verify::Inconclusive);
    }

    #[test]
    fn verify_untagged_audio_is_not_rejected() {
        // Audio with no determinable language (e.g. MP4 with und/missing mdhd) is inconclusive,
        // not a BadAudio rejection — a correct-but-untagged release must not be dropped.
        let tracks = vec![
            Track {
                kind: TrackKind::Video,
                language: None,
                assumed: false,
                ..Default::default()
            },
            Track {
                kind: TrackKind::Audio,
                language: None,
                assumed: false,
                ..Default::default()
            },
        ];
        let req = LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            original_language: Some("eng".into()),
            spoken_languages: vec![],
        };
        assert_eq!(verify(&tracks, &req), Verify::Pass);
    }

    #[test]
    fn mkv_und_and_empty_language_are_inconclusive_not_a_wrong_match() {
        // A present `und` (ISO-639 undetermined) or empty Language element must resolve to None
        // (inconclusive — like an MP4 untagged track), NOT a positively-tagged wrong language and
        // NOT the "eng" default. Otherwise a (very common) und-tagged MKV release is wrongly
        // rejected as wrong-language, asymmetric with the MP4 path.
        let bytes = mkv_with("und", Some(""));
        let tracks = parse_mkv_tracks(&bytes).expect("parse").tracks;
        let audio = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .expect("audio");
        assert_eq!(
            audio.language, None,
            "und audio must be inconclusive (None), not Some(\"und\") or \"eng\""
        );
        let sub = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Subtitle)
            .expect("sub");
        assert_eq!(
            sub.language, None,
            "empty subtitle language must be inconclusive (None)"
        );
        // An eng-audio requirement must NOT reject a release whose only audio is `und`.
        let req = LangReq {
            audio: AudioReq::Lang("eng".into()),
            subtitle: SubReq::None,
            original_language: None,
            spoken_languages: vec![],
        };
        assert_ne!(
            verify(&tracks, &req),
            Verify::FailAudio,
            "und audio must be inconclusive, never a wrong-language rejection"
        );
    }

    #[test]
    fn mkv_absent_language_element_defaults_to_eng() {
        // Matroska spec: a track that OMITS the Language element is "eng" (distinct from a present
        // `und`, which is inconclusive — see the test above).
        let mut audio = Vec::new();
        audio.extend(ebml_elem(0x83, &[2])); // audio track type, NO Language element
        let tracks_inner = ebml_elem(0xAE, &audio);
        let tracks_elem = ebml_elem(0x1654AE6B, &tracks_inner);
        let segment = ebml_elem(0x18538067, &tracks_elem);
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);
        let tracks = parse_mkv_tracks(&bytes).expect("parse").tracks;
        let audio = tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .expect("audio");
        assert_eq!(
            audio.language.as_deref(),
            Some("eng"),
            "an absent Language element defaults to eng (Matroska spec)"
        );
    }

    /// The one track of an MKV whose audio TrackEntry carries the given `Language` and
    /// `LanguageBCP47` elements (each omitted when `None`).
    fn mkv_audio_track(legacy: Option<&str>, bcp47: Option<&str>) -> Track {
        let mut audio = ebml_elem(0x83, &[2]);
        if let Some(l) = legacy {
            audio.extend(ebml_elem(0x22B59C, l.as_bytes()));
        }
        if let Some(l) = bcp47 {
            audio.extend(ebml_elem(0x22B59D, l.as_bytes()));
        }
        let segment = ebml_elem(0x18538067, &ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio)));
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);
        let tracks = parse_mkv_tracks(&bytes).expect("parse").tracks;
        assert_eq!(tracks.len(), 1);
        tracks[0].clone()
    }

    /// The language of [`mkv_audio_track`]'s track.
    fn mkv_audio_language(legacy: Option<&str>, bcp47: Option<&str>) -> Option<String> {
        mkv_audio_track(legacy, bcp47).language
    }

    fn audio_track(language: Option<&str>, assumed: bool) -> Track {
        Track {
            kind: TrackKind::Audio,
            language: language.map(str::to_string),
            assumed,
            ..Default::default()
        }
    }

    #[test]
    fn an_mkv_track_with_no_language_element_is_assumed_english() {
        assert_eq!(mkv_audio_track(None, None), audio_track(Some("eng"), true));
    }

    #[test]
    fn an_mkv_track_tagged_eng_is_stated() {
        let stated = audio_track(Some("eng"), false);
        assert_eq!(mkv_audio_track(Some("eng"), None), stated);
        // Either language element states it.
        let stated = audio_track(Some("en"), false);
        assert_eq!(mkv_audio_track(None, Some("en")), stated);
    }

    #[test]
    fn an_mkv_track_tagged_und_is_neither() {
        let neither = audio_track(None, false);
        assert_eq!(mkv_audio_track(Some("und"), None), neither);
        assert_eq!(mkv_audio_track(None, Some("und")), neither);
    }

    // ── the video ────────────────────────────────────────────────────────────

    /// A Dolby Vision configuration record of `profile` whose other picture is `compatible` (its
    /// `dv_bl_signal_compatibility_id`, 0 for none).
    fn dolby_vision(profile: u8, compatible: u8) -> Vec<u8> {
        let mut record = vec![1, 0, profile << 1, 0b0011_0101, compatible << 4];
        record.extend([0; 19]);
        record
    }

    /// The children of an MKV's `Video` element for an image of `width` by `height`, with the
    /// transfer in its `Colour` when one is given.
    fn mkv_image(width: u16, height: u16, transfer: Option<u8>) -> Vec<u8> {
        let mut video = ebml_elem(0xB0, &width.to_be_bytes());
        video.extend(ebml_elem(0xBA, &height.to_be_bytes()));
        if let Some(transfer) = transfer {
            // MatrixCoefficients, then TransferCharacteristics.
            let mut colour = ebml_elem(0x55B1, &[9]);
            colour.extend(ebml_elem(0x55BA, &[transfer]));
            video.extend(ebml_elem(0x55B0, &colour));
        }
        video
    }

    /// An MKV's `BlockAdditionMapping` of the type `kind`, holding `extra`.
    fn mkv_mapping(kind: &[u8], extra: &[u8]) -> Vec<u8> {
        let mut mapping = ebml_elem(0x41E7, kind);
        mapping.extend(ebml_elem(0x41ED, extra));
        ebml_elem(0x41E4, &mapping)
    }

    /// A video TrackEntry's payload: the codec, the children of its `Video` element and what
    /// follows.
    fn mkv_video_track(codec: &str, video: &[u8], after: &[u8]) -> Vec<u8> {
        let mut entry = ebml_elem(0x83, &[1]);
        entry.extend(ebml_elem(0x86, codec.as_bytes()));
        entry.extend(ebml_elem(0xE0, video));
        entry.extend_from_slice(after);
        entry
    }

    /// An MKV with the video tracks `videos` and then one sound track in Japanese.
    fn mkv_with_videos(videos: &[Vec<u8>]) -> Vec<u8> {
        let mut sound = ebml_elem(0x83, &[2]);
        sound.extend(ebml_elem(0x22B59C, b"jpn"));
        let tracks: Vec<u8> = videos
            .iter()
            .chain([&sound])
            .flat_map(|entry| ebml_elem(0xAE, entry))
            .collect();
        let mut file = ebml_elem(0x1A45DFA3, &[]);
        file.extend(ebml_elem(0x18538067, &ebml_elem(0x1654AE6B, &tracks)));
        file
    }

    /// An MP4 sample entry of the type `kind` for an image of `width` by `height`, with the boxes
    /// `children`.
    fn mp4_sample_entry(kind: &[u8; 4], width: u16, height: u16, children: &[u8]) -> Vec<u8> {
        let mut entry = vec![0; 24];
        entry.extend(width.to_be_bytes());
        entry.extend(height.to_be_bytes());
        entry.extend([0; 50]);
        entry.extend_from_slice(children);
        mp4_box(kind, &entry)
    }

    /// An MP4 `colr` box of the type `kind` with the transfer `transfer`.
    fn colr(kind: &[u8; 4], transfer: u16) -> Vec<u8> {
        let mut colour = kind.to_vec();
        colour.extend([0, 9]);
        colour.extend(transfer.to_be_bytes());
        colour.extend([0, 9, 0]);
        mp4_box(b"colr", &colour)
    }

    /// An MP4 `stsd` with one sample entry, `entry`.
    fn stsd(entry: &[u8]) -> Vec<u8> {
        let mut table = vec![0, 0, 0, 0, 0, 0, 0, 1];
        table.extend_from_slice(entry);
        mp4_box(b"stsd", &table)
    }

    /// An MP4 with a video track for each of `tables`, its `stsd`, and then one sound track in
    /// Japanese.
    fn mp4_with_videos(tables: &[Vec<u8>]) -> Vec<u8> {
        let mut moov = Vec::new();
        for table in tables {
            let mut media = hdlr(b"vide");
            media.extend(mdhd(packed("und")));
            media.extend(mp4_box(b"minf", &mp4_box(b"stbl", table)));
            moov.extend(mp4_box(b"trak", &mp4_box(b"mdia", &media)));
        }
        moov.extend(trak(b"soun", packed("jpn")));
        let mut file = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        file.extend(mp4_box(b"moov", &moov));
        file
    }

    /// Whether the tracks of a file of [`mkv_with_videos`] or [`mp4_with_videos`] with one video
    /// were read.
    fn tracks_were_read(probed: &Probed) -> bool {
        probed.tracks.len() == 2
            && probed.tracks[0].kind == TrackKind::Video
            && probed.tracks[1] == audio_track(Some("jpn"), false)
    }

    /// The transfer and the Dolby Vision record of a file, each when it has one, and the picture
    /// they say.
    type PictureCase = (Option<u8>, Option<(u8, u8)>, Option<Picture>);

    fn picture_cases() -> Vec<PictureCase> {
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10, Hdr10, Hlg, Sdr};
        vec![
            (Some(1), None, Some(Sdr)),
            (Some(4), None, Some(Sdr)),
            (Some(5), None, Some(Sdr)),
            (Some(6), None, Some(Sdr)),
            (Some(7), None, Some(Sdr)),
            (Some(8), None, Some(Sdr)),
            (Some(11), None, Some(Sdr)),
            (Some(13), None, Some(Sdr)),
            (Some(14), None, Some(Sdr)),
            (Some(15), None, Some(Sdr)),
            (Some(16), None, Some(Hdr10)),
            (Some(18), None, Some(Hlg)),
            // Unspecified, and a transfer no kind stands for.
            (Some(2), None, None),
            (Some(17), None, None),
            // Profiles 5, 7, 8.1 and 8.4, with the transfer their other picture has.
            (Some(2), Some((5, 0)), Some(DolbyVisionOnly)),
            (Some(16), Some((7, 6)), Some(DolbyVisionWithHdr10)),
            (Some(16), Some((8, 1)), Some(DolbyVisionWithHdr10)),
            (Some(18), Some((8, 4)), Some(DolbyVisionWithHdr10)),
            (None, Some((8, 1)), Some(DolbyVisionWithHdr10)),
        ]
    }

    #[test]
    fn an_mkv_says_its_codec_picture_and_size() {
        for (transfer, dolby, picture) in picture_cases() {
            let case = format!("{transfer:?} {dolby:?}");
            let kind = if dolby == Some((5, 0)) {
                b"dvcC"
            } else {
                b"dvvC"
            };
            // A mapping for HDR10+ (type 4) comes first and says nothing here.
            let mut after = mkv_mapping(&[4], &[0xB5, 0, 0x3C]);
            if let Some((profile, compatible)) = dolby {
                after.extend(mkv_mapping(kind, &dolby_vision(profile, compatible)));
            }
            let image = mkv_image(3840, 1600, transfer);
            let file = mkv_with_videos(&[mkv_video_track("V_MPEGH/ISO/HEVC", &image, &after)]);
            let probed = parse_mkv_tracks(&file).expect("parse");
            let video = Video {
                codec: Some(Codec::Hevc),
                picture,
                width: 3840,
                height: 1600,
                ..Default::default()
            };
            assert_eq!(probed.video, video, "{case}");
            assert!(tracks_were_read(&probed), "{case}");
        }
        for (id, codec) in [
            ("V_MPEGH/ISO/HEVC", Some(Codec::Hevc)),
            ("V_AV1", Some(Codec::Av1)),
            ("V_AV1\0", Some(Codec::Av1)),
            ("V_MPEG4/ISO/AVC", Some(Codec::H264)),
            ("V_VP9", Some(Codec::Another)),
            ("V_MPEG4/ISO/ASP", Some(Codec::Another)),
            ("", None),
        ] {
            let track = mkv_video_track(id, &mkv_image(1920, 1080, None), &[]);
            let probed = parse_mkv_tracks(&mkv_with_videos(&[track])).expect("parse");
            assert_eq!(probed.video.codec, codec, "{id}");
        }
    }

    #[test]
    fn an_mp4_does_too() {
        for (transfer, dolby, picture) in picture_cases() {
            let case = format!("{transfer:?} {dolby:?}");
            let mut children = mp4_box(b"hvcC", &[1; 23]);
            if let Some(transfer) = transfer {
                children.extend(colr(b"nclx", transfer.into()));
            }
            if let Some((profile, compatible)) = dolby {
                let kind = if profile < 8 { b"dvcC" } else { b"dvvC" };
                children.extend(mp4_box(kind, &dolby_vision(profile, compatible)));
            }
            let table = stsd(&mp4_sample_entry(b"hvc1", 3840, 1600, &children));
            let probed = parse_mp4_tracks(&mp4_with_videos(&[table])).expect("parse");
            let video = Video {
                codec: Some(Codec::Hevc),
                picture,
                width: 3840,
                height: 1600,
                ..Default::default()
            };
            assert_eq!(probed.video, video, "{case}");
            assert!(tracks_were_read(&probed), "{case}");
        }
        for (kind, codec) in [
            (b"hvc1", Codec::Hevc),
            (b"hev1", Codec::Hevc),
            (b"dvh1", Codec::Hevc),
            (b"dvhe", Codec::Hevc),
            (b"av01", Codec::Av1),
            (b"dav1", Codec::Av1),
            (b"avc1", Codec::H264),
            (b"avc3", Codec::H264),
            (b"vp09", Codec::Another),
            (b"mp4v", Codec::Another),
        ] {
            let table = stsd(&mp4_sample_entry(kind, 1920, 1080, &[]));
            let probed = parse_mp4_tracks(&mp4_with_videos(&[table])).expect("parse");
            assert_eq!(probed.video.codec, Some(codec), "{kind:?}");
        }
        // A colour profile holds no transfer.
        let table = stsd(&mp4_sample_entry(b"avc1", 1920, 1080, &colr(b"prof", 16)));
        let probed = parse_mp4_tracks(&mp4_with_videos(&[table])).expect("parse");
        assert_eq!(probed.video.picture, None);
    }

    /// A cover is left out however large it is, and of two real tracks the one with the most pixels
    /// is the video: the second layer of Dolby Vision profile 7 is a smaller track of its own.
    #[test]
    fn a_cover_picture_is_not_the_video() {
        let film = |w, h| mkv_video_track("V_MPEGH/ISO/HEVC", &mkv_image(w, h, Some(16)), &[]);
        for cover in ["V_MJPEG", "V_PNG"] {
            let cover = mkv_video_track(cover, &mkv_image(4000, 6000, Some(13)), &[]);
            let file = mkv_with_videos(&[cover, film(1920, 1080), film(3840, 2160)]);
            let video = parse_mkv_tracks(&file).expect("parse").video;
            assert_eq!((video.width, video.height), (3840, 2160));
            assert_eq!(video.codec, Some(Codec::Hevc));
        }
        let only_a_cover = mkv_video_track("V_MJPEG", &mkv_image(600, 900, None), &[]);
        let probed = parse_mkv_tracks(&mkv_with_videos(&[only_a_cover])).expect("parse");
        assert_eq!(probed.video, Video::default());

        let film = |w, h| stsd(&mp4_sample_entry(b"hvc1", w, h, &[]));
        for cover in [b"jpeg", b"png "] {
            let cover = stsd(&mp4_sample_entry(cover, 4000, 6000, &[]));
            let file = mp4_with_videos(&[cover, film(1920, 1080), film(3840, 2160)]);
            let video = parse_mp4_tracks(&file).expect("parse").video;
            assert_eq!((video.width, video.height), (3840, 2160));
            assert_eq!(video.codec, Some(Codec::Hevc));
        }
        // Of two of one size, the first.
        let two = [b"hvc1", b"avc1"].map(|k| stsd(&mp4_sample_entry(k, 1920, 1080, &[])));
        let video = parse_mp4_tracks(&mp4_with_videos(&two)).expect("parse");
        assert_eq!(video.video.codec, Some(Codec::Hevc));
    }

    #[test]
    fn a_track_with_no_colour_says_nothing_of_its_picture() {
        let video = Video {
            codec: Some(Codec::H264),
            picture: None,
            width: 1920,
            height: 802,
            ..Default::default()
        };
        let track = mkv_video_track("V_MPEG4/ISO/AVC", &mkv_image(1920, 802, None), &[]);
        let probed = parse_mkv_tracks(&mkv_with_videos(&[track])).expect("parse");
        assert_eq!(probed.video, video);
        let table = stsd(&mp4_sample_entry(b"avc1", 1920, 802, &[]));
        let probed = parse_mp4_tracks(&mp4_with_videos(&[table])).expect("parse");
        assert_eq!(probed.video, video);
    }

    /// Whatever is wrong inside the description of a video, the languages of the file are read, and
    /// nothing is said of the video. A second video that can be read does not stand in for it.
    #[test]
    fn a_cut_or_broken_video_element_leaves_the_languages_read() {
        let hevc = |video: &[u8], after: &[u8]| mkv_video_track("V_MPEGH/ISO/HEVC", video, after);
        let image = mkv_image(3840, 2160, Some(16));
        let broken_mkv = [
            (
                "a width longer than the element",
                hevc(&[0xB0, 0x88, 7], &[]),
            ),
            ("a header cut after its id", hevc(&[0xB0], &[])),
            ("an id cut in two", hevc(&[0x55], &[])),
            ("no size", hevc(&[0xB0, 0], &[])),
            ("an id too wide", hevc(&[0x08, 0x81, 0], &[])),
            ("an element of unknown size", hevc(&[0xB0, 0xFF, 1], &[])),
            (
                "a width of nine bytes",
                hevc(&ebml_elem(0xB0, &[0, 0, 0, 0, 0, 0, 0, 7, 8]), &[]),
            ),
            (
                "a width past 32 bits",
                hevc(&ebml_elem(0xB0, &[1, 0, 0, 0, 0]), &[]),
            ),
            (
                "a transfer longer than its colour",
                hevc(&ebml_elem(0x55B0, &[0x55, 0xBA, 0x84, 16]), &[]),
            ),
            (
                "a Dolby Vision record of four bytes",
                hevc(&image, &mkv_mapping(b"dvcC", &dolby_vision(8, 1)[..4])),
            ),
            (
                "a mapping cut in two",
                hevc(&image, &ebml_elem(0x41E4, &[0x41, 0xE7, 0x84, b'd'])),
            ),
        ];
        for (case, broken) in broken_mkv {
            let probed = parse_mkv_tracks(&mkv_with_videos(std::slice::from_ref(&broken)));
            let probed = probed.expect(case);
            assert!(tracks_were_read(&probed), "{case}");
            assert_eq!(probed.video, Video::default(), "{case}");

            let sound = hevc(&mkv_image(640, 360, Some(1)), &[]);
            let probed = parse_mkv_tracks(&mkv_with_videos(&[broken, sound])).expect(case);
            assert_eq!(probed.tracks.len(), 3, "{case}");
            assert_eq!(probed.video, Video::default(), "{case}");
        }

        let entry = |children: &[u8]| mp4_sample_entry(b"hvc1", 3840, 2160, children);
        let overrunning = |kind: &[u8; 4]| {
            let mut declared = 400u32.to_be_bytes().to_vec();
            declared.extend_from_slice(kind);
            declared.extend([0; 24]);
            declared
        };
        let broken_mp4 = [
            ("a table that overruns its parent", overrunning(b"stsd")),
            ("a table cut in its head", mp4_box(b"stsd", &[0; 3])),
            (
                "an entry that overruns the table",
                stsd(&overrunning(b"hvc1")),
            ),
            (
                "an entry too short for a size",
                stsd(&mp4_box(b"hvc1", &[0; 26])),
            ),
            (
                "a child that overruns the entry",
                stsd(&entry(&overrunning(b"colr"))),
            ),
            (
                "a child smaller than its head",
                stsd(&entry(&[0, 0, 0, 3, b'c', b'o', b'l', b'r'])),
            ),
            (
                "a colour cut before its transfer",
                stsd(&entry(&mp4_box(b"colr", b"nclx\0\x09\0"))),
            ),
            (
                "a Dolby Vision record of four bytes",
                stsd(&entry(&mp4_box(b"dvvC", &dolby_vision(8, 1)[..4]))),
            ),
        ];
        for (case, broken) in broken_mp4 {
            let file = mp4_with_videos(std::slice::from_ref(&broken));
            let probed = parse_mp4_tracks(&file).expect(case);
            assert!(tracks_were_read(&probed), "{case}");
            assert_eq!(probed.video, Video::default(), "{case}");

            let sound = stsd(&mp4_sample_entry(b"avc1", 640, 360, &[]));
            let probed = parse_mp4_tracks(&mp4_with_videos(&[broken, sound])).expect(case);
            assert_eq!(probed.tracks.len(), 3, "{case}");
            assert_eq!(probed.video, Video::default(), "{case}");
        }
    }

    /// The bytes come from outside: no value of any byte, and no cut, makes the parse panic or loop.
    #[test]
    fn no_changed_byte_and_no_cut_stops_the_parse() {
        let dolby = mkv_mapping(b"dvvC", &dolby_vision(8, 1));
        let image = mkv_image(3840, 2160, Some(16));
        let mkv = mkv_with_videos(&[mkv_video_track("V_MPEGH/ISO/HEVC", &image, &dolby)]);
        let mut children = colr(b"nclx", 16);
        children.extend(mp4_box(b"dvvC", &dolby_vision(8, 1)));
        let mp4 = mp4_with_videos(&[stsd(&mp4_sample_entry(b"hvc1", 3840, 2160, &children))]);
        type Parse = fn(&[u8]) -> Result<Probed, ProbeError>;
        for (file, parse) in [(mkv, parse_mkv_tracks as Parse), (mp4, parse_mp4_tracks)] {
            let whole = parse(&file).expect("parse").video;
            assert_eq!(whole.picture, Some(Picture::DolbyVisionWithHdr10));
            change_each_byte(&file, parse);
        }
        let mkv = mkv_with_sounds(&[("A_DTS", Some(&mkv_audio(Some(6))))]);
        let entries = [
            mp4_sound_entry(b"ec-3", 2, &dec3(7, true, Some(2), &[1, 16])),
            mp4_sound_entry(b"ac-3", 2, &dac3(7, true)),
            mp4_sound_entry(b"mp4a", 2, &esds(0x40, &aac(2, 6))),
        ];
        let mp4 = mp4_with_sounds(&entries.map(|entry| stsd(&entry)));
        for (file, parse) in [(mkv, parse_mkv_tracks as Parse), (mp4, parse_mp4_tracks)] {
            assert!(parse(&file).expect("parse").tracks[0].format.is_some());
            change_each_byte(&file, parse);
        }
    }

    /// Parse `file` cut at each of its bytes, and with each of them changed.
    fn change_each_byte(file: &[u8], parse: fn(&[u8]) -> Result<Probed, ProbeError>) {
        for at in 0..file.len() {
            let _ = parse(&file[..at]);
            for value in [0, 1, 0x40, 0x7F, 0x80, 0xFF] {
                let mut changed = file.to_vec();
                changed[at] = value;
                let _ = parse(&changed);
            }
        }
    }

    // ── the sound ────────────────────────────────────────────────────────────

    /// An MKV whose sound tracks, all in Japanese, have the codecs and the children of the `Audio`
    /// element given, with no such element for `None`.
    fn mkv_with_sounds(sounds: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let tracks: Vec<u8> = sounds
            .iter()
            .flat_map(|(codec, audio)| {
                let mut entry = ebml_elem(0x83, &[2]);
                entry.extend(ebml_elem(0x22B59C, b"jpn"));
                entry.extend(ebml_elem(0x86, codec.as_bytes()));
                entry.extend(audio.map_or(vec![], |audio| ebml_elem(0xE1, audio)));
                ebml_elem(0xAE, &entry)
            })
            .collect();
        let mut file = ebml_elem(0x1A45DFA3, &[]);
        file.extend(ebml_elem(0x18538067, &ebml_elem(0x1654AE6B, &tracks)));
        file
    }

    /// The children of an MKV's `Audio` element: its sampling frequency, and its channels when they
    /// are given.
    fn mkv_audio(channels: Option<u8>) -> Vec<u8> {
        let mut audio = ebml_elem(0xB5, &48_000f32.to_be_bytes());
        if let Some(channels) = channels {
            audio.extend(ebml_elem(0x9F, &[channels]));
        }
        audio
    }

    /// The format and the channels of each track.
    fn sounds(probed: &Probed) -> Vec<(Option<Sound>, Option<u32>)> {
        let read = |t: &Track| (t.format, t.channels);
        probed.tracks.iter().map(read).collect()
    }

    #[test]
    fn an_mkv_says_the_format_and_the_channels_of_its_sound() {
        use Sound::{Aac, Another, Dd, DdPlus, Dts, DtsHdMa, Lossless, TrueHd};
        for (id, format) in [
            ("A_AC3", Some(Dd)),
            ("A_AC3\0", Some(Dd)),
            ("A_AC3/BSID9", Some(Dd)),
            ("A_EAC3", Some(DdPlus)),
            ("A_TRUEHD", Some(TrueHd)),
            ("A_DTS", Some(Dts)),
            ("A_DTS/EXPRESS", Some(Dts)),
            ("A_DTS/LOSSLESS", Some(DtsHdMa)),
            ("A_AAC", Some(Aac)),
            ("A_AAC/MPEG4/LC", Some(Aac)),
            ("A_AAC/MPEG2/LC/SBR", Some(Aac)),
            ("A_FLAC", Some(Lossless)),
            ("A_ALAC", Some(Lossless)),
            ("A_PCM/INT/LIT", Some(Lossless)),
            ("A_PCM/FLOAT/IEEE", Some(Lossless)),
            ("A_OPUS", Some(Another)),
            ("A_VORBIS", Some(Another)),
            ("A_MPEG/L3", Some(Another)),
            // What these hold stands in another field.
            ("A_MS/ACM", None),
            ("A_QUICKTIME", None),
            ("", None),
        ] {
            let file = mkv_with_sounds(&[(id, Some(&mkv_audio(Some(6))))]);
            let probed = parse_mkv_tracks(&file).expect("parse");
            assert_eq!(sounds(&probed), [(format, Some(6))], "{id}");
            assert_eq!(probed.tracks[0].language.as_deref(), Some("jpn"), "{id}");
        }
        // Each track has its own, and one that leaves its channels out has one, as the format says.
        let file = mkv_with_sounds(&[
            ("A_TRUEHD", Some(&mkv_audio(Some(8)))),
            ("A_AAC", Some(&mkv_audio(None))),
            ("A_AC3", None),
        ]);
        let probed = parse_mkv_tracks(&file).expect("parse");
        let each = [
            (Some(TrueHd), Some(8)),
            (Some(Aac), Some(1)),
            (Some(Dd), None),
        ];
        assert_eq!(sounds(&probed), each);

        // No other track has either.
        let mut film = mkv_audio(Some(2));
        film.extend(mkv_image(1920, 1080, None));
        let video = mkv_video_track("V_AV1", &film, &ebml_elem(0xE1, &mkv_audio(Some(2))));
        let probed = parse_mkv_tracks(&mkv_with_videos(&[video])).expect("parse");
        assert_eq!(sounds(&probed), [(None, None); 2]);
    }

    /// An MP4 sample entry of the type `kind` for a sound of `count` channels, with the boxes
    /// `children`.
    fn mp4_sound_entry(kind: &[u8; 4], count: u16, children: &[u8]) -> Vec<u8> {
        let mut entry = vec![0; 16];
        entry.extend(count.to_be_bytes());
        entry.extend([0, 16, 0, 0, 0, 0, 0xBB, 0x80, 0, 0]);
        entry.extend_from_slice(children);
        mp4_box(kind, &entry)
    }

    /// An MP4 with a sound track in Japanese for each of `tables`, its `stsd`.
    fn mp4_with_sounds(tables: &[Vec<u8>]) -> Vec<u8> {
        let mut moov = Vec::new();
        for table in tables {
            let mut media = hdlr(b"soun");
            media.extend(mdhd(packed("jpn")));
            media.extend(mp4_box(b"minf", &mp4_box(b"stbl", table)));
            moov.extend(mp4_box(b"trak", &mp4_box(b"mdia", &media)));
        }
        let mut file = mp4_box(b"ftyp", b"isom\0\0\0\0isom");
        file.extend(mp4_box(b"moov", &moov));
        file
    }

    /// The box of a DD track with the coding mode `acmod`, and a channel for low sounds or none.
    fn dac3(acmod: u8, low: bool) -> Vec<u8> {
        let second = acmod << 3 | u8::from(low) << 2 | 1;
        mp4_box(b"dac3", &[0x10, second, 0xE0])
    }

    /// The box of a DD+ track, whose further channels are at `more`, and `after` it.
    fn dec3(acmod: u8, low: bool, more: Option<u16>, after: &[u8]) -> Vec<u8> {
        let mut config = vec![0x18, 0, 0x20, acmod << 1 | u8::from(low)];
        match more {
            Some(more) => config.extend((1 << 9 | more).to_be_bytes()),
            None => config.push(0),
        }
        config.extend_from_slice(after);
        mp4_box(b"dec3", &config)
    }

    /// The `esds` of an MPEG-4 sound track of the type `object` with the decoder's own
    /// configuration `config`. Its lengths are written in four bytes, as many programs write them.
    fn esds(object: u8, config: &[u8]) -> Vec<u8> {
        let descriptor = |tag: u8, payload: &[u8]| {
            let mut out = vec![tag, 0x80, 0x80, 0x80, payload.len() as u8];
            out.extend_from_slice(payload);
            out
        };
        let mut decoder = vec![object, 0x15];
        decoder.extend([0; 11]);
        if !config.is_empty() {
            decoder.extend(descriptor(5, config));
        }
        let mut stream = vec![0, 1, 0];
        stream.extend(descriptor(4, &decoder));
        stream.extend(descriptor(6, &[2]));
        let mut out = vec![0; 4];
        out.extend(descriptor(3, &stream));
        mp4_box(b"esds", &out)
    }

    /// An AAC configuration of the object type `kind` and the channel configuration `channels`, at
    /// 48 kHz.
    fn aac(kind: u16, channels: u16) -> [u8; 2] {
        (kind << 11 | 3 << 7 | channels << 3).to_be_bytes()
    }

    #[test]
    fn an_mp4_says_the_format_and_the_channels_of_its_sound() {
        use Sound::{Aac, Another, Dd, DdPlus, DdPlusAtmos, Dts, DtsHdMa, DtsX, Lossless, TrueHd};
        let aac_of = |channels| esds(0x40, &aac(2, channels));
        type Case<'a> = (&'a [u8; 4], u16, Vec<u8>, Sound, Option<u32>);
        let cases: Vec<Case> = vec![
            // The entries of these say 2 whatever the track has, and a box of their own says more.
            (b"ac-3", 2, dac3(7, true), Dd, Some(6)),
            (b"ac-3", 2, dac3(2, false), Dd, Some(2)),
            (b"ac-3", 2, dac3(1, false), Dd, Some(1)),
            (b"ec-3", 2, dec3(7, true, None, &[]), DdPlus, Some(6)),
            (b"ec-3", 2, dec3(7, true, Some(2), &[]), DdPlus, Some(8)),
            (b"ec-3", 2, dec3(7, true, None, &[0, 0]), DdPlus, Some(6)),
            (
                b"ec-3",
                2,
                dec3(7, true, None, &[1, 16]),
                DdPlusAtmos,
                Some(6),
            ),
            (
                b"ec-3",
                2,
                dec3(7, true, Some(2), &[1, 16]),
                DdPlusAtmos,
                Some(8),
            ),
            (b"mp4a", 2, aac_of(6), Aac, Some(6)),
            (b"mp4a", 2, aac_of(7), Aac, Some(8)),
            (b"mp4a", 2, aac_of(1), Aac, Some(1)),
            (b"mp4a", 2, aac_of(2), Aac, Some(2)),
            // One channel that is played as two (HE-AAC v2).
            (b"mp4a", 2, esds(0x40, &aac(29, 1)), Aac, Some(2)),
            // MP3 and DD in the same entry.
            (b"mp4a", 6, esds(0x6B, &[]), Another, Some(6)),
            (b"mp4a", 6, esds(0xA5, &[]), Dd, Some(6)),
            // DTS, and its HD kinds: HRA, MA and Express.
            (b"mp4a", 6, esds(0xA9, &[]), Dts, Some(6)),
            (b"mp4a", 8, esds(0xAA, &[]), Dts, Some(8)),
            (b"mp4a", 8, esds(0xAB, &[]), DtsHdMa, Some(8)),
            (b"mp4a", 6, esds(0xAC, &[]), Dts, Some(6)),
            // HE-AAC with one channel: only the stream shows whether it is played as two.
            (b"mp4a", 1, esds(0x40, &aac(5, 1)), Aac, None),
            (b"mp4a", 2, esds(0x40, &aac(5, 1)), Aac, None),
            (b"mp4a", 2, esds(0x40, &aac(5, 2)), Aac, Some(2)),
            // Without the box a count of 2 says nothing, and any greater one does.
            (b"mp4a", 2, vec![], Aac, None),
            (b"mp4a", 6, vec![], Aac, Some(6)),
            (b"mp4a", 6, aac_of(0), Aac, Some(6)),
            (b"ac-3", 2, vec![], Dd, None),
            (b"dtsc", 2, vec![], Dts, None),
            (b"dtsc", 6, vec![], Dts, Some(6)),
            (b"dtsh", 6, vec![], Dts, Some(6)),
            (b"dtsl", 8, vec![], DtsHdMa, Some(8)),
            (b"dtsx", 8, vec![], DtsX, Some(8)),
            (b"mlpa", 8, vec![], TrueHd, Some(8)),
            (b"alac", 2, vec![], Lossless, Some(2)),
            (b"fLaC", 6, vec![], Lossless, Some(6)),
            (b"lpcm", 2, vec![], Lossless, Some(2)),
            (b"raw ", 2, vec![], Lossless, Some(2)),
            (b"NONE", 1, vec![], Lossless, Some(1)),
            (b"ac-4", 6, vec![], Another, Some(6)),
            (b"Opus", 2, vec![], Another, Some(2)),
            (b"Opus", 6, vec![], Another, Some(6)),
            (b".mp3", 2, vec![], Another, Some(2)),
        ];
        for (kind, count, children, format, channels) in cases {
            let file = mp4_with_sounds(&[stsd(&mp4_sound_entry(kind, count, &children))]);
            let probed = parse_mp4_tracks(&file).expect("parse");
            let case = String::from_utf8_lossy(kind);
            let case = format!("{case} {count} {children:?}");
            assert_eq!(sounds(&probed), [(Some(format), channels)], "{case}");
            assert_eq!(probed.tracks[0].language.as_deref(), Some("jpn"), "{case}");
        }
        // An encrypted track names its format in another box, and a type nobody knows says none.
        for kind in [b"enca", b"zzzz"] {
            let entry = |count| stsd(&mp4_sound_entry(kind, count, &[]));
            let probed = parse_mp4_tracks(&mp4_with_sounds(&[entry(6), entry(2)])).expect("parse");
            assert_eq!(sounds(&probed), [(None, Some(6)), (None, None)], "{kind:?}");
        }
        // QuickTime's second layout of an entry puts its boxes, and in the third the channels too,
        // elsewhere.
        for (version, channels) in [(1, Some(6)), (2, None)] {
            let mut entry = mp4_sound_entry(b"mp4a", 6, &[0; 40]);
            entry[8 + 9] = version;
            let probed = parse_mp4_tracks(&mp4_with_sounds(&[stsd(&entry)])).expect("parse");
            assert_eq!(sounds(&probed), [(Some(Aac), channels)], "{version}");
        }
        // A file with no sample table says nothing.
        let probed = parse_mp4_tracks(&mp4_with_sounds(&[vec![]])).expect("parse");
        assert_eq!(sounds(&probed), [(None, None)]);
    }

    /// Only DTS whose container says it is HRA or Express is no other kind for certain. The core of
    /// DTS-HD MA is written as plain DTS.
    #[test]
    fn dts_express_and_hra_say_which_dts_they_are() {
        for (id, plain) in [
            ("A_DTS/EXPRESS", true),
            ("A_DTS/EXPRESS\0", true),
            ("A_DTS", false),
            ("A_DTS/LOSSLESS", false),
            ("A_AC3", false),
        ] {
            let probed = parse_mkv_tracks(&mkv_with_sounds(&[(id, None)])).expect("parse");
            assert_eq!(probed.tracks[0].plain_dts, plain, "{id}");
        }
        for (kind, children, plain) in [
            (b"dtse", vec![], true),
            (b"dtsc", vec![], false),
            (b"dtsh", vec![], false),
            (b"dtsl", vec![], false),
            (b"mp4a", esds(0xA9, &[]), false),
            (b"mp4a", esds(0xAA, &[]), true),
            (b"mp4a", esds(0xAB, &[]), false),
            (b"mp4a", esds(0xAC, &[]), true),
        ] {
            let file = mp4_with_sounds(&[stsd(&mp4_sound_entry(kind, 6, &children))]);
            let probed = parse_mp4_tracks(&file).expect("parse");
            assert_eq!(probed.tracks[0].plain_dts, plain, "{kind:?} {children:?}");
        }
    }

    /// Whatever is wrong inside the description of a sound track, the languages of the file and the
    /// sound of its other tracks are read, and nothing is said of the sound of that one.
    #[test]
    fn a_cut_or_broken_sound_track_leaves_the_languages_and_the_others_read() {
        let good = mkv_audio(Some(6));
        for (case, audio) in [
            ("channels longer than the element", &[0x9F, 0x88, 6][..]),
            ("a header cut after its id", &[0x9F]),
            ("a frequency cut in two", &[0xB5, 0x84, 0x47]),
            ("an element of unknown size", &[0x9F, 0xFF, 6]),
            (
                "channels of nine bytes",
                &[0x9F, 0x89, 0, 0, 0, 0, 0, 0, 0, 0, 6],
            ),
            ("channels past 32 bits", &[0x9F, 0x85, 1, 0, 0, 0, 0]),
        ] {
            let file = mkv_with_sounds(&[("A_DTS", Some(audio)), ("A_AC3", Some(&good))]);
            let probed = parse_mkv_tracks(&file).expect(case);
            let read = [(None, None), (Some(Sound::Dd), Some(6))];
            assert_eq!(sounds(&probed), read, "{case}");
            let japanese = |t: &Track| t.language.as_deref() == Some("jpn");
            assert!(probed.tracks.iter().all(japanese), "{case}");
        }

        let entry = |kind, children: &[u8]| stsd(&mp4_sound_entry(kind, 2, children));
        let cut = |kind, whole: Vec<u8>, to: usize| entry(kind, &mp4_box(b"dec3", &whole[8..to]));
        let named = |name: &[u8; 4], whole: Vec<u8>, to: usize| {
            entry(b"mp4a", &mp4_box(name, &whole[8..to]))
        };
        let mut endless = esds(0x40, &aac(2, 6));
        endless[8 + 5..8 + 9].fill(0xFF);
        for (case, broken) in [
            (
                "an entry too short for its channels",
                stsd(&mp4_box(b"ac-3", &[0; 17])),
            ),
            (
                "a child that overruns the entry",
                entry(b"ac-3", &[0, 0, 1, 0, b'd', b'a', b'c', b'3']),
            ),
            (
                "a DD box of one byte",
                entry(b"ac-3", &mp4_box(b"dac3", &[0x10])),
            ),
            (
                "a DD+ box cut",
                cut(b"ec-3", dec3(7, true, Some(2), &[]), 13),
            ),
            (
                "a descriptor cut",
                named(b"esds", esds(0x40, &aac(2, 6)), 30),
            ),
            (
                "a descriptor with no end to its length",
                entry(b"mp4a", &endless),
            ),
        ] {
            let sound = entry(b"ec-3", &dec3(7, true, None, &[]));
            let probed = parse_mp4_tracks(&mp4_with_sounds(&[broken, sound])).expect(case);
            let read = [(None, None), (Some(Sound::DdPlus), Some(6))];
            assert_eq!(sounds(&probed), read, "{case}");
            let japanese = |t: &Track| t.language.as_deref() == Some("jpn");
            assert!(probed.tracks.iter().all(japanese), "{case}");
        }
    }

    /// The type of a track, its language, its name and the value of the flag that says it is a
    /// commentary.
    type NamedTrack<'a> = (u8, &'a str, Option<&'a [u8]>, Option<&'a [u8]>);

    /// An MKV with these tracks.
    fn mkv_with_named(tracks: &[NamedTrack<'_>]) -> Vec<u8> {
        let entries: Vec<u8> = tracks
            .iter()
            .flat_map(|(kind, language, name, flag)| {
                let mut entry = ebml_elem(0x83, &[*kind]);
                entry.extend(name.map_or(vec![], |name| ebml_elem(0x536E, name)));
                entry.extend(flag.map_or(vec![], |flag| ebml_elem(0x55AF, flag)));
                entry.extend(ebml_elem(0x22B59C, language.as_bytes()));
                ebml_elem(0xAE, &entry)
            })
            .collect();
        let mut file = ebml_elem(0x1A45DFA3, &[]);
        file.extend(ebml_elem(0x18538067, &ebml_elem(0x1654AE6B, &entries)));
        file
    }

    /// Which tracks of an MKV are a commentary, by [`mkv_with_named`]. Each language stays as read.
    fn commentaries(tracks: &[NamedTrack<'_>]) -> Vec<bool> {
        let probed = parse_mkv_tracks(&mkv_with_named(tracks)).expect("parse");
        for (track, (_, language, ..)) in probed.tracks.iter().zip(tracks) {
            assert_eq!(track.language.as_deref(), Some(*language), "{tracks:?}");
        }
        probed.tracks.iter().map(|t| t.commentary).collect()
    }

    #[test]
    fn an_mkv_says_which_sound_is_a_commentary() {
        const SOUND: u8 = 2;
        const SUBTITLE: u8 = 17;
        let film = (SOUND, "eng", None, None);
        for (name, flag, is_one) in [
            (None, None, false),
            (None, Some(&[1][..]), true),
            (None, Some(&[0, 1]), true),
            (None, Some(&[0]), false),
            (None, Some(&[]), false),
            // A flag of nine bytes is broken, and says nothing.
            (None, Some(&[0, 0, 0, 0, 0, 0, 0, 0, 1]), false),
            (Some("Commentary"), None, true),
            (Some("Commentary\0"), None, true),
            (Some("Director's COMMENTARY (stereo)"), None, true),
            (Some("Audio_commentary_2"), Some(&[0]), true),
            (Some("Commentaryless"), None, false),
            (Some("Commentaries"), None, false),
            (Some("Surround 5.1"), None, false),
            (Some("Surround 5.1"), Some(&[1]), true),
            (Some(""), None, false),
        ] {
            let other = (SOUND, "eng", name.map(str::as_bytes), flag);
            let read = commentaries(&[film, other]);
            assert_eq!(read, [false, is_one], "{name:?} {flag:?}");
        }
        // A name that is no text says nothing.
        let broken = (SOUND, "eng", Some(&b"Commentary \xE9"[..]), None);
        assert_eq!(commentaries(&[film, broken]), [false, false]);

        // The subtitles of a commentary are no matter of this, and make no sound track the only one.
        let named = Some(&b"Commentary"[..]);
        let subtitles = (SUBTITLE, "eng", named, Some(&[1][..]));
        assert_eq!(commentaries(&[film, subtitles]), [false, false]);
        let commentary = (SOUND, "rus", named, None);
        let read = commentaries(&[commentary, film, subtitles]);
        assert_eq!(read, [true, false, false]);
    }

    /// A file has sound to watch it by, so where every sound track says it is a commentary none is
    /// taken as one.
    #[test]
    fn a_file_of_commentaries_alone_has_none() {
        let named = |language| (2, language, Some(&b"Commentary"[..]), None);
        let flagged = (2, "rus", None, Some(&[1][..]));
        let subtitles = (17, "eng", None, None);
        assert_eq!(commentaries(&[named("eng")]), [false]);
        assert_eq!(commentaries(&[named("eng"), subtitles]), [false, false]);
        assert_eq!(commentaries(&[flagged, named("eng")]), [false, false]);
    }

    /// The check of a fetch goes by the sound of the film: a dub does not pass by its English
    /// commentary.
    #[test]
    fn a_commentary_passes_no_check() {
        let commentary = (2, "eng", None, Some(&[1][..]));
        let subtitles = (17, "eng", None, None);
        for (film, verdict) in [("rus", Verify::FailAudio), ("eng", Verify::Pass)] {
            let film = (2, film, None, None);
            let file = mkv_with_named(&[commentary, film, subtitles]);
            let tracks = parse_mkv_tracks(&file).expect("parse").tracks;
            let req = LangReq {
                subtitle: SubReq::Lang("en".into()),
                ..original("en")
            };
            assert_eq!(verify(&tracks, &req), verdict, "{film:?}");
        }
    }

    /// A reading of the build before holds tracks with neither, which decode, and what this build
    /// writes holds what that build looks for under the same names.
    #[test]
    fn a_stored_track_may_lack_its_sound() {
        let before = r#"{"kind":"Audio","language":"jpn","assumed":false}"#;
        let track: Track = serde_json::from_str(before).unwrap();
        assert_eq!(track, audio_track(Some("jpn"), false));
        assert_eq!(serde_json::to_string(&track).unwrap(), before);
        let with_its_sound = Track {
            format: Some(Sound::DdPlusAtmos),
            channels: Some(6),
            ..track
        };
        let json = serde_json::to_string(&with_its_sound).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"Audio","language":"jpn","assumed":false,"format":"DdPlusAtmos","channels":6}"#
        );
        let read: Track = serde_json::from_str(&json).unwrap();
        assert_eq!(read, with_its_sound);

        let commentary = Track {
            commentary: true,
            ..serde_json::from_str(before).unwrap()
        };
        let json = serde_json::to_string(&commentary).unwrap();
        let written = r#"{"kind":"Audio","language":"jpn","assumed":false,"commentary":true}"#;
        assert_eq!(json, written);
        assert_eq!(serde_json::from_str::<Track>(&json).unwrap(), commentary);
    }

    /// The higher of what the width and the height stand for: a wide film is stored without its
    /// black bars, and a narrow one without those at its sides.
    #[test]
    fn the_size_gives_the_resolution() {
        use Resolution::*;
        for (width, height, resolution) in [
            (0, 0, None),
            (3840, 2160, Some(P2160)),
            (3840, 1600, Some(P2160)),
            (4096, 1716, Some(P2160)),
            (2880, 2160, Some(P2160)),
            (2560, 1440, Some(P1440)),
            (2560, 1072, Some(P1440)),
            (1920, 1080, Some(P1080)),
            (1920, 802, Some(P1080)),
            (1440, 1080, Some(P1080)),
            (1280, 720, Some(P720)),
            (1280, 536, Some(P720)),
            (960, 720, Some(P720)),
            (1024, 576, Some(P576)),
            (720, 576, Some(P576)),
            (720, 480, Some(P480)),
            (640, 360, Some(P480)),
            (1920, 0, Some(P1080)),
            // The bounds themselves.
            (3000, 0, Some(P2160)),
            (2999, 1943, Some(P1440)),
            (0, 1944, Some(P2160)),
            (2300, 0, Some(P1440)),
            (2299, 1295, Some(P1080)),
            (0, 1296, Some(P1440)),
            (1700, 0, Some(P1080)),
            (1699, 971, Some(P720)),
            (0, 972, Some(P1080)),
            (1100, 0, Some(P720)),
            (1099, 647, Some(P576)),
            (0, 648, Some(P720)),
            (900, 0, Some(P576)),
            (899, 519, Some(P480)),
            (0, 520, Some(P576)),
            // With the bars taken off all four sides.
            (2832, 1984, Some(P2160)),
            (1424, 992, Some(P1080)),
            (936, 694, Some(P720)),
            (720, 554, Some(P576)),
            // A picture for each eye, whole or without its bars.
            (3840, 1080, Some(P1080)),
            (3840, 802, Some(P1080)),
            (1920, 2160, Some(P1080)),
            (2560, 720, Some(P720)),
            (7680, 2160, Some(P2160)),
            // The widest films are no such pair.
            (1920, 696, Some(P1080)),
            (3840, 1392, Some(P2160)),
            // Too small to be anything.
            (2, 2, None),
            (0, 1, None),
            (156, 120, Some(P480)),
        ] {
            let video = Video {
                width,
                height,
                ..Video::default()
            };
            assert_eq!(video.resolution(), resolution, "{width} by {height}");
        }
    }

    #[test]
    fn an_mp4_track_is_never_assumed() {
        let bytes = mp4_with(&[(b"soun", packed("eng")), (b"soun", packed("und"))]);
        assert_eq!(
            parse_mp4_tracks(&bytes).expect("parse").tracks,
            [audio_track(Some("eng"), false), audio_track(None, false)]
        );
    }

    #[test]
    fn mkv_language_bcp47_overrides_the_legacy_language_element() {
        // RFC 9559: when LanguageBCP47 is present the legacy Language element (whose absence means
        // `eng`) is ignored. A track written with LanguageBCP47 alone is not English.
        let ru = mkv_audio_language(None, Some("ru"));
        assert_eq!(ru.as_deref(), Some("ru"));
        assert!(lang_eq(ru.as_deref().unwrap(), "rus"));
        assert_eq!(
            mkv_audio_language(Some("eng"), Some("ja")).as_deref(),
            Some("ja")
        );
        // Only the primary subtag names the language.
        assert_eq!(
            mkv_audio_language(None, Some("pt-BR")).as_deref(),
            Some("pt")
        );
        assert_eq!(
            mkv_audio_language(None, Some("zh-Hant-HK")).as_deref(),
            Some("zh")
        );
        // `und`/empty stay inconclusive, as with the legacy element.
        assert_eq!(mkv_audio_language(None, Some("und")), None);
        assert_eq!(mkv_audio_language(Some("eng"), Some("")), None);
        // Without LanguageBCP47 the legacy rules are unchanged.
        assert_eq!(
            mkv_audio_language(Some("fre"), None).as_deref(),
            Some("fre")
        );
        assert_eq!(mkv_audio_language(None, None).as_deref(), Some("eng"));
    }

    #[test]
    fn mkv_language_strings_end_at_a_nul_terminator() {
        // RFC 8794 §13: an EBML String may be NUL-terminated/padded, and a reader ignores the first
        // NUL and everything after it. A padded `jpn\0` must read as `jpn`, not a 4-character code
        // that matches no wanted language (→ FailAudio → a correct release blacklisted).
        let jpn = mkv_audio_language(Some("jpn\0"), None);
        assert_eq!(jpn.as_deref(), Some("jpn"));
        assert!(lang_eq(jpn.as_deref().unwrap(), "ja"));
        assert_eq!(
            mkv_audio_language(None, Some("ja\0\0\0")).as_deref(),
            Some("ja")
        );
        // Bytes after the terminator are ignored even when they aren't valid UTF-8.
        let mut audio = ebml_elem(0x83, &[2]);
        audio.extend(ebml_elem(0x22B59D, b"pt-BR\0\xff\xfe"));
        let segment = ebml_elem(0x18538067, &ebml_elem(0x1654AE6B, &ebml_elem(0xAE, &audio)));
        let mut bytes = ebml_elem(0x1A45DFA3, &[]);
        bytes.extend(segment);
        let tracks = parse_mkv_tracks(&bytes).expect("parse").tracks;
        assert_eq!(tracks[0].language.as_deref(), Some("pt"));
        // An all-NUL value is empty: inconclusive, NOT the `eng` an absent element defaults to.
        assert_eq!(mkv_audio_language(Some("\0\0\0"), None), None);
        assert_eq!(mkv_audio_language(Some("eng"), Some("\0\0")), None);
    }

    #[test]
    fn verify_wrong_tagged_plus_untagged_audio_accepts() {
        // Deliberate softening (pinned): a non-matching tagged track alongside an untagged one is
        // accepted — the untagged track could be the wanted language. Only an all-tagged,
        // all-wrong set is rejected.
        let tracks = vec![
            Track {
                kind: TrackKind::Audio,
                language: Some("ita".into()),
                assumed: false,
                ..Default::default()
            },
            Track {
                kind: TrackKind::Audio,
                language: None,
                assumed: false,
                ..Default::default()
            },
        ];
        let req = LangReq {
            audio: AudioReq::Lang("eng".into()),
            subtitle: SubReq::None,
            original_language: None,
            spoken_languages: vec![],
        };
        assert_eq!(verify(&tracks, &req), Verify::Pass);
    }

    #[test]
    fn verify_subtitle_untagged_inconclusive_but_wrong_tagged_fails() {
        let req = LangReq {
            audio: AudioReq::Lang("eng".into()),
            subtitle: SubReq::Lang("eng".into()),
            original_language: None,
            spoken_languages: vec![],
        };
        // Untagged subtitle present → could be the wanted one → inconclusive (accept).
        let untagged_sub = vec![
            Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            },
            Track {
                kind: TrackKind::Subtitle,
                language: None,
                assumed: false,
                ..Default::default()
            },
        ];
        assert_eq!(verify(&untagged_sub, &req), Verify::Pass);
        // Only a differently-tagged subtitle → the wanted subtitle is positively absent → fail.
        let wrong_sub = vec![
            Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            },
            Track {
                kind: TrackKind::Subtitle,
                language: Some("fre".into()),
                assumed: false,
                ..Default::default()
            },
        ];
        assert_eq!(verify(&wrong_sub, &req), Verify::FailSubtitle);
    }
    #[test]
    fn iso_639_1_to_2_mapping() {
        assert_eq!(to_iso639_2("en"), "eng");
        assert_eq!(to_iso639_2("eng"), "eng");
        assert_eq!(to_iso639_2("ja"), "jpn");
    }

    #[test]
    fn iso_639_1_map_covers_common_originals() {
        // The default AudioReq::Original compares TMDB's 2-letter original_language against a
        // 3-letter track tag, so every realistic original language must canonicalise to its /B
        // 3-letter form (regression guard for previously-missing originals).
        assert_eq!(to_iso639_2("tr"), "tur"); // Turkish
        assert_eq!(to_iso639_2("ar"), "ara"); // Arabic
        assert_eq!(to_iso639_2("th"), "tha"); // Thai
        assert_eq!(to_iso639_2("he"), "heb"); // Hebrew
        assert_eq!(to_iso639_2("uk"), "ukr"); // Ukrainian
        assert_eq!(to_iso639_2("hu"), "hun"); // Hungarian
        assert_eq!(to_iso639_2("id"), "ind"); // Indonesian
        assert_eq!(to_iso639_2("vi"), "vie"); // Vietnamese
        assert_eq!(to_iso639_2("ta"), "tam"); // Tamil
        assert_eq!(to_iso639_2("te"), "tel"); // Telugu
        assert_eq!(to_iso639_2("uz"), "uzb"); // Uzbek
        assert_eq!(to_iso639_2("hr"), "hrv"); // Croatian
        assert_eq!(to_iso639_2("sr"), "srp"); // Serbian
        assert_eq!(to_iso639_2("bg"), "bul"); // Bulgarian
                                              // Unknown / non-language tokens still pass through unchanged.
        assert_eq!(to_iso639_2("zz"), "zz");
    }

    #[test]
    fn iso_639_b_t_and_1_all_unify() {
        // For every language whose /B and /T codes differ, the 639-1, /B, and /T forms must all
        // canonicalise to the same /B value (cross-checks the 639-1 map against the /T map, so a
        // typo in either table is caught here).
        let triples = [
            ("sq", "alb", "sqi"),
            ("hy", "arm", "hye"),
            ("eu", "baq", "eus"),
            ("my", "bur", "mya"),
            ("zh", "chi", "zho"),
            ("cs", "cze", "ces"),
            ("nl", "dut", "nld"),
            ("fr", "fre", "fra"),
            ("ka", "geo", "kat"),
            ("de", "ger", "deu"),
            ("el", "gre", "ell"),
            ("is", "ice", "isl"),
            ("mk", "mac", "mkd"),
            ("mi", "mao", "mri"),
            ("ms", "may", "msa"),
            ("fa", "per", "fas"),
            ("ro", "rum", "ron"),
            ("sk", "slo", "slk"),
            ("bo", "tib", "bod"),
            ("cy", "wel", "cym"),
        ];
        for (iso1, b, t) in triples {
            assert_eq!(to_iso639_2(iso1), b, "639-1 {iso1} → {b}");
            assert_eq!(to_iso639_2(t), b, "/T {t} → {b}");
            assert!(lang_eq(iso1, t), "{iso1} should equal {t}");
            assert!(lang_eq(b, t), "{b} should equal {t}");
        }
    }

    #[test]
    fn iso_639_2t_canonicalises_to_2b() {
        // /T (terminological) codes unify with their /B (bibliographic) equivalents.
        assert_eq!(to_iso639_2("deu"), "ger");
        assert_eq!(to_iso639_2("fra"), "fre");
        assert_eq!(to_iso639_2("zho"), "chi");
        assert_eq!(to_iso639_2("nld"), "dut");
        assert_eq!(to_iso639_2("ces"), "cze");
        // /B and B==T codes pass through unchanged.
        assert_eq!(to_iso639_2("ger"), "ger");
        assert_eq!(to_iso639_2("jpn"), "jpn");
        assert_eq!(to_iso639_2("eng"), "eng");
        // 639-1 want and a /T-tagged track now compare equal across all three forms.
        assert!(lang_eq("de", "deu"));
        assert!(lang_eq("deu", "ger"));
        assert!(lang_eq("de", "ger"));
    }

    #[test]
    fn verify_t_tagged_audio_matches_b_or_iso1_want() {
        // A German-original title (TMDB original_language = "de") with a single audio track tagged
        // ISO 639-2/T "deu" (the form ffmpeg/MP4 muxers emit) must PASS, not be FailAudio-blacklisted.
        let tracks = vec![Track {
            kind: TrackKind::Audio,
            language: Some("deu".into()),
            assumed: false,
            ..Default::default()
        }];
        let req = LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            original_language: Some("de".into()),
            spoken_languages: vec![],
        };
        assert_eq!(verify(&tracks, &req), Verify::Pass);
    }

    fn eng_audio() -> Vec<Track> {
        vec![Track {
            kind: TrackKind::Audio,
            language: Some("eng".into()),
            assumed: false,
            ..Default::default()
        }]
    }

    #[test]
    fn verify_original_accepts_a_spoken_language() {
        // A film with TMDB original_language `fi`, spoken [en, fi, es]; the release's audio is `eng`.
        // Under AUDIO_LANGUAGE=original the acceptable set is original ∪ spoken → Pass, not BadAudio.
        let req = LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            original_language: Some("fi".into()),
            spoken_languages: vec!["en".into(), "fi".into(), "es".into()],
        };
        assert_eq!(verify(&eng_audio(), &req), Verify::Pass);
        // A language outside the set is still rejected.
        let ger = vec![Track {
            kind: TrackKind::Audio,
            language: Some("ger".into()),
            assumed: false,
            ..Default::default()
        }];
        assert_eq!(verify(&ger, &req), Verify::FailAudio);
    }

    #[test]
    fn verify_explicit_audio_ignores_spoken() {
        let req = LangReq {
            audio: AudioReq::Lang("de".into()),
            subtitle: SubReq::None,
            original_language: Some("en".into()),
            spoken_languages: vec!["en".into()],
        };
        assert_eq!(verify(&eng_audio(), &req), Verify::FailAudio);
    }

    fn audio(lang: &str) -> Vec<Track> {
        vec![Track {
            kind: TrackKind::Audio,
            language: Some(lang.into()),
            assumed: false,
            ..Default::default()
        }]
    }

    fn original(code: &str) -> LangReq {
        LangReq {
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            original_language: Some(code.into()),
            spoken_languages: vec![],
        }
    }

    #[test]
    fn verify_tmdb_cantonese_original_matches_chinese_tracks() {
        // TMDB writes `cn` (not an ISO 639-1 code) for Cantonese. Its tracks are tagged with the
        // Chinese macrolanguage (`chi`/`zho`) or ISO 639-3 `yue`, all of which must pass; a
        // Mandarin (`cmn`) dub of a Cantonese title is still the wrong language.
        let req = original("cn");
        for tag in ["chi", "zho", "yue"] {
            assert_eq!(verify(&audio(tag), &req), Verify::Pass, "{tag}");
        }
        assert_eq!(verify(&audio("cmn"), &req), Verify::FailAudio);
        assert_eq!(verify(&audio("eng"), &req), Verify::FailAudio);
        // A Mandarin title (`zh`) passes its `cmn`- or `chi`-tagged track.
        assert_eq!(verify(&audio("cmn"), &original("zh")), Verify::Pass);
        assert_eq!(verify(&audio("zho"), &original("zh")), Verify::Pass);
    }

    #[test]
    fn verify_tmdb_no_language_original_has_no_audio_requirement() {
        // TMDB's `xx` ("No Language") marks a silent or dialogue-free title: whatever its music
        // track is tagged (`eng` is the MKV default for an absent tag, or `zxx`), there is no wrong
        // language.
        let req = original("xx");
        for tag in ["eng", "zxx", "rus"] {
            assert_eq!(verify(&audio(tag), &req), Verify::Pass, "{tag}");
        }
        let mut with_spoken = original("xx");
        with_spoken.spoken_languages = vec!["en".into()];
        assert_eq!(verify(&audio("rus"), &with_spoken), Verify::Pass);
        assert!(is_no_language("xx") && is_no_language("zxx") && !is_no_language("en"));
    }

    #[test]
    fn verify_tmdb_serbo_croatian_original_matches_its_members() {
        // TMDB writes the deprecated `sh` (Serbo-Croatian) for many Yugoslav-era titles; their
        // tracks are tagged Croatian, Serbian or Bosnian.
        let req = original("sh");
        for tag in ["hrv", "srp", "bos", "hbs"] {
            assert_eq!(verify(&audio(tag), &req), Verify::Pass, "{tag}");
        }
        assert_eq!(verify(&audio("eng"), &req), Verify::FailAudio);
        // The members stay distinct languages: a Serbian track is not Croatian.
        assert_eq!(verify(&audio("srp"), &original("hr")), Verify::FailAudio);
    }

    #[test]
    fn lang_eq_matches_a_macrolanguage_with_its_members_only() {
        assert!(lang_eq("zh", "yue") && lang_eq("yue", "chi") && lang_eq("cn", "zho"));
        assert!(lang_eq("no", "nob") && lang_eq("nb", "nor") && lang_eq("nn", "no"));
        assert!(
            !lang_eq("yue", "cmn"),
            "two members of a macrolanguage differ"
        );
        assert!(!lang_eq("nob", "nno"));
        assert!(!lang_eq("hr", "sr"));
    }

    #[test]
    fn verify_any_of_passes_on_any_listed_language() {
        let req = LangReq {
            audio: AudioReq::AnyOf(vec!["fi".into(), "en".into()]),
            subtitle: SubReq::None,
            original_language: None,
            spoken_languages: vec![],
        };
        assert_eq!(verify(&eng_audio(), &req), Verify::Pass);
        let ger = vec![Track {
            kind: TrackKind::Audio,
            language: Some("deu".into()),
            assumed: false,
            ..Default::default()
        }];
        assert_eq!(verify(&ger, &req), Verify::FailAudio);
    }

    #[test]
    fn is_known_language_code_knows_the_codes_the_tables_name_and_nothing_else_with_two_letters() {
        // `config` rejects a 2-letter AUDIO_LANGUAGE / SUBTITLE_LANGUAGE this doesn't know, so it
        // must know every ISO 639-1 code (the table is complete) and TMDB's `cn`/`xx`/`sh`.
        for (two, b) in ISO_639_1 {
            assert!(is_known_language_code(two), "639-1 {two}");
            assert!(is_known_language_code(b), "639-2/B {b}");
        }
        for (t, b) in ISO_639_2_T_TO_B {
            assert!(is_known_language_code(t), "/T {t}");
            // Every /T form folds to a /B code the 639-1 table produces too.
            assert!(ISO_639_1.iter().any(|(_, x)| x == b), "/B {b}");
        }
        // The other codes the probe compares: macrolanguage members, multiple, undetermined.
        for code in [
            "cmn", "cnr", "yue", "nob", "nno", "zxx", "hbs", "mul", "und",
        ] {
            assert!(is_known_language_code(code), "{code}");
        }
        // Case and surrounding whitespace don't matter, as in `to_iso639_2`.
        assert!(is_known_language_code(" DEU ") && is_known_language_code("En"));
        for code in ["xy", "zz", "egn", "off", "any", "e", "", "english", "en-US"] {
            assert!(!is_known_language_code(code), "{code}");
        }
    }
}
