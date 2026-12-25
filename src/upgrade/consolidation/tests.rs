use super::*;
use crate::acquire::TitleCheck;
use crate::app_state::AppState;
use crate::languages::fixtures::{keep, reading};
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
use crate::release::{self, RawCandidate};
use crate::scraper::MockScraper;
use crate::store::fail_writes::{fail_after_arm_store, syncs_per_commit};
use crate::store::{SelectionEntry, Store};
use crate::torrents::Files;
use crate::upgrade::copies::current_show_hashes;
use crate::upgrade::episodes::{try_upgrade_show, upgrade_show_episodes_and_packs};
use crate::upgrade::pass::{run_upgrade_once_with, SWAPS_PER_PASS};
use crate::upgrade::test_support::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

// ── packs by the points ──────────────────────────────────────────────

/// Rule 23: an episode in HEVC goes into a pack in H.264, which has 15 points less, and the
/// season is one torrent.
#[tokio::test]
async fn a_season_is_gathered_when_no_episode_loses_the_step() {
    let shelf = a_season_of_singles(hevc(q1080_web()), vec![]).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"]);
    let (holds, slots) = left_of(&shelf, &season(3)).await;
    assert_eq!(holds, ["hpack"]);
    assert_eq!(slots, ["hpack"; 3]);
}

#[tokio::test]
async fn a_season_is_not_gathered_when_one_episode_loses_the_step() {
    let shelf = a_season_of_singles(q1080_bluray(), vec![]).await;
    shelf.day().await;
    assert!(shelf.added().is_empty());
    assert_eq!(shelf.holds().await, ["h1", "h2", "h3"]);
}

/// Rule 23, over three days: the HEVC single the season was gathered from is on offer again, and
/// has too few points more to split the pack.
#[tokio::test]
async fn a_gathered_pack_is_not_split_again() {
    let again = english_singles(&season(3), "1080p.WEB-DL");
    let shelf = a_season_of_singles(hevc(q1080_web()), again).await;
    for day in 1..=3 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "day {day}");
        let (holds, slots) = left_of(&shelf, &season(3)).await;
        assert_eq!(holds, ["hpack"], "day {day}");
        assert_eq!(slots, ["hpack"; 3], "day {day}");
    }
}

/// Rule 23: an episode of a ruled-out kind is left aside, whatever it loses.
#[tokio::test]
async fn a_ruled_out_episode_does_not_hold_back_a_pack() {
    let shelf = a_season_of_singles(q1080_bluray(), vec![]).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "day {day}");
        assert_eq!(shelf.holds().await, ["hpack"], "day {day}");
    }
}

/// Rule 19: an episode not read for its picture yet holds the pack back, one whose name says a
/// ruled-out kind too.
#[tokio::test]
async fn an_episode_not_read_yet_does() {
    for quality in [hevc(q1080_web()), q1080_bluray()] {
        let shelf = a_season_of_singles(quality, vec![]).await;
        rule_out(&shelf, |p| p.bluray.never = true).await;
        read_before_the_picture(&shelf.app.store, "h1", "h1/S.S01E01.mkv");
        shelf.day().await;
        assert!(shelf.added().is_empty());
        assert_eq!(shelf.holds().await, ["h1", "h2", "h3"]);
    }
}

/// Ruling 38 of the points plan: `h1` holds a file DMM could not place, so it stays after a
/// consolidation, and has 15 points more than the pack. The pack takes the other slots and
/// leaves that one, which never moves. With two such singles the pack would serve one episode,
/// so it is not staged.
#[tokio::test]
async fn a_pack_leaves_the_slot_of_a_better_copy_that_stays() {
    let episodes = season(3);
    for staying in [1, 2] {
        let mut copies: Vec<_> = [("h1", E1), ("h2", E2), ("h3", E3)]
            .into_iter()
            .map(|(hash, ep)| {
                let better = ep.1 <= staying;
                let quality = if better {
                    hevc(q1080_web())
                } else {
                    q1080_web()
                };
                let mut copy = single(hash, ep, quality, english());
                if let (true, Files::Read(files)) = (better, &mut copy.1.files) {
                    files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
                }
                copy
            })
            .collect();
        copies.reverse();
        let pack = h264_pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
        let shelf = Shelf::with_slots(copies, vec![pack]).await;
        shelf.airs(&episodes);
        shelf.pass().await;
        let after_the_pass = left_of(&shelf, &episodes).await;
        shelf.scan().await;
        let (holds, slots) = left_of(&shelf, &episodes).await;
        assert_eq!(slots, after_the_pass.1, "the scan moves none back");
        if staying == 1 {
            assert_eq!(shelf.added(), ["hpack"]);
            assert_eq!(holds, ["h1", "hpack"]);
            assert_eq!(slots, ["h1", "hpack", "hpack"]);
        } else {
            assert!(shelf.added().is_empty(), "{:?}", shelf.added());
            assert_eq!(holds, ["h1", "h2", "h3"]);
        }
        the_next_day_changes_nothing(&shelf, &episodes, "gathered").await;
    }
}

/// Ruling 38: the better copy of the first episode also holds one TMDB does not list as aired, so
/// the question before staging counts it as staying. The pack turns out to hold that episode
/// too, and the copy that keeps its slot is still not deleted.
#[tokio::test]
async fn a_copy_left_its_slot_is_not_deleted_for_an_episode_that_has_not_aired() {
    let episodes = season(4);
    let held = Shelf::episodes(&[
        (E1, hevc(q1080_web()), english()),
        (episodes[3], hevc(q1080_web()), english()),
    ]);
    let mut copies = vec![held];
    copies.extend([("h2", E2), ("h3", E3)].map(|(h, e)| single(h, e, q1080_web(), english())));
    let pack = h264_pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
    let shelf = Shelf::with_slots(copies, vec![pack]).await;
    shelf.airs(&episodes[..3]);
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hpack"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hold", "hpack"]);
    assert_eq!(slots, ["hold", "hpack", "hpack", "hold"]);
    the_next_day_changes_nothing(&shelf, &episodes, "gathered").await;
}

/// Rule 12 in consolidation: a season pack turned up that beats the pick of an episode, and a
/// better copy of that episode is there already and stays. The copy takes the slot and the pick ends. With
/// two other singles to gather the pack is still taken for them, and with one nothing is fetched.
#[tokio::test]
async fn consolidation_gives_the_slot_of_a_pick_to_a_better_copy() {
    for gathers in [false, true] {
        // It holds an episode of another season too, so no pack of this one takes its place.
        let of_two_seasons = [E2, (2, 1)].map(|(s, e)| {
            let path = format!("hother/S.S{s:02}E{e:02}.mkv");
            episode_file_of(&path, &[(s, e)], q1080_remux())
        });
        let other =
            crate::torrents::fixtures::added_directly(vec![the_show()], of_two_seasons.into());
        let mut copies = vec![
            single("h1", E1, q720_web(), english()),
            single("hpick", E2, q480_web(), english()),
            ("hother", other, vec![english(), english()]),
        ];
        let mut episodes = vec![E1, E2];
        if gathers {
            copies.push(single("h3", E3, q720_web(), english()));
            episodes.push(E3);
        }
        let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&episodes));
        let shelf = Shelf::with_slots(copies, vec![pack]).await;
        shelf.airs(&episodes);
        pick(&shelf.app.store, slot_of(E2), "hpick", &[]).await;
        let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, shelf.day()).await;
        assert!(
            logs.contains("instead of the pick hpick"),
            "{gathers}: {logs}"
        );
        let (holds, slots) = left_of(&shelf, &episodes).await;
        if gathers {
            assert_eq!(holds, ["hother", "hpack"]);
            assert_eq!(slots, ["hpack", "hother", "hpack"]);
        } else {
            assert_eq!(holds, ["h1", "hother"]);
            assert_eq!(slots, ["h1", "hother"]);
        }
        assert_eq!(
            picked_slots(&shelf).await,
            Vec::<String>::new(),
            "{gathers}"
        );
    }
}

/// Finding E5 of the review of Task 6: the scan moves the slot of an episode left alone onto a
/// copy the pack would replace, while consolidation waits for its lock. That copy then keeps
/// the slot, so it is not deleted.
#[tokio::test]
async fn a_copy_given_a_slot_while_consolidation_waits_is_not_deleted() {
    let episodes = season(4);
    let mut protected = single("hx", E1, hevc(q1080_web()), english());
    if let Files::Read(files) = &mut protected.1.files {
        files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
    }
    // It holds an episode that has not aired, so it counts as staying before the pack is known.
    let better = Shelf::episodes(&[
        (E1, hevc(q1080_web()), english()),
        (episodes[3], hevc(q1080_web()), english()),
    ]);
    let better_file = SelectionEntry {
        hash: "hold".into(),
        file_path: Shelf::old_path(E1),
    };
    let mut copies = vec![protected, better];
    copies.extend([("h2", E2), ("h3", E3)].map(|(h, e)| single(h, e, q1080_web(), english())));
    let pack = h264_pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
    let shelf = Arc::new(Shelf::with_slots(copies, vec![pack]).await);
    let store = shelf.app.store.clone();
    store.remove_selection(slot_of(episodes[3])).await.unwrap();
    shelf.airs(&episodes[..3]);
    let scan = shelf.app.redundant_removal.clone().lock_owned().await;
    let pass = tokio::spawn({
        let shelf = shelf.clone();
        async move { shelf.pass().await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while shelf.probed().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the pack is read");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(shelf.serves(slot_of(E1)).await, "hx", "it waits");
    store.put_selection(slot_of(E1), better_file).await.unwrap();
    drop(scan);
    pass.await.unwrap();
    assert_eq!(shelf.serves(slot_of(E2)).await, "hpack");
    assert_eq!(shelf.serves(slot_of(E1)).await, "hold");
    assert_eq!(shelf.holds().await, ["hold", "hpack", "hx"]);
}

/// Rule 34: an episode whose file an admin keeps is left out of consolidation. Its copy sets
/// no bar, keeps its slot and is not deleted, and the pack takes the other episodes.
#[tokio::test]
async fn consolidation_leaves_a_kept_episode_alone() {
    let episodes = season(3);
    let copies = vec![
        single("h1", E1, q1080_remux(), english()),
        single("h2", E2, q720_web(), english()),
        single("h3", E3, q720_web(), english()),
    ];
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    let kept = ("h1/S.S01E01.mkv".to_string(), keep(&[]));
    let store = &shelf.app.store;
    store.keep_files("h1".into(), vec![kept]).await.unwrap();
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["h1", "hpack"]);
    assert_eq!(slots, ["h1", "hpack", "hpack"]);
    the_next_day_changes_nothing(&shelf, &episodes, "kept").await;
}

/// A season held as singles, the first a 1080p REMUX in Russian and the others 720p in
/// English, and a 1080p pack in English on offer.
async fn consolidating_a_russian_episode() -> Shelf {
    let episodes = season(3);
    let copies = vec![
        single("h1", E1, q1080_remux(), russian()),
        single("h2", E2, q720_web(), english()),
        single("h3", E3, q720_web(), english()),
    ];
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    shelf
}

/// Rule 20 in consolidation: a file with the wrong sound sets no bar for the pack.
#[tokio::test]
async fn consolidation_takes_no_bar_from_a_file_with_the_wrong_sound() {
    let shelf = consolidating_a_russian_episode().await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"]);
    let episodes = season(3);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hpack"]);
    assert!(slots.iter().all(|slot| slot == "hpack"), "{slots:?}");
    the_next_day_changes_nothing(&shelf, &episodes, "consolidated").await;
}

/// Rule 24 of the unread-files design in consolidation (ruling 41 of the points plan): two
/// singles at 720p BluRay without their subtitles go into no 1080p pack in WEB, though it has
/// them and more points. Where the pack's name says BluRay and its files WEB, it is staged once
/// and dropped. A BluRay pack takes them.
#[tokio::test]
async fn consolidation_gives_up_no_source_for_a_file_s_subtitles() {
    let episodes = season(2);
    for (name, files, staged, taken) in [
        ("1080p.WEB-DL", "1080p.WEB-DL", 0, false),
        ("1080p.BluRay", "1080p.WEB-DL", 1, false),
        ("1080p.BluRay", "1080p.BluRay", 1, true),
    ] {
        let case = format!("{name} holding {files}");
        let held = || QualitySummary {
            source_tier: 6_000,
            ..q720_web()
        };
        let without = || reading(&["eng"], &[]);
        let copies = vec![
            single("h1", E1, held(), without()),
            single("h2", E2, held(), without()),
        ];
        let mut pack = pack_offer("hpack", files, &in_english_pack(&episodes));
        pack.candidate.description = format!("S.S01.{name}.x265\nRD+");
        let shelf = Shelf::with_slots(copies, vec![pack]).await;
        shelf.airs(&episodes);
        for day in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added().len(), staged, "{case}, day {day}");
            let left = if taken {
                vec!["hpack"]
            } else {
                vec!["h1", "h2"]
            };
            assert_eq!(shelf.holds().await, left, "{case}, day {day}");
        }
    }
}

/// Rule 29: a consolidation in place of a file with the wrong sound, and a pack in place of a
/// season with the wrong sound, each count as one of the 20, and wait once they are used up.
#[tokio::test]
async fn a_pack_in_place_of_files_with_the_wrong_sound_is_one_of_the_20() {
    let ordering = std::sync::atomic::Ordering::Relaxed;
    for used in [SWAPS_PER_PASS - 1, SWAPS_PER_PASS] {
        let taken = used < SWAPS_PER_PASS;
        let shelf = consolidating_a_russian_episode().await;
        let pass = UpgradePass::new(&shelf.app);
        let listing = shelf.app.provider.get_torrents().await.unwrap();
        pass.listing.set(listing).unwrap();
        pass.swaps.store(used, ordering);
        let hashes = shelf.holds().await;
        let aired = |_| async {
            crate::tasks::AiredEpisodes {
                pairs: season(3),
                complete: true,
                ..Default::default()
            }
        };
        let consolidated =
            try_consolidate_show(&pass, SHOW_TMDB, &hashes, &[], &[], Duration::ZERO, &aired).await;
        let case = format!("consolidation, {used} used: {consolidated:?}");
        assert_eq!(shelf.added().len(), usize::from(taken), "{case}");
        assert_eq!(pass.swaps.load(ordering), SWAPS_PER_PASS, "{case}");

        let episodes = season(3);
        let offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &in_english_pack(&episodes),
        )];
        let shelf = Shelf::with_slots(vec![russian_pack(&episodes, q1080_web())], offers).await;
        let pass = UpgradePass::new(&shelf.app);
        let listing = shelf.app.provider.get_torrents().await.unwrap();
        pass.listing.set(listing).unwrap();
        pass.swaps.store(used, ordering);
        let hashes = shelf.holds().await;
        upgrade_show_episodes_and_packs(&pass, SHOW_TMDB, &hashes, Duration::ZERO).await;
        let case = format!("the wrong sound, {used} used");
        assert_eq!(shelf.added().len(), usize::from(taken), "{case}");
        assert_eq!(pass.swaps.load(ordering), SWAPS_PER_PASS, "{case}");
    }
}

