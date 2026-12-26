use super::*;
use crate::app_state::AppState;
use crate::languages::fixtures::reading;
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
use crate::release::RawCandidate;
use crate::scraper::MockScraper;
use crate::selection::served_quality;
use crate::store::fail_writes::{fail_after_arm_store, syncs_per_commit};
use crate::store::SelectionEntry;
use crate::upgrade::test_support::*;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

/// Finding JB2 of the final review (ruling 77 of the points plan): dedup removes the single that
/// held an episode's slot, and the slot goes with it. The pack that then holds the episode alone
/// was fetched by DMM, so the episode counts as served by it and is upgraded as if the slot had
/// been on the pack from the start.
#[tokio::test]
async fn an_episode_of_a_fetched_pack_whose_slot_went_with_a_single_is_upgraded() {
    for beside in [false, true] {
        let (hold, pack, reads) =
            Shelf::episodes(&[(E1, q1080_web(), english()), (E2, q1080_remux(), english())]);
        let files = pack.read_files().to_vec();
        let pack = crate::torrents::fixtures::fetched(&the_show(), vec![the_show()], files);
        let mut copies = vec![(hold, pack, reads)];
        if beside {
            copies.insert(0, single("hsingle", E1, q720_web(), english()));
        }
        let new = offer(episode_wanted(E1), "hnew", "1080p.BluRay.REMUX", english());
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        shelf.scan().await;
        let case = format!("beside a single: {beside}");
        let (holds, slots) = left_of(&shelf, &[E1, E2]).await;
        assert_eq!(holds, ["hold"], "{case}");
        let of_e1 = if beside { "nothing" } else { "hold" };
        assert_eq!(slots, [of_e1, "hold"], "{case}");
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "{case}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hnew", "{case}");
        the_next_day_changes_nothing(&shelf, &[E1, E2], &case).await;
    }
}

/// An episode held alone is replaced as a film is.
#[tokio::test]
async fn a_russian_episode_is_replaced_by_an_english_one_of_a_lower_resolution() {
    let new = offer(episode_wanted(E1), "hnew", "720p.WEB-DL", english());
    let copies = vec![Shelf::episodes(&[(E1, q1080_remux(), russian())])];
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "day {day}");
        assert_eq!(shelf.holds().await, ["hnew"], "day {day}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hnew", "day {day}");
    }
}

/// Ruling AK: the file of an episode, held alone or in a pack, read and found without the
/// wanted subtitles, whose search found nothing, is searched for again only after a week.
#[tokio::test]
async fn an_unchecked_episode_whose_search_found_nothing_waits_a_week() {
    let unchecked = || reading(&["eng"], &[]);
    let single = Shelf::episodes(&[(E1, q1080_web(), unchecked())]);
    let pack = Shelf::episodes(&[(E1, q720_web(), unchecked()), (E2, q1080_web(), english())]);
    for (copy, held) in [(single, "alone"), (pack, "in a pack")] {
        let failing = offer(episode_wanted(E1), "hbad", "1080p.WEB-DL", russian());
        let shelf = Shelf::with_slots(vec![copy], vec![failing]).await;
        let searches = async || {
            shelf.pass().await;
            let asked = shelf.asked();
            asked.iter().filter(|w| **w == episode_wanted(E1)).count()
        };
        assert_eq!(searches().await, 1, "{held}");
        assert_eq!(shelf.added(), ["hbad"], "{held}");
        assert!(
            shelf.searched(&Shelf::old_path(E1)).await.is_some(),
            "{held}"
        );
        assert_eq!(searches().await, 0, "{held}: the next day");
        shelf.searched_ago(&Shelf::old_path(E1), 7 * DAY).await;
        assert_eq!(searches().await, 1, "{held}: a week later");
    }
}

/// Ruling 119 of the points plan: a pack that holds a clip about an episode beside it is judged
/// by the episode, so a release is looked for when that is of a ruled-out kind or has the wrong
/// sound, though the clip is neither.
#[tokio::test]
async fn an_episode_beside_a_clip_about_it_is_replaced_for_what_it_is_itself() {
    for (case, quality, read) in [
        ("never", q2160_bluray(), english()),
        ("the wrong sound", q1080_web(), russian()),
    ] {
        let path = Shelf::old_path(E1);
        let clip = crate::torrents::FileRecord {
            bytes: 120_000_000,
            ..episode_file_of("S.S01E01.Inside.the.Episode.mkv", &[E1], q1080_web())
        };
        let files = vec![episode_file_of(&path, &[E1], quality), clip];
        let record = crate::torrents::fixtures::added_directly(vec![the_show()], files);
        let held = ("hold", record, vec![read, english()]);
        let new = offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", english());
        let shelf = Shelf::with_slots(vec![held], vec![new]).await;
        rule_out(&shelf, |p| p.p2160.never = true).await;
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "{case}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hnew", "{case}");
    }
}

#[tokio::test]
async fn episode_upgrade_record_write_failure_never_swaps_or_prunes() {
    // The per-episode stage's record write fails: no swap and no prune follow — the staged
    // torrent is deleted, and the old singleton keeps its record and slot.
    let (store, switch) = fail_after_arm_store();
    let h = show_harness_singleton_720_ep_in(store.clone(), false).await;
    // The staging intent (opened, then given the torrent id) and the probe's reading commit; the
    // record write fails.
    let per_commit = syncs_per_commit(&store, &switch).await;
    switch.arm_after(3, per_commit);
    let res = stage_episode_candidate(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &ep_record(1, 1, q720_web()).request,
        &release::parse(&ep_1080_web_candidate()),
        (1, 1),
        &|_| true,
        &mut std::collections::HashSet::new(),
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert_eq!(*h.deleted.lock().unwrap(), vec!["tep1080".to_string()]);
    switch.disarm();
    let store = switch.reopen();
    assert!(store.get_owned(h.old_720_hash.clone()).await.is_some());
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash
    );
}

