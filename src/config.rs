use crate::error::AppError;
use crate::points::Points;
use crate::provider::{choose_provider, ProviderKind};
use tracing::warn;

/// Default WebDAV listen port. Single source for `resolve_port` AND the `from_parts` fall-back warn
/// so the applied value and the logged value can never drift.
pub const DEFAULT_PORT: u16 = 8080;

/// A numeric setting's default and limits. Its parser ([`parse_num`]) gives the default for a
/// blank value and clamps to the limits, and the Settings page's form refuses a value outside them
/// (`settings::advanced_from_form` and its neighbours), so each limit is written once, here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits<T> {
    pub default: T,
    pub min: T,
    /// `None`: no upper limit but the type's.
    pub max: Option<T>,
}

/// `SCAN_INTERVAL_SECS`. The floor keeps a tiny interval from hammering the provider API.
pub(crate) const SCAN_INTERVAL_SECS: Limits<u64> = Limits {
    default: 60,
    min: 10,
    max: None,
};
/// `STALL_TIMEOUT_SECS`: how long a torrent with a record, whether DMM fetched it or it was added at
/// the debrid service, may go with nothing of it arriving before `observe` replaces it. The
/// default is 24 hours, since a seeder may be switched off overnight, and the floor an hour, so a
/// copy is stuck for an hour at least before it counts. It used to time only a `Pending` torrent,
/// with a default of 1800, and `settings::load_or_seed` raises a stored value below 24 hours to
/// this default once.
pub(crate) const STALL_TIMEOUT_SECS: Limits<u64> = Limits {
    default: 86_400,
    min: 3600,
    max: None,
};
/// `MAX_ACQUIRE_ATTEMPTS`. 0 would make the engine never retry.
pub(crate) const MAX_ACQUIRE_ATTEMPTS: Limits<u32> = Limits {
    default: 5,
    min: 1,
    max: None,
};
/// `ACQUIRE_DEAD_TIMEOUT_SECS`.
pub(crate) const ACQUIRE_DEAD_TIMEOUT_SECS: Limits<u64> = Limits {
    default: 600,
    min: 120,
    max: None,
};
/// `SCRAPER_MIN_INTERVAL_MS`: the limiter needs a non-zero interval to back off from, and over a
/// minute per scrape would stall acquisition.
pub(crate) const SCRAPER_MIN_INTERVAL_MS: Limits<u64> = Limits {
    default: 1_000,
    min: 100,
    max: Some(60_000),
};
/// `WATCHLIST_SYNC_INTERVAL_SECS`.
pub(crate) const WATCHLIST_SYNC_INTERVAL_SECS: Limits<u64> = Limits {
    default: 900,
    min: 60,
    max: None,
};
/// `EPISODE_CHECK_INTERVAL_SECS`.
pub(crate) const EPISODE_CHECK_INTERVAL_SECS: Limits<u64> = Limits {
    default: 3600,
    min: 300,
    max: None,
};
/// `REMOVAL_DELAY_SECS`: a week by default; 0 removes at once.
pub(crate) const REMOVAL_DELAY_SECS: Limits<u64> = Limits {
    default: 604_800,
    min: 0,
    max: None,
};
/// `FETCH_BUDGET_PER_RUN`.
pub(crate) const FETCH_BUDGET_PER_RUN: Limits<usize> = Limits {
    default: 60,
    min: 1,
    max: None,
};
/// `JELLYFIN_SYNC_INTERVAL_SECS`.
pub(crate) const JELLYFIN_SYNC_INTERVAL_SECS: Limits<u64> = Limits {
    default: 300,
    min: 60,
    max: None,
};
/// `UPGRADE_IDLE_SECS`.
pub(crate) const UPGRADE_IDLE_SECS: Limits<u64> = Limits {
    default: 300,
    min: 30,
    max: None,
};
/// `UPGRADE_INTERVAL_SECS` when it is not 0 or an off-word ([`UPGRADE_OFF_WORDS`]): daily by
/// default, and at least ten minutes ([`parse_upgrade_interval`]).
pub(crate) const UPGRADE_INTERVAL_SECS: Limits<u64> = Limits {
    default: 86_400,
    min: 600,
    max: None,
};
/// The words `UPGRADE_INTERVAL_SECS` takes for 0, the upgrade engine off: the off-words of
/// [`BOOL_WORDS`] but `0`, which is a number here.
pub(crate) const UPGRADE_OFF_WORDS: [&str; 3] = [OFF_WORDS[0], OFF_WORDS[2], OFF_WORDS[3]];
/// What `UPGRADE_BUDGET_PER_TICK` takes when it is set: the titles one pass visits at most
/// ([`parse_upgrade_budget`]). Unset is no cap.
pub(crate) const UPGRADE_BUDGET_PER_TICK: std::ops::RangeInclusive<u64> = 1..=u32::MAX as u64;

/// Resolve the WebDAV listen port from a raw `PORT` value, identically for the server
/// (`Config::from_parts`) and the `--healthcheck` probe (`main`) so the probe can never target a
/// different port than the one the server actually bound. Trims, treats blank as unset, and rejects
/// `0` (it would bind a random ephemeral port, so the healthcheck, which connects to 127.0.0.1:0,
/// fails: the container reports unhealthy and rclone, gated on `service_healthy`, never mounts).
/// Returns the resolved port plus whether a NON-EMPTY value was invalid/zero and fell back to the
/// default (so the server can warn; the healthcheck ignores the flag).
pub fn resolve_port(raw: Option<&str>) -> (u16, bool) {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<u16>().ok().filter(|&p| p != 0) {
            Some(p) => (p, false),
            None => (DEFAULT_PORT, true),
        },
        None => (DEFAULT_PORT, false),
    }
}

/// What to report when loading `.env` failed, or `None` when it loaded or there is no `.env` (a
/// container, or a native run configured by exported variables). dotenvy stops at the first line it
/// can't parse, e.g. an unquoted value containing a space, and leaves every later line unset, so a
/// malformed file would otherwise start the service with those settings silently at their defaults
/// (an `UPGRADE_INTERVAL_SECS=0` lost that way turns the upgrade engine back on). The message never
/// repeats the offending text: dotenvy's error carries the line or its value, which can be a token.
fn dotenv_failure(result: &Result<std::path::PathBuf, dotenvy::Error>) -> Option<String> {
    match result {
        Ok(_) => None,
        Err(e) if e.not_found() => None,
        Err(dotenvy::Error::LineParse(..)) => Some(
            "Configuration error: a line of .env could not be parsed, and it and every setting \
             after it would be ignored. Quote a value that contains spaces (e.g. \
             SOME_SETTING=\"two words\"), and check for an unclosed quote or a stray \
             backslash. The line is not shown, since it may hold a token."
                .to_string(),
        ),
        Err(dotenvy::Error::Io(e)) => {
            Some(format!("Configuration error: could not read .env: {e}"))
        }
        Err(_) => Some("Configuration error: could not load .env".to_string()),
    }
}

/// Load `.env` (the first one found from the working directory up) into the process environment,
/// leaving a variable that is already set alone. `Ok` when it loaded or there is none; `Err` with a
/// token-free message ([`dotenv_failure`]) when it exists but could not be loaded, since dotenvy
/// then applied only the lines before the bad one. The service exits on `Err` (`main`), and so do
/// the live test binaries (`tests/common`'s `load_env`): a test whose provider token sat below the
/// bad line would read it as unset and skip, passing the pre-commit gate having tested nothing.
pub fn load_dotenv() -> Result<(), String> {
    dotenv_failure(&dotenvy::dotenv()).map_or(Ok(()), Err)
}

/// Parse a numeric env knob. Unset or blank → `limits.default`; a value that doesn't parse as `T`
/// warns (`Invalid NAME value '…', falling back to N`) and falls back to the default; the result,
/// the default included, is then clamped to `[min, max]` (`max: None` = no upper bound), so
/// lowering a default below its floor can't skip the clamp.
fn parse_num<T>(raw: Option<String>, name: &str, limits: Limits<T>) -> T
where
    T: std::str::FromStr + Ord + Copy + std::fmt::Display,
{
    let Limits { default, min, max } = limits;
    let v = match raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(s) => s.parse::<T>().unwrap_or_else(|_| {
            warn!("Invalid {name} value '{s}', falling back to {default}");
            default
        }),
        None => default,
    };
    let v = v.max(min);
    max.map_or(v, |m| v.min(m))
}

/// Hard resolution ceiling. Compare via `height()` (pixel height), not by variant order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxResolution {
    P720,
    P1080,
    P2160,
}

/// The words `MAX_RESOLUTION` takes for each ceiling, compared without regard to case, in the
/// order of the variants. The first word of each is the one the settings record stores.
pub(crate) const MAX_RESOLUTION_WORDS: [(MaxResolution, &[&str]); 3] = [
    (MaxResolution::P720, &["720p", "720"]),
    (MaxResolution::P1080, &["1080p", "1080"]),
    (MaxResolution::P2160, &["2160p", "2160", "4k", "uhd"]),
];

impl MaxResolution {
    pub fn height(self) -> u16 {
        match self {
            MaxResolution::P720 => 720,
            MaxResolution::P1080 => 1080,
            MaxResolution::P2160 => 2160,
        }
    }
    /// Parse a resolution ceiling: one of [`MAX_RESOLUTION_WORDS`] (`720`/`1080`/`2160`, each also
    /// accepted with a `p` suffix, or the `2160` synonyms `4k`/`uhd`), trimmed and
    /// case-insensitive. `None` if unrecognised.
    pub fn try_parse(s: &str) -> Option<Self> {
        let word = s.trim().to_ascii_lowercase();
        MAX_RESOLUTION_WORDS
            .iter()
            .find(|(_, words)| words.contains(&word.as_str()))
            .map(|(resolution, _)| *resolution)
    }

    /// The word the settings record stores for this ceiling: `720p`, `1080p` or `2160p`.
    pub(crate) fn word(self) -> &'static str {
        MAX_RESOLUTION_WORDS[self as usize].1[0]
    }
    /// Parse a resolution ceiling (see `try_parse` for the accepted forms); anything else →
    /// default 1080p. Test-only convenience; production uses `try_parse` directly (it logs a
    /// warning on an unrecognised value).
    #[cfg(test)]
    pub fn parse(s: &str) -> Self {
        Self::try_parse(s).unwrap_or(MaxResolution::P1080)
    }
}

/// Required audio language: a specific ISO code, or the title's original language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioReq {
    Lang(String),
    /// Any one of these languages is acceptable. Never produced by [`AudioReq::parse`] (the env var
    /// names one language) — only by [`QualityPrefs::with_resolved_audio`] resolving `Original`
    /// against a title whose TMDB original + spoken languages span more than one language.
    AnyOf(Vec<String>),
    Original,
}

/// Three-letter words that are not ISO 639-2 codes but that an operator may write to mean "no
/// requirement". `SUBTITLE_LANGUAGE` takes `off` as `none`; otherwise they are rejected, since taken
/// as written they would match no track.
const NOT_LANGUAGE_CODES: [&str; 3] = ["off", "any", "all"];

/// ISO 639-2's special codes `und` (undetermined) and `mul` (multiple languages). The probe knows
/// them, but no parsed track carries either: both track parsers read an `und` track as untagged,
/// and a multi-audio release tags each track with its own language. Taken as written they would
/// fail every release whose tracks are all tagged, and an operator may well write them to mean
/// "any language", so they are rejected like [`NOT_LANGUAGE_CODES`].
const NO_TRACK_CODES: [&str; 2] = ["und", "mul"];

/// ISO 639-1 codes an operator may write to mean "no requirement": `no` (Norwegian) and `na`
/// (Nauruan, which also reads as "N/A"). Each is kept as its language, with a warning naming the
/// 3-letter code that keeps the language without the warning. Entries: (2-letter code, language
/// name, 3-letter code).
const MISREADABLE_CODES: [(&str, &str, &str); 2] =
    [("no", "Norwegian", "nor"), ("na", "Nauruan", "nau")];

/// What [`lang_code`] makes of a trimmed `AUDIO_LANGUAGE` / `SUBTITLE_LANGUAGE` value that is not
/// one of the variable's keywords.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LangCode {
    /// A code `probe::is_known_language_code` knows, lowercased.
    Known(String),
    /// `no` or `na`, kept as its language though it reads like "no requirement"
    /// ([`MISREADABLE_CODES`]): the language's name and the 3-letter code that keeps it.
    Misreadable {
        code: String,
        language: &'static str,
        three: &'static str,
    },
    /// Three letters the probe does not know, kept as written, lowercased.
    Unknown(String),
}

impl LangCode {
    /// The code, lowercased.
    pub(crate) fn code(&self) -> &str {
        match self {
            LangCode::Known(code) | LangCode::Unknown(code) => code,
            LangCode::Misreadable { code, .. } => code,
        }
    }

    /// The advice the start-up warning gives for a value read as this code, to follow "it is",
    /// or `None` for a code that needs none. `fallback` is the variable's keyword and
    /// `fallback_means` what it does. The warning ([`parse_lang_code`]) and the Settings page's
    /// note beside the field (`settings::audio_language_note`) both say this, so the advice is
    /// written once.
    pub(crate) fn advice(&self, fallback: &str, fallback_means: &str) -> Option<String> {
        match self {
            LangCode::Known(_) => None,
            LangCode::Misreadable {
                language, three, ..
            } => Some(format!(
                "{language}, so a release with no {language} track is rejected. Use '{fallback}' \
                 for {fallback_means}, or '{three}' to mean {language}"
            )),
            LangCode::Unknown(_) => Some(
                "not a language code this build knows; using it as written. If it is misspelt, \
                 no track matches it and every release is rejected and blacklisted for 30 days"
                    .to_string(),
            ),
        }
    }
}

/// Why [`lang_code`] refused a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotALanguage {
    /// No language code: the wrong length, not letters, a 2-letter code ISO 639-1 lacks, or one of
    /// [`NOT_LANGUAGE_CODES`].
    NotACode,
    /// One of [`NO_TRACK_CODES`], which no track carries.
    NoTrack,
}

