use super::*;
use crate::acquire::TitleCheck;
use crate::app_state::AppState;
use crate::languages::fixtures::reading;
use crate::now_unix_secs as now_secs;
use crate::probe::{ProbeError, Probed, Track, TrackKind};
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
use crate::release::{self, RawCandidate};
use crate::scraper::{MockScraper, Scraper};
use crate::store::fail_writes::{fail_after_arm_store, syncs_per_commit};
use crate::store::{AcquireRequest, SelectionEntry, Store};
use crate::torrents::{Origin, TorrentRecord};
use crate::upgrade::library::Asked;
use crate::upgrade::pass::{run_upgrade_once, run_upgrade_once_with};
use crate::upgrade::test_support::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[tokio::test]
async fn movie_upgrade_defers_without_blacklisting_when_tmdb_is_unreachable() {
    // The staged REMUX can't be title-checked (TMDB outage / rejected key): it must be deleted
    // like any rejected stage but NOT blacklisted, and the title deferred (cursor unchanged), so a
    // TMDB blip during the daily pass doesn't block a good upgrade for the blacklist TTL.
    let store = mem_store().await;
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
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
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
        Arc::new(FixedValidator(TitleCheck::Unavailable)),
    );
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(300),
    )
    .await;
    assert!(
        matches!(res, Err(UpgradeSkip::Deferred(_))),
        "an unavailable title check defers the title, got {res:?}"
    );
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await,
        "an unavailable title check must not blacklist the candidate"
    );
    assert_eq!(
        *deleted.lock().unwrap(),
        vec!["tnew".to_string()],
        "the staged candidate is deleted; the owned copy is untouched"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hnew".into()).await.is_none());
}

#[tokio::test]
async fn idle_movie_with_cached_better_release_is_staged_swapped_and_old_pruned() {
    let store = mem_store().await;
    // Owned: cached WEB 1080p movie, Verified, with a movie selection pointing at it.
    put_movie_copy(&store, 27205, "tt1", "hold").await;

    // Scraper offers a cached REMUX (higher tier → meaningful upgrade).
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    // Provider: both torrents listed; the new one resolves cached/downloaded with a video file.
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with(scraper, provider, store.clone());

    // No copy of the film has been read ⇒ swap + prune proceed.
    run_upgrade_once(&app).await;

    let sel = store.get_selection(movie_slot(27205)).await.unwrap();
    assert_eq!(
        sel.hash, "hnew",
        "selection swapped to the upgraded release"
    );
    let new_rec = store
        .get_owned("hnew".into())
        .await
        .expect("new release recorded owned+verified");
    assert_eq!(
        new_rec.origin,
        Origin::Fetched,
        "the staged upgrade is recorded as fetched"
    );
    assert!(
        store.get_owned("hold".into()).await.is_none(),
        "old release pruned from owned"
    );
    assert!(
        deleted.lock().unwrap().contains(&"told".to_string()),
        "old torrent deleted from provider"
    );
}

#[tokio::test]
async fn a_served_2160p_copy_sets_the_bar_for_a_movie_while_2160p_is_allowed() {
    // A WEB 1080p copy ("hold") and a 2160p engine copy ("h2160"), which the slot serves. A
    // cached REMUX 1080p release is available. The 2160p copy has the most points, so it sets
    // the bar (rule 26 of the points design) and the swap is skipped entirely: no new copy
    // adopted, both copies kept, selection unchanged.
    let store = mem_store().await;
    for (hash, tier, res) in [("hold", 3_000i64, 1080u16), ("h2160", 8_000, 2160)] {
        store
            .put_read(
                hash.into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(QualitySummary {
                        cached: true,
                        source_tier: tier,
                        resolution: res,
                        unverified: false,
                        ..Default::default()
                    }),
                },
            )
            .await
            .unwrap();
    }
    // The served slot is the 2160p copy this time.
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: "h2160".into(),
                file_path: "big.mkv".into(),
            },
        )
        .await
        .unwrap();

    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            hold_torrent(),
            Torrent {
                id: "t2160".into(),
                hash: "h2160".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ],
        add_magnet: Some(AddMagnetResponse {
            id: "tnew".into(),
            uri: String::new(),
        }),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    allow_2160p(&app);

    let rec = store.get_owned("hold".into()).await.unwrap();
    let r = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["h2160".to_string(), "hold".to_string()],
        &rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        matches!(r, Err(UpgradeSkip::NoChange(_))),
        "the swap is skipped (the served copy has more points), got {r:?}"
    );
    assert!(
        store.get_owned("hnew".into()).await.is_none(),
        "no 1080p copy is adopted"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
    assert!(store.get_owned("h2160".into()).await.is_some());
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "h2160",
        "the served selection stays on the 2160p copy"
    );
    assert!(deleted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn movie_upgrade_uses_imdb_from_any_group_record_not_just_representative() {
    // Mixed group: the lexicographically-FIRST hash ("amirror") is an account-mirror record
    // with an EMPTY imdb id (its id never resolved); a later hash ("zengine") carries the real
    // id. The representative used to gate upgrade eligibility is the first hash, so the old code
    // skipped the whole title ("no imdb id") and it was PERMANENTLY un-upgradeable. The fix
    // resolves the scrape id from ANY owned copy, so the upgrade proceeds.
    let store = mem_store().await;
    let web_q = || Some(q1080_web());
    store
        .put_read(
            "amirror".into(),
            TitleCopy {
                request: AcquireRequest {
                    imdb_id: "".into(), // mirror record: id never resolved
                    ..movie_req()
                },
                origin: Origin::AddedDirectly, // account mirror
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: web_q(),
            },
        )
        .await
        .unwrap();
    store
        .put_read(
            "zengine".into(),
            TitleCopy {
                request: movie_req(), // imdb_id "tt1"
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: web_q(),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: "amirror".into(),
                file_path: "old.mkv".into(),
            },
        )
        .await
        .unwrap();

    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(
            vec![
                Torrent {
                    id: "tmir".into(),
                    hash: "amirror".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "teng".into(),
                    hash: "zengine".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            remux_info(),
        )
    });
    let app = app_with(scraper, provider, store.clone());

    run_upgrade_once(&app).await;

    let sel = store.get_selection(movie_slot(27205)).await.unwrap();
    assert_eq!(
        sel.hash, "hnew",
        "upgrade proceeds using the imdb id from a non-representative owned copy"
    );
    assert!(
        store.get_owned("hnew".into()).await.is_some(),
        "staged release is recorded owned"
    );
    assert_eq!(
        store
            .get_owned("hnew".into())
            .await
            .unwrap()
            .request
            .imdb_id,
        "tt1",
        "staged record carries the group-resolved imdb id"
    );
}

#[tokio::test]
async fn movie_upgrade_rolls_back_staged_candidate_when_listing_unavailable() {
    // After staging the upgrade, if the provider listing for the prune is UNAVAILABLE, the engine
    // must ROLL BACK the freshly-staged candidate (delete it + drop its records) and DEFER — never
    // prune (which would treat the still-present old torrent as gone) and never leave an orphaned
    // present-but-untracked torrent (re-adopted as a duplicate). Cursor stays unstamped.
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        // The first get_torrents is the pass's own listing, the second the pre-add presence
        // check (`add_staging_candidate`); the third is the post-stage prune listing → fail it
        // there.
        fail_get_torrents_after: Some(2),
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with(scraper, provider, store.clone());
    run_upgrade_once(&app).await;

    assert!(
        store.get_owned("hnew".into()).await.is_none(),
        "the staged record must be rolled back when the listing is unavailable"
    );
    assert!(
        deleted.lock().unwrap().contains(&"tnew".to_string()),
        "the staged torrent must be deleted on rollback"
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "the current release must be untouched"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "the selection must NOT be swapped (no prune happened)"
    );
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "a deferred title keeps its cursor unstamped"
    );
}

#[tokio::test]
async fn movie_upgrade_keeps_old_record_when_prune_delete_fails() {
    // The swap succeeds (selection → new hash), but pruning the old torrent's delete FAILS. The
    // old owned record must be KEPT (not dropped) so the still-present torrent stays tracked:
    // a present-but-untracked old torrent would be re-adopted by record_mirror_owned as a
    // DUPLICATE. Nothing retries the delete.
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![hold_torrent()],
        add_magnet: Some(AddMagnetResponse {
            id: "tnew".into(),
            uri: String::new(),
        }),
        torrent_info: Some(remux_info()),
        resolved_url: Some("https://cdn/new".into()),
        deleted: deleted.clone(),
        fail_delete: true, // the prune's delete_torrent fails
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew",
        "the selection still swaps to the upgraded release"
    );
    assert!(
        deleted.lock().unwrap().contains(&"told".to_string()),
        "the prune must ATTEMPT to delete the old torrent"
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "on a failed delete the old owned record is kept (no orphan re-adoption)"
    );
}

/// Provider that touches read-activity for the owned copy `hold` inside `get_torrent_info` —
/// simulating a playback read of the copy a swap replaces that begins DURING staging (after
/// `run_upgrade_once`'s per-title read check and the pre-stage check passed). Used to trip
/// `apply_upgrade`'s final read re-check.
#[derive(Debug)]
struct TouchDuringStageProvider {
    ra: Arc<crate::read_activity::ReadActivity>,
    deleted: Arc<std::sync::Mutex<Vec<String>>>,
}
#[async_trait]
impl DebridProvider for TouchDuringStageProvider {
    fn name(&self) -> &'static str {
        "touchstage"
    }
    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        Ok(vec![hold_torrent()])
    }
    async fn get_torrent_info(&self, _id: &str) -> Result<TorrentInfo, reqwest::Error> {
        // A read of the copy the swap would delete begins mid-stage → the final read re-check must
        // trip and force a full rollback.
        self.ra.touch("hold").await;
        Ok(remux_info())
    }
    async fn add_magnet(&self, _m: &str) -> Result<AddMagnetResponse, reqwest::Error> {
        Ok(AddMagnetResponse {
            id: "tnew".into(),
            uri: String::new(),
        })
    }
    async fn select_files(&self, _t: &str, _f: &str) -> Result<(), reqwest::Error> {
        Ok(())
    }
    async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
        self.deleted.lock().unwrap().push(t.to_string());
        Ok(())
    }
    async fn resolve_url(
        &self,
        _l: &crate::provider::FileLocator,
    ) -> Result<String, crate::error::AppError> {
        Ok("https://cdn/new".into())
    }
    async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
}

#[tokio::test]
async fn movie_upgrade_rolls_back_when_a_replaced_copy_is_read_during_staging() {
    // `apply_upgrade`'s final read re-check: no copy of the title is read when
    // `run_upgrade_once` reaches it or when staging starts, the candidate is fully staged, then
    // a read of the copy the swap replaces begins mid-stage. The engine must ROLL BACK the
    // staged candidate (delete + drop records) and DEFER — never prune the old torrent out from
    // under the new read. (Distinct from `active_movie_is_not_pruned`, where the copy is read
    // before the title is reached and nothing is ever staged.)
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let scraper: Arc<dyn Scraper> = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ra = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
    let provider: Arc<dyn DebridProvider> = Arc::new(TouchDuringStageProvider {
        ra: ra.clone(),
        deleted: deleted.clone(),
    });
    // The provider and the app SHARE `ra`: the mid-stage touch must be visible to
    // `apply_upgrade`'s read re-check.
    let mut app = app_with(scraper, provider, store.clone());
    app.read_activity = ra.clone();
    run_upgrade_once(&app).await;

    assert!(
        deleted.lock().unwrap().contains(&"tnew".to_string()),
        "the staged candidate must be deleted on the read-check rollback"
    );
    assert!(
        store.get_owned("hnew".into()).await.is_none(),
        "the staged record must be dropped on rollback"
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "the current release must be untouched"
    );
    assert!(
        !deleted.lock().unwrap().contains(&"told".to_string()),
        "the old torrent must NOT be pruned (the read must not be interrupted)"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "the selection must NOT be swapped"
    );
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "a title deferred mid-stage keeps its cursor unstamped"
    );
}

/// Simulates Real-Debrid's add→select→downloaded lifecycle: a freshly-added (even cached)
/// torrent reports `waiting_files_selection` with its file list already populated, and flips to
/// `downloaded` only AFTER `select_files` is called. The pre-fix ordering (gate on status
/// before selecting) rejects every candidate against this provider; the fixed ordering adopts
/// it. This is a regression guard for the upgrade engine being silently inert on RD.
#[derive(Debug)]
struct RdLifecycleProvider {
    selected: std::sync::atomic::AtomicBool,
    listing: Vec<Torrent>,
    deleted: Arc<std::sync::Mutex<Vec<String>>>,
}
#[async_trait]
impl DebridProvider for RdLifecycleProvider {
    fn name(&self) -> &'static str {
        "rd-lifecycle"
    }
    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        Ok(self.listing.clone())
    }
    async fn get_torrent_info(&self, _id: &str) -> Result<TorrentInfo, reqwest::Error> {
        let sel = self.selected.load(std::sync::atomic::Ordering::SeqCst);
        Ok(TorrentInfo {
            id: "tnew".into(),
            hash: "hnew".into(),
            status: if sel {
                "downloaded".into()
            } else {
                "waiting_files_selection".into()
            },
            files: vec![TorrentFile {
                id: 0,
                path: "M.2020.1080p.REMUX.mkv".into(),
                bytes: 30_000_000_000,
                selected: if sel { 1 } else { 0 },
            }],
            links: vec!["https://cdn/new".into()],
            ..Default::default()
        })
    }
    async fn add_magnet(&self, _m: &str) -> Result<AddMagnetResponse, reqwest::Error> {
        Ok(AddMagnetResponse {
            id: "tnew".into(),
            uri: String::new(),
        })
    }
    async fn select_files(&self, _t: &str, _f: &str) -> Result<(), reqwest::Error> {
        self.selected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
        self.deleted.lock().unwrap().push(t.to_string());
        Ok(())
    }
    async fn resolve_url(
        &self,
        _l: &crate::provider::FileLocator,
    ) -> Result<String, crate::error::AppError> {
        Ok("https://cdn/new".into())
    }
    async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
}

#[tokio::test]
async fn rd_lifecycle_movie_upgrade_selects_before_cached_gate() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;

    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(RdLifecycleProvider {
        selected: std::sync::atomic::AtomicBool::new(false),
        listing: vec![hold_torrent()],
        deleted: deleted.clone(),
    });
    let app = app_with(scraper, provider, store.clone());

    run_upgrade_once(&app).await;

    let sel = store.get_selection(movie_slot(27205)).await.unwrap();
    assert_eq!(
        sel.hash, "hnew",
        "upgrade must select files before gating on `downloaded`, so the cached REMUX is \
         adopted even though RD reports `waiting_files_selection` until selection"
    );
}

/// The upgrade engine never speculatively downloads a release: a staged movie candidate the
/// provider still reports downloading after the cached poll is deleted by the id its add
/// returned, never recorded, and the owned copy and its slot are kept.
#[tokio::test(start_paused = true)]
async fn a_movie_candidate_that_is_not_cached_is_discarded() {
    let store = mem_store().await;
    let hold = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let mut info = remux_info();
    info.status = "downloading".into();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        deleted: deleted.clone(),
        ..staging_mock(vec![hold], info)
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    run_upgrade_once(&app).await;
    assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
    assert_eq!(*deleted.lock().unwrap(), vec!["tnew".to_string()]);
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert!(store.authoritative_meta("hnew".into()).await.is_none());
    assert!(store.get_owned("hold".into()).await.is_some());
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.all_staging_intents().await.is_empty());
}

#[tokio::test]
async fn upgrade_blocked_when_probe_rejects() {
    let store = mem_store().await;
    // Owned: cached WEB 1080p movie, Verified, with a selection pointing at it.
    put_movie_copy(&store, 27205, "tt1", "hold").await;

    // Scraper offers a cached REMUX (a meaningful upgrade that passes scoring + title-validation).
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    // Prober returns a WRONG-language audio track. movie_req()'s original_language is "eng" and
    // AcquisitionConfig::default() uses AudioReq::Original, so an "ita"-only audio set is a
    // positive language violation → probe::verify FailAudio → VerifyResult::Reject("BadAudio").
    let prober: Arc<dyn crate::acquire::Prober> = Arc::new(CannedProber(Ok(vec![Track {
        kind: TrackKind::Audio,
        language: Some("ita".into()),
        assumed: false,
        ..Default::default()
    }])));
    let app = app_with_prober(scraper, provider, store.clone(), prober);

    // No copy of the film read ⇒ staging runs; the probe gate must reject it.
    run_upgrade_once(&app).await;

    // No swap: selection unchanged, the rejected release is NOT owned, and the OLD torrent is
    // NOT pruned. The rejected hash IS blacklisted (so it is never re-tried).
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "selection must not swap on probe reject"
    );
    assert!(
        store.get_owned("hnew".into()).await.is_none(),
        "probe-rejected release must not be recorded owned"
    );
    assert!(
        !deleted.lock().unwrap().contains(&"told".to_string()),
        "old torrent must not be pruned when the upgrade is blocked"
    );
    assert!(
        store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await,
        "probe-rejected hash must be blacklisted"
    );
    assert!(
        deleted.lock().unwrap().contains(&"tnew".to_string()),
        "staged torrent must be cleaned up after probe reject"
    );
}

