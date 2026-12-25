use super::*;
use crate::probe::{ProbeError, Probed};
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{Torrent, TorrentInfo};
use crate::scraper::MockScraper;
use crate::store::Store;
use crate::upgrade::test_support::*;
use async_trait::async_trait;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// A prober that never answers: a staging cut off mid-probe (shutdown, panic) is modelled by a
/// `timeout` dropping `stage_and_verify` while it waits on this.
struct HangingProber;
#[async_trait]
impl crate::acquire::Prober for HangingProber {
    async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
        std::future::pending().await
    }
}

/// A provider that stages the cached REMUX candidate `hnew` as torrent `tnew`.
fn hnew_staging_provider(
    deleted: Arc<std::sync::Mutex<Vec<String>>>,
    fail_delete: bool,
) -> Arc<dyn DebridProvider> {
    Arc::new(MockProvider {
        deleted,
        fail_delete,
        ..staging_mock(vec![], remux_info())
    })
}

#[tokio::test]
async fn a_staging_cut_off_mid_probe_leaves_its_intent_and_a_finished_one_none() {
    let cand = release::parse(&remux_candidate());
    // Cut off while the probe runs: the candidate is in the account, unchecked and unowned, and
    // its intent (with the id the add returned) says so.
    let store = mem_store().await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = app_with_prober(
        Arc::new(MockScraper::default()),
        hnew_staging_provider(deleted.clone(), false),
        store.clone(),
        Arc::new(HangingProber),
    );
    let staged = tokio::time::timeout(
        Duration::from_secs(2),
        stage_and_verify(&UpgradePass::new(&app), 27205, &movie_req(), &cand, &|_| {
            true
        }),
    )
    .await;
    assert!(
        staged.is_err(),
        "the probe never answers, so staging is cut off"
    );
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert_eq!(
        store.all_staging_intents().await,
        vec![(
            "hnew".to_string(),
            crate::store::StagingIntent {
                torrent_id: Some("tnew".into()),
                started_at: store.all_staging_intents().await[0].1.started_at,
            }
        )]
    );
    // A staging that runs to completion records the candidate and leaves no intent.
    let store = mem_store().await;
    let app = app_with(
        Arc::new(MockScraper::default()),
        hnew_staging_provider(deleted.clone(), false),
        store.clone(),
    );
    stage_and_verify(&UpgradePass::new(&app), 27205, &movie_req(), &cand, &|_| {
        true
    })
    .await
    .unwrap();
    assert!(store.get_owned("hnew".into()).await.is_some());
    assert!(store.all_staging_intents().await.is_empty());
}

#[tokio::test]
async fn a_rejected_staging_candidate_closes_its_intent_only_once_deleted() {
    let cand = release::parse(&remux_candidate());
    for fail_delete in [false, true] {
        let store = mem_store().await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        // An unverifiable `Accept` rejects the candidate: its torrent is deleted.
        let app = app_with_prober(
            Arc::new(MockScraper::default()),
            hnew_staging_provider(deleted.clone(), fail_delete),
            store.clone(),
            unverifiable_prober(),
        );
        let r = stage_and_verify(&UpgradePass::new(&app), 27205, &movie_req(), &cand, &|_| {
            true
        })
        .await;
        assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
        assert_eq!(*deleted.lock().unwrap(), vec!["tnew".to_string()]);
        let intents = store.all_staging_intents().await;
        if fail_delete {
            // The torrent is still there: the intent stays for the sweep to retry.
            assert_eq!(intents.len(), 1, "{intents:?}");
        } else {
            assert!(intents.is_empty(), "{intents:?}");
        }
    }
}

#[tokio::test]
async fn a_failed_staging_add_leaves_no_intent() {
    let store = mem_store().await;
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        fail_add_magnet_hashes: ["hnew".to_string()].into_iter().collect(),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    let r = stage_and_verify(
        &UpgradePass::new(&app),
        27205,
        &movie_req(),
        &release::parse(&remux_candidate()),
        &|_| true,
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::Deferred(_))), "{r:?}");
    assert!(store.all_staging_intents().await.is_empty());
}

