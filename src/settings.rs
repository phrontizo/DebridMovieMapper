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
    parse_cdn_first_read_bytes, parse_cdn_first_read_mb, parse_episode_file_names,
    parse_scan_interval, AcquisitionConfig, AudioReq, Config, EnvOnly, JellyfinConfig,
    MaxResolution, SubReq, UpgradeConfig, WatchlistConfig,
};
use crate::error::AppError;
use crate::provider::{choose_provider, ProviderKind};
use crate::store::Store;
use crate::vfs::EpisodeNames;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// The `ui_settings` key the record is kept under.
pub const SETTINGS_KEY: &str = "settings";

/// The environment variables whose values the record holds, in the order of the record's groups.
/// The environment is read for them only when the database has no record.
pub const MOVED: [&str; 30] = [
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
    "ALLOW_RESOLUTION_DOWNGRADE",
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
/// code), `SUBTITLE_LANGUAGE` (`none` or a language code), `PREFER_HEVC` and `PREFER_HDR`.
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

/// The upgrade engine and the two removal switches. `upgrade_interval_secs` 0 turns the engine
/// off, and `upgrade_budget_per_tick` `None` is no cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpgradeSettings {
    pub upgrade_interval_secs: u64,
    pub upgrade_budget_per_tick: Option<u32>,
    pub upgrade_idle_secs: u64,
    pub dedup_remove_duplicates: bool,
    pub allow_resolution_downgrade: bool,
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
/// (`connections::library_in` works it out by listing that account).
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

/// `DebridSettings::provider` of each provider.
const REALDEBRID: &str = "realdebrid";
const TORBOX: &str = "torbox";

fn provider_name(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::RealDebrid => REALDEBRID,
        ProviderKind::TorBox => TORBOX,
    }
}

fn provider_kind(name: &str) -> Option<ProviderKind> {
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

/// The text `MAX_RESOLUTION` takes for a ceiling.
fn resolution_text(resolution: MaxResolution) -> &'static str {
    match resolution {
        MaxResolution::P720 => "720p",
        MaxResolution::P1080 => "1080p",
        MaxResolution::P2160 => "2160p",
    }
}

/// The text `AUDIO_LANGUAGE` takes for a requirement. `AnyOf` is never parsed from the variable
/// (only resolved per title), so it cannot reach the record.
fn audio_text(audio: &AudioReq) -> String {
    match audio {
        AudioReq::Lang(code) => code.clone(),
        AudioReq::Original | AudioReq::AnyOf(_) => "original".to_string(),
    }
}

/// The text `SUBTITLE_LANGUAGE` takes for a requirement.
fn subtitle_text(subtitle: &SubReq) -> String {
    match subtitle {
        SubReq::Lang(code) => code.clone(),
        SubReq::None => "none".to_string(),
    }
}

/// The text `EPISODE_FILE_NAMES` takes for a naming.
pub(crate) fn episode_names_text(names: EpisodeNames) -> &'static str {
    match names {
        EpisodeNames::Canonical => "canonical",
        EpisodeNames::Original => "original",
    }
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
    fn connection(&self) -> Option<(ProviderKind, String)> {
        let kind = provider_kind(self.provider.as_deref()?)?;
        Some((kind, non_blank(self.token.as_deref())?))
    }
}

