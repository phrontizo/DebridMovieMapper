//! What the tests of several parts of the engine share: records, releases, providers and scrapers.

use super::consolidation::consolidate_show_seasons;
use super::copies::{show_copies, ServedFile, ShowCopies};
use super::episodes::upgrade_show_episodes_and_packs;
use super::films::try_upgrade_movie;
use super::library::{prunable_after_swap, Asked};
use super::memory::{with_memo, FAILED, OF_NO_USE, SEARCHED_UNREAD, UNANSWERED};
use super::pass::{run_upgrade_once_with, UpgradePass};
use super::UpgradeSkip;
use crate::acquire::TitleCheck;
use crate::app_state::AppState;
use crate::config::MaxResolution::P2160;
use crate::config::{AcquisitionConfig, Config};
use crate::languages::fixtures::{in_english, keep, reading};
use crate::languages::{Reading, Standing};
use crate::now_unix_secs as now_secs;
use crate::probe::{ProbeError, Probed, Track, TrackKind};
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
use crate::release::{QualitySummary, RawCandidate};
use crate::repair::RepairManager;
use crate::scraper::{MediaKind, MockScraper, Scraper};
use crate::store::{movie_slot, AcquireRequest, OwnedStatus, SelectionEntry, Store};
use crate::tmdb_client::{TitleDetails, TmdbClient};
use crate::torrents::{Files, Origin, TitleCopy, TorrentRecord};
use crate::vfs::{DebridVfs, MediaMetadata, MediaType};
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

/// A copy as the library holds it once the scan has placed its files and the reading job has
/// read them.
pub(super) trait PutRead {
    async fn put_read(&self, hash: String, rec: TitleCopy) -> Result<(), crate::error::AppError>;
    /// Write `rec` as the record of the torrent `hash`, each file of it that the reading job
    /// reads being read: English sound, or no track at all in one marked unverified.
    async fn put_placed(
        &self,
        hash: String,
        rec: TorrentRecord,
    ) -> Result<(), crate::error::AppError>;
}

impl PutRead for Store {
    /// Write the record of the torrent `hash` with a file for the film or for each episode of
    /// `rec`, named by its hash and its episode, and with `rec`'s quality, each read as
    /// [`PutRead::put_placed`] reads it. A copy that is not settled, or of a show and no
    /// episode, is written with its files unread.
    async fn put_read(&self, hash: String, rec: TitleCopy) -> Result<(), crate::error::AppError> {
        use crate::torrents::fixtures::{episode_file, film_file};
        let (id, bytes) = (rec.request.tmdb_id, 2_000_000_000);
        let files: Vec<_> = match rec.request.kind {
            MediaKind::Movie => vec![film_file(&format!("{hash}.mkv"), bytes, id)],
            MediaKind::Series => rec
                .provides
                .iter()
                .map(|&(s, e)| {
                    let path = format!("{hash}/S{s:02}E{e:02}.mkv");
                    episode_file(&path, bytes, id, &[(s, e)])
                })
                .collect(),
        };
        if rec.status != OwnedStatus::Verified || files.is_empty() {
            return self.put_owned(hash, rec).await;
        }
        let files: Vec<_> = files
            .into_iter()
            .map(|file| crate::torrents::FileRecord {
                quality: rec.quality.clone(),
                ..file
            })
            .collect();
        let record = TorrentRecord {
            files: Files::Read(files),
            ..TorrentRecord::single_title(&rec)
        };
        self.put_placed(hash, record).await
    }

    async fn put_placed(
        &self,
        hash: String,
        rec: TorrentRecord,
    ) -> Result<(), crate::error::AppError> {
        for file in crate::languages::files_to_see(&rec, None) {
            let unverified = file.quality.as_ref().is_some_and(|q| q.unverified);
            let sound: &[&str] = if unverified { &[] } else { &["eng"] };
            let read = crate::languages::fixtures::mkv(sound, sound).into();
            let (hash, path) = (hash.clone(), file.path.clone());
            self.put_reading(hash, path, file.bytes, read, 1).await?;
        }
        self.put_torrent(hash, rec).await
    }
}

/// A fresh store on which first-start setup is finished, as every upgrade pass outside the
/// setup-gate test expects.
pub(super) async fn mem_store() -> Store {
    let store = Store::in_memory();
    crate::tasks::test_support::finish_setup(&store).await;
    store
}

/// A provider listing holding a `downloaded` torrent `t<hash>` for each of `hashes`: the upgrade
/// pass counts only listed copies as a title's.
pub(super) fn listing_of(hashes: &[&str]) -> Vec<Torrent> {
    hashes
        .iter()
        .map(|h| Torrent {
            id: format!("t{h}"),
            hash: (*h).into(),
            status: "downloaded".into(),
            ..Default::default()
        })
        .collect()
}

pub(super) fn movie_meta() -> MediaMetadata {
    MediaMetadata {
        title: "M".into(),
        year: Some("2020".into()),
        media_type: MediaType::Movie,
        external_id: Some("tmdb:27205".into()),
    }
}
pub(super) fn movie_req() -> AcquireRequest {
    AcquireRequest {
        imdb_id: "tt1".into(),
        tmdb_id: 27205,
        kind: MediaKind::Movie,
        season: None,
        episode: None,
        original_language: Some("eng".into()),
        spoken_languages: Some(vec![]),
        metadata: movie_meta(),
    }
}
/// Like `movie_req`, but parameterised over tmdb/imdb id — used by the fall-through tests, which
/// exercise distinct titles (`movie_req()`'s fixed 27205/"tt1" is shared by many other tests).
pub(super) fn movie_req_for(tmdb_id: u64, imdb_id: &str) -> AcquireRequest {
    AcquireRequest {
        imdb_id: imdb_id.into(),
        tmdb_id,
        ..movie_req()
    }
}
/// A staged movie candidate as the provider reports it once added as torrent `tnew`: cached,
/// one selected 30 GB video `path`.
pub(super) fn staged_movie_info(hash: &str, path: &str) -> TorrentInfo {
    TorrentInfo {
        id: "tnew".into(),
        hash: hash.into(),
        status: "downloaded".into(),
        files: vec![TorrentFile {
            id: 0,
            path: path.into(),
            bytes: 30_000_000_000,
            selected: 1,
        }],
        links: vec!["https://cdn/new".into()],
        ..Default::default()
    }
}
/// [`remux_candidate`] staged: torrent `tnew` holding `M.2020.1080p.REMUX.mkv`.
pub(super) fn remux_info() -> TorrentInfo {
    staged_movie_info("hnew", "M.2020.1080p.REMUX.mkv")
}
/// The owned movie copy `hold` as the provider lists it: torrent `told`.
pub(super) fn hold_torrent() -> Torrent {
    Torrent {
        id: "told".into(),
        hash: "hold".into(),
        status: "downloaded".into(),
        ..Default::default()
    }
}
/// A mock account listing `listing` whose add stages `info` (the add returns `info.id`) and
/// whose CDN resolves to `https://cdn/new`. Callers set the call logs and failure knobs with
/// struct update syntax.
pub(super) fn staging_mock(listing: Vec<Torrent>, info: TorrentInfo) -> MockProvider {
    MockProvider {
        torrents: listing,
        add_magnet: Some(AddMagnetResponse {
            id: info.id.clone(),
            uri: String::new(),
        }),
        torrent_info: Some(info),
        resolved_url: Some("https://cdn/new".into()),
        ..Default::default()
    }
}
/// A cached REMUX 1080p candidate (a meaningful upgrade over a cached WEB 1080p).
pub(super) fn remux_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "M.2020.1080p.BluRay.REMUX.x265\nRD+".into(),
        info_hash: "hnew".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.1080p.REMUX.mkv".into()),
    }
}
/// A cached WEB 1080p candidate — same tier and resolution as the owned "hold" record.
/// Not a meaningful upgrade; used to verify the no-churn guard.
pub(super) fn web_1080_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "M.2020.1080p.WEB-DL.x265\nRD+".into(),
        info_hash: "hweb".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.1080p.WEB-DL.mkv".into()),
    }
}

/// Deterministic title validator for the upgrade flow tests — title validation has its own
/// coverage in `acquire.rs`; here we want the upgrade staging/swap/prune logic under test,
/// so we never hit the network-backed `TmdbTitleValidator`.
pub(super) struct PassValidator;
#[async_trait]
impl crate::acquire::TitleValidator for PassValidator {
    async fn validate(
        &self,
        _f: &str,
        _n: &str,
        _t: u64,
        _k: MediaKind,
        _s: Option<u32>,
        _e: Option<u32>,
    ) -> TitleCheck {
        TitleCheck::Match
    }
}

/// A title validator with a fixed verdict (e.g. `Unavailable`: TMDB unreachable).
pub(super) struct FixedValidator(pub(super) TitleCheck);
#[async_trait]
impl crate::acquire::TitleValidator for FixedValidator {
    async fn validate(
        &self,
        _f: &str,
        _n: &str,
        _t: u64,
        _k: MediaKind,
        _s: Option<u32>,
        _e: Option<u32>,
    ) -> TitleCheck {
        self.0
    }
}

/// Test prober with a canned result (mirrors `acquire.rs`'s `CannedProber`). The upgrade probe
/// gate fetches from a real CDN in production; in tests we feed it a fixed track set / error.
pub(super) struct CannedProber(pub(super) Result<Vec<Track>, ProbeError>);
#[async_trait]
impl crate::acquire::Prober for CannedProber {
    async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
        self.0.clone().map(Probed::from)
    }
}

/// A prober whose verdict is `VerifyResult::Pass` for a title in English and for one whose
/// languages are unknown: one English audio track, and no subtitle requirement. A copy that
/// passes with no stated language would cost no copy that states one.
pub(super) fn passing_prober() -> Arc<dyn crate::acquire::Prober> {
    Arc::new(CannedProber(Ok(vec![Track {
        kind: TrackKind::Audio,
        language: Some("eng".into()),
        assumed: false,
        ..Default::default()
    }])))
}

/// Default app: a PASSING prober (`VerifyResult::Pass`) so the staging probe gate is satisfied
/// without reaching a real CDN. (Upgrade staging adopts only a `Pass` — an unverifiable `Accept`
/// is rejected — so tests that exercise that rejection use `app_with_prober` with
/// [`unverifiable_prober`].)
pub(super) fn app_with(
    scraper: Arc<dyn Scraper>,
    provider: Arc<dyn DebridProvider>,
    store: Store,
) -> AppState {
    app_with_prober(scraper, provider, store, passing_prober())
}

pub(super) fn app_with_prober(
    scraper: Arc<dyn Scraper>,
    provider: Arc<dyn DebridProvider>,
    store: Store,
    prober: Arc<dyn crate::acquire::Prober>,
) -> AppState {
    app_with_validator(scraper, provider, store, prober, Arc::new(PassValidator))
}

/// A TMDB client whose requests go to [`offline_server`], so an upgrade test that reaches TMDB
/// stays offline and fails fast.
pub(super) fn offline_tmdb() -> TmdbClient {
    TmdbClient::with_base_url("k".into(), offline_server()).unwrap()
}

/// The address of a loopback server answering every request `404` at once (a client error, so
/// nothing is retried or slept on). A plain thread serves it, so the synchronous harness can
/// start one (`TmdbClient::offline` and `CinemetaClient::offline` need a runtime).
pub(super) fn offline_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
pub(super) async fn the_upgrade_test_tmdb_client_answers_404_at_once() {
    let r = tokio::time::timeout(
        Duration::from_secs(5),
        offline_tmdb().details(1, MediaType::Movie),
    )
    .await
    .expect("answers at once");
    let e = r.expect_err("a 404 is an error");
    assert_eq!(e.status(), Some(reqwest::StatusCode::NOT_FOUND));
}

pub(super) fn app_with_validator(
    scraper: Arc<dyn Scraper>,
    provider: Arc<dyn DebridProvider>,
    store: Store,
    prober: Arc<dyn crate::acquire::Prober>,
    validator: Arc<dyn crate::acquire::TitleValidator>,
) -> AppState {
    let mut config =
        Config::from_parts(None, Some("tb".into()), Some("k".into()), None, None, None).unwrap();
    config.acquisition = AcquisitionConfig::default();
    let connections = Arc::new(crate::connections::Connections::with_clients(
        &config,
        Some(provider),
        Arc::new(offline_tmdb()),
        Some(scraper),
        None,
    ));
    let provider: Arc<dyn DebridProvider> = connections.provider.clone();
    let scraper: Arc<dyn Scraper> = connections.scraper.clone();
    let config = crate::config::ConfigHandle::new(config);
    let engine = Arc::new(crate::acquire::AcquisitionEngine::new(
        provider.clone(),
        scraper.clone(),
        validator,
        prober,
        store.clone(),
        config.clone(),
    ));
    let cinemeta = offline_server();
    AppState {
        provider: provider.clone(),
        tmdb_client: connections.tmdb.clone(),
        cinemeta: Arc::new(crate::cinemeta::CinemetaClient::with_base_urls(
            &cinemeta, &cinemeta,
        )),
        vfs: Arc::new(RwLock::new(DebridVfs::new())),
        store,
        repair_manager: Arc::new(RepairManager::new(provider)),
        config,
        jellyfin_client: connections.jellyfin.clone(),
        connections,
        env: Arc::new(crate::config::EnvOnly::from_parts(
            None, None, None, None, None,
        )),
        http_client: reqwest::Client::new(),
        scraper,
        engine,
        read_activity: Arc::new(crate::read_activity::ReadActivity::without_startup_grace()),
        reconcile_nudge: tokio::sync::watch::channel(0).0,
        pick_nudge: tokio::sync::watch::channel(0).0,
        scan_nudge: tokio::sync::watch::channel(0).0,
        run_gate: Arc::new(crate::account_move::RunGate::default()),
        jellyfin_gate: Arc::new(crate::account_move::RunGate::default()),
        redundant_removal: Arc::new(tokio::sync::Mutex::new(())),
        jellyfin_events: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        dedup_wait_said: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        first_scan: Arc::new(crate::app_state::FirstScan::default()),
        env_moved: Arc::from([]),
    }
}

pub(super) const FILM: MediaTypeAndId = (MediaType::Movie, 27205);
pub(super) type MediaTypeAndId = (MediaType, u64);

/// A file of film 27205 at `path`, at `resolution` BluRay.
pub(super) fn film_file_at(path: &str, resolution: u16) -> crate::torrents::FileRecord {
    crate::torrents::FileRecord {
        quality: Some(QualitySummary {
            cached: true,
            source_tier: 6_000,
            resolution,
            unverified: false,
            ..Default::default()
        }),
        ..crate::torrents::fixtures::film_file(path, 1, 27205)
    }
}

/// The film's copies `hold`, added directly at 1080p, whose file is `old.mkv`, and `hnew`,
/// fetched at 720p and not placed yet, whose file is `new.mkv`: the slot is on `hnew`, as a swap
/// has just left it, and both torrents are in the account. `old` and `new` are the readings of
/// the two files.
pub(super) async fn film_just_swapped(old: Option<Reading>, new: Reading) -> (Store, AppState) {
    use crate::torrents::fixtures::{added_directly, fetched, film};
    let store = mem_store().await;
    let title = in_english(film(27205, "Inception", "2010"));
    let hold = added_directly(vec![title.clone()], vec![film_file_at("old.mkv", 1080)]);
    store.put_torrent("hold".into(), hold).await.unwrap();
    let staged = TorrentRecord {
        files: crate::torrents::Files::Unread {
            episodes: vec![],
            quality: film_file_at("new.mkv", 720).quality,
        },
        ..fetched(&title, vec![title.clone()], vec![])
    };
    store.put_torrent("hnew".into(), staged).await.unwrap();
    let entry = SelectionEntry {
        hash: "hnew".into(),
        file_path: "new.mkv".into(),
    };
    store.put_selection(movie_slot(27205), entry).await.unwrap();
    for (hash, path, reading) in [("hold", "old.mkv", old), ("hnew", "new.mkv", Some(new))] {
        let Some(read) = reading else { continue };
        store
            .put_reading(hash.into(), path.into(), 1, read.tracks.into(), 1)
            .await
            .unwrap();
    }
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["hold", "hnew"]),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    let mut config = (*app.config.get()).clone();
    config.acquisition.prefs = crate::languages::fixtures::prefs();
    app.config.set(config);
    (store, app)
}

