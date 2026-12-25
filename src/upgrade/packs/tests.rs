use super::*;
use crate::config::MaxResolution::P2160;
use crate::languages::fixtures::{keep, reading};
use crate::languages::Reading;
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
use crate::release::RawCandidate;
use crate::scraper::MockScraper;
use crate::store::fail_writes::{fail_after_arm_store, syncs_per_commit};
use crate::store::{AcquireRequest, SelectionEntry, Store};
use crate::torrents::Files;
use crate::upgrade::episodes::upgrade_show_episodes_and_packs;
use crate::upgrade::pass::{RuledOutCopies, SWAPS_PER_PASS};
use crate::upgrade::test_support::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Rule 26 of the unread-files design for this: each ruled-out file of a pack is searched for,
/// whatever the search for the worst file found, and the others stand by the sample.
#[tokio::test]
async fn each_ruled_out_file_of_a_pack_is_searched_for_when_the_first_finds_nothing() {
    let episodes = season(4);
    let held = Shelf::episodes(&[
        (E1, q720_bluray(), english()),
        (E2, q1080_web(), english()),
        (E3, q1080_bluray(), english()),
        ((1, 4), q1080_web(), english()),
    ]);
    let new = offer(episode_wanted(E3), "hnew3", "480p.WEB-DL", english());
    let shelf = Shelf::with_slots(vec![held], vec![new]).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    shelf.day().await;
    assert_eq!(shelf.asked(), [E1, E3].map(episode_wanted));
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hnew3", "hold"]);
    assert_eq!(slots, ["hold", "hold", "hnew3", "hold"]);
    the_next_day_changes_nothing(&shelf, &episodes, "ruled out").await;
}

/// Ruling X of the unread-files plan for this: an episode of a ruled-out kind, alone or in a
/// pack, is not searched for while the scan's repoint would give its slot to another copy the
/// library holds.
#[tokio::test]
async fn a_ruled_out_episode_another_copy_holds_is_not_searched_for() {
    let ruled_out = || (E1, q1080_bluray(), english());
    for held in [
        Shelf::episodes(&[ruled_out()]),
        Shelf::episodes(&[ruled_out(), (E2, q1080_remux(), english())]),
    ] {
        let in_a_pack = held.2.len() > 1;
        let copies = vec![held, single("hother", E1, q720_web(), english())];
        let shelf = Shelf::with_slots(copies, vec![]).await;
        rule_out(&shelf, |p| p.bluray.never = true).await;
        assert_eq!(shelf.serves(slot_of(E1)).await, "hold");
        shelf.pass().await;
        let asked = shelf.asked();
        // The other copy is searched for as any single is, against its own quality.
        let of_e1 = asked.iter().filter(|w| **w == episode_wanted(E1)).count();
        assert_eq!(of_e1, 1, "in a pack: {in_a_pack}, {asked:?}");
        shelf.scan().await;
        assert_ne!(shelf.serves(slot_of(E1)).await, "hold", "{in_a_pack}");
    }
}

/// Rule 26 of the unread-files design with rule 24 of this one: a pack each file of which has
/// the wrong sound or is of a ruled-out kind has nothing to keep, so one pack of fewer points
/// replaces it.
#[tokio::test]
async fn a_pack_of_wrong_sound_and_ruled_out_files_is_replaced_by_one_pack() {
    let episodes = season(3);
    let held = Shelf::episodes(&[
        (E1, q1080_web(), russian()),
        (E2, q1080_bluray(), english()),
        (E3, q1080_bluray(), english()),
    ]);
    let pack = pack_offer("hpack", "720p.WEB-DL", &in_english_pack(&episodes));
    let mut offers = vec![pack];
    offers.extend(english_singles(&episodes, "720p.WEB-DL"));
    let shelf = Shelf::with_slots(vec![held], offers).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"]);
    assert_eq!(shelf.holds().await, ["hpack"]);
    the_next_day_changes_nothing(&shelf, &episodes, "one pack").await;
}

/// Planning decision 3 of the unread-files plan for this: a ruled-out file of a pack that is
/// still being read waits a day for the rest, so that one pack can replace the pack.
#[tokio::test]
async fn a_ruled_out_file_of_a_pack_half_read_waits_a_day_for_the_rest() {
    let (hash, record, mut reads) = Shelf::episodes(&[
        (E1, q1080_bluray(), english()),
        (E2, q1080_web(), english()),
    ]);
    reads.truncate(1);
    let new = offer(episode_wanted(E1), "hnew", "720p.WEB-DL", english());
    let shelf = Shelf::with_slots(vec![(hash, record, reads)], vec![new]).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    for (read_ago, taken) in [(3600, 0), (2 * DAY, 1)] {
        let tracks = english().tracks;
        let read = shelf.app.store.put_reading(
            "hold".into(),
            Shelf::old_path(E1),
            8_000_000_000,
            tracks.into(),
            now_secs() - read_ago,
        );
        read.await.unwrap();
        shelf.pass().await;
        assert_eq!(shelf.added().len(), taken, "read {read_ago} s ago");
    }
}

/// Rules 24 and 40, for a pack an older build read: its file on "Never" waits for the rest, while
/// the reading job reads the pack again for its sound or its picture. A second read counts as one
/// though the file goes on holding when its languages were first read. So one pack replaces the
/// pack and not a single for each file.
#[tokio::test]
async fn a_file_of_a_pack_read_a_second_time_waits_for_the_rest() {
    use crate::points::Sound::{Dd, Dts};
    for for_the_sound in [true, false] {
        let held = Shelf::episodes(&[
            (E1, q1080_bluray(), english()),
            (E2, q1080_bluray(), english()),
        ]);
        let new = || heard(Dd, 6);
        let offers = vec![
            offer(episode_wanted(E1), "hsingle", "1080p.WEB-DL", new()),
            pack_offer(
                "hpack",
                "1080p.WEB-DL",
                &[(E1, Some(new())), (E2, Some(new()))],
            ),
        ];
        let shelf = Shelf::with_slots(vec![held], offers).await;
        rule_out(&shelf, |p| match for_the_sound {
            true => p.dts.never = true,
            false => p.bluray.never = true,
        })
        .await;
        let store = &shelf.app.store;
        for episode in [E1, E2] {
            match for_the_sound {
                true => read_before_the_sound(store, "hold", &Shelf::old_path(episode)),
                false => read_before_the_picture(store, "hold", &Shelf::old_path(episode)),
            }
        }
        for (episode, added) in [(E1, &[][..]), (E2, &["hpack"][..])] {
            let read = store.put_reading(
                "hold".into(),
                Shelf::old_path(episode),
                9,
                heard(Dts, 6).tracks.into(),
                now_secs() - 3600,
            );
            read.await.unwrap();
            shelf.pass().await;
            let case = format!("for the sound: {for_the_sound}, {episode:?} read");
            assert_eq!(shelf.added(), added, "{case}");
        }
    }
}

/// Rule 24, for the qualities alone: every episode gains the step or is ruled out. One that
/// gains less, that has as many points and is unchecked, or that still has to be read keeps the
/// pack, and so does one at 2160p while that is allowed.
#[test]
fn a_better_pack_gains_the_step_for_every_episode() {
    let mut prefs = crate::languages::fixtures::prefs();
    let (at_720p_and_2160p, new) = ([q720_web(), q2160_remux()], q1080_web());
    let goes = a_better_pack(&at_720p_and_2160p, &new, &prefs);
    assert!(goes, "2160p is on Never at the start");
    prefs.points.turn_limit(P2160);
    prefs.points.hdtv.never = true;
    let better = |pack: &[QualitySummary]| a_better_pack(pack, &q1080_web(), &prefs);
    let unread = QualitySummary {
        kinds_due: true,
        ..q720_web()
    };
    assert!(better(&[q720_web(), q720_bluray()]));
    assert!(better(&[q720_web(), q1080_hdtv()]), "ruled out");
    for (case, second) in [
        ("less than the step", hevc(q1080_web())),
        ("unchecked", unverified(q1080_web())),
        ("not read yet", unread),
        ("more points", q2160_remux()),
    ] {
        assert!(!better(&[q720_web(), second]), "{case}");
    }
    assert!(!better(&[]));
    let not_allowed = a_better_pack(&[q720_web()], &q1080_hdtv(), &prefs);
    assert!(!not_allowed, "the pack on offer is of a ruled-out kind");
}

/// Rule 25: a pack added by hand whose episodes have no slot is opened only for a file of a
/// ruled-out kind. The slot then names the new copy, and the pack stays for its other episode.
#[tokio::test]
async fn a_ruled_out_episode_of_a_hand_added_pack_is_replaced() {
    let held = Shelf::episodes(&[
        (E1, q1080_bluray(), english()),
        (E2, q1080_web(), english()),
    ]);
    let offers = english_singles(&[E1, E2], "1080p.WEB-DL");
    let shelf = Shelf::new(vec![held], offers).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hnew1"]);
    let (holds, slots) = left_of(&shelf, &[E1, E2]).await;
    assert_eq!(holds, ["hnew1", "hold"]);
    assert_eq!(slots, ["hnew1", "nothing"]);
    assert_eq!(shelf.asked(), [episode_wanted(E1)]);
    the_next_day_changes_nothing(&shelf, &[E1, E2], "no slot").await;
}

/// Rule 25: more points alone open no such pack, for a single or for a pack.
#[tokio::test]
async fn more_points_do_not_open_such_a_pack() {
    let episodes = [E1, E2];
    let held = Shelf::episodes(&episodes.map(|ep| (ep, q720_web(), english())));
    let mut offers = english_singles(&episodes, "1080p.BluRay");
    let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&episodes));
    offers.push(pack);
    let shelf = Shelf::new(vec![held], offers).await;
    shelf.airs(&episodes);
    shelf.day().await;
    assert!(shelf.added().is_empty());
    assert!(shelf.asked().is_empty());
    assert_eq!(shelf.holds().await, ["hold"]);
}

/// Rule 24: a pack is replaced by a pack when every episode gains the step, or is of a ruled-out
/// kind. The singles on offer are not taken, the search costs nothing more than the one for the
/// worst file, and the next day changes nothing.
#[tokio::test]
async fn a_pack_is_replaced_by_a_pack_when_every_episode_gains() {
    let episodes = season(3);
    for (case, second) in [("gains", q720_web()), ("ruled out", q1080_bluray())] {
        let held = Shelf::episodes(&[
            (E1, q720_web(), english()),
            (E2, second, english()),
            (E3, q720_web(), english()),
        ]);
        // The worst file is searched for: the first of equal ones, or the ruled-out one.
        let worst = if case == "gains" { E1 } else { E2 };
        let mut pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
        pack.wanted = episode_wanted(worst);
        let mut offers = vec![pack];
        offers.extend(english_singles(&episodes, "1080p.WEB-DL"));
        let shelf = Shelf::with_slots(vec![held], offers).await;
        rule_out(&shelf, |p| p.bluray.never = true).await;
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "{case}");
        assert_eq!(shelf.asked(), [episode_wanted(worst)], "{case}");
        let (holds, slots) = left_of(&shelf, &episodes).await;
        assert_eq!(holds, ["hpack"], "{case}");
        assert_eq!(slots, ["hpack"; 3], "{case}");
        the_next_day_changes_nothing(&shelf, &episodes, case).await;
    }
}

/// Rule 24: one file that the pack on offer would not improve by the step keeps the pack, and
/// its other episodes go one by one.
#[tokio::test]
async fn a_pack_with_one_better_file_goes_one_episode_at_a_time() {
    let episodes = season(3);
    let held = Shelf::episodes(&[
        (E1, q720_web(), english()),
        (E2, hevc(q1080_web()), english()),
        (E3, q720_web(), english()),
    ]);
    let mut offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    offers.extend(english_singles(&episodes, "1080p.WEB-DL"));
    let shelf = Shelf::with_slots(vec![held], offers).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hnew1", "hnew3"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hnew1", "hnew3", "hold"]);
    assert_eq!(slots, ["hnew1", "hold", "hnew3"]);
    the_next_day_changes_nothing(&shelf, &episodes, "one better file").await;
}

/// Every pack swap judges each episode at its own file (rule 24): a pack whose name says 1080p
/// and one of whose files is 720p is staged once, dropped and remembered, and so is one that
/// lacks an episode, one of two seasons and one whose file has the wrong sound. The pack held
/// stays, and no day stages it again.
#[tokio::test]
async fn a_pack_on_offer_that_falls_short_is_staged_once() {
    let episodes = season(2);
    let whole = || pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
    let lesser = {
        let mut pack = whole();
        pack.pack[1].0 = "S.S01/S.S01E02.720p.WEB-DL.mkv".into();
        pack
    };
    let short = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&[E1]));
    let two_seasons = {
        let mut pack = whole();
        let other = ("S.S02E01.1080p.WEB-DL.mkv".into(), (2, 1), None);
        pack.pack.push(other);
        pack
    };
    let russian_file = [(E1, Some(english())), (E2, Some(russian()))];
    let russian_file = pack_offer("hpack", "1080p.WEB-DL", &russian_file);
    for (case, pack) in [
        ("a lesser file", lesser),
        ("an episode short", short),
        ("two seasons", two_seasons),
        ("the wrong sound", russian_file),
    ] {
        let held = Shelf::episodes(&[(E1, q720_web(), english()), (E2, q720_web(), english())]);
        let shelf = Shelf::with_slots(vec![held], vec![pack]).await;
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"], "{case}, day {day}");
            assert_eq!(shelf.holds().await, ["hold"], "{case}, day {day}");
        }
        // Only a pack whose names promise every episode enough is read.
        let read = !shelf.prober.probed.lock().unwrap().is_empty();
        assert_eq!(read, case == "the wrong sound", "{case}");
    }
}

/// Rule 24 of the unread-files design holds for a pack too: a file unchecked only for its
/// subtitles goes into no pack of a lesser source.
#[tokio::test]
async fn a_pack_gives_up_no_source_for_a_pack_s_subtitles() {
    let without = || reading(&["eng"], &[]);
    for (name, taken) in [("1080p.WEB-DL", false), ("1080p.BluRay", true)] {
        let held = Shelf::episodes(&[
            (E1, q720_bluray(), without()),
            (E2, q720_bluray(), without()),
        ]);
        let pack = pack_offer("hpack", name, &in_english_pack(&[E1, E2]));
        let shelf = Shelf::with_slots(vec![held], vec![pack]).await;
        shelf.day().await;
        assert_eq!(shelf.added().len(), usize::from(taken), "{name}");
    }
}

/// Rules 12 and 24: a season pack at 2160p, on "Never", that an admin picked for two of its three
/// episodes is replaced whole. Neither a pack the pick passed over nor a better one that lacks an
/// episode the pack alone holds takes its place, the better single of the third episode stays
/// and plays, and no episode is lost.
#[tokio::test]
async fn a_picked_pack_on_never_is_replaced_whole_and_loses_no_episode_or_better_copy() {
    for older in [true, false] {
        let held = Shelf::episodes(&[E1, E2, E3].map(|e| (e, q2160_remux(), english())));
        let copies = vec![single("hbetter", E3, q1080_remux(), english()), held];
        let offers = vec![
            pack_offer("hpassed", "1080p.BluRay", &in_english_pack(&season(3))),
            pack_offer("hshort", "1080p.BluRay.REMUX", &in_english_pack(&[E1, E3])),
            pack_offer("hnew", "1080p.BluRay", &in_english_pack(&season(3))),
        ];
        let shelf = Shelf::with_slots(copies, offers).await;
        for episode in [E1, E2] {
            let store = &shelf.app.store;
            match older {
                true => older_pick(store, slot_of(episode), "hold", &["hpassed"]).await,
                false => pick(store, slot_of(episode), "hold", &["hpassed"]).await,
            }
        }
        for day in 1..=3 {
            shelf.day().await;
            let case = format!("picked in the build before: {older}, day {day}");
            let added = shelf.added();
            assert!(!added.contains(&"hpassed".to_string()), "{case}: {added:?}");
            assert_eq!(added.iter().filter(|h| *h == "hnew").count(), 1, "{case}");
            let (holds, slots) = left_of(&shelf, &season(3)).await;
            assert_eq!(holds, ["hbetter", "hnew"], "{case}");
            assert_eq!(slots, ["hnew", "hnew", "hbetter"], "{case}");
        }
    }
}

/// Rules 24 and 28: the files of a pack on "Never" can wait their weeks from different days,
/// here the first since yesterday, the second for 3 days and the third for 5. The first of them
/// that is due a search then asks for a pack for them all, picked or not. With nothing to be
/// had, or only a pack that lacks an episode, each file is still searched for once a week, and
/// that pack is added once.
#[tokio::test]
async fn a_pack_whose_files_wait_from_different_days_is_still_replaced_whole() {
    let episodes = [E1, E2, E3];
    // On day 3 the third file is due, on day 5 the second and on day 7 the first.
    let whole = &in_english_pack(&episodes)[..];
    let on_day_3 = vec![(3, "hnew".to_string())];
    for (case, finds, days, expected) in [
        ("a pack", Some(whole), 3, (1, on_day_3.clone())),
        ("nothing", None, 30, (12, vec![])),
        ("a pack short of one", Some(&whole[..2]), 30, (12, on_day_3)),
    ] {
        for picked in [true, false] {
            let case = format!("{case}, picked: {picked}");
            let held = Shelf::episodes(&episodes.map(|e| (e, q2160_remux(), english())));
            // The search for any episode finds the pack.
            let found = |files| {
                episodes.map(|e| Offer {
                    wanted: episode_wanted(e),
                    ..pack_offer("hnew", "1080p.BluRay", files)
                })
            };
            let offers = finds.map(found).into_iter().flatten().collect();
            let shelf = Shelf::with_slots(vec![held], offers).await;
            for (episode, ago) in episodes.into_iter().zip([1, 3, 5]) {
                if picked {
                    pick(&shelf.app.store, slot_of(episode), "hold", &[]).await;
                }
                shelf
                    .searched_ago(&Shelf::old_path(episode), ago * DAY)
                    .await;
            }
            assert_eq!(over_days(&shelf, days).await, expected, "{case}");
            let left = if days == 3 { "hnew" } else { "hold" };
            let (holds, slots) = left_of(&shelf, &episodes).await;
            assert_eq!(holds, [left], "{case}");
            assert_eq!(slots, [left; 3], "{case}");
        }
    }
}

/// Ruling 29 in phase (a2) and for a pack in place of a pack: `hold`, a 2160p pack picked for
/// the first of its episodes, sits beside `hother`, a 1080p BluRay pack that holds both and a
/// third, and plays the others. Of eight singles and four packs that are no better than that none
/// is added on any of 30 days, picked or not. On the first day `hother` takes the slot of the
/// pick, since releases turned up that may replace it (rule 12), and dedup deletes `hold`. A
/// better single then upgrades the episode on the second day. A better pack is found to lack the
/// third episode once it is staged, so it is dropped again.
#[tokio::test]
async fn no_release_is_staged_for_a_pack_on_never_beside_a_better_copy_that_stays() {
    let single_of = |hash: &str, name| offer(episode_wanted(E1), hash, name, english());
    let pack_of = |hash: &str, name| pack_offer(hash, name, &in_english_pack(&[E1, E2]));
    for best in [None, Some("a single"), Some("a pack")] {
        for picked in [true, false] {
            let case = format!("{best:?}, picked: {picked}");
            let held = Shelf::episodes(&[E1, E2].map(|e| (e, q2160_remux(), english())));
            let files = [E1, E2, E3].map(|e| (e, q1080_bluray(), english()));
            let (_, other, reads) = Shelf::episodes(&files);
            let mut offers: Vec<Offer> = (1..=8)
                .map(|n| single_of(&format!("hsingle{n}"), "1080p.WEB-DL"))
                .chain((1..=4).map(|n| pack_of(&format!("hpack{n}"), "1080p.WEB-DL")))
                .collect();
            match best {
                Some("a single") => offers.push(single_of("hbest", "1080p.BluRay.REMUX")),
                Some(_) => offers.push(pack_of("hbest", "1080p.BluRay.REMUX")),
                None => {}
            }
            let shelf = Shelf::with_slots(vec![("hother", other, reads), held], offers).await;
            let store = &shelf.app.store;
            let on_hold = SelectionEntry {
                hash: "hold".into(),
                file_path: Shelf::old_path(E1),
            };
            store.put_selection(slot_of(E1), on_hold).await.unwrap();
            if picked {
                pick(store, slot_of(E1), "hold", &[]).await;
            }
            let days = if best.is_some() { 2 } else { 30 };
            let (searches, added) = over_days(&shelf, days).await;
            let upgraded = picked && best == Some("a single");
            let the_day_after = (picked && best.is_some()).then(|| (2, "hbest".to_string()));
            assert_eq!(added, Vec::from_iter(the_day_after), "{case}");
            if best.is_none() {
                // One a day for the pack that stays, and the one for the pick.
                assert_eq!(searches, if picked { 31 } else { 30 }, "{case}");
            }
            if picked {
                let serves = if upgraded { "hbest" } else { "hother" };
                assert_eq!(shelf.serves(slot_of(E1)).await, serves, "{case}");
            }
            let holds: &[&str] = if upgraded {
                &["hbest", "hother"]
            } else {
                &["hother"]
            };
            assert_eq!(shelf.holds().await, holds, "{case}");
        }
    }
}

