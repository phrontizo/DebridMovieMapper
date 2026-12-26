//! The settings record: every setting but the six that stay in the environment ([`EnvOnly`]),
//! kept as one JSON value in the `ui_settings` table under [`SETTINGS_KEY`].
//!
//! A database with no record gets one at start-up from the environment and the defaults
//! ([`load_or_seed`], [`Settings::seed`]); that is the only time the environment is read for a
//! setting in [`MOVED`]. From then on the record is the only source, and [`Settings::to_config`]
//! builds the running [`Config`] from it. The record keeps each value in the form its environment
//! variable takes (text, number or boolean), every field has a default, and a record that cannot be
//! read stops the start rather than being seeded over.

use crate::config::{
    bool_word, episode_names_word, lang_code, parse_cdn_first_read_bytes, parse_cdn_first_read_mb,
    parse_episode_file_names, parse_scan_interval, AcquisitionConfig, AudioReq, Config, EnvOnly,
    JellyfinConfig, Limits, MaxResolution, NotALanguage, SubReq, UpgradeConfig, WatchlistConfig,
    ACQUIRE_DEAD_TIMEOUT_SECS, AUDIO_ORIGINAL, AUDIO_ORIGINAL_MEANS, CDN_FIRST_READ_MB,
    EPISODE_CHECK_INTERVAL_SECS, EPISODE_FILE_NAMES_WORDS, FETCH_BUDGET_PER_RUN,
    JELLYFIN_SYNC_INTERVAL_SECS, MAX_ACQUIRE_ATTEMPTS, REMOVAL_DELAY_SECS, SCAN_INTERVAL_SECS,
    SCRAPER_MIN_INTERVAL_MS, STALL_TIMEOUT_SECS, SUBTITLE_NONE_MEANS, SUBTITLE_NONE_WORDS,
    UPGRADE_BUDGET_PER_TICK, UPGRADE_IDLE_SECS, UPGRADE_INTERVAL_SECS, UPGRADE_OFF_WORDS,
    WATCHLIST_SYNC_INTERVAL_SECS,
};
use crate::error::AppError;
use crate::points::{Points, KIND_FIELDS, KIND_LIMITS, STEP_LIMITS};
use crate::provider::{choose_provider, ProviderKind};
use crate::store::Store;
use crate::vfs::EpisodeNames;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::ops::RangeInclusive;
use tracing::{info, warn};

/// The `ui_settings` key the record is kept under.
pub const SETTINGS_KEY: &str = "settings";

/// The `ui_settings` key whose row records that the stored stall timeout has had its one raise to
/// 24 hours ([`load_or_seed`]), so that a value chosen afterwards stays. Its value says what
/// happened: `seeded`, `raised` or `kept`.
const STALL_TIMEOUT_RAISED_KEY: &str = "stall_timeout_raised";

/// The `ui_settings` row that says this database has had a start of a build that counts the size of
/// the image before the resolution of a name ([`hold_for_the_image_once`]).
const IMAGE_COUNTS_KEY: &str = "image_counts_before_the_name";

/// The `ui_settings` key of a second copy of the record's points, written with every save of the
/// record. A build that does not know the points drops them when it writes the record, and
/// [`load_or_seed`] then takes them from here.
pub(crate) const POINTS_KEPT_KEY: &str = "points_kept";

/// The `ui_settings` key of a third copy of them. A build that knows the points and not those of the
/// sound and the channels writes both the record and [`POINTS_KEPT_KEY`] without the two rows, so
/// [`load_or_seed`] takes the two from here (rule 43 of the points design).
pub(crate) const SOUND_POINTS_KEPT_KEY: &str = "points_kept_with_the_sound";

/// The environment variables whose values the record holds, in the order of the record's groups.
/// The environment is read for them only when the database has no record.
pub const MOVED: [&str; 29] = [
    "RD_API_TOKEN",
    "TORBOX_API_KEY",
    "SCRAPER_ADDON_URL",
    "SCRAPER_PROXY_URL",
    "SCRAPER_MIN_INTERVAL_MS",
    "TMDB_API_KEY",
    "JELLYFIN_URL",
    "JELLYFIN_API_KEY",
    "JELLYFIN_RCLONE_MOUNT_PATH",
    "MAX_RESOLUTION",
    "AUDIO_LANGUAGE",
    "SUBTITLE_LANGUAGE",
    "PREFER_HEVC",
    "PREFER_HDR",
    "REMOVAL_DELAY_SECS",
    "FETCH_BUDGET_PER_RUN",
    "EPISODE_FILE_NAMES",
    "UPGRADE_INTERVAL_SECS",
    "UPGRADE_BUDGET_PER_TICK",
    "UPGRADE_IDLE_SECS",
    "DEDUP_REMOVE_DUPLICATES",
    "SCAN_INTERVAL_SECS",
    "WATCHLIST_SYNC_INTERVAL_SECS",
    "EPISODE_CHECK_INTERVAL_SECS",
    "JELLYFIN_SYNC_INTERVAL_SECS",
    "STALL_TIMEOUT_SECS",
    "MAX_ACQUIRE_ATTEMPTS",
    "ACQUIRE_DEAD_TIMEOUT_SECS",
    "CDN_FIRST_READ_MB",
];

/// The whole record. A group missing from a stored record reads as its default, and so does a
/// field missing from a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub debrid: DebridSettings,
    pub tmdb: TmdbSettings,
    pub jellyfin: JellyfinSettings,
    pub quality: QualitySettings,
    pub library: LibrarySettings,
    pub upgrades: UpgradeSettings,
    pub advanced: AdvancedSettings,
    pub identity: Identity,
    /// `None` only in a record an older build wrote, or one whose points are no JSON object, until
    /// [`load_or_seed`] fills it. The record goes on holding the switches `prefer_hevc` and
    /// `prefer_hdr` and the highest resolution `max_resolution` as these points stand for them, for
    /// a build that goes back. This build reads the two switches only where there are no points, and
    /// the highest resolution only at start-up ([`fill_points`]).
    #[serde(default, deserialize_with = "points_if_readable")]
    pub points: Option<Points>,
}

/// The points of a stored record: `None` where the field is no JSON object, so that it never stops
/// a start for which the rest of the record reads.
fn points_if_readable<'de, D: Deserializer<'de>>(stored: D) -> Result<Option<Points>, D::Error> {
    let stored = serde_json::Value::deserialize(stored)?;
    Ok(serde_json::from_value(stored).ok())
}

/// The debrid provider and the release search. `provider` is `"realdebrid"` or `"torbox"`, and
/// `token` is that provider's token (`RD_API_TOKEN` or `TORBOX_API_KEY`). Its `Debug` prints the
/// token and both addresses as `<redacted>`: the addon address can hold the token, and the proxy
/// address a password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DebridSettings {
    pub provider: Option<String>,
    pub token: Option<String>,
    pub scraper_addon_url: Option<String>,
    pub scraper_proxy_url: Option<String>,
    pub scraper_min_interval_ms: u64,
}

/// `TMDB_API_KEY`. Its `Debug` prints the key as `<redacted>`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TmdbSettings {
    pub api_key: Option<String>,
}

/// `JELLYFIN_URL`, `JELLYFIN_API_KEY` and `JELLYFIN_RCLONE_MOUNT_PATH`. Jellyfin is on only while
/// all three are set. Its `Debug` prints the key as `<redacted>`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JellyfinSettings {
    pub url: Option<String>,
    pub api_key: Option<String>,
    pub rclone_mount_path: Option<String>,
}

/// `MAX_RESOLUTION` (`720p`, `1080p` or `2160p`), `AUDIO_LANGUAGE` (`original` or a language
/// code), `SUBTITLE_LANGUAGE` (`none` or a language code), `PREFER_HEVC` and `PREFER_HDR`. The
/// first and the last two are kept for a build without the points ([`Settings::points`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualitySettings {
    pub max_resolution: String,
    pub audio_language: String,
    pub subtitle_language: String,
    pub prefer_hevc: bool,
    pub prefer_hdr: bool,
}

/// `REMOVAL_DELAY_SECS`, `FETCH_BUDGET_PER_RUN` and `EPISODE_FILE_NAMES` (`canonical` or
/// `original`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibrarySettings {
    pub removal_delay_secs: u64,
    pub fetch_budget_per_run: u64,
    pub episode_file_names: String,
}

/// The upgrade engine and the removal of duplicates. `upgrade_interval_secs` 0 turns the engine
/// off, and `upgrade_budget_per_tick` `None` is no cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpgradeSettings {
    pub upgrade_interval_secs: u64,
    pub upgrade_budget_per_tick: Option<u32>,
    pub upgrade_idle_secs: u64,
    pub dedup_remove_duplicates: bool,
}

/// The intervals, the acquisition timeouts and attempts, and the first read's size in MB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedSettings {
    pub scan_interval_secs: u64,
    pub watchlist_sync_interval_secs: u64,
    pub episode_check_interval_secs: u64,
    pub jellyfin_sync_interval_secs: u64,
    pub stall_timeout_secs: u64,
    pub acquire_dead_timeout_secs: u64,
    pub max_acquire_attempts: u32,
    pub cdn_first_read_mb: u64,
}

/// The debrid account the token belongs to and the Jellyfin server the record's Jellyfin values
/// name: each the id the provider or the server gives it (`DebridProvider::account_id`,
/// `JellyfinClient::server_id`), as text. The environment holds neither, so a seeded record has
/// none, and the scan tick fills in one that is missing once its connection answers
/// (`AppState::record_identity`). An id names a person's account or a household's server, so it
/// is never logged or shown: its `Debug` says only whether each is set.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Identity {
    pub debrid_account: Option<String>,
    pub jellyfin_server: Option<String>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("debrid_account", &redacted(&self.debrid_account))
            .field("jellyfin_server", &redacted(&self.jellyfin_server))
            .finish()
    }
}

/// What the library holds against a new token's account, for [`debrid_change`]
/// (`Connections::library_in` works it out by listing that account).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryIn {
    /// The library holds no copy.
    Empty,
    /// The library holds copies, and the new token's account holds more than half of them.
    HeldByNewAccount,
    /// The library holds copies, and the new token's account holds half of them or fewer.
    NotHeldByNewAccount,
}

/// What a save of a new debrid provider and token is: the same account, saved as any other value,
/// or a move to another account, which the admin confirms first (rule 14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebridChange {
    Same,
    Move,
}

/// What a save of a Jellyfin connection is: the same server, saved as any other value, or a move
/// to another server, which the admin confirms first (rule 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JellyfinChange {
    Same,
    Move,
}

/// What the Settings page shows when rule 17 refuses a Jellyfin change.
pub const JELLYFIN_CHANGE_REFUSED: &str = "An admin has no password here and signs in through \
     Jellyfin, so Jellyfin cannot be cleared or moved to another server. Give every admin a \
     password on the users page first.";

/// Rule 14: whether a token of `new_provider` for the account `new_account` (its
/// `DebridProvider::account_id`) is the account the record holds, the record's debrid values
/// being `old` and its identity `stored`.
///
/// While the library is `Empty` it is `Same`, since there is nothing to move. Otherwise, when
/// `old` names the other provider it is a `Move`: the other provider is always another account.
/// When `old` names the new provider, or none (a database whose first start found no token, or a
/// provider name this build does not know, which reads as none), the stored account decides: the
/// same id is `Same` and another a `Move`. With none stored (a record written before the identity
/// was kept, or one whose provider has never answered) `library` decides, `HeldByNewAccount` being
/// `Same`. Whatever this answers, the caller records `new_account` as the identity once the change
/// is saved.
pub fn debrid_change(
    stored: &Identity,
    old: &DebridSettings,
    new_provider: ProviderKind,
    new_account: &str,
    library: LibraryIn,
) -> DebridChange {
    if library == LibraryIn::Empty {
        return DebridChange::Same;
    }
    let other_provider = old
        .provider
        .as_deref()
        .and_then(provider_kind)
        .is_some_and(|kind| kind != new_provider);
    if other_provider {
        return DebridChange::Move;
    }
    let same = match stored.debrid_account.as_deref() {
        Some(account) => account == new_account,
        None => library == LibraryIn::HeldByNewAccount,
    };
    if same {
        DebridChange::Same
    } else {
        DebridChange::Move
    }
}

/// Whether [`debrid_change`] reads the new token's listing for a token of `new_provider`, the
/// record's identity being `stored` and its debrid values `old`: with no account stored, when `old`
/// names `new_provider` or none (a name this build does not know reads as none). Only then does the
/// caller list the new token's account (`Connections::library_in`); otherwise `Store::has_torrents`
/// tells an empty library from one that holds a copy, and `debrid_change` reads no more of it.
pub fn listing_decides(
    stored: &Identity,
    old: &DebridSettings,
    new_provider: ProviderKind,
) -> bool {
    stored.debrid_account.is_none()
        && old
            .provider
            .as_deref()
            .and_then(provider_kind)
            .is_none_or(|kind| kind == new_provider)
}

/// Rules 16 and 17: whether a Jellyfin connection to the server `new_server` (its
/// `JellyfinClient::server_id`), or `None` for clearing Jellyfin, is the server the record holds,
/// the record's identity being `stored` and its Jellyfin values `old`.
///
/// A new address or key for the stored server is `Same` (the ids are compared as
/// `jellyfin_client::same_id` compares them), and another server is a `Move`. With no server
/// stored, a first connection (`old` holds none, as `Settings::to_config` reads it) is `Same`,
/// since there is nothing to move from. A server replacing a connection whose server was never
/// recorded is a `Move`: that connection never answered since this version first started, so it
/// is most likely the dead server an admin replaces, and calling its replacement the same server
/// would keep links to accounts of the old server and let the new one's unplayed reports clear the
/// stored marks. A caller should first try to read and record the present server's id through the
/// client it holds (`AppState::record_identity`), so that answer is given only when that server
/// does not answer. Clearing is `Same` when it is allowed: there is no server to move to.
///
/// While `an_admin_has_no_password`, clearing and every `Move` are refused with
/// [`JELLYFIN_CHANGE_REFUSED`], since that admin signs in through Jellyfin and might not be linked
/// again; a new address or key for the same server, and a first connection, are not. Whatever
/// this answers, the caller records the new server's id once the change is saved.
pub fn jellyfin_change(
    stored: &Identity,
    old: &JellyfinSettings,
    new_server: Option<&str>,
    an_admin_has_no_password: bool,
) -> Result<JellyfinChange, &'static str> {
    let change = match (new_server, stored.jellyfin_server.as_deref()) {
        (None, _) => None,
        (Some(new), Some(stored)) if crate::jellyfin_client::same_id(new, stored) => {
            Some(JellyfinChange::Same)
        }
        (Some(_), Some(_)) => Some(JellyfinChange::Move),
        (Some(_), None) if old.connection().is_none() => Some(JellyfinChange::Same),
        (Some(_), None) => Some(JellyfinChange::Move),
    };
    match change {
        Some(JellyfinChange::Same) => Ok(JellyfinChange::Same),
        _ if an_admin_has_no_password => Err(JELLYFIN_CHANGE_REFUSED),
        // A clear moves to no server.
        None => Ok(JellyfinChange::Same),
        Some(JellyfinChange::Move) => Ok(JellyfinChange::Move),
    }
}

/// `DEDUP_REMOVE_DUPLICATES`'s default. The owner turned removal on by default when the settings
/// moved into the database; an environment that sets the variable keeps its value.
const DEDUP_REMOVE_DUPLICATES_DEFAULT: bool = true;

/// What the seed reads `DEDUP_REMOVE_DUPLICATES`'s `raw` value as. Unset or blank is the new
/// default, on ([`DEDUP_REMOVE_DUPLICATES_DEFAULT`]). A value that is set is read as the builds
/// before the changed default read it: a boolean word as itself, and any other word as off, the dry
/// run, with the parser's warning saying it falls back to `false` (rules 4 and 5 of the settings
/// design).
fn seed_dedup(raw: Option<String>) -> bool {
    if non_blank(raw.as_deref()).is_none() {
        return DEDUP_REMOVE_DUPLICATES_DEFAULT;
    }
    AcquisitionConfig::parse_bool(raw, "DEDUP_REMOVE_DUPLICATES", false)
}

/// `DebridSettings::provider` of each provider.
const REALDEBRID: &str = "realdebrid";
const TORBOX: &str = "torbox";

/// The record's spelling of `kind` (`DebridSettings::provider`).
pub(crate) fn provider_name(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::RealDebrid => REALDEBRID,
        ProviderKind::TorBox => TORBOX,
    }
}

/// The provider the record's spelling `name` names, or `None` for a name this build does not know.
pub(crate) fn provider_kind(name: &str) -> Option<ProviderKind> {
    match name {
        REALDEBRID => Some(ProviderKind::RealDebrid),
        TORBOX => Some(ProviderKind::TorBox),
        _ => None,
    }
}

/// The value trimmed, or `None` when it is unset or blank.
fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// A record value in the form its environment variable takes, for that variable's parser.
fn text(value: impl ToString) -> Option<String> {
    Some(value.to_string())
}

/// The text `AUDIO_LANGUAGE` takes for a requirement. `AnyOf` is never parsed from the variable
/// (only resolved per title), so it cannot reach the record.
fn audio_text(audio: &AudioReq) -> String {
    match audio {
        AudioReq::Lang(code) => code.clone(),
        AudioReq::Original | AudioReq::AnyOf(_) => AUDIO_ORIGINAL.to_string(),
    }
}

/// The text `SUBTITLE_LANGUAGE` takes for a requirement.
fn subtitle_text(subtitle: &SubReq) -> String {
    match subtitle {
        SubReq::Lang(code) => code.clone(),
        SubReq::None => SUBTITLE_NONE_WORDS[0].to_string(),
    }
}

/// The text `EPISODE_FILE_NAMES` takes for a naming.
pub(crate) fn episode_names_text(names: EpisodeNames) -> &'static str {
    EPISODE_FILE_NAMES_WORDS[names as usize].1
}

impl Default for Settings {
    /// What an empty environment seeds: every value at its variable's default, and no connection.
    fn default() -> Self {
        Self::read(&|_| None)
    }
}

impl Default for DebridSettings {
    fn default() -> Self {
        Settings::default().debrid
    }
}

impl Default for QualitySettings {
    fn default() -> Self {
        Settings::default().quality
    }
}

impl Default for LibrarySettings {
    fn default() -> Self {
        Settings::default().library
    }
}

impl Default for UpgradeSettings {
    fn default() -> Self {
        Settings::default().upgrades
    }
}

impl Default for AdvancedSettings {
    fn default() -> Self {
        Settings::default().advanced
    }
}

/// `Some("<redacted>")` for a secret that is set, `None` for one that is not.
fn redacted(secret: &Option<String>) -> Option<&'static str> {
    secret.as_ref().map(|_| "<redacted>")
}

impl std::fmt::Debug for DebridSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DebridSettings")
            .field("provider", &self.provider)
            .field("token", &redacted(&self.token))
            .field("scraper_addon_url", &redacted(&self.scraper_addon_url))
            .field("scraper_proxy_url", &redacted(&self.scraper_proxy_url))
            .field("scraper_min_interval_ms", &self.scraper_min_interval_ms)
            .finish()
    }
}

impl std::fmt::Debug for TmdbSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TmdbSettings")
            .field("api_key", &redacted(&self.api_key))
            .finish()
    }
}

impl std::fmt::Debug for JellyfinSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JellyfinSettings")
            .field("url", &self.url)
            .field("api_key", &redacted(&self.api_key))
            .field("rclone_mount_path", &self.rclone_mount_path)
            .finish()
    }
}

impl DebridSettings {
    /// The provider and its token, when the record names a provider this build knows and holds a
    /// token for it.
    pub(crate) fn connection(&self) -> Option<(ProviderKind, String)> {
        let kind = provider_kind(self.provider.as_deref()?)?;
        Some((kind, non_blank(self.token.as_deref())?))
    }
}

impl JellyfinSettings {
    /// The Jellyfin connection, when all three values are set.
    pub(crate) fn connection(&self) -> Option<JellyfinConfig> {
        Some(JellyfinConfig {
            url: non_blank(self.url.as_deref())?,
            api_key: non_blank(self.api_key.as_deref())?,
            mount_path: non_blank(self.rclone_mount_path.as_deref())?,
        })
    }
}

impl Settings {
    /// The record the environment gives, for a database that has none (rule 5 of the settings
    /// design). Each variable goes through the parser it has always been read with, so a value the
    /// parser corrected is corrected the same way, with the same warning. A missing value is no
    /// error: a record with no token or no TMDB key is written without one. An environment that
    /// contradicts itself is an error: both provider tokens set, or a proxy address that is not
    /// http(s), each with the message start-up has always given, which holds neither the token nor
    /// the address.
    pub fn seed(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Settings, AppError> {
        let rd = lookup("RD_API_TOKEN");
        let tb = lookup("TORBOX_API_KEY");
        if non_blank(rd.as_deref()).is_some() && non_blank(tb.as_deref()).is_some() {
            choose_provider(rd, tb)?;
        }
        if let Some(proxy) = non_blank(lookup("SCRAPER_PROXY_URL").as_deref()) {
            crate::scraper::build_http_client(Some(&proxy))?;
        }
        Ok(Self::read(lookup))
    }

    /// The record the environment's values give, with no check that they agree: with both tokens
    /// set there is no provider. Every moved variable is read here, by name.
    fn read(lookup: &dyn Fn(&str) -> Option<String>) -> Settings {
        let provider = choose_provider(lookup("RD_API_TOKEN"), lookup("TORBOX_API_KEY")).ok();
        let acquisition = AcquisitionConfig::from_parts(
            lookup("MAX_RESOLUTION"),
            lookup("AUDIO_LANGUAGE"),
            lookup("SUBTITLE_LANGUAGE"),
            lookup("PREFER_HEVC"),
            lookup("PREFER_HDR"),
            lookup("STALL_TIMEOUT_SECS"),
            lookup("MAX_ACQUIRE_ATTEMPTS"),
        );
        let watchlist = WatchlistConfig::from_parts(
            lookup("WATCHLIST_SYNC_INTERVAL_SECS"),
            lookup("EPISODE_CHECK_INTERVAL_SECS"),
            lookup("REMOVAL_DELAY_SECS"),
            lookup("FETCH_BUDGET_PER_RUN"),
            lookup("JELLYFIN_SYNC_INTERVAL_SECS"),
            None,
        );
        let upgrade = UpgradeConfig::from_parts(
            lookup("UPGRADE_INTERVAL_SECS"),
            lookup("UPGRADE_BUDGET_PER_TICK"),
            lookup("UPGRADE_IDLE_SECS"),
        );
        let scraper_min_interval = lookup("SCRAPER_MIN_INTERVAL_MS");
        let episode_file_names = parse_episode_file_names(lookup("EPISODE_FILE_NAMES"));
        let acquire_dead_timeout = lookup("ACQUIRE_DEAD_TIMEOUT_SECS");
        let prefs = &acquisition.prefs;
        let (prefer_hevc, prefer_hdr) = prefs.points.switches();
        Settings {
            debrid: DebridSettings {
                provider: provider
                    .as_ref()
                    .map(|(kind, _)| provider_name(*kind).to_string()),
                token: provider.map(|(_, token)| token),
                scraper_addon_url: non_blank(lookup("SCRAPER_ADDON_URL").as_deref()),
                scraper_proxy_url: non_blank(lookup("SCRAPER_PROXY_URL").as_deref()),
                scraper_min_interval_ms: AcquisitionConfig::parse_scraper_min_interval(
                    scraper_min_interval,
                ),
            },
            tmdb: TmdbSettings {
                api_key: non_blank(lookup("TMDB_API_KEY").as_deref()),
            },
            jellyfin: JellyfinSettings {
                url: non_blank(lookup("JELLYFIN_URL").as_deref()),
                api_key: non_blank(lookup("JELLYFIN_API_KEY").as_deref()),
                rclone_mount_path: non_blank(lookup("JELLYFIN_RCLONE_MOUNT_PATH").as_deref()),
            },
            quality: QualitySettings {
                max_resolution: prefs.points.limit().word().to_string(),
                audio_language: audio_text(&prefs.audio),
                subtitle_language: subtitle_text(&prefs.subtitle),
                prefer_hevc,
                prefer_hdr,
            },
            library: LibrarySettings {
                removal_delay_secs: watchlist.removal_delay_secs,
                fetch_budget_per_run: watchlist.fetch_budget_per_run as u64,
                episode_file_names: episode_names_text(episode_file_names).to_string(),
            },
            upgrades: UpgradeSettings {
                upgrade_interval_secs: upgrade.interval_secs,
                upgrade_budget_per_tick: upgrade.budget_per_tick,
                upgrade_idle_secs: upgrade.idle_secs,
                dedup_remove_duplicates: seed_dedup(lookup("DEDUP_REMOVE_DUPLICATES")),
            },
            advanced: AdvancedSettings {
                scan_interval_secs: parse_scan_interval(lookup("SCAN_INTERVAL_SECS")),
                watchlist_sync_interval_secs: watchlist.sync_interval_secs,
                episode_check_interval_secs: watchlist.episode_check_interval_secs,
                jellyfin_sync_interval_secs: watchlist.jellyfin_sync_interval_secs,
                stall_timeout_secs: acquisition.stall_timeout_secs,
                acquire_dead_timeout_secs: AcquisitionConfig::parse_dead_timeout(
                    acquire_dead_timeout,
                ),
                max_acquire_attempts: acquisition.max_acquire_attempts,
                cdn_first_read_mb: parse_cdn_first_read_mb(lookup("CDN_FIRST_READ_MB")),
            },
            identity: Identity::default(),
            points: Some(prefs.points.clone()),
        }
    }

    /// The record's points, or where it has none those its two switches and its highest resolution
    /// stand for (rules 5 and 26 of the points design).
    fn points_in_force(&self) -> Points {
        self.points.clone().unwrap_or_else(|| {
            let q = &self.quality;
            Points::seeded(q.prefer_hevc, q.prefer_hdr, self.stored_limit())
        })
    }

    /// The highest resolution the record holds. A word nobody knows is 1080p, as the build before
    /// the points reads it.
    fn stored_limit(&self) -> MaxResolution {
        MaxResolution::parse(text(&self.quality.max_resolution))
    }

    /// The record with `points`, and its two switches and its highest resolution as they stand for
    /// them.
    pub(crate) fn with_points(mut self, points: Points) -> Settings {
        (self.quality.prefer_hevc, self.quality.prefer_hdr) = points.switches();
        self.quality.max_resolution = points.limit().word().to_string();
        self.points = Some(points);
        self
    }

    /// The running configuration this record and the environment-only values give. Each value goes
    /// through its variable's parser as the text the variable would hold, so a value outside a
    /// limit (one written by hand, say) is clamped or replaced as the variable's would be, and the
    /// configuration is always one the environment could have given. A provider name this build
    /// does not know, or a blank token or key, reads as unset.
    pub fn to_config(&self, env: &EnvOnly) -> Config {
        let (d, q, l, u, a) = (
            &self.debrid,
            &self.quality,
            &self.library,
            &self.upgrades,
            &self.advanced,
        );
        let points = self.points_in_force();
        let (prefer_hevc, prefer_hdr) = points.switches();
        let mut acquisition = AcquisitionConfig::from_parts(
            text(points.limit().word()),
            text(&q.audio_language),
            text(&q.subtitle_language),
            text(prefer_hevc),
            text(prefer_hdr),
            text(a.stall_timeout_secs),
            text(a.max_acquire_attempts),
        );
        acquisition.prefs.points = points;
        acquisition.scraper_addon_url = non_blank(d.scraper_addon_url.as_deref());
        acquisition.scraper_proxy_url = non_blank(d.scraper_proxy_url.as_deref());
        acquisition.acquire_dead_timeout_secs =
            AcquisitionConfig::parse_dead_timeout(text(a.acquire_dead_timeout_secs));
        acquisition.scraper_min_interval_ms =
            AcquisitionConfig::parse_scraper_min_interval(text(d.scraper_min_interval_ms));
        let mut watchlist = WatchlistConfig::from_parts(
            text(a.watchlist_sync_interval_secs),
            text(a.episode_check_interval_secs),
            text(l.removal_delay_secs),
            text(l.fetch_budget_per_run),
            text(a.jellyfin_sync_interval_secs),
            None,
        );
        watchlist.ui_allowed_hosts = env.ui_allowed_hosts.clone();
        Config {
            provider: d.connection(),
            tmdb_api_key: non_blank(self.tmdb.api_key.as_deref()),
            scan_interval_secs: parse_scan_interval(text(a.scan_interval_secs)),
            db_path: env.db_path.clone(),
            port: env.port,
            acquisition,
            watchlist,
            upgrade: UpgradeConfig::from_parts(
                text(u.upgrade_interval_secs),
                u.upgrade_budget_per_tick.map(|b| b.to_string()),
                text(u.upgrade_idle_secs),
            ),
            dedup_remove_duplicates: u.dedup_remove_duplicates,
            cdn_first_read_bytes: parse_cdn_first_read_bytes(text(a.cdn_first_read_mb)),
            episode_file_names: parse_episode_file_names(text(&l.episode_file_names)),
            jellyfin: self.jellyfin.connection(),
        }
    }
}

/// What a store error says, without the wrapper an operator need not read ("Background task
/// failed", "Database error"). Store errors name a key at most, never a row's contents.
fn cause(e: &AppError) -> String {
    match e {
        AppError::Task(cause) => cause.clone(),
        AppError::Db(e) => e.to_string(),
        other => other.to_string(),
    }
}

/// The error for a record that cannot be read, saying what the operator can do.
fn unreadable(cause: &str) -> AppError {
    AppError::SettingsRecord(format!(
        "The settings record in the database cannot be read ({cause}). It has been left as it \
         is; restore the database from a copy, or start the build that wrote the record."
    ))
}

/// The error for a seeded record the store could not write, saying what the operator can do.
fn unwritable(cause: &str) -> AppError {
    AppError::SettingsRecord(format!(
        "The settings could not be written to the database ({cause}). Nothing was stored, so the \
         next start reads them from the environment again; check that the database file can be \
         written and that its disk has space."
    ))
}

/// The stored record, or `None` when the database has none. A record that cannot be read, or does
/// not decode as settings, is an `AppError::SettingsRecord` that says so and names the cause (the
/// store's, or where decoding stopped), never what the record holds. The two switches of a record
/// with points are as its points stand for them. Its highest resolution is the stored one, since
/// [`fill_points`] tells by it that an older build changed it; from then on the two agree.
pub async fn load(store: &Store) -> Result<Option<Settings>, AppError> {
    let stored = store
        .try_ui_setting(SETTINGS_KEY)
        .await
        .map_err(|e| unreadable(&cause(&e)))?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let stored: Settings = serde_json::from_str(&stored).map_err(|e| {
        unreadable(&format!(
            "it does not decode as settings at line {}, column {}",
            e.line(),
            e.column()
        ))
    })?;
    let Some(points) = stored.points.clone() else {
        return Ok(Some(stored));
    };
    let max_resolution = stored.quality.max_resolution.clone();
    let mut stored = stored.with_points(points);
    stored.quality.max_resolution = max_resolution;
    Ok(Some(stored))
}

/// The record's stored form ([`encode`]): the JSON text the store keeps as the `ui_settings` value
/// under [`SETTINGS_KEY`], and that of its points, kept under [`POINTS_KEPT_KEY`].
pub(crate) struct Encoded {
    pub record: String,
    pub points: String,
}

/// The stored form of `s`, with its points and, as they stand for them, its two switches and its
/// highest resolution.
/// [`save`], [`save_changed`], `Store::begin_account_move` and `Store::begin_server_move` all store
/// what this gives. The error names no value.
pub(crate) fn encode(s: &Settings) -> Result<Encoded, AppError> {
    let points = s.points_in_force();
    let text = |encoded: Result<String, serde_json::Error>| {
        encoded.map_err(|_| AppError::Task("the settings record does not encode".to_string()))
    };
    Ok(Encoded {
        points: text(serde_json::to_string(&points))?,
        record: text(serde_json::to_string(&s.clone().with_points(points)))?,
    })
}

/// Store `s` as the record, noting no change.
pub async fn save(store: &Store, s: &Settings) -> Result<(), AppError> {
    save_changed(store, s, Changed::default(), crate::now_unix_secs()).await?;
    Ok(())
}

/// Which settings a save changes that hold the library still for a day: the sound or the subtitle
/// language (rule 14 of the unread-files design), and the points, a "Never" or the step (rule 27 of
/// the points design).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Changed {
    pub languages: bool,
    pub points: bool,
}