/// Of `replaced`, the torrents a swap of `title` onto `hnew` prunes, with `present` in the
/// account.
pub(super) async fn pruned_of(
    app: &AppState,
    title: &MediaTypeAndId,
    replaced: &[&str],
    present: &[&str],
    asked: Asked<'_>,
) -> Vec<String> {
    let replaced: Vec<String> = replaced.iter().map(|h| h.to_string()).collect();
    prunable_after_swap(
        app,
        &app.config.get(),
        title,
        &replaced,
        &listing_of(present),
        asked,
    )
    .await
    .into_iter()
    .map(|p| p.hash)
    .collect()
}

pub(super) fn russian() -> Reading {
    reading(&["rus"], &["eng"])
}

pub(super) fn english() -> Reading {
    reading(&["eng"], &["eng"])
}

/// A prober whose tracks can't be read (`Unsupported` → `VerifyResult::Accept`): the release's
/// languages are unchecked.
pub(super) fn unverifiable_prober() -> Arc<dyn crate::acquire::Prober> {
    Arc::new(CannedProber(Err(ProbeError::Unsupported)))
}

/// A `reqwest::Error` carrying HTTP `status`, as TMDB's `fetch_with_retry` surfaces one.
pub(super) fn http_status_error(status: u16) -> reqwest::Error {
    reqwest::Response::from(
        hyper::Response::builder()
            .status(status)
            .body(hyper::body::Bytes::new())
            .unwrap(),
    )
    .error_for_status()
    .unwrap_err()
}

/// A canned TMDB `details` fetcher for the language backfill that counts its calls (so a test
/// can pin "no fetch" / "one fetch per group" without ever reaching the network).
pub(super) fn canned_details<R>(
    calls: Arc<AtomicUsize>,
    result: R,
) -> impl Fn(u64, MediaType) -> std::future::Ready<Result<TitleDetails, reqwest::Error>>
where
    R: Fn() -> Result<TitleDetails, reqwest::Error>,
{
    move |_, _| {
        calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(result())
    }
}

/// TMDB's view of a `fi`-original film whose dialogue is mostly English.
pub(super) fn fi_film_details() -> TitleDetails {
    TitleDetails {
        title: "Film".into(),
        year: Some("2026".into()),
        original_language: Some("fi".into()),
        spoken_languages: vec!["en".into(), "fi".into(), "es".into()],
    }
}

/// A legacy `fi`-original movie (mostly English; spoken languages never fetched) owned as a
/// cached 1080p WEB copy, plus a provider/scraper offering a cached `eng`-audio REMUX upgrade.
pub(super) async fn legacy_fi_film_app(store: &Store) -> AppState {
    store
        .put_read(
            "hold".into(),
            TitleCopy {
                request: AcquireRequest {
                    original_language: Some("fi".into()),
                    spoken_languages: None,
                    ..movie_req()
                },
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(q1080_web()),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: "hold".into(),
                file_path: "old.mkv".into(),
            },
        )
        .await
        .unwrap();
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let prober: Arc<dyn crate::acquire::Prober> = Arc::new(CannedProber(Ok(vec![Track {
        kind: TrackKind::Audio,
        language: Some("eng".into()),
        assumed: false,
        ..Default::default()
    }])));
    app_with_prober(scraper, provider, store.clone(), prober)
}

/// The legacy `fi` film app with its owned copy turned into an account-mirror record: no
/// languages recorded at all (`original_language` and `spoken_languages` both `None`).
pub(super) async fn mirror_film_without_languages_app(store: &Store) -> AppState {
    let app = legacy_fi_film_app(store).await;
    let mut hold = store.get_owned("hold".into()).await.unwrap();
    hold.request.original_language = None;
    hold.origin = Origin::AddedDirectly;
    store.put_read("hold".into(), hold).await.unwrap();
    app
}

/// One owned, selected, present 1080p WEB copy of a movie: the upgrade baseline the REMUX
/// candidate beats. Returns the provider torrent listing it.
pub(super) async fn put_movie_copy(
    store: &Store,
    tmdb_id: u64,
    imdb_id: &str,
    hash: &str,
) -> Torrent {
    store
        .put_read(
            hash.into(),
            TitleCopy {
                request: movie_req_for(tmdb_id, imdb_id),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(q1080_web()),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(tmdb_id),
            SelectionEntry {
                hash: hash.into(),
                file_path: "old.mkv".into(),
            },
        )
        .await
        .unwrap();
    Torrent {
        id: format!("t-{hash}"),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    }
}

/// A provider whose add stages the cached REMUX `hnew` (torrent `tnew`) over `listing`.
pub(super) fn remux_staging_provider(
    listing: Vec<Torrent>,
    deleted: Arc<std::sync::Mutex<Vec<String>>>,
) -> Arc<dyn DebridProvider> {
    Arc::new(MockProvider {
        deleted,
        ..staging_mock(listing, staged_movie_info("hnew", "new.mkv"))
    })
}

/// Put movie `tmdb_id` on user a's list.
pub(super) async fn list_movie(store: &Store, tmdb_id: u64) {
    list_title(store, MediaType::Movie, tmdb_id).await
}

/// Put title `tmdb_id` of `media_type` on user a's list.
pub(super) async fn list_title(store: &Store, media_type: MediaType, tmdb_id: u64) {
    let entry = crate::watchlist::new_entry(
        "a",
        media_type,
        tmdb_id,
        crate::watchlist::EntryOrigin::Ui,
        1,
        false,
    );
    store
        .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], 1)
        .await
        .unwrap();
}

/// The selection of the show's S01E01.
pub(super) async fn show_episode_selection(store: &Store) -> String {
    store
        .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
        .await
        .unwrap()
        .hash
}

pub(super) fn mirror() -> Origin {
    Origin::AddedDirectly
}

/// Re-record `hash`'s owned record as an account-mirror copy (added directly).
pub(super) async fn make_mirror(store: &Store, hash: &str) {
    let mut rec = store.get_owned(hash.into()).await.unwrap();
    rec.origin = mirror();
    store.put_read(hash.into(), rec).await.unwrap();
}

/// The hashes of a title's owned records that DMM fetched, in hash order; account-mirror
/// records (added directly) are left out.
pub(super) async fn engine_hashes(
    store: &Store,
    media_type: MediaType,
    tmdb_id: u64,
) -> Vec<String> {
    store
        .all_copies()
        .await
        .into_iter()
        .filter(|(_, r)| {
            r.request.tmdb_id == tmdb_id
                && matches!(
                    (&r.request.kind, &media_type),
                    (MediaKind::Movie, MediaType::Movie) | (MediaKind::Series, MediaType::Show)
                )
                && r.origin == Origin::Fetched
        })
        .map(|(h, _)| h.to_ascii_lowercase())
        .collect()
}

/// The record of a torrent that holds the one film `rec` names, its one file `path` read and
/// placed as the film's copy with `rec`'s quality.
pub(super) fn with_film_file_read(rec: &TitleCopy, path: &str) -> crate::torrents::TorrentRecord {
    crate::torrents::TorrentRecord {
        files: crate::torrents::Files::Read(vec![crate::torrents::FileRecord {
            path: path.into(),
            bytes: 30_000_000_000,
            placement: crate::torrents::Placement::Film {
                tmdb_id: rec.request.tmdb_id,
            },
            quality: rec.quality.clone(),
            numbering: Default::default(),
        }]),
        ..crate::torrents::TorrentRecord::single_title(rec)
    }
}

/// The film the set tests upgrade (the REMUX candidate's film, IMDB id `tt0027205`), and the
/// other film its set holds (`tt0027206`).
pub(super) const SET_FILM: u64 = 27205;
pub(super) const OTHER_FILM: u64 = 27206;

/// A film as a torrent's record holds it, with its TMDB languages known, so no language
/// backfill runs.
pub(super) fn held_film(tmdb_id: u64, title: &str) -> crate::torrents::HeldTitle {
    crate::torrents::HeldTitle {
        spoken_languages: Some(vec![]),
        ..crate::torrents::fixtures::film(tmdb_id, title, "2020")
    }
}

/// An 8 GB video file placed as the film `tmdb_id`, with `quality`.
pub(super) fn film_file_of(
    path: &str,
    tmdb_id: u64,
    quality: QualitySummary,
) -> crate::torrents::FileRecord {
    crate::torrents::FileRecord {
        quality: Some(quality),
        ..crate::torrents::fixtures::film_file(path, 8_000_000_000, tmdb_id)
    }
}

/// A checked 1080p REMUX copy's quality, which the REMUX candidate does not improve on.
pub(super) fn q1080_remux() -> QualitySummary {
    QualitySummary {
        cached: true,
        source_tier: 8_000,
        resolution: 1080,
        unverified: false,
        ..Default::default()
    }
}

/// The files of a set holding [`SET_FILM`] at `film` and [`OTHER_FILM`] at `other`.
pub(super) fn set_files(
    film: QualitySummary,
    other: QualitySummary,
) -> Vec<crate::torrents::FileRecord> {
    vec![
        film_file_of("Set/M.2020.mkv", SET_FILM, film),
        film_file_of("Set/N.2021.mkv", OTHER_FILM, other),
    ]
}

/// A pass over `records`, each listed as the downloaded torrent `t-<hash>`, whose search finds
/// the cached REMUX `hnew` ([`remux_candidate`]). [`SET_FILM`]'s slot names its file in the
/// last record that holds a copy of it. Returns the app, the scraper and the torrent ids the
/// provider deletes.
pub(super) async fn pass_over(
    store: &Store,
    records: Vec<(&str, crate::torrents::TorrentRecord)>,
) -> (
    AppState,
    Arc<MockScraper>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let (app, deleted) = pass_over_with(store, records, scraper.clone()).await;
    (app, scraper, deleted)
}

/// [`pass_over`] with `scraper` in place of the one that finds the REMUX candidate.
pub(super) async fn pass_over_with(
    store: &Store,
    records: Vec<(&str, crate::torrents::TorrentRecord)>,
    scraper: Arc<dyn Scraper>,
) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
    let mut listing = Vec::new();
    for (hash, rec) in records {
        if let Some(file) = rec.film_copy(SET_FILM) {
            store
                .put_selection(
                    movie_slot(SET_FILM),
                    SelectionEntry {
                        hash: hash.into(),
                        file_path: file.path.clone(),
                    },
                )
                .await
                .unwrap();
        }
        store.put_placed(hash.into(), rec).await.unwrap();
        crate::languages::fixtures::read_every_file(store).await;
        listing.push(Torrent {
            id: format!("t-{hash}"),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        });
    }
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(listing, deleted.clone());
    (app_with(scraper, provider, store.clone()), deleted)
}

/// The hash [`SET_FILM`]'s slot names.
pub(super) async fn set_film_slot(store: &Store) -> String {
    store
        .get_selection(movie_slot(SET_FILM))
        .await
        .unwrap()
        .hash
}

/// The file list of the downloaded torrent `id` (hash `hash`) holding `paths`, each 8 GB and
/// selected.
pub(super) fn listed_files(id: &str, hash: &str, paths: &[&str]) -> TorrentInfo {
    TorrentInfo {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        files: (0u32..)
            .zip(paths)
            .map(|(i, path)| TorrentFile {
                id: i,
                path: (*path).into(),
                bytes: 8_000_000_000,
                selected: 1,
            })
            .collect(),
        ..Default::default()
    }
}

/// The scan's tick after a pass once the idle window is over: the torrent `staged`, when its
/// record's files are unread, has them placed as `files` (each copy with the quality its record
/// holds, `Store::place_unread`) and counts as added long ago. Then dedup runs with removals on
/// over the torrents of `infos`, each listed `downloaded`.
pub(super) async fn dedup_after_the_idle_window(
    app: &AppState,
    staged: &str,
    files: Vec<crate::torrents::FileRecord>,
    infos: &[TorrentInfo],
) {
    if let Some(rec) = app.store.get_torrent(staged.into()).await {
        let placed = crate::torrents::Placed {
            titles: rec.titles.clone(),
            files,
        };
        app.store.place_unread(staged.into(), placed).await.unwrap();
        app.store
            .update_torrent(staged.into(), |rec| {
                rec.added_at = 1;
                true
            })
            .await
            .unwrap();
    }
    let listing: Vec<Torrent> = infos
        .iter()
        .map(|info| Torrent {
            id: info.id.clone(),
            hash: info.hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        })
        .collect();
    let current: Vec<(TorrentInfo, MediaMetadata)> = infos
        .iter()
        .map(|info| (info.clone(), crate::identification::fallback_metadata(info)))
        .collect();
    crate::tasks::dedup_owned(
        app,
        &app.config.get(),
        &listing,
        &std::collections::HashSet::new(),
        &current,
        true,
    )
    .await;
}

/// Say that a language setting changed `ago` seconds ago.
pub(super) async fn languages_changed(store: &Store, ago: u64) {
    let at = (now_secs() - ago).to_string();
    store
        .set_ui_setting("languages_changed_at", at)
        .await
        .unwrap();
}

/// Say that the points changed `ago` seconds ago.
pub(super) async fn points_changed(store: &Store, ago: u64) {
    let at = (now_secs() - ago).to_string();
    store.set_ui_setting("points_changed_at", at).await.unwrap();
}

/// A prober that gives the address of each torrent the tracks set for it.
#[derive(Default)]
pub(super) struct SoundAt {
    pub(super) sounds: std::collections::HashMap<String, Vec<Track>>,
    /// What happens to this store while the next address is probed.
    pub(super) meanwhile: std::sync::Mutex<Option<(Store, Meanwhile)>>,
    /// Every address probed, in order.
    pub(super) probed: std::sync::Mutex<Vec<String>>,
    /// Addresses that give no answer for now, whatever `sounds` holds for them.
    pub(super) silent: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Addresses whose read fails so.
    pub(super) fails: std::sync::Mutex<std::collections::HashMap<String, ProbeError>>,
    /// Addresses whose tracks cannot be parsed.
    pub(super) corrupt: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The codec of the files whose tracks state one.
    pub(super) codecs: std::sync::Mutex<std::collections::HashMap<String, crate::points::Codec>>,
    /// The size of the image of the files that state one, in pixels.
    pub(super) images: std::sync::Mutex<std::collections::HashMap<String, (u32, u32)>>,
}