/// Own S01E01 as a cached 2160p REMUX singleton (above the P1080 default ceiling — as if
/// acquired before the ceiling was lowered, or mirrored pre-existing); a cached within-ceiling
/// 1080p REMUX S01E01 is scrape-available as the replacement.
async fn show_harness_singleton_2160_ep() -> ShowUpgradeHarness {
    let store = mem_store().await;
    let old_hash = "e2160".to_string();
    store
        .put_read(old_hash.clone(), ep_record(1, 1, q2160_remux()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: old_hash.clone(),
                file_path: "old2160.mkv".into(),
            },
        )
        .await
        .unwrap();

    let cand = ep_1080_remux_candidate();
    let cand_hash = cand.info_hash.clone();
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "told2160".into(),
            hash: old_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet: Some(AddMagnetResponse {
            id: "tep1080d".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tep1080d".into(),
            hash: cand_hash.clone(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.REMUX.mkv".into(),
                bytes: 20_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/ep1080d".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/ep1080d".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    ShowUpgradeHarness {
        app,
        tmdb: SHOW_TMDB,
        group_hashes: vec![old_hash.clone()],
        old_720_hash: String::new(),
        cand_1080_hash: cand_hash,
        old_2160_hash: old_hash,
        pack_hash: String::new(),
        deleted,
        added,
    }
}

// ── per-episode upgrades, and packs on "Never" replaced whole ────────────────────────────
//
// These call `upgrade_show_episodes_and_packs` directly, to pin the episode/pack phases alone.
// The whole show visit (`try_upgrade_show`: these phases, then consolidation, with the aired
// lookup injected through `canned_aired`) is driven offline by the tests that use
// `show_upgrade_visit` (e.g. `pack_served_split_and_consolidation_converge`) or call
// `try_upgrade_show` themselves (e.g.
// `consolidation_after_an_episode_swap_sees_the_upgraded_episode`).

#[tokio::test]
async fn an_episode_slot_never_moves_below_the_within_ceiling_copy_it_serves() {
    // S01E01 is owned as an over-ceiling 2160p singleton, which "Never" rules out, and from a
    // 1080p pack with an untagged source, which the slot serves. With only a 720p single cached,
    // moving the slot would trade the served 1080p down.
    let store = mem_store().await;
    store
        .put_read("e2160".into(), ep_record(1, 1, q2160_remux()))
        .await
        .unwrap();
    let unknown_tier_1080 = crate::release::QualitySummary {
        source_tier: 0,
        ..q1080_web()
    };
    store
        .put_read(
            "p1080".into(),
            TitleCopy {
                provides: vec![(1, 1), (1, 2)],
                ..ep_record(1, 1, unknown_tier_1080)
            },
        )
        .await
        .unwrap();
    for e in [1, 2] {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: "p1080".into(),
                    file_path: format!("S.S01E0{e}.1080p.mkv"),
                },
            )
            .await
            .unwrap();
    }
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listed = |id: &str, hash: &str| Torrent {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![listed("t2160", "e2160"), listed("tp1080", "p1080")],
        add_magnet: Some(AddMagnetResponse {
            id: "tep720".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tep720".into(),
            hash: "hep720".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E01.720p.WEB-DL.mkv".into(),
                bytes: 1_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/ep720".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/ep720".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n720p".into(),
                description: "S.S01E01.720p.WEB-DL.x265\nRD+".into(),
                info_hash: "hep720".into(),
                file_idx: Some(0),
                file_name: Some("S.S01E01.720p.WEB-DL.mkv".into()),
            }],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    rule_out_2160p(&app);

    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["e2160".to_string(), "p1080".to_string()],
        Duration::ZERO,
    )
    .await;

    assert!(added.lock().unwrap().is_empty(), "{:?}", added.lock());
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "p1080"
    );
}

/// Finding 6 of the account move's review: a show visit searches once per episode it may
/// upgrade, so it checks for a waiting switch before each episode's search, and stops the show
/// work as a busy provider does.
#[tokio::test]
async fn a_show_visit_searches_no_further_episode_once_a_move_is_waiting() {
    let h = show_harness_singleton_720_ep().await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![ep_1080_web_candidate()],
        ..Default::default()
    });
    h.app.connections.scraper.set(Some(scraper.clone()));
    let (run, switching) = a_move_waits(&h.app).await;
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(pass.busy, "the show work stops as for a busy provider");
    assert!(scraper.asked().is_empty(), "no episode is searched");
    assert!(h.added.lock().unwrap().is_empty());
    drop(run);
    assert!(switching.await.unwrap());
}

#[tokio::test]
async fn duplicate_singletons_never_move_a_slot_off_a_copy_adopted_this_tick() {
    // Two owned singletons for S01E01: `a1080` (1080p WEB) and `b720` (720p, holding the slot).
    // `a1080`'s visit adopts the best candidate B (1080p BluRay x265) and repoints the slot to
    // it. `b720`'s visit must then baseline on B — what the slot now serves — so C (1080p BluRay
    // x264, which ranks just below B), which beats only `b720`, is never staged and the slot
    // stays on B.
    let store = mem_store().await;
    store
        .put_read("a1080".into(), ep_record(1, 1, q1080_web()))
        .await
        .unwrap();
    store
        .put_read("b720".into(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: "b720".into(),
                file_path: "b720.mkv".into(),
            },
        )
        .await
        .unwrap();
    let single = |hash: &str, tag: &str| {
        (
            RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: format!("S.S01E01.1080p.BluRay.{tag}\nRD+"),
                info_hash: hash.into(),
                file_idx: Some(0),
                file_name: Some(format!("S.S01E01.1080p.BluRay.{tag}.mkv")),
            },
            TorrentInfo {
                id: hash.into(),
                hash: hash.into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: format!("S.S01E01.1080p.BluRay.{tag}.mkv"),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/e1".into()],
                ..Default::default()
            },
        )
    };
    let (b, b_info) = single("hbx265", "x265");
    let (c, c_info) = single("hbx264", "x264");
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let qb = QualitySummary::of(&release::parse(&b));
    let qc = QualitySummary::of(&release::parse(&c));
    assert!(
        points::rank(Some(&qb), &prefs) > points::rank(Some(&qc), &prefs)
            && points::improvement(&qc, &qb, &prefs) == points::Improvement::None,
        "fixture: B ranks above C by less than the step"
    );
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            Torrent {
                id: "ta1080".into(),
                hash: "a1080".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "tb720".into(),
                hash: "b720".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ],
        torrent_info_by_id: [("hbx265".to_string(), b_info), ("hbx264".into(), c_info)]
            .into_iter()
            .collect(),
        resolved_url: Some("https://cdn/e1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![b, c],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["a1080".to_string(), "b720".to_string()],
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        added.lock().unwrap().clone(),
        vec!["hbx265".to_string()],
        "only B is staged; C never is"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hbx265",
        "the slot stays on the best copy"
    );
}

#[tokio::test]
async fn singleton_episode_upgrades_to_better_cached_release() {
    // Own S1E1 as a cached 720p singleton; a cached 1080p S1E1 is scrape-available; ceiling 1080.
    let h = show_harness_singleton_720_ep().await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    let sel = h
        .app
        .store
        .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
        .await
        .unwrap();
    assert_eq!(
        sel.hash, h.cand_1080_hash,
        "episode slot repointed to the 1080p release"
    );
    assert!(
        h.app
            .store
            .get_owned(h.old_720_hash.clone())
            .await
            .is_none(),
        "old singleton pruned"
    );
}

#[tokio::test]
async fn a_2160p_episode_goes_once_2160p_is_ruled_out() {
    // Own S1E1 cached 2160p singleton, with 2160p allowed; cached 1080p available.
    let h = show_harness_singleton_2160_ep().await;
    allow_2160p(&h.app);
    // 2160p has more points: kept.
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        h.app
            .store
            .get_owned(h.old_2160_hash.clone())
            .await
            .is_some(),
        "2160p is kept"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_2160_hash,
        "selection unchanged"
    );
    // "Never" on 2160p: replaced.
    rule_out_2160p(&h.app);
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        h.app
            .store
            .get_owned(h.old_2160_hash.clone())
            .await
            .is_none(),
        "flag on prunes 2160p"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash,
        "episode slot repointed to the within-ceiling replacement"
    );
}

#[tokio::test]
async fn a_singleton_s_upgrade_moves_no_slot_off_a_better_2160p_copy() {
    // Own a 720p singleton for S1E1 AND a 2160p pack that also provides S1E1, with the episode
    // slot pointing at the pack. A scraped 1080p release improves on the singleton and not on
    // the pack, whose file sets the bar by its points while 2160p is allowed (rule 26 of the
    // points design), so the slot stays on the pack until 2160p is ruled out.
    let store = mem_store().await;
    let (app, group_hashes, pack_hash, cand_hash) =
        a_singleton_beside_a_served_over_ceiling_pack(&store).await;
    allow_2160p(&app);

    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        pack_hash,
        "the per-episode swap must NOT repoint the slot off the served 2160p pack"
    );

    // "Never" on 2160p: the per-episode upgrade proceeds.
    rule_out_2160p(&app);
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        cand_hash,
        "the per-episode upgrade repoints the slot to the within-ceiling replacement"
    );
}