/// Read a trimmed, non-keyword `AUDIO_LANGUAGE` / `SUBTITLE_LANGUAGE` value as a language code,
/// logging nothing: the rules [`parse_lang_code`] warns by, which the Settings page's form applies
/// too (`settings::quality_from_form`). The probe compares the code with every track's language,
/// so a value that names no language matches no track: every release is rejected and its hash
/// blacklisted for 30 days. Hence:
/// - 2 letters: kept only if `probe::is_known_language_code` knows it. Its ISO 639-1 table is
///   complete, so anything else (`xy`) is a typo. `no` is kept as Norwegian and `na` as Nauruan
///   ([`MISREADABLE_CODES`]), though they read like "no requirement" and "N/A".
/// - 3 letters: kept. A code the probe doesn't know is `Unknown`, since that is what a misspelt
///   code (`egn`) looks like, but rare valid ISO 639-2 codes (`haw`) aren't in its tables either.
///   The words in [`NOT_LANGUAGE_CODES`] and the codes in [`NO_TRACK_CODES`] are refused.
/// - anything else (a full name like `english`, a locale like `pt-BR`): refused.
pub(crate) fn lang_code(v: &str) -> Result<LangCode, NotALanguage> {
    let code = v.to_ascii_lowercase();
    let letters = matches!(code.len(), 2 | 3) && code.bytes().all(|b| b.is_ascii_alphabetic());
    let known = crate::probe::is_known_language_code(&code);
    if !letters || (code.len() == 2 && !known) || NOT_LANGUAGE_CODES.contains(&code.as_str()) {
        return Err(NotALanguage::NotACode);
    }
    if NO_TRACK_CODES.contains(&code.as_str()) {
        return Err(NotALanguage::NoTrack);
    }
    if let Some((_, language, three)) = MISREADABLE_CODES.iter().find(|(two, ..)| *two == code) {
        return Ok(LangCode::Misreadable {
            code,
            language,
            three,
        });
    }
    Ok(if known {
        LangCode::Known(code)
    } else {
        LangCode::Unknown(code)
    })
}

/// Read a trimmed, non-keyword `AUDIO_LANGUAGE` / `SUBTITLE_LANGUAGE` value (`name`) as a language
/// code, lowercased, by [`lang_code`]'s rules, or `None` when it is no language code; the caller
/// then falls back to its default, the keyword `fallback`, which the warnings name along with what
/// it does (`fallback_means`). A refused value is warned about, and so are `no`/`na` and a 3-letter
/// code the probe doesn't know, which are kept.
fn parse_lang_code(name: &str, v: &str, fallback: &str, fallback_means: &str) -> Option<String> {
    match lang_code(v) {
        Err(NotALanguage::NotACode) => {
            warn!(
                "Invalid {name} '{v}' (expected an ISO 639 language code such as 'en' or 'eng', \
                 or '{fallback}'); falling back to '{fallback}' ({fallback_means})"
            );
            None
        }
        Err(NotALanguage::NoTrack) => {
            warn!(
                "Invalid {name} '{v}': no track is tagged with it (an 'und' track reads as \
                 untagged, and a multi-audio release tags each track with its own language), so \
                 every release would be rejected; falling back to '{fallback}' ({fallback_means})"
            );
            None
        }
        Ok(code) => {
            if let Some(advice) = code.advice(fallback, fallback_means) {
                warn!("{name} '{v}' is {advice}");
            }
            Some(code.code().to_string())
        }
    }
}

/// The word `AUDIO_LANGUAGE` takes, without regard to case, for the title's own languages
/// ([`AudioReq::Original`]). The settings record stores it as written here.
pub(crate) const AUDIO_ORIGINAL: &str = "original";
/// What [`AUDIO_ORIGINAL`] does, as the warnings and the Settings page say it.
pub(crate) const AUDIO_ORIGINAL_MEANS: &str = "the title's languages";

/// The words `SUBTITLE_LANGUAGE` takes, without regard to case, for no subtitle check
/// ([`SubReq::None`]). The settings record stores the first.
pub(crate) const SUBTITLE_NONE_WORDS: [&str; 2] = ["none", "off"];
/// What [`SUBTITLE_NONE_WORDS`] do, as the warnings and the Settings page say it.
pub(crate) const SUBTITLE_NONE_MEANS: &str = "no subtitle check";

impl AudioReq {
    /// `None`/empty/[`AUDIO_ORIGINAL`] → Original; a language code → that language, lowercased
    /// ([`parse_lang_code`], which warns about an unknown 3-letter code and about `no`/`na`); any
    /// other non-empty value is invalid (warned) and falls back to Original.
    pub fn parse(s: Option<String>) -> Self {
        match s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            None => AudioReq::Original,
            Some(v) if v.eq_ignore_ascii_case(AUDIO_ORIGINAL) => AudioReq::Original,
            Some(v) => parse_lang_code("AUDIO_LANGUAGE", &v, AUDIO_ORIGINAL, AUDIO_ORIGINAL_MEANS)
                .map_or(AudioReq::Original, AudioReq::Lang),
        }
    }
}

/// Required subtitle language: a specific ISO code, or `None` = skip the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubReq {
    Lang(String),
    None,
}

impl SubReq {
    /// `None`/empty/[`SUBTITLE_NONE_WORDS`] → None (skip); a language code → that language,
    /// lowercased ([`parse_lang_code`], which warns about an unknown 3-letter code and about
    /// `no`/`na`); any other non-empty value is invalid (warned) and falls back to None (skip the
    /// check). So is a no-language code (`xx`/`zxx`, `probe::is_no_language`): `AUDIO_LANGUAGE`
    /// reads it as "no audio check", but no subtitle track is tagged with it and the probe's
    /// subtitle check has no such exemption, so taken as written it would reject every release.
    pub fn parse(s: Option<String>) -> Self {
        match s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            None => SubReq::None,
            Some(v)
                if SUBTITLE_NONE_WORDS
                    .iter()
                    .any(|w| v.eq_ignore_ascii_case(w)) =>
            {
                SubReq::None
            }
            Some(v) => {
                let (fallback, fallback_means) = (SUBTITLE_NONE_WORDS[0], SUBTITLE_NONE_MEANS);
                match parse_lang_code("SUBTITLE_LANGUAGE", &v, fallback, fallback_means) {
                    Some(code) if crate::probe::is_no_language(&code) => {
                        warn!(
                            "Invalid SUBTITLE_LANGUAGE '{v}': it means no language, which no \
                             subtitle track is tagged with, so every release would be \
                             rejected; falling back to '{fallback}' ({fallback_means})"
                        );
                        SubReq::None
                    }
                    code => code.map_or(SubReq::None, SubReq::Lang),
                }
            }
        }
    }
}

/// Quality preferences used by scoring (`release.rs`) and verification (`probe.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityPrefs {
    pub max_resolution: MaxResolution,
    pub audio: AudioReq,
    pub subtitle: SubReq,
    pub prefer_hevc: bool,
    pub prefer_hdr: bool,
    /// What an admin set for each kind and the step. Nothing compares by them yet: the two
    /// switches above still decide.
    pub points: Points,
}

/// The audio languages `AUDIO_LANGUAGE=original` accepts for a title: its TMDB original language
/// followed by its TMDB spoken languages — trimmed, lowercased, empties dropped, de-duplicated (two
/// codes naming the same language, e.g. `de`/`ger`, count once; the first spelling is kept), original
/// first. Empty when neither is known (no audio requirement). Shared by acquisition ranking
/// ([`QualityPrefs::with_resolved_audio`]) and the probe (`probe::verify`) so the two can't disagree
/// about which releases are the right language.
pub fn original_audio_languages(original: Option<&str>, spoken: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for code in original
        .into_iter()
        .chain(spoken.iter().map(String::as_str))
    {
        let code = code.trim().to_ascii_lowercase();
        if code.is_empty() {
            continue;
        }
        let canon = crate::probe::to_iso639_2(&code);
        if !out.iter().any(|c| crate::probe::to_iso639_2(c) == canon) {
            out.push(code);
        }
    }
    out
}

impl QualityPrefs {
    /// Return a copy whose `audio` requirement is resolved against a title's TMDB original + spoken
    /// languages ([`original_audio_languages`]), turning the default `AudioReq::Original` into a
    /// concrete `AudioReq::Lang(..)` (one language) or `AudioReq::AnyOf(..)` (several, original
    /// first). `release::score` only penalises a wrong-language release for a concrete requirement (it
    /// has no per-title context of its own), so ranking with the raw prefs would leave `Original`
    /// un-penalised and let a wrong-language release rank #1, get optimistically added, download, and
    /// only then be rejected at probe time — burning an acquire cycle. Resolving here makes
    /// acquisition ranking down-rank it up front, exactly as `probe::verify` rejects it (which
    /// resolves `Original` the same way). Accepting the spoken languages too means a title whose TMDB
    /// original language isn't its main audio (e.g. a `fi`-original film whose dialogue is mostly
    /// English) doesn't down-rank every correctly-tagged release. No known language, or an explicit
    /// `Lang`, is left unchanged.
    pub fn with_resolved_audio(
        &self,
        original_language: Option<&str>,
        spoken_languages: &[String],
    ) -> QualityPrefs {
        let mut p = self.clone();
        if self.audio == AudioReq::Original {
            let mut langs = original_audio_languages(original_language, spoken_languages);
            p.audio = match langs.len() {
                0 => AudioReq::Original,
                1 => AudioReq::Lang(langs.remove(0)),
                _ => AudioReq::AnyOf(langs),
            };
        }
        p
    }
}

/// Parse `UI_ALLOWED_HOSTS`: comma-separated host names, each trimmed, lowercased and stripped of a
/// trailing root dot and of a `:port` suffix (a `Host` header can carry a port); blank entries are
/// skipped. An entry that isn't a bare host name (a URL, a path, a space) could never equal a
/// request's host name, so it is warned about and dropped.
pub fn parse_allowed_hosts(raw: Option<String>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let host = entry.trim().to_ascii_lowercase();
        let host = match host.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                name
            }
            _ => host.as_str(),
        };
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.is_empty() {
            continue;
        }
        let valid = host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
        if valid {
            out.push(host.to_string());
        } else {
            warn!(
                "Ignoring UI_ALLOWED_HOSTS entry '{}': expected a bare host name \
                 (no scheme or path)",
                entry.trim()
            );
        }
    }
    out
}

/// Settings the service no longer reads (the Trakt integration and finish-removal). Each is ignored;
/// start-up warns when one is still set.
pub const RETIRED_SETTINGS: [&str; 7] = [
    "TRAKT_CLIENT_ID",
    "TRAKT_CLIENT_SECRET",
    "TRAKT_SYNC_INTERVAL_SECS",
    "TRAKT_EPISODE_CHECK_INTERVAL_SECS",
    "TRAKT_CATCHUP_LOOKBACK",
    "TRAKT_ENROL_ALLOWED_HOSTS",
    "REMOVE_FINISHED_SHOWS",
];

/// The retired settings that are set to something other than blank, in the order of
/// [`RETIRED_SETTINGS`]. Reads each name through `lookup`.
pub fn retired_settings_in_use(lookup: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
    RETIRED_SETTINGS
        .into_iter()
        .filter(|name| lookup(name).is_some_and(|v| !v.trim().is_empty()))
        .collect()
}

/// Warn once, at start-up, naming the retired settings still set ([`retired_settings_in_use`]),
/// and say nothing when none is. `REMOVE_FINISHED_SHOWS` was a safety switch whose default only
/// previewed the removal of finished shows, so when it is among them the warning also says what
/// happens to a finished title now.
pub fn warn_retired_settings(lookup: impl Fn(&str) -> Option<String>) {
    let retired = retired_settings_in_use(lookup);
    if retired.is_empty() {
        return;
    }
    let replaced = if retired.contains(&"REMOVE_FINISHED_SHOWS") {
        " A finished title now comes off its user's list and leaves the library after \
         REMOVAL_DELAY_SECS; mark it Keep forever in the web UI to keep it."
    } else {
        ""
    };
    warn!(
        "Ignoring retired settings that are still set: {}.{replaced}",
        retired.join(", ")
    );
}

/// Settings for the per-user watchlists and the web UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchlistConfig {
    /// `WATCHLIST_SYNC_INTERVAL_SECS`: default 900, minimum 60.
    pub sync_interval_secs: u64,
    /// `EPISODE_CHECK_INTERVAL_SECS`: default 3600, minimum 300.
    pub episode_check_interval_secs: u64,
    /// `REMOVAL_DELAY_SECS`: default 604800 (a week); 0 removes at once.
    pub removal_delay_secs: u64,
    /// `FETCH_BUDGET_PER_RUN`: default 60, minimum 1.
    pub fetch_budget_per_run: usize,
    /// `JELLYFIN_SYNC_INTERVAL_SECS`: default 300, minimum 60.
    pub jellyfin_sync_interval_secs: u64,
    /// `UI_ALLOWED_HOSTS`: extra host names the UI answers for, lowercased, without a port.
    pub ui_allowed_hosts: Vec<String>,
}

impl WatchlistConfig {
    pub fn from_parts(
        sync: Option<String>,
        episode: Option<String>,
        delay: Option<String>,
        budget: Option<String>,
        jellyfin: Option<String>,
        hosts: Option<String>,
    ) -> Self {
        Self {
            sync_interval_secs: parse_num(
                sync,
                "WATCHLIST_SYNC_INTERVAL_SECS",
                WATCHLIST_SYNC_INTERVAL_SECS,
            ),
            episode_check_interval_secs: parse_num(
                episode,
                "EPISODE_CHECK_INTERVAL_SECS",
                EPISODE_CHECK_INTERVAL_SECS,
            ),
            removal_delay_secs: parse_num(delay, "REMOVAL_DELAY_SECS", REMOVAL_DELAY_SECS),
            fetch_budget_per_run: parse_num(budget, "FETCH_BUDGET_PER_RUN", FETCH_BUDGET_PER_RUN),
            jellyfin_sync_interval_secs: parse_num(
                jellyfin,
                "JELLYFIN_SYNC_INTERVAL_SECS",
                JELLYFIN_SYNC_INTERVAL_SECS,
            ),
            ui_allowed_hosts: parse_allowed_hosts(hosts),
        }
    }
}