/// What happens to a store while a pass checks a staged release.
#[derive(Debug, Clone)]
pub(super) enum Meanwhile {
    ALanguageSettingChanges,
    ThePointsChange,
    TheFileListsCannotBeRead,
    /// An admin keeps this file of this torrent.
    AFileIsKept(&'static str, String),
    /// This file of this torrent is read again, of 8 GB, and holds these tracks.
    AFileIsReadAgain(&'static str, String, Vec<Track>),
    /// The same, read this moment.
    AFileIsNewlyRead(&'static str, String, Vec<Track>),
    TheListsCannotBeRead,
    /// The torrent of this hash is recorded so.
    ACopyArrives(&'static str, Box<TorrentRecord>),
}

impl SoundAt {
    pub(super) fn meanwhile(&self, store: &Store, what: Meanwhile) {
        *self.meanwhile.lock().unwrap() = Some((store.clone(), what));
    }
}

#[async_trait]
impl crate::acquire::Prober for SoundAt {
    async fn probe(&self, url: &str) -> Result<Probed, ProbeError> {
        let meanwhile = self.meanwhile.lock().unwrap().take();
        match meanwhile {
            Some((store, Meanwhile::ALanguageSettingChanges)) => languages_changed(&store, 0).await,
            Some((store, Meanwhile::ThePointsChange)) => points_changed(&store, 0).await,
            Some((store, Meanwhile::TheFileListsCannotBeRead)) => {
                store.make_json_table_unreadable("torrent_infos")
            }
            Some((store, Meanwhile::AFileIsKept(hash, path))) => store
                .keep_files(hash.into(), vec![(path, keep(&[]))])
                .await
                .unwrap(),
            Some((store, Meanwhile::AFileIsReadAgain(hash, path, tracks))) => store
                .put_reading(hash.into(), path, 8_000_000_000, tracks.into(), 2)
                .await
                .unwrap(),
            Some((store, Meanwhile::AFileIsNewlyRead(hash, path, tracks))) => store
                .put_reading(hash.into(), path, 8_000_000_000, tracks.into(), now_secs())
                .await
                .unwrap(),
            Some((store, Meanwhile::TheListsCannotBeRead)) => {
                store.make_json_table_unreadable("watchlist")
            }
            Some((store, Meanwhile::ACopyArrives(hash, record))) => {
                store.put_torrent(hash.into(), *record).await.unwrap()
            }
            None => {}
        }
        self.probed.lock().unwrap().push(url.to_string());
        if self.silent.lock().unwrap().contains(url) {
            return Err(ProbeError::Transient);
        }
        if let Some(&error) = self.fails.lock().unwrap().get(url) {
            return Err(error);
        }
        if self.corrupt.lock().unwrap().contains(url) {
            return Err(ProbeError::Corrupt);
        }
        let tracks = self.sounds.get(url).cloned();
        let mut probed = Probed::from(tracks.ok_or(ProbeError::Transient)?);
        probed.video.codec = self.codecs.lock().unwrap().get(url).copied();
        let image = self.images.lock().unwrap().get(url).copied();
        (probed.video.width, probed.video.height) = image.unwrap_or_default();
        Ok(probed)
    }
}

/// What a [`Library`] holds one copy of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holding {
    Film,
    Episode,
    /// A season of two episodes.
    Pack,
}

impl Holding {
    pub(super) fn files(self, tag: &str) -> Vec<crate::torrents::FileRecord> {
        use crate::torrents::fixtures::{episode_file, film_file};
        let episode = |e: u32| {
            let path = format!("S.S01E0{e}.{tag}.mkv");
            episode_file(&path, 8_000_000_000, SHOW_TMDB, &[(1, e)])
        };
        match self {
            Holding::Film => {
                let path = format!("M.2020.{tag}.mkv");
                vec![film_file(&path, 8_000_000_000, SET_FILM)]
            }
            Holding::Episode => vec![episode(1)],
            Holding::Pack => vec![episode(1), episode(2)],
        }
    }

    pub(super) fn slots(self) -> Vec<String> {
        let episode = |e| crate::store::episode_slot(SHOW_TMDB, 1, e);
        match self {
            Holding::Film => vec![movie_slot(SET_FILM)],
            Holding::Episode => vec![episode(1)],
            Holding::Pack => vec![episode(1), episode(2)],
        }
    }

    pub(super) fn title(self) -> crate::torrents::HeldTitle {
        in_english(match self {
            Holding::Film => crate::torrents::fixtures::film(SET_FILM, "M", "2020"),
            _ => crate::torrents::fixtures::show(SHOW_TMDB, "S", "2019"),
        })
    }

    pub(super) fn kind_and_id(self) -> (MediaKind, u64) {
        match self {
            Holding::Film => (MediaKind::Movie, SET_FILM),
            _ => (MediaKind::Series, SHOW_TMDB),
        }
    }

    /// A cached 1080p release of it with the hash `hash`.
    pub(super) fn release(self, hash: &str) -> RawCandidate {
        RawCandidate {
            info_hash: hash.into(),
            ..match self {
                Holding::Film => remux_candidate(),
                Holding::Episode => ep_1080_remux_candidate(),
                Holding::Pack => season_pack_candidate(),
            }
        }
    }
}

/// What a search asks for: the film with this TMDB id, or one episode of the show with it.
pub(super) type Wanted = (u64, Option<(u32, u32)>);

/// A torrent by its hash, with its record and what was read from each of its files.
pub(super) type HeldCopy = (String, TorrentRecord, Vec<Reading>);

/// A cached release that a search for `wanted` finds: one file, or a season pack.
pub(super) struct Offer {
    pub(super) wanted: Wanted,
    pub(super) candidate: RawCandidate,
    /// What its file holds, or `None` when a read of it gives no answer.
    pub(super) tracks: Option<Vec<Track>>,
    /// A season pack's files. Empty for a release of one file.
    pub(super) pack: Vec<PackFile>,
    /// Whether the debrid service holds it ready, as the search says of every offer.
    pub(super) ready: bool,
    /// What goes wrong at the debrid service when it is staged.
    pub(super) fault: Option<Fault>,
}

/// What can go wrong at the debrid service when a release is staged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    /// The add is answered with this HTTP status.
    Refused(u16),
    /// The files cannot be selected, so the release goes on waiting for that.
    SelectionFails,
    /// It is still being looked up and lists no files.
    NoFilesYet,
    /// It counts as ready and lists no files.
    ReadyWithNoFiles,
    /// The add never reaches the debrid service.
    NeverSent,
    /// The add is taken, and every lookup of the torrent is answered with this HTTP status.
    LookupFails(u16),
    /// The selection of its files is answered with this HTTP status, so it waits for that.
    SelectionAnswers(u16),
    /// Every lookup after the first is answered with this HTTP status, or finds no connection.
    LaterLookupsFail(Option<u16>),
    /// The address of its file is asked for and answered with this HTTP status.
    DoesNotResolve(u16),
}

/// `offer`, which `fault` befalls when it is staged.
pub(super) fn faulty(offer: Offer, fault: Fault) -> Offer {
    Offer {
        fault: Some(fault),
        ..offer
    }
}

/// `offer`, which the debrid service does not hold ready after all.
pub(super) fn not_ready(offer: Offer) -> Offer {
    Offer {
        ready: false,
        ..offer
    }
}

/// A file of a season pack on offer: its path, the episode it holds and what it holds (`None`:
/// a read of it gives no answer).
pub(super) type PackFile = (String, (u32, u32), Option<Vec<Track>>);

/// `hash`, a release of `wanted` whose name says `quality` (`720p.WEB-DL`), read as `read`.
pub(super) fn offer(wanted: Wanted, hash: &str, quality: &str, read: Reading) -> Offer {
    let stem = match wanted.1 {
        None => "M.2020".to_string(),
        Some((s, e)) => format!("S.S{s:02}E{e:02}"),
    };
    let resolution = quality.split('.').next().unwrap();
    Offer {
        wanted,
        candidate: RawCandidate {
            name: format!("Torrentio\n{resolution}"),
            description: format!("{stem}.{quality}.x265\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("{stem}.{quality}.mkv")),
        },
        tracks: Some(read.tracks),
        pack: Vec::new(),
        ready: true,
        fault: None,
    }
}

/// `hash`, a pack of season 1 whose name says `quality`, found by the search for its first
/// episode: a file for each of `files`, read as given (`None`: a read gives no answer).
pub(super) fn pack_offer(
    hash: &str,
    quality: &str,
    files: &[((u32, u32), Option<Reading>)],
) -> Offer {
    let resolution = quality.split('.').next().unwrap();
    let path = |(s, e): (u32, u32)| format!("S.S01.{quality}/S.S{s:02}E{e:02}.{quality}.mkv");
    Offer {
        wanted: episode_wanted(E1),
        candidate: RawCandidate {
            name: format!("Torrentio\n{resolution}"),
            description: format!("S.S01.{quality}.x265\nRD+"),
            info_hash: hash.into(),
            file_idx: None,
            file_name: None,
        },
        tracks: None,
        pack: files
            .iter()
            .map(|(episode, read)| {
                let tracks = read.as_ref().map(|r| r.tracks.clone());
                (path(*episode), *episode, tracks)
            })
            .collect(),
        ready: true,
        fault: None,
    }
}

/// The address a [`Shelf`] gives the file `index` of the pack `hash`.
pub(super) fn pack_file_url(hash: &str, index: usize) -> String {
    format!("https://cdn/{hash}/{index}")
}

/// A search that finds the offers of what it is asked for, unless it is down or fails for that,
/// and records what it was asked.
pub(super) struct Offers {
    pub(super) found: Vec<(Wanted, RawCandidate)>,
    pub(super) asked: std::sync::Mutex<Vec<Wanted>>,
    pub(super) down: std::sync::atomic::AtomicBool,
    pub(super) fails_for: std::sync::Mutex<Option<Wanted>>,
}
#[async_trait]
impl Scraper for Offers {
    async fn find(
        &self,
        imdb_id: &str,
        _kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
        let tmdb_id = imdb_id.trim_start_matches("tt").parse().unwrap();
        let wanted = (tmdb_id, season.zip(episode));
        self.asked.lock().unwrap().push(wanted);
        let fails = *self.fails_for.lock().unwrap() == Some(wanted);
        if fails || self.down.load(Ordering::SeqCst) {
            return Err(crate::error::AppError::Config("the search is down".into()));
        }
        let found = self.found.iter().filter(|(w, _)| *w == wanted);
        Ok(found.map(|(_, candidate)| candidate.clone()).collect())
    }
}

pub(super) fn the_film(tmdb_id: u64) -> crate::torrents::HeldTitle {
    in_english(crate::torrents::fixtures::film(tmdb_id, "M", "2020"))
}

pub(super) fn the_show() -> crate::torrents::HeldTitle {
    in_english(crate::torrents::fixtures::show(SHOW_TMDB, "S", "2019"))
}

pub(super) fn episode_file_of(
    path: &str,
    episodes: &[(u32, u32)],
    quality: QualitySummary,
) -> crate::torrents::FileRecord {
    crate::torrents::FileRecord {
        quality: Some(quality),
        ..crate::torrents::fixtures::episode_file(path, 8_000_000_000, SHOW_TMDB, episodes)
    }
}

pub(super) fn unverified(quality: QualitySummary) -> QualitySummary {
    QualitySummary {
        unverified: true,
        ..quality
    }
}

pub(super) const E1: (u32, u32) = (1, 1);
pub(super) const E2: (u32, u32) = (1, 2);
pub(super) const E3: (u32, u32) = (1, 3);

pub(super) fn slot_of(episode: (u32, u32)) -> String {
    crate::store::episode_slot(SHOW_TMDB, episode.0, episode.1)
}

/// A library of torrents whose files have been read, and the debrid account behind it, over
/// several days: the account lists what a pass added and drops what it deleted. The sound is
/// `original`, the subtitles `en`, and every title is in English.
pub(super) struct Shelf {
    pub(super) app: AppState,
    pub(super) offers: Arc<Offers>,
    pub(super) prober: Arc<SoundAt>,
    pub(super) added: Arc<std::sync::Mutex<Vec<String>>>,
    /// The torrents deleted from the account, which it no longer lists.
    pub(super) deleted: Arc<std::sync::Mutex<Vec<String>>>,
    /// How many times yet the debrid service fails to delete each of these.
    pub(super) fail_deletes: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
    pub(super) listings: Arc<AtomicUsize>,
    /// The file list of every torrent, by hash, which is its id too.
    infos: std::collections::HashMap<String, TorrentInfo>,
    /// What the scan places of each release a search finds.
    pub(super) placed: std::collections::HashMap<String, crate::torrents::Placed>,
    /// The show's episodes TMDB lists as aired. With none, nothing is consolidated.
    aired: std::sync::Mutex<Vec<(u32, u32)>>,
}

impl Shelf {
    /// The torrents `copies`, each a hash, its record and what was read from each of its files,
    /// with the releases `offers` to be found. No slot is written.
    pub(super) async fn new(
        copies: Vec<(&str, TorrentRecord, Vec<Reading>)>,
        offers: Vec<Offer>,
    ) -> Shelf {
        let store = mem_store().await;
        let listed = |hash: &str, files: &[crate::torrents::FileRecord]| {
            let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
            TorrentInfo {
                links: vec![format!("https://cdn/{hash}"); files.len()],
                ..listed_files(hash, hash, &paths)
            }
        };
        let mut infos = std::collections::HashMap::new();
        let mut torrents = Vec::new();
        for (hash, record, reads) in copies {
            for (file, read) in record.read_files().iter().zip(reads) {
                let path = file.path.clone();
                store
                    .put_reading(hash.into(), path, file.bytes, read.tracks.into(), 1)
                    .await
                    .unwrap();
            }
            infos.insert(hash.to_string(), listed(hash, record.read_files()));
            torrents.push(Torrent {
                id: hash.into(),
                hash: hash.into(),
                status: "downloaded".into(),
                ..Default::default()
            });
            store.put_torrent(hash.into(), record).await.unwrap();
        }
        // The file lists as the last scan cached them.
        let cached = infos.iter().map(|(id, info)| (id.clone(), info.clone()));
        store.put_infos(cached.collect()).await.unwrap();
        let mut placed = std::collections::HashMap::new();
        let mut sounds = std::collections::HashMap::new();
        let mut found = Vec::new();
        let (mut unready, mut faults) = (Vec::new(), Vec::new());
        for offer in offers {
            let hash = offer.candidate.info_hash.clone();
            if !offer.ready {
                unready.push(hash.clone());
            }
            if let Some(fault) = offer.fault {
                faults.push((hash.clone(), fault));
            }
            if !offer.pack.is_empty() {
                let mut files = Vec::new();
                let mut links = Vec::new();
                for (index, (path, episode, tracks)) in offer.pack.into_iter().enumerate() {
                    let url = pack_file_url(&hash, index);
                    if let Some(tracks) = tracks {
                        sounds.insert(url.clone(), tracks);
                    }
                    links.push(url);
                    files.push(crate::torrents::fixtures::episode_file(
                        &path,
                        8_000_000_000,
                        SHOW_TMDB,
                        &[episode],
                    ));
                }
                let info = TorrentInfo {
                    links,
                    ..listed(&hash, &files)
                };
                infos.insert(hash.clone(), info);
                let titles = vec![the_show()];
                placed.insert(hash.clone(), crate::torrents::Placed { titles, files });
                found.push((offer.wanted, offer.candidate));
                continue;
            }
            let path = offer.candidate.file_name.clone().unwrap();
            let (title, file) = match offer.wanted {
                (film, None) => (
                    the_film(film),
                    crate::torrents::fixtures::film_file(&path, 8_000_000_000, film),
                ),
                (show, Some(episode)) => (
                    the_show(),
                    crate::torrents::fixtures::episode_file(&path, 8_000_000_000, show, &[episode]),
                ),
            };
            // One the library holds is listed as its record has it.
            (infos.entry(hash.clone()))
                .or_insert_with(|| listed(&hash, std::slice::from_ref(&file)));
            let titles = vec![title];
            let files = vec![file];
            placed.insert(hash.clone(), crate::torrents::Placed { titles, files });
            if let Some(tracks) = offer.tracks {
                sounds.insert(format!("https://cdn/{hash}"), tracks);
            }
            found.push((offer.wanted, offer.candidate));
        }
        for hash in unready {
            infos.get_mut(&hash).unwrap().status = "downloading".into();
        }
        let mut refused = std::collections::HashMap::new();
        let mut fail_select_ids = std::collections::HashSet::new();
        let mut never_sent = std::collections::HashSet::new();
        let mut lookups_fail = std::collections::HashMap::new();
        let mut select_status = std::collections::HashMap::new();
        let mut later_info_status = std::collections::HashMap::new();
        let mut resolve_status = std::collections::HashMap::new();
        for (hash, fault) in faults {
            let info = infos.get_mut(&hash).unwrap();
            match fault {
                Fault::Refused(status) => {
                    refused.insert(hash, status);
                }
                Fault::SelectionFails => {
                    info.status = "waiting_files_selection".into();
                    fail_select_ids.insert(hash);
                }
                Fault::NoFilesYet => {
                    info.status = "magnet_conversion".into();
                    info.files.clear();
                }
                Fault::ReadyWithNoFiles => info.files.clear(),
                Fault::NeverSent => {
                    never_sent.insert(hash);
                }
                Fault::LookupFails(status) => {
                    lookups_fail.insert(hash, status);
                }
                Fault::SelectionAnswers(status) => {
                    info.status = "waiting_files_selection".into();
                    select_status.insert(hash, status);
                }
                Fault::LaterLookupsFail(status) => {
                    info.status = "waiting_files_selection".into();
                    later_info_status.insert(hash, status);
                }
                Fault::DoesNotResolve(status) => {
                    resolve_status.insert(hash, status);
                }
            }
        }
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listings = Arc::new(AtomicUsize::new(0));
        let fail_deletes = Arc::new(std::sync::Mutex::default());
        // Each file resolves to its own link: a pack's files are read one by one.
        let provider = MockProvider {
            torrents,
            torrent_info_by_id: infos.clone(),
            resolve_by_link: true,
            lists_what_changed: true,
            fail_deletes: fail_deletes.clone(),
            added: added.clone(),
            deleted: deleted.clone(),
            get_torrents_calls: listings.clone(),
            add_magnet_status: refused,
            fail_add_magnet_hashes: never_sent,
            fail_select_ids,
            info_status: lookups_fail,
            select_status,
            later_info_status,
            resolve_status,
            ..Default::default()
        };
        let offers = Arc::new(Offers {
            found,
            asked: std::sync::Mutex::new(Vec::new()),
            down: std::sync::atomic::AtomicBool::new(false),
            fails_for: std::sync::Mutex::new(None),
        });
        let prober = Arc::new(SoundAt {
            sounds,
            ..Default::default()
        });
        let app = app_with_prober(offers.clone(), Arc::new(provider), store, prober.clone());
        let mut config = (*app.config.get()).clone();
        config.acquisition.prefs = crate::languages::fixtures::prefs();
        app.config.set(config);
        Shelf {
            app,
            offers,
            prober,
            added,
            deleted,
            fail_deletes,
            listings,
            infos,
            placed,
            aired: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// [`Shelf::new`] with a slot for each film and episode, on the first copy of it.
    pub(super) async fn with_slots(
        copies: Vec<(&str, TorrentRecord, Vec<Reading>)>,
        offers: Vec<Offer>,
    ) -> Shelf {
        let mut slots = Vec::new();
        for (hash, record, _) in &copies {
            for file in record.read_files() {
                for slot in crate::languages::slots_of(&file.placement) {
                    let entry = SelectionEntry {
                        hash: hash.to_string(),
                        file_path: file.path.clone(),
                    };
                    slots.push((slot, entry));
                }
            }
        }
        let shelf = Shelf::new(copies, offers).await;
        for (slot, entry) in slots {
            let store = &shelf.app.store;
            store.create_selection_if_absent(slot, entry).await.unwrap();
        }
        shelf
    }

    /// The film [`SET_FILM`] held as `hold`, a torrent added directly.
    pub(super) async fn film(quality: QualitySummary, read: Reading, offers: Vec<Offer>) -> Shelf {
        let file = film_file_of("M.2020.old.mkv", SET_FILM, quality);
        let record =
            crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file]);
        Shelf::with_slots(vec![("hold", record, vec![read])], offers).await
    }

    /// The torrent `hold`, added directly, with one file for each of `episodes`.
    pub(super) fn episodes(
        episodes: &[((u32, u32), QualitySummary, Reading)],
    ) -> (&'static str, TorrentRecord, Vec<Reading>) {
        let files = episodes
            .iter()
            .map(|(ep, quality, _)| episode_file_of(&Shelf::old_path(*ep), &[*ep], quality.clone()))
            .collect();
        let record = crate::torrents::fixtures::added_directly(vec![the_show()], files);
        let reads = episodes.iter().map(|(_, _, read)| read.clone()).collect();
        ("hold", record, reads)
    }

    /// The path of the file `hold` has for an episode.
    pub(super) fn old_path((s, e): (u32, u32)) -> String {
        format!("S.S{s:02}E{e:02}.old.mkv")
    }

    pub(super) async fn change_config(&self, change: impl FnOnce(&mut Config)) {
        let mut config = (*self.app.config.get()).clone();
        change(&mut config);
        self.app.config.set(config);
    }

    /// One upgrade pass, in which TMDB is asked for no languages and lists the episodes set by
    /// [`Shelf::airs`] as aired, none by default, so that nothing is consolidated.
    pub(super) async fn pass(&self) {
        let pairs = self.aired.lock().unwrap().clone();
        run_upgrade_once_with(
            &self.app,
            |_, _| async { panic!("every title has its languages") },
            |_| {
                let pairs = pairs.clone();
                async move {
                    crate::tasks::AiredEpisodes {
                        complete: !pairs.is_empty(),
                        pairs,
                        ..Default::default()
                    }
                }
            },
        )
        .await;
    }

    /// TMDB lists `episodes` of the show as aired from now on.
    pub(super) fn airs(&self, episodes: &[(u32, u32)]) {
        *self.aired.lock().unwrap() = episodes.to_vec();
    }

    /// One visit of the show's episodes and packs, without consolidation, and how many releases
    /// it adopted, whatever for.
    pub(super) async fn visit_the_show(&self) -> usize {
        let pass = UpgradePass::new(&self.app);
        let listing = self.app.provider.get_torrents().await.unwrap();
        pass.listing.set(listing).unwrap();
        let hashes = self.holds().await;
        upgrade_show_episodes_and_packs(&pass, SHOW_TMDB, &hashes, Duration::ZERO).await;
        pass.swaps.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The addresses probed since the last call.
    pub(super) fn probed(&self) -> Vec<String> {
        std::mem::take(&mut *self.prober.probed.lock().unwrap())
    }

    /// Whether the release `hash` is on the show's blacklist.
    pub(super) async fn blacklisted(&self, hash: &str) -> bool {
        let store = &self.app.store;
        store
            .is_blacklisted(MediaKind::Series, SHOW_TMDB, hash.into())
            .await
    }

    /// The scan's tick once the idle window is over: it caches the file lists, places the files
    /// of what a pass staged, and runs dedup and the selection repoint.
    pub(super) async fn scan(&self) {
        let store = &self.app.store;
        let config = self.app.config.get();
        let listing = self.app.provider.get_torrents().await.unwrap();
        let infos: Vec<TorrentInfo> = listing
            .iter()
            .map(|t| self.infos[&t.hash].clone())
            .collect();
        store
            .put_infos(infos.iter().map(|i| (i.id.clone(), i.clone())).collect())
            .await
            .unwrap();
        for t in &listing {
            let Some(placed) = self.placed.get(&t.hash) else {
                continue;
            };
            store
                .place_unread(t.hash.clone(), placed.clone())
                .await
                .unwrap();
            store
                .update_torrent(t.hash.clone(), |rec| {
                    rec.added_at = 1;
                    true
                })
                .await
                .unwrap();
        }
        let current: Vec<(TorrentInfo, MediaMetadata)> = infos
            .into_iter()
            .map(|info| {
                let meta = crate::identification::fallback_metadata(&info);
                (info, meta)
            })
            .collect();
        let hidden = std::collections::HashSet::new();
        crate::tasks::dedup_owned(&self.app, &config, &listing, &hidden, &current, true).await;
        crate::selection::repoint_to_better_copies(
            store,
            &self.app.read_activity,
            Duration::from_secs(300),
            &hidden,
            &crate::tasks::test_support::shown_as_identified(current),
            &config.acquisition.prefs,
        )
        .await;
    }

    /// A day of the library: the pass, then the scan.
    pub(super) async fn day(&self) {
        self.pass().await;
        self.scan().await;
    }

    pub(super) fn added(&self) -> Vec<String> {
        self.added.lock().unwrap().clone()
    }

    /// What was searched for since the last call.
    pub(super) fn asked(&self) -> Vec<Wanted> {
        std::mem::take(&mut *self.offers.asked.lock().unwrap())
    }

    /// The hashes of the torrents it holds, sorted.
    pub(super) async fn holds(&self) -> Vec<String> {
        let records = self.app.store.all_torrents().await;
        let mut hashes: Vec<String> = records.into_iter().map(|(hash, _)| hash).collect();
        hashes.sort();
        hashes
    }

    /// The hash `slot` names, `nothing` when there is no such slot.
    pub(super) async fn serves(&self, slot: String) -> String {
        let entry = self.app.store.get_selection(slot).await;
        entry.map_or("nothing".into(), |entry| entry.hash)
    }

    /// When a search last found nothing for the file `path` of `hold`.
    pub(super) async fn searched(&self, path: &str) -> Option<u64> {
        let readings = self.app.store.all_readings().await;
        readings["hold"][path].searched_at
    }

    /// When a search last found nothing for the file `path` of `hash`.
    pub(super) async fn searched_in(&self, hash: &str, path: &str) -> Option<u64> {
        let readings = self.app.store.all_readings().await;
        readings.get(hash)?.get(path)?.searched_at
    }

    /// Note that the last search for that file was `ago` seconds ago.
    pub(super) async fn searched_ago(&self, path: &str, ago: u64) {
        self.app
            .store
            .note_searched("hold".into(), path.into(), now_secs() - ago)
            .await
            .unwrap();
    }
}

pub(super) const FILM_WANTED: Wanted = (SET_FILM, None);
pub(super) const OLD_FILM: &str = "M.2020.old.mkv";

pub(super) fn episode_wanted(episode: (u32, u32)) -> Wanted {
    (SHOW_TMDB, Some(episode))
}

/// A reading of an English sound track of this format and these channels, with English
/// subtitles.
pub(super) fn heard(format: crate::points::Sound, channels: u32) -> Reading {
    let mut read = english();
    (read.tracks[0].format, read.tracks[0].channels) = (Some(format), Some(channels));
    read
}

/// Store what 99f926c read of the file `path` of `hash`: its tracks, in English, and its video,
/// which says nothing.
pub(super) fn read_before_the_sound(store: &Store, hash: &str, path: &str) {
    let row = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"eng"},{"kind":"Subtitle","language":"eng"}],"video":{"codec":null,"picture":null,"width":0,"height":0}}"#;
    store.put_raw_row("file_languages", &format!("{hash}|{path}"), row.as_bytes());
}

/// Store what the build before commentaries were read stored of the file `path` of `hash`: sound
/// tracks in these languages and English subtitles, none of them known to be a commentary.
pub(super) fn read_before_commentaries(store: &Store, hash: &str, path: &str, sound: &[&str]) {
    let before = Reading {
        commentary_read: false,
        ..reading(sound, &["eng"])
    };
    let row = serde_json::to_vec(&before).unwrap();
    store.put_raw_row("file_languages", &format!("{hash}|{path}"), &row);
}

/// "Never" for the kinds `change` ticks, set long ago.
pub(super) async fn rule_out(shelf: &Shelf, change: impl FnOnce(&mut crate::points::Points)) {
    shelf
        .change_config(|c| change(&mut c.acquisition.prefs.points))
        .await;
}

/// Store a reading of the file `path` of `hash` in English as a build from before the picture
/// was read left it, so the file is due for that.
pub(super) fn read_before_the_picture(store: &Store, hash: &str, path: &str) {
    let row = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"eng"},{"kind":"Subtitle","language":"eng"}]}"#;
    store.put_raw_row("file_languages", &format!("{hash}|{path}"), row.as_bytes());
}

