use super::*;
use crate::config::Config;
use crate::config::MaxResolution::P2160;
use crate::languages::fixtures::{keep, reading};
use crate::languages::Reading;
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{Torrent, TorrentFile, TorrentInfo};
use crate::release::{QualitySummary, RawCandidate};
use crate::scraper::{MockScraper, Scraper};
use crate::store::{SelectionEntry, Store};
use crate::torrents::Origin;
use crate::upgrade::test_support::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A scraper that always errors — exercises the transient "scrape failed" → `Deferred` path
/// (the title must NOT advance the round-robin cursor on a transient failure).
struct FailScraper;
#[async_trait]
impl Scraper for FailScraper {
    async fn find(
        &self,
        _i: &str,
        _k: MediaKind,
        _s: Option<u32>,
        _e: Option<u32>,
    ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
        Err(crate::error::AppError::Config("scrape boom".into()))
    }
}

/// Start-up grace: an upgrade tick run right after the process starts (a fresh tracker, nothing
/// read yet) finds the library NOT idle for the first idle window, so nothing is staged, swapped
/// or pruned and the round-robin cursor is left unstamped. (The scheduler therefore holds the
/// first pass back until the grace is over — `scheduler::upgrade_first_run_delay`.)
#[tokio::test]
async fn upgrade_tick_defers_during_the_startup_grace() {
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
                quality: None,
            },
        )
        .await
        .unwrap();
    let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
    app.read_activity = Arc::new(crate::read_activity::ReadActivity::new());
    run_upgrade_once(&app).await;
    assert!(
        added.lock().unwrap().is_empty(),
        "nothing staged during the grace"
    );
    assert!(
        deleted.lock().unwrap().is_empty(),
        "nothing pruned during the grace"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "deferred → cursor unstamped"
    );
}

/// Two owned films the REMUX candidate would upgrade: 27205 (`hold`, checked at 1 000) and 500
/// (`h500`, checked at 2 000), both in the listing. Returns the store, the app with a budget of
/// `budget`, the scraper and the torrent ids the provider deletes.
async fn two_upgradable_films(
    budget: Option<u32>,
) -> (
    Store,
    AppState,
    Arc<MockScraper>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    let store = mem_store().await;
    let a = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let b = put_movie_copy(&store, 500, "tt500", "h500").await;
    store
        .set_upgrade_checked(&MediaType::Movie, 27205, 1_000)
        .await
        .unwrap();
    store
        .set_upgrade_checked(&MediaType::Movie, 500, 2_000)
        .await
        .unwrap();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![a, b], deleted.clone());
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper.clone(), provider, store.clone());
    let mut config = (*app.config.get()).clone();
    config.upgrade.budget_per_tick = budget;
    app.config.set(config);
    (store, app, scraper, deleted)
}

// ── a title that is leaving is not upgraded ──────────────────────────

/// The pass visits no title that is leaving: no search, no staging, its copy, selection and
/// cursor untouched. It takes no budget either: with a budget of one, the listed film is
/// upgraded although the leaving one was checked longer ago.
#[tokio::test]
async fn a_leaving_title_is_not_visited_and_takes_no_budget() {
    let (store, app, scraper, deleted) = two_upgradable_films(Some(1)).await;
    store
        .set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
        .await
        .unwrap();
    list_movie(&store, 500).await;

    run_upgrade_once(&app).await;

    assert_eq!(scraper.asked(), vec!["tt500".to_string()]);
    // The listed film is upgraded as before.
    assert_eq!(
        store.get_selection(movie_slot(500)).await.unwrap().hash,
        "hnew"
    );
    assert!(store.get_owned("h500".into()).await.is_none());
    assert_eq!(*deleted.lock().unwrap(), vec!["t-h500".to_string()]);
    // The leaving one is left as it was.
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        1_000
    );
}

/// C-M3 of the final review: a title whose release a move to another account still asks the
/// new account for is not visited, as the reconcile run and the episode monitor do not fetch
/// it: no search, no staging, its copy, selection and cursor untouched, and it takes no budget.
/// The other film is upgraded as before.
#[tokio::test]
async fn a_title_whose_release_waits_in_a_move_is_not_visited() {
    let (store, app, scraper, deleted) = two_upgradable_films(Some(1)).await;
    list_movie(&store, 27205).await;
    list_movie(&store, 500).await;
    let waiting = crate::account_move::MoveItem {
        hash: "hmoving".into(),
        request: store.get_owned("hold".into()).await.unwrap().request,
        ..Default::default()
    };
    crate::account_move::save_state(
        &store,
        &crate::account_move::MoveState {
            waiting: vec![waiting],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    run_upgrade_once(&app).await;

    assert_eq!(scraper.asked(), vec!["tt500".to_string()]);
    assert_eq!(
        store.get_selection(movie_slot(500)).await.unwrap().hash,
        "hnew"
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["t-h500".to_string()]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        1_000
    );
}

/// Rule 56 of the torrent-holds-files design: how a copy arrived plays no part in the pass. A
/// film whose only copy was added directly is searched and upgraded like any other, and the
/// copy the swap replaces is deleted.
#[tokio::test]
async fn the_pass_visits_a_title_whose_copy_was_added_directly() {
    let store = mem_store().await;
    let old = put_movie_copy(&store, 27205, "tt1", "hold").await;
    let mut rec = store.get_owned("hold".into()).await.unwrap();
    rec.origin = Origin::AddedDirectly;
    store.put_read("hold".into(), rec).await.unwrap();
    cache_one_feature(&store, "t-hold", "hold").await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![old], deleted.clone());
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper.clone(), provider, store.clone());

    run_upgrade_once(&app).await;

    assert_eq!(scraper.asked(), vec!["tt1".to_string()]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["t-hold".to_string()]);
    assert!(store.get_owned("hold".into()).await.is_none());
    assert!(store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0);
}

/// A scraper that answers as `inner`, its first search signalling `entered` as it starts and
/// then waiting for `release`.
struct HeldScraper {
    inner: MockScraper,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    searched: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Scraper for HeldScraper {
    async fn find(
        &self,
        imdb_id: &str,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<crate::release::RawCandidate>, crate::error::AppError> {
        if !self
            .searched
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.find(imdb_id, kind, season, episode).await
    }
}

/// Decision 2 of the account move: the upgrade pass holds the run gate, and once a switch to
/// another account waits for it, the pass ends at its next title, so the switch waits only for
/// the title in hand. The other title is not searched, and its copy and cursor are as they were.
#[tokio::test]
async fn an_upgrade_pass_stops_at_its_next_title_when_a_move_is_waiting() {
    let (store, app, _, _) = two_upgradable_films(None).await;
    list_movie(&store, 27205).await;
    list_movie(&store, 500).await;
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let scraper = Arc::new(HeldScraper {
        inner: MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        },
        entered: entered.clone(),
        release: release.clone(),
        searched: std::sync::atomic::AtomicBool::new(false),
    });
    app.connections.scraper.set(Some(scraper.clone()));
    let pass = {
        let app = app.clone();
        tokio::spawn(async move { run_upgrade_once(&app).await })
    };
    entered.notified().await;
    let switching = {
        let gate = app.run_gate.clone();
        tokio::spawn(async move { gate.switch(Duration::from_secs(60)).await.is_some() })
    };
    while !app.run_gate.switch_waiting() {
        tokio::task::yield_now().await;
    }
    assert!(!switching.is_finished(), "the switch waits for the pass");
    release.notify_one();
    pass.await.unwrap();
    assert!(
        switching.await.unwrap(),
        "the switch takes the gate once the pass ends"
    );

    assert_eq!(
        scraper.inner.asked(),
        vec!["tt1".to_string()],
        "the second title is not searched"
    );
    assert!(store.get_owned("h500".into()).await.is_some());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 500).await,
        2_000
    );
}

/// A title that goes back on a list is treated as any other: the next pass upgrades it.
#[tokio::test]
async fn a_title_back_on_a_list_is_upgraded_at_the_next_pass() {
    let (store, app, scraper, deleted) = two_upgradable_films(None).await;
    // Film 500 stays leaving throughout, so only 27205 can be visited once it is back on a list.
    store
        .set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
        .await
        .unwrap();
    store
        .set_leaving_if_unlisted(vec![(MediaType::Movie, 500)], 100)
        .await
        .unwrap();
    run_upgrade_once(&app).await;
    assert_eq!(scraper.call_count(), 0);
    assert!(store.get_owned("hold".into()).await.is_some());

    list_movie(&store, 27205).await;
    assert!(store
        .all_leaving()
        .await
        .iter()
        .all(|(_, id, _)| *id != 27205));
    run_upgrade_once(&app).await;

    assert_eq!(scraper.asked(), vec!["tt1".to_string()]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["t-hold".to_string()]);
}

/// When the leaving table cannot be read, the pass stages nothing, since any title may be
/// leaving; the cursors stay as they were.
#[tokio::test]
async fn with_the_leaving_table_unreadable_the_pass_stages_nothing() {
    let (store, app, scraper, deleted) = two_upgradable_films(None).await;
    list_movie(&store, 27205).await;
    list_movie(&store, 500).await;
    store.put_undecodable_list_row(crate::store::ListTable::Leaving);

    run_upgrade_once(&app).await;

    assert_eq!(scraper.call_count(), 0);
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert!(deleted.lock().unwrap().is_empty());
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        1_000
    );
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 500).await,
        2_000
    );
}

