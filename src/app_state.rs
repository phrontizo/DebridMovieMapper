use crate::acquire::AcquisitionEngine;
use crate::config::ConfigHandle;
use crate::jellyfin_client::JellyfinClient;
use crate::provider::DebridProvider;
use crate::repair::RepairManager;
use crate::scraper::Scraper;
use crate::store::Store;
use crate::tmdb_client::TmdbClient;
use crate::vfs::DebridVfs;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Shared application state, constructed once at startup and cloned (cheaply —
/// every field is an `Arc`/handle) into the background tasks spawned by the
/// scheduler. Future phases (web UI) hang their handles off this struct.
#[derive(Clone)]
pub struct AppState {
    pub provider: Arc<dyn DebridProvider>,
    pub tmdb_client: Arc<TmdbClient>,
    pub vfs: Arc<RwLock<DebridVfs>>,
    pub store: Store,
    pub repair_manager: Arc<RepairManager>,
    /// The running configuration. A job reads it once at the start of each run.
    pub config: ConfigHandle,
    pub jellyfin_client: Option<Arc<JellyfinClient>>,
    pub http_client: reqwest::Client,
    pub scraper: Arc<dyn Scraper>,
    pub engine: Arc<AcquisitionEngine>,
    /// Proxy read-activity tracker (SP3) — stamped by `dav_fs` reads; read by every idle-gated
    /// destructive pass (the upgrade engine's `torrents_idle`, and `all_idle` for dedup removals,
    /// `execute_remove`, the scan loop's same-hash duplicate deletion and selection repoints).
    pub read_activity: Arc<crate::read_activity::ReadActivity>,
    /// Runs the reconcile job and the episode monitor early (`scheduler::periodic_or_nudged`).
    /// Each job subscribes; a nudge is `send_modify(|n| *n = n.wrapping_add(1))`.
    pub reconcile_nudge: tokio::sync::watch::Sender<u64>,
    /// Unix time of the last accepted event, 0 for none: the last one from Jellyfin's Webhook
    /// plugin that `jellyfin_sync::apply_event` applied. The Jellyfin job reads it to back its full
    /// read off to hourly while events arrive (`jellyfin_sync::full_read_due`). Kept in memory, so
    /// a restart starts with none.
    pub jellyfin_events: Arc<std::sync::atomic::AtomicU64>,
}