/// The film `id` in a torrent of its own, `hash`, added directly.
pub(super) fn film_copy_at(
    hash: &str,
    id: u64,
    quality: QualitySummary,
    read: Reading,
) -> HeldCopy {
    let file = film_file_of(&format!("{hash}/{OLD_FILM}"), id, quality);
    let record = crate::torrents::fixtures::added_directly(vec![the_film(id)], vec![file]);
    (hash.to_string(), record, vec![read])
}

/// [`SET_FILM`], an episode alone, or a pack's first of two episodes, held as `hold` at
/// `quality` and read as `read`, with the offers `offers` gives for it. The pack's second file
/// is a 1080p Remux in English.
pub(super) async fn held_as_each(
    quality: QualitySummary,
    read: Reading,
    offers: impl Fn(Wanted) -> Vec<Offer>,
) -> Vec<(Shelf, String)> {
    let wanted = episode_wanted(E1);
    let film = Shelf::film(quality.clone(), read.clone(), offers(FILM_WANTED)).await;
    let alone = vec![Shelf::episodes(&[(E1, quality.clone(), read.clone())])];
    let alone = Shelf::with_slots(alone, offers(wanted)).await;
    let pack = vec![Shelf::episodes(&[
        (E1, quality, read),
        (E2, q1080_remux(), english()),
    ])];
    let pack = Shelf::with_slots(pack, offers(wanted)).await;
    vec![
        (film, movie_slot(SET_FILM)),
        (alone, slot_of(E1)),
        (pack, slot_of(E1)),
    ]
}

/// [`pack_offer`] whose name says H.264 and not HEVC.
pub(super) fn h264_pack_offer(
    hash: &str,
    quality: &str,
    files: &[((u32, u32), Option<Reading>)],
) -> Offer {
    let mut pack = pack_offer(hash, quality, files);
    pack.candidate.description = format!("S.S01.{quality}.x264\nRD+");
    pack
}

/// Season 1 held as singles, `h1` to `h3`, the first of `first` and the others 1080p WEB in
/// H.264, all in English, with the pack `hpack` in 1080p WEB H.264 and `offers` to be had.
pub(super) async fn a_season_of_singles(first: QualitySummary, offers: Vec<Offer>) -> Shelf {
    let h264 = |q| QualitySummary {
        codec: Some(crate::points::Codec::H264),
        ..q
    };
    let copies = vec![
        single("h1", E1, first, english()),
        single("h2", E2, h264(q1080_web()), english()),
        single("h3", E3, h264(q1080_web()), english()),
    ];
    let episodes = season(3);
    let pack = h264_pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
    let mut all = vec![pack];
    all.extend(offers);
    let shelf = Shelf::with_slots(copies, all).await;
    shelf.airs(&episodes);
    shelf
}

/// `days` days of `shelf`, whose search for each file of `hold` ages with them. Gives how many
/// searches were made, and each release added with its day.
pub(super) async fn over_days(shelf: &Shelf, days: u64) -> (usize, Vec<(u64, String)>) {
    let store = &shelf.app.store;
    let (mut searches, mut added) = (0, Vec::new());
    for day in 1..=days {
        if day > 1 {
            days_pass_in_memory(&shelf.app, 1);
            let readings = store.all_readings().await.remove("hold");
            for (path, reading) in readings.unwrap_or_default() {
                if let Some(at) = reading.searched_at {
                    shelf.searched_ago(&path, now_secs() - at + DAY).await;
                }
            }
        }
        shelf.asked();
        let before = shelf.added().len();
        shelf.day().await;
        searches += shelf.asked().len();
        let new = shelf.added().split_off(before);
        added.extend(new.into_iter().map(|hash| (day, hash)));
    }
    (searches, added)
}

/// What stands beside `hold` in [`the_question_before_staging_answers_as_dedup_does`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Beside {
    /// It states the wanted language.
    Right,
    /// Its name gives another language alone, and its tracks state none.
    Dub,
    /// Its tracks state another language.
    Wrong,
    /// Its tracks state no language, and nor does its name.
    NotStated,
    /// Nobody has read it. It is in the wanted language.
    Unread,
    /// It lacks the wanted subtitles.
    Unchecked,
}

/// What a release is offered for there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OfferedFor {
    Film,
    /// An episode held alone.
    ASingle,
    /// One episode of a pack.
    PartOfAPack,
    /// A pack of two episodes.
    APack,
}