/// Rule 10: a staged release the probe rejects for its sound is deleted, and what was read from
/// it is stored all the same.
#[tokio::test]
async fn a_staged_upgrade_rejected_for_its_sound_stores_what_was_read() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let info = remux_info();
    let (path, bytes) = (info.files[0].path.clone(), info.files[0].bytes);
    let provider = Arc::new(staging_mock(vec![hold_torrent()], info));
    let tracks = crate::languages::fixtures::mkv(&["ita"], &["eng"]);
    let prober = Arc::new(CannedProber(Ok(tracks.clone())));
    let app = app_with_prober(scraper, provider, store.clone(), prober);

    run_upgrade_once(&app).await;

    assert!(
        store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await
    );
    let readings = store.all_readings().await;
    let read = &readings["hnew"][&path];
    assert_eq!((read.bytes, &read.tracks), (bytes, &tracks));
    assert_eq!(readings["hnew"].len(), 1);
}

/// Movie swap fixture: owned `hold` (Verified, served, quality `owned_q`, torrent `told`) and a
/// scraped `cand` that stages cached as torrent `tnew` with the single video `staged_file`.
/// Returns the app, its store and the provider's deleted-torrent log.
async fn movie_swap_fixture(
    owned_q: QualitySummary,
    cand: RawCandidate,
    staged_file: &str,
    prober: Arc<dyn crate::acquire::Prober>,
) -> (AppState, Store, Arc<std::sync::Mutex<Vec<String>>>) {
    let (app, store, deleted, _) =
        movie_swap_fixture_with(owned_q, cand, staged_file, prober, false).await;
    (app, store, deleted)
}

/// [`movie_swap_fixture`], also returning the provider's add log (infohashes). With
/// `cand_in_account` the candidate's torrent is ALREADY in the provider account (listed as
/// `tnew`, outside this title's group) and the add returns that EXISTING id, as TorBox's
/// `createtorrent` does for a present infohash.
async fn movie_swap_fixture_with(
    owned_q: QualitySummary,
    cand: RawCandidate,
    staged_file: &str,
    prober: Arc<dyn crate::acquire::Prober>,
    cand_in_account: bool,
) -> (
    AppState,
    Store,
    Arc<std::sync::Mutex<Vec<String>>>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let store = mem_store().await;
    store
        .put_read(
            "hold".into(),
            TitleCopy {
                request: movie_req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(owned_q),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: "hold".into(),
                file_path: "old.avi".into(),
            },
        )
        .await
        .unwrap();
    let cand_hash = cand.info_hash.clone();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut torrents = vec![hold_torrent()];
    if cand_in_account {
        torrents.push(Torrent {
            id: "tnew".into(),
            hash: cand_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        });
    }
    // The add returns `tnew` either way: the EXISTING id when the candidate is listed.
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        added: added.clone(),
        ..staging_mock(torrents, staged_movie_info(&cand_hash, staged_file))
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let app = app_with_prober(scraper, provider, store.clone(), prober);
    (app, store, deleted, added)
}

#[tokio::test]
async fn movie_upgrade_rejects_unverifiable_staged_candidate_without_blacklist() {
    // A strictly better cached REMUX whose tracks can't be checked (probe `Accept`) must NOT
    // replace the owned copy: an upgrade never swaps a checked copy for an unchecked one. The
    // staged torrent is dropped, but the hash is NOT blacklisted (nothing is known to be wrong
    // with it — a later probe improvement could still adopt it).
    let owned = q1080_web();
    let (app, store, deleted) = movie_swap_fixture(
        owned,
        remux_candidate(),
        "M.2020.1080p.REMUX.mkv",
        unverifiable_prober(),
    )
    .await;
    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "an unverifiable candidate must not be swapped in"
    );
    assert!(
        store.get_owned("hnew".into()).await.is_none(),
        "an unverifiable candidate must not be recorded owned"
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "the current copy is kept"
    );
    let d = deleted.lock().unwrap().clone();
    assert!(
        d.contains(&"tnew".to_string()),
        "the staged torrent must be deleted"
    );
    assert!(
        !d.contains(&"told".to_string()),
        "the current torrent must not be pruned"
    );
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await,
        "an unverifiable (not wrong) release must not be blacklisted"
    );
    assert_ne!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "evaluated to completion (NoChange) → the cursor advances"
    );
}

#[tokio::test]
async fn movie_upgrade_replaces_unverified_copy_with_verified_one_of_equal_points() {
    // The owned copy's tracks were never checked (flagged `unverified`); a cached release of the
    // SAME kinds, so of as many points, whose tracks PASS the probe replaces it, and the
    // unchecked copy is pruned.
    let mut owned = QualitySummary::of(&release::parse(&web_1080_candidate()));
    owned.unverified = true;
    let (app, store, deleted) = movie_swap_fixture(
        owned,
        web_1080_candidate(),
        "M.2020.1080p.WEB-DL.mkv",
        Arc::new(CannedProber(Ok(vec![Track {
            kind: TrackKind::Audio,
            language: Some("eng".into()),
            assumed: false,
            ..Default::default()
        }]))),
    )
    .await;
    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hweb",
        "the unverified copy is replaced by the checked equal-quality release"
    );
    let new_rec = store
        .get_owned("hweb".into())
        .await
        .expect("replacement recorded owned");
    assert!(
        !new_rec.quality.expect("quality recorded").unverified,
        "the adopted replacement passed the probe → not flagged"
    );
    assert!(
        store.get_owned("hold".into()).await.is_none(),
        "the unchecked copy is pruned"
    );
    assert!(deleted.lock().unwrap().contains(&"told".to_string()));
}

#[tokio::test]
async fn movie_upgrade_leaves_verified_copy_alone_for_a_release_of_equal_points() {
    // Control for the test above: the same equal-quality candidate is NOT an upgrade over a
    // CHECKED copy (the no-churn guard), so nothing is staged.
    let owned = QualitySummary::of(&release::parse(&web_1080_candidate()));
    assert!(!owned.unverified);
    let (app, store, deleted) = movie_swap_fixture(
        owned,
        web_1080_candidate(),
        "M.2020.1080p.WEB-DL.mkv",
        Arc::new(CannedProber(Ok(vec![]))),
    )
    .await;
    run_upgrade_once(&app).await;
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(
        deleted.lock().unwrap().is_empty(),
        "nothing staged or pruned"
    );
}

#[tokio::test]
async fn movie_upgrade_accepts_spoken_language_audio_under_original() {
    // A `fi`-original film whose dialogue is mostly English: TMDB original_language `fi`, but
    // English is a listed spoken language. Under the default AUDIO_LANGUAGE=original an `eng`-audio upgrade candidate must
    // PASS the staging probe (and be adopted), not be blacklisted BadAudio.
    let store = mem_store().await;
    let fi_film = AcquireRequest {
        original_language: Some("fi".into()),
        spoken_languages: Some(vec!["en".into(), "fi".into(), "es".into()]),
        ..movie_req()
    };
    store
        .put_read(
            "hold".into(),
            TitleCopy {
                request: fi_film,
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
    let app = app_with_prober(scraper, provider, store.clone(), prober);

    run_upgrade_once(&app).await;

    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await,
        "an English (spoken-language) release must not be blacklisted BadAudio"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew",
        "the spoken-language upgrade must be adopted"
    );
    // The staged record inherits the title's spoken languages.
    assert_eq!(
        store
            .get_owned("hnew".into())
            .await
            .unwrap()
            .request
            .spoken_languages,
        Some(vec!["en".into(), "fi".into(), "es".into()])
    );
}

#[tokio::test]
async fn active_movie_is_not_pruned() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], staged_movie_info("hnew", "new.mkv"))
    });
    let app = app_with(scraper, provider, store.clone());
    // A player is reading the copy the swap would delete.
    app.read_activity.touch("hold").await;

    run_upgrade_once(&app).await;

    // Nothing pruned, nothing staged, selection unchanged — the upgrade was deferred.
    assert!(
        deleted.lock().unwrap().is_empty(),
        "a copy being read must not be pruned"
    );
    assert!(
        store.get_owned("hnew".into()).await.is_none(),
        "no stage while a copy of the title is read"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "selection unchanged"
    );
    // The round-robin cursor must NOT advance for a title skipped because one of its copies is
    // being read — otherwise it would be marked "checked" and skipped for a full cursor wrap.
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "an idle-deferred title must keep its cursor unstamped"
    );
}

/// 2026-11-12: a swap made Jellyfin probe the file it had just added, and that read held back
/// the rest of the pass. A read of a torrent the swap doesn't delete or take a slot from must not
/// defer it.
#[tokio::test]
async fn a_read_of_another_torrent_does_not_hold_back_a_movie_swap() {
    let store = mem_store().await;
    let old = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![old], deleted.clone());
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    app.read_activity.touch("hsomeotherfilm").await;

    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew",
        "the swap goes ahead"
    );
    assert!(deleted.lock().unwrap().contains(&"t-hold".to_string()));
    assert!(store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0);
}

/// Rule 2: a film owned both as a copy DMM fetched and as the user's own (mirror) copy: the swap
/// prunes both, and the replacement DMM staged is recorded as fetched, whichever it replaced.
#[tokio::test]
async fn a_replacement_of_a_hand_added_copy_is_recorded_as_fetched() {
    let store = mem_store().await;
    let engine = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let mirror_copy = put_movie_copy(&store, 27205, "tt1", "hmirror").await;
    make_mirror(&store, "hmirror").await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![engine, mirror_copy], deleted.clone());
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    let rec = store.get_owned("hnew".into()).await.unwrap();
    assert_eq!(rec.origin, Origin::Fetched);
    assert!(
        engine_hashes(&store, MediaType::Movie, 27205)
            .await
            .contains(&"hnew".to_string()),
        "so it reads as a copy the service fetched"
    );
}

/// A `Pending` copy is `observe`'s (still downloading, or unchecked): the film is left alone
/// until it settles instead of having the download pruned by a swap.
#[tokio::test]
async fn a_movie_with_a_pending_copy_is_left_to_observe() {
    let store = mem_store().await;
    let settled = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let mut pending = store.get_owned("hold".into()).await.unwrap();
    pending.status = OwnedStatus::Pending;
    pending.quality.as_mut().unwrap().cached = false;
    store.put_read("hpend".into(), pending).await.unwrap();
    let downloading = Torrent {
        id: "t-hpend".into(),
        hash: "hpend".into(),
        status: "downloading".into(),
        ..Default::default()
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![settled, downloading], deleted.clone());
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let rec = store.get_owned("hold".into()).await.unwrap();

    let r = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string(), "hpend".to_string()],
        &rec,
        Duration::from_secs(0),
    )
    .await;

    assert!(matches!(r, Err(UpgradeSkip::Deferred(_))));
    assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert!(store.get_owned("hpend".into()).await.is_some());
}

// ── a film inside a set ─────────────────────────────────────────────

/// Rule 39: a film whose copy sits in a set is upgraded like any other film. The better
/// release is staged for it, recorded as fetched for it, and the film's slot moves there. Here
/// the set was added directly, and its cached file list shows both films selected. Its other
/// film waits for the designated user, so it is kept, and the set stays for it (rule 40).
#[tokio::test]
async fn a_film_whose_copy_sits_in_a_set_is_upgraded_like_any_other() {
    let store = mem_store().await;
    let feature = |id: u32, path: &str| TorrentFile {
        id,
        path: path.into(),
        bytes: 8_000_000_000,
        selected: 1,
    };
    store
        .put_infos(vec![(
            "t-hset".into(),
            TorrentInfo {
                id: "t-hset".into(),
                hash: "hset".into(),
                status: "downloaded".into(),
                files: vec![feature(0, "Set/M.2020.mkv"), feature(1, "Set/N.2021.mkv")],
                ..Default::default()
            },
        )])
        .await
        .unwrap();
    let set = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
        set_files(q1080_web(), q1080_remux()),
    );
    let (app, scraper, deleted) = pass_over(&store, vec![("hset", set)]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the film's slot moves");
    assert!(scraper.asked().contains(&"tt0027205".to_string()));
    let staged = store
        .get_torrent("hnew".into())
        .await
        .expect("the staged copy is recorded");
    assert_eq!(staged.origin, Origin::Fetched);
    assert_eq!(
        staged.fetched_for,
        Some(crate::torrents::FetchedFor {
            kind: MediaKind::Movie,
            tmdb_id: SET_FILM,
            season: None,
            episode: None,
        })
    );
    assert!(
        store.get_torrent("hset".into()).await.is_some(),
        "the set stays for its other film"
    );
    assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
}

/// Rule 40: after a swap, a set that holds the only copy of another kept film stays as it was,
/// and only the slot of the film it replaced moves. Here DMM fetched the set for the film, and
/// the other film came along and is on a list.
#[tokio::test]
async fn after_a_swap_a_set_stays_while_another_kept_film_needs_it_and_only_the_slot_moves() {
    let store = mem_store().await;
    let film = held_film(SET_FILM, "M");
    let set = crate::torrents::fixtures::fetched(
        &film,
        vec![film.clone(), held_film(OTHER_FILM, "N")],
        set_files(q1080_web(), q1080_remux()),
    );
    let (app, _, deleted) = pass_over(&store, vec![("hset", set.clone())]).await;
    list_movie(&store, OTHER_FILM).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert_eq!(
        store.get_torrent("hset".into()).await,
        Some(set),
        "the set stays as it was"
    );
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
}

/// Rule 40: after a swap, a set goes when no kept title needs any of its copies: its other film
/// came along and nobody lists it, or a list holds it and another torrent serves it as well.
#[tokio::test]
async fn after_a_swap_a_set_goes_when_no_kept_title_needs_any_of_its_copies() {
    for other_listed in [false, true] {
        let store = mem_store().await;
        let film = held_film(SET_FILM, "M");
        let other = held_film(OTHER_FILM, "N");
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), other.clone()],
            set_files(q1080_web(), q1080_remux()),
        );
        let mut records = vec![("hset", set)];
        if other_listed {
            list_movie(&store, OTHER_FILM).await;
            // A copy of the other film alone, as good as the set's, that the library serves.
            let path = "N.2021.1080p.BluRay.REMUX.mkv";
            store
                .put_infos(vec![(
                    "t-hother".into(),
                    TorrentInfo {
                        id: "t-hother".into(),
                        hash: "hother".into(),
                        status: "downloaded".into(),
                        files: vec![TorrentFile {
                            id: 0,
                            path: path.into(),
                            bytes: 8_000_000_000,
                            selected: 1,
                        }],
                        ..Default::default()
                    },
                )])
                .await
                .unwrap();
            records.push((
                "hother",
                crate::torrents::fixtures::added_directly(
                    vec![other],
                    vec![film_file_of(path, OTHER_FILM, q1080_remux())],
                ),
            ));
        }
        let (app, _, deleted) = pass_over(&store, records).await;

        run_upgrade_once(&app).await;

        assert_eq!(
            set_film_slot(&store).await,
            "hnew",
            "listed: {other_listed}"
        );
        assert!(
            store.get_torrent("hset".into()).await.is_none(),
            "listed: {other_listed}"
        );
        assert!(
            deleted.lock().unwrap().contains(&"t-hset".to_string()),
            "listed: {other_listed}"
        );
        if other_listed {
            assert!(store.get_torrent("hother".into()).await.is_some());
        }
    }
}

/// Rule 31: a torrent added directly that holds a file DMM could not place stays when an
/// upgrade replaces its film's copy, and only the film's slot moves.
#[tokio::test]
async fn a_hand_added_torrent_with_a_file_dmm_could_not_place_stays_after_its_film_is_replaced() {
    let store = mem_store().await;
    let torrent = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M")],
        vec![
            film_file_of("M.2020.mkv", SET_FILM, q1080_web()),
            crate::torrents::fixtures::unplaced("Bonus/Something Else.mkv", 900_000_000),
        ],
    );
    let (app, _, deleted) = pass_over(&store, vec![("hhand", torrent.clone())]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert_eq!(store.get_torrent("hhand".into()).await, Some(torrent));
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
}

/// Ruling 23 with rule 40: a torrent added directly that DMM read as one film, with another
/// film's file of feature length beside it under a name with no year, is a set DMM could not
/// split. When an upgrade replaces its film's copy, it stays as it was, and only the film's slot
/// moves.
#[tokio::test]
async fn after_a_swap_an_unsplit_set_stays_and_only_the_slot_moves() {
    let store = mem_store().await;
    let set = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M")],
        vec![
            film_file_of("Set/M.mkv", SET_FILM, q1080_web()),
            crate::torrents::fixtures::beside(
                "Set/The.Other.Film.mkv",
                6_000_000_000,
                MediaKind::Movie,
                SET_FILM,
            ),
        ],
    );
    let (app, _, deleted) = pass_over(&store, vec![("hunsplit", set.clone())]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert_eq!(
        store.get_torrent("hunsplit".into()).await,
        Some(set),
        "the set stays as it was"
    );
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
}

/// Rule 19 of the re-match design with rule 40: a hand-added copy of the film whose 1.4 GB
/// making-of a person set to "Not a film or an episode" is no set DMM could not split and holds
/// no file DMM could not place, so when an upgrade replaces its film's copy it goes, as a plain
/// copy would.
#[tokio::test]
async fn after_a_swap_a_copy_whose_large_extra_a_person_set_to_nothing_goes() {
    use crate::torrents::Placement;
    const MAKING_OF: &str = "Copy/Making.Of.mkv";
    let store = mem_store().await;
    let copy = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M")],
        vec![
            film_file_of("Copy/M.mkv", SET_FILM, q1080_web()),
            crate::torrents::fixtures::unplaced(MAKING_OF, 1_400_000_000),
        ],
    );
    store
        .put_corrections(
            "hcorrected".into(),
            vec![crate::corrections::fixtures::correction(
                MAKING_OF,
                1_400_000_000,
                Placement::Film { tmdb_id: SET_FILM },
                Placement::Nothing { beside: None },
            )],
        )
        .await
        .unwrap();
    let (app, _, deleted) = pass_over(&store, vec![("hcorrected", copy)]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(store.get_torrent("hcorrected".into()).await.is_none());
    assert!(deleted
        .lock()
        .unwrap()
        .contains(&"t-hcorrected".to_string()));
}