#[tokio::test]
async fn the_staging_sweep_deletes_abandoned_candidates_and_keeps_live_ones() {
    let store = mem_store().await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listing = vec![
        Torrent {
            id: "t-orphan".into(),
            hash: "HORPHAN".into(),
            status: "downloaded".into(),
            ..Default::default()
        },
        Torrent {
            id: "t-owned".into(),
            hash: "howned".into(),
            status: "downloaded".into(),
            ..Default::default()
        },
        Torrent {
            id: "t-live".into(),
            hash: "hlive".into(),
            status: "downloaded".into(),
            ..Default::default()
        },
    ];
    let provider = MockProvider {
        deleted: deleted.clone(),
        ..Default::default()
    };
    // Abandoned (left by an earlier process) and unowned: its torrent goes.
    store
        .claim_staging_intent("horphan".into(), 100)
        .await
        .unwrap();
    // Abandoned but owned: the candidate was recorded and only the clear was lost.
    store
        .claim_staging_intent("howned".into(), 100)
        .await
        .unwrap();
    store
        .put_read(
            "howned".into(),
            TitleCopy {
                request: movie_req(),
                origin: Origin::Fetched,
                added_at: 100,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
    // Abandoned, not listed: deleted by the id its add returned (and closed, though younger than
    // the listing lag, since that delete succeeded).
    store
        .claim_staging_intent("hgone".into(), 100)
        .await
        .unwrap();
    store
        .set_staging_torrent_id("hgone".into(), "t-gone".into())
        .await
        .unwrap();
    // Everything so far was left by an earlier process.
    store.forget_local_staging_intents();
    // Opened by this process just now: may still be staging, so it is left alone.
    store
        .claim_staging_intent("hlive".into(), 5_000)
        .await
        .unwrap();

    let swept = sweep_staging_intents(&store, &provider, &listing, 200).await;

    assert_eq!(
        swept.deleted,
        std::collections::HashSet::from(["horphan".to_string()])
    );
    assert_eq!(
        swept.open,
        std::collections::HashSet::from(["hlive".to_string()])
    );
    let mut d = deleted.lock().unwrap().clone();
    d.sort();
    assert_eq!(d, vec!["t-gone".to_string(), "t-orphan".to_string()]);
    let left: Vec<String> = store
        .all_staging_intents()
        .await
        .into_iter()
        .map(|(h, _)| h)
        .collect();
    assert_eq!(left, vec!["hlive".to_string()]);
    assert!(store.get_owned("howned".into()).await.is_some());

    // A delete that fails keeps the intent for the next sweep.
    let failing = MockProvider {
        fail_delete: true,
        ..Default::default()
    };
    store
        .claim_staging_intent("horphan".into(), 100)
        .await
        .unwrap();
    store.forget_local_staging_intents();
    let swept = sweep_staging_intents(&store, &failing, &listing, 200).await;
    assert!(swept.deleted.is_empty(), "{swept:?}");
    assert!(swept.open.contains("horphan"), "{swept:?}");
    assert!(store
        .all_staging_intents()
        .await
        .iter()
        .any(|(h, _)| h == "horphan"));
}

/// Ruling 9: each torrent the sweep deletes gets a removal mark, so a listing that still shows
/// it for a moment does not have the account mirror take it up as added directly. A listed
/// torrent and one deleted by the id its add returned are both marked. An intent closed with
/// nothing deleted, and a delete that fails, write no mark.
#[tokio::test]
async fn the_staging_sweep_marks_each_torrent_it_deletes() {
    let now = 100 + STAGING_LISTING_LAG_SECS;
    let listing = vec![Torrent {
        id: "t-listed".into(),
        hash: "HLISTED".into(),
        status: "downloaded".into(),
        ..Default::default()
    }];
    let store = mem_store().await;
    for hash in ["hlisted", "hbyid", "hnoid"] {
        store.claim_staging_intent(hash.into(), 100).await.unwrap();
    }
    store
        .set_staging_torrent_id("hbyid".into(), "t-byid".into())
        .await
        .unwrap();
    store.forget_local_staging_intents();

    sweep_staging_intents(&store, &MockProvider::default(), &listing, now).await;

    let marked = store.removed_hashes().await;
    assert_eq!(marked.get("hlisted"), Some(&now), "{marked:?}");
    assert_eq!(marked.get("hbyid"), Some(&now), "{marked:?}");
    assert!(!marked.contains_key("hnoid"), "{marked:?}");
    assert!(store.all_staging_intents().await.is_empty());

    let store = mem_store().await;
    store
        .claim_staging_intent("hlisted".into(), 100)
        .await
        .unwrap();
    store.forget_local_staging_intents();
    let failing = MockProvider {
        fail_delete: true,
        ..Default::default()
    };
    sweep_staging_intents(&store, &failing, &listing, now).await;
    assert!(store.removed_hashes().await.is_empty());
    assert_eq!(store.all_staging_intents().await.len(), 1);
}

/// Rule 7: a torrent whose record is only shown is in the account, and its hash is recorded,
/// so an abandoned intent over that hash is closed and the torrent is not deleted.
#[tokio::test]
async fn the_staging_sweep_keeps_a_torrent_whose_record_is_only_shown() {
    let store = mem_store().await;
    let shown = only_shown_under_another_title(&store, "hshown").await;
    store
        .claim_staging_intent("hshown".into(), 100)
        .await
        .unwrap();
    store.forget_local_staging_intents();
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = MockProvider {
        deleted: deleted.clone(),
        ..Default::default()
    };
    let listing = vec![Torrent {
        id: "t-shown".into(),
        hash: "hshown".into(),
        status: "downloaded".into(),
        ..Default::default()
    }];

    let swept = sweep_staging_intents(&store, &provider, &listing, 200).await;

    assert_eq!(swept, StagingSweep::default());
    assert!(deleted.lock().unwrap().is_empty());
    assert!(store.all_staging_intents().await.is_empty());
    assert_eq!(store.get_torrent("hshown".into()).await, Some(shown));
}

/// An abandoned intent whose hash isn't listed stays open while the add may still show up in a
/// lagging listing (no id to delete it by, or that delete failed), so the account mirror keeps
/// skipping the hash; it is closed once it is older than the listing lag.
#[tokio::test]
async fn an_unlisted_staging_intent_waits_out_the_listing_lag() {
    let now = 10_000;
    let open = |store: Store| async move {
        store
            .all_staging_intents()
            .await
            .into_iter()
            .map(|(h, _)| h)
            .collect::<Vec<_>>()
    };
    let ok = MockProvider::default();
    let failing = MockProvider {
        fail_delete: true,
        ..Default::default()
    };

    // (1) Cut off before the add returned (no id), opened just now: kept.
    let store = mem_store().await;
    store
        .claim_staging_intent("hnoid".into(), now)
        .await
        .unwrap();
    store.forget_local_staging_intents();
    assert!(sweep_staging_intents(&store, &ok, &[], now)
        .await
        .deleted
        .is_empty());
    assert_eq!(open(store.clone()).await, vec!["hnoid".to_string()]);
    // … and closed once older than the listing lag.
    let later = now + STAGING_LISTING_LAG_SECS;
    sweep_staging_intents(&store, &ok, &[], later).await;
    assert!(open(store).await.is_empty());

    // (2) The delete by id fails, opened just now: kept.
    let store = mem_store().await;
    store
        .claim_staging_intent("hfail".into(), now)
        .await
        .unwrap();
    store
        .set_staging_torrent_id("hfail".into(), "t-fail".into())
        .await
        .unwrap();
    store.forget_local_staging_intents();
    sweep_staging_intents(&store, &failing, &[], now).await;
    assert_eq!(open(store.clone()).await, vec!["hfail".to_string()]);
    // The torrent then shows up in a later listing: deleted, and the intent closed.
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recovered = MockProvider {
        deleted: deleted.clone(),
        ..Default::default()
    };
    let listing = vec![Torrent {
        id: "t-fail".into(),
        hash: "hfail".into(),
        status: "downloaded".into(),
        ..Default::default()
    }];
    let swept = sweep_staging_intents(&store, &recovered, &listing, now + 60).await;
    assert_eq!(
        swept.deleted,
        std::collections::HashSet::from(["hfail".to_string()])
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["t-fail".to_string()]);
    assert!(open(store).await.is_empty());

    // (3) No id, older than the listing lag: closed.
    let store = mem_store().await;
    store
        .claim_staging_intent("hold".into(), 100)
        .await
        .unwrap();
    store.forget_local_staging_intents();
    sweep_staging_intents(&store, &ok, &[], now).await;
    assert!(open(store).await.is_empty());
}

/// The sweep decides whether an intent is this process's in-process, never from its wall-clock
/// `started_at`: one this process opened is left alone however its timestamp compares with the
/// clock (a clock stepped back past the start, or forward by hours), and is swept only once it
/// has been open `STAGING_ABANDONED_AFTER_SECS` by the monotonic clock. One left by an earlier
/// process (a restart, simulated by forgetting the local notes) is swept at once.
#[tokio::test(start_paused = true)]
async fn the_staging_sweep_never_takes_a_live_intent_of_this_process_by_its_timestamp() {
    let listing = vec![Torrent {
        id: "t-live".into(),
        hash: "hlive".into(),
        status: "downloaded".into(),
        ..Default::default()
    }];
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = MockProvider {
        deleted: deleted.clone(),
        ..Default::default()
    };
    for stamp in [0, u64::MAX / 2] {
        let store = mem_store().await;
        store
            .claim_staging_intent("hlive".into(), stamp)
            .await
            .unwrap();
        let swept = sweep_staging_intents(&store, &provider, &listing, 1_000_000).await;
        assert!(swept.deleted.is_empty(), "stamp {stamp}: {swept:?}");
        assert!(swept.open.contains("hlive"));
        assert!(deleted.lock().unwrap().is_empty(), "stamp {stamp}");
        assert_eq!(store.all_staging_intents().await.len(), 1);
    }

    // Still open an hour later (monotonic): abandoned, so its torrent goes.
    let store = mem_store().await;
    store.claim_staging_intent("hlive".into(), 0).await.unwrap();
    tokio::time::advance(Duration::from_secs(STAGING_ABANDONED_AFTER_SECS - 1)).await;
    assert!(sweep_staging_intents(&store, &provider, &listing, 0)
        .await
        .deleted
        .is_empty());
    tokio::time::advance(Duration::from_secs(1)).await;
    let swept = sweep_staging_intents(&store, &provider, &listing, 0).await;
    assert_eq!(
        swept.deleted,
        std::collections::HashSet::from(["hlive".to_string()])
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["t-live".to_string()]);
    assert!(store.all_staging_intents().await.is_empty());

    // Left by an earlier process: swept at once, whatever its timestamp.
    deleted.lock().unwrap().clear();
    let store = mem_store().await;
    store
        .claim_staging_intent("hlive".into(), u64::MAX / 2)
        .await
        .unwrap();
    store.forget_local_staging_intents();
    let swept = sweep_staging_intents(&store, &provider, &listing, 0).await;
    assert_eq!(
        swept.deleted,
        std::collections::HashSet::from(["hlive".to_string()])
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["t-live".to_string()]);
}

/// Defence in depth at the staging site itself: a probe `Pass` that checked no audio language
/// (the request carries no language at all) is not adopted, like an unverifiable `Accept`.
#[tokio::test]
async fn staging_never_adopts_a_pass_that_checked_no_audio() {
    let store = mem_store().await;
    let app = mirror_film_without_languages_app(&store).await;
    let mut req = movie_req();
    req.original_language = None;
    req.spoken_languages = None;
    let r = stage_and_verify(
        &UpgradePass::new(&app),
        27205,
        &req,
        &release::parse(&remux_candidate()),
        &|_| true,
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
    assert!(store.get_owned("hnew".into()).await.is_none());
    assert!(
        !store
            .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
            .await,
        "nothing is known to be wrong with it"
    );

    // With a language to check, the same candidate is adopted.
    let store = mem_store().await;
    let app = mirror_film_without_languages_app(&store).await;
    let r = stage_and_verify(
        &UpgradePass::new(&app),
        27205,
        &movie_req(),
        &release::parse(&remux_candidate()),
        &|_| true,
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
}

/// Finding 6 of the account move's review: every upgrade staging site adds through
/// `stage_and_await_cached`, which adds nothing once a switch waits and answers as a busy
/// provider does, so the pass ends with the title's cursor unstamped. The site checks before
/// each candidate's add, so the candidate before it has been settled and recorded.
#[tokio::test]
async fn a_staging_site_adds_nothing_once_a_move_is_waiting() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    let (run, switching) = a_move_waits(&h.app).await;
    let staged = stage_and_await_cached(&h.app, "hpack1080", FileSelection::AllVideos).await;
    assert!(
        matches!(staged, Err(NotStaged::Skip(UpgradeSkip::Busy(_)))),
        "{:?}",
        staged.err()
    );
    assert!(h.added.lock().unwrap().is_empty(), "nothing is added");
    drop(run);
    assert!(switching.await.unwrap());
}

// ── a candidate already in the provider account is never staged ───────────────────────────
//
// Every staging site deletes the staged torrent BY THE ID THE ADD RETURNED when it rejects the
// candidate (here: tracks unverifiable) or rolls back. On TorBox an add of an infohash already in
// the account returns the EXISTING torrent's id. The rankers skip every hash that has a record,
// so what reaches staging present in the account is a torrent no record names (one the account
// mirror hasn't recorded yet), which would be deleted. Each fixture lists the candidate in the
// account, unowned, and has the mock's add return that existing id.

/// The episode monitor runs as its own task and may acquire a candidate (here the season pack
/// the per-episode path would stage and then delete) after the upgrade pass ranked it. The store
/// shows it before a lagging TorBox listing does, so staging never adds it: on TorBox the add
/// would return the acquired torrent's id. Nor is a hash another stager holds staged.
#[tokio::test]
async fn staging_never_adds_a_candidate_owned_since_ranking_or_held_elsewhere() {
    for owned in [true, false] {
        let h = show_harness_singleton_720_ep().await;
        if owned {
            h.app
                .store
                .put_read(h.cand_1080_hash.clone(), ep_record(1, 2, q1080_web()))
                .await
                .unwrap();
        } else {
            assert!(h
                .app
                .store
                .claim_staging_intent(h.cand_1080_hash.clone(), 1)
                .await
                .unwrap());
        }
        let res = add_staging_candidate(&h.app, &h.cand_1080_hash).await;
        assert!(
            matches!(res, Err(UpgradeSkip::NoChange(_))),
            "owned={owned}: {res:?}"
        );
        assert!(h.added.lock().unwrap().is_empty(), "owned={owned}: no add");
        assert!(
            h.deleted.lock().unwrap().is_empty(),
            "owned={owned}: no delete"
        );
        assert_eq!(
            h.app.store.all_staging_intents().await.len(),
            usize::from(!owned),
            "owned={owned}: only the other stager's intent is left"
        );
    }
}

/// Nor is a candidate staged whose hash has a record that is only shown (rule 7): it is a
/// torrent of the account, and staging would write over its record.
#[tokio::test]
async fn staging_never_adds_a_candidate_whose_record_is_only_shown() {
    let h = show_harness_singleton_720_ep().await;
    let shown = only_shown_under_another_title(&h.app.store, &h.cand_1080_hash).await;
    let res = add_staging_candidate(&h.app, &h.cand_1080_hash).await;
    assert!(matches!(res, Err(UpgradeSkip::NoChange(_))), "{res:?}");
    assert!(h.added.lock().unwrap().is_empty(), "no add");
    assert!(h.deleted.lock().unwrap().is_empty(), "no delete");
    assert!(h.app.store.all_staging_intents().await.is_empty());
    assert_eq!(
        h.app.store.get_torrent(h.cand_1080_hash.clone()).await,
        Some(shown)
    );
}

/// TorBox can answer an empty-but-OK listing as a glitch. Against such a listing the presence
/// check passes for a torrent already in the account, whose add returns the EXISTING id, and any
/// rejection would then delete the user's torrent. While listings are cached (so the account
/// is known not to be empty) an empty listing before a staging add defers, with nothing
/// claimed, added or deleted. With nothing cached an empty listing is a genuinely empty account,
/// and staging goes ahead.
#[tokio::test]
async fn staging_defers_on_a_suspect_empty_listing() {
    for cached in [true, false] {
        let store = mem_store().await;
        if cached {
            store
                .put_matches(vec![(
                    "tother".into(),
                    TorrentInfo {
                        id: "tother".into(),
                        hash: "hother".into(),
                        status: "downloaded".into(),
                        ..Default::default()
                    },
                    movie_meta(),
                )])
                .await
                .unwrap();
        }
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            deleted: deleted.clone(),
            ..staging_mock(vec![], remux_info())
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let res = add_staging_candidate(&app, "hnew").await;
        if cached {
            assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
            assert!(added.lock().unwrap().is_empty(), "nothing added");
            assert!(store.all_staging_intents().await.is_empty(), "no intent");
        } else {
            assert!(res.is_ok(), "an empty account is no glitch: {res:?}");
            assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
        }
        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
    }
}

fn listed_info() -> Arc<dyn DebridProvider> {
    Arc::new(MockProvider {
        torrent_info: Some(TorrentInfo {
            id: "t1".into(),
            status: "downloaded".into(),
            ..Default::default()
        }),
        ..Default::default()
    })
}

// ── a staged torrent's first lookup can 404 (TorBox, 2026-11-13) ──────────────────────────

/// The staged lookup's schedule ([`STAGED_INFO_BACKOFF`]): five lookups, 15 s at most. What is
/// retried (a 404 only) is `provider::torrent_info_retrying_not_found`'s, tested there.
#[tokio::test(start_paused = true)]
async fn a_staged_lookup_gives_up_after_the_last_backoff() {
    let p = NotListedYet::wrap(listed_info(), usize::MAX);
    let start = tokio::time::Instant::now();

    let err = staged_torrent_info(p.as_ref(), "t1").await.unwrap_err();

    assert_eq!(err.status(), Some(reqwest::StatusCode::NOT_FOUND));
    assert_eq!(p.lookups.load(Ordering::SeqCst), 5);
    assert_eq!(start.elapsed(), Duration::from_secs(1 + 2 + 4 + 8));
}

/// Decision 7 at a staging site: when the staged release's own corrections cannot be read,
/// it is not added and the film is put off to a later tick.
#[tokio::test]
async fn staging_defers_when_the_release_s_corrections_cannot_be_read() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    store.put_raw_row("corrections", "hnew", b"not a correction");
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    let res = stage_and_verify(
        &UpgradePass::new(&app),
        27205,
        &hold.request,
        &release::parse(&remux_candidate()),
        &|_| true,
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert!(added.lock().unwrap().is_empty(), "never staged");
}