/// Run the whole pass with canned TMDB answers, so a show's visit needs no TMDB.
async fn run_pass_offline(app: &AppState) {
    run_upgrade_once_with(
        app,
        canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
        canned_aired(&[(1, 1)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
}

/// A leaving show is not visited: no search, no staging, its episode copy, selection and
/// cursor untouched. A listed one is upgraded as before.
#[tokio::test]
async fn a_leaving_show_is_not_visited_and_a_listed_one_is_upgraded() {
    let h = show_harness_singleton_720_ep().await;
    h.app
        .store
        .set_leaving_if_unlisted(vec![(MediaType::Show, SHOW_TMDB)], 100)
        .await
        .unwrap();
    run_pass_offline(&h.app).await;
    assert!(h.added.lock().unwrap().is_empty());
    assert_eq!(show_episode_selection(&h.app.store).await, h.old_720_hash);
    assert!(h
        .app
        .store
        .get_owned(h.old_720_hash.clone())
        .await
        .is_some());
    assert_eq!(
        h.app
            .store
            .get_upgrade_checked(&MediaType::Show, SHOW_TMDB)
            .await,
        0
    );

    let h = show_harness_singleton_720_ep().await;
    list_title(&h.app.store, MediaType::Show, SHOW_TMDB).await;
    run_pass_offline(&h.app).await;
    assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
    assert_eq!(show_episode_selection(&h.app.store).await, h.cand_1080_hash);
}

/// A `numbering` row of the show whose read, `read`, is not in force.
fn read_not_in_force(read: crate::numbering::Numbering) -> crate::numbering::NumberingRow {
    crate::numbering::NumberingRow {
        imdb_id: "tt9".into(),
        fetched_at: 1,
        read: Some(read),
        in_force: None,
        problem: None,
    }
}

/// A translation of the show whose S01E01 is TMDB's S01E02.
fn first_two_swapped() -> crate::numbering::Numbering {
    crate::numbering::fixtures::of_pairs(&[((1, 1), (1, 2)), ((1, 2), (1, 1))])
}

/// While the show's new translation waits to come into force, its copies are about to be
/// placed by it, so the pass neither searches for the show nor stages anything of it by the
/// numbers still in force, and leaves its cursor as it was, as the episode monitor holds the
/// show. A row whose read is in force holds nothing back.
#[tokio::test]
async fn a_show_whose_new_numbers_are_not_in_force_is_not_visited() {
    let h = show_harness_singleton_720_ep().await;
    list_title(&h.app.store, MediaType::Show, SHOW_TMDB).await;
    let row = read_not_in_force(first_two_swapped());
    h.app.store.put_numbering(SHOW_TMDB, row).await.unwrap();
    run_pass_offline(&h.app).await;
    assert!(h.added.lock().unwrap().is_empty());
    assert_eq!(show_episode_selection(&h.app.store).await, h.old_720_hash);
    assert_eq!(
        h.app
            .store
            .get_upgrade_checked(&MediaType::Show, SHOW_TMDB)
            .await,
        0
    );

    let h = show_harness_singleton_720_ep().await;
    list_title(&h.app.store, MediaType::Show, SHOW_TMDB).await;
    let alike = crate::numbering::NumberingRow {
        read: None,
        ..read_not_in_force(first_two_swapped())
    };
    h.app.store.put_numbering(SHOW_TMDB, alike).await.unwrap();
    run_pass_offline(&h.app).await;
    assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
    assert_eq!(show_episode_selection(&h.app.store).await, h.cand_1080_hash);
}

/// A show whose new numbers the refresher read after the pass made its queue is held at its
/// visit: `try_upgrade_show` reads the rows again, defers the show and searches and stages
/// nothing, so the show is visited again at the next pass.
#[tokio::test]
async fn a_show_read_since_the_queue_was_made_is_deferred_at_its_visit() {
    let h = show_harness_singleton_720_ep().await;
    list_title(&h.app.store, MediaType::Show, SHOW_TMDB).await;
    let pass = UpgradePass::new(&h.app);
    let row = read_not_in_force(first_two_swapped());
    h.app.store.put_numbering(SHOW_TMDB, row).await.unwrap();
    let r = try_upgrade_show(
        &pass,
        SHOW_TMDB,
        &h.group_hashes,
        &[],
        Duration::from_secs(0),
        &canned_aired(&[(1, 1)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
    match r {
        Err(UpgradeSkip::Deferred(why)) => {
            assert!(why.contains("not in force"), "{why}")
        }
        other => panic!("the visit was not deferred: {other:?}"),
    }
    assert!(h.added.lock().unwrap().is_empty());
    assert_eq!(show_episode_selection(&h.app.store).await, h.old_720_hash);
}

/// A scraper that answers as `inner` does and, on its first search, brings the show's
/// translation into force, as `renumber::Refresher::place_again` would mid-visit.
struct BringsNumbersIntoForceDuringSearch {
    inner: MockScraper,
    store: Store,
    done: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Scraper for BringsNumbersIntoForceDuringSearch {
    async fn find(
        &self,
        imdb_id: &str,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
        if !self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let row = crate::numbering::fixtures::row_in_force("tt9", first_two_swapped());
            self.store.put_numbering(SHOW_TMDB, row).await.unwrap();
        }
        self.inner.find(imdb_id, kind, season, episode).await
    }
}

/// The visit reads the show's numbering once, before its first search. When the translation
/// in force changes while the visit searches, a release the search found is not read by
/// numbers other than those it was found by: nothing is staged, and the show is visited again
/// at the next pass, its cursor as it was.
#[tokio::test]
async fn a_visit_stages_nothing_found_by_numbers_that_changed_meanwhile() {
    let mut h = show_harness_singleton_720_ep().await;
    list_title(&h.app.store, MediaType::Show, SHOW_TMDB).await;
    h.app.scraper = Arc::new(BringsNumbersIntoForceDuringSearch {
        inner: MockScraper {
            candidates: vec![ep_1080_web_candidate()],
            ..Default::default()
        },
        store: h.app.store.clone(),
        done: false.into(),
    });
    run_pass_offline(&h.app).await;
    assert!(h.added.lock().unwrap().is_empty());
    assert_eq!(show_episode_selection(&h.app.store).await, h.old_720_hash);
    assert_eq!(
        h.app
            .store
            .get_upgrade_checked(&MediaType::Show, SHOW_TMDB)
            .await,
        0
    );
}

/// A film and a show sharing id [`SHOW_TMDB`], each with a copy in the listing: the film's
/// `hold` ([`put_movie_copy`], IMDB id `tt1`) and the show's S01E01 `e720` (IMDB id `tt9`).
/// The scraper offers nothing, so a visit is a search and no more.
async fn film_and_show_sharing_an_id() -> (Store, AppState, Arc<MockScraper>) {
    let store = mem_store().await;
    let film = put_movie_copy(&store, SHOW_TMDB, "tt1", "hold").await;
    store
        .put_read("e720".into(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: "e720".into(),
                file_path: "old720.mkv".into(),
            },
        )
        .await
        .unwrap();
    let scraper = Arc::new(MockScraper::default());
    let show = Torrent {
        id: "told720".into(),
        hash: "e720".into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![film, show],
        ..Default::default()
    });
    let app = app_with(scraper.clone(), provider, store.clone());
    (store, app, scraper)
}

/// A film and a show of the same id, one leaving and the other listed: only the listed one is
/// visited, and the leaving one's cursor is left as it was.
#[tokio::test]
async fn a_film_and_a_show_sharing_an_id_are_judged_apart() {
    let (store, app, scraper) = film_and_show_sharing_an_id().await;
    store
        .set_leaving_if_unlisted(vec![(MediaType::Movie, SHOW_TMDB)], 100)
        .await
        .unwrap();
    list_title(&store, MediaType::Show, SHOW_TMDB).await;
    run_pass_offline(&app).await;
    assert_eq!(scraper.asked(), vec!["tt9".to_string()], "the show only");
    assert_eq!(
        store
            .get_upgrade_checked(&MediaType::Movie, SHOW_TMDB)
            .await,
        0
    );

    let (store, app, scraper) = film_and_show_sharing_an_id().await;
    list_title(&store, MediaType::Movie, SHOW_TMDB).await;
    store
        .set_leaving_if_unlisted(vec![(MediaType::Show, SHOW_TMDB)], 100)
        .await
        .unwrap();
    run_pass_offline(&app).await;
    assert_eq!(scraper.asked(), vec!["tt1".to_string()], "the film only");
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
        0
    );
    assert_eq!(show_episode_selection(&store).await, "e720");
}

/// The upgrade tick heals an account-mirror record whose recorded quality leaves an axis
/// untagged that its file name now tags (`tasks::backfill_owned_quality`), even when no owned
/// record lacks a quality: the heal must not wait for an unrelated `quality: None` record.
#[tokio::test]
async fn upgrade_tick_heals_an_untagged_mirror_quality_when_every_record_has_one() {
    let store = mem_store().await;
    let copy = put_movie_copy(&store, 27205, "tt1", "hmir").await;
    let mut rec = store.get_owned("hmir".into()).await.unwrap();
    rec.origin = mirror();
    rec.quality = Some(QualitySummary {
        source_tier: 0,
        ..q1080_web()
    });
    store.put_owned("hmir".into(), rec).await.unwrap();
    store
        .put_matches(vec![(
            copy.id.clone(),
            TorrentInfo {
                id: copy.id.clone(),
                hash: "hmir".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "M.2020.1080p.BluRay.x264.mkv".into(),
                    bytes: 30_000_000_000,
                    selected: 1,
                }],
                ..Default::default()
            },
            movie_meta(),
        )])
        .await
        .unwrap();
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider {
            torrents: vec![copy],
            ..Default::default()
        }),
        store.clone(),
    );
    run_upgrade_once_with(
        &app,
        |_, _| async { panic!("no language backfill: every record has its languages") },
        |_| async { panic!("no aired lookup for a film") },
    )
    .await;
    let healed = store
        .get_owned("hmir".into())
        .await
        .unwrap()
        .quality
        .unwrap();
    assert_ne!(
        healed.source_tier, 0,
        "the source tier is healed: {healed:?}"
    );
    assert_eq!(healed.resolution, 1080);
}

/// The same heal for a mirror copy whose files are read: the file's own quality is healed.
#[tokio::test]
async fn upgrade_tick_heals_an_untagged_quality_of_a_read_mirror_copy() {
    let store = mem_store().await;
    let copy = put_movie_copy(&store, 27205, "tt1", "hmir").await;
    let mut rec = store.get_owned("hmir".into()).await.unwrap();
    rec.origin = mirror();
    rec.quality = Some(QualitySummary {
        source_tier: 0,
        ..q1080_web()
    });
    let path = "M.2020.1080p.BluRay.x264.mkv";
    store
        .put_torrent("hmir".into(), with_film_file_read(&rec, path))
        .await
        .unwrap();
    store
        .put_matches(vec![(
            copy.id.clone(),
            TorrentInfo {
                id: copy.id.clone(),
                hash: "hmir".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: path.into(),
                    bytes: 30_000_000_000,
                    selected: 1,
                }],
                ..Default::default()
            },
            movie_meta(),
        )])
        .await
        .unwrap();
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider {
            torrents: vec![copy],
            ..Default::default()
        }),
        store.clone(),
    );
    run_upgrade_once_with(
        &app,
        |_, _| async { panic!("no language backfill: every record has its languages") },
        |_| async { panic!("no aired lookup for a film") },
    )
    .await;
    let healed = store
        .get_owned("hmir".into())
        .await
        .unwrap()
        .quality
        .unwrap();
    assert_ne!(
        healed.source_tier, 0,
        "the source tier is healed: {healed:?}"
    );
    assert_eq!(healed.resolution, 1080);
}

/// Rules 3 and 18, in every pass that moves or deletes a copy: with 1080p worth more than
/// 2160p, a 2160p film, episode and season are each replaced by the 1080p release, once, and
/// dedup, the repoint and the later passes leave it so, though a 2160p release is to be had.
#[tokio::test]
async fn a_lower_resolution_wins_when_the_points_say_so() {
    for (wanted, slot) in [
        (FILM_WANTED, movie_slot(SET_FILM)),
        (episode_wanted(E1), slot_of(E1)),
    ] {
        let offers = vec![
            offer(wanted, "h2160", "2160p.BluRay", english()),
            offer(wanted, "h1080", "1080p.WEB-DL", english()),
        ];
        let old = q2160_remux();
        let shelf = match wanted.1 {
            None => Shelf::film(old, english(), offers).await,
            Some(episode) => {
                let copies = vec![Shelf::episodes(&[(episode, old, english())])];
                Shelf::with_slots(copies, offers).await
            }
        };
        shelf
            .change_config(|c| {
                uhd_allowed(c);
                c.acquisition.prefs.points.p1080.points = 3_000;
            })
            .await;
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["h1080"], "{wanted:?}, day {day}");
            assert_eq!(shelf.holds().await, ["h1080"], "{wanted:?}, day {day}");
            assert_eq!(shelf.serves(slot.clone()).await, "h1080", "{wanted:?}");
        }
    }
}

/// Rule 27: a number raised by mistake and put back within the day has changed no copy, no slot
/// and no reading. The film's 1080p copy serves, a set that another film needs holds it at 720p,
/// and a 720p release is to be had. With 720p worth the most, and the day over, the 1080p copy
/// goes.
#[tokio::test]
async fn points_put_back_within_the_day_change_nothing() {
    for put_back in [true, false] {
        let film = |hash, files, titles, reads| {
            let record = crate::torrents::fixtures::added_directly(titles, files);
            (hash, record, reads)
        };
        let copies = vec![
            film(
                "hold",
                vec![film_file_of(OLD_FILM, SET_FILM, hevc(q1080_web()))],
                vec![the_film(SET_FILM)],
                vec![english()],
            ),
            film(
                "hset",
                set_files(q720_web(), q1080_remux()),
                vec![the_film(SET_FILM), the_film(OTHER_FILM)],
                vec![english(), english()],
            ),
        ];
        let new = offer(FILM_WANTED, "hnew", "720p.BluRay", english());
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        let store = &shelf.app.store;
        let library = async || {
            (
                store.all_torrents().await,
                store.all_selection().await,
                store.all_readings().await,
            )
        };
        let before = library().await;
        let set_720p = |points: i32| {
            shelf.change_config(move |c| c.acquisition.prefs.points.p720.points = points)
        };
        shelf.day().await;
        assert!(
            library().await == before,
            "the starting points move nothing"
        );

        set_720p(10_000).await;
        points_changed(store, 0).await;
        shelf.day().await;
        points_changed(store, 23 * 3_600).await;
        shelf.day().await;
        assert!(library().await == before, "nothing moves within the day");
        if put_back {
            set_720p(720).await;
            points_changed(store, 0).await;
            shelf.day().await;
        }
        points_changed(store, 2 * DAY).await;
        shelf.day().await;
        assert_eq!(library().await == before, put_back);
        assert_eq!(shelf.holds().await.contains(&"hold".to_string()), put_back);
    }
}

// ── the kinds an admin rules out ─────────────────────────────────────

/// Rule 22: a copy of a ruled-out kind sets no bar, so a 720p WEB release takes the place of a
/// 1080p BluRay one, for a film, an episode alone and an episode of a pack. So it does when the
/// file lacks its subtitles too, though its source has fewer points. A release of the ruled-out
/// kind with more points is not taken, and the next days change nothing.
#[tokio::test]
async fn a_ruled_out_copy_is_replaced_by_a_release_with_fewer_points() {
    for read in [english(), reading(&["eng"], &[])] {
        let offers = |wanted| {
            vec![
                offer(wanted, "hsame", "1080p.BluRay", english()),
                offer(wanted, "hnew", "720p.WEB-DL", english()),
            ]
        };
        for (shelf, slot) in held_as_each(q1080_bluray(), read.clone(), offers).await {
            rule_out(&shelf, |p| p.bluray.never = true).await;
            // In the day after "Never" was set nothing is replaced (rule 27).
            points_changed(&shelf.app.store, 3600).await;
            shelf.day().await;
            assert!(shelf.added().is_empty(), "{slot}");
            points_changed(&shelf.app.store, 2 * DAY).await;
            for day in 1..=3 {
                shelf.day().await;
                let case = format!("{slot} {:?}, day {day}", read.tracks);
                assert_eq!(shelf.added(), ["hnew"], "{case}");
                assert_eq!(shelf.serves(slot.clone()).await, "hnew", "{case}");
            }
        }
    }
}