impl JellyfinSettings {
    /// The Jellyfin connection, when all three values are set.
    fn connection(&self) -> Option<JellyfinConfig> {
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
                max_resolution: resolution_text(prefs.max_resolution).to_string(),
                audio_language: audio_text(&prefs.audio),
                subtitle_language: subtitle_text(&prefs.subtitle),
                prefer_hevc: prefs.prefer_hevc,
                prefer_hdr: prefs.prefer_hdr,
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
                dedup_remove_duplicates: AcquisitionConfig::parse_bool(
                    lookup("DEDUP_REMOVE_DUPLICATES"),
                    "DEDUP_REMOVE_DUPLICATES",
                    DEDUP_REMOVE_DUPLICATES_DEFAULT,
                ),
                allow_resolution_downgrade: AcquisitionConfig::parse_bool(
                    lookup("ALLOW_RESOLUTION_DOWNGRADE"),
                    "ALLOW_RESOLUTION_DOWNGRADE",
                    false,
                ),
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
        }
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
        let mut acquisition = AcquisitionConfig::from_parts(
            text(&q.max_resolution),
            text(&q.audio_language),
            text(&q.subtitle_language),
            text(q.prefer_hevc),
            text(q.prefer_hdr),
            text(a.stall_timeout_secs),
            text(a.max_acquire_attempts),
        );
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
            allow_resolution_downgrade: u.allow_resolution_downgrade,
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
/// store's, or where decoding stopped), never what the record holds.
pub async fn load(store: &Store) -> Result<Option<Settings>, AppError> {
    let stored = store
        .try_ui_setting(SETTINGS_KEY)
        .await
        .map_err(|e| unreadable(&cause(&e)))?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    serde_json::from_str(&stored).map(Some).map_err(|e| {
        unreadable(&format!(
            "it does not decode as settings at line {}, column {}",
            e.line(),
            e.column()
        ))
    })
}

/// Store `s` as the record.
pub async fn save(store: &Store, s: &Settings) -> Result<(), AppError> {
    let encoded = serde_json::to_string(s)
        .map_err(|_| AppError::Task("the settings record does not encode".to_string()))?;
    store.set_ui_setting(SETTINGS_KEY, encoded).await
}

/// The stored record, or, when the database has none, the record the environment gives
/// ([`Settings::seed`]), stored. `main` calls it once the store is open. A record that cannot be
/// read stops the start, with nothing written over it, since seeding a new record would replace the
/// settings it holds. A seed the store cannot write stops it too, as an
/// `AppError::SettingsRecord` that says nothing was stored; an environment the seed refuses is
/// the seed's `AppError::Config`.
pub async fn load_or_seed(
    store: &Store,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, AppError> {
    if let Some(stored) = load(store).await? {
        return Ok(stored);
    }
    let seeded = Settings::seed(lookup)?;
    save(store, &seeded)
        .await
        .map_err(|e| unwritable(&cause(&e)))?;
    info!("The database had no settings; stored the settings the environment gives");
    Ok(seeded)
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
/// the stored provider. A variable that is unset or blank is never named. The parsers' warnings
/// are not logged here: the environment's values are not the ones the service uses.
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
        "JELLYFIN_URL" => s.jellyfin.url == e.jellyfin.url,
        "JELLYFIN_API_KEY" => s.jellyfin.api_key == e.jellyfin.api_key,
        "JELLYFIN_RCLONE_MOUNT_PATH" => {
            s.jellyfin.rclone_mount_path == e.jellyfin.rclone_mount_path
        }
        "MAX_RESOLUTION" => s.quality.max_resolution == e.quality.max_resolution,
        "AUDIO_LANGUAGE" => s.quality.audio_language == e.quality.audio_language,
        "SUBTITLE_LANGUAGE" => s.quality.subtitle_language == e.quality.subtitle_language,
        "PREFER_HEVC" => s.quality.prefer_hevc == e.quality.prefer_hevc,
        "PREFER_HDR" => s.quality.prefer_hdr == e.quality.prefer_hdr,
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
        "ALLOW_RESOLUTION_DOWNGRADE" => {
            s.upgrades.allow_resolution_downgrade == e.upgrades.allow_resolution_downgrade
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
        assert!(!u.allow_resolution_downgrade);
        let a = &s.advanced;
        assert_eq!(a.scan_interval_secs, 60);
        assert_eq!(a.watchlist_sync_interval_secs, 900);
        assert_eq!(a.episode_check_interval_secs, 3600);
        assert_eq!(a.jellyfin_sync_interval_secs, 300);
        assert_eq!(a.stall_timeout_secs, 1800);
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
        // A value the parser does not take falls back to the default, now on, with a warning.
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            let s = seeded(&[("DEDUP_REMOVE_DUPLICATES", "ture")]);
            assert!(s.upgrades.dedup_remove_duplicates);
        });
        assert!(
            logs.contains("Invalid DEDUP_REMOVE_DUPLICATES value 'ture', falling back to true"),
            "{logs}"
        );
    }

