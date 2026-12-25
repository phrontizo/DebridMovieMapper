use super::*;
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{Torrent, TorrentInfo};
use crate::release::QualitySummary;
use crate::scraper::{MockScraper, Scraper};
use crate::store::{movie_slot, SelectionEntry, Store};
use crate::torrents::{Files, TitleCopy, TorrentRecord};
use crate::upgrade::picks::decided;
use crate::upgrade::test_support::*;
use std::sync::Arc;

/// A movie owned as `hold` (torrent `told`) with its slot on it, and a staged replacement `hnew`
/// (torrent `tnew`) that is listed but owned only when `staged_owned`, i.e. as if dedup removed
/// its record after `record_staged` wrote it.
async fn swap_with_staged_record(
    staged_owned: bool,
) -> (Store, AppState, Arc<std::sync::Mutex<Vec<String>>>) {
    let store = mem_store().await;
    let rec = |q: i64| TitleCopy {
        request: movie_req(),
        origin: Origin::Fetched,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides: vec![],
        quality: Some(QualitySummary {
            cached: true,
            source_tier: q,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        }),
    };
    store.put_read("hold".into(), rec(3_000)).await.unwrap();
    if staged_owned {
        // Its files are unread until the scan places them, and its check has read them.
        store.put_owned("hnew".into(), rec(8_000)).await.unwrap();
        let read = english().tracks.into();
        let read = store.put_reading("hnew".into(), "new.mkv".into(), 1, read, 1);
        read.await.unwrap();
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
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listed = |id: &str, hash: &str| Torrent {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![listed("told", "hold"), listed("tnew", "hnew")],
        deleted: deleted.clone(),
        ..Default::default()
    });
    let scraper: Arc<dyn Scraper> = Arc::new(MockScraper::default());
    let app = app_with(scraper, provider, store.clone());
    (store, app, deleted)
}

fn staged_movie_swap() -> StagedUpgrade {
    StagedUpgrade {
        hash: "hnew".into(),
        torrent_id: "tnew".into(),
        slot_files: vec![(movie_slot(27205), "new.mkv".into())],
        info: listed_files("tnew", "hnew", &["new.mkv"]),
        files: vec![crate::torrents::fixtures::film_file(
            "new.mkv",
            8_000_000_000,
            27205,
        )],
    }
}

/// The prune of a swap that replaces film 27205's copy `hold`.
fn replacing_hold(app: &AppState) -> PrunePlan {
    PrunePlan::Replaced(ReplacedPrune {
        title: (MediaType::Movie, 27205),
        found_for: FoundFor::Film,
        replaced: vec!["hold".into()],
        config: app.config.get(),
    })
}

