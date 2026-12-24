use crate::acquire::AcquisitionEngine;
use crate::cinemeta::CinemetaClient;
use crate::config::{ConfigHandle, EnvOnly};
use crate::connections::{Connections, JellyfinHolder, SavesGuard};
use crate::error::AppError;
use crate::provider::DebridProvider;
use crate::repair::RepairManager;
use crate::scraper::{NumberedScraper, Scraper};
use crate::settings::Settings;
use crate::store::Store;
use crate::tmdb_client::TmdbClient;
use crate::vfs::DebridVfs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, info};

/// What a save of the settings record is, in [`crate::account_move::in_own_task`]'s error line.
const SETTINGS_SAVE: &str = "save of the settings";

/// What [`AppState::record_identity`]'s write is, in the same error line.
const IDENTITY_RECORD: &str = "record of a connection's identity";

/// Why [`AppState::change_settings`] saved nothing.
#[derive(Debug)]
pub enum SettingsNotChanged<R> {
    /// The change refused the record as it was stored.
    Refused(R),
    /// The record could not be read or saved, or a client could not be built from it.
    Failed(AppError),
}

/// How far the first read of the library has got, for setup's library step (rule 25 of the
/// settings design). The scan loop sets it (`tasks::scan_tick`), and a switch to another debrid
/// account starts it again ([`AppState::account_changed`]). It is kept in memory, so a process
/// that starts again reads the library again.
#[derive(Debug, Default)]
pub struct FirstScan {
    /// Set by the first tick that listed the account, tried to identify everything the listing
    /// holds and ran the account mirror.
    pub done: AtomicBool,
    /// How many of the torrents the library shows from the listing have been checked so far: the
    /// ones identified before the read, and each the read has tried to identify since, whether
    /// TMDB named it or not.
    pub checked: AtomicUsize,
    /// How many torrents the library shows from the listing.
    pub total: AtomicUsize,
    /// Set when the last tick's listing failed, and cleared by the next listing that works.
    pub failed: AtomicBool,
}

impl FirstScan {
    /// Whether the first read is done.
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// Whether the last tick's listing failed.
    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    /// `(checked, total)`.
    pub fn progress(&self) -> (usize, usize) {
        (
            self.checked.load(Ordering::SeqCst),
            self.total.load(Ordering::SeqCst),
        )
    }

    /// Start the first read again: not done, nothing counted and nothing failed.
    pub fn restart(&self) {
        self.done.store(false, Ordering::SeqCst);
        self.checked.store(0, Ordering::SeqCst);
        self.total.store(0, Ordering::SeqCst);
        self.failed.store(false, Ordering::SeqCst);
    }
}

/// What [`AppState::build_settings`] builds for a save: the configuration the record gives and the
/// clients whose values changed, put in place by [`AppState::put_built`].
pub(crate) struct BuiltSettings {
    config: crate::config::Config,
    replacement: crate::connections::Replacement,
}

