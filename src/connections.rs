//! The service's four connections: the debrid provider, TMDB, Jellyfin and the release search.
//! Each is held in a holder whose client can be replaced while the service runs
//! ([`Connections::build`], [`Connections::swap`]), and each holder may hold none.
//!
//! A call asks its holder for the client at that moment and keeps that client to the call's end, so
//! a call in flight finishes on the client it started with (rule 20 of the settings design) and the
//! next call goes to the client set most recently. The lock on a holder is never held across an
//! `.await`. With no client, a call fails at once, without touching the network, with an error that
//! says what is not set and holds no secret.
//!
//! It also holds the tests the Settings page runs on a connection before it is saved
//! ([`Connections::test_debrid`], [`Connections::test_tmdb`], [`test_jellyfin`], each within
//! [`TEST_BOUND`]) and the listing comparison a change of debrid account needs
//! ([`Connections::library_in`], within [`LIBRARY_IN_BOUND`]), each with a client of its own.

use crate::config::{Config, JellyfinConfig};
use crate::error::{AppError, ConnectionFailure};
use crate::jellyfin_client::JellyfinClient;
use crate::provider::{DebridProvider, FileLocator, ProviderKind};
use crate::rd_client::{AddMagnetResponse, RealDebridClient, Torrent, TorrentInfo};
use crate::release::RawCandidate;
use crate::scraper::{MediaKind, Scraper, TorrentioScraper};
use crate::settings::LibraryIn;
use crate::store::Store;
use crate::tmdb_client::TmdbClient;
use crate::torbox_client::TorBoxClient;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use tracing::{info, warn};

/// What a call to the provider holder says while it holds no client.
const NO_PROVIDER: &str = "no debrid provider is set";

/// What a search through the release search holder says while it holds no client.
const NO_RELEASE_SEARCH: &str = "no release search is set";

/// [`missing`]'s bit for no provider token.
const NO_TOKEN: u8 = 1;

/// [`missing`]'s bit for no TMDB key.
const NO_KEY: u8 = 2;

/// What the jobs need that is not set, as [`NO_TOKEN`] and [`NO_KEY`] bits: 0 when nothing is.
fn missing(provider: bool, tmdb_key: bool) -> u8 {
    (if provider { 0 } else { NO_TOKEN }) | (if tmdb_key { 0 } else { NO_KEY })
}

/// Whether `e` is the error a resolve through an empty [`SwitchProvider`] returns. The real
/// clients' resolves return only `AppError::Http` and `AppError::Unavailable`, so no other
/// resolve gives it.
pub(crate) fn is_no_provider(e: &AppError) -> bool {
    matches!(e, AppError::Config(message) if message == NO_PROVIDER)
}

/// A holder's client. The lock is taken only to clone the client out or to replace it.
struct Slot<T: ?Sized>(RwLock<Option<Arc<T>>>);

impl<T: ?Sized> Slot<T> {
    fn new(client: Option<Arc<T>>) -> Self {
        Self(RwLock::new(client))
    }

    fn get(&self) -> Option<Arc<T>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, client: Option<Arc<T>>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = client;
    }
}

/// The debrid provider holder: a [`DebridProvider`] that hands each call to the client it holds
/// when the call starts. With none, every call fails at once with an error that says no provider
/// is set ([`no_provider`]), `invalidate` does nothing and [`DebridProvider::name`] is `"none"`.
pub struct SwitchProvider {
    client: Slot<dyn DebridProvider>,
    /// How many calls found no client, for the tests that check no job asked the provider.
    #[cfg(test)]
    refused: std::sync::atomic::AtomicUsize,
}

impl SwitchProvider {
    pub fn new(client: Option<Arc<dyn DebridProvider>>) -> Self {
        Self {
            client: Slot::new(client),
            #[cfg(test)]
            refused: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The client calls go to now, if any.
    pub fn get(&self) -> Option<Arc<dyn DebridProvider>> {
        self.client.get()
    }

    /// Hand the next calls to `client`, or to none. Public for the live tests, which wrap the
    /// holder's own client to record what it adds.
    pub fn set(&self, client: Option<Arc<dyn DebridProvider>>) {
        self.client.set(client);
    }

    /// The client for a call starting now, or the error a call with none returns.
    fn client(&self) -> Result<Arc<dyn DebridProvider>, reqwest::Error> {
        self.get().ok_or_else(|| {
            #[cfg(test)]
            self.refused.fetch_add(1, Ordering::SeqCst);
            no_provider()
        })
    }

    /// How many calls found no client.
    #[cfg(test)]
    pub(crate) fn refused_calls(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }
}

/// The error a call to an empty [`SwitchProvider`] returns: a 503 whose reason says no provider is
/// set. Callers read a 404 as a torrent that may be gone
/// (`provider::torrent_info_retrying_not_found`) and a 429 as a busy provider
/// (`provider::is_provider_busy`), and treat every other error as a failure to retry later, so this
/// one deletes and forgets nothing.
fn no_provider() -> reqwest::Error {
    crate::provider::synthetic_status_error(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        NO_PROVIDER.as_bytes(),
    )
}

impl std::fmt::Debug for SwitchProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchProvider")
            .field("client", &self.name())
            .finish()
    }
}

#[async_trait::async_trait]
impl DebridProvider for SwitchProvider {
    fn name(&self) -> &'static str {
        self.get().map_or("none", |client| client.name())
    }

    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        self.client()?.get_torrents().await
    }

    async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
        self.client()?.get_torrent_info(id).await
    }

    async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
        self.client()?.add_magnet(magnet).await
    }

    async fn select_files(&self, torrent_id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
        self.client()?.select_files(torrent_id, file_ids).await
    }

    async fn delete_torrent(&self, torrent_id: &str) -> Result<(), reqwest::Error> {
        self.client()?.delete_torrent(torrent_id).await
    }

    /// With no client, an `AppError::Config` that says so: never `AppError::Unavailable`, which
    /// would send a WebDAV read to the instant repair.
    async fn resolve_url(&self, loc: &FileLocator) -> Result<String, AppError> {
        match self.client() {
            Ok(client) => client.resolve_url(loc).await,
            Err(_) => Err(AppError::Config(NO_PROVIDER.to_string())),
        }
    }

    async fn invalidate(&self, loc: &FileLocator) {
        if let Some(client) = self.get() {
            client.invalidate(loc).await;
        }
    }

    /// With no client, an `AppError::Config` that says no provider is set, as a resolve gives.
    async fn account_id(&self) -> Result<String, AppError> {
        match self.client() {
            Ok(client) => client.account_id().await,
            Err(_) => Err(AppError::Config(NO_PROVIDER.to_string())),
        }
    }
}

/// The release search holder: a [`Scraper`] that hands each search to the client it holds when the
/// search starts. With none, a search fails at once with an `AppError::Config` that says no release
/// search is set.
pub struct SwitchScraper {
    client: Slot<dyn Scraper>,
    /// How many searches found no client.
    #[cfg(test)]
    refused: std::sync::atomic::AtomicUsize,
}