/// A pack the debrid service refuses with a 403 is asked for once a week in place of a pack on
/// "Never", also when the weeks of the old pack's files start on different days. The service
/// takes no other add, so the refusal is not counted (ruling 98 of the points plan).
#[tokio::test]
async fn a_refused_pack_is_tried_once_a_week_though_the_weeks_are_spread() {
    let episodes = season(7);
    let files: Vec<_> = (episodes.iter())
        .map(|&e| (e, q2160_remux(), english()))
        .collect();
    let offers = (episodes.iter()).map(|&e| {
        let pack = pack_offer("hnew", "1080p.BluRay", &in_english_pack(&episodes));
        let found = Offer {
            wanted: episode_wanted(e),
            ..pack
        };
        faulty(found, Fault::Refused(403))
    });
    let shelf = Shelf::with_slots(vec![Shelf::episodes(&files)], offers.collect()).await;
    for (days, &episode) in episodes.iter().enumerate() {
        let path = Shelf::old_path(episode);
        shelf.searched_ago(&path, days as u64 * DAY).await;
    }
    let (_, added) = over_days(&shelf, 30).await;
    let days: Vec<u64> = added.iter().map(|(day, _)| *day).collect();
    assert_eq!(days, [2, 9, 16, 23, 30]);
    assert_eq!(shelf.holds().await, ["hold"]);
}

/// A pack partly at 2160p is judged at each episode's own file. The first is at
/// 2160p and the second at 1080p. A 1080p WEB pack replaces the pack only when the second gains
/// the step by it and "Never" rules the first one out.
#[tokio::test]
async fn a_pack_partly_on_never_is_judged_at_each_file() {
    for (second, never, taken) in [
        (q1080_bluray(), true, false),
        (q1080_hdtv(), true, true),
        (q1080_hdtv(), false, false),
    ] {
        let case = format!("tier {}, never 2160p: {never}", second.source_tier);
        let held = Shelf::episodes(&[(E1, q2160_remux(), english()), (E2, second, english())]);
        let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&[E1, E2]));
        let shelf = Shelf::with_slots(vec![held], vec![pack]).await;
        rule_out(&shelf, |p| p.p2160.never = never).await;
        for day in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added().len(), usize::from(taken), "{case}, day {day}");
            let left = if taken { "hpack" } else { "hold" };
            assert_eq!(shelf.holds().await, [left], "{case}, day {day}");
        }
    }
}

/// Ruling 2 of the points plan: where the search for a pack's worst file promises nothing for
/// its other files, every unchecked file it serves has had its search, so the pack waits its
/// week and is not searched for on every pass.
#[tokio::test]
async fn a_pack_of_unchecked_files_that_finds_nothing_waits_a_week() {
    let episodes = season(3);
    let held = episodes
        .iter()
        .map(|&ep| (ep, q1080_web(), reading(&["eng"], &[])))
        .collect::<Vec<_>>();
    let shelf = Shelf::with_slots(vec![Shelf::episodes(&held)], vec![]).await;
    shelf.offers.down.store(true, Ordering::SeqCst);
    shelf.pass().await;
    assert_eq!(shelf.asked(), [episode_wanted(E1)], "the search is down");
    shelf.offers.down.store(false, Ordering::SeqCst);
    for (pass, asked) in [(1, vec![episode_wanted(E1)]), (2, vec![]), (3, vec![])] {
        shelf.pass().await;
        assert_eq!(shelf.asked(), asked, "pass {pass}");
    }
    for &episode in &episodes {
        let path = Shelf::old_path(episode);
        assert!(shelf.searched(&path).await.is_some(), "{episode:?}");
        shelf.searched_ago(&path, 7 * DAY).await;
    }
    shelf.pass().await;
    assert_eq!(shelf.asked(), [episode_wanted(E1)], "a week later");
}

/// Ruling 53 of the points plan: a pack is replaced whole when every episode it serves gains,
/// though the slot of another names a better single. That single keeps its slot, through the
/// swap, dedup, the repoint and the next pass.
#[tokio::test]
async fn a_pack_beside_a_better_single_is_replaced_whole() {
    let episodes = season(3);
    let held = Shelf::episodes(&[
        (E1, q720_web(), english()),
        (E2, q720_web(), english()),
        (E3, q720_web(), english()),
    ]);
    let copies = vec![single("hbest", E3, q1080_remux(), english()), held];
    let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
    let shelf = Shelf::with_slots(copies, vec![pack]).await;
    shelf.pass().await;
    let after_the_pass = left_of(&shelf, &episodes).await;
    assert_eq!(after_the_pass.0, ["hbest", "hpack"]);
    assert_eq!(after_the_pass.1, ["hpack", "hpack", "hbest"]);
    shelf.scan().await;
    assert_eq!(left_of(&shelf, &episodes).await, after_the_pass);
    the_next_day_changes_nothing(&shelf, &episodes, "one pack").await;
}

/// Rule 24: a pack is replaced whole although one of its files is unchecked and waits its week
/// for a search of its own. The new pack has to improve on that file too: one of fewer points
/// is not taken.
#[tokio::test]
async fn an_unchecked_file_in_its_week_does_not_hold_its_pack_back() {
    let episodes = season(3);
    for (third, taken) in [(q720_web(), true), (q1080_remux(), false)] {
        let held = Shelf::episodes(&[
            (E1, q720_web(), english()),
            (E2, q720_web(), english()),
            (E3, third.clone(), reading(&["eng"], &[])),
        ]);
        let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
        let shelf = Shelf::with_slots(vec![held], vec![pack]).await;
        shelf.searched_ago(&Shelf::old_path(E3), DAY).await;
        shelf.pass().await;
        let left = if taken { "hpack" } else { "hold" };
        let (holds, slots) = left_of(&shelf, &episodes).await;
        assert_eq!(holds, [left], "{third:?}");
        assert_eq!(slots, [left; 3], "{third:?}");
    }
}

/// Ruling 53, the other side: an episode the pack does not serve for any other reason keeps the
/// pack. Here its file was not read yet, it has no slot, or its slot names a copy that has left
/// the account.
#[tokio::test]
async fn an_episode_left_out_for_another_reason_keeps_the_pack() {
    let episodes = season(3);
    for case in ["unread", "no slot", "a gone copy"] {
        let held = Shelf::episodes(&[
            (E1, q720_web(), english()),
            (E2, q720_web(), english()),
            (E3, q720_web(), english()),
        ]);
        let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
        let shelf = Shelf::with_slots(vec![held], vec![pack]).await;
        let store = &shelf.app.store;
        let path = Shelf::old_path(E3);
        match case {
            "unread" => read_before_the_picture(store, "hold", &path),
            "no slot" => store.remove_selection(slot_of(E3)).await.unwrap(),
            "a gone copy" => {
                let gone = SelectionEntry {
                    hash: "hgone".into(),
                    file_path: "S.S01E03.mkv".into(),
                };
                store.put_selection(slot_of(E3), gone).await.unwrap();
            }
            _ => unreachable!(),
        }
        shelf.pass().await;
        assert!(shelf.added().is_empty(), "{case}: {:?}", shelf.added());
        assert_eq!(shelf.holds().await, ["hold"], "{case}");
    }
}

/// Finding JB1 of the final review (ruling 76 of the points plan): a pack is replaced whole for
/// episode 2, and the slot of episode 1 names a 480p single. The old pack's own file of episode 1
/// is better, but nobody has read it, or the scan has not moved the slot yet. The pack stays for
/// that file, whose slot the next scan moves onto it once it was read. A file at 2160p keeps the
/// pack too. So it is where "Never" on 2160p rules out the file of episode 2.
#[tokio::test]
async fn a_replaced_pack_stays_for_its_better_file_of_an_episode_another_copy_serves() {
    for (case, better, served, read, never_2160p) in [
        ("unread", q1080_remux(), q720_web(), false, false),
        ("not moved yet", q1080_remux(), q720_web(), true, false),
        ("at 2160p", q2160_remux(), q720_web(), true, false),
        ("ruled out", q1080_remux(), q2160_remux(), false, true),
    ] {
        let (hold, record, mut reads) =
            Shelf::episodes(&[(E2, served, english()), (E1, better, english())]);
        if !read {
            reads.pop();
        }
        let sd = QualitySummary {
            resolution: 480,
            ..q720_web()
        };
        let copies = vec![single("hsingle", E1, sd, english()), (hold, record, reads)];
        // The search for either episode finds the pack, which alone holds episode 3.
        let offers = [E1, E2].map(|ep| Offer {
            wanted: episode_wanted(ep),
            ..pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&season(3)))
        });
        let shelf = Shelf::with_slots(copies, offers.into()).await;
        rule_out(&shelf, |p| p.p2160.never = never_2160p).await;
        shelf.pass().await;
        let (holds, slots) = left_of(&shelf, &[E1, E2]).await;
        assert_eq!(slots, ["hsingle", "hpack"], "{case}");
        assert_eq!(holds, ["hold", "hpack", "hsingle"], "{case}");
        if !read {
            let path = Shelf::old_path(E1);
            let tracks = english().tracks.into();
            let store = &shelf.app.store;
            let put = store.put_reading("hold".into(), path, 8_000_000_000, tracks, 1);
            put.await.unwrap();
        }
        shelf.scan().await;
        let (holds, slots) = left_of(&shelf, &[E1, E2]).await;
        assert_eq!(holds, ["hold", "hpack"], "{case}");
        assert_eq!(slots[1], "hpack", "{case}");
        assert!(["hold", "nothing"].contains(&slots[0].as_str()), "{case}");
        the_next_day_changes_nothing(&shelf, &[E1, E2], case).await;
    }
}

/// Finding JA4 of the final review (ruling 73 of the points plan): an episode still to be read
/// for its picture goes into no pack, so its season is not searched for until it was read.
#[tokio::test]
async fn no_pack_is_searched_for_while_a_file_of_the_season_is_to_be_read() {
    let episodes = season(3);
    let copies = [("h1", E1), ("h2", E2), ("h3", E3)]
        .map(|(hash, ep)| single(hash, ep, q1080_web(), english()));
    let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
    let shelf = Shelf::with_slots(copies.into(), vec![pack]).await;
    shelf.airs(&episodes);
    read_before_the_picture(&shelf.app.store, "h1", "h1/S.S01E01.mkv");
    shelf.pass().await;
    assert_eq!(shelf.asked(), [E2, E3].map(episode_wanted));
    let store = &shelf.app.store;
    let path = "h1/S.S01E01.mkv".to_string();
    let tracks = english().tracks.into();
    let put = store.put_reading("h1".into(), path, 8_000_000_000, tracks, 1);
    put.await.unwrap();
    shelf.pass().await;
    assert_eq!(shelf.asked(), [E1, E2, E3, E1].map(episode_wanted));
    assert_eq!(shelf.added(), ["hpack"]);
}

/// Finding I2 of the re-review of Task 7: the Settings page promises a replacement of a file of a
/// ruled-out kind only where the pass would look at it, for a slot that names its torrent, names
/// no copy in the account, or does not exist.
#[tokio::test]
async fn a_ruled_out_file_whose_slot_another_copy_holds_is_promised_no_replacement() {
    let bluray = |ep| (ep, q1080_bluray(), english());
    let pack = Shelf::episodes(&[bluray(E1), bluray(E2)]);
    let best = single("hbest", E1, q1080_remux(), english());
    let shelf = Shelf::with_slots(vec![best, pack], vec![]).await;
    rule_out(&shelf, |p| p.bluray.never = true).await;
    let store = &shelf.app.store;
    let config = shelf.app.config.get();
    let prefs = &config.acquisition.prefs;
    let records = store.all_torrents().await;
    let tables = crate::selection::DecidedTables::read(store, &records, prefs, now_secs())
        .await
        .unwrap();
    let (_, rec) = records.iter().find(|(hash, _)| hash == "hold").unwrap();
    let (listed, leaving, corrections) = Default::default();
    for (names, there, first) in [
        (Some("hbest"), vec!["hbest", "hold"], false),
        (Some("hbest"), vec!["hold"], true),
        (Some("hold"), vec!["hbest", "hold"], true),
        (None, vec!["hbest", "hold"], true),
    ] {
        let mut slots: std::collections::HashMap<String, String> =
            [(slot_of(E2), "hold".to_string())].into();
        slots.extend(names.map(|hash| (slot_of(E1), hash.to_string())));
        let engine = RuledOutCopies::of(
            &records,
            (&listed, &leaving),
            &corrections,
            &tables,
            (slots, there.iter().map(|hash| hash.to_string()).collect()),
        );
        let promised: Vec<bool> = (rec.read_files().iter())
            .map(|file| engine.may_replace("hold", rec, file))
            .collect();
        assert_eq!(promised, [first, true], "{names:?} with {there:?}");
    }
}

/// Finding E6 of the review of Task 6: the sample's candidates all turn out to be packs, but
/// another of its results is worth as much as the unchecked file of the second episode, which
/// gives way for that. That episode is searched for, and not noted as if it had been.
#[tokio::test]
async fn a_file_a_result_of_the_sample_would_improve_is_not_noted_as_searched_for() {
    let h264 = QualitySummary {
        codec: Some(crate::points::Codec::H264),
        ..q1080_web()
    };
    let mut held = Shelf::episodes(&[
        (E1, h264, english()),
        (E2, hevc(q1080_web()), reading(&["eng"], &[])),
    ]);
    // It holds a file DMM could not place, so no pack replaces it whole.
    if let Files::Read(files) = &mut held.1.files {
        files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
    }
    let mut in_disguise = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
    in_disguise.candidate.description = "S.2019.Complete.1080p.BluRay.x265\nRD+".into();
    let singles = english_singles(&[E1, E2], "1080p.WEB-DL");
    let mut offers = vec![in_disguise];
    offers.extend(singles);
    let shelf = Shelf::with_slots(vec![held], offers).await;
    shelf.pass().await;
    assert_eq!(shelf.asked(), [E1, E2].map(episode_wanted));
    assert_eq!(shelf.added(), ["hpack", "hnew2"]);
    assert_eq!(shelf.serves(slot_of(E2)).await, "hnew2");
}

/// Finding E6: a file of two episodes, unchecked or of a ruled-out kind, has had its search
/// once each of them has. While the check for the second gives no answer nothing is noted. The
/// ruled-out one is then searched for again the next day, for each episode. For the unchecked
/// one the first is the sample then, and what is found for it stands for the second (ruling 2).
#[tokio::test]
async fn a_file_of_two_episodes_waits_only_once_both_were_searched_for() {
    let path = "S.S01E01E02.old.mkv";
    for (case, quality, read, days) in [
        ("ruled out", q1080_bluray(), english(), 2),
        ("unchecked", q1080_web(), reading(&["eng"], &[]), 1),
    ] {
        let file = episode_file_of(path, &[E1, E2], quality);
        let record = crate::torrents::fixtures::added_directly(vec![the_show()], vec![file]);
        let good = || offer(episode_wanted(E1), "hseen", "1080p.WEB-DL", russian());
        let mute = Offer {
            tracks: None,
            ..offer(episode_wanted(E2), "hnew2", "1080p.WEB-DL", english())
        };
        let shelf = Shelf::with_slots(vec![("hold", record, vec![read])], vec![good(), mute]);
        let shelf = shelf.await;
        rule_out(&shelf, |p| p.bluray.never = true).await;
        for day in 1..=days {
            shelf.pass().await;
            let asked = shelf.asked();
            assert!(asked.contains(&episode_wanted(E2)), "{case}, day {day}");
            assert_eq!(shelf.searched(path).await, None, "{case}, day {day}");
        }
    }
}

/// Ruling 54 of the points plan: the files of a pack read before the picture was are due for it
/// alone. A ruled-out file read again an hour ago waits for them, so that one pack replaces the
/// pack, and no longer than a day.
#[tokio::test]
async fn a_ruled_out_file_waits_a_day_for_the_pictures_of_its_pack() {
    let episodes = season(3);
    let bluray = |ep: &(u32, u32)| (*ep, q1080_bluray(), english());
    for (read_ago, then_read, added) in [
        (3600, false, vec![]),
        (3600, true, vec!["hpack"]),
        (2 * DAY, false, vec!["hnew1"]),
    ] {
        let held: Vec<_> = episodes.iter().map(bluray).collect();
        let mut offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &in_english_pack(&episodes),
        )];
        offers.extend(english_singles(&episodes, "1080p.WEB-DL"));
        let shelf = Shelf::with_slots(vec![Shelf::episodes(&held)], offers).await;
        rule_out(&shelf, |p| p.bluray.never = true).await;
        let store = &shelf.app.store;
        let read = |ep: (u32, u32), ago: u64| {
            let (path, tracks) = (Shelf::old_path(ep), english().tracks);
            let at = now_secs() - ago;
            store.put_reading("hold".into(), path, 8_000_000_000, tracks.into(), at)
        };
        for ep in [E2, E3] {
            read_before_the_picture(store, "hold", &Shelf::old_path(ep));
        }
        read(E1, read_ago).await.unwrap();
        shelf.pass().await;
        if then_read {
            assert!(shelf.added().is_empty(), "{:?}", shelf.added());
            read(E2, 60).await.unwrap();
            read(E3, 60).await.unwrap();
            shelf.pass().await;
        }
        assert_eq!(shelf.added(), added, "{read_ago} s ago, {then_read}");
    }
}

/// Rule 27: the mirror gives the episodes of a pack added directly no slot. The one that fails
/// is replaced and its slot names the new copy, whether it has the wrong sound or no subtitles,
/// and whether it has no slot or one that names a copy no longer there. The other nine are
/// left as they were, with no slot, though better releases of them are to be found.
#[tokio::test]
async fn a_failing_file_of_a_mirrored_pack_with_no_slot_is_replaced_and_the_slot_names_the_new_copy(
) {
    for (failing, left_behind) in [
        (russian(), false),
        (russian(), true),
        (reading(&["eng"], &[]), false),
        (reading(&["eng"], &[]), true),
    ] {
        let case = format!("{:?}, {left_behind}", failing.tracks);
        let episodes: Vec<_> = (1..=10)
            .map(|e| {
                let read = if e == 3 { failing.clone() } else { english() };
                ((1, e), q1080_web(), read)
            })
            .collect();
        let offers = (1..=10)
            .map(|e| {
                let hash = format!("hnew{e}");
                offer(episode_wanted((1, e)), &hash, "1080p.BluRay", english())
            })
            .collect();
        let shelf = Shelf::new(vec![Shelf::episodes(&episodes)], offers).await;
        if left_behind {
            let entry = SelectionEntry {
                hash: "hgone".into(),
                file_path: "gone.mkv".into(),
            };
            shelf
                .app
                .store
                .put_selection(slot_of(E3), entry)
                .await
                .unwrap();
        }
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.asked(), [episode_wanted(E3)], "{case}, day {day}");
            assert_eq!(shelf.added(), ["hnew3"], "{case}, day {day}");
            assert_eq!(shelf.holds().await, ["hnew3", "hold"], "{case}, day {day}");
            for e in 1..=10 {
                let serves = shelf.serves(slot_of((1, e))).await;
                let expected = if e == 3 { "hnew3" } else { "nothing" };
                assert_eq!(serves, expected, "{case}, day {day}, episode {e}");
            }
        }
    }
}