/// Shared application state, constructed once at startup and cloned (cheaply —
/// every field is an `Arc`/handle) into the background tasks spawned by the
/// scheduler. Future phases (web UI) hang their handles off this struct.
#[derive(Clone)]
pub struct AppState {
    /// The debrid provider: the connections' holder (`Connections::provider`), so each call goes
    /// to the client set when it starts.
    pub provider: Arc<dyn DebridProvider>,
    /// TMDB: the connections' client (`Connections::tmdb`), whose key can be replaced in place.
    pub tmdb_client: Arc<TmdbClient>,
    /// Cinemeta: one client for the life of the process. No setting names it, so a save replaces
    /// nothing here.
    pub cinemeta: Arc<CinemetaClient>,
    pub vfs: Arc<RwLock<DebridVfs>>,
    pub store: Store,
    pub repair_manager: Arc<RepairManager>,
    /// The running configuration. A job reads it once at the start of each run.
    pub config: ConfigHandle,
    /// The four connections, whose clients a save of the settings record replaces
    /// ([`AppState::change_settings`]).
    pub connections: Arc<Connections>,
    /// The values that stay in the environment, without the password reset, which each save of the
    /// settings record builds the new configuration with ([`AppState::build_settings`]).
    pub env: Arc<EnvOnly>,
    /// The Jellyfin holder (`Connections::jellyfin`): a caller takes the client it holds at that
    /// moment with `get`, and finds none while Jellyfin is not set.
    pub jellyfin_client: JellyfinHolder,
    pub http_client: reqwest::Client,
    /// The release search: the connections' holder (`Connections::scraper`), behind the translation
    /// of each episode into the search's number ([`NumberedScraper`]). The engine has the same one,
    /// so every search names an episode by TMDB's number.
    pub scraper: Arc<dyn Scraper>,
    pub engine: Arc<AcquisitionEngine>,
    /// Proxy read-activity tracker (SP3) — stamped by `dav_fs` reads; read by every idle-gated
    /// destructive pass (the upgrade engine's `torrents_idle`, and `all_idle` for dedup removals,
    /// `execute_remove`, the scan loop's same-hash duplicate deletion and selection repoints).
    pub read_activity: Arc<crate::read_activity::ReadActivity>,
    /// Runs the reconcile job and the episode monitor early (`scheduler::periodic_or_nudged`).
    /// Each job subscribes; a nudge is `send_modify(|n| *n = n.wrapping_add(1))`. [`Self::build`]
    /// takes it from the engine (`AcquisitionEngine::reconcile_nudge`), so the nudge `observe`
    /// sends reaches the jobs; a test `AppState` built by hand has a channel of its own.
    pub reconcile_nudge: tokio::sync::watch::Sender<u64>,
    /// Runs the pick job early (`picking::run_once`, on `scheduler::periodic_or_nudged`): a pick
    /// request sends it, `observe` once a pick it checked has passed, and the reconcile job at the
    /// end of each run. [`Self::build`] takes it from the engine
    /// (`AcquisitionEngine::pick_nudge`), as `reconcile_nudge`.
    pub pick_nudge: tokio::sync::watch::Sender<u64>,
    /// Runs the scan loop's next tick at once, and the account move's next run, as
    /// `reconcile_nudge` runs the watchlist jobs. A switch to another debrid account nudges it.
    pub scan_nudge: tokio::sync::watch::Sender<u64>,
    /// Held for reading by every run that reads the debrid account and then writes records or
    /// sends deletes, and for writing by a switch to another account (`account_move::RunGate`).
    pub run_gate: Arc<crate::account_move::RunGate>,
    /// The same gate for the Jellyfin server: held for reading by every run that reads the server
    /// and then writes the store, or reads the store and then writes the server, and for writing
    /// by a move to another server (`jellyfin_move::move_to_server`), so no run that read one
    /// server writes after the switch to another.
    pub jellyfin_gate: Arc<crate::account_move::RunGate>,
    /// Held while a pass judges which torrents are redundant because other torrents serve their
    /// titles, and deletes them (ruling 27): by dedup (`tasks::dedup_owned`) from its read of the
    /// records to its last delete, by an upgrade's swap (`upgrade::apply_upgrade`, from before
    /// its read re-check to the swap's last delete) and by consolidation
    /// (`upgrade::consolidate_show_seasons`, from before a season's post-stage read check to its
    /// prune's last delete). Each prune reads what it judges on inside it (the records, and for a
    /// show's pack its slots and the show's other copies), so no holder deletes the torrent
    /// another's judgement rests on, and each reads after the other's deletes. Taken after
    /// `run_gate`, never before.
    pub redundant_removal: Arc<tokio::sync::Mutex<()>>,
    /// Unix time of the last accepted event, 0 for none: the last one from Jellyfin's Webhook
    /// plugin that `jellyfin_sync::apply_event` applied. The Jellyfin job reads it to back its full
    /// read off to hourly while events arrive (`jellyfin_sync::full_read_due`). Kept in memory, so
    /// a restart starts with none.
    pub jellyfin_events: Arc<std::sync::atomic::AtomicU64>,
    /// The end of the day after a changed setting that dedup last said it waits for
    /// (`tasks::dedup_owned`), in Unix time, 0 for none: it says each one once and not on every
    /// scan. Kept in memory, so a restart says it again.
    pub dedup_wait_said: Arc<std::sync::atomic::AtomicU64>,
    /// How far the first read of the library has got ([`FirstScan`]).
    pub first_scan: Arc<FirstScan>,
    /// The moved variables the environment sets (`settings::env_set`), read once at start-up, which
    /// setup's settings screen names as no longer needed (rule 28). Names only, never a value.
    pub env_moved: Arc<[&'static str]>,
}

impl AppState {
    /// What start-up builds over `store` from the settings record `stored` and the values that
    /// stay in the environment, `env`: the configuration, the connections it holds
    /// (`Connections::new`, each holder empty where the record holds none), the engine, the
    /// repair manager and the WebDAV file system's shared parts, all built with the holders. A
    /// record with no provider token or no TMDB key builds as any other (rule 23): the jobs that
    /// need what is missing do nothing until it is set. A stored connection no client can be built
    /// from counts as missing, with a warning that names it and never its value
    /// (`Connections::new`). A password reset in `env` is dropped, so the values kept never hold
    /// the password; `main` takes it out first and applies it itself. Only a client no stored value
    /// can break (the TMDB, Cinemeta and CDN clients) failing to build is the error.
    pub fn build(store: Store, stored: &Settings, env: EnvOnly) -> Result<Self, AppError> {
        let (_, env) = env.take_password_reset();
        let config = stored.to_config(&env);
        info!("Scan interval: {}s", config.scan_interval_secs);
        let connections = Arc::new(Connections::new(&config)?);
        // With no Jellyfin client, the Jellyfin job's start-up line says what is off and why.
        if connections.jellyfin.get().is_some() {
            info!("Jellyfin notification enabled");
        }
        if config.acquisition.scraper_proxy_url.is_some() && connections.scraper.get().is_some() {
            // Only when a release search was built to use it. Don't log the URL — it may contain
            // proxy credentials.
            info!("Scraper requests routed through the configured HTTP proxy");
        }
        // reqwest's builder essentially never fails, but an error keeps start-up failures uniform
        // rather than panicking.
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| AppError::Config(format!("Failed to build CDN HTTP client: {e}")))?;
        #[cfg(not(test))]
        let cinemeta = CinemetaClient::new()?;
        // Cinemeta asks for no key, so a unit test's state is kept off it here: every request goes
        // to a port nothing listens on.
        #[cfg(test)]
        let cinemeta = {
            let nothing = crate::test_loopback::closed_port().base;
            CinemetaClient::with_base_urls(&nothing, &nothing)
        };
        let provider: Arc<dyn DebridProvider> = connections.provider.clone();
        let scraper: Arc<dyn Scraper> = Arc::new(NumberedScraper {
            inner: connections.scraper.clone(),
            store: store.clone(),
        });
        let validator: Arc<dyn crate::acquire::TitleValidator> =
            Arc::new(crate::acquire::TmdbTitleValidator {
                tmdb: connections.tmdb.clone(),
            });
        let prober: Arc<dyn crate::acquire::Prober> = Arc::new(crate::acquire::HttpProber {
            http: http_client.clone(),
        });
        // From here on the configuration is read through the handle, by each job at the start of
        // each run.
        let config = ConfigHandle::new(config);
        let engine = Arc::new(AcquisitionEngine::new(
            provider.clone(),
            scraper.clone(),
            validator,
            prober,
            store.clone(),
            config.clone(),
        ));
        // The times stuck torrents had counted when the last process stopped (rule 3).
        engine.unfinished().restore(store.all_stuck_since());
        let run_gate = Arc::new(crate::account_move::RunGate::default());
        // The engine's own sender, so the reconcile job `observe` wakes is the one the scheduler runs.
        let reconcile_nudge = engine.reconcile_nudge().clone();
        let pick_nudge = engine.pick_nudge().clone();
        Ok(AppState {
            provider: provider.clone(),
            tmdb_client: connections.tmdb.clone(),
            cinemeta: Arc::new(cinemeta),
            vfs: Arc::new(RwLock::new(DebridVfs::new())),
            store,
            repair_manager: Arc::new(RepairManager::new(provider).with_run_gate(run_gate.clone())),
            config,
            jellyfin_client: connections.jellyfin.clone(),
            connections,
            env: Arc::new(env),
            http_client,
            scraper,
            engine,
            read_activity: Arc::new(crate::read_activity::ReadActivity::new()),
            reconcile_nudge,
            pick_nudge,
            scan_nudge: tokio::sync::watch::channel(0).0,
            run_gate,
            jellyfin_gate: Arc::new(crate::account_move::RunGate::default()),
            redundant_removal: Arc::new(tokio::sync::Mutex::new(())),
            jellyfin_events: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dedup_wait_said: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            first_scan: Arc::new(FirstScan::default()),
            env_moved: crate::settings::env_set(&|name| std::env::var(name).ok()).into(),
        })
    }

    /// The WebDAV handler that serves the library from this state: its file system reads through
    /// the provider holder and the repair manager, and reads `CDN_FIRST_READ_MB` from the
    /// configuration at each open.
    pub fn dav_handler(&self) -> dav_server::DavHandler {
        let fs = crate::dav_fs::DebridFileSystem::new(
            self.provider.clone(),
            self.vfs.clone(),
            self.repair_manager.clone(),
            self.http_client.clone(),
            self.read_activity.clone(),
        )
        .with_config(self.config.clone());
        dav_server::DavHandler::builder()
            .filesystem(Box::new(fs))
            .locksystem(dav_server::fakels::FakeLs::new())
            // Request reads in whole-buffer (2 MB) chunks rather than dav-server's 16 KB default,
            // so each 2 MB read-ahead is drained in one `read_bytes` call instead of ~128,
            // collapsing the per-read lock/async overhead (repair health + read-activity) by the
            // same factor under the many concurrent rclone readers. `fetch_bytes` sizes each CDN
            // fetch independently of the requested `len` (BUFFER_SIZE on a warm miss,
            // `first_read_bytes`/CDN_FIRST_READ_MB on a cold one), so this only changes how many
            // `read_bytes` calls drain a buffer; a buffer hit just returns more of the existing
            // refcounted slice.
            .read_buf_size(crate::dav_fs::BUFFER_SIZE)
            .build_handler()
    }