/// Ruling V and rule 28 at a consolidation: a pack nobody has read is read whole before the
/// swap, so the singles it replaces go, the scan's dedup leaves the pack, and the next day
/// changes nothing.
#[tokio::test]
async fn an_unread_pack_is_consolidated_and_dedup_then_leaves_it() {
    let episodes = season(2);
    let copies = vec![
        single("h1", E1, q720_web(), english()),
        single("h2", E2, q720_web(), english()),
    ];
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hpack"]);
    shelf.scan().await;
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hpack"]);
    assert_eq!(slots, ["hpack", "hpack"]);
    the_next_day_changes_nothing(&shelf, &episodes, "consolidated").await;
}

/// Ruling V at a consolidation: a pack whose files state no language, beside singles of the
/// same quality that state theirs, would be deleted again by dedup. It is rolled back and remembered, so the next day
/// stages nothing.
#[tokio::test]
async fn a_consolidation_dedup_would_undo_is_not_staged_again() {
    let episodes = season(2);
    let copies = vec![
        single("h1", E1, hevc(q1080_web()), english()),
        single("h2", E2, hevc(q1080_web()), english()),
    ];
    let unstated = || Some(reading(&["?"], &["eng"]));
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &[(E1, unstated()), (E2, unstated())],
    )];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    let before = left_of(&shelf, &episodes).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "day {day}");
        assert_eq!(left_of(&shelf, &episodes).await, before, "day {day}");
    }
}

/// Ruling AB: consolidation takes no pack for a season whose every aired episode an admin
/// keeps a file of, since the pack would take no slot. Nothing is searched for.
#[tokio::test]
async fn consolidation_takes_no_pack_for_a_season_whose_every_episode_is_kept() {
    let episodes = season(2);
    let copies = vec![
        single("h1", E1, q720_web(), english()),
        single("h2", E2, q720_web(), english()),
    ];
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    let store = &shelf.app.store;
    for (hash, path) in [("h1", "h1/S.S01E01.mkv"), ("h2", "h2/S.S01E02.mkv")] {
        let kept = vec![(path.to_string(), keep(&[]))];
        store.keep_files(hash.into(), kept).await.unwrap();
    }
    let before = left_of(&shelf, &episodes).await;
    shelf.day().await;
    assert!(shelf.added().is_empty());
    assert!(shelf.asked().is_empty());
    assert_eq!(left_of(&shelf, &episodes).await, before);
}

/// Rule 34 at a consolidation: a copy of an episode an admin keeps a file of is not pruned,
/// though it holds no kept file itself and another copy left could take its place, since the
/// slot of that episode stays where it is and names it.
#[tokio::test]
async fn consolidation_prunes_no_copy_of_a_kept_episode() {
    let episodes = season(2);
    let both = [E1, (2, 1)];
    let files = both
        .iter()
        .map(|&ep| {
            let path = format!("hboth/S.S{:02}E{:02}.mkv", ep.0, ep.1);
            episode_file_of(&path, &[ep], q1080_web())
        })
        .collect();
    let record = crate::torrents::fixtures::added_directly(vec![the_show()], files);
    let copies = vec![
        single("h1b", E1, q720_web(), english()),
        ("hboth", record, vec![english(), english()]),
        single("h1a", E1, q720_web(), english()),
        single("h2", E2, q720_web(), english()),
    ];
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    let kept = ("h1a/S.S01E01.mkv".to_string(), keep(&[]));
    let store = &shelf.app.store;
    store.keep_files("h1a".into(), vec![kept]).await.unwrap();
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hpack"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["h1a", "h1b", "hboth", "hpack"]);
    assert_eq!(slots, ["h1b", "hpack"]);
}

// ── pure consolidation-decision tests ─────────────────────────────────────

#[test]
fn full_cached_season_pack_no_regression_consolidates() {
    // Owned scattered: E01 (WEB 1080p), E02 (WEB 1080p). Pack: cached BluRay 1080p covering E01-E03.
    let input = ConsolidationInput {
        aired_episodes: vec![1, 2, 3],
        owned_episode_quality: vec![(1, passing(q1080_web())), (2, passing(q1080_web()))],
        pack_cached: true,
        pack_episodes: vec![1, 2, 3],
        pack_quality: crate::release::QualitySummary {
            cached: true,
            source_tier: 6_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        },
    };
    assert!(
        consolidation_target(&input, &default_prefs()),
        "cached full-season pack, no regression → consolidate"
    );
}

#[test]
fn partial_season_pack_is_rejected() {
    let input = ConsolidationInput {
        aired_episodes: vec![1, 2, 3],
        owned_episode_quality: vec![(1, passing(q1080_web())), (2, passing(q1080_web()))],
        pack_cached: true,
        pack_episodes: vec![1, 2], // missing E03
        pack_quality: q1080_bluray(),
    };
    assert!(
        !consolidation_target(&input, &default_prefs()),
        "partial-season pack must not consolidate"
    );
}

#[test]
fn quality_regression_pack_is_rejected() {
    let input = ConsolidationInput {
        aired_episodes: vec![1, 2, 3],
        owned_episode_quality: vec![(1, passing(q2160_remux())), (2, passing(q1080_web()))], // E01 is 2160 REMUX
        pack_cached: true,
        pack_episodes: vec![1, 2, 3],
        pack_quality: q1080_bluray(), // worse than E01 → regression
    };
    assert!(
        !consolidation_target(&input, &default_prefs()),
        "a pack worse than any owned episode must not consolidate"
    );
}

#[test]
fn uncached_pack_is_rejected() {
    let input = ConsolidationInput {
        aired_episodes: vec![1, 2, 3],
        owned_episode_quality: vec![(1, passing(q1080_web()))],
        pack_cached: false,
        pack_episodes: vec![1, 2, 3],
        pack_quality: q1080_bluray(),
    };
    assert!(!consolidation_target(&input, &default_prefs()));
}

#[test]
fn empty_aired_set_is_rejected() {
    let input = ConsolidationInput {
        aired_episodes: vec![],
        owned_episode_quality: vec![],
        pack_cached: true,
        pack_episodes: vec![1, 2, 3],
        pack_quality: q1080_bluray(),
    };
    assert!(
        !consolidation_target(&input, &default_prefs()),
        "empty aired set must not consolidate"
    );
}

#[test]
fn season_owned_quality_includes_packs_and_ranks_unknown_lowest() {
    let rec = |provides: Vec<(u32, u32)>, quality: Option<QualitySummary>| TitleCopy {
        request: movie_req(),
        origin: Origin::AddedDirectly,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides,
        quality,
    };
    // An 8-episode REMUX pack (E1..E8) plus scattered WEB singletons E9, E10.
    let owned = vec![
        (
            "hp".to_string(),
            rec((1..=8).map(|e| (1u32, e)).collect(), Some(q2160_remux())),
        ),
        ("h9".to_string(), rec(vec![(1, 9)], Some(q1080_web()))),
        ("h10".to_string(), rec(vec![(1, 10)], Some(q1080_web()))),
    ];
    // No record at hand: each copy's own quality stands for its episodes.
    let no_records = std::collections::HashMap::new();
    let no_decisions = crate::selection::DecidedTables::default();
    let prefs = default_prefs();
    let q = season_owned_quality(&owned, &no_records, &no_decisions, &prefs, SHOW_TMDB, 1);
    assert_eq!(
        q.len(),
        10,
        "every in-season episode (multi-episode pack + singletons) is represented"
    );
    assert!(
        q.iter()
            .any(|(e, f)| *e == 1 && f.quality.source_tier == q2160_remux().source_tier),
        "the multi-episode REMUX pack's episodes must be included, not just singletons"
    );

    // A candidate WEB full-season pack would downgrade E1..E8 (REMUX) → must be rejected.
    let input = ConsolidationInput {
        aired_episodes: (1..=10).collect(),
        owned_episode_quality: q,
        pack_cached: true,
        pack_episodes: (1..=10).collect(),
        pack_quality: q1080_web(),
    };
    assert!(
        !consolidation_target(&input, &default_prefs()),
        "a WEB pack must not supersede a held higher-quality REMUX pack"
    );

    // A contributor of unknown quality ranks lowest, so it never makes a known pack a
    // regression…
    let mut owned2 = owned;
    owned2.retain(|(h, _)| h != "hp");
    let unknown = QualitySummary {
        unverified: false,
        ..QualitySummary::unknown()
    };
    owned2.push(("hx".to_string(), rec(vec![(1, 11)], Some(unknown))));
    let q2 = season_owned_quality(&owned2, &no_records, &no_decisions, &prefs, SHOW_TMDB, 1);
    assert_eq!(
        q2.len(),
        3,
        "the unknown contributor is represented, not a skip"
    );
    let pack = |q: QualitySummary| ConsolidationInput {
        aired_episodes: vec![9, 10, 11],
        owned_episode_quality: q2.clone(),
        pack_cached: true,
        pack_episodes: vec![9, 10, 11],
        pack_quality: q,
    };
    assert!(
        consolidation_target(&pack(q1080_web()), &default_prefs()),
        "a known pack replaces it"
    );
    // …while an untagged pack axis is the lowest too: a pack with unknown resolution is a
    // regression against a known 1080p episode.
    let mut untagged_res = q1080_bluray();
    untagged_res.resolution = 0;
    assert!(!consolidation_target(&pack(untagged_res), &default_prefs()));
    // One with no recorded quality was not read yet, and holds every pack back (rule 19 of the
    // points design).
    owned2.last_mut().unwrap().1.quality = None;
    let q3 = season_owned_quality(&owned2, &no_records, &no_decisions, &prefs, SHOW_TMDB, 1);
    let over_an_unread_one = ConsolidationInput {
        owned_episode_quality: q3,
        ..pack(q1080_web())
    };
    assert!(!consolidation_target(&over_an_unread_one, &default_prefs()));
}

#[test]
fn season_has_scatter_requires_two_in_season_records() {
    let rec = |provides: Vec<(u32, u32)>| TitleCopy {
        request: movie_req(),
        origin: Origin::AddedDirectly,
        added_at: 1,
        status: OwnedStatus::Verified,
        provides,
        quality: Some(q1080_web()),
    };
    // A single in-season record → no scatter to merge (consolidating it is a lateral A→B→A churn).
    let one = vec![("h1".to_string(), rec(vec![(1, 1)]))];
    assert!(
        !season_has_scatter(&one, 1),
        "one in-season record is not scatter — must not consolidate (avoids daily flip-flop)"
    );
    // Two scattered singletons of the same season → genuine scatter, consolidate.
    let two = vec![
        ("h1".to_string(), rec(vec![(1, 1)])),
        ("h2".to_string(), rec(vec![(1, 2)])),
    ];
    assert!(
        season_has_scatter(&two, 1),
        "two in-season records are scatter"
    );
    // Records of a DIFFERENT season don't count toward this season's scatter.
    let other = vec![
        ("h1".to_string(), rec(vec![(1, 1)])),
        ("h2".to_string(), rec(vec![(2, 1)])),
    ];
    assert!(
        !season_has_scatter(&other, 1),
        "a different season's record must not count toward this season's scatter"
    );
}

fn owned_two() -> Vec<(String, TitleCopy)> {
    vec![
        ("e1".to_string(), ep_record(1, 1, q1080_web())),
        ("e2".to_string(), ep_record(1, 2, q1080_web())),
    ]
}
fn group_two() -> Vec<String> {
    vec!["e1".to_string(), "e2".to_string()]
}

// ── show-consolidation orchestration tests ─────────────────────────────────
//
// These exercise `try_consolidate_show`'s destructive multi-step body (stage cached full-season
// pack → record owned with full-season `provides` → repoint episode `selection` slots → prune the
// superseded scattered episode torrents) and its recovery branches. They call the extracted
// `consolidate_show_seasons` directly with an aired-episode set, so they stay fully
// deterministic and offline. The `try_consolidate_show` / `try_upgrade_show` wrappers take the
// aired lookup injected (`canned_aired`), and are driven offline the same way.

#[tokio::test]
async fn idle_show_with_cached_full_season_pack_consolidates_repoints_and_prunes() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;

    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    // S01 aired E01-E02 (deterministic, injected — no TMDB call). No season copy is read.
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "a clean consolidation returns Ok");

    // The pack is recorded owned+verified with the FULL-season provides.
    let pack = store
        .get_owned("hpack".into())
        .await
        .expect("pack recorded owned+verified");
    assert_eq!(pack.status, OwnedStatus::Verified);
    assert_eq!(
        pack.provides,
        vec![(1, 1), (1, 2)],
        "pack provides the full season"
    );
    // Both episode selection slots are repointed to the pack.
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hpack",
        "E01 slot repointed to the pack"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
            .await
            .unwrap()
            .hash,
        "hpack",
        "E02 slot repointed to the pack"
    );
    // The superseded scattered episode torrents are pruned (provider + owned records).
    assert!(
        store.get_owned("e1".into()).await.is_none(),
        "e1 pruned from owned"
    );
    assert!(
        store.get_owned("e2".into()).await.is_none(),
        "e2 pruned from owned"
    );
    let d = deleted.lock().unwrap();
    assert!(
        d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
        "both scattered episode torrents deleted from the provider"
    );
    assert!(
        !d.contains(&"tpack".to_string()),
        "the adopted pack is NOT deleted"
    );
}

/// No pack holds the whole of a TMDB season the search has as two, so none is searched for. A
/// season it has as one of its own is consolidated as before.
#[tokio::test]
async fn a_season_split_by_the_search_is_not_consolidated() {
    for split in [true, false] {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let numbering = season_one_at_the_search(split);
        let row = crate::numbering::fixtures::row_in_force("tt9", numbering);
        store.put_numbering(SHOW_TMDB, row).await.unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper.clone(), provider, store.clone());
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(scraper.call_count(), usize::from(!split), "split={split}");
        assert_eq!(added.lock().unwrap().is_empty(), split, "split={split}");
    }
}