impl SwitchScraper {
    pub fn new(client: Option<Arc<dyn Scraper>>) -> Self {
        Self {
            client: Slot::new(client),
            #[cfg(test)]
            refused: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The client searches go to now, if any.
    pub fn get(&self) -> Option<Arc<dyn Scraper>> {
        self.client.get()
    }

    /// Hand the next searches to `client`, or to none.
    pub(crate) fn set(&self, client: Option<Arc<dyn Scraper>>) {
        self.client.set(client);
    }

    /// How many searches found no client.
    #[cfg(test)]
    pub(crate) fn refused_calls(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Scraper for SwitchScraper {
    async fn find(
        &self,
        imdb_id: &str,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<RawCandidate>, AppError> {
        let Some(client) = self.get() else {
            #[cfg(test)]
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Err(AppError::Config(NO_RELEASE_SEARCH.to_string()));
        };
        client.find(imdb_id, kind, season, episode).await
    }

    #[cfg(test)]
    fn base_url(&self) -> Option<String> {
        self.get().and_then(|client| client.base_url())
    }
}

/// The Jellyfin holder: the client every Jellyfin call takes at that moment ([`Self::get`]), or
/// none while the settings hold no usable Jellyfin connection. Clones share one holder.
#[derive(Clone)]
pub struct JellyfinHolder {
    client: Arc<Slot<JellyfinClient>>,
}

impl JellyfinHolder {
    pub fn new(client: Option<Arc<JellyfinClient>>) -> Self {
        Self {
            client: Arc::new(Slot::new(client)),
        }
    }

    /// The Jellyfin client now, if any. A caller keeps it to the end of what it is doing.
    pub fn get(&self) -> Option<Arc<JellyfinClient>> {
        self.client.get()
    }

    /// Put `client`, or none, in place for the next [`Self::get`].
    pub(crate) fn set(&self, client: Option<Arc<JellyfinClient>>) {
        self.client.set(client);
    }
}

/// The values the provider client, the release search and the Jellyfin client are built from. It
/// holds the token and both addresses, so it has no `Debug`.
#[derive(Clone, PartialEq, Eq)]
struct Inputs {
    provider: Option<(ProviderKind, String)>,
    search: Option<SearchInputs>,
    jellyfin: Option<JellyfinConfig>,
}

/// What the release search is built from: its base address (`scraper::search_base_url`, which
/// holds the provider token when no address is set), the proxy and the minimum interval.
#[derive(Clone, PartialEq, Eq)]
struct SearchInputs {
    base_url: String,
    proxy: Option<String>,
    min_interval_ms: u64,
}

impl Inputs {
    fn of(config: &Config) -> Self {
        let acquisition = &config.acquisition;
        let search = crate::scraper::search_base_url(
            acquisition.scraper_addon_url.as_deref(),
            config
                .provider
                .as_ref()
                .map(|(kind, token)| (*kind, token.as_str())),
        )
        .map(|base_url| SearchInputs {
            base_url,
            proxy: acquisition.scraper_proxy_url.clone(),
            min_interval_ms: acquisition.scraper_min_interval_ms,
        });
        Self {
            provider: config.provider.clone(),
            search,
            jellyfin: config.jellyfin.clone(),
        }
    }
}

/// One holder's part in an apply: leave its client in place, or put this one (or none) there.
enum Change<T: ?Sized> {
    Keep,
    Put(Option<Arc<T>>),
}

/// The clients an apply puts in place, all built before any holder changes
/// ([`Connections::build`], [`Connections::swap`]).
pub(crate) struct Replacement {
    inputs: Inputs,
    provider: Change<dyn DebridProvider>,
    search: Change<dyn Scraper>,
    jellyfin: Change<JellyfinClient>,
    tmdb_key: Option<String>,
}

impl Replacement {
    /// The clients `config` needs that differ from those `built` describes, built, the provider
    /// client sending its requests where `at` says.
    fn new(built: &Inputs, config: &Config, at: &Endpoints) -> Result<Self, AppError> {
        let inputs = Inputs::of(config);
        let provider = if inputs.provider == built.provider {
            Change::Keep
        } else {
            Change::Put(provider_client(&inputs.provider, at)?)
        };
        let search = if inputs.search == built.search {
            Change::Keep
        } else {
            Change::Put(at.search(&inputs.search)?)
        };
        let jellyfin = if inputs.jellyfin == built.jellyfin {
            Change::Keep
        } else {
            Change::Put(jellyfin_client(&inputs.jellyfin)?)
        };
        Ok(Self {
            inputs,
            provider,
            search,
            jellyfin,
            tmdb_key: config.tmdb_api_key.clone(),
        })
    }
}

/// Where the clients this module builds for the provider, for TMDB's key test and for the
/// release search send their requests: the addresses the settings give. A test points them at
/// loopback servers instead (`Connections::send_to`, `Connections::send_search_to`), so that no
/// test of the Settings page, and no fixture of the browser suite, reaches a real provider, TMDB
/// or release search; outside the tests it holds nothing.
#[derive(Clone, Default)]
pub(crate) struct Endpoints {
    /// The base address a test's provider clients send to, in place of the provider's.
    #[cfg(test)]
    debrid: Option<String>,
    /// The base address a test's TMDB key check sends to, in place of TMDB's.
    #[cfg(test)]
    tmdb: Option<String>,
    /// The base address a test's release search clients send to, in place of the one the
    /// settings give (`scraper::search_base_url`), whose proxy and interval they keep.
    #[cfg(test)]
    search: Option<String>,
}

impl Endpoints {
    /// Every client sent to `base`, a loopback server, but the release search.
    #[cfg(test)]
    fn at(base: &str) -> Self {
        Self {
            debrid: Some(base.to_string()),
            tmdb: Some(base.to_string()),
            search: None,
        }
    }

    /// The release search `search` describes, or none ([`search_client`]). In a test whose
    /// release search is sent to a loopback server, the client is built at that server's address
    /// instead, with the proxy and the interval `search` gives.
    fn search(&self, search: &Option<SearchInputs>) -> Result<Option<Arc<dyn Scraper>>, AppError> {
        #[cfg(test)]
        if let (Some(base_url), Some(inputs)) = (&self.search, search) {
            return search_client(&Some(SearchInputs {
                base_url: base_url.clone(),
                ..inputs.clone()
            }));
        }
        search_client(search)
    }

    /// The provider client for `kind` and `token`. A token no HTTP header can carry is the error,
    /// whose reason does not quote it.
    fn provider(
        &self,
        kind: ProviderKind,
        token: &str,
    ) -> Result<Arc<dyn DebridProvider>, AppError> {
        let client: Arc<dyn DebridProvider> = match kind {
            ProviderKind::RealDebrid => {
                let client = RealDebridClient::new(token.to_string())?;
                #[cfg(test)]
                let client = match &self.debrid {
                    Some(base) => client.with_base_url(base.clone()),
                    None => client,
                };
                Arc::new(client)
            }
            ProviderKind::TorBox => {
                let client = TorBoxClient::new(token.to_string())?;
                #[cfg(test)]
                let client = match &self.debrid {
                    Some(base) => client.with_base_url(base.clone()),
                    None => client,
                };
                Arc::new(client)
            }
        };
        Ok(client)
    }

    /// A TMDB client of its own with `key`, for the key's test.
    fn tmdb(&self, key: &str) -> Result<TmdbClient, AppError> {
        #[cfg(test)]
        if let Some(base) = &self.tmdb {
            return TmdbClient::with_base_url(key.to_string(), base.clone());
        }
        TmdbClient::new(key.to_string())
    }
}

/// The provider client for `provider`, or none, sending its requests where `at` says.
fn provider_client(
    provider: &Option<(ProviderKind, String)>,
    at: &Endpoints,
) -> Result<Option<Arc<dyn DebridProvider>>, AppError> {
    let Some((kind, token)) = provider else {
        return Ok(None);
    };
    at.provider(*kind, token).map(Some)
}

/// The release search `search` describes, or none.
/// Its own HTTP client, so a proxy applies to the release search's traffic only, never to the CDN
/// reads, TMDB or the provider. An address or a proxy address that is not http(s) is the error
/// (`scraper::check_search_address`, `scraper::build_http_client`, whose messages omit the
/// address).
fn search_client(search: &Option<SearchInputs>) -> Result<Option<Arc<dyn Scraper>>, AppError> {
    let Some(search) = search else {
        return Ok(None);
    };
    crate::scraper::check_search_address(&search.base_url)?;
    let http = crate::scraper::build_http_client(search.proxy.as_deref())?;
    let client = TorrentioScraper::from_base_url(search.base_url.clone(), http)
        .with_min_interval(Duration::from_millis(search.min_interval_ms));
    Ok(Some(Arc::new(client)))
}

/// The Jellyfin client for `jellyfin`, or none. A value the client refuses is an
/// `AppError::Config` with its reason, which names neither the key nor the address.
fn jellyfin_client(
    jellyfin: &Option<JellyfinConfig>,
) -> Result<Option<Arc<JellyfinClient>>, AppError> {
    let Some(jellyfin) = jellyfin else {
        return Ok(None);
    };
    JellyfinClient::new(
        jellyfin.url.clone(),
        jellyfin.api_key.clone(),
        jellyfin.mount_path.clone(),
    )
    .map(|client| Some(Arc::new(client)))
    .map_err(AppError::Config)
}

/// How long a connection test ([`Connections::test_debrid`], [`Connections::test_tmdb`],
/// [`test_jellyfin`], [`Connections::present_server_id`]) takes at most, whatever the other side
/// does: an admin waits for it on the Settings page. A test still running then has failed as
/// `ConnectionFailure::Unreachable`.
pub const TEST_BOUND: Duration = Duration::from_secs(15);

/// How long [`Connections::library_in`]'s listing of the new token's account takes at most, the
/// same way. It
/// is longer than [`TEST_BOUND`] because Real-Debrid lists 100 copies a page, its pages 250 ms
/// apart, so an account of a few thousand copies can take longer than 15 s to list.
pub const LIBRARY_IN_BOUND: Duration = Duration::from_secs(60);

/// `check`'s answer, or the failure its error stands for (`ConnectionFailure::of_error`), and
/// `Unreachable` once `bound` has passed without one.
async fn within_bound<T>(
    bound: Duration,
    check: impl std::future::Future<Output = Result<T, AppError>>,
) -> Result<T, ConnectionFailure> {
    match tokio::time::timeout(bound, check).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(e)) => Err(ConnectionFailure::of_error(&e)),
        Err(_) => Err(ConnectionFailure::Unreachable),
    }
}

/// `value` trimmed, as a save stores it, or a refusal when it is blank: every connection test
/// refuses a blank token, key or address without a request, and tests the value a save keeps.
fn not_blank(value: &str) -> Result<&str, ConnectionFailure> {
    let value = value.trim();
    if value.is_empty() {
        Err(ConnectionFailure::Refused)
    } else {
        Ok(value)
    }
}

/// A provider client of its own for a connection test, sending where `at` says, so the test never
/// waits on the rate limiter or the retry budget of the client the jobs use. A blank token, or one
/// no client can be built from, is refused.
fn test_client(
    kind: ProviderKind,
    token: &str,
    at: &Endpoints,
) -> Result<Arc<dyn DebridProvider>, ConnectionFailure> {
    at.provider(kind, not_blank(token)?)
        .map_err(|_| ConnectionFailure::Refused)
}

/// Rule 12 for the provider token: read the account it belongs to, with a client of its own
/// ([`test_client`]), within [`TEST_BOUND`]. The account's id, which the caller keeps as the
/// record's identity and never shows; or why the token cannot be used, which holds nothing of
/// the token or the account.
async fn debrid_test(
    kind: ProviderKind,
    token: &str,
    at: &Endpoints,
) -> Result<String, ConnectionFailure> {
    within_bound(TEST_BOUND, test_client(kind, token, at)?.account_id()).await
}

/// [`Connections::test_debrid`] against `base`, a loopback server.
#[cfg(test)]
pub(crate) async fn test_debrid_at(
    kind: ProviderKind,
    token: &str,
    base: &str,
) -> Result<String, ConnectionFailure> {
    debrid_test(kind, token, &Endpoints::at(base)).await
}

/// Rule 12 for the TMDB key: a request that needs a valid key and changes nothing
/// (`TmdbClient::check_key`), with a client of its own, within [`TEST_BOUND`]. The client's
/// retry loop can send it again after a 429 or a 5xx, up to ten times, inside that bound. A blank
/// key is refused without a request. A client that cannot be built (no HTTP client) is the
/// service's trouble, not the key's.
async fn tmdb_test(key: &str, at: &Endpoints) -> Result<(), ConnectionFailure> {
    let client = at
        .tmdb(not_blank(key)?)
        .map_err(|_| ConnectionFailure::Unreachable)?;
    within_bound(TEST_BOUND, async {
        client.check_key().await.map_err(AppError::Http)
    })
    .await
}

/// [`Connections::test_tmdb`] against `base`, a loopback server.
#[cfg(test)]
pub(crate) async fn test_tmdb_at(key: &str, base: &str) -> Result<(), ConnectionFailure> {
    tmdb_test(key, &Endpoints::at(base)).await
}

/// Rule 12 for Jellyfin: read its users, then the server's id and version
/// (`JellyfinClient::server_info`), with a client of its own and GET requests only, within
/// [`TEST_BOUND`]. It never signs in. What the server said, whose id the caller keeps as the
/// record's identity and never shows, and whose version a move checks; or why the address or key
/// cannot be used. A blank address or key is refused without a request. `url` is the base address,
/// so the tests point it at a loopback server.
pub async fn test_jellyfin(
    url: &str,
    key: &str,
    mount: &str,
) -> Result<crate::jellyfin_client::ServerInfo, ConnectionFailure> {
    let (url, key) = (not_blank(url)?, not_blank(key)?);
    let client = JellyfinClient::new(url.to_string(), key.to_string(), mount.trim().to_string())
        .map_err(|_| ConnectionFailure::Refused)?;
    within_bound(TEST_BOUND, async {
        client.users().await?;
        client.server_info().await
    })
    .await
}

/// Rule 14's pre-flight ruling, for a token whose account the record cannot compare by id: what
/// the library holds against `owned` (the hashes of the owned records that decode), `unreadable`
/// (how many owned records do not decode) and `listed` (the hashes in the new token's account),
/// compared ignoring case. `Empty` with no owned record at all; `HeldByNewAccount` when more than
/// half of the owned records are listed, a record that does not decode counting as one the new
/// account does not hold; otherwise `NotHeldByNewAccount`. More than half, because all of them
/// would call the same account another one whenever a single copy had lapsed from it, and any one
/// of them would call another account the same whenever both happened to hold one popular
/// release.
pub(crate) fn library_in_listing(
    owned: &[String],
    unreadable: usize,
    listed: &[String],
) -> LibraryIn {
    let lower = |hashes: &[String]| -> std::collections::HashSet<String> {
        hashes.iter().map(|h| h.to_ascii_lowercase()).collect()
    };
    let owned = lower(owned);
    let copies = owned.len() + unreadable;
    if copies == 0 {
        return LibraryIn::Empty;
    }
    let listed = lower(listed);
    let held = owned.iter().filter(|h| listed.contains(*h)).count();
    if held * 2 > copies {
        LibraryIn::HeldByNewAccount
    } else {
        LibraryIn::NotHeldByNewAccount
    }
}

/// What the library holds against the account of `kind`'s `token` ([`library_in_listing`]),
/// for `settings::debrid_change`. A release a stored move still waits for counts as one of the
/// library's copies (`account_move::waiting_hashes`). When the library holds no copy and no move
/// waits it is `Empty` at once, with no request. Otherwise the account is listed with a client of
/// its own
/// ([`test_client`]), within [`LIBRARY_IN_BOUND`]; an empty listing is listed once more, inside the
/// same bound, before it is believed, since a provider can answer a spurious empty listing (the
/// scan loop distrusts one too) and a new account is empty as well. A store read that fails is the
/// store's error, and a listing that fails is an `AppError::Connection` that says whether the
/// token was refused or the provider could not be reached.
async fn library_in_with(
    store: &Store,
    kind: ProviderKind,
    token: &str,
    at: &Endpoints,
) -> Result<LibraryIn, AppError> {
    let waiting = crate::account_move::waiting_hashes(store).await?;
    if waiting.is_empty() && !store.has_owned().await? {
        return Ok(LibraryIn::Empty);
    }
    listed_against(store, waiting, test_client(kind, token, at)?).await
}

/// [`Connections::library_in`] against `base`, a loopback server.
#[cfg(test)]
pub(crate) async fn library_in_at(
    store: &Store,
    kind: ProviderKind,
    token: &str,
    base: &str,
) -> Result<LibraryIn, AppError> {
    library_in_with(store, kind, token, &Endpoints::at(base)).await
}

/// [`library_in_listing`] of the owned records and the releases a move still waits for
/// (`waiting`) against what `client`'s account lists, within [`LIBRARY_IN_BOUND`], an empty
/// listing being listed once more.
async fn listed_against(
    store: &Store,
    waiting: Vec<String>,
    client: Arc<dyn DebridProvider>,
) -> Result<LibraryIn, AppError> {
    let (mut owned, unreadable) = store.try_owned_hashes().await?;
    owned.extend(waiting);
    let listing = within_bound(LIBRARY_IN_BOUND, async {
        let first = client.get_torrents().await?;
        if !first.is_empty() {
            return Ok(first);
        }
        Ok(client.get_torrents().await?)
    })
    .await?;
    let listed: Vec<String> = listing.into_iter().map(|t| t.hash).collect();
    Ok(library_in_listing(&owned, unreadable, &listed))
}

/// A hold of the saves lock ([`Connections::lock_saves`]), until it is dropped. The functions that
/// read the settings record to change it, build from it, write it or put what was built in place
/// (`AppState::stored_settings`, `build_settings`, `put_settings`, `put_built`) take one as proof
/// that the lock is held, and no other guard can be passed for it.
#[must_use = "the saves lock is let go as soon as the hold is dropped"]
#[clippy::has_significant_drop]
pub(crate) struct SavesGuard {
    _held: tokio::sync::OwnedMutexGuard<()>,
}

/// The four holders, and what their clients were built from.
pub struct Connections {
    pub provider: Arc<SwitchProvider>,
    /// TMDB: one client for the life of the process, whose key [`TmdbClient::set_api_key`]
    /// replaces in place.
    pub tmdb: Arc<TmdbClient>,
    pub jellyfin: JellyfinHolder,
    pub scraper: Arc<SwitchScraper>,
    /// What the clients in the holders were built from, so a save rebuilds only those whose
    /// values changed. Taken by [`Connections::build`] and [`Connections::swap`], which never
    /// await.
    built: std::sync::Mutex<Inputs>,
    /// What the last [`Connections::ready_to_run`] found missing ([`missing`]), so each change of
    /// it is logged once.
    was_missing: AtomicU8,
    /// The saves lock, taken through [`Self::lock_saves`] by every save of the settings record from
    /// its read of the record to its configuration set, so two saves never interleave. A save owns
    /// its hold ([`SavesGuard`]), so it can hand it to the task it finishes in.
    saves: Arc<tokio::sync::Mutex<()>>,
    /// How many times the account the provider token belongs to has changed while the service ran
    /// ([`Self::count_account_change`]), which the scan loop compares at the start of each tick.
    account_changes: std::sync::atomic::AtomicU64,
    /// Whether the service moved to another Jellyfin server since the Jellyfin job last woke
    /// ([`Self::note_server_move`], [`Self::take_server_move`]).
    server_moved: std::sync::atomic::AtomicBool,
    /// How many times a job asked [`Connections::ready_to_run`].
    #[cfg(test)]
    ready_checks: std::sync::atomic::AtomicUsize,
    /// Where a test sends what these connections build for the provider and TMDB
    /// ([`Connections::send_to`]).
    #[cfg(test)]
    endpoints: std::sync::Mutex<Endpoints>,
}

impl Connections {
    /// The connections `config` holds, each holder empty where it holds none. A stored value no
    /// client can be built from counts as not set, so it never stops the start (rule 23): the
    /// holder is left empty, with a warning that names the connection and never its value. For the
    /// provider and the release search the warning gives the client's reason, which holds neither
    /// the token nor an address; a Jellyfin connection the client refuses gets the warning "Failed
    /// to create Jellyfin client" (`JellyfinClient::from_config`). The values are still recorded
    /// as what the holders were built from, so a later save that leaves them alone keeps the holder
    /// empty, and one that changes them builds again, strictly ([`Self::build`]). Only the TMDB
    /// client's own construction can fail, and no stored value can make it.
    pub fn new(config: &Config) -> Result<Self, AppError> {
        let inputs = Inputs::of(config);
        let provider = provider_client(&inputs.provider, &Endpoints::default()).unwrap_or_else(|e| {
            warn!(
                "The stored debrid provider token cannot be used ({e}), so no provider is set until \
                 it is changed"
            );
            None
        });
        let search = search_client(&inputs.search).unwrap_or_else(|e| {
            warn!(
                "The stored release search cannot be used ({e}), so no release search is set until \
                 it is changed"
            );
            None
        });
        // A blank key is no key.
        let tmdb = TmdbClient::new(config.tmdb_api_key.clone().unwrap_or_default())?;
        let jellyfin = config
            .jellyfin
            .as_ref()
            .and_then(JellyfinClient::from_config)
            .map(Arc::new);
        Ok(Self::assemble(
            inputs,
            provider,
            Arc::new(tmdb),
            search,
            jellyfin,
        ))
    }

    /// Connections over the given clients, recorded as built from `config`, for the tests' apps.
    #[cfg(test)]
    pub(crate) fn with_clients(
        config: &Config,
        provider: Option<Arc<dyn DebridProvider>>,
        tmdb: Arc<TmdbClient>,
        scraper: Option<Arc<dyn Scraper>>,
        jellyfin: Option<Arc<JellyfinClient>>,
    ) -> Self {
        Self::assemble(Inputs::of(config), provider, tmdb, scraper, jellyfin)
    }

    fn assemble(
        built: Inputs,
        provider: Option<Arc<dyn DebridProvider>>,
        tmdb: Arc<TmdbClient>,
        scraper: Option<Arc<dyn Scraper>>,
        jellyfin: Option<Arc<JellyfinClient>>,
    ) -> Self {
        Self {
            provider: Arc::new(SwitchProvider::new(provider)),
            tmdb,
            jellyfin: JellyfinHolder::new(jellyfin),
            scraper: Arc::new(SwitchScraper::new(scraper)),
            built: std::sync::Mutex::new(built),
            was_missing: AtomicU8::new(0),
            saves: Arc::new(tokio::sync::Mutex::new(())),
            account_changes: std::sync::atomic::AtomicU64::new(0),
            server_moved: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            ready_checks: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            endpoints: std::sync::Mutex::new(Endpoints::default()),
        }
    }

    fn lock_built(&self) -> std::sync::MutexGuard<'_, Inputs> {
        self.built.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the saves lock, waiting for a save that holds it. The hold is owned, so a save can
    /// move it into the task it finishes in, and lasts until the [`SavesGuard`] is dropped.
    pub(crate) async fn lock_saves(&self) -> SavesGuard {
        SavesGuard {
            _held: self.saves.clone().lock_owned().await,
        }
    }

    /// Take the saves lock only when no save holds it.
    pub(crate) fn try_lock_saves(&self) -> Option<SavesGuard> {
        self.saves
            .clone()
            .try_lock_owned()
            .ok()
            .map(|held| SavesGuard { _held: held })
    }

    /// Where what these connections build for the provider and TMDB sends its requests.
    #[cfg(not(test))]
    fn endpoints(&self) -> Endpoints {
        Endpoints::default()
    }

    /// Where what these connections build for the provider and TMDB sends its requests.
    #[cfg(test)]
    fn endpoints(&self) -> Endpoints {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// From now on, send the provider clients these connections build, and the tests of a token,
    /// of its account's listing and of a TMDB key, to the loopback servers at `debrid` and `tmdb`
    /// in place of the provider's and TMDB's own addresses.
    #[cfg(test)]
    pub(crate) fn send_to(&self, debrid: Option<&str>, tmdb: Option<&str>) {
        let mut endpoints = self
            .endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        endpoints.debrid = debrid.map(str::to_string);
        endpoints.tmdb = tmdb.map(str::to_string);
    }

    /// From now on, build every release search client a save builds at the loopback server at
    /// `search`, in place of the address the settings give, with the proxy and the interval they
    /// give.
    #[cfg(test)]
    pub(crate) fn send_search_to(&self, search: Option<&str>) {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .search = search.map(str::to_string);
    }

    /// Where what these connections build sends its requests in place of the addresses the
    /// settings give, as [`Self::send_to`] and [`Self::send_search_to`] left it: the provider
    /// clients and a token's test, a TMDB key's test, and the release search, each `None` while it
    /// is not sent elsewhere. A test reads it before it sends anything.
    #[cfg(test)]
    pub(crate) fn redirects(&self) -> [Option<String>; 3] {
        let at = self.endpoints();
        [at.debrid, at.tmdb, at.search]
    }

    /// Rule 12 for the provider token: read the account the token of `kind` belongs to, with a
    /// client of its own, within [`TEST_BOUND`]. The account's id, which the caller keeps as the
    /// record's identity and never shows; or why the token cannot be used, which holds nothing of
    /// the token or the account. The token is tested trimmed, as a save stores it, and a blank one
    /// is refused without a request.
    pub async fn test_debrid(
        &self,
        kind: ProviderKind,
        token: &str,
    ) -> Result<String, ConnectionFailure> {
        debrid_test(kind, token, &self.endpoints()).await
    }

    /// Rule 12 for the TMDB key: a request that needs a valid key and changes nothing
    /// (`TmdbClient::check_key`), with a client of its own, within [`TEST_BOUND`]. The client's
    /// retry loop can send it again after a 429 or a 5xx, up to ten times, inside that bound. The
    /// key is tested trimmed, and a blank one is refused without a request.
    pub async fn test_tmdb(&self, key: &str) -> Result<(), ConnectionFailure> {
        tmdb_test(key, &self.endpoints()).await
    }

    /// Rule 14's pre-flight ruling, for `settings::debrid_change`: what the library holds against
    /// the account of `kind`'s `token` (`library_in_listing`), a release a stored move still waits
    /// for counting as a copy. With no owned record and no move waiting it is `Empty` at once, with
    /// no request; otherwise the account is listed with a client of its own,
    /// within [`LIBRARY_IN_BOUND`], an empty listing listed once more before it is believed. A store
    /// read that fails is the store's error, and a listing that fails is an `AppError::Connection`
    /// that says whether the token was refused or the provider could not be reached.
    pub async fn library_in(
        &self,
        store: &Store,
        kind: ProviderKind,
        token: &str,
    ) -> Result<LibraryIn, AppError> {
        library_in_with(store, kind, token, &self.endpoints()).await
    }

    /// The Jellyfin client the holder holds and the id of the server it reaches, read once within
    /// [`TEST_BOUND`] (`JellyfinClient::server_id`), for a Jellyfin save whose record holds no
    /// server id yet. `None` with no client, or when the server does not answer in time. The id is
    /// never logged or shown.
    pub async fn present_server_id(&self) -> Option<(Arc<JellyfinClient>, String)> {
        let client = self.jellyfin.get()?;
        let id = tokio::time::timeout(TEST_BOUND, client.server_id())
            .await
            .ok()?
            .ok()?;
        Some((client, id))
    }

    /// [`Self::build`] then [`Self::swap`], for the tests, under one hold of the record of what
    /// the clients were built from. The service changes its connections through a save of the
    /// settings record (`AppState::change_settings`, `AppState::put_settings`), which holds the
    /// saves lock across both.
    #[cfg(test)]
    pub(crate) fn apply(&self, config: &Config) -> Result<(), AppError> {
        let mut built = self.lock_built();
        let replacement = Replacement::new(&built, config, &self.endpoints())?;
        self.put_in_place(replacement, &mut built);
        Ok(())
    }

    /// Build the clients whose values in `config` differ from those they were built from, and
    /// change no holder. Every client that has to change is built here, so [`Self::swap`] puts
    /// them all in place in one step (rule 18). A client that cannot be built is the error, and
    /// then nothing is to change. A client whose values are unchanged is kept, with its rate
    /// limiter, its caches and its pacing. The provider client is rebuilt when the provider or its
    /// token changes, the release search when its base address (which holds the token when no
    /// address is set), its proxy or its minimum interval changes, and the Jellyfin client when any
    /// of its three values changes. The TMDB key needs no new client: [`Self::swap`] sets it in
    /// place on the one there is. A save of the settings record (`AppState::put_settings`) writes
    /// the record between this and [`Self::swap`], holding the saves lock across both, so no other
    /// save comes between them.
    pub(crate) fn build(&self, config: &Config) -> Result<Replacement, AppError> {
        Replacement::new(&self.lock_built(), config, &self.endpoints())
    }

    /// Put `replacement`'s clients in place. A call in flight finishes on the client it started
    /// with. The jobs learn of the change from the configuration's next `ConfigHandle::set`, which
    /// a save (`AppState::put_built`) makes once the clients are in place.
    pub(crate) fn swap(&self, replacement: Replacement) {
        self.put_in_place(replacement, &mut self.lock_built());
    }

    fn put_in_place(&self, replacement: Replacement, built: &mut Inputs) {
        let Replacement {
            inputs,
            provider,
            search,
            jellyfin,
            tmdb_key,
        } = replacement;
        if let Change::Put(client) = provider {
            self.provider.set(client);
        }
        if let Change::Put(client) = search {
            self.scraper.set(client);
        }
        self.tmdb.set_api_key(tmdb_key);
        if let Change::Put(client) = jellyfin {
            self.jellyfin.set(client);
        }
        *built = inputs;
    }

    /// Count a change of the account the provider token belongs to: a move to another account, or
    /// another account's token saved over an empty library (`AppState::account_changed`). Raised
    /// at the switch, while no run holds the run gate.
    pub(crate) fn count_account_change(&self) {
        self.account_changes.fetch_add(1, Ordering::SeqCst);
    }

    /// How many times the account has changed since the service started. When the scan loop finds
    /// it changed since its last tick, the next tick starts from an empty scan state.
    pub(crate) fn account_changes(&self) -> u64 {
        self.account_changes.load(Ordering::SeqCst)
    }

    /// Note a move to another Jellyfin server (`jellyfin_move::move_to_server`), made while no
    /// run holds the Jellyfin gate.
    pub(crate) fn note_server_move(&self) {
        self.server_moved.store(true, Ordering::SeqCst);
    }

    /// Whether the service moved to another Jellyfin server since the last call, which the
    /// Jellyfin job makes as it wakes: its memory of its last full read is then the old server's.
    pub(crate) fn take_server_move(&self) -> bool {
        self.server_moved.swap(false, Ordering::SeqCst)
    }

    /// Whether a provider and a TMDB key are both set: what the library scan, the watchlist jobs
    /// and the upgrade pass need.
    pub fn ready(&self) -> bool {
        self.provider.get().is_some() && self.tmdb.has_api_key()
    }

    /// [`Self::ready`], for a job about to start a run, which does nothing when it is false (rule
    /// 23). Each check that finds something else missing than the last one did logs once: at warn
    /// what is missing now, or at info that nothing is, whichever job checks.
    pub fn ready_to_run(&self) -> bool {
        #[cfg(test)]
        self.ready_checks.fetch_add(1, Ordering::SeqCst);
        let missing = missing(self.provider.get().is_some(), self.tmdb.has_api_key());
        if self.was_missing.swap(missing, Ordering::SeqCst) != missing {
            const JOBS: &str = "the library scan, the watchlist jobs and the upgrade pass";
            match missing {
                0 => info!("A debrid provider token and a TMDB key are set: {JOBS} run again"),
                NO_TOKEN => warn!("No debrid provider token is set: {JOBS} wait until one is"),
                NO_KEY => warn!("No TMDB key is set: {JOBS} wait until one is"),
                _ => warn!(
                    "No debrid provider token and no TMDB key are set: {JOBS} wait until both are"
                ),
            }
        }
        missing == 0
    }

    /// How many times a job asked [`Self::ready_to_run`].
    #[cfg(test)]
    pub(crate) fn ready_checks(&self) -> usize {
        self.ready_checks.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::MockProvider;

    /// A configuration with TorBox's `token`, a TMDB key, Jellyfin at `jellyfin` (with a key and a
    /// mount path) when given, and every other setting at its default.
    fn config(token: &str, jellyfin: Option<&str>) -> Config {
        let mut c =
            Config::from_parts(None, Some(token.into()), Some("k".into()), None, None, None)
                .unwrap();
        c.jellyfin = jellyfin.map(|url| JellyfinConfig {
            url: url.to_string(),
            api_key: "jf-key".into(),
            mount_path: "/media".into(),
        });
        c
    }

    /// A provider whose listing is one torrent named `id`, and whose listing waits for `gate` when
    /// given (signalling `entered` as it starts).
    #[derive(Debug)]
    struct Named {
        id: &'static str,
        gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    /// A [`Named`] provider with no gate.
    fn named(id: &'static str) -> Arc<dyn DebridProvider> {
        Arc::new(Named { id, gate: None })
    }

    #[async_trait::async_trait]
    impl DebridProvider for Named {
        fn name(&self) -> &'static str {
            self.id
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            if let Some((entered, release)) = &self.gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(vec![Torrent {
                id: self.id.to_string(),
                ..Default::default()
            }])
        }
        async fn get_torrent_info(&self, _id: &str) -> Result<TorrentInfo, reqwest::Error> {
            Ok(TorrentInfo::default())
        }
        async fn add_magnet(&self, _m: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            Ok(AddMagnetResponse::default())
        }
        async fn select_files(&self, _t: &str, _f: &str) -> Result<(), reqwest::Error> {
            Ok(())
        }
        async fn delete_torrent(&self, _t: &str) -> Result<(), reqwest::Error> {
            Ok(())
        }
        async fn resolve_url(&self, _l: &FileLocator) -> Result<String, AppError> {
            Ok(format!("https://cdn/{}", self.id))
        }
        async fn invalidate(&self, _l: &FileLocator) {}
    }

    async fn listed(provider: &SwitchProvider) -> Result<Vec<String>, reqwest::Error> {
        Ok(provider
            .get_torrents()
            .await?
            .into_iter()
            .map(|t| t.id)
            .collect())
    }

    /// A scraper whose searches find one candidate named `name`.
    struct Finds(&'static str);

    #[async_trait::async_trait]
    impl Scraper for Finds {
        async fn find(
            &self,
            _imdb_id: &str,
            _kind: MediaKind,
            _season: Option<u32>,
            _episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, AppError> {
            Ok(vec![RawCandidate {
                name: self.0.to_string(),
                description: String::new(),
                info_hash: String::new(),
                file_idx: None,
                file_name: None,
            }])
        }
    }

    async fn found(scraper: &SwitchScraper) -> Result<Vec<String>, AppError> {
        Ok(scraper
            .find("tt0000001", MediaKind::Movie, None, None)
            .await?
            .into_iter()
            .map(|c| c.name)
            .collect())
    }

    #[tokio::test]
    async fn a_call_goes_to_the_client_set_most_recently() {
        let provider = SwitchProvider::new(Some(named("a")));
        assert_eq!(listed(&provider).await.unwrap(), vec!["a"]);
        assert_eq!(provider.name(), "a");
        provider.set(Some(named("b")));
        assert_eq!(listed(&provider).await.unwrap(), vec!["b"]);
        assert_eq!(
            provider.resolve_url(&FileLocator::default()).await.unwrap(),
            "https://cdn/b"
        );
        provider.set(None);
        assert!(listed(&provider).await.is_err());
        provider.set(Some(named("a")));
        assert_eq!(listed(&provider).await.unwrap(), vec!["a"]);

        let scraper = SwitchScraper::new(Some(Arc::new(Finds("first"))));
        assert_eq!(found(&scraper).await.unwrap(), vec!["first"]);
        scraper.set(Some(Arc::new(Finds("second"))));
        assert_eq!(found(&scraper).await.unwrap(), vec!["second"]);
        scraper.set(None);
        assert!(found(&scraper).await.is_err());

        let jellyfin = JellyfinHolder::new(None);
        let shared = jellyfin.clone();
        assert!(shared.get().is_none());
        let client = Arc::new(
            JellyfinClient::new("http://jellyfin:8096".into(), "k".into(), "/media".into())
                .unwrap(),
        );
        jellyfin.set(Some(client.clone()));
        assert!(
            Arc::ptr_eq(&shared.get().unwrap(), &client),
            "clones share the holder"
        );
    }

    /// Rule 20: a call that started on one client finishes on it, whatever is set meanwhile; the
    /// next call goes to the new client, or fails when none is set.
    #[tokio::test]
    async fn a_call_in_flight_finishes_on_the_client_it_started_with() {
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let slow: Arc<dyn DebridProvider> = Arc::new(Named {
            id: "old",
            gate: Some((entered.clone(), release.clone())),
        });
        let provider = Arc::new(SwitchProvider::new(Some(slow)));
        let in_flight = tokio::spawn({
            let provider = provider.clone();
            async move { listed(&provider).await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the first call reaches the old client");
        provider.set(Some(named("new")));
        assert_eq!(listed(&provider).await.unwrap(), vec!["new"]);
        provider.set(None);
        release.notify_one();
        let finished = tokio::time::timeout(Duration::from_secs(5), in_flight)
            .await
            .expect("the call in flight finishes");
        assert_eq!(finished.unwrap().unwrap(), vec!["old"]);
        assert!(listed(&provider).await.is_err());
    }

    /// With no client every provider call fails at once, and no error names the token of the
    /// client the holder held before. The error is a 503 that says no provider is set: not a 404,
    /// which a caller may read as a torrent gone, not a 429, which reads as busy, and a resolve is
    /// an `AppError::Config`, never the `Unavailable` that starts an instant repair. A search with
    /// no release search fails the same way.
    #[tokio::test]
    async fn with_no_provider_every_call_fails_and_names_no_secret() {
        const TOKEN: &str = "rd-secret-token-123";
        let rd: Arc<dyn DebridProvider> = Arc::new(RealDebridClient::new(TOKEN.into()).unwrap());
        let provider = SwitchProvider::new(Some(rd));
        assert_eq!(provider.name(), "real-debrid");
        provider.set(None);
        assert_eq!(provider.name(), "none");
        assert!(!format!("{provider:?}").contains(TOKEN));

        let errors = vec![
            provider.get_torrents().await.map(|_| ()).unwrap_err(),
            provider
                .get_torrent_info("t1")
                .await
                .map(|_| ())
                .unwrap_err(),
            provider
                .add_magnet("magnet:?xt=urn:btih:aa")
                .await
                .map(|_| ())
                .unwrap_err(),
            provider.select_files("t1", "1").await.unwrap_err(),
            provider.delete_torrent("t1").await.unwrap_err(),
        ];
        for e in &errors {
            let shown = e.to_string();
            assert!(shown.contains("no debrid provider is set"), "{shown}");
            assert!(!shown.contains(TOKEN), "{shown}");
            assert_eq!(
                e.status(),
                Some(reqwest::StatusCode::SERVICE_UNAVAILABLE),
                "{shown}"
            );
            assert!(!crate::provider::is_provider_busy(e), "{shown}");
        }
        let resolve = provider
            .resolve_url(&FileLocator::default())
            .await
            .unwrap_err();
        assert!(
            matches!(&resolve, AppError::Config(m) if m == NO_PROVIDER),
            "{resolve:?}"
        );
        provider.invalidate(&FileLocator::default()).await;
        assert_eq!(provider.refused_calls(), 6);

        let search: Arc<dyn Scraper> = Arc::new(TorrentioScraper::new(
            None,
            ProviderKind::RealDebrid,
            TOKEN,
            reqwest::Client::new(),
        ));
        let scraper = SwitchScraper::new(Some(search));
        scraper.set(None);
        let e = found(&scraper).await.unwrap_err();
        assert!(
            matches!(&e, AppError::Config(m) if m == NO_RELEASE_SEARCH),
            "{e:?}"
        );
        assert!(!e.to_string().contains(TOKEN));
        assert_eq!(scraper.refused_calls(), 1);
    }

    /// The provider, release search and Jellyfin clients a [`Connections`] holds.
    type Clients = (
        Option<Arc<dyn DebridProvider>>,
        Option<Arc<dyn Scraper>>,
        Option<Arc<JellyfinClient>>,
    );

    /// The three clients an apply may rebuild, as they are now.
    fn clients(c: &Connections) -> Clients {
        (c.provider.get(), c.scraper.get(), c.jellyfin.get())
    }

    fn same<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// Rule 18: an apply that cannot build one of the clients it needs changes none. A proxy
    /// address that is not http(s), with a new token and a new Jellyfin address, leaves the old
    /// provider, release search, Jellyfin client and TMDB key in place, and so does a Jellyfin
    /// address the client refuses. Neither error repeats the address.
    #[tokio::test]
    async fn apply_that_cannot_build_one_client_changes_none() {
        let old = config("tok1", Some("http://jellyfin-a:8096"));
        let c = Connections::new(&old).unwrap();
        let before = clients(&c);
        assert!(before.0.is_some() && before.1.is_some() && before.2.is_some());

        let mut bad_proxy = config("tok2", Some("http://jellyfin-b:8096"));
        bad_proxy.tmdb_api_key = None;
        bad_proxy.acquisition.scraper_proxy_url = Some("socks5://user:pa55word@proxy:1080".into());
        let mut bad_jellyfin = config("tok2", Some("jellyfin-b:8096"));
        bad_jellyfin.tmdb_api_key = None;
        for (what, new) in [("proxy", bad_proxy), ("jellyfin", bad_jellyfin)] {
            let e = c.apply(&new).unwrap_err();
            assert!(!e.to_string().contains("pa55word"), "{what}: {e}");
            assert!(!e.to_string().contains("jf-key"), "{what}: {e}");
            let after = clients(&c);
            assert!(same(&after.0, &before.0), "{what}: the provider");
            assert!(same(&after.1, &before.1), "{what}: the release search");
            assert!(same(&after.2, &before.2), "{what}: the Jellyfin client");
            assert!(c.tmdb.has_api_key(), "{what}: the TMDB key");
        }

        // The failed applies recorded nothing: the old values are still what the clients are
        // built from, so applying them again changes nothing.
        c.apply(&old).unwrap();
        let again = clients(&c);
        assert!(same(&again.0, &before.0) && same(&again.1, &before.1));
        assert!(same(&again.2, &before.2));
    }

    /// Rule 13: the release search address is checked for form by the code that builds the
    /// release search, as the proxy is. An address that is not http(s) builds none: at start the
    /// holder is left empty with a warning, and an apply is refused. Neither says the address.
    #[tokio::test]
    async fn a_release_search_address_that_is_not_http_builds_no_release_search() {
        for bad in [
            "addon.example/torbox=tok-55aa/manifest.json",
            "ftp://addon.example/torbox=tok-55aa",
            "https://",
        ] {
            let mut stored = config("tok1", None);
            stored.acquisition.scraper_addon_url = Some(bad.to_string());
            let (c, logs) = crate::test_log::capture_async(tracing::Level::WARN, async {
                Connections::new(&stored).unwrap()
            })
            .await;
            assert!(c.scraper.get().is_none(), "{bad}");
            assert!(c.provider.get().is_some(), "{bad}: the provider is kept");
            assert!(logs.contains("release search"), "{bad}: {logs}");
            assert!(!logs.contains("tok-55aa"), "{bad}: {logs}");

            let good = Connections::new(&config("tok1", None)).unwrap();
            let before = good.scraper.get();
            let e = good.apply(&stored).unwrap_err();
            assert!(!e.to_string().contains("tok-55aa"), "{bad}: {e}");
            assert!(same(&good.scraper.get(), &before), "{bad}");
        }
        let mut fine = config("tok1", None);
        fine.acquisition.scraper_addon_url = Some("HTTP://192.168.1.5:7000/manifest.json".into());
        assert!(Connections::new(&fine).unwrap().scraper.get().is_some());
    }

    /// Rule 15's reason: with no address set, the release search's address holds the provider
    /// token, so the apply that brings a new token rebuilds the release search with it. With an
    /// address set, the search does not hold the token, and a new token leaves it in place.
    #[tokio::test]
    async fn a_new_token_reaches_the_release_search_in_the_same_apply() {
        let c = Connections::new(&config("tok1", None)).unwrap();
        assert_eq!(
            c.scraper.base_url().as_deref(),
            Some("https://torrentio.strem.fun/torbox=tok1")
        );
        let before = clients(&c);

        c.apply(&config("tok2", None)).unwrap();
        let after = clients(&c);
        assert!(!same(&after.0, &before.0), "a new provider client");
        assert!(!same(&after.1, &before.1), "a new release search");
        assert_eq!(
            c.scraper.base_url().as_deref(),
            Some("https://torrentio.strem.fun/torbox=tok2")
        );

        let mut addon = config("tok2", None);
        addon.acquisition.scraper_addon_url = Some("https://addon.example/manifest.json".into());
        c.apply(&addon).unwrap();
        assert_eq!(
            c.scraper.base_url().as_deref(),
            Some("https://addon.example")
        );
        let with_addon = clients(&c);
        assert!(same(&with_addon.0, &after.0), "the token did not change");

        addon.provider = Some((ProviderKind::TorBox, "tok3".into()));
        c.apply(&addon).unwrap();
        let last = clients(&c);
        assert!(!same(&last.0, &with_addon.0), "a new provider client");
        assert!(
            same(&last.1, &with_addon.1),
            "the address holds no token, so the search is kept"
        );
    }

    /// An apply that changes nothing a client is built from keeps every client, so each keeps its
    /// rate limiter, caches and pacing.
    #[tokio::test]
    async fn a_save_of_an_unrelated_setting_keeps_every_client() {
        let old = config("tok1", Some("http://jellyfin:8096"));
        let c = Connections::new(&old).unwrap();
        let before = clients(&c);
        let mut new = old.clone();
        new.watchlist.removal_delay_secs = 1;
        new.upgrade.interval_secs = 0;
        new.acquisition.prefs.prefer_hdr = !new.acquisition.prefs.prefer_hdr;
        new.scan_interval_secs = 600;
        c.apply(&new).unwrap();
        let after = clients(&c);
        assert!(same(&after.0, &before.0), "the provider");
        assert!(same(&after.1, &before.1), "the release search");
        assert!(same(&after.2, &before.2), "the Jellyfin client");

        // A change of the search's interval, or of a Jellyfin value, rebuilds that client alone.
        new.acquisition.scraper_min_interval_ms = 5_000;
        new.jellyfin.as_mut().unwrap().mount_path = "/mnt".into();
        c.apply(&new).unwrap();
        let last = clients(&c);
        assert!(same(&last.0, &before.0), "the provider");
        assert!(!same(&last.1, &before.1), "the release search");
        assert!(!same(&last.2, &before.2), "the Jellyfin client");
    }

    /// The jobs need a provider and a TMDB key. The first check that finds either missing warns
    /// once, naming what is missing, and the first that finds both set again says so once.
    #[tokio::test]
    async fn the_change_to_not_ready_and_back_is_logged_once_each() {
        let mut empty = config("tb-secret-9", None);
        empty.provider = None;
        empty.tmdb_api_key = None;
        let c = Connections::new(&empty).unwrap();
        assert!(!c.ready());
        let logs = crate::test_log::capture(tracing::Level::INFO, || {
            for _ in 0..3 {
                assert!(!c.ready_to_run());
            }
        });
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert!(
            logs.contains("No debrid provider token and no TMDB key are set"),
            "{logs}"
        );

        let mut key_only = empty.clone();
        key_only.tmdb_api_key = Some("k".into());
        c.apply(&key_only).unwrap();
        assert!(!c.ready(), "a TMDB key alone is not enough");

        c.apply(&config("tb-secret-9", None)).unwrap();
        assert!(c.ready());
        let logs = crate::test_log::capture(tracing::Level::INFO, || {
            for _ in 0..3 {
                assert!(c.ready_to_run());
            }
        });
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains("INFO"), "{logs}");
        assert!(logs.contains("run again"), "{logs}");
        assert!(!logs.contains("tb-secret-9"), "{logs}");

        c.apply(&key_only).unwrap();
        let logs = crate::test_log::capture(tracing::Level::INFO, || {
            assert!(!c.ready_to_run());
            assert!(!c.ready_to_run());
        });
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert!(logs.contains("No debrid provider token is set"), "{logs}");
        assert_eq!(c.ready_checks(), 8);
    }

    /// The readiness warning follows what is missing: with nothing set it names both; once the
    /// token is set and the key is not, one line names the key alone; further checks in that state
    /// log nothing.
    #[tokio::test]
    async fn a_change_of_what_is_missing_is_logged_once() {
        let mut empty = config("tb-secret-9", None);
        empty.provider = None;
        empty.tmdb_api_key = None;
        let c = Connections::new(&empty).unwrap();
        let checks = |n: usize| {
            crate::test_log::capture(tracing::Level::INFO, || {
                for _ in 0..n {
                    assert!(!c.ready_to_run());
                }
            })
        };
        let logs = checks(2);
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(
            logs.contains("No debrid provider token and no TMDB key are set"),
            "{logs}"
        );

        let mut token_only = config("tb-secret-9", None);
        token_only.tmdb_api_key = None;
        c.apply(&token_only).unwrap();
        let logs = checks(3);
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("No TMDB key is set"), "{logs}");
        assert!(!logs.contains("tb-secret-9"), "{logs}");
        assert!(checks(2).is_empty(), "the same state logs nothing again");
    }

    /// The switch hands an account read to the client it holds, and with none fails at once with
    /// the error a resolve gives, counted as a refused call.
    #[tokio::test]
    async fn the_switch_hands_the_account_read_to_its_client_and_with_none_says_so() {
        let mock = MockProvider::default();
        *mock.account_id.lock().unwrap() = Some("5150".into());
        let provider = SwitchProvider::new(Some(Arc::new(mock)));
        assert_eq!(provider.account_id().await.unwrap(), "5150");
        provider.set(None);
        let e = provider.account_id().await.unwrap_err();
        assert!(is_no_provider(&e), "{e:?}");
        assert_eq!(provider.refused_calls(), 1);
    }

    use crate::test_loopback::{serve, serve_fn, Reply, Step};

    /// A token the account tests send.
    const TOKEN: &str = "test-token-a91f";

    /// The answer each provider gives its account read, holding the id `id`.
    fn account_answer(kind: ProviderKind, id: u64) -> String {
        match kind {
            ProviderKind::RealDebrid => {
                format!(r#"{{"id":{id},"username":"someone","email":"someone@example.com"}}"#)
            }
            ProviderKind::TorBox => format!(
                r#"{{"success":true,"error":null,"detail":"ok",
                    "data":{{"id":{id},"email":"someone@example.com"}}}}"#
            ),
        }
    }

    /// A base address nothing answers on: a server with no steps, which stops accepting at once.
    async fn closed_base() -> String {
        let server = serve(Vec::new(), None).await;
        server.base
    }

    /// Rule 12: the provider token's test reads the account and gives its id; a
    /// refused token (401, or 403) and an unreachable provider (a 503, or nothing listening) are
    /// told apart in the result's type, which holds nothing else.
    #[tokio::test]
    async fn test_debrid_gives_the_account_and_tells_a_refused_token_from_an_unreachable_provider()
    {
        for kind in [ProviderKind::RealDebrid, ProviderKind::TorBox] {
            let ok = serve_fn(move |_| Reply::json(200, account_answer(kind, 6_021_023))).await;
            assert_eq!(
                test_debrid_at(kind, TOKEN, &ok.base).await,
                Ok("6021023".to_string()),
                "{kind:?}"
            );
            for (status, failure) in [
                (401, ConnectionFailure::Refused),
                (403, ConnectionFailure::Refused),
                (503, ConnectionFailure::Unreachable),
            ] {
                let server = serve_fn(move |_| {
                    Reply::json(status, r#"{"error":"no","success":false,"data":null}"#)
                })
                .await;
                assert_eq!(
                    test_debrid_at(kind, TOKEN, &server.base).await,
                    Err(failure),
                    "{kind:?} {status}"
                );
            }
            assert_eq!(
                test_debrid_at(kind, TOKEN, &closed_base().await).await,
                Err(ConnectionFailure::Unreachable),
                "{kind:?}: nothing listening"
            );
            assert_eq!(
                test_debrid_at(kind, "bad\ntoken", &ok.base).await,
                Err(ConnectionFailure::Refused),
                "{kind:?}: a token no request can carry"
            );
        }
    }

    /// A provider that takes the connection and never answers fails the test as
    /// unreachable within [`TEST_BOUND`], not after a retry budget.
    #[tokio::test(start_paused = true)]
    async fn a_test_of_a_provider_that_never_answers_ends_within_the_bound() {
        for kind in [ProviderKind::RealDebrid, ProviderKind::TorBox] {
            let hang = serve(Vec::new(), Some(Step::HangUntilClosed)).await;
            let started = tokio::time::Instant::now();
            assert_eq!(
                test_debrid_at(kind, TOKEN, &hang.base).await,
                Err(ConnectionFailure::Unreachable),
                "{kind:?}"
            );
            assert!(
                started.elapsed() <= TEST_BOUND,
                "{kind:?}: {:?}",
                started.elapsed()
            );
        }
    }

    /// Rule 12 for TMDB: the key's test makes one request that needs the key; TMDB's 401 is a
    /// refusal, its 503 unreachable, and a blank key is refused without a request.
    #[tokio::test]
    async fn test_tmdb_tells_a_refused_key_from_an_unreachable_tmdb() {
        use crate::test_loopback::routes;
        let tmdb = routes::spawn(vec![
            (
                "/authentication?api_key=good-key",
                routes::Reply::json(r#"{"success":true,"status_code":1}"#),
            ),
            (
                "/authentication?api_key=busy-key",
                routes::Reply::status(503).header("Retry-After", "0"),
            ),
            (
                "/authentication?api_key=bad-key",
                routes::Reply::status(401),
            ),
        ])
        .await;
        assert_eq!(test_tmdb_at("good-key", &tmdb.base_url).await, Ok(()));
        assert_eq!(
            test_tmdb_at("bad-key", &tmdb.base_url).await,
            Err(ConnectionFailure::Refused)
        );
        assert_eq!(
            test_tmdb_at("busy-key", &tmdb.base_url).await,
            Err(ConnectionFailure::Unreachable)
        );
        let before = tmdb.requests().len();
        assert_eq!(
            test_tmdb_at("  ", &tmdb.base_url).await,
            Err(ConnectionFailure::Refused)
        );
        assert_eq!(tmdb.requests().len(), before, "a blank key sends nothing");
        assert_eq!(tmdb.hits("/authentication"), before);
    }

    /// The Jellyfin answers a connection test reads: the users and the server's information.
    fn jellyfin_answer(req: &str) -> Reply {
        if req.starts_with("GET /Users ") {
            Reply::json(200, r#"[{"Name":"alice","Id":"jf1"}]"#)
        } else if req.starts_with("GET /System/Info ") {
            Reply::json(
                200,
                r#"{"ServerName":"home","Id":"0123456789abcdef0123456789abcdef"}"#,
            )
        } else {
            Reply::json(404, "{}")
        }
    }

    /// Rule 12 for Jellyfin: the test reads the users, then the server's id, with GET requests
    /// only and never a sign-in; a refused key and an address it cannot be built from are
    /// refusals.
    #[tokio::test]
    async fn test_jellyfin_reads_the_users_and_the_server_id_with_gets_only() {
        let server = serve_fn(jellyfin_answer).await;
        assert_eq!(
            test_jellyfin(&server.base, "jf-key", "/media")
                .await
                .map(|info| info.id),
            Ok("0123456789abcdef0123456789abcdef".to_string())
        );
        let heads = server.heads();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(heads[0].starts_with("GET /Users "), "{}", heads[0]);
        assert!(heads[1].starts_with("GET /System/Info "), "{}", heads[1]);
        assert!(heads.iter().all(|h| !h.contains("AuthenticateByName")));

        let refusing = serve(Vec::new(), Some(Step::status(401))).await;
        assert_eq!(
            test_jellyfin(&refusing.base, "jf-key", "/media").await,
            Err(ConnectionFailure::Refused)
        );
        assert_eq!(
            test_jellyfin("jfadmin:pa55word@home.lan:8096", "jf-key", "/media").await,
            Err(ConnectionFailure::Refused),
            "an address no client can be built from"
        );
    }

    /// A Jellyfin server that answers 502 to every read, or that nothing listens for, could not be
    /// reached: the read's retries run, and the test still ends within the bound.
    #[tokio::test(start_paused = true)]
    async fn test_jellyfin_tells_an_unreachable_server_and_ends_within_the_bound() {
        let down = serve(Vec::new(), Some(Step::status(502))).await;
        let closed = closed_base().await;
        let hang = serve(Vec::new(), Some(Step::HangUntilClosed)).await;
        for base in [down.base.clone(), closed, hang.base.clone()] {
            let started = tokio::time::Instant::now();
            assert_eq!(
                test_jellyfin(&base, "jf-key", "/media").await,
                Err(ConnectionFailure::Unreachable)
            );
            assert!(started.elapsed() <= TEST_BOUND, "{:?}", started.elapsed());
        }
    }

    fn hashes(hashes: &[&str]) -> Vec<String> {
        hashes.iter().map(|h| h.to_string()).collect()
    }

    /// The ruling's edges: none owned is `Empty`; exactly half listed is not held; one more than
    /// half is; hashes that differ only in case are the same hash; a listing's repeats count once;
    /// a record that does not decode counts as a copy not held, and alone is not `Empty`.
    #[test]
    fn the_new_account_holds_the_library_when_it_lists_more_than_half_of_its_copies() {
        let owned = hashes(&["aa", "bb", "cc", "dd"]);
        assert_eq!(
            library_in_listing(&[], 0, &hashes(&["aa"])),
            LibraryIn::Empty
        );
        assert_eq!(
            library_in_listing(&owned, 0, &hashes(&["aa", "bb", "zz"])),
            LibraryIn::NotHeldByNewAccount,
            "exactly half"
        );
        assert_eq!(
            library_in_listing(&owned, 0, &hashes(&["aa", "bb", "cc"])),
            LibraryIn::HeldByNewAccount,
            "one more than half"
        );
        assert_eq!(
            library_in_listing(&owned, 0, &hashes(&["AA", "Bb", "cC"])),
            LibraryIn::HeldByNewAccount,
            "case does not matter"
        );
        assert_eq!(
            library_in_listing(&owned, 0, &hashes(&["aa", "aa", "AA", "bb"])),
            LibraryIn::NotHeldByNewAccount,
            "a repeat counts once"
        );
        assert_eq!(
            library_in_listing(&owned, 0, &[]),
            LibraryIn::NotHeldByNewAccount
        );
        assert_eq!(
            library_in_listing(&owned, 2, &hashes(&["aa", "bb", "cc"])),
            LibraryIn::NotHeldByNewAccount,
            "three held of six copies"
        );
        assert_eq!(
            library_in_listing(&owned, 1, &hashes(&["aa", "bb", "cc"])),
            LibraryIn::HeldByNewAccount,
            "three held of five copies"
        );
        assert_eq!(
            library_in_listing(&[], 1, &hashes(&["aa"])),
            LibraryIn::NotHeldByNewAccount,
            "a library of one unreadable copy is not empty"
        );
    }

    /// An owned record for `hash`.
    async fn own(store: &Store, hash: &str) {
        let record = crate::store::OwnedRecord {
            request: crate::store::AcquireRequest {
                imdb_id: "tt0000001".into(),
                tmdb_id: 1,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: None,
                metadata: crate::vfs::MediaMetadata {
                    title: "Film".into(),
                    year: Some("2001".into()),
                    media_type: crate::vfs::MediaType::Movie,
                    external_id: Some("tmdb:1".into()),
                },
            },
            provenance: crate::store::Provenance { entries: vec![] },
            added_at: 0,
            status: crate::store::OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        store.put_owned(hash.to_string(), record).await.unwrap();
    }

    /// C-M4 of the final review: right after a switch the library holds no copy and its releases
    /// wait in the move. Those count as the library's copies: the new token's account is listed
    /// against them, so an account that holds them is the same account and one that does not is
    /// another.
    #[tokio::test]
    async fn library_in_counts_the_releases_a_move_waits_for_as_copies() {
        let store = Store::in_memory();
        let listing = serve_fn(|req| {
            let body = if req.contains("offset=0") {
                r#"{"success":true,"data":[
                    {"id":1,"hash":"AAAA","name":"a","download_finished":true,"files":[]}]}"#
            } else {
                r#"{"success":true,"data":[]}"#
            };
            Reply::json(200, body)
        })
        .await;
        let item = |hash: &str| crate::account_move::MoveItem {
            hash: hash.into(),
            ..Default::default()
        };
        let waiting = |hashes: &[&str]| crate::account_move::MoveState {
            waiting: hashes.iter().map(|h| item(h)).collect(),
            ..Default::default()
        };
        let kind = ProviderKind::TorBox;
        crate::account_move::save_state(&store, &waiting(&["aaaa"]))
            .await
            .unwrap();
        assert_eq!(
            library_in_at(&store, kind, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::HeldByNewAccount
        );
        crate::account_move::save_state(&store, &waiting(&["aaaa", "bbbb"]))
            .await
            .unwrap();
        assert_eq!(
            library_in_at(&store, kind, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::NotHeldByNewAccount
        );
    }

    /// `library_in` lists the new token's account only when the library holds a copy, and rules
    /// on what that listing holds; a listing the provider refuses is a refusal, kept apart from a
    /// store error.
    #[tokio::test]
    async fn library_in_lists_the_new_account_against_the_owned_records() {
        let store = Store::in_memory();
        // TorBox's `mylist`: two torrents on the first page, then the empty page that ends it.
        let listing = serve_fn(|req| {
            let body = if req.contains("offset=0") {
                r#"{"success":true,"data":[
                    {"id":1,"hash":"AAAA","name":"a","download_finished":true,"files":[]},
                    {"id":2,"hash":"bbbb","name":"b","download_finished":true,"files":[]}]}"#
            } else {
                r#"{"success":true,"data":[]}"#
            };
            Reply::json(200, body)
        })
        .await;
        let kind = ProviderKind::TorBox;
        assert_eq!(
            library_in_at(&store, kind, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::Empty
        );
        assert!(listing.heads().is_empty(), "an empty library lists nothing");

        own(&store, "aaaa").await;
        own(&store, "bbbb").await;
        own(&store, "cccc").await;
        assert_eq!(
            library_in_at(&store, kind, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::HeldByNewAccount
        );
        own(&store, "dddd").await;
        assert_eq!(
            library_in_at(&store, kind, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::NotHeldByNewAccount
        );

        let refusing = serve_fn(|_| Reply::json(401, r#"{"success":false,"data":null}"#)).await;
        let e = library_in_at(&store, kind, TOKEN, &refusing.base)
            .await
            .unwrap_err();
        assert!(
            matches!(e, AppError::Connection(ConnectionFailure::Refused)),
            "{e:?}"
        );
        let e = library_in_at(&store, kind, TOKEN, &closed_base().await)
            .await
            .unwrap_err();
        assert!(
            matches!(e, AppError::Connection(ConnectionFailure::Unreachable)),
            "{e:?}"
        );
    }

    /// TorBox's first `mylist` page holding the torrents `AAAA` and `bbbb`.
    const TWO_TORRENTS: &str = r#"{"success":true,"data":[
        {"id":1,"hash":"AAAA","name":"a","download_finished":true,"files":[]},
        {"id":2,"hash":"bbbb","name":"b","download_finished":true,"files":[]}]}"#;

    /// TorBox's empty `mylist` page.
    const NO_TORRENTS: &str = r#"{"success":true,"data":[]}"#;

    /// A store whose library holds the copies `aaaa`, `bbbb` and `cccc`.
    async fn three_copies() -> Store {
        let store = Store::in_memory();
        for hash in ["aaaa", "bbbb", "cccc"] {
            own(&store, hash).await;
        }
        store
    }

    /// A loopback server that answers each request with what `respond` builds from it, the first
    /// one only after `delay`.
    async fn serve_late(
        delay: Duration,
        respond: impl Fn(&str) -> Reply + Send + 'static,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut first = true;
            while let Ok((mut sock, _)) = listener.accept().await {
                let req = crate::test_loopback::read_request(&mut sock).await;
                if std::mem::take(&mut first) {
                    tokio::time::sleep(delay).await;
                }
                crate::test_loopback::write_reply(&mut sock, &respond(&req)).await;
            }
        });
        base
    }

    /// `library_in` has a bound of its own, longer than the connection tests', since a large
    /// account takes a while to list: a listing that answers after 20 s is read, and one that never
    /// answers is unreachable once [`LIBRARY_IN_BOUND`] has passed.
    #[tokio::test(start_paused = true)]
    async fn library_in_waits_for_a_slow_listing_up_to_its_own_bound() {
        assert_eq!(LIBRARY_IN_BOUND, Duration::from_secs(60));
        let store = three_copies().await;
        let slow = serve_late(Duration::from_secs(20), |req| {
            let body = if req.contains("offset=0") {
                TWO_TORRENTS
            } else {
                NO_TORRENTS
            };
            Reply::json(200, body)
        })
        .await;
        assert_eq!(
            library_in_at(&store, ProviderKind::TorBox, TOKEN, &slow)
                .await
                .unwrap(),
            LibraryIn::HeldByNewAccount
        );

        let hang = serve(Vec::new(), Some(Step::HangUntilClosed)).await;
        let started = tokio::time::Instant::now();
        let e = library_in_at(&store, ProviderKind::TorBox, TOKEN, &hang.base)
            .await
            .unwrap_err();
        assert!(
            matches!(e, AppError::Connection(ConnectionFailure::Unreachable)),
            "{e:?}"
        );
        assert!(
            started.elapsed() <= LIBRARY_IN_BOUND,
            "{:?}",
            started.elapsed()
        );
    }

    /// An empty listing over a library that holds copies is listed once more before it is
    /// believed, since a provider can answer a spurious empty listing: here the second listing
    /// holds the copies. Two empty listings in a row (a new account) are not held.
    #[tokio::test]
    async fn an_empty_listing_over_a_library_with_copies_is_listed_once_more() {
        let store = three_copies().await;
        let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = listings.clone();
        let late = serve_fn(move |req| {
            let first_page = req.contains("offset=0");
            let body = if first_page && seen.fetch_add(1, Ordering::SeqCst) > 0 {
                TWO_TORRENTS
            } else {
                NO_TORRENTS
            };
            Reply::json(200, body)
        })
        .await;
        assert_eq!(
            library_in_at(&store, ProviderKind::TorBox, TOKEN, &late.base)
                .await
                .unwrap(),
            LibraryIn::HeldByNewAccount
        );
        assert_eq!(listings.load(Ordering::SeqCst), 2, "listed twice");

        let empty = serve_fn(|_| Reply::json(200, NO_TORRENTS)).await;
        assert_eq!(
            library_in_at(&store, ProviderKind::TorBox, TOKEN, &empty.base)
                .await
                .unwrap(),
            LibraryIn::NotHeldByNewAccount
        );
        assert_eq!(
            empty.heads().len(),
            2,
            "two listings of one empty page each"
        );
    }

    /// `Store::has_owned` decides whether the library is empty, so a library whose only record
    /// does not decode is listed, and that record counts as a copy the new account does not hold,
    /// even when the listing holds its hash.
    #[tokio::test]
    async fn a_record_that_does_not_decode_is_a_copy_the_new_account_does_not_hold() {
        let store = Store::in_memory();
        store.put_raw_owned_row("aaaa", b"not an owned record");
        let listing = serve_fn(|req| {
            let body = if req.contains("offset=0") {
                TWO_TORRENTS
            } else {
                NO_TORRENTS
            };
            Reply::json(200, body)
        })
        .await;
        assert_eq!(
            library_in_at(&store, ProviderKind::TorBox, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::NotHeldByNewAccount
        );
        own(&store, "bbbb").await;
        own(&store, "eeee").await;
        assert_eq!(
            library_in_at(&store, ProviderKind::TorBox, TOKEN, &listing.base)
                .await
                .unwrap(),
            LibraryIn::NotHeldByNewAccount,
            "one held of three"
        );
    }

    /// A blank token, key or address is refused without a request, by every connection test.
    #[tokio::test]
    async fn a_blank_token_key_or_address_is_refused_without_a_request() {
        let server = serve_fn(|_| Reply::json(200, "{}")).await;
        for kind in [ProviderKind::RealDebrid, ProviderKind::TorBox] {
            for blank in ["", "   "] {
                assert_eq!(
                    test_debrid_at(kind, blank, &server.base).await,
                    Err(ConnectionFailure::Refused),
                    "{kind:?} {blank:?}"
                );
            }
        }
        for blank in ["", "  "] {
            assert_eq!(
                test_tmdb_at(blank, &server.base).await,
                Err(ConnectionFailure::Refused)
            );
            assert_eq!(
                test_jellyfin(&server.base, blank, "/media").await,
                Err(ConnectionFailure::Refused),
                "a blank key"
            );
            assert_eq!(
                test_jellyfin(blank, "jf-key", "/media").await,
                Err(ConnectionFailure::Refused),
                "a blank address"
            );
        }
        assert!(server.heads().is_empty(), "{:?}", server.heads());
    }

    /// A value pasted with spaces or a line break around it is tested as it is saved, trimmed: the
    /// token, the TMDB key and Jellyfin's address and key each pass their test, and each request
    /// carries the trimmed value.
    #[tokio::test]
    async fn a_value_is_tested_trimmed_as_a_save_stores_it() {
        for kind in [ProviderKind::RealDebrid, ProviderKind::TorBox] {
            let ok = serve_fn(move |_| Reply::json(200, account_answer(kind, 77))).await;
            assert_eq!(
                test_debrid_at(kind, &format!(" {TOKEN}\r\n"), &ok.base).await,
                Ok("77".to_string()),
                "{kind:?}"
            );
            let head = &ok.heads()[0];
            assert!(
                head.contains(&format!("Bearer {TOKEN}\r\n")),
                "{kind:?}: {head}"
            );
        }

        use crate::test_loopback::routes;
        let tmdb = routes::spawn(vec![(
            "/authentication?api_key=good-key",
            routes::Reply::json(r#"{"success":true,"status_code":1}"#),
        )])
        .await;
        assert_eq!(test_tmdb_at(" good-key\n", &tmdb.base_url).await, Ok(()));

        let jellyfin = serve_fn(jellyfin_answer).await;
        assert_eq!(
            test_jellyfin(&format!(" {} ", jellyfin.base), " jf-key\n", " /media ")
                .await
                .map(|info| info.id),
            Ok("0123456789abcdef0123456789abcdef".to_string())
        );
        assert!(
            jellyfin.heads()[0].contains("Token=\"jf-key\""),
            "{:?}",
            jellyfin.heads()
        );
    }

    /// Connections a test points at loopback servers send there everything they build for the
    /// provider and TMDB: a token's test, the listing of its account, the TMDB key's test, and the
    /// provider client a save puts in place. Nothing reaches a real host.
    #[tokio::test]
    async fn connections_sent_to_a_loopback_build_and_test_there() {
        let provider = serve_fn(|req| {
            if req.starts_with("GET /user/me ") {
                Reply::json(200, account_answer(ProviderKind::TorBox, 4242))
            } else if req.contains("offset=0") {
                Reply::json(200, TWO_TORRENTS)
            } else {
                Reply::json(200, NO_TORRENTS)
            }
        })
        .await;
        use crate::test_loopback::routes;
        let tmdb = routes::spawn(vec![(
            "/authentication?api_key=new-key",
            routes::Reply::json(r#"{"success":true,"status_code":1}"#),
        )])
        .await;
        let c = Connections::new(&config("tok1", None)).unwrap();
        c.send_to(Some(&provider.base), Some(&tmdb.base_url));

        assert_eq!(
            c.test_debrid(ProviderKind::TorBox, "tok2").await,
            Ok("4242".to_string())
        );
        assert_eq!(c.test_tmdb("new-key").await, Ok(()));
        let store = three_copies().await;
        assert_eq!(
            c.library_in(&store, ProviderKind::TorBox, "tok2")
                .await
                .unwrap(),
            LibraryIn::HeldByNewAccount
        );
        c.apply(&config("tok2", None)).unwrap();
        let listed = c.provider.get_torrents().await.unwrap();
        assert_eq!(listed.len(), 2);
        let heads = provider.heads();
        assert!(
            heads.iter().all(|h| h.contains("Bearer tok2\r\n")),
            "{heads:?}"
        );
        let reads = |path: &str| heads.iter().filter(|h| h.contains(path)).count();
        assert_eq!(reads("GET /user/me "), 1, "{heads:?}");
        assert!(
            reads("/torrents/mylist") >= 2,
            "the test's listing and the saved client's: {heads:?}"
        );
        assert_eq!(tmdb.hits("/authentication"), 1);
    }

    /// A test app's connections hold the clients it is given, so the jobs find them ready.
    #[tokio::test]
    async fn connections_over_given_clients_hold_them() {
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let c = Connections::with_clients(
            &config("tb", None),
            Some(provider.clone()),
            Arc::new(TmdbClient::offline().await),
            None,
            None,
        );
        assert!(same(&c.provider.get(), &Some(provider)));
        assert!(c.ready());
    }

    /// The release search inputs of each kind: none set; an address the settings give; the
    /// address cleared, so Torrentio's own for the token; a proxy beside an address; and an
    /// address no client can be built from.
    fn search_inputs() -> Vec<Option<SearchInputs>> {
        let at = |base_url: String, proxy: Option<&str>| {
            Some(SearchInputs {
                base_url,
                proxy: proxy.map(str::to_string),
                min_interval_ms: 1_000,
            })
        };
        let torrentio =
            crate::scraper::search_base_url(None, Some((ProviderKind::TorBox, TOKEN))).unwrap();
        vec![
            None,
            at("https://addon.example".into(), None),
            at(torrentio, None),
            at(
                "https://addon.example".into(),
                Some("http://proxy.lan:3128"),
            ),
            at("ftp://addon.example".into(), None),
        ]
    }

    /// With no release search sent elsewhere, `Endpoints::search` builds the client
    /// `search_client` builds, for every kind of input. The addresses are compared, never shown:
    /// Torrentio's holds the token.
    #[test]
    fn without_a_redirect_the_release_search_is_the_one_its_inputs_give() {
        for (i, inputs) in search_inputs().into_iter().enumerate() {
            match (Endpoints::default().search(&inputs), search_client(&inputs)) {
                (Ok(ours), Ok(theirs)) => {
                    let (ours, theirs) = (
                        ours.and_then(|c| c.base_url()),
                        theirs.and_then(|c| c.base_url()),
                    );
                    assert!(ours == theirs, "input {i}: the clients' addresses differ");
                }
                (Err(_), Err(_)) => {}
                _ => panic!("input {i}: one built a client and the other refused"),
            }
        }
    }

    /// With the release search sent to a loopback server, `Endpoints::search` builds its client
    /// at that server for every input that asks for one, also when the address was cleared, and
    /// keeps what the inputs ask for: the proxy, which every request goes through, and the
    /// interval between two searches.
    #[tokio::test]
    async fn a_redirected_release_search_keeps_its_proxy_and_its_interval() {
        let answer = || Reply::json(200, r#"{"streams":[]}"#);
        let (stub, proxy) = (
            serve_fn(move |_| answer()).await,
            serve_fn(move |_| answer()).await,
        );
        let at = Endpoints {
            search: Some(stub.base.clone()),
            ..Endpoints::default()
        };
        for (i, inputs) in search_inputs().into_iter().enumerate().take(4) {
            let built = at.search(&inputs).unwrap();
            match inputs {
                None => assert!(built.is_none(), "input {i}"),
                Some(_) => assert!(
                    built.and_then(|c| c.base_url()).as_deref() == Some(stub.base.as_str()),
                    "input {i}: the client is not at the loopback server"
                ),
            }
        }

        let torrentio =
            crate::scraper::search_base_url(None, Some((ProviderKind::TorBox, TOKEN))).unwrap();
        let client = at
            .search(&Some(SearchInputs {
                base_url: torrentio,
                proxy: Some(proxy.base.clone()),
                min_interval_ms: 3_000,
            }))
            .unwrap()
            .unwrap();
        let started = tokio::time::Instant::now();
        for imdb in ["tt0000001", "tt0000002"] {
            client
                .find(imdb, MediaKind::Movie, None, None)
                .await
                .unwrap();
        }
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(2_500),
            "the second search waited {took:?}, not the 3,000 ms asked for"
        );
        assert!(stub.heads().is_empty(), "a search went round the proxy");
        let through = proxy.heads();
        assert_eq!(through.len(), 2);
        for (head, imdb) in through.iter().zip(["tt0000001", "tt0000002"]) {
            let line = format!("GET {}/stream/movie/{imdb}.json ", stub.base);
            assert!(head.starts_with(&line), "{head}");
        }
    }

    /// `send_search_to` sends the release search a save builds to the loopback server, and a later
    /// `send_to` keeps it there.
    #[tokio::test]
    async fn send_search_to_sends_every_release_search_a_save_builds_to_loopback() {
        let c = Connections::with_clients(
            &config("tb", None),
            None,
            Arc::new(TmdbClient::offline().await),
            None,
            None,
        );
        c.send_search_to(Some("http://127.0.0.1:9"));
        c.send_to(Some("http://127.0.0.1:9"), Some("http://127.0.0.1:9"));
        let mut cleared = config("tb", None);
        cleared.acquisition.scraper_addon_url = None;
        cleared.acquisition.scraper_min_interval_ms = 1_234;
        c.apply(&cleared).unwrap();
        assert!(
            c.scraper.base_url().as_deref() == Some("http://127.0.0.1:9"),
            "the release search is not at the loopback server"
        );
    }
}