/// The swap never prunes behind a staged copy whose record is gone (a concurrent dedup removal
/// that outlasted its fresh-title skip): the old copy is the title's only one left, so it is
/// kept and the swap defers. The control shows the same swap prunes it while the staged copy is
/// still owned.
#[tokio::test]
async fn apply_upgrade_keeps_the_old_copy_once_the_staged_one_is_gone() {
    let (store, app, deleted) = swap_with_staged_record(false).await;
    let r = apply_upgrade(
        &UpgradePass::new(&app),
        staged_movie_swap(),
        replacing_hold(&app),
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(r, Err(SwapSkip::Deferred(_))), "{r:?}");
    assert!(
        deleted.lock().unwrap().is_empty(),
        "nothing is deleted: {:?}",
        deleted.lock().unwrap()
    );
    assert!(
        store.get_owned("hold".into()).await.is_some(),
        "the old copy's record is kept"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold",
        "the slot is not repointed at a staged copy nobody owns"
    );

    let (store, app, deleted) = swap_with_staged_record(true).await;
    let r = apply_upgrade(
        &UpgradePass::new(&app),
        staged_movie_swap(),
        replacing_hold(&app),
        Duration::from_secs(300),
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
    assert!(store.get_owned("hold".into()).await.is_none());
}

/// The torrents `hashes`, each judged by its record and corrections row as `store` holds them
/// now, as [`prunable_after_swap`] gives them.
async fn judged_now(store: &Store, hashes: &[&str]) -> Vec<Prunable> {
    let written = store.corrections_written();
    let records = store.try_all_torrents().await.unwrap();
    let corrections = store.try_all_corrections().await.unwrap();
    hashes
        .iter()
        .map(|h| Prunable {
            hash: h.to_string(),
            judged: crate::store::Judged::of(h, &records, &corrections, written),
        })
        .collect()
}

/// A copy a person corrected after rule 40 judged it is not pruned: the prune checks its record
/// and corrections row again right before the delete, and the correction stands.
#[tokio::test]
async fn the_prune_never_deletes_a_copy_corrected_after_it_was_judged() {
    let (store, app, deleted) = swap_with_staged_record(true).await;
    let listing = app.provider.get_torrents().await.unwrap();
    let superseded = judged_now(&store, &["hold"]).await;
    let before = store.get_torrent("hold".into()).await.unwrap();
    let correction = crate::corrections::fixtures::correction(
        "Film.1080p.mkv",
        8_000_000_000,
        crate::torrents::Placement::Film { tmdb_id: 27205 },
        crate::torrents::Placement::Film { tmdb_id: 206647 },
    );
    let write = crate::store::CorrectionWrite {
        copies: vec![crate::correcting::CopyChange {
            hash: "hold".into(),
            before: before.clone(),
            after: before,
            corrections: vec![correction.clone()],
            corrections_before: vec![],
            slots: vec![],
        }],
        lists: vec![],
        plays: vec![],
        now: 0,
        numbering: None,
    };
    assert!(store.apply_correction(write).await.unwrap());

    assert!(prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await);
    assert!(deleted.lock().unwrap().is_empty());
    assert!(store.get_torrent("hold".into()).await.is_some());
    assert_eq!(
        store.corrections_of("hold".into()).await.unwrap(),
        vec![correction]
    );
}

/// Ruling 25, the other order: a prune of two superseded copies, during whose first delete an
/// admin corrects another copy, one the prune's judgement may rest on. The second superseded
/// copy is unchanged, but a correction was written during the prune, so it waits for the next
/// pass.
#[tokio::test]
async fn the_prune_deletes_nothing_more_once_a_correction_is_written_during_it() {
    let (store, _, _) = swap_with_staged_record(true).await;
    let hold = store.get_torrent("hold".into()).await.unwrap();
    for hash in ["hold2", "other"] {
        store.put_torrent(hash.into(), hold.clone()).await.unwrap();
    }
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listed = |id: &str, hash: &str| Torrent {
        id: id.into(),
        hash: hash.into(),
        status: "downloaded".into(),
        ..Default::default()
    };
    let provider = Arc::new(crate::tasks::test_support::CorrectedAtTheFirstDelete {
        inner: MockProvider {
            torrents: vec![
                listed("told", "hold"),
                listed("told2", "hold2"),
                listed("tother", "other"),
                listed("tnew", "hnew"),
            ],
            deleted: deleted.clone(),
            ..Default::default()
        },
        store: store.clone(),
        hashes: vec!["other"],
        applied: std::sync::Mutex::new(Vec::new()),
    });
    let scraper: Arc<dyn Scraper> = Arc::new(MockScraper::default());
    let app = app_with(scraper, provider.clone(), store.clone());
    let listing = app.provider.get_torrents().await.unwrap();
    let superseded = judged_now(&store, &["hold", "hold2"]).await;

    assert!(prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await);
    assert_eq!(
        *provider.applied.lock().unwrap(),
        [("other".to_string(), true)]
    );
    assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
    assert!(store.get_torrent("hold2".into()).await.is_some());
}

/// [`prune_behind_staged`], which consolidation prunes the scattered singles through as well:
/// with the staged pack's record gone nothing is pruned; with it owned every superseded copy is,
/// and never the staged copy itself.
#[tokio::test]
async fn prune_behind_staged_prunes_only_while_the_staged_copy_is_owned() {
    let (store, app, deleted) = swap_with_staged_record(false).await;
    let listing = app.provider.get_torrents().await.unwrap();
    let superseded = judged_now(&store, &["hold", "hnew"]).await;
    assert!(!prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await);
    assert!(deleted.lock().unwrap().is_empty());
    assert!(store.get_owned("hold".into()).await.is_some());

    let (store, app, deleted) = swap_with_staged_record(true).await;
    let superseded = judged_now(&store, &["hold", "hnew"]).await;
    assert!(prune_behind_staged(&app, "HNEW", &superseded, &listing, &[]).await);
    assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
    assert!(store.get_owned("hold".into()).await.is_none());
    assert!(store.get_owned("hnew".into()).await.is_some());
}

/// A swap prunes behind its staged copy only while the staged record stands as
/// `record_staged` wrote it: fetched, `Verified`, counting, and holding the film it was staged
/// for. Once it is `Pending` again, only shown, added directly, or placed by the scan without
/// that film, nothing is pruned and the swap defers with the slot untouched. A record the scan
/// placed as a set that holds the film still stands.
#[tokio::test]
async fn the_swap_prunes_nothing_behind_a_staged_record_that_no_longer_stands() {
    use crate::torrents::fixtures::{film, film_file};
    /// What happened to the staged record since `record_staged` wrote it.
    type Change = fn(TorrentRecord) -> TorrentRecord;
    let changes: [(&str, Change); 4] = [
        ("Pending again", |r| TorrentRecord {
            status: OwnedStatus::Pending,
            ..r
        }),
        ("only shown", |r| TorrentRecord {
            shown_only: true,
            ..r
        }),
        ("added directly", |r| TorrentRecord {
            origin: Origin::AddedDirectly,
            ..r
        }),
        ("placed without its film", |r| TorrentRecord {
            titles: vec![film(4242, "Other", "2001")],
            files: Files::Read(vec![film_file("Other.2001.mkv", 8_000_000_000, 4242)]),
            ..r
        }),
    ];
    for (case, change) in changes {
        let (store, app, deleted) = swap_with_staged_record(true).await;
        let staged = store.get_torrent("hnew".into()).await.unwrap();
        store
            .put_torrent("hnew".into(), change(staged))
            .await
            .unwrap();
        let listing = app.provider.get_torrents().await.unwrap();
        let superseded = judged_now(&store, &["hold"]).await;
        assert!(
            !prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await,
            "{case}"
        );
        let r = apply_upgrade(
            &UpgradePass::new(&app),
            staged_movie_swap(),
            replacing_hold(&app),
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(r, Err(SwapSkip::Deferred(_))), "{case}: {r:?}");
        assert!(deleted.lock().unwrap().is_empty(), "{case}");
        assert!(store.get_torrent("hold".into()).await.is_some(), "{case}");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "{case}"
        );
    }

    let (store, app, deleted) = swap_with_staged_record(true).await;
    let staged = store.get_torrent("hnew".into()).await.unwrap();
    let as_a_set = TorrentRecord {
        titles: vec![staged.titles[0].clone(), film(4242, "Other", "2001")],
        files: Files::Read(vec![
            film_file("Film.2160p.mkv", 30_000_000_000, 27205),
            film_file("Other.2001.mkv", 8_000_000_000, 4242),
        ]),
        ..staged
    };
    store.put_torrent("hnew".into(), as_a_set).await.unwrap();
    let listing = app.provider.get_torrents().await.unwrap();
    let superseded = judged_now(&store, &["hold"]).await;
    assert!(prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await);
    assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
}