/// The show's translation was read under another IMDb id than its copies carry. Consolidation
/// searches by the id the translation was read under, so the search translates the season by
/// the numbering the pack is read by, and the pack is consolidated as with one id.
#[tokio::test]
async fn consolidation_searches_by_the_id_the_translation_was_read_under() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let row =
        crate::numbering::fixtures::row_in_force("tt0000123", season_one_at_the_search(false));
    store.put_numbering(SHOW_TMDB, row).await.unwrap();
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(scraper.clone(), provider, store.clone());
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(scraper.asked(), ["tt0000123"]);
    assert!(!added.lock().unwrap().is_empty());
}

/// Ruling 29 for consolidation: each episode of the season is a single added directly that also
/// holds a file DMM could not place, so rule 40 keeps every single after a consolidation, and a
/// pack of the same rank would only duplicate them: dedup would remove it. So it is never
/// staged. Over two visits, with dedup between them, nothing is added.
#[tokio::test]
async fn a_pack_of_equal_rank_is_not_staged_over_singles_that_stay() {
    use crate::torrents::fixtures::{added_directly, episode_file, unplaced};
    let store = mem_store().await;
    let pack_q = QualitySummary::of(&release::parse(&season_pack_candidate()));
    let show = crate::torrents::HeldTitle {
        spoken_languages: Some(vec![]),
        ..crate::torrents::fixtures::show(SHOW_TMDB, "S", "2019")
    };
    let mut infos = vec![pack_info()];
    for (hash, e) in [("e1", 1), ("e2", 2)] {
        let path = format!("E{e}/S.S01E0{e}.1080p.BluRay.mkv");
        let extra = format!("E{e}/Something Else.mkv");
        let single = added_directly(
            vec![show.clone()],
            vec![
                crate::torrents::FileRecord {
                    quality: Some(pack_q.clone()),
                    ..episode_file(&path, 2_000_000_000, SHOW_TMDB, &[(1, e)])
                },
                unplaced(&extra, 900_000_000),
            ],
        );
        store.put_placed(hash.into(), single).await.unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: hash.into(),
                    file_path: path.clone(),
                },
            )
            .await
            .unwrap();
        infos.push(listed_files(&format!("t{hash}"), hash, &[&path, &extra]));
    }
    // As the last scan cached them. Dedup counts no copy without its file list.
    let cached = infos.iter().map(|info| (info.id.clone(), info.clone()));
    store.put_infos(cached.collect()).await.unwrap();
    let listing = show_listing();
    let provider = MockProvider {
        torrents: listing.clone(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        ..Default::default()
    };
    let added = provider.added.clone();
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, Arc::new(provider), store.clone());

    for _ in 0..2 {
        let mut owned = Vec::new();
        for hash in group_two() {
            let rec = store.get_torrent(hash.clone()).await.unwrap();
            owned.push((hash, rec.copy_of(MediaKind::Series, SHOW_TMDB).unwrap()));
        }
        let pass = UpgradePass::new(&app);
        pass.listing.set(listing.clone()).unwrap();
        let res = consolidate_show_seasons(
            &pass,
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        let files = vec![
            episode_file(
                "S.S01E01.1080p.BluRay.mkv",
                2_000_000_000,
                SHOW_TMDB,
                &[(1, 1)],
            ),
            episode_file(
                "S.S01E02.1080p.BluRay.mkv",
                2_000_000_000,
                SHOW_TMDB,
                &[(1, 2)],
            ),
        ];
        dedup_after_the_idle_window(&app, "hpack", files, &infos).await;
    }

    let added = added.lock().unwrap().clone();
    assert!(added.is_empty(), "staged: {added:?}");
}

#[tokio::test]
async fn multi_season_complete_series_pack_is_rejected() {
    // A "complete series" pack (covers >1 season) must be rejected as a consolidation target — it
    // would leave its other seasons recorded-owned but un-repointed/un-pruned. The staged pack is
    // dropped and the scattered episodes keep their selection untouched.
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    // The staged pack ALSO contains a season-2 file → multi-season, not a single-season pack.
    let mut info = pack_info();
    info.files.push(TorrentFile {
        id: 2,
        path: "S.S02E01.1080p.BluRay.mkv".into(),
        bytes: 2_000_000_000,
        selected: 1,
    });
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(info),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(
        res.is_ok(),
        "the season loop completes (nothing consolidated)"
    );

    assert!(
        store.get_owned("hpack".into()).await.is_none(),
        "a multi-season pack must NOT be adopted"
    );
    assert!(
        store.get_owned("e1".into()).await.is_some()
            && store.get_owned("e2".into()).await.is_some(),
        "scattered episodes untouched"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "e1",
        "selection unchanged"
    );
    let d = deleted.lock().unwrap();
    assert!(
        d.contains(&"tpack".to_string()),
        "the rejected multi-season pack is dropped (deleted)"
    );
    assert!(
        !d.contains(&"te1".to_string()) && !d.contains(&"te2".to_string()),
        "no episode torrent is pruned when the pack is rejected"
    );
}

#[tokio::test]
async fn consolidation_falls_through_rejected_pack_to_the_next_candidate() {
    // Two ranked pack candidates: the top-scored one (1080p REMUX) resolves to a MULTI-SEASON
    // pack (rejected), the next (1080p BluRay) is a clean full-season pack. Consolidation must
    // fall through IN-TICK and adopt the second — the same in-tick fall-through the movie and
    // per-episode paths have; every other consolidate test seeds only ONE candidate.
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await; // e1=S01E01, e2=S01E02 (q1080_web)

    // Both are 1080p HEVC cached; REMUX earns more than BluRay, so `hbad` is tried first.
    let bad = RawCandidate {
        name: "S.2019.S01.1080p.BluRay.REMUX.x265".into(),
        description: "REMUX\nRD+".into(),
        info_hash: "hbad".into(),
        file_idx: None,
        file_name: None,
    };
    let good = RawCandidate {
        name: "S.2019.S01.1080p.BluRay.x265".into(),
        description: "BluRay\nRD+".into(),
        info_hash: "hgood".into(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![bad, good],
        ..Default::default()
    });

    let mut by_id = std::collections::HashMap::new();
    // hbad → multi-season (S01E01, S01E02, S02E01) ⇒ rejected + deleted, fall through.
    by_id.insert(
        "hbad".to_string(),
        TorrentInfo {
            id: "hbad".into(),
            hash: "hbad".into(),
            status: "downloaded".into(),
            files: vec![
                TorrentFile {
                    id: 0,
                    path: "S.S01E01.1080p.REMUX.mkv".into(),
                    bytes: 3_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 1,
                    path: "S.S01E02.1080p.REMUX.mkv".into(),
                    bytes: 3_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 2,
                    path: "S.S02E01.1080p.REMUX.mkv".into(),
                    bytes: 3_000_000_000,
                    selected: 1,
                },
            ],
            links: vec![
                "https://cdn/b0".into(),
                "https://cdn/b1".into(),
                "https://cdn/b2".into(),
            ],
            ..Default::default()
        },
    );
    // hgood → clean single-season pack (S01E01, S01E02) ⇒ adopted.
    by_id.insert(
        "hgood".to_string(),
        TorrentInfo {
            id: "hgood".into(),
            hash: "hgood".into(),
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
            links: vec!["https://cdn/g0".into(), "https://cdn/g1".into()],
            ..Default::default()
        },
    );

    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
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
        ],
        torrent_info_by_id: by_id,
        resolved_url: Some("https://cdn/g0".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "consolidation completes after falling through");

    // The SECOND candidate (hgood) is adopted with the full-season provides.
    let pack = store
        .get_owned("hgood".into())
        .await
        .expect("the second candidate must be adopted");
    assert_eq!(pack.provides, vec![(1, 1), (1, 2)]);
    assert!(
        store.get_owned("hbad".into()).await.is_none(),
        "the rejected multi-season pack must NOT be recorded owned"
    );
    // Both episode slots repoint to the adopted pack, and the scattered singletons are pruned.
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hgood"
    );
    assert!(store.get_owned("e1".into()).await.is_none());
    let d = deleted.lock().unwrap();
    assert!(
        d.contains(&"hbad".to_string()),
        "the rejected pack is deleted"
    );
    assert!(
        d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
        "scattered episode torrents pruned after adopting the second candidate"
    );
}

#[tokio::test]
async fn show_consolidation_drops_staged_pack_when_listing_unavailable() {
    // The pack stages, but the provider listing (fetched for the prune) is UNAVAILABLE → the
    // staged pack is dropped and the operation deferred, leaving the per-episode content intact.
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        // The first get_torrents is the pre-add presence check (`add_staging_candidate`); the
        // second is the post-stage prune listing → fail it there.
        fail_get_torrents_after: Some(1),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(
        matches!(res, Err(UpgradeSkip::Deferred(_))),
        "a listing-fetch failure defers (cursor unstamped)"
    );

    assert!(
        store.get_owned("hpack".into()).await.is_none(),
        "the staged pack must not be recorded when the listing is unavailable"
    );
    assert!(
        deleted.lock().unwrap().contains(&"tpack".to_string()),
        "the staged pack must be dropped (deleted) on rollback"
    );
    assert!(
        store.get_owned("e1".into()).await.is_some()
            && store.get_owned("e2".into()).await.is_some(),
        "the existing per-episode content is intact"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "e1",
        "selection unchanged"
    );
}

/// A read of another title's torrent doesn't hold consolidation back.
#[tokio::test]
async fn show_consolidation_ignores_a_read_of_another_title() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    app.read_activity.touch("hsomeotherfilm").await;

    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "consolidation goes ahead: {res:?}");
    assert!(store.get_owned("hpack".into()).await.is_some());
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hpack"
    );
}

#[tokio::test]
async fn show_consolidation_skips_staging_when_a_season_copy_is_read() {
    // A copy of the season is being read BEFORE staging, so the pre-stage read check defers
    // immediately: the pack is never added/selected/probed (no wasted provider work + CDN probe
    // that the post-stage read check would only roll back), and per-episode content stays
    // intact. Mirrors the movie / per-episode / whole-pack paths, which all check the
    // copies they change before staging.
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    // A player is reading one of the scattered episodes the pack would replace.
    app.read_activity.touch("e2").await;

    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(
        matches!(res, Err(UpgradeSkip::Deferred(_))),
        "a read of a season copy defers consolidation"
    );

    assert!(
        store.get_owned("hpack".into()).await.is_none(),
        "no pack recorded while a season copy is read"
    );
    assert!(
        !deleted.lock().unwrap().contains(&"tpack".to_string()),
        "the pack is never staged (so never deleted) while a season copy is read pre-stage"
    );
    assert!(
        store.get_owned("e1".into()).await.is_some()
            && store.get_owned("e2".into()).await.is_some(),
        "per-episode content intact"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "e1",
        "selection unchanged"
    );
    assert!(
        !deleted.lock().unwrap().contains(&"te1".to_string()),
        "no episode torrent is pruned"
    );
}

#[tokio::test]
async fn show_consolidation_repoint_failure_defers_prune() {
    // If a `put_selection` repoint fails partway, the prune MUST be deferred — a scattered episode
    // whose slot still points at the about-to-be-deleted hash must never be orphaned. Nothing may
    // be deleted on the provider: the pack's own records have committed, so the staged pack is
    // left for the duplicate-dedup pass. The store lets the commits of the staging intent, the
    // probe's reading and the pack's record through and fails from the first repoint on.
    let (store, switch) = fail_after_arm_store();
    seed_two_scattered_episodes(&store).await;
    let per_commit = syncs_per_commit(&store, &switch).await;

    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    // Arm AFTER seeding: the staging intent (opened, then given the torrent id), the probe's
    // reading and the pack's record (written, then the intent closed) commit; the selection
    // repoint fails.
    switch.arm_after(5, per_commit);
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(
        matches!(res, Err(UpgradeSkip::Deferred(_))),
        "a failed repoint defers the prune"
    );

    // The prune was DEFERRED: no torrent may be deleted (neither the scattered episodes — the
    // whole point — nor the staged pack, which the repoint-fail branch intentionally leaves for
    // the duplicate-dedup pass to reclaim later).
    assert!(
        deleted.lock().unwrap().is_empty(),
        "nothing may be deleted when the selection repoint failed"
    );

    // Disarm and read through a fresh database, then confirm the per-episode content survives.
    switch.disarm();
    let store = switch.reopen();
    assert!(
        store.get_owned("hpack".into()).await.is_some(),
        "the pack's record committed: the failure was the repoint's"
    );
    assert!(
        store.get_owned("e1".into()).await.is_some()
            && store.get_owned("e2".into()).await.is_some(),
        "scattered episodes are NOT pruned"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "e1",
        "E01 slot still points at its scattered episode"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
            .await
            .unwrap()
            .hash,
        "e2",
        "E02 slot still points at its scattered episode"
    );
}

#[tokio::test]
async fn show_consolidation_record_write_failure_drops_the_staged_pack() {
    // The pack's owned-record write fails: the staged pack is deleted (by the id the add
    // returned) so a later tick can stage it afresh — left in the account, it could never be
    // staged again — and the season is deferred with the scattered episodes untouched.
    let (store, switch) = fail_after_arm_store();
    seed_two_scattered_episodes(&store).await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    // The staging intent (opened, then given the torrent id) and the readings of the pack's two
    // files commit; the record write fails.
    let per_commit = syncs_per_commit(&store, &switch).await;
    switch.arm_after(4, per_commit);
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert_eq!(*deleted.lock().unwrap(), vec!["tpack".to_string()]);
    switch.disarm();
    let store = switch.reopen();
    for (e, h) in [(1, "e1"), (2, "e2")] {
        assert!(store.get_owned(h.into()).await.is_some());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .unwrap()
                .hash,
            h
        );
    }
}

