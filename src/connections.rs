//! The service's four connections: the debrid provider, TMDB, Jellyfin and the release search.
//! Each is held in a holder whose client can be replaced while the service runs
//! ([`Connections::build`], [`Connections::swap`]), and each holder may hold none.
//!
//! A call asks its holder for the client at that moment and keeps that client to the call's end, so
//! a call in flight finishes on the client it started with (rule 20 of the settings design) and the
//! next call goes to the client set most recently. The lock on a holder is never held across an
//! `.await`. With no client, a call fails at once, without touching the network, with an error that
//! says what is not set and holds no secret.

use crate::config::{Config, JellyfinConfig};
use crate::error::AppError;
use crate::jellyfin_client::JellyfinClient;
use crate::provider::{DebridProvider, FileLocator, ProviderKind};
use crate::rd_client::{AddMagnetResponse, RealDebridClient, Torrent, TorrentInfo};
use crate::release::RawCandidate;
use crate::scraper::{MediaKind, Scraper, TorrentioScraper};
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

    /// Hand the next calls to `client`, or to none.
    pub(crate) fn set(&self, client: Option<Arc<dyn DebridProvider>>) {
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
    /// The clients `config` needs that differ from those `built` describes, built.
    fn new(built: &Inputs, config: &Config) -> Result<Self, AppError> {
        let inputs = Inputs::of(config);
        let provider = if inputs.provider == built.provider {
            Change::Keep
        } else {
            Change::Put(provider_client(&inputs.provider)?)
        };
        let search = if inputs.search == built.search {
            Change::Keep
        } else {
            Change::Put(search_client(&inputs.search)?)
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

/// The provider client for `provider`, or none.
fn provider_client(
    provider: &Option<(ProviderKind, String)>,
) -> Result<Option<Arc<dyn DebridProvider>>, AppError> {
    let Some((kind, token)) = provider else {
        return Ok(None);
    };
    let client: Arc<dyn DebridProvider> = match kind {
        ProviderKind::RealDebrid => Arc::new(RealDebridClient::new(token.clone())?),
        ProviderKind::TorBox => Arc::new(TorBoxClient::new(token.clone())?),
    };
    Ok(Some(client))
}

/// The release search `search` describes, or none.
/// Its own HTTP client, so a proxy applies to the release search's traffic only, never to the CDN
/// reads, TMDB or the provider. A proxy address that is not http(s) is the error
/// (`scraper::build_http_client`, whose message omits the address).
fn search_client(search: &Option<SearchInputs>) -> Result<Option<Arc<dyn Scraper>>, AppError> {
    let Some(search) = search else {
        return Ok(None);
    };
    let http = crate::scraper::build_http_client(search.proxy.as_deref())?;
    let client = TorrentioScraper::from_base_url(search.base_url.clone(), http)
        .with_min_interval(Duration::from_millis(search.min_interval_ms));
    Ok(Some(Arc::new(client)))
}

/// The Jellyfin client for `jellyfin`, or none. A value the client refuses is an
/// `AppError::Config` with its reason, which names no key.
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
    /// Taken by `AppState::apply_settings` from its build to its configuration set, so two saves
    /// never interleave.
    pub(crate) saves: tokio::sync::Mutex<()>,
    /// How many times a job asked [`Connections::ready_to_run`].
    #[cfg(test)]
    ready_checks: std::sync::atomic::AtomicUsize,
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
        let provider = provider_client(&inputs.provider).unwrap_or_else(|e| {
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
            saves: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            ready_checks: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn lock_built(&self) -> std::sync::MutexGuard<'_, Inputs> {
        self.built.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// [`Self::build`] then [`Self::swap`], for the tests, under one hold of the record of what
    /// the clients were built from. The service changes its connections through
    /// `AppState::apply_settings`, which holds [`Self::saves`] across both.
    #[cfg(test)]
    pub(crate) fn apply(&self, config: &Config) -> Result<(), AppError> {
        let mut built = self.lock_built();
        let replacement = Replacement::new(&built, config)?;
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
    /// of its three values changes. The TMDB key is set in place. `AppState::apply_settings` saves
    /// the record between this and [`Self::swap`], holding [`Self::saves`] across both, so no
    /// other save comes between them.
    pub(crate) fn build(&self, config: &Config) -> Result<Replacement, AppError> {
        Replacement::new(&self.lock_built(), config)
    }

    /// Put `replacement`'s clients in place. A call in flight finishes on the client it started
    /// with. The jobs learn of the change from the configuration's next `ConfigHandle::set`, which
    /// `AppState::apply_settings` makes once the clients are in place.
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
}