/// A pass over `records`, each listed as the downloaded torrent `t<hash>` with its read files,
/// whose search finds only `cand`, which stages as the torrent `tnew` holding `staged`.
/// [`SET_FILM`]'s slot names its file in the first record that holds a copy of it. Returns the
/// app, the file lists of the listed torrents and of the staged one, and the hashes added.
async fn film_pass(
    store: &Store,
    records: Vec<(&str, TorrentRecord)>,
    cand: RawCandidate,
    staged: &str,
) -> (
    AppState,
    Vec<TorrentInfo>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let mut infos = Vec::new();
    for (hash, rec) in records {
        let paths: Vec<String> = match &rec.files {
            crate::torrents::Files::Read(files) => files.iter().map(|f| f.path.clone()).collect(),
            crate::torrents::Files::Unread { .. } => Vec::new(),
        };
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        infos.push(listed_files(&format!("t{hash}"), hash, &paths));
        if let Some(file) = rec.film_copy(SET_FILM) {
            if store.get_selection(movie_slot(SET_FILM)).await.is_none() {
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
        }
        store.put_placed(hash.into(), rec).await.unwrap();
    }
    let listing = infos
        .iter()
        .map(|info| Torrent {
            id: info.id.clone(),
            hash: info.hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        })
        .collect();
    let provider = staging_mock(listing, staged_movie_info(&cand.info_hash, staged));
    let added = provider.added.clone();
    infos.push(listed_files("tnew", &cand.info_hash, &[staged]));
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    (
        app_with(scraper, Arc::new(provider), store.clone()),
        infos,
        added,
    )
}

/// The film's only copy is an unchecked 1080p BluRay file in a torrent added directly that holds
/// a file DMM could not place, which rule 40 keeps after any swap. A checked 1080p WEB release
/// has fewer points, so it does not improve on the copy. Over two visits, with dedup between
/// them, nothing is added.
#[tokio::test]
async fn an_unchecked_copy_that_stays_is_not_replaced_by_a_release_of_fewer_points() {
    let store = mem_store().await;
    let web = QualitySummary::of(&release::parse(&web_1080_candidate()));
    let path = "M.2020.1080p.BluRay.mkv";
    let hand = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M")],
        vec![
            film_file_of(
                path,
                SET_FILM,
                QualitySummary {
                    source_tier: 6_000,
                    unverified: true,
                    ..web
                },
            ),
            crate::torrents::fixtures::unplaced("Bonus/Something Else.mkv", 900_000_000),
        ],
    );
    let staged = "M.2020.1080p.WEB-DL.mkv";
    let (app, infos, added) =
        film_pass(&store, vec![("hhand", hand)], web_1080_candidate(), staged).await;

    for _ in 0..2 {
        run_upgrade_once(&app).await;
        let file = crate::torrents::fixtures::film_file(staged, 8_000_000_000, SET_FILM);
        dedup_after_the_idle_window(&app, "hweb", vec![file], &infos).await;
    }

    let added = added.lock().unwrap().clone();
    assert!(added.is_empty(), "staged: {added:?}");
    assert_eq!(set_film_slot(&store).await, "hhand");
}

/// Rule 22 of the points design, with ruling 29: the film's copy an admin picked at 2160p, on
/// "Never", sits in a set whose other film is listed and held nowhere else, so rule 40 keeps the
/// set after any swap. Dedup ranks the set's file below a 1080p release, so that one takes the
/// film's slot and stays. Over two visits, with dedup between them, it is added once.
#[tokio::test]
async fn a_pick_on_never_in_a_set_another_kept_film_needs_is_replaced_beside_it() {
    let store = mem_store().await;
    let film = held_film(SET_FILM, "M");
    let set = crate::torrents::fixtures::fetched(
        &film,
        vec![film.clone(), held_film(OTHER_FILM, "N")],
        set_files(q2160_remux(), q1080_remux()),
    );
    list_movie(&store, OTHER_FILM).await;
    let (app, infos, added) =
        film_pass(&store, vec![("hset", set)], remux_candidate(), "new.mkv").await;
    older_pick(&store, movie_slot(SET_FILM), "hset", &[]).await;

    for _ in 0..2 {
        run_upgrade_once(&app).await;
        let file = crate::torrents::fixtures::film_file("new.mkv", 8_000_000_000, SET_FILM);
        dedup_after_the_idle_window(&app, "hnew", vec![file], &infos).await;
    }

    assert_eq!(*added.lock().unwrap(), ["hnew"]);
    assert_eq!(set_film_slot(&store).await, "hnew");
    for hash in ["hset", "hnew"] {
        assert!(store.get_torrent(hash.into()).await.is_some(), "{hash}");
    }
}

/// Ruling 29 leaves an ordinary upgrade alone: a better release of a film whose copy sits in a
/// set another kept film needs is staged, the film's slot moves, and the set stays. Dedup keeps
/// both, since the new copy ranks above the set's, and the next visit stages nothing more.
#[tokio::test]
async fn an_upgrade_to_a_better_copy_is_staged_though_the_set_it_replaces_stays() {
    let store = mem_store().await;
    let film = held_film(SET_FILM, "M");
    let set = crate::torrents::fixtures::fetched(
        &film,
        vec![film.clone(), held_film(OTHER_FILM, "N")],
        set_files(q1080_web(), q1080_remux()),
    );
    list_movie(&store, OTHER_FILM).await;
    let (app, infos, added) = film_pass(
        &store,
        vec![("hset", set.clone())],
        remux_candidate(),
        "new.mkv",
    )
    .await;

    for _ in 0..2 {
        run_upgrade_once(&app).await;
        let file = crate::torrents::fixtures::film_file("new.mkv", 8_000_000_000, SET_FILM);
        dedup_after_the_idle_window(&app, "hnew", vec![file], &infos).await;
    }

    assert_eq!(*added.lock().unwrap(), ["hnew"]);
    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(store.get_torrent("hnew".into()).await.is_some());
    assert_eq!(store.get_torrent("hset".into()).await, Some(set));
}

// ── copies with the wrong sound ─────────────────────────────────────

/// Rule 20: the resolution of a copy with the wrong sound sets no bar, so a 720p release in
/// English takes its place, and the next day changes nothing.
#[tokio::test]
async fn a_russian_1080p_film_is_replaced_by_an_english_720p_release() {
    let new = offer(FILM_WANTED, "hnew", "720p.WEB-DL", english());
    let shelf = Shelf::film(q1080_remux(), russian(), vec![new]).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "day {day}");
        assert_eq!(shelf.holds().await, ["hnew"], "day {day}");
        assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hnew");
    }
}

#[tokio::test]
async fn a_russian_1080p_film_is_replaced_by_the_best_ready_release_within_the_cap() {
    let offers = vec![
        offer(FILM_WANTED, "h720", "720p.WEB-DL", english()),
        offer(FILM_WANTED, "h2160", "2160p.WEB-DL", english()),
        offer(FILM_WANTED, "h1080", "1080p.WEB-DL", english()),
    ];
    let shelf = Shelf::film(q1080_remux(), russian(), offers).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["h1080"], "day {day}");
        assert_eq!(shelf.holds().await, ["h1080"], "day {day}");
    }
}

/// The film [`SET_FILM`] held in a 1080p HDTV copy, `hold`, and in `havi`, an AVI of `beside`,
/// which nothing can check.
async fn a_film_beside_an_avi(beside: QualitySummary, offers: Vec<Offer>) -> Shelf {
    let hdtv = QualitySummary {
        source_tier: 1_000,
        ..q1080_web()
    };
    let film = |path: &str, quality| {
        let file = film_file_of(path, SET_FILM, quality);
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    let copies = vec![
        ("hold", film(OLD_FILM, hdtv), vec![english()]),
        ("havi", film("M.2020.avi", unverified(beside)), vec![]),
    ];
    Shelf::with_slots(copies, offers).await
}

/// Ruling 43 of the points plan (finding D3): a slot never leaves the checked copy for an AVI of
/// the same resolution, and dedup deletes neither, so the AVI holds back no replacement of the
/// copy that serves. It stays beside a release worth less than it and goes with the swap to one
/// worth as much. The next days change nothing.
#[tokio::test]
async fn a_copy_that_can_neither_serve_nor_delete_sets_no_bar_for_a_film() {
    for (name, left) in [
        ("1080p.BluRay", vec!["havi", "hnew"]),
        ("1080p.BluRay.REMUX", vec!["hnew"]),
    ] {
        let new = offer(FILM_WANTED, "hnew", name, english());
        let shelf = a_film_beside_an_avi(q1080_remux(), vec![new]).await;
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hnew"], "{name}, day {day}");
            assert_eq!(shelf.holds().await, left, "{name}, day {day}");
            assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hnew", "{name}");
        }
    }
    // An AVI of a higher resolution would take the slot, so it goes on setting the bar.
    let new = offer(FILM_WANTED, "hnew", "1080p.BluRay", english());
    let shelf = a_film_beside_an_avi(q2160_remux(), vec![new]).await;
    shelf.change_config(uhd_allowed).await;
    shelf.day().await;
    assert!(shelf.added().is_empty(), "{:?}", shelf.added());
}

/// Rule 24 of the releases design: a copy an admin turned away sets no bar, so it does not hold
/// back the replacement of one of a ruled-out kind either. The film is held at 2160p, which is
/// ruled out, and in a 1080p Remux that is turned away or is not, and a 1080p WEB release is to
/// be had. It makes no difference whether an admin picked the 2160p copy.
#[tokio::test]
async fn a_turned_away_copy_holds_back_no_replacement() {
    for (turned_away, picked) in [(true, true), (true, false), (false, true), (false, false)] {
        let film = |hash, path, quality| {
            let file = film_file_of(path, SET_FILM, quality);
            let titles = vec![the_film(SET_FILM)];
            let record = crate::torrents::fixtures::added_directly(titles, vec![file]);
            (hash, record, vec![english()])
        };
        let copies = vec![
            film("hold", OLD_FILM, q2160_remux()),
            film("hother", "M.2020.other.mkv", q1080_remux()),
        ];
        let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        if picked {
            older_pick(&shelf.app.store, movie_slot(SET_FILM), "hold", &[]).await;
        }
        if turned_away {
            let everything = crate::turned_away::Scope::Everything;
            turn_away(&shelf.app.store, "hother", everything).await;
        }
        shelf.pass().await;
        let added = shelf.added();
        assert_eq!(
            added.len(),
            usize::from(turned_away),
            "{turned_away}, picked: {picked}: {added:?}"
        );
    }
}

/// Ruling 50 of the points plan: the copy that serves a film sets the bar, though nothing could
/// check it, whether the film's slot names it or it is the one shown without a slot. Here it is
/// a Remux, an AVI or an MKV without its subtitles, beside a checked copy. The release on offer
/// is worth the step more than the checked copy and less than the Remux, so nothing moves.
#[tokio::test]
async fn the_copy_that_serves_a_film_sets_the_bar_though_nothing_checked_it() {
    let film = |path: &str, quality| {
        let file = film_file_of(path, SET_FILM, quality);
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    for (beside, on_offer) in [
        (q1080_hdtv(), "1080p.WEB-DL"),
        (q1080_web(), "1080p.BluRay"),
    ] {
        for (path, quality, reads) in [
            ("M.2020.avi", unverified(q1080_remux()), vec![]),
            (OLD_FILM, q1080_remux(), vec![reading(&["eng"], &[])]),
        ] {
            for with_slot in [true, false] {
                let case = format!("{path} beside {on_offer}, a slot: {with_slot}");
                let copies = vec![
                    ("ha", film(path, quality.clone()), reads.clone()),
                    ("hb", film(OLD_FILM, beside.clone()), vec![english()]),
                ];
                let new = vec![offer(FILM_WANTED, "hnew", on_offer, english())];
                let shelf = if with_slot {
                    Shelf::with_slots(copies, new).await
                } else {
                    Shelf::new(copies, new).await
                };
                let slot = movie_slot(SET_FILM);
                let served = if with_slot { "ha" } else { "nothing" };
                shelf.scan().await;
                assert_eq!(shelf.serves(slot.clone()).await, served, "{case}: before");
                for day in 1..=2 {
                    shelf.day().await;
                    let case = format!("{case}, day {day}");
                    assert!(shelf.added().is_empty(), "{case}: {:?}", shelf.added());
                    assert_eq!(shelf.holds().await, ["ha", "hb"], "{case}");
                    assert_eq!(shelf.serves(slot.clone()).await, served, "{case}");
                }
            }
        }
    }
}

/// Finding G2 of the re-review of Task 6: the film's slot names a copy with the wrong sound, or
/// one just turned away, and the scan has not moved it yet. It cannot be told which copy will
/// serve then, so the Remux beside it sets the bar and nothing is staged. After the scan the
/// Remux plays, and the next days change nothing.
#[tokio::test]
async fn while_the_slot_names_a_copy_about_to_lose_it_every_other_copy_sets_the_bar() {
    let film = |path: &str, quality| {
        let file = film_file_of(path, SET_FILM, quality);
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    for refused in [true, false] {
        for (path, quality, reads) in [
            ("M.2020.avi", unverified(q1080_remux()), vec![]),
            (OLD_FILM, q1080_remux(), vec![reading(&["eng"], &[])]),
        ] {
            let case = format!("{path}, turned away: {refused}");
            let sound = if refused { english() } else { russian() };
            let copies = vec![
                ("hslot", film(OLD_FILM, q1080_web()), vec![sound]),
                ("ha", film(path, quality), reads),
                ("hb", film(OLD_FILM, q1080_hdtv()), vec![english()]),
            ];
            let new = vec![offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english())];
            let shelf = Shelf::with_slots(copies, new).await;
            if refused {
                let everything = crate::turned_away::Scope::Everything;
                turn_away(&shelf.app.store, "hslot", everything).await;
            }
            shelf.pass().await;
            assert!(shelf.added().is_empty(), "{case}: {:?}", shelf.added());
            let held = shelf.holds().await;
            assert_eq!(held, ["ha", "hb", "hslot"], "{case}");
            // The scan gives the slot to the Remux, or deletes the dub with its slot, and the
            // Remux is then the copy shown without one.
            shelf.scan().await;
            let serves = shelf.serves(movie_slot(SET_FILM)).await;
            assert!(["ha", "nothing"].contains(&serves.as_str()), "{case}");
            shelf.day().await;
            assert!(shelf.added().is_empty(), "{case}: {:?}", shelf.added());
            let after = shelf.serves(movie_slot(SET_FILM)).await;
            assert_eq!(after, serves, "{case}");
        }
    }
}

/// Finding JB4 of the final review (ruling 78 of the points plan): a film plays in 480p beside a
/// 1080p Remux whose name gives only Russian and whose sound nothing can tell. No slot ever takes
/// that copy, so it sets no bar, and a 720p release in English is adopted. The dub stays beside
/// it. The same holds when the film plays from a copy in Russian, and when it plays from one an
/// admin turned away.
#[tokio::test]
async fn a_dub_that_can_never_serve_sets_no_bar_for_a_film() {
    let sd = QualitySummary {
        resolution: 480,
        ..q720_web()
    };
    let film = |path: &str, quality| {
        let file = film_file_of(path, SET_FILM, quality);
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    for (path, quality, reads) in [
        ("M.2020.1080p.RUS.avi", unverified(q1080_remux()), vec![]),
        (
            "M.2020.1080p.RUS.mkv",
            q1080_remux(),
            vec![reading(&["?"], &["eng"])],
        ),
    ] {
        for (serving, sound, refused) in [
            ("in English", english(), false),
            ("in Russian", russian(), false),
            ("turned away", english(), true),
        ] {
            let case = format!("{path} beside one {serving}");
            let copies = vec![
                ("hold", film(OLD_FILM, sd.clone()), vec![sound]),
                ("hdub", film(path, quality.clone()), reads.clone()),
            ];
            let new = offer(FILM_WANTED, "hnew", "720p.WEB-DL", english());
            let shelf = Shelf::with_slots(copies, vec![new]).await;
            if refused {
                let everything = crate::turned_away::Scope::Everything;
                turn_away(&shelf.app.store, "hold", everything).await;
            }
            for day in 1..=3 {
                shelf.day().await;
                assert_eq!(shelf.added(), ["hnew"], "{case}, day {day}");
                assert_eq!(shelf.holds().await, ["hdub", "hnew"], "{case}, day {day}");
                let serves = shelf.serves(movie_slot(SET_FILM)).await;
                assert_eq!(serves, "hnew", "{case}, day {day}");
            }
        }
    }
    // The dub that serves the film sets the bar, alone or beside a second one.
    for held in [vec!["hdub"], vec!["hdub", "hdub2"]] {
        let copies = held.iter().map(|hash| {
            let path = "M.2020.1080p.RUS.avi";
            (*hash, film(path, unverified(q1080_remux())), vec![])
        });
        let new = offer(FILM_WANTED, "hnew", "720p.WEB-DL", english());
        let shelf = Shelf::with_slots(copies.collect(), vec![new]).await;
        shelf.day().await;
        assert!(shelf.added().is_empty(), "{held:?}: {:?}", shelf.added());
    }
}

/// With no release on offer, and with one that has the wrong sound too.
#[tokio::test]
async fn a_wrong_sound_film_with_nothing_on_offer_stays() {
    for offers in [
        vec![],
        vec![offer(FILM_WANTED, "hnew", "1080p.WEB-DL", russian())],
    ] {
        let staged = offers.len();
        let shelf = Shelf::film(q1080_remux(), russian(), offers).await;
        for _ in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added().len(), staged);
            assert_eq!(shelf.holds().await, ["hold"]);
            assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hold");
        }
    }
}