#[tokio::test]
async fn show_consolidation_skips_a_season_left_partially_repointed() {
    // Guards the recovery behaviour documented at the repoint-failure branch: after a PARTIAL
    // repoint (pack owned-record persisted, E01 repointed to the pack, E02's repoint failed so its
    // slot still points at the scattered singleton, and the deferred prune left both singletons
    // owned), the NEXT consolidation tick must NOT re-run — `already_pack` sees the persisted pack
    // covering the season and short-circuits it. So nothing is deleted (no re-consolidation churn),
    // both scattered singletons persist (recovery is the duplicate-dedup pass's job, not
    // consolidation's), and — critically — no selection slot resolves to a deleted/absent hash.
    let store = mem_store().await;
    // The residue a partial repoint leaves: two scattered singletons still owned + the pack owned.
    seed_two_scattered_episodes(&store).await;
    let pack = TitleCopy {
        provides: vec![(1, 1), (1, 2)],
        ..ep_record(1, 1, q1080_bluray())
    };
    store.put_read("hpack".into(), pack.clone()).await.unwrap();
    // E01 was repointed to the pack; E02's repoint failed, so its slot still points at the singleton.
    store
        .put_selection(
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            SelectionEntry {
                hash: "hpack".into(),
                file_path: "S.S01E01.1080p.BluRay.mkv".into(),
            },
        )
        .await
        .unwrap();

    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());

    // The current store state (both singletons + the pack) is what this tick observes.
    let owned = vec![
        ("e1".to_string(), ep_record(1, 1, q1080_web())),
        ("e2".to_string(), ep_record(1, 2, q1080_web())),
        ("hpack".to_string(), pack),
    ];
    let group = vec!["e1".to_string(), "e2".to_string(), "hpack".to_string()];
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group,
        &copies_of(&app, &owned).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(
        matches!(res, Ok(())),
        "a season already covered by a persisted pack is skipped (no re-consolidation)"
    );
    assert!(
        deleted.lock().unwrap().is_empty(),
        "the redundant scattered singletons are NOT deleted by consolidation (dedup's job)"
    );
    assert!(
        store.get_owned("e1".into()).await.is_some()
            && store.get_owned("e2".into()).await.is_some(),
        "both scattered singletons persist until the duplicate-dedup pass reclaims them"
    );
    // No slot may resolve to a deleted/absent hash: E01 → pack (present), E02 → e2 (present).
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hpack",
        "E01 stays repointed at the present pack"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
            .await
            .unwrap()
            .hash,
        "e2",
        "E02's failed-repoint slot still points at its present scattered singleton"
    );
}

/// Consolidation reads a staged pack's episodes as `observe` records them, so a pack whose
/// files name their episodes with no code under an explicit season folder is adopted, with every
/// episode in `provides` and each slot on its file; and it title-checks the file by its whole
/// path and the torrent name.
#[tokio::test]
async fn consolidation_adopts_a_codeless_pack_under_an_explicit_season() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let name = "S.2019.S01.1080p.BluRay";
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(codeless_season_pack_info("tpack", "hpack", name)),
        resolved_url: Some("https://cdn/c1".into()),
        ..Default::default()
    });
    let validator = Arc::new(RecordingValidator::default());
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        validator.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    let pack = store
        .get_owned("hpack".into())
        .await
        .expect("the code-less pack is adopted");
    assert_eq!(pack.provides, vec![(1, 1), (1, 2)]);
    for (e, file) in [(1, "E01 - A.mkv"), (2, "E02 - B.mkv")] {
        let sel = store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
            .await
            .unwrap();
        assert_eq!(sel.hash, "hpack");
        assert_eq!(sel.file_path, format!("{name}/Season 01/{file}"));
    }
    assert_eq!(
        *validator.seen.lock().unwrap(),
        vec![(format!("{name}/Season 01/E01 - A.mkv"), name.to_string())]
    );
}

/// Finding 6 of the account move's review: consolidation searches once per scattered season,
/// so it checks for a waiting switch before each season's search.
#[tokio::test]
async fn consolidation_searches_no_further_season_once_a_move_is_waiting() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(scraper.clone(), provider, store.clone());
    let (run, switching) = a_move_waits(&app).await;
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Busy(_))), "{res:?}");
    assert!(scraper.asked().is_empty(), "no season is searched");
    assert!(added.lock().unwrap().is_empty());
    drop(run);
    assert!(switching.await.unwrap());
}

#[tokio::test]
async fn consolidation_never_adopts_a_wrong_language_pack() {
    // English 1080p WEB singles; the only cached full-season pack is a 1080p BluRay tagged
    // Russian (name + 🇷🇺). It passes the tier/resolution gate and, with untagged audio, the
    // probe — but adopting it would delete the English singles, and (a2) would never split it
    // back (the singles are a lower tier). Nothing is staged.
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "S.2019.S01.1080p.BluRay.x265.Rus\n🇷🇺\nRD+".into(),
                info_hash: "hpack".into(),
                file_idx: None,
                file_name: None,
            }],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(added.lock().unwrap().clone(), Vec::<String>::new());
    assert!(deleted.lock().unwrap().is_empty());
    for (e, h) in [(1, "e1"), (2, "e2")] {
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .unwrap()
                .hash,
            h
        );
    }
}

/// A busy provider stops consolidation at its first pack's staging add: the next pack is not
/// staged, and consolidation returns `Busy` so the pass ends.
#[tokio::test]
async fn a_busy_provider_stops_consolidation() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let mut second = season_pack_candidate();
    second.description = "S.2019.S01.1080p.WEB-DL.x265\nRD+".into();
    second.info_hash = "hpack2".into();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet_busy: true,
        added: added.clone(),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate(), second],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Busy(_))), "{res:?}");
    assert_eq!(
        added.lock().unwrap().len(),
        1,
        "one add met the busy provider"
    );
    assert!(deleted.lock().unwrap().is_empty());
    assert!(store.get_owned("e1".into()).await.is_some());
    assert!(store.get_owned("e2".into()).await.is_some());
}

#[tokio::test]
async fn consolidation_rejects_unverifiable_pack() {
    // Consolidation adopts only a probe `Pass`: a full-season pack whose tracks can't be checked
    // is dropped and the scattered (checked) episodes keep their selections.
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with_prober(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        unverifiable_prober(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "evaluated to completion: {res:?}");
    assert!(store.get_owned("hpack".into()).await.is_none());
    for (e, h) in [(1, "e1"), (2, "e2")] {
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .unwrap()
                .hash,
            h
        );
        assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
    }
    let d = deleted.lock().unwrap().clone();
    assert!(d.contains(&"tpack".to_string()), "staged pack dropped");
    assert!(!d.contains(&"te1".to_string()) && !d.contains(&"te2".to_string()));
    assert!(
        !store
            .is_blacklisted(MediaKind::Series, SHOW_TMDB, "hpack".into())
            .await
    );
}

/// Rule 31: consolidation keeps, as it was, an older pack added directly that holds a file DMM
/// could not place, whose episodes the new season pack covers; only its slots move. One whose
/// files are all placed on episodes is pruned. The scattered single is pruned either way, and
/// every slot moves to the new pack.
#[tokio::test]
async fn consolidation_keeps_a_superseded_pack_holding_a_file_with_no_episode_code() {
    for unplaced in [true, false] {
        let opack = show_torrent(Origin::AddedDirectly, older_pack_files(unplaced));
        let c = consolidate_over_an_older_pack(&opack).await;
        assert_consolidated(&c, &format!("unplaced={unplaced}")).await;
        assert_eq!(
            c.store.get_torrent("opack".into()).await,
            unplaced.then_some(opack),
            "unplaced={unplaced}: the older pack is kept only while it holds a file DMM could not place"
        );
        assert_eq!(
            c.deleted.contains(&"topack".to_string()),
            !unplaced,
            "{:?}",
            c.deleted
        );
    }
}

/// Rule 31 protects only a torrent added directly: consolidation prunes an older pack DMM
/// fetched whose episodes the new season pack covers, though it holds a file DMM could not
/// place.
#[tokio::test]
async fn consolidation_prunes_a_fetched_pack_holding_a_file_dmm_could_not_place() {
    let opack = show_torrent(Origin::Fetched, older_pack_files(true));
    let c = consolidate_over_an_older_pack(&opack).await;
    assert_consolidated(&c, "fetched").await;
    assert!(c.store.get_torrent("opack".into()).await.is_none());
    assert!(c.deleted.contains(&"topack".to_string()), "{:?}", c.deleted);
}

/// Consolidation judges each owned episode by the file it is served from, as dedup does, not
/// by a pack's largest file. Here the older pack's largest file has no quality and its E02 file
/// is at 2160p, which is allowed, so no 1080p pack may supersede it: nothing is staged, nothing
/// pruned and no slot moves.
#[tokio::test]
async fn consolidation_judges_each_episode_by_its_own_file_and_keeps_one_at_2160p() {
    let opack = show_torrent(
        Origin::Fetched,
        vec![
            crate::torrents::FileRecord {
                bytes: 3_000_000_000,
                ..on_episode("Old/S.S01E01.mkv", SHOW_TMDB, (1, 1), None)
            },
            on_episode("Old/S.S01E02.mkv", SHOW_TMDB, (1, 2), Some(q2160_remux())),
        ],
    );
    let c = consolidate_over_an_older_pack(&opack).await;
    assert!(c.res.is_ok(), "{:?}", c.res);
    assert!(c.added.is_empty(), "nothing is staged: {:?}", c.added);
    assert!(c.deleted.is_empty(), "nothing is deleted: {:?}", c.deleted);
    assert_eq!(c.store.get_torrent("opack".into()).await, Some(opack));
    for (e, h) in [(1, "opack"), (2, "opack"), (3, "e3")] {
        assert_eq!(slot_hash(&c.store, e).await, h, "E{e} keeps its slot");
    }
}

/// Consolidation judges a staged season pack by its own files, as phase (a2) and dedup will
/// read them once it is placed, and not by its release alone. Two 1080p BluRay singles: a pack
/// released as 1080p BluRay whose files are named 1080p WEB-DL loses more than the step on
/// their source, so it is dropped, remembered and not adopted, and the singles keep their
/// slots. The same release with its files named BluRay is adopted as before.
#[tokio::test]
async fn consolidation_adopts_a_pack_only_when_its_files_read_as_well_as_the_owned_episodes() {
    for named in ["WEB-DL", "BluRay"] {
        assert_consolidation_of_a_pack(
            named,
            (1..=2u32)
                .map(|e| (format!("S.S01E{e:02}.1080p.{named}.mkv"), 2_000_000_000))
                .collect(),
            named == "BluRay",
        )
        .await;
    }
}

/// Consolidation judges each episode at both the files that matter once the pack is placed:
/// the one its slot will name, the first listed, and the one phase (a2) and dedup will read,
/// the largest. A pack that lists each episode twice is adopted only when neither is below the
/// owned 1080p BluRay single. A smaller WEB-DL file listed first would be what the episode
/// plays; a larger WEB-DL file listed second would be what phase (a2) splits the pack for.
#[tokio::test]
async fn consolidation_judges_each_episode_at_the_file_its_slot_names_and_at_its_largest() {
    let twice = |first: &str, second: &str| -> Vec<(String, u64)> {
        let mut files = Vec::new();
        for (folder, tag, bytes) in [("A", first, 1_500_000_000), ("B", second, 2_000_000_000)] {
            for e in 1..=2u32 {
                files.push((format!("P/{folder}/S.S01E{e:02}.1080p.{tag}.mkv"), bytes));
            }
        }
        files
    };
    assert_consolidation_of_a_pack(
        "worse file first, larger file as good",
        twice("WEB-DL", "BluRay"),
        false,
    )
    .await;
    assert_consolidation_of_a_pack(
        "good file first, larger file worse",
        twice("BluRay", "WEB-DL"),
        false,
    )
    .await;
    assert_consolidation_of_a_pack("both files good", twice("BluRay.x265", "BluRay.x264"), true)
        .await;
}

/// Consolidation of the cached season pack `hpack`, released 1080p BluRay and holding `files`
/// (path, bytes), over two owned 1080p BluRay HEVC singles, `e1` and `e2`, which serve E01 and
/// E02.
/// `adopted` says whether the pack is adopted: then every slot moves to it and the singles are
/// pruned. Otherwise the staged pack is deleted and remembered, and the singles keep their
/// slots.
async fn assert_consolidation_of_a_pack(case: &str, files: Vec<(String, u64)>, adopted: bool) {
    let store = mem_store().await;
    let owned: Vec<(String, TitleCopy)> = (1..=2u32)
        .map(|e| (format!("e{e}"), ep_record(1, e, hevc(q1080_bluray()))))
        .collect();
    for (e, (hash, rec)) in (1u32..).zip(&owned) {
        store.put_read(hash.clone(), rec.clone()).await.unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: hash.clone(),
                    file_path: format!("{hash}.mkv"),
                },
            )
            .await
            .unwrap();
    }
    let info = TorrentInfo {
        links: (1..=files.len())
            .map(|i| format!("https://cdn/p{i}"))
            .collect(),
        files: (0u32..)
            .zip(&files)
            .map(|(id, (path, bytes))| TorrentFile {
                id,
                path: path.clone(),
                bytes: *bytes,
                selected: 1,
            })
            .collect(),
        ..pack_info()
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(info),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![season_pack_candidate()],
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{case}: {res:?}");
    for e in 1..=2u32 {
        let expected = if adopted {
            "hpack".to_string()
        } else {
            format!("e{e}")
        };
        assert_eq!(slot_hash(&store, e).await, expected, "{case}: E{e}");
    }
    assert_eq!(
        store.get_owned("hpack".into()).await.is_some(),
        adopted,
        "{case}: adopted?"
    );
    let d = deleted.lock().unwrap().clone();
    if adopted {
        assert!(
            d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
            "{case}: {d:?}"
        );
    } else {
        assert_eq!(
            d,
            vec!["tpack".to_string()],
            "{case}: the staged pack is dropped"
        );
    }
    assert_eq!(
        known_lesser_pack(&UpgradePass::new(&app), (SHOW_TMDB, 1, "hpack")),
        !adopted,
        "{case}: remembered?"
    );
}

/// Phase (a2) and consolidation never undo each other. A pack DMM fetched, released as 1080p
/// BluRay with files named 1080p WEB-DL, is read at its files: phase (a2) splits it into better
/// 1080p BluRay singles and prunes it. The same visit's consolidation finds the same pack, which
/// counts by its files now that they were read (rule 17 of the points design), below the
/// singles, and does not stage it. The next visit stages nothing.
#[tokio::test]
async fn a_pack_phase_two_split_is_not_folded_back_by_consolidation() {
    assert_a_split_pack_is_not_folded_back(
        (1..=2u32)
            .map(|e| (e, format!("P/S.S01E{e:02}.1080p.WEB-DL.mkv"), 2_000_000_000))
            .collect(),
        true,
    )
    .await;
}