impl OfferedFor {
    /// The episodes `hold` holds, and those the release does.
    pub(super) fn episodes(self) -> [&'static [(u32, u32)]; 2] {
        match self {
            OfferedFor::Film => [&[], &[]],
            OfferedFor::ASingle => [&[E1], &[E1]],
            OfferedFor::PartOfAPack => [&[E1, E2], &[E1]],
            OfferedFor::APack => [&[E1, E2], &[E1, E2]],
        }
    }

    /// The torrent `hash` with a copy of the film, or of each of `episodes`, at `quality`.
    pub(super) fn copy(
        self,
        hash: &str,
        episodes: &[(u32, u32)],
        quality: &QualitySummary,
        sound: Beside,
    ) -> HeldCopy {
        let tag = if sound == Beside::Dub { ".RUS" } else { "" };
        let read = match sound {
            Beside::Right | Beside::Unread => english(),
            Beside::Wrong => russian(),
            Beside::Dub | Beside::NotStated => reading(&["?"], &["eng"]),
            Beside::Unchecked => reading(&["eng"], &[]),
        };
        let (title, files) = match self {
            OfferedFor::Film => {
                let path = format!("{hash}/M.2020{tag}.mkv");
                let file = film_file_of(&path, SET_FILM, quality.clone());
                (the_film(SET_FILM), vec![file])
            }
            _ => {
                let file = |&(s, e): &(u32, u32)| {
                    let path = format!("{hash}/S.S{s:02}E{e:02}{tag}.mkv");
                    episode_file_of(&path, &[(s, e)], quality.clone())
                };
                (the_show(), episodes.iter().map(file).collect())
            }
        };
        let reads = match sound {
            Beside::Unread => Vec::new(),
            _ => vec![read; files.len()],
        };
        let record = crate::torrents::fixtures::added_directly(vec![title], files);
        (hash.to_string(), record, reads)
    }

    /// The slots of the film or of `episodes`.
    pub(super) fn slots(self, episodes: &[(u32, u32)]) -> Vec<String> {
        match self {
            OfferedFor::Film => vec![movie_slot(SET_FILM)],
            _ => episodes.iter().copied().map(slot_of).collect(),
        }
    }
}

/// `hold` at `own`, which has every slot, beside `hother` of the quality and the sound given,
/// which holds what is offered and with `holds_more` a further episode. A 1080p WEB HEVC release
/// in English is on offer.
pub(super) async fn beside_another(
    offered: OfferedFor,
    own: &QualitySummary,
    (beside, quality, holds_more): (Beside, &QualitySummary, bool),
    picked: bool,
) -> Shelf {
    let [held, new] = offered.episodes();
    let others: Vec<_> = (new.iter().copied())
        .chain(holds_more.then_some(E3))
        .collect();
    let copies = [
        offered.copy("hold", held, own, Beside::Right),
        offered.copy("hother", &others, quality, beside),
    ];
    let name = "1080p.WEB-DL";
    let offer = match offered {
        OfferedFor::Film => offer(FILM_WANTED, "hnew", name, english()),
        OfferedFor::APack => pack_offer("hnew", name, &in_english_pack(new)),
        _ => offer(episode_wanted(E1), "hnew", name, english()),
    };
    let shelf = Shelf::with_slots(by_name(&copies), vec![offer]).await;
    if picked {
        for slot in offered.slots(held) {
            pick(&shelf.app.store, slot, "hold", &[]).await;
        }
    }
    shelf
}

/// The slots a live pick holds, sorted.
pub(super) async fn picked_slots(shelf: &Shelf) -> Vec<String> {
    let marks = shelf.app.store.try_live_slot_picks().await.unwrap();
    let mut slots: Vec<String> = marks.into_keys().collect();
    slots.sort();
    slots
}

pub(super) const EVERY_OFFER: [OfferedFor; 4] = [
    OfferedFor::Film,
    OfferedFor::ASingle,
    OfferedFor::PartOfAPack,
    OfferedFor::APack,
];

/// 480p WEB, which has fewer points than anything else here that is not on "Never".
pub(super) fn q480_web() -> QualitySummary {
    QualitySummary {
        resolution: 480,
        ..q720_web()
    }
}

pub(super) const E4: (u32, u32) = (1, 4);

/// The torrent `hash` is recorded as `record`, with a slot for each episode that has none.
pub(super) async fn arrives(store: &Store, hash: &str, record: &TorrentRecord) {
    let put = store.put_torrent(hash.into(), record.clone());
    put.await.unwrap();
    for file in record.read_files() {
        for slot in crate::languages::slots_of(&file.placement) {
            let entry = SelectionEntry {
                hash: hash.into(),
                file_path: file.path.clone(),
            };
            store.create_selection_if_absent(slot, entry).await.unwrap();
        }
    }
}

/// Everything the pass remembers with its time was noted `days` days earlier.
pub(super) fn days_pass_in_memory(app: &AppState, days: u64) {
    fn age<K>(map: &mut std::collections::HashMap<K, u64>, days: u64) {
        map.values_mut().for_each(|at| *at -= days * DAY);
    }
    with_memo(&OF_NO_USE, app, |m| age(m, days));
    with_memo(&FAILED, app, |m| age(m, days));
    with_memo(&SEARCHED_UNREAD, app, |m| age(m, days));
    with_memo(&UNANSWERED, app, |m| {
        m.values_mut().for_each(|noted| noted.last -= days * DAY);
    });
    app.engine.age_undone_upgrades(days * DAY);
}

/// The films each checked at their id, so that the first is the one checked longest ago.
pub(super) async fn checked_in_order(shelf: &Shelf, ids: std::ops::RangeInclusive<u64>) {
    for id in ids {
        let store = &shelf.app.store;
        let checked = store.set_upgrade_checked(&MediaType::Movie, id, id);
        checked.await.unwrap();
    }
}

/// What a day leaves of the library: the torrents it holds and the copy each episode slot of
/// `episodes` names.
pub(super) async fn left_of(shelf: &Shelf, episodes: &[(u32, u32)]) -> (Vec<String>, Vec<String>) {
    let mut slots = Vec::new();
    for &episode in episodes {
        slots.push(shelf.serves(slot_of(episode)).await);
    }
    (shelf.holds().await, slots)
}

/// A second day adds, moves and deletes nothing.
pub(super) async fn the_next_day_changes_nothing(
    shelf: &Shelf,
    episodes: &[(u32, u32)],
    case: &str,
) {
    let (added, left) = (shelf.added(), left_of(shelf, episodes).await);
    shelf.day().await;
    assert_eq!(shelf.added(), added, "{case}: the next day");
    assert_eq!(left_of(shelf, episodes).await, left, "{case}: the next day");
}

/// A film, an episode alone and an episode of a pack, each held in Russian, with the path of
/// the file and what is searched for.
pub(super) async fn held_in_russian(
    offers: impl Fn(Wanted) -> Vec<Offer>,
) -> Vec<(Shelf, String, Wanted)> {
    let wanted = episode_wanted(E1);
    let file = film_file_of(OLD_FILM, SET_FILM, q1080_remux());
    let film = crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file]);
    let film = ("hold", film, vec![russian()]);
    let single = Shelf::episodes(&[(E1, q1080_remux(), russian())]);
    let pack = Shelf::episodes(&[
        (E1, q1080_remux(), russian()),
        (E2, q1080_remux(), english()),
    ]);
    let mut shelves = Vec::new();
    for (copy, path, wanted) in [
        (film, OLD_FILM.to_string(), FILM_WANTED),
        (single, Shelf::old_path(E1), wanted),
        (pack, Shelf::old_path(E1), wanted),
    ] {
        let shelf = Shelf::with_slots(vec![copy], offers(wanted)).await;
        shelves.push((shelf, path, wanted));
    }
    shelves
}

pub(super) const DAY: u64 = 86_400;

/// The films 1 to `count`, each a Russian copy added directly, and an English release of each.
pub(super) fn russian_films(count: u64) -> (Vec<HeldCopy>, Vec<Offer>) {
    let copies = (1..=count)
        .map(|id| {
            let file = film_file_of(OLD_FILM, id, q1080_web());
            let record = crate::torrents::fixtures::added_directly(vec![the_film(id)], vec![file]);
            (format!("hold{id:02}"), record, vec![russian()])
        })
        .collect();
    let offers = (1..=count)
        .map(|id| {
            offer(
                (id, None),
                &format!("hnew{id:02}"),
                "1080p.WEB-DL",
                english(),
            )
        })
        .collect();
    (copies, offers)
}

pub(super) fn by_name(copies: &[HeldCopy]) -> Vec<(&str, TorrentRecord, Vec<Reading>)> {
    copies
        .iter()
        .map(|(hash, record, reads)| (hash.as_str(), record.clone(), reads.clone()))
        .collect()
}

/// The torrent `hash`, added directly, holding `episode` alone in a file of `quality`, read as
/// `read`.
pub(super) fn single(
    hash: &str,
    episode: (u32, u32),
    quality: QualitySummary,
    read: Reading,
) -> (&str, TorrentRecord, Vec<Reading>) {
    let path = format!("{hash}/S.S{:02}E{:02}.mkv", episode.0, episode.1);
    let file = episode_file_of(&path, &[episode], quality);
    let record = crate::torrents::fixtures::added_directly(vec![the_show()], vec![file]);
    (hash, record, vec![read])
}

/// The episodes 1 to `count` of season 1.
pub(super) fn season(count: u32) -> Vec<(u32, u32)> {
    (1..=count).map(|e| (1, e)).collect()
}

/// `hold`, a pack of `episodes` in files of `quality` in Russian.
pub(super) fn russian_pack(
    episodes: &[(u32, u32)],
    quality: QualitySummary,
) -> (&'static str, TorrentRecord, Vec<Reading>) {
    let held: Vec<_> = episodes
        .iter()
        .map(|&episode| (episode, quality.clone(), russian()))
        .collect();
    Shelf::episodes(&held)
}

/// A release in English of each of `episodes` alone, `hnew<episode>`, whose name says
/// `quality`.
pub(super) fn english_singles(episodes: &[(u32, u32)], quality: &str) -> Vec<Offer> {
    episodes
        .iter()
        .map(|&(s, e)| {
            offer(
                episode_wanted((s, e)),
                &format!("hnew{e}"),
                quality,
                english(),
            )
        })
        .collect()
}

/// A pack of `episodes` in English.
pub(super) fn in_english_pack(episodes: &[(u32, u32)]) -> Vec<((u32, u32), Option<Reading>)> {
    episodes.iter().map(|&ep| (ep, Some(english()))).collect()
}

/// An 8 GB video file `path` of a cached file list.
pub(super) fn feature_file(id: u32, path: &str) -> TorrentFile {
    TorrentFile {
        id,
        path: path.into(),
        bytes: 8_000_000_000,
        selected: 1,
    }
}

/// The cached file list of the torrent `id`, whose hash is `hash`: one feature-length video, as
/// the scan caches for a torrent of one film. An unread torrent added directly with such a list
/// is pruned when its film's swap replaces it (ruling 26).
pub(super) async fn cache_one_feature(store: &Store, id: &str, hash: &str) {
    store
        .put_infos(vec![(
            id.into(),
            TorrentInfo {
                id: id.into(),
                hash: hash.into(),
                status: "downloaded".into(),
                files: vec![feature_file(0, "M.2020.mkv")],
                ..Default::default()
            },
        )])
        .await
        .unwrap();
}

/// The cached file list of the torrent `t-<hash>`, holding `files`.
pub(super) async fn cache_files(store: &Store, hash: &str, files: Vec<TorrentFile>) {
    store
        .put_infos(vec![(
            format!("t-{hash}"),
            TorrentInfo {
                id: format!("t-{hash}"),
                hash: hash.into(),
                status: "downloaded".into(),
                files,
                ..Default::default()
            },
        )])
        .await
        .unwrap();
}

/// Harness for the tests of a film above the ceiling, which is the highest resolution that is not
/// on "Never", 1080p in the starting points: a single owned copy ABOVE it (2160p REMUX, as if
/// acquired while 2160p was allowed, or mirrored from a pre-existing library file), with the
/// movie selection pointing at it, plus a cached within-ceiling 1080p REMUX candidate available
/// from the scraper/provider.
pub(super) struct AboveTheCeiling {
    pub(super) app: AppState,
    pub(super) tmdb: u64,
    pub(super) owned_hashes: Vec<String>,
    pub(super) rec: TitleCopy,
    pub(super) owned_2160_hash: String,
    pub(super) cand_1080_hash: String,
}

/// "Never" on 2160p, so a copy at it is replaced by any release within the 1080p ceiling.
pub(super) fn rule_out_2160p(app: &AppState) {
    let mut config = (*app.config.get()).clone();
    config.acquisition.prefs.points.p2160.never = true;
    app.config.set(config);
}

/// "Never" on no resolution, so a 2160p copy counts for its points.
pub(super) fn allow_2160p(app: &AppState) {
    let mut config = (*app.config.get()).clone();
    uhd_allowed(&mut config);
    app.config.set(config);
}

/// An admin picked the copy that each slot names, in the build before ([`older_pick`]).
pub(super) async fn pick_what_is_served(store: &Store) {
    let slots = store.all_selection().await;
    assert!(!slots.is_empty());
    for (slot, entry) in &slots {
        older_pick(store, slot.clone(), &entry.hash, &[]).await;
    }
    let live = store.try_live_slot_picks().await.unwrap();
    assert_eq!(live.len(), slots.len());
}

pub(super) async fn harness_with_owned_movie_2160_and_1080_candidate() -> AboveTheCeiling {
    harness_with_owned_movie_2160_and(remux_candidate(), "M.2020.1080p.REMUX.mkv").await
}