/// Acquisition-engine configuration (SP1). Held by `Config`.
#[derive(Clone, PartialEq, Eq)]
pub struct AcquisitionConfig {
    pub prefs: QualityPrefs,
    pub stall_timeout_secs: u64,
    pub max_acquire_attempts: u32,
    /// Override for the scraper base URL; `None` → template Torrentio from the active provider.
    pub scraper_addon_url: Option<String>,
    /// Optional HTTP(S) proxy URL applied to the SCRAPER's requests only (Torrentio / addon) — not
    /// the debrid CDN media reads, TMDB, or provider APIs. `None` → direct connection. Set by
    /// `Settings::to_config` (`SCRAPER_PROXY_URL`), not `from_parts`.
    pub scraper_proxy_url: Option<String>,
    /// Seconds an optimistically-added torrent may stay Pending without resolving/seeding
    /// before `observe` reaps it as dead (SP3). Default 600.
    pub acquire_dead_timeout_secs: u64,
    /// Minimum spacing between scraper requests, in ms (`SCRAPER_MIN_INTERVAL_MS`, default 1000,
    /// clamped 100–60000); a 429 backs off from it. Set by `Settings::to_config`, not `from_parts`.
    pub scraper_min_interval_ms: u64,
}

// Manual Debug redacts `scraper_addon_url` and `scraper_proxy_url` — both can embed credentials
// (the Torrentio addon URL embeds the debrid token as `<provider>=<TOKEN>`; a proxy URL can embed
// `user:password@`), so they must never reach the logs verbatim — only whether each is configured.
impl std::fmt::Debug for AcquisitionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcquisitionConfig")
            .field("prefs", &self.prefs)
            .field("stall_timeout_secs", &self.stall_timeout_secs)
            .field("max_acquire_attempts", &self.max_acquire_attempts)
            .field(
                "scraper_addon_url",
                &self.scraper_addon_url.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "scraper_proxy_url",
                &self.scraper_proxy_url.as_ref().map(|_| "<redacted>"),
            )
            .field("acquire_dead_timeout_secs", &self.acquire_dead_timeout_secs)
            .field("scraper_min_interval_ms", &self.scraper_min_interval_ms)
            .finish()
    }
}

impl Default for AcquisitionConfig {
    fn default() -> Self {
        Self::from_parts(None, None, None, None, None, None, None)
    }
}

/// The words a boolean setting takes for off, compared without regard to case.
const OFF_WORDS: [&str; 4] = ["false", "0", "no", "off"];

/// The words a boolean setting takes for on and for off, compared without regard to case.
pub(crate) const BOOL_WORDS: [(bool, [&str; 4]); 2] =
    [(true, ["true", "1", "yes", "on"]), (false, OFF_WORDS)];

/// A trimmed value as one of [`BOOL_WORDS`], or `None` when it is none of them.
pub(crate) fn bool_word(value: &str) -> Option<bool> {
    let value = value.trim();
    BOOL_WORDS
        .iter()
        .find(|(_, words)| words.iter().any(|w| value.eq_ignore_ascii_case(w)))
        .map(|(on, _)| *on)
}

impl AcquisitionConfig {
    /// The single boolean-env parser for the whole crate (the settings seed's two removal switches
    /// and the `PREFER_*` knobs delegate here). Accepts `true`/`1`/`yes`/`on` and `false`/`0`/`no`/`off`
    /// (case-insensitive); anything else returns `default`. An unrecognised non-blank value of the
    /// env var `name` is `warn!`ed like every other knob's (a typo such as `ture` must be visible,
    /// not silently read as the default); absent or blank stays silent.
    pub(crate) fn parse_bool(s: Option<String>, name: &str, default: bool) -> bool {
        let Some(raw) = s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            return default;
        };
        bool_word(&raw).unwrap_or_else(|| {
            warn!("Invalid {name} value '{raw}', falling back to {default}");
            default
        })
    }

    /// Pure construction from raw values, each in the form its environment variable takes. The
    /// settings record's seed and `Settings::to_config` both build through it. The addon and
    /// proxy URLs, the dead timeout and the scraper interval are set by the caller, not here. The
    /// points are those the two switches stand for ([`Points::seeded`]); `to_config` puts the
    /// record's in their place.
    pub fn from_parts(
        max_resolution: Option<String>,
        audio_language: Option<String>,
        subtitle_language: Option<String>,
        prefer_hevc: Option<String>,
        prefer_hdr: Option<String>,
        stall_timeout_secs: Option<String>,
        max_acquire_attempts: Option<String>,
    ) -> Self {
        let prefer_hevc = Self::parse_bool(prefer_hevc, "PREFER_HEVC", true);
        let prefer_hdr = Self::parse_bool(prefer_hdr, "PREFER_HDR", false);
        AcquisitionConfig {
            prefs: QualityPrefs {
                // A non-empty but unrecognised MAX_RESOLUTION warns (consistent with the other
                // numeric knobs) so a typo like `4` or `2160i` isn't silently treated as 1080p;
                // unset/empty defaults quietly to 1080p.
                max_resolution: match max_resolution {
                    Some(s) if !s.trim().is_empty() => {
                        MaxResolution::try_parse(&s).unwrap_or_else(|| {
                            warn!(
                                "Invalid MAX_RESOLUTION value '{}', falling back to 1080p \
                                 (expected 720/1080/2160, optionally 'p'-suffixed, or 4k/uhd)",
                                s
                            );
                            MaxResolution::P1080
                        })
                    }
                    _ => MaxResolution::P1080,
                },
                audio: AudioReq::parse(audio_language),
                subtitle: SubReq::parse(subtitle_language),
                prefer_hevc,
                prefer_hdr,
                points: Points::seeded(prefer_hevc, prefer_hdr),
            },
            // Clamp to a sane floor: a STALL_TIMEOUT_SECS under an hour would replace a copy,
            // settled or added at the debrid service, after a short pause in its arrival, and
            // MAX_ACQUIRE_ATTEMPTS=0 would make the engine never retry — both footguns,
            // consistent with the other interval knobs which all clamp.
            stall_timeout_secs: parse_num(
                stall_timeout_secs,
                "STALL_TIMEOUT_SECS",
                STALL_TIMEOUT_SECS,
            ),
            max_acquire_attempts: parse_num(
                max_acquire_attempts,
                "MAX_ACQUIRE_ATTEMPTS",
                MAX_ACQUIRE_ATTEMPTS,
            ),
            scraper_addon_url: None,
            scraper_proxy_url: None,
            acquire_dead_timeout_secs: ACQUIRE_DEAD_TIMEOUT_SECS.default,
            scraper_min_interval_ms: SCRAPER_MIN_INTERVAL_MS.default,
        }
    }

    /// Parse `SCRAPER_MIN_INTERVAL_MS`: unset/blank → 1000, an unparseable value warns + falls back to
    /// 1000, and any value is clamped to 100–60000 ([`SCRAPER_MIN_INTERVAL_MS`]). Pure for
    /// unit-testability.
    pub(crate) fn parse_scraper_min_interval(raw: Option<String>) -> u64 {
        parse_num(raw, "SCRAPER_MIN_INTERVAL_MS", SCRAPER_MIN_INTERVAL_MS)
    }

    /// Parse `ACQUIRE_DEAD_TIMEOUT_SECS`: unset/blank → 600, an unparseable value warns + falls back
    /// to 600 (matching the other interval knobs — a typo like `10m` must be visible, not silently
    /// treated as unset), and any value is clamped up to the 120s floor
    /// ([`ACQUIRE_DEAD_TIMEOUT_SECS`]). Pure for unit-testability.
    pub(crate) fn parse_dead_timeout(raw: Option<String>) -> u64 {
        parse_num(raw, "ACQUIRE_DEAD_TIMEOUT_SECS", ACQUIRE_DEAD_TIMEOUT_SECS)
    }
}

/// Upgrade-engine configuration (SP3). Held by `Config`. The job is always spawned, and runs a pass
/// only while `interval_secs > 0` (default 86_400 = daily; `UPGRADE_INTERVAL_SECS=0` turns the
/// engine off), reading the interval again before each wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeConfig {
    pub interval_secs: u64,
    /// Maximum titles visited per pass (`UPGRADE_BUDGET_PER_TICK`); `None` (the default) = every
    /// owned title, every pass.
    pub budget_per_tick: Option<u32>,
    pub idle_secs: u64,
}

impl Default for UpgradeConfig {
    fn default() -> Self {
        Self::from_parts(None, None, None)
    }
}

impl UpgradeConfig {
    /// `true` when the upgrade job should run (interval non-zero).
    pub fn enabled(&self) -> bool {
        self.interval_secs > 0
    }

    /// Pure construction from raw optional values, each in the form its environment variable
    /// takes. `interval_secs`: see [`parse_upgrade_interval`].
    pub fn from_parts(
        interval_secs: Option<String>,
        budget_per_tick: Option<String>,
        idle_secs: Option<String>,
    ) -> Self {
        UpgradeConfig {
            interval_secs: parse_upgrade_interval(interval_secs),
            budget_per_tick: parse_upgrade_budget(budget_per_tick),
            idle_secs: parse_num(idle_secs, "UPGRADE_IDLE_SECS", UPGRADE_IDLE_SECS),
        }
    }
}

/// `UPGRADE_INTERVAL_SECS`: unset or blank = daily (86_400); `0`, or one of [`UPGRADE_OFF_WORDS`]
/// (the off-words [`AcquisitionConfig::parse_bool`] takes, `false`/`no`/`off`, case-insensitive) =
/// disabled; any other number is clamped to a 600 s minimum ([`UPGRADE_INTERVAL_SECS`]). It is the
/// only switch that stops the upgrade engine, which replaces and deletes torrents the user added,
/// so an off-word must not read as a typo and leave the engine running. Anything else warns, saying
/// the engine is on and where to turn it off, and falls back to daily. Only the start that seeds
/// the settings record reads a value that can warn, and it stores the daily default, so the warning
/// points at setup's settings step and the Settings page, which change the record from then on.
fn parse_upgrade_interval(v: Option<String>) -> u64 {
    const DAILY: u64 = UPGRADE_INTERVAL_SECS.default;
    let Some(s) = v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
        return DAILY;
    };
    if UPGRADE_OFF_WORDS.iter().any(|w| s.eq_ignore_ascii_case(w)) {
        return 0;
    }
    match s.parse::<u64>() {
        Ok(0) => 0,
        Ok(n) => n.max(UPGRADE_INTERVAL_SECS.min),
        Err(_) => {
            warn!(
                "Invalid UPGRADE_INTERVAL_SECS value '{s}', falling back to {DAILY}: the upgrade \
                 engine is ON (set the upgrade interval to 0 or off on setup's settings step or the \
                 Settings page to turn it off)"
            );
            DAILY
        }
    }
}

/// `UPGRADE_BUDGET_PER_TICK`: unset or blank = no budget (every pass visits the whole library); a
/// number caps the titles visited per pass, clamped to [`UPGRADE_BUDGET_PER_TICK`] (minimum 1);
/// anything else warns and falls back to no budget.
fn parse_upgrade_budget(v: Option<String>) -> Option<u32> {
    let s = v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())?;
    let range = UPGRADE_BUDGET_PER_TICK;
    match s.parse::<u64>() {
        // The range ends at `u32::MAX`, so the clamped value fits.
        Ok(n) => u32::try_from(n.clamp(*range.start(), *range.end())).ok(),
        Err(_) => {
            warn!(
                "Invalid UPGRADE_BUDGET_PER_TICK value '{}', falling back to no budget (the whole library each pass)",
                s
            );
            None
        }
    }
}

/// The running configuration: the settings record (`settings::Settings::to_config`) and the values
/// that stay in the environment ([`EnvOnly`]). Built at start-up and held behind a [`ConfigHandle`],
/// which the jobs read at the start of each run.
#[derive(Clone)]
pub struct Config {
    /// The provider and its token (`RD_API_TOKEN` or `TORBOX_API_KEY`); `None` while the settings
    /// hold no token.
    pub provider: Option<(ProviderKind, String)>,
    /// `TMDB_API_KEY`; `None` while the settings hold none.
    pub tmdb_api_key: Option<String>,
    pub scan_interval_secs: u64,
    pub db_path: String,
    pub port: u16,
    pub acquisition: AcquisitionConfig,
    /// Watchlist and web UI settings. Always present.
    pub watchlist: WatchlistConfig,
    /// Upgrade-engine config (SP3). Always present; `upgrade.enabled()` gates the job.
    pub upgrade: UpgradeConfig,
    /// When `true`, the duplicate-dedup pass actually DELETES redundant torrents from the provider;
    /// `false` is a dry run that logs the plan only. The settings record's default is `true`
    /// (`DEDUP_REMOVE_DUPLICATES`); [`Config::from_parts`] builds it `false`, so a test turns
    /// removal on itself.
    pub dedup_remove_duplicates: bool,
    /// When `true`, the upgrade engine may perform a CORRECTIVE DOWNGRADE — replacing an owned copy
    /// that is now above `MAX_RESOLUTION` with a ceiling-conforming cached release (deleting the
    /// higher-res copy). Default `false` only *logs* the planned downgrades (a preview). Pure quality
    /// upgrades are unaffected by this flag. Mirrors `DEDUP_REMOVE_DUPLICATES`.
    pub allow_resolution_downgrade: bool,
    /// Size (bytes) of the FIRST read-ahead fetch when a media file is opened — front-loads the
    /// container header + early index so a player's open/ffprobe burst needs fewer cold CDN
    /// round-trips before playback. Subsequent reads use the normal `BUFFER_SIZE` (2 MB) window.
    /// From `CDN_FIRST_READ_MB` (default 8, clamped 2–16 MB; 2 = no enlargement).
    pub cdn_first_read_bytes: u64,
    /// How the VFS names episode files, from `EPISODE_FILE_NAMES` (default canonical).
    pub episode_file_names: crate::vfs::EpisodeNames,
    /// The Jellyfin connection, present when the settings hold all three of its values. Whether
    /// they are usable is decided when the client is built (`connections::Connections`).
    pub jellyfin: Option<JellyfinConfig>,
}