/// A pack that lists each episode twice is judged at the file it serves the episode from: here
/// the smaller one named BluRay, though a larger one is named WEB-DL. The BluRay singles to be
/// had are no better than that, so phase (a2) leaves the pack as it is. With both files named
/// WEB-DL it splits it, and consolidation does not fold it back (ruling 114 of the points
/// plan).
#[tokio::test]
async fn a_pack_holding_an_episode_twice_is_judged_at_the_file_it_serves() {
    for (smaller, splits) in [("BluRay", false), ("WEB-DL", true)] {
        let mut files = Vec::new();
        for (folder, tag, bytes) in [
            ("A", smaller, 1_500_000_000),
            ("B", "WEB-DL", 2_000_000_000),
        ] {
            for e in 1..=2u32 {
                files.push((e, format!("P/{folder}/S.S01E{e:02}.1080p.{tag}.mkv"), bytes));
            }
        }
        assert_a_split_pack_is_not_folded_back(files, splits).await;
    }
}

/// Two visits of the show pass (`try_upgrade_show`) over PACK, a pack DMM fetched for the show,
/// released 1080p BluRay and holding `files` (episode, path, bytes), each placed on its episode
/// at the release's quality, as the scan places it. 1080p BluRay singles of E01 and E02 are to
/// be had, and the pack is a cached candidate under E01's query. When it `splits`, the first
/// visit's phase (a2) splits the pack and prunes it, and else it leaves the pack. The second
/// visit stages and deletes nothing.
async fn assert_a_split_pack_is_not_folded_back(files: Vec<(u32, String, u64)>, splits: bool) {
    let placed = show_torrent(
        Origin::Fetched,
        files
            .iter()
            .map(|(e, path, bytes)| crate::torrents::FileRecord {
                bytes: *bytes,
                ..on_episode(path, SHOW_TMDB, (1, *e), Some(q1080_bluray()))
            })
            .collect(),
    );
    let files: Vec<TorrentFile> = (0u32..)
        .zip(&files)
        .map(|(id, (_, path, bytes))| TorrentFile {
            id,
            path: path.clone(),
            bytes: *bytes,
            selected: 1,
        })
        .collect();
    let release = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.BluRay.x264\nRD+".into(),
        info_hash: PACK.into(),
        file_idx: None,
        file_name: Some(files[0].path.clone()),
    };
    let f = pack_fixture_with(
        &[],
        &[1, 2],
        &[1, 2],
        q1080_bluray(),
        vec![
            (1, single_candidate(1, "hb1", "1080p", "1080p.BluRay")),
            (2, single_candidate(2, "hb2", "1080p", "1080p.BluRay")),
            (1, release),
        ],
        PackOpts {
            live_listing: true,
            infos: vec![TorrentInfo {
                id: PACK.into(),
                hash: PACK.into(),
                status: "downloaded".into(),
                links: (1..=files.len())
                    .map(|i| format!("https://cdn/p{i}"))
                    .collect(),
                files,
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .await;
    f.store
        .put_placed(PACK.into(), placed.clone())
        .await
        .unwrap();
    let aired = canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0)));

    let _ = try_upgrade_show(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        &[],
        Duration::ZERO,
        &aired,
    )
    .await;
    let (pruned, staged, serve) = if splits {
        (vec![format!("t{PACK}")], vec!["hb1", "hb2"], ["hb1", "hb2"])
    } else {
        (vec![], vec![], [PACK, PACK])
    };
    assert_eq!(*f.deleted.lock().unwrap(), pruned, "visit 1 prunes");
    assert_eq!(*f.added.lock().unwrap(), staged, "visit 1 stages");
    for (e, serves) in (1..).zip(serve) {
        assert_eq!(slot_hash(&f.store, e).await, serves, "visit 1: E{e}");
    }
    let left = f.store.get_torrent(PACK.into()).await;
    assert_eq!(left.is_none(), splits);

    // A pack adopted again would be placed by the scan before the next visit.
    if f.store.get_torrent(PACK.into()).await.is_some() {
        f.store.put_placed(PACK.into(), placed).await.unwrap();
    }
    let added = f.added.lock().unwrap().clone();
    let deleted = f.deleted.lock().unwrap().clone();
    let group = current_show_hashes(&f.app, SHOW_TMDB).await;
    let _ = try_upgrade_show(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &group,
        &[],
        Duration::ZERO,
        &aired,
    )
    .await;
    assert_eq!(*f.added.lock().unwrap(), added, "visit 2 stages nothing");
    assert_eq!(
        *f.deleted.lock().unwrap(),
        deleted,
        "visit 2 deletes nothing"
    );
    for (e, serves) in (1..).zip(serve) {
        assert_eq!(slot_hash(&f.store, e).await, serves, "visit 2: E{e}");
    }
}

/// Rule 12 of the episode numbering design: consolidation folds the season into a pack and
/// prunes the copies it supersedes, and keeps a copy of the show that lost its episodes. That
/// copy supplies no episode, so it is never among the copies consolidation supersedes, and
/// `keeping::protected` is not reached for it here.
#[tokio::test]
async fn consolidation_keeps_a_copy_that_lost_its_episodes() {
    let opack = show_torrent(Origin::Fetched, older_pack_files(false));
    let c = consolidate_over_an_older_pack_beside(&opack, Some(&lost_its_episodes())).await;
    assert_consolidated(&c, "beside a copy that lost its episodes").await;
    assert!(c.store.get_torrent("opack".into()).await.is_none());
    assert_eq!(
        c.store.get_torrent("hlost".into()).await,
        Some(lost_its_episodes())
    );
}

/// A show's copies are the files placed on its episodes, whatever else their torrent holds.
/// Here a torrent DMM fetched for another show holds that show's season above the ceiling and
/// one 1080p WEB episode of this show. Consolidation counts it as this show's copy of E01 at
/// that file's quality, folds E01 and E02 into a 1080p BluRay pack, prunes E02's single, and
/// leaves the torrent as it was for the other show (rule 40).
#[tokio::test]
async fn consolidation_counts_only_the_files_placed_on_this_show() {
    let store = mem_store().await;
    let mut files: Vec<crate::torrents::FileRecord> = (1..=3u32)
        .map(|e| crate::torrents::FileRecord {
            bytes: 4_000_000_000,
            ..on_episode(
                &format!("Mixed/T.S01E{e:02}.2160p.REMUX.mkv"),
                OTHER_SHOW,
                (1, e),
                Some(q2160_remux()),
            )
        })
        .collect();
    files.push(on_episode(
        "Mixed/S.S01E01.1080p.WEB.mkv",
        SHOW_TMDB,
        (1, 1),
        Some(q1080_web()),
    ));
    let mixed = crate::torrents::fixtures::fetched(
        &held_other_show(),
        vec![held_other_show(), held_show()],
        files,
    );
    store
        .put_placed("hmixed".into(), mixed.clone())
        .await
        .unwrap();
    store
        .put_read("e2".into(), ep_record(1, 2, q1080_web()))
        .await
        .unwrap();
    for (e, h, path) in [
        (1, "hmixed", "Mixed/S.S01E01.1080p.WEB.mkv"),
        (2, "e2", "e2.mkv"),
    ] {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: h.into(),
                    file_path: path.into(),
                },
            )
            .await
            .unwrap();
    }
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            listed_torrent("tmixed", "hmixed"),
            listed_torrent("te2", "e2"),
        ],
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
    let res = try_consolidate_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["hmixed".to_string(), "e2".to_string()],
        &[],
        &[],
        Duration::from_secs(300),
        &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    for e in 1..=2u32 {
        assert_eq!(slot_hash(&store, e).await, "hpack", "E{e} on the new pack");
    }
    let d = deleted.lock().unwrap().clone();
    assert!(store.get_owned("e2".into()).await.is_none());
    assert!(d.contains(&"te2".to_string()), "{d:?}");
    assert_eq!(
        store.get_torrent("hmixed".into()).await,
        Some(mixed),
        "the torrent stays as it was for the other show"
    );
    assert!(!d.contains(&"tmixed".to_string()), "{d:?}");
}

/// Ruling 27 for consolidation: its prune judges and deletes under the lock. A stand-in for
/// dedup holds the lock: the season pack is staged, and consolidation waits before it records
/// it. The stand-in removes `hother`, the other copy of the listed show's episode that `hmixed`
/// holds beside this show's E01, and lets go. Consolidation then moves the slots, reads the
/// records afresh, finds that `hmixed` holds that episode's only copy, and keeps it; E02's
/// single goes.
#[tokio::test]
async fn consolidation_waits_for_dedup_and_keeps_a_torrent_whose_other_copy_dedup_removed() {
    let store = mem_store().await;
    let other_episode = |path: &str| on_episode(path, OTHER_SHOW, (1, 1), Some(q1080_web()));
    let mixed = crate::torrents::fixtures::fetched(
        &held_show(),
        vec![held_show(), held_other_show()],
        vec![
            on_episode(
                "Mixed/S.S01E01.1080p.WEB.mkv",
                SHOW_TMDB,
                (1, 1),
                Some(q1080_web()),
            ),
            other_episode("Mixed/T.S01E01.1080p.WEB.mkv"),
        ],
    );
    store
        .put_placed("hmixed".into(), mixed.clone())
        .await
        .unwrap();
    store
        .put_placed(
            "hother".into(),
            crate::torrents::fixtures::added_directly(
                vec![held_other_show()],
                vec![other_episode("T.S01E01.1080p.WEB.mkv")],
            ),
        )
        .await
        .unwrap();
    cache_files(
        &store,
        "hother",
        vec![TorrentFile {
            id: 0,
            path: "T.S01E01.1080p.WEB.mkv".into(),
            bytes: 1_000_000_000,
            selected: 1,
        }],
    )
    .await;
    list_title(&store, MediaType::Show, OTHER_SHOW).await;
    store
        .put_read("e2".into(), ep_record(1, 2, q1080_web()))
        .await
        .unwrap();
    for (e, h, path) in [
        (1, "hmixed", "Mixed/S.S01E01.1080p.WEB.mkv"),
        (2, "e2", "e2.mkv"),
    ] {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: h.into(),
                    file_path: path.into(),
                },
            )
            .await
            .unwrap();
    }
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            listed_torrent("tmixed", "hmixed"),
            listed_torrent("te2", "e2"),
            listed_torrent("t-hother", "hother"),
        ],
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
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
    let dedup = app.redundant_removal.clone().lock_owned().await;
    let consolidation = tokio::spawn({
        let app = app.clone();
        async move {
            let aired = canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0)));
            try_consolidate_show(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &["hmixed".to_string(), "e2".to_string()],
                &[],
                &[],
                Duration::from_secs(300),
                &aired,
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !added.lock().unwrap().contains(&"hpack".to_string()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the season pack is staged");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        deleted.lock().unwrap().is_empty(),
        "consolidation waits for the lock: {:?}",
        deleted.lock().unwrap()
    );
    assert_eq!(slot_hash(&store, 1).await, "hmixed");

    store
        .mark_removed_and_forget("hother".into(), now_secs())
        .await
        .unwrap();
    drop(dedup);
    let r = consolidation.await.unwrap();

    assert!(r.is_ok(), "{r:?}");
    for e in 1..=2u32 {
        assert_eq!(slot_hash(&store, e).await, "hpack", "E{e} on the new pack");
    }
    assert_eq!(
        store.get_torrent("hmixed".into()).await,
        Some(mixed),
        "hmixed now holds the listed show's only copy of its episode"
    );
    let d = deleted.lock().unwrap().clone();
    assert!(d.contains(&"te2".to_string()), "{d:?}");
    assert!(!d.contains(&"tmixed".to_string()), "{d:?}");
}

/// A cached S01 BluRay x264 1080p season pack (hash [`PACK`]) as Torrentio lists it under episode
/// `e`'s query (the stream points at that episode's file in the pack).
fn bluray_x264_pack_raw(e: u32) -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "Show.S01.1080p.BluRay.x264-GRP\n👤 20 💾 4.4 GB\nRD+".into(),
        info_hash: PACK.into(),
        file_idx: Some(e as usize - 1),
        file_name: Some(format!("Show.S01E{e:02}.1080p.BluRay.x264-GRP.mkv")),
    }
}

/// A cached WEB-DL x265 1080p single for S01E`e`, of a better codec and a worse source than the
/// BluRay x264 pack.
fn web_x265_single_raw(e: u32) -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("Show.S01E{e:02}.1080p.WEB-DL.x265-GRP\n👤 20 💾 1.1 GB\nRD+"),
        info_hash: format!("hweb{e}"),
        file_idx: Some(0),
        file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x265-GRP.mkv")),
    }
}

/// One show visit offline: the real [`try_upgrade_show`] on the CURRENT group, with the aired
/// set injected in place of the TMDB lookup.
async fn show_upgrade_visit(app: &AppState, aired: &[(u32, u32)]) {
    let hashes = current_show_hashes(app, SHOW_TMDB).await;
    let _ = try_upgrade_show(
        &UpgradePass::new(app),
        SHOW_TMDB,
        &hashes,
        &[],
        Duration::from_secs(0),
        &canned_aired(aired, Arc::new(AtomicUsize::new(0))),
    )
    .await;
}

/// A show whose TMDB entry lists no aired regular episode (only specials, no air dates yet, or
/// only future episodes) has nothing to consolidate into: the visit is evaluated (`NoChange`,
/// cursor stamped), not deferred on every pass like a failed lookup.
#[tokio::test]
async fn a_show_with_no_aired_episode_is_evaluated_not_deferred() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    let lookup = |complete: bool| {
        move |_: u64| {
            std::future::ready(crate::tasks::AiredEpisodes {
                pairs: vec![],
                complete,
                absent_seasons: Vec::new(),
                complete_for_the_plan: complete,
            })
        }
    };
    let r = try_consolidate_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &[],
        &[],
        Duration::ZERO,
        &lookup(true),
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
    // A failed lookup (incomplete, nothing known) still defers.
    let r = try_consolidate_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &[],
        &[],
        Duration::ZERO,
        &lookup(false),
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::Deferred(_))), "{r:?}");
    // The whole pass stamps the show's cursor.
    assert_eq!(
        store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
        0
    );
    run_upgrade_once_with(
        &app,
        canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
        lookup(true),
    )
    .await;
    assert!(store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await > 0);
}