/// [`save`], storing `at` with the record as the time of each change in `changed`
/// (`Store::save_settings`, which says when it is left out). Returns whether a time was stored.
pub(crate) async fn save_changed(
    store: &Store,
    s: &Settings,
    changed: Changed,
    at: u64,
) -> Result<bool, AppError> {
    store.save_settings(encode(s)?, changed, at).await
}

/// The error for points the store could not write at start-up, saying what the operator can do.
fn unfilled(cause: &str) -> AppError {
    AppError::SettingsRecord(format!(
        "The points of the kinds of release could not be stored, because the database could not \
         be written ({cause}). The next start tries again; check that the database file can be \
         written and that its disk has space."
    ))
}

/// The error for a raise of the stall timeout the store could not write, saying what the operator
/// can do.
fn unraised(cause: &str) -> AppError {
    AppError::SettingsRecord(format!(
        "The stall timeout could not be raised to its new default of 24 hours, because the \
         database could not be written ({cause}). The next start tries again; check that the \
         database file can be written and that its disk has space."
    ))
}

/// The stored record, or, when the database has none, the record the environment gives
/// ([`Settings::seed`]), stored. `main` calls it once the store is open, before any job starts. A
/// record that cannot be read stops the start, with nothing written over it, since seeding a new
/// record would replace the settings it holds. A seed the store cannot write stops it too, as an
/// `AppError::SettingsRecord` that says nothing was stored; an environment the seed refuses is
/// the seed's `AppError::Config`.
///
/// A stored record goes through [`fill_points`] and [`raise_stall_timeout_once`] first. A seed
/// writes the [`STALL_TIMEOUT_RAISED_KEY`] row before the record, so a value the environment seeded
/// is never raised, and a start that stops between the two writes seeds again. The start of a
/// stored record also warns of a time of change that lies in the future
/// ([`warn_of_times_in_the_future`]), and the first of this build starts a day of hold
/// ([`hold_for_the_image_once`]), which a new database does not need.
pub async fn load_or_seed(
    store: &Store,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, AppError> {
    if let Some(stored) = load(store).await? {
        let filled = fill_points(store, stored).await?;
        warn_of_times_in_the_future(store).await;
        let raised = raise_stall_timeout_once(store, filled).await?;
        return hold_for_the_image_once(store, raised).await;
    }
    let seeded = Settings::seed(lookup)?;
    for row in [STALL_TIMEOUT_RAISED_KEY, IMAGE_COUNTS_KEY] {
        store
            .set_ui_setting(row, "seeded".to_string())
            .await
            .map_err(|e| unwritable(&cause(&e)))?;
    }
    save(store, &seeded)
        .await
        .map_err(|e| unwritable(&cause(&e)))?;
    info!("The database had no settings; stored the settings the environment gives");
    Ok(seeded)
}

/// `stored` with points, saved when it had none: those kept beside the record by an earlier start
/// of this build ([`POINTS_KEPT_KEY`]), else those its two switches and its highest resolution stand
/// for (rules 5 and 26 of the points design). A switch or a highest resolution that differs from
/// what the kept points stand for was set in the build before, so they follow it
/// ([`Points::turn_switches`], [`Points::turn_limit`]). The build that wrote the record compared
/// copies by other rules, so this counts as a change of the points, noted in the same transaction
/// once setup is finished (rule 27).
///
/// The points of a record that holds them beside a highest resolution they do not stand for follow
/// that too, and are saved as the same change. So are those a build without the sound and the
/// channels stored, once they have back what this build had kept of the two (rule 43). Where that
/// changes nothing, as at the first start of this build, nothing is saved and no day of hold starts
/// (rule 41).
///
/// Kept points that do not decode are passed over with a warning. A row that cannot be read stops
/// the start as a record that cannot be read does, since an admin may have set what it holds, and
/// a write that fails stops it with [`unfilled`].
async fn fill_points(store: &Store, stored: Settings) -> Result<Settings, AppError> {
    let limit = stored.stored_limit();
    if let Some(mut points) = stored.points.clone() {
        let record = store.try_ui_setting(SETTINGS_KEY).await;
        let record = record.map_err(|e| unreadable(&cause(&e)))?;
        let record: Value = record
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let has_the_sound_back = take_the_kept_sound(store, &record["points"], &mut points).await?;
        let limit_was_turned = points.limit() != limit;
        if !has_the_sound_back && !limit_was_turned {
            return Ok(stored);
        }
        points.turn_limit(limit);
        let (filled, held) = save_filled(store, stored.with_points(points)).await?;
        if has_the_sound_back {
            info!(
                "The stored settings had no points for the sound and the channels; stored those \
                 kept from an earlier start of this version{held}"
            );
        }
        if limit_was_turned {
            info!(
                "The stored highest resolution is {}, which is not what the stored points stand \
                 for; the resolutions between the two follow it now{held}",
                limit.word()
            );
        }
        return Ok(filled);
    }
    let kept = match kept_points(store, POINTS_KEPT_KEY).await? {
        Some((row, mut points)) => {
            take_the_kept_sound(store, &row, &mut points).await?;
            points.turn_switches(stored.quality.prefer_hevc, stored.quality.prefer_hdr);
            points.turn_limit(limit);
            Some(points)
        }
        None => None,
    };
    let from = match &kept {
        Some(_) => "the points kept from an earlier start of this version",
        None => "the points its HEVC and HDR switches and its highest resolution stand for",
    };
    let points = kept.unwrap_or_else(|| stored.points_in_force());
    let (filled, held) = save_filled(store, stored.with_points(points)).await?;
    info!("The stored settings had no points for the kinds of release; stored {from}{held}");
    Ok(filled)
}

/// The points kept beside the record under `key`, as they are stored and as they decode. `None`
/// where there are none, and where they do not decode, which is logged.
async fn kept_points(
    store: &Store,
    key: &'static str,
) -> Result<Option<(Value, Points)>, AppError> {
    let row = store.try_ui_setting_row(key).await;
    let Some(row) = row.map_err(|e| unreadable(&cause(&e)))? else {
        return Ok(None);
    };
    let decoded = serde_json::from_slice::<String>(&row).and_then(|text| {
        let points = serde_json::from_str::<Points>(&text)?;
        Ok((serde_json::from_str::<Value>(&text)?, points))
    });
    if decoded.is_err() {
        warn!("ui_settings row {key} does not decode; it is passed over");
    }
    Ok(decoded.ok())
}

/// Give `points`, which decoded from `stored`, the points of the sound and the channels that this
/// build kept beside the record, where a build without the two rows wrote `stored` (rule 43 of the
/// points design). Returns whether that changed them.
async fn take_the_kept_sound(
    store: &Store,
    stored: &Value,
    points: &mut Points,
) -> Result<bool, AppError> {
    if !Points::names_no_sound(stored) {
        return Ok(false);
    }
    let Some((_, kept)) = kept_points(store, SOUND_POINTS_KEPT_KEY).await? else {
        return Ok(false);
    };
    let before = points.clone();
    points.take_the_sound_of(&kept);
    Ok(*points != before)
}

/// Save `filled`, whose points [`fill_points`] changed, as a change of the points, and say what a
/// log line of it adds: that nothing is replaced for a day, where the time was noted.
async fn save_filled(
    store: &Store,
    filled: Settings,
) -> Result<(Settings, &'static str), AppError> {
    let changed = Changed {
        points: true,
        ..Changed::default()
    };
    let noted = save_changed(store, &filled, changed, crate::now_unix_secs())
        .await
        .map_err(|e| unfilled(&cause(&e)))?;
    let held = if noted {
        ". No copy in the library is replaced, or deleted as a duplicate, for a day"
    } else {
        ""
    };
    Ok((filled, held))
}

/// Warn of each time a language setting or the points last changed that lies in the future, as one
/// noted while the clock ran ahead does: the library is held still until a day after it. Times that
/// cannot be read hold it still too, and are said here. Neither stops the start.
async fn warn_of_times_in_the_future(store: &Store) {
    let changes = match store.setting_changes().await {
        Ok(changes) => changes,
        Err(e) => {
            warn!(
                "When a language setting or the points last changed could not be read ({e}). \
                 No copy in the library is replaced, or deleted as a duplicate, until it can be."
            );
            return;
        }
    };
    let now = crate::now_unix_secs();
    for (what, at) in [
        ("a language setting", changes.languages),
        ("the points of the kinds of release", changes.points),
    ] {
        if let Some(ahead) = at.and_then(|at| at.checked_sub(now)).filter(|n| *n > 0) {
            warn!(
                "The time {what} last changed lies in the future, {ahead} seconds from now, so \
                 the clock is wrong now or was wrong then. No copy in the library is replaced, or \
                 deleted as a duplicate, until a day after that time. Once the clock is right, \
                 saving another change of {what} ends the wait a day later."
            );
        }
    }
}

/// `stored` after the one raise of the stall timeout (rule 4 of the fetch-states design). A record
/// stored before the timeout came to time every copy, a settled one and one added at the debrid
/// service among them, holds a value chosen when it timed only DMM's own fetches: the old default,
/// 1800, or another an admin set. A value below the new default is raised to it and saved, and the
/// raise is logged once at warn with the old value and the new; a value of 24 hours or more
/// stays. The [`STALL_TIMEOUT_RAISED_KEY`] row is written after the record, so a start that stops
/// between the two finds the new default stored and has nothing left to raise. Once the row is
/// there, `stored` is returned as it is, so a value an admin sets afterwards is kept, whatever it
/// is. A row that cannot be read stops the start as a record that cannot be read does, and a write
/// that fails stops it with [`unraised`].
async fn raise_stall_timeout_once(
    store: &Store,
    mut stored: Settings,
) -> Result<Settings, AppError> {
    let done = store
        .try_ui_setting_row(STALL_TIMEOUT_RAISED_KEY)
        .await
        .map_err(|e| unreadable(&cause(&e)))?;
    if done.is_some() {
        return Ok(stored);
    }
    let old = stored.advanced.stall_timeout_secs;
    let raise = old < STALL_TIMEOUT_SECS.default;
    if raise {
        stored.advanced.stall_timeout_secs = STALL_TIMEOUT_SECS.default;
        save(store, &stored)
            .await
            .map_err(|e| unraised(&cause(&e)))?;
    }
    let outcome = if raise { "raised" } else { "kept" };
    store
        .set_ui_setting(STALL_TIMEOUT_RAISED_KEY, outcome.to_string())
        .await
        .map_err(|e| unraised(&cause(&e)))?;
    if raise {
        warn!(
            "The stall timeout was {old} seconds; raised it to {} seconds (24 hours), since it now \
             also replaces copies that were ready to watch and copies added at the debrid service. \
             Set it on the Settings page to choose another.",
            STALL_TIMEOUT_SECS.default
        );
    }
    Ok(stored)
}

/// `stored`, with the first start of a build that counts the size of the image before the resolution
/// of a name noted as a change of the points, once. The sizes were read before, so every copy whose
/// name is wrong counts as another at once, and a day passes before one is replaced or deleted for
/// that (rule 27 of the points design). The [`IMAGE_COUNTS_KEY`] row is written last, so a start that
/// stops between the two begins the day again.
async fn hold_for_the_image_once(store: &Store, stored: Settings) -> Result<Settings, AppError> {
    let done = store.try_ui_setting_row(IMAGE_COUNTS_KEY).await;
    if done.map_err(|e| unreadable(&cause(&e)))?.is_some() {
        return Ok(stored);
    }
    let (stored, held) = save_filled(store, stored).await?;
    store
        .set_ui_setting(IMAGE_COUNTS_KEY, "held".to_string())
        .await
        .map_err(|e| unfilled(&cause(&e)))?;
    info!("The size of a file's picture now counts before the resolution its name gives{held}");
    Ok(stored)
}

/// The variables of [`MOVED`] the environment sets to something other than blank, in the order of
/// [`MOVED`].
pub fn env_set(lookup: &dyn Fn(&str) -> Option<String>) -> Vec<&'static str> {
    MOVED
        .into_iter()
        .filter(|name| non_blank(lookup(name).as_deref()).is_some())
        .collect()
}

/// The variables of [`MOVED`] the environment sets to a value other than the one `s` holds, in
/// the order of [`MOVED`]. A value is compared as its parser reads it, so `4k` is the stored
/// `2160p` and a clamped number is the stored limit. A token counts as the stored one only for
/// the stored provider, and a Jellyfin address is compared without its trailing `/`s. A variable
/// that is unset or blank is never named, nor are `JELLYFIN_URL` and `JELLYFIN_RCLONE_MOUNT_PATH`
/// while the record holds no Jellyfin connection, since compose.yml always passes them. Nor are
/// `MAX_RESOLUTION`, `PREFER_HEVC` and `PREFER_HDR`, which say only what points a new database
/// starts with. The parsers' warnings are not logged here: the environment's values are not the
/// ones the service uses.
pub fn env_differing(s: &Settings, lookup: &dyn Fn(&str) -> Option<String>) -> Vec<&'static str> {
    let set = env_set(lookup);
    if set.is_empty() {
        return set;
    }
    let from_env =
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::new(), || {
            Settings::read(lookup)
        });
    set.into_iter()
        .filter(|name| !holds_the_same(name, s, &from_env, lookup))
        .collect()
}

/// A Jellyfin address as the Jellyfin client reads it (`JellyfinClient::new`): without the
/// trailing `/`s.
fn jellyfin_address(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// Whether `stored` holds what `from_env` (the environment's record) holds for variable `name`.
fn holds_the_same(
    name: &str,
    stored: &Settings,
    from_env: &Settings,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let token = |provider: &str, variable: &str| {
        stored.debrid.provider.as_deref() == Some(provider)
            && stored.debrid.token == non_blank(lookup(variable).as_deref())
    };
    let (s, e) = (stored, from_env);
    match name {
        "RD_API_TOKEN" => token(REALDEBRID, name),
        "TORBOX_API_KEY" => token(TORBOX, name),
        "SCRAPER_ADDON_URL" => s.debrid.scraper_addon_url == e.debrid.scraper_addon_url,
        "SCRAPER_PROXY_URL" => s.debrid.scraper_proxy_url == e.debrid.scraper_proxy_url,
        "SCRAPER_MIN_INTERVAL_MS" => {
            s.debrid.scraper_min_interval_ms == e.debrid.scraper_min_interval_ms
        }
        "TMDB_API_KEY" => s.tmdb.api_key == e.tmdb.api_key,
        // compose.yml always passes the address and the folder. While the record holds no
        // Jellyfin connection, as after an admin cleared it on the page, they say nothing the
        // admin has not already decided, so neither is named.
        "JELLYFIN_URL" => {
            s.jellyfin.connection().is_none()
                || s.jellyfin.url.as_deref().map(jellyfin_address)
                    == e.jellyfin.url.as_deref().map(jellyfin_address)
        }
        "JELLYFIN_API_KEY" => s.jellyfin.api_key == e.jellyfin.api_key,
        "JELLYFIN_RCLONE_MOUNT_PATH" => {
            s.jellyfin.connection().is_none()
                || s.jellyfin.rclone_mount_path == e.jellyfin.rclone_mount_path
        }
        "AUDIO_LANGUAGE" => s.quality.audio_language == e.quality.audio_language,
        "SUBTITLE_LANGUAGE" => s.quality.subtitle_language == e.quality.subtitle_language,
        // They say only which points a new database starts with. The Settings page shows the points
        // and no such setting, so an admin could not make the record agree with them.
        "MAX_RESOLUTION" | "PREFER_HEVC" | "PREFER_HDR" => true,
        "REMOVAL_DELAY_SECS" => s.library.removal_delay_secs == e.library.removal_delay_secs,
        "FETCH_BUDGET_PER_RUN" => s.library.fetch_budget_per_run == e.library.fetch_budget_per_run,
        "EPISODE_FILE_NAMES" => s.library.episode_file_names == e.library.episode_file_names,
        "UPGRADE_INTERVAL_SECS" => {
            s.upgrades.upgrade_interval_secs == e.upgrades.upgrade_interval_secs
        }
        "UPGRADE_BUDGET_PER_TICK" => {
            s.upgrades.upgrade_budget_per_tick == e.upgrades.upgrade_budget_per_tick
        }
        "UPGRADE_IDLE_SECS" => s.upgrades.upgrade_idle_secs == e.upgrades.upgrade_idle_secs,
        "DEDUP_REMOVE_DUPLICATES" => {
            s.upgrades.dedup_remove_duplicates == e.upgrades.dedup_remove_duplicates
        }
        "SCAN_INTERVAL_SECS" => s.advanced.scan_interval_secs == e.advanced.scan_interval_secs,
        "WATCHLIST_SYNC_INTERVAL_SECS" => {
            s.advanced.watchlist_sync_interval_secs == e.advanced.watchlist_sync_interval_secs
        }
        "EPISODE_CHECK_INTERVAL_SECS" => {
            s.advanced.episode_check_interval_secs == e.advanced.episode_check_interval_secs
        }
        "JELLYFIN_SYNC_INTERVAL_SECS" => {
            s.advanced.jellyfin_sync_interval_secs == e.advanced.jellyfin_sync_interval_secs
        }
        "STALL_TIMEOUT_SECS" => s.advanced.stall_timeout_secs == e.advanced.stall_timeout_secs,
        "MAX_ACQUIRE_ATTEMPTS" => {
            s.advanced.max_acquire_attempts == e.advanced.max_acquire_attempts
        }
        "ACQUIRE_DEAD_TIMEOUT_SECS" => {
            s.advanced.acquire_dead_timeout_secs == e.advanced.acquire_dead_timeout_secs
        }
        "CDN_FIRST_READ_MB" => s.advanced.cdn_first_read_mb == e.advanced.cdn_first_read_mb,
        _ => false,
    }
}

/// Warn once at start-up, naming [`env_differing`]'s variables, and say nothing when there are
/// none (rule 3 of the settings design). The warning names variables only, never a value.
pub fn warn_env_differing(s: &Settings, lookup: &dyn Fn(&str) -> Option<String>) {
    let differing = env_differing(s, lookup);
    if differing.is_empty() {
        return;
    }
    warn!(
        "Ignoring environment variables set to a value the stored settings do not hold: {}. \
         The Settings page holds these settings now, and the environment is read for them only \
         when the database has no settings.",
        differing.join(", ")
    );
}

// ── the Settings page's forms ────────────────────────────────────────────────

// Each function below reads one group from a form, through `get`, which gives a field's value or
// `None` when the form does not send it. A field takes what its environment variable took, with the
// same limits and words (rule 7), from the constants its parser uses (`config::Limits` and the
// `*_WORDS` tables), and refuses whatever that parser would have clamped or replaced. A blank text
// or number field takes the default, and an absent checkbox is off, as a browser sends nothing for
// an unticked box. What is stored is the record's form of the value: trimmed, in the case the seed
// stores, so `Settings::to_config` reads it as it is. A refusal's message gives the accepted range
// or words and never repeats what was typed.

/// The values `episode_file_names` holds (`config::EPISODE_FILE_NAMES_WORDS`), for the page's
/// choice.
pub const EPISODE_NAMES_CHOICES: [&str; 2] =
    [EPISODE_FILE_NAMES_WORDS[0].1, EPISODE_FILE_NAMES_WORDS[1].1];

/// A value a Settings page form refused, and why. `field` is the form field's name, which is the
/// record field's name, and `message` the sentence the page shows beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: &'static str,
    pub message: String,
}

/// What a number field counts, for its refusal.
#[derive(Clone, Copy)]
enum Unit {
    Seconds,
    Milliseconds,
    Megabytes,
    Count,
}

impl Unit {
    fn noun(self) -> &'static str {
        match self {
            Unit::Seconds => " of seconds",
            Unit::Milliseconds => " of milliseconds",
            Unit::Megabytes => " of MB",
            Unit::Count => "",
        }
    }
}

/// "10 or more", or "from 2 to 16".
fn range_text<T: std::fmt::Display>(min: T, max: Option<T>) -> String {
    match max {
        Some(max) => format!("from {min} to {max}"),
        None => format!("{min} or more"),
    }
}

/// "a, b or c".
pub(crate) fn either(words: &[&str]) -> String {
    match words.split_last() {
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    }
}

/// How the language fields' sentences speak of a code.
const LANGUAGE_CODE_EXAMPLE: &str = "a language code such as en or eng";

/// What `audio_language` takes, as the page says it beside the field and in a refusal:
/// "Type original for the title's languages, or a language code such as en or eng."
pub fn audio_language_takes() -> String {
    format!("Type {AUDIO_ORIGINAL} for {AUDIO_ORIGINAL_MEANS}, or {LANGUAGE_CODE_EXAMPLE}.")
}

/// What `subtitle_language` takes, as the page says it beside the field and in a refusal:
/// "Type none or off for no subtitle check, or a language code such as en or eng."
pub fn subtitle_language_takes() -> String {
    format!(
        "Type {} for {SUBTITLE_NONE_MEANS}, or {LANGUAGE_CODE_EXAMPLE}.",
        either(&SUBTITLE_NONE_WORDS)
    )
}

/// Why a language field refused a value, with `takes`, the field's sentence of what it takes.
fn language_refusal(why: NotALanguage, takes: &str) -> String {
    match why {
        NotALanguage::NotACode => takes.to_string(),
        NotALanguage::NoTrack => format!(
            "No track is tagged with that code, so every release would fail its check. {takes}"
        ),
    }
}

/// The note beside a language field that holds `value`, when the start-up warning would be about
/// it (`config::LangCode::advice`): "haw is not a language code this build knows; ...". A keyword,
/// a blank, a code needing no advice and a value the field refuses have none.
fn language_note(value: &str, keywords: &[&str], fallback: &str, means: &str) -> Option<String> {
    let value = value.trim();
    if keywords.iter().any(|w| value.eq_ignore_ascii_case(w)) {
        return None;
    }
    let code = lang_code(value).ok()?;
    let advice = code.advice(fallback, means)?;
    Some(format!("{} is {advice}.", code.code()))
}

/// The note beside `audio_language` while it holds `value` ([`language_note`]).
pub fn audio_language_note(value: &str) -> Option<String> {
    language_note(
        value,
        &[AUDIO_ORIGINAL],
        AUDIO_ORIGINAL,
        AUDIO_ORIGINAL_MEANS,
    )
}

/// The note beside `subtitle_language` while it holds `value` ([`language_note`]). A code that
/// means no language is refused there, so it has none.
pub fn subtitle_language_note(value: &str) -> Option<String> {
    language_note(
        value,
        &SUBTITLE_NONE_WORDS,
        SUBTITLE_NONE_WORDS[0],
        SUBTITLE_NONE_MEANS,
    )
}

/// The largest value a number field's type holds, for the refusal of a number too large for it.
trait Largest {
    const LARGEST: Self;
}

impl Largest for u32 {
    const LARGEST: Self = u32::MAX;
}

impl Largest for u64 {
    const LARGEST: Self = u64::MAX;
}

impl Largest for usize {
    const LARGEST: Self = usize::MAX;
}

/// Whether `text` is a whole number written in digits, whatever its size.
fn all_digits(text: &str) -> bool {
    let digits = text.strip_prefix('+').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// The start of the refusal of a whole number too large for the field's type.
const TOO_LARGE: &str = "That number is too large.";

/// One form's fields, read one at a time, with each refusal kept.
struct FormFields<'a> {
    get: &'a dyn Fn(&str) -> Option<String>,
    refused: Vec<FieldError>,
}

impl<'a> FormFields<'a> {
    fn new(get: &'a dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            get,
            refused: Vec::new(),
        }
    }

    /// The field's value, trimmed, or `None` when the form does not send it or it is blank.
    fn text(&self, field: &str) -> Option<String> {
        non_blank((self.get)(field).as_deref())
    }

    fn refuse(&mut self, field: &'static str, message: String) {
        self.refused.push(FieldError { field, message });
    }

    /// A whole number within `limits`, or their default when blank. A whole number too large for
    /// the type is refused with the type's largest value as the upper limit.
    fn number<T>(&mut self, field: &'static str, limits: Limits<T>, unit: Unit) -> T
    where
        T: std::str::FromStr + Ord + Copy + std::fmt::Display + Largest,
    {
        let Some(text) = self.text(field) else {
            return limits.default;
        };
        let noun = unit.noun();
        match text.parse::<T>() {
            Ok(n) if n >= limits.min && limits.max.is_none_or(|max| n <= max) => n,
            Err(_) if all_digits(&text) => {
                let range = range_text(limits.min, Some(limits.max.unwrap_or(T::LARGEST)));
                self.refuse(
                    field,
                    format!("{TOO_LARGE} Type a whole number{noun}, {range}."),
                );
                limits.default
            }
            _ => {
                let range = range_text(limits.min, limits.max);
                self.refuse(field, format!("Type a whole number{noun}, {range}."));
                limits.default
            }
        }
    }

    /// A kind's points or the step: a whole number within `limits`, or `starting` when blank. The
    /// limits are written with their thousands grouped, as the page shows them.
    fn points<T>(&mut self, field: &'static str, limits: RangeInclusive<i64>, starting: T) -> T
    where
        T: TryFrom<i64>,
    {
        let Some(text) = self.text(field) else {
            return starting;
        };
        let typed = text.parse().ok().filter(|n| limits.contains(n));
        typed.and_then(|n| T::try_from(n).ok()).unwrap_or_else(|| {
            let [min, max] = [limits.start(), limits.end()].map(|n| match n.abs() {
                1_000.. => format!("{},{:03}", n / 1_000, n.abs() % 1_000),
                _ => n.to_string(),
            });
            self.refuse(field, format!("Type a whole number from {min} to {max}."));
            starting
        })
    }

    /// A checkbox: off when the form does not send it, else one of the boolean words.
    fn switch(&mut self, field: &'static str) -> bool {
        let Some(value) = (self.get)(field) else {
            return false;
        };
        bool_word(&value).unwrap_or_else(|| {
            self.refuse(field, "This box takes on or off.".to_string());
            false
        })
    }

    fn finish<T>(self, group: T) -> Result<T, Vec<FieldError>> {
        if self.refused.is_empty() {
            Ok(group)
        } else {
            Err(self.refused)
        }
    }
}

/// What a form of the quality group holds ([`quality_from_form`]): the group's two languages. The
/// rest of it follows the record's points ([`Points::switches`], [`Points::limit`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityForm {
    pub audio_language: String,
    pub subtitle_language: String,
}