/// The per-episode staging head ([`stage_and_await_cached`]) never adopts a release the provider
/// still reports downloading: the candidate is deleted by its add id, never recorded, and the
/// owned singleton and its slot are kept.
#[tokio::test(start_paused = true)]
async fn an_episode_candidate_that_is_not_cached_is_discarded() {
    let h = show_harness_singleton_720_ep().await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "told720".into(),
            hash: h.old_720_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet: Some(AddMagnetResponse {
            id: "tep1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tep1080".into(),
            hash: h.cand_1080_hash.clone(),
            status: "downloading".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.WEB-DL.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/ep1080".into()),
        added: added.clone(),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = with_scraper_and_provider(&h.app, h.app.scraper.clone(), provider);
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(!pass.deferred && !pass.busy);
    assert_eq!(*added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
    assert_eq!(*deleted.lock().unwrap(), vec!["tep1080".to_string()]);
    assert!(app
        .store
        .get_owned(h.cand_1080_hash.clone())
        .await
        .is_none());
    assert!(app
        .store
        .authoritative_meta(h.cand_1080_hash.clone())
        .await
        .is_none());
    assert!(app.store.get_owned(h.old_720_hash.clone()).await.is_some());
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash
    );
    assert!(app.store.all_staging_intents().await.is_empty());
}

#[tokio::test]
async fn episode_upgrade_rejects_unverifiable_staged_candidate() {
    // Per-episode staging adopts only a probe `Pass`: a better 1080p single whose tracks can't be
    // checked leaves the 720p episode in place, unblacklisted.
    let h = show_harness_singleton_720_ep().await;
    let app = with_unverifiable_prober(&h.app);
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash,
        "episode slot must not move to an unverifiable release"
    );
    assert!(app.store.get_owned(h.old_720_hash.clone()).await.is_some());
    assert!(app
        .store
        .get_owned(h.cand_1080_hash.clone())
        .await
        .is_none());
    assert!(
        !app.store
            .is_blacklisted(MediaKind::Series, h.tmdb, h.cand_1080_hash.clone())
            .await
    );
    let d = h.deleted.lock().unwrap().clone();
    assert!(
        d.contains(&"tep1080".to_string()),
        "the staged torrent must be deleted: {d:?}"
    );
    assert!(
        !d.contains(&"told720".to_string()),
        "the current torrent must not be pruned: {d:?}"
    );
}

/// Only a read of a copy the episode swap changes holds it back: a read elsewhere doesn't.
#[tokio::test]
async fn a_read_of_another_torrent_does_not_defer_an_episode_swap() {
    let h = show_harness_singleton_720_ep().await;
    h.app.read_activity.touch("hsomeotherfilm").await;

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(60),
    )
    .await
    .deferred;

    assert!(!deferred);
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash
    );
}

#[tokio::test]
async fn a_read_of_the_episode_copy_defers_show_upgrade_leaving_state_unchanged() {
    // A singleton episode WITH a valid better cached candidate, but its copy is being read. The
    // per-episode read check must bail and SIGNAL deferral (`deferred`) so `try_upgrade_show`
    // returns `Deferred` and `run_upgrade_once` leaves the round-robin cursor unstamped —
    // nothing swapped/pruned. Asserted directly on the core `upgrade_show_episodes_and_packs`
    // (`deferred` + zero store mutations); the `try_upgrade_show` wrapper, whose
    // `if deferred { Err(Deferred) }` is straight-line logic over this flag, is covered offline
    // by the `canned_aired` tests (e.g. `a_show_being_read_skips_consolidation_and_defers`).
    let h = show_harness_singleton_720_ep().await;
    // A player is reading the episode copy the swap would replace (a 60s window then reports
    // it in use).
    h.app.read_activity.touch(&h.old_720_hash).await;

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(60),
    )
    .await
    .deferred;

    assert!(
        deferred,
        "a read of the episode copy must defer the per-episode phase (cursor left unstamped upstream)"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash,
        "selection unchanged while deferred"
    );
    assert!(
        h.app
            .store
            .get_owned(h.old_720_hash.clone())
            .await
            .is_some(),
        "old owned record still present (nothing pruned)"
    );
    assert!(
        h.app
            .store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .is_none(),
        "candidate not staged/recorded while deferred"
    );
}

/// Symmetric to the movie path's `movie_with_unknown_quality_is_upgraded_and_converges`: an owned
/// singleton episode of UNKNOWN quality — none recorded, or an untagged axis — is the lowest
/// quality, so a known cached candidate replaces it.
#[tokio::test]
async fn unknown_quality_singleton_episode_is_upgraded() {
    for current in [
        None,
        Some(QualitySummary {
            cached: true,
            source_tier: 0,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        }),
    ] {
        let h = show_harness_singleton_720_ep().await;
        let rec = TitleCopy {
            quality: current.clone(),
            ..ep_record(1, 1, q720_web())
        };
        h.app
            .store
            .put_read(h.old_720_hash.clone(), rec)
            .await
            .unwrap();
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash,
            "{current:?}: slot repointed to the known release"
        );
        assert!(
            h.app
                .store
                .get_owned(h.old_720_hash.clone())
                .await
                .is_none(),
            "{current:?}: unknown singleton pruned"
        );
    }
}

/// Phase (a) repoints the episode slot to what it adopts, so it must judge candidates against
/// what the slot SERVES, not only the singleton's own quality: a singleton (unknown, or a known
/// but worse one) whose episode is served by a better owned pack must not move the slot from the
/// pack to a candidate that beats the singleton but not the pack (here 1080p WEB over a 1080p
/// BluRay pack — a tier drop, plus an extra torrent).
#[tokio::test]
async fn singleton_upgrade_never_repoints_a_slot_served_by_a_better_pack() {
    for single in [None, Some(q720_web())] {
        let mut h = show_harness_singleton_720_ep().await;
        h.app
            .store
            .put_read(
                h.old_720_hash.clone(),
                TitleCopy {
                    quality: single.clone(),
                    ..ep_record(1, 1, q720_web())
                },
            )
            .await
            .unwrap();
        let pack = "pk".to_string();
        h.app
            .store
            .put_read(
                pack.clone(),
                TitleCopy {
                    provides: vec![(1, 1), (1, 2)],
                    ..ep_record(1, 1, q1080_bluray())
                },
            )
            .await
            .unwrap();
        h.app
            .store
            .put_selection(
                crate::store::episode_slot(h.tmdb, 1, 1),
                SelectionEntry {
                    hash: pack.clone(),
                    file_path: "S.S01E01.1080p.BluRay.mkv".into(),
                },
            )
            .await
            .unwrap();
        h.group_hashes = vec![h.old_720_hash.clone(), pack.clone()];
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            pack,
            "{single:?}: the slot stays on the better pack"
        );
        assert!(
            h.added.lock().unwrap().is_empty(),
            "{single:?}: nothing staged — the candidate is no better than what is served"
        );

        // Control: a candidate that beats the pack too (1080p REMUX) is still adopted.
        let remux = ep_1080_remux_candidate();
        let mut info = staged_movie_info(&remux.info_hash, "S.S01E01.1080p.REMUX.mkv");
        info.links = vec!["https://cdn/ep1080".into()];
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux.clone()],
                ..Default::default()
            }),
            Arc::new(staging_mock(listing_of(&[h.old_720_hash.as_str()]), info)),
            h.app.store.clone(),
        );
        assert!(
            !upgrade_show_episodes_and_packs(
                &UpgradePass::new(&app),
                h.tmdb,
                &h.group_hashes,
                Duration::from_secs(0)
            )
            .await
            .deferred
        );
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            remux.info_hash,
            "{single:?}: a candidate better than the served pack is adopted"
        );
    }
}

