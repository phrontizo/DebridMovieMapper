use crate::error::AppError;
use crate::vfs::{UpdateType, VfsChange};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{debug, info, warn};

// Total number of send attempts (the loop is `0..MAX_SEND_ATTEMPTS`), NOT 1 + N retries — i.e. 10
// sends, matching the "attempt N/10" log text.
const MAX_SEND_ATTEMPTS: u32 = 10;
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Max number of changed paths rendered into the notify log line. On a first-run / large-delta scan
/// the change set can be thousands of entries; the full count is always logged, but only a sample of
/// the paths (the rest collapse to "… and N more") to keep the line from bloating the log.
const LOG_SAMPLE_MAX: usize = 20;
/// Delay before sending notification to let rclone's directory cache expire.
/// Must be longer than rclone's --dir-cache-time (default 10s in compose.yml).
const NOTIFICATION_DELAY: Duration = Duration::from_secs(15);

/// What to do with a Jellyfin notification response, by HTTP status.
#[derive(Debug, PartialEq, Eq)]
enum NotifyOutcome {
    /// 2xx — notification accepted; stop.
    Done,
    /// Transient server error (502/503/504) or 429 rate-limit — retry.
    Retry,
    /// Any other status (4xx, 500, …) — a retry won't help; stop.
    GiveUp,
}

/// Classify a Jellyfin notification response status. Note 500 is NOT retried (it usually
/// signals a genuine error), whereas 502/503/504 are transient and worth retrying. 429
/// (Too Many Requests) is the canonical "back off and retry" signal, so it is retried too —
/// giving up on it would silently drop a library-update notification a short delay would deliver.
fn classify_status(status: reqwest::StatusCode) -> NotifyOutcome {
    if status.is_success() {
        NotifyOutcome::Done
    } else if matches!(
        status,
        reqwest::StatusCode::TOO_MANY_REQUESTS
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    ) {
        NotifyOutcome::Retry
    } else {
        NotifyOutcome::GiveUp
    }
}

/// Render a bounded sample of changed paths for the notify log line: up to `max` paths joined with
/// ", ", plus a "… and N more" tail when the change set is larger. Keeps a large first-run delta
/// from producing a multi-KB log line (the full count is logged separately).
fn sample_change_paths(changes: &[VfsChange], max: usize) -> String {
    let shown = changes
        .iter()
        .take(max)
        .map(|c| c.path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if changes.len() > max {
        format!("{} … and {} more", shown, changes.len() - max)
    } else {
        shown
    }
}

/// `e` and every error in its `source()` chain, joined with ": ". A reqwest error's Display names
/// only its kind and URL ("error sending request for url (…)"), never the cause, so a mistyped
/// host (DNS), a refused port and a TLS certificate error would all read the same. This is safe to
/// log: the URL is the non-secret Jellyfin base, and the API key is sent only in the Authorization
/// header, which no error carries.
fn error_chain(e: &dyn std::error::Error) -> String {
    std::iter::successors(Some(e), |e| e.source())
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join(": ")
}

pub struct JellyfinClient {
    url: String,
    /// Pre-built `Authorization: MediaBrowser Token="<key>"` value, marked sensitive so the key is
    /// never printed in debug output. Jellyfin 12 disables the legacy `X-Emby-Token` header (and
    /// the `api_key` query parameter) by default; this scheme also works on Jellyfin 10.x.
    auth_header: HeaderValue,
    mount_path: String,
    http: reqwest::Client,
}

impl JellyfinClient {
    pub fn new(url: String, api_key: String, mount_path: String) -> Result<Self, String> {
        let url = url.trim_end_matches('/').to_string();
        // Validate the URL parses and carries an http(s) scheme NOW, at construction. A typo (missing
        // scheme like `jellyfin:8096`, or `htp://…`) otherwise builds a client that logs "enabled" at
        // startup but then fails EVERY `notify_changes` — 15s of dead sleep + a confusing per-scan
        // "Failed to notify Jellyfin" warning — for the deployment's life. Fail loudly at startup
        // instead (from_values logs a clear "Failed to create Jellyfin client"), like the API-key
        // check. Neither error names the address or its scheme: an address can hold a user name and
        // a password, and a schemeless one parses with the user name as its scheme. The parser's
        // own reason ("invalid port number") quotes nothing of it.
        let parsed = reqwest::Url::parse(&url)
            .map_err(|e| format!("the Jellyfin address is not a valid URL ({e})"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("the Jellyfin address must start with http:// or https://".to_string());
        }
        // The key is sent as the quoted `Token` parameter of `Authorization: MediaBrowser …`, so a
        // character that would end or split that parameter is refused (Jellyfin keys are hex).
        if api_key.contains(['"', '\\', ',']) {
            return Err(
                "Jellyfin API key must not contain a double quote, backslash or comma".to_string(),
            );
        }
        let mut auth_header = HeaderValue::from_str(&format!("MediaBrowser Token=\"{api_key}\""))
            .map_err(|e| {
            format!(
                "Jellyfin API key contains invalid HTTP header characters: {}",
                e
            )
        })?;
        auth_header.set_sensitive(true);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("Failed to build Jellyfin HTTP client: {}", e))?;
        Ok(Self {
            url,
            auth_header,
            mount_path: mount_path.trim_end_matches('/').to_string(),
            http,
        })
    }

    fn build_request_body(&self, changes: &[VfsChange]) -> serde_json::Value {
        let updates: Vec<serde_json::Value> = changes
            .iter()
            .map(|change| {
                let full_path = format!("{}/{}", self.mount_path, change.path);
                let update_type = match change.update_type {
                    UpdateType::Created => "Created",
                    UpdateType::Modified => "Modified",
                    UpdateType::Deleted => "Deleted",
                };
                serde_json::json!({
                    "Path": full_path,
                    "UpdateType": update_type
                })
            })
            .collect();

        serde_json::json!({ "Updates": updates })
    }

    pub async fn notify_changes(&self, changes: &[VfsChange]) {
        if changes.is_empty() {
            return;
        }

        let body = self.build_request_body(changes);
        let url = format!("{}/Library/Media/Updated", self.url);

        info!(
            "Notifying Jellyfin of {} change(s) in {}s: {}",
            changes.len(),
            NOTIFICATION_DELAY.as_secs(),
            sample_change_paths(changes, LOG_SAMPLE_MAX)
        );

        // Wait for rclone's directory cache to expire so Jellyfin sees fresh data
        // when it checks the filesystem after receiving our notification.
        tokio::time::sleep(NOTIFICATION_DELAY).await;

        // Why the last retried attempt failed, for the give-up line.
        let mut last_failure = String::new();
        for attempt in 0..MAX_SEND_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(RETRY_DELAY).await;
            }

            let result = self
                .http
                .post(&url)
                .header(reqwest::header::AUTHORIZATION, self.auth_header.clone())
                .json(&body)
                .send()
                .await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    match classify_status(status) {
                        NotifyOutcome::Done => {
                            info!("Jellyfin notified successfully");
                            return;
                        }
                        NotifyOutcome::Retry => {
                            tracing::warn!(
                                "Jellyfin returned {} (transient), attempt {}/{}",
                                status,
                                attempt + 1,
                                MAX_SEND_ATTEMPTS
                            );
                            last_failure = format!("Jellyfin returned {status}");
                            continue;
                        }
                        NotifyOutcome::GiveUp => {
                            let body = response.text().await.unwrap_or_default();
                            tracing::warn!(
                                "Jellyfin notification returned status {}: {:.200}",
                                status,
                                body
                            );
                            return;
                        }
                    }
                }
                Err(e) if e.is_connect() || e.is_timeout() || e.is_request() => {
                    // Connect failures (not started yet), timeouts (slow/overloaded Jellyfin) and a
                    // connection that drops after the request was sent (Jellyfin restarting
                    // mid-request: a reset, or closed before any response) are all transient, so
                    // retry; a repeated POST /Library/Media/Updated is harmless. Any other error
                    // (e.g. building the request) gives up. In reqwest 0.12 every error from
                    // sending the request, connect failures and the client timeout included, is a
                    // request error, so `is_request()` alone matches all three. The explicit checks
                    // choose the log label, and keep connect and timeout errors retried should a
                    // later reqwest classify them differently
                    // (`reqwest_connect_and_timeout_errors_are_request_errors` pins today's).
                    // The log names the cause chain, which tells a DNS failure, a refused port and
                    // a TLS error apart.
                    last_failure = error_chain(&e);
                    tracing::warn!(
                        "Transient Jellyfin error ({}: {}), attempt {}/{}",
                        if e.is_timeout() {
                            "timeout"
                        } else if e.is_connect() {
                            "cannot connect"
                        } else {
                            "request failed"
                        },
                        last_failure,
                        attempt + 1,
                        MAX_SEND_ATTEMPTS
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!("Failed to notify Jellyfin: {}", error_chain(&e));
                    return;
                }
            }
        }

        tracing::warn!(
            "Jellyfin notification failed after {} attempts (last: {})",
            MAX_SEND_ATTEMPTS,
            last_failure
        );
    }

    /// The client for the Jellyfin connection the configuration holds (`Config::jellyfin`), or
    /// `None` when `new` refuses its values, which is logged as `from_values` logs it.
    pub fn from_config(config: &crate::config::JellyfinConfig) -> Option<Self> {
        Self::from_values(
            Some(config.url.clone()),
            Some(config.api_key.clone()),
            Some(config.mount_path.clone()),
        )
    }

    /// A client from the three values (`None` = not set): `None` when any is unset or blank, and
    /// `None` with a warning when `new` refuses them.
    fn from_values(
        url: Option<String>,
        api_key: Option<String>,
        mount_path: Option<String>,
    ) -> Option<Self> {
        // Trim and treat blank-as-unset for every value, matching `Config`'s env handling — a
        // whitespace-only value (e.g. from quoted compose YAML) must not build a client that POSTs
        // to a malformed URL at runtime.
        let url = url?.trim().to_string();
        let api_key = api_key?.trim().to_string();
        let mount_path = mount_path?.trim().to_string();

        if url.is_empty() || api_key.is_empty() || mount_path.is_empty() {
            return None;
        }

        match Self::new(url, api_key, mount_path) {
            Ok(client) => Some(client),
            Err(e) => {
                tracing::warn!("Failed to create Jellyfin client: {}", e);
                None
            }
        }
    }

    /// Where this client sends its requests: the server's address. A test reads it before it
    /// sends anything.
    #[cfg(test)]
    pub(crate) fn address(&self) -> &str {
        &self.url
    }
}

/// The first Jellyfin version with the route the two writes use, `POST /UserItems/{itemId}/UserData`
/// (it is in `release-10.9.z` and not in `release-10.8.z`).
pub const WRITES_FROM: (u32, u32) = (10, 9);

/// What `GET /System/Info` says of a server: its id and its version as `(major, minor)`, `None`
/// when the answer's `Version` cannot be read so. The id names a household's server, so `Debug`
/// says only whether it is set.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub id: String,
    pub version: Option<(u32, u32)>,
}

impl ServerInfo {
    /// Whether the server can take the two writes: a version older than [`WRITES_FROM`] cannot,
    /// and one that could not be read refuses nothing.
    pub fn takes_writes(&self) -> bool {
        self.version.is_none_or(|v| v >= WRITES_FROM)
    }
}