/// Rule 20 beside another copy: the English copy sets the bar, so a release no better than it
/// is not staged, and the Russian copy holds no better one back.
#[tokio::test]
async fn a_film_held_in_russian_and_english_is_upgraded_from_the_english_copy() {
    for (russian_copy, quality, taken) in [
        (q2160_remux(), "720p.WEB-DL", false),
        (q2160_remux(), "1080p.WEB-DL", true),
        (q1080_remux(), "720p.WEB-DL", false),
        (q1080_remux(), "1080p.WEB-DL", true),
    ] {
        let new = offer(FILM_WANTED, "hnew", quality, english());
        let copy = |path: &str, quality: QualitySummary| {
            let file = film_file_of(path, SET_FILM, quality);
            crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
        };
        let copies = vec![
            ("hold", copy(OLD_FILM, russian_copy), vec![russian()]),
            ("hgood", copy("good.mkv", q720_web()), vec![english()]),
        ];
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        shelf.pass().await;
        assert_eq!(shelf.added().len(), usize::from(taken), "{quality}");
        assert_eq!(shelf.asked(), [FILM_WANTED], "{quality}");
        if taken {
            assert_eq!(shelf.holds().await, ["hnew"], "{quality}");
        } else {
            assert_eq!(shelf.searched(OLD_FILM).await, None, "{quality}");
        }
    }
}

/// Rule 21, for a film and for a file of a pack, whose other file stays.
#[tokio::test]
async fn a_wrong_sound_copy_on_never_is_replaced() {
    let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::film(q2160_remux(), russian(), vec![new]).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "day {day}");
        assert_eq!(shelf.holds().await, ["hnew"], "day {day}");
    }

    let new = |ep| offer(episode_wanted(ep), "hnew", "1080p.WEB-DL", english());
    let copies = vec![Shelf::episodes(&[
        (E1, q2160_remux(), russian()),
        (E2, q2160_remux(), english()),
    ])];
    let shelf = Shelf::with_slots(copies, vec![new(E1)]).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "day {day}");
        assert_eq!(shelf.holds().await, ["hnew", "hold"], "day {day}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hnew", "day {day}");
        assert_eq!(shelf.serves(slot_of(E2)).await, "hold", "day {day}");
    }
}

/// Rule 24: a file unchecked for its subtitles, or for an assumed sound language, gives way to
/// a checked release of its tier and resolution, never of a lower one, though its codec earns
/// more. For a film, an episode alone and an episode of a pack.
#[tokio::test]
async fn a_film_without_its_subtitles_is_not_replaced_by_a_lower_tier_or_resolution() {
    let no_subtitles = || reading(&["eng"], &[]);
    let assumed = || reading(&["eng*", "rus"], &["eng"]);
    let in_french = |title: crate::torrents::HeldTitle| crate::torrents::HeldTitle {
        original_language: Some("fr".into()),
        spoken_languages: Some(vec!["fr".into()]),
        ..title
    };
    let french = || reading(&["fre"], &["eng"]);
    let q720_bluray = || QualitySummary {
        source_tier: 6_000,
        ..q720_web()
    };
    for (old, quality, taken) in [
        (q1080_bluray(), "1080p.WEB-DL", false),
        (q1080_bluray(), "720p.BluRay", false),
        (q1080_bluray(), "1080p.BluRay", true),
        // More points, and yet a lower source.
        (q720_bluray(), "1080p.WEB-DL", false),
        (q720_bluray(), "1080p.BluRay", true),
    ] {
        for (read, new) in [(no_subtitles(), english()), (assumed(), french())] {
            let case = format!("{quality} for {}p and {:?}", old.resolution, read.tracks);
            let retitled = |title: crate::torrents::HeldTitle| {
                if read == assumed() {
                    in_french(title)
                } else {
                    title
                }
            };
            let file = film_file_of(OLD_FILM, SET_FILM, old.clone());
            let film = crate::torrents::fixtures::added_directly(
                vec![retitled(the_film(SET_FILM))],
                vec![file],
            );
            let new_film = offer(FILM_WANTED, "hnew", quality, new.clone());
            let copies = vec![("hold", film, vec![read.clone()])];
            let shelf = Shelf::with_slots(copies, vec![new_film]).await;
            shelf.day().await;
            assert_eq!(shelf.added().len(), usize::from(taken), "{case}");
            let expected = if taken { "hnew" } else { "hold" };
            assert_eq!(shelf.holds().await, [expected], "{case}");

            for pack in [false, true] {
                let mut episodes = vec![(E1, old.clone(), read.clone())];
                if pack {
                    episodes.push((E2, old.clone(), new.clone()));
                }
                let (hash, mut record, reads) = Shelf::episodes(&episodes);
                record.titles = vec![retitled(the_show())];
                let new = offer(episode_wanted(E1), "hnew", quality, new.clone());
                let shelf = Shelf::with_slots(vec![(hash, record, reads)], vec![new]).await;
                shelf.day().await;
                assert_eq!(shelf.added().len(), usize::from(taken), "{case}, {pack}");
                assert_eq!(shelf.serves(slot_of(E1)).await, expected, "{case}, {pack}");
            }
        }
    }
}

/// Rule 30. A release that fails its check counts as nothing found.
#[tokio::test]
async fn a_search_that_found_nothing_is_not_repeated_for_a_week() {
    for failing in [false, true] {
        let offers = |wanted| {
            let hash = "hbad";
            let failing = failing.then(|| offer(wanted, hash, "1080p.WEB-DL", russian()));
            failing.into_iter().collect()
        };
        for (shelf, path, wanted) in held_in_russian(offers).await {
            let searches = async || {
                shelf.day().await;
                shelf.asked().iter().filter(|w| **w == wanted).count()
            };
            assert_eq!(searches().await, 1, "{wanted:?}");
            assert!(shelf.searched(&path).await.is_some());
            assert_eq!(searches().await, 0, "{wanted:?}: the next day");
            shelf.searched_ago(&path, 6 * DAY).await;
            assert_eq!(searches().await, 0, "{wanted:?}: six days later");
            shelf.searched_ago(&path, 7 * DAY).await;
            assert_eq!(searches().await, 1, "{wanted:?}: a week later");
        }
    }
}

#[tokio::test]
async fn a_search_that_found_nothing_is_not_repeated_for_a_week_unless_the_language_changed() {
    for (shelf, path, wanted) in held_in_russian(|_| vec![]).await {
        // The pack's other episode is searched for as ever.
        let searches = async || {
            shelf.day().await;
            shelf.asked().iter().filter(|w| **w == wanted).count()
        };
        assert_eq!(searches().await, 1, "{wanted:?}");
        // Changed an hour before the search, two days ago: the change has settled since.
        shelf.searched_ago(&path, 2 * DAY).await;
        languages_changed(&shelf.app.store, 2 * DAY + 3600).await;
        assert_eq!(searches().await, 1, "{wanted:?}: once the change settled");
        assert_eq!(searches().await, 0, "{wanted:?}: the next day");
        // The points changed then, and no language: the week goes on.
        shelf.searched_ago(&path, 2 * DAY).await;
        languages_changed(&shelf.app.store, 30 * DAY).await;
        points_changed(&shelf.app.store, 2 * DAY + 3600).await;
        assert_eq!(searches().await, 0, "{wanted:?}: only the points changed");
    }
}

/// A search that is down, and a check that gives no answer, say nothing of what there is.
#[tokio::test]
async fn a_deferred_search_is_tried_again_the_next_day() {
    for down in [true, false] {
        let offers = |wanted| {
            let new = offer(wanted, "hnew", "1080p.WEB-DL", english());
            vec![Offer {
                tracks: down.then(|| english().tracks),
                ..new
            }]
        };
        for (shelf, path, wanted) in held_in_russian(offers).await {
            shelf.offers.down.store(down, Ordering::SeqCst);
            for day in 1..=2 {
                shelf.day().await;
                assert!(shelf.asked().contains(&wanted), "{wanted:?}, day {day}");
                assert_eq!(shelf.searched(&path).await, None, "{wanted:?}, day {day}");
            }
            assert_eq!(shelf.holds().await, ["hold"], "{wanted:?}");
        }
    }
}

/// Ruling V: a release dedup deleted again, or would, is not taken, so a file whose only
/// release it is has had its search.
#[tokio::test]
async fn a_file_whose_only_release_was_dropped_for_dedup_has_had_its_search() {
    let offers = |wanted| vec![offer(wanted, "hnew", "1080p.WEB-DL", english())];
    for (shelf, path, wanted) in held_in_russian(offers).await {
        let kind = match wanted.1 {
            None => MediaType::Movie,
            Some(_) => MediaType::Show,
        };
        let engine = &shelf.app.engine;
        let found_for = wanted.1.map_or(FoundFor::Film, FoundFor::Episode);
        engine.note_undone_upgrade(&(kind, wanted.0), found_for, "hnew");
        shelf.day().await;
        assert!(shelf.added().is_empty(), "{wanted:?}");
        assert!(shelf.searched(&path).await.is_some(), "{wanted:?}");
    }
}

/// An admin presses "Keep this file anyway" while the pass checks a release to replace the
/// file with: the release is dropped, nothing is noted, and the file stays.
#[tokio::test]
async fn a_file_kept_while_the_pass_ran_is_not_replaced() {
    let offers = |wanted| vec![offer(wanted, "hnew", "1080p.WEB-DL", english())];
    for (shelf, path, wanted) in held_in_russian(offers).await {
        shelf.prober.meanwhile(
            &shelf.app.store,
            Meanwhile::AFileIsKept("hold", path.clone()),
        );
        let slot = match wanted.1 {
            None => movie_slot(SET_FILM),
            Some(episode) => slot_of(episode),
        };
        for day in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hnew"], "{wanted:?}, day {day}");
            assert_eq!(shelf.holds().await, ["hold"], "{wanted:?}, day {day}");
            assert_eq!(shelf.serves(slot.clone()).await, "hold", "{wanted:?}");
            assert_eq!(shelf.searched(&path).await, None, "{wanted:?}");
        }
    }
}

#[tokio::test]
async fn a_wrong_file_being_played_is_left_for_the_next_pass() {
    let offers = |wanted| vec![offer(wanted, "hnew", "1080p.WEB-DL", english())];
    for (shelf, path, wanted) in held_in_russian(offers).await {
        shelf.app.read_activity.touch("hold").await;
        shelf.pass().await;
        assert!(shelf.added().is_empty(), "{wanted:?}");
        assert_eq!(shelf.holds().await, ["hold"], "{wanted:?}");
        assert_eq!(shelf.searched(&path).await, None, "{wanted:?}");
        // Once the window since the read is over.
        shelf
            .change_config(|config| config.upgrade.idle_secs = 0)
            .await;
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew"], "{wanted:?}");
    }
}

/// The second film came along in a set DMM fetched for the first: it is replaced only once
/// someone lists it.
#[tokio::test]
async fn a_title_nobody_lists_that_only_came_along_is_not_replaced() {
    let films = vec![the_film(SET_FILM), the_film(OTHER_FILM)];
    let files = set_files(q1080_remux(), q1080_remux());
    let set = crate::torrents::fixtures::fetched(&films[0], films.clone(), files);
    let new_offer = || offer((OTHER_FILM, None), "hnew", "1080p.WEB-DL", english());
    let copies = vec![("hold", set, vec![english(), russian()])];
    for listed in [false, true] {
        let shelf = Shelf::with_slots(copies.clone(), vec![new_offer()]).await;
        if listed {
            list_movie(&shelf.app.store, OTHER_FILM).await;
        }
        shelf.pass().await;
        let expected: &[&str] = if listed { &["hnew"] } else { &[] };
        assert_eq!(shelf.added(), expected, "{listed}");
        assert_eq!(shelf.asked().contains(&(OTHER_FILM, None)), listed);
    }
}

/// A file with the wrong sound does not hold back the replacement of the copy beside it: an
/// English 720p release takes the place of an English copy at 2160p, on "Never", whether an admin
/// picked that or not, and of a Russian 1080p one.
#[tokio::test]
async fn a_wrong_sound_copy_holds_back_no_replacement_of_the_one_beside_it() {
    let copy = |path: &str, quality: QualitySummary| {
        let file = film_file_of(path, SET_FILM, quality);
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    for picked in [true, false] {
        let copies = vec![
            ("hbig", copy("big.mkv", q2160_remux()), vec![english()]),
            ("hold", copy(OLD_FILM, q1080_remux()), vec![russian()]),
        ];
        let new = offer(FILM_WANTED, "hnew", "720p.WEB-DL", english());
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        if picked {
            older_pick(&shelf.app.store, movie_slot(SET_FILM), "hbig", &[]).await;
        }
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew"], "picked: {picked}");
        assert_eq!(shelf.holds().await, ["hnew"], "picked: {picked}");
    }
}

// ── packs with the wrong sound, and packs read whole ────────────────

/// A file found with the wrong sound is read again while the pass checks a release to replace
/// it with, and has the wanted sound now: the release is dropped and the file stays.
#[tokio::test]
async fn a_file_read_again_in_the_wanted_sound_while_the_pass_ran_is_not_replaced() {
    let offers = |wanted| vec![offer(wanted, "hnew", "1080p.WEB-DL", english())];
    for (shelf, path, wanted) in held_in_russian(offers).await {
        let tracks = english().tracks;
        let again = Meanwhile::AFileIsReadAgain("hold", path.clone(), tracks);
        shelf.prober.meanwhile(&shelf.app.store, again);
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew"], "{wanted:?}");
        assert_eq!(shelf.holds().await, ["hold"], "{wanted:?}");
        assert_eq!(shelf.searched(&path).await, None, "{wanted:?}");
    }
}

/// Rule 31: a torrent added directly with a file DMM could not place stays when its film is
/// replaced, and the next pass stages nothing for it. So does one whose other film nothing else
/// holds, and that film keeps its slot.
#[tokio::test]
async fn a_mirrored_torrent_with_an_unplaced_file_loses_the_slot_and_stays() {
    let old = film_file_of(OLD_FILM, SET_FILM, q1080_remux());
    let unplaced = crate::torrents::fixtures::unplaced("Home.Video.mkv", 8_000_000_000);
    let other = film_file_of("N.2021.mkv", OTHER_FILM, q1080_remux());
    let episode = episode_file_of(&Shelf::old_path(E1), &[E1], q1080_remux());
    for (beside, titles) in [
        (unplaced, vec![the_film(SET_FILM)]),
        (other, vec![the_film(SET_FILM), the_film(OTHER_FILM)]),
        (episode, vec![the_film(SET_FILM), the_show()]),
    ] {
        let case = beside.path.clone();
        let slots = crate::languages::slots_of(&beside.placement);
        let record = crate::torrents::fixtures::added_directly(titles, vec![old.clone(), beside]);
        let new = offer(FILM_WANTED, "hnew", "720p.WEB-DL", english());
        let copies = vec![("hold", record, vec![russian(), english()])];
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hnew"], "{case}, day {day}");
            assert_eq!(shelf.holds().await, ["hnew", "hold"], "{case}, day {day}");
            assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hnew", "{case}");
            for slot in &slots {
                assert_eq!(shelf.serves(slot.clone()).await, "hold", "{case}");
            }
        }
    }
}

/// An unchecked mark is lifted when the file's stored tracks pass: the copy is then as good as
/// a release like it, and no longer replaced by one.
#[tokio::test]
async fn a_file_that_was_read_and_passed_is_not_replaced_as_unchecked() {
    let new = || offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
    let passed = unverified(q1080_web());
    let shelf = Shelf::film(passed, english(), vec![new()]).await;
    shelf.pass().await;
    assert!(shelf.added().is_empty());
    let better = unverified(q1080_bluray());
    let shelf = Shelf::film(better, reading(&["eng"], &[]), vec![new()]).await;
    shelf.pass().await;
    assert!(shelf.added().is_empty(), "fewer points");
}

/// Rule 31: a second file of the film, beside the film's copy, is no file DMM could not place,
/// so a torrent added directly that holds the film twice is replaced and removed.
#[tokio::test]
async fn one_that_holds_the_film_twice_is_replaced_and_removed() {
    let store = mem_store().await;
    let torrent = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M")],
        vec![
            film_file_of("M.2020.mkv", SET_FILM, q1080_web()),
            crate::torrents::fixtures::beside(
                "M.2020.Extended.Cut.mkv",
                6_000_000_000,
                MediaKind::Movie,
                SET_FILM,
            ),
        ],
    );
    let (app, _, deleted) = pass_over(&store, vec![("htwice", torrent)]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew");
    assert!(store.get_torrent("htwice".into()).await.is_none());
    assert!(deleted.lock().unwrap().contains(&"t-htwice".to_string()));
}