/// The observable show state: owned hashes (sorted) and each episode slot's hash.
async fn show_state(store: &Store, episodes: u32) -> (Vec<String>, Vec<String>) {
    let mut owned: Vec<String> = store
        .all_copies()
        .await
        .into_iter()
        .filter(|(_, r)| r.request.tmdb_id == SHOW_TMDB)
        .map(|(h, _)| h)
        .collect();
    owned.sort();
    let mut slots = Vec::new();
    for e in 1..=episodes {
        slots.push(slot_hash(store, e).await);
    }
    (owned, slots)
}

#[tokio::test]
async fn pack_served_split_and_consolidation_converge() {
    // A season held as a cached BluRay x264 1080p pack serving every slot, while cached WEB-DL
    // x265 1080p singles exist for every episode. The singles have a better codec but a worse
    // source, which together earn less than the pack, so consolidation would re-adopt the pack
    // over them. Phase (a2) must therefore not split the pack into them:
    // otherwise every visit splits the season (N adds, pack pruned) and consolidation folds it
    // back (pack re-added, N singles pruned), forever. The listing reflects adds and deletes, so
    // a pruned pack really could be re-staged.
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let pack_q = QualitySummary::of(&release::parse(&bluray_x264_pack_raw(1)));
    let single_q = QualitySummary::of(&release::parse(&web_x265_single_raw(1)));
    let hevc = Some(crate::points::Codec::Hevc);
    assert!(
        (single_q.codec == hevc && pack_q.codec != hevc)
            && single_q.source_tier < pack_q.source_tier,
        "fixture: a better codec and a worse source ({single_q:?} vs {pack_q:?})"
    );
    assert_eq!(
        points::improvement(&pack_q, &single_q, &prefs),
        points::Improvement::None,
        "the codec earns less than the source loses"
    );
    let pack_info = TorrentInfo {
        id: PACK.into(),
        hash: PACK.into(),
        status: "downloaded".into(),
        files: (1..=3u32)
            .map(|e| TorrentFile {
                id: e - 1,
                path: format!(
                    "Show.S01.1080p.BluRay.x264-GRP/Show.S01E{e:02}.1080p.BluRay.x264-GRP.mkv"
                ),
                bytes: 1_500_000_000,
                selected: 1,
            })
            .collect(),
        links: (1..=3u32).map(|e| format!("https://cdn/p{e}")).collect(),
        ..Default::default()
    };
    let f = pack_fixture_with(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        pack_q,
        (1..=3u32)
            .flat_map(|e| [(e, web_x265_single_raw(e)), (e, bluray_x264_pack_raw(e))])
            .collect(),
        PackOpts {
            infos: vec![pack_info],
            live_listing: true,
            ..Default::default()
        },
    )
    .await;
    let aired = [(1, 1), (1, 2), (1, 3)];

    show_upgrade_visit(&f.app, &aired).await;
    let after_first = show_state(&f.store, 3).await;
    let (adds, deletes) = (
        f.added.lock().unwrap().len(),
        f.deleted.lock().unwrap().len(),
    );
    show_upgrade_visit(&f.app, &aired).await;
    assert_eq!(
        show_state(&f.store, 3).await,
        after_first,
        "a second visit changes no owned record or slot"
    );
    assert_eq!(
        f.added.lock().unwrap()[adds..].to_vec(),
        Vec::<String>::new(),
        "a second visit stages nothing"
    );
    assert_eq!(
        f.deleted.lock().unwrap()[deletes..].to_vec(),
        Vec::<String>::new(),
        "a second visit deletes nothing"
    );
    assert_eq!(
        after_first,
        (vec![PACK.to_string()], vec![PACK.to_string(); 3]),
        "the pack is never split into lower-tier singles"
    );
    assert_eq!(
        f.added.lock().unwrap().clone(),
        Vec::<String>::new(),
        "no lower-tier single is ever staged for a pack-served slot"
    );
}

#[tokio::test]
async fn unverified_pack_split_into_equal_singles_is_refolded_at_most_once() {
    // An UNVERIFIED MKV WEB-DL x265 1080p pack (its probed file's tracks couldn't be read) serving
    // every slot, with singles of the same kinds available. The unverified rule lets phase (a2)
    // split it into the (checked) singles, and consolidation —
    // whose no-regression gate the equal pack passes — folds it back in the same visit (the
    // listing reflects adds and deletes, so the pruned pack can be re-staged). But consolidation
    // adopts only a probe `Pass` and records the pack VERIFIED, so (a2) can't split it again: the
    // later visits change nothing (no split/re-fold cycle).
    let pack_raw = |e: u32| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "Show.S01.1080p.WEB-DL.x265-GRP\n👤 20 💾 4.4 GB\nRD+".into(),
        info_hash: PACK.into(),
        file_idx: Some(e as usize - 1),
        file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x265-GRP.mkv")),
    };
    let single_raw = |e: u32| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("Show.S01E{e:02}.1080p.WEB-DL.x265-OTHER\n👤 400 💾 1.1 GB\nRD+"),
        info_hash: format!("hweb{e}"),
        file_idx: Some(0),
        file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x265-OTHER.mkv")),
    };
    let pack_q = QualitySummary {
        unverified: true,
        ..QualitySummary::of(&release::parse(&pack_raw(1)))
    };
    let single_q = QualitySummary::of(&release::parse(&single_raw(1)));
    assert_eq!(
        single_q.kinds(),
        pack_q.kinds(),
        "fixture: a single of the pack's kinds"
    );
    let pack_info = TorrentInfo {
        id: PACK.into(),
        hash: PACK.into(),
        status: "downloaded".into(),
        files: (1..=3u32)
            .map(|e| TorrentFile {
                id: e - 1,
                path: format!("Show.S01/Show.S01E{e:02}.1080p.WEB-DL.x265-GRP.mkv"),
                bytes: 1_500_000_000,
                selected: 1,
            })
            .collect(),
        links: (1..=3u32).map(|e| format!("https://cdn/p{e}")).collect(),
        ..Default::default()
    };
    let f = pack_fixture_with(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        pack_q,
        (1..=3u32)
            .flat_map(|e| [(e, single_raw(e)), (e, pack_raw(e))])
            .collect(),
        PackOpts {
            infos: vec![pack_info.clone()],
            live_listing: true,
            ..Default::default()
        },
    )
    .await;
    let aired = [(1, 1), (1, 2), (1, 3)];

    show_upgrade_visit(&f.app, &aired).await;
    let after_first = show_state(&f.store, 3).await;
    let singles: Vec<String> = (1..=3u32).map(|e| format!("hweb{e}")).collect();
    // Visit 1 split the pack (staging each single, pruning the pack) and then re-folded it
    // (re-staging the pack, pruning the singles).
    let mut expected_adds = singles.clone();
    expected_adds.push(PACK.to_string());
    assert_eq!(
        f.added.lock().unwrap().clone(),
        expected_adds,
        "visit 1 stages the singles, then re-stages the pack"
    );
    let mut expected_deletes = vec![format!("t{PACK}")];
    expected_deletes.extend(singles.iter().cloned());
    expected_deletes.sort();
    let mut deleted = f.deleted.lock().unwrap().clone();
    deleted.sort();
    assert_eq!(
        deleted, expected_deletes,
        "visit 1 prunes the pack, then the singles it was folded back over"
    );
    assert_eq!(
        after_first,
        (vec![PACK.to_string()], vec![PACK.to_string(); 3]),
        "the pack serves the season again after visit 1"
    );
    let (adds, deletes) = (
        f.added.lock().unwrap().len(),
        f.deleted.lock().unwrap().len(),
    );
    for visit in 2..=3 {
        show_upgrade_visit(&f.app, &aired).await;
        assert_eq!(
            show_state(&f.store, 3).await,
            after_first,
            "visit {visit} changes no owned record or slot"
        );
    }
    assert_eq!(
        f.added.lock().unwrap()[adds..].to_vec(),
        Vec::<String>::new(),
        "later visits stage nothing"
    );
    assert_eq!(
        f.deleted.lock().unwrap()[deletes..].to_vec(),
        Vec::<String>::new(),
        "later visits delete nothing"
    );
    // The re-folded pack is now a CHECKED copy, so the unverified rule can't split it again.
    let q = f
        .store
        .get_owned(PACK.into())
        .await
        .unwrap()
        .quality
        .unwrap();
    assert!(!q.unverified, "the re-folded pack is recorded verified");
}

/// A cached S01 WEB-DL x264 1080p season pack (hash [`PACK`]) as Torrentio lists it under episode
/// `e`'s query — the same source tier as [`web_x265_single_raw`], below
/// [`bluray_x264_single_raw`].
fn web_x264_pack_raw(e: u32) -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "Show.S01.1080p.WEB-DL.x264-GRP\n👤 20 💾 12 GB\nRD+".into(),
        info_hash: PACK.into(),
        file_idx: Some(e as usize - 1),
        file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x264-GRP.mkv")),
    }
}

/// A cached BluRay x264 1080p single for S01E`e`.
fn bluray_x264_single_raw(e: u32) -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("Show.S01E{e:02}.1080p.BluRay.x264-BD\n👤 20 💾 2 GB\nRD+"),
        info_hash: format!("hbd{e}"),
        file_idx: Some(0),
        file_name: Some(format!("Show.S01E{e:02}.1080p.BluRay.x264-BD.mkv")),
    }
}

#[tokio::test]
async fn pack_split_singles_upgrade_and_consolidation_converge() {
    // All three show passes must agree on "better", or one undoes another. A season served by a
    // WEB-DL x264 1080p pack; per episode, cached BluRay x264 1080p singles (a better source, so
    // (a2) splits the pack into them) and WEB-DL x265 1080p singles (a better codec than the
    // BluRay singles, a worse source). Were phase (a) to swap the BluRay singles for the WEB
    // x265 ones, consolidation (which allows less than a step's loss) would fold those into the
    // pruned WEB pack, which (a2) splits again on the next visit: a two-visit cycle of ~N+2
    // adds, deletes and probes per visit. The listing reflects adds and deletes, so the pruned
    // pack really can be re-staged.
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let q = |c: &RawCandidate| QualitySummary::of(&release::parse(c));
    let (pack_q, bd_q, hv_q) = (
        q(&web_x264_pack_raw(1)),
        q(&bluray_x264_single_raw(1)),
        q(&web_x265_single_raw(1)),
    );
    assert_eq!(
        points::improvement(&pack_q, &bd_q, &prefs),
        points::Improvement::Upgrade,
        "fixture: the BluRay single is an upgrade over the WEB pack"
    );
    assert_eq!(
        points::improvement(&bd_q, &hv_q, &prefs),
        points::Improvement::None,
        "the WEB x265 single is none over the BluRay one"
    );
    assert!(
        points::rank(Some(&hv_q), &prefs) > points::rank(Some(&pack_q), &prefs)
            && points::may_gather(&pack_q, &hv_q, &prefs),
        "fixture: consolidation would fold the WEB x265 single into the pack"
    );
    let pack_info = TorrentInfo {
        id: PACK.into(),
        hash: PACK.into(),
        status: "downloaded".into(),
        files: (1..=3u32)
            .map(|e| TorrentFile {
                id: e - 1,
                path: format!(
                    "Show.S01.1080p.WEB-DL.x264-GRP/Show.S01E{e:02}.1080p.WEB-DL.x264-GRP.mkv"
                ),
                bytes: 4_000_000_000,
                selected: 1,
            })
            .collect(),
        links: (1..=3u32).map(|e| format!("https://cdn/p{e}")).collect(),
        ..Default::default()
    };
    let f = pack_fixture_with(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        pack_q,
        (1..=3u32)
            .flat_map(|e| {
                [
                    (e, bluray_x264_single_raw(e)),
                    (e, web_x265_single_raw(e)),
                    (e, web_x264_pack_raw(e)),
                ]
            })
            .collect(),
        PackOpts {
            infos: vec![pack_info],
            live_listing: true,
            ..Default::default()
        },
    )
    .await;
    let aired = [(1, 1), (1, 2), (1, 3)];

    show_upgrade_visit(&f.app, &aired).await;
    let bluray: Vec<String> = (1..=3u32).map(|e| format!("hbd{e}")).collect();
    assert_eq!(
        show_state(&f.store, 3).await,
        (bluray.clone(), bluray.clone()),
        "visit 1 moves every episode to its BluRay single and prunes the WEB pack"
    );
    assert_eq!(
        f.deleted.lock().unwrap().clone(),
        vec![format!("t{PACK}")],
        "visit 1 deletes only the superseded pack"
    );
    let (adds, deletes) = (
        f.added.lock().unwrap().len(),
        f.deleted.lock().unwrap().len(),
    );
    for visit in 2..=4 {
        show_upgrade_visit(&f.app, &aired).await;
        assert_eq!(
            show_state(&f.store, 3).await,
            (bluray.clone(), bluray.clone()),
            "visit {visit} changes no owned record or slot"
        );
    }
    assert_eq!(
        f.added.lock().unwrap()[adds..].to_vec(),
        Vec::<String>::new(),
        "later visits stage nothing (neither the lower-tier singles nor the pruned pack)"
    );
    assert_eq!(
        f.deleted.lock().unwrap()[deletes..].to_vec(),
        Vec::<String>::new(),
        "later visits delete nothing"
    );
}

#[tokio::test]
async fn consolidation_stages_the_original_language_pack_first() {
    // The pack ranker orders by the title's resolved audio too: of two cached BluRay 1080p
    // full-season packs that both pass the no-regression gate, the English one is staged before
    // a Russian-tagged one that has more points (HEVC).
    let rus = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.BluRay.x265.Rus\n🇷🇺\nRD+".into(),
        info_hash: "hrus".into(),
        file_idx: None,
        file_name: None,
    };
    let eng = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.BluRay.x264.ENG\n🇬🇧\nRD+".into(),
        info_hash: "heng".into(),
        file_idx: None,
        file_name: None,
    };
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let raw = |c: &RawCandidate| {
        prefs
            .points
            .total(&QualitySummary::of(&release::parse(c)).kinds())
    };
    assert!(
        raw(&rus) > raw(&eng),
        "fixture: the points alone put Russian first"
    );
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let pack = |h: &str| TorrentInfo {
        id: h.into(),
        hash: h.into(),
        ..pack_info()
    };
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        torrent_info_by_id: [
            ("hrus".to_string(), pack("hrus")),
            ("heng".into(), pack("heng")),
        ]
        .into_iter()
        .collect(),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![rus, eng],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await
    .unwrap();
    assert_eq!(
        added.lock().unwrap().clone(),
        vec!["heng".to_string()],
        "the English pack is staged first (and adopted)"
    );
    assert!(store.get_owned("heng".into()).await.is_some());
}