impl std::fmt::Debug for ServerInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerInfo")
            .field("id", &"<redacted>")
            .field("version", &self.version)
            .finish()
    }
}

/// A Jellyfin account, as `GET /Users` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinUser {
    pub id: String,
    pub name: String,
}

/// The kinds of item whose watch state the service reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JellyfinKind {
    Movie,
    Episode,
}

/// A movie or an episode on the Jellyfin server, with one user's watch state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JellyfinItem {
    /// Jellyfin's item id.
    pub id: String,
    pub kind: JellyfinKind,
    /// The file's path as Jellyfin sees it.
    pub path: Option<String>,
    /// A movie's own TMDB id; for an episode, its series' TMDB id.
    pub tmdb_id: Option<u64>,
    /// An episode's season number (`ParentIndexNumber`). None for a movie.
    pub season: Option<u32>,
    /// An episode's number in its season (`IndexNumber`). None for a movie.
    pub episode: Option<u32>,
    pub played: bool,
    /// The resume position in whole seconds (`PlaybackPositionTicks` / 10,000,000).
    pub position_secs: u64,
    /// `LastPlayedDate` as unix seconds.
    pub last_played_at: Option<u64>,
}

/// How many times a read or a sign-in is retried after a transport failure, a 429 or a 5xx, so it
/// is sent at most four times.
const READ_RETRIES: u32 = 3;
/// The pause before each of those retries.
const READ_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Items asked for per page of an `/Items` listing.
const PAGE_LIMIT: usize = 1000;
/// Jellyfin counts a playback position in ticks of 100 ns.
const TICKS_PER_SEC: i64 = 10_000_000;
/// The `Authorization` value a sign-in sends. Jellyfin opens a session for the user it signs in,
/// and it needs a client, a device, a device id and a version for that. The API key is not sent,
/// since a sign-in does not need it.
const SIGN_IN_AUTHORIZATION: &str = concat!(
    "MediaBrowser Client=\"DebridMovieMapper\", Device=\"DebridMovieMapper\", ",
    "DeviceId=\"debridmoviemapper\", Version=\"",
    env!("CARGO_PKG_VERSION"),
    "\""
);

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WireUser {
    id: String,
    name: String,
}

/// One page of an `/Items` listing.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WirePage<T> {
    items: Vec<T>,
    total_record_count: usize,
}