/// [`harness_with_owned_movie_2160_and_1080_candidate`] with `cand` (resolving to `file`) as the
/// within-ceiling replacement.
pub(super) async fn harness_with_owned_movie_2160_and(
    cand: RawCandidate,
    file: &str,
) -> AboveTheCeiling {
    let store = mem_store().await;
    let owned_2160_hash = "h2160".to_string();
    store
        .put_read(
            owned_2160_hash.clone(),
            TitleCopy {
                request: movie_req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(QualitySummary {
                    cached: true,
                    source_tier: 8_000,
                    resolution: 2160,
                    unverified: false,
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: owned_2160_hash.clone(),
                file_path: "old2160.mkv".into(),
            },
        )
        .await
        .unwrap();

    let cand_1080_hash = cand.info_hash.clone();
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "told".into(),
            hash: owned_2160_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet: Some(AddMagnetResponse {
            id: "tnew".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tnew".into(),
            hash: cand_1080_hash.clone(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: file.into(),
                bytes: 20_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/new".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/new".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let rec = store.get_owned(owned_2160_hash.clone()).await.unwrap();

    AboveTheCeiling {
        app,
        tmdb: 27205,
        owned_hashes: vec![owned_2160_hash.clone()],
        rec,
        owned_2160_hash,
        cand_1080_hash,
    }
}

/// The default prefs with "Never" on no resolution, so each counts for its points.
pub(super) fn default_prefs() -> crate::config::QualityPrefs {
    let mut prefs = AcquisitionConfig::default().prefs;
    prefs.points.turn_limit(P2160);
    prefs
}

/// A file of `quality` that passed.
pub(super) fn passing(quality: QualitySummary) -> ServedFile {
    ServedFile {
        quality,
        standing: Standing::Passed { stated: true },
    }
}

/// A provider call log (`add_magnet` infohashes / `delete_torrent` ids).
pub(super) type CallLog = Arc<std::sync::Mutex<Vec<String>>>;

/// A movie app whose account lists the owned "hold" copy (`told`) and whose staging add resolves
/// to the cached REMUX candidate (`hnew`/`tnew`). Returns the app plus the add / delete logs.
pub(super) fn unknown_movie_app(
    store: &Store,
    candidates: Vec<RawCandidate>,
) -> (AppState, CallLog, CallLog) {
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates,
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    (app, added, deleted)
}

pub(super) const SHOW_TMDB: u64 = 1399;

pub(super) fn show_meta() -> MediaMetadata {
    MediaMetadata {
        title: "S".into(),
        year: Some("2019".into()),
        media_type: MediaType::Show,
        external_id: Some("tmdb:1399".into()),
    }
}
/// An owned per-episode record (a single `(season, episode)` in `provides`), Series kind.
pub(super) fn ep_record(season: u32, episode: u32, q: QualitySummary) -> TitleCopy {
    TitleCopy {
        request: AcquireRequest {
            imdb_id: "tt9".into(),
            tmdb_id: SHOW_TMDB,
            kind: MediaKind::Series,
            season: Some(season),
            episode: Some(episode),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: show_meta(),
        },
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![(season, episode)],
        quality: Some(q),
    }
}
/// A cached BluRay 1080p full-season pack candidate — no regression over the WEB 1080p singletons.
pub(super) fn season_pack_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
        info_hash: "hpack".into(),
        file_idx: None,
        file_name: None,
    }
}
/// The provider's view of the staged pack: two SELECTED season-1 episode videos.
pub(super) fn pack_info() -> TorrentInfo {
    TorrentInfo {
        id: "tpack".into(),
        hash: "hpack".into(),
        status: "downloaded".into(),
        files: vec![
            TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.BluRay.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            },
            TorrentFile {
                id: 1,
                path: "S.S01E02.1080p.BluRay.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            },
        ],
        links: vec!["https://cdn/p1".into(), "https://cdn/p2".into()],
        ..Default::default()
    }
}
/// The torrents the provider lists: the two scattered episodes. A candidate pack is NOT listed —
/// it isn't in the account before staging, and upgrade staging never stages a hash that already
/// is (`add_staging_candidate`).
pub(super) fn show_listing() -> Vec<Torrent> {
    vec![
        Torrent {
            id: "te1".into(),
            hash: "e1".into(),
            status: "downloaded".into(),
            ..Default::default()
        },
        Torrent {
            id: "te2".into(),
            hash: "e2".into(),
            status: "downloaded".into(),
            ..Default::default()
        },
    ]
}
/// Seed two scattered WEB 1080p singletons (S01E01=e1, S01E02=e2) + their selection slots.
pub(super) async fn seed_two_scattered_episodes(store: &Store) {
    store
        .put_read("e1".into(), ep_record(1, 1, q1080_web()))
        .await
        .unwrap();
    store
        .put_read("e2".into(), ep_record(1, 2, q1080_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: "e1".into(),
                file_path: "e1.mkv".into(),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 2),
            SelectionEntry {
                hash: "e2".into(),
                file_path: "e2.mkv".into(),
            },
        )
        .await
        .unwrap();
}

/// `owned`, each as [`show_copies`] returns it with the record its torrent has in `app`'s
/// store, or as given when it has none there: what a test hands [`consolidate_show_seasons`].
pub(super) async fn copies_of(app: &AppState, owned: &[(String, TitleCopy)]) -> ShowCopies {
    let hashes: Vec<String> = owned.iter().map(|(hash, _)| hash.clone()).collect();
    let mut stored = show_copies(&UpgradePass::new(app), SHOW_TMDB, &hashes).await;
    for (hash, copy) in owned {
        if !stored.owned.iter().any(|(h, _)| h == hash) {
            stored.owned.push((hash.clone(), copy.clone()));
        }
    }
    stored
}

/// A TMDB season 1 of two episodes, as the search has it: its S01E01 and its S02E01, which no
/// one pack holds, or its S02E01 and S02E02, which one can.
pub(super) fn season_one_at_the_search(split: bool) -> crate::numbering::Numbering {
    let second = if split { (2, 1) } else { (2, 2) };
    let first = if split { (1, 1) } else { (2, 1) };
    crate::numbering::fixtures::of_pairs(&[(first, (1, 1)), (second, (1, 2))])
}

/// `quality` of a file in HEVC, as the releases these tests find are.
pub(super) fn hevc(quality: QualitySummary) -> QualitySummary {
    QualitySummary {
        codec: Some(crate::points::Codec::Hevc),
        ..quality
    }
}
/// A cached, checked 1080p WEB copy's quality.
pub(super) fn q1080_web() -> crate::release::QualitySummary {
    crate::release::QualitySummary {
        cached: true,
        source_tier: 3_000,
        resolution: 1080,
        unverified: false,
        ..Default::default()
    }
}
pub(super) fn q1080_bluray() -> crate::release::QualitySummary {
    crate::release::QualitySummary {
        cached: true,
        source_tier: 6_000,
        resolution: 1080,
        unverified: false,
        ..Default::default()
    }
}
pub(super) fn q2160_remux() -> crate::release::QualitySummary {
    crate::release::QualitySummary {
        cached: true,
        source_tier: 8_000,
        resolution: 2160,
        unverified: false,
        ..Default::default()
    }
}
pub(super) fn q1080_hdtv() -> QualitySummary {
    QualitySummary {
        source_tier: 1_000,
        ..q1080_web()
    }
}
pub(super) fn q2160_bluray() -> QualitySummary {
    QualitySummary {
        source_tier: 6_000,
        ..q2160_remux()
    }
}
pub(super) fn q720_bluray() -> QualitySummary {
    QualitySummary {
        source_tier: 6_000,
        ..q720_web()
    }
}
pub(super) fn q720_web() -> crate::release::QualitySummary {
    crate::release::QualitySummary {
        cached: true,
        source_tier: 3_000,
        resolution: 720,
        unverified: false,
        ..Default::default()
    }
}

/// A cached 1080p WEB-DL single-episode candidate for S01E01 — a meaningful upgrade over a
/// 720p WEB singleton (same source tier, higher resolution).
pub(super) fn ep_1080_web_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.S01E01.1080p.WEB-DL.x265\nRD+".into(),
        info_hash: "hep1080".into(),
        file_idx: Some(0),
        file_name: Some("S.S01E01.1080p.WEB-DL.mkv".into()),
    }
}
/// A cached 1080p REMUX single-episode candidate for S01E01 — the within-ceiling replacement for
/// an over-ceiling 2160p singleton.
pub(super) fn ep_1080_remux_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.S01E01.1080p.BluRay.REMUX.x265\nRD+".into(),
        info_hash: "hep1080d".into(),
        file_idx: Some(0),
        file_name: Some("S.S01E01.1080p.REMUX.mkv".into()),
    }
}

/// Harness for the tests of the per-episode phase and of a picked pack's replacement: an owned
/// singleton episode or full-season pack and a scraped candidate (or none), as `AboveTheCeiling`
/// above is for a film.
/// Only the fields relevant to a given scenario are populated; the rest are left empty.
pub(super) struct ShowUpgradeHarness {
    pub(super) app: AppState,
    pub(super) tmdb: u64,
    pub(super) group_hashes: Vec<String>,
    pub(super) old_720_hash: String,
    pub(super) cand_1080_hash: String,
    pub(super) old_2160_hash: String,
    pub(super) pack_hash: String,
    /// The provider's `delete_torrent` log (torrent ids).
    pub(super) deleted: Arc<std::sync::Mutex<Vec<String>>>,
    /// The provider's `add_magnet` log (infohashes): every candidate that was staged.
    pub(super) added: Arc<std::sync::Mutex<Vec<String>>>,
}

/// Own S01E01 as a cached 720p WEB singleton; a cached 1080p WEB-DL S01E01 is scrape-available
/// (a meaningful upgrade — same tier, higher resolution).
pub(super) async fn show_harness_singleton_720_ep() -> ShowUpgradeHarness {
    show_harness_singleton_720_ep_with(false).await
}

/// [`show_harness_singleton_720_ep`]; with `cand_in_account` the candidate's torrent is ALREADY in
/// the provider account (listed as `tep1080`, outside the show's group — e.g. identified under
/// another title, or an unidentified manual add) and the add returns that EXISTING id, as TorBox's
/// `createtorrent` does for a present infohash.
pub(super) async fn show_harness_singleton_720_ep_with(
    cand_in_account: bool,
) -> ShowUpgradeHarness {
    show_harness_singleton_720_ep_in(mem_store().await, cand_in_account).await
}