/// Rule 39: a film in a set is judged on its own file's quality, never on another film's. The
/// set's first title is the other film. With the film's own file a 720p WEB one and the other
/// film's a 1080p REMUX one, the REMUX candidate is staged for the film. With the film's own
/// file at 2160p, which is allowed, and the other film's a 1080p WEB one, the film keeps its
/// copy, which has more points than the candidate, and nothing is deleted.
#[tokio::test]
async fn the_baseline_of_a_film_in_a_set_is_its_own_files_quality() {
    for (own, other, upgraded) in [
        (q720_web(), q1080_remux(), true),
        (q2160_remux(), q1080_web(), false),
    ] {
        let store = mem_store().await;
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(OTHER_FILM, "N"), held_film(SET_FILM, "M")],
            set_files(own, other),
        );
        let (app, _, deleted) = pass_over(&store, vec![("hset", set)]).await;
        allow_2160p(&app);

        run_upgrade_once(&app).await;

        if upgraded {
            assert_eq!(set_film_slot(&store).await, "hnew");
        } else {
            assert_eq!(
                set_film_slot(&store).await,
                "hset",
                "the 2160p copy stays served"
            );
            assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
        }
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "upgraded: {upgraded}"
        );
    }
}

/// Ruling 24 inside a set: the second film of a set added directly has no quality recorded on
/// its file, whose name shows 2160p. The quality backfill at the start of the tick reads it from
/// the file's name, so the film counts by its points while 2160p is allowed: it keeps its slot
/// and nothing is staged or deleted.
#[tokio::test]
async fn a_set_s_second_film_with_no_quality_is_judged_on_what_the_backfill_reads() {
    let store = mem_store().await;
    let path = "Set/M.2020.2160p.UHD.BluRay.REMUX.mkv";
    let set = crate::torrents::fixtures::added_directly(
        vec![held_film(OTHER_FILM, "N"), held_film(SET_FILM, "M")],
        vec![
            film_file_of("Set/N.2021.mkv", OTHER_FILM, q1080_remux()),
            crate::torrents::fixtures::film_file(path, 8_000_000_000, SET_FILM),
        ],
    );
    cache_files(
        &store,
        "hset",
        vec![feature_file(0, "Set/N.2021.mkv"), feature_file(1, path)],
    )
    .await;
    let (app, scraper, deleted) = pass_over(&store, vec![("hset", set)]).await;
    allow_2160p(&app);

    run_upgrade_once(&app).await;

    assert!(scraper.asked().contains(&"tt0027205".to_string()));
    assert_eq!(
        set_film_slot(&store).await,
        "hset",
        "the 2160p copy stays served"
    );
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    assert!(
        store.get_torrent("hnew".into()).await.is_none(),
        "nothing staged"
    );
    let record = store.get_torrent("hset".into()).await.unwrap();
    let quality = record
        .film_copy(SET_FILM)
        .and_then(|file| file.quality.clone())
        .expect("the backfill read the film's quality from its file name");
    assert_eq!(quality.resolution, 2160);
}

/// Rule 27: a film that is in the library only because it came along in a set DMM fetched for
/// another film, and that nobody lists, is not visited: nothing is searched for it and its
/// cursor stays as it was. Once a list holds it, it is upgraded like any other film.
#[tokio::test]
async fn a_film_that_only_came_along_is_not_upgraded_while_nobody_lists_it() {
    for listed in [false, true] {
        let store = mem_store().await;
        let other = held_film(OTHER_FILM, "N");
        let set = crate::torrents::fixtures::fetched(
            &other,
            vec![other.clone(), held_film(SET_FILM, "M")],
            set_files(q720_web(), q1080_remux()),
        );
        let (app, scraper, _) = pass_over(&store, vec![("hset", set)]).await;
        list_movie(&store, OTHER_FILM).await;
        if listed {
            list_movie(&store, SET_FILM).await;
        }

        run_upgrade_once(&app).await;

        if listed {
            assert!(scraper.asked().contains(&"tt0027205".to_string()));
            assert_eq!(set_film_slot(&store).await, "hnew");
        } else {
            assert_eq!(
                scraper.asked(),
                vec!["tt0027206".to_string()],
                "only the film the set was fetched for is searched"
            );
            assert_eq!(
                store.get_upgrade_checked(&MediaType::Movie, SET_FILM).await,
                0
            );
            assert_eq!(set_film_slot(&store).await, "hset");
        }
    }
}

/// The TMDB languages a visit fetches for a film in a set go to that film's own title in the
/// set's record. The set's first title, another film, keeps its own.
#[tokio::test]
async fn the_languages_of_a_film_in_a_set_go_to_its_own_title() {
    let store = mem_store().await;
    let other = crate::torrents::HeldTitle {
        spoken_languages: Some(vec!["en".into()]),
        ..held_film(OTHER_FILM, "N")
    };
    let film = crate::torrents::HeldTitle {
        spoken_languages: None,
        ..held_film(SET_FILM, "M")
    };
    let set = crate::torrents::fixtures::added_directly(
        vec![other, film],
        set_files(q1080_remux(), q1080_remux()),
    );
    let (app, _, _) = pass_over(&store, vec![("hset", set)]).await;
    let calls = Arc::new(AtomicUsize::new(0));

    run_upgrade_once_with(
        &app,
        canned_details(calls.clone(), || Ok(fi_film_details())),
        |_| async { panic!("no aired lookup for a film") },
    )
    .await;

    let rec = store.get_torrent("hset".into()).await.unwrap();
    let languages = |tmdb_id: u64| {
        rec.titles
            .iter()
            .find(|t| t.tmdb_id == tmdb_id)
            .unwrap()
            .spoken_languages
            .clone()
    };
    assert_eq!(
        languages(SET_FILM),
        Some(fi_film_details().spoken_languages)
    );
    assert_eq!(languages(OTHER_FILM), Some(vec!["en".to_string()]));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one fetch, for the film");
}

/// The set `hset`, fetched for [`SET_FILM`], whose other film [`OTHER_FILM`] is on a list and
/// has one more copy: `hother`, a torrent added directly that no swap replaces, holding a
/// 1080p REMUX file as good as the set's, whose cached file list is `other_files`. Returns
/// what [`pass_over`] returns.
async fn set_beside_another_copy_of_its_kept_film(
    store: &Store,
    other_files: Vec<TorrentFile>,
) -> (
    AppState,
    Arc<MockScraper>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let film = held_film(SET_FILM, "M");
    let other = held_film(OTHER_FILM, "N");
    let set = crate::torrents::fixtures::fetched(
        &film,
        vec![film.clone(), other.clone()],
        set_files(q1080_web(), q1080_remux()),
    );
    let single = crate::torrents::fixtures::added_directly(
        vec![other],
        vec![film_file_of(
            "N.2021.1080p.BluRay.REMUX.mkv",
            OTHER_FILM,
            q1080_remux(),
        )],
    );
    list_movie(store, OTHER_FILM).await;
    cache_files(store, "hother", other_files).await;
    pass_over(store, vec![("hset", set), ("hother", single)]).await
}

/// Rule 40 with rule 29's "serves" read as dedup reads it (ruling 26): a set stays after its
/// film's swap while the only other copy of a kept film it holds is in a torrent the instant
/// repair hides, which nothing can play.
#[tokio::test]
async fn a_replaced_set_stays_while_the_other_copy_of_its_kept_film_is_hidden_by_a_repair() {
    let store = mem_store().await;
    let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
        &store,
        vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
    )
    .await;
    app.repair_manager
        .set_state_for_test("t-hother", crate::repair::RepairState::Broken)
        .await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(
        store.get_torrent("hset".into()).await.is_some(),
        "the set stays"
    );
    assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
}

/// The same for a lapsed entry: the other copy's torrent is listed, but its cached file list
/// shows no video file.
#[tokio::test]
async fn a_replaced_set_stays_while_the_other_copy_of_its_kept_film_lists_no_video() {
    let store = mem_store().await;
    let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(&store, vec![]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(
        store.get_torrent("hset".into()).await.is_some(),
        "the set stays"
    );
    assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
}

/// Ruling 10 with rule 40, as dedup reads it: the library serves no copy of a release whose
/// corrections row does not decode, so a set stays after its film's swap while the only other
/// copy of a kept film it holds is in such a release. With the row readable the set goes.
#[tokio::test]
async fn a_replaced_set_stays_while_the_other_copy_of_its_kept_film_has_an_unreadable_row() {
    for unreadable in [true, false] {
        let store = mem_store().await;
        if unreadable {
            store.put_raw_row("corrections", "hother", b"not a correction");
        }
        let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
            &store,
            vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
        )
        .await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "{unreadable}");
        assert_eq!(
            store.get_torrent("hset".into()).await.is_some(),
            unreadable,
            "the set stays only while the other copy's row does not decode"
        );
        assert_eq!(
            deleted.lock().unwrap().contains(&"t-hset".to_string()),
            !unreadable
        );
    }
}

/// Ruling 9 (ruling 26): a copy the pass prunes after a swap gets a removal mark that the scan's
/// reader finds, so a listing that still shows the torrent for a moment does not have the
/// account mirror record it again. One whose delete fails keeps its record and gets no mark.
#[tokio::test]
async fn a_copy_the_pass_prunes_gets_a_removal_mark_and_one_it_cannot_delete_none() {
    for fail_delete in [false, true] {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_delete,
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "{fail_delete}");
        let marked = crate::tasks::removed_since(&store, now_secs()).await;
        assert_eq!(marked.contains("hold"), !fail_delete, "{fail_delete}");
        assert_eq!(
            store.get_torrent("hold".into()).await.is_some(),
            fail_delete,
            "{fail_delete}"
        );
    }
}

/// Ruling 9 (ruling 26): a candidate the pass discards, here a set found after the add, gets a
/// removal mark once its delete succeeded, and its staging intent closes after that. One whose
/// delete fails gets no mark, and its intent stays open for the staging sweep.
#[tokio::test]
async fn a_candidate_the_pass_discards_gets_a_removal_mark_and_one_it_cannot_delete_none() {
    for fail_delete in [false, true] {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let set = TorrentInfo {
            files: vec![
                feature_file(0, "Set/M.2020.mkv"),
                feature_file(1, "Set/N.2021.mkv"),
            ],
            ..remux_info()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_delete,
            ..staging_mock(vec![hold_torrent()], set)
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        assert!(app.engine.is_known_set("hnew"), "{fail_delete}");
        let marked = crate::tasks::removed_since(&store, now_secs()).await;
        assert_eq!(marked.contains("hnew"), !fail_delete, "{fail_delete}");
        let open: Vec<String> = store
            .all_staging_intents()
            .await
            .into_iter()
            .map(|(hash, _)| hash)
            .collect();
        assert_eq!(
            open.contains(&"hnew".to_string()),
            fail_delete,
            "{fail_delete}"
        );
        assert!(
            store.get_torrent("hold".into()).await.is_some(),
            "{fail_delete}"
        );
    }
}

/// Ruling 9 (ruling 26): a staged copy the pass rolls back, here because the provider listing
/// fails at the swap, gets a removal mark once its delete succeeded.
#[tokio::test]
async fn a_candidate_the_pass_rolls_back_gets_a_removal_mark() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        // The pass's listing and the check before the add answer; the swap's listing fails.
        fail_get_torrents_after: Some(2),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    run_upgrade_once(&app).await;

    assert!(store.get_torrent("hnew".into()).await.is_none());
    assert!(crate::tasks::removed_since(&store, now_secs())
        .await
        .contains("hnew"));
    assert_eq!(set_film_slot(&store).await, "hold");
}

/// Hold the film at 720p as `hash`, a torrent added directly whose files are unread, beside
/// `hweb`, the 1080p WEB release a swap has just put in the film's slot. Returns whether that
/// swap prunes `hash`. The judgement is asked directly, since no pass replaces a file that is
/// still to be read (rule 19 of the points design).
async fn a_swap_prunes_the_unread(store: &Store, hash: &str) -> bool {
    let copy = TitleCopy {
        request: movie_req(),
        origin: Origin::AddedDirectly,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(q720_web()),
    };
    store.put_owned(hash.into(), copy).await.unwrap();
    place_the_web_copy(store).await;
    let entry = SelectionEntry {
        hash: "hweb".into(),
        file_path: "M.2020.1080p.WEB-DL.mkv".into(),
    };
    let slot = movie_slot(SET_FILM);
    store.put_selection(slot, entry).await.unwrap();
    let (scraper, provider) = (MockScraper::default(), MockProvider::default());
    let app = app_with(Arc::new(scraper), Arc::new(provider), store.clone());
    let asked = Asked::AtTheSwap {
        staged: "hweb",
        adopted: &[],
    };
    let pruned = pruned_of(&app, &FILM, &[hash], &[hash, "hweb"], asked).await;
    !pruned.is_empty()
}

/// `hweb`, the 1080p WEB release a swap has fetched for the film, as the next scan places it.
async fn place_the_web_copy(store: &Store) {
    let film = held_film(SET_FILM, "M");
    let file = film_file_of("M.2020.1080p.WEB-DL.mkv", SET_FILM, q1080_web());
    let record = crate::torrents::fixtures::fetched(&film, vec![film.clone()], vec![file]);
    store.put_placed("hweb".into(), record).await.unwrap();
}

/// Ruling 26's carve-out (rule 50): a torrent added directly that the step carried as one film's
/// record with its files unread, while its cached file list shows two feature-length videos,
/// stays after its film's swap, and only the slot moves. Once the scan has read its files and
/// nothing kept needs it, the film's next swap prunes it.
#[tokio::test]
async fn a_hand_added_set_with_unread_files_stays_after_its_films_swap_and_goes_once_read() {
    let store = mem_store().await;
    cache_files(
        &store,
        "hset",
        vec![
            feature_file(0, "Set/M.2020.mkv"),
            feature_file(1, "Set/N.2021.mkv"),
        ],
    )
    .await;
    let set_torrent = Torrent {
        id: "t-hset".into(),
        hash: "hset".into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let pruned = a_swap_prunes_the_unread(&store, "hset").await;
    assert!(!pruned, "the set stays while its files are unread");

    // The scan reads its files: the film, and another film that left its last list long ago.
    store
        .put_placed(
            "hset".into(),
            crate::torrents::fixtures::added_directly(
                vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
                set_files(q720_web(), q1080_remux()),
            ),
        )
        .await
        .unwrap();
    store
        .set_leaving_if_unlisted(vec![(MediaType::Movie, OTHER_FILM)], 1)
        .await
        .unwrap();
    let staged = Torrent {
        id: "t-hweb".into(),
        hash: "hweb".into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        remux_staging_provider(vec![set_torrent, staged], deleted.clone()),
        store.clone(),
    );

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew");
    assert!(
        store.get_torrent("hset".into()).await.is_none(),
        "read, and needed by nothing kept: pruned"
    );
    assert!(deleted.lock().unwrap().contains(&"t-hset".to_string()));
}

/// What [`MidPassScraper`] changes in the store on its first search, while the pass runs.
enum MidPass {
    /// Put the film on user a's list.
    List(u64),
    /// Leave a row in the lists that does not decode, so they cannot be read.
    BreakLists,
}

/// A scraper that answers with the REMUX candidate ([`remux_candidate`]) and, on its first
/// search, makes one change to `store` ([`MidPass`]): a change that lands after the pass built
/// its queue and before its first swap.
struct MidPassScraper {
    inner: MockScraper,
    store: Store,
    change: MidPass,
    done: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Scraper for MidPassScraper {
    async fn find(
        &self,
        imdb_id: &str,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
        if !self.done.swap(true, Ordering::SeqCst) {
            match self.change {
                MidPass::List(tmdb_id) => list_movie(&self.store, tmdb_id).await,
                MidPass::BreakLists => self
                    .store
                    .put_undecodable_list_row(crate::store::ListTable::Entries),
            }
        }
        self.inner.find(imdb_id, kind, season, episode).await
    }
}

/// [`pass_over_with`] the set `hset`, fetched for [`SET_FILM`], whose other film only came
/// along and is on no list, with a [`MidPassScraper`] that makes `change`. Returns the app and
/// the torrent ids the provider deletes.
async fn set_pass_with_a_change_midway(
    store: &Store,
    change: MidPass,
) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
    let film = held_film(SET_FILM, "M");
    let set = crate::torrents::fixtures::fetched(
        &film,
        vec![film.clone(), held_film(OTHER_FILM, "N")],
        set_files(q1080_web(), q1080_remux()),
    );
    let scraper = Arc::new(MidPassScraper {
        inner: MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        },
        store: store.clone(),
        change,
        done: std::sync::atomic::AtomicBool::new(false),
    });
    pass_over_with(store, vec![("hset", set)], scraper).await
}

/// Rule 40 when the lists cannot be read at the swap: nothing is pruned, and the slot still
/// moves. The set's other film only came along, so with the lists read the set would go.
#[tokio::test]
async fn a_failed_read_at_the_swap_prunes_nothing_and_the_slot_still_moves() {
    let store = mem_store().await;
    let (app, deleted) = set_pass_with_a_change_midway(&store, MidPass::BreakLists).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(store.get_torrent("hset".into()).await.is_some());
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
}

/// Rule 40 reads the lists afresh at the swap: a film put on a list while the pass runs keeps
/// the set that holds its only copy, though it only came along when the pass built its queue.
#[tokio::test]
async fn a_film_listed_while_the_pass_runs_keeps_its_set() {
    let store = mem_store().await;
    let (app, deleted) = set_pass_with_a_change_midway(&store, MidPass::List(OTHER_FILM)).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(store.get_torrent("hset".into()).await.is_some());
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
}

