use crate::config::{AudioReq, QualityPrefs};
use crate::numbering::{NamedSeasons, Numbering};
use crate::points::{AKind, Channels, Codec, Kinds, Picture, Resolution, Sound};
use regex::Regex;
use std::sync::LazyLock;

/// A raw stream from the scraper, before parsing.
#[derive(Debug, Clone)]
pub struct RawCandidate {
    pub name: String,
    pub description: String,
    pub info_hash: String,
    /// The addon-provided `fileIdx` (faithful parse output, asserted in `scraper` tests). It has NO
    /// production consumer — `release::parse` drops it, and a fetch chooses its file from the
    /// torrent's own file list (`acquire::select_ids_for`, `placing::fetch_target`), so a
    /// misleading addon index can't send it to another file. Retained deliberately as a parse-only
    /// capture that documents the Torrentio resolve-URL structure (guarded by the
    /// `hash_idx_from_url` tests), NOT dead flow to be wired into selection.
    pub file_idx: Option<usize>,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mkv,
    Mp4,
    Other,
}

impl Container {
    pub fn is_verifiable(self) -> bool {
        matches!(self, Container::Mkv | Container::Mp4)
    }
    /// Classify a file by its extension. `pub` so the account mirror (`tasks::mirror_quality`), the
    /// schema-v8 migration and the upgrade rankers can tell whether a file is one the probe can read.
    pub fn from_name(name: &str) -> Container {
        let n = name.to_ascii_lowercase();
        if n.ends_with(".mkv") {
            Container::Mkv
        } else if n.ends_with(".mp4") || n.ends_with(".mov") || n.ends_with(".m4v") {
            Container::Mp4
        } else {
            Container::Other
        }
    }
}

/// Source/release tier. `Cam` covers cam/telesync/telecine/screener/R5/workprint/pre-DVD — these
/// are hard-rejected (the quality floor). The points say how the rest rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Cam,
    Remux,
    BluRay,
    Web,
    Hdtv,
    Other,
}

impl Source {
    /// The number a stored quality records the source as (`points::Source::of_tier` reads it back).
    /// `Cam` and `Other` have 0.
    pub fn tier_score(self) -> i64 {
        match self {
            Source::Remux => 8_000,
            Source::BluRay => 6_000,
            Source::Web => 3_000,
            Source::Hdtv => 1_000,
            Source::Cam | Source::Other => 0,
        }
    }
}

/// What a release holds of the title it was searched for (rule 6 of the releases design).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Holds {
    Film,
    /// The one episode searched.
    ThisEpisode,
    /// Every episode of one season.
    Season(u32),
    /// The seasons from the first to the second; such a release cannot be picked.
    Seasons(u32, u32),
    /// Its name says nothing DMM can read about which episodes it holds.
    Unknown,
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    /// The release's name: the first line of the search result's description, which is
    /// Torrentio's name of the release, else the name of the file it plays
    /// (`behaviorHints.filename`), else empty. The result's own `name` is the addon's label
    /// (`Torrentio\n4k`), which names no release.
    pub name: String,
    pub info_hash: String,
    pub file_name: Option<String>,
    pub resolution: Option<u16>,
    /// `None` when the name states no codec.
    pub codec: Option<Codec>,
    /// `None` when the name says nothing of the picture.
    pub picture: Option<Picture>,
    /// The picture is "with an HDR10 picture" for its disc alone: no name mentions HDR.
    pub hdr10_from_disc: bool,
    /// The format of its sound, and `None` when the name says none.
    pub sound: Option<Sound>,
    /// Which kind of DTS its names give, also beside a format that comes before it
    /// ([`NamedSound::dts`]).
    pub dts: Option<Sound>,
    /// How many channels its sound has, and `None` when the name does not say.
    pub channels: Option<Channels>,
    pub languages: Vec<String>,
    pub size_bytes: Option<u64>,
    pub seeders: Option<u32>,
    pub cached: bool,
    pub container: Container,
    pub source: Source,
    /// The quality of its file, when DMM read the release before (`languages::as_read`). The other
    /// fields go on saying what its names say, which is what a record keeps of it.
    pub read: Option<QualitySummary>,
}

impl ReleaseInfo {
    /// The kinds its points are counted from (`points.rs`): its file's where DMM read it, else
    /// those its names state.
    pub fn kinds(&self) -> Kinds {
        (self.read.as_ref()).map_or_else(|| self.named_kinds(), QualitySummary::kinds)
    }

    /// The kinds its names state.
    fn named_kinds(&self) -> Kinds {
        Kinds {
            resolution: self.resolution.and_then(Resolution::of),
            source: crate::points::Source::of_tier(self.source.tier_score()),
            codec: self.codec,
            picture: self.picture,
            sound: self.sound,
            channels: self.channels,
        }
    }
}

// An optional 2-3 digit framerate suffix (`(?:\d{2,3})?`) is tolerated after the `p` so a
// framerate-glued token like "2160p60"/"1080p50" is still recognised as its base resolution.
// There is NO trailing word-boundary: a token glued to a following letter/bit-depth marker
// ("2160p10bit"/"2160pHDR"/"2160pHEVC") must still read as its base resolution, because
// `hard_filter` lets a `resolution: None` release THROUGH, silently bypassing a "Never" on its
// resolution. A `\b` there (the prior form) made those tokens match nothing → fetched all the same.
// The LEADING `\b` is kept (rejecting "x2160p"), and only a literal `\d{3,4}p`
// run is matched, so a glued suffix can only turn a would-be-`None` into the correct base
// resolution — never mis-tag a non-resolution token (no real release name has such a token). The
// `regex` crate has no lookahead, so this boundary-free form is the portable fix.
static RES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\d{3,4})p(?:\d{2,3})?|\b(4k|uhd)\b").unwrap());
// Torrentio's size follows its `💾` (U+1F4BE) marker, as the seeders follow `👤`. `SIZE_RE` is the
// fallback for a description without one: a bare `<number> <unit>` whose number doesn't start
// inside a word or number, so a codec run (`x265.200MB`) is not read as 265.2 MB. `parse` likewise
// rejects a unit glued to a following letter or digit, so a unit that runs on into a word is no size
// (`DD5.1.TBS` is no 1 TB release, `DD5.1.MBC` no 1 MB sample), while `_`, `.`, `-` and spaces end
// it on both sides (`Movie_2020_4.7GB_x264`); `TB+` still matches, see the guard in `parse`. (Not a
// trailing `\b`: that counts `_` as a word character.)
static SIZE_MARKED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\u{1f4be}\s*([\d.]+)\s*(tb|gb|mb)").unwrap());
static SIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z\d])([\d.]+)\s*(tb|gb|mb)").unwrap());
static SEED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\u{1f464}\s*(\d+)").unwrap());
// The debrid-cached marker (`RD+`/`TB+`) matched as a WORD-BOUNDED token, not a raw substring, so a
// release name that merely CONTAINS the letters (`Standard+`, `Hard+`, `Record+`) is not mis-flagged
// as cached — which would rank an uncached release to the top, get it optimistically added, then
// stall-reaped by `observe`. The `⚡` (U+26A1) emoji marker is checked separately in `parse`.
static CACHED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:rd|tb)\+").unwrap());

// Cam / telesync / telecine / screener / R5 / workprint / pre-DVD markers (the quality floor) come
// in two groups. This first group is never an ordinary word, so it counts anywhere in the text.
// NOTE: bare `ts` is handled by `TS_RE` (below), NOT here — `\bts\b` would match the `.ts`/`.m2ts`
// transport-stream CONTAINER extension (both are served video formats), wrongly cam-rejecting a
// legitimate `.ts` release. `hd-?ts` stays here (unambiguous — never a container extension).
static CAM_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(cam-?rip|hd-?cam|hq-?cam|hd-?ts|tele-?sync|hd-?tc|tele-?cine|dvd-?scr|bd-?scr|work-?print|pre-?dvd|predvd)\b",
    )
    .unwrap()
});
// The bare markers, which are also title words (Cam, Body Cam, Nanny Cam). They count only in a
// line's tag part (`cam_word_part`) or inside brackets, so a title containing one is not
// cam-rejected.
// Bare `tc` (telecine) is here alongside `hd-?tc`/`tele-?cine`: unlike `ts`, there is no `.tc`
// CONTAINER extension, so the word-bounded `\btc\b` matches a standalone `TC` tag, not "catch".
static CAM_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(cam|tc|scr|screener|r5)\b").unwrap());

// Where a line's release tags begin: its first year, SxxEyy (season/episode) or `Season N` token.
// Scene and P2P names put the title first with the year or episode code straight after it, so a
// title word (`Cam.2018…`, `Charlotte's.Web.2006…`) sits before this point and a tag
// (`….2025.HDCAM…`) after it.
// A resolution token is deliberately NOT an anchor: in `Movie HDCAM 720p` the tag precedes it.
static TAGS_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:19|20)\d{2}\b|s\d{1,3}(?:e\d{1,4})?|seasons?[\s._-]*\d{1,2}\b)").unwrap()
});

// A show line's episode code (`S02E03`, `S01E01E02`, `S01E13v2`, `S02`) or `Season N` token. Unlike
// `TAGS_START_RE` it is word-bounded on both sides, so a title such as `S1m0ne` is not one.
static EPISODE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:s\d{1,3}(?:e\d{1,4})*(?:v\d{1,2})?|seasons?[\s._-]*\d{1,2})\b").unwrap()
});

// The first resolution / source / codec tag: where a show line's tags begin after its episode
// title. The resolution has no trailing boundary, like `RES_RE` (`1080p10bit`).
static QUALITY_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:\d{3,4}p|(?:4k|uhd|hdtv|web|web-?dl|web-?rip|blu-?ray|bdrip|brrip|dvdrip|hdrip|remux|[xh]\.?26[45]|hevc|avc|xvid)\b)").unwrap()
});

// A bracketed group on a line (`[HDCAM]`, `(2025)`): a tag group even when it precedes the title.
static BRACKET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[(]([^\[\]()]*)[\])]").unwrap());

/// The part of one (lowercased) release-name line that carries its tags: everything after its first
/// year, SxxEyy or `Season N` token, or the whole line when it has none (a year-less name can't be
/// split).
fn tag_part(line: &str) -> &str {
    TAGS_START_RE.find(line).map_or(line, |m| &line[m.end()..])
}

/// The part of one (lowercased) line in which the bare cam markers count. A show line names its
/// episode after the episode code (`Show.S02E03.Nanny.Cam.720p.HDTV`, `Show - S01E05 - Hidden Cam
/// WEBDL-1080p`), so there it starts at the first resolution/source/codec tag after the code. When
/// no such tag follows (a pack's file line, `Show - S02E03 - Hidden Cam.mkv`), the token after the
/// code counts only when it is the line's last one, bar a container extension (`Show.S01E01.CAM`,
/// `Show.S01E01.CAM.mkv`), with its separators so the markers' boundaries still hold: an episode
/// title that merely starts with a cam word (`Show - S01E05 - Cam Girl.mkv`) is not a tag. Any
/// other line: its [`tag_part`]. Telesync/cam releases of TV episodes are all but unheard of, and
/// the unambiguous tags (`HDCAM`, `TELESYNC`, …) and a bracketed `[CAM]` still count anywhere.
fn cam_word_part(line: &str) -> &str {
    let Some(code) = EPISODE_CODE_RE.find(line) else {
        return tag_part(line);
    };
    let rest = &line[code.end()..];
    if let Some(tag) = QUALITY_TAG_RE.find(rest) {
        return &rest[tag.start()..];
    }
    // The text after the code without a trailing container extension (`.mkv`). `.ts` is one too, so
    // a line ending `….ts` keeps reading as the container, as before.
    let stem = crate::vfs::VIDEO_EXTENSIONS
        .iter()
        .find_map(|ext| rest.strip_suffix(ext))
        .unwrap_or(rest);
    let start = stem
        .find(|c: char| c.is_alphanumeric())
        .unwrap_or(stem.len());
    let end = stem[start..]
        .find(|c: char| !c.is_alphanumeric())
        .map_or(stem.len(), |i| start + i);
    if stem[end..].contains(|c: char| c.is_alphanumeric()) {
        // More than one token: an episode title, not a tag.
        return "";
    }
    // Keep one trailing separator: `TS_RE` needs it, and a token ending the line without one is a
    // `.ts` container extension, not a telesync tag.
    let end = rest[end..]
        .chars()
        .next()
        .map_or(end, |c| end + c.len_utf8());
    &rest[..end]
}

/// Whether the (lowercased) name/description marks a cam / telesync / screener source.
fn is_cam_source(lower: &str) -> bool {
    CAM_TAG_RE.is_match(lower)
        || lower.lines().any(|line| {
            let tags = cam_word_part(line);
            CAM_WORD_RE.is_match(tags)
                || TS_RE.is_match(tags)
                || BRACKET_RE.captures_iter(line).any(|group| {
                    let group = &group[1];
                    // Padded so a lone `[TS]` meets `TS_RE`'s separators; a bracketed `….ts` file
                    // name is still the container, not a telesync tag.
                    CAM_WORD_RE.is_match(group)
                        || (TS_RE.is_match(&format!(" {group} ")) && !group.ends_with(".ts"))
                })
        })
}

// A bare `ts` telesync tag, but NOT a trailing `.ts` container extension. A bare `ts` counts only
// with a separator after it, and `is_cam_source` matches this one line at a time (a line's
// `cam_word_part`, or a padded bracket group of it), so a line ending `….ts` (`…1080p.HDTV.ts`, a
// real transport-stream file) is read as the container, while a mid-line telesync tag
// (`…1080p.TS.x265`, ` ts `, `-ts-`) is still caught by the quality floor. Never add `$` to the
// trailing class: it would cam-reject every `.ts` file line. A line holds no `\n`, so neither class
// lists it.
static TS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[ .\-_])ts[ .\-_]").unwrap());

// A bare `web` source token (the canonical scene tag, e.g. `…1080p.WEB.H264-GROUP`) that the
// explicit `web-dl`/`webrip`/etc. checks miss. Separator-bounded (start/end, space, `.`, `-` or `_`
// on both sides; it only ever sees one line, so no `\n`) so it matches `WEB` as a standalone token
// but not a substring of another word (`webrip` is handled explicitly; `spiderweb` won't match).
// Without this, a bare-`WEB` release falls to `Source::Other`, counting as a source nobody knows and
// blocking a legitimate HDTV→WEB upgrade. Like the bare cam words it is matched only in a line's
// `tag_part`, so the title word in
// `Charlotte's.Web.2006.720p.HDTV` doesn't make an HDTV release WEB. A show line's tag part still
// holds its episode title (`S01E05.Web.of.Lies.720p.HDTV`), as does a pack's file line
// (`05 - Web of Lies.mkv`), so the bare token also counts only when the text names no other source
// (`NON_WEB_SOURCE_TAGS`): a release is never both HDTV and WEB.
static WEB_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[ ._-])web(?:[ ._-]|$)").unwrap());
// Source tags a bare `web` token never sits beside on a real WEB release (BluRay/REMUX win earlier).
const NON_WEB_SOURCE_TAGS: [&str; 5] = ["hdtv", "pdtv", "sdtv", "tvrip", "dvdrip"];

// A separator-bounded `multi` (multi-language) token — see the language-parsing loop in `parse`.
// It runs on the joined `name\ndescription` text, so `\n` is a separator here.
static MULTI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[ ._\n-])multi(?:[ ._\n-]|$)").unwrap());

// A WHOLE subtitle-marker token: `sub`, `subs`, `subbed`, `subtitle(s)`, `hardsub(s)`, `softsub(s)`.
// The trailing `\b` keeps a word that merely starts with `sub` (`SUBFRENCH`, `Suburbia`) out.
const SUB_MARKER: &str = r"(?:hard|soft)?sub(?:s|bed|titles?)?\b";
// What may sit between a language word / `multi` and an adjacent subtitle marker. Never `\n`: the
// marker must be on the same line of the joined Torrentio name/description.
const SUB_SEP: &str = r"[ ._\-\[\]():,/+]*";
// A subtitle marker at the START of the text after a token (`ENG SUB`, `Eng.Subs`, `Multi Subs`).
static SUB_AFTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{SUB_SEP}{SUB_MARKER}")).unwrap());
// A subtitle marker at the END of the text before a token (`SUB.ITA`, `Subtitles: English`).
static SUB_BEFORE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\b{SUB_MARKER}{SUB_SEP}$")).unwrap());
// Text made only of those separators (two tokens are adjacent).
static SUB_SEP_ONLY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{SUB_SEP}$")).unwrap());

// The tags of a codec or a picture that are short enough to occur inside a word (`DVDRip`, `DAV1D`)
// count only as a token of their own. `\b` bounds one inside brackets too (`[DV HDR10]`, `[AV1]`).
// It counts `_` as a word character, so these run on `parse`'s text with `_` mapped to `.`.
static DV_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bdv\b").unwrap());
static HLG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bhlg\b").unwrap());
static SDR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bsdr\b").unwrap());
static AV1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bav1\b").unwrap());
static ANOTHER_CODEC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:xvid|divx|mpeg-?2|vc-?1)\b").unwrap());
// `H.265` and `H.264` however the letter and the number are joined (`H 265`, `H-265`). `h265` and
// `h.265` also count inside a word (`DDP5.1H.265`), see `detect_codec`.
static H265_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bh[ .-]?265\b").unwrap());
static H264_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bh[ .-]?264\b").unwrap());
// Dolby Vision written out, however its two words are joined, or as `DoVi` at the start of a word,
// so that `DoViHDR10` counts and `Ludovic` does not.
static DOLBY_VISION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"dolby[ .-]?vision|\bdovi").unwrap());

/// The codec the (lowercased) name/description states.
fn detect_codec(lower: &str) -> Option<Codec> {
    let states_any = |tags: &[&str]| tags.iter().any(|tag| lower.contains(tag));
    if states_any(&["x265", "h265", "h.265", "hevc"]) || H265_RE.is_match(lower) {
        Some(Codec::Hevc)
    } else if AV1_RE.is_match(lower) {
        Some(Codec::Av1)
    } else if states_any(&["x264", "h264", "h.264", "avc"]) || H264_RE.is_match(lower) {
        Some(Codec::H264)
    } else if ANOTHER_CODEC_RE.is_match(lower) {
        Some(Codec::Another)
    } else {
        None
    }
}

/// Whether the (lowercased) name/description says HDR10+. `hdr10p` is also the start of
/// `hdr10plus`.
fn says_hdr10_plus(lower: &str) -> bool {
    lower.contains("hdr10+") || lower.contains("hdr10p")
}

/// The picture the (lowercased) name/description states, and whether it mentions HDR. Dolby Vision
/// is "only" here, with another picture beside it as the mention: [`dolby_vision`] says which of the
/// two it is, once every name has been read.
fn detect_picture(lower: &str) -> (Option<Picture>, bool) {
    // `hdr` is a substring test, so a glued `2160pHDR` still counts, run with the common tokens that
    // contain it and say nothing of HDR removed first: `HDRip` (a plain HD rip), `HDRezka` (a
    // Russian voice-over studio label) and `HDRemux` (a glued "HD Remux").
    let text = lower
        .replace("hdrip", " ")
        .replace("hdrezka", " ")
        .replace("hdrem", " ");
    let picture = if says_hdr10_plus(&text) {
        Some(Picture::Hdr10Plus)
    } else if HLG_RE.is_match(&text) {
        Some(Picture::Hlg)
    } else if text.contains("hdr") {
        Some(Picture::Hdr10)
    } else if SDR_RE.is_match(&text) {
        Some(Picture::Sdr)
    } else {
        None
    };
    if DOLBY_VISION_RE.is_match(&text) || DV_RE.is_match(&text) {
        (Some(Picture::DolbyVisionOnly), picture.is_some())
    } else {
        (picture, !matches!(picture, None | Some(Picture::Sdr)))
    }
}

/// `picture`, with Dolby Vision as what the file holds: "with an HDR10 picture" when a name
/// mentions HDR, or when `source`, the nearest one its names give, is a BluRay or a Remux, whose
/// discs always carry one, and "only" for any other (rule 13 of the points design).
fn dolby_vision(
    picture: Option<Picture>,
    source: Option<crate::points::Source>,
    mentions_hdr: bool,
) -> Option<Picture> {
    use crate::points::Source::{BluRay, Remux};
    match picture? {
        Picture::DolbyVisionOnly | Picture::DolbyVisionWithHdr10 => {
            Some(if mentions_hdr || matches!(source, Some(BluRay | Remux)) {
                Picture::DolbyVisionWithHdr10
            } else {
                Picture::DolbyVisionOnly
            })
        }
        other => Some(other),
    }
}

/// What names say of the sound: one name, or several read together ([`NamedSound::or`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NamedSound {
    pub format: Option<Sound>,
    /// Which kind of DTS the names give, whatever `format` is: a name that gives TrueHD and DTS-HD
    /// MA counts as TrueHD, and a DTS track of the file is DTS-HD MA all the same (rule 37 of the
    /// points design).
    pub dts: Option<Sound>,
    /// How many channels the track of `format` has.
    pub channels: Option<Channels>,
    /// The format is Atmos, and no name says of which: the source decides it.
    atmos_alone: bool,
}

impl NamedSound {
    /// What a release's quality or its search result keeps of the names.
    pub fn stated(format: Option<Sound>, dts: Option<Sound>, channels: Option<Channels>) -> Self {
        NamedSound {
            format,
            dts,
            channels,
            atmos_alone: false,
        }
    }

    /// These names, and `farther` for what they leave out, of a file whose nearest source is
    /// `source`. Atmos alone is of the format `farther` gives, and where that gives none it is
    /// TrueHD on a BluRay or a Remux and DD+ anywhere else (rule 36 of the points design).
    fn or(self, farther: Self, source: Option<crate::points::Source>) -> Self {
        use crate::points::Source::{BluRay, Remux};
        use Sound::{DdPlus, DdPlusAtmos, TrueHd, TrueHdAtmos};
        let (mut format, mut atmos_alone) = (self.format, self.atmos_alone);
        if format.is_none() {
            (format, atmos_alone) = (farther.format, farther.atmos_alone);
        } else if atmos_alone && !farther.atmos_alone {
            let of_farther = match farther.format {
                Some(TrueHd | TrueHdAtmos) => Some(TrueHdAtmos),
                Some(DdPlus | DdPlusAtmos) => Some(DdPlusAtmos),
                _ => None,
            };
            atmos_alone = of_farther.is_none();
            format = of_farther.or(format);
        }
        if atmos_alone {
            format = Some(match source {
                Some(BluRay | Remux) => TrueHdAtmos,
                _ => DdPlusAtmos,
            });
        }
        NamedSound {
            format,
            dts: self.dts.or(farther.dts),
            channels: self.channels.or(farther.channels),
            atmos_alone,
        }
    }
}

// The formats of sound but DTS and Opus, whose tags need more care. The first group of each is the
// tag. What follows it is no letter, so that `DTS-HDChina` or `AACx` is not read for its first
// letters, but may be a digit (`DDP5.1`). `DD` alone is a title word and counts only with channels.
static SOUND_TAGS: LazyLock<Vec<(Sound, Regex)>> = LazyLock::new(|| {
    [
        (
            Sound::DtsX,
            r"(\bdts[ .:-]?x)(?:[^a-z0-9]|[1-9][ .][0-2]|$)",
        ),
        (Sound::TrueHd, r"(true-?hd)"),
        // `THD` is also the name of a group, so it needs Atmos or channels after it.
        (Sound::TrueHd, r"(\bthd)[ .-]*(?:atmos|[1-9][ .][0-2])"),
        (Sound::Lossless, r"(\b(?:flac|alac|l?pcm))(?:[^a-z]|$)"),
        (
            Sound::DdPlus,
            r"(\b(?:dd(?:p|\+|[ .-]?plus)a?|e-?ac-?3|ec-?3|dolby[ .-]?digital[ .-]?plus))(?:[^a-z]|atmos|$)",
        ),
        (Sound::Dd, r"(\b(?:ac-?3|dolby[ .-]?digital))(?:[^a-z]|$)"),
        (Sound::Dd, r"(\bdd)[ .-]*[1-9][ .][0-2]"),
        (Sound::Aac, r"(\b(?:he|q)?aac(?:[ .-]?lc)?)(?:[^a-z]|$)"),
        (
            Sound::Another,
            r"(\b(?:mp[23]|vorbis|wma|ac-?4))(?:[^a-z0-9]|$)",
        ),
    ]
    .map(|(sound, tag)| (sound, Regex::new(tag).unwrap()))
    .into()
});
// DTS with what says which of its formats it is: the second group is there for DTS-HD MA, which
// `DTS-HD` alone counts as. DTS-HD HRA and DTS-ES are DTS.
static DTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(\bdts(?:[ .-]?(?:(?:hd[ .-]?)?h(?:ra?|igh|i[ .-]?res)|es|(hd(?:[ .-]?ma)?|ma)))?)(?:[^a-z]|$)",
    )
    .unwrap()
});
// What follows the `x` of a codec written apart (`DTS.X.264`), which is none of DTS:X.
static CODEC_NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[ .-]?26[45]").unwrap());
// Opus is a word of titles and of episodes' names (`Mr. Hollands Opus`), so it counts only among
// the tags, see `sound_tags`.
static OPUS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\bopus)(?:[^a-z]|$)").unwrap());
// `DDPA` is DD+ with Atmos. `Atmosphere` is a word.
static ATMOS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:atmos|\bdd(?:p|\+|[ .-]?plus)a)(?:[^a-z]|$)").unwrap());

// The channels right after a format's tag, however the two numbers are joined (`DDP5 1`).
static CHANNELS_AFTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ .:+()\[\]-]*(?:atmos[ .-]*)?([1-9])[ .]([0-2])").unwrap());
// The channels as a number of them, or with `ch` after them.
static CH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:([1-9])[ .]([0-2])[ .-]?|([1-9]))ch(?:annels?)?\b").unwrap()
});
// The channels with nothing beside them that says what they are, see `lone_channels`.
static LONE_CHANNELS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^a-z0-9])([2567])[ .]([01])").unwrap());
// What makes two such numbers the start of a size (`5.1 GB`) or of a rate (`5.1 Mbps`). The text is
// in lower case only as far as it is ASCII, so `ГБ` is matched in either case.
static UNIT_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^ ?(?:[kmgt]i?b(?:ps|it)?|[кмгт]б(?:ит)?)(?:\P{L}|$)").unwrap()
});
// A year on either side of them makes them a day and a month, and so do two digits after them.
static YEAR_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ .-](?:(?:19|20)\d{2}(?:[^0-9p]|$)|\d{2}(?:[^0-9a-z]|$))").unwrap()
});
// Two digits after them that are no day but a depth or a rate (`5.1 10-bit`, `5.1 60 fps`,
// `5.1 23.976`). The rates with a part after the point are 23.976, 29.97 and 59.94, and `24.10bit`
// is a day and a depth.
static NO_DAY_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ .-]\d{2}(?:[ .-]?(?:bit|fps)|\.9\d{1,2}(?:[^0-9pi]|$))").unwrap()
});
// What makes them another number than the channels: a year, or the word before them.
static ANOTHER_NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:19|20)\d{2}|(?:imdb|kinopoisk|кинопоиск|кп|part|vol|volume|season|episode|ep)[ .:_-]*)$",
    )
    .unwrap()
});

/// Whether the byte `at` of the (lowercased) name/description comes after the first resolution,
/// source or codec tag of its line, where a title is over.
fn is_among_tags(lower: &str, at: usize) -> bool {
    let line = lower[..at].rfind('\n').map_or(0, |end| end + 1);
    QUALITY_TAG_RE.is_match(&lower[line..at])
}

/// Whether a format at the byte `at` of the (lowercased) name/description is no word of the title,
/// as it is in `The.DTS.Story.2019` and `Atmos.2020`: no year and no episode comes after it on its
/// line before a tag does, or one comes before it, or a tag does, or it stands in brackets. So a
/// title with neither
/// (`The.DTS.Story`) gives its word as a format, which ends once the file is read, while a file
/// that never is (`Film.AC3.DVDRip.avi`) keeps its real one.
fn is_past_the_title(lower: &str, at: usize) -> bool {
    let (before, after) = lower.split_at(at);
    let before = &before[before.rfind('\n').map_or(0, |end| end + 1)..];
    let after = after.lines().next().unwrap_or_default();
    let in_brackets = before.rfind(['[', '(']) > before.rfind([']', ')']);
    // What comes after a tag is no part of the title, and says nothing of it.
    let follows_a_tag = |m: regex::Match| QUALITY_TAG_RE.is_match(&after[..m.start()]);
    TAGS_START_RE.find(after).is_none_or(follows_a_tag)
        || in_brackets
        || TAGS_START_RE.is_match(before)
        || is_among_tags(lower, at)
}