/// Rule 19: a copy whose file still has to be read waits, though its name says a ruled-out
/// kind.
#[tokio::test]
async fn a_copy_ruled_out_by_its_name_waits_until_it_is_read() {
    let offers = |wanted| vec![offer(wanted, "hnew", "720p.WEB-DL", english())];
    for (shelf, slot) in held_as_each(q1080_bluray(), english(), offers).await {
        rule_out(&shelf, |p| p.bluray.never = true).await;
        let store = &shelf.app.store;
        let path = match slot == movie_slot(SET_FILM) {
            true => OLD_FILM.to_string(),
            false => Shelf::old_path(E1),
        };
        read_before_the_picture(store, "hold", &path);
        shelf.day().await;
        assert!(shelf.added().is_empty(), "{slot}");
        assert_eq!(shelf.serves(slot).await, "hold");
    }
}

/// Rule 22 and review focus 3: a title whose one copy is of a ruled-out kind keeps it while
/// nothing else is to be had. It still counts as owned, so a fetch for it adds nothing.
#[tokio::test]
async fn a_film_whose_only_copy_is_ruled_out_keeps_it_and_is_not_fetched_again() {
    let offers = |wanted| vec![offer(wanted, "hsame", "1080p.BluRay", english())];
    for (shelf, slot) in held_as_each(q1080_bluray(), english(), offers).await {
        rule_out(&shelf, |p| p.bluray.never = true).await;
        for day in 1..=3 {
            shelf.day().await;
            assert!(shelf.added().is_empty(), "{slot}, day {day}");
            assert_eq!(shelf.holds().await, ["hold"], "{slot}, day {day}");
            assert_eq!(shelf.serves(slot.clone()).await, "hold", "{slot}");
        }
        let record = shelf.app.store.get_torrent("hold".into()).await.unwrap();
        let of_the_film = record.request_for(MediaKind::Movie, SET_FILM);
        let request = of_the_film.unwrap_or_else(|| crate::store::AcquireRequest {
            season: Some(1),
            episode: Some(1),
            ..record.request_for(MediaKind::Series, SHOW_TMDB).unwrap()
        });
        let fetched = shelf.app.engine.acquire(request).await;
        let owned = crate::acquire::AcquireOutcome::Acquired("hold".into());
        assert_eq!(fetched, owned, "{slot}");
        assert!(shelf.added().is_empty(), "{slot}");
    }
}

/// Review focus 3: with every kind of a row ruled out nothing is fetched and nothing goes: not
/// a film with a copy, not one without, and no season of singles is gathered. Each release and
/// each copy states its codec.
#[tokio::test]
async fn with_every_codec_ruled_out_nothing_is_fetched_and_nothing_goes() {
    let film = film_copy_at("hfilm", 1, hevc(q720_web()), english());
    let copies = vec![
        (film.0.as_str(), film.1.clone(), film.2.clone()),
        single("h1", E1, hevc(q720_web()), english()),
        single("h2", E2, hevc(q720_web()), english()),
    ];
    let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
    let mut offers = vec![pack, offer((1, None), "hnew", "1080p.BluRay", english())];
    offers.extend(english_singles(&[E1, E2], "1080p.BluRay"));
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&[E1, E2]);
    rule_out(&shelf, |p| {
        for codec in [&mut p.hevc, &mut p.av1, &mut p.h264, &mut p.another] {
            codec.never = true;
        }
    })
    .await;
    for day in 1..=3 {
        shelf.day().await;
        assert!(shelf.added().is_empty(), "day {day}");
        assert_eq!(shelf.holds().await, ["h1", "h2", "hfilm"], "day {day}");
    }
    shelf
        .app
        .store
        .forget_torrent("hfilm".into())
        .await
        .unwrap();
    let request = movie_req_for(1, "tt0000001");
    let missing = shelf.app.engine.acquire(request).await;
    let nothing = crate::acquire::AcquireOutcome::NoAcceptableRelease;
    assert_eq!(missing, nothing, "the film without a copy");
    assert!(shelf.added().is_empty());
}

/// Rule 22: of a film's copies the one of a ruled-out kind serves only while no other can, and
/// goes then, whatever its points.
#[tokio::test]
async fn it_serves_only_while_no_other_copy_can() {
    let copies = [
        film_copy_at("hruled", SET_FILM, q1080_bluray(), english()),
        film_copy_at("hother", SET_FILM, q720_web(), english()),
    ];
    let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
    assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hruled");
    rule_out(&shelf, |p| p.bluray.never = true).await;
    shelf.scan().await;
    // Dedup deletes the copy with its slot, and the one that is left needs none.
    assert_eq!(shelf.holds().await, ["hother"]);
    assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "nothing");
}

/// Rule 22: a copy with the wrong sound ranks below it.
#[tokio::test]
async fn it_ranks_above_a_copy_with_the_wrong_sound() {
    let copies = [
        film_copy_at("hrussian", SET_FILM, q1080_web(), russian()),
        film_copy_at("hruled", SET_FILM, q720_bluray(), english()),
    ];
    let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
    assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hrussian");
    rule_out(&shelf, |p| p.bluray.never = true).await;
    shelf.day().await;
    assert_eq!(shelf.holds().await, ["hruled"]);
    assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "nothing");
}

/// The case the design was written for: a film held in Dolby Vision with an HDR10 picture, that
/// kind ruled out, and on offer the same film in HDR10 and once more in Dolby Vision.
#[tokio::test]
async fn gattaca() {
    use crate::points::Picture;
    let held = QualitySummary {
        picture: Some(Picture::DolbyVisionWithHdr10),
        ..hevc(q1080_bluray())
    };
    let offers = vec![
        offer(FILM_WANTED, "hvision", "1080p.BluRay.DV.HDR10", english()),
        offer(FILM_WANTED, "hhdr", "1080p.BluRay.HDR10", english()),
    ];
    let shelf = Shelf::film(held, english(), offers).await;
    shelf.day().await;
    assert!(shelf.added().is_empty(), "nothing is ruled out yet");
    rule_out(&shelf, |p| p.dolby_vision_with_hdr10.never = true).await;
    for day in 1..=3 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hhdr"], "day {day}");
        assert_eq!(shelf.holds().await, ["hhdr"], "day {day}");
        assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hhdr");
    }
}

/// Ruling 3 of the points plan: a file of a ruled-out kind whose search found nothing is
/// searched for again after a week, as one with the wrong sound is, or once a change of the
/// points has settled. In a pack the other file is searched for as ever.
#[tokio::test]
async fn a_ruled_out_file_whose_search_found_nothing_waits_a_week_or_for_other_points() {
    for (shelf, slot) in held_as_each(q1080_bluray(), english(), |_| vec![]).await {
        rule_out(&shelf, |p| p.bluray.never = true).await;
        let film = slot == movie_slot(SET_FILM);
        let (path, wanted) = match film {
            true => (OLD_FILM.to_string(), FILM_WANTED),
            false => (Shelf::old_path(E1), episode_wanted(E1)),
        };
        let searches = async || {
            shelf.day().await;
            shelf.asked().iter().filter(|w| **w == wanted).count()
        };
        assert_eq!(searches().await, 1, "{slot}");
        assert!(shelf.searched(&path).await.is_some(), "{slot}");
        assert_eq!(searches().await, 0, "{slot}: the next day");
        shelf.searched_ago(&path, 6 * DAY).await;
        assert_eq!(searches().await, 0, "{slot}: six days later");
        shelf.searched_ago(&path, 7 * DAY).await;
        assert_eq!(searches().await, 1, "{slot}: a week later");
        shelf.searched_ago(&path, 2 * DAY).await;
        points_changed(&shelf.app.store, 2 * DAY + 3600).await;
        assert_eq!(searches().await, 1, "{slot}: once the change settled");
        assert_eq!(searches().await, 0, "{slot}: the next day");
    }
}

/// A pass says once how many copies of a ruled-out kind have nothing to replace them, those that
/// wait for their next search too.
#[tokio::test]
async fn a_pass_says_how_many_ruled_out_copies_have_nothing_to_replace_them() {
    let films = [
        film_copy_at("h1", 1, q1080_bluray(), english()),
        film_copy_at("h2", 2, q1080_bluray(), english()),
        film_copy_at("h3", 3, q1080_bluray(), english()),
        film_copy_at("h4", 4, q1080_web(), english()),
    ];
    let mut copies = by_name(&films);
    copies.push(Shelf::episodes(&[
        (E1, q1080_bluray(), english()),
        (E2, q1080_web(), english()),
    ]));
    let new = offer((3, None), "hnew", "720p.WEB-DL", english());
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    for pass in 1..=2 {
        let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, shelf.pass()).await;
        let said: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("nothing to replace them"))
            .collect();
        assert_eq!(said.len(), 1, "pass {pass}: {logs}");
        assert!(said[0].contains("3 copies"), "pass {pass}: {}", said[0]);
    }
    rule_out(&shelf, |p| p.bluray.never = false).await;
    let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, shelf.pass()).await;
    assert!(!logs.contains("nothing to replace them"), "{logs}");
}