impl QualityForm {
    /// Put the form's values in `quality`, a record's group, whose other fields stay as they are.
    pub fn put_in(self, quality: &mut QualitySettings) {
        quality.audio_language = self.audio_language;
        quality.subtitle_language = self.subtitle_language;
    }
}

/// The languages a form of the quality group holds: `audio_language` (`original` or a language
/// code) and `subtitle_language` (`none`, `off` or a language code, `off` stored as `none`). A
/// language code is taken as `config::lang_code` takes it, lowercased; a subtitle code that means no
/// language is refused, as `SubReq::parse` refuses it.
pub fn quality_from_form(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<QualityForm, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let default = QualitySettings::default();
    let audio_language = match f.text("audio_language") {
        None => default.audio_language,
        Some(typed) if typed.eq_ignore_ascii_case(AUDIO_ORIGINAL) => AUDIO_ORIGINAL.to_string(),
        Some(typed) => match lang_code(&typed) {
            Ok(code) => code.code().to_string(),
            Err(why) => {
                f.refuse(
                    "audio_language",
                    language_refusal(why, &audio_language_takes()),
                );
                default.audio_language
            }
        },
    };
    let subtitle_takes = subtitle_language_takes();
    let subtitle_language = match f.text("subtitle_language") {
        None => default.subtitle_language,
        Some(typed)
            if SUBTITLE_NONE_WORDS
                .iter()
                .any(|w| typed.eq_ignore_ascii_case(w)) =>
        {
            SUBTITLE_NONE_WORDS[0].to_string()
        }
        Some(typed) => match lang_code(&typed) {
            Ok(code) if crate::probe::is_no_language(code.code()) => {
                f.refuse(
                    "subtitle_language",
                    format!(
                        "That code means no language, and no subtitle is tagged with it, so \
                         every release would fail its check. {subtitle_takes}"
                    ),
                );
                default.subtitle_language
            }
            Ok(code) => code.code().to_string(),
            Err(why) => {
                f.refuse("subtitle_language", language_refusal(why, &subtitle_takes));
                default.subtitle_language
            }
        },
    };
    f.finish(QualityForm {
        audio_language,
        subtitle_language,
    })
}

/// The points a form holds: for each kind its number `points_<name>`, blank for the one DMM starts
/// with, and its box `never_<name>`, and the step as `points_step` (rules 1 and 2 of the points
/// design). `<name>` is the kind's name in the record.
pub fn points_from_form(get: &dyn Fn(&str) -> Option<String>) -> Result<Points, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let mut points = Points::default();
    for field in &KIND_FIELDS {
        let kind = (field.of)(&mut points);
        kind.points = f.points(field.points, KIND_LIMITS, kind.points);
        kind.never = f.switch(field.never);
    }
    points.step = f.points("points_step", STEP_LIMITS, points.step);
    f.finish(points)
}

/// The library group a form holds: `removal_delay_secs` and `fetch_budget_per_run`
/// (`config::REMOVAL_DELAY_SECS`, `config::FETCH_BUDGET_PER_RUN`), and `episode_file_names`, one of
/// `config::EPISODE_FILE_NAMES_WORDS`.
pub fn library_from_form(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<LibrarySettings, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let removal_delay_secs = f.number("removal_delay_secs", REMOVAL_DELAY_SECS, Unit::Seconds);
    let fetch_budget_per_run =
        f.number("fetch_budget_per_run", FETCH_BUDGET_PER_RUN, Unit::Count) as u64;
    let default_names = EPISODE_FILE_NAMES_WORDS[0].1;
    let episode_file_names = match f.text("episode_file_names") {
        None => default_names,
        Some(typed) => match episode_names_word(&typed) {
            Some(names) => episode_names_text(names),
            None => {
                let words: Vec<&str> = EPISODE_FILE_NAMES_WORDS.iter().map(|(_, w)| *w).collect();
                f.refuse("episode_file_names", format!("Choose {}.", either(&words)));
                default_names
            }
        },
    };
    f.finish(LibrarySettings {
        removal_delay_secs,
        fetch_budget_per_run,
        episode_file_names: episode_file_names.to_string(),
    })
}

/// The upgrades group a form holds: `upgrade_interval_secs` (0 or one of
/// `config::UPGRADE_OFF_WORDS` for the engine off, else `config::UPGRADE_INTERVAL_SECS`),
/// `upgrade_budget_per_tick` (blank for no cap, else within `config::UPGRADE_BUDGET_PER_TICK`),
/// `upgrade_idle_secs` (`config::UPGRADE_IDLE_SECS`), and the checkbox `dedup_remove_duplicates`.
/// Whether a switch that deletes may be turned on is asked of the stored record
/// ([`switches_turned_on`]), not here.
pub fn upgrades_from_form(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<UpgradeSettings, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let interval = UPGRADE_INTERVAL_SECS;
    let upgrade_interval_secs = match f.text("upgrade_interval_secs") {
        None => interval.default,
        Some(typed)
            if UPGRADE_OFF_WORDS
                .iter()
                .any(|w| typed.eq_ignore_ascii_case(w)) =>
        {
            0
        }
        Some(typed) => match typed.parse::<u64>() {
            Ok(n) if n == 0 || n >= interval.min => n,
            parsed => {
                let off = either(&[&["0"], &UPGRADE_OFF_WORDS[..]].concat());
                let (start, max) = match parsed {
                    Err(_) if all_digits(&typed) => (
                        format!("{TOO_LARGE} "),
                        Some(interval.max.unwrap_or(u64::LARGEST)),
                    ),
                    _ => (String::new(), interval.max),
                };
                let range = range_text(interval.min, max);
                f.refuse(
                    "upgrade_interval_secs",
                    format!(
                        "{start}Type {off} to turn the upgrade engine off, or a whole number of \
                         seconds, {range}."
                    ),
                );
                interval.default
            }
        },
    };
    let budget = UPGRADE_BUDGET_PER_TICK;
    let upgrade_budget_per_tick = match f.text("upgrade_budget_per_tick") {
        None => None,
        Some(typed) => match typed.parse::<u64>().ok().filter(|n| budget.contains(n)) {
            Some(n) => u32::try_from(n).ok(),
            None => {
                let range = range_text(budget.start(), Some(budget.end()));
                f.refuse(
                    "upgrade_budget_per_tick",
                    format!("Leave it blank for no limit, or type a whole number, {range}."),
                );
                None
            }
        },
    };
    let upgrade_idle_secs = f.number("upgrade_idle_secs", UPGRADE_IDLE_SECS, Unit::Seconds);
    let dedup_remove_duplicates = f.switch("dedup_remove_duplicates");
    f.finish(UpgradeSettings {
        upgrade_interval_secs,
        upgrade_budget_per_tick,
        upgrade_idle_secs,
        dedup_remove_duplicates,
    })
}

/// The advanced group a form holds: the four intervals, the two acquisition timeouts,
/// `max_acquire_attempts` and `cdn_first_read_mb`, each within its `config::Limits`.
pub fn advanced_from_form(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<AdvancedSettings, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let advanced = AdvancedSettings {
        scan_interval_secs: f.number("scan_interval_secs", SCAN_INTERVAL_SECS, Unit::Seconds),
        watchlist_sync_interval_secs: f.number(
            "watchlist_sync_interval_secs",
            WATCHLIST_SYNC_INTERVAL_SECS,
            Unit::Seconds,
        ),
        episode_check_interval_secs: f.number(
            "episode_check_interval_secs",
            EPISODE_CHECK_INTERVAL_SECS,
            Unit::Seconds,
        ),
        jellyfin_sync_interval_secs: f.number(
            "jellyfin_sync_interval_secs",
            JELLYFIN_SYNC_INTERVAL_SECS,
            Unit::Seconds,
        ),
        stall_timeout_secs: f.number("stall_timeout_secs", STALL_TIMEOUT_SECS, Unit::Seconds),
        acquire_dead_timeout_secs: f.number(
            "acquire_dead_timeout_secs",
            ACQUIRE_DEAD_TIMEOUT_SECS,
            Unit::Seconds,
        ),
        max_acquire_attempts: f.number("max_acquire_attempts", MAX_ACQUIRE_ATTEMPTS, Unit::Count),
        cdn_first_read_mb: f.number("cdn_first_read_mb", CDN_FIRST_READ_MB, Unit::Megabytes),
    };
    f.finish(advanced)
}

/// The two switches that delete (rule 9). A save that turns one on needs the admin's tick that
/// they have read what it deletes; one that leaves it on, or turns it off, needs none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletingSwitch {
    /// The upgrade engine, on while `upgrade_interval_secs` is not 0.
    UpgradeEngine,
    /// `dedup_remove_duplicates`.
    RemoveDuplicates,
}

impl DeletingSwitch {
    pub const ALL: [DeletingSwitch; 2] = [
        DeletingSwitch::UpgradeEngine,
        DeletingSwitch::RemoveDuplicates,
    ];

    /// The upgrades field that turns the switch on: for the upgrade engine, its interval.
    pub fn field(self) -> &'static str {
        match self {
            DeletingSwitch::UpgradeEngine => "upgrade_interval_secs",
            DeletingSwitch::RemoveDuplicates => "dedup_remove_duplicates",
        }
    }

    /// Whether the switch is on in `upgrades`.
    pub fn is_on(self, upgrades: &UpgradeSettings) -> bool {
        match self {
            DeletingSwitch::UpgradeEngine => upgrades.upgrade_interval_secs != 0,
            DeletingSwitch::RemoveDuplicates => upgrades.dedup_remove_duplicates,
        }
    }
}

/// The switches that delete which `new` turns on: off in `old`, the stored values, and on in
/// `new`, in the order of [`DeletingSwitch::ALL`].
pub fn switches_turned_on(old: &UpgradeSettings, new: &UpgradeSettings) -> Vec<DeletingSwitch> {
    DeletingSwitch::ALL
        .into_iter()
        .filter(|switch| !switch.is_on(old) && switch.is_on(new))
        .collect()
}

/// Rule 9's tick: the switches `new` turns on ([`switches_turned_on`] from `old`, the stored
/// values) whose tick `ticked` says the admin did not give. A save is refused for each of them,
/// and goes through when there are none.
pub fn unticked(
    old: &UpgradeSettings,
    new: &UpgradeSettings,
    ticked: &dyn Fn(DeletingSwitch) -> bool,
) -> Vec<DeletingSwitch> {
    switches_turned_on(old, new)
        .into_iter()
        .filter(|switch| !ticked(*switch))
        .collect()
}

// ── the connection forms ─────────────────────────────────────────────────────

// The provider, TMDB and Jellyfin forms of the Settings page. A secret (the token, the TMDB key,
// the Jellyfin key, the release search address and its proxy) is never drawn back into its field
// (rule 8), so a blank secret field keeps the stored value, and an optional one has a clear box of
// its own. The functions here read a form and apply it to the record's values; testing a
// connection, and deciding whether it is a move, is the page's (`connections.rs`).

/// The provider choices the page offers: the record's spelling, and the name the page shows.
pub const PROVIDER_CHOICES: [(&str, &str); 2] = [(REALDEBRID, "Real-Debrid"), (TORBOX, "TorBox")];

/// The name the page shows for `kind`.
pub fn provider_label(kind: ProviderKind) -> &'static str {
    let name = provider_name(kind);
    PROVIDER_CHOICES
        .iter()
        .find(|(choice, _)| *choice == name)
        .map_or(name, |(_, label)| label)
}

/// What a form does to an optional secret the record holds: keep it (a blank field), clear it
/// (its clear box ticked) or set the value typed. Its `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretEdit {
    Keep,
    Clear,
    Set(String),
}

impl std::fmt::Debug for SecretEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretEdit::Keep => f.write_str("Keep"),
            SecretEdit::Clear => f.write_str("Clear"),
            SecretEdit::Set(_) => f.write_str("Set(<redacted>)"),
        }
    }
}

impl SecretEdit {
    /// The value `old` becomes.
    fn applied_to(&self, old: &Option<String>) -> Option<String> {
        match self {
            SecretEdit::Keep => old.clone(),
            SecretEdit::Clear => None,
            SecretEdit::Set(value) => Some(value.clone()),
        }
    }
}

/// The provider group a form holds, before it is applied to the record ([`DebridForm::apply`]):
/// `provider` (one of [`PROVIDER_CHOICES`], or none chosen), the typed `token` (`None` for a blank
/// field), the release search address and its proxy (each with its clear box,
/// `scraper_addon_url_clear` and `scraper_proxy_url_clear`), and `scraper_min_interval_ms`
/// (`config::SCRAPER_MIN_INTERVAL_MS`). Its `Debug` shows no secret.
#[derive(Clone, PartialEq, Eq)]
pub struct DebridForm {
    pub provider: Option<ProviderKind>,
    pub token: Option<String>,
    pub scraper_addon_url: SecretEdit,
    pub scraper_proxy_url: SecretEdit,
    pub scraper_min_interval_ms: u64,
}

impl std::fmt::Debug for DebridForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DebridForm")
            .field("provider", &self.provider)
            .field("token", &redacted(&self.token))
            .field("scraper_addon_url", &self.scraper_addon_url)
            .field("scraper_proxy_url", &self.scraper_proxy_url)
            .field("scraper_min_interval_ms", &self.scraper_min_interval_ms)
            .finish()
    }
}

/// What the provider field refuses with.
const CHOOSE_PROVIDER: &str = "Choose Real-Debrid or TorBox.";

/// An optional secret the form sends as the field `field` and the clear box `clear`: a ticked box
/// clears it whatever is typed, a blank field keeps it, and anything else, trimmed, is set.
fn secret_edit(f: &mut FormFields<'_>, field: &str, clear: &'static str) -> SecretEdit {
    if f.switch(clear) {
        SecretEdit::Clear
    } else {
        f.text(field).map_or(SecretEdit::Keep, SecretEdit::Set)
    }
}

/// The provider group a form holds ([`DebridForm`]). A provider this build does not know is
/// refused, and so is an interval outside `config::SCRAPER_MIN_INTERVAL_MS`.
pub fn debrid_from_form(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<DebridForm, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let provider = match f.text("provider") {
        None => None,
        Some(typed) => match provider_kind(&typed) {
            Some(kind) => Some(kind),
            None => {
                f.refuse("provider", CHOOSE_PROVIDER.to_string());
                None
            }
        },
    };
    let token = f.text("token");
    let scraper_addon_url = secret_edit(&mut f, "scraper_addon_url", "scraper_addon_url_clear");
    let scraper_proxy_url = secret_edit(&mut f, "scraper_proxy_url", "scraper_proxy_url_clear");
    let scraper_min_interval_ms = f.number(
        "scraper_min_interval_ms",
        SCRAPER_MIN_INTERVAL_MS,
        Unit::Milliseconds,
    );
    f.finish(DebridForm {
        provider,
        token,
        scraper_addon_url,
        scraper_proxy_url,
        scraper_min_interval_ms,
    })
}

/// Whether `address` is an https address. A proxy sees no more than the host of a request to one,
/// which goes through a tunnel, and sees the whole of any other.
fn is_https(address: &str) -> bool {
    reqwest::Url::parse(address.trim()).is_ok_and(|url| url.scheme() == "https")
}

/// How the address field refuses an address that cannot be used.
const ADDRESS_FORM: &str =
    "Type an http or https address, such as https://addon.example/manifest.json, or tick Clear.";

/// How the proxy field refuses a proxy address that cannot be used.
const PROXY_FORM: &str = "Type an http or https proxy address, such as \
     http://user:password@host:3128, or tick Clear. A socks proxy cannot be used.";

impl DebridForm {
    /// The record's debrid values once this form is applied to `old`, the values stored now, or
    /// every refusal the form meets against them. The token is kept while blank, and a token typed
    /// needs a provider chosen. Choosing another provider than `old` names needs its token typed,
    /// since the stored token belongs to the old one; with no token anywhere and none chosen, the
    /// provider stays as it is. While an address is stored, a new token or provider needs the
    /// address typed again or cleared, since the address can hold the old token (rule 15), and so
    /// does a new proxy, other than none, while the address kept is not an https one, since the new
    /// proxy would see it in full. The
    /// address and the proxy the record would hold, typed or kept, are checked for form by the
    /// code that builds the release search from them (`scraper::check_search_address`,
    /// `scraper::build_http_client`, rule 13), and no message repeats either.
    pub fn apply(&self, old: &DebridSettings) -> Result<DebridSettings, Vec<FieldError>> {
        let mut refused = Vec::new();
        let old_kind = old.provider.as_deref().and_then(provider_kind);
        let old_token = non_blank(old.token.as_deref());
        let (provider, token) = match (&self.token, self.provider) {
            (Some(_), None) => {
                refused.push(FieldError {
                    field: "provider",
                    message: CHOOSE_PROVIDER.to_string(),
                });
                (old.provider.clone(), old.token.clone())
            }
            (Some(token), Some(kind)) => {
                (Some(provider_name(kind).to_string()), Some(token.clone()))
            }
            (None, None) => (old.provider.clone(), old.token.clone()),
            (None, Some(kind)) if old_kind == Some(kind) => {
                (old.provider.clone(), old.token.clone())
            }
            (None, Some(kind)) => {
                let label = provider_label(kind);
                let message = if old_token.is_some() {
                    format!(
                        "Type the {label} token. The token that is set is for another debrid \
                         service."
                    )
                } else {
                    format!("Type the {label} token.")
                };
                refused.push(FieldError {
                    field: "token",
                    message,
                });
                (old.provider.clone(), old.token.clone())
            }
        };
        let new_token = provider != old.provider || non_blank(token.as_deref()) != old_token;
        if new_token
            && old.scraper_addon_url.is_some()
            && self.scraper_addon_url == SecretEdit::Keep
        {
            refused.push(FieldError {
                field: "scraper_addon_url",
                message: "The address can hold the old token, so a new token needs the address \
                          typed again, or Clear ticked."
                    .to_string(),
            });
        }
        let scraper_addon_url = self.scraper_addon_url.applied_to(&old.scraper_addon_url);
        let scraper_proxy_url = self.scraper_proxy_url.applied_to(&old.scraper_proxy_url);
        let new_proxy = scraper_proxy_url.is_some() && scraper_proxy_url != old.scraper_proxy_url;
        let plain_address_kept = self.scraper_addon_url == SecretEdit::Keep
            && old
                .scraper_addon_url
                .as_deref()
                .is_some_and(|address| !is_https(address));
        if new_proxy
            && plain_address_kept
            && !refused.iter().any(|e| e.field == "scraper_addon_url")
        {
            refused.push(FieldError {
                field: "scraper_addon_url",
                message: "The address is not an https address, so a new proxy would see it in \
                          full: a new proxy needs the address typed again, or Clear ticked."
                    .to_string(),
            });
        }
        let kept = |edit: &SecretEdit, sentence: &str, form: &str| match edit {
            SecretEdit::Keep => format!("{sentence} {form}"),
            _ => form.to_string(),
        };
        let addon_refused = refused.iter().any(|e| e.field == "scraper_addon_url");
        if let Some(address) = &scraper_addon_url {
            if !addon_refused && crate::scraper::check_search_address(address).is_err() {
                refused.push(FieldError {
                    field: "scraper_addon_url",
                    message: kept(
                        &self.scraper_addon_url,
                        "The address that is set cannot be used.",
                        ADDRESS_FORM,
                    ),
                });
            }
        }
        if let Some(proxy) = &scraper_proxy_url {
            if crate::scraper::build_http_client(Some(proxy)).is_err() {
                refused.push(FieldError {
                    field: "scraper_proxy_url",
                    message: kept(
                        &self.scraper_proxy_url,
                        "The proxy address that is set cannot be used.",
                        PROXY_FORM,
                    ),
                });
            }
        }
        if !refused.is_empty() {
            return Err(refused);
        }
        Ok(DebridSettings {
            provider,
            token,
            scraper_addon_url,
            scraper_proxy_url,
            scraper_min_interval_ms: self.scraper_min_interval_ms,
        })
    }
}

/// The TMDB key a form holds (`tmdb_api_key`), trimmed, or `None` for a blank field, which keeps
/// the stored key. The key has no clear: the service needs one.
pub fn tmdb_from_form(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    non_blank(get("tmdb_api_key").as_deref())
}

/// The Jellyfin group a form holds: a clear (`jellyfin_clear` ticked), or the address
/// (`jellyfin_url`), the key (`jellyfin_api_key`, `None` for a blank field, which keeps the stored
/// one) and the folder Jellyfin finds the library in (`jellyfin_rclone_mount_path`), each trimmed.
/// The address and the folder are drawn with their stored values, so a blank one is blank. Its
/// `Debug` shows no key.
#[derive(Clone, PartialEq, Eq)]
pub enum JellyfinForm {
    Clear,
    Set {
        url: Option<String>,
        api_key: Option<String>,
        rclone_mount_path: Option<String>,
    },
}

impl std::fmt::Debug for JellyfinForm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JellyfinForm::Clear => f.write_str("Clear"),
            JellyfinForm::Set {
                url,
                api_key,
                rclone_mount_path,
            } => f
                .debug_struct("Set")
                .field("url", url)
                .field("api_key", &redacted(api_key))
                .field("rclone_mount_path", rclone_mount_path)
                .finish(),
        }
    }
}