/// Each format of sound the (lowercased) name/description states, without a mention of Atmos, and
/// where its tag ends. A word of the title counts only with channels after it.
fn sound_tags(lower: &str) -> Vec<(Sound, usize)> {
    let mut tags = Vec::new();
    let mut found = |sound: Sound, tag: Option<regex::Match>, in_place: fn(&str, usize) -> bool| {
        let Some(tag) = tag else {
            return;
        };
        if in_place(lower, tag.start()) || channels_after(&lower[tag.end()..]).is_some() {
            tags.push((sound, tag.end()));
        }
    };
    for (sound, tag) in SOUND_TAGS.iter() {
        for cap in tag.captures_iter(lower) {
            let named = cap
                .get(1)
                .filter(|m| *sound != Sound::DtsX || !CODEC_NUMBER_RE.is_match(&lower[m.end()..]));
            found(*sound, named, is_past_the_title);
        }
    }
    for cap in DTS_RE.captures_iter(lower) {
        let sound = match cap.get(2) {
            Some(_) => Sound::DtsHdMa,
            None => Sound::Dts,
        };
        found(sound, cap.get(1), is_past_the_title);
    }
    for cap in OPUS_RE.captures_iter(lower) {
        found(Sound::Another, cap.get(1), is_among_tags);
    }
    tags
}

/// How many channels the two groups of `cap` say: 6 for `5.1`. `None` when more digits follow it in
/// `text`, as in `DTS 5 1080p`, or a unit.
fn channel_count(cap: &regex::Captures, text: &str) -> Option<u32> {
    let number = |group: usize| cap.get(group)?.as_str().parse::<u32>().ok();
    let rest = &text[cap.get(0)?.end()..];
    let goes_on = rest.starts_with(|c: char| c.is_ascii_digit()) || UNIT_AFTER_RE.is_match(rest);
    (!goes_on).then_some(number(1)? + number(2)?)
}

/// How many channels `rest`, the text after a format's tag, starts with.
fn channels_after(rest: &str) -> Option<u32> {
    channel_count(&CHANNELS_AFTER_RE.captures(rest)?, rest)
}

/// The channel counts the (lowercased) name/description gives by themselves. A number such as `5.1`
/// also stands in a title (`Area 5.1`), a date (`5.1.2024`) or a mark (`IMDb 7.1`), so it counts
/// only among the tags of its line, with nothing glued to it, no year beside it and no word before
/// it that says it is another number.
fn lone_channels(lower: &str) -> impl Iterator<Item = u32> + '_ {
    let with_ch = CH_RE.captures_iter(lower).filter_map(|cap| {
        let number = |group: usize| cap.get(group)?.as_str().parse::<u32>().ok();
        number(3).or_else(|| Some(number(1)? + number(2)?))
    });
    let alone = LONE_CHANNELS_RE.captures_iter(lower).filter_map(|cap| {
        let (whole, digit) = (cap.get(0)?, cap.get(1)?);
        let (before, rest) = (&lower[..whole.start()], &lower[whole.end()..]);
        let glued = rest.starts_with(|c: char| c.is_alphanumeric());
        let is_date = YEAR_AFTER_RE.is_match(rest) && !NO_DAY_AFTER_RE.is_match(rest);
        let is_another = is_date || ANOTHER_NUMBER_RE.is_match(before);
        if glued || is_another || !is_among_tags(lower, digit.start()) {
            return None;
        }
        channel_count(&cap, lower)
    });
    with_ch.chain(alone)
}

/// The sound the (lowercased) name/description states (rule 36 of the points design). Of several
/// formats it is the first in the order of [`Sound`], with the channels that stand after its own
/// tag; where none do, the most the name gives anywhere.
fn detect_sound(lower: &str) -> NamedSound {
    let tags = sound_tags(lower);
    let says = |sound: Sound| tags.iter().any(|(of, _)| *of == sound);
    let first = tags.iter().map(|(sound, _)| *sound).min();
    let mut atmos = ATMOS_RE.find_iter(lower);
    let (format, tag, atmos_alone) = if !atmos.any(|m| is_past_the_title(lower, m.start())) {
        (first, first, false)
    } else if says(Sound::TrueHd) {
        (Some(Sound::TrueHdAtmos), Some(Sound::TrueHd), false)
    } else if says(Sound::DdPlus) {
        (Some(Sound::DdPlusAtmos), Some(Sound::DdPlus), false)
    } else {
        // `NamedSound::or` says of which format once the source is known.
        (Some(Sound::DdPlusAtmos), None, true)
    };
    let counts: Vec<(Sound, u32)> = tags
        .iter()
        .filter_map(|(sound, end)| Some((*sound, channels_after(&lower[*end..])?)))
        .collect();
    let own = counts.iter().filter(|(of, _)| Some(*of) == tag);
    let count = own.map(|(_, count)| *count).max().or_else(|| {
        let of_others = counts.iter().map(|(_, count)| *count);
        of_others.chain(lone_channels(lower)).max()
    });
    let of_dts = |sound: &Sound| matches!(sound, Sound::DtsX | Sound::DtsHdMa | Sound::Dts);
    NamedSound {
        format,
        dts: tags.iter().map(|(sound, _)| *sound).filter(of_dts).min(),
        channels: count.and_then(Channels::of),
        atmos_alone,
    }
}

/// Classify the release source from its (lowercased) name/description.
fn detect_source(lower: &str) -> Source {
    if is_cam_source(lower) {
        Source::Cam
    } else if lower.contains("remux") {
        Source::Remux
    } else if lower.contains("bluray")
        || lower.contains("blu-ray")
        || lower.contains("bdrip")
        || lower.contains("brrip")
    {
        Source::BluRay
    } else if explicit_web_tag(lower)
        || (lower.lines().any(|line| WEB_RE.is_match(tag_part(line)))
            && !NON_WEB_SOURCE_TAGS.iter().any(|tag| lower.contains(tag)))
    {
        Source::Web
    } else if lower.contains("hdtv") {
        Source::Hdtv
    } else {
        Source::Other
    }
}

/// Whether the (lowercased) text carries a WEB source tag other than the bare `web` token:
/// `WEB-DL`/`WEBRip` in any spelling, or a streaming-provider code.
fn explicit_web_tag(lower: &str) -> bool {
    lower.contains("web-dl")
        || lower.contains("webdl")
        || lower.contains("web.dl")
        || lower.contains("webrip")
        || lower.contains("web-rip")
        // Streaming-provider source tags a release may carry INSTEAD of a literal `web` token (e.g.
        // `...2160p.ATVP.DV.HDR.HEVC-FLUX`). Without these such a release falls to `Source::Other`
        // (tier 0), ranking below same-resolution HDTV and blocking the HDTV→streaming upgrade. Only
        // distinctive codes that can't occur as a substring of a common word are matched with a plain
        // `contains` (`nf.web`/`amzn.web` etc. are already caught by WEB_RE / the web-dl/webrip checks).
        || lower.contains("amzn")
        || lower.contains("dsnp")
        || lower.contains("atvp")
        || lower.contains("hmax")
        || lower.contains("hulu")
        || lower.contains("pcok")
        || lower.contains("pmtp")
        || lower.contains("itunes")
}

/// Whether the WEB source [`parse`] reads in `name` rests on nothing but a bare `web` word, in a
/// name that carries nothing else marking it as a release name: no year, SxxEyy or `Season N`
/// anchor, no resolution, codec, picture or other source tag, no explicit WEB tag (`WEB-DL`,
/// `WEBRip`, a streaming code). A line with no anchor is all tag part, so a folder titled `Web of
/// Lies` or `Web Therapy` parses as a WEB source; `selection::served_quality` reads such a folder
/// as tagging no source, as it does a folder's cam word. `Show.Complete.1080p.WEB` and
/// `Show.WEB.x264-GRP` keep their WEB tag.
pub(crate) fn web_source_is_a_title_word(name: &str) -> bool {
    let lower = name.replace('_', ".").to_ascii_lowercase();
    detect_source(&lower) == Source::Web
        && !explicit_web_tag(&lower)
        && !TAGS_START_RE.is_match(&lower)
        && detect_picture(&lower).0.is_none()
        && QUALITY_TAG_RE
            .find_iter(&lower)
            .all(|tag| tag.as_str() == "web")
}

pub fn parse(c: &RawCandidate) -> ReleaseInfo {
    let text = format!("{}\n{}", c.name, c.description);
    // The regex crate's `\b` counts `_` as a word character, so in an underscore-separated name
    // (`Movie_2019_2160p_UHD_BluRay_x265`) every `\b`-bounded matcher below (the resolution, the cam
    // and source tags, the language words) would read nothing, and a missing resolution passes a
    // "Never" on the one it leaves out. They read `tags`, the text with `_` mapped to `.` (as
    // `vfs::is_video_file` does). It has the same length, so match offsets stay valid. The size, the
    // seeders and the cached marker still read the original `text`.
    let tags = text.replace('_', ".");
    let lower = tags.to_ascii_lowercase();

    // Prefer an explicit `\d{3,4}p` resolution over a bare `4k`/`uhd` tag REGARDLESS of position: a
    // plain leftmost `captures()` would read a "4K Remastered" tag preceding an actually-`1080p`
    // release as 2160 (then wrongly exclude it with 2160p on "Never"). Take the first digit resolution
    // if any; otherwise fall back to a `4k`/`uhd` bareword → 2160.
    let resolution = {
        let mut digit_res = None;
        let mut had_4k = false;
        for cap in RES_RE.captures_iter(&tags) {
            if let Some(m) = cap.get(1) {
                if let Ok(r) = m.as_str().parse::<u16>() {
                    digit_res = Some(r);
                    break;
                }
            } else {
                had_4k = true;
            }
        }
        digit_res.or(if had_4k { Some(2160) } else { None })
    };

    let source = detect_source(&lower);
    let codec = detect_codec(&lower);
    // The source of the file decides what its Dolby Vision is, and `source` is that of all the names
    // together.
    let (picture, mentions_hdr) = detect_picture(&lower);
    let file = c
        .file_name
        .as_deref()
        .map_or_else(NamedKinds::default, |name| {
            NamedKinds::of_path(file_line(c).unwrap_or(name))
        });
    let mentions_hdr = mentions_hdr || file.mentions_hdr;
    let nearest = file
        .source
        .or(crate::points::Source::of_tier(source.tier_score()));
    let picture = dolby_vision(picture, nearest, mentions_hdr);
    let hdr10_from_disc = picture == Some(Picture::DolbyVisionWithHdr10) && !mentions_hdr;
    let sound = file.sound.or(detect_sound(&lower), nearest);

    let cached = CACHED_RE.is_match(&text) || text.contains('\u{26a1}');

    // The `💾` size wins: the description starts with the release title, so a per-episode size in a
    // pack's name (`[150MB/ep]`) would otherwise come first. Either way take the FIRST
    // `<number><unit>` whose number actually parses, rather than the first regex match: `[\d.]+` can
    // capture a non-numeric run like `1.2.3` (which fails `parse::<f64>`), and without iterating we'd
    // silently drop the size instead of trying the next candidate.
    let size_of = |cap: regex::Captures| {
        let unit_match = cap.get(2)?;
        let unit = unit_match.as_str().to_ascii_lowercase();
        let after_unit = &text[unit_match.end()..];
        // A unit running on into a word or number is part of it (`DD5.1.TBS`), not a size.
        if after_unit
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return None;
        }
        // `TB+` is the debrid-cached marker, not a size (`H.264 TB+`).
        if unit == "tb" && after_unit.starts_with('+') {
            return None;
        }
        let n: f64 = cap.get(1)?.as_str().parse().ok()?;
        let mult = match unit.as_str() {
            "tb" => 1_000_000_000_000.0,
            "gb" => 1_000_000_000.0,
            _ => 1_000_000.0,
        };
        Some((n * mult) as u64)
    };
    // A bare size under `LEAST_BYTES` is an episode's in a pack's name (`x265.40MB`) and not the
    // file's, which would put the pack last (`is_too_small`), so it is passed over.
    let size_bytes = SIZE_MARKED_RE
        .captures_iter(&text)
        .find_map(size_of)
        .or_else(|| {
            let mut bare = SIZE_RE.captures_iter(&text).filter_map(size_of);
            bare.find(|bytes| *bytes >= LEAST_BYTES)
        });

    let seeders = SEED_RE
        .captures(&text)
        .and_then(|cap| cap.get(1)?.as_str().parse::<u32>().ok());

    // Language words (full names AND scene abbreviations like `Rus`/`ITA`/`VFF`) are matched as
    // SEPARATOR-BOUNDED tokens (`\b…\b`), not raw substrings, so a longer word that merely *contains*
    // a language name doesn't inject a spurious code (e.g. "Germany" must not tag `ger`, "Frenchman"
    // must not tag `fre`, "Russell" must not tag `rus`). This mirrors the bounded `MULTI_RE`/`WEB_RE`
    // matching, so `wrong_audio_language` puts no release last for its title.
    //
    // A language word ADJACENT to a subtitle marker names a SUBTITLE language, not an audio one, and
    // is skipped — otherwise `[ENG SUB]` on a Japanese title would read as an English dub (inventing
    // a penalty) and `KOREAN…ENG.SUB` would carry `eng` (cancelling the Korean one). Two forms:
    // - prefix: the marker comes first (`SUB.ITA`, `Subtitles: English`), and every language word
    //   that directly continues such a run is a subtitle too (`Sub.ITA.ENG`);
    // - suffix: the marker follows (`ENG SUB`, `Eng.Subs`, `ENG Hardsub`) — unless that marker
    //   directly introduces the NEXT language word, in which case it is that word's prefix and this
    //   one stays audio (`iTA-ENG.Sub.ITA` = Italian + English audio, Italian subs).
    let mut languages: Vec<String> = Vec::new();
    let mut push_lang = |code: &str| {
        if !languages.iter().any(|l| l == code) {
            languages.push(code.to_string());
        }
    };
    let lang_hits: Vec<(usize, usize, &str)> = LANG_RE
        .find_iter(&lower)
        .filter_map(|m| {
            let (_, code) = LANG_WORDS.iter().find(|(w, _)| *w == m.as_str())?;
            Some((m.start(), m.end(), *code))
        })
        .collect();
    let adjacent = |from: usize, to: usize| SUB_SEP_ONLY_RE.is_match(&lower[from..to]);
    let mut prev_prefix_sub_end: Option<usize> = None;
    for (i, &(start, end, code)) in lang_hits.iter().enumerate() {
        let prefix_sub = SUB_BEFORE_RE.is_match(&lower[..start])
            || prev_prefix_sub_end.is_some_and(|prev_end| adjacent(prev_end, start));
        let suffix_sub = SUB_AFTER_RE.find(&lower[end..]).is_some_and(|marker| {
            let marker_end = end + marker.end();
            !lang_hits
                .get(i + 1)
                .is_some_and(|&(next_start, _, _)| adjacent(marker_end, next_start))
        });
        prev_prefix_sub_end = prefix_sub.then_some(end);
        if !prefix_sub && !suffix_sub {
            push_lang(code);
        }
    }
    // Torrentio renders a release's languages as regional-indicator flag emoji (🇷🇺, 🇬🇧 / 🇮🇹).
    // A flag can also name a SUBTITLE language (a VOSTFR release shows 🇫🇷), so this only ever feeds
    // the order of the search results (`rank_key`), never an exclusion; the probe is the real gate.
    for code in flag_languages(&text) {
        push_lang(code);
    }
    // `multi` (multi-language) is matched as a SEPARATOR-BOUNDED token, not a raw substring, because
    // its `mul` code is a WILDCARD in `wrong_audio_language` (it satisfies any AUDIO_LANGUAGE).
    // A raw `contains("multi")` would mis-tag `MultiSubs`/`multichannel` as multi-language and let a
    // wrong-audio release escape the language penalty for a non-default `AUDIO_LANGUAGE` user. For the
    // same reason a `multi` directly followed by a WHOLE subtitle-marker token (Torrentio's `Multi
    // Subs` = several SUBTITLE languages; `Multi.Sub`, `Multi Subtitles`) is not multi-AUDIO and
    // doesn't tag `mul` — but a word that merely starts with `sub` doesn't count, so the French scene
    // `MULTi.SUBFRENCH` (multi-audio + French subs) still does.
    if MULTI_RE
        .find_iter(&lower)
        .any(|m| !SUB_AFTER_RE.is_match(&lower[m.end()..]))
    {
        push_lang("mul");
    }

    let container = c
        .file_name
        .as_deref()
        .map(Container::from_name)
        .unwrap_or(Container::Other);

    let name = c
        .description
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .or(c.file_name.as_deref())
        .unwrap_or_default()
        .to_string();

    ReleaseInfo {
        name,
        info_hash: c.info_hash.clone(),
        file_name: c.file_name.clone(),
        resolution,
        codec,
        picture,
        hdr10_from_disc,
        sound: sound.format,
        dts: sound.dts,
        channels: sound.channels,
        languages,
        size_bytes,
        seeders,
        cached,
        container,
        source,
        read: None,
    }
}

/// The path of the file the search result `c` plays, when that is only a part of the torrent.
///
/// Torrentio's description starts with the torrent's name. The path is then the next line, which
/// ends in the file's name (`behaviorHints.filename`); otherwise the line of seeders and size
/// follows.
fn file_line(c: &RawCandidate) -> Option<&str> {
    let line = c.description.lines().nth(1)?;
    (line.rsplit('/').next() == c.file_name.as_deref()).then_some(line)
}

/// Whether the search result `c` shows that its torrent holds several films (rule 35): it names a
/// file inside the torrent whose name and the torrent's name clean to different titles.
///
/// A result with no [`file_line`] names no file inside the torrent and shows no set, whatever its
/// file is called: a single film's file is often named in another language than its torrent, or
/// shorter. The file's own name is cleaned, not its folder's or the torrent's, so a numbered film
/// of a collection (`22 - Quantum of solace.mkv`) is read as itself. A file smaller than a feature
/// (`acquire::FEATURE_MIN_BYTES`, by the result's `💾` size, which is the file's own on such a
/// line) is an extra Torrentio lists apart, such as `The Making of …`, and shows nothing.
pub fn search_result_shows_a_set(c: &RawCandidate) -> bool {
    let Some(file_name) = c.file_name.as_deref() else {
        return false;
    };
    if file_line(c).is_none() {
        return false;
    }
    let torrent_name = c.description.lines().next().unwrap_or_default();
    if parse(c)
        .size_bytes
        .is_some_and(|bytes| bytes < crate::acquire::FEATURE_MIN_BYTES)
    {
        return false;
    }
    let title_of = |name: &str| {
        crate::identification::normalize_title(&crate::identification::clean_name(name).0)
    };
    let file_title = title_of(file_name);
    !file_title.is_empty() && file_title != title_of(torrent_name)
}

/// Language words tagged in a release's name/description (matched separator-bounded via `LANG_RE`).
///
/// Known limitation: a title that itself contains one of these words (`The Italian Job`, `My Big Fat
/// Greek Wedding`, `The Danish Girl`) tags that language on EVERY one of its releases. That penalty
/// is shared by all of them, so it only reorders the ones that also carry `MULTi` or the required
/// language — accepted rather than plumbing the requested title into `parse`.
const LANG_WORDS: &[(&str, &str)] = &[
    ("english", "eng"),
    ("french", "fre"),
    ("german", "ger"),
    ("spanish", "spa"),
    ("italian", "ita"),
    ("russian", "rus"),
    ("hindi", "hin"),
    ("japanese", "jpn"),
    ("korean", "kor"),
    ("portuguese", "por"),
    ("polish", "pol"),
    ("ukrainian", "ukr"),
    ("dutch", "dut"),
    ("czech", "cze"),
    ("hungarian", "hun"),
    ("finnish", "fin"),
    ("swedish", "swe"),
    ("danish", "dan"),
    ("norwegian", "nor"),
    ("turkish", "tur"),
    ("greek", "gre"),
    ("hebrew", "heb"),
    ("arabic", "ara"),
    ("chinese", "chi"),
    ("thai", "tha"),
    ("vietnamese", "vie"),
    ("tamil", "tam"),
    ("telugu", "tel"),
    ("malayalam", "mal"),
    ("kannada", "kan"),
    // Scene/tracker abbreviations (3+ letters only — a 2-letter token like `it`/`de`/`es` collides
    // with ordinary words in release names). French variants: `vff` (VF France), `vfq` (VF Québec),
    // `vfi` (VF internationale), `truefrench`; Spanish: `castellano` (Spain), `latino` (LatAm);
    // Portuguese: `dublado` (Brazilian dub).
    ("eng", "eng"),
    ("rus", "rus"),
    ("ita", "ita"),
    ("ger", "ger"),
    ("deu", "ger"),
    ("fre", "fre"),
    ("fra", "fre"),
    ("vff", "fre"),
    ("vfq", "fre"),
    ("vfi", "fre"),
    ("truefrench", "fre"),
    ("spa", "spa"),
    ("esp", "spa"),
    ("castellano", "spa"),
    ("latino", "spa"),
    ("por", "por"),
    ("dublado", "por"),
    ("pol", "pol"),
    ("jpn", "jpn"),
    ("kor", "kor"),
    ("hin", "hin"),
    ("ukr", "ukr"),
    // `multi` is intentionally NOT here — it's matched separator-bounded via `MULTI_RE` (see `parse`)
    // because its `mul` code is a wildcard in `wrong_audio_language`. Subtitle-only markers
    // (`vostfr`, `napisy`, `subs`) are deliberately absent too: they say nothing about the AUDIO
    // language.
];

/// Torrentio's regional-indicator flags, keyed by the 2-letter country code they spell, mapped to
/// the ISO 639-2/B code(s) of that country's language ([`wrong_audio_language`]'s form). A flag
/// Torrentio uses for several languages maps to all of them: 🇮🇳 stands for Hindi, Tamil or Telugu
/// audio (and other Indian languages), so it satisfies a requirement for any of them while still
/// marking a release as a dub for, say, an English title.
const FLAG_LANGS: &[(&str, &[&str])] = &[
    ("GB", &["eng"]),
    ("US", &["eng"]),
    ("RU", &["rus"]),
    ("FR", &["fre"]),
    ("IT", &["ita"]),
    ("ES", &["spa"]),
    ("MX", &["spa"]),
    ("DE", &["ger"]),
    ("PT", &["por"]),
    ("BR", &["por"]),
    ("PL", &["pol"]),
    ("CZ", &["cze"]),
    ("SK", &["slo"]),
    ("NL", &["dut"]),
    ("JP", &["jpn"]),
    ("KR", &["kor"]),
    ("CN", &["chi"]),
    ("TW", &["chi"]),
    ("IN", &["hin", "tam", "tel", "mal", "kan"]),
    ("UA", &["ukr"]),
    ("HU", &["hun"]),
    ("BG", &["bul"]),
    ("RS", &["srp"]),
    ("HR", &["hrv"]),
    ("DK", &["dan"]),
    ("SE", &["swe"]),
    ("NO", &["nor"]),
    ("FI", &["fin"]),
    ("TR", &["tur"]),
    ("IL", &["heb"]),
    ("GR", &["gre"]),
    ("RO", &["rum"]),
    ("LT", &["lit"]),
    ("LV", &["lav"]),
    ("EE", &["est"]),
    ("SI", &["slv"]),
    ("SA", &["ara"]),
    ("IR", &["per"]),
    ("VN", &["vie"]),
    ("ID", &["ind"]),
    ("MY", &["may"]),
    ("TH", &["tha"]),
];

/// Map each regional-indicator flag emoji in `text` (a pair of chars in `U+1F1E6..=U+1F1FF`, which
/// spell a 2-letter country code `A`–`Z`) to its language code(s) via `FLAG_LANGS`, in order of
/// appearance. Consecutive indicators pair up left to right (so `🇬🇧🇮🇹` is GB, IT); a lone indicator
/// and an unknown country are ignored.
fn flag_languages(text: &str) -> Vec<&'static str> {
    const RI_A: u32 = 0x1F1E6;
    let ri = |c: char| {
        let v = c as u32;
        (RI_A..=RI_A + 25)
            .contains(&v)
            .then(|| char::from(b'A' + (v - RI_A) as u8))
    };
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let Some(first) = ri(c) else { continue };
        let Some(second) = chars.peek().copied().and_then(ri) else {
            continue;
        };
        chars.next();
        let country: String = [first, second].iter().collect();
        if let Some((_, codes)) = FLAG_LANGS.iter().find(|(cc, _)| *cc == country) {
            out.extend_from_slice(codes);
        }
    }
    out
}

// Word-boundary alternation of the `LANG_WORDS` names, built once from the table above so the two
// can never drift. Matched against the lowercased text in `parse`.
static LANG_RE: LazyLock<Regex> = LazyLock::new(|| {
    let alt = LANG_WORDS
        .iter()
        .map(|(w, _)| *w)
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(r"\b({alt})\b")).unwrap()
});

/// What keeps a release from being fetched whatever its points are (rule 9 of the points design),
/// in the order [`hard_filter`] asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HardFilter {
    /// A cam, telesync, telecine, screener, R5 or workprint.
    Cam,
    /// An admin gave this kind "Never".
    RuledOut(AKind),
    /// The debrid service does not hold it ready and nobody shares it, so it cannot be fetched.
    NotReadyNoSeeders,
}

/// The first hard filter that drops `r` under `prefs`, or `None`. A name that gives no resolution,
/// or says nothing of a kind, is not dropped for it: many good releases leave it out. The
/// resolution the size of the image gives, of a file read before, counts before that of the name.
pub(crate) fn hard_filter(r: &ReleaseInfo, prefs: &QualityPrefs) -> Option<HardFilter> {
    if r.source == Source::Cam {
        Some(HardFilter::Cam)
    } else if let Some(kind) = prefs.points.ruled_out(&r.kinds()) {
        Some(HardFilter::RuledOut(kind))
    } else if not_ready_no_seeders(r) {
        Some(HardFilter::NotReadyNoSeeders)
    } else {
        None
    }
}

/// [`hard_filter`]'s last question.
fn not_ready_no_seeders(r: &ReleaseInfo) -> bool {
    !r.cached && r.seeders == Some(0)
}

/// Whether only what an admin set drops `r` under `prefs`, "Never" for one of its kinds: it is no
/// camera recording, and is ready or shared. Such a release is the one an admin may pick anyway
/// (rule 32 of the points design).
pub(crate) fn dropped_by_settings_alone(r: &ReleaseInfo, prefs: &QualityPrefs) -> bool {
    matches!(hard_filter(r, prefs), Some(HardFilter::RuledOut(_))) && !not_ready_no_seeders(r)
}

/// What decides between two releases of equal points and an equally known source (rule 11 of the
/// points design): 2,000 for a file DMM can check, up to 2,000 for those who share it, and up to
/// 3,000 for its size. It never decides a replacement.
fn among_equals(r: &ReleaseInfo) -> i64 {
    let checkable = if r.container.is_verifiable() {
        2_000
    } else {
        0
    };
    let shared = i64::from(r.seeders.unwrap_or(0).min(1000)) * 2;
    let size = match r.size_bytes {
        None => 0,
        // The upper bound leaves room for a Remux of 40 GB.
        Some(bytes) if (LEAST_BYTES..=80_000_000_000).contains(&bytes) => {
            (bytes / 1_000_000_000).min(15) as i64 * 200
        }
        Some(_) => -4_000,
    };
    checkable + shared + size
}

/// What the search result `c` holds of the title searched: `Film` when no episode was searched;
/// for the episode `searched`, `Seasons` when its name names several seasons, `ThisEpisode` for
/// a single episode, `Season` for a pack of one season whose name carries no episode code, and
/// `Unknown` otherwise, a range or a handful of episodes (`S01E01-E05`, `S01E01E02`) among them.
///
/// `searched` and the seasons answered are TMDB's. `numbering` translates the seasons of a name of
/// a show the search numbers differently: two of its seasons can be one `Season`, and a pack of
/// part of a season ([`part_of`]), or of a season TMDB does not list, is `Unknown`.
pub(crate) fn holds_of(
    c: &RawCandidate,
    searched: Option<(u32, u32)>,
    numbering: Option<&Numbering>,
) -> Holds {
    if searched.is_none() {
        return Holds::Film;
    }
    match named_seasons(c, searched, numbering) {
        Some(NamedSeasons::Whole(season)) => Holds::Season(season),
        Some(NamedSeasons::Several(first, last)) => Holds::Seasons(first, last),
        Some(NamedSeasons::PartOf(_) | NamedSeasons::NotInTmdb(_)) => Holds::Unknown,
        None if crate::upgrade::is_single_episode_stream(c) => Holds::ThisEpisode,
        None => Holds::Unknown,
    }
}