/// Nor is one that nobody has read, one whose tracks could not be parsed, or one an admin
/// keeps searched for while it has no slot.
#[tokio::test]
async fn a_passing_file_of_such_a_pack_is_searched_for_never() {
    let offers = [E1, E2, E3]
        .map(|e| offer(episode_wanted(e), "hnew", "1080p.BluRay.REMUX", english()))
        .into();
    let no_tracks = reading(&[], &[]);
    let copies = vec![Shelf::episodes(&[
        (E1, q720_web(), english()),
        (E2, q720_web(), no_tracks),
        (E3, q720_web(), russian()),
    ])];
    let shelf = Shelf::new(copies, offers).await;
    let kept = (Shelf::old_path(E3), keep(&[]));
    let store = &shelf.app.store;
    store.keep_files("hold".into(), vec![kept]).await.unwrap();
    shelf.pass().await;
    assert!(shelf.asked().is_empty());
    assert!(shelf.added().is_empty());
}

/// Rule 27: a failing file with no slot is left alone when another copy that is there holds
/// its episode: the scan gives that episode a slot.
#[tokio::test]
async fn a_wrong_file_whose_episode_another_copy_holds_is_not_searched_for() {
    let good = crate::torrents::fixtures::added_directly(
        vec![the_show()],
        vec![
            episode_file_of("good/S01E01.mkv", &[E1], q720_web()),
            episode_file_of("good/S01E04.mkv", &[(1, 4)], q720_web()),
        ],
    );
    let copies = vec![
        Shelf::episodes(&[(E1, q1080_web(), russian()), (E2, q1080_web(), english())]),
        ("hgood", good, vec![english(), english()]),
    ];
    let new = offer(episode_wanted(E1), "hnew", "720p.WEB-DL", english());
    let shelf = Shelf::new(copies, vec![new]).await;
    shelf.day().await;
    assert!(!shelf.added().contains(&"hnew".to_string()));
    assert_eq!(shelf.serves(slot_of(E1)).await, "hgood");
}

/// Ruling X of the unread-files plan: the episodes of a pack in Russian are searched for when
/// the selection repoint would move none of their slots, here because the other pack's name
/// tags only Russian and its sound states no language, or nobody has read it.
#[tokio::test]
async fn a_wrong_pack_beside_one_the_repoint_takes_no_slot_for_is_searched_for() {
    for read in [Some(reading(&["und"], &["eng"])), None] {
        let case = format!("{read:?}");
        let dub = crate::torrents::fixtures::added_directly(
            vec![the_show()],
            vec![
                episode_file_of("S.S01.RUS/S.S01E01.RUS.mkv", &[E1], q720_web()),
                episode_file_of("S.S01.RUS/S.S01E02.RUS.mkv", &[E2], q720_web()),
            ],
        );
        let reads = read.map(|r| vec![r.clone(), r]).unwrap_or_default();
        let copies = vec![
            Shelf::episodes(&[(E1, q1080_web(), russian()), (E2, q1080_web(), russian())]),
            ("hdub", dub, reads),
        ];
        let offers = [E1, E2]
            .map(|e| {
                let hash = format!("hnew{}", e.1);
                offer(episode_wanted(e), &hash, "1080p.WEB-DL", english())
            })
            .into();
        let shelf = Shelf::with_slots(copies, offers).await;
        shelf.day().await;
        let asked = shelf.asked();
        assert!(asked.contains(&episode_wanted(E1)), "{case}: {asked:?}");
        assert!(asked.contains(&episode_wanted(E2)), "{case}: {asked:?}");
        assert_eq!(shelf.added(), ["hnew1", "hnew2"], "{case}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hnew1", "{case}");
        assert_eq!(shelf.serves(slot_of(E2)).await, "hnew2", "{case}");
        the_next_day_changes_nothing(&shelf, &[E1, E2], &case).await;
    }
}

/// The same pack beside one in English that the repoint moves the slots to: nothing is
/// searched for, and dedup then deletes the pack in Russian.
#[tokio::test]
async fn a_wrong_pack_beside_one_the_repoint_moves_the_slots_to_is_not_searched_for() {
    let good = crate::torrents::fixtures::added_directly(
        vec![the_show()],
        vec![
            episode_file_of("S.S01/S.S01E01.mkv", &[E1], q720_web()),
            episode_file_of("S.S01/S.S01E02.mkv", &[E2], q720_web()),
        ],
    );
    let copies = vec![
        Shelf::episodes(&[(E1, q1080_web(), russian()), (E2, q1080_web(), russian())]),
        ("hgood", good, vec![english(), english()]),
    ];
    let offers = [E1, E2]
        .map(|e| {
            let hash = format!("hnew{}", e.1);
            offer(episode_wanted(e), &hash, "1080p.WEB-DL", english())
        })
        .into();
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.day().await;
    let asked = shelf.asked();
    assert!(!asked.contains(&episode_wanted(E1)), "{asked:?}");
    assert!(!asked.contains(&episode_wanted(E2)), "{asked:?}");
    assert!(shelf.added().is_empty());
    assert_eq!(shelf.holds().await, ["hgood"]);
    the_next_day_changes_nothing(&shelf, &[E1, E2], "hgood").await;
}

/// Rulings X and Y: a pack serves its second episode in Russian, and another torrent holds an
/// English file of the first two. The pack is needed for its other episodes, so it stays, and
/// the second episode's slot goes to the file of two episodes, with no search, whether the
/// episode had a slot on the pack or none.
#[tokio::test]
async fn a_wrong_episode_another_file_carries_second_takes_that_file_without_a_search() {
    for slots in [true, false] {
        let case = format!("slots: {slots}");
        let double = crate::torrents::fixtures::added_directly(
            vec![the_show()],
            vec![episode_file_of("S.S01E01E02.mkv", &[E1, E2], q720_web())],
        );
        let copies = vec![
            Shelf::episodes(&[
                (E1, q1080_web(), english()),
                (E2, q1080_web(), russian()),
                (E3, q1080_web(), english()),
            ]),
            ("hdouble", double, vec![english()]),
        ];
        let offers = vec![offer(episode_wanted(E2), "hnew2", "720p.WEB-DL", english())];
        let shelf = if slots {
            Shelf::with_slots(copies, offers).await
        } else {
            Shelf::new(copies, offers).await
        };
        shelf.day().await;
        let asked = shelf.asked();
        assert!(!asked.contains(&episode_wanted(E2)), "{case}: {asked:?}");
        assert!(shelf.added().is_empty(), "{case}");
        assert_eq!(shelf.holds().await, ["hdouble", "hold"], "{case}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hold", "{case}");
        assert_eq!(shelf.serves(slot_of(E2)).await, "hdouble", "{case}");
        the_next_day_changes_nothing(&shelf, &[E1, E2, E3], &case).await;
    }
}

/// Phase (a) judges the file the episode's slot names when it names the torrent's: an English
/// 1080p file beside a larger Russian one is no file with the wrong sound, so a 720p release
/// does not take its place.
#[tokio::test]
async fn the_file_an_episode_slot_names_is_judged_and_not_the_torrent_s_largest() {
    let english_file = episode_file_of("S.S01E01.eng.mkv", &[E1], q1080_web());
    let russian_file = crate::torrents::FileRecord {
        bytes: 9_000_000_000,
        ..episode_file_of("S.S01E01.rus.mkv", &[E1], q1080_remux())
    };
    let record = crate::torrents::fixtures::added_directly(
        vec![the_show()],
        vec![english_file, russian_file],
    );
    let copies = vec![("hold", record, vec![english(), russian()])];
    let new = offer(episode_wanted(E1), "hnew", "720p.WEB-DL", english());
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    let named = shelf.app.store.get_selection(slot_of(E1)).await.unwrap();
    assert_eq!(named.file_path, "S.S01E01.eng.mkv");
    shelf.pass().await;
    assert!(shelf.added().is_empty());
    assert_eq!(shelf.holds().await, ["hold"]);
}

/// Rule 26: the shortcut that gives up on a pack at the first search with nothing better does
/// not hold for files with the wrong sound.
#[tokio::test]
async fn each_wrong_file_of_a_pack_is_searched_for_when_the_first_finds_nothing() {
    let copies = vec![Shelf::episodes(&[
        (E1, q720_web(), russian()),
        (E2, q1080_web(), russian()),
        (E3, q1080_web(), english()),
    ])];
    let new = offer(episode_wanted(E2), "hnew", "720p.WEB-DL", english());
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "day {day}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hold", "day {day}");
        assert_eq!(shelf.serves(slot_of(E2)).await, "hnew", "day {day}");
        assert_eq!(shelf.serves(slot_of(E3)).await, "hold", "day {day}");
        let asked = shelf.asked();
        assert_eq!(
            asked.contains(&episode_wanted(E1)),
            day == 1,
            "the search for the first is not repeated: {asked:?}"
        );
    }
}

/// A pack at 2160p whose files all have the wrong sound, with no pack ready, is replaced by
/// single episodes, and nothing is searched for on account of its resolution.
#[tokio::test]
async fn a_pack_replaced_for_its_sound_is_not_searched_for_for_its_size() {
    let copies = vec![Shelf::episodes(&[
        (E1, q2160_remux(), russian()),
        (E2, q2160_remux(), russian()),
    ])];
    let offers = [E1, E2]
        .map(|e| {
            let hash = format!("hnew{}", e.1);
            offer(episode_wanted(e), &hash, "1080p.WEB-DL", english())
        })
        .into();
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.pass().await;
    assert_eq!(shelf.holds().await, ["hnew1", "hnew2"]);
    // A search for a pack is one for the season's first episode: rule 26's, then one for each
    // episode.
    let mut asked = shelf.asked();
    asked.sort();
    let asked_for = [episode_wanted(E1), episode_wanted(E1), episode_wanted(E2)];
    assert_eq!(asked, asked_for);
}

/// Ruling 114 of the points plan: a pack holds episodes 1 to 3 in one file and episodes 2 and 3
/// in a better one that starts inside it. The slots of both go to the better file together, and
/// episode 1 stays. The 720p single on offer is worth less than that file, so it is not fetched.
#[tokio::test]
async fn episodes_go_together_to_a_better_file_that_starts_inside_the_one_they_play() {
    let q480 = QualitySummary {
        resolution: 480,
        ..q1080_web()
    };
    let (all, two) = ("S.S01E01E02E03.480p.mkv", "S.S01E02E03.1080p.mkv");
    let files = vec![
        episode_file_of(all, &[E1, E2, E3], q480),
        episode_file_of(two, &[E2, E3], q1080_web()),
    ];
    let record = crate::torrents::fixtures::added_directly(vec![the_show()], files);
    let held = ("hold", record, vec![english(), english()]);
    let single = offer(episode_wanted(E2), "hsingle", "720p.WEB-DL", english());
    let shelf = Shelf::with_slots(vec![held], vec![single]).await;
    for day in 1..=3 {
        shelf.day().await;
        for (episode, path) in [(E1, all), (E2, two), (E3, two)] {
            let entry = shelf.app.store.get_selection(slot_of(episode)).await;
            let named = entry.map(|entry| entry.file_path);
            assert_eq!(named.as_deref(), Some(path), "{episode:?} on day {day}");
        }
    }
    assert!(shelf.added().is_empty(), "{:?}", shelf.added());
}

/// Rule 26: a season whose every file has the wrong sound is replaced by one pack, which takes
/// every slot and counts as one of the 20. The old pack goes, the singles on offer are not
/// taken, and the next day changes nothing.
#[tokio::test]
async fn a_russian_season_is_replaced_by_one_english_pack() {
    let episodes = season(10);
    let mut offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    offers.extend(english_singles(&episodes, "1080p.WEB-DL"));
    let copies = vec![russian_pack(&episodes, q1080_web())];
    let shelf = Shelf::with_slots(copies, offers).await;
    assert_eq!(shelf.visit_the_show().await, 1, "one of the 20");
    shelf.scan().await;
    assert_eq!(shelf.added(), ["hpack"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hpack"]);
    assert!(slots.iter().all(|slot| slot == "hpack"), "{slots:?}");
    the_next_day_changes_nothing(&shelf, &episodes, "hpack").await;
}

/// Rules 20 and 21: the same when the pack in Russian is at 2160p, or when the pack in
/// English has a lower resolution.
#[tokio::test]
async fn a_russian_season_is_replaced_by_one_english_pack_at_a_lower_resolution() {
    for held in [q2160_remux(), q1080_remux()] {
        let case = format!("held at {}p", held.resolution);
        let episodes = season(3);
        let offers = vec![pack_offer(
            "hpack",
            "720p.WEB-DL",
            &in_english_pack(&episodes),
        )];
        let shelf = Shelf::with_slots(vec![russian_pack(&episodes, held)], offers).await;
        assert_eq!(shelf.visit_the_show().await, 1, "{case}");
        shelf.scan().await;
        let (holds, slots) = left_of(&shelf, &episodes).await;
        assert_eq!(holds, ["hpack"], "{case}");
        assert!(
            slots.iter().all(|slot| slot == "hpack"),
            "{case}: {slots:?}"
        );
        the_next_day_changes_nothing(&shelf, &episodes, &case).await;
    }
}

/// Rule 26: with no pack ready, each file is replaced by a single, as in any other pack.
#[tokio::test]
async fn with_no_pack_ready_its_episodes_are_replaced_one_at_a_time() {
    let episodes = season(3);
    let offers = english_singles(&episodes, "1080p.WEB-DL");
    let shelf = Shelf::with_slots(vec![russian_pack(&episodes, q1080_web())], offers).await;
    assert_eq!(shelf.visit_the_show().await, 3);
    shelf.scan().await;
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hnew1", "hnew2", "hnew3"]);
    assert_eq!(slots, ["hnew1", "hnew2", "hnew3"]);
    the_next_day_changes_nothing(&shelf, &episodes, "singles").await;
}

/// A pack one of whose files has the right sound is not replaced whole: its files with the
/// wrong sound go one at a time, and the one that passes keeps its slot.
#[tokio::test]
async fn a_pack_with_one_good_file_goes_one_at_a_time() {
    let episodes = season(3);
    let held = Shelf::episodes(&[
        (E1, q1080_web(), english()),
        (E2, q1080_web(), russian()),
        (E3, q1080_web(), russian()),
    ]);
    let mut offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    offers.extend(english_singles(&[E2, E3], "1080p.WEB-DL"));
    let shelf = Shelf::with_slots(vec![held], offers).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hnew2", "hnew3"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hnew2", "hnew3", "hold"]);
    assert_eq!(slots, ["hold", "hnew2", "hnew3"]);
    the_next_day_changes_nothing(&shelf, &episodes, "one good file").await;
}

/// A pack one of whose episodes another copy serves is not replaced whole: its other files go
/// one at a time, and it goes once none of its episodes needs it.
#[tokio::test]
async fn a_pack_half_replaced_is_not_searched_for_as_a_pack() {
    let episodes = season(3);
    let copies = vec![
        single("h1", E1, q1080_web(), english()),
        russian_pack(&episodes, q1080_web()),
    ];
    let mut offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    offers.extend(english_singles(&[E2, E3], "1080p.WEB-DL"));
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hnew2", "hnew3"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["h1", "hnew2", "hnew3"]);
    assert_eq!(slots, ["h1", "hnew2", "hnew3"]);
    the_next_day_changes_nothing(&shelf, &episodes, "half replaced").await;
}

/// Rule 26: a pack of two seasons, and one that cannot be deleted (added directly with a file
/// DMM could not place), go one episode at a time from the start: a new pack would leave them
/// in place and be staged again every day.
#[tokio::test]
async fn a_pack_of_two_seasons_and_one_that_cannot_be_deleted_never_stage_a_pack() {
    let two_seasons = vec![E1, (2, 2)];
    let mut protected = russian_pack(&[E1, E2], q1080_web());
    if let Files::Read(files) = &mut protected.1.files {
        files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
    }
    for (case, held, episodes) in [
        (
            "two seasons",
            russian_pack(&two_seasons, q1080_web()),
            two_seasons.clone(),
        ),
        ("cannot be deleted", protected, vec![E1, E2]),
    ] {
        let in_season_one: Vec<_> = episodes.iter().copied().filter(|(s, _)| *s == 1).collect();
        let mut offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &in_english_pack(&in_season_one),
        )];
        offers.extend(english_singles(&episodes, "1080p.WEB-DL"));
        let shelf = Shelf::with_slots(vec![held], offers).await;
        for day in 1..=2 {
            shelf.day().await;
            let added = shelf.added();
            assert!(
                !added.contains(&"hpack".to_string()),
                "{case}, day {day}: {added:?}"
            );
            for &(s, e) in &episodes {
                let serves = shelf.serves(slot_of((s, e))).await;
                assert_eq!(serves, format!("hnew{e}"), "{case}, day {day}, s{s}e{e}");
            }
        }
    }
}

/// Planning decision 3: while a file of a pack is still due a read and its newest reading is
/// under a day old, none of its files is replaced for its sound. Once the rest is read and has
/// the wrong sound too, one pack replaces it all; when the rest is still unread a day after,
/// the file read is replaced alone.
#[tokio::test]
async fn a_pack_half_read_waits_a_day_for_the_rest() {
    let episodes = season(3);
    for rest_read in [true, false] {
        let case = format!("the rest read: {rest_read}");
        let (hash, record, mut reads) = russian_pack(&episodes, q1080_web());
        reads.truncate(1);
        let mut offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &in_english_pack(&episodes),
        )];
        offers.extend(english_singles(&episodes, "720p.WEB-DL"));
        let shelf = Shelf::with_slots(vec![(hash, record, reads)], offers).await;
        let store = &shelf.app.store;
        let read = |episode: (u32, u32), at: u64| {
            let path = Shelf::old_path(episode);
            let read = russian().tracks.into();
            store.put_reading("hold".into(), path, 8_000_000_000, read, at)
        };
        read(E1, now_secs() - 3600).await.unwrap();
        shelf.day().await;
        assert!(shelf.added().is_empty(), "{case}");
        assert_eq!(shelf.searched(&Shelf::old_path(E1)).await, None, "{case}");
        if rest_read {
            for episode in [E2, E3] {
                read(episode, now_secs()).await.unwrap();
            }
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"], "{case}");
            // The pack was added by hand and its files were read within the day, so it stays
            // that day (ruling AJ of the unread-files plan), and goes once its readings are
            // a day old.
            assert_eq!(shelf.holds().await, ["hold", "hpack"], "{case}");
            for episode in [E1, E2, E3] {
                read(episode, now_secs() - DAY - 1).await.unwrap();
            }
            shelf.scan().await;
            assert_eq!(shelf.holds().await, ["hpack"], "{case}");
        } else {
            read(E1, now_secs() - 2 * DAY).await.unwrap();
            shelf.day().await;
            assert_eq!(shelf.added(), ["hnew1"], "{case}");
            assert_eq!(shelf.serves(slot_of(E1)).await, "hnew1", "{case}");
        }
    }
}

/// Rule 28: a pack whose files are not all read and passed is not taken, by consolidation, in
/// place of a season with the wrong sound, or in place of a pack on "Never". It is deleted
/// and blacklisted, and the old copies keep their slots.
#[tokio::test]
async fn a_pack_with_one_russian_file_is_not_taken() {
    let episodes = season(3);
    let mixed = || {
        vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &[
                (E1, Some(english())),
                (E2, Some(russian())),
                (E3, Some(english())),
            ],
        )]
    };
    let singles = vec![
        single("h1", E1, q720_web(), english()),
        single("h2", E2, q720_web(), english()),
        single("h3", E3, q720_web(), english()),
    ];
    let at_2160p: Vec<_> = episodes
        .iter()
        .map(|&episode| (episode, q2160_remux(), english()))
        .collect();
    for (case, copies) in [
        ("consolidation", singles),
        (
            "the wrong sound",
            vec![russian_pack(&episodes, q1080_web())],
        ),
        ("ruled out", vec![Shelf::episodes(&at_2160p)]),
        ("a pick", vec![Shelf::episodes(&at_2160p)]),
    ] {
        let shelf = Shelf::with_slots(copies, mixed()).await;
        shelf.airs(&episodes);
        if case == "a pick" {
            pick_what_is_served(&shelf.app.store).await;
        }
        let before = left_of(&shelf, &episodes).await;
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "{case}");
        assert!(shelf.blacklisted("hpack").await, "{case}");
        let after = left_of(&shelf, &episodes).await;
        assert_eq!(after, before, "{case}: the old copies are untouched");
    }
}