/// What an admin can say of 2160p, and whether a 1080p copy then goes before one at 2160p.
type Of2160p = (&'static str, fn(&mut crate::points::Points), bool);
const OF_2160P: [Of2160p; 3] = [
    ("allowed", |p| p.turn_limit(P2160), false),
    ("Never, as at the start", |_| {}, true),
    (
        "fewer points than 1080p",
        |p| {
            p.turn_limit(P2160);
            p.p2160.points = 900;
        },
        true,
    ),
];

/// Rules 20 and 26, for a film held at 2160p and at 1080p: the slot, dedup and the upgrade pass
/// prefer the same copy, the allowed one and else the one with more points, whichever of the two
/// the slot named before. A better release at the resolution of that copy is taken, and none at
/// the other.
#[tokio::test]
async fn a_film_at_2160p_and_1080p_is_served_kept_and_upgraded_by_its_points() {
    for (case, points, the_lower) in OF_2160P {
        for above_first in [true, false] {
            for on_offer in [true, false] {
                let case = format!("{case}, above first: {above_first}, offer: {on_offer}");
                let above = film_copy_at("habove", SET_FILM, q2160_bluray(), english());
                let within = film_copy_at("hwithin", SET_FILM, q1080_web(), english());
                let mut copies = [above, within];
                if !above_first {
                    copies.reverse();
                }
                let copies = copies
                    .iter()
                    .map(|(hash, rec, reads)| (hash.as_str(), rec.clone(), reads.clone()));
                let mut offers = vec![offer(FILM_WANTED, "h2160", "2160p.BluRay.REMUX", english())];
                if on_offer {
                    let new = offer(FILM_WANTED, "hnew", "1080p.BluRay.REMUX", english());
                    offers.push(new);
                }
                let shelf = Shelf::with_slots(copies.collect(), offers).await;
                rule_out(&shelf, points).await;
                let left = match (the_lower, on_offer) {
                    (false, _) => "h2160",
                    (true, false) => "hwithin",
                    (true, true) => "hnew",
                };
                let added: &[&str] = if left == "hwithin" { &[] } else { &[left] };
                for day in 1..=3 {
                    shelf.day().await;
                    assert_eq!(shelf.added(), added, "{case}, day {day}");
                    assert_eq!(shelf.holds().await, [left], "{case}, day {day}");
                    // The slot of a copy dedup removed goes with it, and the film is then served
                    // from the only copy left.
                    let serves = shelf.serves(movie_slot(SET_FILM)).await;
                    let slots = [left, "nothing"];
                    assert!(
                        slots.contains(&serves.as_str()),
                        "{case}, day {day}: {serves}"
                    );
                }
            }
        }
    }
}

/// Rule 26 for a title with no other copy, a film, an episode alone and a season pack at 2160p:
/// with "Never" on 2160p, or fewer points for it than 1080p has, a 1080p release takes their
/// place, once. While 2160p is allowed only a better 2160p one does.
#[tokio::test]
async fn a_2160p_copy_is_replaced_by_a_1080p_one_when_the_points_say_so() {
    for (case, points, replaced) in OF_2160P {
        let episode = |ep| (ep, q2160_bluray(), english());
        let offers = |wanted| {
            vec![
                offer(wanted, "h2160", "2160p.BluRay.REMUX", english()),
                offer(wanted, "hnew", "1080p.WEB-DL", english()),
            ]
        };
        let film = Shelf::film(q2160_bluray(), english(), offers(FILM_WANTED)).await;
        let alone = vec![Shelf::episodes(&[episode(E1)])];
        let alone = Shelf::with_slots(alone, offers(episode_wanted(E1))).await;
        let pack = vec![Shelf::episodes(&[episode(E1), episode(E2)])];
        let new = pack_offer("hnew", "1080p.WEB-DL", &in_english_pack(&[E1, E2]));
        let pack = Shelf::with_slots(pack, vec![new]).await;
        for (shelf, slots) in [
            (film, vec![movie_slot(SET_FILM)]),
            (alone, vec![slot_of(E1)]),
            (pack, vec![slot_of(E1), slot_of(E2)]),
        ] {
            rule_out(&shelf, points).await;
            let left = match (replaced, slots.len()) {
                (true, _) => "hnew",
                (false, 1) => "h2160",
                (false, _) => "hold", // No 2160p pack is on offer.
            };
            for day in 1..=3 {
                shelf.day().await;
                let case = format!("{case}, {slots:?}, day {day}");
                assert_eq!(shelf.added().len(), usize::from(left != "hold"), "{case}");
                assert_eq!(shelf.holds().await, [left], "{case}");
                for slot in &slots {
                    assert_eq!(shelf.serves(slot.clone()).await, left, "{case}");
                }
            }
        }
    }
}

/// Rules 18, 23 and 24 with an old 2160p pack beside 1080p singles, one of which holds an
/// episode the pack lacks, and a better 1080p pack and better 1080p singles on offer: no day
/// leaves an episode with a copy that ranks lower than the one it had, and after a few days
/// nothing changes.
#[tokio::test]
async fn no_episode_of_a_season_partly_at_2160p_loses_points() {
    let episodes = [E1, E2, E3];
    for (case, points, the_lower) in OF_2160P {
        let copies = vec![
            Shelf::episodes(&[
                (E1, q2160_bluray(), english()),
                (E2, q2160_bluray(), english()),
            ]),
            single("h1", E1, q1080_web(), english()),
            single("h3", E3, q1080_web(), english()),
        ];
        let mut offers = english_singles(&episodes, "1080p.BluRay");
        let pack = pack_offer("hpack", "1080p.BluRay.REMUX", &in_english_pack(&episodes));
        offers.push(pack);
        let shelf = Shelf::with_slots(copies, offers).await;
        shelf.airs(&episodes);
        rule_out(&shelf, points).await;
        let served = async || {
            let prefs = shelf.app.config.get().acquisition.prefs.clone();
            let mut ranks = Vec::new();
            for episode in episodes {
                let entry = shelf.app.store.get_selection(slot_of(episode)).await;
                let entry = entry.unwrap();
                let record = shelf.app.store.get_torrent(entry.hash.clone()).await;
                let record = record.unwrap();
                let quality =
                    crate::selection::episode_slot_quality(&record, SHOW_TMDB, &entry.file_path);
                ranks.push(points::rank(quality, &prefs));
            }
            ranks
        };
        let mut before = served().await;
        for day in 1..=5 {
            shelf.day().await;
            let now = served().await;
            let none_lost = before.iter().zip(&now).all(|(was, is)| is >= was);
            assert!(none_lost, "{case}, day {day}: {before:?}, then {now:?}");
            before = now;
        }
        the_next_day_changes_nothing(&shelf, &episodes, case).await;
        let the_old_pack = shelf.holds().await.contains(&"hold".to_string());
        assert_eq!(the_old_pack, !the_lower, "{case}");
    }
}

/// Rules 26 and 27: the first start of this build puts 2160p on "Never" in a library that holds a
/// film at 2160p alone, one at 2160p and at 1080p, and a season pack at 2160p added by hand. For
/// a day nothing is fetched, moved or deleted. Then the pass replaces the first film and the
/// pack, the slot of the second film and dedup go by its 1080p copy, and nothing changes after.
#[tokio::test]
async fn a_library_with_2160p_copies_keeps_them_for_a_day_and_is_of_one_mind_after_it() {
    let films = [
        film_copy_at("halone", 1, q2160_remux(), english()),
        film_copy_at("habove", 2, q2160_remux(), english()),
        film_copy_at("hbeside", 2, q1080_web(), english()),
    ];
    let episodes = [E1, E2];
    let (_, pack, reads) = Shelf::episodes(&episodes.map(|e| (e, q2160_remux(), english())));
    let mut copies = by_name(&films);
    copies.push(("hpack", pack, reads));
    let offers = vec![
        offer((1, None), "hfilm", "1080p.WEB-DL", english()),
        pack_offer("hseason", "1080p.WEB-DL", &in_english_pack(&episodes)),
    ];
    let shelf = Shelf::with_slots(copies, offers).await;
    let store = &shelf.app.store;
    let slots = [movie_slot(1), movie_slot(2), slot_of(E1), slot_of(E2)];
    let library = async || {
        let mut names = Vec::new();
        for slot in &slots {
            names.push(shelf.serves(slot.clone()).await);
        }
        (shelf.holds().await, names)
    };
    let before = library().await;
    assert_eq!(before.1, ["halone", "habove", "hpack", "hpack"]);
    points_changed(store, 3600).await;
    shelf.day().await;
    shelf.pass().await;
    assert!(shelf.added().is_empty(), "{:?}", shelf.added());
    assert_eq!(library().await, before, "the first day");

    points_changed(store, 2 * DAY).await;
    for day in 1..=3 {
        shelf.day().await;
        let (holds, names) = library().await;
        assert_eq!(holds, ["hbeside", "hfilm", "hseason"], "day {day}");
        // The slot of the copy dedup deleted went with it, and the film is served from the one
        // copy left.
        assert_eq!(names, ["hfilm", "nothing", "hseason", "hseason"]);
        let mut added = shelf.added();
        added.sort();
        assert_eq!(added, ["hfilm", "hseason"], "day {day}");
    }
}

/// The films `ids`, each a copy of `quality` read as `read`, checked `id` seconds after the
/// epoch, and a 1080p WEB release in English of each, `hnew<id>`.
fn films_and_releases(
    ids: std::ops::RangeInclusive<u64>,
    quality: &QualitySummary,
    read: &Reading,
) -> (Vec<HeldCopy>, Vec<Offer>) {
    ids.map(|id| {
        let hash = format!("hold{id:02}");
        let held = film_copy_at(&hash, id, quality.clone(), read.clone());
        let hash = format!("hnew{id:02}");
        let new = offer((id, None), &hash, "1080p.WEB-DL", english());
        (held, new)
    })
    .unzip()
}

// ── the limit of a pass ──────────────────────────────────────────────

/// Rule 28: one pass replaces at most 20 copies, whatever for: here 16 films with the wrong
/// sound, of a ruled-out kind, below the points of a release and at 2160p, an episode, and two
/// packs, each one of the 20. It then ends at its next title, which it neither searches for nor
/// stamps.
#[tokio::test]
async fn a_pass_ends_after_twenty_swaps_of_any_kind() {
    let mut copies = Vec::new();
    let mut offers = Vec::new();
    for (ids, quality, read) in [
        (1..=4, q1080_web(), russian()),
        (5..=8, q1080_bluray(), english()),
        (9..=13, q720_web(), english()),
        (14..=17, q2160_remux(), english()),
    ] {
        let (held, new) = films_and_releases(ids, &quality, &read);
        copies.extend(held);
        offers.extend(new);
    }
    // A pack of the show gains the step whole, and one of its episodes is held alone.
    let show = Shelf::episodes(&[(E1, q720_web(), english()), (E2, q720_web(), english())]);
    copies.push((show.0.into(), show.1, show.2));
    let alone = single("halone", E3, q720_web(), english());
    copies.push((alone.0.into(), alone.1, alone.2));
    offers.push(pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&[E1, E2]),
    ));
    offers.extend(english_singles(&[E3], "1080p.WEB-DL"));
    let (held, new) = films_and_releases(30..=33, &q720_web(), &english());
    copies.extend(held);
    offers.extend(new);
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    rule_out(&shelf, |p| {
        p.bluray.never = true;
        p.p2160.never = true;
    })
    .await;
    checked_in_order(&shelf, 30..=33).await;
    shelf.pass().await;
    let added = shelf.added();
    assert_eq!(added.len(), SWAPS_PER_PASS, "{added:?}");
    for hash in [
        "hnew01", "hnew05", "hnew09", "hnew14", "hpack", "hnew3", "hnew30",
    ] {
        assert!(added.contains(&hash.to_string()), "{hash}: {added:?}");
    }
    let store = &shelf.app.store;
    for id in 31..=33 {
        assert!(
            !shelf.offers.asked.lock().unwrap().contains(&(id, None)),
            "{id}"
        );
        let checked = store.get_upgrade_checked(&MediaType::Movie, id).await;
        assert_eq!(checked, id, "its cursor is left");
    }
}

/// Rule 28: the titles the limit left are the ones checked longest ago, so the next pass starts
/// with them.
#[tokio::test]
async fn the_next_pass_starts_with_the_titles_left() {
    let (copies, offers) = films_and_releases(1..=23, &q720_web(), &english());
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, 1..=23).await;
    shelf.day().await;
    let first: Vec<u64> = shelf.asked().into_iter().map(|(id, _)| id).collect();
    assert_eq!(first, Vec::from_iter(1..=20));
    shelf.day().await;
    let next: Vec<u64> = shelf.asked().into_iter().map(|(id, _)| id).collect();
    assert_eq!(next[..3], [21, 22, 23]);
    assert_eq!(shelf.added().len(), 23);
}

/// Rule 28: files with the wrong sound go first, then ruled-out kinds, then the rest: a copy
/// with something unchecked, and one with nothing to say of it.
#[tokio::test]
async fn a_wrong_sound_goes_before_a_ruled_out_kind() {
    let films = [
        film_copy_at("h1", 1, q1080_web(), english()),
        film_copy_at("h2", 2, q1080_web(), reading(&["eng"], &[])),
        film_copy_at("h3", 3, q1080_bluray(), english()),
        film_copy_at("h4", 4, q1080_web(), russian()),
    ];
    let shelf = Shelf::with_slots(by_name(&films), vec![]).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    checked_in_order(&shelf, 1..=4).await;
    shelf.pass().await;
    let visited: Vec<u64> = shelf.asked().into_iter().map(|(id, _)| id).collect();
    assert_eq!(visited, [4, 3, 2, 1]);
}

/// A ruled-out copy asks for no early visit where the pass can do nothing for it: one that still
/// has to be read, one an admin keeps, and a file of a pack whose slot another copy holds. One
/// at 2160p asks for one like any other (rule 26).
#[tokio::test]
async fn a_ruled_out_copy_that_waits_is_visited_in_its_turn() {
    let unread = film_copy_at("h2", 2, q1080_bluray(), english());
    let mut copies = vec![
        film_copy_at("h1", 1, q1080_web(), english()),
        (unread.0, unread.1, vec![]),
        film_copy_at("h3", 3, q1080_bluray(), english()),
        film_copy_at("h4", 4, q2160_bluray(), english()),
        film_copy_at("h5", 5, q1080_bluray(), english()),
    ];
    for (hash, record, reads) in [
        single("hs", E1, q1080_web(), english()),
        Shelf::episodes(&[
            (E1, q1080_bluray(), english()),
            (E2, q1080_web(), english()),
        ]),
    ] {
        copies.push((hash.into(), record, reads));
    }
    // Half of a pass capped at two titles goes to those that ask for an early visit.
    for (budget, in_order) in [(None, vec![4, 5, 1, SHOW_TMDB]), (Some(2), vec![4, 1])] {
        let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
        let mut config = (*shelf.app.config.get()).clone();
        config.upgrade.budget_per_tick = budget;
        shelf.app.config.set(config);
        rule_out(&shelf, |p| p.bluray.never = true).await;
        checked_in_order(&shelf, 1..=5).await;
        let store = &shelf.app.store;
        let kept = (format!("h3/{OLD_FILM}"), keep(&[]));
        store.keep_files("h3".into(), vec![kept]).await.unwrap();
        let show = store.set_upgrade_checked(&MediaType::Show, SHOW_TMDB, 100);
        show.await.unwrap();
        shelf.pass().await;
        let mut visited: Vec<u64> = shelf.asked().into_iter().map(|(id, _)| id).collect();
        visited.dedup();
        assert_eq!(visited, in_order, "{budget:?}");
    }
}