/// [`show_harness_singleton_720_ep_with`] on `store`.
pub(super) async fn show_harness_singleton_720_ep_in(
    store: Store,
    cand_in_account: bool,
) -> ShowUpgradeHarness {
    let old_hash = "e720".to_string();
    store
        .put_read(old_hash.clone(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: old_hash.clone(),
                file_path: "old720.mkv".into(),
            },
        )
        .await
        .unwrap();

    let cand = ep_1080_web_candidate();
    let cand_hash = cand.info_hash.clone();
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut torrents = vec![Torrent {
        id: "told720".into(),
        hash: old_hash.clone(),
        status: "downloaded".into(),
        ..Default::default()
    }];
    if cand_in_account {
        torrents.push(Torrent {
            id: "tep1080".into(),
            hash: cand_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        });
    }
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents,
        add_magnet: Some(AddMagnetResponse {
            id: "tep1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tep1080".into(),
            hash: cand_hash.clone(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.WEB-DL.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/ep1080".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/ep1080".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    ShowUpgradeHarness {
        app,
        tmdb: SHOW_TMDB,
        group_hashes: vec![old_hash.clone()],
        old_720_hash: old_hash,
        cand_1080_hash: cand_hash,
        old_2160_hash: String::new(),
        pack_hash: String::new(),
        deleted,
        added,
    }
}

/// Own ONE cached 2160p full-season pack (S01E01+E02, above the P1080 ceiling); the scraper
/// offers a cached WITHIN-ceiling 1080p full-season pack whose resolved files are S01E01+E02
/// (same episodes as the owned pack). Provider reports the staged pack as `downloaded` with the
/// two episode videos so staging succeeds. Models the destructive success path of pack
/// correction — mirrors `idle_show_with_cached_full_season_pack_consolidates_repoints_and_prunes`'s
/// provider mock. `cand_1080_hash` carries the new within-ceiling pack's hash.
pub(super) async fn show_harness_pack_2160_with_1080_candidate() -> ShowUpgradeHarness {
    show_harness_pack_2160_with_1080_candidate_with(false).await
}

/// [`show_harness_pack_2160_with_1080_candidate`]; with `cand_in_account` the replacement pack's
/// torrent is ALREADY in the provider account (listed as `tpack1080`, outside the show's group)
/// and the add returns that EXISTING id (TorBox's same-id re-add).
pub(super) async fn show_harness_pack_2160_with_1080_candidate_with(
    cand_in_account: bool,
) -> ShowUpgradeHarness {
    show_harness_pack_2160_with(cand_in_account, "S.2019.S01.1080p.BluRay.x265\nRD+").await
}

/// [`show_harness_pack_2160_with_1080_candidate_with`] with the replacement pack's stream
/// `description` (its release name, flags and cached marker).
pub(super) async fn show_harness_pack_2160_with(
    cand_in_account: bool,
    description: &str,
) -> ShowUpgradeHarness {
    show_harness_pack_2160_in(mem_store().await, cand_in_account, description).await
}

/// [`show_harness_pack_2160_with`] on `store`.
pub(super) async fn show_harness_pack_2160_in(
    store: Store,
    cand_in_account: bool,
    description: &str,
) -> ShowUpgradeHarness {
    let pack_hash = "pack2160".to_string();
    let rec = TitleCopy {
        request: AcquireRequest {
            imdb_id: "tt9".into(),
            tmdb_id: SHOW_TMDB,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: show_meta(),
        },
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![(1, 1), (1, 2)],
        quality: Some(q2160_remux()),
    };
    store.put_read(pack_hash.clone(), rec).await.unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: pack_hash.clone(),
                file_path: "S.S01E01.2160p.mkv".into(),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 2),
            SelectionEntry {
                hash: pack_hash.clone(),
                file_path: "S.S01E02.2160p.mkv".into(),
            },
        )
        .await
        .unwrap();

    // A cached, within-ceiling 1080p FULL-SEASON pack covering the same episodes as the owned pack.
    let new_pack_hash = "hpack1080".to_string();
    let cand = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: description.into(),
        info_hash: new_pack_hash.clone(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let new_pack = TorrentInfo {
        id: "tpack1080".into(),
        hash: new_pack_hash.clone(),
        status: "downloaded".into(),
        files: vec![
            TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.BluRay.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            },
            TorrentFile {
                id: 1,
                path: "S.S01E02.1080p.BluRay.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            },
        ],
        links: vec!["https://cdn/np1".into(), "https://cdn/np2".into()],
        ..Default::default()
    };
    let mut torrents = vec![Torrent {
        id: "tpack2160".into(),
        hash: pack_hash.clone(),
        status: "downloaded".into(),
        ..Default::default()
    }];
    if cand_in_account {
        torrents.push(Torrent {
            id: "tpack1080".into(),
            hash: new_pack_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        });
    }
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents,
        add_magnet: Some(AddMagnetResponse {
            id: "tpack1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(new_pack),
        resolved_url: Some("https://cdn/np1".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    ShowUpgradeHarness {
        app,
        tmdb: SHOW_TMDB,
        group_hashes: vec![pack_hash.clone()],
        old_720_hash: String::new(),
        cand_1080_hash: new_pack_hash,
        old_2160_hash: String::new(),
        pack_hash,
        deleted,
        added,
    }
}

/// Matches every title and records the `(file_path, torrent_name)` of each check.
#[derive(Default)]
pub(super) struct RecordingValidator {
    pub(super) seen: std::sync::Mutex<Vec<(String, String)>>,
}
#[async_trait]
impl crate::acquire::TitleValidator for RecordingValidator {
    async fn validate(
        &self,
        file_path: &str,
        torrent_name: &str,
        _t: u64,
        _k: MediaKind,
        _s: Option<u32>,
        _e: Option<u32>,
    ) -> TitleCheck {
        self.seen
            .lock()
            .unwrap()
            .push((file_path.to_string(), torrent_name.to_string()));
        TitleCheck::Match
    }
}

/// A staged season-1 pack `hash` (torrent `id`, named `name`) whose two episode files carry no
/// episode code: `name/Season 01/E01 - A.mkv` and `.../E02 - B.mkv`.
pub(super) fn codeless_season_pack_info(id: &str, hash: &str, name: &str) -> TorrentInfo {
    TorrentInfo {
        id: id.into(),
        hash: hash.into(),
        filename: name.into(),
        status: "downloaded".into(),
        files: ["E01 - A.mkv", "E02 - B.mkv"]
            .iter()
            .enumerate()
            .map(|(i, f)| TorrentFile {
                id: i as u32,
                path: format!("{name}/Season 01/{f}"),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect(),
        links: vec!["https://cdn/c1".into(), "https://cdn/c2".into()],
        ..Default::default()
    }
}

/// Make a switch to another debrid account wait for `app`'s run gate, as one does while a run
/// holds it. Dropping the guard lets the switch through, and the handle then answers `true`.
pub(super) async fn a_move_waits(
    app: &AppState,
) -> (
    crate::account_move::RunHold<'_>,
    tokio::task::JoinHandle<bool>,
) {
    let run = app.run_gate.run().await;
    let switching = {
        let gate = app.run_gate.clone();
        tokio::spawn(async move { gate.switch(Duration::from_secs(60)).await.is_some() })
    };
    while !app.run_gate.switch_waiting() {
        tokio::task::yield_now().await;
    }
    (run, switching)
}

/// A show held as a within-ceiling 720p singleton `e720` for S1E1 and an over-ceiling 2160p
/// pack `pack2160` for S1E1 and S1E2, which serves both slots, with a 1080p WEB-DL release of
/// S1E1 on offer. Gives the app, the group's hashes, the pack's hash and the offer's hash.
pub(super) async fn a_singleton_beside_a_served_over_ceiling_pack(
    store: &Store,
) -> (AppState, Vec<String>, String, String) {
    let single_hash = "e720".to_string();
    let pack_hash = "pack2160".to_string();
    store
        .put_read(single_hash.clone(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    let pack_rec = TitleCopy {
        request: AcquireRequest {
            imdb_id: "tt9".into(),
            tmdb_id: SHOW_TMDB,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: show_meta(),
        },
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![(1, 1), (1, 2)],
        quality: Some(q2160_remux()),
    };
    store.put_read(pack_hash.clone(), pack_rec).await.unwrap();
    // The episode slot serves the OVER-ceiling pack, not the singleton.
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: pack_hash.clone(),
                file_path: "S.S01E01.2160p.mkv".into(),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 2),
            SelectionEntry {
                hash: pack_hash.clone(),
                file_path: "S.S01E02.2160p.mkv".into(),
            },
        )
        .await
        .unwrap();

    let cand = ep_1080_web_candidate();
    let cand_hash = cand.info_hash.clone();
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            Torrent {
                id: "told720".into(),
                hash: single_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "tpack2160".into(),
                hash: pack_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ],
        add_magnet: Some(AddMagnetResponse {
            id: "tep1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tep1080".into(),
            hash: cand_hash.clone(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.WEB-DL.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/ep1080".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/ep1080".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let group_hashes = vec![single_hash.clone(), pack_hash.clone()];
    (app, group_hashes, pack_hash, cand_hash)
}

/// Rebuild a harness's app around an UNVERIFIABLE prober (probe `Accept`), keeping its scraper,
/// provider and store.
pub(super) fn with_unverifiable_prober(app: &AppState) -> AppState {
    app_with_prober(
        app.scraper.clone(),
        app.provider.clone(),
        app.store.clone(),
        unverifiable_prober(),
    )
}

/// Rebuild a harness's app around `scraper` and `provider`, keeping its store (a passing
/// prober).
pub(super) fn with_scraper_and_provider(
    app: &AppState,
    scraper: Arc<dyn Scraper>,
    provider: Arc<dyn DebridProvider>,
) -> AppState {
    app_with(scraper, provider, app.store.clone())
}

pub(super) fn served(entries: &[(u32, &str)]) -> std::collections::HashMap<(u32, u32), String> {
    entries
        .iter()
        .map(|(e, h)| ((1, *e), h.to_string()))
        .collect()
}
pub(super) const PACK_E1_E4: [(u32, u32); 4] = [(1, 1), (1, 2), (1, 3), (1, 4)];

/// Every `(season, episode)` an [`EpisodeScraper`] was asked for, in call order.
pub(super) type ScrapeLog = Arc<std::sync::Mutex<Vec<(Option<u32>, Option<u32>)>>>;

/// A scraper scripted per requested episode that records every `(season, episode)` it is asked
/// for, so a test can pin exactly which scrapes a phase issued (and how many).
pub(super) struct EpisodeScraper {
    pub(super) by_episode: std::collections::HashMap<u32, Vec<RawCandidate>>,
    pub(super) calls: ScrapeLog,
}
#[async_trait]
impl Scraper for EpisodeScraper {
    async fn find(
        &self,
        _i: &str,
        _k: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
        self.calls.lock().unwrap().push((season, episode));
        Ok(episode
            .and_then(|e| self.by_episode.get(&e).cloned())
            .unwrap_or_default())
    }
}

/// The SD pack's quality: an SD (`resolution: 0`) WEB release whose tracks could never be checked
/// (a `.avi`), so `unverified`.
pub(super) fn q_sd_web_unverified() -> QualitySummary {
    QualitySummary {
        cached: true,
        source_tier: 3_000,
        resolution: 0,
        unverified: true,
        ..Default::default()
    }
}

/// A cached true-singleton S01E`episode` candidate tagged `tag` (e.g. `1080p.WEB-DL`).
pub(super) fn single_candidate(
    episode: u32,
    hash: &str,
    res_label: &str,
    tag: &str,
) -> RawCandidate {
    RawCandidate {
        name: format!("Torrentio\n{res_label}"),
        description: format!("S.S01E{episode:02}.{tag}.x265\nRD+"),
        info_hash: hash.into(),
        file_idx: Some(0),
        file_name: Some(format!("S.S01E{episode:02}.{tag}.mkv")),
    }
}

pub(super) const PACK: &str = "ypack";

pub(super) struct PackFixture {
    pub(super) app: AppState,
    pub(super) store: Store,
    pub(super) deleted: Arc<std::sync::Mutex<Vec<String>>>,
    /// Every infohash `add_magnet` was called with (i.e. every staged candidate), in order.
    pub(super) added: Arc<std::sync::Mutex<Vec<String>>>,
    pub(super) calls: ScrapeLog,
    pub(super) group_hashes: Vec<String>,
}

/// The staged `TorrentInfo` for a single-file candidate: cached, one selected file named after
/// the candidate's `file_name`, its torrent id == its infohash (the mock's per-candidate mode).
pub(super) fn single_file_info(cand: &RawCandidate) -> TorrentInfo {
    TorrentInfo {
        id: cand.info_hash.clone(),
        hash: cand.info_hash.clone(),
        status: "downloaded".into(),
        files: vec![TorrentFile {
            id: 0,
            path: cand.file_name.clone().unwrap(),
            bytes: 2_000_000_000,
            selected: 1,
        }],
        links: vec![format!("https://cdn/{}", cand.info_hash)],
        ..Default::default()
    }
}

/// Extra knobs for [`pack_fixture_with`] beyond the common [`pack_fixture`] shape.
#[derive(Default)]
pub(super) struct PackOpts {
    /// Make the post-stage prune listing fail (forcing `apply_upgrade` to defer).
    pub(super) fail_listing: bool,
    /// Owned hashes left OUT of the provider listing: still owned + selected, but their torrent
    /// has lapsed off the provider (a `Verified`-but-absent record).
    pub(super) absent: Vec<String>,
    /// Staged `TorrentInfo` overrides keyed by their id/infohash (e.g. a candidate that resolves
    /// to a multi-episode pack rather than the default single file).
    pub(super) infos: Vec<TorrentInfo>,
    /// Serve the account listing through a [`LiveListingProvider`], so it reflects every add and
    /// delete (a pruned pack leaves the listing and can be re-staged, as on a real account).
    pub(super) live_listing: bool,
    /// Every staging add finds the provider busy (TorBox queued it).
    pub(super) busy: bool,
}

/// A provider whose `get_torrents` reflects `add_magnet` and `delete_torrent`, as a real account
/// does: a staged candidate appears in the listing and a deleted torrent leaves it. (A plain
/// [`MockProvider`] serves a static listing, so a pruned torrent stays "present" and the staging
/// guard never lets it be re-staged.) Everything else — the add/delete logs, per-id
/// `TorrentInfo`s, failure injection — is the wrapped mock's; `get_torrents` still calls the mock
/// first so its listing-failure knobs keep working.
#[derive(Debug)]
pub(super) struct LiveListingProvider {
    inner: MockProvider,
    listing: std::sync::Mutex<Vec<Torrent>>,
}
#[async_trait]
impl DebridProvider for LiveListingProvider {
    fn name(&self) -> &'static str {
        "live-listing"
    }
    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        self.inner.get_torrents().await?;
        Ok(self.listing.lock().unwrap().clone())
    }
    async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
        self.inner.get_torrent_info(id).await
    }
    async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
        let added = self.inner.add_magnet(magnet).await?;
        let hash = magnet.rsplit("urn:btih:").next().unwrap_or("").to_string();
        let mut listing = self.listing.lock().unwrap();
        if !listing.iter().any(|t| t.id == added.id) {
            listing.push(Torrent {
                id: added.id.clone(),
                hash,
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        Ok(added)
    }
    async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
        self.inner.select_files(id, file_ids).await
    }
    async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
        self.inner.delete_torrent(id).await?;
        self.listing.lock().unwrap().retain(|t| t.id != id);
        Ok(())
    }
    async fn resolve_url(
        &self,
        loc: &crate::provider::FileLocator,
    ) -> Result<String, crate::error::AppError> {
        self.inner.resolve_url(loc).await
    }
    async fn invalidate(&self, loc: &crate::provider::FileLocator) {
        self.inner.invalidate(loc).await
    }
}

/// Seed a show group: singletons `s{e}` (Verified, quality per entry) for each of `singles`,
/// each serving its own slot unless the pack serves it, plus the multi-episode pack [`PACK`]
/// (`pack_q`) providing `pack_provides` and serving the slots in `pack_serves`. The scraper
/// offers each `(episode, candidate)` in `offers` for that episode only; the provider lists every
/// owned torrent (`t<hash>`, so a prune can delete it) and stages each offered candidate under its
/// own infohash as a cached single-file torrent. `fail_listing` makes the post-stage prune
/// listing fail (forcing `apply_upgrade` to defer).
pub(super) async fn pack_fixture(
    singles: &[(u32, QualitySummary)],
    pack_provides: &[u32],
    pack_serves: &[u32],
    pack_q: QualitySummary,
    offers: Vec<(u32, RawCandidate)>,
    fail_listing: bool,
) -> PackFixture {
    pack_fixture_with(
        singles,
        pack_provides,
        pack_serves,
        pack_q,
        offers,
        PackOpts {
            fail_listing,
            ..Default::default()
        },
    )
    .await
}

/// [`pack_fixture`] with the extra [`PackOpts`] knobs.
pub(super) async fn pack_fixture_with(
    singles: &[(u32, QualitySummary)],
    pack_provides: &[u32],
    pack_serves: &[u32],
    pack_q: QualitySummary,
    offers: Vec<(u32, RawCandidate)>,
    opts: PackOpts,
) -> PackFixture {
    let store = mem_store().await;
    let mut torrents = Vec::new();
    let mut group_hashes = Vec::new();
    for (e, q) in singles {
        let h = format!("s{e}");
        store
            .put_read(h.clone(), ep_record(1, *e, q.clone()))
            .await
            .unwrap();
        if !pack_serves.contains(e) {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, *e),
                    SelectionEntry {
                        hash: h.clone(),
                        file_path: format!("{h}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        if !opts.absent.contains(&h) {
            torrents.push(Torrent {
                id: format!("t{h}"),
                hash: h.clone(),
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        group_hashes.push(h);
    }
    let pack_rec = TitleCopy {
        provides: pack_provides.iter().map(|e| (1, *e)).collect(),
        ..ep_record(1, pack_provides[0], pack_q)
    };
    store.put_read(PACK.into(), pack_rec).await.unwrap();
    for e in pack_serves {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, *e),
                SelectionEntry {
                    hash: PACK.into(),
                    file_path: format!("Show.S01E01-E04/Show.s01e{e:02}.avi"),
                },
            )
            .await
            .unwrap();
    }
    torrents.push(Torrent {
        id: format!("t{PACK}"),
        hash: PACK.into(),
        status: "downloaded".into(),
        ..Default::default()
    });
    group_hashes.push(PACK.into());

    let mut by_episode: std::collections::HashMap<u32, Vec<RawCandidate>> =
        std::collections::HashMap::new();
    let mut by_id = std::collections::HashMap::new();
    for (e, cand) in offers {
        by_id.insert(cand.info_hash.clone(), single_file_info(&cand));
        by_episode.entry(e).or_default().push(cand);
    }
    for info in opts.infos {
        by_id.insert(info.id.clone(), info);
    }
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let scraper = Arc::new(EpisodeScraper {
        by_episode,
        calls: calls.clone(),
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mock = MockProvider {
        torrents,
        torrent_info_by_id: by_id,
        resolved_url: Some("https://cdn/staged".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        // Call 1 = the staged candidate's pre-add presence check; later = the prune listing.
        fail_get_torrents_after: opts.fail_listing.then_some(1),
        add_magnet_busy: opts.busy,
        ..Default::default()
    };
    let provider: Arc<dyn DebridProvider> = if opts.live_listing {
        Arc::new(LiveListingProvider {
            listing: std::sync::Mutex::new(mock.torrents.clone()),
            inner: mock,
        })
    } else {
        Arc::new(mock)
    };
    let app = app_with(scraper, provider, store.clone());
    PackFixture {
        app,
        store,
        deleted,
        added,
        calls,
        group_hashes,
    }
}

pub(super) async fn slot_hash(store: &Store, episode: u32) -> String {
    store
        .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, episode))
        .await
        .unwrap()
        .hash
}

/// Persist the scan loop's identification of torrent `id` (`hash`) with these selected files,
/// as the `matches` cache holds it for every identified torrent.
pub(super) async fn persist_show_files(store: &Store, id: &str, hash: &str, paths: &[&str]) {
    let files = paths
        .iter()
        .enumerate()
        .map(|(i, p)| TorrentFile {
            id: i as u32,
            path: p.to_string(),
            bytes: 1_000_000_000,
            selected: 1,
        })
        .collect();
    store
        .put_matches(vec![(
            id.into(),
            TorrentInfo {
                id: id.into(),
                hash: hash.into(),
                status: "downloaded".into(),
                files,
                ..Default::default()
            },
            show_meta(),
        )])
        .await
        .unwrap();
}

/// Another show, which a torrent of [`SHOW_TMDB`] may also hold.
pub(super) const OTHER_SHOW: u64 = 1400;

/// The show `tmdb_id` as a torrent's record holds it, with its IMDB id and TMDB languages known,
/// so no language backfill runs.
pub(super) fn held_show_of(tmdb_id: u64, title: &str, imdb_id: &str) -> crate::torrents::HeldTitle {
    crate::torrents::HeldTitle {
        imdb_id: imdb_id.into(),
        original_language: Some("eng".into()),
        spoken_languages: Some(vec![]),
        ..crate::torrents::fixtures::show(tmdb_id, title, "2019")
    }
}

/// [`SHOW_TMDB`] as a torrent's record holds it.
pub(super) fn held_show() -> crate::torrents::HeldTitle {
    held_show_of(SHOW_TMDB, "S", "tt9")
}

/// [`OTHER_SHOW`] as a torrent's record holds it.
pub(super) fn held_other_show() -> crate::torrents::HeldTitle {
    held_show_of(OTHER_SHOW, "T", "tt10")
}

/// A 1 GB video file placed on episode `(season, episode)` of the show `tmdb_id`.
pub(super) fn on_episode(
    path: &str,
    tmdb_id: u64,
    (season, episode): (u32, u32),
    quality: Option<QualitySummary>,
) -> crate::torrents::FileRecord {
    crate::torrents::FileRecord {
        quality,
        ..crate::torrents::fixtures::episode_file(
            path,
            1_000_000_000,
            tmdb_id,
            &[(season, episode)],
        )
    }
}

/// A 500 MB video file of [`SHOW_TMDB`] that maps to no episode (a `Season 02/E01 - Title`
/// file), shown beside the show: a file DMM could not place (rule 31).
pub(super) fn beside_the_show(path: &str) -> crate::torrents::FileRecord {
    crate::torrents::fixtures::beside(path, 500_000_000, MediaKind::Series, SHOW_TMDB)
}

/// A settled torrent of [`SHOW_TMDB`] alone, its files read: added directly, or fetched for
/// the show.
pub(super) fn show_torrent(
    origin: Origin,
    files: Vec<crate::torrents::FileRecord>,
) -> crate::torrents::TorrentRecord {
    match origin {
        Origin::AddedDirectly => {
            crate::torrents::fixtures::added_directly(vec![held_show()], files)
        }
        Origin::Fetched => {
            crate::torrents::fixtures::fetched(&held_show(), vec![held_show()], files)
        }
    }
}

/// Write `rec` as the record of the torrent `hash` (listed as `id`), and the scan's cached
/// identification of the same files.
pub(super) async fn put_read_torrent(
    store: &Store,
    id: &str,
    hash: &str,
    rec: &crate::torrents::TorrentRecord,
) {
    let paths: Vec<&str> = match &rec.files {
        crate::torrents::Files::Read(files) => files.iter().map(|f| f.path.as_str()).collect(),
        crate::torrents::Files::Unread { .. } => Vec::new(),
    };
    persist_show_files(store, id, hash, &paths).await;
    store.put_placed(hash.into(), rec.clone()).await.unwrap();
}

/// What [`consolidate_over_an_older_pack`] left: the store, the provider's deleted torrent ids
/// and staged infohashes, and consolidation's outcome.
pub(super) struct OlderPackConsolidation {
    pub(super) store: Store,
    pub(super) deleted: Vec<String>,
    pub(super) added: Vec<String>,
    pub(super) res: Result<(), UpgradeSkip>,
}

/// Consolidate season 1 (E01–E03 aired) of a show held as the older pack `opack` (listed as
/// `topack`, the slots of E01 and E02 on it) and the 1080p WEB single `e3` for E03, with a
/// cached 1080p BluRay pack `hpack` of E01–E03 offered. 2160p is allowed.
pub(super) async fn consolidate_over_an_older_pack(
    opack: &crate::torrents::TorrentRecord,
) -> OlderPackConsolidation {
    consolidate_over_an_older_pack_beside(opack, None).await
}

/// [`consolidate_over_an_older_pack`], with `beside` in the library too, as the torrent
/// `hlost`, listed as `tlost`.
pub(super) async fn consolidate_over_an_older_pack_beside(
    opack: &crate::torrents::TorrentRecord,
    beside: Option<&crate::torrents::TorrentRecord>,
) -> OlderPackConsolidation {
    let store = mem_store().await;
    put_read_torrent(&store, "topack", "opack", opack).await;
    if let Some(beside) = beside {
        put_read_torrent(&store, "tlost", "hlost", beside).await;
    }
    let e3 = ep_record(1, 3, q1080_web());
    store.put_read("e3".into(), e3.clone()).await.unwrap();
    for (e, h) in [(1, "opack"), (2, "opack"), (3, "e3")] {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: h.into(),
                    file_path: format!("{h}.e{e}.mkv"),
                },
            )
            .await
            .unwrap();
    }
    let mut info = pack_info();
    info.files.push(TorrentFile {
        id: 2,
        path: "S.S01E03.1080p.BluRay.mkv".into(),
        bytes: 2_000_000_000,
        selected: 1,
    });
    info.links.push("https://cdn/p3".into());
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listed = |id: &str, hash: &str| Torrent {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![listed("topack", "opack"), listed("te3", "e3")],
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(info),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    allow_2160p(&app);
    let owned = [
        (
            "opack".to_string(),
            opack.copy_of(MediaKind::Series, SHOW_TMDB).unwrap(),
        ),
        ("e3".to_string(), e3),
    ];
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["opack".to_string(), "e3".to_string()],
        &copies_of(&app, &owned).await,
        &[(1, 1), (1, 2), (1, 3)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    let deleted = deleted.lock().unwrap().clone();
    let added = added.lock().unwrap().clone();
    OlderPackConsolidation {
        store,
        deleted,
        added,
        res,
    }
}

/// The older pack's two 1080p WEB episode files, and with `unplaced` a `Season 02/E01 - Title`
/// file beside the show.
pub(super) fn older_pack_files(unplaced: bool) -> Vec<crate::torrents::FileRecord> {
    let mut files = vec![
        on_episode(
            "Old/S.S01E01.1080p.WEB.mkv",
            SHOW_TMDB,
            (1, 1),
            Some(q1080_web()),
        ),
        on_episode(
            "Old/S.S01E02.1080p.WEB.mkv",
            SHOW_TMDB,
            (1, 2),
            Some(q1080_web()),
        ),
    ];
    if unplaced {
        files.push(beside_the_show("Old/Season 02/E01 - Title.mkv"));
    }
    files
}

/// The slots move to the new pack and the scattered single is pruned.
pub(super) async fn assert_consolidated(c: &OlderPackConsolidation, case: &str) {
    assert!(c.res.is_ok(), "{case}: {:?}", c.res);
    for e in 1..=3u32 {
        assert_eq!(
            slot_hash(&c.store, e).await,
            "hpack",
            "{case}: E{e} on the new pack"
        );
    }
    assert!(c.store.get_owned("e3".into()).await.is_none());
    assert!(
        c.deleted.contains(&"te3".to_string()),
        "{case}: the single is pruned: {:?}",
        c.deleted
    );
}

/// A torrent DMM fetched for [`SHOW_TMDB`] that lost its episodes (rule 12 of the episode
/// numbering design): its one file's name gives an episode TMDB does not list, so it is placed
/// on none and sits beside the show.
pub(super) fn lost_its_episodes() -> crate::torrents::TorrentRecord {
    let record = show_torrent(
        Origin::Fetched,
        vec![crate::torrents::FileRecord {
            numbering: crate::numbering::FileNumbering::NotInTmdb,
            quality: Some(q720_web()),
            ..beside_the_show("S.S01E09.720p.WEB.mkv")
        }],
    );
    assert!(record.lost_its_episodes(SHOW_TMDB));
    record
}

/// A downloaded torrent `id` of `hash` in the provider listing.
pub(super) fn listed_torrent(id: &str, hash: &str) -> Torrent {
    Torrent {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    }
}

/// An injected aired-episode lookup returning `aired` (a complete lookup) and counting its calls.
pub(super) fn canned_aired(
    aired: &[(u32, u32)],
    calls: Arc<AtomicUsize>,
) -> impl Fn(u64) -> std::future::Ready<crate::tasks::AiredEpisodes> {
    let aired = aired.to_vec();
    move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(crate::tasks::AiredEpisodes {
            pairs: aired.clone(),
            complete: true,
            absent_seasons: Vec::new(),
            complete_for_the_plan: true,
        })
    }
}

/// Answers `get_torrent_info` with a 404 for the first `misses` lookups of each torrent, as
/// TorBox sometimes does right after `createtorrent` ("No torrents found for this user"), then
/// delegates to `inner`. `lookups` counts every call.
#[derive(Debug)]
pub(super) struct NotListedYet {
    inner: Arc<dyn DebridProvider>,
    misses: usize,
    seen: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    pub(super) lookups: AtomicUsize,
}
impl NotListedYet {
    pub(super) fn wrap(inner: Arc<dyn DebridProvider>, misses: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            misses,
            seen: Default::default(),
            lookups: AtomicUsize::new(0),
        })
    }
}
#[async_trait]
impl DebridProvider for NotListedYet {
    fn name(&self) -> &'static str {
        "not-listed-yet"
    }
    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        self.inner.get_torrents().await
    }
    async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let n = {
            let mut seen = self.seen.lock().unwrap();
            let n = seen.entry(id.to_string()).or_default();
            *n += 1;
            *n
        };
        if n <= self.misses {
            return Err(http_status_error(404));
        }
        self.inner.get_torrent_info(id).await
    }
    async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
        self.inner.add_magnet(magnet).await
    }
    async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
        self.inner.select_files(id, file_ids).await
    }
    async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
        self.inner.delete_torrent(id).await
    }
    async fn resolve_url(
        &self,
        loc: &crate::provider::FileLocator,
    ) -> Result<String, crate::error::AppError> {
        self.inner.resolve_url(loc).await
    }
    async fn invalidate(&self, loc: &crate::provider::FileLocator) {
        self.inner.invalidate(loc).await
    }
}

/// The user deletes the torrents of `gone` while the upgrade pass runs: the first listing still
/// holds them (the pass's own, or for a handler called directly the staging guard's), every
/// later one (the swap's) doesn't. Everything else is `inner`'s.
#[derive(Debug)]
pub(super) struct DeletedDuringPass {
    inner: Arc<dyn DebridProvider>,
    gone: Vec<String>,
    listings: AtomicUsize,
}
impl DeletedDuringPass {
    pub(super) fn wrap(inner: Arc<dyn DebridProvider>, gone: &[&str]) -> Arc<dyn DebridProvider> {
        Arc::new(Self {
            inner,
            gone: gone.iter().map(|h| h.to_string()).collect(),
            listings: AtomicUsize::new(0),
        })
    }
}
#[async_trait]
impl DebridProvider for DeletedDuringPass {
    fn name(&self) -> &'static str {
        "deleted-during-pass"
    }
    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        let mut listing = self.inner.get_torrents().await?;
        if self.listings.fetch_add(1, Ordering::SeqCst) > 0 {
            listing.retain(|t| !self.gone.iter().any(|g| g.eq_ignore_ascii_case(&t.hash)));
        }
        Ok(listing)
    }
    async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
        self.inner.get_torrent_info(id).await
    }
    async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
        self.inner.add_magnet(magnet).await
    }
    async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
        self.inner.select_files(id, file_ids).await
    }
    async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
        self.inner.delete_torrent(id).await
    }
    async fn resolve_url(
        &self,
        loc: &crate::provider::FileLocator,
    ) -> Result<String, crate::error::AppError> {
        self.inner.resolve_url(loc).await
    }
    async fn invalidate(&self, loc: &crate::provider::FileLocator) {
        self.inner.invalidate(loc).await
    }
}