/// A season held as `hold`, a pack in Russian, or as singles in English at 720p for
/// consolidation, and `hpack`, a 1080p pack in English on offer whose second file holds
/// `second`. TMDB lists the season as aired.
async fn a_pack_whose_second_file(second: Option<Reading>, consolidation: bool) -> Shelf {
    let episodes = season(3);
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &[(E1, Some(english())), (E2, second), (E3, Some(english()))],
    )];
    let copies = if consolidation {
        vec![
            single("h1", E1, q720_web(), english()),
            single("h2", E2, q720_web(), english()),
            single("h3", E3, q720_web(), english()),
        ]
    } else {
        vec![russian_pack(&episodes, q1080_web())]
    };
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    shelf
}

/// The searches for the files of `hold`, a season with the wrong sound, made a week ago, unless
/// the shelf consolidates.
async fn a_week_goes_by(shelf: &Shelf, consolidation: bool) {
    if !consolidation {
        for episode in season(3) {
            shelf
                .searched_ago(&Shelf::old_path(episode), 8 * 86_400)
                .await;
        }
    }
}

/// Rule 28 and ruling AA: a pack with a file whose tracks cannot be parsed is deleted and not
/// blacklisted, in place of a season with the wrong sound and by consolidation. It is
/// remembered for the season, so the next day stages nothing.
#[tokio::test]
async fn a_pack_with_one_file_that_cannot_be_parsed_is_deleted_and_not_blacklisted() {
    for consolidation in [false, true] {
        let case = format!("consolidation {consolidation}");
        let shelf = a_pack_whose_second_file(Some(english()), consolidation).await;
        let corrupt = pack_file_url("hpack", 1);
        shelf.prober.corrupt.lock().unwrap().insert(corrupt);
        let before = left_of(&shelf, &season(3)).await;
        for day in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"], "{case}, day {day}");
            assert!(!shelf.blacklisted("hpack").await, "{case}, day {day}");
            let after = left_of(&shelf, &season(3)).await;
            assert_eq!(after, before, "{case}, day {day}");
            a_week_goes_by(&shelf, consolidation).await;
        }
    }
}

/// The same for a file whose reading holds no track: nothing in it can be checked.
#[tokio::test]
async fn a_pack_with_one_file_with_no_tracks_is_deleted_and_not_blacklisted() {
    for consolidation in [false, true] {
        let case = format!("consolidation {consolidation}");
        let no_tracks = Some(reading(&[], &[]));
        let shelf = a_pack_whose_second_file(no_tracks, consolidation).await;
        let before = left_of(&shelf, &season(3)).await;
        for day in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"], "{case}, day {day}");
            assert!(!shelf.blacklisted("hpack").await, "{case}, day {day}");
            let after = left_of(&shelf, &season(3)).await;
            assert_eq!(after, before, "{case}, day {day}");
            a_week_goes_by(&shelf, consolidation).await;
        }
    }
}

/// Rule 28 and ruling AC: a read that gives no answer defers the pack, which is neither
/// blacklisted nor deleted from the search. The visit goes on to search for each file with
/// the wrong sound by itself, and notes none of those searches. The visit of the next day reads
/// only the files it has no reading of.
#[tokio::test]
async fn a_read_with_no_answer_defers_the_pack_and_the_next_visit_reads_only_what_is_missing() {
    let episodes = season(3);
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(vec![russian_pack(&episodes, q1080_web())], offers).await;
    let url = |index| pack_file_url("hpack", index);
    shelf.prober.silent.lock().unwrap().insert(url(1));
    shelf.day().await;
    assert_eq!(shelf.probed(), [url(0), url(1)]);
    assert_eq!(shelf.added(), ["hpack"]);
    assert_eq!(shelf.holds().await, ["hold"]);
    assert!(!shelf.blacklisted("hpack").await);
    let asked: Vec<Wanted> = [E1, E1, E2, E3].map(episode_wanted).into();
    assert_eq!(shelf.asked(), asked, "the pack, then each file by itself");
    for &episode in &episodes {
        let path = Shelf::old_path(episode);
        assert_eq!(shelf.searched(&path).await, None, "{episode:?}");
    }
    shelf.prober.silent.lock().unwrap().clear();
    shelf.day().await;
    assert_eq!(shelf.probed(), [url(1), url(2)]);
    assert_eq!(shelf.added(), ["hpack", "hpack"]);
    assert_eq!(shelf.holds().await, ["hpack"]);
}

/// Ruling AC: a pack whose file never answers waits, and the rest of the show goes on. The
/// third episode, a single, gets its upgrade the same day. The pack is tried again on each of
/// the next two days, and after those three passes without an answer it is not searched for
/// before a week is out.
#[tokio::test]
async fn a_pack_whose_file_never_answers_waits_while_the_rest_of_the_show_goes_on() {
    let pair = [E1, E2];
    let offers = vec![
        pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&pair)),
        offer(episode_wanted(E3), "hnew3", "1080p.WEB-DL", english()),
    ];
    let copies = vec![
        russian_pack(&pair, q1080_web()),
        single("h3", E3, q720_web(), english()),
    ];
    let shelf = Shelf::with_slots(copies, offers).await;
    let silent = pack_file_url("hpack", 1);
    shelf.prober.silent.lock().unwrap().insert(silent);
    let episodes = season(3);
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack", "hnew3"]);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["hnew3", "hold"]);
    assert_eq!(slots, ["hold", "hold", "hnew3"]);
    assert!(!shelf.blacklisted("hpack").await);
    // On day 4 the pack is passed over, and that search is the one that found nothing.
    for (day, searched, times) in [
        (2, true, 2),
        (3, true, 3),
        (4, true, 3),
        (5, false, 3),
        (6, false, 3),
    ] {
        shelf.asked();
        shelf.day().await;
        let added = shelf.added();
        let packs = added.iter().filter(|h| *h == "hpack").count();
        assert_eq!((packs, added.len()), (times, times + 1), "day {day}");
        let searched_e1 = shelf.asked().contains(&episode_wanted(E1));
        assert_eq!(searched_e1, searched, "day {day}");
    }
}

/// Ruling Z: only the files the swap puts in a slot must pass. A file of the pack the scan
/// places on an episode with no slot is read and stored, and its Russian sound costs the pack
/// nothing: the pack is taken and nothing is blacklisted. The scan then gives that file the
/// slot of the episode it alone holds, and the next day changes nothing. Its one cost is a
/// search for that file the next day, beside the daily search for the first episode that a
/// pack whose third file is in English has too.
#[tokio::test]
async fn a_good_pack_with_a_russian_file_outside_its_slots_is_taken() {
    for third_sound in [russian(), english()] {
        let in_russian = third_sound == russian();
        let case = format!("third file in Russian: {in_russian}");
        let pair = [E1, E2];
        let offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &[
                (E1, Some(english())),
                (E2, Some(english())),
                (E3, Some(third_sound.clone())),
            ],
        )];
        let shelf = Shelf::with_slots(vec![russian_pack(&pair, q1080_web())], offers).await;
        shelf.visit_the_show().await;
        assert_eq!(shelf.added(), ["hpack"], "{case}");
        assert_eq!(shelf.holds().await, ["hpack"], "{case}");
        assert!(!shelf.blacklisted("hpack").await, "{case}");
        let third = "S.S01.1080p.WEB-DL/S.S01E03.1080p.WEB-DL.mkv";
        let readings = shelf.app.store.all_readings().await;
        let stored = readings.get("hpack").and_then(|files| files.get(third));
        let stored = stored.map(|r| r.tracks.clone());
        assert_eq!(stored, Some(third_sound.tracks), "{case}");
        shelf.scan().await;
        shelf.asked();
        the_next_day_changes_nothing(&shelf, &season(3), &case).await;
        let mut asked = vec![episode_wanted(E1)];
        if in_russian {
            asked.insert(0, episode_wanted(E3));
        }
        assert_eq!(shelf.asked(), asked, "{case}");
        let noted = shelf.searched_in("hpack", third).await.is_some();
        assert_eq!(noted, in_russian, "{case}");
    }
}

/// Ruling AA keeps its own memory. A season held as a pack in Russian of its first ten
/// episodes, and a single in English of the eleventh. Rule 26 searched for the pack a few days
/// ago, so on the first day consolidation stages the pack in English of the ten, finds the
/// eleventh missing and drops it for consolidation. Once the week is out, rule 26 still takes
/// it in place of the pack in Russian.
#[tokio::test]
async fn a_pack_consolidation_cannot_use_still_replaces_a_pack_with_the_wrong_sound() {
    let ten = season(10);
    let eleven = season(11);
    let offers = vec![pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&ten))];
    let copies = vec![
        russian_pack(&ten, q1080_web()),
        single("h11", (1, 11), q720_web(), english()),
    ];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&eleven);
    for &episode in &ten {
        shelf
            .searched_ago(&Shelf::old_path(episode), 3 * 86_400)
            .await;
    }
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"], "consolidation stages it");
    assert_eq!(shelf.holds().await, ["h11", "hold"]);
    for &episode in &ten {
        shelf
            .searched_ago(&Shelf::old_path(episode), 8 * 86_400)
            .await;
    }
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack", "hpack"], "rule 26 takes it");
    let (holds, slots) = left_of(&shelf, &eleven).await;
    assert_eq!(holds, ["h11", "hpack"]);
    assert!(slots[..10].iter().all(|slot| slot == "hpack"), "{slots:?}");
    assert_eq!(slots[10], "h11");
}

/// A pack serves its second episode in Russian, and a single in English takes its place. A
/// pack of the season whose second file is in Russian too is not taken by consolidation, so
/// the season is not folded back, and two more days change nothing.
#[tokio::test]
async fn a_pack_split_for_its_sound_is_not_folded_back() {
    let episodes = season(3);
    let copies = vec![
        Shelf::episodes(&[(E1, q1080_web(), english()), (E2, q1080_web(), russian())]),
        single("h3", E3, q1080_web(), english()),
    ];
    let offers = vec![
        offer(episode_wanted(E2), "hnew2", "1080p.WEB-DL", english()),
        pack_offer(
            "hrus",
            "1080p.BluRay",
            &[
                (E1, Some(english())),
                (E2, Some(russian())),
                (E3, Some(english())),
            ],
        ),
    ];
    let shelf = Shelf::with_slots(copies, offers).await;
    shelf.airs(&episodes);
    shelf.day().await;
    assert_eq!(shelf.added(), ["hnew2", "hrus"]);
    assert!(shelf.blacklisted("hrus").await);
    let (holds, slots) = left_of(&shelf, &episodes).await;
    assert_eq!(holds, ["h3", "hnew2", "hold"]);
    assert_eq!(slots, ["hold", "hnew2", "h3"]);
    for _ in 1..=2 {
        the_next_day_changes_nothing(&shelf, &episodes, "after the split").await;
    }
}

/// A pack at 2160p with the wrong sound throughout is searched for whole by rule 26 and,
/// with nothing on offer, phase (a2) searches for each of its files. Nothing is searched for on
/// account of its resolution.
#[tokio::test]
async fn a_pack_searched_for_its_sound_is_not_searched_for_again_for_its_size() {
    let episodes = season(3);
    let copies = vec![russian_pack(&episodes, q2160_remux())];
    let shelf = Shelf::with_slots(copies, Vec::new()).await;
    shelf.visit_the_show().await;
    let asked: Vec<Wanted> = [E1, E1, E2, E3].map(episode_wanted).into();
    assert_eq!(shelf.asked(), asked);
}

/// Rule 29 where a pick on "Never" is replaced: a pack with one file with the wrong sound, whose
/// other file an admin picked at 2160p, counts as one of the 20, and waits once they are used
/// up.
#[tokio::test]
async fn a_picked_pack_on_never_with_a_russian_file_is_one_of_the_20() {
    let ordering = std::sync::atomic::Ordering::Relaxed;
    for used in [0, SWAPS_PER_PASS] {
        let taken = used == 0;
        let episodes = season(2);
        let held = [
            (E1, q2160_remux(), russian()),
            (E2, q2160_remux(), english()),
        ];
        let offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &in_english_pack(&episodes),
        )];
        let shelf = Shelf::with_slots(vec![Shelf::episodes(&held)], offers).await;
        older_pick(&shelf.app.store, slot_of(E2), "hold", &[]).await;
        let pass = UpgradePass::new(&shelf.app);
        let listing = shelf.app.provider.get_torrents().await.unwrap();
        pass.listing.set(listing).unwrap();
        pass.swaps.store(used, ordering);
        let hashes = shelf.holds().await;
        upgrade_show_episodes_and_packs(&pass, SHOW_TMDB, &hashes, Duration::ZERO).await;
        let case = format!("{used} used");
        assert_eq!(shelf.added().len(), usize::from(taken), "{case}");
        let counted = if taken { 1 } else { SWAPS_PER_PASS };
        assert_eq!(pass.swaps.load(ordering), counted, "{case}");
    }
}

/// Planning decision 3 and rule 19 of the points design, where a picked pack on "Never" is
/// replaced: a pack with a file nobody has read, whose newest reading is under a day old, is not
/// searched for until the day is out. The episode read is then looked for by itself, and the
/// pack is replaced whole once the other file is read too.
#[tokio::test]
async fn a_picked_pack_on_never_half_read_waits_a_day_for_the_rest() {
    let episodes = season(2);
    let (hash, record, mut reads) = Shelf::episodes(&[
        (E1, q2160_remux(), english()),
        (E2, q2160_remux(), english()),
    ]);
    reads.truncate(1);
    let offers = vec![pack_offer(
        "hpack",
        "1080p.WEB-DL",
        &in_english_pack(&episodes),
    )];
    let shelf = Shelf::with_slots(vec![(hash, record, reads)], offers).await;
    pick_what_is_served(&shelf.app.store).await;
    let read_at = |episode, at: u64| {
        let store = shelf.app.store.clone();
        async move {
            let path = Shelf::old_path(episode);
            let tracks = english().tracks.into();
            let read = store.put_reading("hold".into(), path, 8_000_000_000, tracks, at);
            read.await.unwrap();
        }
    };
    read_at(E1, now_secs() - 3600).await;
    shelf.visit_the_show().await;
    assert!(shelf.added().is_empty());
    assert!(shelf.asked().is_empty());
    read_at(E1, now_secs() - 2 * 86_400).await;
    shelf.visit_the_show().await;
    assert!(shelf.added().is_empty());
    assert_eq!(shelf.asked(), [episode_wanted(E1)]);
    read_at(E2, now_secs()).await;
    shelf.searched_ago(&Shelf::old_path(E1), 7 * DAY).await;
    shelf.visit_the_show().await;
    assert_eq!(shelf.added(), ["hpack"]);
    assert_eq!(shelf.holds().await, ["hpack"]);
}

/// One file carries two episodes in Russian. A release of the first leaves the torrent, which
/// serves the second; one of the second lets it go.
#[tokio::test]
async fn a_file_with_two_episodes_goes_only_when_both_are_replaced() {
    for slots in [true, false] {
        let path = "S.S01E01E02.old.mkv";
        let file = episode_file_of(path, &[E1, E2], q1080_remux());
        let record = crate::torrents::fixtures::added_directly(vec![the_show()], vec![file]);
        let copies = vec![("hold", record, vec![russian()])];
        let offers = vec![
            offer(episode_wanted(E1), "hnew1", "720p.WEB-DL", english()),
            offer(episode_wanted(E2), "hnew2", "720p.WEB-DL", english()),
        ];
        let shelf = if slots {
            Shelf::with_slots(copies, offers).await
        } else {
            Shelf::new(copies, offers).await
        };
        // The release of the second episode is not to be had on the first day.
        let hash = "hnew2".to_string();
        let store = &shelf.app.store;
        store
            .blacklist_add(
                MediaKind::Series,
                SHOW_TMDB,
                hash.clone(),
                "BadAudio",
                now_secs(),
            )
            .await
            .unwrap();
        shelf.day().await;
        assert_eq!(shelf.holds().await, ["hnew1", "hold"], "{slots}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hnew1", "{slots}");
        let second = if slots { "hold" } else { "nothing" };
        assert_eq!(shelf.serves(slot_of(E2)).await, second, "{slots}");
        assert!(
            shelf.searched(path).await.is_some(),
            "the second found none"
        );

        shelf.searched_ago(path, 8 * DAY).await;
        store
            .blacklist_remove(MediaKind::Series, SHOW_TMDB, hash)
            .await
            .unwrap();
        for day in 1..=2 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hnew1", "hnew2"], "{slots}, day {day}");
            assert_eq!(shelf.holds().await, ["hnew1", "hnew2"], "{slots}, {day}");
            assert_eq!(shelf.serves(slot_of(E2)).await, "hnew2", "{slots}, {day}");
        }
    }
}

/// Nor is a search noted for such a file while the search for one of its episodes gave no
/// answer: a week's wait would hold that episode too.
#[tokio::test]
async fn a_file_with_two_episodes_is_not_searched_out_while_one_search_was_deferred() {
    let path = "S.S01E01E02.old.mkv";
    let file = episode_file_of(path, &[E1, E2], q1080_remux());
    let record = crate::torrents::fixtures::added_directly(vec![the_show()], vec![file]);
    let new = Offer {
        tracks: None,
        ..offer(episode_wanted(E2), "hnew2", "720p.WEB-DL", english())
    };
    let shelf = Shelf::with_slots(vec![("hold", record, vec![russian()])], vec![new]).await;
    shelf.day().await;
    // Rule 26's search for a pack of both, as one for the first, then one for each.
    let both = [episode_wanted(E1), episode_wanted(E1), episode_wanted(E2)];
    assert_eq!(shelf.asked(), both);
    assert_eq!(shelf.searched(path).await, None);
    shelf.day().await;
    assert_eq!(shelf.asked(), both);
}

/// Phase (a2) gives an episode served at an unknown kind to any known single of as many points
/// (rule 21 of the points design), where a resolution nothing says has the points of the lowest
/// one, and what is known still counts.
#[test]
fn a_pack_file_of_an_unknown_kind_is_split_for_any_known_single_of_as_many_points() {
    let cand = |desc: &str| {
        release::parse(&RawCandidate {
            name: "Torrentio".into(),
            description: format!("{desc}\nRD+"),
            info_hash: "h".into(),
            file_idx: Some(0),
            file_name: Some(format!("{desc}.mkv")),
        })
    };
    let prefs = &default_prefs();
    let may_split = |cand: &release::ReleaseInfo, served: &QualitySummary| {
        passing(served.clone()).gives_way_to(&QualitySummary::of(cand), prefs)
    };
    let hdtv_720 = cand("S.S01E01.720p.HDTV.x264");
    assert!(may_split(&hdtv_720, &QualitySummary::unknown()));
    let mut untagged_res_bluray = q1080_bluray();
    untagged_res_bluray.resolution = 0;
    for more in ["S.S01E01.480p.BluRay.x264", "S.S01E01.720p.HDTV.x264"] {
        assert!(may_split(&cand(more), &untagged_res_bluray), "{more}");
    }
    assert!(
        !may_split(&cand("S.S01E01.480p.HDTV.x264"), &untagged_res_bluray),
        "the known source still counts"
    );
}

/// How a visit of the show `tmdb_id`, whose copies are `group`, ended.
async fn visit_ended(app: &AppState, tmdb_id: u64, group: &[String]) -> PackPhase {
    let pass = UpgradePass::new(app);
    let visit = upgrade_show_episodes_and_packs(&pass, tmdb_id, group, Duration::ZERO).await;
    match visit {
        ShowEpisodePass { busy: true, .. } => PackPhase::Busy,
        ShowEpisodePass { deferred: true, .. } => PackPhase::Deferred,
        _ => PackPhase::Done,
    }
}

/// No pack is looked for in place of a pack of a TMDB season the search has as two.
#[tokio::test]
async fn a_season_split_by_the_search_is_not_corrected_as_a_pack() {
    for split in [true, false] {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        pick_what_is_served(&h.app.store).await;
        let numbering = season_one_at_the_search(split);
        let row = crate::numbering::fixtures::row_in_force("tt9", numbering);
        h.app.store.put_numbering(h.tmdb, row).await.unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: h
                .app
                .scraper
                .find("tt9", MediaKind::Series, None, None)
                .await
                .unwrap(),
            ..Default::default()
        });
        h.app.scraper = scraper.clone();
        let corrected = visit_ended(&h.app, h.tmdb, &h.group_hashes).await;
        assert_eq!(corrected, PackPhase::Done);
        // Without a pack each of its two episodes is searched for by itself.
        let searches = if split { 2 } else { 1 };
        assert_eq!(scraper.call_count(), searches, "split={split}");
        assert_eq!(h.added.lock().unwrap().is_empty(), split, "split={split}");
    }
}