/// Rule 24 of the releases design in phase (a): a copy turned away for the episode it serves
/// sets no bar. The better pack serving (1, 1) is turned away for it, so the 1080p WEB single
/// that beats only the 720p singleton is adopted and takes the slot.
#[tokio::test]
async fn a_slot_served_by_a_copy_turned_away_for_it_sets_no_bar_for_an_episode() {
    let mut h = show_harness_singleton_720_ep().await;
    let pack = "pk".to_string();
    h.app
        .store
        .put_read(
            pack.clone(),
            TitleCopy {
                provides: vec![(1, 1), (1, 2)],
                ..ep_record(1, 1, q1080_bluray())
            },
        )
        .await
        .unwrap();
    h.app
        .store
        .put_selection(
            crate::store::episode_slot(h.tmdb, 1, 1),
            SelectionEntry {
                hash: pack.clone(),
                file_path: "S.S01E01.1080p.BluRay.mkv".into(),
            },
        )
        .await
        .unwrap();
    turn_away(
        &h.app.store,
        &pack,
        crate::turned_away::fixtures::episode(h.tmdb, 1, 1),
    )
    .await;
    h.group_hashes = vec![h.old_720_hash.clone(), pack.clone()];
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(!pass.deferred);
    assert_eq!(*h.added.lock().unwrap(), [h.cand_1080_hash.clone()]);
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash,
        "the slot moves off the copy turned away for it"
    );
}

/// Rule 24 in phase (a): a singleton turned away for its episode, which no other copy serves,
/// sets no bar and is not upgraded either. The episode counts as missing, and the episode
/// monitor fetches it, as the reconcile job fetches a film whose every copy is turned away.
#[tokio::test]
async fn an_episode_only_a_turned_away_singleton_serves_is_left_to_the_episode_monitor() {
    let h = show_harness_singleton_720_ep().await;
    turn_away(
        &h.app.store,
        &h.old_720_hash,
        crate::turned_away::fixtures::episode(h.tmdb, 1, 1),
    )
    .await;
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(!pass.deferred);
    assert!(h.added.lock().unwrap().is_empty(), "nothing staged");
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash
    );
}

/// Rule 24 in phase (a): when the singleton is turned away for its episode and the copy the
/// slot names cannot be read as a copy of the show, nothing sets a bar, so the episode is left
/// to the episode monitor. An unknown bar would let any known candidate move the slot off a
/// copy that may well be better.
#[tokio::test]
async fn a_turned_away_singleton_beside_a_slot_copy_that_cannot_be_read_sets_no_bar() {
    let mut h = show_harness_singleton_720_ep().await;
    let unread = "gone".to_string();
    h.app
        .store
        .put_selection(
            crate::store::episode_slot(h.tmdb, 1, 1),
            SelectionEntry {
                hash: unread.clone(),
                file_path: "S.S01E01.2160p.REMUX.mkv".into(),
            },
        )
        .await
        .unwrap();
    turn_away(
        &h.app.store,
        &h.old_720_hash,
        crate::turned_away::fixtures::episode(h.tmdb, 1, 1),
    )
    .await;
    h.group_hashes = vec![h.old_720_hash.clone(), unread.clone()];
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(!pass.deferred);
    assert!(h.added.lock().unwrap().is_empty(), "nothing staged");
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        unread,
        "the slot stays where it is"
    );
}

/// Owns S1E1 as a cached 720p singleton; the scrape's top-scored candidate resolves to a pack
/// whose files are S01E02 only (lacks the target episode E1 → `NoChange`), and the next-best is
/// a clean S01E01 1080p release. The per-episode loop must fall through the wrong candidate and
/// adopt the good one within the same tick.
#[tokio::test]
async fn episode_upgrade_falls_through_missing_episode_to_next_candidate() {
    let store = mem_store().await;
    let old = "eold720".to_string();
    store
        .put_read(old.clone(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: old.clone(),
                file_path: "old.S01E01.720p.mkv".into(),
            },
        )
        .await
        .unwrap();

    let wrong = RawCandidate {
        name: "Show.S01E02.1080p.REMUX".into(),
        description: "REMUX\nRD+".into(),
        info_hash: "hwrong".into(),
        file_idx: None,
        file_name: None,
    }; // higher score, wrong episode
    let good = RawCandidate {
        name: "Show.S01E01.1080p.WEB".into(),
        description: "WEB\nRD+".into(),
        info_hash: "hgood".into(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![wrong.clone(), good.clone()],
        ..Default::default()
    });

    let mut by_id = std::collections::HashMap::new();
    by_id.insert(
        "hwrong".to_string(),
        TorrentInfo {
            id: "hwrong".into(),
            hash: "hwrong".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Show.S01E02.1080p.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/w0".into()],
            ..Default::default()
        },
    );
    by_id.insert(
        "hgood".to_string(),
        TorrentInfo {
            id: "hgood".into(),
            hash: "hgood".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Show.S01E01.1080p.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/g0".into()],
            ..Default::default()
        },
    );

    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "eold720".into(),
            hash: old.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        torrent_info_by_id: by_id,
        resolved_url: Some("https://cdn/g0".into()),
        deleted: Arc::new(std::sync::Mutex::new(Vec::new())),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        std::slice::from_ref(&old),
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred, "adopting a candidate is not a deferral");
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hgood",
        "episode slot repointed to the correct-episode candidate"
    );
    assert!(
        app.store.get_owned("eold720".into()).await.is_none(),
        "old singleton pruned"
    );
}

#[tokio::test]
async fn per_episode_upgrade_rejects_multi_episode_pack() {
    // A per-episode upgrade must NOT adopt a single-season MULTI-episode pack that merely
    // CONTAINS the target episode: it would be recorded with provides=[(season, episode)] —
    // truncating the pack's real episode set, hiding its other episodes (re-acquired as
    // duplicate singletons) and reintroducing the season-pack churn `provides` prevents. The
    // pack is left to the consolidation path; the per-episode slot must stay unchanged.
    let store = mem_store().await;
    let old = "eold720".to_string();
    store
        .put_read(old.clone(), ep_record(1, 5, q720_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 5),
            SelectionEntry {
                hash: old.clone(),
                file_path: "old.S01E05.720p.mkv".into(),
            },
        )
        .await
        .unwrap();

    // The ONLY candidate is a single-season 1080p pack that contains E05 AND E06 (higher score
    // than the owned 720p). Before the fix it was adopted with a truncated provides=[(1,5)].
    let pack = RawCandidate {
        name: "Show.S01.1080p.WEB".into(),
        description: "WEB\nRD+".into(),
        info_hash: "hpack".into(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![pack.clone()],
        ..Default::default()
    });

    let mut by_id = std::collections::HashMap::new();
    by_id.insert(
        "hpack".to_string(),
        TorrentInfo {
            id: "hpack".into(),
            hash: "hpack".into(),
            status: "downloaded".into(),
            files: vec![
                TorrentFile {
                    id: 0,
                    path: "Show.S01E05.1080p.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 1,
                    path: "Show.S01E06.1080p.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                },
            ],
            links: vec!["https://cdn/p0".into(), "https://cdn/p1".into()],
            ..Default::default()
        },
    );

    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "eold720".into(),
            hash: old.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        torrent_info_by_id: by_id,
        resolved_url: Some("https://cdn/p0".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        std::slice::from_ref(&old),
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred, "rejecting a pack is not a deferral");
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 5))
            .await
            .unwrap()
            .hash,
        old,
        "E05 slot must stay on the singleton; a multi-episode pack is not a per-episode candidate"
    );
    assert!(
        app.store.get_owned("hpack".into()).await.is_none(),
        "multi-episode pack must not be adopted (would truncate provides to [(1,5)])"
    );
    assert!(
        app.store.get_owned("eold720".into()).await.is_some(),
        "old singleton kept — nothing better was adopted"
    );
}