/// The running configuration, shared by every job, the engine, the WebDAV file system and the web
/// UI. A run reads it once at its start ([`ConfigHandle::get`]) and keeps that snapshot to its end,
/// so a [`ConfigHandle::set`] made meanwhile applies from the next run. Clones share one
/// configuration.
#[derive(Clone)]
pub struct ConfigHandle {
    inner: std::sync::Arc<ConfigShared>,
}

struct ConfigShared {
    current: std::sync::RwLock<std::sync::Arc<Config>>,
    /// Counts the `set` calls, so a waiting job can wake on one ([`ConfigHandle::changed`]).
    version: tokio::sync::watch::Sender<u64>,
}

impl ConfigHandle {
    pub fn new(config: Config) -> Self {
        Self {
            inner: std::sync::Arc::new(ConfigShared {
                current: std::sync::RwLock::new(std::sync::Arc::new(config)),
                version: tokio::sync::watch::channel(0).0,
            }),
        }
    }

    /// The configuration as it is now. The snapshot does not change when the configuration does.
    pub fn get(&self) -> std::sync::Arc<Config> {
        self.inner
            .current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replace the configuration, then wake every receiver [`Self::changed`] gave, so the next
    /// `get` anywhere returns `config`. A snapshot taken before keeps the old values.
    pub fn set(&self, config: Config) {
        *self
            .inner
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::sync::Arc::new(config);
        self.inner.version.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// A receiver that wakes at each later [`Self::set`]: a job waiting for its next run listens
    /// on one to read its interval again.
    pub fn changed(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.version.subscribe()
    }
}

/// The values a Jellyfin client is built from: `JELLYFIN_URL`, `JELLYFIN_API_KEY` and
/// `JELLYFIN_RCLONE_MOUNT_PATH`, each trimmed and non-blank. Its `Debug` prints the key as
/// `<redacted>`.
#[derive(Clone, PartialEq, Eq)]
pub struct JellyfinConfig {
    pub url: String,
    pub api_key: String,
    pub mount_path: String,
}

impl std::fmt::Debug for JellyfinConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JellyfinConfig")
            .field("url", &self.url)
            .field("api_key", &"<redacted>")
            .field("mount_path", &self.mount_path)
            .finish()
    }
}

/// The settings that stay in the environment, read before the store opens: `DB_PATH` names the
/// database, `PORT` the listener, `UI_ALLOWED_HOSTS` guards the page the other settings are
/// changed on, and `RESET_PASSWORD_USER` with `RESET_PASSWORD` is for when nobody can sign in.
/// `RUST_LOG` is read by `main` itself, before the logger starts.
#[derive(Debug, Clone)]
pub struct EnvOnly {
    pub db_path: String,
    pub port: u16,
    pub ui_allowed_hosts: Vec<String>,
    /// `RESET_PASSWORD_USER` and `RESET_PASSWORD`: an admin's password to set at start-up, a way
    /// back from a lost one (`users::reset_password_from_settings`). `main` takes it out with
    /// [`EnvOnly::take_password_reset`] before it keeps these values, and the running `Config`
    /// has no place for it. Its `Debug` redacts the password.
    pub password_reset: Option<PasswordReset>,
}

impl EnvOnly {
    /// Read the five values from the process environment, then delegate to `from_parts`.
    pub fn from_env() -> Self {
        Self::from_parts(
            std::env::var("DB_PATH").ok(),
            std::env::var("PORT").ok(),
            std::env::var("UI_ALLOWED_HOSTS").ok(),
            std::env::var("RESET_PASSWORD_USER").ok(),
            std::env::var("RESET_PASSWORD").ok(),
        )
    }

    /// Pure construction from raw optional values. A blank `DB_PATH` gives `metadata.db`, and a
    /// `PORT` that is 0 or not a port number gives 8080 with a warning ([`resolve_port`]).
    pub fn from_parts(
        db_path: Option<String>,
        port: Option<String>,
        ui_allowed_hosts: Option<String>,
        reset_user: Option<String>,
        reset_password: Option<String>,
    ) -> Self {
        // Trim + treat blank as unset (consistent with the other env knobs — a quoted/whitespace
        // `DB_PATH` from compose YAML, or an empty `DB_PATH=`, falls back to the default rather than
        // becoming a whitespace/empty path).
        let db_path = db_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "metadata.db".to_string());

        // Shared with the `--healthcheck` probe (see `resolve_port`) so both target the same port.
        let (port_number, port_fell_back) = resolve_port(port.as_deref());
        if port_fell_back {
            warn!(
                "Invalid PORT value '{}', falling back to {}",
                port.as_deref().unwrap_or("").trim(),
                DEFAULT_PORT
            );
        }

        Self {
            db_path,
            port: port_number,
            ui_allowed_hosts: parse_allowed_hosts(ui_allowed_hosts),
            password_reset: parse_password_reset(reset_user, reset_password),
        }
    }

    /// The password reset, and these values without it, so the values that are kept never hold
    /// the password.
    pub fn take_password_reset(self) -> (Option<PasswordReset>, EnvOnly) {
        let EnvOnly {
            db_path,
            port,
            ui_allowed_hosts,
            password_reset,
        } = self;
        let kept = EnvOnly {
            db_path,
            port,
            ui_allowed_hosts,
            password_reset: None,
        };
        (password_reset, kept)
    }
}

/// An admin's password to set at start-up, from `RESET_PASSWORD_USER` (the admin's name) and
/// `RESET_PASSWORD` (the new password). Its `Debug` prints the password as `<redacted>`.
#[derive(Clone)]
pub struct PasswordReset {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for PasswordReset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordReset")
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Parse `RESET_PASSWORD_USER` and `RESET_PASSWORD`. Both set and non-blank give a reset, the user
/// name trimmed and the password as it is. Neither gives none. One without the other gives none
/// and a warning naming the missing one. Nothing here logs the password.
fn parse_password_reset(user: Option<String>, password: Option<String>) -> Option<PasswordReset> {
    let user = user.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    let password = password.filter(|p| !p.trim().is_empty());
    match (user, password) {
        (Some(user), Some(password)) => Some(PasswordReset { user, password }),
        (None, None) => None,
        (Some(_), None) => {
            warn!(
                "RESET_PASSWORD_USER is set but RESET_PASSWORD is not set, so no password is reset"
            );
            None
        }
        (None, Some(_)) => {
            warn!(
                "RESET_PASSWORD is set but RESET_PASSWORD_USER is not set, so no password is reset"
            );
            None
        }
    }
}

/// The words `EPISODE_FILE_NAMES` takes, compared without regard to case, in the order of the
/// variants; the settings record stores each as written here. Unset or blank is the first.
pub(crate) const EPISODE_FILE_NAMES_WORDS: [(crate::vfs::EpisodeNames, &str); 2] = [
    (crate::vfs::EpisodeNames::Canonical, "canonical"),
    (crate::vfs::EpisodeNames::Original, "original"),
];

/// A trimmed value as one of [`EPISODE_FILE_NAMES_WORDS`], or `None` when it is none of them.
pub(crate) fn episode_names_word(value: &str) -> Option<crate::vfs::EpisodeNames> {
    let value = value.trim();
    EPISODE_FILE_NAMES_WORDS
        .iter()
        .find(|(_, word)| value.eq_ignore_ascii_case(word))
        .map(|(names, _)| *names)
}

/// Parse `EPISODE_FILE_NAMES`: `canonical` (also unset or blank) or `original`, case-insensitive
/// ([`EPISODE_FILE_NAMES_WORDS`]). Anything else falls back to canonical with a warning.
pub(crate) fn parse_episode_file_names(raw: Option<String>) -> crate::vfs::EpisodeNames {
    let value = raw.unwrap_or_default();
    let (default, default_word) = EPISODE_FILE_NAMES_WORDS[0];
    if value.trim().is_empty() {
        return default;
    }
    episode_names_word(&value).unwrap_or_else(|| {
        let other = value.trim().to_ascii_lowercase();
        warn!(
            "Invalid EPISODE_FILE_NAMES value '{other}' (expected canonical or original), \
             falling back to {default_word}"
        );
        default
    })
}

/// Default first-read window in MB (used when `CDN_FIRST_READ_MB` is unset/invalid).
const CDN_FIRST_READ_MB_DEFAULT: u64 = 8;
/// Lower bound = the normal read-ahead window (2 MB); upper bound = the per-fetch cap (16 MB), which
/// mirror `dav_fs::BUFFER_SIZE` / `MAX_FETCH_SIZE`.
const CDN_FIRST_READ_MB_MIN: u64 = 2;
const CDN_FIRST_READ_MB_MAX: u64 = 16;
/// `CDN_FIRST_READ_MB`, in whole MB.
pub(crate) const CDN_FIRST_READ_MB: Limits<u64> = Limits {
    default: CDN_FIRST_READ_MB_DEFAULT,
    min: CDN_FIRST_READ_MB_MIN,
    max: Some(CDN_FIRST_READ_MB_MAX),
};

// Compile-time invariants: the knob's lower bound must equal the normal read-ahead window so a
// configured value can never undercut it, the default must sit within [min, max], and the upper
// bound must not exceed the per-fetch cap. A future change to `dav_fs::BUFFER_SIZE` that broke the
// first of these would fail the build here rather than silently mis-sizing the first read.
const _: () = assert!(CDN_FIRST_READ_MB_MIN * 1024 * 1024 == crate::dav_fs::BUFFER_SIZE as u64);
const _: () = assert!(CDN_FIRST_READ_MB_MAX * 1024 * 1024 <= crate::dav_fs::MAX_FETCH_SIZE as u64);
const _: () = assert!(
    CDN_FIRST_READ_MB_DEFAULT >= CDN_FIRST_READ_MB_MIN
        && CDN_FIRST_READ_MB_DEFAULT <= CDN_FIRST_READ_MB_MAX
);

/// Parse `CDN_FIRST_READ_MB` as whole MB, clamped to [2, 16]. Unset/blank/invalid → the 8 MB
/// default. The settings record keeps this value.
pub(crate) fn parse_cdn_first_read_mb(raw: Option<String>) -> u64 {
    parse_num(raw, "CDN_FIRST_READ_MB", CDN_FIRST_READ_MB)
}

/// Parse `CDN_FIRST_READ_MB` (whole MB) into a byte count, clamped to [2, 16] MB
/// ([`parse_cdn_first_read_mb`]). Standalone + pure so the parse/clamp is unit-testable without
/// the environment.
pub(crate) fn parse_cdn_first_read_bytes(raw: Option<String>) -> u64 {
    parse_cdn_first_read_mb(raw) * 1024 * 1024
}

/// Parse `SCAN_INTERVAL_SECS`: default 60, minimum 10 ([`SCAN_INTERVAL_SECS`]).
pub(crate) fn parse_scan_interval(raw: Option<String>) -> u64 {
    parse_num(raw, "SCAN_INTERVAL_SECS", SCAN_INTERVAL_SECS)
}

/// [`Config::from_parts`]'s error for no TMDB key.
const TMDB_KEY_MISSING: &str = "TMDB_API_KEY must be set";

// Manual Debug redacts the provider token, the TMDB API key and the Jellyfin key, so a
// `debug!("{config:?}")` (or a panic message carrying the Config) can never leak credentials.
// `AcquisitionConfig` has its own redacting Debug impl (proxy URL), and so has `JellyfinConfig`
// (the key). The password reset is never in a `Config` (see `EnvOnly::password_reset`).
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field(
                "provider",
                &self.provider.as_ref().map(|(kind, _)| (kind, "<redacted>")),
            )
            .field(
                "tmdb_api_key",
                &self.tmdb_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("scan_interval_secs", &self.scan_interval_secs)
            .field("db_path", &self.db_path)
            .field("port", &self.port)
            .field("acquisition", &self.acquisition)
            .field("watchlist", &self.watchlist)
            .field("upgrade", &self.upgrade)
            .field("dedup_remove_duplicates", &self.dedup_remove_duplicates)
            .field(
                "allow_resolution_downgrade",
                &self.allow_resolution_downgrade,
            )
            .field("cdn_first_read_bytes", &self.cdn_first_read_bytes)
            .field("episode_file_names", &self.episode_file_names)
            .field("jellyfin", &self.jellyfin)
            .finish()
    }
}

impl Config {
    /// Pure construction from raw optional values, for the tests that build a `Config`: the
    /// provider and TMDB key must be set, `db_path` and `port` are read as [`EnvOnly`] reads them,
    /// and every other setting is at its parser's default. Both removal switches are off and there
    /// is no Jellyfin.
    pub fn from_parts(
        rd_token: Option<String>,
        torbox_token: Option<String>,
        tmdb_api_key: Option<String>,
        scan_interval_secs: Option<String>,
        db_path: Option<String>,
        port: Option<String>,
    ) -> Result<Self, AppError> {
        let provider = choose_provider(rd_token, torbox_token)?;

        // Reject a blank key (whitespace-only) rather than deferring the failure to TmdbClient,
        // mirroring how `choose_provider` treats a whitespace-only provider token as unset.
        let tmdb_api_key = tmdb_api_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Config(TMDB_KEY_MISSING.to_string()))?;

        let env = EnvOnly::from_parts(db_path, port, None, None, None);

        Ok(Self {
            provider: Some(provider),
            tmdb_api_key: Some(tmdb_api_key),
            scan_interval_secs: parse_scan_interval(scan_interval_secs),
            db_path: env.db_path,
            port: env.port,
            acquisition: AcquisitionConfig::default(),
            watchlist: WatchlistConfig::from_parts(None, None, None, None, None, None),
            upgrade: UpgradeConfig::default(),
            dedup_remove_duplicates: false,
            allow_resolution_downgrade: false,
            cdn_first_read_bytes: parse_cdn_first_read_bytes(None),
            episode_file_names: crate::vfs::EpisodeNames::default(),
            jellyfin: None,
        })
    }
}

#[cfg(test)]
mod tests {