/// The Jellyfin group a form holds ([`JellyfinForm`]).
pub fn jellyfin_from_form(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<JellyfinForm, Vec<FieldError>> {
    let mut f = FormFields::new(get);
    let clear = f.switch("jellyfin_clear");
    let form = if clear {
        JellyfinForm::Clear
    } else {
        JellyfinForm::Set {
            url: f.text("jellyfin_url"),
            api_key: f.text("jellyfin_api_key"),
            rclone_mount_path: f.text("jellyfin_rclone_mount_path"),
        }
    };
    f.finish(form)
}

impl JellyfinForm {
    /// The record's Jellyfin values once this form is applied to `old`, the values stored now: none
    /// for a clear, or the values sent, the key kept while blank. Values that are the record's as
    /// they are go through, even a record holding two of the three; otherwise each missing value is
    /// refused, since Jellyfin needs all three. An address other than the stored one, as text, with
    /// the key left blank is refused too (rule 16): the stored key would otherwise be sent to the
    /// new address.
    pub fn apply(&self, old: &JellyfinSettings) -> Result<JellyfinSettings, Vec<FieldError>> {
        let JellyfinForm::Set {
            url,
            api_key,
            rclone_mount_path,
        } = self
        else {
            return Ok(JellyfinSettings::default());
        };
        let new = JellyfinSettings {
            url: url.clone(),
            api_key: api_key.clone().or_else(|| old.api_key.clone()),
            rclone_mount_path: rclone_mount_path.clone(),
        };
        if new == *old {
            return Ok(new);
        }
        let mut refused: Vec<FieldError> = [
            (
                "jellyfin_url",
                &new.url,
                "Type Jellyfin's address, such as http://jellyfin:8096. To stop using Jellyfin, \
                 tick Clear instead.",
            ),
            (
                "jellyfin_api_key",
                &new.api_key,
                "Type an API key from Jellyfin's dashboard.",
            ),
            (
                "jellyfin_rclone_mount_path",
                &new.rclone_mount_path,
                "Type the folder Jellyfin finds the library in, such as /media.",
            ),
        ]
        .into_iter()
        .filter(|(_, value, _)| non_blank(value.as_deref()).is_none())
        .map(|(field, _, message)| FieldError {
            field,
            message: message.to_string(),
        })
        .collect();
        let new_address = new.url.is_some() && new.url != old.url;
        if new_address && api_key.is_none() && new.api_key.is_some() {
            refused.push(FieldError {
                field: "jellyfin_api_key",
                message: "Type the key again: the key that is set would otherwise be sent to the \
                          new address."
                    .to_string(),
            });
        }
        if refused.is_empty() {
            Ok(new)
        } else {
            Err(refused)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AcquisitionConfig, AudioReq, JellyfinConfig, MaxResolution, QualityPrefs, SubReq,
        UpgradeConfig, WatchlistConfig,
    };
    use crate::jellyfin_client::JellyfinClient;
    use crate::provider::ProviderKind;
    use crate::vfs::EpisodeNames;

    /// A lookup over `pairs`, as the process environment would answer it.
    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        }
    }

    /// The record `pairs` seed.
    fn seeded(pairs: &[(&str, &str)]) -> Settings {
        Settings::seed(&env(pairs)).expect("the environment seeds a record")
    }

    /// The environment-only values `pairs` give, as `EnvOnly::from_env` reads them.
    fn env_only(pairs: &[(&str, &str)]) -> EnvOnly {
        let get = env(pairs);
        EnvOnly::from_parts(
            get("DB_PATH"),
            get("PORT"),
            get("UI_ALLOWED_HOSTS"),
            get("RESET_PASSWORD_USER"),
            get("RESET_PASSWORD"),
        )
    }

    #[test]
    fn seed_from_an_empty_environment_gives_every_default() {
        let s = Settings::seed(&|_| None).unwrap();
        let d = &s.debrid;
        assert_eq!((d.provider.as_deref(), d.token.as_deref()), (None, None));
        assert_eq!(d.scraper_addon_url, None);
        assert_eq!(d.scraper_proxy_url, None);
        assert_eq!(d.scraper_min_interval_ms, 1000);
        assert_eq!(s.tmdb.api_key, None);
        assert_eq!(s.jellyfin, JellyfinSettings::default());
        assert_eq!(s.jellyfin.url, None);
        let q = &s.quality;
        assert_eq!(q.max_resolution, "1080p");
        assert_eq!(q.audio_language, "original");
        assert_eq!(q.subtitle_language, "none");
        assert!(q.prefer_hevc);
        assert!(!q.prefer_hdr);
        let l = &s.library;
        assert_eq!(l.removal_delay_secs, 604_800);
        assert_eq!(l.fetch_budget_per_run, 60);
        assert_eq!(l.episode_file_names, "canonical");
        let u = &s.upgrades;
        assert_eq!(u.upgrade_interval_secs, 86_400);
        assert_eq!(u.upgrade_budget_per_tick, None);
        assert_eq!(u.upgrade_idle_secs, 300);
        assert!(
            u.dedup_remove_duplicates,
            "removing duplicates is on by default, the one default that changed"
        );
        let a = &s.advanced;
        assert_eq!(a.scan_interval_secs, 60);
        assert_eq!(a.watchlist_sync_interval_secs, 900);
        assert_eq!(a.episode_check_interval_secs, 3600);
        assert_eq!(a.jellyfin_sync_interval_secs, 300);
        assert_eq!(a.stall_timeout_secs, 86_400);
        assert_eq!(a.acquire_dead_timeout_secs, 600);
        assert_eq!(a.max_acquire_attempts, 5);
        assert_eq!(a.cdn_first_read_mb, 8);
        assert_eq!(s.identity, Identity::default());
        assert_eq!(
            s,
            Settings::default(),
            "the defaults are what an empty environment seeds"
        );
    }

    #[test]
    fn seed_keeps_a_dedup_switch_the_environment_set() {
        for (raw, on) in [
            ("false", false),
            ("true", true),
            ("off", false),
            (" 1 ", true),
        ] {
            let s = seeded(&[("DEDUP_REMOVE_DUPLICATES", raw)]);
            assert_eq!(s.upgrades.dedup_remove_duplicates, on, "{raw:?}");
        }
        // A1-I1 of the final review: a value that is set and is no boolean word seeds off, the dry
        // run the builds before the changed default fell back to, with a warning that says so
        // (rules 4 and 5). Only an unset or blank value seeds the new default, on.
        for raw in ["flase", "dry-run", "disabled", "n"] {
            let logs = crate::test_log::capture(tracing::Level::WARN, || {
                let s = seeded(&[("DEDUP_REMOVE_DUPLICATES", raw)]);
                assert!(!s.upgrades.dedup_remove_duplicates, "{raw:?}");
            });
            assert!(
                logs.contains(&format!(
                    "Invalid DEDUP_REMOVE_DUPLICATES value '{raw}', falling back to false"
                )),
                "{logs}"
            );
        }
        for raw in ["", "   "] {
            let s = seeded(&[("DEDUP_REMOVE_DUPLICATES", raw)]);
            assert!(s.upgrades.dedup_remove_duplicates, "{raw:?}");
        }
        assert!(seeded(&[]).upgrades.dedup_remove_duplicates);
    }

    /// A1-I1 of the final review: the warning about values that differ from the record reads the
    /// variable as the seed does, so a word that is no boolean stands for off. A record holding off
    /// is not named for it, and one holding on is.
    #[test]
    fn env_differing_reads_a_dedup_word_that_is_no_boolean_as_off() {
        let lookup = |name: &str| (name == "DEDUP_REMOVE_DUPLICATES").then(|| "flase".to_string());
        let mut stored = Settings::default();
        stored.upgrades.dedup_remove_duplicates = false;
        assert!(env_differing(&stored, &lookup).is_empty());
        stored.upgrades.dedup_remove_duplicates = true;
        assert_eq!(env_differing(&stored, &lookup), ["DEDUP_REMOVE_DUPLICATES"]);
    }

    /// Rule 26 of the points design: a value still set for the switch that is gone seeds nothing and
    /// differs from nothing, and a record that still holds it reads like one that does not. A record
    /// this build writes reads in the build before, which takes a missing field for off.
    #[test]
    fn a_value_left_of_the_switch_for_copies_above_the_limit_is_ignored() {
        let left = ("ALLOW_RESOLUTION_DOWNGRADE", "true");
        assert_eq!(seeded(&[left]), seeded(&[]));
        let u = seeded(&[("DEDUP_REMOVE_DUPLICATES", "no"), left]).upgrades;
        assert!(!u.dedup_remove_duplicates);
        assert!(env_differing(&Settings::default(), &env(&[left])).is_empty());
        let mut stored = Settings::default();
        stored.upgrades.dedup_remove_duplicates = false;
        for was in [false, true] {
            let mut json = serde_json::to_value(&stored).unwrap();
            let upgrades = json["upgrades"].as_object_mut().unwrap();
            assert!(!upgrades.contains_key("allow_resolution_downgrade"));
            upgrades.insert("allow_resolution_downgrade".into(), was.into());
            let read = serde_json::from_value::<Settings>(json).unwrap();
            assert_eq!(read, stored, "{was}");
        }
    }

    /// Every moved variable is read as the old `Config::from_env` read it: trimmed, blank as
    /// unset, a value outside a limit clamped, one the parser does not take replaced by the
    /// default, an off-word read as off. Text keeps the form the variable takes.
    #[test]
    fn seed_reads_each_moved_variable_as_the_old_parser_did() {
        let covered = std::cell::RefCell::new(Vec::new());
        let seed = |name: &'static str, value: &'static str| {
            covered.borrow_mut().push(name);
            seeded(&[(name, value)])
        };

        let d = seed("RD_API_TOKEN", " rd-tok ").debrid;
        assert_eq!(
            (d.provider.as_deref(), d.token.as_deref()),
            (Some("realdebrid"), Some("rd-tok"))
        );
        let d = seed("TORBOX_API_KEY", "tb-tok").debrid;
        assert_eq!(
            (d.provider.as_deref(), d.token.as_deref()),
            (Some("torbox"), Some("tb-tok"))
        );
        assert_eq!(
            seed("SCRAPER_ADDON_URL", " https://addon.example/x ")
                .debrid
                .scraper_addon_url
                .as_deref(),
            Some("https://addon.example/x")
        );
        assert_eq!(
            seed("SCRAPER_ADDON_URL", "  ").debrid.scraper_addon_url,
            None
        );
        assert_eq!(
            seed("SCRAPER_PROXY_URL", " http://u:p@proxy.example:3128 ")
                .debrid
                .scraper_proxy_url
                .as_deref(),
            Some("http://u:p@proxy.example:3128")
        );
        assert_eq!(
            seed("SCRAPER_MIN_INTERVAL_MS", "0")
                .debrid
                .scraper_min_interval_ms,
            100
        );
        assert_eq!(
            seed("SCRAPER_MIN_INTERVAL_MS", "600000")
                .debrid
                .scraper_min_interval_ms,
            60_000
        );
        assert_eq!(
            seed("TMDB_API_KEY", " tmdb-key ").tmdb.api_key.as_deref(),
            Some("tmdb-key")
        );
        assert_eq!(
            seed("JELLYFIN_URL", " http://jellyfin:8096 ")
                .jellyfin
                .url
                .as_deref(),
            Some("http://jellyfin:8096")
        );
        assert_eq!(
            seed("JELLYFIN_API_KEY", "jf-key")
                .jellyfin
                .api_key
                .as_deref(),
            Some("jf-key")
        );
        assert_eq!(
            seed("JELLYFIN_RCLONE_MOUNT_PATH", "/media")
                .jellyfin
                .rclone_mount_path
                .as_deref(),
            Some("/media")
        );
        assert_eq!(
            seed("MAX_RESOLUTION", "banana").quality.max_resolution,
            "1080p"
        );
        assert_eq!(seed("MAX_RESOLUTION", "4K").quality.max_resolution, "2160p");
        assert_eq!(seed("MAX_RESOLUTION", "720").quality.max_resolution, "720p");
        assert_eq!(seed("AUDIO_LANGUAGE", "ENG").quality.audio_language, "eng");
        assert_eq!(
            seed("AUDIO_LANGUAGE", "english").quality.audio_language,
            "original"
        );
        assert_eq!(
            seed("SUBTITLE_LANGUAGE", "off").quality.subtitle_language,
            "none"
        );
        assert_eq!(
            seed("SUBTITLE_LANGUAGE", "EN").quality.subtitle_language,
            "en"
        );
        assert!(!seed("PREFER_HEVC", "no").quality.prefer_hevc);
        assert!(seed("PREFER_HDR", "yes").quality.prefer_hdr);
        assert_eq!(
            seed("REMOVAL_DELAY_SECS", "0").library.removal_delay_secs,
            0
        );
        assert_eq!(
            seed("REMOVAL_DELAY_SECS", "a week")
                .library
                .removal_delay_secs,
            604_800
        );
        assert_eq!(
            seed("FETCH_BUDGET_PER_RUN", "0")
                .library
                .fetch_budget_per_run,
            1
        );
        assert_eq!(
            seed("EPISODE_FILE_NAMES", " Original ")
                .library
                .episode_file_names,
            "original"
        );
        assert_eq!(
            seed("EPISODE_FILE_NAMES", "scene")
                .library
                .episode_file_names,
            "canonical"
        );
        assert_eq!(
            seed("UPGRADE_INTERVAL_SECS", "off")
                .upgrades
                .upgrade_interval_secs,
            0
        );
        assert_eq!(
            seed("UPGRADE_INTERVAL_SECS", "60")
                .upgrades
                .upgrade_interval_secs,
            600
        );
        assert_eq!(
            seed("UPGRADE_BUDGET_PER_TICK", "0")
                .upgrades
                .upgrade_budget_per_tick,
            Some(1)
        );
        assert_eq!(
            seed("UPGRADE_BUDGET_PER_TICK", "abc")
                .upgrades
                .upgrade_budget_per_tick,
            None
        );
        assert_eq!(
            seed("UPGRADE_IDLE_SECS", "5").upgrades.upgrade_idle_secs,
            30
        );
        assert!(
            !seed("DEDUP_REMOVE_DUPLICATES", "no")
                .upgrades
                .dedup_remove_duplicates
        );
        assert_eq!(
            seed("SCAN_INTERVAL_SECS", "1").advanced.scan_interval_secs,
            10
        );
        assert_eq!(
            seed("WATCHLIST_SYNC_INTERVAL_SECS", "5")
                .advanced
                .watchlist_sync_interval_secs,
            60
        );
        assert_eq!(
            seed("EPISODE_CHECK_INTERVAL_SECS", "5")
                .advanced
                .episode_check_interval_secs,
            300
        );
        assert_eq!(
            seed("JELLYFIN_SYNC_INTERVAL_SECS", "5")
                .advanced
                .jellyfin_sync_interval_secs,
            60
        );
        // The stall timeout's floor is an hour, so the old default of 1800 is raised to it too.
        for under in ["0", "1800"] {
            assert_eq!(
                seed("STALL_TIMEOUT_SECS", under)
                    .advanced
                    .stall_timeout_secs,
                3600,
                "{under}"
            );
        }
        assert_eq!(
            seed("MAX_ACQUIRE_ATTEMPTS", "0")
                .advanced
                .max_acquire_attempts,
            1
        );
        assert_eq!(
            seed("ACQUIRE_DEAD_TIMEOUT_SECS", "10m")
                .advanced
                .acquire_dead_timeout_secs,
            600
        );
        assert_eq!(
            seed("ACQUIRE_DEAD_TIMEOUT_SECS", "30")
                .advanced
                .acquire_dead_timeout_secs,
            120
        );
        assert_eq!(
            seed("CDN_FIRST_READ_MB", "12").advanced.cdn_first_read_mb,
            12,
            "megabytes are kept as megabytes"
        );
        assert_eq!(
            seed("CDN_FIRST_READ_MB", "999").advanced.cdn_first_read_mb,
            16
        );

        let covered = covered.into_inner();
        let missed: Vec<&str> = MOVED.into_iter().filter(|n| !covered.contains(n)).collect();
        assert!(missed.is_empty(), "no case for {missed:?}");
    }

    #[test]
    fn seed_stops_on_a_contradictory_environment() {
        let both = Settings::seed(&env(&[
            ("RD_API_TOKEN", "rd-SECRET-tok"),
            ("TORBOX_API_KEY", "tb-SECRET-tok"),
        ]))
        .unwrap_err()
        .to_string();
        assert_eq!(
            both,
            "Invalid configuration: Set only one of RD_API_TOKEN or TORBOX_API_KEY, not both"
        );
        assert!(!both.contains("SECRET"), "{both}");
        for proxy in ["socks5://x", "socks5://user:SECRETpw@proxy.example:1080"] {
            let e = Settings::seed(&env(&[("SCRAPER_PROXY_URL", proxy)]))
                .unwrap_err()
                .to_string();
            assert_eq!(
                e,
                "Invalid configuration: SCRAPER_PROXY_URL must be an http(s) proxy URL like \
                 http://[user:pass@]host:port (socks is not supported)"
            );
            assert!(!e.contains(proxy), "{e}");
            assert!(
                !e.contains("SECRETpw") && !e.contains("proxy.example"),
                "{e}"
            );
        }
    }

    #[test]
    fn seed_without_a_token_or_a_tmdb_key_is_not_an_error() {
        let s = seeded(&[("SCAN_INTERVAL_SECS", "120")]);
        assert_eq!((s.debrid.provider, s.debrid.token), (None, None));
        assert_eq!(s.tmdb.api_key, None);
        assert_eq!(s.advanced.scan_interval_secs, 120);
        let s = seeded(&[
            ("RD_API_TOKEN", "  "),
            ("TORBOX_API_KEY", ""),
            ("TMDB_API_KEY", " "),
        ]);
        assert_eq!((s.debrid.provider, s.debrid.token), (None, None));
        assert_eq!(s.tmdb.api_key, None);
        let s = seeded(&[("TORBOX_API_KEY", "tb-tok")]);
        assert_eq!(s.debrid.provider.as_deref(), Some("torbox"));
        assert_eq!(s.tmdb.api_key, None);
        let config = s.to_config(&env_only(&[]));
        assert_eq!(
            config.provider,
            Some((ProviderKind::TorBox, "tb-tok".to_string()))
        );
        assert_eq!(config.tmdb_api_key, None);
        assert_eq!(seeded(&[]).to_config(&env_only(&[])).provider, None);
    }

    /// As before, Jellyfin is off unless all three of its values are set. The values that are set
    /// are kept, so the two fixed Jellyfin lines of compose.yml are in the record and do not
    /// differ from it on the next start.
    #[test]
    fn a_jellyfin_group_with_one_value_missing_seeds_no_jellyfin() {
        let compose = [
            ("JELLYFIN_URL", "http://jellyfin:8096"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
        ];
        let s = seeded(&compose);
        assert_eq!(s.jellyfin.url.as_deref(), Some("http://jellyfin:8096"));
        assert_eq!(s.jellyfin.api_key, None);
        assert_eq!(s.jellyfin.rclone_mount_path.as_deref(), Some("/media"));
        assert_eq!(s.to_config(&env_only(&[])).jellyfin, None);
        assert!(env_differing(&s, &env(&compose)).is_empty());

        let blank_key = [
            ("JELLYFIN_URL", "http://jellyfin:8096"),
            ("JELLYFIN_API_KEY", "   "),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
        ];
        assert_eq!(seeded(&blank_key).to_config(&env_only(&[])).jellyfin, None);

        let all = [
            ("JELLYFIN_URL", " http://jellyfin:8096 "),
            ("JELLYFIN_API_KEY", "jf-key"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
        ];
        assert_eq!(
            seeded(&all).to_config(&env_only(&[])).jellyfin,
            Some(JellyfinConfig {
                url: "http://jellyfin:8096".into(),
                api_key: "jf-key".into(),
                mount_path: "/media".into(),
            })
        );
    }

    /// A record written before a field existed reads that field as its default, and one written
    /// by a later build reads with the fields this build does not know left out.
    #[test]
    fn a_record_with_fields_missing_reads_with_their_defaults() {
        let s: Settings = serde_json::from_str(r#"{"quality":{"prefer_hdr":true}}"#).unwrap();
        assert_eq!(
            s,
            Settings {
                quality: QualitySettings {
                    prefer_hdr: true,
                    ..QualitySettings::default()
                },
                points: None,
                ..Settings::default()
            }
        );
        assert!(s.quality.prefer_hdr && s.quality.prefer_hevc);
        assert_eq!(s.quality.max_resolution, "1080p");
        assert_eq!(s.library.removal_delay_secs, 604_800);
        assert!(s.upgrades.dedup_remove_duplicates);
        assert_eq!(s.advanced.cdn_first_read_mb, 8);
        assert_eq!(
            serde_json::from_str::<Settings>("{}").unwrap(),
            Settings {
                points: None,
                ..Settings::default()
            }
        );
        let later: Settings = serde_json::from_str(
            r#"{"quality":{"prefer_hdr":true,"later":1},"later_group":{"x":true}}"#,
        )
        .unwrap();
        assert_eq!(later, s);
        // What is saved reads back the same.
        let full = seeded(&[
            ("TORBOX_API_KEY", "tb-tok"),
            ("UPGRADE_BUDGET_PER_TICK", "40"),
        ]);
        let text = serde_json::to_string(&full).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), full);
    }

    /// The `Config` the old `Config::from_env` built from the environment with all defaults, the
    /// provider and the TMDB key aside.
    fn defaults_from_env(provider: (ProviderKind, &str), tmdb: &str) -> Config {
        Config {
            provider: Some((provider.0, provider.1.to_string())),
            tmdb_api_key: Some(tmdb.to_string()),
            scan_interval_secs: 60,
            db_path: "metadata.db".into(),
            port: 8080,
            acquisition: AcquisitionConfig {
                prefs: QualityPrefs {
                    audio: AudioReq::Original,
                    subtitle: SubReq::None,
                    points: Points::default(),
                },
                stall_timeout_secs: 86_400,
                max_acquire_attempts: 5,
                scraper_addon_url: None,
                scraper_proxy_url: None,
                acquire_dead_timeout_secs: 600,
                scraper_min_interval_ms: 1000,
            },
            watchlist: WatchlistConfig {
                sync_interval_secs: 900,
                episode_check_interval_secs: 3600,
                removal_delay_secs: 604_800,
                fetch_budget_per_run: 60,
                jellyfin_sync_interval_secs: 300,
                ui_allowed_hosts: vec![],
            },
            upgrade: UpgradeConfig {
                interval_secs: 86_400,
                budget_per_tick: None,
                idle_secs: 300,
            },
            dedup_remove_duplicates: false,
            cdn_first_read_bytes: 8 * 1024 * 1024,
            episode_file_names: EpisodeNames::Canonical,
            jellyfin: None,
        }
    }

    /// Compare every field of two configurations; a field added to `Config` fails to compile here
    /// until it is compared. `Config` has no password reset: the old one held it, and the oracle's
    /// value is compared with `EnvOnly`'s instead.
    fn assert_same_config(label: &str, got: &Config, want: &Config) {
        let Config {
            provider,
            tmdb_api_key,
            scan_interval_secs,
            db_path,
            port,
            acquisition,
            watchlist,
            upgrade,
            dedup_remove_duplicates,
            cdn_first_read_bytes,
            episode_file_names,
            jellyfin,
        } = want;
        assert_eq!(&got.provider, provider, "{label}: provider");
        assert_eq!(&got.tmdb_api_key, tmdb_api_key, "{label}: tmdb_api_key");
        assert_eq!(&got.scan_interval_secs, scan_interval_secs, "{label}: scan");
        assert_eq!(&got.db_path, db_path, "{label}: db_path");
        assert_eq!(&got.port, port, "{label}: port");
        let a = &got.acquisition;
        assert_eq!(a.prefs, acquisition.prefs, "{label}: prefs");
        assert_eq!(
            a.stall_timeout_secs, acquisition.stall_timeout_secs,
            "{label}"
        );
        assert_eq!(
            a.max_acquire_attempts, acquisition.max_acquire_attempts,
            "{label}"
        );
        assert_eq!(
            a.scraper_addon_url, acquisition.scraper_addon_url,
            "{label}"
        );
        assert_eq!(
            a.scraper_proxy_url, acquisition.scraper_proxy_url,
            "{label}"
        );
        assert_eq!(
            a.acquire_dead_timeout_secs, acquisition.acquire_dead_timeout_secs,
            "{label}"
        );
        assert_eq!(
            a.scraper_min_interval_ms, acquisition.scraper_min_interval_ms,
            "{label}"
        );
        assert_eq!(&got.acquisition, acquisition, "{label}: acquisition");
        assert_eq!(&got.watchlist, watchlist, "{label}: watchlist");
        assert_eq!(&got.upgrade, upgrade, "{label}: upgrade");
        assert_eq!(
            &got.dedup_remove_duplicates, dedup_remove_duplicates,
            "{label}: dedup"
        );
        assert_eq!(
            &got.cdn_first_read_bytes, cdn_first_read_bytes,
            "{label}: cdn"
        );
        assert_eq!(
            &got.episode_file_names, episode_file_names,
            "{label}: names"
        );
        assert_eq!(&got.jellyfin, jellyfin, "{label}: jellyfin");
    }

    /// For environments the old `Config::from_env` accepted, the configuration built from the
    /// seeded record is the one it built. The expected values were filled in by running the old
    /// `Config::from_env` (and `JellyfinClient::from_env`) over these environments. The one
    /// difference is the default the owner changed: with `DEDUP_REMOVE_DUPLICATES` unset,
    /// removing duplicates is now on.
    #[test]
    fn to_config_of_a_seeded_record_equals_the_config_the_environment_gave() {
        use ProviderKind::{RealDebrid, TorBox};
        const E1: &[(&str, &str)] = &[("TORBOX_API_KEY", "tb-token"), ("TMDB_API_KEY", "tmdb-key")];
        let mut want1 = defaults_from_env((TorBox, "tb-token"), "tmdb-key");
        want1.dedup_remove_duplicates = true; // unset: the changed default

        const E2: &[(&str, &str)] = &[
            ("RD_API_TOKEN", "rd-token"),
            ("TMDB_API_KEY", "tmdb-key"),
            ("SCAN_INTERVAL_SECS", "120"),
            ("DB_PATH", "/data/x.db"),
            ("PORT", "9000"),
            ("CDN_FIRST_READ_MB", "12"),
            ("EPISODE_FILE_NAMES", "original"),
            ("JELLYFIN_URL", "http://jellyfin:8096"),
            ("JELLYFIN_API_KEY", "jf-key"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
            ("MAX_RESOLUTION", "2160"),
            ("AUDIO_LANGUAGE", "eng"),
            ("SUBTITLE_LANGUAGE", "en"),
            ("PREFER_HEVC", "false"),
            ("PREFER_HDR", "true"),
            ("STALL_TIMEOUT_SECS", "7200"),
            ("MAX_ACQUIRE_ATTEMPTS", "3"),
            ("ACQUIRE_DEAD_TIMEOUT_SECS", "300"),
            (
                "SCRAPER_ADDON_URL",
                "https://addon.example/realdebrid=addon-token",
            ),
            ("SCRAPER_PROXY_URL", "http://user:pw@proxy.example:3128"),
            ("SCRAPER_MIN_INTERVAL_MS", "2500"),
            ("DEDUP_REMOVE_DUPLICATES", "false"),
            ("WATCHLIST_SYNC_INTERVAL_SECS", "600"),
            ("EPISODE_CHECK_INTERVAL_SECS", "7200"),
            ("REMOVAL_DELAY_SECS", "0"),
            ("FETCH_BUDGET_PER_RUN", "10"),
            ("JELLYFIN_SYNC_INTERVAL_SECS", "120"),
            ("UI_ALLOWED_HOSTS", "media.example.com:8443"),
            ("RESET_PASSWORD_USER", "Sam"),
            ("RESET_PASSWORD", "n3w-secret-pass"),
            ("UPGRADE_INTERVAL_SECS", "3600"),
            ("UPGRADE_BUDGET_PER_TICK", "40"),
            ("UPGRADE_IDLE_SECS", "600"),
        ];
        let mut want2 = defaults_from_env((RealDebrid, "rd-token"), "tmdb-key");
        want2.scan_interval_secs = 120;
        want2.db_path = "/data/x.db".into();
        want2.port = 9000;
        want2.acquisition = AcquisitionConfig {
            prefs: QualityPrefs {
                audio: AudioReq::Lang("eng".into()),
                subtitle: SubReq::Lang("en".into()),
                points: Points::seeded(false, true, MaxResolution::P2160),
            },
            stall_timeout_secs: 7200,
            max_acquire_attempts: 3,
            scraper_addon_url: Some("https://addon.example/realdebrid=addon-token".into()),
            scraper_proxy_url: Some("http://user:pw@proxy.example:3128".into()),
            acquire_dead_timeout_secs: 300,
            scraper_min_interval_ms: 2500,
        };
        want2.watchlist = WatchlistConfig {
            sync_interval_secs: 600,
            episode_check_interval_secs: 7200,
            removal_delay_secs: 0,
            fetch_budget_per_run: 10,
            jellyfin_sync_interval_secs: 120,
            ui_allowed_hosts: vec!["media.example.com".into()],
        };
        want2.upgrade = UpgradeConfig {
            interval_secs: 3600,
            budget_per_tick: Some(40),
            idle_secs: 600,
        };
        want2.cdn_first_read_bytes = 12 * 1024 * 1024;
        want2.episode_file_names = EpisodeNames::Original;
        want2.jellyfin = Some(JellyfinConfig {
            url: "http://jellyfin:8096".into(),
            api_key: "jf-key".into(),
            mount_path: "/media".into(),
        });

        const E3: &[(&str, &str)] = &[
            ("RD_API_TOKEN", "  "),
            ("TORBOX_API_KEY", " tb-token "),
            ("TMDB_API_KEY", " tmdb-key "),
            ("SCAN_INTERVAL_SECS", "1"),
            ("CDN_FIRST_READ_MB", "999"),
            ("EPISODE_FILE_NAMES", "scene"),
            ("MAX_RESOLUTION", "banana"),
            ("AUDIO_LANGUAGE", "english"),
            ("SUBTITLE_LANGUAGE", "off"),
            ("PREFER_HEVC", "ture"),
            ("PREFER_HDR", "yes"),
            ("STALL_TIMEOUT_SECS", "0"),
            ("MAX_ACQUIRE_ATTEMPTS", "0"),
            ("ACQUIRE_DEAD_TIMEOUT_SECS", "10m"),
            ("SCRAPER_ADDON_URL", "  "),
            ("SCRAPER_PROXY_URL", " "),
            ("SCRAPER_MIN_INTERVAL_MS", "0"),
            ("DEDUP_REMOVE_DUPLICATES", "yes"),
            ("WATCHLIST_SYNC_INTERVAL_SECS", "5"),
            ("EPISODE_CHECK_INTERVAL_SECS", "5"),
            ("REMOVAL_DELAY_SECS", "a week"),
            ("FETCH_BUDGET_PER_RUN", "0"),
            ("JELLYFIN_SYNC_INTERVAL_SECS", "5"),
            ("UPGRADE_INTERVAL_SECS", "off"),
            ("UPGRADE_BUDGET_PER_TICK", "0"),
            ("UPGRADE_IDLE_SECS", "5"),
            ("JELLYFIN_URL", "http://jellyfin:8096"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
            ("PORT", "0"),
            ("DB_PATH", "  "),
            ("UI_ALLOWED_HOSTS", "https://a.example, ok.example"),
            ("RESET_PASSWORD_USER", "Sam"),
        ];
        let mut want3 = defaults_from_env((TorBox, "tb-token"), "tmdb-key");
        want3.scan_interval_secs = 10;
        want3.acquisition.prefs.points = Points::seeded(true, true, MaxResolution::P1080);
        want3.acquisition.stall_timeout_secs = 3600;
        want3.acquisition.max_acquire_attempts = 1;
        want3.acquisition.scraper_min_interval_ms = 100;
        want3.watchlist = WatchlistConfig {
            sync_interval_secs: 60,
            episode_check_interval_secs: 300,
            removal_delay_secs: 604_800,
            fetch_budget_per_run: 1,
            jellyfin_sync_interval_secs: 60,
            ui_allowed_hosts: vec!["ok.example".into()],
        };
        want3.upgrade = UpgradeConfig {
            interval_secs: 0,
            budget_per_tick: Some(1),
            idle_secs: 30,
        };
        want3.dedup_remove_duplicates = true;
        want3.cdn_first_read_bytes = 16 * 1024 * 1024;

        const E4: &[(&str, &str)] = &[
            ("RD_API_TOKEN", "rd-token"),
            ("TMDB_API_KEY", "tmdb-key"),
            ("MAX_RESOLUTION", "4k"),
            ("AUDIO_LANGUAGE", "ENG"),
            ("SUBTITLE_LANGUAGE", "NOR"),
            ("UPGRADE_INTERVAL_SECS", "60"),
            ("UPGRADE_BUDGET_PER_TICK", "abc"),
            ("CDN_FIRST_READ_MB", "1"),
            ("SCAN_INTERVAL_SECS", " 90 "),
            ("SCRAPER_MIN_INTERVAL_MS", "600000"),
            ("JELLYFIN_URL", "jellyfin:8096"),
            ("JELLYFIN_API_KEY", "jf-key"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media/"),
            ("SCRAPER_ADDON_URL", " https://addon.example/manifest.json "),
        ];
        let mut want4 = defaults_from_env((RealDebrid, "rd-token"), "tmdb-key");
        want4.scan_interval_secs = 90;
        want4.acquisition.prefs.points = Points::seeded(true, false, MaxResolution::P2160);
        want4.acquisition.prefs.audio = AudioReq::Lang("eng".into());
        want4.acquisition.prefs.subtitle = SubReq::Lang("nor".into());
        want4.acquisition.scraper_min_interval_ms = 60_000;
        want4.acquisition.scraper_addon_url = Some("https://addon.example/manifest.json".into());
        want4.upgrade.interval_secs = 600;
        want4.dedup_remove_duplicates = true; // unset: the changed default
        want4.cdn_first_read_bytes = 2 * 1024 * 1024;
        want4.jellyfin = Some(JellyfinConfig {
            url: "jellyfin:8096".into(),
            api_key: "jf-key".into(),
            mount_path: "/media/".into(),
        });

        // (environment, the Config it must give, the mount path of the Jellyfin client the old
        // `JellyfinClient::from_env` built, `None` for no client, and the password reset the old
        // `Config` held, which `EnvOnly` holds now)
        const RESET: Option<(&str, &str)> = Some(("Sam", "n3w-secret-pass"));
        let table = [
            ("E1", E1, want1, None, None),
            ("E2", E2, want2, Some("/media"), RESET),
            ("E3", E3, want3, None, None),
            ("E4", E4, want4, None, None),
        ];
        for (label, pairs, want, client, reset) in table {
            let env = env_only(pairs);
            assert_eq!(
                env.password_reset
                    .as_ref()
                    .map(|r| (r.user.as_str(), r.password.as_str())),
                reset,
                "{label}: reset"
            );
            let config = seeded(pairs).to_config(&env);
            assert_same_config(label, &config, &want);
            let built = config
                .jellyfin
                .as_ref()
                .and_then(JellyfinClient::from_config);
            assert_eq!(
                built
                    .as_ref()
                    .map(|c| c.mount_path().to_string())
                    .as_deref(),
                client,
                "{label}: jellyfin client"
            );
        }
    }

    /// A record value outside its variable's limits, one written by hand say, is read as the
    /// variable's parser reads it, so the configuration is always one the environment could give.
    #[test]
    fn to_config_reads_a_value_outside_its_limits_as_its_variable_would() {
        let mut s = Settings::default();
        s.advanced.scan_interval_secs = 1;
        s.advanced.cdn_first_read_mb = 999;
        s.points = None;
        s.quality.max_resolution = "banana".into();
        s.upgrades.upgrade_interval_secs = 60;
        s.upgrades.upgrade_budget_per_tick = Some(0);
        s.debrid.provider = Some("another".into());
        s.debrid.token = Some("tok".into());
        s.tmdb.api_key = Some("  ".into());
        let c = s.to_config(&env_only(&[]));
        assert_eq!(c.scan_interval_secs, 10);
        assert_eq!(c.cdn_first_read_bytes, 16 * 1024 * 1024);
        assert_eq!(c.acquisition.prefs.points.limit(), MaxResolution::P1080);
        assert_eq!(c.upgrade.interval_secs, 600);
        assert_eq!(c.upgrade.budget_per_tick, Some(1));
        assert_eq!(
            c.provider, None,
            "a provider this build does not know is none"
        );
        assert_eq!(c.tmdb_api_key, None, "a blank key is none");
        s.upgrades.upgrade_interval_secs = 0;
        assert!(!s.to_config(&env_only(&[])).upgrade.enabled());
    }

    #[test]
    fn env_set_names_the_moved_variables_set_to_something() {
        let set = env_set(&env(&[
            ("SCAN_INTERVAL_SECS", " 120 "),
            ("RD_API_TOKEN", "  "),
            ("DB_PATH", "/data/x.db"),
            ("TMDB_API_KEY", "k"),
        ]));
        assert_eq!(set, vec!["TMDB_API_KEY", "SCAN_INTERVAL_SECS"]);
        assert!(env_set(&|_| None).is_empty());
    }

    /// Each moved variable, a value it can take and another value it can take.
    const VALUES: [(&str, &str, &str); 29] = [
        ("RD_API_TOKEN", "rd-SECRET-a", "rd-SECRET-b"),
        ("TORBOX_API_KEY", "tb-SECRET-a", "tb-SECRET-b"),
        (
            "SCRAPER_ADDON_URL",
            "https://a.example/realdebrid=SECRET-a",
            "https://b.example/SECRET-b",
        ),
        (
            "SCRAPER_PROXY_URL",
            "http://u:SECRET-a@a.example:3128",
            "http://u:SECRET-b@b.example:3128",
        ),
        ("SCRAPER_MIN_INTERVAL_MS", "2500", "3000"),
        ("TMDB_API_KEY", "tmdb-SECRET-a", "tmdb-SECRET-b"),
        (
            "JELLYFIN_URL",
            "http://a.example:8096",
            "http://b.example:8096",
        ),
        ("JELLYFIN_API_KEY", "jf-SECRET-a", "jf-SECRET-b"),
        ("JELLYFIN_RCLONE_MOUNT_PATH", "/media", "/mnt"),
        ("MAX_RESOLUTION", "720", "2160"),
        ("AUDIO_LANGUAGE", "eng", "fra"),
        ("SUBTITLE_LANGUAGE", "eng", "fra"),
        ("PREFER_HEVC", "false", "true"),
        ("PREFER_HDR", "true", "false"),
        ("REMOVAL_DELAY_SECS", "0", "60"),
        ("FETCH_BUDGET_PER_RUN", "10", "20"),
        ("EPISODE_FILE_NAMES", "original", "canonical"),
        ("UPGRADE_INTERVAL_SECS", "0", "3600"),
        ("UPGRADE_BUDGET_PER_TICK", "40", "50"),
        ("UPGRADE_IDLE_SECS", "600", "60"),
        ("DEDUP_REMOVE_DUPLICATES", "false", "true"),
        ("SCAN_INTERVAL_SECS", "120", "180"),
        ("WATCHLIST_SYNC_INTERVAL_SECS", "600", "1200"),
        ("EPISODE_CHECK_INTERVAL_SECS", "7200", "600"),
        ("JELLYFIN_SYNC_INTERVAL_SECS", "120", "600"),
        ("STALL_TIMEOUT_SECS", "7200", "3600"),
        ("MAX_ACQUIRE_ATTEMPTS", "3", "4"),
        ("ACQUIRE_DEAD_TIMEOUT_SECS", "300", "900"),
        ("CDN_FIRST_READ_MB", "12", "4"),
    ];

    #[test]
    fn env_differing_names_only_the_variables_whose_value_differs() {
        let mut names: Vec<&str> = VALUES.iter().map(|(n, ..)| *n).collect();
        names.sort_unstable();
        let mut moved = MOVED.to_vec();
        moved.sort_unstable();
        assert_eq!(names, moved, "one row per moved variable");

        for (name, value, other) in VALUES {
            // With a Jellyfin connection stored, since the warning leaves the address and the
            // folder out while the record holds none (A1-M3 of the final review). The row's own
            // value comes first, so it is the one seeded.
            let stored = seeded(&[
                (name, value),
                ("JELLYFIN_URL", "http://a.example:8096"),
                ("JELLYFIN_API_KEY", "jf-SECRET-a"),
                ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
            ]);
            assert!(
                env_differing(&stored, &env(&[(name, value)])).is_empty(),
                "{name} set to the stored value"
            );
            let differing = env_differing(&stored, &env(&[(name, other)]));
            // These say only what points a new database starts with, and the record holds points.
            let seeds = ["MAX_RESOLUTION", "PREFER_HEVC", "PREFER_HDR"];
            let named = !seeds.contains(&name);
            let want = Vec::from_iter(named.then_some(name));
            assert_eq!(differing, want, "{name} set to another value");
            assert!(!differing.join(" ").contains("SECRET"));
            assert!(
                env_differing(&stored, &|_| None).is_empty(),
                "{name} unset is never named"
            );
        }

        // A value the parser reads as the stored one is the same value.
        let stored = seeded(&[
            ("EPISODE_FILE_NAMES", "original"),
            ("SCAN_INTERVAL_SECS", "1"),
            ("RD_API_TOKEN", " rd-tok "),
            ("UPGRADE_INTERVAL_SECS", "off"),
        ]);
        let same = env(&[
            ("EPISODE_FILE_NAMES", " Original "),
            ("SCAN_INTERVAL_SECS", "10"),
            ("RD_API_TOKEN", "rd-tok"),
            ("UPGRADE_INTERVAL_SECS", "0"),
        ]);
        assert!(env_differing(&stored, &same).is_empty());

        // The other provider's token differs from the stored one, even with the same text, and
        // both tokens set name the one that is not stored.
        assert_eq!(
            env_differing(&stored, &env(&[("TORBOX_API_KEY", "rd-tok")])),
            vec!["TORBOX_API_KEY"]
        );
        assert_eq!(
            env_differing(
                &stored,
                &env(&[("RD_API_TOKEN", "rd-tok"), ("TORBOX_API_KEY", "tb-tok")])
            ),
            vec!["TORBOX_API_KEY"]
        );
        // Several at once, in the order of `MOVED`.
        assert_eq!(
            env_differing(
                &stored,
                &env(&[("SCAN_INTERVAL_SECS", "120"), ("TMDB_API_KEY", "k")])
            ),
            vec!["TMDB_API_KEY", "SCAN_INTERVAL_SECS"]
        );
    }

    /// A1-M3 of the final review: compose.yml always passes `JELLYFIN_URL` and
    /// `JELLYFIN_RCLONE_MOUNT_PATH`. While the record holds no Jellyfin connection, as after an
    /// admin cleared it on the page, neither is named. The address is compared with a trailing `/`
    /// trimmed, as the Jellyfin client reads it, so the same address saved with one is not named;
    /// another address is.
    #[test]
    fn env_differing_leaves_out_the_fixed_jellyfin_lines_while_no_jellyfin_is_set() {
        let compose = [
            ("JELLYFIN_URL", "http://jellyfin:8096"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
        ];
        let mut cleared = Settings::default();
        cleared.jellyfin.api_key = Some("jf-key".into());
        assert!(env_differing(&cleared, &env(&compose)).is_empty());
        cleared.jellyfin.url = Some("http://other:8096".into());
        cleared.jellyfin.api_key = None;
        cleared.jellyfin.rclone_mount_path = Some("/mnt".into());
        assert!(env_differing(&cleared, &env(&compose)).is_empty());

        let mut set = Settings::default();
        set.jellyfin.url = Some("http://jellyfin:8096/".into());
        set.jellyfin.api_key = Some("jf-key".into());
        set.jellyfin.rclone_mount_path = Some("/media".into());
        assert!(env_differing(&set, &env(&compose)).is_empty());
        set.jellyfin.url = Some("http://jellyfin:8096".into());
        assert!(
            env_differing(&set, &env(&[("JELLYFIN_URL", "http://jellyfin:8096//")])).is_empty()
        );
        set.jellyfin.url = Some("http://elsewhere:8096".into());
        set.jellyfin.rclone_mount_path = Some("/mnt".into());
        assert_eq!(
            env_differing(&set, &env(&compose)),
            ["JELLYFIN_URL", "JELLYFIN_RCLONE_MOUNT_PATH"]
        );
    }

    /// The environment's values are not the ones the service uses, so a value its parser would
    /// warn about is compared without the warning.
    #[test]
    fn env_differing_logs_no_parser_warning() {
        let stored = seeded(&[("SCAN_INTERVAL_SECS", "120")]);
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            assert_eq!(
                env_differing(&stored, &env(&[("SCAN_INTERVAL_SECS", "abc")])),
                vec!["SCAN_INTERVAL_SECS"]
            );
        });
        assert!(logs.is_empty(), "{logs}");
    }

    #[test]
    fn the_start_up_warning_names_the_differing_variables_once() {
        let stored = seeded(&[
            ("SCAN_INTERVAL_SECS", "120"),
            ("TMDB_API_KEY", "tmdb-SECRET"),
        ]);
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            warn_env_differing(
                &stored,
                &env(&[
                    ("SCAN_INTERVAL_SECS", "300"),
                    ("TMDB_API_KEY", "tmdb-SECRET-other"),
                    ("MAX_RESOLUTION", "1080p"),
                ]),
            )
        });
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert!(logs.contains("TMDB_API_KEY, SCAN_INTERVAL_SECS"), "{logs}");
        assert!(logs.contains("Settings page"), "{logs}");
        assert!(!logs.contains("MAX_RESOLUTION"), "{logs}");
        assert!(!logs.contains("SECRET"), "{logs}");
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            warn_env_differing(&stored, &env(&[("SCAN_INTERVAL_SECS", "120")]))
        });
        assert!(logs.is_empty(), "{logs}");
    }

    #[test]
    fn the_debug_of_settings_shows_no_secret() {
        let s = seeded(&[
            ("RD_API_TOKEN", "rd-SECRET-tok"),
            ("TMDB_API_KEY", "tmdb-SECRET-key"),
            ("JELLYFIN_URL", "http://jellyfin:8096"),
            ("JELLYFIN_API_KEY", "jf-SECRET-key"),
            ("JELLYFIN_RCLONE_MOUNT_PATH", "/media"),
            (
                "SCRAPER_ADDON_URL",
                "https://torrentio.strem.fun/realdebrid=SECRET-addon",
            ),
            (
                "SCRAPER_PROXY_URL",
                "http://user:SECRET-pw@proxy.example:3128",
            ),
        ]);
        let shown = format!("{s:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(!shown.contains("proxy.example"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        for plain in ["realdebrid", "http://jellyfin:8096", "/media", "1080p"] {
            assert!(shown.contains(plain), "{plain}: {shown}");
        }
        // What is unset shows as unset.
        let shown = format!("{:?}", Settings::default());
        assert!(!shown.contains("<redacted>"), "{shown}");
    }

    const WITH_A_TOKEN: &[(&str, &str)] =
        &[("TORBOX_API_KEY", "tb-tok"), ("SCAN_INTERVAL_SECS", "120")];

    #[tokio::test]
    async fn a_database_with_no_record_gets_one_from_the_environment() {
        let store = Store::in_memory();
        assert_eq!(load(&store).await.unwrap(), None);
        let s = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap();
        assert_eq!(s, seeded(WITH_A_TOKEN));
        assert_eq!(s.debrid.provider.as_deref(), Some("torbox"));
        assert_eq!(s.advanced.scan_interval_secs, 120);
        assert_eq!(load(&store).await.unwrap(), Some(s));
        assert!(store.raw_ui_setting_row(SETTINGS_KEY).is_some());
    }

    #[tokio::test]
    async fn a_database_with_a_record_ignores_the_environment() {
        let store = Store::in_memory();
        let stored = seeded(WITH_A_TOKEN);
        save(&store, &stored).await.unwrap();
        let before = store.raw_ui_setting_row(SETTINGS_KEY);
        // Even an environment that would stop a seed is not read.
        let other = env(&[
            ("RD_API_TOKEN", "rd-tok"),
            ("TORBOX_API_KEY", "tb-other"),
            ("SCAN_INTERVAL_SECS", "300"),
        ]);
        assert_eq!(load_or_seed(&store, &other).await.unwrap(), stored);
        assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), before);
    }

    /// The `ui_settings` row that says the stored stall timeout has had its one raise.
    const RAISED_ROW: &str = "stall_timeout_raised";

    /// A store holding the record a build before the 24-hour default left: `WITH_A_TOKEN`'s, with
    /// the stall timeout `stall`, and no [`RAISED_ROW`].
    async fn stored_before_the_raise(stall: u64) -> (Store, Settings) {
        let store = Store::in_memory();
        let mut stored = seeded(WITH_A_TOKEN);
        stored.advanced.stall_timeout_secs = stall;
        save(&store, &stored).await.unwrap();
        assert_eq!(store.raw_ui_setting_row(RAISED_ROW), None);
        (store, stored)
    }

    #[tokio::test]
    async fn a_new_database_seeds_24_hours() {
        let store = Store::in_memory();
        let s = load_or_seed(&store, &env(&[])).await.unwrap();
        assert_eq!(s.advanced.stall_timeout_secs, 86_400);
        assert_eq!(load(&store).await.unwrap(), Some(s));
        assert!(store.raw_ui_setting_row(RAISED_ROW).is_some());
    }

    /// Rule 4: the stall timeout now times every copy, a settled one and one added at the debrid
    /// service among them, so a value stored under its old meaning, below 24 hours, is raised to
    /// 24 hours once, the old default and a value an admin chose alike. The raise says so once,
    /// at warn, with the old value and the new.
    #[tokio::test]
    async fn a_stored_value_below_24_hours_is_raised_once() {
        for stall in [60, 600, 1800, 3600, 43_200, 86_399] {
            let (store, stored) = stored_before_the_raise(stall).await;
            let (s, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                load_or_seed(&store, &env(WITH_A_TOKEN)),
            )
            .await;
            let mut raised = stored;
            raised.advanced.stall_timeout_secs = 86_400;
            assert_eq!(
                s.unwrap(),
                raised,
                "{stall}: only the stall timeout changes"
            );
            assert_eq!(load(&store).await.unwrap(), Some(raised.clone()), "{stall}");
            assert!(store.raw_ui_setting_row(RAISED_ROW).is_some(), "{stall}");
            assert_eq!(logs.matches("WARN").count(), 1, "{stall}: {logs}");
            assert!(
                logs.contains(&format!("The stall timeout was {stall} seconds"))
                    && logs.contains("raised it to 86400 seconds"),
                "{stall}: {logs}"
            );
            // The next start finds the raise done, and says nothing.
            let before = store.raw_ui_setting_row(SETTINGS_KEY);
            let (again, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                load_or_seed(&store, &env(WITH_A_TOKEN)),
            )
            .await;
            assert_eq!(again.unwrap(), raised, "{stall}");
            assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), before, "{stall}");
            assert!(!logs.contains("stall timeout"), "{stall}: {logs}");
        }
    }

    #[tokio::test]
    async fn a_value_chosen_after_the_raise_stays() {
        for value in [3600, 43_200] {
            let (store, _) = stored_before_the_raise(1800).await;
            load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap();
            assert!(store.raw_ui_setting_row(RAISED_ROW).is_some());
            // The admin sets a time below 24 hours on the Settings page.
            let mut chosen = load(&store).await.unwrap().unwrap();
            chosen.advanced.stall_timeout_secs = value;
            save(&store, &chosen).await.unwrap();
            assert_eq!(
                load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap(),
                chosen,
                "{value}"
            );
            assert_eq!(load(&store).await.unwrap(), Some(chosen), "{value}");
        }
    }

    /// Rule 4: a stored value of 24 hours or more is kept, and nothing is said of it.
    #[tokio::test]
    async fn a_stored_value_of_24_hours_or_more_stays() {
        for stall in [86_400, 172_800] {
            let (store, stored) = stored_before_the_raise(stall).await;
            let before = store.raw_ui_setting_row(SETTINGS_KEY);
            let (s, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                load_or_seed(&store, &env(WITH_A_TOKEN)),
            )
            .await;
            assert_eq!(s.unwrap(), stored, "{stall}");
            assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), before, "{stall}");
            assert!(store.raw_ui_setting_row(RAISED_ROW).is_some(), "{stall}");
            assert!(!logs.contains("stall timeout"), "{stall}: {logs}");
        }
    }

    /// A value the environment seeds into a new database was chosen under the timeout's present
    /// meaning, so it is not raised, at this start or a later one.
    #[tokio::test]
    async fn a_value_the_environment_seeds_stays() {
        let store = Store::in_memory();
        let set_to_two_hours = env(&[("STALL_TIMEOUT_SECS", "7200")]);
        let first = load_or_seed(&store, &set_to_two_hours).await.unwrap();
        assert_eq!(first.advanced.stall_timeout_secs, 7200);
        assert!(store.raw_ui_setting_row(RAISED_ROW).is_some());
        // The next start, whatever the environment then holds.
        assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), first);
        assert_eq!(load(&store).await.unwrap(), Some(first));
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_read_stops_the_start_and_is_not_written_over() {
        let not_settings = serde_json::to_vec(
            r#"{"debrid":{"token":"tok-SECRET"},"advanced":{"scan_interval_secs":"tok-SECRET-2"}}"#,
        )
        .unwrap();
        for row in [b"not a string, from a later build".to_vec(), not_settings] {
            let store = Store::in_memory();
            store.put_raw_ui_setting_row(SETTINGS_KEY, &row);
            let e = load_or_seed(&store, &env(WITH_A_TOKEN))
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("settings"), "{e}");
            assert!(!e.contains("SECRET"), "{e}");
            assert_eq!(
                store.raw_ui_setting_row(SETTINGS_KEY).as_deref(),
                Some(row.as_slice()),
                "the record is left as it was"
            );
        }
        let store = Store::in_memory();
        store.make_ui_table_unreadable(crate::store::UiTable::UiSettings);
        assert!(load_or_seed(&store, &env(WITH_A_TOKEN)).await.is_err());
    }

    /// The text `main` prints for a record it cannot read: what happened and what the operator can
    /// do, with the cause and never the row's contents, and neither a configuration error nor a
    /// background task.
    const UNREADABLE: &str = "The settings record in the database cannot be read (";
    const UNREADABLE_END: &str = "). It has been left as it is; restore the database from a \
                                  copy, or start the build that wrote the record.";

    #[tokio::test]
    async fn a_record_that_cannot_be_read_is_reported_as_such() {
        let store = Store::in_memory();
        store.put_raw_ui_setting_row(SETTINGS_KEY, b"tok-SECRET from a later build");
        let e = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            format!("{UNREADABLE}ui_settings row settings does not decode{UNREADABLE_END}")
        );

        let store = Store::in_memory();
        let not_settings =
            serde_json::to_vec(r#"{"advanced":{"scan_interval_secs":"tok-SECRET"}}"#).unwrap();
        store.put_raw_ui_setting_row(SETTINGS_KEY, &not_settings);
        let e = load_or_seed(&store, &env(WITH_A_TOKEN))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with(UNREADABLE) && e.ends_with(UNREADABLE_END),
            "{e}"
        );
        assert!(
            e.contains("it does not decode as settings at line 1, column "),
            "{e}"
        );
        for misleading in ["SECRET", "Background task", "Invalid configuration"] {
            assert!(!e.contains(misleading), "{misleading}: {e}");
        }
    }

    /// A seed the store cannot write stops the start with what happened and what to do, and says
    /// the next start reads the environment again, since nothing was stored.
    #[tokio::test]
    async fn a_seed_that_cannot_be_written_is_reported_as_such() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        switch.arm_after(0, 1);
        let e = load_or_seed(
            &store,
            &env(&[
                ("TORBOX_API_KEY", "tb-SECRET"),
                ("SCAN_INTERVAL_SECS", "120"),
            ]),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        let e = e.to_string();
        // The cause in brackets is the store's error, here the test backend's refused write.
        assert_eq!(
            e,
            "The settings could not be written to the database (I/O error: write blocked \
             (armed)). Nothing was stored, so the next start reads them from the environment \
             again; check that the database file can be written and that its disk has space."
        );
        for misleading in ["SECRET", "Background task", "Invalid configuration"] {
            assert!(!e.contains(misleading), "{misleading}: {e}");
        }
        switch.disarm();
        assert_eq!(
            load(&switch.reopen()).await.unwrap(),
            None,
            "nothing was stored"
        );
    }

    #[tokio::test]
    async fn a_raise_that_cannot_be_written_stops_the_start_and_is_tried_again() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut stored = seeded(WITH_A_TOKEN);
        stored.advanced.stall_timeout_secs = 1800;
        save(&store, &stored).await.unwrap();
        switch.arm_after(0, 1);
        let e = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            "The stall timeout could not be raised to its new default of 24 hours, because the \
             database could not be written (I/O error: write blocked (armed)). The next start \
             tries again; check that the database file can be written and that its disk has \
             space."
        );
        switch.disarm();
        let reopened = switch.reopen();
        assert_eq!(load(&reopened).await.unwrap(), Some(stored));
        let s = load_or_seed(&reopened, &env(WITH_A_TOKEN)).await.unwrap();
        assert_eq!(s.advanced.stall_timeout_secs, 86_400);
    }

    #[tokio::test]
    async fn a_row_that_cannot_be_written_after_the_raise_stops_the_start_and_is_written_next() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut stored = seeded(WITH_A_TOKEN);
        stored.advanced.stall_timeout_secs = 1800;
        save(&store, &stored).await.unwrap();
        let syncs = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        // The raise's save goes through, and the row's write after it fails.
        switch.arm_after(1, syncs);
        let e = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        assert!(
            e.to_string().starts_with(
                "The stall timeout could not be raised to its new default of 24 hours"
            ),
            "{e}"
        );
        switch.disarm();
        let reopened = switch.reopen();
        let mut raised = stored;
        raised.advanced.stall_timeout_secs = 86_400;
        assert_eq!(load(&reopened).await.unwrap(), Some(raised.clone()));
        assert_eq!(reopened.raw_ui_setting_row(RAISED_ROW), None);
        // The next start finds 86 400 stored, and writes only the row.
        let before = reopened.raw_ui_setting_row(SETTINGS_KEY);
        assert_eq!(
            load_or_seed(&reopened, &env(WITH_A_TOKEN)).await.unwrap(),
            raised
        );
        assert_eq!(reopened.raw_ui_setting_row(SETTINGS_KEY), before);
        assert!(reopened.raw_ui_setting_row(RAISED_ROW).is_some());
    }

    #[tokio::test]
    async fn a_row_that_cannot_be_read_stops_the_start_and_changes_nothing() {
        let (store, stored) = stored_before_the_raise(1800).await;
        let before = store.raw_ui_setting_row(SETTINGS_KEY);
        store.fail_ui_setting_row_reads(Some(RAISED_ROW));
        let e = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            format!(
                "{UNREADABLE}ui_settings row stall_timeout_raised could not be read\
                 {UNREADABLE_END}"
            )
        );
        assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), before);
        assert_eq!(store.raw_ui_setting_row(RAISED_ROW), None);
        // A later start that can read the row raises the stored 1800.
        store.fail_ui_setting_row_reads(None);
        let s = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap();
        let mut raised = stored;
        raised.advanced.stall_timeout_secs = 86_400;
        assert_eq!(s, raised);
        assert_eq!(load(&store).await.unwrap(), Some(raised));
        assert!(store.raw_ui_setting_row(RAISED_ROW).is_some());
    }

    /// The running configuration has no place for the password reset, so a configuration built from
    /// environment-only values that still hold one carries none of it.
    #[test]
    fn to_config_carries_no_password_reset() {
        let env = EnvOnly::from_parts(
            None,
            None,
            None,
            Some("Sam-the-admin".into()),
            Some("n3w-SECRET-pass".into()),
        );
        assert!(env.password_reset.is_some());
        let shown = format!("{:?}", seeded(&[]).to_config(&env));
        for absent in ["n3w-SECRET-pass", "Sam-the-admin", "password_reset"] {
            assert!(!shown.contains(absent), "{absent}: {shown}");
        }
    }

    /// An identity is kept in the record as it is, and its `Debug` (which the record's shows)
    /// says only whether each id is set.
    #[test]
    fn the_identity_is_stored_as_it_is_and_never_shown() {
        let s = Settings {
            identity: Identity {
                debrid_account: Some("acct-8812".into()),
                jellyfin_server: Some("srv-77aa".into()),
            },
            ..Settings::default()
        };
        let stored: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(stored.identity, s.identity);
        let shown = format!("{s:?}");
        assert!(
            shown.contains("debrid_account: Some(\"<redacted>\")"),
            "{shown}"
        );
        assert!(
            !shown.contains("acct-8812") && !shown.contains("srv-77aa"),
            "{shown}"
        );
        assert!(format!("{:?}", Identity::default()).contains("jellyfin_server: None"));
    }

    /// The record's debrid values for `provider`.
    fn debrid(provider: Option<&str>) -> DebridSettings {
        DebridSettings {
            provider: provider.map(str::to_string),
            token: Some("old-token".into()),
            ..DebridSettings::default()
        }
    }

    /// An identity naming the account `account` and no server.
    fn account(account: Option<&str>) -> Identity {
        Identity {
            debrid_account: account.map(str::to_string),
            jellyfin_server: None,
        }
    }

    /// Rule 14 with a stored account: the same account is `Same` and another a `Move` while the
    /// library holds a copy, whether the record names the new provider or no provider at all (a
    /// database whose first start found no token). The other provider is a `Move` whatever the
    /// account. While the library is empty everything is `Same`. With an account stored, what the
    /// new account's listing holds does not matter.
    #[test]
    fn a_token_for_another_account_or_provider_is_a_move_while_the_library_holds_a_copy() {
        use DebridChange::{Move, Same};
        use LibraryIn::{Empty, HeldByNewAccount, NotHeldByNewAccount};
        use ProviderKind::{RealDebrid, TorBox};
        let stored = account(Some("1001"));
        // A provider name this build does not know reads as none.
        for record in [
            debrid(Some("torbox")),
            debrid(None),
            debrid(Some("premiumize")),
        ] {
            let named = format!("{:?}", record.provider);
            for listing in [HeldByNewAccount, NotHeldByNewAccount] {
                assert_eq!(
                    debrid_change(&stored, &record, TorBox, "1001", listing),
                    Same,
                    "{named}"
                );
                assert_eq!(
                    debrid_change(&stored, &record, TorBox, "2002", listing),
                    Move,
                    "{named}"
                );
            }
        }
        let tb = debrid(Some("torbox"));
        for listing in [HeldByNewAccount, NotHeldByNewAccount] {
            assert_eq!(
                debrid_change(&stored, &tb, RealDebrid, "1001", listing),
                Move,
                "the same id at the other provider is another account"
            );
        }
        for record in [
            debrid(Some("torbox")),
            debrid(None),
            debrid(Some("premiumize")),
        ] {
            for (provider, id) in [(TorBox, "2002"), (RealDebrid, "1001"), (TorBox, "1001")] {
                assert_eq!(
                    debrid_change(&stored, &record, provider, id, Empty),
                    Same,
                    "{provider:?} {id}: nothing to move"
                );
            }
        }
    }

    /// Rule 14 with no stored account (review focus 5): with the new provider in the record, or
    /// none, the new token's listing decides, one that holds the library's copies being the same
    /// account. The other provider is still a `Move` while the library holds a copy.
    #[test]
    fn with_no_stored_account_the_new_accounts_listing_decides() {
        use DebridChange::{Move, Same};
        use LibraryIn::{Empty, HeldByNewAccount, NotHeldByNewAccount};
        use ProviderKind::{RealDebrid, TorBox};
        let none = account(None);
        for record in [
            debrid(Some("torbox")),
            debrid(None),
            debrid(Some("premiumize")),
        ] {
            let named = format!("{:?}", record.provider);
            assert_eq!(
                debrid_change(&none, &record, TorBox, "3003", HeldByNewAccount),
                Same,
                "{named}"
            );
            assert_eq!(
                debrid_change(&none, &record, TorBox, "3003", NotHeldByNewAccount),
                Move,
                "{named}"
            );
            assert_eq!(
                debrid_change(&none, &record, TorBox, "3003", Empty),
                Same,
                "{named}"
            );
        }
        let tb = debrid(Some("torbox"));
        assert_eq!(
            debrid_change(&none, &tb, RealDebrid, "3003", HeldByNewAccount),
            Move
        );
    }

    /// Decision 5 of the page: `listing_decides` says the new token's listing is consulted exactly
    /// where `debrid_change` reads it, over `debrid_change`'s own tables: with no stored account,
    /// for a record that names the new provider, none, or a name this build does not know. Where
    /// it says no, the answer is the same whether the listing holds the library or not.
    #[test]
    fn the_listing_is_consulted_exactly_where_debrid_change_reads_it() {
        use LibraryIn::{HeldByNewAccount, NotHeldByNewAccount};
        use ProviderKind::{RealDebrid, TorBox};
        for stored in [account(Some("1001")), account(None)] {
            for record in [
                debrid(Some("torbox")),
                debrid(Some("realdebrid")),
                debrid(None),
                debrid(Some("premiumize")),
            ] {
                for new in [TorBox, RealDebrid] {
                    for id in ["1001", "2002"] {
                        let held = debrid_change(&stored, &record, new, id, HeldByNewAccount);
                        let not = debrid_change(&stored, &record, new, id, NotHeldByNewAccount);
                        assert_eq!(
                            listing_decides(&stored, &record, new),
                            held != not,
                            "{stored:?} {:?} {new:?} {id}",
                            record.provider
                        );
                    }
                }
            }
        }
        let none = account(None);
        assert!(listing_decides(&none, &debrid(Some("torbox")), TorBox));
        assert!(listing_decides(&none, &debrid(None), RealDebrid));
        assert!(listing_decides(&none, &debrid(Some("premiumize")), TorBox));
        assert!(!listing_decides(&none, &debrid(Some("torbox")), RealDebrid));
        assert!(!listing_decides(
            &account(Some("1001")),
            &debrid(Some("torbox")),
            TorBox
        ));
    }

    /// An identity naming the server `server` and no account.
    fn server(server: Option<&str>) -> Identity {
        Identity {
            debrid_account: None,
            jellyfin_server: server.map(str::to_string),
        }
    }

    /// The record's Jellyfin values: a whole connection, or none.
    fn jellyfin(set: bool) -> JellyfinSettings {
        if set {
            JellyfinSettings {
                url: Some("http://jellyfin:8096".into()),
                api_key: Some("jf-key".into()),
                rclone_mount_path: Some("/media".into()),
            }
        } else {
            JellyfinSettings::default()
        }
    }

    /// Rule 16, every row of the table with every admin holding a password: a clear is `Same`;
    /// the stored server, however its id is written, is `Same` and another one a `Move`, whatever
    /// the record's connection; with no server stored, a first connection is `Same` and a server
    /// replacing a connection that never answered is a `Move`.
    #[test]
    fn another_jellyfin_server_is_a_move_and_the_same_one_is_not() {
        use JellyfinChange::{Move, Same};
        let stored = server(Some("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b"));
        for set in [false, true] {
            let old = jellyfin(set);
            assert_eq!(
                jellyfin_change(&stored, &old, None, false),
                Ok(Same),
                "{set}"
            );
            assert_eq!(
                jellyfin_change(&server(None), &old, None, false),
                Ok(Same),
                "{set}"
            );
            assert_eq!(
                jellyfin_change(
                    &stored,
                    &old,
                    Some("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b"),
                    false
                ),
                Ok(Same),
                "{set}"
            );
            assert_eq!(
                jellyfin_change(
                    &stored,
                    &old,
                    Some("4F1C9E2A-7B3D-4E5F-8A9B-0C1D2E3F4A5B"),
                    false
                ),
                Ok(Same),
                "{set}: the same id written as a GUID"
            );
            assert_eq!(
                jellyfin_change(
                    &stored,
                    &old,
                    Some("99999999999999999999999999999999"),
                    false
                ),
                Ok(Move),
                "{set}"
            );
        }
        assert_eq!(
            jellyfin_change(&server(None), &jellyfin(false), Some("anything"), false),
            Ok(Same),
            "a first connection has nothing to move from"
        );
        assert_eq!(
            jellyfin_change(&server(None), &jellyfin(true), Some("anything"), false),
            Ok(Move),
            "a connection that never answered was another server"
        );
    }

    /// Rule 17, every row of the table while an admin has no local password: a clear, a move to
    /// another server, and a server replacing a connection that never answered are refused with the
    /// page's sentence. The stored server at a new address or key, and a first connection, are
    /// still allowed.
    #[test]
    fn clearing_or_moving_jellyfin_is_refused_while_an_admin_has_no_password() {
        use JellyfinChange::Same;
        let stored = server(Some("aaaa"));
        for set in [false, true] {
            let old = jellyfin(set);
            for identity in [stored.clone(), server(None)] {
                assert_eq!(
                    jellyfin_change(&identity, &old, None, true),
                    Err(JELLYFIN_CHANGE_REFUSED),
                    "{set} {identity:?}: a clear"
                );
            }
            assert_eq!(
                jellyfin_change(&stored, &old, Some("bbbb"), true),
                Err(JELLYFIN_CHANGE_REFUSED),
                "{set}"
            );
            assert_eq!(
                jellyfin_change(&stored, &old, Some("AAAA"), true),
                Ok(Same),
                "{set}"
            );
        }
        assert_eq!(
            jellyfin_change(&server(None), &jellyfin(false), Some("bbbb"), true),
            Ok(Same)
        );
        assert_eq!(
            jellyfin_change(&server(None), &jellyfin(true), Some("bbbb"), true),
            Err(JELLYFIN_CHANGE_REFUSED)
        );
        for word in ["torrent", "debrid", "cached"] {
            assert!(
                !JELLYFIN_CHANGE_REFUSED.to_ascii_lowercase().contains(word),
                "{word}"
            );
        }
    }

    // ── the Settings page's forms ────────────────────────────────────────────

    /// A form function: the form's fields in, its group or its refusals out.
    type FormFunction<S> = dyn Fn(&dyn Fn(&str) -> Option<String>) -> Result<S, Vec<FieldError>>;

    /// A form that sends only `field`, set to `value`, or nothing at all with `None`.
    fn one(field: &'static str, value: Option<&str>) -> impl Fn(&str) -> Option<String> {
        let value = value.map(str::to_string);
        move |name| if name == field { value.clone() } else { None }
    }

    /// The one refusal a form function gave for `field`.
    fn refusal<T: std::fmt::Debug>(result: Result<T, Vec<FieldError>>, field: &str) -> String {
        let errors = result.expect_err("the form is refused");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].field, field, "{errors:?}");
        errors[0].message.clone()
    }

    /// A number field takes its variable's values and refuses the rest: the smallest and the
    /// largest it takes (`(default, smallest, largest)`), one beyond each, a blank (the default),
    /// surrounding spaces, and values that are not whole numbers, each refused with `message`.
    /// One beyond the largest is refused with `too_large` when the largest is the most its type
    /// holds, since that value is a whole number the type cannot hold.
    fn number_field<S: std::fmt::Debug>(
        field: &'static str,
        read: &FormFunction<S>,
        value: &dyn Fn(&S) -> u64,
        (default, smallest, largest): (u64, u64, u64),
        message: &str,
        too_large: Option<&str>,
    ) {
        let stores = |typed: Option<&str>| {
            let got =
                read(&one(field, typed)).unwrap_or_else(|e| panic!("{field} {typed:?}: {e:?}"));
            value(&got)
        };
        assert_eq!(stores(None), default, "{field} not sent");
        assert_eq!(stores(Some("")), default, "{field} blank");
        assert_eq!(stores(Some("   ")), default, "{field} spaces");
        assert_eq!(stores(Some(&smallest.to_string())), smallest, "{field}");
        assert_eq!(stores(Some(&format!(" {smallest} "))), smallest, "{field}");
        assert_eq!(stores(Some(&largest.to_string())), largest, "{field}");
        assert_eq!(
            refusal(
                read(&one(field, Some(&(u128::from(largest) + 1).to_string()))),
                field
            ),
            too_large.unwrap_or(message),
            "{field}: one beyond the largest"
        );
        let mut refused = vec![
            "abc".to_string(),
            "1.5".to_string(),
            "-1".to_string(),
            "10m".to_string(),
        ];
        if smallest > 0 {
            refused.push((smallest - 1).to_string());
        }
        for typed in refused {
            assert_eq!(
                refusal(read(&one(field, Some(&typed))), field),
                message,
                "{field} {typed:?}"
            );
        }
    }

    /// A checkbox is off when the form does not send it, which is what a browser does for an
    /// unticked box, and otherwise takes the words a boolean variable took.
    fn switch_field<S: std::fmt::Debug>(
        field: &'static str,
        read: &FormFunction<S>,
        value: &dyn Fn(&S) -> bool,
    ) {
        let stores = |typed: Option<&str>| value(&read(&one(field, typed)).unwrap());
        assert!(!stores(None), "{field}: an unticked box is not sent");
        for on in ["on", "ON", " 1 ", "yes", "true"] {
            assert!(stores(Some(on)), "{field} {on:?}");
        }
        for off in ["off", "0", "No", "false"] {
            assert!(!stores(Some(off)), "{field} {off:?}");
        }
        for typed in ["", "maybe", "2"] {
            assert_eq!(
                refusal(read(&one(field, Some(typed))), field),
                "This box takes on or off.",
                "{field} {typed:?}"
            );
        }
    }

    #[test]
    fn the_quality_form_takes_what_its_variables_took_and_refuses_the_rest() {
        let stores =
            |field: &'static str, typed: Option<&str>| quality_from_form(&one(field, typed));

        let audio = |typed| stores("audio_language", typed).unwrap().audio_language;
        for (typed, kept) in [
            (None, "original"),
            (Some("  "), "original"),
            (Some("ORIGINAL"), "original"),
            (Some(" Original "), "original"),
            (Some("EN"), "en"),
            (Some("eng"), "eng"),
            (Some("zxx"), "zxx"),
            // Kept as the variable kept them, each with its warning at start-up.
            (Some("haw"), "haw"),
            (Some("no"), "no"),
        ] {
            assert_eq!(audio(typed), kept, "{typed:?}");
        }
        for typed in ["english", "xy", "off", "any", "pt-BR", "e1", "none"] {
            assert_eq!(
                refusal(stores("audio_language", Some(typed)), "audio_language"),
                "Type original for the title's languages, or a language code such as en or eng.",
                "{typed}"
            );
        }
        for typed in ["und", "MUL"] {
            assert_eq!(
                refusal(stores("audio_language", Some(typed)), "audio_language"),
                "No track is tagged with that code, so every release would fail its check. \
                 Type original for the title's languages, or a language code such as en or eng.",
                "{typed}"
            );
        }

        let subtitle = |typed| {
            stores("subtitle_language", typed)
                .unwrap()
                .subtitle_language
        };
        for (typed, kept) in [
            (None, "none"),
            (Some(""), "none"),
            (Some("NONE"), "none"),
            (Some(" off "), "none"),
            (Some("En"), "en"),
            (Some("fra"), "fra"),
        ] {
            assert_eq!(subtitle(typed), kept, "{typed:?}");
        }
        for typed in ["french", "xy", "any", "original"] {
            assert_eq!(
                refusal(
                    stores("subtitle_language", Some(typed)),
                    "subtitle_language"
                ),
                "Type none or off for no subtitle check, or a language code such as en or eng.",
                "{typed}"
            );
        }
        assert_eq!(
            refusal(
                stores("subtitle_language", Some("und")),
                "subtitle_language"
            ),
            "No track is tagged with that code, so every release would fail its check. Type \
             none or off for no subtitle check, or a language code such as en or eng."
        );
        for typed in ["xx", "ZXX"] {
            assert_eq!(
                refusal(
                    stores("subtitle_language", Some(typed)),
                    "subtitle_language"
                ),
                "That code means no language, and no subtitle is tagged with it, so every \
                 release would fail its check. Type none or off for no subtitle check, or a \
                 language code such as en or eng.",
                "{typed}"
            );
        }

        // The points took the place of the two switches and of the highest resolution (rules 5 and
        // 26 of the points design), so a form left open from before says nothing with them, whatever
        // it sends.
        for gone in ["prefer_hevc", "prefer_hdr", "max_resolution"] {
            assert_eq!(stores(gone, Some("maybe")), quality_from_form(&|_| None));
        }
    }

    /// The group's two switches and its highest resolution are what the points stand for, so a form
    /// of the group leaves them.
    #[test]
    fn a_quality_form_leaves_what_the_points_stand_for() {
        let mut quality = QualitySettings {
            max_resolution: "720p".into(),
            prefer_hevc: false,
            prefer_hdr: true,
            ..QualitySettings::default()
        };
        let form = env(&[("max_resolution", "4k"), ("subtitle_language", "en")]);
        quality_from_form(&form).unwrap().put_in(&mut quality);
        assert_eq!(
            quality,
            QualitySettings {
                max_resolution: "720p".into(),
                audio_language: "original".into(),
                subtitle_language: "en".into(),
                prefer_hevc: false,
                prefer_hdr: true,
            }
        );
    }

    #[test]
    fn the_library_form_takes_what_its_variables_took_and_refuses_the_rest() {
        let read = |get: &dyn Fn(&str) -> Option<String>| library_from_form(get);
        number_field(
            "removal_delay_secs",
            &read,
            &|l: &LibrarySettings| l.removal_delay_secs,
            (604_800, 0, u64::MAX),
            "Type a whole number of seconds, 0 or more.",
            Some(
                "That number is too large. Type a whole number of seconds, from 0 to \
                 18446744073709551615.",
            ),
        );
        number_field(
            "fetch_budget_per_run",
            &read,
            &|l: &LibrarySettings| l.fetch_budget_per_run,
            (60, 1, usize::MAX as u64),
            "Type a whole number, 1 or more.",
            Some(&format!(
                "That number is too large. Type a whole number, from 1 to {}.",
                usize::MAX
            )),
        );
        let names = |typed| {
            library_from_form(&one("episode_file_names", typed))
                .unwrap()
                .episode_file_names
        };
        for (typed, kept) in [
            (None, "canonical"),
            (Some(" "), "canonical"),
            (Some("CANONICAL"), "canonical"),
            (Some(" Original "), "original"),
        ] {
            assert_eq!(names(typed), kept, "{typed:?}");
        }
        assert_eq!(
            refusal(
                library_from_form(&one("episode_file_names", Some("scene"))),
                "episode_file_names"
            ),
            "Choose canonical or original."
        );
    }

    #[test]
    fn the_upgrades_form_takes_what_its_variables_took_and_refuses_the_rest() {
        let read = |get: &dyn Fn(&str) -> Option<String>| upgrades_from_form(get);
        let interval = |typed| {
            upgrades_from_form(&one("upgrade_interval_secs", typed))
                .unwrap()
                .upgrade_interval_secs
        };
        for (typed, kept) in [
            (None, 86_400),
            (Some("  "), 86_400),
            (Some("0"), 0),
            (Some(" 0 "), 0),
            (Some("off"), 0),
            (Some("OFF"), 0),
            (Some(" No "), 0),
            (Some("false"), 0),
            (Some("600"), 600),
            (Some(" 3600 "), 3600),
            (Some("18446744073709551615"), u64::MAX),
        ] {
            assert_eq!(interval(typed), kept, "{typed:?}");
        }
        for typed in ["599", "1", "abc", "-1", "1.5", "on", "disable"] {
            assert_eq!(
                refusal(
                    upgrades_from_form(&one("upgrade_interval_secs", Some(typed))),
                    "upgrade_interval_secs"
                ),
                "Type 0, false, no or off to turn the upgrade engine off, or a whole number of \
                 seconds, 600 or more.",
                "{typed}"
            );
        }

        assert_eq!(
            refusal(
                upgrades_from_form(&one("upgrade_interval_secs", Some("18446744073709551616"))),
                "upgrade_interval_secs"
            ),
            "That number is too large. Type 0, false, no or off to turn the upgrade engine off, \
             or a whole number of seconds, from 600 to 18446744073709551615."
        );

        let budget = |typed| {
            upgrades_from_form(&one("upgrade_budget_per_tick", typed))
                .unwrap()
                .upgrade_budget_per_tick
        };
        for (typed, kept) in [
            (None, None),
            (Some(""), None),
            (Some("  "), None),
            (Some("1"), Some(1)),
            (Some(" 40 "), Some(40)),
            (Some("4294967295"), Some(u32::MAX)),
        ] {
            assert_eq!(budget(typed), kept, "{typed:?}");
        }
        for typed in ["0", "4294967296", "abc", "-1", "1.5"] {
            assert_eq!(
                refusal(
                    upgrades_from_form(&one("upgrade_budget_per_tick", Some(typed))),
                    "upgrade_budget_per_tick"
                ),
                "Leave it blank for no limit, or type a whole number, from 1 to 4294967295.",
                "{typed}"
            );
        }

        number_field(
            "upgrade_idle_secs",
            &read,
            &|u: &UpgradeSettings| u.upgrade_idle_secs,
            (300, 30, u64::MAX),
            "Type a whole number of seconds, 30 or more.",
            Some(
                "That number is too large. Type a whole number of seconds, from 30 to \
                 18446744073709551615.",
            ),
        );
        switch_field("dedup_remove_duplicates", &read, &|u: &UpgradeSettings| {
            u.dedup_remove_duplicates
        });
    }

    #[test]
    fn the_advanced_form_takes_what_its_variables_took_and_refuses_the_rest() {
        let read = |get: &dyn Fn(&str) -> Option<String>| advanced_from_form(get);
        type A = AdvancedSettings;
        // (field, its value in the group, its default, the smallest value it takes)
        type Seconds = (&'static str, fn(&A) -> u64, u64, u64);
        let seconds: [Seconds; 6] = [
            ("scan_interval_secs", |a| a.scan_interval_secs, 60, 10),
            (
                "watchlist_sync_interval_secs",
                |a| a.watchlist_sync_interval_secs,
                900,
                60,
            ),
            (
                "episode_check_interval_secs",
                |a| a.episode_check_interval_secs,
                3600,
                300,
            ),
            (
                "jellyfin_sync_interval_secs",
                |a| a.jellyfin_sync_interval_secs,
                300,
                60,
            ),
            ("stall_timeout_secs", |a| a.stall_timeout_secs, 86_400, 3600),
            (
                "acquire_dead_timeout_secs",
                |a| a.acquire_dead_timeout_secs,
                600,
                120,
            ),
        ];
        for (field, value, default, smallest) in seconds {
            number_field(
                field,
                &read,
                &value,
                (default, smallest, u64::MAX),
                &format!("Type a whole number of seconds, {smallest} or more."),
                Some(&format!(
                    "That number is too large. Type a whole number of seconds, from {smallest} \
                     to 18446744073709551615."
                )),
            );
        }
        number_field(
            "max_acquire_attempts",
            &read,
            &|a: &A| u64::from(a.max_acquire_attempts),
            (5, 1, u64::from(u32::MAX)),
            "Type a whole number, 1 or more.",
            Some("That number is too large. Type a whole number, from 1 to 4294967295."),
        );
        number_field(
            "cdn_first_read_mb",
            &read,
            &|a: &A| a.cdn_first_read_mb,
            (8, 2, 16),
            "Type a whole number of MB, from 2 to 16.",
            None,
        );
        // The reviewer's case: a number above the smallest that the type cannot hold.
        assert_eq!(
            refusal(
                read(&one("max_acquire_attempts", Some("5000000000"))),
                "max_acquire_attempts"
            ),
            "That number is too large. Type a whole number, from 1 to 4294967295."
        );
        // The brief's examples.
        assert!(refusal(
            read(&one("scan_interval_secs", Some("9"))),
            "scan_interval_secs"
        )
        .contains("10"));
        assert!(read(&one("cdn_first_read_mb", Some("17"))).is_err());
    }

    /// A form with several values out of their limits is refused with one message for each, and
    /// no message repeats what was typed.
    #[test]
    fn a_form_is_refused_with_every_field_it_got_wrong_and_never_repeats_what_was_typed() {
        let typed = "123456789-SECRET-ish";
        let sent = [
            ("scan_interval_secs", typed),
            ("cdn_first_read_mb", "17"),
            ("stall_timeout_secs", "7200"),
        ];
        let errors = advanced_from_form(&env(&sent)).unwrap_err();
        let fields: Vec<&str> = errors.iter().map(|e| e.field).collect();
        assert_eq!(fields, vec!["scan_interval_secs", "cdn_first_read_mb"]);
        let sent = [("audio_language", typed), ("subtitle_language", typed)];
        let errors = quality_from_form(&env(&sent)).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        for e in &errors {
            assert!(
                !e.message.contains(typed) && !e.message.contains("SECRET"),
                "{e:?}"
            );
        }
    }

    /// Every value a form function stores is in the form its variable takes, so the running
    /// configuration reads it as it is: nothing is corrected, logged as a correction, or clamped.
    #[test]
    fn every_value_a_form_stores_reads_back_through_to_config_unchanged() {
        let env_only = env_only(&[]);
        let read_back = |s: &Settings| {
            let mut config = None;
            let logs = crate::test_log::capture(tracing::Level::WARN, || {
                config = Some(s.to_config(&env_only));
            });
            assert!(
                !logs.contains("falling back") && !logs.contains("Invalid"),
                "{logs}"
            );
            config.unwrap()
        };
        let with_quality = |q: &QualityForm| {
            let mut s = Settings::default();
            q.clone().put_in(&mut s.quality);
            s
        };
        for typed in ["ORIGINAL", "En", "eng", "zxx", "haw", "no"] {
            let q = quality_from_form(&one("audio_language", Some(typed))).unwrap();
            let c = read_back(&with_quality(&q));
            assert_eq!(audio_text(&c.acquisition.prefs.audio), q.audio_language);
        }
        for typed in ["OFF", "None", "En", "fra"] {
            let q = quality_from_form(&one("subtitle_language", Some(typed))).unwrap();
            let c = read_back(&with_quality(&q));
            assert_eq!(
                subtitle_text(&c.acquisition.prefs.subtitle),
                q.subtitle_language
            );
        }
        for form in [
            env(&[("points_hevc", "0"), ("points_hdr10", "4")]),
            env(&[("points_web", "-10000"), ("never_av1", "yes")]),
        ] {
            let points = points_from_form(&form).unwrap();
            let c = read_back(&Settings::default().with_points(points.clone()));
            assert_eq!(c.acquisition.prefs.points, points);
        }

        for form in [
            env(&[("removal_delay_secs", "0"), ("fetch_budget_per_run", "1")]),
            env(&[
                ("removal_delay_secs", "18446744073709551615"),
                ("fetch_budget_per_run", "18446744073709551615"),
                ("episode_file_names", "ORIGINAL"),
            ]),
        ] {
            let l = library_from_form(&form).unwrap();
            let c = read_back(&Settings {
                library: l.clone(),
                ..Settings::default()
            });
            assert_eq!(c.watchlist.removal_delay_secs, l.removal_delay_secs);
            assert_eq!(
                c.watchlist.fetch_budget_per_run as u64,
                l.fetch_budget_per_run
            );
            assert_eq!(
                episode_names_text(c.episode_file_names),
                l.episode_file_names
            );
        }

        for form in [
            env(&[
                ("upgrade_interval_secs", "off"),
                ("upgrade_budget_per_tick", "1"),
                ("upgrade_idle_secs", "30"),
                ("dedup_remove_duplicates", "on"),
            ]),
            env(&[
                ("upgrade_interval_secs", "600"),
                ("upgrade_budget_per_tick", "4294967295"),
                ("upgrade_idle_secs", "18446744073709551615"),
            ]),
            env(&[]),
        ] {
            let u = upgrades_from_form(&form).unwrap();
            let c = read_back(&Settings {
                upgrades: u.clone(),
                ..Settings::default()
            });
            assert_eq!(c.upgrade.interval_secs, u.upgrade_interval_secs);
            assert_eq!(c.upgrade.budget_per_tick, u.upgrade_budget_per_tick);
            assert_eq!(c.upgrade.idle_secs, u.upgrade_idle_secs);
            assert_eq!(c.dedup_remove_duplicates, u.dedup_remove_duplicates);
        }

        for form in [
            env(&[
                ("scan_interval_secs", "10"),
                ("watchlist_sync_interval_secs", "60"),
                ("episode_check_interval_secs", "300"),
                ("jellyfin_sync_interval_secs", "60"),
                ("stall_timeout_secs", "3600"),
                ("acquire_dead_timeout_secs", "120"),
                ("max_acquire_attempts", "1"),
                ("cdn_first_read_mb", "2"),
            ]),
            env(&[
                ("scan_interval_secs", "18446744073709551615"),
                ("watchlist_sync_interval_secs", "18446744073709551615"),
                ("episode_check_interval_secs", "18446744073709551615"),
                ("jellyfin_sync_interval_secs", "18446744073709551615"),
                ("stall_timeout_secs", "18446744073709551615"),
                ("acquire_dead_timeout_secs", "18446744073709551615"),
                ("max_acquire_attempts", "4294967295"),
                ("cdn_first_read_mb", "16"),
            ]),
        ] {
            let a = advanced_from_form(&form).unwrap();
            let c = read_back(&Settings {
                advanced: a.clone(),
                ..Settings::default()
            });
            assert_eq!(c.scan_interval_secs, a.scan_interval_secs);
            assert_eq!(
                c.watchlist.sync_interval_secs,
                a.watchlist_sync_interval_secs
            );
            assert_eq!(
                c.watchlist.episode_check_interval_secs,
                a.episode_check_interval_secs
            );
            assert_eq!(
                c.watchlist.jellyfin_sync_interval_secs,
                a.jellyfin_sync_interval_secs
            );
            assert_eq!(c.acquisition.stall_timeout_secs, a.stall_timeout_secs);
            assert_eq!(
                c.acquisition.acquire_dead_timeout_secs,
                a.acquire_dead_timeout_secs
            );
            assert_eq!(c.acquisition.max_acquire_attempts, a.max_acquire_attempts);
            assert_eq!(c.cdn_first_read_bytes, a.cdn_first_read_mb * 1024 * 1024);
        }
    }

    /// Rule 9: a save turns a switch that deletes on only when it is off in the stored record and
    /// on in the new values. The upgrade engine is on while its interval is not 0.
    #[test]
    fn a_switch_that_deletes_is_turned_on_only_from_off() {
        use DeletingSwitch::{RemoveDuplicates, UpgradeEngine};
        let all_off = UpgradeSettings {
            upgrade_interval_secs: 0,
            dedup_remove_duplicates: false,
            ..UpgradeSettings::default()
        };
        let all_on = UpgradeSettings {
            upgrade_interval_secs: 600,
            dedup_remove_duplicates: true,
            ..UpgradeSettings::default()
        };
        assert_eq!(
            switches_turned_on(&all_off, &all_on),
            vec![UpgradeEngine, RemoveDuplicates]
        );
        assert!(switches_turned_on(&all_on, &all_on).is_empty(), "left on");
        assert!(
            switches_turned_on(&all_on, &all_off).is_empty(),
            "turned off"
        );
        assert!(
            switches_turned_on(&all_off, &all_off).is_empty(),
            "left off"
        );
        // Another interval with the engine on already is no turn-on.
        let daily = UpgradeSettings {
            upgrade_interval_secs: 86_400,
            ..all_on.clone()
        };
        assert!(switches_turned_on(&all_on, &daily).is_empty());
        for (switch, field) in [
            (UpgradeEngine, "upgrade_interval_secs"),
            (RemoveDuplicates, "dedup_remove_duplicates"),
        ] {
            assert_eq!(switch.field(), field);
            let one_on = |on: &UpgradeSettings| {
                let mut u = all_off.clone();
                match switch {
                    UpgradeEngine => u.upgrade_interval_secs = on.upgrade_interval_secs,
                    RemoveDuplicates => u.dedup_remove_duplicates = true,
                }
                u
            };
            let u = one_on(&all_on);
            assert!(switch.is_on(&u) && !switch.is_on(&all_off), "{switch:?}");
            assert_eq!(switches_turned_on(&all_off, &u), vec![switch]);
        }
    }

    /// Rule 9's tick: a save is refused for each switch it turns on whose tick is not given, and
    /// for nothing else.
    #[test]
    fn a_switch_turned_on_without_its_tick_is_unticked() {
        use DeletingSwitch::{RemoveDuplicates, UpgradeEngine};
        let off = UpgradeSettings {
            upgrade_interval_secs: 0,
            dedup_remove_duplicates: false,
            ..UpgradeSettings::default()
        };
        let on = UpgradeSettings {
            upgrade_interval_secs: 600,
            dedup_remove_duplicates: true,
            ..UpgradeSettings::default()
        };
        assert_eq!(
            unticked(&off, &on, &|_| false),
            vec![UpgradeEngine, RemoveDuplicates]
        );
        assert_eq!(
            unticked(&off, &on, &|switch| switch == RemoveDuplicates),
            vec![UpgradeEngine]
        );
        assert!(unticked(&off, &on, &|_| true).is_empty());
        assert!(unticked(&on, &on, &|_| false).is_empty(), "left on");
        assert!(unticked(&on, &off, &|_| false).is_empty(), "turned off");
    }

    /// A language code the start-up warning would be about (`no`, `na`, or three letters the
    /// probe does not know) gets a note beside its field on the page, with the warning's own
    /// advice; a code it takes silently, a keyword, a blank and a value the field refuses get
    /// none.
    #[test]
    fn a_language_code_the_service_warns_about_carries_the_warnings_advice() {
        assert_eq!(
            audio_language_note("haw").as_deref(),
            Some(
                "haw is not a language code this build knows; using it as written. If it is \
                 misspelt, no track matches it and every release is rejected and blacklisted \
                 for 30 days."
            )
        );
        assert_eq!(
            audio_language_note(" NO ").as_deref(),
            Some(
                "no is Norwegian, so a release with no Norwegian track is rejected. Use \
                 'original' for the title's languages, or 'nor' to mean Norwegian."
            )
        );
        assert_eq!(
            subtitle_language_note("na").as_deref(),
            Some(
                "na is Nauruan, so a release with no Nauruan track is rejected. Use 'none' for no \
                 subtitle check, or 'nau' to mean Nauruan."
            )
        );
        // The advice reads right in the log and on the page alike: it speaks of no warning,
        // which an admin reading the page may never have seen.
        for note in [audio_language_note("no"), subtitle_language_note("na")] {
            assert!(!note.unwrap().contains("warning"));
        }
        for quiet in [
            "en", "eng", "original", "ORIGINAL", "", " ", "english", "und",
        ] {
            assert_eq!(audio_language_note(quiet), None, "{quiet:?}");
        }
        for quiet in ["en", "none", "off", "", "xx", "french"] {
            assert_eq!(subtitle_language_note(quiet), None, "{quiet:?}");
        }
        // The advice is the start-up warning's own, after its "NAME 'value' is".
        for (typed, note) in [
            ("haw", audio_language_note("haw")),
            ("no", audio_language_note("no")),
        ] {
            let logs = crate::test_log::capture(tracing::Level::WARN, || {
                AudioReq::parse(Some(typed.to_string()));
            });
            let note = note.unwrap();
            let advice = note
                .strip_prefix(&format!("{typed} is "))
                .and_then(|a| a.strip_suffix('.'))
                .unwrap();
            assert!(
                logs.contains(&format!("AUDIO_LANGUAGE '{typed}' is {advice}")),
                "{logs}"
            );
        }
    }

    // ── the connection forms ─────────────────────────────────────────────────

    /// A form that sends each of `pairs`, and nothing else.
    fn sends<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(field, _)| *field == name)
                .map(|(_, value)| value.to_string())
        }
    }

    /// The record's debrid values: TorBox with the token `tok-old`, and the release search
    /// address and proxy given.
    fn torbox(addon: Option<&str>, proxy: Option<&str>) -> DebridSettings {
        DebridSettings {
            provider: Some("torbox".into()),
            token: Some("tok-old".into()),
            scraper_addon_url: addon.map(str::to_string),
            scraper_proxy_url: proxy.map(str::to_string),
            scraper_min_interval_ms: 1_000,
        }
    }

    /// The provider form as `pairs` send it, applied to `old`.
    fn provider_save(
        pairs: &[(&str, &str)],
        old: &DebridSettings,
    ) -> Result<DebridSettings, Vec<FieldError>> {
        debrid_from_form(&sends(pairs))?.apply(old)
    }

    /// Rule 8: a blank token, address or proxy keeps the stored one, and a ticked clear box
    /// removes an address or a proxy. A typed value is stored trimmed.
    #[test]
    fn the_provider_form_keeps_a_blank_secret_and_clears_an_optional_one() {
        let old = torbox(
            Some("https://addon.example/torbox=tok-old"),
            Some("http://u:pw@proxy:3128"),
        );
        let kept = provider_save(&[("provider", "torbox"), ("token", "  ")], &old).unwrap();
        assert_eq!(kept, old, "a blank token, address and proxy keep all three");
        assert_eq!(
            provider_save(&[("provider", "torbox")], &old).unwrap(),
            old,
            "fields not sent keep their values too"
        );
        let cleared = provider_save(
            &[
                ("provider", "torbox"),
                ("scraper_addon_url_clear", "on"),
                ("scraper_proxy_url_clear", "on"),
            ],
            &old,
        )
        .unwrap();
        assert_eq!(cleared.scraper_addon_url, None);
        assert_eq!(cleared.scraper_proxy_url, None);
        assert_eq!(cleared.token, old.token, "the token has no clear");
        let typed = provider_save(
            &[
                ("provider", "torbox"),
                ("token", " tok-new\n"),
                (
                    "scraper_addon_url",
                    " https://addon.example/x/manifest.json ",
                ),
                ("scraper_proxy_url", " http://proxy:8080 "),
                ("scraper_min_interval_ms", "2500"),
            ],
            &old,
        )
        .unwrap();
        assert_eq!(
            typed,
            DebridSettings {
                provider: Some("torbox".into()),
                token: Some("tok-new".into()),
                scraper_addon_url: Some("https://addon.example/x/manifest.json".into()),
                scraper_proxy_url: Some("http://proxy:8080".into()),
                scraper_min_interval_ms: 2_500,
            }
        );
        // A clear box wins over an address typed beside it.
        let both = provider_save(
            &[
                ("provider", "torbox"),
                ("scraper_proxy_url", "http://other:1"),
                ("scraper_proxy_url_clear", "on"),
            ],
            &old,
        )
        .unwrap();
        assert_eq!(both.scraper_proxy_url, None);
    }

    /// The provider is one of the two this build knows; a token needs one chosen, and choosing
    /// the other provider needs its token, since the stored token belongs to the old one (decision
    /// 4). With no token anywhere, a form that chooses nothing keeps the record as it is.
    #[test]
    fn the_provider_form_chooses_a_provider_this_build_knows_and_its_token() {
        let old = torbox(None, None);
        for typed in ["premiumize", "real-debrid", "TorBox!"] {
            assert_eq!(
                refusal(debrid_from_form(&sends(&[("provider", typed)])), "provider"),
                "Choose Real-Debrid or TorBox.",
                "{typed}"
            );
        }
        let rd = provider_save(&[("provider", "realdebrid"), ("token", "rd-tok")], &old).unwrap();
        assert_eq!(rd.provider.as_deref(), Some("realdebrid"));
        assert_eq!(rd.token.as_deref(), Some("rd-tok"));
        assert_eq!(
            refusal(provider_save(&[("provider", "realdebrid")], &old), "token"),
            "Type the Real-Debrid token. The token that is set is for another debrid service."
        );
        let none = DebridSettings::default();
        assert_eq!(
            refusal(provider_save(&[("provider", "torbox")], &none), "token"),
            "Type the TorBox token."
        );
        assert_eq!(
            refusal(provider_save(&[("token", "tok")], &none), "provider"),
            "Choose Real-Debrid or TorBox."
        );
        assert_eq!(
            provider_save(
                &[("provider", ""), ("scraper_min_interval_ms", "1000")],
                &none
            )
            .unwrap(),
            none,
            "nothing chosen and no token: nothing changes"
        );
        // A record naming a provider this build does not know needs a provider and a token.
        let unknown = DebridSettings {
            provider: Some("premiumize".into()),
            ..torbox(None, None)
        };
        assert_eq!(
            refusal(provider_save(&[("provider", "torbox")], &unknown), "token"),
            "Type the TorBox token. The token that is set is for another debrid service."
        );
    }

    /// Rule 15: while a release search address is set, a new token, or the other provider, needs
    /// the address typed again or cleared, because the address can hold the old token. A save
    /// that keeps the token needs neither, and with no address set nothing is asked.
    #[test]
    fn a_new_token_needs_the_release_search_address_again_or_cleared() {
        let old = torbox(Some("https://addon.example/torbox=tok-old"), None);
        let asked = "The address can hold the old token, so a new token needs the address typed \
                     again, or Clear ticked.";
        for pairs in [
            &[("provider", "torbox"), ("token", "tok-new")][..],
            &[("provider", "realdebrid"), ("token", "rd-tok")][..],
        ] {
            assert_eq!(
                refusal(provider_save(pairs, &old), "scraper_addon_url"),
                asked,
                "{pairs:?}"
            );
        }
        let again = provider_save(
            &[
                ("provider", "torbox"),
                ("token", "tok-new"),
                ("scraper_addon_url", "https://addon.example/torbox=tok-new"),
            ],
            &old,
        )
        .unwrap();
        assert_eq!(
            again.scraper_addon_url.as_deref(),
            Some("https://addon.example/torbox=tok-new")
        );
        let cleared = provider_save(
            &[
                ("provider", "torbox"),
                ("token", "tok-new"),
                ("scraper_addon_url_clear", "on"),
            ],
            &old,
        )
        .unwrap();
        assert_eq!(cleared.scraper_addon_url, None);
        // The same token typed again is no new token.
        assert!(provider_save(&[("provider", "torbox"), ("token", "tok-old")], &old).is_ok());
        assert!(provider_save(
            &[("provider", "torbox"), ("token", "tok-new")],
            &torbox(None, Some("http://proxy:1"))
        )
        .is_ok());
    }

    /// Rule 13: an address or a proxy is checked for form only, by the code that builds the
    /// release search from it, whether it is typed or kept, and the message never repeats it.
    #[test]
    fn a_release_search_address_or_proxy_that_cannot_be_used_is_refused_without_repeating_it() {
        let old = torbox(None, None);
        for typed in [
            "addon.example/torbox=tok-9f/manifest.json",
            "ftp://tok-9f.example",
        ] {
            let message = refusal(
                provider_save(
                    &[("provider", "torbox"), ("scraper_addon_url", typed)],
                    &old,
                ),
                "scraper_addon_url",
            );
            assert_eq!(
                message,
                "Type an http or https address, such as https://addon.example/manifest.json, or \
                 tick Clear."
            );
        }
        for typed in ["socks5://u:pa55@proxy:1080", "proxy:3128"] {
            let message = refusal(
                provider_save(
                    &[("provider", "torbox"), ("scraper_proxy_url", typed)],
                    &old,
                ),
                "scraper_proxy_url",
            );
            assert_eq!(
                message,
                "Type an http or https proxy address, such as http://user:password@host:3128, or \
                 tick Clear. A socks proxy cannot be used.",
                "{typed}"
            );
            assert!(!message.contains("pa55"));
        }
        // A stored value that cannot be used is refused too, so that a save which keeps it does
        // not fail when the release search is built; clearing it goes through.
        let bad = torbox(Some("addon.example"), Some("socks5://proxy:1"));
        let errors = provider_save(&[("provider", "torbox")], &bad).unwrap_err();
        let fields: Vec<&str> = errors.iter().map(|e| e.field).collect();
        assert_eq!(fields, ["scraper_addon_url", "scraper_proxy_url"]);
        assert!(errors[0]
            .message
            .starts_with("The address that is set cannot be used."));
        assert!(errors[1]
            .message
            .starts_with("The proxy address that is set cannot be used."));
        let fixed = provider_save(
            &[
                ("provider", "torbox"),
                ("scraper_addon_url_clear", "on"),
                ("scraper_proxy_url_clear", "on"),
            ],
            &bad,
        )
        .unwrap();
        assert_eq!(fixed, torbox(None, None));
    }

    /// The minimum interval takes what `SCRAPER_MIN_INTERVAL_MS` took, and each clear box takes
    /// what a checkbox takes.
    #[test]
    fn the_provider_forms_interval_and_clear_boxes_take_what_their_variables_took() {
        let read = |get: &dyn Fn(&str) -> Option<String>| debrid_from_form(get);
        number_field(
            "scraper_min_interval_ms",
            &read,
            &|f: &DebridForm| f.scraper_min_interval_ms,
            (1_000, 100, 60_000),
            "Type a whole number of milliseconds, from 100 to 60000.",
            None,
        );
        switch_field("scraper_addon_url_clear", &read, &|f: &DebridForm| {
            f.scraper_addon_url == SecretEdit::Clear
        });
        switch_field("scraper_proxy_url_clear", &read, &|f: &DebridForm| {
            f.scraper_proxy_url == SecretEdit::Clear
        });
    }

    /// The TMDB form: a typed key, trimmed, or none for a blank field, which keeps the stored one.
    #[test]
    fn the_tmdb_form_gives_the_typed_key_or_keeps_the_stored_one() {
        assert_eq!(
            tmdb_from_form(&sends(&[("tmdb_api_key", " key-1\n")])).as_deref(),
            Some("key-1")
        );
        assert_eq!(tmdb_from_form(&sends(&[("tmdb_api_key", "  ")])), None);
        assert_eq!(tmdb_from_form(&sends(&[])), None);
    }

    /// The Jellyfin form: the address and the mount path are shown, so what is sent is what is
    /// stored, and the key is a secret, kept while blank. A connection needs all three, a clear
    /// removes all three, and a form that changes nothing is the record as it is, even one that
    /// holds two of the three.
    #[test]
    fn the_jellyfin_form_needs_all_three_values_or_a_clear() {
        let old = JellyfinSettings {
            url: Some("http://jellyfin:8096".into()),
            api_key: Some("jf-old".into()),
            rclone_mount_path: Some("/media".into()),
        };
        let save = |pairs: &[(&str, &str)], old: &JellyfinSettings| {
            jellyfin_from_form(&sends(pairs))?.apply(old)
        };
        let shown = [
            ("jellyfin_url", "http://jellyfin:8096"),
            ("jellyfin_rclone_mount_path", "/media"),
        ];
        assert_eq!(save(&shown, &old).unwrap(), old, "the key is kept");
        let typed = save(
            &[
                ("jellyfin_url", " http://other:8096 "),
                ("jellyfin_api_key", " jf-new "),
                ("jellyfin_rclone_mount_path", "/mnt/library"),
            ],
            &old,
        )
        .unwrap();
        assert_eq!(
            typed,
            JellyfinSettings {
                url: Some("http://other:8096".into()),
                api_key: Some("jf-new".into()),
                rclone_mount_path: Some("/mnt/library".into()),
            }
        );
        assert_eq!(
            save(&[("jellyfin_clear", "on"), shown[0]], &old).unwrap(),
            JellyfinSettings::default(),
            "a clear wins over the values sent beside it"
        );
        assert_eq!(
            refusal(
                save(&[("jellyfin_rclone_mount_path", "/media")], &old),
                "jellyfin_url"
            ),
            "Type Jellyfin's address, such as http://jellyfin:8096. To stop using Jellyfin, \
             tick Clear instead."
        );
        assert_eq!(
            refusal(save(&[shown[0]], &old), "jellyfin_rclone_mount_path"),
            "Type the folder Jellyfin finds the library in, such as /media."
        );
        // A compose install's record holds the address and the mount path and no key.
        let two = JellyfinSettings {
            api_key: None,
            ..old.clone()
        };
        assert_eq!(save(&shown, &two).unwrap(), two, "nothing changed");
        assert_eq!(
            refusal(
                save(&[shown[0], ("jellyfin_rclone_mount_path", "/mnt")], &two),
                "jellyfin_api_key"
            ),
            "Type an API key from Jellyfin's dashboard."
        );
        assert_eq!(
            save(&[], &JellyfinSettings::default()).unwrap(),
            JellyfinSettings::default()
        );
        assert_eq!(
            refusal(
                jellyfin_from_form(&sends(&[("jellyfin_clear", "maybe")])),
                "jellyfin_clear"
            ),
            "This box takes on or off."
        );
    }

    /// Rule 16: an address that changes with the key left blank is refused beside the key, since
    /// the stored key would otherwise be sent to the new address. "Changes" is as text, so a
    /// trailing slash is a change; the same address with another folder keeps the key, and a new
    /// address with the key typed goes through.
    #[test]
    fn a_new_jellyfin_address_needs_the_key_typed_again() {
        let old = JellyfinSettings {
            url: Some("http://jellyfin:8096".into()),
            api_key: Some("jf-old".into()),
            rclone_mount_path: Some("/media".into()),
        };
        let save = |pairs: &[(&str, &str)], old: &JellyfinSettings| {
            jellyfin_from_form(&sends(pairs))?.apply(old)
        };
        let again = "Type the key again: the key that is set would otherwise be sent to the new \
                     address.";
        for url in ["http://other:8096", "http://jellyfin:8096/"] {
            assert_eq!(
                refusal(
                    save(
                        &[
                            ("jellyfin_url", url),
                            ("jellyfin_rclone_mount_path", "/media")
                        ],
                        &old
                    ),
                    "jellyfin_api_key"
                ),
                again,
                "{url}"
            );
        }
        assert_eq!(
            save(
                &[
                    ("jellyfin_url", " http://jellyfin:8096 "),
                    ("jellyfin_rclone_mount_path", "/mnt")
                ],
                &old
            )
            .unwrap(),
            JellyfinSettings {
                rclone_mount_path: Some("/mnt".into()),
                ..old.clone()
            },
            "the same address keeps the key"
        );
        assert_eq!(
            save(
                &[
                    ("jellyfin_url", "http://other:8096"),
                    ("jellyfin_api_key", "jf-new"),
                    ("jellyfin_rclone_mount_path", "/media")
                ],
                &old
            )
            .unwrap()
            .api_key
            .as_deref(),
            Some("jf-new")
        );
        // A record holding a key and no address sends that key to no address it did not name.
        let no_address = JellyfinSettings {
            url: None,
            ..old.clone()
        };
        assert_eq!(
            refusal(
                save(
                    &[
                        ("jellyfin_url", "http://other:8096"),
                        ("jellyfin_rclone_mount_path", "/media")
                    ],
                    &no_address
                ),
                "jellyfin_api_key"
            ),
            again
        );
    }

    /// Rule 15: while a release search address that is not https is stored and kept, a new proxy
    /// needs the address typed again or cleared, because the new proxy would see it in full. A
    /// proxy cleared, the same proxy, an https address, an address typed again or cleared, and no
    /// address stored, each need nothing.
    #[test]
    fn a_new_proxy_needs_a_plain_http_release_search_address_again() {
        let plain = "http://search.lan:7000/torbox=tok-old";
        let asked = "The address is not an https address, so a new proxy would see it in full: \
                     a new proxy needs the address typed again, or Clear ticked.";
        for old in [
            torbox(Some(plain), Some("http://old-proxy:3128")),
            torbox(Some(plain), None),
        ] {
            let message = refusal(
                provider_save(
                    &[
                        ("provider", "torbox"),
                        ("scraper_proxy_url", "http://new-proxy:3128"),
                    ],
                    &old,
                ),
                "scraper_addon_url",
            );
            assert_eq!(message, asked, "{:?}", old.scraper_proxy_url);
            assert!(!message.contains("search.lan") && !message.contains("new-proxy"));
        }
        let old = torbox(Some(plain), Some("http://old-proxy:3128"));
        for pairs in [
            &[("provider", "torbox"), ("scraper_proxy_url_clear", "on")][..],
            &[
                ("provider", "torbox"),
                ("scraper_proxy_url", "http://old-proxy:3128"),
            ][..],
            &[
                ("provider", "torbox"),
                ("scraper_proxy_url", "http://new-proxy:3128"),
                ("scraper_addon_url", plain),
            ][..],
            &[
                ("provider", "torbox"),
                ("scraper_proxy_url", "http://new-proxy:3128"),
                ("scraper_addon_url_clear", "on"),
            ][..],
        ] {
            assert!(provider_save(pairs, &old).is_ok(), "{pairs:?}");
        }
        for old in [
            torbox(
                Some("https://search.example/torbox=tok-old"),
                Some("http://old-proxy:3128"),
            ),
            torbox(None, Some("http://old-proxy:3128")),
        ] {
            assert!(
                provider_save(
                    &[
                        ("provider", "torbox"),
                        ("scraper_proxy_url", "http://new-proxy:3128")
                    ],
                    &old
                )
                .is_ok(),
                "{:?}",
                old.scraper_addon_url
            );
        }
    }

    /// The `Debug` of what a connection form read shows no secret it holds.
    #[test]
    fn the_debug_of_a_connection_form_shows_no_secret() {
        let debrid = debrid_from_form(&sends(&[
            ("provider", "torbox"),
            ("token", "tok-secret-1"),
            (
                "scraper_addon_url",
                "https://addon.example/torbox=tok-secret-1",
            ),
            ("scraper_proxy_url", "http://u:pa55@proxy:1"),
        ]))
        .unwrap();
        let jellyfin = jellyfin_from_form(&sends(&[
            ("jellyfin_url", "http://jellyfin:8096"),
            ("jellyfin_api_key", "jf-secret-2"),
        ]))
        .unwrap();
        let shown = format!(
            "{debrid:?} {jellyfin:?} {:?}",
            SecretEdit::Set("pa55".into())
        );
        for secret in ["tok-secret-1", "pa55", "jf-secret-2"] {
            assert!(!shown.contains(secret), "{shown}");
        }
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    // ── the points ───────────────────────────────────────────────────────────
    // The rule numbers are those of `docs/superpowers/specs/2026-12-21-points-design.md`.

    /// The quality group as the build before the points has it.
    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct QualityBefore {
        max_resolution: String,
        audio_language: String,
        subtitle_language: String,
        prefer_hevc: bool,
        prefer_hdr: bool,
    }

    /// The record as the build before the points has it. Its other groups are the same in both.
    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct SettingsBefore {
        debrid: DebridSettings,
        tmdb: TmdbSettings,
        jellyfin: JellyfinSettings,
        quality: QualityBefore,
        library: LibrarySettings,
        upgrades: UpgradeSettings,
        advanced: AdvancedSettings,
        identity: Identity,
    }

    /// `s` as the build before the points holds it.
    fn before_the_points(s: &Settings) -> SettingsBefore {
        let s = s.clone();
        SettingsBefore {
            debrid: s.debrid,
            tmdb: s.tmdb,
            jellyfin: s.jellyfin,
            quality: QualityBefore {
                max_resolution: s.quality.max_resolution,
                audio_language: s.quality.audio_language,
                subtitle_language: s.quality.subtitle_language,
                prefer_hevc: s.quality.prefer_hevc,
                prefer_hdr: s.quality.prefer_hdr,
            },
            library: s.library,
            upgrades: s.upgrades,
            advanced: s.advanced,
            identity: s.identity,
        }
    }

    /// Store `record` as the build before the points stores it: the record alone.
    async fn saved_by_the_build_before(store: &Store, record: &SettingsBefore) {
        let text = serde_json::to_string(record).unwrap();
        store.set_ui_setting(SETTINGS_KEY, text).await.unwrap();
    }

    /// A database the build before the points left, with its two switches as given.
    async fn left_by_the_build_before(prefer_hevc: bool, prefer_hdr: bool) -> Store {
        let store = Store::in_memory();
        let mut record = before_the_points(&seeded(WITH_A_TOKEN));
        record.quality.prefer_hevc = prefer_hevc;
        record.quality.prefer_hdr = prefer_hdr;
        saved_by_the_build_before(&store, &record).await;
        store
            .set_ui_setting(RAISED_ROW, "kept".into())
            .await
            .unwrap();
        store
    }

    /// The points an admin set: other numbers, a "Never" and another step.
    fn set_by_an_admin() -> Points {
        let mut points = Points::default();
        points.p2160.points = -300;
        points.hevc.points = 35;
        points.hdr10_plus.points = 7;
        points.dolby_vision_only.never = true;
        points.step = 45;
        points
    }

    /// Rule 5.
    #[tokio::test]
    async fn a_record_from_the_build_before_gets_its_points_from_its_switches() {
        for (hevc, hdr) in [(true, false), (false, false), (true, true), (false, true)] {
            let store = left_by_the_build_before(hevc, hdr).await;
            assert_eq!(load(&store).await.unwrap().unwrap().points, None);
            let s = load_or_seed(&store, &env(&[])).await.unwrap();
            let points = s.points.clone().expect("points");
            let label = format!("HEVC {hevc}, HDR {hdr}");
            assert_eq!(points.hevc.points, if hevc { 15 } else { 0 }, "{label}");
            for kind in [
                points.hdr10,
                points.hdr10_plus,
                points.hlg,
                points.dolby_vision_with_hdr10,
                points.dolby_vision_only,
            ] {
                assert_eq!(kind.points, if hdr { 4 } else { 0 }, "{label}");
            }
            assert_eq!(points.sdr.points, 0, "{label}");
            let limit = MaxResolution::P1080;
            assert_eq!(points, Points::seeded(hevc, hdr, limit), "{label}");
            assert_eq!((s.quality.prefer_hevc, s.quality.prefer_hdr), (hevc, hdr));
            let prefs = s.to_config(&env_only(&[])).acquisition.prefs;
            assert_eq!(prefs.points, points, "{label}");
            assert_eq!(prefs.points.switches(), (hevc, hdr));
            // The other settings stay, and the filled record is the stored one.
            assert_eq!(s.advanced.scan_interval_secs, 120);
            assert_eq!(load(&store).await.unwrap(), Some(s), "{label}");
        }
    }

    /// The words of the resolutions that are "Never" in `s`, and that no other kind is.
    fn never_fetched(s: &Settings) -> Vec<&'static str> {
        use crate::points::{kind_words, AKind, Resolution};
        let mut points = s.points.clone().expect("points");
        let all = KIND_FIELDS
            .iter()
            .filter(|field| (field.of)(&mut points).never);
        let all = all.count();
        let resolutions: Vec<&str> = (Resolution::ALL.into_iter().map(AKind::Resolution))
            .filter(|kind| points.is_never(*kind))
            .map(kind_words)
            .collect();
        assert_eq!(all, resolutions.len(), "only resolutions are Never");
        resolutions
    }

    /// Rule 26: DMM fetches what it fetched before. A word nobody knows is what the build before
    /// reads it as, 1080p, and the record then holds that.
    #[tokio::test]
    async fn a_stored_limit_becomes_never_on_the_resolutions_above_it() {
        let above_1080p = vec!["2160p", "1440p"];
        for (word, never, kept) in [
            ("720p", vec!["2160p", "1440p", "1080p"], "720p"),
            ("1080p", above_1080p.clone(), "1080p"),
            ("2160p", vec![], "2160p"),
            ("4k", vec![], "2160p"),
            ("banana", above_1080p.clone(), "1080p"),
            ("", above_1080p, "1080p"),
        ] {
            for setup_finished in [false, true] {
                let label = format!("{word:?}, setup finished: {setup_finished}");
                let store = left_by_the_build_before(true, false).await;
                if setup_finished {
                    store.mark_setup_finished(1).await.unwrap();
                }
                let mut left = before_the_points(&load(&store).await.unwrap().unwrap());
                left.quality.max_resolution = word.into();
                saved_by_the_build_before(&store, &left).await;

                let s = load_or_seed(&store, &env(&[])).await.unwrap();
                assert_eq!(never_fetched(&s), never, "{label}");
                assert_eq!(s.quality.max_resolution, kept, "{label}");
                assert_eq!(load(&store).await.unwrap(), Some(s.clone()), "{label}");
                let changed = store.points_changed_at().await.unwrap();
                assert_eq!(changed.is_some(), setup_finished, "{label}");

                // A second start changes nothing.
                store
                    .set_ui_setting("points_changed_at", "7".into())
                    .await
                    .unwrap();
                let row = store.raw_ui_setting_row(SETTINGS_KEY);
                assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), s, "{label}");
                assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), row, "{label}");
                let changed = store.points_changed_at().await.unwrap();
                assert_eq!(changed, Some(7), "{label}");
            }
        }
    }

    /// Rule 26: a limit an admin set in the build before is applied to the kept points when this
    /// build starts again, and a "Never" the admin set on a lower resolution stays. A second trip
    /// there and back does the same.
    #[tokio::test]
    async fn a_limit_turned_in_the_build_before_is_applied_to_the_kept_points() {
        for (word, never) in [
            ("1080p", vec!["2160p", "1440p", "480p and lower"]),
            ("2160p", vec!["480p and lower"]),
            ("720p", vec!["2160p", "1440p", "1080p", "480p and lower"]),
        ] {
            let store = left_by_the_build_before(true, false).await;
            store.mark_setup_finished(1).await.unwrap();
            let mut s = load_or_seed(&store, &env(&[])).await.unwrap();
            let mut points = s.points.clone().unwrap();
            points.p480.never = true;
            points.remux.points = 90;
            s = s.with_points(points);
            save(&store, &s).await.unwrap();

            let text = store.ui_setting(SETTINGS_KEY).await.unwrap();
            let mut back: SettingsBefore = serde_json::from_str(&text).unwrap();
            assert_eq!(back.quality.max_resolution, "1080p");
            back.quality.max_resolution = word.into();
            saved_by_the_build_before(&store, &back).await;

            let forward = load_or_seed(&store, &env(&[])).await.unwrap();
            assert_eq!(never_fetched(&forward), never, "{word}");
            assert_eq!(forward.points.as_ref().unwrap().remux.points, 90);
            assert_eq!(forward.quality.max_resolution, word);
            assert_eq!(load(&store).await.unwrap(), Some(forward));

            // The build before reads the limit it was left with, and a second trip turns it back.
            let text = store.ui_setting(SETTINGS_KEY).await.unwrap();
            let mut back: SettingsBefore = serde_json::from_str(&text).unwrap();
            assert_eq!(back.quality.max_resolution, word);
            back.quality.max_resolution = "1080p".into();
            saved_by_the_build_before(&store, &back).await;
            let again = load_or_seed(&store, &env(&[])).await.unwrap();
            let never = ["2160p", "1440p", "480p and lower"];
            assert_eq!(never_fetched(&again), never, "{word} and back");
            assert_eq!(again.points.as_ref().unwrap().remux.points, 90);
            assert_eq!(again.quality.max_resolution, "1080p");
        }
    }

    /// Rule 26: a record that holds points beside a limit they do not stand for, as a build between
    /// the two wrote it. The points are brought into line, which counts as a change of them and is
    /// done once.
    #[tokio::test]
    async fn points_that_do_not_stand_for_the_stored_limit_follow_it() {
        for (word, never, turned) in [
            ("1080p", vec!["2160p", "1440p"], true),
            ("720p", vec!["2160p", "1440p", "1080p"], true),
            ("2160p", vec![], false),
        ] {
            let store = left_by_the_build_before(true, false).await;
            store.mark_setup_finished(1).await.unwrap();
            the_image_counts(&store).await;
            let mut points = Points::default();
            points.turn_limit(MaxResolution::P2160);
            points.step = 45;
            let s = load(&store).await.unwrap().unwrap().with_points(points);
            let mut record = serde_json::to_value(&s).unwrap();
            record["quality"]["max_resolution"] = word.into();
            let record = record.to_string();
            store.set_ui_setting(SETTINGS_KEY, record).await.unwrap();

            let (s, logs) = crate::test_log::capture_async(
                tracing::Level::INFO,
                load_or_seed(&store, &env(&[])),
            )
            .await;
            let s = s.unwrap();
            assert_eq!(never_fetched(&s), never, "{word}");
            assert_eq!(s.points.as_ref().unwrap().step, 45);
            assert_eq!(s.quality.max_resolution, word);
            assert_eq!(load(&store).await.unwrap(), Some(s.clone()));
            let changed = store.points_changed_at().await.unwrap();
            assert_eq!(changed.is_some(), turned, "{word}");
            assert_eq!(
                logs.contains(
                    "No copy in the library is replaced, or deleted as a duplicate, for a day"
                ),
                turned,
                "{logs}"
            );
            let row = store.raw_ui_setting_row(SETTINGS_KEY);
            assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), s);
            assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), row, "{word}");
        }
    }

    /// Rule 27: the build before compared copies by other rules.
    #[tokio::test]
    async fn its_first_start_counts_as_a_change_once_setup_is_finished() {
        let started = crate::now_unix_secs();
        for setup_finished in [false, true] {
            let store = left_by_the_build_before(true, false).await;
            if setup_finished {
                store.mark_setup_finished(1).await.unwrap();
            }
            load_or_seed(&store, &env(&[])).await.unwrap();
            let changed = store.points_changed_at().await.unwrap();
            assert_eq!(changed.is_some(), setup_finished);
            assert!(changed.is_none_or(|at| at >= started));
            assert_eq!(store.languages_changed_at().await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn a_second_start_does_not() {
        let store = left_by_the_build_before(true, false).await;
        store.mark_setup_finished(1).await.unwrap();
        let first = load_or_seed(&store, &env(&[])).await.unwrap();
        store
            .set_ui_setting("points_changed_at", "7".into())
            .await
            .unwrap();
        let row = store.raw_ui_setting_row(SETTINGS_KEY);
        assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), first);
        assert_eq!(store.points_changed_at().await.unwrap(), Some(7));
        assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), row);
    }

    #[tokio::test]
    async fn a_new_database_is_seeded_and_has_no_change() {
        let store = Store::in_memory();
        store.mark_setup_finished(1).await.unwrap();
        let seeds = env(&[
            ("PREFER_HEVC", "no"),
            ("PREFER_HDR", "yes"),
            ("MAX_RESOLUTION", "720p"),
        ]);
        let s = load_or_seed(&store, &seeds).await.unwrap();
        let points = Points::seeded(false, true, MaxResolution::P720);
        assert_eq!(s.points, Some(points));
        assert_eq!(never_fetched(&s), ["2160p", "1440p", "1080p"]);
        assert_eq!(s.points.unwrap().hdr10.points, 4);
        assert_eq!(s.quality.max_resolution, "720p");
        assert_eq!(store.points_changed_at().await.unwrap(), None);
    }

    /// Review focus 5 of the points plan: a build that goes back reads the record this one wrote,
    /// with its switches and its highest resolution as the points stand for them.
    #[tokio::test]
    async fn the_build_before_reads_a_record_with_points() {
        let kind = |points, never| crate::points::Kind { points, never };
        for (points, switches, limit) in [
            (Points::default(), (true, false), "1080p"),
            (
                Points::seeded(false, true, MaxResolution::P2160),
                (false, true),
                "2160p",
            ),
            (set_by_an_admin(), (true, true), "1080p"),
            (
                Points {
                    hevc: kind(-5, false),
                    sdr: kind(90, false),
                    dolby_vision_only: kind(1, true),
                    p1080: kind(1_080, true),
                    ..Points::default()
                },
                (false, true),
                "720p",
            ),
        ] {
            let store = Store::in_memory();
            let mut s = seeded(WITH_A_TOKEN);
            s.points = Some(points);
            save(&store, &s).await.unwrap();
            let text = store.ui_setting(SETTINGS_KEY).await.unwrap();
            let read: SettingsBefore = serde_json::from_str(&text).unwrap();
            let mut want = before_the_points(&s);
            (want.quality.prefer_hevc, want.quality.prefer_hdr) = switches;
            want.quality.max_resolution = limit.into();
            assert_eq!(read, want);
            // This build runs on the switches the points stand for too.
            let prefs = s.to_config(&env_only(&[])).acquisition.prefs;
            assert_eq!(prefs.points.switches(), switches);
        }
    }

    /// Review focus 5: the build before drops the points when it saves, and the next start of this
    /// one finds them kept, whatever the switches then say. Without the kept row the switches give
    /// the nearest points.
    #[tokio::test]
    async fn going_back_and_forward_keeps_the_points() {
        for kept in [true, false] {
            let store = Store::in_memory();
            store.mark_setup_finished(1).await.unwrap();
            let mut s = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap();
            s.points = Some(set_by_an_admin());
            save(&store, &s).await.unwrap();
            // The build before reads the record, changes a value of its own, and saves it.
            let text = store.ui_setting(SETTINGS_KEY).await.unwrap();
            let mut back: SettingsBefore = serde_json::from_str(&text).unwrap();
            back.library.removal_delay_secs = 99;
            saved_by_the_build_before(&store, &back).await;
            if !kept {
                store.put_raw_ui_setting_row(POINTS_KEPT_KEY, b"not points");
            }
            let forward = load_or_seed(&store, &env(&[])).await.unwrap();
            let want = if kept {
                set_by_an_admin()
            } else {
                Points::seeded(true, true, MaxResolution::P1080)
            };
            assert_eq!(forward.points, Some(want), "{kept}");
            assert_eq!(forward.library.removal_delay_secs, 99);
            assert!(store.points_changed_at().await.unwrap().is_some());
            assert_eq!(load(&store).await.unwrap(), Some(forward), "{kept}");
        }
    }

    /// Store the record of `store` as 99f926c saves it: that build decodes the points without the
    /// sound and the channels, and writes both the record and the points beside it.
    async fn saved_by_99f926c(store: &Store, change: impl FnOnce(&mut Value)) {
        let text = store.ui_setting(SETTINGS_KEY).await.unwrap();
        let mut record: Value = serde_json::from_str(&text).unwrap();
        let points = record["points"].as_object_mut().unwrap();
        for field in crate::points::sound_fields() {
            points.remove(field.name).expect("a kind of the sound");
        }
        change(&mut record);
        let points = record["points"].to_string();
        let record = record.to_string();
        store.set_ui_setting(POINTS_KEPT_KEY, points).await.unwrap();
        store.set_ui_setting(SETTINGS_KEY, record).await.unwrap();
    }

    /// Rule 43 of the points design: a build that goes back drops the points of the sound and the
    /// channels when it saves, and this one takes them from those it kept, with what was changed
    /// there. That counts as a change of the points (rule 27), once.
    #[tokio::test]
    async fn going_back_to_99f926c_and_forward_keeps_the_points_of_the_sound() {
        let store = Store::in_memory();
        store.mark_setup_finished(1).await.unwrap();
        let mut s = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap();
        let mut set = set_by_an_admin();
        set.truehd_atmos.points = 40;
        set.mono.never = true;
        s = s.with_points(set.clone());
        save(&store, &s).await.unwrap();

        // Read by 99f926c and not saved, the record holds them still.
        assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), s);
        assert_eq!(store.points_changed_at().await.unwrap(), None);

        saved_by_99f926c(&store, |record| {
            record["points"]["hevc"]["points"] = 99.into();
            record["library"]["removal_delay_secs"] = 77.into();
        })
        .await;
        let forward = load_or_seed(&store, &env(&[])).await.unwrap();
        set.hevc.points = 99;
        assert_eq!(forward.points, Some(set.clone()));
        assert_eq!(forward.library.removal_delay_secs, 77);
        assert!(store.points_changed_at().await.unwrap().is_some());
        assert_eq!(load(&store).await.unwrap(), Some(forward.clone()));
        assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), forward);

        // Saved by 99f926c and then by the build before the points, which drops them all.
        saved_by_99f926c(&store, |_| {}).await;
        let text = store.ui_setting(SETTINGS_KEY).await.unwrap();
        let back: SettingsBefore = serde_json::from_str(&text).unwrap();
        saved_by_the_build_before(&store, &back).await;
        let forward = load_or_seed(&store, &env(&[])).await.unwrap();
        assert_eq!(forward.points, Some(set));
    }

    /// The database has had the day of hold for the size of the image ([`hold_for_the_image_once`]).
    async fn the_image_counts(store: &Store) {
        let row = store.set_ui_setting(IMAGE_COUNTS_KEY, "held".to_string());
        row.await.unwrap();
    }

    /// The first start of a build that counts the image before the name begins a day of hold, once
    /// and with the settings as they are. A new database has nothing to hold still.
    #[tokio::test]
    async fn the_first_start_that_counts_the_image_begins_a_day_of_hold_once() {
        let store = Store::in_memory();
        store.mark_setup_finished(1).await.unwrap();
        let s = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap();
        assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), s);
        assert_eq!(store.points_changed_at().await.unwrap(), None, "a new one");

        let store = Store::in_memory();
        store.mark_setup_finished(1).await.unwrap();
        save(&store, &s).await.unwrap();
        let before = crate::now_unix_secs();
        let no_env = env(&[]);
        let first = load_or_seed(&store, &no_env);
        let (first, logs) = crate::test_log::capture_async(tracing::Level::INFO, first).await;
        assert_eq!(first.unwrap(), s);
        assert!(store.points_changed_at().await.unwrap() >= Some(before));
        let said = "The size of a file's picture now counts before the resolution its name gives. \
                    No copy in the library is replaced, or deleted as a duplicate, for a day";
        assert!(logs.contains(said), "{logs}");
        let long_ago = store.set_ui_setting("points_changed_at", "7".to_string());
        long_ago.await.unwrap();
        assert_eq!(load_or_seed(&store, &env(&[])).await.unwrap(), s);
        assert_eq!(store.points_changed_at().await.unwrap(), Some(7), "once");
    }

    /// Rule 41 of the points design: the first start of this build on a record of 99f926c changes no
    /// points and starts no day of hold, and nor does coming back while every kind of the sound is
    /// at 0.
    #[tokio::test]
    async fn the_first_start_with_the_sound_changes_nothing() {
        let at_0 = serde_json::to_string(&Points::default()).unwrap();
        for kept in [None, Some("not points"), Some(at_0.as_str())] {
            let left_by_99f926c = Store::in_memory();
            let settings = load_or_seed(&left_by_99f926c, &env(WITH_A_TOKEN)).await;
            let mut s = settings.unwrap();
            s.points = Some(set_by_an_admin());
            save(&left_by_99f926c, &s).await.unwrap();
            saved_by_99f926c(&left_by_99f926c, |_| {}).await;
            // Its database has the two rows it wrote, and a third only once this build has run. One
            // that does not decode is passed over.
            let store = Store::in_memory();
            store.mark_setup_finished(1).await.unwrap();
            for key in [SETTINGS_KEY, POINTS_KEPT_KEY] {
                let row = left_by_99f926c.raw_ui_setting_row(key).unwrap();
                store.put_raw_ui_setting_row(key, &row);
            }
            assert_eq!(store.raw_ui_setting_row(SOUND_POINTS_KEPT_KEY), None);
            the_image_counts(&store).await;
            match kept {
                Some("not points") => {
                    store.put_raw_ui_setting_row(SOUND_POINTS_KEPT_KEY, b"not points");
                }
                Some(row) => {
                    let set = store.set_ui_setting(SOUND_POINTS_KEPT_KEY, row.into());
                    set.await.unwrap();
                }
                None => {}
            }
            let before = store.ui_setting(SETTINGS_KEY).await.unwrap();
            let started = load_or_seed(&store, &env(&[])).await.unwrap();
            assert_eq!(started.points, Some(set_by_an_admin()), "{kept:?}");
            assert_eq!(store.points_changed_at().await.unwrap(), None, "{kept:?}");
            assert_eq!(store.ui_setting(SETTINGS_KEY).await.unwrap(), before);
        }
    }

    /// The kept points come back as they were, but for a switch turned in the build before, which
    /// changes the kinds it stands for (rulings 19 and 22 of the points plan).
    #[tokio::test]
    async fn the_kept_points_win_over_the_switches() {
        let mut kept = set_by_an_admin();
        kept.dolby_vision_with_hdr10.points = -500;
        assert_eq!(kept.switches(), (true, true));
        let hevc_off = |points: &mut Points| points.hevc.points = 0;
        let hdr_off = |points: &mut Points| points.hdr10_plus.points = 0;
        for (hevc, hdr) in [(true, true), (false, true), (true, false), (false, false)] {
            let mut want = kept.clone();
            if !hevc {
                hevc_off(&mut want);
            }
            if !hdr {
                hdr_off(&mut want);
            }
            let store = left_by_the_build_before(hevc, hdr).await;
            let row = serde_json::to_string(&kept).unwrap();
            store.set_ui_setting(POINTS_KEPT_KEY, row).await.unwrap();
            let s = load_or_seed(&store, &env(&[])).await.unwrap();
            assert_eq!(s.points, Some(want), "HEVC {hevc}, HDR {hdr}");
            assert_eq!((s.quality.prefer_hevc, s.quality.prefer_hdr), (hevc, hdr));
            assert_eq!(load(&store).await.unwrap(), Some(s));
        }
    }

    /// The first start of this build holds the library for a day, and says so only when it does.
    #[tokio::test]
    async fn a_fill_that_notes_a_time_says_that_nothing_is_replaced_for_a_day() {
        for setup_finished in [true, false] {
            let store = left_by_the_build_before(true, false).await;
            if setup_finished {
                store.mark_setup_finished(1).await.unwrap();
            }
            let (s, logs) = crate::test_log::capture_async(
                tracing::Level::INFO,
                load_or_seed(&store, &env(&[])),
            )
            .await;
            s.unwrap();
            assert!(logs.contains("had no points"), "{logs}");
            assert_eq!(
                logs.contains(
                    "No copy in the library is replaced, or deleted as a duplicate, for a day"
                ),
                setup_finished,
                "{logs}"
            );
        }
    }

    /// A time noted while the clock ran ahead holds the library until a day after it, so each start
    /// says so once, for the languages and for the points.
    #[tokio::test]
    async fn a_time_in_the_future_is_warned_about_at_start_up() {
        let now = crate::now_unix_secs();
        for (key, names) in [
            ("languages_changed_at", "language setting"),
            ("points_changed_at", "points"),
        ] {
            for (at, warned) in [(now + 3 * 86_400, 1), (now - 60, 0)] {
                let store = Store::in_memory();
                load_or_seed(&store, &env(&[])).await.unwrap();
                store.set_ui_setting(key, at.to_string()).await.unwrap();
                let (s, logs) = crate::test_log::capture_async(
                    tracing::Level::WARN,
                    load_or_seed(&store, &env(&[])),
                )
                .await;
                assert!(s.is_ok());
                assert_eq!(logs.matches("lies in the future").count(), warned, "{logs}");
                assert_eq!(logs.contains(names), warned == 1, "{logs}");
            }
        }
        // A time that does not read is said too, and stops no start.
        let store = Store::in_memory();
        load_or_seed(&store, &env(&[])).await.unwrap();
        store
            .set_ui_setting("points_changed_at", "yesterday".into())
            .await
            .unwrap();
        let (s, logs) =
            crate::test_log::capture_async(tracing::Level::WARN, load_or_seed(&store, &env(&[])))
                .await;
        assert!(s.is_ok());
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
    }

    /// With every HDR and Dolby Vision kind below 0 a switch turned in an older build has no number
    /// to raise, so the points go on standing for it turned off.
    #[test]
    fn a_switch_with_no_number_to_raise_stays_off() {
        let mut points = Points::default();
        for kind in [
            &mut points.hdr10,
            &mut points.hdr10_plus,
            &mut points.hlg,
            &mut points.dolby_vision_with_hdr10,
            &mut points.dolby_vision_only,
        ] {
            kind.points = -5;
        }
        let mut turned = points.clone();
        turned.turn_switches(true, true);
        assert_eq!(turned, points);
        assert!(!seeded(&[]).with_points(turned).quality.prefer_hdr);
    }

    /// Kept points that cannot be read may be ones an admin set, so the start stops as it does for
    /// a record that cannot be read, and writes nothing.
    #[tokio::test]
    async fn kept_points_that_cannot_be_read_stop_the_start() {
        let store = left_by_the_build_before(true, false).await;
        let before = store.raw_ui_setting_row(SETTINGS_KEY);
        store.fail_ui_setting_row_reads(Some(POINTS_KEPT_KEY));
        let e = load_or_seed(&store, &env(&[])).await.unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        assert!(e.to_string().starts_with(UNREADABLE), "{e}");
        assert_eq!(store.raw_ui_setting_row(SETTINGS_KEY), before);
        store.fail_ui_setting_row_reads(None);
        assert!(load_or_seed(&store, &env(&[])).await.is_ok());
    }

    #[tokio::test]
    async fn points_that_cannot_be_written_stop_the_start_and_are_tried_again() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut record = before_the_points(&seeded(WITH_A_TOKEN));
        record.quality.prefer_hdr = true;
        saved_by_the_build_before(&store, &record).await;
        store.mark_setup_finished(1).await.unwrap();
        switch.arm_after(0, 1);
        let e = load_or_seed(&store, &env(&[])).await.unwrap_err();
        assert!(matches!(e, AppError::SettingsRecord(_)), "{e:?}");
        assert_eq!(
            e.to_string(),
            "The points of the kinds of release could not be stored, because the database could \
             not be written (I/O error: write blocked (armed)). The next start tries again; check \
             that the database file can be written and that its disk has space."
        );
        switch.disarm();
        let reopened = switch.reopen();
        assert_eq!(load(&reopened).await.unwrap().unwrap().points, None);
        assert_eq!(reopened.points_changed_at().await.unwrap(), None);
        assert_eq!(reopened.raw_ui_setting_row(POINTS_KEPT_KEY), None);
        let s = load_or_seed(&reopened, &env(&[])).await.unwrap();
        let points = Points::seeded(true, true, MaxResolution::P1080);
        assert_eq!(s.points, Some(points));
        assert!(reopened.points_changed_at().await.unwrap().is_some());
    }

    /// A record edited by hand or written by another build starts, and gives no step of 0 and no
    /// number beyond the limits.
    #[tokio::test]
    async fn a_record_with_odd_points_starts() {
        let mut whole = serde_json::to_value(seeded(WITH_A_TOKEN)).unwrap();
        for (odd, points) in [
            // No points at all: the switches and the highest resolution give them.
            (serde_json::json!(null), Points::default()),
            (serde_json::json!("many"), Points::default()),
            (serde_json::json!([1, 2]), Points::default()),
            // Each value alone. The record's highest resolution, 1080p, puts 2160p on "Never".
            (
                serde_json::json!({
                    "p2160": {"points": 99_999_999_999_i64, "never": false},
                    "p480": {"points": -10_001, "never": true},
                    "hevc": {"points": "lots"},
                    "sdr": 5,
                    "another_day": {"points": 3, "never": true},
                    "step": 0
                }),
                {
                    let mut points = Points::default();
                    points.p2160.points = 10_000;
                    points.p480 = crate::points::Kind {
                        points: -10_000,
                        never: true,
                    };
                    points.step = 1;
                    points
                },
            ),
        ] {
            let store = Store::in_memory();
            whole["points"] = odd.clone();
            store
                .set_ui_setting(SETTINGS_KEY, whole.to_string())
                .await
                .unwrap();
            let s = load_or_seed(&store, &env(&[])).await.unwrap();
            assert_eq!(s.points, Some(points), "{odd}");
            assert_eq!(s.advanced.scan_interval_secs, 120, "{odd}");
        }
    }

    /// Each path that writes the record writes the kept points in the same transaction.
    #[tokio::test]
    async fn every_save_of_the_record_keeps_its_points() {
        let mut s = seeded(WITH_A_TOKEN);
        s.points = Some(set_by_an_admin());
        s.quality.prefer_hdr = true;
        for path in 0..6 {
            let store = Store::in_memory();
            match path {
                0 => save(&store, &s).await.unwrap(),
                1 => {
                    let noted = save_changed(&store, &s, Changed::default(), 5).await;
                    assert!(!noted.unwrap());
                }
                2 => store
                    .begin_account_move(crate::account_move::MoveState::default(), &s)
                    .await
                    .unwrap(),
                3 => store
                    .begin_server_move(&s, Vec::new(), "srv".into())
                    .await
                    .unwrap(),
                // The first start of a new database, and the start that fills a record.
                4 => s = load_or_seed(&store, &env(WITH_A_TOKEN)).await.unwrap(),
                _ => {
                    saved_by_the_build_before(&store, &before_the_points(&s)).await;
                    s = load_or_seed(&store, &env(&[])).await.unwrap();
                }
            }
            let kept = store.ui_setting(POINTS_KEPT_KEY).await;
            let kept: Points = serde_json::from_str(&kept.expect("a kept row")).unwrap();
            assert_eq!(Some(&kept), s.points.as_ref(), "path {path}");
            assert_eq!(load(&store).await.unwrap().as_ref(), Some(&s), "{path}");
        }
    }

    /// A switch turned in an older build, which has no points, sets the points it stands for and
    /// leaves the rest as they are.
    #[test]
    fn a_switch_turned_in_an_older_build_sets_its_points() {
        let mut s = seeded(&[]);
        s.points = Some(set_by_an_admin());
        let set = |s: &mut Settings, hevc, hdr| {
            let mut points = s.points.clone().unwrap();
            points.turn_switches(hevc, hdr);
            *s = s.clone().with_points(points);
            assert_eq!((s.quality.prefer_hevc, s.quality.prefer_hdr), (hevc, hdr));
            let prefs = s.to_config(&env_only(&[])).acquisition.prefs;
            assert_eq!(prefs.points.switches(), (hevc, hdr));
            s.points.clone().unwrap()
        };
        assert_eq!(set(&mut s, true, true), set_by_an_admin(), "none is turned");
        let mut want = set_by_an_admin();
        want.hevc.points = 0;
        assert_eq!(set(&mut s, false, true), want);
        want.hdr10_plus.points = 0;
        assert_eq!(set(&mut s, false, false), want, "Never stays");
        for kind in [
            &mut want.hdr10,
            &mut want.hdr10_plus,
            &mut want.hlg,
            &mut want.dolby_vision_with_hdr10,
            &mut want.dolby_vision_only,
        ] {
            kind.points = 4;
        }
        want.hevc.points = 15;
        assert_eq!(set(&mut s, true, true), want);
    }

    /// The Settings page's form of `points`, as a browser sends it.
    fn points_form(points: &Points) -> std::collections::HashMap<String, String> {
        let mut points = points.clone();
        let mut form = std::collections::HashMap::new();
        for field in &KIND_FIELDS {
            let kind = *(field.of)(&mut points);
            form.insert(format!("points_{}", field.name), kind.points.to_string());
            if kind.never {
                form.insert(format!("never_{}", field.name), "on".to_string());
            }
        }
        form.insert("points_step".into(), points.step.to_string());
        form
    }

    #[test]
    fn the_form_takes_what_the_record_holds() {
        let mut all_never = Points::default();
        for (i, field) in KIND_FIELDS.iter().enumerate() {
            *(field.of)(&mut all_never) = crate::points::Kind {
                points: 10_000 - 580 * i as i32,
                never: true,
            };
        }
        all_never.step = 10_000;
        for points in [
            Points::default(),
            Points::seeded(false, true, MaxResolution::P2160),
            set_by_an_admin(),
            all_never,
        ] {
            let form = points_form(&points);
            assert_eq!(
                points_from_form(&|name| form.get(name).cloned()),
                Ok(points)
            );
        }
        // The names in the record are the names in the form.
        let record = serde_json::to_value(Points::default()).unwrap();
        for field in &KIND_FIELDS {
            assert!(record[field.name].is_object(), "{}", field.name);
        }
        assert_eq!(record.as_object().unwrap().len(), KIND_FIELDS.len() + 1);
        // A blank number is the one DMM starts with, and a box that is not sent is not ticked, those
        // of the resolutions that start on "Never" too.
        let starting = Points::seeded(true, false, MaxResolution::P2160);
        assert_eq!(points_from_form(&|_| None), Ok(starting.clone()));
        assert_eq!(
            points_from_form(&|name| name.starts_with("points_").then(|| "  ".to_string())),
            Ok(starting)
        );
        let minus = one("points_sdr", Some(" -10000 "));
        assert_eq!(points_from_form(&minus).unwrap().sdr.points, -10_000);
    }

    #[test]
    fn the_form_refuses_a_fraction_a_word_and_a_number_out_of_range() {
        for field in &KIND_FIELDS {
            for typed in ["1.5", "many", "10001", "-10001", "99999999999999999999"] {
                assert_eq!(
                    refusal(
                        points_from_form(&one(field.points, Some(typed))),
                        &format!("points_{}", field.name)
                    ),
                    "Type a whole number from -10,000 to 10,000.",
                    "{typed}"
                );
            }
            assert_eq!(
                refusal(
                    points_from_form(&one(field.never, Some("perhaps"))),
                    &format!("never_{}", field.name)
                ),
                "This box takes on or off."
            );
        }
        let several = |name: &str| match name {
            "points_web" => Some("0.5".to_string()),
            "points_hlg" => Some("x".to_string()),
            "points_step" => Some("0".to_string()),
            _ => None,
        };
        let refused: Vec<_> = points_from_form(&several)
            .unwrap_err()
            .iter()
            .map(|e| e.field)
            .collect();
        assert_eq!(refused, ["points_web", "points_hlg", "points_step"]);
    }

    #[test]
    fn the_step_is_at_least_1() {
        for typed in ["0", "-5", "10001", "2.5", "x"] {
            assert_eq!(
                refusal(
                    points_from_form(&one("points_step", Some(typed))),
                    "points_step"
                ),
                "Type a whole number from 1 to 10,000.",
                "{typed}"
            );
        }
        for (typed, step) in [("1", 1), ("10000", 10_000), (" ", 20)] {
            let read = points_from_form(&one("points_step", Some(typed)));
            assert_eq!(read.unwrap().step, step, "{typed}");
        }
    }
}