#[tokio::test]
async fn per_episode_upgrade_propagates_apply_upgrade_defer() {
    // The per-episode loop once discarded apply_upgrade's result. If the prune listing is
    // unavailable (or a copy the swap changes starts being read) AFTER staging, apply_upgrade
    // rolls back and returns Deferred — the loop must PROPAGATE that (`deferred` → round-robin
    // cursor left unstamped, reconsidered next tick), not swallow it and log a false
    // "swapped". Force the deferral deterministically via a listing-fetch failure (fetched
    // only after staging).
    let store = mem_store().await;
    let old = "e1old720".to_string();
    store
        .put_read(old.clone(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: old.clone(),
                file_path: "old.S01E01.720p.mkv".into(),
            },
        )
        .await
        .unwrap();

    let cand = RawCandidate {
        name: "Show.S01E01.1080p.WEB".into(),
        description: "WEB\nRD+".into(),
        info_hash: "hnew1080".into(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        // Call 1 = the pre-add presence check; call 2 = the post-stage prune listing → fail it
        // there, so apply_upgrade defers.
        fail_get_torrents_after: Some(1),
        add_magnet: Some(AddMagnetResponse {
            id: "tnew1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tnew1080".into(),
            hash: "hnew1080".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Show.S01E01.1080p.mkv".into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/n0".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/n0".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        std::slice::from_ref(&old),
        Duration::from_secs(0),
    )
    .await
    .deferred;

    assert!(
        deferred,
        "apply_upgrade Deferred on the per-episode path must propagate (cursor left unstamped)"
    );
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        old,
        "selection unchanged after apply_upgrade rollback"
    );
    assert!(
        app.store.get_owned("e1old720".into()).await.is_some(),
        "old singleton kept"
    );
    assert!(
        app.store.get_owned("hnew1080".into()).await.is_none(),
        "staged candidate not recorded (rolled back)"
    );
    assert!(
        deleted.lock().unwrap().contains(&"tnew1080".to_string()),
        "staged torrent dropped on rollback"
    );
}

/// Rule 12 of the episode numbering design: no prune of the upgrade removes a copy that lost
/// its episodes. Phase (a) swaps E01 to a better single and prunes the singleton it replaced;
/// the copy of the show that holds no episode counts among E01's copies, and stays.
#[tokio::test]
async fn a_per_episode_swap_keeps_a_copy_that_lost_its_episodes() {
    let h = show_harness_singleton_720_ep().await;
    let single = singleton_720(
        Origin::Fetched,
        "S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv",
        false,
    );
    put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
    put_read_torrent(&h.app.store, "tlost", "hlost", &lost_its_episodes()).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    let e1 = crate::store::episode_slot(h.tmdb, 1, 1);
    let served = h.app.store.get_selection(e1).await.unwrap().hash;
    assert_eq!(served, h.cand_1080_hash);
    assert!(h
        .app
        .store
        .get_torrent(h.old_720_hash.clone())
        .await
        .is_none());
    assert_eq!(
        h.app.store.get_torrent("hlost".into()).await,
        Some(lost_its_episodes())
    );
}

/// A torrent DMM fetched for [`OTHER_SHOW`] that holds that show's S01E01 and S01E02 at 2160p
/// and a 2160p file beside [`SHOW_TMDB`], with no episode of it read.
fn torrent_beside_the_show() -> crate::torrents::TorrentRecord {
    crate::torrents::fixtures::fetched(
        &held_other_show(),
        vec![held_other_show(), held_show()],
        vec![
            on_episode(
                "R/T.S01E01.2160p.mkv",
                OTHER_SHOW,
                (1, 1),
                Some(q2160_remux()),
            ),
            on_episode(
                "R/T.S01E02.2160p.mkv",
                OTHER_SHOW,
                (1, 2),
                Some(q2160_remux()),
            ),
            crate::torrents::FileRecord {
                quality: Some(q2160_remux()),
                ..beside_the_show("R/S.Special.2160p.mkv")
            },
        ],
    )
}

/// Rule 42: a torrent whose files sit beside a show, with no episode read from any of them,
/// supplies that show at unknown coverage. No phase of the show's visit replaces or prunes it,
/// and while the show is kept it stays when another title it holds is upgraded. Here DMM
/// fetched it for another show, whose season it holds at 2160p, on "Never". With the show on a
/// list, the other show's visit leaves the torrent as it is; with the show only come along and
/// listed by nobody, it replaces the other show's episodes and prunes the torrent. Consolidation
/// of the show does not supersede it either, even when nothing else would keep it.
#[tokio::test]
async fn a_torrent_whose_files_sit_beside_the_show_is_never_upgraded_or_pruned() {
    for listed in [true, false] {
        let store = mem_store().await;
        let beside = torrent_beside_the_show();
        store
            .put_placed("hbeside".into(), beside.clone())
            .await
            .unwrap();
        for e in 1..=2u32 {
            store
                .put_selection(
                    crate::store::episode_slot(OTHER_SHOW, 1, e),
                    SelectionEntry {
                        hash: "hbeside".into(),
                        file_path: format!("R/T.S01E{e:02}.2160p.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        if listed {
            list_title(&store, MediaType::Show, SHOW_TMDB).await;
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let new_pack = TorrentInfo {
            id: "tpack1080".into(),
            hash: "hpack1080".into(),
            status: "downloaded".into(),
            files: (0..2u32)
                .map(|i| TorrentFile {
                    id: i,
                    path: format!("T.S01E{:02}.1080p.BluRay.mkv", i + 1),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: vec!["https://cdn/np1".into(), "https://cdn/np2".into()],
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("tbeside", "hbeside")],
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
        let scraper = Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "T.2019.S01.1080p.BluRay.x265\nRD+".into(),
                info_hash: "hpack1080".into(),
                file_idx: None,
                file_name: None,
            }],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        pick_what_is_served(&store).await;

        // The show's own visit: the torrent supplies it at unknown coverage, so no phase
        // stages anything for it or prunes it.
        let r = try_upgrade_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["hbeside".to_string()],
            &[],
            Duration::ZERO,
            &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
        assert!(r.is_ok(), "listed={listed}: {r:?}");
        assert!(
            added.lock().unwrap().is_empty(),
            "listed={listed}: nothing is staged for the show: {:?}",
            added.lock().unwrap()
        );
        assert!(deleted.lock().unwrap().is_empty(), "listed={listed}");
        assert_eq!(
            store.get_torrent("hbeside".into()).await.as_ref(),
            Some(&beside),
            "listed={listed}"
        );

        // The other show's visit, whose picked pack the torrent is.
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            OTHER_SHOW,
            &["hbeside".to_string()],
            Duration::ZERO,
        )
        .await;
        let e1 = store
            .get_selection(crate::store::episode_slot(OTHER_SHOW, 1, 1))
            .await
            .unwrap()
            .hash;
        if listed {
            assert!(
                added.lock().unwrap().is_empty(),
                "a torrent the kept show needs is not corrected"
            );
            assert_eq!(e1, "hbeside");
            assert_eq!(store.get_torrent("hbeside".into()).await, Some(beside));
            assert!(deleted.lock().unwrap().is_empty());
        } else {
            assert_eq!(e1, "hpack1080", "the other show is corrected");
            assert!(store.get_torrent("hbeside".into()).await.is_none());
            assert!(deleted.lock().unwrap().contains(&"tbeside".to_string()));
        }
    }

    // Consolidation: two scattered singles of the show sit beside the torrent, and the other
    // show it was fetched for has left every list and run out its delay, so no kept title
    // needs the torrent. The season is folded into a pack, the singles are pruned, and the
    // torrent stays as it was: it supplies no episode the pack supersedes.
    let store = mem_store().await;
    let beside = torrent_beside_the_show();
    store
        .put_placed("hbeside".into(), beside.clone())
        .await
        .unwrap();
    store
        .set_leaving_if_unlisted(vec![(MediaType::Show, OTHER_SHOW)], 100)
        .await
        .unwrap();
    seed_two_scattered_episodes(&store).await;
    let mut torrents = show_listing();
    torrents.push(listed_torrent("tbeside", "hbeside"));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents,
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let r = try_consolidate_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["hbeside".to_string(), "e1".to_string(), "e2".to_string()],
        &[],
        &[],
        Duration::from_secs(300),
        &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    for e in 1..=2u32 {
        assert_eq!(slot_hash(&store, e).await, "hpack", "E{e} on the new pack");
    }
    let d = deleted.lock().unwrap().clone();
    assert!(
        d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
        "{d:?}"
    );
    assert!(!d.contains(&"tbeside".to_string()), "{d:?}");
    assert_eq!(store.get_torrent("hbeside".into()).await, Some(beside));
}

/// Each show phase judges an episode at the rank dedup and the selection repoint give the file
/// it is served from (`selection::served_quality`): the file's recorded quality, lowered to what
/// its name or folders tag. Phase (a2): a pack recorded at its release's 1080p REMUX holds an
/// E02 named as a 480p DVDRip `.avi`, which is sampled first and moves to a 1080p WEB single.
/// Consolidation: an older pack recorded at 1080p REMUX whose files are named BluRay is no
/// better than a BluRay season pack, which supersedes it. Phase (a): the slot of E01 is on a
/// pack file recorded at 2160p and named 1080p WEB-DL, so it is no copy above the ceiling, and
/// a 1080p BluRay single takes the slot. The phases' reading of each episode is that rank.
#[tokio::test]
async fn each_show_phase_judges_an_episode_at_the_rank_dedup_gives_its_file() {
    let pack_files = vec![
        on_episode(
            "Show.S01E01-E04/S.S01E01.1080p.BluRay.REMUX.mkv",
            SHOW_TMDB,
            (1, 1),
            Some(q1080_remux()),
        ),
        on_episode(
            "Show.S01E01-E04/S.S01E02.480p.DVDRip.avi",
            SHOW_TMDB,
            (1, 2),
            Some(q1080_remux()),
        ),
    ];
    let pack = show_torrent(Origin::Fetched, pack_files.clone());

    // Phase (a2).
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![(2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&f.store, 2).await, "hy2", "E02 moves");
    assert_eq!(slot_hash(&f.store, 1).await, PACK, "E01 stays on the pack");

    // Consolidation.
    let opack = show_torrent(
        Origin::Fetched,
        vec![
            on_episode(
                "Old/S.S01E01.1080p.BluRay.mkv",
                SHOW_TMDB,
                (1, 1),
                Some(q1080_remux()),
            ),
            on_episode(
                "Old/S.S01E02.1080p.BluRay.mkv",
                SHOW_TMDB,
                (1, 2),
                Some(q1080_remux()),
            ),
        ],
    );
    let c = consolidate_over_an_older_pack(&opack).await;
    assert_consolidated(&c, "an older pack named BluRay").await;
    assert!(c.deleted.contains(&"topack".to_string()), "{:?}", c.deleted);

    // Phase (a).
    let (app, _) = codeless_candidate_app(
        "hbr",
        "S.S01E01.1080p.BluRay.x265",
        &["S.S01E01.1080p.BluRay.mkv"],
    )
    .await;
    let slot_file = "P/S.S01E01.1080p.WEB-DL.mkv";
    app.store
        .put_placed(
            "hp".into(),
            show_torrent(
                Origin::Fetched,
                vec![
                    on_episode(slot_file, SHOW_TMDB, (1, 1), Some(q2160_remux())),
                    on_episode(
                        "P/S.S01E02.1080p.WEB-DL.mkv",
                        SHOW_TMDB,
                        (1, 2),
                        Some(q2160_remux()),
                    ),
                ],
            ),
        )
        .await
        .unwrap();
    app.store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: "hp".into(),
                file_path: slot_file.into(),
            },
        )
        .await
        .unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["e720".to_string(), "hp".to_string()],
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hbr",
        "E01's slot moves off the pack file"
    );

    // The reading itself.
    let copy = pack.copy_of(MediaKind::Series, SHOW_TMDB).unwrap();
    let rank = |q: &QualitySummary| points::rank(Some(q), &default_prefs());
    for (episode, file, reads_as) in [
        (1u32, &pack_files[0], (1080, 8_000, false)),
        (2, &pack_files[1], (480, 0, true)),
    ] {
        let nothing_read = crate::languages::Judged::default();
        let read = episode_quality(
            &nothing_read,
            ("pack", &copy),
            Some(&pack),
            SHOW_TMDB,
            (1, episode),
            &default_prefs(),
        )
        .unwrap();
        let served = served_quality(file.quality.as_ref(), &file.path).unwrap();
        // The whole quality, and what each file reads as: two that are both unknown would share
        // a rank whatever they hold.
        assert_eq!(read, served, "E{episode} is read as its file is served");
        assert_eq!(rank(&read), rank(&served), "E{episode}");
        assert_eq!(
            (read.resolution, read.source_tier, read.unverified),
            reads_as,
            "E{episode}"
        );
    }
}

/// Every torrent a show phase deletes gets a removal mark (ruling 9), through the pass's delete
/// helpers: here the singleton phase (a) replaces.
#[tokio::test]
async fn a_singleton_a_show_swap_prunes_gets_a_removal_mark() {
    let h = show_harness_singleton_720_ep().await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(h.deleted.lock().unwrap().contains(&"told720".to_string()));
    assert!(crate::tasks::removed_since(&h.app.store, now_secs())
        .await
        .contains(&h.old_720_hash));
}

/// The owned 720p S01E01 singleton `e720` (listed as `told720`, its slot on it) and an app whose
/// scraper offers one cached candidate `cand_hash` whose staged torrent `tcand` holds `paths`.
/// Returns the app and the provider's deleted ids.
async fn codeless_candidate_app(
    cand_hash: &str,
    description: &str,
    paths: &[&str],
) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
    let store = mem_store().await;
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
    let cand = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("{description}\nRD+"),
        info_hash: cand_hash.into(),
        file_idx: Some(0),
        file_name: Some(paths[0].into()),
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "told720".into(),
            hash: "e720".into(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet: Some(AddMagnetResponse {
            id: "tcand".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tcand".into(),
            hash: cand_hash.into(),
            status: "downloaded".into(),
            files: paths
                .iter()
                .enumerate()
                .map(|(i, p)| TorrentFile {
                    id: i as u32,
                    path: (*p).into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: (0..paths.len())
                .map(|i| format!("https://cdn/c{i}"))
                .collect(),
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/c0".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand],
        ..Default::default()
    });
    (app_with(scraper, provider, store), deleted)
}

/// A cached single-file release that names its episode by an absolute number and no code
/// (`[Group] S - 01 (1080p WEB-DL).mkv`, which acquisition accepts) is adopted by phase (a) like
/// any single: the slot moves to its file, the worse singleton is pruned and the new record
/// provides the episode. It used to be staged and deleted again on every pass.
#[tokio::test]
async fn singleton_episode_upgrades_to_a_codeless_absolute_numbered_single() {
    let path = "[Group] S - 01 (1080p WEB-DL) [ABCD1234].mkv";
    let (app, deleted) = codeless_candidate_app(
        "habs01",
        "[Group] S - 01 (1080p WEB-DL) [ABCD1234]",
        &[path],
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["e720".into()],
        Duration::from_secs(0),
    )
    .await;
    let sel = app
        .store
        .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
        .await
        .unwrap();
    assert_eq!(
        (sel.hash.as_str(), sel.file_path.as_str()),
        ("habs01", path)
    );
    assert_eq!(
        app.store.get_owned("habs01".into()).await.unwrap().provides,
        vec![(1, 1)]
    );
    assert!(app.store.get_owned("e720".into()).await.is_none());
    assert_eq!(*deleted.lock().unwrap(), vec!["told720".to_string()]);
}

/// A code-less single naming ANOTHER episode is that episode's valid single, so staging it for
/// this one rejects it without remembering it as no single for the tick; a torrent whose files
/// map to no episode at all (absolute numbers in a pack with no explicit season) is remembered.
#[tokio::test]
async fn codeless_candidate_for_another_episode_is_not_remembered_as_no_single() {
    for (paths, remembered) in [
        (vec!["[Group] S - 02 (1080p WEB-DL).mkv"], false),
        (
            vec![
                "Pack/[Group] S - 01 (1080p WEB-DL).mkv",
                "Pack/[Group] S - 02 (1080p WEB-DL).mkv",
            ],
            true,
        ),
    ] {
        let (app, deleted) =
            codeless_candidate_app("habs", "[Group] S - 02 (1080p WEB-DL)", &paths).await;
        let mut not_singles = std::collections::HashSet::new();
        let cand = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "[Group] S - 02 (1080p WEB-DL)\nRD+".into(),
            info_hash: "habs".into(),
            file_idx: Some(0),
            file_name: None,
        };
        let res = stage_episode_candidate(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &ep_record(1, 1, q720_web()).request,
            &release::parse(&cand),
            (1, 1),
            &|_| true,
            &mut not_singles,
        )
        .await;
        assert!(
            matches!(res, Err(UpgradeSkip::NoChange(_))),
            "{paths:?}: {res:?}"
        );
        assert_eq!(not_singles.contains("habs"), remembered, "{paths:?}");
        assert_eq!(*deleted.lock().unwrap(), vec!["tcand".to_string()]);
    }
}

/// The 720p singleton of [`show_harness_singleton_720_ep`] as a record whose files are read: its
/// episode file at `episode_path`, and with `unplaced` a `Season 02/E01 - Title` file beside
/// the show.
fn singleton_720(
    origin: Origin,
    episode_path: &str,
    unplaced: bool,
) -> crate::torrents::TorrentRecord {
    let mut files = vec![on_episode(
        episode_path,
        SHOW_TMDB,
        (1, 1),
        Some(q720_web()),
    )];
    if unplaced {
        files.push(beside_the_show(
            "S.S01E01.720p.WEB/Season 02/E01 - Title.mkv",
        ));
    }
    show_torrent(origin, files)
}

/// Rule 31: phase (a) prunes the singleton it upgrades, except one added directly that holds a
/// file DMM could not place: the slot still moves to the better copy, and the old torrent is
/// kept as it was. A single-file release naming its episode by an absolute number has that file
/// placed on the episode (rule 12), so it is pruned like any other.
#[tokio::test]
async fn singleton_holding_a_file_with_no_episode_code_is_kept_after_its_upgrade() {
    for (episode_path, unplaced) in [
        ("S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv", true),
        ("S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv", false),
        ("[Group] S - 01 (720p WEB) [ABCD1234].mkv", false),
    ] {
        let h = show_harness_singleton_720_ep().await;
        let single = singleton_720(Origin::AddedDirectly, episode_path, unplaced);
        put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash,
            "{episode_path}, unplaced={unplaced}: the slot moves to the better copy"
        );
        assert_eq!(
            h.app.store.get_torrent(h.old_720_hash.clone()).await,
            unplaced.then_some(single),
            "{episode_path}, unplaced={unplaced}"
        );
        assert_eq!(
            h.deleted.lock().unwrap().contains(&"told720".to_string()),
            !unplaced
        );
    }
}

/// Rule 22 at phase (a), with ruling 29: the episode's only copy is a 2160p file an admin picked,
/// with 2160p on "Never", in a singleton added directly that holds a file DMM could not place,
/// which rule 40 keeps after any swap. A 1080p WEB release takes its slot, and dedup leaves it
/// beside the copy that stays. Over two visits, with dedup between them, it is added once.
#[tokio::test]
async fn an_episode_on_never_whose_torrent_stays_is_replaced_beside_it() {
    beside_a_release(q2160_remux(), true).await;
}

/// The same for an unchecked 1080p BluRay copy that is no pick: a checked 1080p WEB release
/// has fewer points, so it does not improve on the copy.
#[tokio::test]
async fn an_unchecked_episode_that_stays_is_not_replaced_by_a_release_of_fewer_points() {
    let web = QualitySummary::of(&release::parse(&ep_1080_web_candidate()));
    let unchecked = QualitySummary {
        source_tier: 6_000,
        unverified: true,
        ..web
    };
    beside_a_release(unchecked, false).await;
}

/// Two visits, with dedup between them, of an episode whose one copy, of quality `held`, sits in
/// a torrent added directly that rule 40 keeps, with a 1080p WEB release to be had. One an admin
/// `picked`, of a kind on "Never", gives its slot to that and stays. Otherwise nothing is added
/// and the slot stays.
async fn beside_a_release(held: QualitySummary, picked: bool) {
    let h = show_harness_singleton_720_ep().await;
    if picked {
        let slot = crate::store::episode_slot(h.tmdb, 1, 1);
        older_pick(&h.app.store, slot, &h.old_720_hash, &[]).await;
    }
    let episode_path = "S.S01E01/S.S01E01.mkv";
    let unplaced_path = "S.S01E01/Season 02/E01 - Title.mkv";
    let single = show_torrent(
        Origin::AddedDirectly,
        vec![
            on_episode(episode_path, SHOW_TMDB, (1, 1), Some(held)),
            beside_the_show(unplaced_path),
        ],
    );
    put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
    let listing = vec![Torrent {
        id: "told720".into(),
        hash: h.old_720_hash.clone(),
        status: "downloaded".into(),
        ..Default::default()
    }];
    let staged = "S.S01E01.1080p.WEB-DL.mkv";
    let infos = [
        listed_files("told720", &h.old_720_hash, &[episode_path, unplaced_path]),
        listed_files("tep1080", &h.cand_1080_hash, &[staged]),
    ];

    for _ in 0..2 {
        let pass = UpgradePass::new(&h.app);
        pass.listing.set(listing.clone()).unwrap();
        upgrade_show_episodes_and_packs(&pass, h.tmdb, &h.group_hashes, Duration::from_secs(0))
            .await;
        let file =
            crate::torrents::fixtures::episode_file(staged, 2_000_000_000, SHOW_TMDB, &[(1, 1)]);
        dedup_after_the_idle_window(&h.app, &h.cand_1080_hash, vec![file], &infos).await;
    }

    let added = h.added.lock().unwrap().clone();
    let on = if picked {
        assert_eq!(added, std::slice::from_ref(&h.cand_1080_hash));
        &h.cand_1080_hash
    } else {
        assert!(added.is_empty(), "staged: {added:?}");
        &h.old_720_hash
    };
    assert_eq!(show_episode_selection(&h.app.store).await, *on);
    for hash in [on, &h.old_720_hash] {
        assert!(h.app.store.get_torrent(hash.clone()).await.is_some());
    }
}

/// Rule 31 protects only a torrent added directly: phase (a) prunes a singleton DMM fetched
/// once it is upgraded, though it holds a file DMM could not place.
#[tokio::test]
async fn a_fetched_singleton_holding_a_file_dmm_could_not_place_is_pruned_after_its_upgrade() {
    let h = show_harness_singleton_720_ep().await;
    let single = singleton_720(
        Origin::Fetched,
        "S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv",
        true,
    );
    put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash
    );
    assert!(h
        .app
        .store
        .get_torrent(h.old_720_hash.clone())
        .await
        .is_none());
    assert!(h.deleted.lock().unwrap().contains(&"told720".to_string()));
}

/// Phase (a) reads the copy an episode's slot serves by its file for that episode, as dedup
/// does. Here the slot of E01 is on a pack's E01 file at 2160p, which is allowed, while the
/// pack's largest file has no quality: the slot stays for its points, though a single better than
/// the episode's own 720p singleton is offered, and nothing is staged. The pack was added by
/// hand, so its E02, which has no slot, is not searched for: the search here answers every
/// episode with the same release.
#[tokio::test]
async fn a_singleton_upgrade_never_moves_a_slot_off_a_better_2160p_pack_file() {
    let h = show_harness_singleton_720_ep().await;
    allow_2160p(&h.app);
    let pack = show_torrent(
        Origin::AddedDirectly,
        vec![
            on_episode(
                "P/S.S01E01.2160p.mkv",
                SHOW_TMDB,
                (1, 1),
                Some(q2160_remux()),
            ),
            crate::torrents::FileRecord {
                bytes: 3_000_000_000,
                ..on_episode("P/S.S01E02.mkv", SHOW_TMDB, (1, 2), None)
            },
        ],
    );
    h.app
        .store
        .put_placed("hp2160".into(), pack.clone())
        .await
        .unwrap();
    h.app
        .store
        .put_selection(
            crate::store::episode_slot(h.tmdb, 1, 1),
            SelectionEntry {
                hash: "hp2160".into(),
                file_path: "P/S.S01E01.2160p.mkv".into(),
            },
        )
        .await
        .unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &[h.old_720_hash.clone(), "hp2160".to_string()],
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        "hp2160"
    );
    assert!(h.added.lock().unwrap().is_empty(), "{:?}", h.added.lock());
    assert_eq!(h.app.store.get_torrent("hp2160".into()).await, Some(pack));
}