#[tokio::test]
async fn consolidation_never_stages_a_pack_already_in_the_account() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let mut torrents = show_listing();
    torrents.push(Torrent {
        id: "tpack".into(),
        hash: "hpack".into(),
        status: "downloaded".into(),
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents,
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        deleted: deleted.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with_prober(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        unverifiable_prober(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(
        added.lock().unwrap().clone(),
        Vec::<String>::new(),
        "never staged"
    );
    let d = deleted.lock().unwrap().clone();
    assert!(
        !d.contains(&"tpack".to_string()),
        "the existing torrent is never deleted: {d:?}"
    );
    for h in ["e1", "e2"] {
        assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
    }
}

#[tokio::test(start_paused = true)]
async fn consolidation_survives_a_404_on_the_staged_lookup() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        ..Default::default()
    });
    let mut app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    app.provider = NotListedYet::wrap(app.provider.clone(), 2);

    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;

    assert!(res.is_ok(), "{res:?}");
    assert!(store.get_owned("hpack".into()).await.is_some());
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hpack"
    );
}

// ── origin, Pending, single-episode streams, the show dispatch ──────────

/// Rule 2: consolidating a season held partly as the user's own singles (mirror) and partly as
/// engine singles: the pack is recorded as fetched, as is an all-engine season's pack.
#[tokio::test]
async fn consolidating_mirror_singles_records_the_pack_as_fetched() {
    for e1_mirror in [true, false] {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        if e1_mirror {
            make_mirror(&store, "e1").await;
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let mut owned = Vec::new();
        for h in group_two() {
            owned.push((h.clone(), store.get_owned(h).await.unwrap()));
        }
        consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(0),
        )
        .await
        .unwrap();
        let pack = store.get_owned("hpack".into()).await.expect("adopted");
        assert_eq!(pack.origin, Origin::Fetched, "e1 mirror: {e1_mirror}");
    }
}

/// A season with a `Pending` record is left to `observe` until it settles: it is neither
/// counted as scatter nor pruned by a consolidation.
#[tokio::test]
async fn a_season_with_a_pending_record_is_not_consolidated() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let mut e2 = store.get_owned("e2".into()).await.unwrap();
    e2.status = OwnedStatus::Pending;
    store.put_read("e2".into(), e2).await.unwrap();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        torrent_info: Some(pack_info()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let mut owned = Vec::new();
    for h in group_two() {
        owned.push((h.clone(), store.get_owned(h).await.unwrap()));
    }
    let r = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(0),
    )
    .await;
    assert!(r.is_ok());
    assert!(added.lock().unwrap().is_empty(), "no pack staged");
    assert!(store.get_owned("e2".into()).await.is_some());
}

/// The season's episode-1 query lists every E1 single besides the packs: a single is never
/// staged as a consolidation pack (it could only be added, polled and deleted again).
#[tokio::test]
async fn consolidation_never_stages_a_single_episode_stream() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let single = RawCandidate {
        name: "Torrentio\n1080p".into(),
        // Higher-scoring than the pack, so it would be tried first.
        description: "S.S01E01.1080p.BluRay.REMUX.x265\nRD+".into(),
        info_hash: "hsingle".into(),
        file_idx: Some(0),
        file_name: Some("S.S01E01.1080p.BluRay.REMUX.mkv".into()),
    };
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        torrent_info_by_id: [("hpack".to_string(), pack_info())].into_iter().collect(),
        resolved_url: Some("https://cdn/p1".into()),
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
    consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(0),
    )
    .await
    .unwrap();
    assert_eq!(added.lock().unwrap().clone(), vec!["hpack".to_string()]);
    assert!(
        store.get_owned("hpack".into()).await.is_some(),
        "the pack is adopted"
    );
}

/// A pack that staged and turned out to miss an aired episode is skipped without staging on
/// later visits: its files never change, and the season's aired set only grows.
#[tokio::test]
async fn a_partial_pack_is_staged_at_most_once() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        // E01 + E02 only, while E03 has aired.
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    for _ in 0..2 {
        consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2), (1, 3)],
            &[],
            Duration::from_secs(0),
        )
        .await
        .unwrap();
    }
    assert_eq!(added.lock().unwrap().clone(), vec!["hpack".to_string()]);
    assert!(
        store.get_owned("hpack".into()).await.is_none(),
        "never adopted"
    );
}

/// Consolidation with scattered seasons but an empty aired set (a failed TMDB lookup) defers
/// and stages nothing.
#[tokio::test]
async fn consolidation_with_an_empty_aired_set_defers() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        torrent_info: Some(pack_info()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let r = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[],
        &[],
        Duration::from_secs(0),
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::Deferred(_))));
    assert!(added.lock().unwrap().is_empty());
}

/// Three scattered 1080p singles, E01 upgraded to BluRay by phase (a) in the same visit.
/// Consolidation must judge the season on the CURRENT group (the upgraded single included), so
/// the WEB pack, below the new BluRay E01, is never adopted (it would regress E01 and orphan
/// its copy).
#[tokio::test]
async fn consolidation_after_an_episode_swap_sees_the_upgraded_episode() {
    let store = mem_store().await;
    store
        .put_read("e1".into(), ep_record(1, 1, q720_web()))
        .await
        .unwrap();
    store
        .put_read("e2".into(), ep_record(1, 2, q1080_web()))
        .await
        .unwrap();
    store
        .put_read("e3".into(), ep_record(1, 3, q1080_web()))
        .await
        .unwrap();
    let bluray_single = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.S01E01.1080p.BluRay.x264\nRD+".into(),
        info_hash: "hbd1".into(),
        file_idx: Some(0),
        file_name: Some("S.S01E01.1080p.BluRay.x264.mkv".into()),
    };
    let web_pack = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.S01.1080p.WEB-DL.x264\nRD+".into(),
        info_hash: "hwebpack".into(),
        file_idx: None,
        file_name: None,
    };
    let web_pack_info = TorrentInfo {
        id: "hwebpack".into(),
        hash: "hwebpack".into(),
        status: "downloaded".into(),
        files: (1..=3)
            .map(|e| TorrentFile {
                id: e,
                path: format!("S.S01E0{e}.1080p.WEB-DL.mkv"),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect(),
        ..Default::default()
    };
    let bluray_info = TorrentInfo {
        id: "hbd1".into(),
        hash: "hbd1".into(),
        status: "downloaded".into(),
        files: vec![TorrentFile {
            id: 0,
            path: "S.S01E01.1080p.BluRay.x264.mkv".into(),
            bytes: 4_000_000_000,
            selected: 1,
        }],
        ..Default::default()
    };
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: ["e1", "e2", "e3"]
            .iter()
            .map(|h| Torrent {
                id: format!("t{h}"),
                hash: h.to_string(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .collect(),
        torrent_info_by_id: [
            ("hbd1".to_string(), bluray_info),
            ("hwebpack".to_string(), web_pack_info),
        ]
        .into_iter()
        .collect(),
        resolved_url: Some("https://cdn/x".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![bluray_single, web_pack],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let r = try_upgrade_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["e1".to_string(), "e2".to_string(), "e3".to_string()],
        &[],
        Duration::from_secs(0),
        &canned_aired(&[(1, 1), (1, 2), (1, 3)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
    assert!(r.is_ok(), "the visit completes");
    assert!(
        store.get_owned("hbd1".into()).await.is_some(),
        "E01 upgraded"
    );
    assert!(
        !added.lock().unwrap().contains(&"hwebpack".to_string()),
        "the lower-tier pack is never staged"
    );
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        "hbd1"
    );
}

/// Two 720p WEB singles `e1`/`e2` (serving their slots, listed as `te1`/`te2`), a better 1080p
/// WEB single for E01 (`hy1`) and, when `upgrade_e2`, for E02 (`hy2`), plus a cached 1080p WEB
/// season pack `hpack` listed under the E01 query. Without `upgrade_e2`, E02 is already 1080p
/// WEB. The provider's listing is STATIC, as a lagging TorBox listing is right after an add: a
/// single adopted this visit is never listed. Each staged candidate's torrent id is its
/// infohash. Returns the app, the store and the delete log.
async fn fold_after_adoption_app(
    upgrade_e2: bool,
) -> (AppState, Store, Arc<std::sync::Mutex<Vec<String>>>) {
    let store = mem_store().await;
    let q720 = q720_web();
    let e2_q = if upgrade_e2 {
        q720.clone()
    } else {
        q1080_web()
    };
    store
        .put_read("e1".into(), ep_record(1, 1, q720))
        .await
        .unwrap();
    store
        .put_read("e2".into(), ep_record(1, 2, e2_q))
        .await
        .unwrap();
    for e in 1..=2u32 {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: format!("e{e}"),
                    file_path: format!("e{e}.mkv"),
                },
            )
            .await
            .unwrap();
    }
    let hy1 = single_candidate(1, "hy1", "1080p", "1080p.WEB-DL");
    let hy2 = single_candidate(2, "hy2", "1080p", "1080p.WEB-DL");
    let pack = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.S01.1080p.WEB-DL.x265\nRD+".into(),
        info_hash: "hpack".into(),
        file_idx: None,
        file_name: None,
    };
    let pack_info = TorrentInfo {
        id: "hpack".into(),
        hash: "hpack".into(),
        status: "downloaded".into(),
        files: (1..=2u32)
            .map(|e| TorrentFile {
                id: e - 1,
                path: format!("S.S01E{e:02}.1080p.WEB-DL.x265.mkv"),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect(),
        ..Default::default()
    };
    let mut by_episode = std::collections::HashMap::new();
    // The single first: equal scores keep the scraper's order, so phase (a) adopts it without
    // staging the pack.
    by_episode.insert(1, vec![hy1.clone(), pack]);
    if upgrade_e2 {
        by_episode.insert(2, vec![hy2.clone()]);
    }
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["e1", "e2"]),
        torrent_info_by_id: [
            ("hy1".to_string(), single_file_info(&hy1)),
            ("hy2".to_string(), single_file_info(&hy2)),
            ("hpack".to_string(), pack_info),
        ]
        .into_iter()
        .collect(),
        resolved_url: Some("https://cdn/x".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let scraper = Arc::new(EpisodeScraper {
        by_episode,
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    (app_with(scraper, provider, store.clone()), store, deleted)
}

/// Phase (a) adopts a better E01 single, then consolidation folds it into a season pack in the
/// same visit while the provider listing does not show the single yet (TorBox lags an add). The
/// prune must delete the single by the torrent id its add returned before dropping its records:
/// dropping only the records would leave its torrent in the account for the account mirror to
/// adopt as an untracked duplicate.
#[tokio::test]
async fn consolidation_deletes_a_single_adopted_this_visit_that_the_listing_lacks() {
    let (app, store, deleted) = fold_after_adoption_app(false).await;
    let r = try_upgrade_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["e1".to_string(), "e2".to_string()],
        &[],
        Duration::ZERO,
        &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    for e in 1..=2u32 {
        assert_eq!(
            slot_hash(&store, e).await,
            "hpack",
            "E{e} folded into the pack"
        );
    }
    assert!(store.get_owned("hpack".into()).await.is_some());
    assert!(store.get_owned("hy1".into()).await.is_none(), "hy1 pruned");
    let d = deleted.lock().unwrap().clone();
    assert!(
        d.contains(&"hy1".to_string()),
        "the unlisted single's torrent is deleted by its add's id: {d:?}"
    );
    assert!(d.contains(&"te2".to_string()), "e2 pruned: {d:?}");
    assert!(!d.contains(&"hpack".to_string()), "the pack is kept: {d:?}");
}

/// Both singles are adopted this visit and neither is listed yet: they are still in the
/// account (each was confirmed downloaded when staged), so consolidation folds them into the
/// pack and deletes both by their add's ids, instead of reading them as copies the user
/// removed.
#[tokio::test]
async fn consolidation_folds_singles_adopted_this_visit_before_the_listing_shows_them() {
    let (app, store, deleted) = fold_after_adoption_app(true).await;
    let r = try_upgrade_show(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &["e1".to_string(), "e2".to_string()],
        &[],
        Duration::ZERO,
        &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    for e in 1..=2u32 {
        assert_eq!(
            slot_hash(&store, e).await,
            "hpack",
            "E{e} folded into the pack"
        );
    }
    let d = deleted.lock().unwrap().clone();
    for h in ["hy1", "hy2"] {
        assert!(store.get_owned(h.into()).await.is_none(), "{h} pruned");
        assert!(
            d.contains(&h.to_string()),
            "{h} deleted by its add's id: {d:?}"
        );
    }
}

/// The episode phase deferred because a copy of the show is being read: consolidation is
/// skipped outright (no aired lookup, no scrape) and the visit defers.
#[tokio::test]
async fn a_show_being_read_skips_consolidation_and_defers() {
    let h = show_harness_singleton_720_ep().await;
    h.app
        .store
        .put_read("e2".into(), ep_record(1, 2, q1080_web()))
        .await
        .unwrap();
    h.app.read_activity.touch("e720").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let r = try_upgrade_show(
        &UpgradePass::new(&h.app),
        SHOW_TMDB,
        &["e2".to_string(), "e720".to_string()],
        &[],
        Duration::from_secs(300),
        &canned_aired(&[(1, 1), (1, 2)], calls.clone()),
    )
    .await;
    assert!(matches!(r, Err(UpgradeSkip::Deferred(_))));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "consolidation skipped");
    assert!(h.added.lock().unwrap().is_empty(), "nothing staged");
}

/// Consolidation whose scattered singles all leave the account while the pack stages: the pack
/// is dropped before anything is recorded, and the singles' records and slots are untouched.
/// With one of them still listed the season is consolidated as before.
#[tokio::test]
async fn consolidation_leaves_a_season_whose_copies_left_the_account_during_staging() {
    for gone in [&["e1", "e2"][..], &["e1"][..]] {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            DeletedDuringPass::wrap(provider, gone),
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{gone:?}: {res:?}");
        let slot = |e| store.get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e));
        if gone.len() == 2 {
            assert_eq!(*deleted.lock().unwrap(), vec!["tpack".to_string()]);
            assert!(store.get_owned("hpack".into()).await.is_none());
            assert!(store.all_staging_intents().await.is_empty());
            for (e, h) in [(1, "e1"), (2, "e2")] {
                assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
                assert_eq!(slot(e).await.unwrap().hash, h);
            }
        } else {
            assert!(store.get_owned("hpack".into()).await.is_some());
            assert_eq!(slot(1).await.unwrap().hash, "hpack");
            assert_eq!(slot(2).await.unwrap().hash, "hpack");
            assert_eq!(*deleted.lock().unwrap(), vec!["te2".to_string()]);
        }
    }
}

#[tokio::test]
async fn consolidation_never_stages_a_pack_owned_under_another_title() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let other = own_under_another_title(&store, "hpack").await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert!(added.lock().unwrap().is_empty(), "never staged");
    let rec = store.get_owned("hpack".into()).await;
    assert_eq!(rec.map(|r| r.request.tmdb_id), Some(other.request.tmdb_id));
    for h in ["e1", "e2"] {
        assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
    }
}

#[tokio::test]
async fn consolidation_never_stages_a_pack_whose_record_is_only_shown() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let shown = only_shown_under_another_title(&store, "hpack").await;
    // The consolidation loop itself skips the candidate: no provider listing is read for an
    // add, as `add_staging_candidate` would read one before its own check.
    let listings = Arc::new(AtomicUsize::new(0));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        get_torrents_calls: listings.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(listings.load(Ordering::SeqCst), 0, "skipped before staging");
    assert!(added.lock().unwrap().is_empty(), "never staged");
    assert_eq!(store.get_torrent("hpack".into()).await, Some(shown));
    for h in ["e1", "e2"] {
        assert!(store.get_torrent(h.into()).await.is_some(), "{h} kept");
    }
}

/// Ruling 8 in consolidation's regression check: a staged pack whose file named S01E02 is
/// tagged 480p and a person said is nothing, beside a 1080p file they said is S01E02, reads
/// S01E02 at the 1080p file, as the scan will place it, and is not refused as a regression
/// against the owned 1080p copy. Ruling 2 does not refuse it: S01E02 is placed on the pack
/// again.
#[tokio::test]
async fn consolidation_judges_a_staged_pack_s_files_as_its_corrections_place_them() {
    const LOW: &str = "S.S01E02.480p.mkv";
    const ALT: &str = "S.Alt.1080p.BluRay.mkv";
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let e02 = crate::torrents::Placement::Episodes {
        tmdb_id: SHOW_TMDB,
        episodes: vec![(1, 2)],
    };
    let nothing = crate::torrents::Placement::Nothing { beside: None };
    store
        .put_corrections(
            "hpack".into(),
            vec![
                crate::corrections::fixtures::correction(
                    LOW,
                    1_000_000_000,
                    e02.clone(),
                    nothing.clone(),
                ),
                crate::corrections::fixtures::correction(ALT, 2_000_000_000, nothing, e02),
            ],
        )
        .await
        .unwrap();
    let mut info = pack_info();
    info.files[1] = TorrentFile {
        id: 1,
        path: LOW.into(),
        bytes: 1_000_000_000,
        selected: 1,
    };
    info.files.push(TorrentFile {
        id: 2,
        path: ALT.into(),
        bytes: 2_000_000_000,
        selected: 1,
    });
    info.links.push("https://cdn/p3".into());
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(info),
        resolved_url: Some("https://cdn/p1".into()),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
            .await
            .map(|s| (s.hash, s.file_path)),
        Some(("hpack".to_string(), ALT.to_string()))
    );
}

/// Rule 20: a request for a season is a request for each of its episodes, so consolidation
/// stages no season pack one of whose episodes was corrected away from the show.
#[tokio::test]
async fn consolidation_never_stages_a_pack_corrected_away_from_an_episode_of_the_season() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    correct_away_from_s01e02(&store, "hpack").await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert!(added.lock().unwrap().is_empty(), "never staged");
    for h in ["e1", "e2"] {
        assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
    }
}

/// Decision 12: consolidation stages no season pack turned away for an episode of the season.
#[tokio::test]
async fn consolidation_never_stages_a_pack_turned_away_for_an_episode_of_the_season() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    turn_away(
        &store,
        "hpack",
        crate::turned_away::fixtures::episode(SHOW_TMDB, 1, 2),
    )
    .await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert!(added.lock().unwrap().is_empty(), "never staged");
    for h in ["e1", "e2"] {
        assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
    }
}