#[derive(Deserialize)]
struct WireProviderIds {
    #[serde(rename = "Tmdb")]
    tmdb: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WireItem {
    id: String,
    #[serde(rename = "Type")]
    kind: String,
    path: Option<String>,
    provider_ids: Option<WireProviderIds>,
    series_id: Option<String>,
    parent_index_number: Option<i64>,
    index_number: Option<i64>,
    user_data: Option<WireUserData>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct WireUserData {
    #[serde(default)]
    played: bool,
    #[serde(default)]
    playback_position_ticks: i64,
    last_played_date: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WireSeries {
    id: String,
    provider_ids: Option<WireProviderIds>,
}

/// An entry of an `/Items` listing, which [`JellyfinClient::listing`] checks by its id.
trait Listed: DeserializeOwned {
    fn id(&self) -> &str;
}

impl Listed for WireItem {
    fn id(&self) -> &str {
        &self.id
    }
}

impl Listed for WireSeries {
    fn id(&self) -> &str {
        &self.id
    }
}

/// The answer to `POST /Users/AuthenticateByName`, of which only the user's id is read. The
/// access token beside it is never parsed, so no error message can quote it.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WireSignIn {
    user: WireSignedInUser,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WireSignedInUser {
    id: String,
}

/// A TMDB id from an item's provider ids, which Jellyfin sends as a string.
fn tmdb_id_of(ids: Option<&WireProviderIds>) -> Option<u64> {
    ids?.tmdb
        .as_deref()?
        .trim()
        .parse()
        .ok()
        .filter(|&id| id > 0)
}

/// Each series' TMDB id, by series id. A series without one is left out.
fn series_tmdb_ids(series: Vec<WireSeries>) -> HashMap<String, u64> {
    series
        .into_iter()
        .filter_map(|s| Some((s.id, tmdb_id_of(s.provider_ids.as_ref())?)))
        .collect()
}

/// A `LastPlayedDate` (RFC 3339; Jellyfin sends UTC with up to 7 fractional digits) as unix
/// seconds, without the fraction. None for text that is no date, and for a date before 1970,
/// which includes Jellyfin's empty date (.NET's `DateTime.MinValue`).
fn unix_secs(date: &str) -> Option<u64> {
    let time = chrono::DateTime::parse_from_rfc3339(date).ok()?;
    u64::try_from(time.timestamp()).ok()
}

/// Unix seconds `at` as the `LastPlayedDate` a write sends: UTC to the second, with a `Z`, which
/// Jellyfin reads as UTC. A time out of range is an error of the write `what`, with no request.
fn utc_date(what: &str, at: u64) -> Result<String, AppError> {
    let date = i64::try_from(at)
        .ok()
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
        .ok_or_else(|| AppError::Upstream(format!("Jellyfin {what}: the date is out of range")))?;
    Ok(date.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// Whether two item or user ids name the same thing. Jellyfin writes an id as 32 hex digits, and a
/// GUID from elsewhere can carry dashes or capitals. Sign-in uses it to check a user id too.
pub(crate) fn same_id(a: &str, b: &str) -> bool {
    fn digits(id: &str) -> impl Iterator<Item = char> + '_ {
        id.chars()
            .filter(|c| *c != '-')
            .map(|c| c.to_ascii_lowercase())
    }
    digits(a).eq(digits(b))
}

/// What kind of item `wire` is, or None for anything other than a movie or an episode.
fn kind_of(wire: &WireItem) -> Option<JellyfinKind> {
    match wire.kind.as_str() {
        "Movie" => Some(JellyfinKind::Movie),
        "Episode" => Some(JellyfinKind::Episode),
        _ => None,
    }
}

/// The item `wire` describes, or None for anything other than a movie or an episode.
/// `series_tmdb` maps a series id to that series' TMDB id.
fn item_from_wire(wire: WireItem, series_tmdb: &HashMap<String, u64>) -> Option<JellyfinItem> {
    let kind = kind_of(&wire)?;
    let number = |n: Option<i64>| n.and_then(|n| u32::try_from(n).ok());
    let (tmdb_id, season, episode) = match kind {
        JellyfinKind::Movie => (tmdb_id_of(wire.provider_ids.as_ref()), None, None),
        // An episode's own Tmdb provider id names the episode in TMDB, not the show.
        JellyfinKind::Episode => (
            wire.series_id
                .as_ref()
                .and_then(|id| series_tmdb.get(id).copied()),
            number(wire.parent_index_number),
            number(wire.index_number),
        ),
    };
    let user_data = wire.user_data.unwrap_or_default();
    let last_played_at = user_data.last_played_date.as_deref().and_then(|date| {
        let secs = unix_secs(date);
        if secs.is_none() {
            debug!(
                "Jellyfin item {} has a LastPlayedDate that is not a time after 1970: {date:?}",
                wire.id
            );
        }
        secs
    });
    Some(JellyfinItem {
        id: wire.id,
        kind,
        path: wire.path,
        tmdb_id,
        season,
        episode,
        played: user_data.played,
        position_secs: u64::try_from(user_data.playback_position_ticks / TICKS_PER_SEC)
            .unwrap_or(0),
        last_played_at,
    })
}

/// Whether a retry can help with an answer of `status`: a 429 or any 5xx.
fn retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Why one send of a read or a sign-in failed in a way a retry can help.
enum Transient {
    Status(StatusCode),
    Transport(reqwest::Error),
}

impl JellyfinClient {
    /// `JELLYFIN_RCLONE_MOUNT_PATH`, without a trailing slash: where Jellyfin sees this service's
    /// library.
    pub fn mount_path(&self) -> &str {
        &self.mount_path
    }

    /// Send the request `build` makes and read the whole answer. A transport failure (one while
    /// the body is read included), a 429 and a 5xx are retried `max_retries` times
    /// ([`READ_RETRIES`] for a read or a sign-in), [`READ_RETRY_DELAY`] apart; once they are
    /// used up, a status is an `AppError::UpstreamStatus`. Any other answer is returned with its
    /// status for the caller to judge. `what` names the request in logs and errors, and nothing
    /// else about the request is logged, so a sign-in's password never is. Errors carry no URL.
    async fn exchange(
        &self,
        what: &str,
        max_retries: u32,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<(StatusCode, bytes::Bytes), AppError> {
        let mut retries = 0;
        loop {
            let failure = match build().send().await {
                Ok(resp) if retryable(resp.status()) => Transient::Status(resp.status()),
                Ok(resp) => {
                    let status = resp.status();
                    match resp.bytes().await {
                        Ok(body) => return Ok((status, body)),
                        Err(e) => Transient::Transport(e.without_url()),
                    }
                }
                // A request that cannot be built will not build on a retry either.
                Err(e) if e.is_builder() => return Err(AppError::Http(e.without_url())),
                Err(e) => Transient::Transport(e.without_url()),
            };
            if retries == max_retries {
                return Err(match failure {
                    Transient::Status(status) => AppError::UpstreamStatus {
                        what: format!("Jellyfin {what}"),
                        status,
                    },
                    Transient::Transport(e) => AppError::Http(e),
                });
            }
            retries += 1;
            let why = match &failure {
                Transient::Status(status) => format!("status {status}"),
                Transient::Transport(e) => error_chain(e),
            };
            warn!(
                "Jellyfin {what} failed ({why}); retry {retries}/{max_retries} in {}s",
                READ_RETRY_DELAY.as_secs()
            );
            tokio::time::sleep(READ_RETRY_DELAY).await;
        }
    }

    /// GET `path` with `query` and the API key, and parse a 2xx answer as `T`. Another status is
    /// an `AppError::UpstreamStatus`.
    async fn get_json<T: DeserializeOwned>(
        &self,
        what: &str,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, AppError> {
        self.get_json_retrying(what, path, query, READ_RETRIES)
            .await
    }

    /// [`Self::get_json`] with `max_retries` retries of a transient failure ([`Self::exchange`]).
    async fn get_json_retrying<T: DeserializeOwned>(
        &self,
        what: &str,
        path: &str,
        query: &[(&str, &str)],
        max_retries: u32,
    ) -> Result<T, AppError> {
        let url = format!("{}{path}", self.url);
        let (status, body) = self
            .exchange(what, max_retries, || {
                self.http
                    .get(&url)
                    .header(AUTHORIZATION, self.auth_header.clone())
                    .query(query)
            })
            .await?;
        if !status.is_success() {
            return Err(AppError::UpstreamStatus {
                what: format!("Jellyfin {what}"),
                status,
            });
        }
        serde_json::from_slice(&body)
            .map_err(|e| AppError::Upstream(format!("Jellyfin {what}: unreadable answer ({e})")))
    }

    /// Every item of the `/Items` listing `query` selects, [`PAGE_LIMIT`] at a time, until the
    /// items read reach the first page's `TotalRecordCount`. A page that fails fails the whole
    /// listing. So does a listing that can't be whole: a page that comes back empty before the
    /// total is reached, a page whose total differs from the first page's, or an item that comes
    /// back twice. A library that changes during the read (a rescan this service asked for, say)
    /// moves items under the offsets, which drops or repeats one.
    async fn listing<T: Listed>(
        &self,
        what: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>, AppError> {
        let limit = PAGE_LIMIT.to_string();
        let mut items: Vec<T> = Vec::new();
        let mut ids = HashSet::new();
        let mut first_total = None;
        loop {
            let start = items.len().to_string();
            let mut page_query = query.to_vec();
            page_query.extend([("startIndex", start.as_str()), ("limit", limit.as_str())]);
            let page: WirePage<T> = self
                .get_json(&format!("{what} from {start}"), "/Items", &page_query)
                .await?;
            let total = *first_total.get_or_insert(page.total_record_count);
            if page.total_record_count != total {
                return Err(AppError::Upstream(format!(
                    "Jellyfin {what}: the item count changed from {total} to {} during the read",
                    page.total_record_count
                )));
            }
            if page.items.is_empty() && items.len() < total {
                return Err(AppError::Upstream(format!(
                    "Jellyfin {what} ended at {} of {total} items",
                    items.len()
                )));
            }
            for item in page.items {
                if !ids.insert(item.id().to_string()) {
                    return Err(AppError::Upstream(format!(
                        "Jellyfin {what}: item {} came back twice",
                        item.id()
                    )));
                }
                items.push(item);
            }
            if items.len() >= total {
                return Ok(items);
            }
        }
    }

    /// The TMDB id of every series on the server, by series id. The listing names no user, so it
    /// covers every series a user's items can belong to.
    async fn all_series_tmdb_ids(&self) -> Result<HashMap<String, u64>, AppError> {
        let series: Vec<WireSeries> = self
            .listing(
                "series listing",
                &[
                    ("recursive", "true"),
                    ("includeItemTypes", "Series"),
                    ("fields", "ProviderIds"),
                    ("enableImages", "false"),
                ],
            )
            .await?;
        Ok(series_tmdb_ids(series))
    }

    /// The server's own id: the `Id` that `GET /System/Info` answers with the API key, as text,
    /// exactly as Jellyfin sends it. The settings record keeps it to tell a new address or key for
    /// the same server from another server (rule 16 of the settings design). It names a
    /// household's server, so it is never logged, put in an error or shown. The request is sent
    /// once, with no retry: the scan tick that reads it tries again at its next run.
    pub async fn server_id(&self) -> Result<String, AppError> {
        Ok(self.server_info().await?.id)
    }

    /// The server's id, as [`Self::server_id`] reads it, and its version, both from one
    /// `GET /System/Info` sent once: the version is `major.minor` of the answer's `Version`, or
    /// `None` when that cannot be read so. A move to another server checks it, since the two
    /// writes need [`WRITES_FROM`] or later.
    pub async fn server_info(&self) -> Result<ServerInfo, AppError> {
        // Decoded as a `Value`, so no decode error can quote a field of the answer.
        let info: serde_json::Value = self
            .get_json_retrying("server information", "/System/Info", &[], 0)
            .await?;
        let id = crate::provider::id_text(&info["Id"]).ok_or_else(|| {
            AppError::Upstream("Jellyfin server information: the answer holds no id".to_string())
        })?;
        let version = info["Version"].as_str().and_then(|v| {
            let mut parts = v.trim().split('.');
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        });
        Ok(ServerInfo { id, version })
    }

    /// Every account on the Jellyfin server.
    pub async fn users(&self) -> Result<Vec<JellyfinUser>, AppError> {
        let users: Vec<WireUser> = self.get_json("user list", "/Users", &[]).await?;
        Ok(users
            .into_iter()
            .map(|u| JellyfinUser {
                id: u.id,
                name: u.name,
            })
            .collect())
    }

    /// Check a Jellyfin user name and password. `Ok(Some(user id))` when they are right,
    /// `Ok(None)` when Jellyfin refuses them (401, or 403 for a disabled or locked account), and
    /// `Err` when Jellyfin cannot be reached or gives any other answer.
    pub async fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Option<String>, AppError> {
        let url = format!("{}/Users/AuthenticateByName", self.url);
        let credentials = serde_json::json!({ "Username": username, "Pw": password });
        let (status, body) = self
            .exchange("sign-in", READ_RETRIES, || {
                self.http
                    .post(&url)
                    .header(
                        AUTHORIZATION,
                        HeaderValue::from_static(SIGN_IN_AUTHORIZATION),
                    )
                    .json(&credentials)
            })
            .await?;
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Ok(None),
            status if status.is_success() => {
                let signed_in: WireSignIn = serde_json::from_slice(&body).map_err(|e| {
                    AppError::Upstream(format!("Jellyfin sign-in: unreadable answer ({e})"))
                })?;
                Ok(Some(signed_in.user.id))
            }
            status => Err(AppError::UpstreamStatus {
                what: "Jellyfin sign-in".to_string(),
                status,
            }),
        }
    }

    /// Every movie and episode the server holds, with `user_id`'s watch state. A failure on any
    /// page of the item listing or the series listing fails the whole read.
    pub async fn user_items(&self, user_id: &str) -> Result<Vec<JellyfinItem>, AppError> {
        let items: Vec<WireItem> = self
            .listing(
                "item listing",
                &[
                    ("userId", user_id),
                    ("recursive", "true"),
                    ("includeItemTypes", "Movie,Episode"),
                    ("fields", "ProviderIds,Path"),
                    ("enableUserData", "true"),
                    ("enableImages", "false"),
                ],
            )
            .await?;
        let series = self.all_series_tmdb_ids().await?;
        Ok(items
            .into_iter()
            .filter_map(|item| item_from_wire(item, &series))
            .collect())
    }

    /// One movie or episode with `user_id`'s watch state, or `Ok(None)` when Jellyfin holds no
    /// movie or episode with that id.
    pub async fn user_item(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<JellyfinItem>, AppError> {
        let page: WirePage<WireItem> = self
            .get_json(
                "item lookup",
                "/Items",
                &[
                    ("userId", user_id),
                    ("ids", item_id),
                    ("fields", "ProviderIds,Path"),
                    ("enableUserData", "true"),
                    ("enableImages", "false"),
                ],
            )
            .await?;
        let Some(item) = page.items.into_iter().find(|i| same_id(&i.id, item_id)) else {
            return Ok(None);
        };
        let mut series = HashMap::new();
        if let (Some(JellyfinKind::Episode), Some(series_id)) =
            (kind_of(&item), item.series_id.as_deref())
        {
            let page: WirePage<WireSeries> = self
                .get_json(
                    "series lookup",
                    "/Items",
                    &[
                        ("ids", series_id),
                        ("fields", "ProviderIds"),
                        ("enableImages", "false"),
                    ],
                )
                .await?;
            series = series_tmdb_ids(page.items);
        }
        Ok(item_from_wire(item, &series))
    }

    /// Mark the item `item_id` played for the user `user_id`, last played at `played_at` (unix
    /// seconds), or with no date: `POST /UserItems/{itemId}/UserData?userId=…` with `Played` and,
    /// when given, `LastPlayedDate` in UTC to the second. Jellyfin 10.11 changes those fields
    /// alone, so a mark with no date leaves the item undated, and the play count and the resume
    /// position are as they were. [`Self::write_user_data`] sends it.
    pub async fn mark_played(
        &self,
        user_id: &str,
        item_id: &str,
        played_at: Option<u64>,
    ) -> Result<(), AppError> {
        let mut fields = serde_json::json!({ "Played": true });
        if let Some(at) = played_at {
            fields["LastPlayedDate"] = serde_json::json!(utc_date("played mark", at)?);
        }
        self.write_user_data("played mark", user_id, item_id, fields)
            .await
    }

    /// Set the position the user `user_id` resumes the item `item_id` from, in whole seconds (0
    /// for none), reached at `played_at` (unix seconds) when given: `PlaybackPositionTicks` and,
    /// with a time, `LastPlayedDate` in UTC to the second, to the route [`Self::mark_played`] uses.
    /// Jellyfin orders a user's "Continue Watching" by that date.
    pub async fn set_resume(
        &self,
        user_id: &str,
        item_id: &str,
        position_secs: u64,
        played_at: Option<u64>,
    ) -> Result<(), AppError> {
        let ticks = i64::try_from(position_secs)
            .ok()
            .and_then(|secs| secs.checked_mul(TICKS_PER_SEC))
            .ok_or_else(|| {
                AppError::Upstream("Jellyfin resume position: the position is out of range".into())
            })?;
        let mut fields = serde_json::json!({ "PlaybackPositionTicks": ticks });
        if let Some(at) = played_at {
            fields["LastPlayedDate"] = serde_json::json!(utc_date("resume position", at)?);
        }
        self.write_user_data("resume position", user_id, item_id, fields)
            .await
    }

    /// Clear the played mark the user `user_id` has of the item `item_id`, with its resume
    /// position and its date of last play: `DELETE /UserPlayedItems/{itemId}?userId=…` with the API
    /// key and no body, the route Jellyfin 10.9 and later mark an item unplayed by. A correction
    /// alone sends it, for the item whose play moved to another title (rule 27 of the re-match
    /// design). Each id must be a Jellyfin id, as for [`Self::write_user_data`], and any other is
    /// refused with no request. It is sent once, with no retry. A status that fails it is an
    /// `AppError::UpstreamStatus`; no error carries the URL, and nothing is logged.
    pub async fn clear_played(&self, user_id: &str, item_id: &str) -> Result<(), AppError> {
        self.write_to_item(
            "unplayed mark",
            reqwest::Method::DELETE,
            "/UserPlayedItems/{item}",
            user_id,
            item_id,
            None,
        )
        .await
    }

    /// The two writes' request: `fields` as JSON to `POST /UserItems/{item_id}/UserData` with
    /// `userId` and the API key (Jellyfin 10.11's `ItemsController.UpdateItemUserData`, which an
    /// API key may send for any user, and which sets only the fields sent), sent as
    /// [`Self::write_to_item`] sends it: the next sync tries it again.
    async fn write_user_data(
        &self,
        what: &str,
        user_id: &str,
        item_id: &str,
        fields: serde_json::Value,
    ) -> Result<(), AppError> {
        self.write_to_item(
            what,
            reqwest::Method::POST,
            "/UserItems/{item}/UserData",
            user_id,
            item_id,
            Some(&fields),
        )
        .await
    }

    /// A write to the user `user_id`'s data of the item `item_id`: `method` to `route`, whose
    /// `{item}` is the item's id, with `userId` and the API key, and `fields` as JSON when given.
    /// Each id must be a Jellyfin id, since it goes into the path and the query, and any other is
    /// refused with no request. It is sent once, with no retry. A status that fails it is an
    /// `AppError::UpstreamStatus`; no error carries the URL, and nothing is logged.
    async fn write_to_item(
        &self,
        what: &str,
        method: reqwest::Method,
        route: &str,
        user_id: &str,
        item_id: &str,
        fields: Option<&serde_json::Value>,
    ) -> Result<(), AppError> {
        use crate::jellyfin_sync::is_jellyfin_id;
        if !is_jellyfin_id(user_id) || !is_jellyfin_id(item_id) {
            return Err(AppError::Upstream(format!(
                "Jellyfin {what}: a user or item id that is not a Jellyfin id, so nothing was sent"
            )));
        }
        let url = format!("{}{}", self.url, route.replace("{item}", item_id));
        let (status, _) = self
            .exchange(what, 0, || {
                let request = self
                    .http
                    .request(method.clone(), &url)
                    .header(AUTHORIZATION, self.auth_header.clone())
                    .query(&[("userId", user_id)]);
                match fields {
                    Some(fields) => request.json(fields),
                    None => request,
                }
            })
            .await?;
        if !status.is_success() {
            return Err(AppError::UpstreamStatus {
                what: format!("Jellyfin {what}"),
                status,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_loopback::{closed_port, serve, serve_fn, Loopback, Reply, Step};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[test]
    fn classify_status_distinguishes_done_retry_giveup() {
        use reqwest::StatusCode;
        // 2xx → Done
        assert_eq!(classify_status(StatusCode::OK), NotifyOutcome::Done);
        assert_eq!(classify_status(StatusCode::NO_CONTENT), NotifyOutcome::Done);
        // Transient 5xx → Retry
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE),
            NotifyOutcome::Retry
        );
        // 429 Too Many Requests is the canonical "back off and retry" signal → Retry
        assert_eq!(
            classify_status(StatusCode::TOO_MANY_REQUESTS),
            NotifyOutcome::Retry
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY),
            NotifyOutcome::Retry
        );
        assert_eq!(
            classify_status(StatusCode::GATEWAY_TIMEOUT),
            NotifyOutcome::Retry
        );
        // 500 and 4xx are NOT retried → GiveUp
        assert_eq!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR),
            NotifyOutcome::GiveUp
        );
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND),
            NotifyOutcome::GiveUp
        );
        assert_eq!(
            classify_status(StatusCode::UNAUTHORIZED),
            NotifyOutcome::GiveUp
        );
    }

    #[test]
    fn sample_change_paths_truncates_large_change_sets() {
        let mk = |n: usize| -> Vec<VfsChange> {
            (0..n)
                .map(|i| VfsChange {
                    path: format!("Movies/Film {i}"),
                    update_type: UpdateType::Created,
                })
                .collect()
        };
        // Under the cap: all paths, no tail.
        let s = sample_change_paths(&mk(3), 20);
        assert_eq!(s, "Movies/Film 0, Movies/Film 1, Movies/Film 2");
        assert!(!s.contains("more"));
        // Exactly at the cap: still no tail.
        assert!(!sample_change_paths(&mk(20), 20).contains("more"));
        // Over the cap: sample + "… and N more".
        let big = sample_change_paths(&mk(1000), 20);
        assert!(big.contains("Movies/Film 0"), "must show the first sample");
        assert!(big.contains("Movies/Film 19"), "must show up to the cap");
        assert!(!big.contains("Movies/Film 20"), "must not exceed the cap");
        assert!(
            big.ends_with("… and 980 more"),
            "tail must count the remainder: {big}"
        );
        // Empty set → empty string.
        assert_eq!(sample_change_paths(&[], 20), "");
    }

    #[test]
    fn build_request_body_single_created() {
        let client = JellyfinClient::new(
            "http://jellyfin:8096".to_string(),
            "test-key".to_string(),
            "/mnt/debrid".to_string(),
        )
        .unwrap();
        let changes = vec![VfsChange {
            path: "Shows/Breaking Bad/Season 03".to_string(),
            update_type: UpdateType::Created,
        }];
        let body = client.build_request_body(&changes);
        let updates = body["Updates"].as_array().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0]["Path"],
            "/mnt/debrid/Shows/Breaking Bad/Season 03"
        );
        assert_eq!(updates[0]["UpdateType"], "Created");
    }

    #[test]
    fn build_request_body_multiple_changes() {
        let client = JellyfinClient::new(
            "http://jellyfin:8096".to_string(),
            "test-key".to_string(),
            "/mnt/debrid".to_string(),
        )
        .unwrap();
        let changes = vec![
            VfsChange {
                path: "Movies/Old Movie".to_string(),
                update_type: UpdateType::Deleted,
            },
            VfsChange {
                path: "Movies/New Movie".to_string(),
                update_type: UpdateType::Created,
            },
            VfsChange {
                path: "Shows/Breaking Bad/Season 01".to_string(),
                update_type: UpdateType::Modified,
            },
        ];
        let body = client.build_request_body(&changes);
        let updates = body["Updates"].as_array().unwrap();
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0]["UpdateType"], "Deleted");
        assert_eq!(updates[1]["UpdateType"], "Created");
        assert_eq!(
            updates[2]["Path"],
            "/mnt/debrid/Shows/Breaking Bad/Season 01"
        );
    }