/// Rule 40 with two replaced sets that each hold the film and a copy of another kept film that
/// no other torrent holds: each is judged with both left out, so both stay, though each serves
/// the other film as well as the other set does.
#[tokio::test]
async fn two_replaced_sets_holding_another_kept_film_both_stay() {
    let store = mem_store().await;
    let film = held_film(SET_FILM, "M");
    let set = || {
        crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), held_film(OTHER_FILM, "N")],
            set_files(q1080_web(), q1080_remux()),
        )
    };
    for hash in ["hset", "hset2"] {
        cache_files(
            &store,
            hash,
            vec![
                feature_file(0, "Set/M.2020.mkv"),
                feature_file(1, "Set/N.2021.mkv"),
            ],
        )
        .await;
    }
    list_movie(&store, OTHER_FILM).await;
    let (app, _, deleted) = pass_over(&store, vec![("hset", set()), ("hset2", set())]).await;

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(store.get_torrent("hset".into()).await.is_some());
    assert!(store.get_torrent("hset2".into()).await.is_some());
    assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
}

/// Ruling 27: an upgrade's prune and dedup never judge at the same time. A stand-in for dedup
/// holds the lock: the better copy is staged and recorded, and the swap waits. The stand-in
/// removes `hother`, the other copy of the listed film the set holds, and lets go. The swap then
/// moves the slot, reads the records afresh, finds that the set holds that film's only copy,
/// and keeps it.
#[tokio::test]
async fn a_swaps_prune_waits_for_dedup_and_keeps_a_set_whose_other_copy_dedup_removed() {
    let store = mem_store().await;
    let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
        &store,
        vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
    )
    .await;
    let dedup = app.redundant_removal.clone().lock_owned().await;
    let pass = tokio::spawn({
        let app = app.clone();
        async move { run_upgrade_once(&app).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while store.get_torrent("hnew".into()).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the better copy is staged and recorded");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        store.get_torrent("hset".into()).await.is_some(),
        "the prune waits for the lock"
    );

    store
        .mark_removed_and_forget("hother".into(), now_secs())
        .await
        .unwrap();
    drop(dedup);
    pass.await.unwrap();

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(
        store.get_torrent("hset".into()).await.is_some(),
        "the set now holds the listed film's only copy"
    );
    assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
}

/// Ruling 26's carve-out when the cached file list cannot be read: a torrent added directly,
/// carried with its files unread, whose cached file list's row does not decode, stays after its
/// film's swap, since nothing tells what else it holds; only the slot moves.
#[tokio::test]
async fn a_hand_added_torrent_with_unread_files_stays_when_its_cached_file_list_cannot_be_read() {
    let store = mem_store().await;
    store.put_raw_row("torrent_infos", "t-hset", b"not a file list");
    let pruned = a_swap_prunes_the_unread(&store, "hset").await;
    assert!(!pruned, "nothing is deleted");
}

/// A torrent added directly whose files are read, but which lists a second film its record does
/// not know, stays after its film's swap as one with unread files does. Once the scan has placed
/// that file, on a film nobody keeps, a swap prunes the torrent.
#[tokio::test]
async fn a_hand_added_torrent_that_lists_an_unknown_film_stays_until_the_scan_placed_it() {
    let store = mem_store().await;
    let listed = ["Set/M.2020.mkv", "Set/N.2021.mkv"];
    let files = (0..).zip(listed).map(|(id, path)| feature_file(id, path));
    cache_files(&store, "hset", files.collect()).await;
    place_the_web_copy(&store).await;
    let entry = SelectionEntry {
        hash: "hweb".into(),
        file_path: "M.2020.1080p.WEB-DL.mkv".into(),
    };
    let slot = movie_slot(SET_FILM);
    store.put_selection(slot, entry).await.unwrap();
    let (scraper, provider) = (MockScraper::default(), MockProvider::default());
    let app = app_with(Arc::new(scraper), Arc::new(provider), store.clone());
    let asked = || Asked::AtTheSwap {
        staged: "hweb",
        adopted: &[],
    };
    let [m, n] = [(SET_FILM, "M"), (OTHER_FILM, "N")].map(|(id, name)| held_film(id, name));
    let both = set_files(q720_web(), q1080_remux());
    let known = both[..1].to_vec();
    let there = ["hset", "hweb"];
    for (titles, files, goes) in [(vec![m.clone()], known, false), (vec![m, n], both, true)] {
        let record = crate::torrents::fixtures::added_directly(titles, files);
        store.put_placed("hset".into(), record).await.unwrap();
        let left = vec![(MediaType::Movie, OTHER_FILM)];
        store.set_leaving_if_unlisted(left, 1).await.unwrap();
        let pruned = pruned_of(&app, &FILM, &["hset"], &there, asked()).await;
        assert_eq!(!pruned.is_empty(), goes);
    }
}

/// Ruling 26's carve-out with no cached file list at all: a torrent added directly whose files
/// are unread, and of which the cache holds no list, stays after its film's swap, since nothing
/// says what it holds; only the slot moves. Once the scan has read its files and nothing kept
/// needs it, the film's next swap prunes it.
#[tokio::test]
async fn a_hand_added_torrent_with_unread_files_and_no_cached_list_stays_and_goes_once_read() {
    let store = mem_store().await;
    let hand = Torrent {
        id: "t-hhand".into(),
        hash: "hhand".into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let pruned = a_swap_prunes_the_unread(&store, "hhand").await;
    assert!(
        !pruned,
        "nothing says what it holds while its files are unread"
    );

    // The scan reads its files: the film alone.
    store
        .put_placed(
            "hhand".into(),
            crate::torrents::fixtures::added_directly(
                vec![held_film(SET_FILM, "M")],
                vec![film_file_of("M.2020.mkv", SET_FILM, q720_web())],
            ),
        )
        .await
        .unwrap();
    let staged = Torrent {
        id: "t-hweb".into(),
        hash: "hweb".into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        remux_staging_provider(vec![hand, staged], deleted.clone()),
        store.clone(),
    );

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew");
    assert!(
        store.get_torrent("hhand".into()).await.is_none(),
        "read, and needed by nothing kept: pruned"
    );
    assert!(deleted.lock().unwrap().contains(&"t-hhand".to_string()));
}

#[tokio::test]
async fn no_meaningful_upgrade_is_a_noop() {
    let store = mem_store().await;
    // Owned: cached WEB 1080p movie, Verified, with a selection.
    put_movie_copy(&store, 27205, "tt1", "hold").await;

    // Scraper returns only a same-tier same-resolution WEB 1080p candidate — not an upgrade.
    let scraper = Arc::new(MockScraper {
        candidates: vec![web_1080_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["hold"]),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    run_upgrade_once(&app).await;

    assert!(
        deleted.lock().unwrap().is_empty(),
        "nothing pruned on no-upgrade"
    );
    assert!(
        store.get_owned("hweb".into()).await.is_none(),
        "no new owned record for same-tier candidate"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "selection unchanged"
    );
}

#[tokio::test]
async fn above_ceiling_cached_release_is_not_staged() {
    let store = mem_store().await;
    // Owned: cached WEB 1080p movie, Verified, with a selection.
    put_movie_copy(&store, 27205, "tt1", "hold").await;

    // Scraper returns a cached 2160p REMUX — above the P1080 ceiling in AcquisitionConfig::default().
    let cand_4k = RawCandidate {
        name: "Torrentio\n2160p".into(),
        description: "M.2020.2160p.BluRay.REMUX.x265\nRD+".into(),
        info_hash: "h4k".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.2160p.REMUX.mkv".into()),
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand_4k],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["hold"]),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    run_upgrade_once(&app).await;

    // release::rank_key gives none for 2160p when ceiling is P1080 → candidate is filtered out.
    assert!(
        deleted.lock().unwrap().is_empty(),
        "nothing staged/pruned when candidate is above ceiling"
    );
    assert!(
        store.get_owned("h4k".into()).await.is_none(),
        "no new owned record for above-ceiling candidate"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "selection unchanged"
    );
}

// ── a film's only copy above the ceiling ──────────────────────────────────

#[tokio::test]
async fn a_2160p_movie_stays_while_2160p_is_allowed() {
    // Own a cached 2160p movie; a cached 1080p candidate is scrape-available. 2160p has more
    // points (rule 26 of the points design): no swap, no prune — the 2160p copy stays owned and
    // its selection unchanged.
    let h = harness_with_owned_movie_2160_and_1080_candidate().await;
    allow_2160p(&h.app);
    let r = try_upgrade_movie(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.owned_hashes,
        &h.rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(matches!(r, Ok(()) | Err(UpgradeSkip::NoChange(_))));
    assert!(
        h.app
            .store
            .get_owned(h.owned_2160_hash.clone())
            .await
            .is_some(),
        "the 2160p copy is not pruned"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(movie_slot(h.tmdb))
            .await
            .unwrap()
            .hash,
        h.owned_2160_hash
    );
}

#[tokio::test]
async fn a_movie_above_the_ceiling_is_replaced_when_2160p_is_ruled_out() {
    let h = harness_with_owned_movie_2160_and_1080_candidate().await;
    rule_out_2160p(&h.app);
    let r = try_upgrade_movie(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.owned_hashes,
        &h.rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(r.is_ok());
    assert!(
        h.app
            .store
            .get_owned(h.owned_2160_hash.clone())
            .await
            .is_none(),
        "the over-ceiling copy is pruned"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(movie_slot(h.tmdb))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash
    );
}

/// A movie owned as an over-ceiling 2160p REMUX, which "Never" rules out, and a 1080p copy with an
/// untagged source (unknown), the ceiling at 1080p. The scraper offers only `cand`.
async fn floor_fixture(
    cand: RawCandidate,
    file: &str,
) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>, TitleCopy) {
    let store = mem_store().await;
    let rec = |q: QualitySummary| TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(q),
    };
    let a2160 = rec(QualitySummary {
        cached: true,
        source_tier: 8_000,
        resolution: 2160,
        unverified: false,
        ..Default::default()
    });
    store.put_read("a2160".into(), a2160.clone()).await.unwrap();
    let b1080 = rec(QualitySummary {
        cached: true,
        source_tier: 0,
        resolution: 1080,
        unverified: false,
        ..Default::default()
    });
    store.put_read("b1080".into(), b1080).await.unwrap();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listed = |id: &str, hash: &str| Torrent {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![listed("t2160", "a2160"), listed("t1080", "b1080")],
        add_magnet: Some(AddMagnetResponse {
            id: "tnew".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tnew".into(),
            hash: cand.info_hash.clone(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: file.into(),
                bytes: 10_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/new".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/new".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        }),
        provider,
        store,
    );
    rule_out_2160p(&app);
    (app, deleted, a2160)
}

#[tokio::test]
async fn replacing_a_ruled_out_copy_never_costs_an_owned_within_ceiling_copy() {
    // Only a 720p release is cached: adopting it would replace the over-ceiling copy but also
    // prune the 1080p copy that already met the ceiling. Nothing happens instead.
    let cand = RawCandidate {
        name: "Torrentio\n720p".into(),
        description: "M.2020.720p.WEB-DL.x265\nRD+".into(),
        info_hash: "h720".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.720p.WEB-DL.mkv".into()),
    };
    let (app, deleted, rep) = floor_fixture(cand, "M.2020.720p.WEB-DL.mkv").await;
    let owned = vec!["a2160".to_string(), "b1080".to_string()];
    let r = try_upgrade_movie(&UpgradePass::new(&app), 27205, &owned, &rep, Duration::ZERO).await;
    assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
    assert!(deleted.lock().unwrap().is_empty(), "{:?}", deleted.lock());
    assert!(app.store.get_owned("h720".into()).await.is_none());
    for h in owned {
        assert!(app.store.get_owned(h).await.is_some());
    }
}

#[tokio::test]
async fn a_known_release_replaces_a_ruled_out_copy_and_an_unknown_one_of_its_points() {
    // A known 1080p release replaces the over-ceiling copy and the unknown 1080p one.
    let cand = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "M.2020.1080p.BluRay.x265\nRD+".into(),
        info_hash: "hbr1080".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.1080p.BluRay.mkv".into()),
    };
    let (app, deleted, rep) = floor_fixture(cand, "M.2020.1080p.BluRay.mkv").await;
    let owned = vec!["a2160".to_string(), "b1080".to_string()];
    try_upgrade_movie(&UpgradePass::new(&app), 27205, &owned, &rep, Duration::ZERO)
        .await
        .unwrap();
    let mut d = deleted.lock().unwrap().clone();
    d.sort();
    assert_eq!(d, vec!["t1080".to_string(), "t2160".to_string()]);
    assert!(app.store.get_owned("hbr1080".into()).await.is_some());
    assert_eq!(
        app.store
            .get_selection(movie_slot(27205))
            .await
            .unwrap()
            .hash,
        "hbr1080"
    );
}

#[tokio::test]
async fn a_film_s_pick_on_never_is_never_replaced_by_a_wrong_language_release() {
    // Any release within the ceiling replaces such a pick, whatever its points, so a
    // Russian-tagged (name + 🇷🇺) 1080p replacement for an English-original 2160p copy must be
    // dropped outright. Untagged audio tracks would let it pass the probe. The same release
    // tagged English is adopted (control).
    let rus = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "M.2020.1080p.BluRay.REMUX.x265.Rus\n🇷🇺\nRD+".into(),
        info_hash: "hrus".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.1080p.REMUX.Rus.mkv".into()),
    };
    let h = harness_with_owned_movie_2160_and(rus, "M.2020.1080p.REMUX.Rus.mkv").await;
    pick_what_is_served(&h.app.store).await;
    let r = try_upgrade_movie(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.owned_hashes,
        &h.rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
    assert!(h.app.store.get_owned("hrus".into()).await.is_none());
    assert_eq!(
        h.app
            .store
            .get_selection(movie_slot(h.tmdb))
            .await
            .unwrap()
            .hash,
        h.owned_2160_hash,
        "the English copy keeps its slot"
    );

    let eng = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "M.2020.1080p.BluRay.REMUX.x265.ENG\n🇬🇧\nRD+".into(),
        info_hash: "heng".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.1080p.REMUX.ENG.mkv".into()),
    };
    let h = harness_with_owned_movie_2160_and(eng, "M.2020.1080p.REMUX.ENG.mkv").await;
    pick_what_is_served(&h.app.store).await;
    let r = try_upgrade_movie(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.owned_hashes,
        &h.rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(r.is_ok(), "control: {r:?}");
    assert_eq!(
        h.app
            .store
            .get_selection(movie_slot(h.tmdb))
            .await
            .unwrap()
            .hash,
        "heng"
    );
}

// ── in-tick candidate fall-through tests (movie path) ─────────────────────

/// Rule 33: an upgrade never stages a release of several films. A candidate whose search result
/// shows a set, or that an earlier file list showed to be one, is never added. One whose file
/// list after the add holds several films is deleted again and remembered as a set. None of
/// them is blacklisted, and the next candidate, a single film, is adopted in the same pass.
#[tokio::test]
async fn an_upgrade_never_stages_a_set_and_does_not_blacklist_it() {
    const TMDB: u64 = 550;
    let store = mem_store().await;
    let owned_hash = "own720".to_string();
    store
        .put_read(
            owned_hash.clone(),
            TitleCopy {
                request: movie_req_for(TMDB, "tt0137523"),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(q720_web()),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(TMDB),
            SelectionEntry {
                hash: owned_hash.clone(),
                file_path: "old.720p.mkv".into(),
            },
        )
        .await
        .unwrap();

    // Four cached in-ceiling improvements over 720p, best first: two REMUX releases, a BluRay
    // one and a WEB one. The first names a file of another title than its torrent's.
    let shown = RawCandidate {
        name: "[RD+] Torrentio\n1080p".into(),
        description: "Film.Collection.1999-2009.1080p.BluRay.REMUX\nFight.Club.1999.1080p.BluRay.REMUX.mkv\n\u{1f464} 9 \u{1f4be} 30.00 GB \u{2699}\u{fe0f} X".into(),
        info_hash: "hshown".into(),
        file_idx: Some(3),
        file_name: Some("Fight.Club.1999.1080p.BluRay.REMUX.mkv".into()),
    };
    let known = RawCandidate {
        name: "Fight.Club.1999.1080p.BluRay.REMUX".into(),
        description: "REMUX\nRD+".into(),
        info_hash: "hknown".into(),
        file_idx: None,
        file_name: None,
    };
    let found = RawCandidate {
        name: "Fight.Club.1999.1080p.BluRay".into(),
        description: "BluRay\nRD+".into(),
        info_hash: "hfound".into(),
        file_idx: None,
        file_name: None,
    };
    let good = RawCandidate {
        name: "Fight.Club.1999.1080p.WEB".into(),
        description: "WEB\nRD+".into(),
        info_hash: "hgood".into(),
        file_idx: None,
        file_name: None,
    };
    assert!(release::search_result_shows_a_set(&shown));
    let scraper = Arc::new(MockScraper {
        candidates: vec![shown, known, found, good],
        ..Default::default()
    });

    let mut by_id = std::collections::HashMap::new();
    // "hfound" → two feature-sized videos: a set, found only after the add.
    by_id.insert(
        "hfound".to_string(),
        TorrentInfo {
            id: "hfound".into(),
            hash: "hfound".into(),
            status: "downloaded".into(),
            files: vec![
                TorrentFile {
                    id: 0,
                    path: "Fight.Club.1080p.mkv".into(),
                    bytes: 8_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 1,
                    path: "Other.Movie.1080p.mkv".into(),
                    bytes: 8_000_000_000,
                    selected: 1,
                },
            ],
            links: vec!["https://cdn/p0".into(), "https://cdn/p1".into()],
            ..Default::default()
        },
    );
    // "hgood" → single feature video ⇒ adopted.
    by_id.insert(
        "hgood".to_string(),
        TorrentInfo {
            id: "hgood".into(),
            hash: "hgood".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Fight.Club.1999.1080p.WEB.mkv".into(),
                bytes: 6_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/g0".into()],
            ..Default::default()
        },
    );

    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "own720".into(),
            hash: owned_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        torrent_info_by_id: by_id,
        resolved_url: Some("https://cdn/g0".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    // An earlier file list showed this one to hold several films.
    app.engine.note_set("hknown");
    // app_with wires a passing prober (`VerifyResult::Pass`), so staging the good candidate
    // verifies.

    run_upgrade_once(&app).await;

    assert_eq!(
        *added.lock().unwrap(),
        vec!["hfound".to_string(), "hgood".to_string()],
        "a set the search result or an earlier file list showed is never added"
    );
    assert!(
        deleted.lock().unwrap().contains(&"hfound".to_string()),
        "the set found after the add is deleted again"
    );
    assert!(app.engine.is_known_set("hfound"), "and remembered as a set");
    for hash in ["hshown", "hknown", "hfound"] {
        assert!(
            !app.store
                .is_blacklisted(MediaKind::Movie, TMDB, hash.into())
                .await,
            "{hash} is not blacklisted"
        );
    }
    assert_eq!(
        app.store
            .get_selection(movie_slot(TMDB))
            .await
            .unwrap()
            .hash,
        "hgood",
        "selection repointed to the single-film candidate"
    );
    assert!(
        app.store.get_owned("own720".into()).await.is_none(),
        "old 720p copy pruned"
    );
}

/// Owns a 720p movie and wires a two-candidate scrape (top-scored `hpack` = 1080p REMUX, second
/// `hgood` = 1080p WEB) with per-candidate `torrent_info_by_id`. Callers pass the resolved files
/// for each and whether the top's info errors (transient).
async fn movie_two_candidate_app(
    top_files: Vec<TorrentFile>,
    second_files: Vec<TorrentFile>,
    fail_top_info: bool,
) -> (AppState, String) {
    const TMDB: u64 = 550;
    let store = mem_store().await;
    let owned_hash = "own720".to_string();
    store
        .put_read(
            owned_hash.clone(),
            TitleCopy {
                request: movie_req_for(TMDB, "tt0137523"),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(q720_web()),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(TMDB),
            SelectionEntry {
                hash: owned_hash.clone(),
                file_path: "old.720p.mkv".into(),
            },
        )
        .await
        .unwrap();

    let pack = RawCandidate {
        name: "Fight.Club.1999.1080p.BluRay.REMUX".into(),
        description: "REMUX\nRD+".into(),
        info_hash: "hpack".into(),
        file_idx: None,
        file_name: None,
    };
    let good = RawCandidate {
        name: "Fight.Club.1999.1080p.WEB".into(),
        description: "WEB\nRD+".into(),
        info_hash: "hgood".into(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![pack, good],
        ..Default::default()
    });

    let mut by_id = std::collections::HashMap::new();
    by_id.insert(
        "hpack".to_string(),
        TorrentInfo {
            id: "hpack".into(),
            hash: "hpack".into(),
            status: "downloaded".into(),
            files: top_files,
            links: vec!["https://cdn/p".into()],
            ..Default::default()
        },
    );
    by_id.insert(
        "hgood".to_string(),
        TorrentInfo {
            id: "hgood".into(),
            hash: "hgood".into(),
            status: "downloaded".into(),
            files: second_files,
            links: vec!["https://cdn/g".into()],
            ..Default::default()
        },
    );
    let mut fail_info_ids = std::collections::HashSet::new();
    if fail_top_info {
        fail_info_ids.insert("hpack".to_string());
    }

    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "own720".into(),
            hash: owned_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        torrent_info_by_id: by_id,
        fail_info_ids,
        resolved_url: Some("https://cdn/g".into()),
        deleted: Arc::new(std::sync::Mutex::new(Vec::new())),
        ..Default::default()
    });
    (app_with(scraper, provider, store), owned_hash)
}

fn feature(name: &str) -> TorrentFile {
    TorrentFile {
        id: 0,
        path: name.into(),
        bytes: 8_000_000_000,
        selected: 1,
    }
}

#[tokio::test]
async fn movie_upgrade_exhausts_bad_candidates_and_keeps_current() {
    // BOTH candidates resolve to sets (several feature-sized videos) → both deleted again,
    // NoChange, nothing swapped.
    let (app, owned) = movie_two_candidate_app(
        vec![feature("A.1080p.mkv"), feature("B.1080p.mkv")],
        vec![feature("C.1080p.mkv"), feature("D.1080p.mkv")],
        false,
    )
    .await;
    let rec = app.store.get_owned(owned.clone()).await.unwrap();
    let r = try_upgrade_movie(
        &UpgradePass::new(&app),
        550,
        std::slice::from_ref(&owned),
        &rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        matches!(r, Err(UpgradeSkip::NoChange(_))),
        "all bad → NoChange: {r:?}"
    );
    assert_eq!(
        app.store.get_selection(movie_slot(550)).await.unwrap().hash,
        owned,
        "selection unchanged"
    );
    assert!(
        app.store.get_owned(owned.clone()).await.is_some(),
        "old copy kept"
    );
}

#[tokio::test]
async fn movie_upgrade_transient_on_top_candidate_stops_without_trying_rest() {
    // Top candidate's get_torrent_info errors (transient) → stage_and_verify returns Deferred →
    // the loop STOPS (returns Deferred) and never stages the good second candidate.
    let (app, owned) = movie_two_candidate_app(
        vec![feature("Fight.Club.1080p.mkv")], // (unused: hpack info errors before file inspection)
        vec![feature("Fight.Club.1999.1080p.WEB.mkv")],
        true, // hpack info errors
    )
    .await;
    let rec = app.store.get_owned(owned.clone()).await.unwrap();
    let r = try_upgrade_movie(
        &UpgradePass::new(&app),
        550,
        std::slice::from_ref(&owned),
        &rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        matches!(r, Err(UpgradeSkip::Deferred(_))),
        "transient on top → Deferred: {r:?}"
    );
    assert_eq!(
        app.store.get_selection(movie_slot(550)).await.unwrap().hash,
        owned,
        "nothing adopted — the good candidate was never staged"
    );
}

#[tokio::test]
async fn a_2160p_movie_stays_beside_several_releases_of_fewer_points() {
    // Own a 2160p movie, with 2160p allowed. Of two 1080p candidates neither has more points, so
    // rank_changes keeps none, and nothing is staged or changed.
    const TMDB: u64 = 603;
    let store = mem_store().await;
    let owned = "own2160".to_string();
    store
        .put_read(
            owned.clone(),
            TitleCopy {
                request: movie_req_for(TMDB, "tt0133093"),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(q2160_remux()),
            },
        )
        .await
        .unwrap();
    store
        .put_selection(
            movie_slot(TMDB),
            SelectionEntry {
                hash: owned.clone(),
                file_path: "old.2160p.mkv".into(),
            },
        )
        .await
        .unwrap();
    let c1 = RawCandidate {
        name: "The.Matrix.1999.1080p.REMUX".into(),
        description: "REMUX\nRD+".into(),
        info_hash: "hc1".into(),
        file_idx: None,
        file_name: None,
    };
    let c2 = RawCandidate {
        name: "The.Matrix.1999.1080p.WEB".into(),
        description: "WEB\nRD+".into(),
        info_hash: "hc2".into(),
        file_idx: None,
        file_name: None,
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "own2160".into(),
            hash: owned.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        deleted: deleted.clone(),
        ..Default::default() // no torrent_info_by_id → staging never reached
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![c1, c2],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    allow_2160p(&app);
    let rec = app.store.get_owned(owned.clone()).await.unwrap();
    let r = try_upgrade_movie(
        &UpgradePass::new(&app),
        TMDB,
        std::slice::from_ref(&owned),
        &rec,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        matches!(r, Err(UpgradeSkip::NoChange(_))),
        "no release has more points: {r:?}"
    );
    assert_eq!(
        app.store
            .get_selection(movie_slot(TMDB))
            .await
            .unwrap()
            .hash,
        owned,
        "unchanged"
    );
    assert!(deleted.lock().unwrap().is_empty(), "nothing staged");
}

/// An owned movie copy whose quality is UNKNOWN — no recorded quality (a mirror copy whose file
/// name was never seen), or an untagged axis — is the lowest quality: a known cached candidate
/// that passes the probe replaces it, and the next visit changes nothing (convergence).
#[tokio::test]
async fn movie_with_unknown_quality_is_upgraded_and_converges() {
    for current in [
        None,
        Some(QualitySummary {
            cached: true,
            source_tier: 0, // untagged source
            resolution: 1080,
            unverified: false,
            ..Default::default()
        }),
    ] {
        let store = mem_store().await;
        store
            .put_read(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly, // pre-existing mirror copy
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: current.clone(),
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
        cache_one_feature(&store, "told", "hold").await;
        let (mut app, added, deleted) =
            unknown_movie_app(&store, vec![remux_candidate(), web_1080_candidate()]);

        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew",
            "{current:?}: swapped to the known REMUX"
        );
        let adopted = store.get_owned("hnew".into()).await.expect("adopted");
        let q = adopted.quality.expect("a known quality is recorded");
        assert!(!points::is_unknown_quality(&q));
        assert!(
            store.get_owned("hold".into()).await.is_none(),
            "unknown copy pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"told".to_string()));
        assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);

        // Second visit: the adopted copy is known; the WEB release is no improvement on it and the
        // REMUX is owned → nothing is staged, nothing changes. The account now lists the adopted
        // copy (and not the pruned one).
        app.provider = Arc::new(MockProvider {
            torrents: listing_of(&["hnew"]),
            added: added.clone(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        run_upgrade_once(&app).await;
        assert_eq!(
            *added.lock().unwrap(),
            vec!["hnew".to_string()],
            "{current:?}: converged — nothing staged on the second visit"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
        assert!(store.get_owned("hnew".into()).await.is_some());
    }
}

/// The hard constraint: a copy whose FILE NAME shows 2160p is never treated as unknown-lowest,
/// even when its record carries no quality (account-mirror records above the ceiling used to be
/// stored `quality: None`). The upgrade tick re-derives the quality from the persisted
/// identification first. The copy is kept while its file is unread (rule 19 of the points
/// design), though 2160p is on "Never", and one an admin picked too.
#[tokio::test]
async fn over_ceiling_movie_without_quality_stays_until_its_file_is_read() {
    for picked in [false, true] {
        let store = mem_store().await;
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
        store
            .put_matches(vec![(
                "told".into(),
                TorrentInfo {
                    id: "told".into(),
                    hash: "HOLD".into(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: "M (2020)/M.2020.2160p.UHD.BluRay.REMUX.mkv".into(),
                        bytes: 60_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                },
                movie_meta(),
            )])
            .await
            .unwrap();
        let (app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        if picked {
            let entry = SelectionEntry {
                hash: "hold".into(),
                file_path: "M (2020)/M.2020.2160p.UHD.BluRay.REMUX.mkv".into(),
            };
            let slot = movie_slot(27205);
            store.put_selection(slot.clone(), entry).await.unwrap();
            older_pick(&store, slot, "hold", &[]).await;
        }

        run_upgrade_once(&app).await;

        assert!(added.lock().unwrap().is_empty(), "nothing staged");
        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        let q = store
            .get_owned("hold".into())
            .await
            .expect("the over-ceiling copy is kept")
            .quality
            .expect("its quality was re-derived from the file name");
        assert_eq!(q.resolution, 2160);
        assert!(!points::is_unknown_quality(&q));
    }
}

/// The same hard constraint for a copy whose files are read and whose file has no quality: the
/// tick reads the file's own quality first.
#[tokio::test]
async fn a_read_over_ceiling_movie_without_quality_counts_by_its_points() {
    let path = "M (2020)/M.2020.2160p.UHD.BluRay.REMUX.mkv";
    for never in [false, true] {
        let store = mem_store().await;
        let hold = TitleCopy {
            request: movie_req(),
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        store
            .put_placed("hold".into(), with_film_file_read(&hold, path))
            .await
            .unwrap();
        store
            .put_matches(vec![(
                "told".into(),
                TorrentInfo {
                    id: "told".into(),
                    hash: "HOLD".into(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: path.into(),
                        bytes: 60_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                },
                movie_meta(),
            )])
            .await
            .unwrap();
        let (app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        if !never {
            allow_2160p(&app);
        }

        run_upgrade_once(&app).await;

        if never {
            assert!(
                store.get_owned("hnew".into()).await.is_some(),
                "ruled out: replaced by the within-ceiling REMUX"
            );
            assert!(store.get_owned("hold".into()).await.is_none());
        } else {
            assert!(added.lock().unwrap().is_empty(), "nothing staged");
            assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
            let q = store
                .get_owned("hold".into())
                .await
                .expect("the over-ceiling copy is kept")
                .quality
                .expect("its quality was read from the file name");
            assert_eq!(q.resolution, 2160);
            assert!(!points::is_unknown_quality(&q));
        }
    }
}

#[tokio::test]
async fn movie_upgrade_record_write_failure_drops_the_staged_copy() {
    // Same rule on the movie path: the staged REMUX is deleted when its record can't be written,
    // and the title is deferred with its current copy untouched.
    let (store, switch) = fail_after_arm_store();
    let hold = TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(q1080_web()),
    };
    store.put_read("hold".into(), hold.clone()).await.unwrap();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    // The staging intent (opened, then given the torrent id) and the probe's reading commit; the
    // record write fails.
    let per_commit = syncs_per_commit(&store, &switch).await;
    switch.arm_after(3, per_commit);
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert_eq!(*deleted.lock().unwrap(), vec!["tnew".to_string()]);
    switch.disarm();
    let store = switch.reopen();
    assert!(store.get_owned("hold".into()).await.is_some());
}

/// The movie path title-checks the staged file by its whole path and the torrent name, as
/// `observe` does, so a film whose file name names no title is identified by its folder.
#[tokio::test]
async fn movie_staging_title_checks_the_whole_path_and_the_torrent_name() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let mut info = staged_movie_info("hnew", "M.2020.1080p.REMUX/x9f3a.mkv");
    info.filename = "M.2020.1080p.REMUX".into();
    let provider: Arc<dyn DebridProvider> = Arc::new(staging_mock(vec![hold_torrent()], info));
    let validator = Arc::new(RecordingValidator::default());
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        validator.clone(),
    );
    run_upgrade_once(&app).await;
    assert_eq!(
        *validator.seen.lock().unwrap(),
        vec![(
            "M.2020.1080p.REMUX/x9f3a.mkv".to_string(),
            "M.2020.1080p.REMUX".to_string()
        )]
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
}

#[tokio::test]
async fn movie_upgrade_never_adopts_a_release_acquisition_ranks_below_the_owned_copy() {
    // An English-original movie held as a 1080p WEB-DL tagged ENG. A cached 1080p BluRay tagged
    // Russian (name + 🇷🇺) improves on it by its points, but under the title's resolved audio
    // acquisition ranks it with the releases in another language. Its untagged audio tracks
    // would pass the probe, so it must never be staged. The same release tagged English is
    // adopted (control).
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let owned_q = QualitySummary::of(&release::parse(&RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "M.2020.1080p.WEB-DL.x264.ENG\n👤 50 💾 4 GB\n🇬🇧\nRD+".into(),
        info_hash: "hold".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.1080p.WEB-DL.x264.ENG.mkv".into()),
    }));
    let cand = |tag: &str, flag: &str| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("M.2020.1080p.BluRay.x264.{tag}\n👤 50 💾 8 GB\n{flag}\nRD+"),
        info_hash: "hnew".into(),
        file_idx: Some(0),
        file_name: Some(format!("M.2020.1080p.BluRay.x264.{tag}.mkv")),
    };
    let rus = cand("Rus", "🇷🇺");
    assert_eq!(
        points::improvement(&owned_q, &QualitySummary::of(&release::parse(&rus)), &prefs),
        points::Improvement::Upgrade,
        "fixture: an upgrade by the points alone"
    );
    let resolved = prefs.with_resolved_audio(movie_req().original_language.as_deref(), &[]);
    assert!(
        release::wrong_audio_language(&release::parse(&rus), &resolved),
        "fixture: the Russian release is one in another language"
    );

    let (app, store, deleted, added) = movie_swap_fixture_with(
        owned_q.clone(),
        rus,
        "M.2020.1080p.BluRay.x264.Rus.mkv",
        passing_prober(),
        false,
    )
    .await;
    run_upgrade_once(&app).await;
    assert_eq!(
        added.lock().unwrap().clone(),
        Vec::<String>::new(),
        "the wrong-language release is never staged"
    );
    assert!(deleted.lock().unwrap().is_empty(), "nothing pruned");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );

    let (app, store, _, _) = movie_swap_fixture_with(
        owned_q,
        cand("ENG", "🇬🇧"),
        "M.2020.1080p.BluRay.x264.ENG.mkv",
        passing_prober(),
        false,
    )
    .await;
    run_upgrade_once(&app).await;
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew",
        "control: the English-tagged BluRay is adopted"
    );
}

#[tokio::test]
async fn movie_upgrade_never_stages_a_candidate_already_in_the_account() {
    let owned = q1080_web();
    let (app, store, deleted, added) = movie_swap_fixture_with(
        owned,
        remux_candidate(),
        "M.2020.1080p.REMUX.mkv",
        unverifiable_prober(),
        true,
    )
    .await;
    run_upgrade_once(&app).await;
    assert_eq!(
        added.lock().unwrap().clone(),
        Vec::<String>::new(),
        "never staged"
    );
    let d = deleted.lock().unwrap().clone();
    assert!(
        !d.contains(&"tnew".to_string()),
        "the existing torrent is never deleted: {d:?}"
    );
    assert!(!d.contains(&"told".to_string()), "current copy kept: {d:?}");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hnew".into()).await.is_none());
}

/// A provider whose first `good` listings are the wrapped mock's and every later one is empty
/// (an empty-but-OK listing, as TorBox can answer one as a glitch).
#[derive(Debug)]
struct EmptyingListingProvider {
    inner: MockProvider,
    good: usize,
}
#[async_trait]
impl DebridProvider for EmptyingListingProvider {
    fn name(&self) -> &'static str {
        "emptying-listing"
    }
    async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
        let call = self.inner.get_torrents_calls.load(Ordering::SeqCst);
        let listing = self.inner.get_torrents().await?;
        Ok(if call < self.good { listing } else { vec![] })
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

/// The pass-level form of the test above: the pass's own listing is trusted, but the listing
/// taken before the staging add comes back empty while the candidate's torrent is in the account
/// (unowned) and its add would return that existing id. The candidate is never added, the
/// user's torrent never deleted, and the title's cursor is left unstamped.
#[tokio::test]
async fn a_suspect_listing_before_staging_never_deletes_a_present_torrent() {
    let store = mem_store().await;
    let hold = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let present = Torrent {
        id: "tnew".into(),
        hash: "hnew".into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    store
        .put_matches(vec![(
            "t-hold".into(),
            TorrentInfo {
                id: "t-hold".into(),
                hash: "hold".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            movie_meta(),
        )])
        .await
        .unwrap();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(EmptyingListingProvider {
        inner: MockProvider {
            added: added.clone(),
            deleted: deleted.clone(),
            ..staging_mock(vec![hold, present], remux_info())
        },
        good: 1,
    });
    let app = app_with_prober(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        unverifiable_prober(),
    );
    run_upgrade_once(&app).await;
    assert!(added.lock().unwrap().is_empty(), "never staged");
    assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
    assert!(store.all_staging_intents().await.is_empty());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "the cursor is unstamped"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
}

#[tokio::test(start_paused = true)]
async fn a_movie_swap_survives_a_404_on_the_staged_lookup() {
    let store = mem_store().await;
    let old = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![old], deleted.clone());
    let mut app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    app.provider = NotListedYet::wrap(app.provider.clone(), 2);

    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    assert!(!deleted.lock().unwrap().contains(&"tnew".to_string()));
}

/// A correction of [`remux_candidate`]'s file from `was` to `to`.
fn remux_corrected(
    was: crate::torrents::Placement,
    to: crate::torrents::Placement,
) -> crate::corrections::Correction {
    crate::corrections::fixtures::correction("M.2020.1080p.REMUX.mkv", 30_000_000_000, was, to)
}

// ── corrections ───────────────────────────────────────────────────────────────────────────

/// Rule 20: a better release a file of which was corrected away from the film is not staged
/// for it.
#[tokio::test]
async fn a_better_release_corrected_away_from_the_film_is_not_staged_for_it() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store
        .put_corrections(
            "hnew".into(),
            vec![remux_corrected(
                crate::torrents::Placement::Film { tmdb_id: 27205 },
                crate::torrents::Placement::Film { tmdb_id: 4242 },
            )],
        )
        .await
        .unwrap();
    let (res, added) = film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
    assert!(matches!(res, Err(UpgradeSkip::NoChange(_))), "{res:?}");
    assert!(added.is_empty(), "never staged: {added:?}");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
}

/// Decision 7: when the corrections table cannot be read, the film's upgrade is put off to a
/// later tick and nothing is staged.
#[tokio::test]
async fn a_correction_read_that_fails_defers_the_film_s_upgrade() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store.make_corrections_table_unreadable();
    let (res, added) = film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert!(added.is_empty(), "never staged: {added:?}");
}

/// Ruling 9: a better release whose corrections row does not decode is not staged for the
/// film, as a release corrected away from it is not, and the next better release is staged
/// and adopted.
#[tokio::test]
async fn a_release_whose_corrections_row_does_not_decode_is_not_staged() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store.put_raw_row("corrections", "hbad", b"not a correction");
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![
                RawCandidate {
                    info_hash: "hbad".into(),
                    ..remux_candidate()
                },
                remux_candidate(),
            ],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        Arc::new(FixedValidator(TitleCheck::Match)),
    );
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(0),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
}

/// Rule 16 and decision 8: a staged release whose corrections place its file on the film
/// passes the title check without reading the file's name, and is adopted, not blacklisted.
#[tokio::test]
async fn a_staged_release_corrected_to_the_film_passes_the_title_check() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store
        .put_corrections(
            "hnew".into(),
            vec![remux_corrected(
                crate::torrents::Placement::Film { tmdb_id: 4242 },
                crate::torrents::Placement::Film { tmdb_id: 27205 },
            )],
        )
        .await
        .unwrap();
    let (res, added) =
        film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Mismatch).await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(added, vec!["hnew".to_string()]);
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
}

/// Ruling 8 and decision 8: a staged release of two feature-length films, the smaller of which
/// a correction places on the film, is not set aside as a set by its files' names, as the
/// fetch does not set it aside. The file checked is the corrected one and not the largest, so
/// it passes a title check that refuses every name, and the film's slot names it.
#[tokio::test]
async fn a_staged_film_is_checked_on_the_file_its_correction_places_on_it() {
    const OTHER: &str = "Other.Film.2019.2160p.mkv";
    const REMUX: &str = "M.2020.1080p.REMUX.mkv";
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store
        .put_corrections(
            "hnew".into(),
            vec![remux_corrected(
                crate::torrents::Placement::Film { tmdb_id: 4242 },
                crate::torrents::Placement::Film { tmdb_id: 27205 },
            )],
        )
        .await
        .unwrap();
    let mut info = remux_info();
    info.files.insert(
        0,
        TorrentFile {
            id: 1,
            path: OTHER.into(),
            bytes: 40_000_000_000,
            selected: 1,
        },
    );
    info.links.insert(0, "https://cdn/other".into());
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], info)
    });
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        Arc::new(FixedValidator(TitleCheck::Mismatch)),
    );
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(0),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
    assert!(!app.engine.is_known_set("hnew"), "not noted as a set");
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await
    );
    assert_eq!(
        store
            .get_selection(movie_slot(27205))
            .await
            .map(|s| (s.hash, s.file_path)),
        Some(("hnew".to_string(), REMUX.to_string()))
    );
}