/// Rule 28: a season gathered into a pack is one of the 20, and once they are used up neither it
/// nor any other pack or episode of a show is searched for.
#[tokio::test]
async fn a_gathered_season_counts_as_one() {
    let ordering = std::sync::atomic::Ordering::Relaxed;
    for used in [0, SWAPS_PER_PASS - 1, SWAPS_PER_PASS] {
        let shelf = a_season_of_singles(hevc(q1080_web()), vec![]).await;
        let pass = UpgradePass::new(&shelf.app);
        let listing = shelf.app.provider.get_torrents().await.unwrap();
        pass.listing.set(listing).unwrap();
        pass.swaps.store(used, ordering);
        let aired = |_| async {
            crate::tasks::AiredEpisodes {
                pairs: season(3),
                complete: true,
                ..Default::default()
            }
        };
        let hashes = shelf.holds().await;
        let visit = try_upgrade_show(&pass, SHOW_TMDB, &hashes, &[], Duration::ZERO, &aired).await;
        let taken = used < SWAPS_PER_PASS;
        assert_eq!(shelf.added().len(), usize::from(taken), "{used} used");
        assert_eq!(pass.swaps.load(ordering), used + usize::from(taken));
        assert_eq!(visit.is_ok(), taken, "{used} used: {visit:?}");
        assert_eq!(shelf.asked().is_empty(), !taken, "{used} used");
    }
}

/// Rule 28 of the points design: 20 releases are adopted in one pass, here all in place of files
/// with the wrong sound. The rest wait for the next one, unsearched: a film's unchecked file,
/// and an ordinary upgrade too.
#[tokio::test]
async fn the_twenty_first_replacement_waits_whatever_it_is_for() {
    let (mut films, mut offers) = russian_films(20);
    let ordinary = film_file_of(OLD_FILM, 90, q720_web());
    films.push((
        "hplain".into(),
        crate::torrents::fixtures::added_directly(vec![the_film(90)], vec![ordinary]),
        vec![english()],
    ));
    offers.push(offer((90, None), "hbetter", "1080p.WEB-DL", english()));
    let unchecked = film_file_of(OLD_FILM, 91, q1080_web());
    films.push((
        "hunread".into(),
        crate::torrents::fixtures::added_directly(vec![the_film(91)], vec![unchecked]),
        vec![reading(&["eng"], &[])],
    ));
    offers.push(offer((91, None), "hchecked", "1080p.WEB-DL", english()));
    let shelf = Shelf::with_slots(by_name(&films), offers).await;
    shelf.pass().await;
    let added = shelf.added();
    assert_eq!(added.len(), 20, "{added:?}");
    let asked = shelf.asked();
    for film in [90, 91] {
        assert!(!asked.contains(&(film, None)), "no search is spent");
        let store = &shelf.app.store;
        let waits = store.get_upgrade_checked(&MediaType::Movie, film).await;
        assert_eq!(waits, 0, "visited soon again");
    }
    shelf.scan().await;
    shelf.day().await;
    assert_eq!(shelf.added()[20..], ["hchecked", "hbetter"]);
}

/// The same inside one show, whose visit is then not finished.
#[tokio::test]
async fn the_twenty_first_file_of_a_show_waits_for_the_next_pass() {
    let ep = |e: u32| (1, e);
    let mut episodes: Vec<_> = (1..=21).map(|e| (ep(e), q1080_web(), russian())).collect();
    episodes.push((ep(22), q1080_web(), reading(&["eng"], &[])));
    episodes.push((ep(23), q720_web(), english()));
    let offers = (1..=23)
        .map(|e| {
            let hash = format!("hnew{e}");
            offer(episode_wanted(ep(e)), &hash, "1080p.WEB-DL", english())
        })
        .collect();
    let shelf = Shelf::with_slots(vec![Shelf::episodes(&episodes)], offers).await;
    shelf.day().await;
    let added = shelf.added();
    assert_eq!(added.len(), 20, "{added:?}");
    for (e, went) in [(20, true), (21, false), (22, false), (23, false)] {
        assert_eq!(added.contains(&format!("hnew{e}")), went, "{e}: {added:?}");
    }
    assert_eq!(shelf.searched(&Shelf::old_path(ep(21))).await, None);
    let store = &shelf.app.store;
    let visited = store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await;
    assert_eq!(visited, 0, "visited soon again");
    shelf.day().await;
    assert_eq!(shelf.added().len(), 23);
    assert!(!shelf.holds().await.contains(&"hold".to_string()));
}

/// The count is of releases adopted: one that fails its check takes none of the 20.
#[tokio::test]
async fn a_staged_release_that_fails_does_not_count() {
    let (films, mut offers) = russian_films(21);
    offers[0].tracks = Some(russian().tracks);
    let shelf = Shelf::with_slots(by_name(&films), offers).await;
    shelf.pass().await;
    assert_eq!(shelf.added().len(), 21);
    let swapped = shelf.holds().await;
    let swapped = swapped.iter().filter(|h| h.starts_with("hnew")).count();
    assert_eq!(swapped, 20);
}

/// Ruling 1 of the points plan: every release staged counts towards [`ADDS_PER_PASS`], adopted
/// or not and whatever for, here for unchecked files, and the titles past it wait unsearched
/// for the next pass. A file unchecked for its languages whose search found nothing waits a
/// week, as one with the wrong sound does (ruling AK of the unread-files plan).
#[tokio::test]
async fn a_pass_adds_at_most_60_releases() {
    a_pass_adds_at_most_60(q1080_web(), reading(&["eng"], &[]), true).await;
}

/// The same for ordinary upgrades, which are searched for on every pass.
#[tokio::test]
async fn a_pass_adds_at_most_60_releases_for_ordinary_upgrades() {
    a_pass_adds_at_most_60(q720_web(), english(), false).await;
}

/// Two passes over 25 films, each held at `quality` and read as `read`, with three releases of
/// each on offer that fail their check. `waits_a_week` says whether a film whose search found
/// nothing is left out of the next pass.
async fn a_pass_adds_at_most_60(quality: QualitySummary, read: Reading, waits_a_week: bool) {
    const TITLES: u64 = 25;
    let mut films = Vec::new();
    let mut offers = Vec::new();
    for id in 1..=TITLES {
        films.push(film_copy_at(
            &format!("hold{id:02}"),
            id,
            quality.clone(),
            read.clone(),
        ));
        for n in 1..=3 {
            let hash = format!("hbad{id:02}{n}");
            offers.push(offer((id, None), &hash, "1080p.WEB-DL", russian()));
        }
    }
    let shelf = Shelf::with_slots(by_name(&films), offers).await;
    shelf.pass().await;
    let added = shelf.added();
    assert_eq!(added.len(), ADDS_PER_PASS, "{added:?}");
    let tried = |id: &u64| (1..=3).all(|n| added.contains(&format!("hbad{id:02}{n}")));
    let (tried, waiting): (Vec<u64>, Vec<u64>) = (1..=TITLES).partition(tried);
    assert_eq!(tried.len(), ADDS_PER_PASS / 3, "{added:?}");
    let mut asked: Vec<u64> = shelf.asked().iter().map(|(id, _)| *id).collect();
    asked.sort_unstable();
    assert_eq!(asked, tried, "the titles past the cap are not searched");
    shelf.pass().await;
    let mut asked: Vec<u64> = shelf.asked().iter().map(|(id, _)| *id).collect();
    asked.sort_unstable();
    let expected = if waits_a_week {
        waiting
    } else {
        (1..=TITLES).collect()
    };
    assert_eq!(asked, expected, "what is searched the next day");
    assert_eq!(shelf.added().len(), 3 * TITLES as usize);
}

/// Rule 25, with a budget of four titles and without one. A title whose wrong file an admin
/// keeps is one of the rest.
#[tokio::test]
async fn titles_with_the_wrong_sound_are_visited_first() {
    let film = |id: u64, read: Reading| {
        let file = film_file_of(OLD_FILM, id, q1080_web());
        let record = crate::torrents::fixtures::added_directly(vec![the_film(id)], vec![file]);
        (format!("h{id}"), record, vec![read])
    };
    let mut films = vec![
        film(1, english()),
        film(2, russian()),
        film(3, reading(&["eng"], &[])),
        film(4, russian()),
    ];
    // The failing file of a pack is not its largest one.
    let mut pack = Shelf::episodes(&[(E1, q1080_web(), english()), (E2, q1080_web(), russian())]);
    pack.1.titles = vec![the_show()];
    films.push((pack.0.into(), pack.1, pack.2));
    // The kept film is visited and not searched for. With the budget its visit is the last.
    for (budget, searched) in [
        (None, vec![4, SHOW_TMDB, 3, 1]),
        (Some(4), vec![4, SHOW_TMDB, 3]),
    ] {
        let shelf = Shelf::with_slots(by_name(&films), vec![]).await;
        let store = &shelf.app.store;
        let kept = (OLD_FILM.to_string(), keep(&[]));
        store.keep_files("h2".into(), vec![kept]).await.unwrap();
        let last = |id| store.set_upgrade_checked(&MediaType::Movie, id, 10 - id);
        for id in 1..=4 {
            last(id).await.unwrap();
        }
        store
            .set_upgrade_checked(&MediaType::Show, SHOW_TMDB, 100)
            .await
            .unwrap();
        shelf
            .change_config(|config| config.upgrade.budget_per_tick = budget)
            .await;
        shelf.pass().await;
        let mut visited: Vec<u64> = shelf.asked().iter().map(|(id, _)| *id).collect();
        visited.dedup();
        assert_eq!(visited, searched, "{budget:?}");
    }
}

/// Rule 25 counts a file with the wrong sound only while it serves its episode, or nothing
/// does: a pack kept for its other episodes, whose wrong file another copy has taken the slot
/// from, is visited in its turn and not first.
#[tokio::test]
async fn a_wrong_file_whose_slot_another_copy_holds_is_visited_in_its_turn() {
    use crate::torrents::fixtures::added_directly;
    let film = film_file_of(OLD_FILM, 1, q1080_web());
    let film = (
        "h1".to_string(),
        added_directly(vec![the_film(1)], vec![film]),
        vec![english()],
    );
    let single = episode_file_of("S.S01E02.single.mkv", &[E2], q1080_web());
    let single = added_directly(vec![the_show()], vec![single]);
    let pack = Shelf::episodes(&[(E1, q1080_web(), english()), (E2, q1080_web(), russian())]);
    let copies = vec![
        film,
        ("hsingle".to_string(), single, vec![english()]),
        (pack.0.to_string(), pack.1, pack.2),
    ];
    let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
    assert_eq!(shelf.serves(slot_of(E2)).await, "hsingle");
    let store = &shelf.app.store;
    store
        .set_upgrade_checked(&MediaType::Movie, 1, 1)
        .await
        .unwrap();
    let show = store.set_upgrade_checked(&MediaType::Show, SHOW_TMDB, 100);
    show.await.unwrap();
    shelf.pass().await;
    let mut visited: Vec<u64> = shelf.asked().iter().map(|(id, _)| *id).collect();
    visited.dedup();
    assert_eq!(visited, [1, SHOW_TMDB]);
}

/// Rule 34.
#[tokio::test]
async fn a_kept_film_and_a_kept_episode_are_not_upgraded() {
    for read in [russian(), reading(&["eng"], &[])] {
        let film = {
            let file = film_file_of(OLD_FILM, SET_FILM, q720_web());
            crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
        };
        let single = Shelf::episodes(&[(E1, q720_web(), read.clone())]);
        let pack = Shelf::episodes(&[
            (E1, q720_web(), read.clone()),
            (E2, q1080_remux(), english()),
        ]);
        for (copy, path, wanted, slot) in [
            (
                ("hold", film, vec![read.clone()]),
                OLD_FILM.to_string(),
                FILM_WANTED,
                movie_slot(SET_FILM),
            ),
            (single, Shelf::old_path(E1), episode_wanted(E1), slot_of(E1)),
            (pack, Shelf::old_path(E1), episode_wanted(E1), slot_of(E1)),
        ] {
            let new = offer(wanted, "hnew", "1080p.BluRay", english());
            let shelf = Shelf::with_slots(vec![copy], vec![new]).await;
            let store = &shelf.app.store;
            let kept = (path, keep(&[]));
            store.keep_files("hold".into(), vec![kept]).await.unwrap();
            for _ in 1..=2 {
                shelf.day().await;
                assert!(!shelf.asked().contains(&wanted), "{wanted:?}");
                assert!(shelf.added().is_empty(), "{wanted:?}");
                assert_eq!(shelf.serves(slot.clone()).await, "hold", "{wanted:?}");
            }
        }
    }
}