    #[test]
    fn build_request_body_trims_trailing_slashes() {
        let client = JellyfinClient::new(
            "http://jellyfin:8096/".to_string(),
            "test-key".to_string(),
            "/mnt/debrid/".to_string(),
        )
        .unwrap();
        let changes = vec![VfsChange {
            path: "Movies/Test".to_string(),
            update_type: UpdateType::Created,
        }];
        let body = client.build_request_body(&changes);
        let updates = body["Updates"].as_array().unwrap();
        assert_eq!(updates[0]["Path"], "/mnt/debrid/Movies/Test");
    }

    #[test]
    fn build_request_body_empty_has_no_updates() {
        let client = JellyfinClient::new(
            "http://jellyfin:8096".to_string(),
            "test-key".to_string(),
            "/mnt/debrid".to_string(),
        )
        .unwrap();
        let body = client.build_request_body(&[]);
        let updates = body["Updates"].as_array().unwrap();
        assert!(updates.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_with_no_changes_sends_nothing_and_does_not_wait() {
        // An empty change set must return at once: no request, and no NOTIFICATION_DELAY sleep
        // (under a paused clock a sleep would auto-advance time by the full delay).
        use std::sync::atomic::Ordering;
        let (url, counter) = spawn_counting_server(500, 0).await;
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        let start = tokio::time::Instant::now();
        client.notify_changes(&[]).await;
        assert!(
            start.elapsed() < NOTIFICATION_DELAY,
            "an empty change set must not wait out the notification delay"
        );
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "an empty change set sends no request"
        );
    }

    #[test]
    fn new_rejects_an_api_key_that_would_break_the_quoted_auth_param() {
        // The key goes inside `Token="…"` in the Authorization header; a quote, backslash or comma
        // would end or split that parameter, so such a key is refused at construction.
        for bad in ["ab\"cd", "ab\\cd", "ab,cd"] {
            assert!(
                JellyfinClient::new(
                    "http://jellyfin:8096".to_string(),
                    bad.to_string(),
                    "/media".to_string()
                )
                .is_err(),
                "API key {bad:?} must be rejected"
            );
        }
    }

    /// Loopback that answers every request 200 and records each request, so a test can check
    /// what the client sent ([`Loopback::heads`]).
    async fn spawn_capturing_server() -> Loopback {
        serve(Vec::new(), Some(Step::status(200))).await
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_authenticates_with_the_mediabrowser_authorization_header() {
        // Jellyfin 12 disables the legacy X-Emby-Token header by default; the supported form is
        // `Authorization: MediaBrowser Token="<key>"` (which Jellyfin 10.x accepts too).
        let server = spawn_capturing_server().await;
        let client = JellyfinClient::new(
            server.base.clone(),
            "test-key".to_string(),
            "/media".to_string(),
        )
        .unwrap();
        client.notify_changes(&one_change()).await;
        let heads = server.heads();
        assert_eq!(heads.len(), 1, "one notification request");
        let headers: Vec<(String, String)> = heads[0]
            .split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        let auth: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(
            auth,
            vec!["MediaBrowser Token=\"test-key\""],
            "request head: {}",
            heads[0]
        );
        assert!(
            !headers.iter().any(|(name, _)| name == "x-emby-token"),
            "the deprecated X-Emby-Token header must not be sent: {}",
            heads[0]
        );
    }

    #[test]
    fn new_returns_error_for_invalid_api_key() {
        // HeaderValue rejects control characters (e.g. newlines)
        let result = JellyfinClient::new(
            "http://jellyfin:8096".to_string(),
            "bad\nkey".to_string(),
            "/mnt/debrid".to_string(),
        );
        assert!(
            result.is_err(),
            "API key with control characters should return Err"
        );
    }

    #[test]
    fn new_succeeds_for_valid_api_key() {
        let result = JellyfinClient::new(
            "http://jellyfin:8096".to_string(),
            "abc123def456".to_string(),
            "/mnt/debrid".to_string(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn new_rejects_a_malformed_or_schemeless_url() {
        // A URL typo must fail at construction, not silently break every notify (a 15s dead sleep +
        // per-scan warning) despite a "Jellyfin notification enabled" startup log.
        for bad in [
            "jellyfin:8096",
            "htp://jellyfin:8096",
            "not a url",
            "",
            "/media",
        ] {
            assert!(
                JellyfinClient::new(bad.to_string(), "k".to_string(), "/media".to_string())
                    .is_err(),
                "malformed/schemeless JELLYFIN_URL {bad:?} must be rejected"
            );
        }
        // https and a trailing slash are fine (the slash is trimmed).
        assert!(JellyfinClient::new(
            "https://jellyfin.local:8920/".to_string(),
            "k".to_string(),
            "/media".to_string()
        )
        .is_ok());
    }

    /// An address `new` refuses is named in neither its error nor the warning `from_config` logs
    /// for it (rule 23 of the settings design): an address can hold a user name and a password,
    /// and a schemeless one parses with the user name as its scheme.
    #[test]
    fn a_refused_address_is_named_in_neither_the_error_nor_the_log() {
        for bad in [
            "jfadmin:pa55word@home.lan:8096",
            "ftp://jfadmin:pa55word@home.lan",
            "http://jfadmin:pa55word@home.lan:99999",
            "not a url jfadmin pa55word home.lan",
        ] {
            let e = JellyfinClient::new(bad.to_string(), "abc123".into(), "/media".into())
                .err()
                .unwrap_or_else(|| panic!("{bad:?} is refused"));
            for part in ["jfadmin", "pa55word", "home.lan", "ftp"] {
                assert!(!e.contains(part), "{bad:?} gave {e:?}");
            }
            let config = crate::config::JellyfinConfig {
                url: bad.to_string(),
                api_key: "abc123".into(),
                mount_path: "/media".into(),
            };
            let logs = crate::test_log::capture(tracing::Level::WARN, || {
                assert!(JellyfinClient::from_config(&config).is_none());
            });
            assert!(logs.contains("Failed to create Jellyfin client"), "{logs}");
            for part in ["jfadmin", "pa55word", "home.lan", "ftp"] {
                assert!(!logs.contains(part), "{bad:?} logged {logs}");
            }
        }
    }

    /// `from_config` builds the client the configuration's three values describe, and, as the
    /// environment's values did, gives none for a value `new` refuses, with a warning.
    #[test]
    fn from_config_builds_the_client_the_configuration_holds() {
        let config = |url: &str| crate::config::JellyfinConfig {
            url: url.to_string(),
            api_key: "abc123".to_string(),
            mount_path: "/media/".to_string(),
        };
        let client = JellyfinClient::from_config(&config("http://jellyfin:8096/"))
            .expect("valid values build a client");
        assert_eq!(client.url, "http://jellyfin:8096");
        assert_eq!(client.mount_path(), "/media");
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            assert!(JellyfinClient::from_config(&config("jellyfin:8096")).is_none());
        });
        assert!(logs.contains("Failed to create Jellyfin client"), "{logs}");
        assert!(!logs.contains("abc123"), "{logs}");
    }

    #[test]
    fn from_values_trims_values_and_treats_blank_as_unset() {
        // `from_config` delegates to `from_values`, so this covers the trimming and the
        // blank-as-unset handling.
        let some = |s: &str| Some(s.to_string());

        // Whitespace-padded values must be trimmed (and not build a malformed-URL client).
        let client = JellyfinClient::from_values(
            some("  http://jellyfin:8096  "),
            some("  abc123  "),
            some("  /media  "),
        )
        .expect("trimmed config builds a client");
        assert_eq!(client.url, "http://jellyfin:8096");
        assert_eq!(client.mount_path, "/media");

        // A whitespace-only or missing value is treated as unset → None.
        assert!(
            JellyfinClient::from_values(some("   "), some("abc123"), some("/media")).is_none(),
            "a whitespace-only JELLYFIN_URL must be treated as unset"
        );
        assert!(
            JellyfinClient::from_values(some("http://jellyfin:8096"), some(" "), some("/media"))
                .is_none(),
            "a whitespace-only JELLYFIN_API_KEY must be treated as unset"
        );
        assert!(
            JellyfinClient::from_values(some("http://jellyfin:8096"), some("abc123"), None)
                .is_none(),
            "an unset JELLYFIN_RCLONE_MOUNT_PATH disables the client"
        );
        // An invalid value (here a schemeless URL) disables the client rather than panicking.
        assert!(
            JellyfinClient::from_values(some("jellyfin:8096"), some("abc123"), some("/media"))
                .is_none(),
            "an invalid JELLYFIN_URL disables the client"
        );
    }

    /// Loopback that replies `fail_status` (empty body) on the first `fail_n` connections, then 200,
    /// counting every request.
    async fn spawn_counting_server(fail_status: u16, fail_n: usize) -> (String, Arc<AtomicUsize>) {
        let server = serve(
            vec![Step::status(fail_status); fail_n],
            Some(Step::status(200)),
        )
        .await;
        (server.base, server.connections)
    }

    fn one_change() -> Vec<VfsChange> {
        vec![VfsChange {
            path: "Movies/Example (2020)".to_string(),
            update_type: UpdateType::Created,
        }]
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_retries_a_transient_503_then_succeeds() {
        // The send/retry loop is the only nontrivial runtime logic here. A transient 503 must be
        // retried and recover on the next 200 — two requests total. `start_paused` auto-advances the
        // NOTIFICATION_DELAY + RETRY_DELAY sleeps so the test is instant.
        use std::sync::atomic::Ordering;
        let (url, counter) = spawn_counting_server(503, 1).await;
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        client.notify_changes(&one_change()).await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "a transient 503 then a 200 = two requests"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_gives_up_on_a_500_without_retrying() {
        // A 500 is GiveUp (a retry won't help): exactly one request, no retry storm.
        use std::sync::atomic::Ordering;
        let (url, counter) = spawn_counting_server(500, 100).await;
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        client.notify_changes(&one_change()).await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "a 500 is not retried — exactly one request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_stops_after_max_send_attempts_on_a_persistent_503() {
        // A persistently-transient upstream (always 503) must be retried EXACTLY MAX_SEND_ATTEMPTS
        // times and then stop — guarding the loop bound against an off-by-one or an early return in
        // the Retry arm that would change the total request count.
        use std::sync::atomic::Ordering;
        let (url, counter) = spawn_counting_server(503, 1000).await;
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        client.notify_changes(&one_change()).await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            MAX_SEND_ATTEMPTS as usize,
            "a persistent transient error is retried exactly MAX_SEND_ATTEMPTS times"
        );
    }

    /// Loopback that, on the first `hang_n` connections, reads the request then holds the connection
    /// open WITHOUT responding (the client times out → a transient transport error) before serving a
    /// 200 on the next connection. Counts every accepted connection.
    async fn spawn_timeout_then_200(hang_n: usize) -> (String, Arc<AtomicUsize>) {
        let server = serve(vec![Step::HangUntilClosed; hang_n], Some(Step::status(200))).await;
        (server.base, server.connections)
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_retries_a_transient_timeout_then_succeeds() {
        // A client timeout (Jellyfin slow/overloaded) is transient, so the notification is retried
        // and recovers on the next 200. Each scan tick sends its change set once, so a notification
        // given up on is lost. `start_paused` auto-advances the reqwest request timeout so it is
        // instant.
        use std::sync::atomic::Ordering;
        let (url, counter) = spawn_timeout_then_200(1).await;
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        client.notify_changes(&one_change()).await;
        // ≥2 connections proves the timeout was RETRIED past the hang (the exact count is left loose:
        // reqwest's connect/pool behaviour under a paused clock can add a connection). Giving up on
        // a timeout would stop at the first hang = 1.
        assert!(
            counter.load(Ordering::SeqCst) >= 2,
            "a transient timeout must be retried (>=2 connections), got {}",
            counter.load(Ordering::SeqCst)
        );
    }

    /// `notify_changes`' retry guard relies on reqwest 0.12 reporting connect failures and the
    /// client timeout as request errors too (`is_request()`), with `is_connect()` / `is_timeout()`
    /// only picking the log label. A reqwest bump that changes either classification shows up here.
    #[tokio::test(start_paused = true)]
    async fn reqwest_connect_and_timeout_errors_are_request_errors() {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();

        let (url, _) = spawn_timeout_then_200(1).await;
        let e = http.post(&url).send().await.expect_err("the server hangs");
        assert!(e.is_timeout(), "{e:?}");
        assert!(e.is_request(), "a timeout is a request error: {e:?}");

        let e = http
            .post(closed_port().base)
            .send()
            .await
            .expect_err("nothing listens");
        assert!(e.is_connect(), "{e:?}");
        assert!(
            e.is_request(),
            "a connect failure is a request error: {e:?}"
        );
    }

    /// A transient send error is logged with its cause. reqwest's Display names only the error kind
    /// and the URL, so a mistyped host, a refused port and a TLS failure would all read "cannot
    /// connect". The give-up line names the last cause too.
    #[tokio::test(start_paused = true)]
    async fn notify_changes_logs_the_cause_of_a_transient_send_error() {
        let url = closed_port().base;
        // The innermost cause reqwest reports when nothing listens (e.g. "Connection refused (os
        // error 111)"), read from reqwest itself so the test doesn't depend on the OS's wording.
        let probe = reqwest::Client::new()
            .post(&url)
            .send()
            .await
            .expect_err("nothing listens");
        let cause = std::iter::successors(Some(&probe as &dyn std::error::Error), |e| e.source())
            .last()
            .unwrap()
            .to_string();
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        let ((), logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            client.notify_changes(&one_change()),
        )
        .await;
        let attempts: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("Transient Jellyfin error"))
            .collect();
        assert_eq!(attempts.len(), MAX_SEND_ATTEMPTS as usize, "{logs}");
        assert!(
            attempts.iter().all(|l| l.contains(&cause)),
            "every attempt must name the cause {cause:?}:\n{logs}"
        );
        let give_up = logs
            .lines()
            .find(|l| l.contains("Jellyfin notification failed after"))
            .unwrap_or_else(|| panic!("no give-up line:\n{logs}"));
        assert!(
            give_up.contains(&cause),
            "the give-up line must name the last cause {cause:?}: {give_up}"
        );
    }

    /// Loopback that, on the first `drop_n` connections, reads the request then closes the socket
    /// without answering (Jellyfin restarting mid-request), then serves 200. Counts every accepted
    /// connection.
    async fn spawn_drop_then_200(drop_n: usize) -> (String, Arc<AtomicUsize>) {
        // Closing without a response ends the connection before any response arrives: a request
        // error that is neither a connect error nor a timeout.
        let server = serve(vec![Step::DropAfterRead; drop_n], Some(Step::status(200))).await;
        (server.base, server.connections)
    }

    #[tokio::test(start_paused = true)]
    async fn notify_changes_retries_a_connection_dropped_mid_request() {
        // Jellyfin restarting after it accepted the connection and read the request closes the
        // connection with no response. Each scan tick sends its change set once, so only a retry
        // delivers it.
        use std::sync::atomic::Ordering;
        let (url, counter) = spawn_drop_then_200(1).await;
        let client = JellyfinClient::new(url, "key".to_string(), "/media".to_string()).unwrap();
        client.notify_changes(&one_change()).await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "a dropped connection then a 200 = two requests"
        );
    }

    // Reads: the user list, one user's items and the sign-in. The fixtures under
    // `tests/fixtures/jellyfin/` keep the shape of real Jellyfin 10.11 answers, with invented ids,
    // titles and paths, and only the fields the parser reads.

    const ITEMS_PAGE: &str = include_str!("../tests/fixtures/jellyfin/items_page.json");
    const SERIES: &str = include_str!("../tests/fixtures/jellyfin/series.json");
    const SINTEL_ID: &str = "5e1f0c0a9b8d4c6e8f7a6b5c4d3e2f10";
    const S01E02_ID: &str = "c3d2e1f0a9b84c7d8e6f5a4b3c2d1e0f";
    const S01E03_ID: &str = "0f1e2d3c4b5a49687f6e5d4c3b2a1908";
    const SERIES_ID: &str = "9a8b7c6d5e4f40312a1b0c9d8e7f6a5b";
    const NO_ITEMS: &str = r#"{"Items":[],"TotalRecordCount":0}"#;
    const ONE_USER: &str = r#"[{"Name":"alice","ServerId":"srv","Id":"jf1","HasPassword":true,"Policy":{"IsAdministrator":false}}]"#;

    fn client_for(base: &str) -> JellyfinClient {
        JellyfinClient::new(
            base.to_string(),
            "test-key".to_string(),
            "/media".to_string(),
        )
        .unwrap()
    }

    /// The path of `request`'s request line, without its query.
    fn request_path(request: &str) -> &str {
        let target = request.split(' ').nth(1).unwrap_or_default();
        target.split('?').next().unwrap_or_default()
    }

    /// The decoded value of the query parameter `name` in `request`'s request line.
    fn query_param(request: &str, name: &str) -> Option<String> {
        let target = request.split(' ').nth(1)?;
        let (_, query) = target.split_once('?')?;
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| urlencoding::decode(value).unwrap().into_owned())
        })
    }