/// A staged release of two feature-length films whose corrections place each on another film
/// has no file to check for the film. It is deleted again and remembered as a set, so the next
/// pass does not add it again.
#[tokio::test]
async fn a_corrected_set_with_no_file_for_the_film_is_remembered_and_not_added_again() {
    const OTHER: &str = "Other.Film.2019.2160p.mkv";
    const ANOTHER: &str = "Another.Film.2018.1080p.mkv";
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    let film = |tmdb_id| crate::torrents::Placement::Film { tmdb_id };
    store
        .put_corrections(
            "hnew".into(),
            vec![
                crate::corrections::fixtures::correction(
                    OTHER,
                    40_000_000_000,
                    film(4240),
                    film(4241),
                ),
                crate::corrections::fixtures::correction(
                    ANOTHER,
                    30_000_000_000,
                    film(4242),
                    film(4243),
                ),
            ],
        )
        .await
        .unwrap();
    let mut info = remux_info();
    info.files = vec![
        TorrentFile {
            id: 1,
            path: OTHER.into(),
            bytes: 40_000_000_000,
            selected: 1,
        },
        TorrentFile {
            id: 2,
            path: ANOTHER.into(),
            bytes: 30_000_000_000,
            selected: 1,
        },
    ];
    info.links = vec!["https://cdn/other".into(), "https://cdn/another".into()];
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], info)
    });
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        Arc::new(FixedValidator(TitleCheck::Match)),
    );
    for pass in 0..2 {
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            &hold,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            matches!(res, Err(UpgradeSkip::NoChange(_))),
            "{pass}: {res:?}"
        );
    }
    assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
    assert!(app.engine.is_known_set("hnew"));
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
}