/// An owned record of another title (the same infohash recorded twice, e.g. a misidentified
/// pack) whose torrent has left the account.
pub(super) async fn own_under_another_title(store: &Store, hash: &str) -> TitleCopy {
    let rec = TitleCopy {
        request: movie_req_for(4242, "tt4242"),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(q1080_web()),
    };
    store.put_read(hash.into(), rec.clone()).await.unwrap();
    rec
}

/// A record of another title that is only shown (rule 7), as the step to version 10 carries a
/// stored identification no owned record named, whose torrent has left the account.
pub(super) async fn only_shown_under_another_title(store: &Store, hash: &str) -> TorrentRecord {
    use crate::torrents::fixtures::{added_directly, film, film_file};
    let rec = TorrentRecord {
        shown_only: true,
        ..added_directly(
            vec![film(4242, "Other", "2001")],
            vec![film_file("Other.2001.mkv", 8_000_000_000, 4242)],
        )
    };
    store.put_placed(hash.into(), rec.clone()).await.unwrap();
    rec
}

/// The film 27205's copy `hold`, served from `old.mkv`, as a cached WEB 1080p release.
pub(super) async fn hold_the_film(store: &Store) -> TitleCopy {
    let hold = TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(q1080_web()),
    };
    store.put_read("hold".into(), hold.clone()).await.unwrap();
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: "hold".into(),
                file_path: "old.mkv".into(),
            },
        )
        .await
        .unwrap();
    hold
}

/// The upgrade of the film 27205 held as `hold`, with [`remux_candidate`] on offer and staged
/// as [`remux_info`] under a title check that answers `check`. Returns the outcome and every
/// release added.
pub(super) async fn film_upgrade_with_the_remux_on_offer(
    store: &Store,
    hold: &TitleCopy,
    check: TitleCheck,
) -> (Result<(), UpgradeSkip>, Vec<String>) {
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        Arc::new(FixedValidator(check)),
    );
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        hold,
        Duration::from_secs(0),
    )
    .await;
    let added = added.lock().unwrap().clone();
    (res, added)
}

/// A correction of `hash`'s file from S01E02 of [`SHOW_TMDB`] to nothing, as rule 20 reads it:
/// moved away from that episode.
pub(super) async fn correct_away_from_s01e02(store: &Store, hash: &str) {
    store
        .put_corrections(
            hash.into(),
            vec![crate::corrections::fixtures::correction(
                "S.S01E02.mkv",
                1_000_000_000,
                crate::torrents::Placement::Episodes {
                    tmdb_id: SHOW_TMDB,
                    episodes: vec![(1, 2)],
                },
                crate::torrents::Placement::Nothing { beside: None },
            )],
        )
        .await
        .unwrap();
}

/// Turn the release `hash` away for `scope`, as an admin would.
pub(super) async fn turn_away(store: &Store, hash: &str, scope: crate::turned_away::Scope) {
    store
        .turn_away(vec![crate::turned_away::fixtures::row(
            hash,
            scope,
            vec![],
            1,
        )])
        .await
        .unwrap();
}

/// Mark `slot` as picked on `hash`, with `passed_over` passed over for it, as the pick job
/// does once it has swapped the pick in.
pub(super) async fn pick(store: &Store, slot: String, hash: &str, passed_over: &[&str]) {
    store
        .put_slot_picks(vec![(
            slot,
            crate::picking::SlotPick {
                passed_over: passed_over.iter().map(|h| h.to_string()).collect(),
                ..crate::selection::fixtures::mark(hash)
            },
        )])
        .await
        .unwrap();
}

/// Record a pick of the release `hash` for the film 27205 in `state`.
pub(super) async fn pick_request(store: &Store, hash: &str, state: crate::picking::PickState) {
    store
        .put_pick_request(crate::picking::PickRequest {
            scope: crate::picking::PickScope {
                title: crate::torrents::TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: 27205,
                },
                episode: None,
            },
            hash: hash.into(),
            holds: crate::release::Holds::Film,
            passed_over: vec![],
            by: "a1".into(),
            by_name: "Admin".into(),
            at: 1,
            state,
            fetch_retakes: 0,
            check_put_off_at: None,
        })
        .await
        .unwrap();
}

/// Take 2160p and 1440p off "Never".
pub(super) fn uhd_allowed(config: &mut Config) {
    let points = &mut config.acquisition.prefs.points;
    points.turn_limit(crate::config::MaxResolution::P2160);
}

/// Mark `slot` as picked on `hash`, with `passed_over` passed over for it, as the build before
/// marked a pick above its highest resolution. The upgrade engine takes it for any pick, and
/// 2160p and 1440p are on "Never" in the starting points.
pub(super) async fn older_pick(store: &Store, slot: String, hash: &str, passed_over: &[&str]) {
    let mark = crate::picking::SlotPick {
        passed_over: passed_over.iter().map(|h| h.to_lowercase()).collect(),
        ..crate::selection::fixtures::mark(&hash.to_lowercase())
    };
    let row = crate::picking::fixtures::above_the_limit(&mark);
    store.put_raw_row("slot_picks", &slot, &row);
}

/// Puts Money Heist's translation in force for the show [`SHOW_TMDB`], whose IMDb id is `tt9`.
pub(super) async fn translate_like_money_heist(store: &Store) {
    let row =
        crate::numbering::fixtures::row_in_force("tt9", crate::numbering::fixtures::money_heist());
    store.put_numbering(SHOW_TMDB, row).await.unwrap();
}

/// Matches every title and records the season and episode each check asked for.
#[derive(Default)]
pub(super) struct AskedValidator(pub(super) std::sync::Mutex<Vec<(Option<u32>, Option<u32>)>>);
#[async_trait]
impl crate::acquire::TitleValidator for AskedValidator {
    async fn validate(
        &self,
        _f: &str,
        _n: &str,
        _t: u64,
        _k: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> TitleCheck {
        self.0.lock().unwrap().push((season, episode));
        TitleCheck::Match
    }
}

/// An app whose debrid service lists `listing` and adds any release as `tid`, holding `files`,
/// with the search offering `candidates` and `validator` checking titles.
pub(super) fn translated_app(
    store: &Store,
    listing: Vec<Torrent>,
    tid: &str,
    hash: &str,
    files: &[&str],
    candidates: Vec<RawCandidate>,
    validator: Arc<AskedValidator>,
) -> AppState {
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing,
        add_magnet: Some(AddMagnetResponse {
            id: tid.into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: tid.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            files: files
                .iter()
                .enumerate()
                .map(|(id, path)| TorrentFile {
                    id: id as u32,
                    path: (*path).into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: (0..files.len())
                .map(|i| format!("https://cdn/f{i}"))
                .collect(),
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/f0".into()),
        ..Default::default()
    });
    let scraper = Arc::new(MockScraper {
        candidates,
        ..Default::default()
    });
    app_with_validator(
        scraper,
        provider,
        store.clone(),
        passing_prober(),
        validator,
    )
}