/// Under a translation, the pack that corrects another is recorded for the season's first
/// episode, which it was searched and read for, not for the episode the old pack's record names.
#[tokio::test]
async fn a_corrected_pack_under_a_translation_records_the_episode_searched() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let row = crate::numbering::fixtures::row_in_force("tt9", season_one_at_the_search(false));
    h.app.store.put_numbering(h.tmdb, row).await.unwrap();
    let mut old = h.app.store.get_owned(h.pack_hash.clone()).await.unwrap();
    old.request.episode = Some(2);
    h.app
        .store
        .put_read(h.pack_hash.clone(), old)
        .await
        .unwrap();
    let corrected = visit_ended(&h.app, h.tmdb, &h.group_hashes).await;
    assert_eq!(corrected, PackPhase::Done);
    let rec = h
        .app
        .store
        .get_owned("hpack1080".into())
        .await
        .expect("the pack is recorded");
    assert_eq!(
        (rec.request.season, rec.request.episode),
        (Some(1), Some(1))
    );
}

#[tokio::test]
async fn pack_correction_record_write_failure_keeps_the_old_pack() {
    // The replacement pack's record write fails: nothing is repointed or pruned, the staged pack
    // is deleted, and the pass reports a deferral.
    let (store, switch) = fail_after_arm_store();
    let h =
        show_harness_pack_2160_in(store.clone(), false, "S.2019.S01.1080p.BluRay.x265\nRD+").await;
    pick_what_is_served(&h.app.store).await;
    // The staging intent (opened, then given the torrent id) and the readings of the pack's two
    // files commit; the record write fails.
    let per_commit = syncs_per_commit(&store, &switch).await;
    switch.arm_after(4, per_commit);
    let deferred = visit_ended(&h.app, h.tmdb, &h.group_hashes).await;
    assert_eq!(
        deferred,
        PackPhase::Deferred,
        "a failed record write defers the pack"
    );
    assert_eq!(*h.deleted.lock().unwrap(), vec!["tpack1080".to_string()]);
    switch.disarm();
    let store = switch.reopen();
    assert!(store.get_owned(h.pack_hash.clone()).await.is_some());
    for e in [1, 2] {
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                .await
                .unwrap()
                .hash,
            h.pack_hash
        );
    }
}

/// Own a cached 2160p full-season pack (S01E01-E02, above the P1080 default ceiling); the
/// scraper offers only an OVER-ceiling 2160p pack candidate — no within-ceiling replacement
/// exists, so `release::hard_filter` excludes it entirely.
async fn show_harness_pack_2160_no_candidate() -> ShowUpgradeHarness {
    let store = mem_store().await;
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

    // Only an OVER-CEILING pack candidate is scrape-available — no within-ceiling replacement.
    let cand_4k = RawCandidate {
        name: "Torrentio\n2160p".into(),
        description: "S.2019.S01.2160p.BluRay.REMUX.x265\nRD+".into(),
        info_hash: "hpack4k".into(),
        file_idx: None,
        file_name: None,
    };
    let scraper = Arc::new(MockScraper {
        candidates: vec![cand_4k],
        ..Default::default()
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "tpack2160".into(),
            hash: pack_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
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
        cand_1080_hash: String::new(),
        old_2160_hash: String::new(),
        pack_hash,
        deleted,
        added,
    }
}

/// The replacement of a picked pack has its episodes read as `observe` records them (code-less
/// files under an explicit season folder included) and title-checks the file by its whole path
/// and the torrent name.
#[tokio::test]
async fn pack_correction_adopts_a_codeless_pack_checked_by_its_whole_path() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    let name = "S.2019.S01.1080p.BluRay";
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "tpack2160".into(),
            hash: h.pack_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet: Some(AddMagnetResponse {
            id: "tpack1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(codeless_season_pack_info(
            "tpack1080",
            &h.cand_1080_hash,
            name,
        )),
        resolved_url: Some("https://cdn/c1".into()),
        ..Default::default()
    });
    let validator = Arc::new(RecordingValidator::default());
    let app = app_with_validator(
        h.app.scraper.clone(),
        provider,
        h.app.store.clone(),
        passing_prober(),
        validator.clone(),
    );
    pick_what_is_served(&app.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    let rec = app
        .store
        .get_owned(h.cand_1080_hash.clone())
        .await
        .expect("the code-less replacement pack is adopted");
    assert_eq!(rec.provides, vec![(1, 1), (1, 2)]);
    for (e, file) in [(1, "E01 - A.mkv"), (2, "E02 - B.mkv")] {
        let sel = app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
            .await
            .unwrap();
        assert_eq!(sel.hash, h.cand_1080_hash);
        assert_eq!(sel.file_path, format!("{name}/Season 01/{file}"));
    }
    assert_eq!(
        *validator.seen.lock().unwrap(),
        vec![(format!("{name}/Season 01/E01 - A.mkv"), name.to_string())]
    );
}

#[tokio::test]
async fn pack_correction_keeps_better_slots_and_records_every_episode_of_the_replacement() {
    // The 2160p pack an admin picked provides E1–E3, but E2's slot serves a 1080p REMUX single,
    // and 2160p is on "Never". The replacement pack holds E1–E4. Only the slots the old pack
    // served move (E1, E3); E2 keeps its better single; and the replacement's `provides` lists
    // E4 too, so `monitor_episodes` never acquires a duplicate of it.
    let store = mem_store().await;
    let pack = TitleCopy {
        provides: vec![(1, 1), (1, 2), (1, 3)],
        ..ep_record(1, 1, q2160_remux())
    };
    let q1080_remux = QualitySummary {
        source_tier: 8_000,
        ..q1080_web()
    };
    let single = ep_record(1, 2, q1080_remux);
    store.put_read("pack2160".into(), pack).await.unwrap();
    store.put_read("e2remux".into(), single).await.unwrap();
    for (e, h) in [(1, "pack2160"), (2, "e2remux"), (3, "pack2160")] {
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
    let files = (1..=4u32)
        .map(|e| TorrentFile {
            id: e,
            path: format!("S.S01E{e:02}.1080p.BluRay.mkv"),
            bytes: 2_000_000_000,
            selected: 1,
        })
        .collect();
    let new_pack = TorrentInfo {
        id: "tpack1080".into(),
        hash: "hpack1080".into(),
        status: "downloaded".into(),
        files,
        ..Default::default()
    };
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![
            Torrent {
                id: "tpack2160".into(),
                hash: "pack2160".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "te2remux".into(),
                hash: "e2remux".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ],
        add_magnet: Some(AddMagnetResponse {
            id: "tpack1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(new_pack),
        resolved_url: Some("https://cdn/np".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
                info_hash: "hpack1080".into(),
                file_idx: None,
                file_name: None,
            }],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    for e in [1, 3] {
        let slot = crate::store::episode_slot(SHOW_TMDB, 1, e);
        older_pick(&store, slot, "pack2160", &[]).await;
    }
    let group = ["pack2160", "e2remux"].map(String::from);
    let pass = UpgradePass::new(&app);
    let listing = app.provider.get_torrents().await.unwrap();
    pass.listing.set(listing).unwrap();
    let visit = upgrade_show_episodes_and_packs(&pass, SHOW_TMDB, &group, Duration::ZERO).await;
    assert!(!visit.deferred && !visit.busy);
    let slot = |e: u32| {
        let store = store.clone();
        async move {
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .unwrap()
                .hash
        }
    };
    assert_eq!(slot(1).await, "hpack1080");
    assert_eq!(slot(2).await, "e2remux", "E2 keeps its better single");
    assert_eq!(slot(3).await, "hpack1080");
    assert_eq!(
        store.get_owned("hpack1080".into()).await.unwrap().provides,
        vec![(1, 1), (1, 2), (1, 3), (1, 4)]
    );
    assert!(
        store.get_owned("pack2160".into()).await.is_none(),
        "the over-ceiling pack is pruned"
    );
    assert!(store.get_owned("e2remux".into()).await.is_some());
    assert_eq!(*deleted.lock().unwrap(), vec!["tpack2160".to_string()]);
}

#[tokio::test]
async fn pack_correction_never_adopts_a_wrong_language_pack() {
    // An English-original show's 2160p pack, which an admin picked, and the only within-ceiling
    // cached pack is tagged Russian (name + 🇷🇺): the over-ceiling English pack is kept and
    // nothing is staged.
    let h = show_harness_pack_2160_with(false, "S.2019.S01.1080p.BluRay.x265.Rus\n🇷🇺\nRD+").await;
    pick_what_is_served(&h.app.store).await;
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
        h.added.lock().unwrap().clone(),
        Vec::<String>::new(),
        "the wrong-language pack is never staged"
    );
    assert!(h.deleted.lock().unwrap().is_empty());
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

/// Finding 6 of the account move's review: the pass searches for each pack, so it checks for a
/// waiting switch before each search.
#[tokio::test]
async fn a_pack_correction_searches_no_further_pack_once_a_move_is_waiting() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let scraper = Arc::new(MockScraper::default());
    h.app.connections.scraper.set(Some(scraper.clone()));
    let (run, switching) = a_move_waits(&h.app).await;
    let ended = visit_ended(&h.app, h.tmdb, &h.group_hashes).await;
    assert_eq!(ended, PackPhase::Busy);
    assert!(scraper.asked().is_empty(), "no pack is searched");
    drop(run);
    assert!(switching.await.unwrap());
}

#[tokio::test]
async fn over_ceiling_pack_with_no_conforming_candidate_is_kept() {
    // Own a cached 2160p full-season pack; ceiling 1080; scraper returns NO within-ceiling pack.
    let h = show_harness_pack_2160_no_candidate().await;
    pick_what_is_served(&h.app.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        h.app.store.get_owned(h.pack_hash.clone()).await.is_some(),
        "sole over-ceiling pack kept when no conforming replacement exists"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.pack_hash,
        "selection unchanged — nothing to repoint to"
    );
}

#[tokio::test]
async fn over_ceiling_pack_corrected_to_within_ceiling_replacement() {
    // Own a cached 2160p full-season pack (S01E01+E02); ceiling 1080; flag ON; the scraper
    // offers a cached within-ceiling 1080p full-season pack covering the SAME episodes. The
    // over-ceiling pack must be replaced: both episode slots repointed to the new pack, the old
    // pack pruned. This is the destructive SUCCESS path — the most impactful new behaviour.
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;

    // Both episode slots repointed to the within-ceiling replacement.
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash,
        "E01 slot repointed to the within-ceiling pack"
    );
    assert_eq!(
        h.app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 2))
            .await
            .unwrap()
            .hash,
        h.cand_1080_hash,
        "E02 slot repointed to the within-ceiling pack"
    );
    // Old over-ceiling pack pruned from owned.
    assert!(
        h.app.store.get_owned(h.pack_hash.clone()).await.is_none(),
        "old over-ceiling pack pruned"
    );
    // New within-ceiling pack recorded owned, covering the full owned episode set.
    let new_rec = h
        .app
        .store
        .get_owned(h.cand_1080_hash.clone())
        .await
        .expect("within-ceiling replacement recorded owned");
    assert!(
        new_rec.provides.contains(&(1, 1)) && new_rec.provides.contains(&(1, 2)),
        "replacement provides the full owned episode set: {:?}",
        new_rec.provides
    );
}

/// A busy provider (TorBox queued the add) stops phase (a2) at its first staging add: the next
/// pack-served episode is not staged, and the visit reports the provider busy.
#[tokio::test]
async fn a_busy_provider_stops_the_pack_served_phase() {
    let f = pack_fixture_with(
        &[(1, q1080_web()), (2, q1080_web())],
        &[1, 2, 3, 4],
        &[3, 4],
        q_sd_web_unverified(),
        vec![
            (3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL")),
            (4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL")),
        ],
        PackOpts {
            busy: true,
            ..Default::default()
        },
    )
    .await;
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(pass.busy, "the visit reports the provider busy");
    assert_eq!(*f.added.lock().unwrap(), vec!["hy3".to_string()]);
    assert!(f.deleted.lock().unwrap().is_empty());
    assert_eq!(slot_hash(&f.store, 3).await, PACK);
    assert_eq!(slot_hash(&f.store, 4).await, PACK);
}

/// A second cached within-ceiling replacement pack for the over-ceiling S01 pack (WEB, below the
/// harness's BluRay one).
fn second_1080_pack_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.WEB-DL.x265\nRD+".into(),
        info_hash: "hpack1080b".into(),
        file_idx: None,
        file_name: None,
    }
}

/// A busy provider stops the replacement of a picked pack at its first staging add: the next
/// replacement pack is not staged, and the visit reports the provider busy.
#[tokio::test]
async fn a_busy_provider_stops_pack_correction() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: vec![Torrent {
            id: "tpack2160".into(),
            hash: h.pack_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }],
        add_magnet_busy: true,
        added: added.clone(),
        deleted: h.deleted.clone(),
        ..Default::default()
    });
    let scraper = Arc::new(MockScraper {
        candidates: vec![
            show_harness_pack_candidate(&h),
            second_1080_pack_candidate(),
        ],
        ..Default::default()
    });
    let app = with_scraper_and_provider(&h.app, scraper, provider);
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(pass.busy, "the visit reports the provider busy");
    assert_eq!(
        added.lock().unwrap().len(),
        1,
        "one add met the busy provider"
    );
    assert!(h.deleted.lock().unwrap().is_empty(), "the pack is kept");
    assert!(app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

/// The harness's replacement-pack candidate ([`show_harness_pack_2160_with_1080_candidate`]).
fn show_harness_pack_candidate(h: &ShowUpgradeHarness) -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
        info_hash: h.cand_1080_hash.clone(),
        file_idx: None,
        file_name: None,
    }
}

#[tokio::test]
async fn over_ceiling_pack_correction_rejects_unverifiable_replacement() {
    // Only a probe `Pass` replaces a pack an admin picked: it is kept (sole copy) when the only
    // conforming replacement's tracks can't be checked.
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let app = with_unverifiable_prober(&h.app);
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    for e in [1, 2] {
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                .await
                .unwrap()
                .hash,
            h.pack_hash,
            "E0{e} slot must stay on the over-ceiling pack"
        );
    }
    assert!(app.store.get_owned(h.pack_hash.clone()).await.is_some());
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
        d.contains(&"tpack1080".to_string()),
        "the staged replacement must be deleted: {d:?}"
    );
    assert!(
        !d.contains(&"tpack2160".to_string()),
        "the over-ceiling pack must not be pruned: {d:?}"
    );
}

/// A pack with NO recorded quality serving an episode is the lowest quality too: phase (a2)
/// splits the served episode off to a known cached single.
#[tokio::test]
async fn pack_served_episode_of_an_unknown_quality_pack_is_upgraded() {
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "720p", "720p.HDTV"))],
        false,
    )
    .await;
    let pack = f.store.get_owned(PACK.into()).await.unwrap();
    f.store
        .put_read(
            PACK.into(),
            TitleCopy {
                quality: None,
                ..pack
            },
        )
        .await
        .unwrap();
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred);
    assert_eq!(
        slot_hash(&f.store, 4).await,
        "hy4",
        "E4 repointed to the known single"
    );
}

#[tokio::test]
async fn over_ceiling_pack_correction_propagates_apply_upgrade_defer() {
    // Replacing a pack whole once discarded apply_upgrade's result the same way. On a
    // post-staging Deferred it must return true (propagate the defer, leave the cursor unstamped
    // and the picked pack intact for a retry) rather than log a false "pack corrected".
    let store = mem_store().await;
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
    for (s, e, path) in [
        (1u32, 1u32, "S.S01E01.2160p.mkv"),
        (1, 2, "S.S01E02.2160p.mkv"),
    ] {
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, s, e),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: path.into(),
                },
            )
            .await
            .unwrap();
    }

    let cand = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
        info_hash: "hpack1080".into(),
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
            id: "tpack1080".into(),
            uri: String::new(),
        }),
        torrent_info: Some(TorrentInfo {
            id: "tpack1080".into(),
            hash: "hpack1080".into(),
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
        }),
        resolved_url: Some("https://cdn/np1".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    pick_what_is_served(&store).await;

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        std::slice::from_ref(&pack_hash),
        Duration::from_secs(0),
    )
    .await
    .deferred;

    assert!(
        deferred,
        "apply_upgrade Deferred during pack correction must propagate (cursor left unstamped)"
    );
    assert!(
        app.store.get_owned(pack_hash.clone()).await.is_some(),
        "over-ceiling pack kept intact for retry (rollback)"
    );
    assert!(
        app.store.get_owned("hpack1080".into()).await.is_none(),
        "staged replacement not recorded (rolled back)"
    );
    assert_eq!(
        app.store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash,
        pack_hash,
        "E01 slot unchanged after rollback"
    );
}

// ── pack-served episode upgrade tests (phase a2) ──────────────────────────────────────────

#[tokio::test]
async fn pack_served_episode_is_upgraded_and_superseded_pack_pruned() {
    // The SD-pack shape: E1–E3 are 1080p WEB singletons serving their own slots; E4 is served by
    // an SD `.avi` pack (unverified) that also provides E1–E4. A cached 1080p single for E4 is
    // scrape-available → E4 is repointed to it and, since the pack then serves nothing and its
    // other episodes are all held by the singletons, the pack is pruned.
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred, "a completed swap is not a deferral");
    assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
    let new_rec = f
        .store
        .get_owned("hy4".into())
        .await
        .expect("staged single recorded owned");
    assert_eq!(new_rec.provides, vec![(1, 4)]);
    assert!(
        f.store.get_owned(PACK.into()).await.is_none(),
        "fully-superseded pack's owned record removed"
    );
    let d = f.deleted.lock().unwrap().clone();
    assert!(d.contains(&format!("t{PACK}")), "pack deleted: {d:?}");
    for e in 1..=3u32 {
        let h = format!("s{e}");
        assert_eq!(slot_hash(&f.store, e).await, h, "E{e} slot untouched");
        assert!(f.store.get_owned(h.clone()).await.is_some(), "{h} kept");
        assert!(!d.contains(&format!("t{h}")), "{h} not deleted");
    }
}

/// [`pack_fixture`]'s phase-(a2) shape: 1080p WEB singles for E1–E3, the SD pack [`PACK`]
/// serving E4, and a 1080p single offered for E4.
async fn e4_pack_fixture() -> PackFixture {
    pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await
}

/// The SD pack's four `.avi` episode files, and with `unplaced` a `Season 02/E01 - Title` file
/// beside the show.
fn sd_pack_files(unplaced: bool) -> Vec<crate::torrents::FileRecord> {
    let mut files: Vec<crate::torrents::FileRecord> = (1..=4u32)
        .map(|e| {
            on_episode(
                &format!("Show.S01E01-E04/Show.s01e{e:02}.avi"),
                SHOW_TMDB,
                (1, e),
                Some(q_sd_web_unverified()),
            )
        })
        .collect();
    if unplaced {
        files.push(beside_the_show("Show.S01E01-E04/Season 02/E01 - Title.avi"));
    }
    files
}

/// Rule 31: a pack added directly that holds a file DMM could not place (a `Season 02/E01 -
/// Title` file, shown beside the show) stays as it was once phase (a2) moves its last served
/// slot, and only the slot moves. One whose files are all placed on episodes is pruned as
/// before.
#[tokio::test]
async fn pack_holding_a_file_with_no_episode_code_is_kept_after_its_last_slot_moves() {
    for unplaced in [true, false] {
        let f = e4_pack_fixture().await;
        let pack = show_torrent(Origin::AddedDirectly, sd_pack_files(unplaced));
        put_read_torrent(&f.store, &format!("t{PACK}"), PACK, &pack).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            slot_hash(&f.store, 4).await,
            "hy4",
            "E4 repointed either way"
        );
        let deleted = f.deleted.lock().unwrap().contains(&format!("t{PACK}"));
        assert_eq!(
            f.store.get_torrent(PACK.into()).await,
            unplaced.then_some(pack),
            "unplaced={unplaced}: the pack is kept only while it holds a file DMM could not place"
        );
        assert_eq!(deleted, !unplaced, "unplaced={unplaced}: pack deleted?");
    }
}