/// Rule 34: a kept copy of a film that has left the account holds nothing while it is gone, so
/// the other copy of the film is upgraded; when it comes back, it takes the film back, the copy
/// the upgrade fetched stays in the account, and the next day changes nothing.
#[tokio::test]
async fn a_kept_copy_that_left_the_account_holds_nothing_until_it_returns() {
    let kept = {
        let file = film_file_of(OLD_FILM, SET_FILM, q1080_web());
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    let other = {
        let file = film_file_of("M.2020.720p.mkv", SET_FILM, q720_web());
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    let new = offer(FILM_WANTED, "hnew", "1080p.BluRay", english());
    let shelf = Shelf::with_slots(
        vec![
            ("hold", kept, vec![russian()]),
            ("hother", other, vec![english()]),
        ],
        vec![new],
    )
    .await;
    let store = &shelf.app.store;
    let admin = crate::ui::test_support::person(store, "Ada", crate::users::Role::Admin).await;
    let paths = [OLD_FILM.to_string()];
    let kept = crate::languages::keep(&shelf.app, "hold", &paths, &admin, 1).await;
    assert_eq!(kept.unwrap(), crate::languages::KeepAnswer::Kept);
    let slot = movie_slot(SET_FILM);
    assert_eq!(shelf.serves(slot.clone()).await, "hold");

    // The kept copy leaves the account.
    shelf.deleted.lock().unwrap().push("hold".into());
    shelf.day().await;
    assert!(shelf.asked().contains(&FILM_WANTED));
    assert_eq!(shelf.added(), ["hnew"]);
    assert!(shelf.holds().await.contains(&"hnew".to_string()));

    // It comes back, and takes the film back.
    shelf.deleted.lock().unwrap().retain(|id| id != "hold");
    shelf.scan().await;
    assert_eq!(shelf.serves(slot.clone()).await, "hold");
    let deleted = shelf.deleted.lock().unwrap().clone();
    assert!(!deleted.contains(&"hnew".to_string()), "{deleted:?}");
    assert!(!deleted.contains(&"hold".to_string()), "{deleted:?}");
    let keeps = store.try_all_keeps().await.unwrap();
    assert!(keeps["hold"].contains_key(OLD_FILM), "{keeps:?}");

    // The next day fetches nothing for the film and moves nothing.
    shelf.day().await;
    assert!(!shelf.asked().contains(&FILM_WANTED));
    assert_eq!(shelf.added(), ["hnew"]);
    assert_eq!(shelf.serves(slot).await, "hold");
    assert_eq!(*shelf.deleted.lock().unwrap(), deleted);
}

/// Rule 35: a file an admin keeps, through the keep the copy's page sends, takes its film's
/// slot from the copy that played it, and then a pass, a scan and a second pass change
/// nothing: nothing is fetched for the film, nothing is deleted, the slot stays on the kept
/// file and the other copy stays in the account.
#[tokio::test]
async fn a_kept_file_holds_its_slot_through_a_pass_a_scan_and_a_pass() {
    let kept = {
        let file = film_file_of(OLD_FILM, SET_FILM, q1080_web());
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    let other = {
        let file = film_file_of("M.2020.720p.mkv", SET_FILM, q720_web());
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    let new = offer(FILM_WANTED, "hnew", "1080p.BluRay", english());
    let shelf = Shelf::with_slots(
        vec![
            ("hold", kept, vec![russian()]),
            ("hother", other, vec![english()]),
        ],
        vec![new],
    )
    .await;
    let store = &shelf.app.store;
    let slot = movie_slot(SET_FILM);
    let on_other = SelectionEntry {
        hash: "hother".into(),
        file_path: "M.2020.720p.mkv".into(),
    };
    store.put_selection(slot.clone(), on_other).await.unwrap();
    let admin = crate::ui::test_support::person(store, "Ada", crate::users::Role::Admin).await;
    let paths = [OLD_FILM.to_string()];
    let kept = crate::languages::keep(&shelf.app, "hold", &paths, &admin, 1).await;
    assert_eq!(kept.unwrap(), crate::languages::KeepAnswer::Kept);
    assert_eq!(shelf.serves(slot.clone()).await, "hold");

    shelf.pass().await;
    shelf.scan().await;
    shelf.pass().await;
    assert!(!shelf.asked().contains(&FILM_WANTED));
    assert!(shelf.added().is_empty());
    assert!(shelf.deleted.lock().unwrap().is_empty());
    assert_eq!(shelf.serves(slot).await, "hold");
    assert_eq!(shelf.holds().await, ["hold", "hother"]);
}

/// Rule 14: the pass ends before it lists the account.
#[tokio::test]
async fn a_pass_in_the_day_after_a_change_searches_for_nothing() {
    a_pass_in_the_day_after("languages_changed_at").await;
    a_pass_in_the_day_after("points_changed_at").await;
}

/// `key` is the `ui_settings` row of the time of the change.
async fn a_pass_in_the_day_after(key: &'static str) {
    for (changed_ago, runs) in [(3600, false), (DAY + 60, true)] {
        let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
        let shelf = Shelf::film(q720_web(), russian(), vec![new]).await;
        let at = (now_secs() - changed_ago).to_string();
        shelf.app.store.set_ui_setting(key, at).await.unwrap();
        shelf.pass().await;
        assert_eq!(!shelf.asked().is_empty(), runs, "{changed_ago}");
        assert_eq!(shelf.listings.load(Ordering::SeqCst) > 0, runs);
        assert_eq!(shelf.added().len(), usize::from(runs), "{changed_ago}");
    }
    // A time that cannot be read may be one of an hour ago.
    let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::film(q720_web(), russian(), vec![new]).await;
    let store = &shelf.app.store;
    store.set_ui_setting(key, "yesterday".into()).await.unwrap();
    shelf.pass().await;
    assert_eq!(shelf.listings.load(Ordering::SeqCst), 0);
}

/// Planning decision 1: a setting that changes while the pass runs stops every later staging,
/// and the release being checked is dropped. Nothing is counted as searched for.
#[tokio::test]
async fn a_pass_in_which_a_language_setting_changes_stages_nothing_more() {
    a_pass_stages_nothing_more_once(Meanwhile::ALanguageSettingChanges).await;
}

/// Rule 27 of the points design.
#[tokio::test]
async fn a_pass_in_which_the_points_change_stages_nothing_more() {
    a_pass_stages_nothing_more_once(Meanwhile::ThePointsChange).await;
}

async fn a_pass_stages_nothing_more_once(changes: Meanwhile) {
    let (films, offers) = russian_films(3);
    let shelf = Shelf::with_slots(by_name(&films), offers).await;
    shelf.prober.meanwhile(&shelf.app.store, changes.clone());
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hnew01"]);
    assert_eq!(shelf.holds().await, ["hold01", "hold02", "hold03"]);
    let read = shelf.app.store.all_readings().await;
    assert!(read["hold01"][OLD_FILM].searched_at.is_none());
    assert!(read["hold02"][OLD_FILM].searched_at.is_none());

    // A show goes no further either.
    let copies = vec![Shelf::episodes(&[
        (E1, q1080_web(), russian()),
        (E2, q1080_web(), russian()),
        (E3, q1080_web(), russian()),
    ])];
    let offers = [(E1, "hnew1"), (E2, "hnew2"), (E3, "hnew3")]
        .map(|(e, hash)| offer(episode_wanted(e), hash, "1080p.WEB-DL", english()))
        .into();
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.prober.meanwhile(&shelf.app.store, changes);
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hnew1"]);
    assert_eq!(shelf.holds().await, ["hold"]);
    assert_eq!(shelf.searched(&Shelf::old_path(E1)).await, None);
}

/// Rule 27 for a show: a show whose episodes came along in a set DMM fetched for a film, and that
/// nobody lists, is not visited (no language lookup for it, its cursor as it was). Once a list
/// holds it, it is.
#[tokio::test]
async fn a_show_that_only_came_along_is_not_upgraded_while_nobody_lists_it() {
    for listed in [false, true] {
        let store = mem_store().await;
        let film = held_film(SET_FILM, "M");
        let show = crate::torrents::HeldTitle {
            spoken_languages: None,
            ..crate::torrents::fixtures::show(SHOW_TMDB, "S", "2019")
        };
        let episode = crate::torrents::FileRecord {
            quality: Some(q1080_remux()),
            ..crate::torrents::fixtures::episode_file(
                "Set/S.S01E01.mkv",
                2_000_000_000,
                SHOW_TMDB,
                &[(1, 1)],
            )
        };
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), show],
            vec![
                film_file_of("Set/M.2020.mkv", SET_FILM, q1080_remux()),
                episode,
            ],
        );
        store.put_placed("hset".into(), set).await.unwrap();
        if listed {
            list_title(&store, MediaType::Show, SHOW_TMDB).await;
        }
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider {
                torrents: listing_of(&["hset"]),
                ..Default::default()
            }),
            store.clone(),
        );
        let calls = Arc::new(AtomicUsize::new(0));

        run_upgrade_once_with(
            &app,
            canned_details(calls.clone(), || Ok(fi_film_details())),
            canned_aired(&[(1, 1)], Arc::new(AtomicUsize::new(0))),
        )
        .await;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            usize::from(listed),
            "the show's languages are looked up only on a visit; listed: {listed}"
        );
        if !listed {
            assert_eq!(
                store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
                0
            );
        }
    }
}

/// A title whose copy is being read is skipped (cursor unchanged, so the next pass retries it),
/// and the pass carries on with the other titles instead of stopping.
#[tokio::test]
async fn a_title_being_read_is_skipped_and_the_pass_moves_on() {
    let store = mem_store().await;
    let watched = put_movie_copy(&store, 27205, "tt1", "hwatched").await;
    let other = put_movie_copy(&store, 27206, "tt2", "hother").await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = remux_staging_provider(vec![watched, other], deleted.clone());
    let scraper = Arc::new(MockScraper {
        candidates: vec![remux_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    app.read_activity.touch("hwatched").await;

    run_upgrade_once(&app).await;

    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hwatched",
        "the film being watched keeps its copy"
    );
    assert!(!deleted.lock().unwrap().contains(&"t-hwatched".to_string()));
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "and is retried on the next pass"
    );
    assert_eq!(
        store.get_selection(movie_slot(27206)).await.unwrap().hash,
        "hnew",
        "the other film is still upgraded"
    );
    assert!(deleted.lock().unwrap().contains(&"t-hother".to_string()));
    assert!(store.get_upgrade_checked(&MediaType::Movie, 27206).await > 0);
}

#[tokio::test]
async fn handler_defer_keeps_cursor_unstamped_when_no_copy_is_read() {
    // No copy of the title is read (`run_upgrade_once`'s per-title read check passes), but the
    // handler defers (here: a transient scrape failure). The cursor must stay unstamped so the
    // title is reconsidered next tick, not skipped for a full cursor wrap. (Before the
    // Deferred/NoChange split this stamped the cursor.)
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
                quality: Some(q1080_web()),
            },
        )
        .await
        .unwrap();
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![hold_torrent()],
        ..Default::default()
    });
    let app = app_with(Arc::new(FailScraper), provider, store.clone());
    // No reads ⇒ the per-title read check passes and the handler is actually invoked.
    run_upgrade_once(&app).await;
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await,
        0,
        "a handler-deferred (transient) title must keep its cursor unstamped"
    );
}

#[tokio::test]
async fn no_meaningful_upgrade_stamps_the_cursor() {
    // A genuine "no upgrade exists" outcome (no copy read, scraper offers only a same-quality
    // release) IS evaluated to completion → the cursor advances so the budget rotates onward.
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
                quality: Some(q1080_web()),
            },
        )
        .await
        .unwrap();
    let scraper = Arc::new(MockScraper {
        candidates: vec![web_1080_candidate()], // same tier+resolution → not a meaningful upgrade
        ..Default::default()
    });
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![hold_torrent()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    run_upgrade_once(&app).await;
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
        "a fully-evaluated no-upgrade title must advance the cursor"
    );
    // And prove it advanced via the genuine no-upgrade path, NOT a staging failure: the candidate
    // ("hweb") must never have been staged/recorded, and the owned record is untouched.
    assert!(
        store.get_owned("hweb".into()).await.is_none(),
        "a same-quality candidate must NOT be staged"
    );
    assert_eq!(
        store.get_owned("hold".into()).await.unwrap().status,
        OwnedStatus::Verified,
        "the existing owned record must be untouched (no swap)"
    );
}