/// The TMDB season the search result `c` holds only part of, for the episode `searched` of a show
/// translated by `numbering`: the search can have one season of TMDB's as two.
pub(crate) fn part_of(
    c: &RawCandidate,
    searched: Option<(u32, u32)>,
    numbering: Option<&Numbering>,
) -> Option<u32> {
    match named_seasons(c, searched, numbering) {
        Some(NamedSeasons::PartOf(season)) => Some(season),
        _ => None,
    }
}

/// The TMDB seasons of a result named for whole seasons; `None` for one named for anything less.
fn named_seasons(
    c: &RawCandidate,
    searched: Option<(u32, u32)>,
    numbering: Option<&Numbering>,
) -> Option<NamedSeasons> {
    let name = c.description.lines().next().unwrap_or_default();
    let (first, last) = match crate::vfs::season_span(name) {
        Some(span) => span,
        // A pack whose name carries an episode code holds a range or a handful of episodes, not
        // necessarily the whole season.
        None if crate::upgrade::is_pack_stream(c) && crate::vfs::parse_se_all(name).is_empty() => {
            let season = crate::vfs::season_tokens(name).0?;
            (season, season)
        }
        None => return None,
    };
    Some(match numbering {
        Some(numbering) => numbering.named_seasons(first, last, searched),
        None if first == last => NamedSeasons::Whole(first),
        None => NamedSeasons::Several(first, last),
    })
}

/// Whether the name of `r` gives only sound in languages `prefs` does not want: it names (or flags)
/// audio languages and none of them — nor a `mul` multi-audio tag — satisfies a CONCRETE requirement:
/// one language (`Lang`), or any of several (`AnyOf` — `Original` resolved against the title's TMDB
/// original + spoken languages by `with_resolved_audio`). A raw `Original` has no per-title context,
/// so it never applies; nor does it to an untagged release, or when a wanted language is "no
/// language" (TMDB `xx`, a dialogue-free title — `probe::verify` skips its audio check too).
pub fn wrong_audio_language(r: &ReleaseInfo, prefs: &QualityPrefs) -> bool {
    let wants: &[String] = match &prefs.audio {
        AudioReq::Lang(want) => std::slice::from_ref(want),
        AudioReq::AnyOf(wants) => wants,
        AudioReq::Original => &[],
    };
    if wants.is_empty()
        || r.languages.is_empty()
        || wants.iter().any(|w| crate::probe::is_no_language(w))
    {
        return false;
    }
    // Compare with `probe::lang_eq`, exactly as `probe::verify` does: it normalises both sides to
    // ISO 639-2 (3-letter) and knows macrolanguages. `AudioReq::parse` only lowercases the
    // configured value, so a 2-letter `AUDIO_LANGUAGE` (e.g. `en`) must map to `eng` to match a
    // release tagged "English" (parsed to `eng`); a raw `l == want` would otherwise penalise the
    // CORRECT-language release here even though the probe accepts it — an inconsistency between
    // acquisition ranking and verification.
    !r.languages
        .iter()
        .any(|l| l == "mul" || wants.iter().any(|w| crate::probe::lang_eq(l, w)))
}

/// The least a file of a film or an episode can hold: a sample is tens of MB, and an episode of 22
/// minutes in 720p can be under 300 MB.
const LEAST_BYTES: u64 = 50_000_000;

/// Whether the file of `r` is known to be under [`LEAST_BYTES`], so a sample or a fake whatever its
/// name promises. A short film can be that small, so it is not dropped.
pub(crate) fn is_too_small(r: &ReleaseInfo) -> bool {
    r.size_bytes.is_some_and(|bytes| bytes < LEAST_BYTES)
}

/// Whether `r` comes after every other release as ready as it is, and never takes the place of a
/// copy: its name gives only other languages ([`wrong_audio_language`], rule 10 of the points
/// design), or its file is too small to be one ([`is_too_small`], ruling 33 of the points plan).
pub(crate) fn comes_last(r: &ReleaseInfo, prefs: &QualityPrefs) -> bool {
    wrong_audio_language(r, prefs) || is_too_small(r)
}

/// The candidates no hard filter drops ([`hard_filter`]), best first by [`rank_key`].
pub fn rank(candidates: Vec<ReleaseInfo>, prefs: &QualityPrefs) -> Vec<ReleaseInfo> {
    let mut scored: Vec<(RankKey, ReleaseInfo)> = candidates
        .into_iter()
        .filter_map(|r| Some((rank_key(&r, prefs)?, r)))
        .collect();
    scored.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    scored.into_iter().map(|(_, r)| r).collect()
}

/// The one order of search results, the greater first (rules 9 to 11 of the points design): ready
/// at the debrid service, not one that [`comes_last`], the points, a known source, and then
/// [`among_equals`].
pub(crate) type RankKey = (bool, bool, i64, bool, i64);

/// The key [`rank`] orders `r` by under `prefs`, or `None` when a hard filter drops it. The upgrade
/// engine orders what it finds by it too, so it stages the release acquisition would fetch.
pub(crate) fn rank_key(r: &ReleaseInfo, prefs: &QualityPrefs) -> Option<RankKey> {
    if hard_filter(r, prefs).is_some() {
        return None;
    }
    let kinds = r.kinds();
    Some((
        r.cached,
        !comes_last(r, prefs),
        prefs.points.total(&kinds),
        kinds.source.is_some(),
        among_equals(r),
    ))
}

/// What names say of a file's codec, picture and sound: one name, or several read together
/// ([`NamedKinds::or`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct NamedKinds {
    pub codec: Option<Codec>,
    pub picture: Option<Picture>,
    pub sound: NamedSound,
    /// One of the names says HDR10+, whatever the picture is.
    pub hdr10_plus: bool,
    /// One of the names mentions HDR, Dolby Vision aside.
    mentions_hdr: bool,
    /// The source the nearest name that gives one gives.
    source: Option<crate::points::Source>,
}

impl NamedKinds {
    /// What the names on the path of a file say: its own, then those of its folders, the nearest
    /// first (rule 15 of the points design).
    pub fn of_path(path: &str) -> Self {
        path.rsplit('/')
            .filter(|name| !name.is_empty())
            .map(Self::of_name)
            .reduce(Self::or)
            .unwrap_or_default()
    }

    fn of_name(name: &str) -> Self {
        let lower = name.replace('_', ".").to_ascii_lowercase();
        let (picture, mentions_hdr) = detect_picture(&lower);
        // `Web of Lies` is a title.
        let source = (!web_source_is_a_title_word(name))
            .then(|| crate::points::Source::of_tier(detect_source(&lower).tier_score()))
            .flatten();
        NamedKinds {
            codec: detect_codec(&lower),
            picture: dolby_vision(picture, source, mentions_hdr),
            sound: detect_sound(&lower).or(NamedSound::default(), source),
            hdr10_plus: says_hdr10_plus(&lower),
            mentions_hdr,
            source,
        }
    }

    /// What the name of the release `r` says.
    pub fn of_release(r: &ReleaseInfo) -> Self {
        Self::of_kinds(
            r.named_kinds(),
            r.hdr10_from_disc,
            NamedSound::stated(r.sound, r.dts, r.channels),
        )
    }

    /// What the quality `q`, which holds what the names of its release said, says.
    pub fn of_quality(q: &QualitySummary) -> Self {
        Self::of_kinds(
            q.kinds(),
            q.hdr10_from_disc,
            NamedSound::stated(q.sound, q.dts, q.channels),
        )
    }

    fn of_kinds(kinds: Kinds, hdr10_from_disc: bool, sound: NamedSound) -> Self {
        NamedKinds {
            codec: kinds.codec,
            picture: kinds.picture,
            sound,
            hdr10_plus: kinds.picture == Some(Picture::Hdr10Plus),
            mentions_hdr: !hdr10_from_disc
                && !matches!(
                    kinds.picture,
                    None | Some(Picture::Sdr | Picture::DolbyVisionOnly)
                ),
            source: kinds.source,
        }
    }

    /// Whether the picture is "with an HDR10 picture" for its disc alone, as
    /// [`QualitySummary::hdr10_from_disc`] records it.
    pub fn hdr10_from_disc(&self) -> bool {
        self.picture == Some(Picture::DolbyVisionWithHdr10) && !self.mentions_hdr
    }

    /// These names, and `farther` for what they leave out.
    ///
    /// The nearest name that says anything of the picture gives it. What Dolby Vision is comes from
    /// all of them ([`dolby_vision`]): from a mention of HDR in any (ruling 13 of the points plan),
    /// and else from the nearest source, so a farther BluRay says nothing of a WEB file.
    pub fn or(self, farther: Self) -> Self {
        let source = self.source.or(farther.source);
        let mentions_hdr = self.mentions_hdr || farther.mentions_hdr;
        NamedKinds {
            codec: self.codec.or(farther.codec),
            picture: dolby_vision(self.picture.or(farther.picture), source, mentions_hdr),
            sound: self.sound.or(farther.sound, source),
            hdr10_plus: self.hdr10_plus || farther.hdr10_plus,
            mentions_hdr,
            source,
        }
    }
}

/// A compact, serialisable snapshot of a release's quality, recorded on `TitleCopy` at acquire
/// time so the upgrade engine can compare a fresh candidate against what we own without
/// re-parsing the provider listing. All primitives (no enum serde needed); `source_tier` is
/// `Source::tier_score()`, so a larger value is a higher tier.
///
/// Its points are never stored (rule 30 of the points design): `points.rs` works them out from
/// [`Self::kinds`] whenever they are used. The stored form still holds a `score`, without which the
/// build before the points cannot read a record ([`score_of_the_build_before`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(into = "Stored")]
pub struct QualitySummary {
    pub cached: bool,
    pub source_tier: i64,
    pub resolution: u16,
    /// The release's audio/subtitle tracks could NOT be checked: `observe` accepted it on a probe
    /// `Accept` (an unreadable container — `.avi`, an MP4 whose `moov` couldn't be read — or no
    /// tracks), or it is an account-mirror copy whose file isn't MKV/MP4 (the schema-v8 migration
    /// backfills it for existing records a `selection` entry serves from such a file).
    /// `points::improvement` lets an equal-quality cached release
    /// replace such a copy, and the upgrade pass only ever adopts a probe `Pass`, so an unchecked
    /// copy is swapped for a checked one and never the reverse. `false` (the serde default) for a
    /// record persisted before the flag existed.
    #[serde(default)]
    pub unverified: bool,
    /// The codec the names state, or the file itself on a quality `languages.rs` judged. `None`
    /// when nothing states one, and on a record written before it was read, which the quality
    /// backfill then fills.
    #[serde(default)]
    pub codec: Option<Codec>,
    /// The picture, found as the codec is.
    #[serde(default)]
    pub picture: Option<Picture>,
    /// [`ReleaseInfo::hdr10_from_disc`] of the release's name: a file of it whose own name gives
    /// another source is then in Dolby Vision only. `false` on a record written before.
    #[serde(default)]
    pub hdr10_from_disc: bool,
    /// The format of the sound the names state, or on a quality `languages.rs` judged that of the
    /// file's track that counts (rule 38). Found as the codec is.
    #[serde(default)]
    pub sound: Option<Sound>,
    /// Which kind of DTS the names give, beside a format that comes before it too
    /// ([`NamedSound::dts`]).
    #[serde(default)]
    pub dts: Option<Sound>,
    /// How many channels the names say the sound has, or those of that track.
    #[serde(default)]
    pub channels: Option<Channels>,
    /// The resolution the size of the image gives, on a quality `languages.rs` judged. It counts
    /// before the one a name gives, which can be wrong. Apart from `resolution`, which holds what a name gives.
    #[serde(skip)]
    pub image_resolution: Option<Resolution>,
    /// The file still has to be read for its picture (rule 19), or for its sound while that can make
    /// a difference (rule 40), on a quality `languages.rs` judged. `points::Rank::due` asks it.
    #[serde(skip)]
    pub kinds_due: bool,
    /// What the names of the release say of the sound, on a quality `languages.rs` gave the sound of
    /// the track that counts. Judged again, the quality then goes by them as it did the first time.
    #[serde(skip)]
    pub named_sound: Option<NamedSound>,
}

/// A [`QualitySummary`] as a record holds it.
#[derive(serde::Serialize)]
struct Stored {
    cached: bool,
    source_tier: i64,
    resolution: u16,
    score: i64,
    unverified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    codec: Option<Codec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    picture: Option<Picture>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hdr10_from_disc: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sound: Option<Sound>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dts: Option<Sound>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channels: Option<Channels>,
}

/// The score the build before the points works out from what a record holds of `q`: 1,000,000 when
/// it is ready, the tier of its source, 100 for each line of its resolution and 5,000 for HEVC. That
/// build adds up to 7,000 for the container, the size and the sharers, and 3,000 for HDR where it is
/// told to, which no record says. It compares copies by the number, so 0 would let it replace a copy
/// this build wrote with a worse one after a roll back (ruling 32 of the points plan). This build
/// never reads it.
fn score_of_the_build_before(q: &QualitySummary) -> i64 {
    let ready = if q.cached { 1_000_000 } else { 0 };
    let hevc = if q.codec == Some(Codec::Hevc) {
        5_000
    } else {
        0
    };
    ready + q.source_tier + i64::from(q.resolution) * 100 + hevc
}

impl From<QualitySummary> for Stored {
    fn from(q: QualitySummary) -> Self {
        let score = score_of_the_build_before(&q);
        Stored {
            cached: q.cached,
            source_tier: q.source_tier,
            resolution: q.resolution,
            score,
            unverified: q.unverified,
            codec: q.codec,
            picture: q.picture,
            hdr10_from_disc: q.hdr10_from_disc,
            sound: q.sound,
            dts: q.dts,
            channels: q.channels,
        }
    }
}

impl QualitySummary {
    /// A short label for the UI, such as `4K Remux`, `1080p BluRay` or `SD HDTV`. A resolution
    /// without a source tier is just the resolution; nothing known is `Unknown quality`.
    pub fn label(&self) -> String {
        let of_the_image = self.image_resolution.map(Resolution::height);
        let resolution = match of_the_image.unwrap_or(self.resolution) {
            0 => None,
            2160.. => Some("4K"),
            1080..=2159 => Some("1080p"),
            720..=1079 => Some("720p"),
            _ => Some("SD"),
        };
        let source = match self.source_tier {
            8_000.. => Some("Remux"),
            6_000..=7_999 => Some("BluRay"),
            3_000..=5_999 => Some("WEB"),
            1_000..=2_999 => Some("HDTV"),
            _ => None,
        };
        match (resolution, source) {
            (Some(r), Some(s)) => format!("{r} {s}"),
            (Some(r), None) => r.to_string(),
            (None, Some(s)) => s.to_string(),
            (None, None) => "Unknown quality".to_string(),
        }
    }

    /// The kinds its points are counted from (`points.rs`).
    pub fn kinds(&self) -> Kinds {
        Kinds {
            resolution: (self.image_resolution).or(Resolution::of(self.resolution)),
            source: crate::points::Source::of_tier(self.source_tier),
            codec: self.codec,
            picture: self.picture,
            sound: self.sound,
            channels: self.channels,
        }
    }

    /// The quality of a release or a file by its names, whatever would keep it from being fetched
    /// ([`hard_filter`]): a file of a resolution on "Never" keeps its own, so that it is never
    /// mistaken for one nothing is known of. A cam and an untagged source have tier 0. Always
    /// `unverified: false`: the caller sets the flag from the probe verdict once the file has been
    /// checked, or could not be. What a record keeps of a fetched release, whose files are each
    /// judged by their own readings beside it.
    pub fn of(r: &ReleaseInfo) -> Self {
        let named = NamedKinds::of_release(r);
        QualitySummary {
            cached: r.cached,
            source_tier: r.source.tier_score(),
            resolution: r.resolution.unwrap_or(0),
            codec: named.codec,
            picture: named.picture,
            hdr10_from_disc: r.hdr10_from_disc,
            sound: r.sound,
            dts: r.dts,
            channels: r.channels,
            ..Self::default()
        }
    }

    /// The quality of the release `r`, which a search found, for a comparison with a copy: that of
    /// its names, or with the kinds of its file where DMM read it before ([`ReleaseInfo::read`]).
    pub fn of_candidate(r: &ReleaseInfo) -> Self {
        let Some(read) = &r.read else {
            return Self::of(r);
        };
        QualitySummary {
            cached: r.cached,
            unverified: false,
            // The resolution of its image stands for one that no name gives, and else counts before
            // it, whatever a cap by the names does to that.
            resolution: match (read.resolution, read.image_resolution) {
                (0, Some(of_the_image)) => of_the_image.height(),
                (named, _) => named,
            },
            kinds_due: false,
            ..read.clone()
        }
    }

    /// The baseline for an owned copy with NO recorded quality (`quality: None`), or for one that
    /// sets no bar, such as a copy with the wrong sound: nothing of it is known, so any ready
    /// release whose resolution and source are known improves on it
    /// ([`crate::points::improvement`]).
    pub fn unknown() -> Self {
        QualitySummary {
            cached: true,
            ..Self::default()
        }
    }