/// Rule 31 protects only a torrent added directly: a pack DMM fetched that holds a file it
/// could not place is pruned once phase (a2) moves its last served slot, like any other.
#[tokio::test]
async fn a_fetched_pack_holding_a_file_dmm_could_not_place_is_pruned_after_its_last_slot_moves() {
    let f = e4_pack_fixture().await;
    let pack = show_torrent(Origin::Fetched, sd_pack_files(true));
    put_read_torrent(&f.store, &format!("t{PACK}"), PACK, &pack).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&f.store, 4).await, "hy4");
    assert!(f.store.get_torrent(PACK.into()).await.is_none());
    assert!(f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
}

/// Rule 40: a pack that also holds the only copies of another show's episodes stays as it was
/// once phase (a2) moves its last served slot, while that show is kept, and only the slot
/// moves. With the other show only come along and listed by nobody, the pack goes.
#[tokio::test]
async fn a_pack_that_also_holds_another_kept_shows_episodes_stays_after_its_slots_move() {
    for other_listed in [true, false] {
        let f = e4_pack_fixture().await;
        let mut files = sd_pack_files(false);
        files.extend((1..=2u32).map(|e| {
            on_episode(
                &format!("Show.S01E01-E04/Extra/T.S01E{e:02}.1080p.WEB.mkv"),
                OTHER_SHOW,
                (1, e),
                Some(q1080_web()),
            )
        }));
        let pack = crate::torrents::fixtures::fetched(
            &held_show(),
            vec![held_show(), held_other_show()],
            files,
        );
        f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
        if other_listed {
            list_title(&f.store, MediaType::Show, OTHER_SHOW).await;
        }
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            slot_hash(&f.store, 4).await,
            "hy4",
            "other_listed={other_listed}: E4 moves"
        );
        assert_eq!(
            f.store.get_torrent(PACK.into()).await,
            other_listed.then_some(pack),
            "other_listed={other_listed}: the pack stays as it was only while the other show is kept"
        );
        assert_eq!(
            f.deleted.lock().unwrap().contains(&format!("t{PACK}")),
            !other_listed,
            "other_listed={other_listed}: pack deleted?"
        );
    }
}

/// Phase (a2) judges each episode a pack serves by the file it serves it from, as dedup does,
/// not by the pack's largest file. Here the largest file has no quality and the E02 file is at
/// 2160p, which is allowed: E01 moves to a better single, while E02 keeps its slot on the pack
/// for its points, so nothing is staged for it and the pack stays.
#[tokio::test]
async fn phase_two_judges_each_episode_by_its_own_file_and_keeps_one_at_2160p() {
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![
            (1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL")),
            (2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL")),
        ],
        false,
    )
    .await;
    let pack = show_torrent(
        Origin::Fetched,
        vec![
            crate::torrents::FileRecord {
                bytes: 3_000_000_000,
                ..on_episode("Show.S01E01-E04/Show.s01e01.avi", SHOW_TMDB, (1, 1), None)
            },
            on_episode(
                "Show.S01E01-E04/Show.s01e02.avi",
                SHOW_TMDB,
                (1, 2),
                Some(q2160_remux()),
            ),
        ],
    );
    allow_2160p(&f.app);
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&f.store, 1).await, "hy1", "E01 moves");
    assert_eq!(
        slot_hash(&f.store, 2).await,
        PACK,
        "the 2160p file keeps its slot"
    );
    assert_eq!(*f.added.lock().unwrap(), vec!["hy1".to_string()]);
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    assert!(!f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
}

/// Phase (a2) samples a pack by the worst file it serves: here E01 holds the pack's best file
/// (1080p BluRay, as do E02 to E04) and E05 its worst (an SD `.avi`), and only E05 has a better
/// single. E05 is searched first and moves there; E01 to E04 stay on the pack, which still
/// serves them.
#[tokio::test]
async fn a_pack_whose_first_episode_is_its_best_file_is_still_improved_at_a_worse_one() {
    let f = pack_fixture(
        &[],
        &[1, 2, 3, 4, 5],
        &[1, 2, 3, 4, 5],
        q_sd_web_unverified(),
        vec![(5, single_candidate(5, "hy5", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    let mut files: Vec<crate::torrents::FileRecord> = (1..=4u32)
        .map(|e| {
            on_episode(
                &format!("Show.S01E01-E04/Show.s01e{e:02}.avi"),
                SHOW_TMDB,
                (1, e),
                Some(q1080_bluray()),
            )
        })
        .collect();
    files.push(on_episode(
        "Show.S01E01-E04/Show.s01e05.avi",
        SHOW_TMDB,
        (1, 5),
        Some(q_sd_web_unverified()),
    ));
    let pack = show_torrent(Origin::Fetched, files);
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        f.calls.lock().unwrap().first(),
        Some(&(Some(1), Some(5))),
        "the worst file is the sample"
    );
    assert_eq!(slot_hash(&f.store, 5).await, "hy5", "E05 moves");
    for e in 1..=4u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
    }
    assert_eq!(*f.added.lock().unwrap(), vec!["hy5".to_string()]);
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// An episode whose 2160p file no single has more points than, while 2160p is allowed, does not
/// stop the rest of the pack from being scored.
/// Here E01's file is 2160p and E02's larger file has no quality: E02 moves to a better single,
/// and E01 keeps its slot on the pack.
#[tokio::test]
async fn a_pack_episode_at_2160p_does_not_stop_the_rest_from_being_scored() {
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![
            (1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL")),
            (2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL")),
        ],
        false,
    )
    .await;
    let pack = show_torrent(
        Origin::Fetched,
        vec![
            on_episode(
                "Show.S01E01-E04/Show.s01e01.avi",
                SHOW_TMDB,
                (1, 1),
                Some(q2160_remux()),
            ),
            crate::torrents::FileRecord {
                bytes: 3_000_000_000,
                ..on_episode("Show.S01E01-E04/Show.s01e02.avi", SHOW_TMDB, (1, 2), None)
            },
        ],
    );
    allow_2160p(&f.app);
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&f.store, 2).await, "hy2", "E02 moves");
    assert_eq!(
        slot_hash(&f.store, 1).await,
        PACK,
        "the 2160p file keeps its slot"
    );
    // E02's search, and then the one for a pack to correct E01's file with, which goes by the
    // season's first episode. E01 is not searched for as a single.
    assert_eq!(
        *f.calls.lock().unwrap(),
        [(Some(1), Some(2)), (Some(1), Some(1))]
    );
    assert_eq!(*f.added.lock().unwrap(), vec!["hy2".to_string()]);
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// A hand-added pack of two files: E01 a 1080p HDTV file, and E02 a 1080p HDTV HEVC file whose
/// tracks could not be checked, which has more points but gives way to a release of as many
/// (rule 21 of the points design). Its slots serve both, and `offers` are the singles to be
/// had. Phase (a2) has run once over it; returns the fixture and the pack's record.
async fn mixed_files_pack_after_phase_two(
    offers: Vec<(u32, RawCandidate)>,
) -> (PackFixture, TorrentRecord) {
    pack_after_phase_two(mixed_files(), offers).await
}

/// The worst file, which phase (a2) samples a pack by, is the one with the fewest points: with
/// 1080p worth more than 2160p, E02's 2160p file is searched before E01's 1080p one and moves
/// to a 1080p single. Sampled by its resolution, the pack would be given up after a search for
/// E01, which finds nothing better.
#[tokio::test]
async fn the_sample_of_a_pack_is_its_file_with_the_fewest_points() {
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![(2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    let mut config = (*f.app.config.get()).clone();
    uhd_allowed(&mut config);
    config.acquisition.prefs.points.p1080.points = 3_000;
    f.app.config.set(config);
    let files = vec![
        on_episode("P/S01E01.mkv", SHOW_TMDB, (1, 1), Some(q1080_web())),
        on_episode("P/S01E02.mkv", SHOW_TMDB, (1, 2), Some(q2160_remux())),
    ];
    let pack = show_torrent(Origin::Fetched, files);
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    for visit in 1..=2 {
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        let first = f.calls.lock().unwrap().first().copied();
        assert_eq!(first, Some((Some(1), Some(2))), "the 2160p file");
        assert_eq!(*f.added.lock().unwrap(), ["hy2"], "visit {visit}");
        assert_eq!(slot_hash(&f.store, 2).await, "hy2", "visit {visit}");
        assert_eq!(slot_hash(&f.store, 1).await, PACK, "visit {visit}");
    }
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// The two files of [`mixed_files_pack_after_phase_two`]'s pack, E01's and E02's.
fn mixed_files() -> Vec<(&'static str, QualitySummary)> {
    let hdtv = QualitySummary {
        source_tier: 1_000,
        ..q1080_web()
    };
    vec![
        ("P/S.S01E01.1080p.HDTV.mkv", hdtv.clone()),
        ("P/S.S01E02.1080p.HDTV.x265.mkv", unverified(hevc(hdtv))),
    ]
}

/// A hand-added pack of `files` (path, quality), one per episode from E01 on, each placed on
/// its episode at its quality, its slots serving every one of them; `offers` are the singles
/// to be had. Phase (a2) has run once over it; returns the fixture and the pack's record.
async fn pack_after_phase_two(
    files: Vec<(&str, QualitySummary)>,
    offers: Vec<(u32, RawCandidate)>,
) -> (PackFixture, TorrentRecord) {
    let episodes: Vec<u32> = (1u32..).take(files.len()).collect();
    let f = pack_fixture(
        &[],
        &episodes,
        &episodes,
        q_sd_web_unverified(),
        offers,
        false,
    )
    .await;
    let pack = show_torrent(
        Origin::AddedDirectly,
        (1u32..)
            .zip(files)
            .map(|(e, (path, q))| on_episode(path, SHOW_TMDB, (1, e), Some(q)))
            .collect(),
    );
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    (f, pack)
}

/// The sample's search stands for the rest of the pack by its results, not by its order alone.
/// E01's 1080p HDTV file is the sample, and the 1080p HDTV HEVC singles to be had earn less than
/// the step over it. Those same results would improve E02's unchecked file, so E02 is searched
/// as well and moves to its single, and E01 stays on the pack.
#[tokio::test]
async fn a_file_the_samples_results_would_improve_is_searched_though_the_sample_cannot_be() {
    let (f, pack) = mixed_files_pack_after_phase_two(vec![
        (1, single_candidate(1, "hw1", "1080p", "1080p.HDTV")),
        (2, single_candidate(2, "hw2", "1080p", "1080p.HDTV")),
    ])
    .await;
    assert_eq!(
        *f.calls.lock().unwrap(),
        vec![(Some(1), Some(1)), (Some(1), Some(2))],
        "the sample, then the file its results would improve"
    );
    assert_eq!(*f.added.lock().unwrap(), vec!["hw2".to_string()]);
    assert_eq!(slot_hash(&f.store, 2).await, "hw2", "E02 moves");
    assert_eq!(slot_hash(&f.store, 1).await, PACK, "E01 stays on the pack");
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// The bound holds for a pack of mixed files too: when the sample's results improve none of
/// the pack's files, the pack costs that one search. Here only 720p WEB singles are to be had,
/// and both files are 1080p.
#[tokio::test]
async fn a_pack_of_mixed_files_that_the_samples_results_improve_nowhere_costs_one_search() {
    let (f, pack) = mixed_files_pack_after_phase_two(vec![
        (1, single_candidate(1, "hl1", "720p", "720p.WEB-DL")),
        (2, single_candidate(2, "hl2", "720p", "720p.WEB-DL")),
    ])
    .await;
    assert_eq!(
        *f.calls.lock().unwrap(),
        vec![(Some(1), Some(1))],
        "one search, of the sample"
    );
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    for e in 1..=2u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
    }
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// When the sample's results would improve some of the pack's other files, only those episodes
/// are searched. A third file, E03 at 1080p BluRay, has more points than every 1080p HDTV
/// single, so it is not searched, though a single of E03 is to be had: the sample (E01), then
/// E02.
#[tokio::test]
async fn only_the_files_the_samples_results_would_improve_are_searched() {
    let mut files = mixed_files();
    files.push(("P/S.S01E03.1080p.BluRay.mkv", q1080_bluray()));
    let (f, pack) = pack_after_phase_two(
        files,
        vec![
            (1, single_candidate(1, "hw1", "1080p", "1080p.HDTV")),
            (2, single_candidate(2, "hw2", "1080p", "1080p.HDTV")),
            (3, single_candidate(3, "hw3", "1080p", "1080p.HDTV")),
        ],
    )
    .await;
    assert_eq!(
        *f.calls.lock().unwrap(),
        vec![(Some(1), Some(1)), (Some(1), Some(2))],
        "the sample and E02; E03 is not searched"
    );
    assert_eq!(*f.added.lock().unwrap(), vec!["hw2".to_string()]);
    assert_eq!(slot_hash(&f.store, 2).await, "hw2", "E02 moves");
    for e in [1, 3] {
        assert_eq!(
            slot_hash(&f.store, e).await,
            PACK,
            "E{e:02} stays on the pack"
        );
    }
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// Rule 20 in the split of a pack: the singles of [`mixed_files_pack_after_phase_two`]'s offer,
/// whose files were each corrected away from E02, are not taken for E02. The sample's result
/// is judged against E02's file as a release for E02, so it promises nothing there and E02 is
/// not searched; nothing is staged and both episodes stay on the pack.
#[tokio::test]
async fn a_pack_split_does_not_take_a_release_for_an_episode_it_was_corrected_away_from() {
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![
            (1, single_candidate(1, "hw1", "1080p", "1080p.HDTV")),
            (2, single_candidate(2, "hw2", "1080p", "1080p.HDTV")),
        ],
        false,
    )
    .await;
    for (hash, path) in [
        ("hw1", "S.S01E01.1080p.HDTV.mkv"),
        ("hw2", "S.S01E02.1080p.HDTV.mkv"),
    ] {
        let away_from_e02 = crate::corrections::fixtures::correction(
            path,
            1_000_000_000,
            crate::torrents::Placement::Episodes {
                tmdb_id: SHOW_TMDB,
                episodes: vec![(1, 2)],
            },
            crate::torrents::Placement::Nothing { beside: None },
        );
        f.store
            .put_corrections(hash.into(), vec![away_from_e02])
            .await
            .unwrap();
    }
    let pack = show_torrent(
        Origin::AddedDirectly,
        (1u32..)
            .zip(mixed_files())
            .map(|(e, (path, q))| on_episode(path, SHOW_TMDB, (1, e), Some(q)))
            .collect(),
    );
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        *f.calls.lock().unwrap(),
        vec![(Some(1), Some(1))],
        "one search, of the sample"
    );
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    for e in 1..=2u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
    }
    assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
}

/// The 2160p pack of [`show_harness_pack_2160_with_1080_candidate`] as a record whose files
/// are read: its two episode files, and with `unplaced` a `Season 02/E01 - Title` file beside
/// the show.
fn over_ceiling_pack(origin: Origin, unplaced: bool) -> crate::torrents::TorrentRecord {
    let mut files = vec![
        on_episode(
            "P/S.S01E01.2160p.mkv",
            SHOW_TMDB,
            (1, 1),
            Some(q2160_remux()),
        ),
        on_episode(
            "P/S.S01E02.2160p.mkv",
            SHOW_TMDB,
            (1, 2),
            Some(q2160_remux()),
        ),
    ];
    if unplaced {
        files.push(beside_the_show("P/Season 02/E01 - Title.2160p.mkv"));
    }
    show_torrent(origin, files)
}

/// Rules 31 and 40: a pack at 2160p, on "Never", that an admin picked is replaced and pruned,
/// which may not happen to a pack added directly that holds a file DMM could not place. Such a
/// pack isn't replaced at all (nothing staged, so no pack is added on every visit while the old
/// one is kept); one whose files are all placed on episodes is.
#[tokio::test]
async fn over_ceiling_pack_holding_a_file_with_no_episode_code_is_not_corrected() {
    for unplaced in [true, false] {
        let h = show_harness_pack_2160_with_1080_candidate().await;
        pick_what_is_served(&h.app.store).await;
        let pack = over_ceiling_pack(Origin::AddedDirectly, unplaced);
        put_read_torrent(&h.app.store, "tpack2160", &h.pack_hash, &pack).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        let on_pack = h
            .app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap()
            .hash
            == h.pack_hash;
        assert_eq!(
            on_pack, unplaced,
            "unplaced={unplaced}: E01 still on the old pack?"
        );
        assert_eq!(
            h.app.store.get_torrent(h.pack_hash.clone()).await,
            unplaced.then_some(pack)
        );
        assert_eq!(
            h.added.lock().unwrap().is_empty(),
            unplaced,
            "unplaced={unplaced}: nothing is staged for a pack that isn't corrected"
        );
    }
}

/// Rule 31 protects only a torrent added directly: a pack DMM fetched for a pick at 2160p, on
/// "Never", is replaced and pruned, though it holds a file DMM could not place.
#[tokio::test]
async fn an_over_ceiling_fetched_pack_holding_a_file_dmm_could_not_place_is_corrected() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let pack = over_ceiling_pack(Origin::Fetched, true);
    put_read_torrent(&h.app.store, "tpack2160", &h.pack_hash, &pack).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    for e in 1..=2u32 {
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash,
            "E{e} on the replacement"
        );
    }
    assert!(h.app.store.get_torrent(h.pack_hash.clone()).await.is_none());
    assert!(h.deleted.lock().unwrap().contains(&"tpack2160".to_string()));
}

/// Rule 12 of the episode numbering design: replacing a pack an admin picked above the highest
/// resolution prunes it, and keeps a copy of the show that lost its episodes.
#[tokio::test]
async fn a_pack_correction_keeps_a_copy_that_lost_its_episodes() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let pack = over_ceiling_pack(Origin::Fetched, false);
    put_read_torrent(&h.app.store, "tpack2160", &h.pack_hash, &pack).await;
    put_read_torrent(&h.app.store, "tlost", "hlost", &lost_its_episodes()).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    for e in 1..=2u32 {
        let slot = crate::store::episode_slot(h.tmdb, 1, e);
        let served = h.app.store.get_selection(slot).await.unwrap().hash;
        assert_eq!(served, h.cand_1080_hash, "E{e} on the replacement");
    }
    assert!(h.app.store.get_torrent(h.pack_hash.clone()).await.is_none());
    assert_eq!(
        h.app.store.get_torrent("hlost".into()).await,
        Some(lost_its_episodes())
    );
}

/// Ruling 27 for phase (a2): the pack prune reads the coverage it rests on under the lock. A
/// stand-in for dedup holds the lock: the better single for E04 is staged and recorded, and
/// the swap waits. The stand-in removes `s1`, the pack's only other copy of E01, and lets go.
/// The swap then moves E04's slot, reads the show's copies and slots afresh, finds that the
/// pack holds E01's only copy, and keeps it.
#[tokio::test]
async fn a_pack_prune_waits_for_dedup_and_keeps_a_pack_whose_other_copy_dedup_removed() {
    let f = e4_pack_fixture().await;
    let dedup = f.app.redundant_removal.clone().lock_owned().await;
    let swap = tokio::spawn({
        let app = f.app.clone();
        let group = f.group_hashes.clone();
        async move {
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &group,
                Duration::from_secs(0),
            )
            .await;
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.store.get_torrent("hy4".into()).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the better single is staged and recorded");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        slot_hash(&f.store, 4).await,
        PACK,
        "the swap waits for the lock"
    );

    f.store
        .mark_removed_and_forget("s1".into(), now_secs())
        .await
        .unwrap();
    drop(dedup);
    swap.await.unwrap();

    assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E04 moves");
    assert!(
        f.store.get_owned(PACK.into()).await.is_some(),
        "the pack now holds E01's only copy"
    );
    assert!(!f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
}

/// A pack added directly whose files are still unread is left alone by every show phase until
/// the scan has read them, though its torrent is listed and its cached file list shows several
/// episodes: nothing replaces an episode of a file nobody has read (rule 19 of the points
/// design), so phase (a2) moves no slot off it, not of a kind on "Never" either, and
/// consolidation folds none of its episodes into a new pack. Once its files are read, each phase
/// judges it like any other pack, and prunes or replaces it.
#[tokio::test]
async fn an_unread_pack_added_directly_is_left_alone_until_its_files_are_read() {
    // A record added directly that holds `episodes` of the show at `quality`, its files unread.
    let unread = |episodes: Vec<(u32, u32)>, quality: QualitySummary| {
        crate::torrents::TorrentRecord::single_title(&TitleCopy {
            origin: Origin::AddedDirectly,
            provides: episodes.clone(),
            ..ep_record(episodes[0].0, episodes[0].1, quality)
        })
    };
    // A cached file list of `count` episode videos, each longer than a feature: the files of
    // `pack` once they are read.
    let episode_videos = |pack: &TorrentRecord, count: u32| -> Vec<TorrentFile> {
        let read = pack.read_files();
        (1..=count)
            .map(|e| TorrentFile {
                id: e - 1,
                path: read.get(e as usize - 1).map_or_else(
                    || format!("Pack/S.S01E{e:02}.1080p.mkv"),
                    |file| file.path.clone(),
                ),
                bytes: 1_500_000_000,
                selected: 1,
            })
            .collect()
    };

    for read in [false, true] {
        // Phase (a2).
        let f = e4_pack_fixture().await;
        let pack = if read {
            show_torrent(Origin::AddedDirectly, sd_pack_files(false))
        } else {
            unread((1..=4).map(|e| (1, e)).collect(), q_sd_web_unverified())
        };
        f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
        cache_files(&f.store, PACK, episode_videos(&pack, 4)).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            slot_hash(&f.store, 4).await,
            if read { "hy4" } else { PACK },
            "read={read}: E04 moves once its file was read"
        );
        assert_eq!(f.added.lock().unwrap().is_empty(), !read);
        assert_eq!(
            f.store.get_torrent(PACK.into()).await,
            (!read).then_some(pack),
            "read={read}: phase (a2) keeps the pack only while its files are unread"
        );

        // Consolidation.
        let opack = if read {
            show_torrent(Origin::AddedDirectly, older_pack_files(false))
        } else {
            unread(vec![(1, 1), (1, 2)], q1080_web())
        };
        let c = consolidate_over_an_older_pack(&opack).await;
        if read {
            assert_consolidated(&c, "read").await;
        } else {
            assert_eq!(slot_hash(&c.store, 1).await, "opack");
            assert_eq!(slot_hash(&c.store, 3).await, "e3");
            assert!(c.store.get_owned("hpack".into()).await.is_none());
        }
        assert_eq!(
            c.store.get_torrent("opack".into()).await,
            (!read).then_some(opack),
            "read={read}: consolidation keeps the older pack only while its files are unread"
        );

        // The replacement of a picked pack.
        let h = show_harness_pack_2160_with_1080_candidate().await;
        pick_what_is_served(&h.app.store).await;
        let over = if read {
            over_ceiling_pack(Origin::AddedDirectly, false)
        } else {
            unread(vec![(1, 1), (1, 2)], q2160_remux())
        };
        h.app
            .store
            .put_placed(h.pack_hash.clone(), over.clone())
            .await
            .unwrap();
        cache_files(&h.app.store, &h.pack_hash, episode_videos(&over, 2)).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            h.added.lock().unwrap().is_empty(),
            !read,
            "read={read}: is a replacement staged?"
        );
        assert_eq!(
            h.app.store.get_torrent(h.pack_hash.clone()).await,
            (!read).then_some(over),
            "read={read}: pack correction leaves the pack as it is only while its files are unread"
        );
    }
}

#[tokio::test]
async fn pack_served_episode_upgrade_keeps_pack_serving_other_episodes() {
    // The pack serves E3 AND E4; only E3 (the first served episode, so the sample) has a better
    // single. E3 is repointed, E4 is still evaluated (a later episode with nothing better is
    // skipped, not a reason to stop), and the pack is KEPT because it still serves E4.
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web())],
        &[1, 2, 3, 4],
        &[3, 4],
        q_sd_web_unverified(),
        vec![(3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred);
    assert_eq!(slot_hash(&f.store, 3).await, "hy3", "E3 repointed");
    assert_eq!(slot_hash(&f.store, 4).await, PACK, "E4 still on the pack");
    assert!(
        f.store.get_owned(PACK.into()).await.is_some(),
        "pack still serving E4 must be kept"
    );
    assert!(
        !f.deleted.lock().unwrap().contains(&format!("t{PACK}")),
        "pack torrent not deleted"
    );
    assert!(
        f.calls.lock().unwrap().contains(&(Some(1), Some(4))),
        "E4 still scraped after the sample found an upgrade"
    );
}

/// Someone is watching E4 from the pack. Moving E3 off the pack would neither prune it nor touch
/// E4's slot, but the swap still changes what the pack's torrent shows, so it waits.
#[tokio::test]
async fn pack_served_episode_waits_while_the_pack_is_being_read() {
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web())],
        &[1, 2, 3, 4],
        &[3, 4],
        q_sd_web_unverified(),
        vec![(3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    f.app.read_activity.touch(PACK).await;
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(60),
    )
    .await
    .deferred;
    assert!(deferred, "the show is retried next pass");
    assert_eq!(slot_hash(&f.store, 3).await, PACK, "E3 stays on the pack");
    assert!(
        f.store.get_owned("hy3".into()).await.is_none(),
        "nothing staged"
    );
}