    /// `MaxResolution::word` and `settings::episode_names_text` look a variant's word up by its
    /// place, so each table is in the order of its variants, and each stored word reads back as
    /// its variant.
    #[test]
    fn the_word_tables_are_in_the_order_of_their_variants() {
        for (at, (resolution, words)) in MAX_RESOLUTION_WORDS.iter().enumerate() {
            assert_eq!(*resolution as usize, at);
            assert_eq!(resolution.word(), words[0]);
            assert_eq!(
                MaxResolution::try_parse(resolution.word()),
                Some(*resolution)
            );
        }
        for (at, (names, word)) in EPISODE_FILE_NAMES_WORDS.iter().enumerate() {
            assert_eq!(*names as usize, at);
            assert_eq!(episode_names_word(word), Some(*names));
        }
        assert_eq!(
            EPISODE_FILE_NAMES_WORDS[0].0,
            crate::vfs::EpisodeNames::default()
        );
        for (on, words) in BOOL_WORDS {
            for word in words {
                assert_eq!(bool_word(&word.to_ascii_uppercase()), Some(on), "{word}");
            }
        }
        assert_eq!(bool_word("maybe"), None);
        // The upgrade interval's off-words are the boolean off-words but `0`, which it reads as
        // a number.
        let off: Vec<&str> = OFF_WORDS.into_iter().filter(|w| *w != "0").collect();
        assert_eq!(UPGRADE_OFF_WORDS.to_vec(), off);
    }

    #[test]
    fn watchlist_config_defaults() {
        let c = WatchlistConfig::from_parts(None, None, None, None, None, None);
        assert_eq!(c.sync_interval_secs, 900);
        assert_eq!(c.episode_check_interval_secs, 3600);
        assert_eq!(c.removal_delay_secs, 604_800);
        assert_eq!(c.fetch_budget_per_run, 60);
        assert_eq!(c.jellyfin_sync_interval_secs, 300);
        assert!(c.ui_allowed_hosts.is_empty());
    }

    #[test]
    fn watchlist_config_clamps_to_its_minimums_and_allows_a_zero_delay() {
        let s = |v: &str| Some(v.to_string());
        let c = WatchlistConfig::from_parts(
            s("5"),
            s("5"),
            s("0"),
            s("0"),
            s("5"),
            s("Media.Example.com:8080, tv"),
        );
        assert_eq!(c.sync_interval_secs, 60);
        assert_eq!(c.episode_check_interval_secs, 300);
        assert_eq!(c.removal_delay_secs, 0);
        assert_eq!(c.fetch_budget_per_run, 1);
        assert_eq!(c.jellyfin_sync_interval_secs, 60);
        assert_eq!(
            c.ui_allowed_hosts,
            vec!["media.example.com".to_string(), "tv".to_string()]
        );
    }