#[tokio::test]
async fn episode_upgrade_never_stages_a_candidate_already_in_the_account() {
    let h = show_harness_singleton_720_ep_with(true).await;
    let app = with_unverifiable_prober(&h.app);
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        h.added.lock().unwrap().clone(),
        Vec::<String>::new(),
        "never staged"
    );
    let d = h.deleted.lock().unwrap().clone();
    assert!(
        !d.contains(&"tep1080".to_string()),
        "the existing torrent is never deleted: {d:?}"
    );
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.old_720_hash
    );
}

#[tokio::test(start_paused = true)]
async fn an_episode_swap_survives_a_404_on_the_staged_lookup() {
    let h = show_harness_singleton_720_ep().await;
    let mut app = h.app.clone();
    app.provider = NotListedYet::wrap(app.provider.clone(), 2);

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(60),
    )
    .await
    .deferred;

    assert!(!deferred);
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash
    );
}

/// Rule 2: a show the user already held part of (a mirror singleton, its files read, so ruling
/// 26's carve-out for unread files does not keep it) with the rest acquired for a watchlist:
/// upgrading the mirror episode records the replacement DMM staged as fetched.
#[tokio::test]
async fn upgrading_a_mirror_episode_in_a_mixed_show_records_it_as_fetched() {
    let store = mem_store().await;
    let h = show_harness_singleton_720_ep_in(store.clone(), false).await;
    store
        .put_placed(
            "e720".into(),
            singleton_720(
                Origin::AddedDirectly,
                "S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv",
                false,
            ),
        )
        .await
        .unwrap();
    store
        .put_read("e2".into(), ep_record(1, 2, q1080_web()))
        .await
        .unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &["e2".to_string(), "e720".to_string()],
        Duration::from_secs(0),
    )
    .await;
    let new = store
        .get_owned(h.cand_1080_hash.clone())
        .await
        .expect("the 1080p E01 is adopted");
    assert_eq!(new.origin, Origin::Fetched);
    assert!(
        store.get_owned("e720".into()).await.is_none(),
        "mirror copy pruned"
    );
    let engine = engine_hashes(&store, MediaType::Show, SHOW_TMDB).await;
    let mut expected = vec![h.cand_1080_hash.clone(), "e2".to_string()];
    expected.sort();
    assert_eq!(
        engine, expected,
        "the replacement and the watchlist episode are both fetched"
    );
}