#[tokio::test]
async fn round_robin_budget_processes_only_the_stalest_title() {
    // run_upgrade_once orders owned titles through `upgrade_batch`: titles needing attention
    // first, each group least-recently-checked first (`get_upgrade_checked`), capped at
    // `budget_per_tick`. Here no title needs attention: THREE owned movies with DISTINCT seeded
    // cursors and a budget of 1 ⇒ only the STALEST (smallest cursor) is evaluated this tick; the
    // other two keep their pre-seeded cursors untouched. Each title's scrape returns a
    // same-quality release (genuine no-upgrade), so the evaluated title advances its cursor
    // (→ now_secs(), far above the seeded epochs) without staging anything — isolating the
    // round-robin selection.
    let store = mem_store().await;
    let ids = [101u64, 202, 303];
    for &id in &ids {
        let mut req = movie_req();
        req.tmdb_id = id;
        req.metadata.external_id = Some(format!("tmdb:{id}"));
        store
            .put_read(
                format!("h{id}"),
                TitleCopy {
                    request: req,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web()),
                },
            )
            .await
            .unwrap();
    }
    // Distinct seeded cursors: 303 is the STALEST (smallest), 101 the freshest.
    store
        .set_upgrade_checked(&MediaType::Movie, 101, 3_000)
        .await
        .unwrap();
    store
        .set_upgrade_checked(&MediaType::Movie, 202, 2_000)
        .await
        .unwrap();
    store
        .set_upgrade_checked(&MediaType::Movie, 303, 1_000)
        .await
        .unwrap();

    let scraper = Arc::new(MockScraper {
        candidates: vec![web_1080_candidate()], // same tier+resolution → no meaningful upgrade
        ..Default::default()
    });
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            Torrent {
                id: "t101".into(),
                hash: "h101".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "t202".into(),
                hash: "h202".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "t303".into(),
                hash: "h303".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    // Budget of 1: only one (the stalest) title may be processed this tick.
    let mut config = (*app.config.get()).clone();
    config.upgrade.budget_per_tick = Some(1);
    app.config.set(config);

    run_upgrade_once(&app).await;

    // Only the stalest (303) was evaluated → its cursor advanced past ALL seeded epochs.
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 303).await > 3_000,
        "the stalest title must be processed (cursor advanced to now_secs)"
    );
    // The other two were over budget this tick → cursors untouched.
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 202).await,
        2_000,
        "the second-stalest title must be left for a later tick (over budget)"
    );
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 101).await,
        3_000,
        "the freshest title must be left for a later tick (over budget)"
    );
}

#[tokio::test]
async fn a_title_holding_an_unknown_copy_is_visited_ahead_of_its_turn() {
    // Three owned movies; 303 holds a copy of unknown quality (untagged resolution) but was checked
    // MOST recently. With a budget of 2, half of it (1) goes to titles needing attention, so 303 is
    // visited this tick, and the other slot goes to the stalest remaining title (101). The scrape
    // finds nothing, so each visited title is evaluated to completion and its cursor advances.
    let store = mem_store().await;
    for (id, resolution) in [(101u64, 1080u16), (202, 1080), (303, 0)] {
        let mut req = movie_req();
        req.tmdb_id = id;
        req.metadata.external_id = Some(format!("tmdb:{id}"));
        store
            .put_read(
                format!("h{id}"),
                TitleCopy {
                    request: req,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(QualitySummary {
                        cached: true,
                        source_tier: 3_000,
                        resolution,
                        unverified: false,
                        ..Default::default()
                    }),
                },
            )
            .await
            .unwrap();
    }
    for (id, last) in [(101u64, 1_000u64), (202, 2_000), (303, 3_000)] {
        store
            .set_upgrade_checked(&MediaType::Movie, id, last)
            .await
            .unwrap();
    }
    let scraper = Arc::new(MockScraper::default());
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["h101", "h202", "h303"]),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let mut config = (*app.config.get()).clone();
    config.upgrade.budget_per_tick = Some(2);
    app.config.set(config);

    run_upgrade_once(&app).await;

    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 303).await > 3_000,
        "the title holding an unknown copy is visited despite its recent check"
    );
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 101).await > 3_000,
        "the rest of the budget still goes to the stalest title"
    );
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 202).await,
        2_000,
        "over budget this tick"
    );
}

#[tokio::test]
async fn with_no_budget_every_title_is_visited() {
    let store = mem_store().await;
    for id in [101u64, 202, 303] {
        let mut req = movie_req();
        req.tmdb_id = id;
        req.metadata.external_id = Some(format!("tmdb:{id}"));
        store
            .put_read(
                format!("h{id}"),
                TitleCopy {
                    request: req,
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
            .set_upgrade_checked(&MediaType::Movie, id, id)
            .await
            .unwrap();
    }
    let scraper = Arc::new(MockScraper::default());
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["h101", "h202", "h303"]),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let mut config = (*app.config.get()).clone();
    config.upgrade.budget_per_tick = None;
    app.config.set(config);

    run_upgrade_once(&app).await;

    for id in [101u64, 202, 303] {
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, id).await > 1_000,
            "tmdb {id} is visited: with no budget a pass covers the whole library"
        );
    }
}

#[test]
fn upgrade_batch_puts_titles_needing_attention_first_and_never_starves_the_rest() {
    use Attention::{None as Rest, Unchecked, WrongSound};
    // (last_checked, attention, title)
    let queue = || {
        vec![
            (5, Unchecked, "a1"),
            (1, Rest, "r1"),
            (7, Unchecked, "a3"),
            (2, Rest, "r2"),
            (6, Unchecked, "a2"),
            (3, Rest, "r3"),
        ]
    };
    // No budget: every title, attention first, each group least recently checked first.
    assert_eq!(
        upgrade_batch(queue(), None),
        vec!["a1", "a2", "a3", "r1", "r2", "r3"]
    );
    // A budget covering the queue behaves the same.
    assert_eq!(upgrade_batch(queue(), Some(6)).len(), 6);
    // A smaller budget: half (rounded down) for the attention titles, the rest to whichever
    // remaining titles were checked least recently.
    assert_eq!(
        upgrade_batch(queue(), Some(4)),
        vec!["a1", "a2", "r1", "r2"]
    );
    assert_eq!(
        upgrade_batch(queue(), Some(5)),
        vec!["a1", "a2", "r1", "r2", "r3"]
    );
    // A budget of 1 has no attention share: plain least-recently-checked rotation.
    assert_eq!(upgrade_batch(queue(), Some(1)), vec!["r1"]);
    // When every other title has had its turn, attention titles fill the remaining budget.
    let few = vec![
        (9, Rest, "r1"),
        (5, Unchecked, "a1"),
        (6, Unchecked, "a2"),
        (7, Unchecked, "a3"),
    ];
    assert_eq!(upgrade_batch(few, Some(3)), vec!["a1", "a2", "a3"]);
    // Equal cursors keep the queue's own order.
    let tied = vec![(0, Rest, "x"), (0, Rest, "y"), (0, Unchecked, "z")];
    assert_eq!(upgrade_batch(tied, None), vec!["z", "x", "y"]);
    // Titles with the wrong sound go before the other attention titles, and take the reserved
    // half first, however recently they were checked.
    let wrong = || {
        let mut queue = queue();
        queue.extend([(9, WrongSound, "w2"), (8, WrongSound, "w1")]);
        queue
    };
    assert_eq!(
        upgrade_batch(wrong(), None),
        vec!["w1", "w2", "a1", "a2", "a3", "r1", "r2", "r3"]
    );
    assert_eq!(
        upgrade_batch(wrong(), Some(6)),
        vec!["w1", "w2", "a1", "r1", "r2", "r3"]
    );
    assert_eq!(
        upgrade_batch(wrong(), Some(3)),
        vec!["w1", "r1", "r2"],
        "the others keep their half"
    );
}

#[test]
fn needs_attention_flags_settled_copies_of_unknown_or_unchecked_quality() {
    let rec = |status: OwnedStatus, quality: Option<QualitySummary>| TitleCopy {
        request: movie_req(),
        origin: Origin::AddedDirectly,
        added_at: 1,
        status,
        provides: vec![],
        quality,
    };
    let q = |resolution: u16, source_tier: i64, unverified: bool| QualitySummary {
        cached: true,
        source_tier,
        resolution,
        unverified,
        ..Default::default()
    };
    let good = rec(OwnedStatus::Verified, Some(q(1080, 3_000, false)));
    assert!(!needs_attention([&good]));
    for odd in [
        rec(OwnedStatus::Verified, None),
        rec(OwnedStatus::Verified, Some(q(0, 3_000, false))),
        rec(OwnedStatus::Verified, Some(q(1080, 0, false))),
        rec(OwnedStatus::Verified, Some(q(1080, 3_000, true))),
    ] {
        assert!(needs_attention([&good, &odd]), "{:?}", odd.quality);
    }
    // Above the ceiling an untagged source is unknown too, and a known one is not (rule 26 of
    // the points design).
    let over = |tier| rec(OwnedStatus::Verified, Some(q(2160, tier, false)));
    assert!(needs_attention([&over(0)]));
    assert!(!needs_attention([&over(3_000)]));
    // An unsettled (Pending) copy is left to `observe`.
    let pending = rec(OwnedStatus::Pending, None);
    assert!(!needs_attention([&pending]));
}

/// A scraper that answers as `inner` and, the first time it is asked, sets the configuration
/// in `save`: an admin's save landing in the middle of an upgrade pass.
struct SavesDuringThePass {
    inner: MockScraper,
    save: std::sync::Mutex<Option<(crate::config::ConfigHandle, Config)>>,
}

#[async_trait]
impl Scraper for SavesDuringThePass {
    async fn find(
        &self,
        imdb_id: &str,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
        if let Some((handle, config)) = self.save.lock().unwrap().take() {
            handle.set(config);
        }
        self.inner.find(imdb_id, kind, season, episode).await
    }
}

/// Review focus 3: a pass keeps the configuration it started with to its end. The movie owned at
/// 2160p, which is allowed, has a cached 1080p release of fewer points when the pass starts; a
/// save of "Never" on 2160p while the pass scrapes changes nothing in that pass. The next pass
/// starts with the save, and replaces the copy.
#[tokio::test]
async fn an_upgrade_pass_keeps_one_configuration_from_start_to_end() {
    let h = harness_with_owned_movie_2160_and_1080_candidate().await;
    let scraper = Arc::new(SavesDuringThePass {
        inner: MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        },
        save: std::sync::Mutex::new(None),
    });
    let app = app_with(scraper.clone(), h.app.provider.clone(), h.app.store.clone());
    allow_2160p(&app);
    let mut ruled_out = (*app.config.get()).clone();
    ruled_out.acquisition.prefs.points.p2160.never = true;
    *scraper.save.lock().unwrap() = Some((app.config.clone(), ruled_out));
    let served = || async {
        app.store
            .get_selection(movie_slot(h.tmdb))
            .await
            .unwrap()
            .hash
    };

    run_upgrade_once(&app).await;
    assert!(
        app.config.get().acquisition.prefs.points.p2160.never,
        "the save landed during the pass"
    );
    assert!(
        app.store
            .get_owned(h.owned_2160_hash.clone())
            .await
            .is_some(),
        "the pass kept the points it started with"
    );
    assert_eq!(served().await, h.owned_2160_hash);
    assert_eq!(scraper.inner.call_count(), 1);

    run_upgrade_once(&app).await;
    assert!(
        app.store
            .get_owned(h.owned_2160_hash.clone())
            .await
            .is_none(),
        "the next pass started with 2160p ruled out"
    );
    assert_eq!(served().await, h.cand_1080_hash);
}

/// TorBox at its active-download limit queues every add (its client deletes the queued entry and
/// reports the provider busy). The first staging add that meets it ends the pass: the next movie
/// is not staged, and neither title's cursor is stamped, so both are reconsidered next pass.
#[tokio::test]
async fn a_busy_provider_ends_the_upgrade_pass() {
    let store = mem_store().await;
    let listing = vec![
        put_movie_copy(&store, 27205, "tt1", "hold").await,
        put_movie_copy(&store, 27206, "tt2", "hold2").await,
    ];
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        add_magnet_busy: true,
        added: added.clone(),
        ..staging_mock(listing, remux_info())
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
    assert_eq!(
        added.lock().unwrap().len(),
        1,
        "one add met the busy provider"
    );
    for tmdb_id in [27205, 27206] {
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, tmdb_id).await,
            0,
            "tmdb {tmdb_id}'s cursor is unstamped"
        );
    }
}