    /// A `REMOVAL_DELAY_SECS` that is not a number falls back to the week, with a warning that
    /// names the setting.
    #[test]
    fn an_unparseable_removal_delay_falls_back_to_a_week_with_a_warning() {
        let mut c = None;
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            c = Some(WatchlistConfig::from_parts(
                None,
                None,
                Some("a week".into()),
                None,
                None,
                None,
            ));
        });
        assert_eq!(c.unwrap().removal_delay_secs, 604_800);
        assert!(logs.contains("REMOVAL_DELAY_SECS"), "{logs}");
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
    }
    use super::*;

    #[test]
    fn resolve_port_matches_server_and_healthcheck() {
        // Unset / blank → default, no fallback flag.
        assert_eq!(resolve_port(None), (8080, false));
        assert_eq!(resolve_port(Some("")), (8080, false));
        assert_eq!(resolve_port(Some("   ")), (8080, false));
        // Valid, incl. surrounding whitespace (quoted compose YAML).
        assert_eq!(resolve_port(Some("9000")), (9000, false));
        assert_eq!(resolve_port(Some("  9000 ")), (9000, false));
        // Invalid / zero → fall back to 8080 AND flag it (so the server warns).
        assert_eq!(resolve_port(Some("0")), (8080, true));
        assert_eq!(resolve_port(Some("70000")), (8080, true));
        assert_eq!(resolve_port(Some("nope")), (8080, true));
    }

    fn parts(
        rd: Option<&str>,
        tb: Option<&str>,
        tmdb: Option<&str>,
        scan: Option<&str>,
        db: Option<&str>,
        port: Option<&str>,
    ) -> Result<Config, AppError> {
        Config::from_parts(
            rd.map(String::from),
            tb.map(String::from),
            tmdb.map(String::from),
            scan.map(String::from),
            db.map(String::from),
            port.map(String::from),
        )
    }

    #[test]
    fn rd_only_with_defaults() {
        let c = parts(Some("rd-tok"), None, Some("tmdb"), None, None, None).unwrap();
        assert_eq!(
            c.provider,
            Some((ProviderKind::RealDebrid, "rd-tok".to_string()))
        );
        assert_eq!(c.tmdb_api_key.as_deref(), Some("tmdb"));
        assert_eq!(c.scan_interval_secs, 60);
        assert_eq!(c.db_path, "metadata.db");
        assert_eq!(c.port, 8080);
        assert!(c.jellyfin.is_none());
    }

    #[test]
    fn torbox_only() {
        let c = parts(None, Some("tb-tok"), Some("tmdb"), None, None, None).unwrap();
        assert_eq!(
            c.provider,
            Some((ProviderKind::TorBox, "tb-tok".to_string()))
        );
    }

    /// The values that stay in the environment are read as `Config` read them before: a blank
    /// `DB_PATH` is the default, a bad `PORT` falls back to 8080, the hosts are normalised and a
    /// password reset needs both of its values.
    #[test]
    fn env_only_reads_the_values_that_stay_in_the_environment() {
        let s = |v: &str| Some(v.to_string());
        let e = EnvOnly::from_parts(
            s(" /data/x.db "),
            s(" 9000 "),
            s("Media.Example.com:8443, tv"),
            s(" Sam "),
            s("n3w-secret-pass"),
        );
        assert_eq!(e.db_path, "/data/x.db");
        assert_eq!(e.port, 9000);
        assert_eq!(e.ui_allowed_hosts, vec!["media.example.com", "tv"]);
        let reset = e.password_reset.expect("both reset values are set");
        assert_eq!(
            (reset.user.as_str(), reset.password.as_str()),
            ("Sam", "n3w-secret-pass")
        );
        let logs = captured_warnings(|| {
            let e = EnvOnly::from_parts(s("  "), s("0"), None, s("Sam"), None);
            assert_eq!(e.db_path, "metadata.db");
            assert_eq!(e.port, 8080);
            assert!(e.ui_allowed_hosts.is_empty());
            assert!(e.password_reset.is_none());
        });
        assert!(
            logs.contains("Invalid PORT value '0', falling back to 8080"),
            "{logs}"
        );
        assert!(logs.contains("RESET_PASSWORD is not set"), "{logs}");
    }

    #[test]
    fn debug_redacts_secrets() {
        // Config Debug must never print the provider token or TMDB key (a stray `debug!("{config:?}")`
        // would otherwise leak credentials).
        let mut c = parts(
            Some("rd-SECRET-tok"),
            None,
            Some("tmdb-SECRET-key"),
            None,
            None,
            None,
        )
        .unwrap();
        c.acquisition.scraper_proxy_url = Some("http://user:SECRETpw@proxy:8080".into());
        // A custom Torrentio addon URL embeds the debrid token (`realdebrid=<TOKEN>`), so it too
        // must never be printed verbatim.
        c.acquisition.scraper_addon_url =
            Some("https://torrentio.strem.fun/realdebrid=rd-SECRET-addontok/manifest.json".into());
        c.jellyfin = Some(JellyfinConfig {
            url: "http://jellyfin:8096".into(),
            api_key: "jf-SECRET-key".into(),
            mount_path: "/media".into(),
        });
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("jf-SECRET-key"), "jellyfin key leaked: {dbg}");
        assert!(dbg.contains("http://jellyfin:8096"), "{dbg}");
        assert!(
            !dbg.contains("rd-SECRET-tok"),
            "provider token leaked: {dbg}"
        );
        assert!(!dbg.contains("tmdb-SECRET-key"), "tmdb key leaked: {dbg}");
        assert!(!dbg.contains("SECRETpw"), "proxy creds leaked: {dbg}");
        assert!(
            !dbg.contains("rd-SECRET-addontok"),
            "scraper addon-url token leaked: {dbg}"
        );
        assert!(
            dbg.contains("<redacted>"),
            "expected redaction markers: {dbg}"
        );
        // Non-secret fields are still printed.
        assert!(dbg.contains("RealDebrid"));
        assert!(dbg.contains("cdn_first_read_bytes"));
    }

    #[test]
    fn both_tokens_is_error() {
        assert!(parts(Some("a"), Some("b"), Some("tmdb"), None, None, None).is_err());
    }

    #[test]
    fn neither_token_is_error() {
        assert!(parts(None, None, Some("tmdb"), None, None, None).is_err());
    }

    #[test]
    fn missing_tmdb_is_error() {
        assert!(parts(Some("rd"), None, None, None, None, None).is_err());
    }

    #[test]
    fn blank_tmdb_is_error() {
        // A whitespace-only key is rejected at config time, not deferred to TmdbClient.
        assert!(parts(Some("rd"), None, Some("   "), None, None, None).is_err());
    }

    #[test]
    fn scan_interval_and_port_tolerate_surrounding_whitespace() {
        // Quoted compose YAML can yield values with surrounding whitespace; honour them rather
        // than silently falling back to the default.
        let c = parts(
            Some("rd"),
            None,
            Some("t"),
            Some(" 120 "),
            None,
            Some(" 9000 "),
        )
        .unwrap();
        assert_eq!(c.scan_interval_secs, 120);
        assert_eq!(c.port, 9000);
    }

    #[test]
    fn scan_interval_clamped_and_parsed() {
        assert_eq!(
            parts(Some("rd"), None, Some("t"), Some("5"), None, None)
                .unwrap()
                .scan_interval_secs,
            10
        );
        assert_eq!(
            parts(Some("rd"), None, Some("t"), Some("abc"), None, None)
                .unwrap()
                .scan_interval_secs,
            60
        );
        assert_eq!(
            parts(Some("rd"), None, Some("t"), Some("120"), None, None)
                .unwrap()
                .scan_interval_secs,
            120
        );
    }

    #[test]
    fn port_parsed_with_fallback() {
        assert_eq!(
            parts(Some("rd"), None, Some("t"), None, None, Some("9000"))
                .unwrap()
                .port,
            9000
        );
        assert_eq!(
            parts(Some("rd"), None, Some("t"), None, None, Some("nope"))
                .unwrap()
                .port,
            8080
        );
        // PORT=0 is a footgun (binds a random ephemeral port; the healthcheck then connects to
        // 127.0.0.1:0 and fails, so the container reports unhealthy and rclone, gated on
        // `service_healthy`, never mounts). Treat it like the unparseable case → default 8080.
        assert_eq!(
            parts(Some("rd"), None, Some("t"), None, None, Some("0"))
                .unwrap()
                .port,
            8080
        );
    }

    #[test]
    fn db_path_override() {
        assert_eq!(
            parts(Some("rd"), None, Some("t"), None, Some("/data/x.db"), None)
                .unwrap()
                .db_path,
            "/data/x.db"
        );
    }

    #[test]
    fn acquisition_defaults() {
        let a = AcquisitionConfig::from_parts(None, None, None, None, None, None, None);
        assert_eq!(a.prefs.max_resolution, MaxResolution::P1080);
        assert_eq!(a.prefs.audio, AudioReq::Original);
        assert_eq!(a.prefs.subtitle, SubReq::None);
        assert!(a.prefs.prefer_hevc);
        assert!(!a.prefs.prefer_hdr);
        assert_eq!(a.stall_timeout_secs, 86_400);
        assert_eq!(a.max_acquire_attempts, 5);
        assert_eq!(a.scraper_addon_url, None);
        assert_eq!(a.scraper_proxy_url, None);
    }

    #[test]
    fn acquisition_parses_overrides() {
        let a = AcquisitionConfig::from_parts(
            Some("2160".into()),
            Some("eng".into()),
            Some("eng".into()),
            Some("false".into()),
            Some("true".into()),
            Some("7200".into()),
            Some("3".into()),
        );
        assert_eq!(a.prefs.max_resolution, MaxResolution::P2160);
        assert_eq!(a.prefs.audio, AudioReq::Lang("eng".into()));
        assert_eq!(a.prefs.subtitle, SubReq::Lang("eng".into()));
        assert!(!a.prefs.prefer_hevc);
        assert!(a.prefs.prefer_hdr);
        assert_eq!(a.stall_timeout_secs, 7200);
        assert_eq!(a.max_acquire_attempts, 3);
    }

    #[test]
    fn scraper_min_interval_defaults_warns_and_clamps() {
        let p = AcquisitionConfig::parse_scraper_min_interval;
        assert_eq!(p(None), 1_000);
        assert_eq!(p(Some("  ".into())), 1_000);
        assert_eq!(p(Some("2500".into())), 2_500);
        assert_eq!(p(Some("1s".into())), 1_000, "unparseable → default");
        assert_eq!(
            p(Some("0".into())),
            100,
            "the limiter needs an interval to back off from"
        );
        assert_eq!(p(Some("600000".into())), 60_000);
        assert_eq!(AcquisitionConfig::default().scraper_min_interval_ms, 1_000);
    }

    #[test]
    fn acquisition_clamps_zero_footguns() {
        // STALL_TIMEOUT_SECS=0 (instant-stall) and MAX_ACQUIRE_ATTEMPTS=0 (never retry) are
        // nonsensical — clamp them to sane floors instead of accepting the footgun. A copy must be
        // stuck for an hour at least before it is replaced, so 1800, the old default, is raised
        // to the floor too.
        for stall in ["0", "1800"] {
            let a = AcquisitionConfig::from_parts(
                None,
                None,
                None,
                None,
                None,
                Some(stall.into()),
                Some("0".into()),
            );
            assert_eq!(a.stall_timeout_secs, 3600, "{stall}");
            assert_eq!(a.max_acquire_attempts, 1);
        }
    }

    #[test]
    fn acquire_dead_timeout_parses_clamps_and_falls_back() {
        // unset/blank → 600; below the floor → 120; valid → as given; non-numeric/typo → 600.
        assert_eq!(AcquisitionConfig::parse_dead_timeout(None), 600);
        assert_eq!(
            AcquisitionConfig::parse_dead_timeout(Some("  ".into())),
            600
        );
        assert_eq!(
            AcquisitionConfig::parse_dead_timeout(Some("30".into())),
            120
        );
        assert_eq!(
            AcquisitionConfig::parse_dead_timeout(Some("900".into())),
            900
        );
        assert_eq!(
            AcquisitionConfig::parse_dead_timeout(Some("10m".into())),
            600,
            "a typo must warn-and-default, not be treated as a tiny timeout"
        );
    }

    #[test]
    fn acquisition_non_numeric_strings_fall_back_to_defaults() {
        // A non-numeric STALL_TIMEOUT_SECS / MAX_ACQUIRE_ATTEMPTS must warn-and-default (86 400 / 5),
        // symmetric with SCAN_INTERVAL_SECS="abc"→60. Without this an operator typo could silently
        // produce a 0/garbage timeout.
        let a = AcquisitionConfig::from_parts(
            None,
            None,
            None,
            None,
            None,
            Some("abc".into()),
            Some("xyz".into()),
        );
        assert_eq!(a.stall_timeout_secs, 86_400);
        assert_eq!(a.max_acquire_attempts, 5);
    }

    #[test]
    fn max_resolution_parse_and_invalid_falls_back() {
        assert_eq!(MaxResolution::parse("720"), MaxResolution::P720);
        assert_eq!(MaxResolution::parse("1080"), MaxResolution::P1080);
        assert_eq!(MaxResolution::parse("2160"), MaxResolution::P2160);
        assert_eq!(MaxResolution::parse("4k"), MaxResolution::P2160);
        assert_eq!(MaxResolution::parse("garbage"), MaxResolution::P1080);
        // try_parse distinguishes "unrecognised" (None) from a real ceiling, which the env-read
        // site uses to warn rather than silently default.
        assert_eq!(MaxResolution::try_parse("garbage"), None);
        assert_eq!(MaxResolution::try_parse("2160i"), None);
        assert_eq!(MaxResolution::try_parse("720"), Some(MaxResolution::P720));
        // An unrecognised env value still yields the 1080p default (the warn is a side effect).
        let a =
            AcquisitionConfig::from_parts(Some("2160i".into()), None, None, None, None, None, None);
        assert_eq!(a.prefs.max_resolution, MaxResolution::P1080);
    }

    #[test]
    fn subtitle_none_keyword_means_skip() {
        assert_eq!(SubReq::parse(None), SubReq::None);
        assert_eq!(SubReq::parse(Some("none".into())), SubReq::None);
        assert_eq!(
            SubReq::parse(Some("eng".into())),
            SubReq::Lang("eng".into())
        );
    }

    #[test]
    fn audio_req_parse_keyword_empty_and_lang() {
        // Symmetric with subtitle_none_keyword_means_skip: the "original" keyword (any case), an
        // empty/whitespace value, and absence all mean Original; a code is lowercased.
        assert_eq!(AudioReq::parse(None), AudioReq::Original);
        assert_eq!(AudioReq::parse(Some("original".into())), AudioReq::Original);
        assert_eq!(AudioReq::parse(Some("ORIGINAL".into())), AudioReq::Original);
        assert_eq!(AudioReq::parse(Some("   ".into())), AudioReq::Original);
        assert_eq!(
            AudioReq::parse(Some("ENG".into())),
            AudioReq::Lang("eng".into()),
            "a language code is normalised to lowercase"
        );
        // A 2-letter ISO 639-1 code is also accepted.
        assert_eq!(
            AudioReq::parse(Some("en".into())),
            AudioReq::Lang("en".into())
        );
    }

    #[test]
    fn quality_prefs_resolve_audio_maps_original_to_title_language() {
        let base = QualityPrefs {
            max_resolution: MaxResolution::P1080,
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            prefer_hevc: true,
            prefer_hdr: false,
            points: Points::default(),
        };
        // A known original language turns the default `Original` into a concrete `Lang(...)` (lowercased),
        // so acquisition ranking down-ranks a wrong-language release exactly as the probe rejects it.
        assert_eq!(
            base.with_resolved_audio(Some("JA"), &[]).audio,
            AudioReq::Lang("ja".into())
        );
        // An unknown / empty / whitespace original language leaves `Original` untouched (no penalty).
        assert_eq!(
            base.with_resolved_audio(None, &[]).audio,
            AudioReq::Original
        );
        assert_eq!(
            base.with_resolved_audio(Some(""), &[]).audio,
            AudioReq::Original
        );
        assert_eq!(
            base.with_resolved_audio(Some("  "), &[]).audio,
            AudioReq::Original
        );
        // An explicit `Lang` is never overridden by the title's original language.
        let explicit = QualityPrefs {
            audio: AudioReq::Lang("eng".into()),
            ..base.clone()
        };
        assert_eq!(
            explicit.with_resolved_audio(Some("ja"), &[]).audio,
            AudioReq::Lang("eng".into())
        );
        // Non-audio fields are preserved.
        let r = base.with_resolved_audio(Some("de"), &[]);
        assert_eq!(r.max_resolution, base.max_resolution);
        assert!(r.prefer_hevc);
        assert!(!r.prefer_hdr);
    }

    #[test]
    fn with_resolved_audio_unions_original_and_spoken() {
        let base = QualityPrefs {
            max_resolution: MaxResolution::P1080,
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            prefer_hevc: true,
            prefer_hdr: false,
            points: Points::default(),
        };
        let spoken = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // A `fi`-original film, spoken [en, fi, es] → any of them, original first, de-duplicated.
        assert_eq!(
            base.with_resolved_audio(Some("fi"), &spoken(&["en", "fi", "es"]))
                .audio,
            AudioReq::AnyOf(vec!["fi".into(), "en".into(), "es".into()])
        );
        // Spoken list that adds nothing beyond the original collapses to a single `Lang`.
        assert_eq!(
            base.with_resolved_audio(Some("FI"), &spoken(&["fi"])).audio,
            AudioReq::Lang("fi".into())
        );
        // No original but spoken languages known → those (lowercased, empties dropped).
        assert_eq!(
            base.with_resolved_audio(None, &spoken(&["EN", " ", "en"]))
                .audio,
            AudioReq::Lang("en".into())
        );
        assert_eq!(
            base.with_resolved_audio(Some(""), &spoken(&["en", "de"]))
                .audio,
            AudioReq::AnyOf(vec!["en".into(), "de".into()])
        );
        // An explicit language ignores the title's spoken languages entirely.
        let explicit = QualityPrefs {
            audio: AudioReq::Lang("de".into()),
            ..base.clone()
        };
        assert_eq!(
            explicit
                .with_resolved_audio(Some("fi"), &spoken(&["en", "fi"]))
                .audio,
            AudioReq::Lang("de".into())
        );
        // `AnyOf` is never produced by parsing the env var.
        assert!(!matches!(
            AudioReq::parse(Some("fi,en".into())),
            AudioReq::AnyOf(_)
        ));
    }

    #[test]
    fn language_reqs_reject_an_unknown_two_letter_code_to_the_default() {
        // `probe::to_iso639_2` holds the complete ISO 639-1 table, so a 2-letter value it doesn't
        // know is a typo. Taken as written it would match no track, and every release would be
        // rejected and blacklisted for 30 days.
        let logs = captured_warnings(|| {
            assert_eq!(AudioReq::parse(Some("xy".into())), AudioReq::Original);
            assert_eq!(SubReq::parse(Some("xy".into())), SubReq::None);
        });
        assert!(
            logs.contains("Invalid AUDIO_LANGUAGE 'xy'")
                && logs.contains("Invalid SUBTITLE_LANGUAGE 'xy'"),
            "an unknown 2-letter code must be rejected with a warning: {logs:?}"
        );
        // Known codes, TMDB's non-ISO `cn` / `sh` and a /T form are kept, silently. The
        // no-language `xx` / `zxx` are kept for the audio only (they turn its check off); the
        // subtitle side refuses them, see `subtitle_language_refuses_no_language_to_none`.
        let logs = captured_warnings(|| {
            for code in ["en", "eng", "deu", "cn", "sh", "yue", "cmn"] {
                assert_eq!(
                    AudioReq::parse(Some(code.into())),
                    AudioReq::Lang(code.into()),
                    "{code}"
                );
                assert_eq!(
                    SubReq::parse(Some(code.into())),
                    SubReq::Lang(code.into()),
                    "{code}"
                );
            }
            for code in ["xx", "zxx"] {
                assert_eq!(
                    AudioReq::parse(Some(code.into())),
                    AudioReq::Lang(code.into()),
                    "{code}"
                );
            }
        });
        assert!(logs.is_empty(), "a known code must not warn: {logs:?}");
    }

    #[test]
    fn subtitle_language_refuses_no_language_to_none() {
        // `xx` (TMDB's "No Language") / `zxx` name no language, and no subtitle track is tagged
        // with them. The probe's subtitle check has no no-language exemption, so taken as written
        // every probed release would fail it and be blacklisted for 30 days.
        let logs = captured_warnings(|| {
            for code in ["xx", "zxx", " ZXX ", "XX"] {
                assert_eq!(SubReq::parse(Some(code.into())), SubReq::None, "{code}");
            }
        });
        for code in ["xx", "zxx", "ZXX", "XX"] {
            assert!(
                logs.contains(&format!("Invalid SUBTITLE_LANGUAGE '{code}'")),
                "a no-language subtitle code must be refused with a warning: {logs:?}"
            );
        }
        assert!(
            logs.contains("falling back to 'none'"),
            "the warning names the fallback: {logs:?}"
        );
    }

    #[test]
    fn language_reqs_keep_an_unknown_three_letter_code_with_a_warning() {
        // A transposed 3-letter code (`egn`) is the commonest typo, but rare valid ISO 639-2 codes
        // (`haw`, Hawaiian) aren't in the probe's tables either, so it is kept and warned about.
        let logs = captured_warnings(|| {
            assert_eq!(
                AudioReq::parse(Some("EGN".into())),
                AudioReq::Lang("egn".into())
            );
            assert_eq!(
                SubReq::parse(Some("egn".into())),
                SubReq::Lang("egn".into())
            );
        });
        assert!(
            logs.contains("AUDIO_LANGUAGE 'EGN' is not a language code")
                && logs.contains("SUBTITLE_LANGUAGE 'egn' is not a language code"),
            "an unknown 3-letter code must warn, naming the variable: {logs:?}"
        );
        assert!(
            logs.contains("blacklisted"),
            "the warning says what a misspelt code does: {logs:?}"
        );
    }

    #[test]
    fn language_reqs_read_words_that_are_not_codes_as_the_default() {
        // `off` is the boolean knobs' word for "no", so SUBTITLE_LANGUAGE takes it as `none`,
        // silently. `any` / `all` are three letters but no ISO 639-2 code: taken as written they
        // would match no track, so they fall back to the default with a warning.
        let logs = captured_warnings(|| {
            assert_eq!(SubReq::parse(Some("off".into())), SubReq::None);
            assert_eq!(SubReq::parse(Some(" OFF ".into())), SubReq::None);
        });
        assert!(logs.is_empty(), "`off` is an alias of `none`: {logs:?}");
        let logs = captured_warnings(|| {
            for word in ["any", "ALL"] {
                assert_eq!(SubReq::parse(Some(word.into())), SubReq::None, "{word}");
            }
            for word in ["off", "any", "All"] {
                assert_eq!(
                    AudioReq::parse(Some(word.into())),
                    AudioReq::Original,
                    "{word}"
                );
            }
        });
        for warned in [
            "Invalid SUBTITLE_LANGUAGE 'any'",
            "Invalid SUBTITLE_LANGUAGE 'ALL'",
            "Invalid AUDIO_LANGUAGE 'off'",
            "Invalid AUDIO_LANGUAGE 'any'",
            "Invalid AUDIO_LANGUAGE 'All'",
        ] {
            assert!(logs.contains(warned), "{warned}: {logs:?}");
        }
    }

    #[test]
    fn language_reqs_reject_the_special_codes_no_track_carries() {
        // `und` (undetermined) and `mul` (multiple languages) are ISO 639-2 codes the probe knows,
        // but no parsed track carries them: both track parsers read an `und` track as untagged, and
        // a multi-audio release tags each track with its own language. Taken as written either
        // would fail every release whose tracks are all tagged, so, like `any`, they fall back to
        // the default with a warning that says why.
        let logs = captured_warnings(|| {
            for code in ["und", "MUL", " mul "] {
                assert_eq!(
                    AudioReq::parse(Some(code.into())),
                    AudioReq::Original,
                    "{code}"
                );
                assert_eq!(SubReq::parse(Some(code.into())), SubReq::None, "{code}");
            }
        });
        for warned in [
            "Invalid AUDIO_LANGUAGE 'und'",
            "Invalid AUDIO_LANGUAGE 'MUL'",
            "Invalid AUDIO_LANGUAGE 'mul'",
            "Invalid SUBTITLE_LANGUAGE 'und'",
            "Invalid SUBTITLE_LANGUAGE 'MUL'",
            "Invalid SUBTITLE_LANGUAGE 'mul'",
        ] {
            assert!(logs.contains(warned), "{warned}: {logs:?}");
        }
        assert!(
            logs.contains("no track") && logs.contains("falling back to 'original'"),
            "the warning says the code matches no track, and what is used instead: {logs:?}"
        );
    }

    #[test]
    fn language_reqs_keep_no_as_norwegian_with_a_warning() {
        // `no` is Norwegian's ISO 639-1 code, so it is kept, but it reads like "no requirement";
        // the warning names the keyword that skips the check and a spelling that keeps Norwegian.
        let logs = captured_warnings(|| {
            assert_eq!(SubReq::parse(Some("no".into())), SubReq::Lang("no".into()));
            assert_eq!(
                AudioReq::parse(Some("NO".into())),
                AudioReq::Lang("no".into())
            );
        });
        assert!(
            logs.contains("SUBTITLE_LANGUAGE 'no' is Norwegian")
                && logs.contains("AUDIO_LANGUAGE 'NO' is Norwegian"),
            "{logs:?}"
        );
        assert!(
            logs.contains("'none'") && logs.contains("'nor'"),
            "{logs:?}"
        );
        // The 3-letter spellings are plain Norwegian, with no warning.
        let logs = captured_warnings(|| {
            assert_eq!(
                SubReq::parse(Some("nor".into())),
                SubReq::Lang("nor".into())
            );
            assert_eq!(
                AudioReq::parse(Some("nob".into())),
                AudioReq::Lang("nob".into())
            );
        });
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[test]
    fn language_reqs_keep_na_as_nauruan_with_a_warning() {
        // `na` is Nauruan's ISO 639-1 code, so it is kept, but an operator may write it for "N/A";
        // taken silently, every release without a Nauruan track would be rejected and blacklisted.
        let logs = captured_warnings(|| {
            assert_eq!(SubReq::parse(Some("na".into())), SubReq::Lang("na".into()));
            assert_eq!(
                AudioReq::parse(Some("NA".into())),
                AudioReq::Lang("na".into())
            );
        });
        assert!(
            logs.contains("SUBTITLE_LANGUAGE 'na' is Nauruan")
                && logs.contains("AUDIO_LANGUAGE 'NA' is Nauruan"),
            "{logs:?}"
        );
        assert!(
            logs.contains("'none'") && logs.contains("'original'") && logs.contains("'nau'"),
            "{logs:?}"
        );
        // The 3-letter spelling is plain Nauruan, with no warning.
        let logs = captured_warnings(|| {
            assert_eq!(
                SubReq::parse(Some("nau".into())),
                SubReq::Lang("nau".into())
            );
            assert_eq!(
                AudioReq::parse(Some("nau".into())),
                AudioReq::Lang("nau".into())
            );
        });
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[test]
    fn language_reqs_reject_non_iso_values_to_the_default() {
        // A full language name or a locale is not a 2-/3-letter ISO code, so it never matches the
        // codes `probe` extracts. Accepting it verbatim would silently penalise every candidate
        // and quietly stop acquisition — instead we fall back to the default (Original / skip).
        assert_eq!(
            AudioReq::parse(Some("english".into())),
            AudioReq::Original,
            "a full language name falls back to Original, not Lang(\"english\")"
        );
        assert_eq!(AudioReq::parse(Some("en-US".into())), AudioReq::Original);
        assert_eq!(AudioReq::parse(Some("e".into())), AudioReq::Original);
        assert_eq!(
            SubReq::parse(Some("english".into())),
            SubReq::None,
            "a full language name falls back to skip, not Lang(\"english\")"
        );
        assert_eq!(SubReq::parse(Some("pt-br".into())), SubReq::None);
        // Valid codes still pass through unchanged.
        assert_eq!(
            AudioReq::parse(Some("fra".into())),
            AudioReq::Lang("fra".into())
        );
        assert_eq!(SubReq::parse(Some("de".into())), SubReq::Lang("de".into()));
    }

    #[test]
    fn parse_bool_accepts_all_synonyms_and_falls_back() {
        // The single crate-wide bool parser backs DEDUP_REMOVE_DUPLICATES and ALLOW_RESOLUTION_DOWNGRADE,
        // documented to accept true/1/yes/on (and false/0/no/off), case-insensitively.
        for t in ["true", "1", "yes", "on", "ON", "Yes"] {
            assert!(
                AcquisitionConfig::parse_bool(Some(t.into()), "X", false),
                "{t} should parse true"
            );
        }
        for f in ["false", "0", "no", "off", "OFF"] {
            assert!(
                !AcquisitionConfig::parse_bool(Some(f.into()), "X", true),
                "{f} should parse false"
            );
        }
        // An unrecognised value (or absence) returns the supplied default, both polarities.
        assert!(AcquisitionConfig::parse_bool(
            Some("garbage".into()),
            "X",
            true
        ));
        assert!(!AcquisitionConfig::parse_bool(
            Some("garbage".into()),
            "X",
            false
        ));
        assert!(AcquisitionConfig::parse_bool(None, "X", true));
        assert!(!AcquisitionConfig::parse_bool(None, "X", false));
        assert!(AcquisitionConfig::parse_bool(Some("  ".into()), "X", true));
    }

    /// Everything `warn!`ed (or worse) while `f` runs, on this thread.
    fn captured_warnings(f: impl FnOnce()) -> String {
        crate::test_log::capture(tracing::Level::WARN, f)
    }

    #[test]
    fn parse_bool_warns_on_an_unrecognised_value_but_not_on_blank_or_absent() {
        // A typo like `ALLOW_RESOLUTION_DOWNGRADE=ture` must be visible (as every numeric knob's is),
        // not silently read as the default while the operator believes the flag is on.
        let logs = captured_warnings(|| {
            assert!(!AcquisitionConfig::parse_bool(
                Some("ture".into()),
                "ALLOW_RESOLUTION_DOWNGRADE",
                false
            ));
        });
        assert!(
            logs.contains("Invalid ALLOW_RESOLUTION_DOWNGRADE value 'ture', falling back to false"),
            "an unrecognised value must warn, naming the variable: {logs:?}"
        );
        // Absent or blank (compose passes `${VAR:-}` empties) stays silent, as does a valid value.
        let logs = captured_warnings(|| {
            AcquisitionConfig::parse_bool(None, "PREFER_HDR", false);
            AcquisitionConfig::parse_bool(Some("  ".into()), "PREFER_HDR", false);
            AcquisitionConfig::parse_bool(Some("On".into()), "PREFER_HDR", false);
        });
        assert!(
            logs.is_empty(),
            "absent/blank/valid must not warn: {logs:?}"
        );
    }

    #[test]
    fn retired_settings_are_reported_only_when_set_to_something() {
        let env = |name: &str| match name {
            "TRAKT_CLIENT_ID" => Some("abc".to_string()),
            "REMOVE_FINISHED_SHOWS" => Some("  ".to_string()),
            _ => None,
        };
        assert_eq!(retired_settings_in_use(env), vec!["TRAKT_CLIENT_ID"]);
    }

    #[test]
    fn retired_settings_are_reported_in_declared_order() {
        let env = |name: &str| match name {
            "REMOVE_FINISHED_SHOWS" => Some("true".to_string()),
            "TRAKT_CATCHUP_LOOKBACK" => Some("6mo".to_string()),
            _ => None,
        };
        assert_eq!(
            retired_settings_in_use(env),
            vec!["TRAKT_CATCHUP_LOOKBACK", "REMOVE_FINISHED_SHOWS"]
        );
    }

    /// The start-up warning names the retired settings still set, and when `REMOVE_FINISHED_SHOWS`
    /// is among them it says what replaced that safety switch. With none set it says nothing.
    #[test]
    fn the_retired_settings_warning_says_what_replaced_remove_finished_shows() {
        const REPLACED: &str = "A finished title now comes off its user's list and leaves the \
                                library after REMOVAL_DELAY_SECS; mark it Keep forever in the web \
                                UI to keep it.";
        let warned = |set: &'static [&'static str]| {
            captured_warnings(|| {
                warn_retired_settings(|name| set.contains(&name).then(|| "x".to_string()))
            })
        };
        let logs = warned(&["TRAKT_CLIENT_ID", "REMOVE_FINISHED_SHOWS"]);
        assert!(
            logs.contains(
                "Ignoring retired settings that are still set: TRAKT_CLIENT_ID, REMOVE_FINISHED_SHOWS."
            ),
            "{logs}"
        );
        assert!(logs.contains(REPLACED), "{logs}");
        assert_eq!(logs.matches("WARN").count(), 1, "one warning: {logs}");
        let logs = warned(&["TRAKT_CLIENT_ID"]);
        assert!(logs.contains("TRAKT_CLIENT_ID"), "{logs}");
        assert!(!logs.contains("REMOVAL_DELAY_SECS"), "{logs}");
        assert!(warned(&[]).is_empty());
    }

    #[test]
    fn compose_carries_no_retired_setting() {
        let compose = include_str!("../compose.yml");
        for name in RETIRED_SETTINGS {
            assert!(!compose.contains(name), "{name}");
        }
    }

    #[test]
    fn a_bad_allowed_host_warns_under_the_ui_setting_name() {
        let logs = captured_warnings(|| {
            assert_eq!(
                parse_allowed_hosts(Some("https://a.example, ok.example".into())),
                vec!["ok.example".to_string()]
            );
        });
        assert!(
            logs.contains("UI_ALLOWED_HOSTS entry 'https://a.example'"),
            "{logs:?}"
        );
        assert!(!logs.contains("TRAKT"), "{logs:?}");
    }

    #[test]
    fn allowed_hosts_accept_and_drop_a_port() {
        assert_eq!(
            parse_allowed_hosts(Some("media.example:8080, Other.Example.:443".into())),
            vec!["media.example".to_string(), "other.example".to_string()]
        );
    }

    #[test]
    fn parse_allowed_hosts_drops_entries_that_are_not_bare_hostnames() {
        // A URL, a path or a space can never equal a Host header's hostname, so such an
        // entry is warned about and dropped rather than silently never matching.
        assert_eq!(
            parse_allowed_hosts(Some(
                "https://a.example, c example, d.example/x, ok.example".into()
            )),
            vec!["ok.example".to_string()]
        );
        assert!(parse_allowed_hosts(None).is_empty());
        assert!(parse_allowed_hosts(Some("  ".into())).is_empty());
    }

    #[test]
    fn upgrade_config_defaults_to_daily_and_clamps() {
        // Absent → daily default, all sub-defaults applied.
        let u = UpgradeConfig::from_parts(None, None, None);
        assert_eq!(u.interval_secs, 86_400);
        assert_eq!(
            u.budget_per_tick, None,
            "no budget by default: every pass covers the library"
        );
        assert_eq!(u.idle_secs, 300);
        assert!(u.enabled(), "default (daily) is enabled");

        // interval=0 disables the job.
        let off = UpgradeConfig::from_parts(Some("0".into()), None, None);
        assert_eq!(off.interval_secs, 0);
        assert!(!off.enabled());

        // Below-min interval (but non-zero) clamps up to 600; sub-knobs clamp to their mins.
        let clamped =
            UpgradeConfig::from_parts(Some("60".into()), Some("0".into()), Some("5".into()));
        assert_eq!(clamped.interval_secs, 600);
        assert_eq!(clamped.budget_per_tick, Some(1));
        assert_eq!(clamped.idle_secs, 30);

        // Invalid → defaults.
        let bad = UpgradeConfig::from_parts(Some("x".into()), Some("y".into()), Some("z".into()));
        assert_eq!(bad.interval_secs, 86_400);
        assert_eq!(bad.budget_per_tick, None);
        assert_eq!(bad.idle_secs, 300);

        // An explicit budget caps each pass; blank is unset.
        let capped = UpgradeConfig::from_parts(None, Some(" 400 ".into()), None);
        assert_eq!(capped.budget_per_tick, Some(400));
        let blank = UpgradeConfig::from_parts(None, Some("  ".into()), None);
        assert_eq!(blank.budget_per_tick, None);
    }

    #[test]
    fn upgrade_interval_reads_the_boolean_off_words_as_disabled() {
        // UPGRADE_INTERVAL_SECS is the only switch that stops the upgrade engine's swaps and prunes,
        // so `off`/`false`/`no` (what the boolean switches beside it take) must turn it off, not
        // fall back to the daily default with the engine still on.
        let logs = captured_warnings(|| {
            for off in ["off", " FALSE ", "No", "0", " 0 "] {
                let u = UpgradeConfig::from_parts(Some(off.into()), None, None);
                assert_eq!(u.interval_secs, 0, "{off:?}");
                assert!(!u.enabled(), "{off:?}");
            }
        });
        assert!(logs.is_empty(), "an off-word is not a typo: {logs:?}");

        // Any other non-number still keeps the daily default, and the warning says the engine is
        // on and how to turn it off.
        let logs = captured_warnings(|| {
            let u = UpgradeConfig::from_parts(Some("disable".into()), None, None);
            assert_eq!(u.interval_secs, 86_400);
            assert!(u.enabled());
        });
        assert!(
            logs.contains("Invalid UPGRADE_INTERVAL_SECS value 'disable'")
                && logs.contains("the upgrade engine is ON")
                && logs.contains("off"),
            "{logs:?}"
        );
        // Only the start that seeds the settings record logs it, and that start stores the
        // default, so the warning sends the reader to where the setting is changed from then on
        // (finding 4 of Task 11's review), not back to the variable.
        assert!(
            logs.contains("setup's settings step")
                && logs.contains("Settings page")
                && !logs.contains("set 0 or off"),
            "{logs:?}"
        );
    }

    #[test]
    fn acquisition_dead_timeout_defaults_to_600() {
        let a = AcquisitionConfig::from_parts(None, None, None, None, None, None, None);
        assert_eq!(a.acquire_dead_timeout_secs, 600);
    }

    #[test]
    fn config_from_parts_has_upgrade_default() {
        let c = parts(Some("rd"), None, Some("tmdb"), None, None, None).unwrap();
        assert_eq!(c.upgrade.interval_secs, 86_400);
    }

    #[test]
    fn config_from_parts_has_cdn_first_read_default() {
        let c = parts(Some("rd"), None, Some("tmdb"), None, None, None).unwrap();
        assert_eq!(c.cdn_first_read_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn cdn_first_read_parses_clamps_and_defaults() {
        let mb = |n: u64| n * 1024 * 1024;
        // Unset / blank / non-numeric → 8 MB default.
        assert_eq!(parse_cdn_first_read_bytes(None), mb(8));
        assert_eq!(parse_cdn_first_read_bytes(Some("   ".into())), mb(8));
        assert_eq!(parse_cdn_first_read_bytes(Some("garbage".into())), mb(8));
        // Valid value, with surrounding whitespace, in bytes.
        assert_eq!(parse_cdn_first_read_bytes(Some(" 12 ".into())), mb(12));
        // Clamped to [2, 16] MB.
        assert_eq!(parse_cdn_first_read_bytes(Some("0".into())), mb(2));
        assert_eq!(parse_cdn_first_read_bytes(Some("1".into())), mb(2));
        assert_eq!(parse_cdn_first_read_bytes(Some("999".into())), mb(16));
    }

    /// `EPISODE_FILE_NAMES` picks how the VFS names episode files: canonical by default (unset or
    /// blank), `original` keeps the torrents' names, and anything else falls back to canonical with
    /// a warning.
    #[test]
    fn episode_file_names_parses_and_defaults_to_canonical() {
        use crate::vfs::EpisodeNames;
        let c = parts(Some("rd"), None, Some("tmdb"), None, None, None).unwrap();
        assert_eq!(c.episode_file_names, EpisodeNames::Canonical);
        assert_eq!(parse_episode_file_names(None), EpisodeNames::Canonical);
        assert_eq!(
            parse_episode_file_names(Some("  ".into())),
            EpisodeNames::Canonical
        );
        assert_eq!(
            parse_episode_file_names(Some("canonical".into())),
            EpisodeNames::Canonical
        );
        assert_eq!(
            parse_episode_file_names(Some(" Original ".into())),
            EpisodeNames::Original
        );
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            assert_eq!(
                parse_episode_file_names(Some("scene".into())),
                EpisodeNames::Canonical
            );
        });
        assert!(logs.contains("EPISODE_FILE_NAMES"), "{logs}");
    }

    // The `dotenv_failure` tests build dotenvy's results without touching the process environment.
    // Never call `load_dotenv` from a unit test: it searches from the working directory up, so it
    // would load the developer's own `.env`, live tokens included.

    #[test]
    fn dotenv_failure_ignores_a_loaded_or_missing_file() {
        assert_eq!(dotenv_failure(&Ok(std::path::PathBuf::from(".env"))), None);
        // No .env at all (a container, or a native run configured by exported variables).
        let missing = dotenvy::Error::Io(std::io::ErrorKind::NotFound.into());
        assert_eq!(dotenv_failure(&Err(missing)), None);
    }

    #[test]
    fn dotenv_failure_reports_a_malformed_line_without_echoing_it() {
        // dotenvy stops at the first line it can't parse (an unquoted value with a space), so every
        // later setting would silently fall back to its default. Built through `from_read_iter`, which
        // parses without touching the process environment.
        let err = dotenvy::from_read_iter("RD_API_TOKEN=SECRET token".as_bytes())
            .next()
            .expect("one line")
            .expect_err("an unquoted space is a parse error");
        let msg = dotenv_failure(&Err(err)).expect("a malformed .env must be reported");
        assert!(msg.contains("quote"), "{msg}");
        // The offending text can be a token, so it is never repeated.
        assert!(!msg.contains("SECRET"), "{msg}");
    }

    #[test]
    fn dotenv_failure_reports_an_unreadable_file() {
        let denied = dotenvy::Error::Io(std::io::ErrorKind::PermissionDenied.into());
        let msg = dotenv_failure(&Err(denied)).expect("an unreadable .env must be reported");
        assert!(msg.contains(".env"), "{msg}");
    }

    /// A live test binary that loaded `.env` itself and discarded the error (`dotenvy::dotenv().ok()`)
    /// would, on a line dotenvy can't parse, read every setting after it as unset: a provider token
    /// there makes each live test skip and report `ok`, so the pre-commit gate passes having tested
    /// nothing, on a file the service refuses to start with. So they load it only through
    /// `tests/common`'s `load_env`, which panics on that error (`load_dotenv`). The library's own
    /// live tests (`#[ignore]`, e.g. identification's TMDB regressions) call `load_dotenv` directly,
    /// so their panic names the bad `.env` rather than a missing key.
    #[test]
    fn live_tests_load_env_only_through_load_dotenv() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let src_offenders: Vec<String> = std::fs::read_dir(&src)
            .expect("read src/")
            .map(|entry| entry.expect("src/ entry").path())
            // This file owns `load_dotenv`, the one place `.env` is loaded.
            .filter(|p| p.extension().is_some_and(|e| e == "rs") && !p.ends_with("config.rs"))
            .filter(|p| {
                std::fs::read_to_string(p)
                    .expect("read a library source")
                    .contains("dotenvy::dotenv")
            })
            .map(|p| p.display().to_string())
            .collect();
        assert!(
            src_offenders.is_empty(),
            "these load .env themselves; call `crate::config::load_dotenv()` instead: \
             {src_offenders:?}"
        );
        let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let mut files = vec![tests.join("common").join("mod.rs")];
        for entry in std::fs::read_dir(&tests).expect("read tests/") {
            let path = entry.expect("tests/ entry").path();
            if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
        assert!(
            files.len() > 5,
            "the scan should find the test binaries: {files:?}"
        );
        let offenders: Vec<String> = files
            .iter()
            .filter(|p| {
                std::fs::read_to_string(p)
                    .expect("read a test source")
                    .contains("dotenvy::dotenv")
            })
            .map(|p| p.display().to_string())
            .collect();
        assert!(
            offenders.is_empty(),
            "these load .env themselves; call `common::load_env()` (or `common::token`) instead: \
             {offenders:?}"
        );
        let common = std::fs::read_to_string(&files[0]).expect("read tests/common/mod.rs");
        assert!(
            common.contains("config::load_dotenv"),
            "tests/common must load .env through config::load_dotenv"
        );
    }

    /// `RESET_PASSWORD_USER` and `RESET_PASSWORD` do something only together and non-blank; one
    /// without the other warns, naming the one missing. The password reaches no log line and is
    /// redacted in the `Debug` of `EnvOnly`, which holds the reset, and of the reset `main` takes
    /// out of it.
    #[test]
    fn a_password_reset_needs_both_settings_and_never_shows_the_password() {
        const PW: &str = "n3w-secret-pass";
        let parse = |user: Option<&str>, password: Option<&str>| {
            let mut out = None;
            let logs = crate::test_log::capture(tracing::Level::WARN, || {
                out = parse_password_reset(user.map(str::to_string), password.map(str::to_string));
            });
            assert!(!logs.contains(PW), "{logs}");
            (out, logs)
        };
        let (out, logs) = parse(Some("Sam"), None);
        assert!(out.is_none());
        assert!(logs.contains("RESET_PASSWORD is not set"), "{logs}");
        let (out, logs) = parse(Some("Sam"), Some("   "));
        assert!(out.is_none());
        assert!(logs.contains("RESET_PASSWORD is not set"), "{logs}");
        let (out, logs) = parse(None, Some(PW));
        assert!(out.is_none());
        assert!(logs.contains("RESET_PASSWORD_USER is not set"), "{logs}");
        let (out, logs) = parse(Some(" "), Some(PW));
        assert!(out.is_none());
        assert!(logs.contains("RESET_PASSWORD_USER is not set"), "{logs}");
        let (out, logs) = parse(None, None);
        assert!(out.is_none());
        assert!(logs.is_empty(), "{logs}");

        let (out, logs) = parse(Some(" Sam "), Some(PW));
        assert!(logs.is_empty(), "{logs}");
        let reset = out.expect("both set");
        assert_eq!((reset.user.as_str(), reset.password.as_str()), ("Sam", PW));
        let env = EnvOnly::from_parts(None, None, None, Some(" Sam ".into()), Some(PW.into()));
        let shown = format!("{env:?}");
        assert!(!shown.contains(PW), "{shown}");
        assert!(
            shown.contains("Sam") && shown.contains("<redacted>"),
            "{shown}"
        );
        let (taken, _) = env.take_password_reset();
        let shown = format!("{taken:?}");
        assert!(!shown.contains(PW), "{shown}");
        assert!(
            shown.contains("Sam") && shown.contains("<redacted>"),
            "{shown}"
        );
    }

    /// `main` takes the password reset out of the environment-only values before anything else
    /// keeps them, and the values it keeps hold none, whatever they are later used for.
    #[test]
    fn taking_the_password_reset_leaves_none_behind() {
        const PW: &str = "n3w-SECRET-pass";
        let s = |v: &str| Some(v.to_string());
        let env = EnvOnly::from_parts(s("/data/x.db"), s("9000"), s("tv"), s("Sam"), s(PW));
        let (reset, kept) = env.take_password_reset();
        let reset = reset.expect("both reset values are set");
        assert_eq!((reset.user.as_str(), reset.password.as_str()), ("Sam", PW));
        assert!(kept.password_reset.is_none());
        assert_eq!(
            (
                kept.db_path.as_str(),
                kept.port,
                kept.ui_allowed_hosts.clone()
            ),
            ("/data/x.db", 9000, vec!["tv".to_string()]),
            "the other values are kept as they were"
        );
        let shown = format!("{kept:?}");
        assert!(!shown.contains(PW) && !shown.contains("Sam"), "{shown}");
        let (none, _) = EnvOnly::from_parts(None, None, None, None, None).take_password_reset();
        assert!(none.is_none());
    }

    /// In the container the app reads no `.env` (its working directory is `/data`), so compose.yml's
    /// `environment:` list is the only way a setting reaches it. Every variable the service reads
    /// must be there: a pass-through (`- NAME=${NAME:-}`; empty means the documented default) or,
    /// for the stack's fixed paths, a literal. A knob left out (or commented out) is silently
    /// ignored when set in `.env`, as `UPGRADE_INTERVAL_SECS=0` once was. PORT is the exception: it
    /// sets only the published host port and must not reach the container. The settings record's
    /// seed, in settings.rs, reads each moved setting by name through its `lookup` closure, and the
    /// scan must find every name in `settings::MOVED` read there, in the code before its tests.
    #[test]
    fn compose_passes_every_setting_through_to_the_container() {
        let compose = include_str!("../compose.yml");
        let service = compose
            .split("\n  rclone:")
            .next()
            .expect("compose.yml lists the debridmoviemapper service first");
        // The seed's reads only: a `lookup` in settings.rs's tests or comments below them must not
        // count as the seed reading a moved setting.
        const TESTS: &str = "\n#[cfg(test)]\nmod tests {";
        let settings = include_str!("settings.rs");
        assert!(settings.contains(TESTS), "settings.rs keeps its tests last");
        let seed = settings.split(TESTS).next().unwrap_or_default();
        let sources = [
            include_str!("config.rs"),
            include_str!("main.rs"),
            include_str!("jellyfin_client.rs"),
            seed,
        ];
        let reads =
            regex::Regex::new(r#"(?:env::var|flag|lookup)\("([A-Z][A-Z0-9_]*)"\)"#).unwrap();
        let mut names: Vec<&str> = sources
            .iter()
            .flat_map(|src| reads.captures_iter(src).map(|c| c.get(1).unwrap().as_str()))
            .collect();
        names.sort_unstable();
        names.dedup();
        assert!(
            [
                "UPGRADE_INTERVAL_SECS",
                "DEDUP_REMOVE_DUPLICATES",
                "RUST_LOG",
                "JELLYFIN_URL",
                "RESET_PASSWORD_USER",
                "RESET_PASSWORD"
            ]
            .iter()
            .all(|n| names.contains(n)),
            "the scan should find the settings the service reads: {names:?}"
        );
        let unread: Vec<&str> = crate::settings::MOVED
            .into_iter()
            .filter(|n| !names.contains(n))
            .collect();
        assert!(
            unread.is_empty(),
            "the seed should read every moved setting by name: {unread:?}"
        );

        let entries: Vec<&str> = service
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("- "))
            .collect();
        let listed = |name: &str| entries.iter().any(|l| l.starts_with(&format!("- {name}=")));
        let passed_through = |name: &str| {
            entries
                .iter()
                .any(|l| l.starts_with(&format!("- {name}=${{{name}:")))
        };
        const FIXED: [&str; 3] = ["DB_PATH", "JELLYFIN_URL", "JELLYFIN_RCLONE_MOUNT_PATH"];
        let mut missing = Vec::new();
        for name in names {
            match name {
                "PORT" => assert!(
                    !listed("PORT"),
                    "PORT must not reach the container: it listens on 8080 for rclone and the \
                     healthcheck, and PORT sets only the published host port"
                ),
                n if FIXED.contains(&n) => {
                    if !listed(n) {
                        missing.push(n);
                    }
                }
                n => {
                    if !passed_through(n) {
                        missing.push(n);
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "compose.yml doesn't pass these settings through to the container, so a value set in \
             .env is ignored; add `- NAME=${{NAME:-}}` for each: {missing:?}"
        );
    }

    /// A configuration `set` on a handle is what the next `get` returns, on every clone of the
    /// handle, while a snapshot taken before keeps the old values. Each `set` wakes every receiver
    /// from `changed`, a clone's included, and a receiver taken after a `set` waits for the next.
    #[tokio::test]
    async fn set_is_seen_by_the_next_get_and_wakes_changed() {
        let config = |scan: &str| {
            Config::from_parts(
                None,
                Some("tb".into()),
                Some("k".into()),
                Some(scan.into()),
                None,
                None,
            )
            .unwrap()
        };
        let handle = ConfigHandle::new(config("60"));
        let other = handle.clone();
        let mut woken = handle.changed();
        let mut woken_on_clone = other.changed();
        let before = handle.get();
        assert_eq!(before.scan_interval_secs, 60);
        assert!(!woken.has_changed().unwrap(), "nothing set yet");

        other.set(config("120"));

        assert_eq!(handle.get().scan_interval_secs, 120);
        assert_eq!(other.get().scan_interval_secs, 120);
        assert_eq!(before.scan_interval_secs, 60, "a snapshot keeps its values");
        tokio::time::timeout(std::time::Duration::from_secs(5), woken.changed())
            .await
            .expect("set wakes a receiver")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), woken_on_clone.changed())
            .await
            .expect("set wakes a receiver taken from a clone")
            .unwrap();

        let late = handle.changed();
        assert!(!late.has_changed().unwrap(), "a set before it was taken");
        handle.set(config("30"));
        assert!(late.has_changed().unwrap());
        assert_eq!(handle.get().scan_interval_secs, 30);
    }
}