    /// Mark this owned release as now ready at the debrid service: used when a torrent that was not
    /// ready when it was fetched has finished downloading.
    pub fn mark_cached(&mut self) {
        self.cached = true;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quality_labels() {
        let q = |resolution, source_tier| QualitySummary {
            resolution,
            source_tier,
            ..Default::default()
        };
        assert_eq!(q(2160, 8000).label(), "4K Remux");
        assert_eq!(q(1080, 6000).label(), "1080p BluRay");
        assert_eq!(q(720, 3000).label(), "720p WEB");
        assert_eq!(q(480, 1000).label(), "SD HDTV");
        assert_eq!(q(1080, 0).label(), "1080p");
        assert_eq!(q(0, 0).label(), "Unknown quality");
    }

    use super::*;
    use crate::config::{MaxResolution, SubReq};

    fn prefs() -> QualityPrefs {
        QualityPrefs {
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            points: Default::default(),
        }
    }

    /// [`prefs`] with no resolution on "Never".
    fn all_allowed() -> QualityPrefs {
        let mut prefs = prefs();
        prefs.points.turn_limit(MaxResolution::P2160);
        prefs
    }

    /// A release's place in the order, `None` for one a hard filter drops.
    fn score(r: &ReleaseInfo, prefs: &QualityPrefs) -> Option<RankKey> {
        rank_key(r, prefs)
    }

    fn raw(name: &str, desc: &str, hash: &str, file: Option<&str>) -> RawCandidate {
        RawCandidate {
            name: name.to_string(),
            description: desc.to_string(),
            info_hash: hash.to_string(),
            file_idx: None,
            file_name: file.map(String::from),
        }
    }

    /// Streams of films inside sets, as Torrentio's public search returned them for Back to the
    /// Future Part II (`tt0096874`, streams 2 and 3) and Quantum of Solace (`tt0830515`, streams 59
    /// and 464), with only `sources` cut: a flat set named in another language, a set whose film
    /// sits in a folder, and two numbered films of collections.
    const SET_STREAMS: &str = r#"{"streams": [
    {"name": "Torrentio\n4k HDR", "title": "Ritorno.Al.Futuro.The.Ultimate.Trilogy.2160p.UHD.BluRay.x265.10bit.HDR.DTS-MeM\nBack.to.the.Future.Part.II.1989.ITA.ENG.2160p.UHD.BluRay.x265.10bit.HDR.DTS-MeM.mkv\n👤 31 💾 24.14 GB ⚙️ ilCorSaRoNeRo\n🇬🇧 / 🇮🇹", "infoHash": "5bcd58de5b4438e6f6f48700343a6f65970d37cd", "fileIdx": 1, "behaviorHints": {"bingeGroup": "torrentio|4k|BluRay|x265|10bit|HDR", "filename": "Back.to.the.Future.Part.II.1989.ITA.ENG.2160p.UHD.BluRay.x265.10bit.HDR.DTS-MeM.mkv"}},
    {"name": "Torrentio\n4k HDR10+", "title": "Back to the Future 4K Bluray Collection Remux HDR10Plus Atmos 7.1\nBack to the Future Part II (1989)/Back to the Future Part II (1989) {imdb-tt0096874} [Remux-2160p][HDR10Plus][TrueHD Atmos 7.1][HEVC]-FraMeSToR.mkv\n👤 27 💾 62.24 GB ⚙️ 1337x", "infoHash": "173513e314648a5557cb53eecdc11ec248d6130a", "fileIdx": 5, "behaviorHints": {"bingeGroup": "torrentio|4k|BluRay REMUX|hevc|HDR10+", "filename": "Back to the Future Part II (1989) {imdb-tt0096874} [Remux-2160p][HDR10Plus][TrueHD Atmos 7.1][HEVC]-FraMeSToR.mkv"}},
    {"name": "Torrentio\n1080p", "title": "Джеймс Бонд. Агент 007: Антология / James Bond: Anthology (1962-2021) BDRip-HEVC 1080p | D\n007-22.Квант.милосердия.Quantum.of.Solace.2008.BDRip-HEVC.1080p.mkv\n👤 18 💾 8.21 GB ⚙️ Rutor\n🇬🇧 / 🇷🇺", "infoHash": "4f16c6a5dc12eb62c9889d38c1b86afd05075c31", "fileIdx": 23, "behaviorHints": {"bingeGroup": "torrentio|1080p|BDRip|hevc", "filename": "007-22.Квант.милосердия.Quantum.of.Solace.2008.BDRip-HEVC.1080p.mkv"}},
    {"name": "Torrentio", "title": "James Bond Ultimate Collection\n22 - Quantum of solace.mkv\n👤 0 💾 1.37 GB ⚙️ ThePirateBay", "infoHash": "c246ead515e471cea3f805789d315221357fb8d5", "fileIdx": 19, "behaviorHints": {"filename": "22 - Quantum of solace.mkv"}}
]}"#;

    /// Streams of single films from the same two searches (Quantum of Solace streams 0 and 2, Back
    /// to the Future Part II streams 45, 0 and 121), with only `sources` cut: a file named in
    /// Russian only in a torrent named in Russian and English, a file named a little shorter than
    /// its torrent, a film beside its featurettes, a disc that names no file, and an extra of 21 MB
    /// that Torrentio lists as a stream of its own.
    const SINGLE_FILM_STREAMS: &str = r#"{"streams": [
    {"name": "Torrentio\n4k DV | HDR", "title": "Квант милосердия / Quantum of Solace [2008 UHD BDRemux 2160p HDR10 Dolby Vision] Dub + 3x AVO + 2x Ukr + Original (Eng) + Sub (Rus Ukr Eng)\n👤 58 💾 59.67 GB ⚙️ Rutracker\n🇬🇧 / 🇷🇺 / 🇺🇦", "infoHash": "3cfcb38286623c79914bb9ac50a5347aa6c9d102", "fileIdx": 0, "behaviorHints": {"bingeGroup": "torrentio|4k|BluRay REMUX|10bit|DV|HDR", "filename": "Квант милосердия.2008.UHD.Blu-Ray.Remux.2160p.mkv"}},
    {"name": "Torrentio\n4k HDR", "title": "Quantum.of.Solace.2008.2160p.UHD.BluRay.X265.10bit.HDR.DTS-HD.MA.5.1-IAMABLE\n👤 46 💾 10.62 GB ⚙️ RARBG", "infoHash": "c5ed1b78af120500762d0e237099ea9d5c565069", "fileIdx": 0, "behaviorHints": {"bingeGroup": "torrentio|4k|BluRay|x265|10bit|HDR", "filename": "Quantum.of.Solace.2008.2160p.UHD.BluRay.X265-IAMABLE.mkv"}},
    {"name": "Torrentio\n4k", "title": "Back to the Future Part II (1989) Featurettes (2160p BluRay x265 HEVC AI 10bit AAC 5.1 Joy) [UTR]\nBack to the Future Part II (1989)  [2160p x265 10bit S89 Joy].mkv\n👤 14 💾 5.18 GB ⚙️ 1337x", "infoHash": "9766497ba6b1a154d90eb525835d49e321b7e86a", "fileIdx": 0, "behaviorHints": {"bingeGroup": "torrentio|4k|BluRay|hevc|10bit", "filename": "Back to the Future Part II (1989)  [2160p x265 10bit S89 Joy].mkv"}},
    {"name": "Torrentio\n4k DV | HDR10+ | HDR", "title": "Назад в будущее 2 / Back to the Future 2 [1989 UHD Blu-ray disc 2160p HDR10 HDR10+ Dolby Vision] [EUR] Dub + Sub Rus Eng + Original Eng\n👤 71 💾 84.08 GB ⚙️ Rutracker\n🇬🇧 / 🇷🇺 / 🇫🇷 / 🇮🇳", "infoHash": "0d2d6ca44e9a676b366ec92c86a0c50e08e89dfa", "behaviorHints": {"bingeGroup": "torrentio|4k|BluRay|10bit|DV|HDR10+|HDR"}},
    {"name": "Torrentio\n1080p", "title": "Back To The Future Part II 1989 30th Anniv (1080p Bluray X265 HEVC 10bit AAC 5.1 Tigole)\nThe Making of Back to the Future Part II.mkv\n👤 3 💾 21.19 MB ⚙️ MagnetDL", "infoHash": "5be4357b3f51f63f2c7a11cd703cc891bc821960", "fileIdx": 8, "behaviorHints": {"bingeGroup": "torrentio|1080p|BluRay|hevc|10bit", "filename": "The Making of Back to the Future Part II.mkv"}}
]}"#;

    fn streams(json: &str) -> Vec<RawCandidate> {
        crate::scraper::parse_streams(&serde_json::from_str(json).unwrap())
    }

    #[test]
    fn a_search_result_that_names_a_file_of_another_title_than_its_torrent_shows_a_set() {
        let sets = streams(SET_STREAMS);
        assert_eq!(sets.len(), 4);
        for c in &sets {
            assert!(search_result_shows_a_set(c), "{}", c.info_hash);
        }
    }

    #[test]
    fn a_search_result_of_a_single_film_shows_no_set() {
        let singles = streams(SINGLE_FILM_STREAMS);
        assert_eq!(singles.len(), 5);
        for c in &singles {
            assert!(!search_result_shows_a_set(c), "{}", c.info_hash);
        }
    }

    /// The regex crate's `\b` counts `_` as a word character, so the separator-bounded tag
    /// matchers read nothing in an underscore-separated name: no resolution (which lets a release
    /// past a "Never" on its own), no cam source (past the cam floor), no language. A
    /// name line without its own quality label (another addon than Torrentio) relies on them.
    #[test]
    fn underscore_separated_tags_are_read() {
        let p = prefs();
        let uhd = parse(&raw(
            "Addon",
            "Movie_2019_2160p_UHD_BluRay_x265\nRD+",
            "h",
            None,
        ));
        assert_eq!(uhd.resolution, Some(2160));
        assert_eq!(uhd.source, Source::BluRay);
        assert!(score(&uhd, &p).is_none(), "above the 1080 ceiling");

        let cam = parse(&raw("Addon", "Movie_2025_HDCAM_x264\nRD+", "h", None));
        assert_eq!(cam.source, Source::Cam);
        assert!(score(&cam, &p).is_none(), "cam floor");

        let ita = parse(&raw("Addon", "Movie_2020_ITA_1080p_WEB\nRD+", "h", None));
        assert_eq!(ita.resolution, Some(1080));
        assert_eq!(ita.source, Source::Web);
        assert_eq!(ita.languages, vec!["ita".to_string()]);

        // The size still reads from the original text.
        let sized = parse(&raw("Addon", "Movie_2020_4.7GB_x264\nRD+", "h", None));
        assert_eq!(sized.size_bytes, Some(4_700_000_000));
    }

    #[test]
    fn parses_resolution_codec_hdr_size_seeders_cached() {
        let c = raw(
            "Torrentio\n1080p",
            "Movie.2023.1080p.BluRay.x265.HDR.DDP5.1-GRP\n\u{1f4be} 8.4 GB \u{1f464} 42 \u{2699}\u{fe0f} ThePirateBay\nRD+",
            "abc",
            Some("Movie.2023.1080p.BluRay.x265.HDR.mkv"),
        );
        let r = parse(&c);
        assert_eq!(r.resolution, Some(1080));
        assert_eq!(r.codec, Some(Codec::Hevc));
        assert_eq!(r.picture, Some(Picture::Hdr10));
        assert_eq!(r.size_bytes, Some((8.4 * 1_000_000_000.0) as u64));
        assert_eq!(r.seeders, Some(42));
        assert!(r.cached);
        assert_eq!(r.container, Container::Mkv);
    }

    #[test]
    fn cached_marker_is_word_bounded_not_a_raw_substring() {
        // A real RD+/TB+ token (word-bounded) is cached; the ⚡ emoji too.
        assert!(parse(&raw("X\nRD+ 1080p", "d", "h", None)).cached);
        assert!(parse(&raw("X\n[TB+] 1080p", "d", "h", None)).cached);
        assert!(parse(&raw("X\n\u{26a1} 1080p", "d", "h", None)).cached);
        // But the letters embedded in a longer word must NOT read as cached (was a raw `contains`).
        assert!(!parse(&raw("Standard+ Edition 1080p", "d", "h", None)).cached);
        assert!(!parse(&raw("Hard+ 1080p", "d", "h", None)).cached);
    }

    #[test]
    fn explicit_digit_resolution_wins_over_a_leading_4k_tag() {
        // A "4K Remastered" marketing tag preceding an actually-1080p release must NOT read as 2160
        // (which a leftmost-match would, then wrongly exclude under a 1080 ceiling).
        assert_eq!(
            parse(&raw("Movie 4K Remastered 1080p BluRay", "d", "h", None)).resolution,
            Some(1080)
        );
        // A bare 4k/uhd tag with no explicit digit resolution still resolves to 2160.
        assert_eq!(
            parse(&raw("Movie 4K UHD BluRay", "d", "h", None)).resolution,
            Some(2160)
        );
        assert_eq!(
            parse(&raw("Movie 2160p BluRay", "d", "h", None)).resolution,
            Some(2160)
        );
    }

    #[test]
    fn framerate_suffixed_resolution_is_still_parsed_and_filtered() {
        // A framerate-glued resolution token ("2160p60") must still be read as 2160 so "Never" on
        // 2160p can exclude it — otherwise `resolution: None` lets a 4K release through the hard
        // filter (see `score`). The clean Torrentio
        // `name` line is deliberately omitted here so only the description-side token is available.
        let c = raw(
            "Torrentio",
            "Movie.2023.2160p60.WEB-DL.x265-GRP\n\u{1f4be} 30 GB \u{1f464} 9\nRD+",
            "fps",
            Some("Movie.2023.2160p60.WEB-DL.x265-GRP.mkv"),
        );
        let r = parse(&c);
        assert_eq!(r.resolution, Some(2160), "2160p60 must parse as 2160");
        // Excluded with 2160p on "Never".
        assert_eq!(score(&r, &prefs()), None);
    }

    #[test]
    fn letter_glued_resolution_token_is_still_parsed_and_filtered() {
        // A resolution token glued directly to a following bit-depth/HDR/codec marker
        // ("2160p10bit", "2160pHDR", "2160pHEVC") must still read as 2160 so "Never" on 2160p can
        // exclude it. The old trailing word-boundary made such tokens match nothing
        // (`resolution: None`), and `score` lets a None-resolution release THROUGH — the same
        // bypass the framerate-suffix case fixed, but for a glued LETTER. The clean
        // Torrentio `name` line is omitted so only the glued description-side token is available.
        for token in ["2160p10bit", "2160pHDR", "2160pHEVC"] {
            let c = raw(
                "Torrentio",
                &format!("Movie.2023.{token}.WEB-DL-GRP\n\u{1f4be} 30 GB \u{1f464} 9\nRD+"),
                "fps",
                Some("Movie.2023.mkv"),
            );
            let r = parse(&c);
            assert_eq!(r.resolution, Some(2160), "{token} must parse as 2160");
            assert_eq!(
                score(&r, &prefs()),
                None,
                "{token} must be excluded with 2160p on Never"
            );
        }
    }

    #[test]
    fn parses_4k_and_avc_and_uncached() {
        let c = raw(
            "Torrentio\n4k",
            "Show.S01E02.2160p.WEB-DL.H264-XYZ\n\u{1f4be} 15 GB \u{1f464} 3",
            "def",
            Some("Show.S01E02.2160p.WEB-DL.H264-XYZ.mp4"),
        );
        let r = parse(&c);
        assert_eq!(r.resolution, Some(2160));
        assert_eq!(r.codec, Some(Codec::H264));
        assert_eq!(r.picture, None);
        assert!(!r.cached);
        assert_eq!(r.container, Container::Mp4);
    }

    #[test]
    fn a_container_dmm_can_check_and_hevc_come_first() {
        // Vary ONE axis at a time — the old single mkv(x265)>avi(x264) assertion passed if EITHER the
        // container OR the HEVC bonus existed, masking a regression in the other.
        // (a) Container only: same codec (x265), .mkv (verifiable) vs .avi (not).
        let mkv = parse(&raw("T\n1080p", "A.1080p.x265", "h1", Some("A.1080p.mkv")));
        let avi = parse(&raw("T\n1080p", "A.1080p.x265", "h2", Some("A.1080p.avi")));
        assert!(
            score(&mkv, &prefs()).unwrap() > score(&avi, &prefs()).unwrap(),
            "a verifiable container (.mkv) must outscore a non-verifiable (.avi) at equal codec"
        );
        // (b) Codec only: same container (.mkv), HEVC (x265) vs AVC (x264), of a known source, as a
        // codec beside an unknown one earns nothing (rule 7 of the points design).
        let web = |codec: &str, hash: &str| {
            let name = format!("A.1080p.WEB.{codec}");
            parse(&raw("T\n1080p", &name, hash, Some("A.1080p.mkv")))
        };
        let (hevc, avc) = (web("x265", "h3"), web("x264", "h4"));
        assert!(
            score(&hevc, &prefs()).unwrap() > score(&avc, &prefs()).unwrap(),
            "HEVC must rank above AVC at equal container"
        );
    }

    #[test]
    fn rank_orders_by_score_desc_dropping_excluded() {
        let cands = vec![
            parse(&raw("t", "A.2160p.x265\nRD+", "h4k", Some("A.2160p.mkv"))),
            parse(&raw("t", "A.1080p.x265", "hu", Some("A.1080p.mkv"))),
            parse(&raw("t", "A.1080p.x265\nRD+", "hc", Some("A.1080p.mkv"))),
        ];
        let ranked = rank(cands, &prefs());
        assert_eq!(ranked.len(), 2, "the 2160p candidate is dropped");
        assert_eq!(ranked[0].info_hash, "hc", "cached ranks first");
        assert_eq!(ranked[1].info_hash, "hu");
    }

    /// A release whose name tags no source (`Source::Other`) is recorded with source tier 0, which
    /// the upgrade pass treats as unknown quality and replaces with any known release of as many
    /// points. Counted by its codec alone, the untagged x265 encode would be added, and the next
    /// upgrade pass would swap it for the WEB release below it. So such a release counts as the
    /// lowest in every other row (rule 7 of the points design).
    #[test]
    fn rank_puts_a_tagged_source_above_an_untagged_one_at_the_same_resolution() {
        let untagged = parse(&raw(
            "Torrentio\n1080p",
            "Show.S01E01.1080p.HEVC.x265-MeGusta\n\u{1f4be} 1.2 GB \u{1f464} 50\nRD+",
            "huntagged",
            Some("Show.S01E01.1080p.HEVC.x265-MeGusta.mkv"),
        ));
        let web = parse(&raw(
            "Torrentio\n1080p",
            "Show.S01E01.1080p.WEB.h264-GROUP\n\u{1f4be} 1.2 GB \u{1f464} 50\nRD+",
            "hweb",
            Some("Show.S01E01.1080p.WEB.h264-GROUP.mkv"),
        ));
        assert_eq!(untagged.source, Source::Other, "premise: no source tag");
        assert_eq!(web.source, Source::Web);
        assert_eq!(untagged.codec, Some(Codec::Hevc), "premise: a better codec");
        assert_eq!(web.codec, Some(Codec::H264));
        let ranked = rank(vec![untagged.clone(), web.clone()], &prefs());
        assert_eq!(ranked[0].info_hash, "hweb", "the tagged source ranks first");
        // Input order doesn't matter.
        let ranked = rank(vec![web, untagged], &prefs());
        assert_eq!(ranked[0].info_hash, "hweb");
    }

    /// A known source does not make up for what comes before it: a higher resolution, whose points
    /// are far more, or a release that is ready, still ranks above a tagged one.
    #[test]
    fn rank_keeps_resolution_and_cache_above_the_source_tie_break() {
        let p = all_allowed();
        let untagged_2160 = parse(&raw("t", "Film.2160p.x264\nRD+", "h2160", Some("F.mkv")));
        let remux_1080 = parse(&raw(
            "t",
            "Film.1080p.REMUX.x265\nRD+",
            "hremux",
            Some("F.mkv"),
        ));
        let untagged_1080 = parse(&raw("t", "Film.1080p.x265\nRD+", "h1080", Some("F.mkv")));
        let bluray_720 = parse(&raw(
            "t",
            "Film.720p.BluRay.x265\nRD+",
            "h720",
            Some("F.mkv"),
        ));
        let uncached_remux_1080 = parse(&raw(
            "t",
            "Film.1080p.REMUX.x265 \u{1f464} 500",
            "hunc",
            Some("F.mkv"),
        ));
        let ranked: Vec<String> = rank(
            vec![
                uncached_remux_1080,
                bluray_720,
                untagged_1080,
                remux_1080,
                untagged_2160,
            ],
            &p,
        )
        .into_iter()
        .map(|r| r.info_hash)
        .collect();
        assert_eq!(ranked, ["h2160", "hremux", "h1080", "h720", "hunc"]);
    }

    /// Rule 10 of the points design: among releases that are ready, one whose name gives only other
    /// languages comes after every one that does not, whatever its points.
    #[test]
    fn another_language_comes_last_among_the_ready() {
        let mut p = all_allowed();
        p.audio = AudioReq::Lang("eng".to_string());
        let wrong_2160 = parse(&raw(
            "t",
            "Film.2160p.BluRay.x265 German\nRD+",
            "hw2160",
            Some("F.mkv"),
        ));
        let right_1080 = parse(&raw(
            "t",
            "Film.1080p.BluRay.x265\nRD+",
            "hr1080",
            Some("F.mkv"),
        ));
        // Not ready, in the right language: after every ready one.
        let not_ready = parse(&raw("t", "Film.2160p.REMUX.x265", "hnot", Some("F.mkv")));
        let ranked = rank(vec![not_ready, wrong_2160, right_1080], &p);
        let order: Vec<&str> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        assert_eq!(order, ["hr1080", "hw2160", "hnot"]);

        let wrong_1080 = parse(&raw(
            "t",
            "Film.1080p.REMUX.x265 German\nRD+",
            "hw1080",
            Some("F.mkv"),
        ));
        let right_720 = parse(&raw(
            "t",
            "Film.720p.HDTV.x264\nRD+",
            "hr720",
            Some("F.mkv"),
        ));
        let ranked = rank(vec![wrong_1080, right_720], &p);
        assert_eq!(
            ranked[0].info_hash, "hr720",
            "a wrong-language 1080p still ranks below a correct 720p"
        );
    }

    #[test]
    fn multi_is_separator_bounded_not_a_substring() {
        // `MULTI` as a standalone token tags multi-language (`mul`, the audio wildcard); but
        // `MultiSubs`/`multichannel` (no separator after `multi`) must NOT — otherwise a wrong-audio
        // release escapes the language penalty for a non-default AUDIO_LANGUAGE user.
        let tagged = parse(&raw(
            "t",
            "Film.2020.MULTI.1080p.x265",
            "h",
            Some("Film.mkv"),
        ));
        assert!(
            tagged.languages.iter().any(|l| l == "mul"),
            "a standalone MULTI token must tag multi-language"
        );
        // `MultiSubs` (multi-SUBTITLES) must NOT tag multi-AUDIO.
        let subs = parse(&raw(
            "t",
            "Film.2020.German.MultiSubs.1080p",
            "h",
            Some("Film.mkv"),
        ));
        assert!(
            !subs.languages.iter().any(|l| l == "mul"),
            "MultiSubs must not be mis-tagged as multi-language"
        );
        // The German-audio + MultiSubs release is still penalised for an English-audio user.
        let mut p = prefs();
        p.audio = AudioReq::Lang("eng".to_string());
        let untagged = parse(&raw("t", "Film.1080p.x265", "h2", Some("Film.mkv")));
        assert!(
            score(&subs, &p).unwrap() < score(&untagged, &p).unwrap(),
            "German+MultiSubs must NOT escape the wrong-audio penalty via a spurious `mul` tag"
        );
    }

    #[test]
    fn language_words_are_separator_bounded_not_substrings() {
        // A language NAME embedded in a longer word must NOT inject a spurious code: "Germany" is a
        // place, not German audio; "Frenchman" is not French audio. Without bounding, a wrong-audio
        // release could escape the penalty for a concrete-AUDIO_LANGUAGE user.
        let germany = parse(&raw(
            "t",
            "Germany.Year.Zero.1948.1080p",
            "h1",
            Some("f.mkv"),
        ));
        assert!(
            !germany.languages.iter().any(|l| l == "ger"),
            "\"Germany\" (place) must not be tagged as German audio"
        );
        let frenchman = parse(&raw("t", "The.Frenchman.2019.1080p", "h2", Some("f.mkv")));
        assert!(
            !frenchman.languages.iter().any(|l| l == "fre"),
            "\"Frenchman\" must not be tagged as French audio"
        );
        // A genuine standalone language token is still tagged.
        let german = parse(&raw(
            "t",
            "Film.2020.German.1080p.x265",
            "h3",
            Some("f.mkv"),
        ));
        assert!(german.languages.iter().any(|l| l == "ger"));
        // Repeated mentions don't duplicate the code.
        let twice = parse(&raw(
            "t",
            "English.Film.2020 English.1080p",
            "h4",
            Some("f.mkv"),
        ));
        assert_eq!(
            twice.languages.iter().filter(|l| *l == "eng").count(),
            1,
            "a repeated language word must not produce duplicate codes"
        );
    }

    fn langs(name: &str, desc: &str) -> Vec<String> {
        parse(&raw(name, desc, "h", Some("f.mkv"))).languages
    }

    #[test]
    fn parse_tags_language_abbreviations() {
        // Scene/tracker abbreviations, not just full language names (e.g. `Rus`, `VFF`).
        let rus = langs("t", "Show.s01e04.WEBRip.XviD.Rus.RuDub.tv.avi");
        assert!(rus.contains(&"rus".to_string()), "{rus:?}");
        let vff = langs("t", "Film.2026.MULTi.VFF.1080p.WEBRip");
        assert!(vff.contains(&"fre".to_string()), "{vff:?}");
        assert!(vff.contains(&"mul".to_string()), "{vff:?}");
        let esp = langs("t", "Film (2026) [Bluray 1080p][Esp]");
        assert!(esp.contains(&"spa".to_string()), "{esp:?}");
        let ita_eng = langs("t", "Film.ITA.ENG.1080p");
        assert!(ita_eng.contains(&"ita".to_string()), "{ita_eng:?}");
        assert!(ita_eng.contains(&"eng".to_string()), "{ita_eng:?}");
        // Still separator-bounded: an abbreviation embedded in a longer word tags nothing.
        let embedded = langs("t", "Engaged.Russell.Italy.Spawn.Portal.1080p");
        assert!(embedded.is_empty(), "{embedded:?}");
    }

    #[test]
    fn parse_maps_torrentio_flags_to_languages() {
        // Torrentio renders a release's audio languages as regional-indicator flag emoji.
        let ru = langs("t", "👤 9 💾 1.7 GB ⚙️ EXT\n🇷🇺");
        assert_eq!(ru, vec!["rus".to_string()]);
        let gb_it = langs("t", "👤 9 💾 1.7 GB ⚙️ EXT\n🇬🇧 / 🇮🇹");
        assert!(gb_it.contains(&"eng".to_string()), "{gb_it:?}");
        assert!(gb_it.contains(&"ita".to_string()), "{gb_it:?}");
        // Adjacent flags pair up correctly; a flag that agrees with a word tag isn't duplicated; an
        // unknown flag is ignored.
        let adjacent = langs("t", "Film.English.1080p\n🇺🇸🇫🇷🇦🇶");
        assert_eq!(adjacent, vec!["eng".to_string(), "fre".to_string()]);
    }

    #[test]
    fn tmdb_pseudo_language_codes_are_not_penalised_wrongly() {
        // TMDB's non-ISO codes reach `score` through `with_resolved_audio`: `cn` (Cantonese) is
        // satisfied by a Chinese tag, `sh` (Serbo-Croatian) by a Croatian or Serbian one, and `xx`
        // (No Language) puts no requirement on the audio at all.
        let tagged = |desc: &str| parse(&raw("t", desc, "h", Some("f.mkv")));
        let want = |code: &str| {
            let mut p = prefs();
            p.audio = AudioReq::Lang(code.to_string());
            p
        };
        assert!(!wrong_audio_language(
            &tagged("Film.1080p\n🇨🇳"),
            &want("cn")
        ));
        assert!(!wrong_audio_language(
            &tagged("Film.1080p.Chinese"),
            &want("cn")
        ));
        assert!(wrong_audio_language(&tagged("Film.1080p\n🇬🇧"), &want("cn")));
        assert!(!wrong_audio_language(
            &tagged("Film.1080p\n🇭🇷"),
            &want("sh")
        ));
        assert!(!wrong_audio_language(
            &tagged("Film.1080p\n🇷🇸"),
            &want("sh")
        ));
        assert!(wrong_audio_language(&tagged("Film.1080p\n🇬🇧"), &want("sh")));
        assert!(!wrong_audio_language(
            &tagged("Film.1080p.Rus"),
            &want("xx")
        ));
        let any_of = {
            let mut p = prefs();
            p.audio = AudioReq::AnyOf(vec!["xx".into(), "en".into()]);
            p
        };
        assert!(!wrong_audio_language(&tagged("Film.1080p.Rus"), &any_of));
    }

    #[test]
    fn india_flag_covers_every_language_torrentio_renders_with_it() {
        // Torrentio shows Hindi, Tamil and Telugu audio all as 🇮🇳, so the flag says the audio is
        // one of India's languages, not which. A 🇮🇳 release of a Tamil or Telugu title is not
        // penalised; for an English title it still is.
        let flagged = parse(&raw("t", "Film.2023.1080p.WEB-DL\n🇮🇳", "h1", Some("f.mkv")));
        let untagged = parse(&raw("t", "Film.2023.1080p.WEB-DL", "h2", Some("f.mkv")));
        for want in ["hi", "ta", "te", "ml", "kn"] {
            let mut p = prefs();
            p.audio = AudioReq::Lang(want.to_string());
            assert!(!wrong_audio_language(&flagged, &p), "🇮🇳 for a {want} title");
            assert_eq!(score(&flagged, &p), score(&untagged, &p), "{want}");
        }
        let mut en = prefs();
        en.audio = AudioReq::Lang("en".to_string());
        assert!(
            wrong_audio_language(&flagged, &en),
            "🇮🇳 for an English title"
        );
        // The full language names are tagged too.
        let tamil = langs("t", "Film (2023) Tamil 1080p WEB-DL");
        assert_eq!(tamil, vec!["tam".to_string()]);
        let telugu = langs("t", "Film (2023) Telugu 1080p WEB-DL");
        assert_eq!(telugu, vec!["tel".to_string()]);
    }

    #[test]
    fn multi_subs_marker_is_not_multi_audio() {
        // Torrentio's `Multi Subs` marks multiple SUBTITLE languages: it must not tag the `mul`
        // multi-audio wildcard (which would let a wrong-audio release escape the penalty).
        let subs = langs("t", "Multi Subs / 🇷🇺");
        assert!(!subs.contains(&"mul".to_string()), "{subs:?}");
        assert!(subs.contains(&"rus".to_string()), "{subs:?}");
        let audio = langs("t", "Multi Audio / 🇬🇧 / 🇫🇷");
        assert!(audio.contains(&"mul".to_string()), "{audio:?}");
        // A separate audio MULTi token still tags `mul` even when `Multi Subs` is present too.
        let both = langs("Film.2020.MULTi.1080p", "Multi Subs / 🇫🇷");
        assert!(both.contains(&"mul".to_string()), "{both:?}");
        // Only a WHOLE subtitle token is the marker: `SUBFRENCH` (French subtitles) is a different
        // word, so the `MULTi` before it is still multi-AUDIO (French scene `MULTi` = VF + VO).
        let subfrench = langs("t", "Movie.2020.MULTi.SUBFRENCH.1080p.BluRay");
        assert!(subfrench.contains(&"mul".to_string()), "{subfrench:?}");
        // `Multi Subtitles` / `Multi.Sub` are the same subtitle marker as `Multi Subs`.
        for name in [
            "Movie.2020.1080p Multi Subtitles",
            "Movie.2020.1080p.Multi.Sub",
        ] {
            let l = langs("t", name);
            assert!(!l.contains(&"mul".to_string()), "{name}: {l:?}");
        }
    }

    #[test]
    fn subtitle_only_markers_do_not_tag_audio() {
        // VOSTFR = original audio with French subtitles; `Napisy` (Polish) = subtitles. Neither says
        // anything about the AUDIO language, so neither may tag one.
        let vostfr = langs("t", "Show S01E04 - Saison 1 VOSTFR HDTV 2026");
        assert!(vostfr.is_empty(), "{vostfr:?}");
        let napisy = langs("t", "Film.2020.1080p.WEB-DL.Napisy.PL.Subs");
        assert!(napisy.is_empty(), "{napisy:?}");
    }

    #[test]
    fn language_next_to_a_subtitle_marker_is_not_audio() {
        // Suffix form (`[ENG SUB]`, `Eng.Subs`, `ENG Hardsub`, `English Subbed`) and prefix form
        // (`SUB.ITA`, `Subtitles: English`) both name a SUBTITLE language, not an audio one.
        for name in [
            "[SubsPlease] Frieren - 01 (1080p) [ENG SUB]",
            "Frieren.S01E01.1080p.WEB-DL.Eng.Subs",
            "Frieren.S01E01.1080p.WEB-DL.ENG.Hardsub",
            "Movie.2020.1080p.WEB-DL.English.Subbed",
            "Movie.2020.1080p.WEB-DL.SUB.ITA",
            "Movie.2020.1080p.WEB-DL [Subtitles: English]",
        ] {
            let l = langs("t", name);
            assert!(l.is_empty(), "{name}: {l:?}");
        }
        // An audio tag elsewhere in the name is kept; only the subtitle one is dropped.
        for name in [
            "Movie.2020.KOREAN.1080p.WEB-DL.ENG.SUB",
            "Movie.2020.KOREAN.1080p.WEB-DL [Eng Subs]",
        ] {
            assert_eq!(langs("t", name), vec!["kor".to_string()], "{name}");
        }
        // A `Sub` that introduces a following language belongs to THAT language, so the one before
        // it stays audio (`iTA-ENG.Sub.ITA` = Italian + English audio, Italian subs) …
        let dual = langs("t", "Film.2020.iTA-ENG.Sub.ITA.1080p");
        assert_eq!(dual, vec!["ita".to_string(), "eng".to_string()]);
        // … and a prefix run lists only subtitles (`ITA.Sub.ITA.ENG` = Italian audio; Italian +
        // English subs), so the English after it isn't an audio tag either.
        let run = langs("t", "Film.2020.ITA.AC3.Sub.ITA.ENG.1080p");
        assert_eq!(run, vec!["ita".to_string()]);
        // A word that merely starts with `sub` is not a subtitle marker.
        let suburbia = langs("t", "Movie.2020.ENG.Suburbia.1080p");
        assert_eq!(suburbia, vec!["eng".to_string()]);
    }

    #[test]
    fn subtitle_language_neither_invents_nor_cancels_the_audio_penalty() {
        let with_audio = |code: &str| {
            let mut p = prefs();
            p.audio = AudioReq::Lang(code.to_string());
            p
        };
        let s =
            |name: &str, p: &QualityPrefs| score(&parse(&raw("t", name, "h", Some("f.mkv"))), p);
        // Japanese audio + English subs is what an original-audio user wants for a Japanese title:
        // the `[ENG SUB]` marker must not make it look like an English dub.
        let ja = with_audio("ja");
        assert_eq!(
            s("[SubsPlease] Frieren - 01 (1080p) [ENG SUB]", &ja),
            s("[SubsPlease] Frieren - 01 (1080p)", &ja)
        );
        // English audio + Italian subs, for an English title: no wrong-audio penalty.
        let en = with_audio("en");
        assert_eq!(
            s("Movie.2020.1080p.WEB-DL.SUB.ITA", &en),
            s("Movie.2020.1080p.WEB-DL", &en)
        );
        // Korean audio + English subs, for an English title: still penalised — the `ENG` subtitle
        // tag must not cancel the Korean audio tag's penalty.
        let kor = s("Movie.2020.KOREAN.1080p.WEB-DL.ENG.SUB", &en).unwrap();
        let plain = s("Movie.2020.1080p.WEB-DL", &en).unwrap();
        assert_eq!((plain.1, kor.1), (true, false));
        assert!(plain > kor, "kor={kor:?} plain={plain:?}");
    }

    #[test]
    fn score_penalises_russian_tagged_release_for_english_original() {
        let mut p = prefs();
        p.audio = AudioReq::Lang("en".to_string());
        let rus = parse(&raw(
            "t",
            "Show.S01E04.1080p.Rus.ColdFilm",
            "h1",
            Some("Show.mkv"),
        ));
        let web = parse(&raw("t", "Show.S01E04.1080p.WEB", "h2", Some("Show.mkv")));
        let (rus_s, web_s) = (score(&rus, &p).unwrap(), score(&web, &p).unwrap());
        assert_eq!((rus_s.1, web_s.1), (false, true));
        assert!(
            web_s > rus_s,
            "a Rus-tagged release must come after: rus={rus_s:?} web={web_s:?}"
        );
    }

    #[test]
    fn telesync_tag_at_start_of_description_is_caught() {
        // The `\n` joining name+description is a real token boundary; a `TS` telesync tag at the
        // start of the description must still hit the cam/telesync quality floor (source = Cam).
        let c = raw(
            "Movie.2020.1080p",
            "TS.x264-GRP\n\u{1f464} 5",
            "h",
            Some("Movie.mkv"),
        );
        assert_eq!(parse(&c).source, Source::Cam);
        // A real `.ts` transport-stream container (name ends `.ts`, joined as `.ts\n…`) must NOT
        // be cam-rejected.
        let container = raw("Movie.1080p.HDTV.ts", "desc", "h2", Some("Movie.ts"));
        assert_ne!(parse(&container).source, Source::Cam);
    }

    #[test]
    fn score_audio_language_is_iso_normalized() {
        // A 2-letter AUDIO_LANGUAGE (`en`) must match a release tagged "English" (parsed to `eng`),
        // consistent with probe::verify (which normalises via to_iso639_2). A raw `l == want` would
        // wrongly penalise the correct-language release.
        let mut p = prefs();
        p.audio = AudioReq::Lang("en".to_string()); // ISO 639-1
        let english = parse(&raw("t", "Film.1080p.x265 English", "h1", Some("Film.mkv"))); // languages=["eng"]
        let untagged = parse(&raw("t", "Film.1080p.x265", "h2", Some("Film.mkv")));
        assert_eq!(
            score(&english, &p).unwrap(),
            score(&untagged, &p).unwrap(),
            "a correct-language release (en→eng) must NOT be penalised vs an untagged one"
        );
        // And a genuinely wrong language is still penalised under the 2-letter setting.
        let german = parse(&raw("t", "Film.1080p.x265 German", "h3", Some("Film.mkv"))); // languages=["ger"]
        assert!(score(&german, &p).unwrap() < score(&untagged, &p).unwrap());
    }

    #[test]
    fn score_any_of_does_not_penalise_a_spoken_language() {
        // `AUDIO_LANGUAGE=original` resolved against a title whose TMDB original is `fi` but which
        // lists English as a spoken language → AnyOf([fi, en]): an English-tagged release is NOT
        // penalised, a German-tagged one still is.
        let mut p = prefs();
        p.audio = AudioReq::AnyOf(vec!["fi".to_string(), "en".to_string()]);
        let english = parse(&raw("t", "Film.1080p.x265 English", "h1", Some("Film.mkv")));
        let untagged = parse(&raw("t", "Film.1080p.x265", "h2", Some("Film.mkv")));
        let german = parse(&raw("t", "Film.1080p.x265 German", "h3", Some("Film.mkv")));
        let (en_s, un_s, de_s) = (
            score(&english, &p).unwrap(),
            score(&untagged, &p).unwrap(),
            score(&german, &p).unwrap(),
        );
        assert_eq!(
            en_s, un_s,
            "a spoken-language release must not be penalised"
        );
        assert_eq!((un_s.1, de_s.1), (true, false));
        assert!(un_s > de_s, "de={de_s:?} untagged={un_s:?}");
    }

    #[test]
    fn score_penalises_tiny_and_absurd_sizes_and_prefers_bitrate() {
        let normal = parse(&raw(
            "t",
            "A.1080p.x265\n\u{1f4be} 8 GB",
            "h1",
            Some("A.mkv"),
        ));
        // A genuine sample (a few-second clip) is tens of MB — below the 50 MB floor. A 150 MB
        // file is a legitimate short episode/film and must NOT be sample-penalised (see below).
        let tiny = parse(&raw(
            "t",
            "A.1080p.x265\n\u{1f4be} 20 MB",
            "h2",
            Some("A.mkv"),
        ));
        let absurd = parse(&raw(
            "t",
            "A.1080p.x265\n\u{1f4be} 120 GB",
            "h3",
            Some("A.mkv"),
        ));
        let bigger = parse(&raw(
            "t",
            "A.1080p.x265\n\u{1f4be} 12 GB",
            "h4",
            Some("A.mkv"),
        ));
        let remux = parse(&raw(
            "t",
            "A.1080p.x265\n\u{1f4be} 35 GB",
            "h5",
            Some("A.mkv"),
        ));
        // A legitimate short episode/film (150 MB) is NOT sample-penalised: it sits in the valid
        // band, so it ranks above a true 20 MB sample of the same points.
        let short_ep = parse(&raw(
            "t",
            "A.1080p.x265\n\u{1f4be} 150 MB",
            "h6",
            Some("A.mkv"),
        ));
        assert!(score(&normal, &prefs()).unwrap() > score(&tiny, &prefs()).unwrap());
        assert!(score(&normal, &prefs()).unwrap() > score(&absurd, &prefs()).unwrap());
        assert!(
            among_equals(&short_ep) - among_equals(&tiny) >= 4_000,
            "a 150 MB short episode must avoid the sample penalty that a 20 MB clip incurs"
        );
        // Higher bitrate (larger) preferred at the same resolution/source…
        assert!(score(&bigger, &prefs()).unwrap() > score(&normal, &prefs()).unwrap());
        // …and a 35 GB REMUX-sized file is no longer penalised (it's capped, not rejected).
        assert!(score(&remux, &prefs()).unwrap() > score(&normal, &prefs()).unwrap());
    }

    #[test]
    fn score_rejects_cam_and_telesync_sources() {
        // The quality floor: cam/telesync/screener are excluded even when cached at the ceiling.
        for marker in [
            "HDTS",
            "CAM",
            "HDCAM",
            "TELESYNC",
            "TELECINE",
            "TC", // bare telecine tag — must be rejected like HDTC/TELECINE
            "DVDScr",
            "R5",
            "TS",
            "WORKPRINT",
        ] {
            let c = raw(
                "Torrentio\n1080p",
                &format!("Movie.2025.1080p.{marker}.x265\nRD+"),
                "h",
                Some("Movie.2025.1080p.mkv"),
            );
            assert_eq!(
                score(&parse(&c), &prefs()),
                None,
                "{marker} must be rejected by the quality floor"
            );
        }
        // A real BluRay at the same resolution is accepted.
        let good = parse(&raw(
            "Torrentio\n1080p",
            "Movie.2025.1080p.BluRay.x265\nRD+",
            "h",
            Some("Movie.mkv"),
        ));
        assert!(score(&good, &prefs()).is_some());
    }

    #[test]
    fn cam_word_in_the_title_is_not_a_cam_source() {
        // The bare cam markers (`cam`, `tc`, `scr`, `r5`, `ts`) are also ordinary title words. A
        // title such as Cam (2018) must not have every one of its releases cam-rejected: the
        // markers are read only after the title, i.e. after the first year or SxxEyy token of a
        // line.
        for name in [
            "Cam.2018.1080p.NF.WEB-DL.DDP5.1.x264-NTG",
            "Spy.Cam.2023.1080p.BluRay.x264",
            "Body.Cam.2020.1080p.WEB",
            "Nanny Cam (2014) [720p] [WEBRip]",
            "Dash.Cam.S01E02.1080p.WEB.H264-GRP",
        ] {
            let c = raw(
                "Torrentio\n1080p",
                &format!("{name}\nRD+"),
                "h",
                Some("x.mkv"),
            );
            let r = parse(&c);
            assert_ne!(
                r.source,
                Source::Cam,
                "{name}: the title word is not a cam tag"
            );
            assert!(score(&r, &prefs()).is_some(), "{name} must be acquirable");
        }
        // The same file name on its own (an account-mirror copy) is clean too.
        let mirror = raw("Cam.2018.1080p.NF.WEB-DL.x264.mkv", "", "h", None);
        assert_eq!(parse(&mirror).source, Source::Web);
        // A cam tag after the year, a year-less line, a bracketed tag before the title, an
        // unambiguous tag before the year, and Torrentio's own quality line are all still caught.
        for (name, desc) in [
            ("Torrentio\n1080p", "Movie.2025.1080p.CAM.x265"),
            ("Torrentio\n1080p", "Movie.2025.HDTS.x264"),
            ("Torrentio\n720p", "Movie Name HDCAM 720p"),
            ("Torrentio\n1080p", "[HDCAM] Movie (2025)"),
            ("Torrentio\n1080p", "[CAM] Movie (2025) 1080p"),
            ("Torrentio\n1080p", "[TS] Movie (2025) 1080p"),
            ("Torrentio\n1080p", "TELESYNC Movie 2025 1080p"),
            ("Torrentio\nCAM", "Movie.2025.1080p.x264"),
            ("Torrentio\n1080p", "Cam.2018.1080p.CAM.x264"),
        ] {
            let c = raw(name, &format!("{desc}\nRD+"), "h", Some("x.mkv"));
            assert_eq!(
                parse(&c).source,
                Source::Cam,
                "{name} / {desc} is a cam source"
            );
        }
    }

    #[test]
    fn cam_word_in_an_episode_title_is_not_a_cam_source() {
        // A show's episode title follows its SxxEyy code, so a bare cam word in it sits after the
        // code. On a show line the bare markers count only from the first resolution/source/codec
        // tag on, and a year-less `Season N` pack name is split at its season token too.
        for (name, source) in [
            ("Some.Show.S02E03.Nanny.Cam.720p.HDTV.x264", Source::Hdtv),
            ("Show - S01E05 - Hidden Cam WEBDL-1080p.mkv", Source::Web),
            ("Some.Show.S01E07.The.TS.Files.1080p.WEB.H264", Source::Web),
            (
                "Some.Show.2019.S01E02.Spy.Cam.1080p.BluRay.x264",
                Source::BluRay,
            ),
            ("Dash.Cam.Season.1.1080p.WEB", Source::Web),
        ] {
            let c = raw(
                "Torrentio\n1080p",
                &format!("{name}\nRD+"),
                "h",
                Some("x.mkv"),
            );
            let r = parse(&c);
            assert_eq!(
                r.source, source,
                "{name}: the episode title is not a cam tag"
            );
            assert!(score(&r, &prefs()).is_some(), "{name} must be acquirable");
        }
        // A season pack whose description lists such an episode file is clean too.
        let pack = raw(
            "Torrentio\n720p",
            "Some.Show.S02.720p.HDTV.x264\nSome.Show.S02E03.Nanny.Cam.720p.HDTV.x264.mkv\nRD+",
            "h",
            Some("x.mkv"),
        );
        assert_ne!(parse(&pack).source, Source::Cam);
        // So is one whose listed file name carries no quality tag after the episode title (pack
        // files often don't), including one behind a `Season N/` folder.
        for desc in [
            "Some.Show.S02.1080p.WEB-DL.x264\nSome Show - S02E03 - Hidden Cam.mkv",
            "Some.Show.S02.1080p.WEB-DL.x264\nSeason 2/Some.Show.S02E03.Nanny.Cam.mkv",
            "Some.Show.S02E03.Nanny.Cam.mkv",
            "Some.Show.S02E03.Nanny.Cam",
            // An episode title that STARTS with a cam word: the token after the code counts only
            // when it is the line's only one (bar a container extension).
            "Some.Show.S01.1080p.WEB-DL.x264\nSome Show - S01E05 - Cam Girl.mkv",
            "Some.Show.S01E05.Cam.Girl.mkv",
            "Some Show - S01E07 - Screener Day.mkv",
        ] {
            let c = raw(
                "Torrentio\n1080p",
                &format!("{desc}\nRD+"),
                "h",
                Some("x.mkv"),
            );
            let r = parse(&c);
            assert_ne!(
                r.source,
                Source::Cam,
                "{desc}: the episode title is no cam tag"
            );
            assert!(score(&r, &prefs()).is_some(), "{desc} must be acquirable");
        }
        // Real cam tags on a show line are still caught: an unambiguous tag anywhere, a bracketed
        // one, and a bare one after the quality tags or right after the episode code.
        for desc in [
            "Some.Show.S01E01.720p.HDCAM",
            "Some.Show.S01E01.[CAM].mkv",
            "Some.Show.S01E01.1080p.CAM.x264",
            "Some.Show.S01E01.1080p.TS.x264",
            "Some.Show.S01E01.CAM",
            "Some.Show.S01E01.CAM.mkv",
            "Some Show - S01E01 - TS.mkv",
        ] {
            let c = raw(
                "Torrentio\n1080p",
                &format!("{desc}\nRD+"),
                "h",
                Some("x.mkv"),
            );
            assert_eq!(parse(&c).source, Source::Cam, "{desc} is a cam source");
        }
    }

    #[test]
    fn web_word_in_the_title_is_not_a_web_source() {
        // A bare `web` token is the scene WEB tag only after the title: Charlotte's Web is not a
        // WEB release unless it says so after its year.
        let hdtv = raw("t", "Charlotte's.Web.2006.720p.HDTV.x264", "h", None);
        assert_eq!(parse(&hdtv).source, Source::Hdtv);
        let dvdrip = raw("t", "Charlotte's.Web.2006.DVDRip.x264", "h", None);
        assert_eq!(parse(&dvdrip).source, Source::Other);
        let show = raw("t", "Web.Therapy.S01E01.720p.HDTV.x264", "h", None);
        assert_eq!(parse(&show).source, Source::Hdtv);
        // An episode title after the code sits inside the tag part, so a `Web` in it must not
        // outrank the line's own source tag.
        let episode = raw(
            "t",
            "Some.Show.S01E05.Web.of.Lies.720p.HDTV.x264",
            "h",
            None,
        );
        assert_eq!(parse(&episode).source, Source::Hdtv);
        let episode = raw("t", "Some.Show.S01E05.Tangled.Web.DVDRip.x264", "h", None);
        assert_eq!(parse(&episode).source, Source::Other);
        // Nor on a pack's file line, whose source tag is on the torrent's line.
        let pack = raw(
            "t",
            "Some.Show.S01.720p.HDTV.x264-GRP\n05 - Web of Lies.mkv",
            "h",
            None,
        );
        assert_eq!(parse(&pack).source, Source::Hdtv);
        // A real WEB tag after the year/episode, or on a year-less line, still counts.
        for name in [
            "Movie.2024.1080p.WEB.H264-GRP",
            "Movie.Name.WEB.1080p",
            "Charlotte's.Web.2006.1080p.WEB.x264",
            "Show.S01E01.1080p.WEB",
        ] {
            assert_eq!(
                parse(&raw("t", name, "h", None)).source,
                Source::Web,
                "{name}"
            );
        }
    }

    #[test]
    fn ts_container_extension_is_not_treated_as_telesync() {
        // A trailing `.ts`/`.m2ts` is a transport-stream CONTAINER (a served video format), not a
        // telesync — it must NOT be cam-rejected. Regression guard for the `\bts\b` false positive.
        for name in [
            "Show.S01E01.1080p.HDTV.ts",
            "Movie.2025.2160p.WEB-DL.x265.m2ts",
        ] {
            let c = raw("Torrentio\n1080p", &format!("{name}\nRD+"), "h", Some(name));
            assert!(
                score(&parse(&c), &prefs()).is_some(),
                "{name} is a transport-stream container, not a telesync — must be accepted"
            );
        }
        // But a mid-name `.TS.` telesync TAG is still rejected (separator on both sides).
        let tagged = raw(
            "Torrentio\n1080p",
            "Movie.2025.1080p.TS.x264\nRD+",
            "h",
            Some("Movie.mkv"),
        );
        assert_eq!(
            score(&parse(&tagged), &prefs()),
            None,
            "a mid-name .TS. telesync tag must still be rejected by the quality floor"
        );
    }

    #[test]
    fn quality_summary_of_captures_the_kinds_and_fallbacks() {
        // (a) A normal in-ceiling cached release: resolution + tier set.
        let normal = QualitySummary::of(&parse(&raw(
            "Torrentio\n1080p",
            "Movie.2025.1080p.BluRay.x265\nRD+",
            "h",
            Some("Movie.mkv"),
        )));
        assert!(normal.cached, "RD+ marks it cached");
        assert_eq!(normal.resolution, 1080);
        assert!(normal.source_tier > 0, "BluRay is a known tier");

        // (b) An EXCLUDED release (above the P1080 ceiling) keeps its resolution, and improves on
        // nothing, not even on a copy nothing is known of.
        let excluded = QualitySummary::of(&parse(&raw(
            "Torrentio\n2160p",
            "Movie.2025.2160p.BluRay.x265\nRD+",
            "h",
            Some("Movie.mkv"),
        )));
        assert_eq!(excluded.resolution, 2160);
        assert_eq!(
            crate::points::improvement(&QualitySummary::unknown(), &excluded, &prefs()),
            crate::points::Improvement::None,
            "an above-ceiling release is never an upgrade target"
        );

        // (c) An untagged-resolution release → the `unwrap_or(0)` fallback yields resolution 0.
        let untagged = QualitySummary::of(&parse(&raw(
            "Torrentio",
            "Movie.BluRay.x265\nRD+",
            "h",
            Some("Movie.mkv"),
        )));
        assert_eq!(untagged.resolution, 0, "no resolution token → 0");
    }

    #[test]
    fn score_excludes_uncached_zero_seeder_keeps_cached() {
        // 👤0 and uncached → undownloadable → excluded outright (not scored).
        let dead = parse(&raw(
            "Torrentio 1080p",
            "A.2009.1080p.BluRay.x264\n\u{1f464} 0 \u{1f4be} 6 GB",
            "h",
            Some("A.mkv"),
        ));
        assert_eq!(dead.seeders, Some(0));
        assert!(!dead.cached);
        assert_eq!(score(&dead, &prefs()), None);
        // Same release but cached → kept: a cached copy needs no live peers.
        let cached_dead = parse(&raw(
            "Torrentio 1080p",
            "A.2009.1080p.BluRay.x264\n\u{1f464} 0 \u{1f4be} 6 GB\nRD+",
            "h",
            Some("A.mkv"),
        ));
        assert!(cached_dead.cached);
        assert!(score(&cached_dead, &prefs()).is_some());
        // Seeded uncached → kept.
        let seeded = parse(&raw(
            "Torrentio 1080p",
            "A.2009.1080p.BluRay.x264\n\u{1f464} 10 \u{1f4be} 6 GB",
            "h",
            Some("A.mkv"),
        ));
        assert_eq!(seeded.seeders, Some(10));
        assert!(score(&seeded, &prefs()).is_some());
    }

    #[test]
    fn bare_web_source_tag_is_web_not_other() {
        // The canonical scene `WEB` tag (no `-DL`/`Rip`) must classify as Source::Web, not Other —
        // otherwise it scores BELOW HDTV at the same resolution and blocks a legitimate HDTV→WEB
        // upgrade (`points::improvement` needs the candidate's tier > the owned tier).
        for name in [
            "Show.S01E01.1080p.WEB.H264-GROUP",
            "Show S01E01 1080p WEB x264",
            "Show.S01E01.1080p.WEB", // bare WEB at the end (before the \n description)
        ] {
            let r = parse(&raw(
                "Torrentio\n1080p",
                &format!("{name}\nRD+"),
                "h",
                Some("Show.mkv"),
            ));
            assert_eq!(
                r.source,
                Source::Web,
                "{name} should classify as Source::Web"
            );
        }
        // A bare-WEB release outranks a same-resolution HDTV (tier 3000 > 1000).
        let web = parse(&raw(
            "Torrentio\n1080p",
            "Show.S01E01.1080p.WEB.x264\nRD+",
            "h",
            Some("Show.mkv"),
        ));
        let hdtv = parse(&raw(
            "Torrentio\n1080p",
            "Show.S01E01.1080p.HDTV.x264\nRD+",
            "h",
            Some("Show.mkv"),
        ));
        assert!(
            score(&web, &prefs()) > score(&hdtv, &prefs()),
            "bare WEB must outrank HDTV at the same resolution"
        );
        // A title that merely CONTAINS "web" as a word but has a real higher-tier source is still
        // classified by that source (the bluray/remux checks run first).
        assert_eq!(
            parse(&raw(
                "t",
                "Charlottes Web 2006 1080p BluRay x264\nRD+",
                "h",
                Some("x.mkv"),
            ))
            .source,
            Source::BluRay,
            "a real BluRay source wins even when the title contains 'web'"
        );
    }

    #[test]
    fn score_prefers_higher_source_tier() {
        let remux = parse(&raw(
            "t",
            "A.1080p.BluRay.REMUX.x265\nRD+",
            "h1",
            Some("A.1080p.mkv"),
        ));
        let web = parse(&raw(
            "t",
            "A.1080p.WEB-DL.x265\nRD+",
            "h2",
            Some("A.1080p.mkv"),
        ));
        assert_eq!(remux.source, Source::Remux);
        assert_eq!(web.source, Source::Web);
        assert!(
            score(&remux, &prefs()).unwrap() > score(&web, &prefs()).unwrap(),
            "REMUX should outrank WEB-DL at the same resolution"
        );
    }

    #[test]
    fn meaningful_upgrade_requires_cached_category_jump() {
        use super::QualitySummary;
        use crate::points::{improvement, Improvement};
        let owned_web_1080_cached = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        // uncached candidate is never an upgrade
        let cand_uncached = QualitySummary {
            cached: false,
            source_tier: 8_000,
            resolution: 2160,
            unverified: false,
            ..Default::default()
        };
        assert_eq!(
            improvement(&owned_web_1080_cached, &cand_uncached, &prefs()),
            Improvement::None
        );
        // cached, higher tier → upgrade
        let cand_remux = QualitySummary {
            cached: true,
            source_tier: 8_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        assert_eq!(
            improvement(&owned_web_1080_cached, &cand_remux, &prefs()),
            Improvement::Upgrade
        );
        // cached, same tier + same resolution → NOT an upgrade (marginal)
        let cand_same = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        assert_eq!(
            improvement(&owned_web_1080_cached, &cand_same, &prefs()),
            Improvement::None
        );
        // cached, higher resolution (within the P1080 ceiling — a fresh 720p owned copy) → upgrade
        let owned_720 = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 720,
            unverified: false,
            ..Default::default()
        };
        let cand_1080 = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        assert_eq!(
            improvement(&owned_720, &cand_1080, &prefs()),
            Improvement::Upgrade
        );
        // An owned copy recorded before it was ready is replaced by the step more alone, as any copy
        // (rule 18 of the points design).
        let owned_uncached = QualitySummary {
            cached: false,
            source_tier: 6_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        assert_eq!(
            improvement(&owned_uncached, &cand_same, &prefs()),
            Improvement::None
        );
        assert_eq!(
            improvement(&owned_uncached, &cand_remux, &prefs()),
            Improvement::Upgrade
        );
    }

    #[test]
    fn meaningful_upgrade_follows_the_points_no_flip_flop_no_cross_axis_strand() {
        use super::QualitySummary;
        use crate::points::{improvement, Improvement};
        // No candidate here (up to 2160p) is on "Never".
        let prefs = all_allowed();
        // With the starting points a step of the resolution counts more than any source.
        let bluray_720 = QualitySummary {
            cached: true,
            source_tier: 6_000, // BluRay
            resolution: 720,
            unverified: false,
            ..Default::default()
        };
        let web_1080 = QualitySummary {
            cached: true,
            source_tier: 3_000, // Web
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        let remux_1080 = QualitySummary {
            cached: true,
            source_tier: 8_000, // Remux
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        let web_2160 = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 2160,
            unverified: false,
            ..Default::default()
        };

        // Legitimate cross-axis upgrade: 720p BluRay → 1080p WEB scores higher (resolution wins),
        // so the engine prefers it — must be an upgrade (a no-regression-on-both-axes rule would
        // wrongly strand the library on the 720p BluRay).
        assert_eq!(
            improvement(&bluray_720, &web_1080, &prefs),
            Improvement::Upgrade,
            "higher-scored cross-axis (720p BluRay → 1080p WEB) must upgrade"
        );

        // No flip-flop on the 2160p WEB ↔ 1080p REMUX pair: only the score-increasing direction
        // qualifies, so it converges to 2160p WEB and never oscillates.
        assert_eq!(
            improvement(&remux_1080, &web_2160, &prefs),
            Improvement::Upgrade,
            "1080p REMUX → 2160p WEB is the higher-scored direction → upgrade (converge)"
        );
        assert_eq!(
            improvement(&web_2160, &remux_1080, &prefs),
            Improvement::None,
            "2160p WEB → 1080p REMUX is a score downgrade → NOT an upgrade (no flip-flop)"
        );

        // Less than the step more, here for the codec → NOT an upgrade (no churn).
        let web_1080_marginal = QualitySummary {
            codec: Some(Codec::Hevc),
            ..web_1080.clone()
        };
        assert_eq!(
            improvement(&web_1080, &web_1080_marginal, &prefs),
            Improvement::None,
            "less than the step more is not an upgrade"
        );
    }

    /// Rules 4 and 18 of the points design: at the same resolution the starting points let no codec
    /// make up for a lower source, though an admin's may.
    #[test]
    fn same_resolution_lower_tier_is_no_upgrade_with_the_starting_points() {
        use super::QualitySummary;
        use crate::points::{improvement, Improvement};
        let q = |name: &str| {
            QualitySummary::of(&parse(&raw(
                "Torrentio\n1080p",
                &format!("{name}\nRD+"),
                "h",
                None,
            )))
        };
        let bluray_x264 = q("Show.S01E01.1080p.BluRay.x264-BD\n👤 20 💾 2 GB");
        let web_x265 = q("Show.S01E01.1080p.WEB-DL.x265-HV\n👤 20 💾 1.1 GB");
        assert_eq!(
            improvement(&bluray_x264, &web_x265, &prefs()),
            Improvement::None,
            "a same-resolution tier drop is not an upgrade, whatever the codec"
        );
        let mut hevc_first = prefs();
        hevc_first.points.hevc.points = 50;
        assert_eq!(
            improvement(&bluray_x264, &web_x265, &hevc_first),
            Improvement::Upgrade
        );
        // The higher-tier direction is still an upgrade.
        let web_x264 = q("Show.S01.1080p.WEB-DL.x264-GRP\n👤 20 💾 12 GB");
        assert_eq!(
            improvement(&web_x264, &bluray_x264, &prefs()),
            Improvement::Upgrade,
            "WEB -> BluRay at the same resolution is a category jump"
        );
    }

    #[test]
    fn parse_detects_torbox_and_lightning_cached_markers() {
        // Dual-provider: TorBox's `TB+` marker and Torrentio's ⚡ (U+26A1) instant-availability glyph
        // must both read as cached, exactly like Real-Debrid's `RD+`. If `tb+` detection regressed,
        // EVERY TorBox cached release would read as uncached — acquisition would not prefer the cached
        // copy and the upgrade engine would treat all TorBox releases as never-an-upgrade.
        let tb = raw(
            "Torrentio\n1080p",
            "Movie.2023.1080p.WEB-DL.x264-GRP\nTB+",
            "h1",
            Some("Movie.2023.1080p.WEB-DL.x264-GRP.mkv"),
        );
        assert!(parse(&tb).cached, "TB+ must be detected as cached");
        let lightning = raw(
            "Torrentio\n1080p",
            "Movie.2023.1080p.WEB-DL.x264-GRP \u{26a1} Instant",
            "h2",
            Some("Movie.2023.1080p.WEB-DL.x264-GRP.mkv"),
        );
        assert!(
            parse(&lightning).cached,
            "the ⚡ (U+26A1) instant-availability glyph must be detected as cached"
        );
        // And a cached marker scores a release above an otherwise-identical uncached one.
        let cached_score = score(&parse(&tb), &prefs()).unwrap();
        let uncached = raw(
            "Torrentio\n1080p",
            "Movie.2023.1080p.WEB-DL.x264-GRP\n\u{1f464} 50",
            "h3",
            Some("Movie.2023.1080p.WEB-DL.x264-GRP.mkv"),
        );
        assert!(
            cached_score > score(&parse(&uncached), &prefs()).unwrap(),
            "a cached TB+ release must outscore an identical uncached one"
        );
    }

    #[test]
    fn parse_classifies_streaming_provider_and_rip_source_aliases() {
        // Scene releases often carry only a streaming-provider tag (AMZN/DSNP/NF) with no literal
        // `web` token; these must map to Source::Web (tier 3000), not Source::Other (tier 0, below
        // HDTV), else the documented HDTV→WEB upgrade path breaks and a large fraction of the
        // catalogue is misranked. BDRip/BRRip must map to BluRay.
        let amzn = raw("x", "Movie.2020.1080p.AMZN.DDP5.1.H264-GRP", "a", None);
        assert_eq!(parse(&amzn).source, Source::Web, "AMZN → Web");
        let dsnp = raw("x", "Movie.2020.1080p.DSNP.DDP5.1.H264-GRP", "b", None);
        assert_eq!(parse(&dsnp).source, Source::Web, "DSNP → Web");
        let nf = raw("x", "Movie.2020.1080p.NF.WEB.H264-GRP", "c", None);
        assert_eq!(parse(&nf).source, Source::Web, "NF.WEB → Web");
        // The subtle case the alias list exists for: a provider tag with NO literal `web` token.
        // Without the alias these fall to Source::Other (below HDTV) and mis-rank.
        let atvp = raw("x", "Movie.2021.2160p.ATVP.DV.HDR.HEVC-FLUX", "f", None);
        assert_eq!(
            parse(&atvp).source,
            Source::Web,
            "ATVP (no web token) → Web"
        );
        let hmax = raw("x", "Movie.2021.2160p.HMAX.DV.HDR.HEVC-GRP", "g", None);
        assert_eq!(
            parse(&hmax).source,
            Source::Web,
            "HMAX (no web token) → Web"
        );
        let hulu = raw("x", "Movie.2021.1080p.HULU.DDP5.1.H264-GRP", "h", None);
        assert_eq!(
            parse(&hulu).source,
            Source::Web,
            "HULU (no web token) → Web"
        );
        let itunes = raw("x", "Movie.2021.2160p.iTunes.DV.HEVC-GRP", "i", None);
        assert_eq!(
            parse(&itunes).source,
            Source::Web,
            "iTunes (no web token) → Web"
        );
        let bdrip = raw("x", "Movie.2020.1080p.BDRip.x264-GRP", "d", None);
        assert_eq!(parse(&bdrip).source, Source::BluRay, "BDRip → BluRay");
        let brrip = raw("x", "Movie.2020.1080p.BRRip.x264-GRP", "e", None);
        assert_eq!(parse(&brrip).source, Source::BluRay, "BRRip → BluRay");
    }

    #[test]
    fn parse_detects_hdr_and_dolby_vision_variants_without_false_positives() {
        // HDR / Dolby-Vision tags say which kind of picture a release has. The `dovi` and
        // separator-bounded ` dv ` forms must be detected; a `dvdscr` (DVD-screener) token contains "dv" but must NOT
        // be mistaken for Dolby Vision (it's a screener source, filtered separately).
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10, Hdr10, Hdr10Plus};
        let picture = |name: &str| parse(&raw("x", name, "a", None)).picture;
        assert_eq!(
            picture("Movie.2020.2160p.WEB-DL.DoVi.HDR10-GRP"),
            Some(DolbyVisionWithHdr10),
            "DoVi"
        );
        assert_eq!(
            picture("Movie.2020.2160p.WEB-DL dv HEVC-GRP"),
            Some(DolbyVisionOnly),
            "separator-bounded ' dv '"
        );
        assert_eq!(
            picture("Movie.2020.2160p.WEB-DL.DV.HEVC-GRP"),
            Some(DolbyVisionOnly),
            "dot-separated '.DV.' (the common Torrentio form)"
        );
        assert_eq!(
            picture("Movie 2020 2160p Dolby Vision WEB-DL GRP"),
            Some(DolbyVisionOnly),
            "spaced 'dolby vision'"
        );
        assert_eq!(
            picture("Movie.2020.DVDSCR.x264-GRP"),
            None,
            "DVDSCR contains 'dv' but must NOT be read as Dolby Vision"
        );
        assert_eq!(
            picture("Movie.2020.1080p.DVD.x264-GRP"),
            None,
            "'DVD' contains 'dv' but must NOT be read as Dolby Vision"
        );
        // `HDRip` (a plain HD rip) and `HDRezka` (a Russian voice-over studio) contain "hdr" but
        // are not HDR.
        assert_eq!(
            picture("Movie.2019.720p.HDRip.x264"),
            None,
            "HDRip is not HDR"
        );
        assert_eq!(
            picture("Movie.2020.1080p.WEB-DL.HDRezka.Studio"),
            None,
            "HDRezka is not HDR"
        );
        // Real HDR tags, including one glued to the resolution, still are.
        assert_eq!(
            picture("Movie.2020.2160p.HDR10+.WEB-DL"),
            Some(Hdr10Plus),
            "HDR10+"
        );
        assert_eq!(
            picture("Movie.2160pHDR.x265"),
            Some(Hdr10),
            "glued 2160pHDR"
        );
        assert_eq!(
            picture("Movie.2020.2160p.HDR.HDRip.x265"),
            Some(Hdr10),
            "an HDR tag next to HDRip still counts"
        );
    }

    /// Task 1's table of the points plan (rule 13), a name or more for each of its lines.
    #[test]
    fn a_name_gives_its_codec_and_picture() {
        use crate::points::Picture::{
            DolbyVisionOnly, DolbyVisionWithHdr10, Hdr10, Hdr10Plus, Hlg, Sdr,
        };
        use Codec::{Another, Av1, Hevc, H264};
        let mut misread = Vec::new();
        for (name, codec, picture) in [
            // The codec.
            ("Movie.2020.1080p.WEB-DL.x265-GRP", Some(Hevc), None),
            ("Movie.2020.1080p.WEB-DL.h265-GRP", Some(Hevc), None),
            ("Movie.2020.1080p.WEB-DL.H.265-GRP", Some(Hevc), None),
            ("Movie.2020.1080p.WEB-DL.HEVC-GRP", Some(Hevc), None),
            ("Movie.2020.1080p.WEB-DL.AV1-GRP", Some(Av1), None),
            ("Movie (2020) [1080p][AV1]", Some(Av1), None),
            ("Movie_2020_1080p_WEB_AV1_Opus", Some(Av1), None),
            ("Movie.2020.1080p.WEB-DL.x264-GRP", Some(H264), None),
            ("Movie.2020.1080p.WEB-DL.H264-GRP", Some(H264), None),
            ("Movie.2020.1080p.WEB-DL.H.264-GRP", Some(H264), None),
            ("Movie.2020.1080p.BluRay.Remux.AVC-GRP", Some(H264), None),
            ("Movie.2000.DVDRip.XviD-GRP", Some(Another), None),
            ("Movie.2000.DVDRip.DivX-GRP", Some(Another), None),
            ("Movie.2000.1080i.HDTV.MPEG2-GRP", Some(Another), None),
            ("Movie.2000.1080i.HDTV.MPEG-2-GRP", Some(Another), None),
            ("Movie.2000.1080p.BluRay.VC-1-GRP", Some(Another), None),
            ("Movie.2000.1080p.BluRay.VC1-GRP", Some(Another), None),
            ("Movie.2020.1080p.WEB-DL-GRP", None, None),
            // The letters inside a longer word are no token.
            ("DAV1D.2020.1080p.WEB-DL.XviDeo-GRP", None, None),
            // The picture.
            (
                "Movie.2020.2160p.WEB-DL.DV.HDR.x265",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Movie.2020.2160p.WEB-DL.DoVi.HDR10Plus.x265",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Movie 2020 2160p WEB-DL Dolby Vision HLG x265",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Movie (2020) [WEBDL-2160p][DV HDR10][HEVC]-GRP",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            // Decision 4 of the points plan: any other picture beside Dolby Vision.
            (
                "Movie.2020.2160p.WEB-DL.DV.SDR.x265",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Gattaca 1997 UHD BluRay 1080p DD Atmos 5 1 DoVi HDR10  x265-SM737",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Movie.2020.UHD.BluRay.2160p.DV.x265",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Movie.2020.2160p.REMUX.DoVi.HEVC",
                Some(Hevc),
                Some(DolbyVisionWithHdr10),
            ),
            (
                "Movie.2020.2160p.WEB-DL.DV.x265",
                Some(Hevc),
                Some(DolbyVisionOnly),
            ),
            (
                "Movie 2020 2160p WEB-DL Dolby Vision x265",
                Some(Hevc),
                Some(DolbyVisionOnly),
            ),
            (
                "Movie.2020.2160p.HDTV.DoVi.x265",
                Some(Hevc),
                Some(DolbyVisionOnly),
            ),
            (
                "Movie.2020.2160p.DV.x265",
                Some(Hevc),
                Some(DolbyVisionOnly),
            ),
            (
                "Movie.2020.2160p.WEB-DL.HDR10+.AV1",
                Some(Av1),
                Some(Hdr10Plus),
            ),
            ("Movie.2020.2160p.WEB-DL.HDR10Plus", None, Some(Hdr10Plus)),
            ("Movie.2020.2160p.WEB-DL.HDR10P", None, Some(Hdr10Plus)),
            ("Movie.2020.2160p.HDTV.HLG.x265", Some(Hevc), Some(Hlg)),
            ("Movie.2020.2160p.HDTV.HLG.HDR.x265", Some(Hevc), Some(Hlg)),
            ("Movie.2020.2160p.WEB-DL.HDR.x265", Some(Hevc), Some(Hdr10)),
            (
                "Movie.2020.2160p.WEB-DL.HDR10.x265",
                Some(Hevc),
                Some(Hdr10),
            ),
            ("Movie.2160pHDR.x265", Some(Hevc), Some(Hdr10)),
            ("Movie.2020.2160p.WEB-DL.SDR.x265", Some(Hevc), Some(Sdr)),
            // HDRip and HDRezka say nothing of the picture.
            ("Movie.2020.HDRip.x264", Some(H264), None),
            ("Movie.2020.1080p.WEB-DL.HDRezka.Studio", None, None),
            ("Movie.2020.DVDSCR.x264", Some(H264), None),
            // Nor does a glued "HD Remux", which leaves an HDR mark of its own standing.
            ("Movie.2019.1080p.HDRemux.x264", Some(H264), None),
            ("Movie.2019.2160p.UHDRemux.HEVC", Some(Hevc), None),
            ("Movie.2019.2160p.HDRemux.HDR.HEVC", Some(Hevc), Some(Hdr10)),
            (
                "Movie.2019.2160p.UHDRemux.HDR10.HEVC",
                Some(Hevc),
                Some(Hdr10),
            ),
            ("Movie.2019.2160p.HDR.Remux.HEVC", Some(Hevc), Some(Hdr10)),
            // Any `hdrem`, a glued "HD Remastered" too.
            ("Movie.1982.1080p.HDRemastered.x264", Some(H264), None),
            (
                "Movie.1982.2160p.HDRemastered.HDR.x265",
                Some(Hevc),
                Some(Hdr10),
            ),
            // The two words of Dolby Vision, however they are joined.
            (
                "Movie 2020 WEB-DL Dolby Vision",
                None,
                Some(DolbyVisionOnly),
            ),
            (
                "Movie.2020.WEB-DL.Dolby.Vision",
                None,
                Some(DolbyVisionOnly),
            ),
            (
                "Movie.2020.WEB-DL.Dolby-Vision",
                None,
                Some(DolbyVisionOnly),
            ),
            (
                "Movie_2020_WEB-DL_Dolby_Vision",
                None,
                Some(DolbyVisionOnly),
            ),
            ("Movie.2020.WEB-DL.DolbyVision", None, Some(DolbyVisionOnly)),
            // `dovi` starts a word: glued to the next mark it counts, inside a name it does not.
            (
                "Movie.2020.WEB-DL.DoViHDR10",
                None,
                Some(DolbyVisionWithHdr10),
            ),
            ("Movie.2020.WEB-DL.DoViP5", None, Some(DolbyVisionOnly)),
            ("Ludovic.2020.1080p.WEB-DL.x264", Some(H264), None),
            // H.265 and H.264, however they are joined.
            ("Movie 2020 1080p WEB-DL H 265-GRP", Some(Hevc), None),
            ("Movie.2020.1080p.WEB-DL.H-265-GRP", Some(Hevc), None),
            ("Movie_2020_1080p_WEB-DL_H_265-GRP", Some(Hevc), None),
            ("Movie 2020 1080p WEB-DL H 264-GRP", Some(H264), None),
            ("Movie.2020.1080p.WEB-DL.H-264-GRP", Some(H264), None),
            ("Movie_2020_1080p_WEB-DL_H_264-GRP", Some(H264), None),
            ("Movie.2020.1080p.WEB-DL.DDP5.1H.264-GRP", Some(H264), None),
            ("Bach 265 2020 1080p WEB-DL", None, None),
            ("Movie 2020 1080p WEB-DL H 2650", None, None),
        ] {
            let info = parse(&raw("", name, "h", None));
            if (info.codec, info.picture) != (codec, picture) {
                misread.push(format!(
                    "{name}: {:?} {:?}, not {codec:?} {picture:?}",
                    info.codec, info.picture
                ));
            }
        }
        assert!(misread.is_empty(), "{}", misread.join("\n"));
    }

    #[test]
    fn a_name_gives_the_kinds_it_states() {
        use crate::points::{Kinds, Picture, Resolution, Source as Kind};
        let kinds = |name: &str| parse(&raw("", name, "h", None)).kinds();
        assert_eq!(
            kinds("Movie.2020.1200p.BluRay.x264.SDR.DDP5.1"),
            Kinds {
                resolution: Some(Resolution::P1080),
                source: Some(Kind::BluRay),
                codec: Some(Codec::H264),
                picture: Some(Picture::Sdr),
                sound: Some(Sound::DdPlus),
                channels: Some(Channels::FiveOne),
            }
        );
        assert_eq!(kinds("Movie 2020"), Kinds::default());
    }

    /// Rules 35 and 36 of the points design: every format and channel count in the spellings found
    /// in the account and in search results, and names that hold something alike.
    #[test]
    fn a_name_gives_its_sound_and_channels() {
        use Channels::{FiveOne, Mono, SevenOne, Stereo};
        use Sound::{
            Aac, Another, Dd, DdPlus, DdPlusAtmos, Dts, DtsHdMa, DtsX, Lossless, TrueHd,
            TrueHdAtmos,
        };
        let film = |tags: &str| format!("Movie.2020.1080p.BluRay.x264.{tags}-GRP");
        let web = |tags: &str| format!("Movie.2020.1080p.WEB-DL.{tags}.H.264-GRP");
        let spaced = |tags: &str| format!("Movie 2020 1080p BluRay {tags} x264");
        let none = (None, None);
        let is = |sound, channels| (Some(sound), Some(channels));
        let mut misread = Vec::new();
        for (name, sound) in [
            // Each format, with and without a count.
            (web("EAC3 5.1"), is(DdPlus, FiveOne)),
            (web("E-AC-3.5.1"), is(DdPlus, FiveOne)),
            (web("DDP5.1"), is(DdPlus, FiveOne)),
            (web("DDP5 1"), is(DdPlus, FiveOne)),
            (web("DD+5.1"), is(DdPlus, FiveOne)),
            (web("DD+ 7.1"), is(DdPlus, SevenOne)),
            (web("DDP2.0"), is(DdPlus, Stereo)),
            (web("Dolby Digital Plus 5.1"), is(DdPlus, FiveOne)),
            (spaced("DD  5 1"), is(Dd, FiveOne)),
            (spaced("DD5.1"), is(Dd, FiveOne)),
            (spaced("DD 2.0"), is(Dd, Stereo)),
            (film("AC3"), (Some(Dd), None)),
            (film("AC3.5.1"), is(Dd, FiveOne)),
            (film("AC-3"), (Some(Dd), None)),
            (film("DTS-HD.MA.5.1"), is(DtsHdMa, FiveOne)),
            (spaced("DTS-HD-MA 5 1"), is(DtsHdMa, FiveOne)),
            (spaced("DTS-HD MA 7.1"), is(DtsHdMa, SevenOne)),
            (film("DTS-HD"), (Some(DtsHdMa), None)),
            (film("DTSHD.7.1"), is(DtsHdMa, SevenOne)),
            (film("DTS-MA.5.1"), is(DtsHdMa, FiveOne)),
            (film("DTS-HD.HRA.5.1"), is(Dts, FiveOne)),
            (film("DTS-HD.HR.7.1"), is(Dts, SevenOne)),
            (spaced("DTS-HD High Resolution 5.1"), is(Dts, FiveOne)),
            (film("DTS-ES.6.1"), is(Dts, FiveOne)),
            (film("DTS"), (Some(Dts), None)),
            (film("DTS5.1"), is(Dts, FiveOne)),
            (film("DTS-X.7.1"), is(DtsX, SevenOne)),
            (spaced("DTS:X 7.1"), is(DtsX, SevenOne)),
            (spaced("DTS-X7.1"), is(DtsX, SevenOne)),
            (film("DTSX"), (Some(DtsX), None)),
            (spaced("TrueHD7 1"), is(TrueHd, SevenOne)),
            (film("TrueHD.5.1"), is(TrueHd, FiveOne)),
            (web("AAC2 0"), is(Aac, Stereo)),
            (web("AAC2.0"), is(Aac, Stereo)),
            (web("HE-AAC.5.1"), is(Aac, FiveOne)),
            (film("AAC-LC.1.0"), is(Aac, Mono)),
            (film("FLAC 2.0"), is(Lossless, Stereo)),
            (film("FLAC.1.0"), is(Lossless, Mono)),
            (film("LPCM.2.0"), is(Lossless, Stereo)),
            (film("PCM"), (Some(Lossless), None)),
            (spaced("Opus 5 1"), is(Another, FiveOne)),
            (spaced("Opus"), (Some(Another), None)),
            (film("MP3"), (Some(Another), None)),
            // Glued to what follows, in brackets and with underscores.
            (
                "Show.S01E01.1080p.WEB.DDP5.1H.265-GRP".into(),
                is(DdPlus, FiveOne),
            ),
            (
                "Movie (2020) [1080p][AAC 5.1][x265]".into(),
                is(Aac, FiveOne),
            ),
            (
                "Movie_2020_1080p_BluRay_DTS_5.1_x264".into(),
                is(Dts, FiveOne),
            ),
            ("Movie.2020.x264-DTS".into(), (Some(Dts), None)),
            // Atmos, with its format and without one.
            (film("TrueHD.7.1.Atmos"), is(TrueHdAtmos, SevenOne)),
            (spaced("TrueHD Atmos 7.1"), is(TrueHdAtmos, SevenOne)),
            (web("DDP5.1.Atmos"), is(DdPlusAtmos, FiveOne)),
            (film("DDP5.1.Atmos"), is(DdPlusAtmos, FiveOne)),
            (film("DDP.Atmos.5.1"), is(DdPlusAtmos, FiveOne)),
            (web("DDPA5.1"), is(DdPlusAtmos, FiveOne)),
            (web("DDPA"), (Some(DdPlusAtmos), None)),
            (film("Atmos"), (Some(TrueHdAtmos), None)),
            (film("Atmos.7.1"), is(TrueHdAtmos, SevenOne)),
            (web("Atmos"), (Some(DdPlusAtmos), None)),
            (web("DD5.1.Atmos"), is(DdPlusAtmos, FiveOne)),
            (spaced("DD Atmos 5.1"), is(TrueHdAtmos, FiveOne)),
            (
                "Movie.2020.2160p.Remux.Atmos".into(),
                (Some(TrueHdAtmos), None),
            ),
            (
                "Movie.2020.2160p.Atmos.x265".into(),
                (Some(DdPlusAtmos), None),
            ),
            // Several formats: the first of the table, with its own count.
            (
                film("DTS-HD.MA.TrueHD.7.1.Atmos"),
                is(TrueHdAtmos, SevenOne),
            ),
            (film("FLAC.2.0.DD.5.1"), is(Lossless, Stereo)),
            (film("DD5.1.DTS-HD.MA.7.1"), is(DtsHdMa, SevenOne)),
            (film("AC3.AAC2.0"), is(Dd, Stereo)),
            // A count on its own.
            (film("6CH"), (None, Some(FiveOne))),
            (film("8ch"), (None, Some(SevenOne))),
            (film("2CH"), (None, Some(Stereo))),
            (film("5.1ch"), (None, Some(FiveOne))),
            (film("5.1"), (None, Some(FiveOne))),
            (spaced("5 1"), (None, Some(FiveOne))),
            (
                "Movie 2020 1080p BluRay 5.1 2160p".into(),
                (None, Some(FiveOne)),
            ),
            (
                "Movie.2020.1080p.WEB.H.265.5.1-GRP".into(),
                (None, Some(FiveOne)),
            ),
            ("Movie.2020.1080p.7.1.4.x265".into(), (None, Some(SevenOne))),
            (web("5.1.AAC"), is(Aac, FiveOne)),
            // Neither.
            ("Movie.2020.HDTS.1080p.x264-GRP".into(), none),
            ("Movie.2020.HD-TS.x264-GRP".into(), none),
            ("Show.S05.1080p.WEB.H.264-GRP".into(), none),
            ("Show.S05.1of6.1080p.HDTV.x264".into(), none),
            ("Show S05.1".into(), none),
            ("Movie.2020.1080p.WEB.H.264-GRP".into(), none),
            ("Movie.2020.1080p.WEB.H.265.10bit".into(), none),
            ("Show.5.1.2024.720p.WEB.x264-GRP".into(), none),
            ("Show.720p.WEB.5.1.2024.x264-GRP".into(), none),
            ("Show.720p.WEB.2024.5.1.x264-GRP".into(), none),
            ("Area 5.1".into(), none),
            ("Area.5.1.2019.1080p.BluRay.x264-GRP".into(), none),
            ("Area 51 2011 1080p BluRay x264".into(), none),
            ("Opus.2025.1080p.WEB-DL.H.264-GRP".into(), none),
            ("Mr. Hollands Opus 1995 1080p BluRay x264".into(), none),
            ("Atmosphere.2020.1080p.BluRay.x264-GRP".into(), none),
            ("DD.Returns.2023.1080p.WEB-DL.x264-GRP".into(), none),
            ("[Grp] Show - 01 (1080p) [43DD2012]".into(), none),
            ("Movie.2020.1080p.WEB.x265.5.1GB-GRP".into(), none),
            // The name ends where the group begins, whatever the group is called.
            (film("DTS-HDChina"), (Some(Dts), None)),
            (film("DTS-MaNiAcS"), (Some(Dts), None)),
            (film("DTS.x264"), (Some(Dts), None)),
            // The codec written apart is no `X` of DTS:X.
            (
                "Movie.2020.1080p.BluRay.DTS.X.264-GRP".into(),
                (Some(Dts), None),
            ),
            (
                "Movie.2020.1080p.BluRay.DTS.x.264-GRP".into(),
                (Some(Dts), None),
            ),
            (
                "Movie 2020 1080p BluRay DTS X 265 GRP".into(),
                (Some(Dts), None),
            ),
            (
                "Movie.2020.1080p.BluRay.DTS-X.x264-GRP".into(),
                (Some(DtsX), None),
            ),
            // Spellings that are seldom seen.
            (web("DD-Plus.5.1"), is(DdPlus, FiveOne)),
            (web("DD.Plus.5.1"), is(DdPlus, FiveOne)),
            (web("EC3.5.1"), is(DdPlus, FiveOne)),
            (web("DDPlusA5.1"), is(DdPlusAtmos, FiveOne)),
            (film("THD.7.1"), is(TrueHd, SevenOne)),
            (film("THD.Atmos.7.1"), is(TrueHdAtmos, SevenOne)),
            ("Movie.2020.1080p.BluRay.x264-THD".into(), none),
            // A format that is a word of the title, and one after the title.
            ("Atmos.2020.1080p.WEB.H.264-GRP".into(), none),
            (
                "Atmos.2020.1080p.WEB.DDP5.1.H.264-GRP".into(),
                is(DdPlus, FiveOne),
            ),
            ("The.DTS.Story.S01E02.1080p.WEB.x264-GRP".into(), none),
            // With no year and no episode after it nothing says it is the title.
            ("The.DTS.Story".into(), (Some(Dts), None)),
            ("AAC.Story".into(), (Some(Aac), None)),
            (
                "Movie.Name.AC3.DVDRip.XviD-GRP.avi".into(),
                (Some(Dd), None),
            ),
            ("Show.5x01.AC3.DVDRip.avi".into(), (Some(Dd), None)),
            (
                "Movie.Name.DTS.1080p.BluRay.x264-GRP.mkv".into(),
                (Some(Dts), None),
            ),
            (
                "Show.Complete.DTS.1080p.BluRay/01.mkv".into(),
                (Some(Dts), None),
            ),
            ("Film.BDRemux.DTS-HD.MA.mkv".into(), (Some(DtsHdMa), None)),
            (
                "Movie.Name.TrueHD.Atmos.2160p.REMUX.mkv".into(),
                (Some(TrueHdAtmos), None),
            ),
            ("[Grp] Show - 05 AAC.mkv".into(), (Some(Aac), None)),
            ("Фильм DTS.mkv".into(), (Some(Dts), None)),
            // More of the same kind.
            (
                "Movie Name MP3 DVDRip XviD.avi".into(),
                (Some(Another), None),
            ),
            (
                "Show - 05 [Grp] FLAC BD 1080p.mkv".into(),
                (Some(Lossless), None),
            ),
            (
                "Movie.Name.EAC3.1080p.WEB-DL.mkv".into(),
                (Some(DdPlus), None),
            ),
            (
                "Movie.Name.Atmos.2160p.WEB-DL.mkv".into(),
                (Some(DdPlusAtmos), None),
            ),
            ("Movie.Name.DTS-X.2160p.mkv".into(), (Some(DtsX), None)),
            // A tag before the year or the episode ends the title. With none between them the
            // format reads as the title's.
            ("Movie.Name.AC3.DVDRip.2005.avi".into(), (Some(Dd), None)),
            ("Movie.Name.AC3.2005.DVDRip.avi".into(), none),
            ("Show.AAC.S01E05.mkv".into(), none),
            ("The.DTS.Story.2019.1080p.WEB.x264-GRP".into(), none),
            ("Flac.2019.1080p.WEB.x264-GRP".into(), none),
            ("PCM.2019.1080p.WEB.x264-GRP".into(), none),
            ("Show.S01E01.AAC.mkv".into(), (Some(Aac), None)),
            (
                "[Grp] Show - 01 [FLAC 1080p]".into(),
                (Some(Lossless), None),
            ),
            ("Movie TrueHD 7.1".into(), is(TrueHd, SevenOne)),
            // Numbers that are a size, a mark, a part or a day.
            ("Фильм 2020 WEB-DL 720p 5.1 Гб".into(), none),
            ("Фильм 2020 WEB-DL 1080p 7.0 ГБ".into(), none),
            ("Movie 2020 WEB-DL 1080p IMDb 7.1".into(), none),
            ("Movie 2020 WEB-DL 1080p КП: 7.1".into(), none),
            ("Movie.2020.1080p.WEB.Part.2.1-GRP".into(), none),
            ("Show 1080p WEB 5.1.24".into(), none),
            ("Show 1080p WEB 5.1.24 x264".into(), none),
            ("Show.1080p.WEB.5.1.24.720p".into(), none),
            ("Show.1080p.WEB.5.1.24.10bit".into(), none),
            ("Show.1080p.WEB.5.1.24.264".into(), none),
            // A depth or a rate after the channels is no day.
            (
                "Movie 2020 WEB H264 5.1 10-bit".into(),
                (None, Some(FiveOne)),
            ),
            (
                "Movie.2020.WEB.x265.5.1.10.bit".into(),
                (None, Some(FiveOne)),
            ),
            (
                "Movie 2020 WEB x264 5.1 60 fps".into(),
                (None, Some(FiveOne)),
            ),
            (
                "Movie 2020 WEB x264 5.1 23.976".into(),
                (None, Some(FiveOne)),
            ),
            (
                "Movie 2020 WEB x264 5.1 29.97 fps".into(),
                (None, Some(FiveOne)),
            ),
            // The first digit of a resolution or a depth is no count.
            ("Movie 2020 BluRay DTS 5 1080p".into(), (Some(Dts), None)),
            ("Movie 2020 WEB AAC 5 10bit".into(), (Some(Aac), None)),
        ] {
            let r = parse(&raw("Torrentio\n1080p", &name, "h", None));
            let found = (r.sound, r.channels);
            if found != sound {
                misread.push(format!("{name}: {found:?} and not {sound:?}"));
            }
            let quality = QualitySummary::of(&r);
            assert_eq!((quality.sound, quality.channels), found, "{name}");
        }
        assert!(misread.is_empty(), "{misread:#?}");
    }

    /// The size of a search result, its sharers and its flags are no channels.
    #[test]
    fn the_size_of_a_search_result_is_no_channel_count() {
        for (description, sound) in [
            ("Movie.2020.1080p.WEB.x264\n👤 5 💾 5.1 GB ⚙️ RARBG", None),
            ("Movie 2020 1080p WEB x264 5.1 GB\n👤 5.1", None),
            ("Movie 2020 1080p WEB 7.1 Mbps", None),
            (
                "Movie 2020 1080p WEB AAC 5.1 GiB 2.0\n👤 7",
                Some(Channels::Stereo),
            ),
        ] {
            let r = parse(&raw("Torrentio\n1080p", description, "h", None));
            assert_eq!(r.channels, sound, "{description}");
        }
    }

    /// Paths of many shapes, read as a file of the library is: each of its names by itself.
    #[test]
    fn a_path_gives_the_sound_its_names_have() {
        use Channels::{FiveOne, SevenOne};
        use Sound::{Aac, Another, Dd, DdPlusAtmos, Dts, DtsHdMa, DtsX, Lossless, TrueHdAtmos};
        let format = |sound| (Some(sound), None);
        let five_one = (None, Some(FiveOne));
        #[rustfmt::skip]
        let paths = [
            // No year before the format, and one after a tag.
            ("Movie Name DTS-HD MA 1080p BluRay 2019.mkv", format(DtsHdMa)),
            ("Movie.Name.Atmos.2160p.WEB-DL.2020.mkv", format(DdPlusAtmos)),
            ("Movie Name AAC 480p.mkv", format(Aac)),
            ("Movie Name FLAC BD 1080p.mkv", format(Lossless)),
            ("Movie.Name.MP3.avi", format(Another)),
            ("Movie.Name.AC3.avi", format(Dd)),
            ("Movie.Name.AC3/Movie.avi", format(Dd)),
            ("[Grp] Show - 05 (AAC).mkv", format(Aac)),
            ("Show - 05 - FLAC 1080p.mkv", format(Lossless)),
            ("Show 5x01 DTS.mkv", format(Dts)),
            ("Show.Season.1.DTS.1080p/Show.E01.mkv", format(Dts)),
            ("Show.E05.AAC.720p.mkv", format(Aac)),
            ("BDRemux.DTS-HD.MA.Film.mkv", format(DtsHdMa)),
            ("Film.UHD.TrueHD.Atmos.mkv", format(TrueHdAtmos)),
            ("Film.HDTV.AC3.avi", format(Dd)),
            ("Film.DVDRip.AC3.avi", format(Dd)),
            ("Film.DVD9.AC3.mkv", format(Dd)),
            ("Film.HDRip.AC3.avi", format(Dd)),
            ("Film.SATRip.AC3.avi", format(Dd)),
            ("Film.DVDScr.AC3.avi", format(Dd)),
            ("Film.Open.Matte.DTS.1080p.mkv", format(Dts)),
            ("Фильм (2019) DTS.mkv", format(Dts)),
            // Channels on their own.
            ("Film 2019 1080p WEB H264 5.1 10-bit.mkv", five_one),
            ("Film 2019 1080p WEB H264 5.1 24fps.mkv", five_one),
            ("Film 2019 1080p WEB H264 5.1 60 fps.mkv", five_one),
            ("Film.2019.1080p.BluRay.x265.5.1.10.bit.mkv", five_one),
            ("Film 2019 1080p x264 5.1 23.976.mkv", five_one),
            ("Film 2019 Part 1080p 5.1.mkv", five_one),
            // DTS beside a codec or another format.
            ("Film.2019.1080p.BluRay.DTS.X.HEVC.mkv", format(DtsX)),
            ("Film.2019.1080p.BluRay.DTS.X.265.mkv", format(Dts)),
            ("Film.2019.1080p.BluRay.DTS-X.264.mkv", format(Dts)),
            ("Film.2019.1080p.BluRay.DTS:X.H.264.mkv", format(DtsX)),
            (
                "Film.2019.1080p.BluRay.TrueHD.7.1.Atmos.DTS-HD.HRA.mkv",
                (Some(TrueHdAtmos), Some(SevenOne)),
            ),
            ("Film.2019.1080p.BluRay.DTS.DTS-HD.MA.mkv", format(DtsHdMa)),
            ("Film.2019.1080p.BluRay.FLAC.DTS.mkv", format(Lossless)),
            (
                "Film.2019.1080p.BluRay.DTS-HD.MA.5.1.AC3-GRP/Film.2019.1080p.AC3.mkv",
                (Some(Dd), Some(FiveOne)),
            ),
            // A word of the title.
            ("Film.EC3.2019.1080p.mkv", (None, None)),
        ];
        let mut misread = Vec::new();
        for (path, sound) in paths {
            let named = NamedKinds::of_path(path).sound;
            let found = (named.format, named.channels);
            if found != sound {
                misread.push(format!("{path}: {found:?} and not {sound:?}"));
            }
        }
        assert!(misread.is_empty(), "{misread:#?}");
    }

    /// Each line of a search result is read by itself: a format on a line of its own, with no year
    /// on it, is no word of a title.
    #[test]
    fn a_search_result_may_give_its_sound_on_a_line_of_its_own() {
        let description = "Movie.2020.1080p.WEB\nDTS | 10bit\n👤 5 💾 5 GB";
        let r = parse(&raw("Addon\n1080p", description, "h", None));
        assert_eq!(r.sound, Some(Sound::Dts));
    }

    /// Rule 36: the file's own name comes before its folders' and the release's, for each of the
    /// two alone, and Atmos alone is of the format a farther name gives, or of the nearest source.
    #[test]
    fn the_sound_comes_from_the_nearest_name_that_gives_it() {
        use Sound::{Aac, DdPlusAtmos, TrueHdAtmos};
        let five_one = Some(Channels::FiveOne);
        for (torrent, line, sound) in [
            (
                "Show.S01.1080p.BluRay.DTS.5.1",
                "Show.S01E01.AAC.mkv",
                (Some(Aac), five_one),
            ),
            (
                "Show.S01.1080p.BluRay.DTS.7.1",
                "Show S01 5.1ch AAC/Show.S01E01.mkv",
                (Some(Aac), five_one),
            ),
            (
                "Show.S01.1080p.BluRay.TrueHD.5.1",
                "Show.S01E01.WEB-DL.Atmos.mkv",
                (Some(TrueHdAtmos), five_one),
            ),
            (
                "Show.S01.1080p.BluRay",
                "Show.S01E01.Atmos.mkv",
                (Some(TrueHdAtmos), None),
            ),
            (
                "Show.S01.1080p.BluRay.Atmos",
                "Show.S01E01.WEB-DL.mkv",
                (Some(DdPlusAtmos), None),
            ),
        ] {
            let file = line.rsplit('/').next();
            let description = format!("{torrent}\n{line}\n👤 5 💾 9 GB");
            let r = parse(&raw("Torrentio", &description, "h", file));
            assert_eq!((r.sound, r.channels), sound, "{line} in {torrent}");
            // As the names of a file in the library are read together.
            let names = NamedKinds::of_path(&format!("{torrent}/{line}")).sound;
            assert_eq!((names.format, names.channels), sound, "{line} in {torrent}");
        }
    }

    /// A search result gives its codec and picture to the quality recorded for it, and an owned
    /// copy's quality takes them from its name the same way. A result whose second line names a
    /// file with Dolby Vision alone is asked about by the source of the release (rule 13).
    #[test]
    fn a_quality_holds_the_kinds_of_the_name() {
        use crate::points::{Kinds, Picture, Resolution, Source as Kind};
        let found = |description: &str| parse(&raw("Torrentio\n4k", description, "h", None));
        let kinds = Kinds {
            resolution: Some(Resolution::P2160),
            source: Some(Kind::Web),
            codec: Some(Codec::Hevc),
            picture: Some(Picture::Hdr10),
            sound: Some(Sound::Aac),
            channels: Some(Channels::Stereo),
        };
        let r = found("Movie.2020.2160p.WEB-DL.AAC2.0.HDR.x265-GRP\n👤 5 💾 9 GB");
        assert_eq!(QualitySummary::of(&r).kinds(), kinds);
        assert_eq!(QualitySummary::of_candidate(&r).kinds(), kinds);
        assert_eq!(QualitySummary::unknown().kinds(), Kinds::default());

        let r = found("Movie 2020 UHD BluRay 2160p x265\nMovie.DV.mkv\n👤 5 💾 9 GB");
        let quality = QualitySummary::of(&r);
        assert_eq!(quality.picture, Some(Picture::DolbyVisionWithHdr10));
    }

    /// Rule 13: a search result that names its file has the picture that file's nearest source
    /// decides, and its points and what is recorded of it say the same. The source stays the one
    /// found in all the names, as rule 15 has it.
    #[test]
    fn a_search_result_has_the_picture_the_source_of_its_file_decides() {
        use Picture::{DolbyVisionOnly, DolbyVisionWithHdr10};
        let with = DolbyVisionWithHdr10;
        for (torrent, line, file, picture) in [
            (
                "Show.S01.DV.BluRay",
                "Show.S01.DV.BluRay/Show.S01E01.WEB-DL.mkv\n",
                "Show.S01E01.WEB-DL.mkv",
                DolbyVisionOnly,
            ),
            (
                "Show.S01.DV.BluRay",
                "Season 1 [WEB-DL]/Show.S01E01.mkv\n",
                "Show.S01E01.mkv",
                DolbyVisionOnly,
            ),
            // Its file is named by the player's hint alone.
            (
                "Show.S01E01.DV.BluRay",
                "",
                "Show.S01E01.WEB-DL.mkv",
                DolbyVisionOnly,
            ),
            (
                "Show.S01E01.DV.BluRay",
                "",
                "Show.S01E01.WEB-DL.HDR.mkv",
                with,
            ),
            (
                "Show.S01.DV.HDR.BluRay",
                "Show.S01E01.WEB-DL.mkv\n",
                "Show.S01E01.WEB-DL.mkv",
                with,
            ),
            (
                "Show.S01.DV.BluRay",
                "Show.S01E01.mkv\n",
                "Show.S01E01.mkv",
                with,
            ),
            (
                "Charlottes.Web.2006.DV.BluRay",
                "",
                "Charlotte's Web.mkv",
                with,
            ),
        ] {
            let r = parse(&raw(
                "Torrentio",
                &format!("{torrent}\n{line}👤 5 💾 9 GB"),
                "h",
                Some(file),
            ));
            let case = format!("{line}{file} in {torrent}");
            assert_eq!(r.source, Source::BluRay, "{case}");
            assert_eq!(r.kinds().picture, Some(picture), "{case}");
            assert_eq!(QualitySummary::of(&r).picture, Some(picture), "{case}");
        }
    }

    /// A quality of the build before this one decodes with no codec and no picture, and what
    /// `Judged::as_judged` sets for one pass is never written.
    #[test]
    fn a_stored_quality_may_lack_its_kinds_and_never_holds_what_is_read_for_a_pass() {
        let before = r#"{"cached":true,"source_tier":3000,"resolution":1080,"score":7}"#;
        let decoded: QualitySummary = serde_json::from_str(before).unwrap();
        let plain = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            ..Default::default()
        };
        assert_eq!(decoded, plain);

        // Whether the HDR10 picture is only the disc's is written when it is so. A record without
        // it counts as before, as one whose name mentions HDR.
        let of = |hdr10_from_disc| QualitySummary {
            picture: Some(Picture::DolbyVisionWithHdr10),
            hdr10_from_disc,
            ..plain.clone()
        };
        let web = NamedKinds::of_path("Show.S01E01.WEB-DL.mkv");
        for (from_disc, picture) in [
            (true, Picture::DolbyVisionOnly),
            (false, Picture::DolbyVisionWithHdr10),
        ] {
            let json = serde_json::to_string(&of(from_disc)).unwrap();
            assert_eq!(json.contains("hdr10_from_disc"), from_disc, "{json}");
            let read: QualitySummary = serde_json::from_str(&json).unwrap();
            assert_eq!(read, of(from_disc));
            let of_a_file = web.or(NamedKinds::of_quality(&read));
            assert_eq!(of_a_file.picture, Some(picture), "{json}");
        }

        let stored = QualitySummary {
            codec: Some(Codec::Av1),
            picture: Some(crate::points::Picture::Hlg),
            sound: Some(Sound::DdPlusAtmos),
            channels: Some(Channels::SevenOne),
            ..plain
        };
        let judged = QualitySummary {
            image_resolution: Some(Resolution::P720),
            kinds_due: true,
            ..stored.clone()
        };
        let json = serde_json::to_string(&judged).unwrap();
        assert_eq!(
            serde_json::from_str::<QualitySummary>(&json).unwrap(),
            stored
        );
    }

    /// Each picture a name states is told apart, SDR among them, and a name that states none has none.
    #[test]
    fn every_picture_a_name_states_is_its_own() {
        for (tag, picture) in [
            ("HDR", Some(Picture::Hdr10)),
            ("HDR10+", Some(Picture::Hdr10Plus)),
            ("HLG", Some(Picture::Hlg)),
            ("DV", Some(Picture::DolbyVisionOnly)),
            ("DV.HDR", Some(Picture::DolbyVisionWithHdr10)),
            ("SDR", Some(Picture::Sdr)),
            ("DDP5.1", None),
        ] {
            let name = format!("Movie.2020.2160p.WEB-DL.{tag}.x265");
            let parsed = parse(&raw("", &name, "h", None));
            assert_eq!(parsed.picture, picture, "{name}");
        }
    }

    #[test]
    fn parse_detects_dotted_h265_and_h264_codecs() {
        // Torrentio names sometimes spell the codec with a dot (H.265 / H.264); these must map to
        // Hevc/H264, not to no codec — otherwise a HEVC encode silently loses HEVC's points.
        assert_eq!(
            parse(&raw("x", "Movie.2020.1080p.WEB-DL.H.265-GRP", "a", None)).codec,
            Some(Codec::Hevc),
            "H.265 → Hevc"
        );
        assert_eq!(
            parse(&raw("x", "Movie.2020.1080p.WEB-DL.H.264-GRP", "b", None)).codec,
            Some(Codec::H264),
            "H.264 → H264"
        );
    }

    #[test]
    fn parse_size_skips_a_non_numeric_run_and_takes_the_next_candidate() {
        // `[\d.]+` can capture a non-numeric run like `1.2.3` that DOES form a full `SIZE_RE` match
        // (`1.2.3 GB`) yet fails `parse::<f64>()`; the size parse must `find_map`-skip it and use the
        // next well-formed `<n> GB` token rather than silently dropping the size. The bad run is a
        // real match here (unit-suffixed), so this exercises the parse-fail-then-continue branch —
        // a single-`captures()` implementation would return None and fail this test. (No `💾`
        // marker: a marked size would be taken first, bypassing the bare-token scan.)
        let c = raw("x", "Bad 1.2.3 GB then\n7.5 GB \u{1f464} 10", "a", None);
        assert_eq!(
            parse(&c).size_bytes,
            Some((7.5 * 1_000_000_000.0) as u64),
            "a malformed but unit-suffixed numeric run must be skipped, not drop the real size"
        );
    }

    #[test]
    fn parse_size_prefers_the_floppy_marked_size_over_a_size_in_the_release_name() {
        // Torrentio's description starts with the release title, so a per-episode size marker in a
        // pack's name (`…x265.200MB`, `[150MB/ep]`) comes before the real `💾` size. The marked size
        // wins; a bare token is only the fallback when there is no `💾` size.
        for desc in [
            "Show.S01.720p.WEB-DL.x265.200MB\n\u{1f4be} 5.2 GB \u{1f464} 10",
            "Show S01 [150MB/ep] 720p WEB-DL\n\u{1f464} 10 \u{1f4be} 5.2 GB",
        ] {
            assert_eq!(
                parse(&raw("x", desc, "a", None)).size_bytes,
                Some((5.2 * 1_000_000_000.0) as u64),
                "{desc}"
            );
        }
        // No marked size: the first bare size token is the fallback, and its number doesn't run on
        // from a codec tag before it (`x265.200MB` once read as 265.2 MB).
        for (desc, size) in [
            ("Show.S01.720p.WEB-DL.x265.200MB", 200_000_000),
            ("Movie.2020.1080p.WEB.5.2GB", 5_200_000_000),
            ("4.7GB Movie.2020.1080p", 4_700_000_000),
            // `_` separates a size from the next tag as it does before the number.
            ("Movie_2020_1080p_4.7GB_x264", 4_700_000_000),
            (
                "Show.S01E01.DDP5.1.TBS.WEB-DL.x264 2.3 GB",
                (2.3 * 1_000_000_000.0) as u64,
            ),
        ] {
            assert_eq!(
                parse(&raw("x", desc, "a", None)).size_bytes,
                Some(size),
                "{desc}"
            );
        }
        // A unit glued to more letters is a word, not a size: the `TBS` network tag after an audio
        // `5.1` is no 1 TB release, nor a `MBC` broadcaster tag a 1 MB sample.
        for desc in [
            "Show.S01E01.DDP5.1.TBS.WEB-DL.x264",
            "Movie.2020.1080p.DD5.1.MBC.WEB",
            "Show.S01E01.1080p.WEB.H.264.TBS",
        ] {
            assert_eq!(parse(&raw("x", desc, "a", None)).size_bytes, None, "{desc}");
        }
    }

    #[test]
    fn parse_size_reads_terabytes() {
        // A pack over 1 TB is listed in TB. Without the unit its size was unknown, so it escaped the
        // >80 GB penalty.
        let c = raw(
            "x",
            "Show.S01-S10.1080p.BluRay\n\u{1f4be} 1.2 TB \u{1f464} 3",
            "a",
            None,
        );
        let r = parse(&c);
        assert_eq!(r.size_bytes, Some((1.2 * 1_000_000_000_000.0) as u64));
        let no_size = parse(&raw(
            "x",
            "Show.S01-S10.1080p.BluRay\n\u{1f464} 3",
            "a",
            None,
        ));
        assert!(
            score(&r, &prefs()).unwrap() < score(&no_size, &prefs()).unwrap(),
            "a 1.2 TB release takes the absurd-size penalty"
        );
        // The debrid-cached marker is not a size: `H.264 TB+` is no 264 TB release, nor
        // `DD5.1 TB+` a 1 TB one. Both numbers follow a separator, so only the `TB+` guard in
        // `parse` keeps them from being read as sizes.
        for description in [
            "Movie.2020.1080p.WEB.H.264 TB+",
            "Movie.2020.1080p.WEB.DD5.1 TB+",
        ] {
            let cached = parse(&raw("Torrentio\n1080p", description, "a", None));
            assert!(
                cached.cached,
                "{description}: the marker still flags it cached"
            );
            assert_eq!(cached.size_bytes, None, "{description}");
        }
        // `x264 TB+` never reaches that guard: `264` follows a letter, so `SIZE_RE` reads no size.
        let cached = parse(&raw(
            "Torrentio\n1080p",
            "Movie.2020.1080p.WEB.x264 TB+",
            "a",
            None,
        ));
        assert_eq!(cached.size_bytes, None);
    }

    #[test]
    fn score_passes_through_a_resolution_less_release() {
        // A release with no parseable resolution token must still be SCORED (rule 8 of the points
        // design), not excluded. Cached so the uncached-zero-seeder floor doesn't confound the
        // behaviour under test.
        let c = raw("x", "Movie.BluRay.x265-GRP\nRD+", "a", None);
        let r = parse(&c);
        assert_eq!(r.resolution, None, "no resolution token → None");
        assert!(
            score(&r, &prefs()).is_some(),
            "a resolution-less release must still be scored, not excluded by a Never"
        );
    }

    #[test]
    fn improvement_requires_more_points_at_equal_points() {
        use crate::points::{improvement, Improvement};
        // The flip-flop-prevention guarantee rests on the step. Two cached releases of EQUAL points
        // but another source or resolution must NOT be upgrades of each other, or the upgrade
        // engine would swap+prune forever each idle tick (churn + a torn-down stream).
        // The candidate of a higher resolution is not on "Never".
        let mut prefs = all_allowed();
        prefs.points.remux.points = prefs.points.web.points;
        prefs.points.p2160.points = prefs.points.p1080.points;
        let cur = QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        let cand_higher_tier = QualitySummary {
            source_tier: 8_000, // a real tier jump, of identical points
            ..cur.clone()
        };
        assert_eq!(
            improvement(&cur, &cand_higher_tier, &prefs),
            Improvement::None,
            "equal points + tier jump must NOT be an upgrade"
        );
        let cand_higher_res = QualitySummary {
            resolution: 2160, // a real resolution jump, of identical points
            ..cur.clone()
        };
        assert_eq!(
            improvement(&cur, &cand_higher_res, &prefs),
            Improvement::None,
            "equal points + resolution jump must NOT be an upgrade"
        );
    }

    #[test]
    fn mark_cached_flips_the_flag_alone_and_is_idempotent() {
        // A snapshot of a release that was not ready…
        let uncached = parse(&raw(
            "t",
            "A.1080p.WEB.x265\n\u{1f4be} 8 GB",
            "h",
            Some("A.mkv"),
        ));
        let mut q = QualitySummary::of(&uncached);
        assert!(!q.cached);
        // …must, once the torrent is present/cached, equal what `of()` yields for the cached release.
        q.mark_cached();
        let cached = parse(&raw(
            "t",
            "A.1080p.WEB.x265\n\u{1f4be} 8 GB",
            "h",
            Some("A.mkv"),
        ));
        let cached_q = QualitySummary::of(&ReleaseInfo {
            cached: true,
            ..cached
        });
        assert!(q.cached);
        assert_eq!(
            q, cached_q,
            "mark_cached must match the quality of a release that is ready"
        );
        q.mark_cached();
        assert_eq!(q, cached_q);
    }

    #[test]
    fn upgrade_does_not_downgrade_resolution_after_uncached_copy_is_marked_cached() {
        use crate::points::{improvement, Improvement};
        // Regression for the stale-`cached` bug: a movie acquired while UNCACHED (1080p WEB) records
        // `cached:false`; once it downloads, `record_verified` calls `mark_cached`. After that, a
        // LOWER-resolution but higher-tier CACHED candidate (720p BluRay) must NOT be a "meaningful
        // upgrade" — resolution dominates, so swapping+pruning to it would be a downgrade + data loss.
        let owned_uncached = parse(&raw(
            "t",
            "Movie.1080p.WEB.x265\n\u{1f4be} 8 GB",
            "h1",
            Some("Movie.mkv"),
        ));
        let mut current = QualitySummary::of(&owned_uncached);
        current.mark_cached();
        let cand_720_bluray = parse(&raw(
            "t",
            "Movie.720p.BluRay.x265\n\u{1f4be} 6 GB",
            "h2",
            Some("Movie.mkv"),
        ));
        let candidate = QualitySummary::of(&ReleaseInfo {
            cached: true,
            ..cand_720_bluray
        });
        assert!(candidate.cached && current.cached);
        assert_eq!(
            improvement(&current, &candidate, &prefs()),
            Improvement::None,
            "a lower-resolution cached release must not upgrade a now-cached higher-resolution owned copy"
        );
    }

    #[cfg(test)]
    mod target_improvement_tests {
        use super::QualitySummary;
        use crate::config::{AudioReq, MaxResolution, QualityPrefs, SubReq};
        use crate::points::{improvement, Improvement};

        fn prefs(ceiling: MaxResolution) -> QualityPrefs {
            QualityPrefs {
                audio: AudioReq::Original,
                subtitle: SubReq::None,
                points: crate::points::Points::seeded(true, false, ceiling),
            }
        }
        fn cached(res: u16, tier: i64) -> QualitySummary {
            QualitySummary {
                cached: true,
                source_tier: tier,
                resolution: res,
                unverified: false,
                ..Default::default()
            }
        }

        #[test]
        fn an_untagged_candidate_replaces_no_known_copy_but_one_on_never() {
            // With 1080p worth more than 2160p, a 1080p release replaces a known 2160p copy. One
            // whose resolution nothing tags counts as the lowest (rule 7 of the points design), so
            // it does not.
            let mut p = prefs(MaxResolution::P2160);
            p.points.p2160.points = 900;
            let cur = cached(2160, 8_000);
            let untagged = cached(0, 6_000);
            assert_eq!(improvement(&cur, &untagged, &p), Improvement::None);
            let tagged = cached(1080, 6_000);
            assert_eq!(improvement(&cur, &tagged, &p), Improvement::Upgrade);
            // With DMM's points and nothing on "Never" neither does, and with 2160p on "Never" any
            // release that is not ruled out does (rules 8, 22 and 26).
            let p = prefs(MaxResolution::P2160);
            assert_eq!(improvement(&cur, &tagged, &p), Improvement::None);
            let p = prefs(MaxResolution::P1080);
            for new in [&tagged, &untagged] {
                assert_eq!(improvement(&cur, new, &p), Improvement::Upgrade);
            }
        }

        #[test]
        fn within_ceiling_current_is_not_downgraded_for_higher_tier_lower_res() {
            // Regression: with the starting points a WITHIN-ceiling current copy must never be traded
            // DOWN in resolution for a lower-res candidate of a better source and codec.
            let cur = cached(1080, 3_000); // WEB, exactly at the ceiling -> within
            let cand = QualitySummary {
                codec: Some(crate::points::Codec::Hevc),
                ..cached(720, 8_000) // REMUX
            };
            assert_eq!(
                improvement(&cur, &cand, &prefs(MaxResolution::P1080)),
                Improvement::None,
                "within-ceiling current must not be downgraded to a lower resolution"
            );
        }

        #[test]
        fn an_uncached_current_is_judged_by_its_points() {
            // Rule 18 of the points design: whether a held copy was ready plays no part.
            let mut cur = cached(1080, 3_000);
            cur.cached = false;
            let p = prefs(MaxResolution::P1080);
            assert_eq!(
                improvement(&cur, &cached(720, 1_000), &p),
                Improvement::None
            );
            assert_eq!(
                improvement(&cur, &cached(1080, 6_000), &p),
                Improvement::Upgrade
            );
        }

        #[test]
        fn unverified_current_is_improved_by_a_candidate_of_equal_points() {
            use crate::points::Codec;
            // An owned copy whose tracks could never be checked (an `.avi`, or an MP4 whose `moov`
            // couldn't be read) is replaced by an EQUAL-quality cached release — no category jump
            // needed — because the replacement will be probed (the upgrade pass only adopts a
            // `Pass`), so the library trades an unchecked copy for a checked one at no quality cost.
            let mut cur = cached(1080, 3_000);
            cur.unverified = true;
            let cand = cached(1080, 3_000);
            assert_eq!(
                improvement(&cur, &cand, &prefs(MaxResolution::P1080)),
                Improvement::Upgrade
            );
            // One of more points qualifies too, though it is less than the step (`>=`, not only
            // `==`).
            let mut better = cached(1080, 3_000);
            better.codec = Some(Codec::Hevc);
            assert_eq!(
                improvement(&cur, &better, &prefs(MaxResolution::P1080)),
                Improvement::Upgrade
            );
            // One of FEWER points does not: the swap must never cost quality.
            cur.codec = Some(Codec::Hevc);
            let worse = cached(1080, 3_000);
            assert_eq!(
                improvement(&cur, &worse, &prefs(MaxResolution::P1080)),
                Improvement::None
            );
        }

        #[test]
        fn verified_current_equal_score_is_still_none() {
            // The no-churn guard is unchanged for a checked copy: an equal (or same-category
            // marginally better) candidate is not an upgrade.
            let cur = cached(1080, 3_000);
            assert!(!cur.unverified);
            let cand = cached(1080, 3_000);
            assert_eq!(
                improvement(&cur, &cand, &prefs(MaxResolution::P1080)),
                Improvement::None
            );
            let mut wobble = cached(1080, 3_000);
            wobble.codec = Some(crate::points::Codec::Hevc);
            assert_eq!(
                improvement(&cur, &wobble, &prefs(MaxResolution::P1080)),
                Improvement::None
            );
        }

        #[test]
        fn unverified_current_never_trades_resolution() {
            // With DMM's points an unverified copy is never traded DOWN in resolution, even for a
            // candidate of the best source, but for one of a resolution on "Never" (rule 22).
            let mut cur = cached(1080, 3_000);
            cur.unverified = true;
            let cand = cached(720, 8_000);
            assert_eq!(
                improvement(&cur, &cand, &prefs(MaxResolution::P1080)),
                Improvement::None,
                "a lower-resolution candidate must not replace a within-ceiling unverified copy"
            );
            let mut over = cached(2160, 8_000);
            over.unverified = true;
            assert_eq!(
                improvement(&over, &cached(1080, 6_000), &prefs(MaxResolution::P2160)),
                Improvement::None
            );
            assert_eq!(
                improvement(&over, &cached(1080, 6_000), &prefs(MaxResolution::P1080)),
                Improvement::Upgrade
            );
        }

        #[test]
        fn legacy_quality_summary_decodes_as_verified() {
            // A `QualitySummary` persisted before the `unverified` flag existed decodes as checked
            // (`false`), so legacy owned records keep their exact upgrade behaviour.
            let q: QualitySummary = serde_json::from_str(
                r#"{"cached":true,"source_tier":3000,"resolution":1080,"score":1111000}"#,
            )
            .expect("legacy summary must decode");
            assert!(!q.unverified);
            assert_eq!(q.resolution, 1080);
        }
    }

    #[cfg(test)]
    mod bar_and_never_tests {
        use super::QualitySummary;
        use crate::config::{AudioReq, MaxResolution, QualityPrefs, SubReq};
        use crate::points::bar;

        /// Which of `copies` sets the bar.
        fn bar_of(copies: &[QualitySummary], p: &QualityPrefs) -> usize {
            let copies = copies.iter().cloned().map(Some).zip(0..);
            bar(p, copies).unwrap().1
        }

        fn prefs(ceiling: MaxResolution) -> QualityPrefs {
            QualityPrefs {
                audio: AudioReq::Original,
                subtitle: SubReq::None,
                points: crate::points::Points::seeded(true, false, ceiling),
            }
        }

        fn cached(res: u16, tier: i64) -> QualitySummary {
            QualitySummary {
                cached: true,
                source_tier: tier,
                resolution: res,
                unverified: false,
                ..Default::default()
            }
        }

        #[test]
        fn two_copies_of_an_allowed_resolution_are_judged_by_their_source() {
            let copies = [cached(1080, 3_000), cached(1080, 6_000)];
            assert_eq!(bar_of(&copies, &prefs(MaxResolution::P1080)), 1);
            assert_eq!(bar_of(&copies, &prefs(MaxResolution::P2160)), 1);
        }

        #[test]
        fn a_copy_of_a_higher_resolution_sets_the_bar_by_its_points_unless_it_is_on_never() {
            let over = cached(2160, 3_000); // 4K WEB
            let p = prefs(MaxResolution::P2160);
            let mut never = p.clone();
            never.points.p2160.never = true;
            let mut lower_first = p.clone();
            lower_first.points.p2160.points = 400;
            // Comparators of an allowed resolution, cached:
            for within in [cached(1080, 8_000), cached(1080, 3_000), cached(480, 1_000)] {
                let copies = [over.clone(), within.clone()];
                assert_eq!(bar_of(&copies, &p), 0, "{within:?}");
                assert_eq!(bar_of(&copies, &never), 1, "{within:?}");
                assert_eq!(bar_of(&copies, &lower_first), 1, "{within:?}");
            }
        }

        #[test]
        fn of_two_of_resolutions_on_never_the_one_with_more_points_sets_the_bar() {
            let p = prefs(MaxResolution::P720);
            // The best of sources is on the higher resolution, and there on the lower one.
            for (more, less) in [(8_000, 0), (0, 8_000)] {
                let copies = [cached(1080, less), cached(2160, more)];
                assert_eq!(bar_of(&copies, &p), 1);
            }
            let mut lower_first = p.clone();
            lower_first.points.p1080.points = 3_000;
            let copies = [cached(1080, 3_000), cached(2160, 8_000)];
            assert_eq!(bar_of(&copies, &lower_first), 0);
        }
    }

    /// Unknown quality is LOW quality: a `None` summary, or one whose resolution or source tier is 0
    /// (that axis untagged), ranks below every known quality of its resolution.
    #[cfg(test)]
    mod unknown_quality_tests {
        use super::{parse, QualitySummary, RawCandidate};
        use crate::config::{AudioReq, MaxResolution, QualityPrefs, SubReq};
        use crate::points::{improvement, is_unknown_quality, Improvement};

        fn quality_rank(q: Option<&QualitySummary>) -> crate::points::Rank {
            crate::points::rank(q, &prefs(MaxResolution::P2160))
        }

        fn prefs(ceiling: MaxResolution) -> QualityPrefs {
            QualityPrefs {
                audio: AudioReq::Original,
                subtitle: SubReq::None,
                points: crate::points::Points::seeded(true, false, ceiling),
            }
        }
        fn q(res: u16, tier: i64) -> QualitySummary {
            QualitySummary {
                cached: true,
                source_tier: tier,
                resolution: res,
                unverified: false,
                ..Default::default()
            }
        }

        #[test]
        fn unknown_is_none_or_an_untagged_axis_whatever_the_resolution() {
            assert!(is_unknown_quality(&QualitySummary::unknown()));
            assert!(is_unknown_quality(&q(0, 3_000)), "resolution untagged");
            assert!(is_unknown_quality(&q(1080, 0)), "source tier untagged");
            assert!(!is_unknown_quality(&q(720, 3_000)), "both axes known");
            assert!(is_unknown_quality(&q(2160, 0)), "at 2160p too");
            assert!(!is_unknown_quality(&q(2160, 3_000)));
        }

        /// With the starting points the rank goes as it went before them: by the resolution, then
        /// the source, then the check (rule 4 of the points design).
        #[test]
        fn quality_rank_is_resolution_then_tier_then_checked() {
            let web720 = quality_rank(Some(&q(720, 3_000)));
            let untagged_source_1080 = quality_rank(Some(&q(1080, 0)));
            let untagged_res_remux = quality_rank(Some(&q(0, 8_000)));
            let none = quality_rank(None);
            assert!(
                untagged_source_1080 > web720,
                "a known resolution stays a floor: 1080p with an untagged source outranks 720p WEB"
            );
            assert!(
                quality_rank(Some(&q(1080, 1_000))) > untagged_source_1080,
                "at the same resolution a known source tier beats an untagged one"
            );
            assert!(
                web720 > untagged_res_remux,
                "an untagged resolution is the lowest, whatever its tier"
            );
            assert!(
                untagged_res_remux > none,
                "a recorded tier beats nothing at all"
            );
            assert!(
                quality_rank(Some(&q(1080, 8_000))) > quality_rank(Some(&q(1080, 6_000))),
                "same resolution → higher tier wins"
            );
            assert!(
                quality_rank(Some(&q(2160, 3_000))) > quality_rank(Some(&q(1080, 8_000))),
                "resolution dominates tier"
            );
            assert!(
                quality_rank(Some(&q(2160, 0))) > quality_rank(Some(&q(1080, 8_000))),
                "a 2160p copy keeps its resolution as a floor with an untagged tier"
            );
            let not_ready = QualitySummary {
                cached: false,
                ..q(1080, 6_000)
            };
            assert_eq!(
                quality_rank(Some(&q(1080, 6_000))),
                quality_rank(Some(&not_ready)),
                "the same kinds = same quality"
            );
            let mut unchecked = q(1080, 6_000);
            unchecked.unverified = true;
            assert!(
                quality_rank(Some(&q(1080, 6_000))) > quality_rank(Some(&unchecked)),
                "at the same resolution and tier a checked copy beats an unchecked one"
            );
            assert!(
                quality_rank(Some(&unchecked)) > quality_rank(Some(&q(1080, 3_000))),
                "but `unverified` never outweighs a better tier"
            );
        }

        #[test]
        fn any_known_within_ceiling_candidate_improves_an_unknown_current() {
            let p = prefs(MaxResolution::P1080);
            let known = q(720, 3_000);
            for current in [
                QualitySummary::unknown(),
                q(0, 3_000), // resolution untagged
                q(720, 0),   // source untagged, at the same resolution
                q(0, 0),
            ] {
                assert_eq!(
                    improvement(&current, &known, &p),
                    Improvement::Upgrade,
                    "{current:?} is unknown → any known cached within-ceiling candidate improves it"
                );
                assert_eq!(
                    improvement(&current, &q(1080, 0), &p),
                    Improvement::None,
                    "an UNKNOWN candidate never improves an unknown current (no unknown→unknown churn)"
                );
                let mut uncached = known.clone();
                uncached.cached = false;
                assert_eq!(
                    improvement(&current, &uncached, &p),
                    Improvement::None,
                    "an uncached candidate is never an improvement"
                );
            }
        }

        /// An unknown copy whose RESOLUTION is known keeps the points of it, so with the starting
        /// points a 1080p copy with an untagged source is never replaced by a 720p release on the
        /// ungated upgrade path (rules 7 and 21 of the points design).
        #[test]
        fn an_unknown_current_keeps_its_known_resolution_as_a_floor() {
            let p = prefs(MaxResolution::P1080);
            let untagged_source_1080 = q(1080, 0);
            assert_eq!(
                improvement(&untagged_source_1080, &q(720, 6_000), &p),
                Improvement::None,
                "a known 720p BluRay never replaces a 1080p copy with an untagged source"
            );
            assert_eq!(
                improvement(&untagged_source_1080, &q(1080, 1_000), &p),
                Improvement::Upgrade,
                "a known 1080p release does, the lowest of sources too"
            );
            assert_eq!(
                improvement(&q(720, 0), &q(1080, 3_000), &p),
                Improvement::Upgrade,
                "and so does a higher resolution"
            );
            assert_eq!(
                improvement(&q(0, 8_000), &q(720, 3_000), &p),
                Improvement::Upgrade,
                "an untagged resolution counts as the lowest"
            );
        }

        #[test]
        fn an_unknown_candidate_never_improves_a_known_within_ceiling_current() {
            let p = prefs(MaxResolution::P2160);
            let current = q(720, 3_000);
            // Higher resolution AND more points, but its source tier is untagged → unknown.
            let cand = q(1080, 0);
            assert_eq!(
                improvement(&current, &cand, &p),
                Improvement::None,
                "unknown quality ranks below every known quality"
            );
        }

        #[test]
        fn an_untagged_2160p_copy_keeps_its_resolution_as_a_floor() {
            let mut p = prefs(MaxResolution::P2160);
            let over = q(2160, 0);
            assert_eq!(
                improvement(&over, &q(1080, 6_000), &p),
                Improvement::None,
                "a 1080p release never has the points of 2160p"
            );
            // It is an unknown copy, so as many points are enough where the admin gave them.
            p.points.p2160.points = 1_080;
            assert_eq!(
                improvement(&over, &q(1080, 1_000), &p),
                Improvement::Upgrade
            );
        }

        #[test]
        fn replacing_an_unknown_copy_converges() {
            let p = prefs(MaxResolution::P1080);
            let adopted = q(1080, 3_000);
            assert_eq!(
                improvement(&QualitySummary::unknown(), &adopted, &p),
                Improvement::Upgrade
            );
            // Once adopted the copy is known: the same release, an equal one, or any unknown one is
            // no improvement on the next visit.
            let hevc = QualitySummary {
                codec: Some(crate::points::Codec::Hevc),
                ..adopted.clone()
            };
            for again in [adopted.clone(), hevc, q(0, 8_000)] {
                assert_eq!(improvement(&adopted, &again, &p), Improvement::None);
            }
        }

        #[test]
        fn an_over_ceiling_file_is_recorded_with_its_resolution() {
            let r = |name: &str| {
                let mut r = parse(&RawCandidate {
                    name: name.into(),
                    description: String::new(),
                    info_hash: "h".into(),
                    file_idx: None,
                    file_name: Some(name.into()),
                });
                r.cached = true;
                r
            };
            let over = QualitySummary::of(&r("Show.S04E05.2160p.WEB.h265-GRP.mkv"));
            assert_eq!((over.resolution, over.source_tier), (2160, 3_000));
            assert!(over.cached);
            assert!(!is_unknown_quality(&over));
            let untagged = QualitySummary::of(&r("The Matrix (1999).mkv"));
            assert_eq!((untagged.resolution, untagged.source_tier), (0, 0));
            assert!(is_unknown_quality(&untagged));
            let cam = QualitySummary::of(&r("Movie.2024.1080p.CAM.x264.mkv"));
            assert_eq!(
                cam.source_tier, 0,
                "a cam copy is unknown-lowest, never acquired over"
            );
            assert!(is_unknown_quality(&cam));
        }
    }

    /// `wrong_audio_language` is exactly the condition `rank_key` puts a release last on: a release
    /// naming (or flagging) only audio languages outside a CONCRETE requirement. Untagged and
    /// multi-audio releases, and a raw `original` (no per-title language), never are.
    #[test]
    fn wrong_audio_language_matches_the_order() {
        let rel = |tag: &str, flag: &str| {
            parse(&raw(
                "Torrentio\n1080p",
                &format!("M.2020.1080p.BluRay.x264.{tag}\n{flag}\nRD+"),
                "h",
                None,
            ))
        };
        let rus = rel("Rus", "\u{1f1f7}\u{1f1fa}");
        let eng = rel("ENG", "\u{1f1ec}\u{1f1e7}");
        let untagged = rel("GRP", "");
        let multi = rel("MULTi", "");
        let english = prefs().with_resolved_audio(Some("en"), &[]);
        assert!(wrong_audio_language(&rus, &english));
        assert!(!wrong_audio_language(&eng, &english));
        assert!(!wrong_audio_language(&untagged, &english));
        assert!(!wrong_audio_language(&multi, &english));
        assert!(
            !wrong_audio_language(&rus, &prefs()),
            "a raw `original` has no language to compare against"
        );
        let configured = QualityPrefs {
            audio: AudioReq::Lang("en".into()),
            ..prefs()
        };
        assert!(wrong_audio_language(&rus, &configured));
        for r in [&rus, &eng, &untagged, &multi] {
            assert_eq!(
                score(r, &english).unwrap() < score(r, &prefs()).unwrap(),
                wrong_audio_language(r, &english),
                "{:?}: the penalty applies exactly when the predicate holds",
                r.languages
            );
        }
    }

    /// A name whose only WEB evidence is a bare `web` word, with no anchor and no other tag, is a
    /// title (`Web of Lies`); any release tag beside it, or an explicit WEB tag, makes it a source.
    #[test]
    fn a_bare_web_word_with_no_other_tag_is_a_title_word() {
        for name in ["Web of Lies", "Web Therapy", "Web_of_Lies", "The Web"] {
            assert!(web_source_is_a_title_word(name), "{name}");
        }
        for name in [
            "Show.Complete.1080p.WEB",
            "Show.Complete.WEB.x264-GRP",
            "Show.Complete.WEB-DL",
            "Show.S01.WEB",
            "Show.2019.WEB",
            "Show.Complete.AMZN.WEB",
            "Season 1",
            "Show.Complete.1080p.BluRay",
        ] {
            assert!(!web_source_is_a_title_word(name), "{name}");
        }
    }

    #[test]
    fn parse_keeps_the_release_name() {
        let named = parse(&raw(
            "Torrentio\n4k",
            "Dune.2021.2160p.UHD.BluRay.x265\n👤 12 💾 40 GB",
            "h",
            None,
        ));
        assert_eq!(named.name, "Dune.2021.2160p.UHD.BluRay.x265");
        // With no description, the name is the file's, and never the addon's two-line label.
        let file_only = parse(&raw("Torrentio\n4k", "", "h", Some("Dune.2021.2160p.mkv")));
        assert_eq!(file_only.name, "Dune.2021.2160p.mkv");
        let nameless = parse(&raw("Torrentio\n4k", " \nRD+", "h", None));
        assert_eq!(nameless.name, "");
    }

    /// The releases the score's tests read: cached and not, 480p to 2160p, HEVC and AVC, HDR, a
    /// tagged source and none, a size under 50 MB and one over 80 GB, a wrong-language tag, and
    /// each hard filter.
    fn scored_fixtures() -> Vec<ReleaseInfo> {
        [
            ("A.1080p.x265\nRD+", Some("A.1080p.mkv")),
            ("A.1080p.x265", Some("A.1080p.mkv")),
            ("A.1080p.x264", Some("A.1080p.avi")),
            ("A.2160p.x265\nRD+", Some("A.2160p.mkv")),
            (
                "Movie.2023.2160p.UHD.BluRay.x265.HDR\n\u{1f4be} 30 GB \u{1f464} 9\nRD+",
                None,
            ),
            ("Movie.720p.BluRay.x265\n\u{1f4be} 6 GB", Some("Movie.mkv")),
            ("Movie.480p.HDTV.XviD\n\u{1f464} 4", Some("Movie.avi")),
            (
                "Movie.2023.1080p.BluRay.x265.HDR.DDP5.1-GRP\n\u{1f4be} 8.4 GB \u{1f464} 42\nRD+",
                Some("Movie.mp4"),
            ),
            (
                "Movie.1080p.REMUX.x264\n\u{1f4be} 35 GB \u{1f464} 2000",
                Some("Movie.mkv"),
            ),
            ("A.1080p.x265\n\u{1f4be} 20 MB", Some("A.mkv")),
            ("A.1080p.x265\n\u{1f4be} 120 GB", Some("A.mkv")),
            ("A.1080p.x265\n\u{1f4be} 150 MB", Some("A.mkv")),
            (
                "M.2020.1080p.BluRay.x264.Rus\n\u{1f1f7}\u{1f1fa}\nRD+",
                None,
            ),
            ("M.2020.1080p.WEB.x264.ENG\n\u{1f1ec}\u{1f1e7}\nRD+", None),
            ("M.2020.1080p.WEB.x264.MULTi\n\u{1f464} 0", None),
            ("Movie.2025.1080p.HDCAM.x265\nRD+", Some("Movie.mkv")),
            ("Movie.Untagged\n\u{1f464} 7", None),
        ]
        .into_iter()
        .map(|(desc, file)| parse(&raw("Torrentio", desc, "h", file)))
        .collect()
    }

    /// Every release is either dropped by a hard filter or has a place in the order, whose points
    /// are those of its four kinds.
    #[test]
    fn a_release_has_a_place_unless_a_hard_filter_drops_it() {
        let mut never = prefs();
        never.points.hdr10.never = true;
        let preferences = [
            prefs(),
            QualityPrefs {
                points: crate::points::Points::seeded(false, true, MaxResolution::P2160),
                ..prefs()
            },
            prefs().with_resolved_audio(Some("en"), &[]),
            QualityPrefs {
                audio: AudioReq::Lang("ru".into()),
                ..all_allowed()
            },
            never,
        ];
        for p in &preferences {
            for r in scored_fixtures() {
                let points = rank_key(&r, p).map(|(_, _, points, ..)| points);
                let counted = p.points.total(&r.kinds());
                let expected = hard_filter(&r, p).is_none().then_some(counted);
                assert_eq!(points, expected, "{} under {p:?}", r.name);
            }
        }
    }

    /// Ruling 33 of the points plan: a ready release of under 50 MB comes after every other ready
    /// one, level with one in another language, and before one that is not ready. The size is the
    /// one the search marks as its file's: a size in the release's name can be an episode's.
    #[test]
    fn a_release_too_small_to_be_one_comes_last_among_the_ready() {
        let mut p = prefs();
        p.audio = AudioReq::Lang("eng".to_string());
        let found = |hash: &str, name: &str, rest: &str| {
            parse(&raw("t", &format!("{name}\n{rest}"), hash, Some("A.mkv")))
        };
        let ranked = rank(
            vec![
                found("hnot", "A.1080p.REMUX.x265", "\u{1f4be} 30 GB"),
                found("htiny", "A.1080p.REMUX.x265", "\u{1f4be} 20 MB\nRD+"),
                found("hrus", "A.1080p.BluRay.x265.Rus", "\u{1f4be} 9 GB\nRD+"),
                found("hlow", "A.480p.HDTV.x264", "\u{1f4be} 50 MB\nRD+"),
                found("hnosize", "A.480p.x264", "RD+"),
            ],
            &p,
        );
        let order: Vec<&str> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        assert_eq!(order, ["hlow", "hnosize", "htiny", "hrus", "hnot"]);

        for (description, size, too_small) in [
            (
                "S.S01.720p.x265.40MB\n\u{1f4be} 5.2 GB",
                Some(5_200_000_000),
                false,
            ),
            ("S.S01.720p [40MB/ep] x265", None, false),
            ("S.S01.720p.x265.40MB 2.5 GB", Some(2_500_000_000), false),
            (
                "S.S01.720p.x265.900MB\n\u{1f4be} 49.9 MB",
                Some(49_900_000),
                true,
            ),
        ] {
            let r = parse(&raw("t", description, "h", Some("A.mkv")));
            assert_eq!(r.size_bytes, size, "{description}");
            assert_eq!(is_too_small(&r), too_small, "{description}");
        }
    }

    /// Ruling 32 of the points plan: the score a record is written with is the one the build before
    /// gives a release of the same kinds. `score_before` is its `release::score` at 5abb75b, less
    /// what no record says: the container, the size, the sharers, HDR and the languages.
    #[test]
    fn a_quality_is_written_with_the_score_the_build_before_gives_it() {
        fn score_before(r: &ReleaseInfo) -> i64 {
            let mut s: i64 = 0;
            if r.cached {
                s += 1_000_000;
            }
            s += r.resolution.unwrap_or(0) as i64 * 100;
            s += match r.source {
                Source::Remux => 8_000,
                Source::BluRay => 6_000,
                Source::Web => 3_000,
                Source::Hdtv => 1_000,
                Source::Cam | Source::Other => 0,
            };
            if r.codec == Some(Codec::Hevc) {
                s += 5_000;
            }
            s
        }
        let mut seen = std::collections::HashSet::new();
        for resolution in ["2160p.", "1080p.", "720p.", "480p.", ""] {
            for source in ["REMUX.", "BluRay.", "WEB-DL.", "HDTV.", ""] {
                for codec in ["x265", "x264", "GRP"] {
                    for ready in ["\nRD+", ""] {
                        let name = format!("A.2020.{resolution}{source}{codec}{ready}");
                        let r = parse(&raw("t", &name, "h", None));
                        let row = serde_json::to_value(QualitySummary::of(&r)).unwrap();
                        assert_eq!(row["score"], score_before(&r), "{name}");
                        seen.insert(score_before(&r));
                    }
                }
            }
        }
        // HDTV in HEVC scores as BluRay does, and WEB in HEVC as a Remux.
        assert_eq!(seen.len(), 5 * 8 * 2, "each kind tells in the score");
    }

    /// Rules 9 to 11 of the points design, in the order they are asked.
    #[test]
    fn the_order_asks_each_question_in_its_turn() {
        let r = parse(&raw(
            "Torrentio\n1080p",
            "Movie.2023.1080p.BluRay.x265\n\u{1f464} 12 \u{1f4be} 8 GB\nRD+",
            "h",
            Some("Movie.2023.1080p.BluRay.x265.mkv"),
        ));
        let points = 1_080 + 60 + 15;
        let among_equals = 2_000 + 24 + 1_600;
        let place = rank_key(&r, &prefs()).unwrap();
        assert_eq!(place, (true, true, points, true, among_equals));
        let wrong = parse(&raw(
            "Torrentio",
            "M.2020.720p.Rus\n\u{1f1f7}\u{1f1fa}",
            "h",
            None,
        ));
        let english = prefs().with_resolved_audio(Some("en"), &[]);
        let place = rank_key(&wrong, &english).unwrap();
        assert_eq!(place, (false, false, 720 + 10, false, 0));
    }

    /// Rule 9: whatever the points are.
    #[test]
    fn a_ready_release_comes_before_one_with_more_points() {
        let ready = parse(&raw("t", "A.480p.HDTV.x264\nRD+", "hready", Some("A.mkv")));
        let better = parse(&raw(
            "t",
            "A.1080p.BluRay.REMUX.x265\n\u{1f464} 900 \u{1f4be} 30 GB",
            "hbetter",
            Some("A.mkv"),
        ));
        let ranked = rank(vec![better, ready], &prefs());
        let order: Vec<&str> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        assert_eq!(order, ["hready", "hbetter"]);
    }

    /// Rule 11: at equal points a known source, then the container, the sharers and the size.
    #[test]
    fn equal_points_fall_back_to_size_and_seeders() {
        let found = |hash: &str, name: &str, rest: &str, file: &str| {
            parse(&raw("t", &format!("{name}\n{rest}\nRD+"), hash, Some(file)))
        };
        let releases = || {
            vec![
                found("havi", "A.1080p.HDTV.x264", "\u{1f4be} 9 GB", "A.avi"),
                // Unknown counts as the lowest of each row, so as many points as HDTV in H.264.
                found(
                    "hnone",
                    "A.1080p.x265",
                    "\u{1f464} 900 \u{1f4be} 9 GB",
                    "A.mkv",
                ),
                found("hsmall", "A.1080p.HDTV.x264", "\u{1f4be} 2 GB", "A.mkv"),
                found("hbig", "A.1080p.HDTV.x264", "\u{1f4be} 9 GB", "A.mkv"),
                found(
                    "hshared",
                    "A.1080p.HDTV.x264",
                    "\u{1f464} 900 \u{1f4be} 2 GB",
                    "A.mkv",
                ),
            ]
        };
        let points: Vec<i64> = releases()
            .iter()
            .map(|r| prefs().points.total(&r.kinds()))
            .collect();
        assert_eq!(points, [1_090; 5]);
        let ranked = rank(releases(), &prefs());
        let order: Vec<&str> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        assert_eq!(order, ["hshared", "hbig", "hsmall", "havi", "hnone"]);
        // None of it makes up for one point.
        let mut p = prefs();
        p.points.hevc.points = 1;
        let hevc = found("hhevc", "A.1080p.HDTV.x265", "\u{1f4be} 90 GB", "A.avi");
        let mut all = releases();
        all.push(hevc);
        assert_eq!(rank(all, &p)[0].info_hash, "hhevc");
    }

    /// Rule 8.
    #[test]
    fn a_ruled_out_release_is_dropped() {
        let mut p = prefs();
        p.points.dolby_vision_only.never = true;
        let dv = parse(&raw("t", "A.1080p.WEB-DL.DV.x265\nRD+", "h", None));
        let kind = AKind::Picture(Picture::DolbyVisionOnly);
        assert_eq!(hard_filter(&dv, &p), Some(HardFilter::RuledOut(kind)));
        assert!(rank(vec![dv.clone()], &p).is_empty());
        assert_eq!(rank(vec![dv], &prefs()).len(), 1);
    }

    /// Rule 8: a name that says nothing is not ruled out, though it counts as SDR.
    #[test]
    fn a_release_of_unknown_kind_is_not() {
        let mut p = prefs();
        for kind in [&mut p.points.sdr, &mut p.points.another, &mut p.points.p480] {
            kind.never = true;
        }
        let untagged = parse(&raw("t", "A.Film.2020\nRD+", "h", None));
        assert_eq!(untagged.kinds(), Kinds::default());
        assert_eq!(rank(vec![untagged], &p).len(), 1);
    }

    #[test]
    fn each_hard_filter_is_named() {
        let p = prefs();
        let cam = parse(&raw(
            "Torrentio",
            "Movie.2025.1080p.HDCAM.x265\nRD+",
            "h",
            None,
        ));
        assert_eq!(hard_filter(&cam, &p), Some(HardFilter::Cam));
        let uhd = parse(&raw("Torrentio", "A.2160p.x265\nRD+", "h", None));
        let ruled_out = |of| Some(HardFilter::RuledOut(AKind::Resolution(of)));
        assert_eq!(hard_filter(&uhd, &p), ruled_out(Resolution::P2160));
        let dead = parse(&raw("Torrentio", "A.1080p.x265\n\u{1f464} 0", "h", None));
        assert_eq!(hard_filter(&dead, &p), Some(HardFilter::NotReadyNoSeeders));
        for r in [&cam, &uhd, &dead] {
            assert_eq!(score(r, &p), None);
        }
        // Of several, the first; a release is dropped by the settings alone only where neither of
        // the others would drop it (rule 32).
        let mut p = p;
        assert!(dropped_by_settings_alone(&uhd, &p));
        p.points.p1080.never = true;
        assert_eq!(hard_filter(&dead, &p), ruled_out(Resolution::P1080));
        for r in [&cam, &dead] {
            assert!(!dropped_by_settings_alone(r, &p));
        }
    }

    /// Rules 15 and 26 of the points design: "Never" on a resolution drops a release that names a
    /// height of that kind, and one whose name gives none and whose file, read before, shows it by
    /// the size of its image. A height just above an allowed resolution is of its kind (ruling 164).
    #[test]
    fn a_resolution_on_never_drops_a_release_by_its_name_or_by_its_image() {
        let filter = |r: &ReleaseInfo| hard_filter(r, &prefs());
        let ruled_out = |of| Some(HardFilter::RuledOut(AKind::Resolution(of)));
        for (height, expected) in [
            ("4320p", ruled_out(Resolution::P2160)),
            ("2160p", ruled_out(Resolution::P2160)),
            ("4k", ruled_out(Resolution::P2160)),
            ("1440p", ruled_out(Resolution::P1440)),
            ("1200p", None),
            ("1080p", None),
            ("480p", None),
        ] {
            let r = parse(&raw("t", &format!("A.{height}.x265\nRD+"), "h", None));
            assert_eq!(filter(&r), expected, "{height}");
        }
        let mut r = parse(&raw("t", "A.BluRay.x265\nRD+", "h", None));
        assert_eq!(filter(&r), None, "nothing says its resolution");
        for (of, expected) in [
            (Resolution::P2160, ruled_out(Resolution::P2160)),
            (Resolution::P1440, ruled_out(Resolution::P1440)),
            (Resolution::P1080, None),
        ] {
            r.read = Some(QualitySummary {
                image_resolution: Some(of),
                ..QualitySummary::of(&r)
            });
            assert_eq!(filter(&r), expected, "an image of {of:?}");
        }
    }

    #[test]
    fn holds_of_reads_what_a_release_holds() {
        let named = |name: &str| raw("Torrentio", &format!("{name}\n\u{1f464} 5"), "h", None);
        let holds_of = |c: &RawCandidate, searched| holds_of(c, searched, None);
        let ep = Some((2, 3));
        assert_eq!(
            holds_of(&named("Show.S02E03.1080p"), ep),
            Holds::ThisEpisode
        );
        assert_eq!(holds_of(&named("Show.S02.1080p"), ep), Holds::Season(2));
        assert_eq!(
            holds_of(&named("Show.S01-S04.1080p"), ep),
            Holds::Seasons(1, 4)
        );
        assert_eq!(
            holds_of(&named("Show Seasons 1 to 4"), ep),
            Holds::Seasons(1, 4)
        );
        assert_eq!(
            holds_of(&named("Show.S01.S02.1080p"), ep),
            Holds::Seasons(1, 2)
        );
        assert_eq!(
            holds_of(&named("Show S02 S03 720p"), ep),
            Holds::Seasons(2, 3)
        );
        assert_eq!(holds_of(&named("Show Complete Series"), ep), Holds::Unknown);
        // Several episodes are no season pack: what of the season they hold is unknown.
        for name in [
            "Show.S02E01-E05.1080p",
            "Show.S02E01-05.1080p",
            "Show.S02E01E02.1080p",
            "Show.S02E03.S02E04.1080p",
        ] {
            assert_eq!(holds_of(&named(name), ep), Holds::Unknown, "{name}");
        }
        assert_eq!(holds_of(&named("Dune.2021.2160p"), None), Holds::Film);
    }

    /// Money Heist's releases by what they hold at TMDB, each as its [`Holds`] and the season it is
    /// part of. `searched` is the TMDB episode the search was for.
    fn money_heist_release(name: &str, searched: Option<(u32, u32)>) -> (Holds, Option<u32>) {
        let c = raw("Torrentio", &format!("{name}\n\u{1f464} 5"), "h", None);
        let numbering = crate::numbering::fixtures::money_heist();
        (
            holds_of(&c, searched, Some(&numbering)),
            part_of(&c, searched, Some(&numbering)),
        )
    }

    /// The search's seasons 3 and 4 are TMDB's season 2, and its season 5 is TMDB's season 3.
    #[test]
    fn a_name_of_two_search_seasons_can_be_one_season() {
        let of = |name: &str| money_heist_release(name, Some((2, 1)));
        assert_eq!(of("Show.S03-S04.1080p"), (Holds::Season(2), None));
        assert_eq!(of("Show.S03.1080p"), (Holds::Unknown, Some(2)));
        assert_eq!(of("Show.S04.1080p"), (Holds::Unknown, Some(2)));
        assert_eq!(of("Show.S05.1080p"), (Holds::Season(3), None));
        assert_eq!(of("Show.S01-S05.1080p"), (Holds::Seasons(1, 3), None));
        assert_eq!(of("Show.S03E01.1080p"), (Holds::ThisEpisode, None));
        assert_eq!(of("Show.S03E01-E04.1080p"), (Holds::Unknown, None));
        assert_eq!(money_heist_release("Film", None), (Holds::Film, None));
    }

    /// The search's season 2 is a cut none of whose episodes TMDB lists. TMDB has a season 2 of its
    /// own, which such a release does not hold.
    #[test]
    fn a_season_tmdb_does_not_list_holds_nothing_known() {
        assert_eq!(
            money_heist_release("Show.S02.1080p", Some((3, 1))),
            (Holds::Unknown, None)
        );
    }

    /// The search has no episode for TMDB's S01E01, so it was asked by TMDB's number, and the names
    /// of what it found are read as TMDB's.
    #[test]
    fn a_name_found_by_tmdbs_number_is_read_as_tmdbs() {
        let of = |name: &str| money_heist_release(name, Some((1, 1)));
        assert_eq!(of("Show.S01.1080p"), (Holds::Season(1), None));
    }
}