/// A superseded copy adopted earlier in the visit that the swap's listing lacks is deleted by
/// the id its add returned, and its records are kept when that delete fails. An unlisted copy
/// with no such id reads as already gone: only its records are dropped.
#[tokio::test]
async fn prune_behind_staged_deletes_an_unlisted_adopted_copy_by_its_add_id() {
    for fail_delete in [false, true] {
        let store = mem_store().await;
        for h in ["hpack", "hy1", "hgone"] {
            store
                .put_read(h.into(), ep_record(1, 1, q1080_web()))
                .await
                .unwrap();
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            fail_delete,
            ..Default::default()
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let superseded = judged_now(&store, &["hy1", "hgone"]).await;
        let adopted = vec![("HY1".to_string(), "tadd".to_string())];
        assert!(prune_behind_staged(&app, "hpack", &superseded, &[], &adopted).await);
        assert_eq!(*deleted.lock().unwrap(), vec!["tadd".to_string()]);
        assert_eq!(
            store.get_owned("hy1".into()).await.is_some(),
            fail_delete,
            "kept only while its torrent may still be in the account"
        );
        assert!(store.get_owned("hgone".into()).await.is_none());
        assert!(store.get_owned("hpack".into()).await.is_some());
    }
}

/// Once its torrent is deleted, a pruned copy and a rolled-back candidate are each forgotten in
/// ONE commit (`Store::forget_torrent`): the torrent's record and any slot still naming the
/// hash, so a write failure can't leave a slot for a record that is gone. Another copy's slot is untouched.
#[tokio::test]
async fn pruned_and_rolled_back_copies_are_forgotten_in_one_commit() {
    for rollback in [false, true] {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        for (h, e) in [("hgone", 1), ("hkeep", 2)] {
            store
                .put_read(h.into(), ep_record(1, e, q1080_web()))
                .await
                .unwrap();
            store
                .put_authoritative(h.into(), show_meta())
                .await
                .unwrap();
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: h.into(),
                        file_path: format!("{h}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app_with(Arc::new(MockScraper::default()), provider, store);
        switch.arm_after(1, per_commit);
        if rollback {
            roll_back_recorded(
                &app,
                &StagedUpgrade {
                    hash: "hgone".into(),
                    torrent_id: "tgone".into(),
                    slot_files: vec![],
                    info: TorrentInfo::default(),
                    files: vec![],
                },
            )
            .await;
        } else {
            let listed = [Torrent {
                id: "tgone".into(),
                hash: "HGONE".into(),
                ..Default::default()
            }];
            prune_owned_hash_in(&app, "hgone", &listed, None).await;
        }
        switch.disarm();
        let store = switch.reopen();
        assert!(store.get_owned("hgone".into()).await.is_none());
        assert!(store.authoritative_meta("hgone".into()).await.is_none());
        assert!(store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .is_none());
        assert!(store.get_owned("hkeep".into()).await.is_some());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
                .await
                .map(|e| e.hash),
            Some("hkeep".to_string())
        );
    }
}

#[test]
fn pack_prunable_when_last_served_episode_moves_and_rest_covered() {
    assert!(pack_prunable_after_repoint(
        "pack",
        &PACK_E1_E4,
        (1, 4),
        &served(&[(1, "s1"), (2, "s2"), (3, "s3"), (4, "pack")]),
        &PACK_E1_E4,
    ));
}

#[test]
fn pack_kept_while_it_still_serves_another_episode() {
    assert!(!pack_prunable_after_repoint(
        "pack",
        &PACK_E1_E4,
        (1, 4),
        &served(&[(1, "s1"), (2, "s2"), (3, "pack"), (4, "pack")]),
        &PACK_E1_E4,
    ));
}

#[test]
fn pack_kept_when_an_unserved_episode_is_not_covered_elsewhere() {
    assert!(!pack_prunable_after_repoint(
        "pack",
        &PACK_E1_E4,
        (1, 4),
        &served(&[(1, "s1"), (3, "s3"), (4, "pack")]),
        &[(1, 1), (1, 3), (1, 4)],
    ));
}

#[tokio::test]
async fn pack_prune_counts_only_present_or_just_adopted_coverage() {
    let plan = |adopted: &[&str]| PackPrune {
        tmdb_id: SHOW_TMDB,
        hash: "pack".into(),
        provides: PACK_E1_E4.to_vec(),
        repointed: (1, 4),
        served_by: served(&[(1, "s1"), (2, "s2"), (3, "s3"), (4, "pack")]),
        others: (1..=3u32)
            .map(|e| (format!("s{e}"), vec![(1, e)]))
            .collect(),
        adopted: adopted.iter().map(|h| h.to_string()).collect(),
    };
    let listing = |hashes: &[&str]| -> Vec<Torrent> {
        hashes
            .iter()
            .map(|h| Torrent {
                id: format!("t{h}"),
                hash: h.to_string(),
                ..Default::default()
            })
            .collect()
    };
    assert_eq!(
        plan(&[]).resolve(&listing(&["s1", "S2", "s3", "pack"])),
        vec!["pack".to_string()],
        "every covering copy present (hash match is case-insensitive) → prune"
    );
    assert!(
        plan(&[])
            .resolve(&listing(&["s1", "s3", "pack"]))
            .is_empty(),
        "s2 lapsed off the provider → the pack is the only present holder of E2 → keep"
    );
    assert_eq!(
        plan(&["S2"]).resolve(&listing(&["s1", "s3", "pack"])),
        vec!["pack".to_string()],
        "s2 adopted earlier this tick counts as present even before the listing shows it"
    );
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        Store::in_memory(),
    );
    let judged = PrunePlan::Replaced(ReplacedPrune {
        title: (MediaType::Show, SHOW_TMDB),
        found_for: FoundFor::PackInPlaceOf("x".into()),
        replaced: vec!["x".into()],
        config: app.config.get(),
    })
    .resolve(&app, &[], &staged_movie_swap())
    .await
    .unwrap();
    let pruned = judged.into_iter().flatten();
    assert_eq!(
        pruned.map(|p| p.hash).collect::<Vec<_>>(),
        vec!["x".to_string()],
        "a replaced torrent no record keeps is pruned, whatever the listing"
    );
}

/// Ruling 14 of the releases plan: a pick the pick job swaps in while the pass runs holds its
/// slot against the swap. The pass read no mark, then the film's slot was picked on its copy
/// `hold`: the swap defers, the slot and the mark stay, and the staged copy is rolled back. A
/// mark the pass read that passes over the staged release defers the swap too. A mark the
/// pass read that does not pass it over lets the swap replace the pick.
#[tokio::test]
async fn a_pick_made_while_the_pass_ran_holds_its_slot_against_the_swap() {
    // A mark on the film's slot, by the releases it passes over.
    type Mark<'a> = Option<&'a [&'a str]>;
    // (case, mark before the pass read, mark after it, the swap goes ahead)
    let cases: [(&str, Mark, Mark, bool); 3] = [
        ("picked while the pass ran", None, Some(&[]), false),
        (
            "the pick passes the staged copy over",
            Some(&["hnew"]),
            None,
            false,
        ),
        ("the pick the pass read", Some(&[]), None, true),
    ];
    for (case, before, after, swaps) in cases {
        let (store, app, deleted) = swap_with_staged_record(true).await;
        let pass = UpgradePass::new(&app);
        if let Some(passed_over) = before {
            pick(&store, movie_slot(27205), "hold", passed_over).await;
        }
        decided(&pass).await.unwrap();
        if let Some(passed_over) = after {
            pick(&store, movie_slot(27205), "hold", passed_over).await;
        }
        let r = apply_upgrade(
            &pass,
            staged_movie_swap(),
            replacing_hold(&app),
            Duration::from_secs(300),
        )
        .await;
        let slot = store.get_selection(movie_slot(27205)).await.unwrap().hash;
        if swaps {
            assert!(r.is_ok(), "{case}: {r:?}");
            assert_eq!(slot, "hnew", "{case}");
            assert!(store.stored_slot_picks().await.is_empty(), "{case}");
        } else {
            assert!(matches!(r, Err(SwapSkip::Deferred(_))), "{case}: {r:?}");
            assert_eq!(slot, "hold", "{case}: the pick keeps its slot");
            assert!(
                store
                    .stored_slot_picks()
                    .await
                    .contains_key(&movie_slot(27205)),
                "{case}: the mark stays"
            );
            assert_eq!(
                *deleted.lock().unwrap(),
                ["tnew"],
                "{case}: the staged copy is rolled back, the pick is not deleted"
            );
        }
    }
}

/// Ruling 28 of the releases plan: "Never fetch this" pressed on the staged release after the
/// pass read the turned-away releases stops the swap. The slot stays with `hold`, and the
/// staged copy is rolled back.
#[tokio::test]
async fn a_release_turned_away_while_the_pass_ran_is_not_swapped_in() {
    let (store, app, deleted) = swap_with_staged_record(true).await;
    let pass = UpgradePass::new(&app);
    decided(&pass).await.unwrap();
    turn_away(&store, "hnew", crate::turned_away::Scope::Everything).await;
    let r = apply_upgrade(
        &pass,
        staged_movie_swap(),
        replacing_hold(&app),
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(r, Err(SwapSkip::Deferred(_))), "{r:?}");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert_eq!(
        *deleted.lock().unwrap(),
        ["tnew"],
        "the staged copy is rolled back"
    );
}

/// Ruling 15 of the releases plan: the swap's fresh read of the marks honours a mark as the
/// repoint and dedup do, so a mark on a copy turned away for its slot holds nothing. The film's
/// copy `hold` is turned away, and its slot's mark passes over the staged `hnew`: whether the
/// pass read the mark or it was written afterwards, the swap goes ahead.
#[tokio::test]
async fn a_mark_on_a_turned_away_copy_does_not_hold_back_the_swap() {
    for written_after_the_read in [false, true] {
        let (store, app, _) = swap_with_staged_record(true).await;
        turn_away(&store, "hold", crate::turned_away::Scope::Everything).await;
        let pass = UpgradePass::new(&app);
        if !written_after_the_read {
            pick(&store, movie_slot(27205), "hold", &["hnew"]).await;
        }
        decided(&pass).await.unwrap();
        if written_after_the_read {
            pick(&store, movie_slot(27205), "hold", &["hnew"]).await;
        }
        let r = apply_upgrade(
            &pass,
            staged_movie_swap(),
            replacing_hold(&app),
            Duration::from_secs(300),
        )
        .await;
        assert!(r.is_ok(), "after the read: {written_after_the_read}: {r:?}");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
    }
}