/// A `Pending` singleton is `observe`'s: its uncached acquire-time quality makes ANY cached
/// release read as an upgrade (here a 720p one for a 1080p download), and the swap would delete
/// the download. It is left alone.
#[tokio::test]
async fn a_pending_singleton_is_never_replaced() {
    let store = mem_store().await;
    store
        .put_read("a1".into(), ep_record(1, 1, q1080_web()))
        .await
        .unwrap();
    let mut pending = ep_record(1, 2, q1080_web());
    pending.status = OwnedStatus::Pending;
    pending.quality.as_mut().unwrap().cached = false;
    store.put_read("p2".into(), pending).await.unwrap();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "ta1".into(),
            hash: "a1".into(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet: Some(AddMagnetResponse {
            id: "t720".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "t720".into(),
            hash: "h720".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E02.720p.WEB-DL.mkv".into(),
                bytes: 1_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/720".into()],
            ..Default::default()
        }),
        resolved_url: Some("https://cdn/720".into()),
        added: added.clone(),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n720p".into(),
                description: "S.S01E02.720p.WEB-DL.x264\nRD+".into(),
                info_hash: "h720".into(),
                file_idx: Some(0),
                file_name: Some("S.S01E02.720p.WEB-DL.mkv".into()),
            }],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["a1".to_string(), "p2".to_string()],
        Duration::from_secs(0),
    )
    .await;
    assert!(added.lock().unwrap().is_empty(), "nothing staged");
    assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
    assert!(store.get_owned("p2".into()).await.is_some());
}