/// Ruling 8: consolidation stages a season pack whose S01E01 and S01E02 files a person
/// swapped, which rule 20 does not refuse (ruling 2). Its episodes are mapped as the
/// corrections say, so the title check reads the correction of the file it checks and asks
/// nothing of the names, and each slot names the file the person said is that episode.
#[tokio::test]
async fn consolidation_maps_a_staged_pack_s_episodes_as_its_corrections_do() {
    const E01_FILE: &str = "S.S01E01.1080p.BluRay.mkv";
    const E02_FILE: &str = "S.S01E02.1080p.BluRay.mkv";
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    let episodes = |e: u32| crate::torrents::Placement::Episodes {
        tmdb_id: SHOW_TMDB,
        episodes: vec![(1, e)],
    };
    store
        .put_corrections(
            "hpack".into(),
            vec![
                crate::corrections::fixtures::correction(
                    E01_FILE,
                    2_000_000_000,
                    episodes(1),
                    episodes(2),
                ),
                crate::corrections::fixtures::correction(
                    E02_FILE,
                    2_000_000_000,
                    episodes(2),
                    episodes(1),
                ),
            ],
        )
        .await
        .unwrap();
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        ..Default::default()
    });
    let app = app_with_validator(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        passing_prober(),
        Arc::new(FixedValidator(TitleCheck::Mismatch)),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert!(
        !store
            .is_blacklisted(MediaKind::Series, SHOW_TMDB, "hpack".into())
            .await,
        "the title check read the correction"
    );
    for (e, file) in [(1, E02_FILE), (2, E01_FILE)] {
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .map(|s| (s.hash, s.file_path)),
            Some(("hpack".to_string(), file.to_string())),
            "S01E{e:02}'s slot names the file corrected to it"
        );
    }
}

/// Decision 7 at consolidation: when the corrections table cannot be read, nothing is staged
/// and the show is put off to a later tick.
#[tokio::test]
async fn consolidation_defers_when_the_corrections_cannot_be_read() {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    store.make_corrections_table_unreadable();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned_two()).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert!(added.lock().unwrap().is_empty(), "never staged");
    for h in ["e1", "e2"] {
        assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
    }
}

/// Rule 17 in consolidation: no season pack is staged that the admin passed over for an
/// episode of the season whose slot holds a pick. Without it passed over, the pack is staged.
#[tokio::test]
async fn consolidation_does_not_take_a_pack_passed_over_for_a_picked_episode() {
    for passed in [false, true] {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let passed_over: &[&str] = if passed { &["hpack"] } else { &[] };
        pick(
            &store,
            crate::store::episode_slot(SHOW_TMDB, 1, 2),
            "e2",
            passed_over,
        )
        .await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        let added = added.lock().unwrap().clone();
        if passed {
            assert!(added.is_empty(), "never staged: {added:?}");
            assert_eq!(slot_hash(&store, 2).await, "e2");
        } else {
            assert_eq!(added, ["hpack"]);
        }
    }
}

/// When e2's slot is picked on e2 in [`consolidated_with_e2`].
#[derive(Clone, Copy, PartialEq)]
enum E2Pick {
    Never,
    BeforeThePass,
    WhileThePassRuns,
}

/// A season of two scattered singletons, e2's at `e2`, consolidated with `candidate` on offer
/// and e2's slot picked on e2 as `picked` says: a pick made while the pass runs is made after
/// the pass has read the picks. Returns the store, the outcome and every release added.
async fn consolidated_with_e2_picked(
    e2: QualitySummary,
    candidate: RawCandidate,
    picked: E2Pick,
) -> (Store, Result<(), UpgradeSkip>, Vec<String>) {
    let store = mem_store().await;
    seed_two_scattered_episodes(&store).await;
    store
        .put_read("e2".into(), ep_record(1, 2, e2.clone()))
        .await
        .unwrap();
    let e2_slot = crate::store::episode_slot(SHOW_TMDB, 1, 2);
    if picked == E2Pick::BeforeThePass {
        pick(&store, e2_slot.clone(), "e2", &[]).await;
    }
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: show_listing(),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack".into(),
            uri: String::new(),
        }),
        torrent_info: Some(pack_info()),
        resolved_url: Some("https://cdn/p1".into()),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![candidate],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let owned = vec![
        ("e1".to_string(), ep_record(1, 1, q1080_web())),
        ("e2".to_string(), ep_record(1, 2, e2)),
    ];
    let pass = UpgradePass::new(&app);
    decided(&pass).await.unwrap();
    if picked == E2Pick::WhileThePassRuns {
        pick(&store, e2_slot, "e2", &[]).await;
    }
    let res = consolidate_show_seasons(
        &pass,
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned).await,
        &[(1, 1), (1, 2)],
        &[],
        Duration::from_secs(0),
    )
    .await;
    let added = added.lock().unwrap().clone();
    (store, res, added)
}

/// [`consolidated_with_e2_picked`], with e2 picked before the pass when `picked`, which goes
/// through.
async fn consolidated_with_e2(
    e2: QualitySummary,
    candidate: RawCandidate,
    picked: bool,
) -> (Store, Vec<String>) {
    let when = if picked {
        E2Pick::BeforeThePass
    } else {
        E2Pick::Never
    };
    let (store, res, added) = consolidated_with_e2_picked(e2, candidate, when).await;
    assert!(res.is_ok(), "{res:?}");
    (store, added)
}

/// Ruling 14 of the releases plan in consolidation: e2's slot picked while the pass runs, after
/// it read the picks, holds against the pack, which the pass judged with no pick. The pack is
/// staged and dropped, and e2 keeps its slot and its mark.
#[tokio::test]
async fn consolidation_defers_for_a_pick_made_while_the_pass_ran() {
    let (store, res, added) = consolidated_with_e2_picked(
        q1080_web(),
        season_pack_candidate(),
        E2Pick::WhileThePassRuns,
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert_eq!(added, ["hpack"], "staged before the pick was seen");
    assert_eq!(slot_hash(&store, 1).await, "e1");
    assert_eq!(slot_hash(&store, 2).await, "e2");
    assert!(store
        .stored_slot_picks()
        .await
        .contains_key(&crate::store::episode_slot(SHOW_TMDB, 1, 2)));
    assert!(
        store.get_torrent("hpack".into()).await.is_none(),
        "the pack is not kept"
    );
}

/// Rule 17 in consolidation: while an episode of the season holds a live pick, a pack is
/// taken only when it beats the pick. A 1080p WEB-DL HEVC pack ranks with e2's picked 1080p WEB
/// HEVC copy: it is not staged, and e2 keeps its slot. With e2 not picked, consolidation takes
/// the pack as it takes any pack that is no regression.
#[tokio::test]
async fn consolidation_does_not_take_a_pack_that_does_not_beat_a_pick() {
    let web_pack = RawCandidate {
        description: "S.2019.S01.1080p.WEB-DL.x265\nRD+".into(),
        ..season_pack_candidate()
    };
    let e2 = hevc(q1080_web());
    for picked in [false, true] {
        let (store, added) = consolidated_with_e2(e2.clone(), web_pack.clone(), picked).await;
        if picked {
            assert!(added.is_empty(), "never staged: {added:?}");
            assert_eq!(slot_hash(&store, 2).await, "e2");
        } else {
            assert_eq!(added, ["hpack"]);
        }
    }
}

/// Rule 17 in consolidation: a pack that beats the pick, a 1080p BluRay pack over e2's picked
/// 1080p WEB copy, is taken, and the season's slots move to it.
#[tokio::test]
async fn consolidation_takes_a_pack_that_beats_a_pick() {
    let (store, added) = consolidated_with_e2(q1080_web(), season_pack_candidate(), true).await;
    assert_eq!(added, ["hpack"]);
    assert_eq!(slot_hash(&store, 1).await, "hpack");
    assert_eq!(slot_hash(&store, 2).await, "hpack");
}

/// Rule 8: a pack of the search's season 5 found for TMDB's season 3 consolidates that season,
/// its files slotted on TMDB's episodes.
#[tokio::test]
async fn a_pack_of_the_searchs_season_consolidates_tmdbs() {
    const E1: &str = "S.S05/S.S05E01.1080p.BluRay.mkv";
    const E2: &str = "S.S05/S.S05E02.1080p.BluRay.mkv";
    let store = mem_store().await;
    translate_like_money_heist(&store).await;
    for (hash, e) in [("e1", 1), ("e2", 2)] {
        store
            .put_read(hash.into(), ep_record(3, e, q1080_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 3, e),
                SelectionEntry {
                    hash: hash.into(),
                    file_path: format!("{hash}.mkv"),
                },
            )
            .await
            .unwrap();
    }
    let owned = vec![
        ("e1".to_string(), ep_record(3, 1, q1080_web())),
        ("e2".to_string(), ep_record(3, 2, q1080_web())),
    ];
    let pack = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S05.1080p.BluRay.x265\nRD+".into(),
        info_hash: "hpack".into(),
        file_idx: None,
        file_name: None,
    };
    let validator = Arc::new(AskedValidator::default());
    let app = translated_app(
        &store,
        show_listing(),
        "tpack",
        "hpack",
        &[E1, E2],
        vec![pack],
        validator.clone(),
    );
    let res = consolidate_show_seasons(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group_two(),
        &copies_of(&app, &owned).await,
        &[(3, 1), (3, 2)],
        &[],
        Duration::from_secs(300),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    let rec = store
        .get_owned("hpack".into())
        .await
        .expect("the pack is recorded");
    assert_eq!(rec.provides, vec![(3, 1), (3, 2)]);
    for (e, file) in [(1, E1), (2, E2)] {
        let slot = store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 3, e))
            .await
            .unwrap();
        assert_eq!(
            (slot.hash.as_str(), slot.file_path.as_str()),
            ("hpack", file)
        );
    }
    assert_eq!(
        validator.0.lock().unwrap().clone(),
        vec![(Some(5), Some(1))]
    );
}