    /// Each removal switch seeds its own field, so a name swap can never turn on the deletion
    /// the admin meant to leave off.
    #[test]
    fn each_removal_switch_seeds_its_own_field() {
        let u = seeded(&[("ALLOW_RESOLUTION_DOWNGRADE", "true")]).upgrades;
        assert!(u.allow_resolution_downgrade && u.dedup_remove_duplicates);
        let u = seeded(&[("DEDUP_REMOVE_DUPLICATES", "false")]).upgrades;
        assert!(!u.allow_resolution_downgrade && !u.dedup_remove_duplicates);
        let u = seeded(&[
            ("DEDUP_REMOVE_DUPLICATES", "no"),
            ("ALLOW_RESOLUTION_DOWNGRADE", "yes"),
        ])
        .upgrades;
        assert!(u.allow_resolution_downgrade && !u.dedup_remove_duplicates);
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
        assert!(
            seed("ALLOW_RESOLUTION_DOWNGRADE", "on")
                .upgrades
                .allow_resolution_downgrade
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
        assert_eq!(
            seed("STALL_TIMEOUT_SECS", "0").advanced.stall_timeout_secs,
            60
        );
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
            Settings::default()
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
                    max_resolution: MaxResolution::P1080,
                    audio: AudioReq::Original,
                    subtitle: SubReq::None,
                    prefer_hevc: true,
                    prefer_hdr: false,
                },
                stall_timeout_secs: 1800,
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
            allow_resolution_downgrade: false,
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
            allow_resolution_downgrade,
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
            &got.allow_resolution_downgrade, allow_resolution_downgrade,
            "{label}: downgrade"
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
            ("STALL_TIMEOUT_SECS", "900"),
            ("MAX_ACQUIRE_ATTEMPTS", "3"),
            ("ACQUIRE_DEAD_TIMEOUT_SECS", "300"),
            (
                "SCRAPER_ADDON_URL",
                "https://addon.example/realdebrid=addon-token",
            ),
            ("SCRAPER_PROXY_URL", "http://user:pw@proxy.example:3128"),
            ("SCRAPER_MIN_INTERVAL_MS", "2500"),
            ("DEDUP_REMOVE_DUPLICATES", "false"),
            ("ALLOW_RESOLUTION_DOWNGRADE", "true"),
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
                max_resolution: MaxResolution::P2160,
                audio: AudioReq::Lang("eng".into()),
                subtitle: SubReq::Lang("en".into()),
                prefer_hevc: false,
                prefer_hdr: true,
            },
            stall_timeout_secs: 900,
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
        want2.allow_resolution_downgrade = true;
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
            ("ALLOW_RESOLUTION_DOWNGRADE", "maybe"),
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
        want3.acquisition.prefs.prefer_hdr = true;
        want3.acquisition.stall_timeout_secs = 60;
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
        want4.acquisition.prefs.max_resolution = MaxResolution::P2160;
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
        s.quality.max_resolution = "banana".into();
        s.upgrades.upgrade_interval_secs = 60;
        s.upgrades.upgrade_budget_per_tick = Some(0);
        s.debrid.provider = Some("another".into());
        s.debrid.token = Some("tok".into());
        s.tmdb.api_key = Some("  ".into());
        let c = s.to_config(&env_only(&[]));
        assert_eq!(c.scan_interval_secs, 10);
        assert_eq!(c.cdn_first_read_bytes, 16 * 1024 * 1024);
        assert_eq!(c.acquisition.prefs.max_resolution, MaxResolution::P1080);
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
    fn moved_names_thirty_settings_and_none_that_stay_in_the_environment() {
        let mut names = MOVED.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 30, "no name twice");
        for stays in [
            "DB_PATH",
            "PORT",
            "RUST_LOG",
            "UI_ALLOWED_HOSTS",
            "RESET_PASSWORD_USER",
            "RESET_PASSWORD",
        ] {
            assert!(!MOVED.contains(&stays), "{stays}");
        }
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
    const VALUES: [(&str, &str, &str); 30] = [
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
        ("ALLOW_RESOLUTION_DOWNGRADE", "true", "false"),
        ("SCAN_INTERVAL_SECS", "120", "180"),
        ("WATCHLIST_SYNC_INTERVAL_SECS", "600", "1200"),
        ("EPISODE_CHECK_INTERVAL_SECS", "7200", "600"),
        ("JELLYFIN_SYNC_INTERVAL_SECS", "120", "600"),
        ("STALL_TIMEOUT_SECS", "900", "600"),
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
            let stored = seeded(&[(name, value)]);
            assert!(
                env_differing(&stored, &env(&[(name, value)])).is_empty(),
                "{name} set to the stored value"
            );
            let differing = env_differing(&stored, &env(&[(name, other)]));
            assert_eq!(differing, vec![name], "{name} set to another value");
            assert!(!differing.join(" ").contains("SECRET"));
            assert!(
                env_differing(&stored, &|_| None).is_empty(),
                "{name} unset is never named"
            );
        }

        // A value the parser reads as the stored one is the same value.
        let stored = seeded(&[
            ("MAX_RESOLUTION", "4k"),
            ("SCAN_INTERVAL_SECS", "1"),
            ("RD_API_TOKEN", " rd-tok "),
            ("UPGRADE_INTERVAL_SECS", "off"),
        ]);
        let same = env(&[
            ("MAX_RESOLUTION", "2160p"),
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
        for record in [debrid(Some("torbox")), debrid(None)] {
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
        for record in [debrid(Some("torbox")), debrid(None)] {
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
        for record in [debrid(Some("torbox")), debrid(None)] {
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
}