    /// Change the settings record as it is stored now, and run on the result: the one way a save
    /// that is not a switch to another debrid account or Jellyfin server is made. It takes the
    /// saves lock (`Connections::lock_saves`), then, in a task of its own that owns the hold, loads
    /// the stored record afresh and hands it to `change`, which changes what it means to change,
    /// so a save of one group keeps whatever another save, or `record_identity`, stored before it.
    /// Then it builds every client whose values changed, writes the record, puts the new clients in
    /// place and sets the configuration ([`Self::put_settings`]), in that order, so a job the
    /// change wakes finds the new clients there.
    ///
    /// The task goes on to its end when its caller is dropped, so a request the browser or a proxy
    /// drops after the lock is taken leaves the save made in whole: the stored record, the clients
    /// and the configuration agree (rule 18). A caller dropped while it waits for the lock saves
    /// nothing. The lock is held from the read of the record to the configuration set, so a save
    /// sent meanwhile waits and is handed the record this one stored.
    ///
    /// When `change` refuses, nothing is saved and the refusal is returned as `Refused`; a record
    /// that cannot be read, a database with none, a client that cannot be built, a write the store
    /// refuses and a task that panicked are `Failed`. Either way the clients, the configuration and
    /// the stored record are as they were. `change` runs under the lock, so a question it asks of
    /// the record (such as whether a switch was off) is answered by the record it changes. A
    /// request in flight finishes on the client it started with (rule 20), and a job's run in
    /// progress keeps the configuration it started with.
    pub async fn change_settings<R: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Settings) -> Result<(), R> + Send + 'static,
    ) -> Result<(), SettingsNotChanged<R>> {
        let saves = self.connections.lock_saves().await;
        let app = self.clone();
        crate::account_move::in_own_task(SETTINGS_SAVE, async move {
            let mut record = app
                .stored_settings(&saves)
                .await
                .map_err(SettingsNotChanged::Failed)?;
            change(&mut record).map_err(SettingsNotChanged::Refused)?;
            app.put_settings(&saves, record)
                .await
                .map_err(SettingsNotChanged::Failed)
        })
        .await
        .unwrap_or_else(|| {
            Err(SettingsNotChanged::Failed(AppError::Task(
                crate::account_move::stopped_part_way(SETTINGS_SAVE),
            )))
        })
    }

    /// The settings record as it is stored now, read under the saves lock (`_saves`) by a caller
    /// that changes it. A database with no record is an `AppError::SettingsRecord`, as a record that
    /// cannot be read is.
    pub(crate) async fn stored_settings(&self, _saves: &SavesGuard) -> Result<Settings, AppError> {
        crate::settings::load(&self.store).await?.ok_or_else(|| {
            AppError::SettingsRecord(
                "The database holds no settings record, so nothing was changed.".to_string(),
            )
        })
    }

    /// The part of a save that follows the record: build every client whose values changed
    /// ([`Self::build_settings`]), save the record, then put the new clients in place and set the
    /// configuration ([`Self::put_built`]), in that order. `saves` is the saves lock the caller
    /// holds from before its build to after its configuration set. If a client cannot be built, or
    /// the record cannot be written, the error is returned and nothing has changed. A record that
    /// names another sound or subtitle language than the running configuration, or holds other
    /// points, is stored with the time of the change (`Store::languages_changed_at`,
    /// `Store::points_changed_at`). The caller runs it in a task its own caller cannot cut short
    /// ([`Self::change_settings`], and the switches in `account_move` and `jellyfin_move`), so the
    /// write is never left without the swap.
    pub(crate) async fn put_settings(
        &self,
        saves: &SavesGuard,
        new: Settings,
    ) -> Result<(), AppError> {
        let built = self.build_settings(saves, &new)?;
        let running = self.config.get();
        let (is, was) = (&built.config.acquisition.prefs, &running.acquisition.prefs);
        let changed = crate::settings::Changed {
            languages: !crate::languages::same_languages(is, was),
            points: is.points != was.points,
        };
        let now = crate::now_unix_secs();
        crate::settings::save_changed(&self.store, &new, changed, now).await?;
        self.put_built(saves, built);
        Ok(())
    }

    /// The first half of a save of `new`, under the saves lock (`_saves`): the configuration it
    /// gives and every client whose values changed, built, with nothing put in place. A client
    /// that cannot be built is the error, and nothing has changed.
    pub(crate) fn build_settings(
        &self,
        _saves: &SavesGuard,
        new: &Settings,
    ) -> Result<BuiltSettings, AppError> {
        let config = new.to_config(&self.env);
        let replacement = self.connections.build(&config)?;
        Ok(BuiltSettings {
            config,
            replacement,
        })
    }

    /// The second half of a save, once its record is written: put the clients `built` holds in
    /// place, then set the configuration, which wakes the jobs.
    pub(crate) fn put_built(&self, _saves: &SavesGuard, built: BuiltSettings) {
        self.connections.swap(built.replacement);
        self.config.set(built.config);
    }

    /// The provider token now belongs to another account than the one the library was in: count
    /// the change (`Connections::count_account_change`), so the scan loop's next tick starts from
    /// an empty scan state, start the first read of the library again ([`FirstScan`]), and forget
    /// what the engine and the repair manager keep by the old account's ids
    /// (`AcquisitionEngine::forget_account`, `RepairManager::forget_account`).
    pub(crate) async fn account_changed(&self) {
        self.connections.count_account_change();
        self.first_scan.restart();
        self.engine.forget_account().await;
        self.repair_manager.forget_account().await;
    }

    /// Fill in the identity the settings record lacks from what a scan tick, the Settings page's
    /// Jellyfin save or setup read: `account`, the debrid account's id with the provider client it
    /// was read from, and `server`, the Jellyfin server's id with the Jellyfin client it was read
    /// from. It takes the saves lock (`Connections::try_lock_saves`) only when it is free: while a
    /// save holds it, nothing is recorded and the next tick tries again, so a tick never waits on a
    /// save. It hands the hold to a task of its own, as [`Self::change_settings`] does, so a caller
    /// dropped while the record's write commits leaves the write made and the lock held to its
    /// end. In that task it loads the stored record afresh, and fills in only a field that is unset
    /// and whose client its holder still holds: one a save replaced since the read could belong to
    /// another account or server, so the next tick reads it again. A stored identity is never
    /// replaced here. It saves the record when it filled anything, swaps no client and sets no
    /// configuration, so it wakes no job. A database with no record gets none. Nothing it logs
    /// holds an id. A task that panicked is an `AppError::Task`.
    pub(crate) async fn record_identity(
        &self,
        account: Option<(Arc<dyn DebridProvider>, String)>,
        server: Option<(Arc<crate::jellyfin_client::JellyfinClient>, String)>,
    ) -> Result<(), AppError> {
        let Some(saves) = self.connections.try_lock_saves() else {
            debug!("A save is under way, so the identity read is recorded at the next scan");
            return Ok(());
        };
        let app = self.clone();
        crate::account_move::in_own_task(IDENTITY_RECORD, async move {
            app.record_identity_in(&saves, account, server).await
        })
        .await
        .unwrap_or_else(|| {
            Err(AppError::Task(crate::account_move::stopped_part_way(
                IDENTITY_RECORD,
            )))
        })
    }

    /// [`Self::record_identity`]'s work, in its own task, under the saves lock (`_saves`).
    async fn record_identity_in(
        &self,
        _saves: &SavesGuard,
        account: Option<(Arc<dyn DebridProvider>, String)>,
        server: Option<(Arc<crate::jellyfin_client::JellyfinClient>, String)>,
    ) -> Result<(), AppError> {
        let Some(mut record) = crate::settings::load(&self.store).await? else {
            return Ok(());
        };
        let identity = &mut record.identity;
        let mut recorded = Vec::new();
        if let Some((client, id)) = account {
            let still_held = self
                .connections
                .provider
                .get()
                .is_some_and(|held| Arc::ptr_eq(&held, &client));
            if identity.debrid_account.is_none() && still_held {
                identity.debrid_account = Some(id);
                recorded.push("which debrid account the token belongs to");
            }
        }
        if let Some((client, id)) = server {
            let still_held = self
                .connections
                .jellyfin
                .get()
                .is_some_and(|held| Arc::ptr_eq(&held, &client));
            if identity.jellyfin_server.is_none() && still_held {
                identity.jellyfin_server = Some(id);
                recorded.push("which Jellyfin server the address names");
            }
        }
        if recorded.is_empty() {
            return Ok(());
        }
        crate::settings::save(&self.store, &record).await?;
        info!("Recorded {} in the settings", recorded.join(" and "));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderKind;
    use std::time::Duration;

    /// The values that stay in the environment, all at their defaults.
    fn env() -> EnvOnly {
        EnvOnly::from_parts(None, None, None, None, None)
    }

    /// A record with TorBox's `token`, a TMDB key and Jellyfin at `jellyfin` (with a key and a
    /// mount path) when given; every other value at its default.
    fn settings(token: &str, jellyfin: Option<&str>) -> Settings {
        let mut s = Settings::default();
        s.debrid.provider = Some("torbox".into());
        s.debrid.token = Some(token.into());
        s.tmdb.api_key = Some("tmdb-key".into());
        if let Some(url) = jellyfin {
            s.jellyfin.url = Some(url.into());
            s.jellyfin.api_key = Some("jf-key".into());
            s.jellyfin.rclone_mount_path = Some("/media".into());
        }
        s
    }

    /// The provider, release search and Jellyfin clients an app holds.
    type Clients = (
        Arc<dyn DebridProvider>,
        Arc<dyn Scraper>,
        Arc<crate::jellyfin_client::JellyfinClient>,
    );

    /// The provider, release search and Jellyfin clients the app holds now.
    fn clients(app: &AppState) -> Clients {
        (
            app.connections.provider.get().expect("a provider"),
            app.connections.scraper.get().expect("a release search"),
            app.jellyfin_client.get().expect("a Jellyfin client"),
        )
    }

    /// Whether `app` still runs as `before` (its clients) and `config` (its configuration) say,
    /// with the TMDB key in place and no job woken by a change.
    fn as_it_was(
        app: &AppState,
        before: &Clients,
        config: &Arc<crate::config::Config>,
        changed: &tokio::sync::watch::Receiver<u64>,
    ) {
        let now = clients(app);
        assert!(Arc::ptr_eq(&now.0, &before.0), "the provider");
        assert!(Arc::ptr_eq(&now.1, &before.1), "the release search");
        assert!(Arc::ptr_eq(&now.2, &before.2), "the Jellyfin client");
        assert!(app.tmdb_client.has_api_key(), "the TMDB key");
        assert!(Arc::ptr_eq(&app.config.get(), config), "the configuration");
        assert!(!changed.has_changed().unwrap(), "no job was woken");
    }

    /// Save `new` as the whole record, through [`AppState::change_settings`].
    async fn save_whole(app: &AppState, new: Settings) -> Result<(), SettingsNotChanged<()>> {
        app.change_settings(move |s| {
            *s = new;
            Ok(())
        })
        .await
    }

    /// Give each HDR and Dolby Vision kind of `s` the points the switch HDR stood for.
    fn turn_hdr_on(s: &mut Settings) {
        let limit = crate::config::MaxResolution::P1080;
        *s = s
            .clone()
            .with_points(crate::points::Points::seeded(true, true, limit));
    }

    /// Rule 18: a save the store refuses changes nothing. The new token, Jellyfin address and
    /// removal delay, and the cleared TMDB key, are built for, but the record is not saved, so no
    /// client is swapped, the configuration is not set and the stored record is the old one.
    #[tokio::test]
    async fn a_save_the_store_refuses_leaves_the_running_service_as_it_was() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let before = clients(&app);
        let config = app.config.get();
        let changed = app.config.changed();

        let mut new = settings("tok2", Some("http://jellyfin-b:8096"));
        new.tmdb.api_key = None;
        new.library.removal_delay_secs = 1;
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(0, per_commit);
        assert!(matches!(
            save_whole(&app, new).await,
            Err(SettingsNotChanged::Failed(_))
        ));

        as_it_was(&app, &before, &config, &changed);
        switch.disarm();
        let stored = crate::settings::load(&switch.reopen()).await.unwrap();
        assert_eq!(stored, Some(old));
    }

    /// Rule 18: a save with a value a client cannot be built from (a proxy address that is not
    /// http(s)) changes nothing either, and stores nothing.
    #[tokio::test]
    async fn a_save_that_cannot_build_a_client_saves_nothing() {
        let store = Store::in_memory();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let before = clients(&app);
        let config = app.config.get();
        let changed = app.config.changed();

        let mut new = settings("tok2", Some("http://jellyfin-b:8096"));
        new.debrid.scraper_proxy_url = Some("socks5://user:pa55word@proxy:1080".into());
        let Err(SettingsNotChanged::Failed(e)) = save_whole(&app, new).await else {
            panic!("the save is refused");
        };
        assert!(!e.to_string().contains("pa55word"), "{e}");

        as_it_was(&app, &before, &config, &changed);
        assert_eq!(crate::settings::load(&store).await.unwrap(), Some(old));
    }

    /// A save that goes through stores the record, puts the clients whose values changed in place
    /// (the new token reaching the release search too) and sets the configuration, which wakes the
    /// jobs. A client whose values did not change is kept.
    #[tokio::test]
    async fn a_save_replaces_what_changed_saves_the_record_and_sets_the_configuration() {
        let store = Store::in_memory();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let before = clients(&app);
        let changed = app.config.changed();

        let mut new = settings("tok2", Some("http://jellyfin-a:8096"));
        new.library.removal_delay_secs = 1;
        save_whole(&app, new.clone()).await.unwrap();

        let after = clients(&app);
        assert!(!Arc::ptr_eq(&after.0, &before.0), "a new provider client");
        assert!(!Arc::ptr_eq(&after.1, &before.1), "a new release search");
        assert!(Arc::ptr_eq(&after.2, &before.2), "the same Jellyfin client");
        assert_eq!(
            app.scraper.base_url().as_deref(),
            Some("https://torrentio.strem.fun/torbox=tok2")
        );
        let config = app.config.get();
        assert_eq!(
            config.provider,
            Some((ProviderKind::TorBox, "tok2".to_string()))
        );
        assert_eq!(config.watchlist.removal_delay_secs, 1);
        assert!(changed.has_changed().unwrap(), "the jobs are woken");
        assert_eq!(crate::settings::load(&store).await.unwrap(), Some(new));
    }

    /// `change_settings` changes the record as it is stored when the change runs, so a save of
    /// one group keeps what another save stored meanwhile, even one its caller never read.
    #[tokio::test]
    async fn change_settings_keeps_what_another_save_stored_meanwhile() {
        let store = Store::in_memory();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let before = clients(&app);

        app.change_settings(|s| {
            s.library.removal_delay_secs = 1;
            Ok::<(), ()>(())
        })
        .await
        .unwrap();
        // Another save lands, by a path this caller never sees.
        let mut other = crate::settings::load(&store).await.unwrap().unwrap();
        turn_hdr_on(&mut other);
        crate::settings::save(&store, &other).await.unwrap();
        app.change_settings(|s| {
            s.advanced.scan_interval_secs = 120;
            Ok::<(), ()>(())
        })
        .await
        .unwrap();

        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.library.removal_delay_secs, 1);
        assert!(stored.quality.prefer_hdr, "the other save is kept");
        assert_eq!(stored.advanced.scan_interval_secs, 120);
        let config = app.config.get();
        assert_eq!(config.watchlist.removal_delay_secs, 1);
        assert!(config.acquisition.prefs.points.switches().1);
        assert_eq!(config.scan_interval_secs, 120);
        let after = clients(&app);
        assert!(Arc::ptr_eq(&after.0, &before.0), "the same provider client");
        assert!(Arc::ptr_eq(&after.2, &before.2), "the same Jellyfin client");
    }

    /// Rule 14: for a day after a save changes the sound or the subtitle language nothing is
    /// replaced or deleted for its languages, so the save notes when it was. One that names the same
    /// languages notes nothing, nor does one made before first-start setup is finished, or one that
    /// stores a database's first record.
    #[tokio::test]
    async fn changing_a_language_notes_when() {
        let started = crate::now_unix_secs();
        let wanting = |code: &str| {
            let mut s = settings("tok1", None);
            s.quality.audio_language = code.into();
            s.quality.subtitle_language = code.into();
            s
        };
        let mut old = wanting("en");

        // The first settings of a database, setup finished or not.
        for setup_finished in [false, true] {
            let store = Store::in_memory();
            if setup_finished {
                store.mark_setup_finished(1).await.unwrap();
            }
            let app = AppState::build(store.clone(), &old, env()).unwrap();
            let saves = app.connections.lock_saves().await;
            app.put_settings(&saves, wanting("fr")).await.unwrap();
            assert_eq!(store.languages_changed_at().await.unwrap(), None);
        }

        let store = Store::in_memory();
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        // During first-start setup nothing is deleted or replaced yet.
        save_whole(&app, wanting("fr")).await.unwrap();
        assert_eq!(store.languages_changed_at().await.unwrap(), None);
        save_whole(&app, old.clone()).await.unwrap();
        store.mark_setup_finished(1).await.unwrap();

        save_whole(&app, wanting("eng")).await.unwrap();
        old.library.removal_delay_secs = 77;
        save_whole(&app, old.clone()).await.unwrap();
        assert_eq!(
            store.languages_changed_at().await.unwrap(),
            None,
            "the languages are the same"
        );

        // Each of the two settings alone, and the subtitles asked for no more.
        let mut sound = old.clone();
        sound.quality.audio_language = "fr".into();
        let mut subtitles = old.clone();
        subtitles.quality.subtitle_language = "fr".into();
        let mut no_subtitles = old.clone();
        no_subtitles.quality.subtitle_language = "none".into();
        for new in [sound, subtitles, no_subtitles] {
            store
                .set_ui_setting("languages_changed_at", "1".into())
                .await
                .unwrap();
            save_whole(&app, new.clone()).await.unwrap();
            let changed = store.languages_changed_at().await.unwrap().unwrap();
            assert!(changed >= started, "{:?}", new.quality);
            assert_eq!(crate::settings::load(&store).await.unwrap(), Some(new));
            save_whole(&app, old.clone()).await.unwrap();
        }

        // A time that does not read is not taken for no change.
        store
            .set_ui_setting("languages_changed_at", "yesterday".into())
            .await
            .unwrap();
        assert!(store.languages_changed_at().await.is_err());
    }

    /// An app with setup finished, over a store whose record is `old`.
    async fn after_setup(old: &Settings) -> AppState {
        let store = Store::in_memory();
        crate::settings::save(&store, old).await.unwrap();
        store.mark_setup_finished(1).await.unwrap();
        AppState::build(store, old, env()).unwrap()
    }

    /// `s` with its points changed by `change`.
    fn with_points(s: &Settings, change: impl Fn(&mut crate::points::Points)) -> Settings {
        let mut new = s.clone();
        change(new.points.as_mut().expect("points"));
        new
    }

    /// Rule 27 of the points design: a save that changes a number, a "Never" or the step notes when
    /// it was, and that alone.
    #[tokio::test]
    async fn a_saved_point_a_never_and_the_step_each_note_when() {
        let started = crate::now_unix_secs();
        let old = settings("tok1", None);
        for new in [
            with_points(&old, |p| p.p720.points = 721),
            with_points(&old, |p| p.dolby_vision_only.never = true),
            with_points(&old, |p| p.step = 21),
        ] {
            let app = after_setup(&old).await;
            save_whole(&app, new.clone()).await.unwrap();
            let changed = app.store.points_changed_at().await.unwrap();
            assert!(changed.is_some_and(|at| at >= started), "{:?}", new.points);
            assert_eq!(app.store.languages_changed_at().await.unwrap(), None);
            assert_eq!(
                app.config.get().acquisition.prefs.points,
                new.points.unwrap()
            );
        }

        // Nothing is deleted or replaced before setup is finished, nor for a first record.
        let new = with_points(&old, |p| p.step = 21);
        let store = Store::in_memory();
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        save_whole(&app, new.clone()).await.unwrap();
        assert_eq!(store.points_changed_at().await.unwrap(), None);
        let store = Store::in_memory();
        store.mark_setup_finished(1).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let saves = app.connections.lock_saves().await;
        app.put_settings(&saves, new).await.unwrap();
        assert_eq!(store.points_changed_at().await.unwrap(), None);
    }

    #[tokio::test]
    async fn saving_the_same_points_notes_nothing() {
        let old = settings("tok1", None);
        let app = after_setup(&old).await;
        let mut new = old.clone();
        new.library.removal_delay_secs = 77;
        new.advanced.scan_interval_secs = 120;
        for same in [old, new] {
            save_whole(&app, same).await.unwrap();
            assert_eq!(app.store.points_changed_at().await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn a_language_and_a_point_changed_together_note_both() {
        let old = settings("tok1", None);
        let app = after_setup(&old).await;
        let mut new = with_points(&old, |p| p.hevc.points = 35);
        new.quality.audio_language = "fr".into();
        save_whole(&app, new).await.unwrap();
        let points = app.store.points_changed_at().await.unwrap();
        assert!(points.is_some());
        assert_eq!(app.store.languages_changed_at().await.unwrap(), points);

        // A language alone is no change of the points.
        let app = after_setup(&old).await;
        let mut new = old.clone();
        new.quality.audio_language = "fr".into();
        save_whole(&app, new).await.unwrap();
        assert!(app.store.languages_changed_at().await.unwrap().is_some());
        assert_eq!(app.store.points_changed_at().await.unwrap(), None);
    }

    /// A change of the points the store refuses leaves neither the record nor its time, nor other
    /// kept points.
    #[tokio::test]
    async fn a_change_of_the_points_the_store_refuses_notes_no_time() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let old = settings("tok1", None);
        crate::settings::save(&store, &old).await.unwrap();
        store.mark_setup_finished(1).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let kept = store.raw_ui_setting_row(crate::settings::POINTS_KEPT_KEY);
        assert!(kept.is_some());
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(0, per_commit);
        let new = with_points(&old, |p| p.step = 21);
        assert!(save_whole(&app, new).await.is_err());
        switch.disarm();
        let reopened = switch.reopen();
        assert_eq!(reopened.points_changed_at().await.unwrap(), None);
        assert_eq!(crate::settings::load(&reopened).await.unwrap(), Some(old));
        let still = reopened.raw_ui_setting_row(crate::settings::POINTS_KEPT_KEY);
        assert_eq!(still, kept);
    }

    /// A language change the store refuses leaves neither the record nor its time.
    #[tokio::test]
    async fn a_language_change_the_store_refuses_notes_no_time() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let old = settings("tok1", None);
        crate::settings::save(&store, &old).await.unwrap();
        store.mark_setup_finished(1).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let mut new = old.clone();
        new.quality.audio_language = "fr".into();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        switch.arm_after(0, per_commit);
        assert!(save_whole(&app, new).await.is_err());
        switch.disarm();
        let reopened = switch.reopen();
        assert_eq!(reopened.languages_changed_at().await.unwrap(), None);
        assert_eq!(crate::settings::load(&reopened).await.unwrap(), Some(old));
    }

    /// Wait until `done` holds, for at most ten seconds.
    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}: not within ten seconds"));
    }

    /// Whether the running configuration and the provider client are those of `stored`: the same
    /// token, removal delay, scan interval and removal of duplicates, and a provider client that is
    /// not `old` exactly when the token differs from `old_token`.
    fn runs_on(
        app: &AppState,
        stored: &Settings,
        old: &Arc<dyn DebridProvider>,
        old_token: &str,
    ) -> bool {
        let config = app.config.get();
        let held = app.connections.provider.get().expect("a provider");
        let token = stored.debrid.token.as_deref().unwrap_or_default();
        config.provider == Some((ProviderKind::TorBox, token.to_string()))
            && config.watchlist.removal_delay_secs == stored.library.removal_delay_secs
            && config.scan_interval_secs == stored.advanced.scan_interval_secs
            && config.dedup_remove_duplicates == stored.upgrades.dedup_remove_duplicates
            && Arc::ptr_eq(&held, old) == (token == old_token)
    }

    /// A2-I1 of the final review: a save is one unit that outlives its caller. A caller dropped
    /// while the record's write commits (a request the browser or a proxy dropped) leaves the save
    /// whole: once the commit ends, the running configuration and the clients are those of the
    /// stored record, so a switch that deletes which the page shows as off is off in the service
    /// too.
    #[tokio::test]
    async fn a_caller_dropped_while_the_record_commits_leaves_the_save_whole() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut old = settings("tok1", Some("http://jellyfin-a:8096"));
        old.upgrades.dedup_remove_duplicates = true;
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let (provider, _, _) = clients(&app);
        assert!(runs_on(&app, &old, &provider, "tok1"));

        switch.hold_commits();
        let caller = {
            let app = app.clone();
            tokio::spawn(async move {
                app.change_settings(|s| {
                    s.debrid.token = Some("tok2".into());
                    s.upgrades.dedup_remove_duplicates = false;
                    Ok::<(), ()>(())
                })
                .await
            })
        };
        until("the record's write is committing", || switch.commit_held()).await;
        caller.abort();
        let _ = caller.await;
        switch.release_commits();

        // The released commit ends on the blocking pool, so the record is read until it shows.
        let stored = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let stored = crate::settings::load(&store).await.unwrap().unwrap();
                if !stored.upgrades.dedup_remove_duplicates {
                    return stored;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the record is saved");
        until("the service runs on the stored record", || {
            runs_on(&app, &stored, &provider, "tok1")
        })
        .await;
    }

    /// A2-I1 of the final review: a save sent while another one's write commits waits for it, also
    /// when the first one's caller has gone, and both end applied in order: the second is handed
    /// the record the first stored, the record holds both changes, and the service runs on it.
    #[tokio::test]
    async fn a_save_sent_while_another_commits_waits_for_it_and_both_are_applied_in_order() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let mut old = settings("tok1", None);
        old.library.removal_delay_secs = 10;
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let provider = app.connections.provider.get().expect("a provider");

        switch.hold_commits();
        let first = {
            let app = app.clone();
            tokio::spawn(async move {
                app.change_settings(|s| {
                    s.library.removal_delay_secs = 20;
                    turn_hdr_on(s);
                    Ok::<(), ()>(())
                })
                .await
            })
        };
        until("the first save's write is committing", || {
            switch.commit_held()
        })
        .await;
        first.abort();
        let _ = first.await;
        let second = {
            let app = app.clone();
            tokio::spawn(async move {
                app.change_settings(|s| {
                    s.library.removal_delay_secs += 1;
                    s.advanced.scan_interval_secs = 120;
                    Ok::<(), ()>(())
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!second.is_finished(), "the second save waits for the first");
        switch.release_commits();
        second.await.unwrap().unwrap();

        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(
            stored.library.removal_delay_secs, 21,
            "the second follows the first"
        );
        assert!(stored.quality.prefer_hdr, "the first save's change is kept");
        assert_eq!(stored.advanced.scan_interval_secs, 120);
        assert!(runs_on(&app, &stored, &provider, "tok1"));
        assert!(app.config.get().acquisition.prefs.points.switches().1);
    }

    /// R3 of the residual review: `record_identity` is one unit that outlives its caller and holds
    /// the saves lock from its read of the record to the end of its write. A caller dropped while
    /// the identity's write commits, as the Settings page's Jellyfin save or setup's confirmation
    /// is when the browser drops the request, leaves the identity written once the commit ends.
    /// A save sent meanwhile waits for it and is handed the record with the identity in, so
    /// neither write is lost.
    #[tokio::test]
    async fn a_caller_dropped_while_the_identity_commits_leaves_it_whole_and_a_save_waits_for_it() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let (provider, _, jellyfin) = clients(&app);

        switch.hold_commits();
        let caller = {
            let app = app.clone();
            tokio::spawn(async move {
                app.record_identity(
                    Some((provider, "acct-3".into())),
                    Some((jellyfin, "srv-3".into())),
                )
                .await
            })
        };
        until("the identity's write is committing", || {
            switch.commit_held()
        })
        .await;
        caller.abort();
        let _ = caller.await;
        // Observed while the commit is held, and asserted once it is let go: a test that fails
        // with a commit held would wait for it for ever.
        let lock_held = app.connections.try_lock_saves().is_none();
        let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let save = {
            let (app, changed) = (app.clone(), changed.clone());
            tokio::spawn(async move {
                app.change_settings(move |s| {
                    changed.store(true, Ordering::SeqCst);
                    s.library.removal_delay_secs = 1;
                    Ok::<(), ()>(())
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waited = !changed.load(Ordering::SeqCst) && !save.is_finished();
        switch.release_commits();
        assert!(lock_held, "the write still holds the saves lock");
        assert!(waited, "the save waits for the identity's write");
        save.await.unwrap().unwrap();

        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("acct-3"));
        assert_eq!(stored.identity.jellyfin_server.as_deref(), Some("srv-3"));
        assert_eq!(stored.library.removal_delay_secs, 1, "the save is kept");
    }

    /// A save made after a scan tick recorded the identity keeps it.
    #[tokio::test]
    async fn change_settings_keeps_the_identity_record_identity_wrote() {
        let store = Store::in_memory();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let (provider, _, jellyfin) = clients(&app);
        app.record_identity(
            Some((provider, "acct-9".into())),
            Some((jellyfin, "srv-9".into())),
        )
        .await
        .unwrap();

        app.change_settings(|s| {
            s.upgrades.upgrade_idle_secs = 60;
            Ok::<(), ()>(())
        })
        .await
        .unwrap();

        let stored = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(stored.upgrades.upgrade_idle_secs, 60);
        assert_eq!(stored.identity.debrid_account.as_deref(), Some("acct-9"));
        assert_eq!(stored.identity.jellyfin_server.as_deref(), Some("srv-9"));
    }

    /// A change that refuses the stored record saves nothing: the record, the clients and the
    /// running configuration are as they were, and no job is woken. The change is handed the
    /// record as stored. A database with no record changes nothing either.
    #[tokio::test]
    async fn a_change_that_refuses_leaves_the_record_the_clients_and_the_configuration_as_they_were(
    ) {
        let store = Store::in_memory();
        let old = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &old).await.unwrap();
        let app = AppState::build(store.clone(), &old, env()).unwrap();
        let before = clients(&app);
        let config = app.config.get();
        let changed = app.config.changed();

        let handed = old.clone();
        let refused = app
            .change_settings(move |s| {
                assert_eq!(*s, handed, "the change is handed the stored record");
                s.debrid.token = Some("tok2".into());
                s.library.removal_delay_secs = 1;
                Err("not ticked")
            })
            .await;

        assert!(matches!(
            refused,
            Err(SettingsNotChanged::Refused("not ticked"))
        ));
        as_it_was(&app, &before, &config, &changed);
        assert_eq!(
            crate::settings::load(&store).await.unwrap(),
            Some(old.clone())
        );

        let bare = AppState::build(Store::in_memory(), &old, env()).unwrap();
        let config = bare.config.get();
        let failed = bare
            .change_settings(|s| {
                s.library.removal_delay_secs = 1;
                Ok::<(), ()>(())
            })
            .await;
        assert!(matches!(failed, Err(SettingsNotChanged::Failed(_))));
        assert_eq!(crate::settings::load(&bare.store).await.unwrap(), None);
        assert!(Arc::ptr_eq(&bare.config.get(), &config));
    }

    /// A state a test builds as start-up does cannot reach Cinemeta, which needs no key and so,
    /// unlike TMDB, would answer it.
    #[tokio::test]
    async fn a_state_built_in_a_test_sends_cinemeta_to_loopback() {
        let app = AppState::build(Store::in_memory(), &settings("tok1", None), env()).unwrap();
        for address in app.cinemeta.addresses() {
            assert!(address.starts_with("http://127.0.0.1:9/"), "{address}");
        }
    }

    /// Decision 3 of Task 10: a change of debrid account starts the first read of the library
    /// again, so setup's library step waits for the new account to be read.
    #[tokio::test]
    async fn a_change_of_account_starts_the_first_read_again() {
        let stored = settings("tok1", None);
        let app = AppState::build(Store::in_memory(), &stored, env()).unwrap();
        let scan = &app.first_scan;
        scan.done.store(true, Ordering::SeqCst);
        scan.checked.store(5, Ordering::SeqCst);
        scan.total.store(9, Ordering::SeqCst);
        scan.failed.store(true, Ordering::SeqCst);

        app.account_changed().await;
        assert!(!scan.is_done());
        assert_eq!(scan.progress(), (0, 0));
        assert!(!scan.has_failed());
    }

    /// Every search of the app asks for an episode by the search's number: an acquire, the release
    /// list, a pick, an upgrade and the title page's check of what is available. Money Heist's
    /// TMDB season 3 is the search's season 5. The check asks for a show's first episode, so it
    /// has a show whose S01E01 the search calls S02E01.
    #[tokio::test]
    async fn every_search_of_the_app_is_translated() {
        use crate::numbering::fixtures::{money_heist, of_pairs, row_in_force};
        use crate::picking::{PickRequest, PickScope, PickState};
        use crate::provider::MockProvider;
        use crate::release::Holds;
        use crate::scraper::{MediaKind, MockScraper};
        use crate::test_loopback::{serve_fn, Reply};
        use crate::torrents::{fixtures, TitleRef};
        use crate::ui::test_support::{body_text, get, person, session, signed};
        use crate::vfs::MediaType;
        const MONEY_HEIST: u64 = 71446;
        const LATER: u64 = 8;

        let store = Store::in_memory();
        crate::tasks::test_support::finish_setup(&store).await;
        let mut app = AppState::build(store.clone(), &settings("tok1", None), env()).unwrap();
        let mock = Arc::new(MockScraper::default());
        app.connections.scraper.set(Some(mock.clone()));
        app.connections.provider.set(Some(Arc::new(MockProvider {
            torrents: vec![crate::rd_client::Torrent {
                id: "th1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            ..Default::default()
        })));
        let tmdb = serve_fn(|_| {
            Reply::json(
                200,
                r#"{"name":"A show","first_air_date":"2017-05-02","original_language":"es"}"#,
            )
        })
        .await;
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());

        for (show, imdb_id, numbering) in [
            (MONEY_HEIST, "tt6468322", money_heist()),
            (LATER, "tt0000008", of_pairs(&[((2, 1), (1, 1))])),
        ] {
            let row = row_in_force(imdb_id, numbering);
            store.put_numbering(show, row).await.unwrap();
            let title = crate::titles::TitleRecord {
                title: "A show".into(),
                imdb_id: Some(imdb_id.into()),
                fetched_at: crate::now_unix_secs(),
                ..Default::default()
            };
            store.put_title(MediaType::Show, show, title).await.unwrap();
        }
        let asked = || {
            let mut finds = std::mem::take(&mut *mock.calls.lock().unwrap());
            finds.dedup();
            finds
        };
        let by = |imdb_id: &str, s, e| vec![(imdb_id.to_string(), Some(s), Some(e))];

        let hint = Some("tt6468322".to_string());
        let req = crate::tasks::build_acquire_request(
            &app.tmdb_client,
            MONEY_HEIST,
            MediaKind::Series,
            Some(2),
            Some(9),
            hint,
        )
        .await
        .unwrap()
        .unwrap();
        app.engine.acquire(req).await;
        assert_eq!(asked(), by("tt6468322", 4, 1), "an acquire");

        let mut show = fixtures::show(MONEY_HEIST, "A show", "2017");
        show.imdb_id = "tt6468322".into();
        let mut file = fixtures::episode_file("S03E09.mkv", 1_000_000, MONEY_HEIST, &[(3, 9)]);
        file.quality = None;
        store
            .put_torrent(
                "h1".into(),
                fixtures::added_directly(vec![show], vec![file]),
            )
            .await
            .unwrap();
        crate::languages::fixtures::read_every_file(&store).await;
        let ui = crate::ui::UiService::new(app.clone());
        let ada = person(&store, "Ada", crate::users::Role::Admin).await;
        let token = session(&store, &ada).await;
        let page = |path: String| {
            let answer = ui.handle(signed(get(&path), &token));
            async move { body_text(answer.await).await }
        };
        let list = format!("/ui/title/s/{MONEY_HEIST}?releases=1&season=3&episode=9");
        page(list).await;
        assert_eq!(asked(), by("tt6468322", 5, 9), "the release list");

        page(format!("/ui/title/s/{LATER}/availability")).await;
        assert_eq!(asked(), by("tt0000008", 2, 1), "what is available");

        let pick = PickRequest {
            scope: PickScope {
                title: TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: MONEY_HEIST,
                },
                episode: Some((3, 2)),
            },
            hash: "h2".into(),
            holds: Holds::ThisEpisode,
            passed_over: vec![],
            by: ada.id.clone(),
            by_name: "Ada".into(),
            at: crate::now_unix_secs(),
            state: PickState::Waiting,
            fetch_retakes: 0,
            check_put_off_at: None,
            over_the_cap: false,
        };
        store.put_pick_request(pick).await.unwrap();
        crate::picking::run_once(&app).await;
        assert_eq!(asked(), by("tt6468322", 5, 2), "a pick");

        crate::upgrade::run_upgrade_once(&app).await;
        assert_eq!(asked(), by("tt6468322", 5, 9), "an upgrade");
    }

    /// Rule 3: a start hands the engine the stuck times the database holds, so a restart does not
    /// start them again.
    #[tokio::test]
    async fn a_start_restores_the_stored_stuck_times() {
        use crate::unfinished::{StuckChange, StuckSince};
        let store = Store::in_memory();
        let stuck = StuckSince {
            since: 1000,
            progress: 40.0,
            torrent_id: "tabc".into(),
        };
        store
            .apply_stuck_changes(vec![StuckChange::Put("abc".into(), stuck)])
            .await
            .unwrap();

        let app = AppState::build(store, &settings("tok1", None), env()).unwrap();
        assert_eq!(app.engine.unfinished().stuck_since("abc"), Some(1000));
        assert!(app.engine.unfinished().is_unfinished("abc"));
    }

    /// A change of debrid account forgets the engine's stuck times and the changes a failed write
    /// left to write again: the old account's listings counted them. The switch's own transaction
    /// empties the table (`Store::begin_account_move`).
    #[tokio::test]
    async fn a_change_of_account_forgets_the_stuck_times() {
        let app = AppState::build(Store::in_memory(), &settings("tok1", None), env()).unwrap();
        let unfinished = app.engine.unfinished();
        let stuck = crate::rd_client::Torrent {
            hash: "abc".into(),
            status: "downloading".into(),
            progress: 40.0,
            ..Default::default()
        };
        let moving = crate::rd_client::Torrent {
            hash: "def".into(),
            status: "downloading".into(),
            seeders: Some(2),
            speed: Some(900),
            ..Default::default()
        };
        let changes = unfinished.note_listing(&[stuck, moving], 1000);
        unfinished.keep_unwritten(changes);
        assert_eq!(unfinished.stuck_since("abc"), Some(1000));
        assert!(unfinished.is_unfinished("def"));

        app.account_changed().await;
        assert_eq!(unfinished.stuck_since("abc"), None);
        assert!(!unfinished.is_unfinished("abc"));
        assert!(!unfinished.is_unfinished("def"));
        assert_eq!(unfinished.take_unwritten(), vec![]);
    }

    /// Rule 38: the nudge `observe` sends once it removes a torrent that held a title it does not
    /// fetch again reaches the jobs the scheduler wakes on `reconcile_nudge`.
    #[tokio::test]
    async fn a_nudge_the_engine_sends_wakes_the_reconcile_job() {
        let app = AppState::build(Store::in_memory(), &settings("tok1", None), env()).unwrap();
        let woken = app.reconcile_nudge.subscribe();
        app.engine
            .reconcile_nudge()
            .send_modify(|n| *n = n.wrapping_add(1));
        assert!(woken.has_changed().unwrap());
    }

    /// A stored token no provider client can be built from (one with a line break, which no
    /// HTTP header holds) does not stop the start: it counts as not set. The provider holder is
    /// empty, the service is not ready, and one warning names the provider connection and holds no
    /// part of the token.
    #[test]
    fn a_stored_token_no_client_can_be_built_from_does_not_stop_the_start() {
        let stored = settings("s3cr3t\nt0ken", None);
        let mut built = None;
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            built = Some(AppState::build(Store::in_memory(), &stored, env()));
        });
        let app = built.unwrap().expect("the service starts");
        assert!(app.connections.provider.get().is_none());
        assert!(!app.connections.ready());
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert!(logs.contains("debrid provider token"), "{logs}");
        assert!(
            !logs.contains("s3cr3t") && !logs.contains("t0ken"),
            "{logs}"
        );
    }

    /// A stored release search no client can be built from (a proxy address that is not
    /// http(s), which the seed refuses but a stored record can hold) does not stop the start
    /// either: the release search holder is empty, and one warning names the release search and
    /// holds no part of the address.
    #[test]
    fn a_stored_release_search_that_cannot_be_built_does_not_stop_the_start() {
        let mut stored = settings("tok1", None);
        stored.debrid.scraper_proxy_url = Some("socks5://user:pa55word@proxy:1080".into());
        let mut built = None;
        let logs = crate::test_log::capture(tracing::Level::WARN, || {
            built = Some(AppState::build(Store::in_memory(), &stored, env()));
        });
        let app = built.unwrap().expect("the service starts");
        assert!(app.connections.scraper.get().is_none());
        assert!(app.connections.provider.get().is_some());
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert!(logs.contains("release search"), "{logs}");
        assert!(
            !logs.contains("pa55word") && !logs.contains("socks5"),
            "{logs}"
        );
    }

    /// While a save holds the saves lock, `record_identity` waits for nothing: it records nothing
    /// and returns at once, and the next tick's call, with the lock free, records the ids.
    #[tokio::test]
    async fn record_identity_records_nothing_while_a_save_holds_the_lock() {
        let store = Store::in_memory();
        let stored = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &stored).await.unwrap();
        let app = AppState::build(store.clone(), &stored, env()).unwrap();
        let (provider, _, jellyfin) = clients(&app);
        let read = || {
            (
                Some((provider.clone(), "acct-12".to_string())),
                Some((jellyfin.clone(), "srv-12".to_string())),
            )
        };

        let save = app.connections.lock_saves().await;
        let (account, server) = read();
        tokio::time::timeout(Duration::from_secs(2), app.record_identity(account, server))
            .await
            .expect("it does not wait for the save")
            .unwrap();
        let during = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(during.identity, crate::settings::Identity::default());

        drop(save);
        let (account, server) = read();
        app.record_identity(account, server).await.unwrap();
        let after = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(after.identity.debrid_account.as_deref(), Some("acct-12"));
        assert_eq!(after.identity.jellyfin_server.as_deref(), Some("srv-12"));
    }

    /// `record_identity` fills in each id the record lacks, from the client the holder still holds,
    /// keeping whatever a save stored meanwhile; it never replaces a stored id, and ignores an id
    /// read from a client a save has replaced since. It wakes no job.
    #[tokio::test]
    async fn record_identity_fills_in_only_what_the_record_lacks() {
        let store = Store::in_memory();
        let stored = settings("tok1", Some("http://jellyfin-a:8096"));
        crate::settings::save(&store, &stored).await.unwrap();
        let app = AppState::build(store.clone(), &stored, env()).unwrap();
        let changed = app.config.changed();
        let (provider, _, jellyfin) = clients(&app);

        // A save lands after the tick's read: the record written is the save's, with the ids in.
        let mut saved = stored.clone();
        saved.library.removal_delay_secs = 1;
        crate::settings::save(&store, &saved).await.unwrap();
        app.record_identity(
            Some((provider.clone(), "acct-41".into())),
            Some((jellyfin.clone(), "srv-41".into())),
        )
        .await
        .unwrap();
        let after = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(
            after.library.removal_delay_secs, 1,
            "the save's change is kept"
        );
        assert_eq!(after.identity.debrid_account.as_deref(), Some("acct-41"));
        assert_eq!(after.identity.jellyfin_server.as_deref(), Some("srv-41"));
        assert!(!changed.has_changed().unwrap(), "no job was woken");

        // A stored id is not replaced, whatever the read gave.
        app.record_identity(
            Some((provider.clone(), "acct-99".into())),
            Some((jellyfin.clone(), "srv-99".into())),
        )
        .await
        .unwrap();
        let again = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(again.identity, after.identity);

        // An id read from a client the holder no longer holds is not recorded.
        let mut empty = again.clone();
        empty.identity = crate::settings::Identity::default();
        crate::settings::save(&store, &empty).await.unwrap();
        let replaced: Arc<dyn DebridProvider> = Arc::new(crate::provider::MockProvider::default());
        app.record_identity(Some((replaced, "acct-77".into())), None)
            .await
            .unwrap();
        let other_jellyfin = Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                "http://jellyfin-b:8096".into(),
                "jf-key".into(),
                "/media".into(),
            )
            .unwrap(),
        );
        app.record_identity(None, Some((other_jellyfin, "srv-77".into())))
            .await
            .unwrap();
        let last = crate::settings::load(&store).await.unwrap().unwrap();
        assert_eq!(last.identity, crate::settings::Identity::default());

        // With no record in the database, none is written.
        let bare = AppState::build(Store::in_memory(), &stored, env()).unwrap();
        let (provider, _, _) = clients(&bare);
        bare.record_identity(Some((provider, "acct-1".into())), None)
            .await
            .unwrap();
        assert_eq!(crate::settings::load(&bare.store).await.unwrap(), None);
    }

    /// Rule 23: a database with no settings and an environment with none start the service. The
    /// WebDAV root lists the empty `Movies/` and `Shows/`, `/ui` leads to setup, and the jobs that
    /// run at once (the scan loop, the reconcile job and the episode monitor) find the service not
    /// ready and ask neither the provider, TMDB nor the release search anything.
    #[tokio::test]
    async fn the_service_starts_with_an_empty_record() {
        use crate::ui::test_support::{body_text, get};
        let store = Store::in_memory();
        let stored = crate::settings::load_or_seed(&store, &|_| None)
            .await
            .unwrap();
        let app = AppState::build(store.clone(), &stored, env()).expect("the service starts");
        assert!(!app.connections.ready());
        let (shutdown, rx) = tokio::sync::watch::channel(false);
        let jobs = tokio::spawn(crate::scheduler::run(app.clone(), rx));
        tokio::time::timeout(Duration::from_secs(10), async {
            while app.connections.ready_checks() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the scan loop, the reconcile job and the episode monitor looked");
        assert_eq!(app.connections.provider.refused_calls(), 0);
        assert_eq!(app.tmdb_client.refused_requests(), 0);
        assert_eq!(app.connections.scraper.refused_calls(), 0);

        let dav = app.dav_handler();
        let propfind = |path: &str| {
            hyper::Request::builder()
                .method("PROPFIND")
                .uri(path)
                .header("depth", "1")
                .body(http_body_util::Full::new(bytes::Bytes::new()))
                .unwrap()
        };
        let root = dav.handle(propfind("/")).await;
        assert_eq!(root.status(), hyper::StatusCode::MULTI_STATUS);
        let root = body_text(root).await;
        assert!(
            root.contains("/Movies/") && root.contains("/Shows/"),
            "{root}"
        );
        for folder in ["/Movies/", "/Shows/"] {
            let listing = body_text(dav.handle(propfind(folder)).await).await;
            assert_eq!(
                listing.matches(":response>").count(),
                2,
                "{folder} lists only itself: {listing}"
            );
        }

        let ui = crate::ui::UiService::new(app.clone());
        let resp = ui.handle(get("/ui")).await;
        assert_eq!(resp.status(), hyper::StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[hyper::header::LOCATION], "/ui/setup");

        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), jobs)
            .await
            .expect("the jobs stop at shutdown")
            .unwrap();
    }
}