    /// The `Authorization` header of a request head.
    fn authorization_of(head: &str) -> Option<String> {
        head.split("\r\n").skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("authorization")
                .then(|| value.trim().to_string())
        })
    }

    /// The fixture page's items in `range`, as one page of the listing. Its TotalRecordCount stays 3.
    fn fixture_page(range: std::ops::Range<usize>) -> String {
        let mut page: serde_json::Value = serde_json::from_str(ITEMS_PAGE).unwrap();
        let items = page["Items"].as_array().unwrap()[range].to_vec();
        page["Items"] = serde_json::Value::Array(items);
        page.to_string()
    }

    /// A fake Jellyfin that lists the fixture's three items in two pages (startIndex 0 gets two
    /// and startIndex 2 the third) and the fixture's one series. The second page answers
    /// `second_page_status`, with an empty body unless it is 200.
    async fn listing_server(second_page_status: u16) -> Loopback {
        serve_fn(move |req| {
            if request_path(req) != "/Items" {
                return Reply::json(404, "{}");
            }
            if query_param(req, "includeItemTypes").as_deref() == Some("Series") {
                return Reply::json(200, SERIES);
            }
            match query_param(req, "startIndex").as_deref() {
                Some("0") => Reply::json(200, fixture_page(0..2)),
                Some("2") if second_page_status == 200 => Reply::json(200, fixture_page(2..3)),
                Some("2") => Reply::json(second_page_status, ""),
                _ => Reply::json(404, "{}"),
            }
        })
        .await
    }

    fn sintel() -> JellyfinItem {
        JellyfinItem {
            id: SINTEL_ID.to_string(),
            kind: JellyfinKind::Movie,
            path: Some("/media/Movies/Sintel [tmdbid-45745]/Sintel.mkv".to_string()),
            tmdb_id: Some(45745),
            season: None,
            episode: None,
            played: true,
            position_secs: 0,
            last_played_at: Some(1_794_000_000),
        }
    }

    fn s01e02() -> JellyfinItem {
        JellyfinItem {
            id: S01E02_ID.to_string(),
            kind: JellyfinKind::Episode,
            path: Some(
                "/media/Shows/Game of Thrones [tmdbid-1399]/Season 01/Game of Thrones (2011) - S01E02.mkv"
                    .to_string(),
            ),
            tmdb_id: Some(1399),
            season: Some(1),
            episode: Some(2),
            played: false,
            position_secs: 600,
            last_played_at: Some(1_795_000_000),
        }
    }

    fn s01e03() -> JellyfinItem {
        JellyfinItem {
            id: S01E03_ID.to_string(),
            kind: JellyfinKind::Episode,
            path: Some(
                "/media/Shows/Game of Thrones [tmdbid-1399]/Season 01/Game of Thrones (2011) - S01E03.mkv"
                    .to_string(),
            ),
            tmdb_id: Some(1399),
            season: Some(1),
            episode: Some(3),
            played: false,
            position_secs: 0,
            last_played_at: None,
        }
    }

    #[test]
    fn mount_path_is_the_setting_without_a_trailing_slash() {
        let client = JellyfinClient::new(
            "http://jellyfin:8096".to_string(),
            "k".to_string(),
            "/media/".to_string(),
        )
        .unwrap();
        assert_eq!(client.mount_path(), "/media");
    }

    #[tokio::test]
    async fn users_lists_each_jellyfin_account_with_the_api_key() {
        let server = serve_fn(|req| {
            if req.starts_with("GET /Users ") {
                Reply::json(
                    200,
                    r#"[{"Name":"alice","Id":"jf1","Policy":{}},{"Name":"bob","Id":"jf2","Policy":{}}]"#,
                )
            } else {
                Reply::json(404, "{}")
            }
        })
        .await;
        let users = client_for(&server.base).users().await.unwrap();
        assert_eq!(
            users,
            vec![
                JellyfinUser {
                    id: "jf1".to_string(),
                    name: "alice".to_string()
                },
                JellyfinUser {
                    id: "jf2".to_string(),
                    name: "bob".to_string()
                },
            ]
        );
        assert_eq!(
            authorization_of(&server.heads()[0]).as_deref(),
            Some("MediaBrowser Token=\"test-key\"")
        );
    }

    #[tokio::test]
    async fn user_items_follows_every_page_and_maps_user_data() {
        // serve_fn answers startIndex=0 with 2 items and TotalRecordCount 3, startIndex=2 with the
        // third, and the Series listing with one series whose ProviderIds.Tmdb is "1399".
        let server = listing_server(200).await;
        let client = client_for(&server.base);
        let items = client.user_items("u1").await.unwrap();
        assert_eq!(items.len(), 3);
        let ep = items
            .iter()
            .find(|i| i.kind == JellyfinKind::Episode)
            .unwrap();
        assert_eq!(
            (ep.tmdb_id, ep.season, ep.episode),
            (Some(1399), Some(1), Some(2))
        );
        assert_eq!(ep.position_secs, 600); // PlaybackPositionTicks 6_000_000_000
        assert_eq!(ep.last_played_at, Some(1_795_000_000)); // from LastPlayedDate
    }

    #[tokio::test]
    async fn user_items_reads_every_field_of_every_item_in_order() {
        // The movie keeps its own TMDB id, both episodes take the series' id, and the unplayed
        // episode with no LastPlayedDate has no time.
        let server = listing_server(200).await;
        let items = client_for(&server.base).user_items("u1").await.unwrap();
        assert_eq!(items, vec![sintel(), s01e02(), s01e03()]);
    }

    #[tokio::test]
    async fn user_items_asks_for_one_users_movies_and_episodes_a_page_at_a_time() {
        let server = listing_server(200).await;
        client_for(&server.base).user_items("u1").await.unwrap();
        let heads = server.heads();
        let pages: Vec<&String> = heads
            .iter()
            .filter(|h| query_param(h, "includeItemTypes").as_deref() == Some("Movie,Episode"))
            .collect();
        assert_eq!(pages.len(), 2, "{heads:#?}");
        for (head, start) in pages.iter().zip(["0", "2"]) {
            assert!(head.starts_with("GET /Items?"), "{head}");
            for (name, value) in [
                ("userId", "u1"),
                ("recursive", "true"),
                ("fields", "ProviderIds,Path"),
                ("enableUserData", "true"),
                ("enableImages", "false"),
                ("limit", "1000"),
                ("startIndex", start),
            ] {
                assert_eq!(
                    query_param(head, name).as_deref(),
                    Some(value),
                    "{name} in {head}"
                );
            }
            assert_eq!(
                authorization_of(head).as_deref(),
                Some("MediaBrowser Token=\"test-key\"")
            );
        }
        // The series listing covers every series on the server, so it names no user.
        let series: Vec<&String> = heads
            .iter()
            .filter(|h| query_param(h, "includeItemTypes").as_deref() == Some("Series"))
            .collect();
        assert_eq!(series.len(), 1, "{heads:#?}");
        assert_eq!(
            query_param(series[0], "fields").as_deref(),
            Some("ProviderIds")
        );
        assert_eq!(query_param(series[0], "recursive").as_deref(), Some("true"));
        assert_eq!(query_param(series[0], "userId"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn user_items_fails_as_a_whole_when_a_page_fails() {
        // startIndex=0 answers 200, startIndex=2 answers 500.
        let server = listing_server(500).await;
        let client = client_for(&server.base);
        assert!(client.user_items("u1").await.is_err());
        let starts: Vec<String> = server
            .heads()
            .iter()
            .filter_map(|h| query_param(h, "startIndex"))
            .collect();
        assert!(
            starts.first().map(String::as_str) == Some("0") && starts.contains(&"2".to_string()),
            "the first page was read and the second one failed: {starts:?}"
        );
    }

    /// One listing page holding the fixture's items at `indexes`, counting `total` in all.
    fn page_of(indexes: &[usize], total: usize) -> String {
        let fixture: serde_json::Value = serde_json::from_str(ITEMS_PAGE).unwrap();
        let items: Vec<serde_json::Value> = indexes
            .iter()
            .map(|&i| fixture["Items"][i].clone())
            .collect();
        serde_json::json!({ "Items": items, "TotalRecordCount": total }).to_string()
    }

    /// A fake Jellyfin whose item listing answers each startIndex in `pages` with its page (any
    /// other startIndex gets a 404), and whose series listing holds the fixture's one series.
    async fn pages_server(pages: Vec<(&'static str, String)>) -> Loopback {
        serve_fn(move |req| {
            if query_param(req, "includeItemTypes").as_deref() == Some("Series") {
                return Reply::json(200, SERIES);
            }
            let start = query_param(req, "startIndex");
            match pages.iter().find(|(s, _)| Some(*s) == start.as_deref()) {
                Some((_, page)) => Reply::json(200, page.clone()),
                None => Reply::json(404, "{}"),
            }
        })
        .await
    }

    #[tokio::test]
    async fn user_items_fails_when_a_page_comes_back_empty_before_the_total() {
        // Jellyfin counts three items but has nothing from the third on, so the read is short.
        let server = pages_server(vec![("0", page_of(&[0, 1], 3)), ("2", page_of(&[], 3))]).await;
        let err = client_for(&server.base)
            .user_items("u1")
            .await
            .expect_err("a listing that ends short fails");
        assert!(err.to_string().contains("ended at 2 of 3"), "{err}");
    }

    #[tokio::test]
    async fn user_items_fails_when_the_total_changes_between_pages() {
        // An item added to the library mid-read: the second page counts four.
        let server = pages_server(vec![
            ("0", page_of(&[0, 1], 3)),
            ("2", page_of(&[2], 4)),
            ("3", page_of(&[], 4)),
        ])
        .await;
        let err = client_for(&server.base)
            .user_items("u1")
            .await
            .expect_err("a listing that changes size fails");
        assert!(err.to_string().contains("from 3 to 4"), "{err}");
    }

    #[tokio::test]
    async fn user_items_fails_when_an_item_comes_back_twice() {
        // The count stays at three, but the order shifted between pages (one item added before
        // the offset and another removed), so the second page repeats the first page's last item.
        let server = pages_server(vec![("0", page_of(&[0, 1], 3)), ("2", page_of(&[1], 3))]).await;
        let err = client_for(&server.base)
            .user_items("u1")
            .await
            .expect_err("a listing that repeats an item fails");
        let message = err.to_string();
        assert!(
            message.contains("twice") && message.contains(S01E02_ID),
            "{message}"
        );
    }

    #[tokio::test]
    async fn user_item_reads_one_item_with_its_series_tmdb_id() {
        let server = serve_fn(|req| match query_param(req, "ids").as_deref() {
            Some(S01E02_ID) => Reply::json(200, fixture_page(1..2)),
            Some(SINTEL_ID) => Reply::json(200, fixture_page(0..1)),
            Some(SERIES_ID) => Reply::json(200, SERIES),
            _ => Reply::json(200, NO_ITEMS),
        })
        .await;
        let client = client_for(&server.base);
        assert_eq!(
            client.user_item("u1", S01E02_ID).await.unwrap(),
            Some(s01e02())
        );
        assert_eq!(
            client.user_item("u1", SINTEL_ID).await.unwrap(),
            Some(sintel())
        );
        assert_eq!(
            client
                .user_item("u1", "00000000000000000000000000000000")
                .await
                .unwrap(),
            None,
            "an id Jellyfin does not hold reads as None"
        );
        let heads = server.heads();
        let lookup = heads
            .iter()
            .find(|h| query_param(h, "ids").as_deref() == Some(S01E02_ID))
            .unwrap();
        assert!(lookup.starts_with("GET /Items?"), "{lookup}");
        for (name, value) in [
            ("userId", "u1"),
            ("fields", "ProviderIds,Path"),
            ("enableUserData", "true"),
        ] {
            assert_eq!(
                query_param(lookup, name).as_deref(),
                Some(value),
                "{name} in {lookup}"
            );
        }
        // Only the episode needs its series looked up.
        let series_lookups = heads
            .iter()
            .filter(|h| query_param(h, "ids").as_deref() == Some(SERIES_ID))
            .count();
        assert_eq!(series_lookups, 1, "{heads:#?}");
    }

    #[test]
    fn item_ids_compare_without_dashes_or_case() {
        // Jellyfin writes an id without dashes, while a GUID elsewhere can carry them.
        assert!(same_id(S01E02_ID, "C3D2E1F0-A9B8-4C7D-8E6F-5A4B3C2D1E0F"));
        assert!(!same_id(S01E02_ID, S01E03_ID));
    }

    fn wire(json: &str) -> WireItem {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn an_episode_takes_its_series_tmdb_id_never_its_own() {
        // An episode's own Tmdb provider id, which some metadata sets, names the episode in TMDB,
        // not the show.
        let series = HashMap::from([(SERIES_ID.to_string(), 1399)]);
        let own_id = wire(&format!(
            r#"{{"Id":"e1","Type":"Episode","SeriesId":"{SERIES_ID}","ProviderIds":{{"Tmdb":"63056"}},"ParentIndexNumber":1,"IndexNumber":1}}"#
        ));
        assert_eq!(item_from_wire(own_id, &series).unwrap().tmdb_id, Some(1399));
        let unknown_series = wire(
            r#"{"Id":"e2","Type":"Episode","SeriesId":"ffff","ProviderIds":{"Tmdb":"63056"}}"#,
        );
        assert_eq!(
            item_from_wire(unknown_series, &series).unwrap().tmdb_id,
            None
        );
    }

    #[test]
    fn only_movies_and_episodes_are_read_and_missing_user_data_reads_unwatched() {
        let series = HashMap::new();
        assert_eq!(
            item_from_wire(wire(r#"{"Id":"s1","Type":"Season"}"#), &series),
            None
        );
        let bare = item_from_wire(wire(r#"{"Id":"m1","Type":"Movie"}"#), &series).unwrap();
        assert_eq!(
            (
                bare.played,
                bare.position_secs,
                bare.last_played_at,
                bare.tmdb_id,
                bare.path
            ),
            (false, 0, None, None, None)
        );
        // A date that does not parse leaves the rest of the item as it was.
        let undated = item_from_wire(
            wire(
                r#"{"Id":"m2","Type":"Movie","ProviderIds":{"Tmdb":"45745"},"UserData":{"Played":true,"PlaybackPositionTicks":0,"LastPlayedDate":"yesterday"}}"#,
            ),
            &series,
        )
        .unwrap();
        assert_eq!(
            (undated.played, undated.tmdb_id, undated.last_played_at),
            (true, Some(45745), None)
        );
    }

    #[test]
    fn last_played_dates_read_in_every_format_jellyfin_sends() {
        // Jellyfin 10.11 sent 2 to 7 fractional digits; the fraction is dropped.
        for date in [
            "2026-11-18T11:06:40Z",
            "2026-11-18T11:06:40.51Z",
            "2026-11-18T11:06:40.517Z",
            "2026-11-18T11:06:40.517000Z",
            "2026-11-18T11:06:40.5170000Z",
        ] {
            assert_eq!(unix_secs(date), Some(1_795_000_000), "{date}");
        }
        // Jellyfin's empty date (.NET's DateTime.MinValue) and text that is no date read as None.
        assert_eq!(unix_secs("0001-01-01T00:00:00.0000000Z"), None);
        assert_eq!(unix_secs("yesterday"), None);
        assert_eq!(unix_secs(""), None);
    }

    /// A fake Jellyfin sign-in: alice with the password "right" signs in as `jf1`, the account
    /// "disabled" is refused with a 403, and anything else gets a 401.
    async fn sign_in_server() -> Loopback {
        serve_fn(|req| {
            if !req.starts_with("POST /Users/AuthenticateByName ") {
                return Reply::json(404, "{}");
            }
            let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
            let creds: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let unauthorised = |status| Reply {
                status,
                headers: Vec::new(),
                body: "Error processing request.".to_string(),
            };
            match (creds["Username"].as_str(), creds["Pw"].as_str()) {
                (Some("alice"), Some("right")) => Reply::json(
                    200,
                    r#"{"User":{"Name":"alice","ServerId":"srv","Id":"jf1"},"SessionInfo":{},"AccessToken":"0123456789abcdef","ServerId":"srv"}"#,
                ),
                (Some("disabled"), _) => unauthorised(403),
                _ => unauthorised(401),
            }
        })
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn authenticate_tells_a_wrong_password_from_an_unreachable_server() {
        let server = sign_in_server().await;
        let ok_client = client_for(&server.base);
        let dead_client = client_for("http://127.0.0.1:9");
        assert_eq!(
            ok_client.authenticate("alice", "right").await.unwrap(),
            Some("jf1".to_string())
        );
        assert_eq!(
            ok_client.authenticate("alice", "wrong").await.unwrap(),
            None
        ); // 401
        assert!(dead_client.authenticate("alice", "right").await.is_err()); // http://127.0.0.1:9
    }

    #[tokio::test]
    async fn authenticate_reads_a_refused_account_as_wrong_credentials() {
        // Jellyfin answers 403 for a disabled account, or one locked after too many failed
        // sign-ins: the server is up and has refused the credentials.
        let server = sign_in_server().await;
        assert_eq!(
            client_for(&server.base)
                .authenticate("disabled", "right")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn authenticate_sends_the_credentials_with_a_client_identity_and_no_api_key() {
        // Jellyfin opens a session for the user it signs in, and that needs a client, a device and
        // a version. The admin key is not needed for a sign-in and is not sent.
        let server = sign_in_server().await;
        client_for(&server.base)
            .authenticate("alice", "right")
            .await
            .unwrap();
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let (head, body) = requests[0].split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"Username": "alice", "Pw": "right"})
        );
        let auth = authorization_of(head).expect("an Authorization header");
        for part in [
            "MediaBrowser ",
            "Client=\"DebridMovieMapper\"",
            "Device=\"DebridMovieMapper\"",
            "DeviceId=\"debridmoviemapper\"",
            &format!("Version=\"{}\"", env!("CARGO_PKG_VERSION")),
        ] {
            assert!(auth.contains(part), "{part} in {auth}");
        }
        assert!(
            !auth.contains("Token") && !auth.contains("test-key"),
            "{auth}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_password_is_never_logged() {
        // Capture logs with test_log; authenticate with password "s3cret-pw" against a 500 server.
        let server = serve(Vec::new(), Some(Step::status(500))).await;
        let client = client_for(&server.base);
        let (result, captured) = crate::test_log::capture_async(
            tracing::Level::TRACE,
            client.authenticate("alice", "s3cret-pw"),
        )
        .await;
        let err = result.expect_err("a 500 is an error");
        assert!(
            captured.contains("Jellyfin sign-in"),
            "the retries are logged: {captured}"
        );
        assert!(!captured.contains("s3cret-pw"));
        assert!(!format!("{err} {err:?}").contains("s3cret-pw"));
        assert!(
            server
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("s3cret-pw")),
            "the password reached the server, so the logs had the chance to carry it"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_rides_out_transient_failures() {
        // A 503, a 429 and a connection dropped mid-request are each retried, and the fourth send
        // succeeds.
        use std::sync::atomic::Ordering;
        let server = serve(
            vec![Step::status(503), Step::status(429), Step::DropAfterRead],
            Some(Step::json(200, ONE_USER)),
        )
        .await;
        let users = client_for(&server.base).users().await.unwrap();
        assert_eq!(
            users,
            vec![JellyfinUser {
                id: "jf1".to_string(),
                name: "alice".to_string()
            }]
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_gives_up_after_three_retries_two_seconds_apart() {
        use std::sync::atomic::Ordering;
        assert_eq!(
            (READ_RETRIES, READ_RETRY_DELAY),
            (3, Duration::from_secs(2))
        );
        let server = serve(Vec::new(), Some(Step::status(502))).await;
        let start = tokio::time::Instant::now();
        let err = client_for(&server.base).users().await.unwrap_err();
        assert!(err.to_string().contains("502"), "{err}");
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            4,
            "one send and three retries"
        );
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_secs(6) && waited < Duration::from_secs(30),
            "three 2 s pauses and no timeout: {waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_is_not_retried_on_a_client_error() {
        // A 404 (an unknown user id, say) will not change on a retry.
        use std::sync::atomic::Ordering;
        let server = serve(Vec::new(), Some(Step::status(404))).await;
        let err = client_for(&server.base).users().await.unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    }

    /// A read the server answers with an error status carries that status in its type, so a
    /// connection test can tell a refused key from a server that is down. Its text is the one
    /// these errors have always had.
    #[tokio::test]
    async fn a_read_the_server_refuses_carries_its_status() {
        let server = serve(Vec::new(), Some(Step::status(401))).await;
        let err = client_for(&server.base).users().await.unwrap_err();
        assert!(
            matches!(&err, AppError::UpstreamStatus { status, .. } if *status == StatusCode::UNAUTHORIZED),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "Unexpected upstream response: Jellyfin user list: status 401 Unauthorized"
        );
    }

    /// `GET /System/Info`, with the API key, answers the server's `Id` beside its name and
    /// version; `server_id` returns that id as it was sent.
    #[tokio::test]
    async fn server_id_reads_the_servers_id() {
        let server = serve_fn(|req| {
            if req.starts_with("GET /System/Info ") {
                Reply::json(
                    200,
                    r#"{"LocalAddress":"http://192.0.2.7:8096","ServerName":"home",
                        "Version":"10.11.0","ProductName":"Jellyfin Server",
                        "Id":"4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b","StartupWizardCompleted":true}"#,
                )
            } else {
                Reply::json(404, "{}")
            }
        })
        .await;
        let id = client_for(&server.base).server_id().await.unwrap();
        assert_eq!(id, "4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b");
        let heads = server.heads();
        assert_eq!(heads.len(), 1, "one request");
        assert!(heads[0].starts_with("GET /System/Info "), "{}", heads[0]);
        assert_eq!(
            authorization_of(&heads[0]).as_deref(),
            Some("MediaBrowser Token=\"test-key\"")
        );
    }

    /// `server_id` is sent once, with no retry: a server that is down fails it at once, with the
    /// status in the error. An answer without an id is an error that quotes nothing of it.
    #[tokio::test]
    async fn server_id_is_sent_once_and_needs_an_id_in_the_answer() {
        use std::sync::atomic::Ordering;
        let down = serve(Vec::new(), Some(Step::status(503))).await;
        let err = client_for(&down.base).server_id().await.unwrap_err();
        assert!(
            matches!(&err, AppError::UpstreamStatus { status, .. } if *status == StatusCode::SERVICE_UNAVAILABLE),
            "{err:?}"
        );
        assert_eq!(down.connections.load(Ordering::SeqCst), 1);

        let no_id =
            serve_fn(|_| Reply::json(200, r#"{"ServerName":"home-server-name","Id":""}"#)).await;
        let err = client_for(&no_id.base).server_id().await.unwrap_err();
        assert!(matches!(&err, AppError::Upstream(_)), "{err:?}");
        assert!(!err.to_string().contains("home-server-name"), "{err}");
    }

    // Writes: the played mark and the resume position, which only
    // `jellyfin_move::write_outstanding` sends.

    /// A Jellyfin user id, as `GET /Users` gives it.
    const USER_ID: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";

    /// A fake Jellyfin that answers every write with the user data Jellyfin 10.11 sends back.
    async fn write_server() -> Loopback {
        serve_fn(|_| {
            Reply::json(
                200,
                r#"{"Played":true,"PlaybackPositionTicks":0,"Key":"k"}"#,
            )
        })
        .await
    }

    /// Each request's line, its `Content-Type`, its `Authorization` and its body as JSON.
    fn writes_sent(
        server: &Loopback,
    ) -> Vec<(String, Option<String>, Option<String>, serde_json::Value)> {
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|req| {
                let (head, body) = req.split_once("\r\n\r\n").unwrap();
                let header = |name: &str| {
                    head.split("\r\n").skip(1).find_map(|line| {
                        let (n, v) = line.split_once(':')?;
                        n.trim()
                            .eq_ignore_ascii_case(name)
                            .then(|| v.trim().to_string())
                    })
                };
                (
                    head.split("\r\n").next().unwrap().to_string(),
                    header("content-type"),
                    header("authorization"),
                    serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
                )
            })
            .collect()
    }

    /// `mark_played` is `POST /UserItems/{itemId}/UserData?userId=…` with the API key and the
    /// fields `Played` and, when the mark has a date, `LastPlayedDate` in UTC to the second
    /// (Jellyfin 10.11's `ItemsController.UpdateItemUserData`). A mark with no date sends no date,
    /// so Jellyfin keeps the item undated.
    #[tokio::test]
    async fn mark_played_sends_the_played_mark_with_its_date_to_the_users_item() {
        let server = write_server().await;
        let client = client_for(&server.base);
        client
            .mark_played(USER_ID, SINTEL_ID, Some(1_794_000_000))
            .await
            .unwrap();
        client.mark_played(USER_ID, S01E02_ID, None).await.unwrap();

        let sent = writes_sent(&server);
        assert_eq!(sent.len(), 2);
        let line =
            |item: &str| format!("POST /UserItems/{item}/UserData?userId={USER_ID} HTTP/1.1");
        assert_eq!(sent[0].0, line(SINTEL_ID));
        assert_eq!(sent[0].1.as_deref(), Some("application/json"));
        assert_eq!(
            sent[0].2.as_deref(),
            Some("MediaBrowser Token=\"test-key\"")
        );
        assert_eq!(
            sent[0].3,
            serde_json::json!({"Played": true, "LastPlayedDate": "2026-11-06T21:20:00Z"})
        );
        assert_eq!(sent[1].0, line(S01E02_ID));
        assert_eq!(sent[1].3, serde_json::json!({"Played": true}));
    }

    /// `set_resume` sends `PlaybackPositionTicks`, the position in ticks of 100 ns, and the time
    /// it was reached as `LastPlayedDate` in UTC to the second when it has one, to the same route:
    /// Jellyfin changes no other field of the user's data for the item. With no time it sends the
    /// position alone.
    #[tokio::test]
    async fn set_resume_sends_the_position_in_ticks_and_its_time_when_it_has_one() {
        let server = write_server().await;
        let client = client_for(&server.base);
        client
            .set_resume(USER_ID, SINTEL_ID, 600, None)
            .await
            .unwrap();
        client
            .set_resume(USER_ID, S01E02_ID, 60, Some(1_794_000_000))
            .await
            .unwrap();
        let sent = writes_sent(&server);
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].0,
            format!("POST /UserItems/{SINTEL_ID}/UserData?userId={USER_ID} HTTP/1.1")
        );
        assert_eq!(
            sent[0].2.as_deref(),
            Some("MediaBrowser Token=\"test-key\"")
        );
        assert_eq!(
            sent[0].3,
            serde_json::json!({"PlaybackPositionTicks": 6_000_000_000_i64})
        );
        assert_eq!(
            sent[1].0,
            format!("POST /UserItems/{S01E02_ID}/UserData?userId={USER_ID} HTTP/1.1")
        );
        assert_eq!(
            sent[1].3,
            serde_json::json!({
                "PlaybackPositionTicks": 600_000_000_i64,
                "LastPlayedDate": "2026-11-06T21:20:00Z"
            })
        );
    }

    /// `clear_played` is `DELETE /UserPlayedItems/{itemId}?userId=…` with the API key and no body,
    /// which Jellyfin 10.9 and later answer by clearing the user's played mark of the item, its
    /// position and its date of last play.
    #[tokio::test]
    async fn clear_played_sends_the_unplayed_mark_for_the_users_item() {
        let server = write_server().await;
        let client = client_for(&server.base);
        client.clear_played(USER_ID, SINTEL_ID).await.unwrap();

        let sent = writes_sent(&server);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].0,
            format!("DELETE /UserPlayedItems/{SINTEL_ID}?userId={USER_ID} HTTP/1.1")
        );
        assert_eq!(sent[0].1, None, "no body, so no content type");
        assert_eq!(
            sent[0].2.as_deref(),
            Some("MediaBrowser Token=\"test-key\"")
        );
        let request = server.requests.lock().unwrap()[0].clone();
        assert_eq!(request.split_once("\r\n\r\n").unwrap().1, "", "no body");
    }

    /// The clear is sent once, with no retry. A status that fails it, such as the 404 of an item
    /// Jellyfin no longer holds, is an `AppError::UpstreamStatus` whose text holds neither the
    /// server's address nor the key. An id that is not a Jellyfin id sends nothing.
    #[tokio::test]
    async fn clear_played_is_sent_once_and_refused_for_an_id_that_is_not_a_jellyfin_id() {
        use std::sync::atomic::Ordering;
        let missing = serve(Vec::new(), Some(Step::status(404))).await;
        let address = missing.base.trim_start_matches("http://").to_string();
        let err = client_for(&missing.base)
            .clear_played(USER_ID, SINTEL_ID)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, AppError::UpstreamStatus { status, .. } if *status == StatusCode::NOT_FOUND),
            "{err:?}"
        );
        let text = format!("{err} {err:?}");
        assert!(
            !text.contains(&address) && !text.contains("test-key"),
            "{text}"
        );
        assert_eq!(missing.connections.load(Ordering::SeqCst), 1);

        let server = write_server().await;
        let client = client_for(&server.base);
        for (user, item) in [
            (USER_ID, "../Users"),
            (USER_ID, "it1"),
            ("jf1", SINTEL_ID),
            (USER_ID, &format!("{SINTEL_ID}?x=1")[..]),
        ] {
            assert!(client.clear_played(user, item).await.is_err());
        }
        assert!(server.heads().is_empty(), "{:?}", server.heads());
    }

    /// `server_info` reads the server's id and its version from `GET /System/Info`, sent once.
    /// The version is `major.minor` of the `Version` it answers; one that cannot be read so is
    /// none. Only a version known to be older than 10.9, which has no route for the two writes,
    /// cannot take them.
    #[tokio::test]
    async fn server_info_reads_the_id_and_the_version_the_writes_need() {
        use std::sync::atomic::Ordering;
        for (version, read) in [
            (Some("10.11.0"), Some((10, 11))),
            (Some("10.9.2"), Some((10, 9))),
            (Some("10.8.13"), Some((10, 8))),
            (Some("11.0"), Some((11, 0))),
            (Some("unstable"), None),
            (None, None),
        ] {
            let mut info = serde_json::json!({"ServerName": "home", "Id": "4f1c9e2a"});
            if let Some(version) = version {
                info["Version"] = serde_json::json!(version);
            }
            let server = serve_fn(move |_| Reply::json(200, info.to_string())).await;
            let got = client_for(&server.base).server_info().await.unwrap();
            assert_eq!(got.id, "4f1c9e2a");
            assert_eq!(got.version, read, "{version:?}");
            assert_eq!(server.connections.load(Ordering::SeqCst), 1);
            assert!(server.heads()[0].starts_with("GET /System/Info "));
            assert_eq!(
                got.takes_writes(),
                !matches!(read, Some(v) if v < WRITES_FROM),
                "{version:?}"
            );
            assert!(!format!("{got:?}").contains("4f1c9e2a"), "{got:?}");
        }
        assert_eq!(WRITES_FROM, (10, 9));
    }

    /// A write is sent once: the next sync tries it again. A status that fails it is an
    /// `AppError::UpstreamStatus` with that status, and neither its error nor what it logs names
    /// the key or the server's address; nor does the error of a server that cannot be reached.
    #[tokio::test]
    async fn a_write_is_sent_once_and_its_failure_names_no_key_and_no_address() {
        use std::sync::atomic::Ordering;
        let down = serve(Vec::new(), Some(Step::status(503))).await;
        let address = down.base.trim_start_matches("http://").to_string();
        let client = JellyfinClient::new(
            down.base.clone(),
            "s3cret-k3y".to_string(),
            "/media".to_string(),
        )
        .unwrap();
        let (results, logs) = crate::test_log::capture_async(tracing::Level::TRACE, async {
            (
                client.mark_played(USER_ID, SINTEL_ID, Some(1)).await,
                client.set_resume(USER_ID, SINTEL_ID, 60, None).await,
            )
        })
        .await;
        assert_eq!(down.connections.load(Ordering::SeqCst), 2, "each sent once");
        for result in [results.0, results.1] {
            let err = result.unwrap_err();
            assert!(
                matches!(&err, AppError::UpstreamStatus { status, .. } if *status == StatusCode::SERVICE_UNAVAILABLE),
                "{err:?}"
            );
            let text = format!("{err} {err:?}");
            assert!(
                !text.contains("s3cret-k3y") && !text.contains(&address),
                "{text}"
            );
        }
        // The service's own lines; hyper's trace lines name the address it connects to.
        let ours: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains(" debridmoviemapper::"))
            .collect();
        assert!(
            ours.iter()
                .all(|l| !l.contains("s3cret-k3y") && !l.contains(&address)),
            "{ours:#?}"
        );
        assert!(!logs.contains("s3cret-k3y"), "{logs}");

        let gone = closed_port();
        let address = gone.base.trim_start_matches("http://").to_string();
        let client =
            JellyfinClient::new(gone.base.clone(), "s3cret-k3y".into(), "/media".into()).unwrap();
        // What a log line shows of it: its Display. (A connect error's `Debug` names the socket
        // address, as every read's does, so no log line formats one that way.)
        let err = client
            .set_resume(USER_ID, SINTEL_ID, 60, None)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(
            !text.contains("s3cret-k3y") && !text.contains(&address),
            "{text}"
        );
        assert!(!format!("{err:?}").contains("s3cret-k3y"));
    }

    /// The ids go into the request's path and query, so an id that is not a Jellyfin id is refused
    /// with no request.
    #[tokio::test]
    async fn a_write_for_an_id_that_is_not_a_jellyfin_id_sends_nothing() {
        let server = write_server().await;
        let client = client_for(&server.base);
        for (user, item) in [
            (USER_ID, "../Users"),
            (USER_ID, "it1"),
            ("jf1", SINTEL_ID),
            (USER_ID, &format!("{SINTEL_ID}?x=1")[..]),
        ] {
            assert!(client.mark_played(user, item, None).await.is_err());
            assert!(client.set_resume(user, item, 60, None).await.is_err());
        }
        assert!(server.heads().is_empty(), "{:?}", server.heads());
    }
}