#[tokio::test]
async fn pack_sample_first_skips_remaining_episodes_when_nothing_better() {
    // A 1080p WEB pack serving E1–E3. The sample (E1) has only a non-improving 720p release, so
    // the rest of the pack is skipped this visit — even though E2 has a better release, it is
    // never scraped: exactly one scrape for the pack.
    let f = pack_fixture(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        q1080_web(),
        vec![
            (1, single_candidate(1, "hlow1", "720p", "720p.WEB-DL")),
            (
                2,
                single_candidate(2, "hbig2", "1080p", "1080p.BluRay.REMUX"),
            ),
        ],
        false,
    )
    .await;
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred);
    assert_eq!(
        f.calls.lock().unwrap().clone(),
        vec![(Some(1), Some(1))],
        "only the sample episode is scraped"
    );
    for e in 1..=3u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK);
    }
    assert!(
        f.deleted.lock().unwrap().is_empty(),
        "nothing staged/deleted"
    );
}

#[tokio::test]
async fn a_picked_pack_on_never_gives_up_an_episode_to_a_single() {
    // A 2160p pack an admin picked for E2 and E3, with 2160p on "Never" (rules 12 and 22 of the
    // points design): each episode is searched for, E2 goes to the single on offer, and the pack
    // stays for E3, for which there is none.
    let f = pack_fixture(
        &[],
        &[2, 3],
        &[2, 3],
        q2160_remux(),
        vec![(2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    pick_what_is_served(&f.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        f.calls.lock().unwrap().clone(),
        vec![(Some(1), Some(2)), (Some(1), Some(3))],
    );
    assert_eq!(slot_hash(&f.store, 2).await, "hy2");
    assert_eq!(slot_hash(&f.store, 3).await, PACK);
    assert!(f.store.get_owned(PACK.into()).await.is_some());
}

#[tokio::test]
async fn pack_served_episode_swap_defer_keeps_pack() {
    // The SD-pack shape, but the post-stage prune listing fails: apply_upgrade rolls the staged
    // single back and defers BEFORE any prune — the pack (and its E4 slot) must be intact and
    // the deferral propagated (cursor left unstamped).
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
        true,
    )
    .await;
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(deferred, "a post-stage defer must propagate");
    assert_eq!(slot_hash(&f.store, 4).await, PACK, "E4 still on the pack");
    assert!(f.store.get_owned(PACK.into()).await.is_some(), "pack kept");
    assert!(
        f.store.get_owned("hy4".into()).await.is_none(),
        "staged single rolled back"
    );
    let d = f.deleted.lock().unwrap().clone();
    assert!(d.contains(&"hy4".to_string()), "staged torrent dropped");
    assert!(!d.contains(&format!("t{PACK}")), "pack not deleted");
}

#[tokio::test]
async fn pack_kept_when_an_episode_is_held_only_by_a_pending_copy() {
    // The SD-pack shape, but E3's only other copy is still `Pending` (it may yet be reaped as
    // dead). E4 is upgraded, but the pack — the only settled holder of E3 — must be kept.
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    let mut s3 = f.store.get_owned("s3".into()).await.unwrap();
    s3.status = OwnedStatus::Pending;
    f.store.put_read("s3".into(), s3).await.unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
    assert!(
        f.store.get_owned(PACK.into()).await.is_some(),
        "pack kept: E3 is otherwise held only by a Pending copy"
    );
    assert!(!f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
}

#[tokio::test]
async fn pack_prune_counts_singles_upgraded_earlier_in_the_tick() {
    // E1's 720p singleton is upgraded (and pruned) by phase (a) this same tick, so E1 is now held
    // only by the NEW single — which the provider listing fetched by the E4 swap doesn't show
    // (the mock listing is static, like TorBox's lagging one right after an add). A single staged
    // earlier this tick still counts as a present holder, so the pack serving E4 is recognised as
    // fully covered once E4 moves, and pruned. (The store RE-READ itself is pinned by
    // `pack_prune_rereads_coverage_after_an_overlapping_pack_is_pruned`.)
    let f = pack_fixture(
        &[(1, q720_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![
            (1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL")),
            (4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL")),
        ],
        false,
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        slot_hash(&f.store, 1).await,
        "hy1",
        "E1 upgraded by phase (a)"
    );
    assert!(
        f.store.get_owned("s1".into()).await.is_none(),
        "old E1 pruned"
    );
    assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
    assert!(
        f.store.get_owned(PACK.into()).await.is_none(),
        "pack pruned: every episode it provides is held elsewhere"
    );
}

#[tokio::test]
async fn pack_kept_when_a_covering_copy_has_lapsed_off_the_provider() {
    // The SD-pack shape, but E2's singleton has lapsed off the provider: its owned record is still
    // `Verified` and E2's slot still names it, yet its torrent is gone from the listing — so the
    // VFS falls back to the pack for E2. E4 is still upgraded, but the pack (the only PRESENT
    // holder of E2) must be kept, not pruned on the strength of an absent record.
    let f = pack_fixture_with(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
        PackOpts {
            absent: vec!["s2".into()],
            ..Default::default()
        },
    )
    .await;
    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;
    assert!(!deferred);
    assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
    assert!(
        f.store.get_owned(PACK.into()).await.is_some(),
        "pack kept: it is the only present holder of E2"
    );
    let d = f.deleted.lock().unwrap().clone();
    assert!(!d.contains(&format!("t{PACK}")), "pack not deleted: {d:?}");
}

#[tokio::test]
async fn pack_pruned_once_its_last_two_served_episodes_move_in_one_tick() {
    // The pack serves E3 AND E4 and both have a better single. E3 moves first (the pack still
    // serves E4 → kept); then E4 moves and the pack is pruned — E3 is now held by the single
    // staged moments earlier this tick, which counts as present even though the listing fetched
    // by the E4 swap doesn't show that just-added torrent (static mock listing).
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web())],
        &[1, 2, 3, 4],
        &[3, 4],
        q_sd_web_unverified(),
        vec![
            (3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL")),
            (4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL")),
        ],
        false,
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&f.store, 3).await, "hy3", "E3 repointed");
    assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
    assert!(
        f.store.get_owned(PACK.into()).await.is_none(),
        "pack pruned once it serves nothing and every episode is held elsewhere"
    );
    assert!(f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
}

#[tokio::test]
async fn pack_prune_rereads_coverage_after_an_overlapping_pack_is_pruned() {
    // Two overlapping SD packs both provide E1–E4: P1 serves E1, P2 serves E2 (E3/E4 have no
    // managed selection). Better singles exist for E1 and E2. P1 goes first: once E1 moves, P1
    // serves nothing and P2 still holds E2–E4 → P1 is pruned. Then E2 moves off P2, and P2 must
    // be KEPT — it is now the only holder of E3/E4. A tick-start snapshot would still count the
    // already-pruned P1 as coverage and delete P2 too, losing E3/E4.
    let store = mem_store().await;
    for (h, e) in [("p1", 1u32), ("p2", 2)] {
        let files = PACK_E1_E4
            .map(|(season, episode)| {
                on_episode(
                    &format!("{h}/S.s01e{episode:02}.avi"),
                    SHOW_TMDB,
                    (season, episode),
                    Some(q_sd_web_unverified()),
                )
            })
            .to_vec();
        store
            .put_placed(h.into(), show_torrent(Origin::Fetched, files))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, e),
                SelectionEntry {
                    hash: h.into(),
                    file_path: format!("{h}/S.s01e{e:02}.avi"),
                },
            )
            .await
            .unwrap();
    }
    let h1 = single_candidate(1, "h1", "1080p", "1080p.WEB-DL");
    let h2 = single_candidate(2, "h2", "1080p", "1080p.WEB-DL");
    let by_id: std::collections::HashMap<String, TorrentInfo> = [&h1, &h2]
        .iter()
        .map(|c| (c.info_hash.clone(), single_file_info(c)))
        .collect();
    let scraper = Arc::new(EpisodeScraper {
        by_episode: [(1, vec![h1]), (2, vec![h2])].into_iter().collect(),
        calls: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: ["p1", "p2"]
            .iter()
            .map(|h| Torrent {
                id: format!("t{h}"),
                hash: h.to_string(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .collect(),
        torrent_info_by_id: by_id,
        resolved_url: Some("https://cdn/staged".into()),
        deleted: deleted.clone(),
        ..Default::default()
    });
    let app = app_with(scraper, provider, store.clone());
    let group = vec!["p1".to_string(), "p2".to_string()];
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&app),
        SHOW_TMDB,
        &group,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(slot_hash(&store, 1).await, "h1", "E1 repointed");
    assert_eq!(slot_hash(&store, 2).await, "h2", "E2 repointed");
    let d = deleted.lock().unwrap().clone();
    assert!(store.get_owned("p1".into()).await.is_none(), "P1 pruned");
    assert!(d.contains(&"tp1".to_string()), "P1 deleted: {d:?}");
    assert!(
        store.get_owned("p2".into()).await.is_some(),
        "P2 kept: the only remaining holder of E3/E4"
    );
    assert!(!d.contains(&"tp2".to_string()), "P2 not deleted: {d:?}");
}

/// [`PACK`] is one added directly that holds a file DMM could not place, so no swap deletes it
/// and no pack replaces it whole (rule 24 of the points design): its episodes go one by one.
async fn keep_the_pack_from_going(store: &Store) {
    let mut rec = store.get_torrent(PACK.into()).await.unwrap();
    rec.origin = Origin::AddedDirectly;
    if let Files::Read(files) = &mut rec.files {
        files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
    }
    store.put_torrent(PACK.into(), rec).await.unwrap();
}

/// Rule 24 of the points design: a pack whose name does not say so is asked for whole first.
/// Here it lacks an episode of the pack held, so it is dropped, and it is staged neither again
/// for the sample as a single, nor on a later visit.
#[tokio::test]
async fn a_pack_that_does_not_say_so_is_staged_once_for_the_pack_and_its_episodes() {
    let files: Vec<String> = (1..=2u32)
        .map(|e| format!("S.S01.1080p.BluRay/S.S01E{e:02}.1080p.BluRay.x265.mkv"))
        .collect();
    let f = pack_fixture_with(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        q_sd_web_unverified(),
        (1..=3u32)
            .map(|e| (e, listed_season_pack(e, &files).0))
            .collect(),
        PackOpts {
            infos: vec![listed_season_pack(1, &files).1],
            ..Default::default()
        },
    )
    .await;
    for visit in 1..=2 {
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::ZERO,
        )
        .await;
        assert_eq!(*f.added.lock().unwrap(), ["hseason"], "visit {visit}");
    }
    for e in 1..=3u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e}");
    }
}

#[tokio::test]
async fn multi_episode_candidate_is_staged_at_most_once_per_tick() {
    // An SD pack serves E1–E3; Torrentio lists the same BluRay season pack under every episode
    // query (an improving candidate each time). Staging it for E1 resolves to a multi-episode
    // pack, which the per-episode path can never adopt — so it must not be re-staged (add +
    // cached poll + delete) for E2 and E3 this tick. Its name doesn't say it is a pack (no
    // season token: `is_pack_stream`), so only staging finds out.
    let season_pack = |e: u32| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.Complete.1080p.BluRay.x265\nRD+".into(),
        info_hash: "hseason".into(),
        file_idx: Some(e as usize - 1),
        file_name: Some(format!("S.S01E{e:02}.1080p.BluRay.x265.mkv")),
    };
    let pack_info = TorrentInfo {
        id: "hseason".into(),
        hash: "hseason".into(),
        status: "downloaded".into(),
        files: (1..=3u32)
            .map(|e| TorrentFile {
                id: e - 1,
                path: format!("S.S01.1080p.BluRay/S.S01E{e:02}.1080p.BluRay.x265.mkv"),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect(),
        links: (1..=3u32).map(|e| format!("https://cdn/s{e}")).collect(),
        ..Default::default()
    };
    let f = pack_fixture_with(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        q_sd_web_unverified(),
        (1..=3u32).map(|e| (e, season_pack(e))).collect(),
        PackOpts {
            infos: vec![pack_info],
            ..Default::default()
        },
    )
    .await;
    keep_the_pack_from_going(&f.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    let d = f.deleted.lock().unwrap().clone();
    assert_eq!(
        d.iter().filter(|h| *h == "hseason").count(),
        1,
        "the season pack is staged (and dropped) once, not once per served episode: {d:?}"
    );
    // The sample's only improving candidates were packs the per-episode path can never adopt,
    // so the rest of the pack is skipped, as for a sample with no improving candidate at all.
    assert_eq!(
        f.calls.lock().unwrap().clone(),
        vec![(Some(1), Some(1))],
        "only the sample episode is scraped"
    );
    for e in 1..=3u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} still on the pack");
    }
    assert!(f.store.get_owned(PACK.into()).await.is_some(), "pack kept");
}

/// The BluRay season pack `hseason` as Torrentio lists it under S01E`e`'s query, and its staged
/// torrent: one selected file per episode in `files`. Its name doesn't say it is a pack (no
/// season token: `is_pack_stream`), so the per-episode phases find out only by staging it.
fn listed_season_pack(e: u32, files: &[String]) -> (RawCandidate, TorrentInfo) {
    let raw = RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "S.2019.Complete.1080p.BluRay.x265\nRD+".into(),
        info_hash: "hseason".into(),
        file_idx: Some(e as usize - 1),
        file_name: Some(format!("S.S01E{e:02}.1080p.BluRay.x265.mkv")),
    };
    let info = TorrentInfo {
        id: "hseason".into(),
        hash: "hseason".into(),
        status: "downloaded".into(),
        files: files
            .iter()
            .zip(0u32..)
            .map(|(path, id)| TorrentFile {
                id,
                path: path.clone(),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect(),
        ..Default::default()
    };
    (raw, info)
}

/// A season pack whose torrent name says so (`S.S01.1080p…`, Torrentio's file line naming the
/// episode inside it) is dropped by the per-episode phases before ranking: phase (a) stages
/// nothing for the singleton, and the pack's sample ranks no candidate, so its other episodes
/// aren't scraped either. Neither phase could adopt it.
#[tokio::test]
async fn a_season_pack_named_as_one_is_never_staged_by_the_per_episode_phases() {
    let pack = |e: u32| RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: format!("S.S01.1080p.BluRay.x265\nS.S01E{e:02}.1080p.BluRay.x265.mkv\nRD+"),
        info_hash: "hseason".into(),
        file_idx: Some(e as usize - 1),
        file_name: Some(format!("S.S01E{e:02}.1080p.BluRay.x265.mkv")),
    };
    let f = pack_fixture_with(
        &[(1, q720_web())],
        &[2, 3],
        &[2, 3],
        q_sd_web_unverified(),
        (1..=3u32).map(|e| (e, pack(e))).collect(),
        PackOpts::default(),
    )
    .await;
    keep_the_pack_from_going(&f.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::ZERO,
    )
    .await;
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    assert_eq!(
        f.calls.lock().unwrap().clone(),
        vec![(Some(1), Some(1)), (Some(1), Some(2))],
        "phase (a)'s scrape and the pack's sample only"
    );
    assert_eq!(slot_hash(&f.store, 1).await, "s1");
    for e in 2..=3u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} still on the pack");
    }
}

/// Phase (a) stages the season pack for a singleton and finds it is no single; a pack serving
/// the season's other episodes, whose sample lists only that same pack, is then skipped
/// without staging it again or scraping its remaining episodes.
#[tokio::test]
async fn a_pack_whose_sample_lists_only_a_known_pack_is_skipped_unstaged() {
    let files: Vec<String> = (1..=3u32)
        .map(|e| format!("S.S01.1080p.BluRay/S.S01E{e:02}.1080p.BluRay.x265.mkv"))
        .collect();
    let f = pack_fixture_with(
        &[(1, q720_web())],
        &[2, 3],
        &[2, 3],
        q_sd_web_unverified(),
        (1..=3u32)
            .map(|e| (e, listed_season_pack(e, &files).0))
            .collect(),
        PackOpts {
            infos: vec![listed_season_pack(1, &files).1],
            ..Default::default()
        },
    )
    .await;
    keep_the_pack_from_going(&f.store).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::ZERO,
    )
    .await;
    assert_eq!(
        f.added.lock().unwrap().clone(),
        vec!["hseason".to_string()],
        "staged once, by phase (a)"
    );
    assert_eq!(
        f.calls.lock().unwrap().clone(),
        vec![(Some(1), Some(1)), (Some(1), Some(2))],
        "phase (a)'s scrape and the pack's sample only"
    );
    assert_eq!(slot_hash(&f.store, 1).await, "s1");
    for e in 2..=3u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} still on the pack");
    }
}