/// The same for a show: once an episode's staging add finds the provider busy, no other
/// episode is staged and consolidation adds no pack.
#[tokio::test]
async fn a_busy_provider_ends_a_show_visit() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let single = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01E01.1080p.BluRay.REMUX.x265\nRD+".into(),
        info_hash: "hsingle".into(),
        file_idx: Some(0),
        file_name: Some("S.2019.S01E01.1080p.BluRay.REMUX.x265.mkv".into()),
    };
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet_busy: true,
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![single, season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    run_upgrade_once_with(
        &app,
        |_, _| async { panic!("no language backfill: every record has its languages") },
        |_| async {
            crate::tasks::AiredEpisodes {
                pairs: vec![(1, 1), (1, 2)],
                complete: true,
                absent_seasons: Vec::new(),
                complete_for_the_plan: true,
            }
        },
    )
    .await;
    assert_eq!(*added.lock().unwrap(), vec!["hsingle".to_string()]);
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
        0
    );
}

/// A show visited through the real pass: its singleton is upgraded, the cursor is stamped, and
/// a show no longer holding scattered singles never asks for its aired set.
#[tokio::test]
async fn a_show_is_visited_through_the_upgrade_pass() {
    let h = show_harness_singleton_720_ep().await;
    let calls = Arc::new(AtomicUsize::new(0));
    run_upgrade_once_with(
        &h.app,
        canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
        canned_aired(&[(1, 1)], calls.clone()),
    )
    .await;
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash
    );
    assert!(
        h.app
            .store
            .get_upgrade_checked(&MediaType::Show, SHOW_TMDB)
            .await
            > 0,
        "evaluated: the cursor advances"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no scatter: no aired lookup"
    );
}

// ── presence: only owned copies still in the account are upgraded ──────────────────────

/// A cached WEB 1080p movie copy `hold` whose torrent the provider account no longer lists (the
/// user deleted it): its record stays until the mirror reaper or the lifecycle drops it, but
/// the upgrade pass must not add a better release back for it. Nothing is staged or deleted,
/// and the title counts as visited. The control (the copy listed) upgrades as before.
#[tokio::test]
async fn the_upgrade_pass_leaves_a_title_whose_copies_left_the_account() {
    for listed in [false, true] {
        let store = mem_store().await;
        store
            .put_read(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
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
        let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        if !listed {
            app.provider = Arc::new(MockProvider {
                torrents: listing_of(&["hother"]),
                added: added.clone(),
                deleted: deleted.clone(),
                ..Default::default()
            });
        }
        run_upgrade_once(&app).await;
        if listed {
            assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hnew"
            );
        } else {
            assert!(added.lock().unwrap().is_empty(), "nothing staged");
            assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
            assert!(store.get_owned("hold".into()).await.is_some());
            assert!(store.get_owned("hnew".into()).await.is_none());
            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hold"
            );
            assert!(
                store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
                "visited: cursor stamped"
            );
        }
    }
}

/// A title with one copy present and one gone from the account: the pass baselines and prunes
/// among the present copy only, and never stages the gone copy's hash again, even when it is
/// the best release on offer. Its record is left for the reaper and the reconciler.
#[tokio::test]
async fn the_upgrade_pass_never_adds_back_a_copy_that_left_the_account() {
    let store = mem_store().await;
    // `hgone` (a REMUX) was deleted from the account; `hold` (WEB) is still there.
    for (hash, q) in [
        ("hold", q1080_web()),
        (
            "hgone",
            QualitySummary {
                source_tier: 8_000,
                ..q1080_web()
            },
        ),
    ] {
        store
            .put_read(
                hash.into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q),
                },
            )
            .await
            .unwrap();
    }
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
    let gone_remux = RawCandidate {
        info_hash: "hgone".into(),
        ..remux_candidate()
    };
    let (app, added, deleted) = unknown_movie_app(&store, vec![gone_remux]);
    run_upgrade_once(&app).await;
    assert!(
        added.lock().unwrap().is_empty(),
        "the gone copy is not added back: {:?}",
        added.lock().unwrap()
    );
    assert!(deleted.lock().unwrap().is_empty());
    assert!(
        store.get_owned("hgone".into()).await.is_some(),
        "left to the reaper"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );

    // A better release that was never owned upgrades the present copy and prunes only it.
    let store = mem_store().await;
    for (hash, q) in [("hold", q1080_web()), ("hgone", q1080_web())] {
        store
            .put_read(
                hash.into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q),
                },
            )
            .await
            .unwrap();
    }
    cache_one_feature(&store, "told", "hold").await;
    let (app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
    run_upgrade_once(&app).await;
    assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
    assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
    assert!(store.get_owned("hold".into()).await.is_none());
    assert!(
        store.get_owned("hgone".into()).await.is_some(),
        "an absent record is left to the reaper and the reconciler"
    );
}

/// A show singleton whose torrent left the account is not upgraded (the episode's copy is gone;
/// the reconciler re-acquires it if someone still wants it).
#[tokio::test]
async fn the_upgrade_pass_leaves_a_show_episode_whose_copy_left_the_account() {
    for listed in [false, true] {
        let mut h = show_harness_singleton_720_ep().await;
        if !listed {
            h.app.provider = Arc::new(MockProvider {
                torrents: listing_of(&["hother"]),
                added: h.added.clone(),
                deleted: h.deleted.clone(),
                ..Default::default()
            });
        }
        run_upgrade_once_with(
            &h.app,
            canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
            |_| async { crate::tasks::AiredEpisodes::default() },
        )
        .await;
        let slot = h
            .app
            .store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap();
        if listed {
            assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
            assert_eq!(slot.hash, h.cand_1080_hash);
        } else {
            assert!(h.added.lock().unwrap().is_empty(), "nothing staged");
            assert!(h.deleted.lock().unwrap().is_empty(), "nothing deleted");
            assert_eq!(slot.hash, h.old_720_hash);
        }
    }
}

/// A wholesale-empty listing while listings are cached can't tell a present copy from a
/// gone one: the pass does nothing and leaves every cursor as it was. So does a failed listing.
#[tokio::test]
async fn the_upgrade_pass_does_nothing_on_a_suspect_or_failed_listing() {
    for fail in [false, true] {
        let store = mem_store().await;
        store
            .put_read(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web()),
                },
            )
            .await
            .unwrap();
        store
            .put_matches(vec![(
                "told".into(),
                TorrentInfo {
                    id: "told".into(),
                    hash: "hold".into(),
                    ..Default::default()
                },
                movie_meta(),
            )])
            .await
            .unwrap();
        let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        app.provider = Arc::new(MockProvider {
            fail_get_torrents: fail,
            added: added.clone(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        run_upgrade_once(&app).await;
        assert!(
            added.lock().unwrap().is_empty(),
            "fail={fail}: nothing staged"
        );
        assert!(deleted.lock().unwrap().is_empty());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "fail={fail}: cursor unchanged"
        );
    }
}

// ── presence re-checked against the swap's own listing ──────────────────────────────────

/// A film whose only copy the user deletes after the pass's listing, before the pass reaches
/// it: the staged better release is rolled back (deleted, no record, no authoritative id), the
/// slot and the gone copy's record are left as they were, and the title counts as visited.
#[tokio::test]
async fn a_movie_copy_deleted_during_the_pass_is_not_upgraded_back() {
    let store = mem_store().await;
    put_movie_copy(&store, 27205, "tt1", "hold").await;
    let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
    app.provider = DeletedDuringPass::wrap(app.provider.clone(), &["hold"]);

    run_upgrade_once(&app).await;

    assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
    assert_eq!(
        *deleted.lock().unwrap(),
        vec!["tnew".to_string()],
        "the staged release is rolled back"
    );
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert!(store.authoritative_meta("hnew".into()).await.is_none());
    assert!(store.all_staging_intents().await.is_empty());
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "the slot is left as it was"
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "left to the reaper and the reconciler"
    );
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
        "evaluated: cursor stamped"
    );
}

/// The show-episode form of the above: the singleton's swap is rolled back and the show is
/// still counted as visited (the rollback is not a deferral).
#[tokio::test]
async fn a_show_episode_deleted_during_the_pass_is_not_upgraded_back() {
    let mut h = show_harness_singleton_720_ep().await;
    h.app.provider = DeletedDuringPass::wrap(h.app.provider.clone(), &["e720"]);

    run_upgrade_once_with(
        &h.app,
        canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
        |_| async { crate::tasks::AiredEpisodes::default() },
    )
    .await;

    let store = &h.app.store;
    assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
    assert_eq!(*h.deleted.lock().unwrap(), vec!["tep1080".to_string()]);
    assert!(store.get_owned(h.cand_1080_hash.clone()).await.is_none());
    assert!(store
        .authoritative_meta(h.cand_1080_hash.clone())
        .await
        .is_none());
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash
    );
    assert!(store.get_owned(h.old_720_hash.clone()).await.is_some());
    assert!(
        store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await > 0,
        "evaluated: cursor stamped"
    );
}

/// Own a movie copy `h<tmdb_id><suffix>` of `tmdb_id` at `quality`.
async fn put_film(store: &Store, tmdb_id: u64, suffix: &str, quality: QualitySummary) {
    let mut req = movie_req_for(tmdb_id, &format!("tt{tmdb_id}"));
    req.metadata.external_id = Some(format!("tmdb:{tmdb_id}"));
    store
        .put_read(
            format!("h{tmdb_id}{suffix}"),
            TitleCopy {
                request: req,
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: Some(quality),
            },
        )
        .await
        .unwrap();
}

// ── the queue counts only copies still in the account ────────────────────────────────────

/// An app over `store` whose account lists `listed`, scraping nothing, with `budget`.
/// Until first-start setup is finished the pass does nothing at all: not even the provider
/// listing is fetched. Once it is finished, the same app's pass lists the provider.
#[tokio::test]
async fn the_upgrade_pass_does_nothing_before_setup_is_finished() {
    let store = Store::in_memory();
    let listings = Arc::new(AtomicUsize::new(0));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        get_torrents_calls: listings.clone(),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());

    run_upgrade_once(&app).await;
    assert_eq!(listings.load(Ordering::SeqCst), 0);

    crate::tasks::test_support::finish_setup(&store).await;
    run_upgrade_once(&app).await;
    assert_eq!(listings.load(Ordering::SeqCst), 1);
}

fn budget_app(store: &Store, listed: &[&str], budget: u32) -> AppState {
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(listed),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    let mut config = (*app.config.get()).clone();
    config.upgrade.budget_per_tick = Some(budget);
    app.config.set(config);
    app
}

/// A title whose copies have all left the account is stamped and takes no budget slot: with a
/// budget of 1, the present title is visited even though the absent one was checked longer ago
/// (and holds a copy of unknown quality).
#[tokio::test]
async fn a_title_with_no_copy_left_takes_no_budget_slot() {
    let store = mem_store().await;
    let unknown = QualitySummary {
        resolution: 0,
        ..q1080_web()
    };
    put_film(&store, 101, "", unknown).await;
    put_film(&store, 202, "", q1080_web()).await;
    for (id, last) in [(101u64, 1_000u64), (202, 2_000)] {
        store
            .set_upgrade_checked(&MediaType::Movie, id, last)
            .await
            .unwrap();
    }
    let app = budget_app(&store, &["h202"], 1);

    run_upgrade_once(&app).await;

    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 202).await > 2_000,
        "the present title is visited"
    );
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 101).await > 1_000,
        "the absent title is stamped"
    );
}

/// A copy that has left the account doesn't make its title one needing attention: with a
/// budget of 2 (one slot for attention titles), the slot goes to the title whose PRESENT copy
/// is of unknown quality, not to a title whose only unknown copy is gone.
#[tokio::test]
async fn an_absent_copy_does_not_lift_a_title_into_the_attention_share() {
    let store = mem_store().await;
    let unknown = QualitySummary {
        resolution: 0,
        ..q1080_web()
    };
    put_film(&store, 101, "", q1080_web()).await;
    put_film(&store, 101, "b", unknown.clone()).await; // absent
    put_film(&store, 202, "", unknown).await;
    put_film(&store, 303, "", q1080_web()).await;
    for (id, last) in [(101u64, 1_000u64), (202, 2_000), (303, 500)] {
        store
            .set_upgrade_checked(&MediaType::Movie, id, last)
            .await
            .unwrap();
    }
    let app = budget_app(&store, &["h101", "h202", "h303"], 2);

    run_upgrade_once(&app).await;

    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 202).await > 2_000,
        "the title holding a present unknown copy takes the attention slot"
    );
    assert!(
        store.get_upgrade_checked(&MediaType::Movie, 303).await > 500,
        "the rest of the budget goes to the stalest title"
    );
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Movie, 101).await,
        1_000,
        "over budget this pass"
    );
}