/// Rule 8 of the numbering design: a single found by a search for TMDB's S03E09 under the
/// search's number is read in the search's numbering, checked under the number its name gives,
/// and recorded for the episode searched.
#[tokio::test]
async fn an_episode_staged_under_the_searchs_number_is_checked_and_recorded() {
    const FILE: &str = "S.S05E09.1080p.WEB-DL.mkv";
    let store = mem_store().await;
    translate_like_money_heist(&store).await;
    let validator = Arc::new(AskedValidator::default());
    let app = translated_app(
        &store,
        Vec::new(),
        "tep",
        "hep",
        &[FILE],
        Vec::new(),
        validator.clone(),
    );
    let cand = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.S05E09.1080p.WEB-DL.x265\nRD+".into(),
        info_hash: "hep".into(),
        file_idx: Some(0),
        file_name: Some(FILE.into()),
    };
    // The base request names another episode, as a show's request for its first missing
    // episode can, so recording it again would name the wrong one.
    let res = stage_episode_candidate(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &ep_record(3, 1, q720_web()).request,
        &release::parse(&cand),
        (3, 9),
        &|_| true,
        &mut std::collections::HashSet::new(),
    )
    .await;
    let staged = res.unwrap();
    assert_eq!(
        (staged.hash.as_str(), staged.torrent_id.as_str()),
        ("hep", "tep")
    );
    assert_eq!(
        staged.slot_files,
        [(
            crate::store::episode_slot(SHOW_TMDB, 3, 9),
            FILE.to_string()
        )]
    );
    assert_eq!(
        validator.0.lock().unwrap().clone(),
        vec![(Some(5), Some(9))]
    );
    let rec = store.get_owned("hep".into()).await.unwrap();
    assert_eq!(rec.provides, vec![(3, 9)]);
    assert_eq!(
        (rec.request.season, rec.request.episode),
        (Some(3), Some(9)),
        "the record names the episode searched, which the scan reads the names against"
    );
    assert!(
        !store
            .is_blacklisted(MediaKind::Series, SHOW_TMDB, "hep".into())
            .await
    );
}