/// A staged torrent none of whose files `parse_se_all` decodes (the episode code sits only in a
/// directory here) can never be a single for any episode: it is staged once per tick, not once
/// per episode whose scrape lists it.
#[tokio::test]
async fn a_candidate_with_no_decodable_episode_is_staged_once_per_tick() {
    let files: Vec<String> = (1..=3u32)
        .map(|e| format!("Season 01/E{e:02}.mkv"))
        .collect();
    let f = pack_fixture_with(
        &[(1, q720_web()), (2, q720_web()), (3, q720_web())],
        &[4, 5],
        &[4, 5],
        q1080_web(),
        (1..=3u32)
            .map(|e| (e, listed_season_pack(e, &files).0))
            .collect(),
        PackOpts {
            infos: vec![listed_season_pack(1, &files).1],
            ..Default::default()
        },
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::ZERO,
    )
    .await;
    assert_eq!(
        f.added.lock().unwrap().clone(),
        vec!["hseason".to_string()],
        "staged once, not once per singleton"
    );
    for e in 1..=3u32 {
        assert_eq!(
            slot_hash(&f.store, e).await,
            format!("s{e}"),
            "E{e} unchanged"
        );
    }
}

#[tokio::test]
async fn pack_correction_never_stages_a_single_adopted_earlier_in_the_tick() {
    // E1 is a 720p singleton with a better 1080p single available; E2–E3 come from a 2160p pack
    // an admin picked above the ceiling. Phase (a) adopts the E1 single. Pack
    // correction then scrapes episode 1 of the season, where that same single is listed: it must
    // be recognised as already owned and never re-staged — on TorBox a re-add of an owned
    // infohash returns the SAME torrent id (as the mock does), so the coverage-miss cleanup would
    // delete the freshly-adopted single out from under its record and selection.
    let f = pack_fixture(
        &[(1, q720_web())],
        &[2, 3],
        &[2, 3],
        q2160_remux(),
        vec![(1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    for e in [2, 3] {
        let slot = crate::store::episode_slot(SHOW_TMDB, 1, e);
        older_pick(&f.store, slot, PACK, &[]).await;
    }
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        slot_hash(&f.store, 1).await,
        "hy1",
        "E1 upgraded by phase (a)"
    );
    assert!(f.store.get_owned("hy1".into()).await.is_some());
    let d = f.deleted.lock().unwrap().clone();
    assert!(
        !d.contains(&"hy1".to_string()),
        "the adopted single is never deleted: {d:?}"
    );
    assert_eq!(slot_hash(&f.store, 2).await, PACK);
    assert!(f.store.get_owned(PACK.into()).await.is_some());
}

#[tokio::test]
async fn pack_served_episode_is_split_into_a_single_of_more_points_with_a_worse_source() {
    // A 720p BluRay pack serving every slot; 1080p WEB-DL singles earn the step more than it by
    // their resolution, whatever their source earns less (rule 23 of the points design). Phase
    // (a2) splits the pack into them, and a second visit gathers nothing back.
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let pack_raw = RawCandidate {
        name: "Torrentio\n720p".into(),
        description: "Show.S01.720p.BluRay.x264-GRP\nRD+".into(),
        info_hash: PACK.into(),
        file_idx: Some(0),
        file_name: Some("Show.S01E01.720p.BluRay.x264-GRP.mkv".into()),
    };
    let pack_q = QualitySummary::of(&release::parse(&pack_raw));
    let single = |e: u32| single_candidate(e, &format!("hw{e}"), "1080p", "1080p.WEB-DL");
    assert_eq!(
        points::improvement(
            &pack_q,
            &QualitySummary::of(&release::parse(&single(1))),
            &prefs
        ),
        points::Improvement::Upgrade,
        "fixture: the 1080p WEB single is an upgrade over the 720p BluRay pack"
    );
    let f = pack_fixture(
        &[],
        &[1, 2, 3],
        &[1, 2, 3],
        pack_q,
        (1..=3u32).map(|e| (e, single(e))).collect(),
        false,
    )
    .await;
    for visit in 1..=2 {
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            f.added.lock().unwrap().clone(),
            ["hw1", "hw2", "hw3"],
            "visit {visit}"
        );
        for e in 1..=3u32 {
            assert_eq!(slot_hash(&f.store, e).await, format!("hw{e}"), "E{e}");
        }
    }
}

/// A cached 1080p WEB-DL x265 single for S01E04 tagged Russian by name AND Torrentio flag — it
/// has more points than [`eng_x264_e4_raw`] (HEVC), and on raw prefs `AUDIO_LANGUAGE=original`
/// has no per-title language to put it last for.
fn rus_x265_e4_raw() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "Show.S01E04.1080p.WEB-DL.x265.Rus\n👤 50 💾 2.1 GB\n🇷🇺\nRD+".into(),
        info_hash: "hrus4".into(),
        file_idx: Some(0),
        file_name: Some("Show.S01E04.1080p.WEB-DL.x265.Rus.mkv".into()),
    }
}
fn eng_x264_e4_raw() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n1080p".into(),
        description: "Show.S01E04.1080p.WEB-DL.x264.ENG\n👤 5 💾 1.1 GB\n🇬🇧\nRD+".into(),
        info_hash: "heng4".into(),
        file_idx: Some(0),
        file_name: Some("Show.S01E04.1080p.WEB-DL.x264.ENG.mkv".into()),
    }
}

#[tokio::test]
async fn pack_served_episode_stages_the_original_language_release_first() {
    // An English-original show whose E4 is served by an SD pack. A Russian-tagged
    // single (name + 🇷🇺) and an English one both improve it; the Russian one has more points
    // (HEVC). Candidates are ORDERED with the title's resolved audio (as acquisition ranks), so
    // the English release is staged first — and, passing the probe, is the one adopted; the
    // Russian release is never staged.
    let prefs = crate::config::AcquisitionConfig::default().prefs;
    let raw = |c: &RawCandidate| {
        prefs
            .points
            .total(&QualitySummary::of(&release::parse(c)).kinds())
    };
    assert!(
        raw(&rus_x265_e4_raw()) > raw(&eng_x264_e4_raw()),
        "fixture: the Russian release has more points than the English one"
    );
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, rus_x265_e4_raw()), (4, eng_x264_e4_raw())],
        false,
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        f.added.lock().unwrap().clone(),
        vec!["heng4".to_string()],
        "the English release is staged first (and the Russian one never)"
    );
    assert_eq!(slot_hash(&f.store, 4).await, "heng4", "E4 moved to English");
    let stored = f.store.get_owned("heng4".into()).await.unwrap();
    assert_eq!(
        stored.quality,
        Some(QualitySummary::of(&release::parse(&eng_x264_e4_raw()))),
        "the stored quality holds the kinds alone"
    );
}

#[tokio::test]
async fn pack_correction_never_stages_a_candidate_already_in_the_account() {
    let h = show_harness_pack_2160_with_1080_candidate_with(true).await;
    pick_what_is_served(&h.app.store).await;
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
        !d.contains(&"tpack1080".to_string()),
        "the existing torrent is never deleted: {d:?}"
    );
    assert!(!d.contains(&"tpack2160".to_string()), "pack kept: {d:?}");
    assert!(app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

/// Rule 2: a picked pack of a resolution on "Never" in a show whose other season was acquired for
/// a watchlist: the replacement of the user's own (mirror) pack, its files read, so ruling
/// 26's carve-out for unread files does not keep it, is recorded as fetched, like the
/// replacement of a watchlist pack.
#[tokio::test]
async fn correcting_a_mirror_pack_records_the_replacement_as_fetched() {
    for mirror_pack in [true, false] {
        let store = mem_store().await;
        let h =
            show_harness_pack_2160_in(store.clone(), false, "S.2019.S01.1080p.BluRay.x265\nRD+")
                .await;
        pick_what_is_served(&h.app.store).await;
        if mirror_pack {
            store
                .put_placed(
                    h.pack_hash.clone(),
                    over_ceiling_pack(Origin::AddedDirectly, false),
                )
                .await
                .unwrap();
        }
        store
            .put_read("s2e1".into(), ep_record(2, 1, q1080_web()))
            .await
            .unwrap();
        let group = [h.pack_hash.clone(), "s2e1".to_string()];
        assert_eq!(visit_ended(&h.app, h.tmdb, &group).await, PackPhase::Done);
        assert!(
            store.get_owned(h.pack_hash.clone()).await.is_none(),
            "old pack pruned"
        );
        let new = store
            .get_owned("hpack1080".into())
            .await
            .expect("the 1080p pack is adopted");
        let engine = engine_hashes(&store, MediaType::Show, SHOW_TMDB).await;
        assert_eq!(new.origin, Origin::Fetched, "mirror pack: {mirror_pack}");
        assert_eq!(
            engine,
            vec!["hpack1080".to_string(), "s2e1".to_string()],
            "mirror pack: {mirror_pack}"
        );
    }
}

/// Rule 2: phase (a2) splitting an episode off the user's own (mirror) pack: the adopted single
/// is recorded as fetched, and the watchlist singles stay fetched.
#[tokio::test]
async fn splitting_an_episode_off_a_mirror_pack_records_the_single_as_fetched() {
    let f = pack_fixture(
        &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
        &[1, 2, 3, 4],
        &[4],
        q_sd_web_unverified(),
        vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    make_mirror(&f.store, PACK).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::ZERO,
    )
    .await;
    let single = f.store.get_owned("hy4".into()).await.expect("adopted");
    assert_eq!(single.origin, Origin::Fetched);
    let engine = engine_hashes(&f.store, MediaType::Show, SHOW_TMDB).await;
    assert!(engine.contains(&"hy4".to_string()), "{:?}", engine);
    for e in 1..=3u32 {
        assert!(engine.contains(&format!("s{e}")), "{:?}", engine);
    }
}

/// A pack an admin picked leaves the account while its replacement stages: the replacement is
/// rolled back and the pass moves on (no deferral).
#[tokio::test]
async fn pack_correction_moves_on_when_the_pack_left_the_account_during_staging() {
    let mut h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    h.app.provider = DeletedDuringPass::wrap(h.app.provider.clone(), &["pack2160"]);

    let deferred = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await
    .deferred;

    assert!(!deferred, "a copy that left the account is not a deferral");
    let store = &h.app.store;
    assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
    assert_eq!(*h.deleted.lock().unwrap(), vec!["tpack1080".to_string()]);
    assert!(store.get_owned(h.cand_1080_hash.clone()).await.is_none());
    assert!(store.get_owned(h.pack_hash.clone()).await.is_some());
    for e in [1, 2] {
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .unwrap()
                .hash,
            h.pack_hash,
            "E{e} slot untouched"
        );
    }
}

#[tokio::test]
async fn pack_correction_never_stages_a_pack_owned_under_another_title() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    let other = own_under_another_title(&h.app.store, &h.cand_1080_hash).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(h.added.lock().unwrap().is_empty(), "never staged");
    let rec = h.app.store.get_owned(h.cand_1080_hash.clone()).await;
    assert_eq!(rec.map(|r| r.request.tmdb_id), Some(other.request.tmdb_id));
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

#[tokio::test]
async fn pack_correction_never_stages_a_pack_whose_record_is_only_shown() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    let shown = only_shown_under_another_title(&h.app.store, &h.cand_1080_hash).await;
    // The loop over the candidates itself skips this one: no provider listing is read for an
    // add, as `add_staging_candidate` would read one before its own check.
    let listings = Arc::new(AtomicUsize::new(0));
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&[h.pack_hash.as_str()]),
        add_magnet: Some(AddMagnetResponse {
            id: "tpack1080".into(),
            uri: String::new(),
        }),
        get_torrents_calls: listings.clone(),
        added: added.clone(),
        ..Default::default()
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
                info_hash: h.cand_1080_hash.clone(),
                file_idx: None,
                file_name: None,
            }],
            ..Default::default()
        }),
        provider,
        h.app.store.clone(),
    );
    pick_what_is_served(&app.store).await;
    let group = std::slice::from_ref(&h.pack_hash);
    let ended = visit_ended(&app, SHOW_TMDB, group).await;
    assert_eq!(ended, PackPhase::Done);
    assert_eq!(listings.load(Ordering::SeqCst), 0, "skipped before staging");
    assert!(added.lock().unwrap().is_empty(), "never staged");
    assert_eq!(
        app.store.get_torrent(h.cand_1080_hash.clone()).await,
        Some(shown)
    );
    assert!(app.store.get_torrent(h.pack_hash.clone()).await.is_some());
}

/// Rule 20 in the correction of a pack above the ceiling: no replacement pack is staged for a
/// season one of whose episodes it was corrected away from.
#[tokio::test]
async fn pack_correction_never_stages_a_pack_corrected_away_from_an_episode_of_the_season() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    correct_away_from_s01e02(&h.app.store, &h.cand_1080_hash).await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(h.added.lock().unwrap().is_empty(), "never staged");
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

// ── turned-away releases ──────────────────────────────────────────────────────────────────

/// Decision 12 in the correction of a pack above the ceiling: no replacement pack is staged
/// for a season it is turned away for an episode of.
#[tokio::test]
async fn pack_correction_never_stages_a_pack_turned_away_for_an_episode_of_the_season() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    turn_away(
        &h.app.store,
        &h.cand_1080_hash,
        crate::turned_away::fixtures::episode(h.tmdb, 1, 2),
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(h.added.lock().unwrap().is_empty(), "never staged");
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

/// Decision 7 in the correction of a pack above the ceiling: when the corrections table
/// cannot be read, nothing is staged and the pack is put off to a later tick.
#[tokio::test]
async fn pack_correction_defers_when_the_corrections_cannot_be_read() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    pick_what_is_served(&h.app.store).await;
    h.app.store.make_corrections_table_unreadable();
    let ended = visit_ended(&h.app, h.tmdb, &h.group_hashes).await;
    assert_eq!(ended, PackPhase::Deferred);
    assert!(h.added.lock().unwrap().is_empty(), "never staged");
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
}

/// Rule 20 in phase (1): a single corrected away from the episode its singleton holds is not
/// staged for it, though the episode is searched and the single would improve on it.
#[tokio::test]
async fn an_episode_s_upgrade_does_not_take_a_single_corrected_away_from_it() {
    let f = pack_fixture(
        &[(1, q_sd_web_unverified())],
        &[2, 3],
        &[2, 3],
        q1080_web(),
        vec![(1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    f.store
        .put_corrections(
            "hw1".into(),
            vec![crate::corrections::fixtures::correction(
                "S.S01E01.1080p.WEB-DL.mkv",
                1_000_000_000,
                crate::torrents::Placement::Episodes {
                    tmdb_id: SHOW_TMDB,
                    episodes: vec![(1, 1)],
                },
                crate::torrents::Placement::Nothing { beside: None },
            )],
        )
        .await
        .unwrap();
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(
        f.calls.lock().unwrap().contains(&(Some(1), Some(1))),
        "E01 was searched"
    );
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    assert_eq!(slot_hash(&f.store, 1).await, "s1");
}

/// Decision 7 in phase (1): when the corrections table cannot be read, nothing is staged and
/// the show visit is put off to a later tick.
#[tokio::test]
async fn an_episode_s_upgrade_defers_when_the_corrections_cannot_be_read() {
    let f = pack_fixture(
        &[(1, q_sd_web_unverified())],
        &[2, 3],
        &[2, 3],
        q1080_web(),
        vec![(1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    f.store.make_corrections_table_unreadable();
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(pass.deferred, "the visit defers");
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    assert_eq!(slot_hash(&f.store, 1).await, "s1");
}

/// Decision 7 in phase (2): when the corrections table cannot be read, no single is staged
/// from a pack and the show visit is put off to a later tick.
#[tokio::test]
async fn a_pack_split_defers_when_the_corrections_cannot_be_read() {
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![
            (1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL")),
            (2, single_candidate(2, "hw2", "1080p", "1080p.WEB-DL")),
        ],
        false,
    )
    .await;
    let pack = show_torrent(
        Origin::AddedDirectly,
        (1u32..)
            .zip(mixed_files())
            .map(|(e, (path, q))| on_episode(path, SHOW_TMDB, (1, e), Some(q)))
            .collect(),
    );
    f.store.put_placed(PACK.into(), pack.clone()).await.unwrap();
    f.store.make_corrections_table_unreadable();
    let pass = upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert!(pass.deferred, "the visit defers");
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    for e in 1..=2u32 {
        assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
    }
}

/// Rule 17 in the correction of a pack above the ceiling: a replacement pack the admin passed
/// over for an episode the picked pack serves is not staged. Without it passed over, it is.
#[tokio::test]
async fn pack_correction_does_not_take_a_pack_passed_over_for_a_picked_episode() {
    for passed in [false, true] {
        let h = show_harness_pack_2160_with_1080_candidate().await;
        pick_what_is_served(&h.app.store).await;
        let passed_over = if passed {
            vec![h.cand_1080_hash.as_str()]
        } else {
            vec![]
        };
        older_pick(
            &h.app.store,
            crate::store::episode_slot(h.tmdb, 1, 2),
            &h.pack_hash,
            &passed_over,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        let added = h.added.lock().unwrap().clone();
        if passed {
            assert!(added.is_empty(), "never staged: {added:?}");
            assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
        } else {
            assert_eq!(added, std::slice::from_ref(&h.cand_1080_hash));
        }
    }
}

/// Rule 17 per episode: a single the admin passed over for a picked episode's slot is not
/// staged for it, though the episode is searched. Without it passed over, it is staged.
#[tokio::test]
async fn an_episode_s_upgrade_never_takes_a_release_passed_over_for_its_slot() {
    for passed in [false, true] {
        let f = pack_fixture(
            &[(1, q_sd_web_unverified())],
            &[2, 3],
            &[2, 3],
            q1080_web(),
            vec![(1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        let passed_over: &[&str] = if passed { &["hw1"] } else { &[] };
        pick(
            &f.store,
            crate::store::episode_slot(SHOW_TMDB, 1, 1),
            "s1",
            passed_over,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            f.calls.lock().unwrap().contains(&(Some(1), Some(1))),
            "E01 was searched"
        );
        let added = f.added.lock().unwrap().clone();
        if passed {
            assert!(added.is_empty(), "nothing is staged: {added:?}");
            assert_eq!(slot_hash(&f.store, 1).await, "s1");
        } else {
            assert_eq!(added, ["hw1"]);
        }
    }
}

/// Rule 24 in phase (2): a pack turned away for an episode sets no bar for it, and with no
/// other copy serving the episode, it is left to the episode monitor. The pack's other
/// episode is upgraded as before.
#[tokio::test]
async fn a_pack_turned_away_for_an_episode_sets_no_bar_for_it() {
    let f = pack_fixture(
        &[],
        &[1, 2],
        &[1, 2],
        q_sd_web_unverified(),
        vec![
            (1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL")),
            (2, single_candidate(2, "hw2", "1080p", "1080p.WEB-DL")),
        ],
        false,
    )
    .await;
    turn_away(
        &f.store,
        PACK,
        crate::turned_away::fixtures::episode(SHOW_TMDB, 1, 1),
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(*f.added.lock().unwrap(), ["hw2"]);
    assert_eq!(slot_hash(&f.store, 1).await, PACK);
    assert_eq!(slot_hash(&f.store, 2).await, "hw2");
}