/// Ruling 8: a staged release of two feature-length films, with a correction on an unrelated
/// file and none on the film, is checked on the file a fetch would check, the one named for
/// the film, though it is the smaller feature. The release is adopted and not blacklisted.
#[tokio::test]
async fn a_corrected_film_release_is_checked_on_the_file_named_for_the_film() {
    /// Matches the film's own file alone.
    struct MatchesTheFilm;
    #[async_trait]
    impl crate::acquire::TitleValidator for MatchesTheFilm {
        async fn validate(
            &self,
            file_path: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            if file_path.starts_with("M.2020") {
                TitleCheck::Match
            } else {
                TitleCheck::Mismatch
            }
        }
    }
    const OTHER: &str = "Other.Film.2019.2160p.mkv";
    const REMUX: &str = "M.2020.1080p.REMUX.mkv";
    const SAMPLE: &str = "Sample.mkv";
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store
        .put_corrections(
            "hnew".into(),
            vec![crate::corrections::fixtures::correction(
                SAMPLE,
                100_000_000,
                crate::torrents::Placement::Nothing { beside: None },
                crate::torrents::Placement::Film { tmdb_id: 4242 },
            )],
        )
        .await
        .unwrap();
    let mut info = remux_info();
    info.files.insert(
        0,
        TorrentFile {
            id: 1,
            path: OTHER.into(),
            bytes: 40_000_000_000,
            selected: 1,
        },
    );
    info.files.push(TorrentFile {
        id: 2,
        path: SAMPLE.into(),
        bytes: 100_000_000,
        selected: 1,
    });
    info.links = vec![
        "https://cdn/other".into(),
        "https://cdn/new".into(),
        "https://cdn/sample".into(),
    ];
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], info)
    });
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        Arc::new(MatchesTheFilm),
    );
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(0),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await
    );
    assert_eq!(
        store
            .get_selection(movie_slot(27205))
            .await
            .map(|s| (s.hash, s.file_path)),
        Some(("hnew".to_string(), REMUX.to_string()))
    );
}

/// Rule 29: a better release turned away for the film is not staged for it.
#[tokio::test]
async fn a_better_release_turned_away_for_the_film_is_not_staged_for_it() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    turn_away(&store, "hnew", crate::turned_away::Scope::Everything).await;
    let (res, added) = film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
    assert!(matches!(res, Err(UpgradeSkip::NoChange(_))), "{res:?}");
    assert!(added.is_empty(), "never staged: {added:?}");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
}

/// Decision 11: when the turned-away releases cannot be read, the film's upgrade is put off to
/// a later tick and nothing is staged.
#[tokio::test]
async fn a_turned_away_read_that_fails_defers_the_film_s_upgrade() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store.make_json_table_unreadable("turned_away");
    let (res, added) = film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert!(added.is_empty(), "never staged: {added:?}");
}

/// Rule 24: a copy turned away does not set the bar a film's upgrade is judged by. With a
/// 2160p copy turned away and a 1080p copy, a 2160p release is staged against the 1080p.
#[tokio::test]
async fn a_turned_away_copy_does_not_set_the_bar() {
    let store = mem_store().await;
    let copy = |quality: QualitySummary| TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(quality),
    };
    store
        .put_read("h2160".into(), copy(q2160_remux()))
        .await
        .unwrap();
    let h1080 = copy(q1080_web());
    store.put_read("h1080".into(), h1080.clone()).await.unwrap();
    store
        .put_selection(
            movie_slot(27205),
            SelectionEntry {
                hash: "h1080".into(),
                file_path: "M.2020.1080p.WEB-DL.mkv".into(),
            },
        )
        .await
        .unwrap();
    turn_away(&store, "h2160", crate::turned_away::Scope::Everything).await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(
            listing_of(&["h2160", "h1080"]),
            staged_movie_info("h4k", "M.2020.2160p.WEB-DL.mkv"),
        )
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n4k".into(),
                description: "M.2020.2160p.WEB-DL.x265\nRD+".into(),
                info_hash: "h4k".into(),
                file_idx: Some(0),
                file_name: Some("M.2020.2160p.WEB-DL.mkv".into()),
            }],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let mut config = (*app.config.get()).clone();
    uhd_allowed(&mut config);
    app.config.set(config);
    let _ = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["h1080".to_string(), "h2160".to_string()],
        &h1080,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(*added.lock().unwrap(), ["h4k"], "staged against the 1080p");
}

/// Rule 18 and decision 20 at a swap's prune (rule 40): a set whose copy of its other film is
/// that film's live pick stays after its first film's swap, though another torrent serves the
/// other film as well. Without the mark, the set goes.
#[tokio::test]
async fn a_set_holding_another_film_s_pick_stays_after_a_swap() {
    for picked in [false, true] {
        let store = mem_store().await;
        store
            .put_selection(
                movie_slot(OTHER_FILM),
                SelectionEntry {
                    hash: "hset".into(),
                    file_path: "Set/N.2021.mkv".into(),
                },
            )
            .await
            .unwrap();
        if picked {
            pick(&store, movie_slot(OTHER_FILM), "hset", &[]).await;
        }
        let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
            &store,
            vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
        )
        .await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "picked: {picked}");
        assert_eq!(
            store.get_torrent("hset".into()).await.is_some(),
            picked,
            "the set stays only while it holds the pick"
        );
        assert_eq!(
            deleted.lock().unwrap().contains(&"t-hset".to_string()),
            !picked
        );
    }
}

/// Rule 25 at a swap's prune (rule 40): a copy turned away covers nothing, so a set stays
/// after its first film's swap while the only other copy of its kept film is turned away.
/// With that copy not turned away, the set goes.
#[tokio::test]
async fn a_set_stays_after_a_swap_while_the_other_copy_of_its_kept_film_is_turned_away() {
    for turned in [false, true] {
        let store = mem_store().await;
        if turned {
            turn_away(&store, "hother", crate::turned_away::Scope::Everything).await;
        }
        let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
            &store,
            vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
        )
        .await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "turned away: {turned}");
        assert_eq!(
            store.get_torrent("hset".into()).await.is_some(),
            turned,
            "the set stays only while the other copy is turned away"
        );
        assert_eq!(
            deleted.lock().unwrap().contains(&"t-hset".to_string()),
            !turned
        );
    }
}

/// Ruling 29 with rule 25: a copy turned away, in a torrent rule 40 keeps, ranks nothing that
/// dedup would weigh a new copy against, so it does not hold back the film's upgrade. The
/// film's 2160p copy sits in a set turned away and kept for its other film; a 1080p REMUX
/// better than the film's 720p copy is staged.
#[tokio::test]
async fn a_copy_turned_away_that_stays_does_not_hold_back_an_upgrade() {
    let store = mem_store().await;
    let set = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
        set_files(q2160_remux(), q1080_remux()),
    );
    let single = crate::torrents::fixtures::added_directly(
        vec![held_film(SET_FILM, "M")],
        vec![film_file_of("M.2020.720p.WEB.mkv", SET_FILM, q720_web())],
    );
    list_movie(&store, OTHER_FILM).await;
    turn_away(&store, "hset", crate::turned_away::Scope::Everything).await;
    let (app, _, _) = pass_over(&store, vec![("hset", set), ("hlow", single)]).await;
    let mut config = (*app.config.get()).clone();
    uhd_allowed(&mut config);
    app.config.set(config);

    run_upgrade_once(&app).await;

    assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
    assert!(
        store.get_torrent("hset".into()).await.is_some(),
        "the set stays for its other film"
    );
}

/// A prober that passes every file, and records a pick of the release `picked` for the film
/// 27205 when it is first asked: an admin who picks a copy the library holds while an upgrade
/// pass stages a release for the same film, after the pass read the pick requests.
struct PickingProber {
    store: Store,
    picked: &'static str,
}
#[async_trait]
impl crate::acquire::Prober for PickingProber {
    async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
        pick_request(&self.store, self.picked, crate::picking::PickState::Waiting).await;
        Ok(vec![Track {
            kind: TrackKind::Audio,
            language: Some("eng".into()),
            assumed: false,
            ..Default::default()
        }]
        .into())
    }
}

/// Carried item 6 of the releases plan: a pick request opened while the pass runs is missing
/// from the pass's cached read, so the swap's prune reads the open picks again under
/// `redundant_removal`, and leaves alone a copy a pick still open names: the pick job swaps it
/// in.
#[tokio::test]
async fn a_swap_prunes_no_copy_a_pick_opened_during_the_pass_names() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with_prober(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        Arc::new(PickingProber {
            store: store.clone(),
            picked: "hold",
        }),
    );

    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew",
        "the swap moved the slot"
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "the picked copy stays for the pick job"
    );
    assert!(
        !deleted.lock().unwrap().contains(&"told".to_string()),
        "{:?}",
        deleted.lock().unwrap()
    );
}
