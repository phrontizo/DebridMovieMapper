use super::*;
use crate::acquire::{FoundFor, TitleCheck};
use crate::config::Config;
use crate::config::MaxResolution::P2160;
use crate::languages::fixtures::{in_english, keep, reading};
use crate::languages::Reading;
use crate::points;
use crate::probe::{Probed, Track, TrackKind};
use crate::provider::{DebridProvider, MockProvider};
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::release::RawCandidate;
use crate::scraper::MockScraper;
use crate::store::{movie_slot, AcquireRequest, SelectionEntry, Store};
use crate::torrents::{Files, TorrentRecord};
use crate::upgrade::copies::title_copy;
use crate::upgrade::episodes::{try_upgrade_show, upgrade_show_episodes_and_packs};
use crate::upgrade::films::try_upgrade_movie;
use crate::upgrade::pass::run_upgrade_once;
use crate::upgrade::test_support::*;
use crate::vfs::MediaType;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Rulings S and U: a pick whose tracks its check could not find is swapped in, and in a
/// container the probe parses it is unchecked, so the checked copy it replaces stays. For an
/// AVI, which nobody can check, that copy goes as before.
#[tokio::test]
async fn a_pick_whose_tracks_were_not_found_leaves_the_checked_copy() {
    for (path, stays) in [("new.mkv", true), ("new.avi", false)] {
        let (store, app) = film_just_swapped(Some(english()), english()).await;
        // The pick is in place of `hnew`, nothing was read of it, and the slot is still on the
        // copy it replaces.
        let quality = QualitySummary {
            unverified: true,
            ..film_file_at(path, 1080).quality.unwrap()
        };
        let pick = TorrentRecord {
            files: crate::torrents::Files::Unread {
                episodes: vec![],
                quality: Some(quality),
            },
            ..store.get_torrent("hnew".into()).await.unwrap()
        };
        store.put_torrent("hpick".into(), pick).await.unwrap();
        store
            .mark_removed_and_forget("hnew".into(), 1)
            .await
            .unwrap();
        let slot = movie_slot(27205);
        let entry = SelectionEntry {
            hash: "hold".into(),
            file_path: "old.mkv".into(),
        };
        store.put_selection(slot.clone(), entry).await.unwrap();

        let swapped = swap_in_pick(
            &app,
            &app.config.get(),
            FILM,
            "hpick",
            &[(slot.clone(), path.to_string())],
            vec![(slot.clone(), crate::selection::fixtures::mark("hpick"))],
            true,
        )
        .await;
        assert!(swapped.is_ok(), "{path}");
        let named = store.get_selection(slot).await.unwrap().hash;
        assert_eq!(named, "hpick", "{path}");
        let held = store.get_torrent("hold".into()).await.is_some();
        assert_eq!(held, stays, "{path}");
    }
}

/// Rule 37: a pick swapped into a slot ends an admin's decision to keep another copy's file
/// for that slot alone. The kept file of two episodes keeps the other one. A decision that does
/// not decode holds nothing and does not hold the pick back (ruling AG), and one of a copy with
/// no record ends by the slots it stored when it was made (ruling AH).
#[tokio::test]
async fn picking_another_release_ends_it_for_that_episode_only() {
    use crate::torrents::fixtures::{added_directly, episode_file, fetched, show};
    const DOUBLE: &str = "old/S01E05E06.mkv";
    let (e5, e6) = (
        crate::store::episode_slot(7, 1, 5),
        crate::store::episode_slot(7, 1, 6),
    );
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Case {
        Decodes,
        DoesNotDecode,
        NoRecord,
    }
    for case in [Case::Decodes, Case::DoesNotDecode, Case::NoRecord] {
        let store = mem_store().await;
        let title = in_english(show(7, "A Show", "2020"));
        let file = episode_file(DOUBLE, 1, 7, &[(1, 5), (1, 6)]);
        let hold = added_directly(vec![title.clone()], vec![file]);
        if case != Case::NoRecord {
            store.put_torrent("hold".into(), hold).await.unwrap();
        }
        let tracks = russian().tracks;
        store
            .put_reading("hold".into(), DOUBLE.into(), 1, tracks.into(), 1)
            .await
            .unwrap();
        let files = vec![episode_file("new/S01E05.mkv", 1, 7, &[(1, 5)])];
        let pick = fetched(&title, vec![title.clone()], files);
        store.put_torrent("hpick".into(), pick).await.unwrap();
        for slot in [&e5, &e6] {
            let entry = SelectionEntry {
                hash: "hold".into(),
                file_path: DOUBLE.into(),
            };
            store.put_selection(slot.clone(), entry).await.unwrap();
        }
        if case == Case::DoesNotDecode {
            store.put_raw_row("kept_files", &format!("hold|{DOUBLE}"), b"not a decision");
        } else {
            let kept = crate::languages::Keep {
                slots: vec![e5.clone(), e6.clone()],
                ..keep(&[])
            };
            let row = (DOUBLE.to_string(), kept);
            store.keep_files("hold".into(), vec![row]).await.unwrap();
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&["hold", "hpick"]),
            ..Default::default()
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());

        let swapped = swap_in_pick(
            &app,
            &app.config.get(),
            (MediaType::Show, 7),
            "hpick",
            &[(e5.clone(), "new/S01E05.mkv".to_string())],
            vec![(e5.clone(), crate::selection::fixtures::mark("hpick"))],
            true,
        )
        .await;
        let serves = |slot: String| async { store.get_selection(slot).await.unwrap().hash };
        assert!(swapped.is_ok(), "{case:?}: {:?}", swapped.err());
        assert_eq!(serves(e5.clone()).await, "hpick", "{case:?}");
        assert_eq!(serves(e6.clone()).await, "hold", "{case:?}");
        let keeps = store.try_all_keeps().await.unwrap();
        let row = keeps["hold"][DOUBLE].clone();
        match case {
            Case::DoesNotDecode => assert_eq!(row, None),
            _ => assert_eq!(
                row.unwrap().ended_for,
                std::slice::from_ref(&e5),
                "{case:?}"
            ),
        }
    }
}

/// Ruling AE: a pick whose slots cannot be written ends no keep, since the ends are written in
/// the transaction that writes the slots. (A slot that changed since the swap read it is the
/// store's test, `a_pick_ends_keeps_only_with_the_slots_it_writes`.)
#[tokio::test]
async fn a_pick_that_is_not_swapped_in_ends_no_keep() {
    use crate::torrents::fixtures::{added_directly, episode_file, fetched, show};
    let e5 = crate::store::episode_slot(7, 1, 5);
    let store = mem_store().await;
    let title = in_english(show(7, "A Show", "2020"));
    let file = episode_file("old/S01E05.mkv", 1, 7, &[(1, 5)]);
    let hold = added_directly(vec![title.clone()], vec![file]);
    store.put_torrent("hold".into(), hold).await.unwrap();
    let files = vec![episode_file("new/S01E05.mkv", 1, 7, &[(1, 5)])];
    let pick = fetched(&title, vec![title.clone()], files);
    store.put_torrent("hpick".into(), pick).await.unwrap();
    let entry = SelectionEntry {
        hash: "hold".into(),
        file_path: "old/S01E05.mkv".into(),
    };
    store.put_selection(e5.clone(), entry).await.unwrap();
    let row = ("old/S01E05.mkv".to_string(), keep(&[]));
    store.keep_files("hold".into(), vec![row]).await.unwrap();
    // The write of the slots and their marks fails.
    store.make_json_table_unreadable("slot_picks");
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["hold", "hpick"]),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());

    let swapped = swap_in_pick(
        &app,
        &app.config.get(),
        (MediaType::Show, 7),
        "hpick",
        &[(e5.clone(), "new/S01E05.mkv".to_string())],
        vec![(e5.clone(), crate::selection::fixtures::mark("hpick"))],
        true,
    )
    .await;
    assert!(swapped.is_err());
    assert_eq!(store.get_selection(e5.clone()).await.unwrap().hash, "hold");
    let keeps = store.try_all_keeps().await.unwrap();
    let row = keeps["hold"]["old/S01E05.mkv"].clone().unwrap();
    assert!(row.ended_for.is_empty(), "{row:?}");
}

/// Finding N1 of the second review: a pick touches only the keeps of files placed on the slots
/// it takes. Three picks of another show leave a keep of a copy with no record, whose stored
/// slots are of the first show, and one of a copy of the first show, as they were.
#[tokio::test]
async fn picks_of_other_titles_leave_a_keep_as_it_is() {
    use crate::torrents::fixtures::{added_directly, episode_file, fetched, show};
    let store = mem_store().await;
    let first = in_english(show(7, "A Show", "2020"));
    let file = episode_file("old/S01E05.mkv", 1, 7, &[(1, 5)]);
    let hold = added_directly(vec![first], vec![file]);
    store.put_torrent("hold".into(), hold).await.unwrap();
    store
        .keep_files("hold".into(), vec![("old/S01E05.mkv".into(), keep(&[]))])
        .await
        .unwrap();
    let gone = crate::languages::Keep {
        slots: vec![crate::store::episode_slot(7, 1, 1)],
        ..keep(&[])
    };
    store
        .keep_files("gone".into(), vec![("Gone.S01E01.mkv".into(), gone)])
        .await
        .unwrap();
    let before = store.try_all_keeps().await.unwrap();
    let other = in_english(show(8, "Another Show", "2021"));
    let picks = ["hpick1", "hpick2", "hpick3"];
    for (e, pick) in (1..).zip(picks) {
        let path = format!("{pick}/S01E0{e}.mkv");
        let files = vec![episode_file(&path, 1, 8, &[(1, e)])];
        let rec = fetched(&other, vec![other.clone()], files);
        store.put_torrent(pick.into(), rec).await.unwrap();
    }
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        torrents: listing_of(&["hold", "hpick1", "hpick2", "hpick3"]),
        ..Default::default()
    });
    let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
    for (e, pick) in (1..).zip(picks) {
        let slot = crate::store::episode_slot(8, 1, e);
        let swapped = swap_in_pick(
            &app,
            &app.config.get(),
            (MediaType::Show, 8),
            pick,
            &[(slot.clone(), format!("{pick}/S01E0{e}.mkv"))],
            vec![(slot.clone(), crate::selection::fixtures::mark(pick))],
            true,
        )
        .await;
        assert!(swapped.is_ok(), "{pick}: {:?}", swapped.err());
        assert_eq!(store.get_selection(slot).await.unwrap().hash, pick);
    }
    assert_eq!(store.try_all_keeps().await.unwrap(), before);
}

/// Rule 40 for the pick that gives way to a better copy already there (rule 12): the copy takes
/// the slot by the sound of its file once that was read. Until then the pick stays, and nothing is
/// fetched, since the copy would cost the release its place if it is what its name says. At 0 the
/// sound makes no copy better, so the release takes the slots.
#[tokio::test]
async fn a_pick_gives_way_to_a_better_sound_once_that_was_read() {
    use crate::points::Sound::{Dd, TrueHd};
    for offered in [OfferedFor::Film, OfferedFor::ASingle, OfferedFor::APack] {
        for counts in [true, false] {
            let case = format!("{offered:?}, counts: {counts}");
            let [held, _] = offered.episodes();
            let sounds = [("hold", heard(Dd, 2)), ("hother", heard(TrueHd, 8))];
            let copies = sounds.map(|(hash, read)| {
                let mut copy = offered.copy(hash, held, &q1080_web(), Beside::Right);
                copy.2 = vec![read; copy.2.len()];
                if let (Files::Read(files), "hother") = (&mut copy.1.files, hash) {
                    for file in files {
                        file.path = file.path.replace(".mkv", ".TrueHD.mkv");
                    }
                }
                copy
            });
            let name = "1080p.BluRay";
            let new = match offered {
                OfferedFor::Film => offer(FILM_WANTED, "hnew", name, heard(Dd, 2)),
                OfferedFor::APack => {
                    let files = [(E1, Some(heard(Dd, 2))), (E2, Some(heard(Dd, 2)))];
                    pack_offer("hnew", name, &files)
                }
                _ => offer(episode_wanted(E1), "hnew", name, heard(Dd, 2)),
            };
            let shelf = Shelf::with_slots(by_name(&copies), vec![new]).await;
            if counts {
                // More than BluRay and HEVC, which the release has, add to a WEB copy.
                rule_out(&shelf, |p| p.truehd.points = 60).await;
            }
            let store = &shelf.app.store;
            for slot in offered.slots(held) {
                pick(store, slot, "hold", &[]).await;
            }
            let other = store.get_torrent("hother".into()).await.unwrap();
            for file in other.read_files() {
                read_before_the_sound(store, "hother", &file.path);
            }
            shelf.day().await;
            let (serves, added): (_, &[&str]) = match counts {
                true => ("hold", &[]),
                false => ("hnew", &["hnew"]),
            };
            for slot in offered.slots(held) {
                assert_eq!(shelf.serves(slot).await, serves, "{case}");
            }
            assert_eq!(shelf.added(), added, "{case}");
            if counts {
                // The reading job reads it, and the next pass goes on.
                for file in other.read_files() {
                    let read = heard(TrueHd, 8).tracks.into();
                    let put = store.put_reading("hother".into(), file.path.clone(), 9, read, 7);
                    put.await.unwrap();
                }
                let (_, added) = over_days(&shelf, 7).await;
                assert_eq!(added, [], "{case}");
                for slot in offered.slots(held) {
                    assert_eq!(shelf.serves(slot).await, "hother", "{case}");
                }
                assert_eq!(shelf.holds().await, ["hother"], "{case}");
            }
        }
    }
}

/// Rule 12: an admin picked a release of a ruled-out kind, `hold`, and passed `hpassed` over.
/// The pick is replaced by a release with fewer points that was not passed over, for a film, an
/// episode alone and an episode of a pack. That ends the pick.
#[tokio::test]
async fn such_a_pick_is_replaced_by_a_release_it_did_not_pass_over() {
    let offers = |wanted| {
        vec![
            offer(wanted, "hpassed", "1080p.WEB-DL", english()),
            offer(wanted, "hnew", "720p.WEB-DL", english()),
        ]
    };
    for (shelf, slot) in held_as_each(q1080_bluray(), english(), offers).await {
        rule_out(&shelf, |p| p.bluray.never = true).await;
        pick(&shelf.app.store, slot.clone(), "hold", &["hpassed"]).await;
        shelf.day().await;
        assert_eq!(shelf.added(), ["hnew"], "{slot}");
        assert_eq!(shelf.serves(slot.clone()).await, "hnew", "{slot}");
        let marks = shelf.app.store.try_live_slot_picks().await.unwrap();
        assert!(marks.is_empty(), "{slot}: {marks:?}");
    }
}

/// Rule 12: with only a release that was passed over, and one of the ruled-out kind, it stays.
#[tokio::test]
async fn it_stays_while_there_is_none() {
    let offers = |wanted| {
        vec![
            offer(wanted, "hpassed", "1080p.WEB-DL", english()),
            offer(wanted, "hsame", "1080p.BluRay", english()),
        ]
    };
    for (shelf, slot) in held_as_each(q1080_bluray(), english(), offers).await {
        rule_out(&shelf, |p| p.bluray.never = true).await;
        pick(&shelf.app.store, slot.clone(), "hold", &["hpassed"]).await;
        for day in 1..=2 {
            shelf.day().await;
            assert!(shelf.added().is_empty(), "{slot}, day {day}");
            assert_eq!(shelf.serves(slot.clone()).await, "hold", "{slot}");
        }
    }
}

/// Whether a kind is ruled out is asked when it matters: with "Never" taken off, the pick is
/// held to its points again and a lesser release does not replace it. That goes for a source and
/// for a resolution.
#[tokio::test]
async fn taking_never_off_makes_it_an_ordinary_pick() {
    for (held, never) in [(q1080_bluray(), true), (q1080_bluray(), false)]
        .into_iter()
        .chain([(q2160_bluray(), true), (q2160_bluray(), false)])
    {
        let offers = |wanted| vec![offer(wanted, "hnew", "720p.WEB-DL", english())];
        let case = format!("{}p, never {never}", held.resolution);
        for (shelf, slot) in held_as_each(held.clone(), english(), offers).await {
            rule_out(&shelf, |p| {
                p.turn_limit(P2160);
                match held.resolution {
                    2160 => p.p2160.never = never,
                    _ => p.bluray.never = never,
                }
            })
            .await;
            pick(&shelf.app.store, slot.clone(), "hold", &[]).await;
            shelf.day().await;
            assert_eq!(shelf.added().len(), usize::from(never), "{case} {slot}");
            let serves = if never { "hnew" } else { "hold" };
            assert_eq!(shelf.serves(slot.clone()).await, serves, "{case} {slot}");
        }
    }
}

/// Rules 12 and 22: a pick of a resolution on "Never" is replaced by an allowed release that was
/// not passed over, and the next days change nothing. An allowed copy beside it takes the slot
/// instead, and the pick is over. Where the copy has the step fewer points than the releases on
/// offer, it is upgraded the day after as any other, also to one the pick had passed over.
#[tokio::test]
async fn a_pick_of_a_resolution_on_never_goes_once_beside_an_allowed_copy() {
    let offers = |wanted| {
        vec![
            offer(wanted, "hpassed", "1080p.BluRay", english()),
            offer(wanted, "hnew", "1080p.BluRay", english()),
        ]
    };
    for (within, first_day, then) in [
        (None, "hnew", "hnew"),
        (Some(q1080_web()), "hwithin", "hpassed"),
        (Some(hevc(q1080_bluray())), "hwithin", "hwithin"),
    ] {
        let mut films = vec![film_copy_at("hold", SET_FILM, q2160_bluray(), english())];
        let mut singles = vec![single("hold", E1, q2160_bluray(), english())];
        if let Some(within) = &within {
            let film = film_copy_at("hwithin", SET_FILM, within.clone(), english());
            films.push(film);
            singles.push(single("hwithin", E1, within.clone(), english()));
        }
        let films = films
            .iter()
            .map(|(hash, rec, reads)| (hash.as_str(), rec.clone(), reads.clone()));
        let film = Shelf::with_slots(films.collect(), offers(FILM_WANTED)).await;
        let alone = Shelf::with_slots(singles, offers(episode_wanted(E1))).await;
        for (shelf, slot) in [(film, movie_slot(SET_FILM)), (alone, slot_of(E1))] {
            let case = format!("{slot} beside {within:?}");
            older_pick(&shelf.app.store, slot.clone(), "hold", &["hpassed"]).await;
            for day in 1..=4 {
                shelf.day().await;
                let one = if day == 1 { first_day } else { then };
                let added: &[&str] = if one == "hwithin" { &[] } else { &[one] };
                assert_eq!(shelf.added(), added, "{case}, day {day}");
                assert_eq!(shelf.holds().await, [one], "{case}, day {day}");
                assert_eq!(shelf.serves(slot.clone()).await, one, "{case}, day {day}");
            }
            let marks = shelf.app.store.try_live_slot_picks().await.unwrap();
            assert!(marks.is_empty(), "{case}: {marks:?}");
        }
    }
}

/// Rule 12: replacing such a pick costs no better copy of the title. While the releases on offer
/// have fewer points than an allowed copy beside it, nothing is staged and that copy takes the
/// slot. A scan before the pass does not delete it for the pick, and one after it deletes the
/// picked copy.
#[tokio::test]
async fn a_pick_of_a_resolution_on_never_costs_no_better_copy_beside_it() {
    for beside in [q1080_remux(), q1080_bluray()] {
        let film = |hash, quality| film_copy_at(hash, SET_FILM, quality, english());
        let films = [
            film("hold", q2160_bluray()),
            film("hbetter", beside.clone()),
        ];
        let films = films
            .iter()
            .map(|(hash, rec, reads)| (hash.as_str(), rec.clone(), reads.clone()));
        let episodes = vec![
            single("hold", E1, q2160_bluray(), english()),
            single("hbetter", E1, beside.clone(), english()),
        ];
        let lesser = |wanted| vec![offer(wanted, "hnew", "1080p.WEB-DL", english())];
        let film = Shelf::with_slots(films.collect(), lesser(FILM_WANTED)).await;
        let alone = Shelf::with_slots(episodes, lesser(episode_wanted(E1))).await;
        for (shelf, slot) in [(film, movie_slot(SET_FILM)), (alone, slot_of(E1))] {
            let case = format!("{slot} beside {beside:?}");
            older_pick(&shelf.app.store, slot.clone(), "hold", &[]).await;
            shelf.scan().await;
            assert_eq!(shelf.serves(slot.clone()).await, "hold", "{case}");
            for pass in 1..=2 {
                shelf.pass().await;
                assert!(shelf.added().is_empty(), "{case}, pass {pass}");
                assert_eq!(shelf.holds().await, ["hbetter", "hold"], "{case}");
                assert_eq!(shelf.serves(slot.clone()).await, "hbetter", "{case}");
            }
            shelf.scan().await;
            assert_eq!(shelf.holds().await, ["hbetter"], "{case}");
        }
    }
}

/// Rules 7, 8 and 22: a release whose resolution nothing states is not ruled out, so it takes the
/// place of a pick of a resolution on "Never". One whose image is of such a resolution does not:
/// it is passed over where DMM read it before, and dropped where its check reads that.
#[tokio::test]
async fn a_release_of_unknown_resolution_replaces_a_pick_of_one_on_never() {
    const NOTHING: Option<(u32, u32)> = None;
    const ALLOWED: Option<(u32, u32)> = Some((1920, 1080));
    const ON_NEVER: Option<(u32, u32)> = Some((3840, 2160));
    for (read_before, at_its_check, added, taken) in [
        (None, NOTHING, true, true),
        (None, ALLOWED, true, true),
        (None, ON_NEVER, true, false),
        (Some(NOTHING), NOTHING, true, true),
        (Some(ON_NEVER), ON_NEVER, false, false),
        (Some(ALLOWED), NOTHING, true, true),
        (Some(ALLOWED), ALLOWED, true, true),
    ] {
        for (wanted, slot, held) in [
            (FILM_WANTED, movie_slot(SET_FILM), Holding::Film),
            (episode_wanted(E1), slot_of(E1), Holding::Episode),
        ] {
            let case = format!("{held:?}, read {read_before:?}, then {at_its_check:?}");
            let new = offer(wanted, "hnew", "BluRay", english());
            let path = new.candidate.file_name.clone().unwrap();
            let shelf = match held {
                Holding::Film => Shelf::film(q2160_bluray(), english(), vec![new]).await,
                _ => {
                    let copies = vec![Shelf::episodes(&[(E1, q2160_bluray(), english())])];
                    Shelf::with_slots(copies, vec![new]).await
                }
            };
            let store = &shelf.app.store;
            older_pick(store, slot.clone(), "hold", &[]).await;
            if let Some(image) = read_before {
                let mut read = Probed::from(english().tracks);
                (read.video.width, read.video.height) = image.unwrap_or_default();
                let reading = store.put_reading("hnew".into(), path, 8_000_000_000, read, 1);
                reading.await.unwrap();
            }
            if let Some(image) = at_its_check {
                let mut images = shelf.prober.images.lock().unwrap();
                images.insert("https://cdn/hnew".into(), image);
            }
            shelf.pass().await;
            assert_eq!(shelf.added().len(), usize::from(added), "{case}");
            let left = if taken { "hnew" } else { "hold" };
            assert_eq!(shelf.holds().await, [left], "{case}");
            assert_eq!(shelf.serves(slot).await, left, "{case}");
        }
    }
}

/// Rules 12 and 26, ruling 164: a copy and a release are ruled out by the kind of the height
/// their names give, so a pick named 1200p counts as 1080p and one named 4320p as 2160p. Where
/// that is on "Never" a release with fewer points takes its place, and where it is not the pick
/// stays for its points.
#[tokio::test]
async fn a_pick_of_an_odd_height_is_ruled_out_by_its_kind() {
    use crate::config::MaxResolution::{P1080, P2160, P720};
    use crate::points::{AKind, Resolution};
    for (height, limit, never) in [
        (1200, P1080, None),
        (1200, P720, Some(Resolution::P1080)),
        (4320, P1080, Some(Resolution::P2160)),
        (4320, P2160, None),
        (1080, P1080, None),
        (1072, P1080, None),
        (2160, P2160, None),
    ] {
        let case = format!("{height}p up to {limit:?}");
        let quality = QualitySummary {
            resolution: height,
            ..q1080_remux()
        };
        let new = offer(FILM_WANTED, "hnew", "720p.WEB-DL", english());
        let shelf = Shelf::film(quality.clone(), english(), vec![new]).await;
        shelf
            .change_config(|c| c.acquisition.prefs.points.turn_limit(limit))
            .await;
        let slot = movie_slot(SET_FILM);
        older_pick(&shelf.app.store, slot.clone(), "hold", &[]).await;

        let prefs = shelf.app.config.get().acquisition.prefs.clone();
        let mut found = release::parse(&RawCandidate {
            name: "Torrentio".into(),
            description: format!("M.2020.{height}p.BluRay.REMUX.x264\nRD+"),
            ..remux_candidate()
        });
        assert_eq!(found.resolution, Some(height), "{case}");
        found.read = Some(QualitySummary::of(&found));
        let dropped = release::hard_filter(&found, &prefs);
        let expected = never.map(|of| release::HardFilter::RuledOut(AKind::Resolution(of)));
        assert_eq!(dropped, expected, "{case}");
        assert_eq!(
            points::is_ruled_out(&quality, &prefs),
            never.is_some(),
            "{case}"
        );

        shelf.pass().await;
        let left = if never.is_some() { "hnew" } else { "hold" };
        assert_eq!(shelf.holds().await, [left], "{case}");
    }
}

/// Rule 12: dedup deletes no copy for a pick that would serve before the pick if there were none.
/// Every other copy goes as before. One nobody has read may still turn out to be better, so it
/// stays until it is read. The pick keeps its slot whatever stands beside it.
#[tokio::test]
async fn dedup_deletes_no_copy_that_is_better_than_the_pick_beside_it() {
    use Beside::{Dub, NotStated, Right, Unchecked, Unread, Wrong};
    let q720_remux = QualitySummary {
        resolution: 720,
        ..q1080_remux()
    };
    for offered in EVERY_OFFER {
        for (own, beside, quality, stays) in [
            (q720_web(), Right, q1080_web(), true),
            (q720_web(), Right, q720_web(), false),
            (q720_web(), Right, q480_web(), false),
            // A pick on "Never" ranks below every allowed copy, and by its points beside
            // another one on "Never".
            (q2160_bluray(), Right, q480_web(), true),
            (q2160_bluray(), Right, q2160_remux(), true),
            (q720_web(), Right, q2160_remux(), false),
            (q720_web(), Unread, q480_web(), true),
            (q720_web(), NotStated, q1080_web(), true),
            (q720_web(), Dub, q1080_remux(), false),
            (q720_web(), Wrong, q1080_remux(), false),
            // An unchecked copy takes a slot from a checked one for its resolution alone.
            (q720_web(), Unchecked, q720_remux.clone(), false),
            (q720_web(), Unchecked, q1080_web(), true),
        ] {
            let case = format!(
                "{offered:?} picked at {}p beside {beside:?} at {}p",
                own.resolution, quality.resolution
            );
            let shelf = beside_another(offered, &own, (beside, &quality, false), true).await;
            for scan in 1..=3 {
                shelf.scan().await;
                let expected: &[&str] = match stays {
                    true => &["hold", "hother"],
                    false => &["hold"],
                };
                assert_eq!(shelf.holds().await, expected, "{case}, scan {scan}");
                for slot in offered.slots(offered.episodes()[0]) {
                    assert_eq!(shelf.serves(slot).await, "hold", "{case}, scan {scan}");
                }
            }
        }
    }
}

/// Rule 12: when a release turns up that may replace a pick and a better copy is there already,
/// nothing is fetched. The copy takes the slot, whether it came before the pick or after it, the
/// pick ends, and the picked copy goes as its duplicate. Of a picked pack only the pick of that
/// episode ends: the pack stays for the others, and the days after fetch nothing.
#[tokio::test]
async fn a_better_copy_takes_the_slot_of_a_pick_when_a_release_may_replace_it() {
    for offered in EVERY_OFFER {
        for own in [q2160_remux(), q720_web()] {
            for came_after in [false, true] {
                let case = format!(
                    "{offered:?} picked at {}p, the copy came after: {came_after}",
                    own.resolution
                );
                let other = (Beside::Right, &q1080_remux(), offered != OfferedFor::Film);
                let shelf = beside_another(offered, &own, other, true).await;
                let store = &shelf.app.store;
                let [held, new] = offered.episodes();
                if came_after {
                    // No release has turned up yet, and the pick is alone.
                    shelf.offers.down.store(true, Ordering::SeqCst);
                    let record = store.get_torrent("hother".into()).await.unwrap();
                    store.forget_torrent("hother".into()).await.unwrap();
                    shelf.day().await;
                    assert_eq!(shelf.holds().await, ["hold"], "{case}");
                    for file in record.read_files() {
                        let read = english().tracks.into();
                        let path = file.path.clone();
                        let put = store.put_reading("hother".into(), path, file.bytes, read, 1);
                        put.await.unwrap();
                    }
                    arrives(store, "hother", &record).await;
                    shelf.day().await;
                    assert_eq!(picked_slots(&shelf).await, offered.slots(held), "{case}");
                    shelf.offers.down.store(false, Ordering::SeqCst);
                }
                let (_, added) = over_days(&shelf, 10).await;
                assert_eq!(added, [], "{case}");
                let left: Vec<_> = (held.iter().copied())
                    .filter(|episode| !new.contains(episode))
                    .collect();
                let still_picked: Vec<String> = left.iter().map(|&e| slot_of(e)).collect();
                for slot in offered.slots(new) {
                    assert_eq!(shelf.serves(slot).await, "hother", "{case}");
                }
                for slot in &still_picked {
                    assert_eq!(shelf.serves(slot.clone()).await, "hold", "{case}");
                }
                assert_eq!(picked_slots(&shelf).await, still_picked, "{case}");
                let expected: &[&str] = match left.is_empty() {
                    true => &["hother"],
                    false => &["hold", "hother"],
                };
                assert_eq!(shelf.holds().await, expected, "{case}");
            }
        }
    }
}

/// Rule 12, the other side: no copy takes the slot of a pick that would not serve before it, nor
/// one that is unchecked, that is on "Never" or that the pick passed over. The release replaces
/// the pick, unless dedup would then delete it for that copy: beside a file nobody has read and a
/// better copy the pick passed over the pick stays.
#[tokio::test]
async fn no_other_copy_takes_the_slot_of_a_pick() {
    use Beside::{Dub, Right, Unchecked, Unread, Wrong};
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Admin {
        Nothing,
        TurnedAway,
        PassedOver,
    }
    for offered in EVERY_OFFER {
        for (beside, quality, admin, replaced) in [
            (Unread, q1080_remux(), Admin::Nothing, false),
            (Unchecked, q1080_remux(), Admin::Nothing, true),
            (Dub, q1080_remux(), Admin::Nothing, true),
            (Wrong, q1080_remux(), Admin::Nothing, true),
            (Right, q2160_remux(), Admin::Nothing, true),
            (Right, q1080_remux(), Admin::TurnedAway, true),
            (Right, q1080_remux(), Admin::PassedOver, false),
        ] {
            let case = format!(
                "{offered:?} beside {beside:?} at {}p, {admin:?}",
                quality.resolution
            );
            let shelf = beside_another(offered, &q720_web(), (beside, &quality, false), true).await;
            let store = &shelf.app.store;
            let [held, new] = offered.episodes();
            match admin {
                Admin::Nothing => {}
                Admin::TurnedAway => {
                    let whole = crate::selection::fixtures::whole("hother");
                    store.turn_away(vec![whole]).await.unwrap();
                }
                Admin::PassedOver => {
                    for slot in offered.slots(held) {
                        pick(store, slot, "hold", &["hother"]).await;
                    }
                }
            }
            for day in 1..=3 {
                shelf.day().await;
                for slot in offered.slots(new) {
                    let serves = shelf.serves(slot).await;
                    let expected = if replaced { "hnew" } else { "hold" };
                    assert_eq!(serves, expected, "{case}, day {day}");
                }
            }
            assert_eq!(shelf.added().len(), usize::from(replaced), "{case}");
        }
    }
}

/// Rule 12: the swap that brings a pick in removes the copy it replaces, a better one too. When
/// the debrid service fails that delete, dedup does not make up for it later: the better copy
/// stays beside the pick, and with no release that may replace the pick it takes no slot.
#[tokio::test]
async fn a_better_copy_the_swap_of_a_pick_failed_to_delete_stays_beside_it() {
    for offered in [OfferedFor::Film, OfferedFor::ASingle] {
        for fails in [false, true] {
            let case = format!("{offered:?}, the delete fails: {fails}");
            let new = offered.episodes()[1];
            let copies = [
                offered.copy("hother", new, &q1080_remux(), Beside::Right),
                offered.copy("hold", new, &q720_web(), Beside::Right),
            ];
            let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
            if fails {
                shelf
                    .fail_deletes
                    .lock()
                    .unwrap()
                    .insert("hother".into(), 1);
            }
            let slot = offered.slots(new).remove(0);
            assert_eq!(shelf.serves(slot.clone()).await, "hother", "{case}");
            let title = match offered {
                OfferedFor::Film => (MediaType::Movie, SET_FILM),
                _ => (MediaType::Show, SHOW_TMDB),
            };
            let path = copies[1].1.read_files()[0].path.clone();
            let mark = crate::selection::fixtures::mark("hold");
            let config = shelf.app.config.get();
            let marks = vec![(slot.clone(), mark)];
            let files = [(slot.clone(), path)];
            let swapped =
                swap_in_pick(&shelf.app, &config, title, "hold", &files, marks, false).await;
            assert!(swapped.is_ok(), "{case}: {:?}", swapped.err());
            for day in 1..=9 {
                shelf.day().await;
                let expected: &[&str] = if fails {
                    &["hold", "hother"]
                } else {
                    &["hold"]
                };
                assert_eq!(shelf.holds().await, expected, "{case}, day {day}");
                assert_eq!(
                    shelf.serves(slot.clone()).await,
                    "hold",
                    "{case}, day {day}"
                );
                assert_eq!(
                    picked_slots(&shelf).await,
                    std::slice::from_ref(&slot),
                    "{case}, day {day}"
                );
            }
        }
    }
}

/// Rule 12 for a season pack picked from the list of its first episode. That list never held the
/// single found for the second episode, so the pick did not pass it over, and it may end the pick
/// of that episode on the first day. That is right in both cases. With nothing better there the
/// single is fetched, as before. Beside a better pack, which stays for a further episode, that
/// pack takes the slot: what plays then is better than what would have been fetched. The pick of
/// the first episode goes on, since every release its list ranked higher was passed over.
#[tokio::test]
async fn the_pick_of_one_episode_of_a_pack_ends_for_a_release_its_list_never_held() {
    let lesser = QualitySummary {
        source_tier: 1_000,
        ..q720_web()
    };
    for (first, second) in [(q720_web(), lesser), (q2160_remux(), q2160_remux())] {
        for better_beside in [false, true] {
            let case = format!("{}p, a better pack: {better_beside}", first.resolution);
            let offers = vec![
                offer(episode_wanted(E1), "hbest", "1080p.BluRay", english()),
                offer(episode_wanted(E2), "hsingle", "1080p.WEB-DL", english()),
            ];
            let files = [(E1, first.clone()), (E2, second.clone())];
            let mut copies = vec![Shelf::episodes(&files.map(|(e, q)| (e, q, english())))];
            let files = [E1, E2, E3].map(|e| (e, q1080_remux(), english()));
            let (_, other, reads) = Shelf::episodes(&files);
            copies.extend(better_beside.then_some(("hother", other, reads)));
            let shelf = Shelf::with_slots(copies, offers).await;
            for episode in [E1, E2] {
                pick(&shelf.app.store, slot_of(episode), "hold", &["hbest"]).await;
            }
            let (_, added) = over_days(&shelf, 10).await;
            let takes = if better_beside { "hother" } else { "hsingle" };
            let fetched = (!better_beside).then(|| (1, "hsingle".to_string()));
            assert_eq!(added, Vec::from_iter(fetched), "{case}");
            assert_eq!(shelf.serves(slot_of(E1)).await, "hold", "{case}");
            assert_eq!(shelf.serves(slot_of(E2)).await, takes, "{case}");
            assert_eq!(picked_slots(&shelf).await, [slot_of(E1)], "{case}");
        }
    }
}

/// Rule 12 for an upgrade's own prune, as seed 30117 of the final review of the points found it:
/// a pack holds a poor file of the first episode and a good one of the second, whose slot a
/// picked single of fewer points has. When the first episode moves to a release, the pack serves
/// nothing any more, and it stays for its better file of the second.
#[tokio::test]
async fn an_upgrade_deletes_no_pack_with_a_better_file_than_the_pick_beside_it() {
    let pack = Shelf::episodes(&[(E1, q480_web(), english()), (E2, q1080_remux(), english())]);
    let copies = vec![single("hpick", E2, q480_web(), english()), pack];
    let offers = vec![offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", english())];
    let shelf = Shelf::with_slots(copies, offers).await;
    pick(&shelf.app.store, slot_of(E2), "hpick", &[]).await;
    for day in 1..=9 {
        shelf.day().await;
        let (holds, slots) = left_of(&shelf, &[E1, E2]).await;
        assert_eq!(holds, ["hnew", "hold", "hpick"], "day {day}");
        assert_eq!(slots, ["hnew", "hpick"], "day {day}");
    }
}

/// Rule 12 of the points design, seed 52085: a picked 480p copy, a 1080p AVI of a torrent added by
/// hand beside it, and a better release whose sound states no language. The release takes the
/// slots, but may not cost the pick its torrent, and the AVI goes for the release, so it may not
/// either: the pick stays. Where the release states the language, the picked copy goes. The
/// release is added once in three weeks either way, whether DMM read it before or not, so the
/// question before staging agrees with the swap.
#[tokio::test]
async fn a_copy_the_new_one_makes_redundant_costs_the_pick_nothing() {
    let unstated = || reading(&["?"], &["eng"]);
    for offered in [OfferedFor::Film, OfferedFor::ASingle, OfferedFor::APack] {
        for avi in [true, false] {
            for (stated, read_before) in [(false, false), (false, true), (true, false)] {
                let case = format!(
                    "{offered:?}, an AVI: {avi}, stated: {stated}, read before: {read_before}"
                );
                let [held, new] = offered.episodes();
                let sound = || if stated { english() } else { unstated() };
                let mut copies = vec![offered.copy("hold", held, &q480_web(), Beside::Right)];
                if avi {
                    let mut copy = offered.copy("havi", held, &q1080_web(), Beside::Unread);
                    if let Files::Read(files) = &mut copy.1.files {
                        for file in files {
                            file.path = file.path.replace(".mkv", ".avi");
                        }
                    }
                    copies.push(copy);
                }
                let name = "1080p.BluRay";
                let offer = match offered {
                    OfferedFor::Film => offer(FILM_WANTED, "hnew", name, sound()),
                    OfferedFor::APack => {
                        let files = [(E1, Some(english())), (E2, Some(sound()))];
                        pack_offer("hnew", name, &files)
                    }
                    _ => offer(episode_wanted(E1), "hnew", name, sound()),
                };
                let shelf = Shelf::with_slots(by_name(&copies), vec![offer]).await;
                let store = &shelf.app.store;
                for slot in offered.slots(held) {
                    pick(store, slot, "hold", &[]).await;
                }
                if read_before {
                    for file in &shelf.placed["hnew"].files {
                        let read = sound().tracks.into();
                        let path = file.path.clone();
                        let put = store.put_reading("hnew".into(), path, file.bytes, read, 1);
                        put.await.unwrap();
                    }
                }
                let (_, added) = over_days(&shelf, 21).await;
                assert_eq!(added, [(1, "hnew".to_string())], "{case}");
                for slot in offered.slots(new) {
                    assert_eq!(shelf.serves(slot).await, "hnew", "{case}");
                }
                let expected: &[&str] = if stated { &["hnew"] } else { &["hnew", "hold"] };
                assert_eq!(shelf.holds().await, expected, "{case}");
            }
        }
    }
}

/// Ruling 14 of the releases plan, for rule 12 of the points design: a pick made while the pass
/// runs is not ended by what the pass found before it. A better copy takes the slot only from the
/// pick the pass read, and only while that does not pass over each release that turned up.
#[tokio::test]
async fn no_pick_made_while_the_pass_runs_gives_way_to_a_better_copy() {
    for (picked_now, passed_over, gives_way) in [
        ("hold", vec![], true),
        ("hold", vec!["hanother"], true),
        ("hold", vec!["hnew"], false),
        ("hthird", vec![], false),
    ] {
        for (slot, wanted) in [
            (movie_slot(SET_FILM), FILM_WANTED),
            (slot_of(E1), episode_wanted(E1)),
        ] {
            let is_film = wanted == FILM_WANTED;
            let offered = if is_film {
                OfferedFor::Film
            } else {
                OfferedFor::ASingle
            };
            let copies = [
                ("hold", q720_web()),
                ("hother", q1080_remux()),
                ("hthird", q480_web()),
            ]
            .map(|(hash, quality)| offered.copy(hash, &[E1], &quality, Beside::Right));
            let shelf = Shelf::with_slots(by_name(&copies), vec![]).await;
            let store = &shelf.app.store;
            pick(store, slot.clone(), "hold", &[]).await;
            let pass = UpgradePass::new(&shelf.app);
            let listing = shelf.app.provider.get_torrents().await.unwrap();
            pass.listing.set(listing).unwrap();
            decided(&pass).await.unwrap();
            let held = store.get_selection(slot.clone()).await.unwrap();
            let path = held.file_path.replace("hold", picked_now);
            let entry = SelectionEntry {
                hash: picked_now.into(),
                file_path: path,
            };
            store.put_selection(slot.clone(), entry).await.unwrap();
            pick(store, slot.clone(), picked_now, &passed_over).await;
            let title = (
                if is_film {
                    MediaType::Movie
                } else {
                    MediaType::Show
                },
                wanted.0,
            );
            let new = offer(wanted, "hnew", "1080p.WEB-DL", english());
            let found = [release::parse(&new.candidate)];
            let slots = [slot.clone()];
            let outcome =
                give_to_a_better_copy(&pass, &title, &slots, &found, Duration::ZERO).await;
            let case = format!("{slot}: {picked_now} passes over {passed_over:?}");
            let expected = match gives_way {
                true => (PickedSlot::Given, "hother"),
                false => (PickedSlot::Stays, picked_now),
            };
            assert_eq!(outcome, expected.0, "{case}");
            assert_eq!(shelf.serves(slot.clone()).await, expected.1, "{case}");
            assert_eq!(picked_slots(&shelf).await.is_empty(), gives_way, "{case}");
        }
    }
}

/// The line that closes a pass does not count a file on "Never" whose slot a better copy has
/// just been given.
#[tokio::test]
async fn a_pick_that_gave_way_is_not_one_with_nothing_to_replace_it() {
    let copies = vec![
        Shelf::episodes(&[(E1, q2160_remux(), english()), (E2, q1080_web(), english())]),
        single("hother", E1, q1080_remux(), english()),
    ];
    let new = offer(episode_wanted(E1), "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    pick(&shelf.app.store, slot_of(E1), "hold", &[]).await;
    let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, shelf.pass()).await;
    assert_eq!(shelf.serves(slot_of(E1)).await, "hother", "{logs}");
    assert!(!logs.contains("nothing to replace them"), "{logs}");
}

/// Rules 12 and 24: a picked pack of a resolution on "Never" whose file of another episode had
/// more points than the single that plays it. It is replaced whole by the pack found, the better
/// single keeps its slot, and the days after change nothing.
#[tokio::test]
async fn a_picked_pack_of_a_resolution_on_never_goes_beside_a_single_of_an_episode() {
    for more in [None, Some((1, 4))] {
        let held = season(3);
        let mut offered = held.clone();
        offered.extend(more);
        let files: Vec<_> = held
            .iter()
            .map(|&episode| (episode, q2160_bluray(), english()))
            .collect();
        let copies = vec![
            single("hsingle", E2, q1080_remux(), english()),
            Shelf::episodes(&files),
        ];
        let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&offered));
        let shelf = Shelf::with_slots(copies, vec![pack]).await;
        for episode in [E1, E3] {
            older_pick(&shelf.app.store, slot_of(episode), "hold", &[]).await;
        }
        for day in 1..=3 {
            shelf.day().await;
            let case = format!("with {more:?}, day {day}");
            assert_eq!(shelf.added(), ["hpack"], "{case}");
            assert_eq!(shelf.holds().await, ["hpack", "hsingle"], "{case}");
            for (episode, left) in [(E1, "hpack"), (E2, "hsingle"), (E3, "hpack")] {
                let serves = shelf.serves(slot_of(episode)).await;
                assert_eq!(serves, left, "{case}, {episode:?}");
            }
            let marks = shelf.app.store.try_live_slot_picks().await.unwrap();
            assert!(marks.is_empty(), "{case}: {marks:?}");
        }
    }
}

/// Rules 12 and 24: a picked pack with an episode at 2160p, on "Never", and another that plays
/// from a copy that may not take the place of the pack's file, goes on the first day when the
/// pack found holds that episode in a file that may. No better copy goes with it, and nothing is
/// added, moved or deleted on the days after.
#[tokio::test]
async fn a_picked_pack_goes_for_one_whose_own_file_may_take_the_place_of_its_file() {
    let no_subtitles = || reading(&["eng"], &[]);
    let avi = || {
        let file = episode_file_of("S.S01E02.avi", &[E2], unverified(q1080_remux()));
        let record = crate::torrents::fixtures::added_directly(vec![the_show()], vec![file]);
        ("hsingle", record, vec![])
    };
    let beside = |quality, read| single("hsingle", E2, quality, read);
    for (case, second, copy, single_stays) in [
        (
            "no subtitles",
            q1080_web(),
            beside(q1080_remux(), no_subtitles()),
            true,
        ),
        ("an AVI", q1080_web(), avi(), true),
        (
            "2160p too",
            q2160_bluray(),
            beside(q1080_web(), no_subtitles()),
            false,
        ),
        (
            "a lesser copy",
            q1080_web(),
            beside(q720_web(), english()),
            false,
        ),
        ("a pick", q1080_web(), beside(q720_web(), english()), true),
    ] {
        let held = Shelf::episodes(&[(E1, q2160_bluray(), english()), (E2, second, english())]);
        let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
        let shelf = Shelf::with_slots(vec![copy, held], vec![pack]).await;
        let store = &shelf.app.store;
        older_pick(store, slot_of(E1), "hold", &[]).await;
        if case == "a pick" {
            pick(store, slot_of(E2), "hsingle", &[]).await;
        }
        let left: &[&str] = if single_stays {
            &["hpack", "hsingle"]
        } else {
            &["hpack"]
        };
        for day in 1..=9 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"], "{case}, day {day}");
            assert_eq!(shelf.holds().await, left, "{case}, day {day}");
            assert_eq!(
                shelf.serves(slot_of(E1)).await,
                "hpack",
                "{case}, day {day}"
            );
        }
    }
}

/// Rule 24 and ruling 76: a picked pack with an episode on "Never" gives that one up to a pack
/// found whose file of the other episode is known to have the wrong sound. The picked pack then
/// stays for the other one alone, and goes where the file found is in English, by a reading from
/// before DMM read the picture too.
#[tokio::test]
async fn a_picked_pack_stays_beside_the_pack_found_for_an_episode_in_the_right_sound() {
    for (known, with_its_picture) in [(russian(), true), (english(), true), (english(), false)] {
        let goes = known == english();
        let held = Shelf::episodes(&[
            (E1, q2160_bluray(), english()),
            (E2, q1080_web(), english()),
        ]);
        let copy = single("hsingle", E2, q1080_remux(), reading(&["eng"], &[]));
        let files = [(E1, Some(english())), (E2, Some(known.clone()))];
        let pack = pack_offer("hpack", "1080p.BluRay", &files);
        let path = pack.pack[1].0.clone();
        let shelf = Shelf::with_slots(vec![copy, held], vec![pack]).await;
        let store = &shelf.app.store;
        older_pick(store, slot_of(E1), "hold", &[]).await;
        if with_its_picture {
            let tracks = known.tracks.into();
            store
                .put_reading("hpack".into(), path, 8_000_000_000, tracks, 1)
                .await
                .unwrap();
        } else {
            read_before_the_picture(store, "hpack", &path);
        }
        let left: &[&str] = if goes {
            &["hpack", "hsingle"]
        } else {
            &["hold", "hpack", "hsingle"]
        };
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"], "{goes}, day {day}");
            assert_eq!(shelf.serves(slot_of(E1)).await, "hpack", "day {day}");
            assert_eq!(shelf.serves(slot_of(E2)).await, "hsingle", "day {day}");
            assert_eq!(shelf.holds().await, left, "{goes}, day {day}");
        }
        let marks = shelf.app.store.try_live_slot_picks().await.unwrap();
        assert!(marks.is_empty(), "{marks:?}");
    }
}

/// Ruling 132: a pack found takes the picked episode at 2160p, on "Never", though its file of
/// the other episode may not take the place of the picked pack's: it has the wrong sound or no
/// subtitles, or its name gives 480p. The picked pack stays for that episode alone.
#[tokio::test]
async fn a_pack_found_that_falls_short_for_one_episode_costs_no_file_of_it() {
    let no_subtitles = || reading(&["eng"], &[]);
    for (case, second) in [
        ("in Russian", russian()),
        ("no subtitles", no_subtitles()),
        ("480p by its name", english()),
    ] {
        let held = Shelf::episodes(&[
            (E1, q2160_bluray(), english()),
            (E2, q1080_web(), english()),
        ]);
        let copy = single("hsingle", E2, q1080_remux(), reading(&["eng"], &[]));
        let files = [
            (E1, Some(english())),
            (E2, Some(second)),
            ((1, 4), Some(english())),
        ];
        let mut pack = pack_offer("hpack", "1080p.BluRay", &files);
        if case.starts_with("480p") {
            pack.pack[1].0 = "S.S01.1080p.BluRay/S.S01E02.480p.WEB-DL.mkv".into();
        }
        let shelf = Shelf::with_slots(vec![copy, held], vec![pack]).await;
        older_pick(&shelf.app.store, slot_of(E1), "hold", &[]).await;
        let mut days = DaysOfAPick::new(&shelf, case, &[slot_of(E1)]);
        let on = [(&slot_of(E1), "hpack"), (&slot_of(E2), "hsingle")];
        days.until(9, &on, &["hold", "hpack", "hsingle"]).await;
        assert_eq!(shelf.added(), ["hpack"], "{case}");
        assert!(!shelf.probed().is_empty(), "{case}");
    }
}

/// The same where the library changes while the pack found is read: the copy that plays the
/// episode turns out to have the wrong sound, so it no longer covers the picked pack's file, and
/// the file of the pack found never did. The swap keeps the picked pack, which plays that
/// episode from the next scan on.
#[tokio::test]
async fn a_picked_pack_a_swap_keeps_after_all_plays_its_other_episode() {
    let held = Shelf::episodes(&[
        (E1, q2160_bluray(), english()),
        (E2, q1080_web(), english()),
    ]);
    let copy = single("hsingle", E2, q1080_remux(), english());
    let path = copy.1.read_files()[0].path.clone();
    let files = [E1, E2, (1, 4)];
    let mut pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&files));
    pack.pack[1].0 = "S.S01.1080p.BluRay/S.S01E02.480p.WEB-DL.mkv".into();
    let shelf = Shelf::with_slots(vec![copy, held], vec![pack]).await;
    let store = &shelf.app.store;
    older_pick(store, slot_of(E1), "hold", &[]).await;
    let in_russian = Meanwhile::AFileIsReadAgain("hsingle", path, russian().tracks);
    shelf.prober.meanwhile(store, in_russian);
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hpack"]);
    assert_eq!(shelf.holds().await, ["hold", "hpack", "hsingle"]);
    assert_eq!(shelf.serves(slot_of(E1)).await, "hpack");
    shelf.scan().await;
    assert_eq!(shelf.serves(slot_of(E2)).await, "hold");
    assert!(shelf.holds().await.contains(&"hold".to_string()));
}

/// Rule 22: a second version of the picked episode in the picked pack, at 2160p too, keeps the
/// pack from nothing while 2160p is on "Never".
#[tokio::test]
async fn a_picked_pack_with_a_second_version_on_never_goes() {
    let (hash, mut record, mut reads) = Shelf::episodes(&[
        (E1, q2160_bluray(), english()),
        (E2, q1080_web(), english()),
    ]);
    if let Files::Read(files) = &mut record.files {
        files.push(episode_file_of("other/S.S01E01.mkv", &[E1], q2160_bluray()));
    }
    reads.push(english());
    let copy = single("hsingle", E2, q1080_remux(), reading(&["eng"], &[]));
    let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
    let shelf = Shelf::with_slots(vec![copy, (hash, record, reads)], vec![pack]).await;
    older_pick(&shelf.app.store, slot_of(E1), "hold", &[]).await;
    for day in 1..=3 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "day {day}");
        assert_eq!(shelf.holds().await, ["hpack", "hsingle"], "day {day}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hpack", "day {day}");
    }
}

/// Nor does a clip about the picked episode, which is far smaller than the file of the pack
/// found (ruling 126 of the points plan), or a small version of 3 GB at 2160p.
#[tokio::test]
async fn a_picked_pack_does_not_stay_for_a_clip() {
    for bytes in [120_000_000, 3_000_000_000] {
        let (hash, mut record, mut reads) = Shelf::episodes(&[
            (E1, q2160_bluray(), english()),
            (E2, q1080_web(), english()),
        ]);
        if let Files::Read(files) = &mut record.files {
            files[0].bytes = 40_000_000_000;
            let other = "other/S.S01E01.Inside.the.Episode.mkv";
            files.push(crate::torrents::FileRecord {
                bytes,
                ..episode_file_of(other, &[E1], q2160_bluray())
            });
        }
        reads.push(english());
        let copy = single("hsingle", E2, q1080_remux(), reading(&["eng"], &[]));
        let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
        let shelf = Shelf::with_slots(vec![copy, (hash, record, reads)], vec![pack]).await;
        older_pick(&shelf.app.store, slot_of(E1), "hold", &[]).await;
        for _ in 0..2 {
            shelf.day().await;
        }
        assert_eq!(shelf.holds().await, ["hpack", "hsingle"], "{bytes}");
    }
}

/// A pack found that holds the episode another copy plays in two files is not passed over for
/// what little is stored of it: a reading from before DMM read the picture leaves neither file
/// due before the pack is added, and a reading of one of the two says nothing of the other,
/// which gave no answer the day before.
#[tokio::test]
async fn a_pack_found_that_holds_the_episode_twice_is_not_passed_over_for_half_a_reading() {
    for old_reading in [true, false] {
        let held = Shelf::episodes(&[
            (E1, q2160_bluray(), english()),
            (E2, q1080_web(), english()),
        ]);
        let copy = single("hsingle", E2, q1080_remux(), reading(&["eng"], &[]));
        let first = if old_reading { english() } else { russian() };
        let mut files = in_english_pack(&[E1, E2, E2]);
        files[1].1 = Some(first);
        let mut pack = pack_offer("hpack", "1080p.BluRay", &files);
        pack.pack[2].0 = "S.S01.1080p.BluRay/second/S.S01E02.1080p.BluRay.mkv".into();
        let paths = [pack.pack[1].0.clone(), pack.pack[2].0.clone()];
        let shelf = Shelf::with_slots(vec![copy, held], vec![pack]).await;
        let store = &shelf.app.store;
        older_pick(store, slot_of(E1), "hold", &[]).await;
        let silent = pack_file_url("hpack", 2);
        if old_reading {
            read_before_the_picture(store, "hpack", &paths[0]);
            let tracks = english().tracks.into();
            store
                .put_reading("hpack".into(), paths[1].clone(), 8_000_000_000, tracks, 1)
                .await
                .unwrap();
        } else {
            shelf.prober.silent.lock().unwrap().insert(silent.clone());
            shelf.day().await;
            assert_eq!(shelf.added(), ["hpack"]);
            assert_eq!(shelf.serves(slot_of(E1)).await, "hold");
            shelf.prober.silent.lock().unwrap().clear();
        }
        shelf.day().await;
        assert_eq!(shelf.serves(slot_of(E1)).await, "hpack", "{old_reading}");
        assert_eq!(shelf.holds().await, ["hpack", "hsingle"], "{old_reading}");
    }
}

/// The days of a library in which an admin picked `hold` for the slots `picked`.
struct DaysOfAPick<'s> {
    shelf: &'s Shelf,
    case: String,
    picked: Vec<String>,
    day: u64,
    /// What was added, each with its day.
    added: Vec<(u64, String)>,
}

impl<'s> DaysOfAPick<'s> {
    fn new(shelf: &'s Shelf, case: &str, picked: &[String]) -> Self {
        DaysOfAPick {
            shelf,
            case: case.to_string(),
            picked: picked.to_vec(),
            day: 0,
            added: Vec::new(),
        }
    }

    /// The next day: a pass and a scan. A picked slot that then names `hold` has its live mark
    /// and no other has one, and no release was added twice within a week.
    async fn next(&mut self) {
        let shelf = self.shelf;
        self.day += 1;
        let case = format!("{}, day {}", self.case, self.day);
        if self.day > 1 {
            days_pass_in_memory(&shelf.app, 1);
        }
        let before = shelf.added().len();
        shelf.day().await;
        for hash in shelf.added().split_off(before) {
            let last = self.added.iter().rev().find(|(_, h)| *h == hash);
            let long_ago = last.is_none_or(|(day, _)| self.day - day >= 7);
            assert!(long_ago, "{case}: {hash} again, after {:?}", self.added);
            self.added.push((self.day, hash));
        }
        let live = shelf.app.store.try_live_slot_picks().await.unwrap();
        for slot in &self.picked {
            let named = shelf.serves(slot.clone()).await == "hold";
            assert_eq!(live.contains_key(slot), named, "{case}: {slot}, {live:?}");
        }
    }

    /// The days up to `last`, at the end of each of which the slots `on` name these hashes and
    /// the account holds `holds`.
    async fn until(&mut self, last: u64, on: &[(&String, &str)], holds: &[&str]) {
        while self.day < last {
            self.next().await;
            let case = format!("{}, day {}", self.case, self.day);
            for (slot, hash) in on {
                let serves = self.shelf.serves(slot.to_string()).await;
                assert_eq!(serves, *hash, "{case}: {slot}");
            }
            assert_eq!(self.shelf.holds().await, holds, "{case}");
        }
    }

    /// The days on which something was added.
    fn days_of_adds(&self) -> Vec<u64> {
        self.added.iter().map(|(day, _)| *day).collect()
    }
}

/// [`Shelf::with_slots`] of `copies`, with each slot of `picked` picked as `hold` in the build
/// before ([`older_pick`]).
async fn picked_shelf(
    copies: Vec<(&str, TorrentRecord, Vec<Reading>)>,
    offers: Vec<Offer>,
    picked: &[String],
) -> Shelf {
    let shelf = Shelf::with_slots(copies, offers).await;
    for slot in picked {
        older_pick(&shelf.app.store, slot.clone(), "hold", &[]).await;
    }
    shelf
}

/// The files of `hold` for the first two episodes, stored so far as a build from before DMM read
/// the picture left them, are read at 2160p.
async fn read_in_2160p(shelf: &Shelf) {
    for episode in [E1, E2] {
        let mut read = Probed::from(english().tracks);
        (read.video.width, read.video.height) = (3840, 2160);
        let path = Shelf::old_path(episode);
        let store = &shelf.app.store;
        store
            .put_reading("hold".into(), path, 8_000_000_000, read, now_secs())
            .await
            .unwrap();
    }
}

/// Rules 12, 19 and 22: a picked pack at 2160p, on "Never", keeps its slots while its files wait
/// to be read for their picture. Once they are read the pack found takes them for good. The
/// picked pack stays in the account, since it holds a file DMM could not place, and no scan
/// gives a slot back to it.
#[tokio::test]
async fn a_picked_pack_on_never_that_stays_gets_no_slot_back() {
    let (hash, mut record, mut reads) =
        Shelf::episodes(&[E1, E2].map(|e| (e, q2160_bluray(), english())));
    if let Files::Read(files) = &mut record.files {
        files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
    }
    reads.push(english());
    let copies = vec![
        (hash, record, reads),
        single("h3", E3, q720_web(), english()),
        single("h4", E4, q720_web(), english()),
    ];
    let all = [E1, E2, E3, E4];
    let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&all));
    let picked = [E1, E2].map(slot_of);
    let shelf = picked_shelf(copies, vec![pack], &picked).await;
    shelf.airs(&all);
    for episode in [E1, E2] {
        read_before_the_picture(&shelf.app.store, "hold", &Shelf::old_path(episode));
    }
    let [e1, e2, e3, e4] = all.map(slot_of);
    let mut days = DaysOfAPick::new(&shelf, "consolidation", &picked);
    let on = [(&e1, "hold"), (&e2, "hold"), (&e3, "h3"), (&e4, "h4")];
    days.until(2, &on, &["h3", "h4", "hold"]).await;
    read_in_2160p(&shelf).await;
    let on = [&e1, &e2, &e3, &e4].map(|slot| (slot, "hpack"));
    days.until(22, &on, &["hold", "hpack"]).await;
    assert_eq!(days.days_of_adds(), [3]);
}

/// A film, an episode alone and a pack of two in `quality`, held as `hold` and picked for each
/// slot, each with a 1080p BluRay release on offer as `hnew`.
async fn picked_as_each(quality: QualitySummary) -> Vec<(Shelf, Vec<String>)> {
    let held = |episodes: &[(u32, u32)]| {
        let files = episodes.iter().map(|&e| (e, quality.clone(), english()));
        vec![Shelf::episodes(&files.collect::<Vec<_>>())]
    };
    let single_of = |wanted| vec![offer(wanted, "hnew", "1080p.BluRay", english())];
    let pack = pack_offer("hnew", "1080p.BluRay", &in_english_pack(&[E1, E2]));
    let shelves = vec![
        (
            Shelf::film(quality.clone(), english(), single_of(FILM_WANTED)).await,
            vec![movie_slot(SET_FILM)],
        ),
        (
            Shelf::with_slots(held(&[E1]), single_of(episode_wanted(E1))).await,
            vec![slot_of(E1)],
        ),
        (
            Shelf::with_slots(held(&[E1, E2]), vec![pack]).await,
            vec![slot_of(E1), slot_of(E2)],
        ),
    ];
    for (shelf, slots) in &shelves {
        for slot in slots {
            older_pick(&shelf.app.store, slot.clone(), "hold", &[]).await;
        }
    }
    shelves
}

/// Rules 20 and 22: the debrid service does not delete the picked copy a swap replaced, one of a
/// ruled-out kind or one with fewer points. The release found ranks above it and keeps the slots,
/// and the next scan deletes the picked copy as the duplicate.
#[tokio::test]
async fn a_pick_whose_delete_fails_once_goes_with_the_next_scan() {
    let mut shelves = picked_as_each(q2160_bluray()).await;
    shelves.extend(picked_as_each(q1080_web()).await);
    for (shelf, picked) in shelves {
        shelf.fail_deletes.lock().unwrap().insert("hold".into(), 1);
        let mut days = DaysOfAPick::new(&shelf, &picked.join(" and "), &picked);
        let on: Vec<_> = picked.iter().map(|slot| (slot, "hnew")).collect();
        days.until(20, &on, &["hnew"]).await;
        assert_eq!(days.days_of_adds(), [1], "{picked:?}");
    }
}

/// A delete that never works costs one add in all, and the release found keeps the slots.
#[tokio::test]
async fn a_pick_that_can_never_be_deleted_costs_one_add() {
    let mut shelves = picked_as_each(q2160_bluray()).await;
    shelves.extend(picked_as_each(q1080_web()).await);
    for (shelf, picked) in shelves {
        let hold = "hold".to_string();
        shelf.fail_deletes.lock().unwrap().insert(hold, usize::MAX);
        let mut days = DaysOfAPick::new(&shelf, &picked.join(" and "), &picked);
        let on: Vec<_> = picked.iter().map(|slot| (slot, "hnew")).collect();
        days.until(22, &on, &["hnew", "hold"]).await;
        assert_eq!(days.days_of_adds(), [1], "{picked:?}");
    }
}

/// The same where a consolidation gathers two picked singles and neither is deleted.
#[tokio::test]
async fn a_consolidation_of_picks_on_never_whose_deletes_fail_is_made_once() {
    for times in [1, usize::MAX] {
        let copies = vec![
            single("hold", E1, q2160_bluray(), english()),
            single("hold2", E2, q2160_bluray(), english()),
        ];
        let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
        let picked = [slot_of(E1)];
        let shelf = picked_shelf(copies, vec![pack], &picked).await;
        older_pick(&shelf.app.store, slot_of(E2), "hold2", &[]).await;
        shelf.airs(&[E1, E2]);
        for hash in ["hold", "hold2"] {
            shelf
                .fail_deletes
                .lock()
                .unwrap()
                .insert(hash.into(), times);
        }
        let mut days = DaysOfAPick::new(&shelf, &format!("{times} times"), &picked);
        let (e1, e2) = (slot_of(E1), slot_of(E2));
        let gathered = [(&e1, "hpack"), (&e2, "hpack")];
        let holds: &[&str] = if times == 1 {
            &["hpack"]
        } else {
            &["hold", "hold2", "hpack"]
        };
        days.until(22, &gathered, holds).await;
        assert_eq!(days.days_of_adds(), [1], "{times} times");
    }
}

/// A pack found that replaced a picked pack at 2160p whose delete failed is added once, and not
/// again to gather the season.
#[tokio::test]
async fn a_pack_that_left_a_pick_on_never_behind_is_added_once() {
    // The third episode is a little better in its single, by less than the step.
    let third = QualitySummary {
        picture: Some(crate::points::Picture::Hdr10),
        ..hevc(q1080_bluray())
    };
    let copies = vec![
        Shelf::episodes(&[E1, E2].map(|e| (e, q2160_bluray(), english()))),
        single("h3", E3, third, english()),
    ];
    let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2, E3]));
    let picked = [E1, E2].map(slot_of);
    let shelf = picked_shelf(copies, vec![pack], &picked).await;
    rule_out(&shelf, |p| p.hdr10.points = 10).await;
    shelf.airs(&[E1, E2, E3]);
    shelf.fail_deletes.lock().unwrap().insert("hold".into(), 1);
    let mut days = DaysOfAPick::new(&shelf, "the season", &picked);
    while days.day < 20 {
        days.next().await;
        for slot in &picked {
            let serves = shelf.serves(slot.clone()).await;
            assert_eq!(serves, "hpack", "day {}: {slot}", days.day);
        }
        assert!(!shelf.holds().await.contains(&"hold".to_string()));
    }
    assert_eq!(days.days_of_adds(), [1]);
}

/// Rules 12 and 22: an episode of a picked pack at 2160p, on "Never", goes to a single for good.
/// On the first day that is the allowed single beside the pack, which takes the slot as a release
/// turns up, and on the second the release upgrades that single. The pack stays for its other
/// episode, which nothing on offer holds.
#[tokio::test]
async fn a_picked_pack_on_never_loses_an_episode_to_a_single_for_good() {
    let held = [E1, E2].map(|e| (e, q2160_bluray(), reading(&["eng"], &[])));
    let copies = vec![
        Shelf::episodes(&held),
        single("hweb", E1, q1080_web(), english()),
    ];
    let new = offer(episode_wanted(E1), "hnew", "1080p.BluRay", english());
    let picked = [E1, E2].map(slot_of);
    let shelf = picked_shelf(copies, vec![new], &picked).await;
    let mut days = DaysOfAPick::new(&shelf, "a single", &picked);
    let on = [(&picked[0], "hweb"), (&picked[1], "hold")];
    days.until(1, &on, &["hold", "hweb"]).await;
    let on = [(&picked[0], "hnew"), (&picked[1], "hold")];
    days.until(22, &on, &["hnew", "hold"]).await;
    assert_eq!(days.days_of_adds(), [2]);
}

/// Rules 19 and 22: a single plays the first episode of a picked pack at 2160p, on "Never", which
/// waits to be read and stays for the second. Once it is read, dedup leaves the single, which
/// keeps its slot.
#[tokio::test]
async fn a_single_beside_a_picked_pack_on_never_stays_once_the_pack_is_read() {
    let copies = vec![
        Shelf::episodes(&[E1, E2].map(|e| (e, q2160_bluray(), english()))),
        single("hnew", E1, q1080_bluray(), english()),
    ];
    let new = offer(episode_wanted(E1), "hnew", "1080p.BluRay", english());
    let picked = [E1, E2].map(slot_of);
    let shelf = picked_shelf(copies, vec![new], &picked).await;
    let store = &shelf.app.store;
    for episode in [E1, E2] {
        read_before_the_picture(store, "hold", &Shelf::old_path(episode));
    }
    let of_the_single = SelectionEntry {
        hash: "hnew".into(),
        file_path: "hnew/S.S01E01.mkv".into(),
    };
    store
        .put_selection(slot_of(E1), of_the_single)
        .await
        .unwrap();
    let mut days = DaysOfAPick::new(&shelf, "read later", &picked);
    let on = [(&picked[0], "hnew"), (&picked[1], "hold")];
    days.until(2, &on, &["hnew", "hold"]).await;
    read_in_2160p(&shelf).await;
    days.until(22, &on, &["hnew", "hold"]).await;
    assert!(days.days_of_adds().is_empty());
}

/// Rule 20 of the releases design: an episode upgraded out of a picked pack that stays for another
/// one keeps its upgrade, whatever the pack is ranked and whether the build before marked the pick.
#[tokio::test]
async fn an_episode_upgraded_out_of_a_picked_pack_keeps_its_upgrade() {
    for (case, first, (points, never), older) in [
        ("a lesser source", q1080_web(), (3000, false), false),
        ("a lesser source", q1080_web(), (3000, false), true),
        ("a lesser resolution", q720_web(), (3000, false), false),
        ("never 2160p", q2160_bluray(), (3000, true), false),
        ("never 2160p", q2160_bluray(), (3000, true), true),
        ("2160p at 900", q2160_bluray(), (900, false), false),
    ] {
        let case = format!("{case}, picked in the build before: {older}");
        let held = Shelf::episodes(&[(E1, first, english()), (E2, q1080_remux(), english())]);
        let new = offer(episode_wanted(E1), "hnew", "1080p.BluRay", english());
        let shelf = Shelf::with_slots(vec![held], vec![new]).await;
        let picked = [E1, E2].map(slot_of);
        for slot in &picked {
            let store = &shelf.app.store;
            match older {
                true => older_pick(store, slot.clone(), "hold", &[]).await,
                false => pick(store, slot.clone(), "hold", &[]).await,
            }
        }
        rule_out(&shelf, |p| {
            (p.p2160.points, p.p2160.never) = (points, never);
        })
        .await;
        let mut days = DaysOfAPick::new(&shelf, &case, &picked);
        let on = [(&picked[0], "hnew"), (&picked[1], "hold")];
        days.until(20, &on, &["hnew", "hold"]).await;
        assert_eq!(days.days_of_adds(), [1], "{case}");
    }
}

/// Rule 20 of the releases design: an episode upgraded out of a picked pack that stays for another
/// one keeps its upgrade in another debrid account too, whichever of the two torrents arrives there
/// first. The pick for that episode is over, and the one for the other goes with the move.
#[tokio::test]
async fn a_move_to_another_account_leaves_an_upgrade_over_a_pick_that_is_over() {
    for pack_first in [true, false] {
        let copies = vec![
            Shelf::episodes(&[E1, E2].map(|e| (e, q1080_web(), english()))),
            single("hnew", E1, q1080_bluray(), english()),
        ];
        let shelf = picked_shelf(copies, vec![], &[E1, E2].map(slot_of)).await;
        let store = &shelf.app.store;
        // The upgrade took the slot, which ended the pick of the episode.
        let upgrade = SelectionEntry {
            hash: "hnew".into(),
            file_path: "hnew/S.S01E01.mkv".into(),
        };
        store.put_selection(slot_of(E1), upgrade).await.unwrap();
        let records = store.all_torrents().await;
        store
            .begin_account_move(Default::default(), &Default::default())
            .await
            .unwrap();
        let mut arriving = ["hnew", "hold"];
        if pack_first {
            arriving.reverse();
        }
        for hash in arriving {
            let (_, record) = records.iter().find(|(h, _)| h == hash).unwrap();
            arrives(store, hash, record).await;
        }
        for day in 1..=3 {
            shelf.day().await;
            let case = format!("the pack first: {pack_first}, day {day}");
            assert_eq!(shelf.holds().await, ["hnew", "hold"], "{case}");
            assert_eq!(shelf.serves(slot_of(E1)).await, "hnew", "{case}");
            let live = store.try_live_slot_picks().await.unwrap();
            assert_eq!(live.keys().collect::<Vec<_>>(), [&slot_of(E2)], "{case}");
        }
    }
}

/// `hold` is picked for each of `slots`.
async fn picked_within(shelf: &Shelf, slots: &[String]) {
    for slot in slots {
        let mark = crate::selection::fixtures::mark("hold");
        let marks = vec![(slot.clone(), mark)];
        shelf.app.store.put_slot_picks(marks).await.unwrap();
    }
}

/// Rule 20: a pick is over once DMM upgraded its episode, also when the upgrade leaves the
/// account and the picked pack plays the episode again. A better copy somebody adds by hand then
/// stays and plays.
#[tokio::test]
async fn a_pick_costs_no_copy_added_after_its_upgrade_is_gone() {
    let copies = vec![
        Shelf::episodes(&[E1, E2].map(|e| (e, q1080_web(), english()))),
        single("hremux", E1, q1080_remux(), english()),
    ];
    let new = offer(episode_wanted(E1), "hnew", "1080p.BluRay", english());
    let picked = [E1, E2].map(slot_of);
    let shelf = Shelf::new(copies, vec![new]).await;
    let store = &shelf.app.store;
    // Its torrent is known to the mock account from the start and comes later.
    let remux = store.get_torrent("hremux".into()).await.unwrap();
    store.forget_torrent("hremux".into()).await.unwrap();
    let hold = store.get_torrent("hold".into()).await.unwrap();
    arrives(store, "hold", &hold).await;
    picked_within(&shelf, &picked).await;
    let mut days = DaysOfAPick::new(&shelf, "upgraded", &picked[1..]);
    let on = [(&picked[0], "hnew"), (&picked[1], "hold")];
    days.until(2, &on, &["hnew", "hold"]).await;

    shelf.deleted.lock().unwrap().push("hnew".into());
    store.forget_torrent("hnew".into()).await.unwrap();
    shelf.scan().await;
    assert_eq!(shelf.holds().await, ["hold"]);
    store.put_torrent("hremux".into(), remux).await.unwrap();
    for scan in 1..=3 {
        shelf.scan().await;
        assert_eq!(shelf.holds().await, ["hold", "hremux"], "scan {scan}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hremux", "scan {scan}");
    }
}

/// Rule 20: the same pick, whose episode plays from a better file of a torrent that stays for
/// another one. An admin gives WEB more points for three days, in which the picked file plays,
/// and then the old number back: the better file plays again that day.
#[tokio::test]
async fn a_pick_does_not_hold_what_other_points_gave_it_back() {
    let (_, other, reads) = Shelf::episodes(&[E1, E3].map(|e| (e, q1080_bluray(), english())));
    let copies = vec![
        Shelf::episodes(&[E1, E2].map(|e| (e, q1080_web(), english()))),
        ("hother", other, reads),
    ];
    let picked = [E1, E2].map(slot_of);
    let shelf = Shelf::with_slots(copies, vec![]).await;
    picked_within(&shelf, &picked).await;
    let of_the_other = SelectionEntry {
        hash: "hother".into(),
        file_path: Shelf::old_path(E1),
    };
    let store = &shelf.app.store;
    store
        .put_selection(slot_of(E1), of_the_other)
        .await
        .unwrap();
    for (web, days, plays) in [(30, 2, "hother"), (90, 3, "hold"), (30, 3, "hother")] {
        rule_out(&shelf, |p| p.web.points = web).await;
        for day in 1..=days {
            shelf.day().await;
            let case = format!("WEB at {web}, day {day}");
            assert_eq!(shelf.serves(slot_of(E1)).await, plays, "{case}");
            assert_eq!(shelf.holds().await, ["hold", "hother"], "{case}");
        }
    }
}

/// Rule 22: in another debrid account a copy arrives before the picked pack at 2160p, on "Never",
/// and takes the slot of its episode. It keeps that once the pack is there, and the pick is live
/// for the pack's other episode alone.
#[tokio::test]
async fn a_copy_that_arrives_before_a_pick_on_never_keeps_its_slot_in_another_account() {
    let copies = vec![
        Shelf::episodes(&[E1, E2].map(|e| (e, q2160_bluray(), english()))),
        single("hother", E1, q1080_web(), english()),
    ];
    let picked = [E1, E2].map(slot_of);
    let shelf = picked_shelf(copies, vec![], &picked).await;
    let store = &shelf.app.store;
    let records = store.all_torrents().await;
    let waiting = ["hold", "hother"].map(|hash| crate::account_move::MoveItem {
        hash: hash.into(),
        ..Default::default()
    });
    let state = crate::account_move::MoveState {
        waiting: waiting.to_vec(),
        ..Default::default()
    };
    store
        .begin_account_move(state, &Default::default())
        .await
        .unwrap();
    for hash in ["hother", "hold"] {
        let (_, record) = records.iter().find(|(h, _)| h == hash).unwrap();
        arrives(store, hash, record).await;
        shelf.scan().await;
    }
    for (slot, on) in picked.iter().zip(["hother", "hold"]) {
        assert_eq!(shelf.serves(slot.clone()).await, on, "{slot}");
    }
    let live = store.try_live_slot_picks().await.unwrap();
    assert_eq!(live.keys().collect::<Vec<_>>(), [&picked[1]]);
}

/// Ruling 132: a picked pack whose file of the picked episode is at 2160p, on "Never", is
/// replaced there though it then stays for another episode, which a copy without subtitles plays
/// and the file of the pack found cannot. An allowed copy was in hand, and rule 22 has the other
/// serve only where none can. The points of 2160p make no difference.
#[tokio::test]
async fn a_picked_pack_on_never_is_replaced_though_it_stays_for_another_episode() {
    let no_subtitles = || reading(&["eng"], &[]);
    for second in [russian(), no_subtitles()] {
        for points in [3000, 900] {
            let case = format!("{second:?}, 2160p at {points}");
            let held = Shelf::episodes(&[
                (E1, q2160_bluray(), english()),
                (E2, q1080_web(), english()),
            ]);
            let copy = single("hsingle", E2, q1080_remux(), no_subtitles());
            let files = [
                (E1, Some(english())),
                (E2, Some(second.clone())),
                (E4, Some(english())),
            ];
            let pack = pack_offer("hpack", "1080p.BluRay", &files);
            let picked = [slot_of(E1)];
            let shelf = picked_shelf(vec![copy, held], vec![pack], &picked).await;
            rule_out(&shelf, |p| p.p2160.points = points).await;
            let mut days = DaysOfAPick::new(&shelf, &case, &picked);
            let on = [(&picked[0], "hpack"), (&slot_of(E2), "hsingle")];
            days.until(9, &on, &["hold", "hpack", "hsingle"]).await;
            assert_eq!(days.days_of_adds(), [1], "{case}");
        }
    }
}

/// Ruling AJ: a picked pack added by hand, one file of which is read with the wrong sound while
/// the pack found is checked, stays only for the day an admin has to keep that file. Its episode
/// at 2160p, on "Never", has gone to the pack found by then, which is added once.
#[tokio::test]
async fn a_reason_that_passes_keeps_a_picked_pack_for_a_day() {
    let held = Shelf::episodes(&[
        (E1, q2160_bluray(), english()),
        (E2, q1080_web(), english()),
    ]);
    let copy = single("hsingle", E2, q1080_remux(), english());
    let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
    let shelf = picked_shelf(vec![copy, held], vec![pack], &[slot_of(E1)]).await;
    let store = &shelf.app.store;
    let second = Shelf::old_path(E2);
    let in_russian = Meanwhile::AFileIsNewlyRead("hold", second.clone(), russian().tracks);
    shelf.prober.meanwhile(store, in_russian);
    for day in 1..=2 {
        shelf.day().await;
        assert_eq!(shelf.added(), ["hpack"], "day {day}");
        assert_eq!(shelf.serves(slot_of(E1)).await, "hpack", "day {day}");
        let held = shelf.holds().await;
        assert_eq!(held, ["hold", "hpack", "hsingle"], "day {day}");
    }
    days_pass_in_memory(&shelf.app, 1);
    let row = format!(
        r#"{{"at":{},"bytes":8000000000,"tracks":[{{"kind":"Audio","language":"rus"}},{{"kind":"Subtitle","language":"eng"}}],"video":{{"width":0,"height":0}}}}"#,
        now_secs() - DAY
    );
    store.put_raw_row("file_languages", &format!("hold|{second}"), row.as_bytes());
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"], "a day later");
    assert_eq!(shelf.holds().await, ["hpack", "hsingle"]);
}

/// The same for lists that cannot be read when the swap is judged: it deletes nothing, and the
/// next scan that can read them does.
#[tokio::test]
async fn lists_that_cannot_be_read_keep_a_picked_pack_for_a_day() {
    let held = Shelf::episodes(&[E1, E2].map(|e| (e, q2160_bluray(), english())));
    let pack = pack_offer("hpack", "1080p.BluRay", &in_english_pack(&[E1, E2]));
    let picked = [E1, E2].map(slot_of);
    let shelf = picked_shelf(vec![held], vec![pack], &picked).await;
    let store = &shelf.app.store;
    let unreadable = Meanwhile::TheListsCannotBeRead;
    shelf.prober.meanwhile(store, unreadable);
    shelf.pass().await;
    assert_eq!(shelf.holds().await, ["hold", "hpack"]);
    for slot in &picked {
        assert_eq!(shelf.serves(slot.clone()).await, "hpack", "{slot}");
    }
    store.make_json_table_readable("watchlist");
    shelf.scan().await;
    assert_eq!(shelf.holds().await, ["hpack"]);
    shelf.day().await;
    assert_eq!(shelf.added(), ["hpack"]);
}

/// A pack found that dedup would have deleted beside one pack is passed over for that pack
/// alone. The same week it still replaces another pack of the season, or gathers its singles.
#[tokio::test]
async fn a_pack_found_that_was_dropped_for_one_pack_is_still_taken_for_another() {
    for gathers in [false, true] {
        let held = Shelf::episodes(&[
            (E1, q2160_bluray(), english()),
            (E2, q1080_web(), english()),
        ]);
        let mut copies = vec![single("hsingle", E2, q1080_remux(), english()), held];
        let others = if gathers {
            vec![
                single("h3", E3, q720_web(), english()),
                single("h4", E4, q720_web(), english()),
            ]
        } else {
            let files = [E3, E4].map(|e| (e, q720_web(), english()));
            let (_, record, reads) = Shelf::episodes(&files);
            vec![("hother", record, reads)]
        };
        copies.extend(others.clone());
        let files = in_english_pack(&[E1, E2, E3, E4]);
        let pack = || pack_offer("hpack", "1080p.BluRay", &files);
        let of_the_third = Offer {
            wanted: episode_wanted(E3),
            ..pack()
        };
        let picked = [slot_of(E1)];
        let shelf = picked_shelf(copies, vec![pack(), of_the_third], &picked).await;
        let store = &shelf.app.store;
        let show = (MediaType::Show, SHOW_TMDB);
        let in_its_place = FoundFor::PackInPlaceOf("hold".into());
        let engine = &shelf.app.engine;
        engine.note_undone_upgrade(&show, in_its_place, "hpack");
        // The others come once the pack found has been passed over.
        for (hash, ..) in &others {
            store.forget_torrent(hash.to_string()).await.unwrap();
        }
        shelf.pass().await;
        assert!(shelf.added().is_empty(), "gathers {gathers}");
        for (hash, record, _) in &others {
            arrives(store, hash, record).await;
        }
        shelf.airs(&[E1, E2, E3, E4]);
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hpack"], "gathers {gathers}");
        assert_eq!(shelf.serves(slot_of(E3)).await, "hpack", "{gathers}");
        assert_eq!(shelf.serves(slot_of(E4)).await, "hpack", "{gathers}");
    }
}

/// Rules 25 and 26: a file of a ruled-out kind in a pack added by hand whose episodes have no
/// slot is replaced where the kind is a resolution too.
#[tokio::test]
async fn an_episode_on_never_of_a_hand_added_pack_is_replaced() {
    let held = Shelf::episodes(&[
        (E1, q2160_bluray(), english()),
        (E2, q1080_web(), english()),
    ]);
    let offers = english_singles(&[E1, E2], "1080p.WEB-DL");
    let shelf = Shelf::new(vec![held], offers).await;
    rule_out(&shelf, |p| p.p2160.never = true).await;
    shelf.day().await;
    assert_eq!(shelf.added(), ["hnew1"]);
    assert_eq!(shelf.serves(slot_of(E1)).await, "hnew1");
    the_next_day_changes_nothing(&shelf, &[E1, E2], "no slot").await;
}

/// Rules 24 and 40: a pack of a resolution on "Never" that a swap could not delete,
/// since it holds a file DMM could not place or a film that is kept, has no pack staged in its
/// place, which would leave it there and be staged again every day. Its episodes go one by one.
#[tokio::test]
async fn a_pack_on_never_that_cannot_be_deleted_never_stages_a_pack() {
    let episodes = [E1, E2];
    let beside = |file, title: Option<_>| {
        let (hash, mut record, mut reads) =
            Shelf::episodes(&episodes.map(|e| (e, q2160_bluray(), english())));
        if let Files::Read(files) = &mut record.files {
            files.push(file);
        }
        record.titles.extend(title);
        reads.push(english());
        (hash, record, reads)
    };
    let unplaced = crate::torrents::fixtures::unplaced("extras.mkv", 1_000);
    let film = film_file_of("M.2020.1080p.WEB-DL.mkv", SET_FILM, q1080_web());
    for (case, held) in [
        ("a file with no place", beside(unplaced, None)),
        ("a film", beside(film, Some(the_film(SET_FILM)))),
    ] {
        let mut offers = vec![pack_offer(
            "hpack",
            "1080p.WEB-DL",
            &in_english_pack(&episodes),
        )];
        offers.extend(english_singles(&episodes, "1080p.WEB-DL"));
        let shelf = Shelf::with_slots(vec![held], offers).await;
        rule_out(&shelf, |p| p.p2160.never = true).await;
        for day in 1..=3 {
            shelf.day().await;
            let mut added = shelf.added();
            added.sort();
            assert_eq!(added, ["hnew1", "hnew2"], "{case}, day {day}");
            assert_eq!(shelf.holds().await, ["hnew1", "hnew2", "hold"], "{case}");
        }
    }
}

/// Ruling AH: a keep of a copy whose record is gone ends, when another release is picked for
/// one of its episodes, by the slots it stored, so the copy, once back, does not take that slot
/// from the pick, and the keep still holds its file's other episode.
#[tokio::test]
async fn a_kept_copy_with_no_record_does_not_take_back_a_slot_picked_meanwhile() {
    const DOUBLE: &str = "old/S01E01E02.mkv";
    let (e1, e2) = (
        crate::store::episode_slot(SHOW_TMDB, 1, 1),
        crate::store::episode_slot(SHOW_TMDB, 1, 2),
    );
    let hold = crate::torrents::fixtures::added_directly(
        vec![the_show()],
        vec![crate::torrents::fixtures::episode_file(
            DOUBLE,
            8_000_000_000,
            SHOW_TMDB,
            &[(1, 1), (1, 2)],
        )],
    );
    let pick = crate::torrents::fixtures::fetched(
        &the_show(),
        vec![the_show()],
        vec![crate::torrents::fixtures::episode_file(
            "new/S01E01.mkv",
            8_000_000_000,
            SHOW_TMDB,
            &[(1, 1)],
        )],
    );
    let shelf = Shelf::with_slots(
        vec![
            ("hold", hold, vec![russian()]),
            ("hpick", pick, vec![english()]),
        ],
        vec![],
    )
    .await;
    let store = &shelf.app.store;
    let admin = crate::ui::test_support::person(store, "Ada", crate::users::Role::Admin).await;
    let paths = [DOUBLE.to_string()];
    let kept = crate::languages::keep(&shelf.app, "hold", &paths, &admin, 1).await;
    assert_eq!(kept.unwrap(), crate::languages::KeepAnswer::Kept);
    assert_eq!(shelf.serves(e1.clone()).await, "hold");

    // The copy's record goes, and another release is picked for its first episode.
    let record = store.get_torrent("hold".into()).await.unwrap();
    store.forget_torrent("hold".into()).await.unwrap();
    let swapped = swap_in_pick(
        &shelf.app,
        &shelf.app.config.get(),
        (MediaType::Show, SHOW_TMDB),
        "hpick",
        &[(e1.clone(), "new/S01E01.mkv".to_string())],
        vec![(e1.clone(), crate::selection::fixtures::mark("hpick"))],
        true,
    )
    .await;
    assert!(swapped.is_ok(), "{:?}", swapped.err());
    let keeps = store.try_all_keeps().await.unwrap();
    let row = keeps["hold"][DOUBLE].clone().unwrap();
    assert_eq!(row.ended_for, std::slice::from_ref(&e1));

    // The copy comes back, and serves its second episode.
    store.put_torrent("hold".into(), record).await.unwrap();
    let entry = SelectionEntry {
        hash: "hold".into(),
        file_path: DOUBLE.into(),
    };
    store.put_selection(e2.clone(), entry).await.unwrap();
    shelf.scan().await;
    assert_eq!(shelf.serves(e1).await, "hpick");
    assert_eq!(shelf.serves(e2).await, "hold");
    assert!(shelf.deleted.lock().unwrap().is_empty());
}

/// An admin's pick still goes through in the day after a language setting or the points changed.
#[tokio::test]
async fn a_pick_is_staged_in_the_day_after_a_language_setting_changed() {
    let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::film(q1080_remux(), russian(), vec![new]).await;
    let store = &shelf.app.store;
    languages_changed(store, 60).await;
    points_changed(store, 60).await;
    pick_request(store, "hnew", crate::picking::PickState::Checking).await;
    let requests = store.try_pick_requests().await.unwrap();
    let cand = release::parse(&shelf.offers.found[0].1);
    let areq = AcquireRequest {
        imdb_id: "tt0027205".into(),
        ..movie_req()
    };
    let config = shelf.app.config.get();
    let staged = stage_pick(
        &shelf.app,
        &config,
        &requests[0],
        &areq,
        &cand,
        release::Holds::Film,
    )
    .await;
    assert!(staged.is_ok(), "{:?}", staged.err());
    assert_eq!(shelf.added(), ["hnew"]);
}

/// With a live pick, the swap replaces the copies no better than the pick and every copy with
/// the wrong sound, one above the pick too.
#[tokio::test]
async fn a_swap_past_a_pick_replaces_a_better_copy_with_the_wrong_sound() {
    let copy = |path: &str, quality: QualitySummary| {
        let file = film_file_of(path, SET_FILM, quality);
        crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![file])
    };
    let copies = vec![
        ("hpick", copy("pick.mkv", q720_web()), vec![english()]),
        ("hold", copy(OLD_FILM, q1080_remux()), vec![russian()]),
    ];
    let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    let mark = crate::selection::fixtures::mark("hpick");
    let store = &shelf.app.store;
    let picks = vec![(movie_slot(SET_FILM), mark)];
    store.put_slot_picks(picks).await.unwrap();
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hnew"]);
    assert_eq!(shelf.holds().await, ["hnew"]);
}

/// A ready 2160p WEB-DL release `hash` of the film 27205.
fn uhd_candidate(hash: &str) -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n4k".into(),
        description: "M.2020.2160p.WEB-DL.x265\nRD+".into(),
        info_hash: hash.into(),
        file_idx: Some(0),
        file_name: Some("M.2020.2160p.WEB-DL.mkv".into()),
    }
}

/// [`uhd_candidate`] `hash` staged.
fn uhd_info(hash: &str) -> TorrentInfo {
    staged_movie_info(hash, "M.2020.2160p.WEB-DL.mkv")
}

/// The upgrade of the film 27205 held as `hold` ([`hold_the_film`]), with `offered` on offer,
/// the add staging `staged`, under the configuration `configure` makes. Returns the outcome
/// and every release added.
async fn picked_film_upgrade(
    store: &Store,
    hold: &TitleCopy,
    offered: Vec<RawCandidate>,
    staged: TorrentInfo,
    configure: impl FnOnce(&mut Config),
) -> (Result<(), UpgradeSkip>, Vec<String>) {
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], staged)
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: offered,
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let mut config = (*app.config.get()).clone();
    configure(&mut config);
    app.config.set(config);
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

// ── picks ─────────────────────────────────────────────────────────────────────────────────

/// Rule 17: the upgrade engine never moves a picked slot to a release the admin passed over
/// for it, though the release is ready and better. Without the release passed over, it is
/// staged.
#[tokio::test]
async fn an_upgrade_never_takes_a_release_passed_over_for_the_slot() {
    for passed in [false, true] {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        let passed_over: &[&str] = if passed { &["h4k"] } else { &[] };
        pick(&store, movie_slot(27205), "hold", passed_over).await;
        let (res, added) = picked_film_upgrade(
            &store,
            &hold,
            vec![uhd_candidate("h4k")],
            uhd_info("h4k"),
            uhd_allowed,
        )
        .await;
        if passed {
            assert!(matches!(res, Err(UpgradeSkip::NoChange(_))), "{res:?}");
            assert!(added.is_empty(), "never staged: {added:?}");
            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hold"
            );
        } else {
            assert_eq!(added, ["h4k"]);
        }
    }
}

/// Rule 17: a new release better than the pick replaces it, and the release passed over
/// beside it is not taken. The swap writes the slot with no mark: the pick has ended (rule
/// 20).
#[tokio::test]
async fn a_new_release_better_than_the_pick_replaces_it() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    pick(&store, movie_slot(27205), "hold", &["h4k"]).await;
    let (res, added) = picked_film_upgrade(
        &store,
        &hold,
        vec![uhd_candidate("h4k"), uhd_candidate("hfresh")],
        uhd_info("hfresh"),
        uhd_allowed,
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(added, ["hfresh"]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hfresh"
    );
    assert!(
        store.stored_slot_picks().await.is_empty(),
        "the slot holds no mark"
    );
}

/// Rule 17: a release ranked below the pick when it was picked, so not passed over, that is
/// better now replaces it.
#[tokio::test]
async fn a_release_ranked_below_the_pick_that_is_better_now_replaces_it() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    pick(&store, movie_slot(27205), "hold", &["habove"]).await;
    let (res, added) = picked_film_upgrade(
        &store,
        &hold,
        vec![uhd_candidate("hbelow")],
        uhd_info("hbelow"),
        uhd_allowed,
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(added, ["hbelow"]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hbelow"
    );
}

/// Rules 17 and 29: a pick is judged against its own points, and nothing is staged over it
/// that dedup would remove once the pick ended. The film's 720p pick sits beside a copy in a
/// set that rule 40 keeps for the set's other film. With that copy at 2160p, the 1080p REMUX,
/// better than the pick and worse than the set's copy, would lose the slot to it once the swap
/// ended the pick: it is not staged, and the pick keeps its slot and its mark. With the set's
/// copy at 1080p WEB, below the REMUX, the REMUX is staged and the slot moves to it.
#[tokio::test]
async fn the_pick_is_judged_against_its_own_score() {
    for (kept_copy, staged) in [(q2160_remux(), false), (q1080_web(), true)] {
        let store = mem_store().await;
        put_set_info(&store, &["Set/M.2020.mkv", "Set/N.2021.mkv"]).await;
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
            set_files(kept_copy, q1080_remux()),
        );
        let single = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![film_file_of("M.2020.720p.WEB.mkv", SET_FILM, q720_web())],
        );
        list_movie(&store, OTHER_FILM).await;
        let (app, _, deleted) = pass_over(&store, vec![("hset", set), ("hpick", single)]).await;
        assert_eq!(set_film_slot(&store).await, "hpick");
        pick(&store, movie_slot(SET_FILM), "hpick", &[]).await;
        let mut config = (*app.config.get()).clone();
        uhd_allowed(&mut config);
        app.config.set(config);

        run_upgrade_once(&app).await;

        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "staged: {staged}: the set stays for its other film"
        );
        if staged {
            assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        } else {
            assert_eq!(
                set_film_slot(&store).await,
                "hpick",
                "the pick keeps its slot"
            );
            assert!(
                store.get_torrent("hnew".into()).await.is_none(),
                "the REMUX is not adopted"
            );
            assert!(
                deleted.lock().unwrap().is_empty(),
                "nothing is staged and rolled back: {:?}",
                deleted.lock().unwrap()
            );
            assert_eq!(
                store
                    .stored_slot_picks()
                    .await
                    .into_keys()
                    .collect::<Vec<_>>(),
                [movie_slot(SET_FILM)],
                "the mark stays"
            );
        }
    }
}

/// Cache the file list of the set's torrent `t-hset` as showing `paths`, each an 8 GB file
/// selected.
async fn put_set_info(store: &Store, paths: &[&str]) {
    let files = paths
        .iter()
        .zip(0u32..)
        .map(|(path, id)| TorrentFile {
            id,
            path: path.to_string(),
            bytes: 8_000_000_000,
            selected: 1,
        })
        .collect();
    store
        .put_infos(vec![(
            "t-hset".into(),
            TorrentInfo {
                id: "t-hset".into(),
                hash: "hset".into(),
                status: "downloaded".into(),
                files,
                ..Default::default()
            },
        )])
        .await
        .unwrap();
}

/// Ruling 15 of the releases plan: a copy above the pick counts against a release only while
/// dedup would count it as serving (`tasks::serving_torrents`). The set's 2160p copy beside
/// the film's 720p pick, whose cached file list shows no video, or that has none at all, serves
/// nothing, so dedup would not weigh the new copy against it: the 1080p REMUX is staged and
/// the slot moves to it.
#[tokio::test]
async fn a_copy_above_the_pick_that_cannot_be_served_does_not_hold_back_an_upgrade() {
    for files in [Some(&["Set/readme.txt"][..]), None] {
        let store = mem_store().await;
        if let Some(paths) = files {
            put_set_info(&store, paths).await;
        }
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
            set_files(q2160_remux(), q1080_remux()),
        );
        let single = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![film_file_of("M.2020.720p.WEB.mkv", SET_FILM, q720_web())],
        );
        list_movie(&store, OTHER_FILM).await;
        let (app, _, _) = pass_over(&store, vec![("hset", set), ("hpick", single)]).await;
        pick(&store, movie_slot(SET_FILM), "hpick", &[]).await;
        let mut config = (*app.config.get()).clone();
        uhd_allowed(&mut config);
        app.config.set(config);

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "file list: {files:?}");
    }
}

/// Ruling 15 of the releases plan: a copy above the pick that the instant repair hides serves
/// nothing in dedup, so it holds back no upgrade, even with a cached file list that shows both
/// films. Shown, the same copy holds the REMUX back (`the_pick_is_judged_against_its_own_score`).
#[tokio::test]
async fn a_copy_above_the_pick_hidden_by_repair_does_not_hold_back_an_upgrade() {
    for hidden in [false, true] {
        let store = mem_store().await;
        put_set_info(&store, &["Set/M.2020.mkv", "Set/N.2021.mkv"]).await;
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
            set_files(q2160_remux(), q1080_remux()),
        );
        let single = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![film_file_of("M.2020.720p.WEB.mkv", SET_FILM, q720_web())],
        );
        list_movie(&store, OTHER_FILM).await;
        let (app, _, _) = pass_over(&store, vec![("hset", set), ("hpick", single)]).await;
        pick(&store, movie_slot(SET_FILM), "hpick", &[]).await;
        let mut config = (*app.config.get()).clone();
        uhd_allowed(&mut config);
        app.config.set(config);
        if hidden {
            app.repair_manager.mark_broken("t-hset").await;
        }

        run_upgrade_once(&app).await;

        let expected = if hidden { "hnew" } else { "hpick" };
        assert_eq!(set_film_slot(&store).await, expected, "hidden: {hidden}");
    }
}

/// While the cached file lists cannot be read no release is staged, and the pick keeps its slot.
/// Once they are read, the set's 2160p copy, whose file list shows no video, does not hold the
/// REMUX back (ruling 15 of the releases plan).
#[tokio::test]
async fn no_pick_is_replaced_while_the_file_lists_cannot_be_read() {
    for unreadable in [false, true] {
        let store = mem_store().await;
        put_set_info(&store, &["Set/readme.txt"]).await;
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
            set_files(q2160_remux(), q1080_remux()),
        );
        let single = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![film_file_of("M.2020.720p.WEB.mkv", SET_FILM, q720_web())],
        );
        list_movie(&store, OTHER_FILM).await;
        let (app, _, _) = pass_over(&store, vec![("hset", set), ("hpick", single)]).await;
        pick(&store, movie_slot(SET_FILM), "hpick", &[]).await;
        let mut config = (*app.config.get()).clone();
        uhd_allowed(&mut config);
        app.config.set(config);
        if unreadable {
            store.make_json_table_unreadable("torrent_infos");
        }

        run_upgrade_once(&app).await;

        let expected = if unreadable { "hpick" } else { "hnew" };
        assert_eq!(
            set_film_slot(&store).await,
            expected,
            "unreadable: {unreadable}"
        );
    }
}

/// Rules 12 and 26 of the points design: a 2160p pick stays for its points while 2160p is off
/// "Never". With 2160p on it a 1080p release is staged, but not one the admin passed over.
#[tokio::test]
async fn a_2160p_pick_stays_for_its_points_while_2160p_is_allowed() {
    for (never, passed) in [(false, false), (true, false), (true, true)] {
        let store = mem_store().await;
        let mut hold = hold_the_film(&store).await;
        hold.quality = Some(q2160_remux());
        store.put_read("hold".into(), hold.clone()).await.unwrap();
        let passed_over: &[&str] = if passed { &["hnew"] } else { &[] };
        pick(&store, movie_slot(27205), "hold", passed_over).await;
        let (_, added) = picked_film_upgrade(
            &store,
            &hold,
            vec![remux_candidate()],
            remux_info(),
            |config| {
                config.acquisition.prefs.points.p2160.never = never;
            },
        )
        .await;
        let staged = never && !passed;
        if staged {
            assert_eq!(added, ["hnew"], "never: {never}, passed over: {passed}");
        } else {
            assert!(
                added.is_empty(),
                "never: {never}, passed over: {passed}: {added:?}"
            );
            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hold"
            );
        }
    }
}

/// Put 2160p and 1440p on "Never", as they are in the starting points.
fn uhd_on_never(config: &mut Config) {
    let points = &mut config.acquisition.prefs.points;
    points.turn_limit(crate::config::MaxResolution::P1080);
}

/// The film 27205 held as `hold`, a 2160p REMUX copy an admin picked.
async fn a_picked_2160p_film(store: &Store, passed_over: &[&str]) -> TitleCopy {
    let mut hold = hold_the_film(store).await;
    hold.quality = Some(q2160_remux());
    store.put_read("hold".into(), hold.clone()).await.unwrap();
    older_pick(store, movie_slot(27205), "hold", passed_over).await;
    hold
}

// ── picks of a resolution on "Never" ──────────────────────────────────────────────────────

/// Rules 12 and 22 of the points design: a picked copy of a resolution on "Never" is replaced by
/// a ready allowed release that passes its checks, though 2160p has more points, and pruned; the
/// mark ends with the swap. For a film, a single episode, and a season pack picked for every
/// slot.
#[tokio::test]
async fn the_upgrade_replaces_a_pick_on_never_whatever_its_points() {
    // A film.
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &[]).await;
    let (res, added) = picked_film_upgrade(
        &store,
        &hold,
        vec![remux_candidate()],
        remux_info(),
        uhd_on_never,
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(added, ["hnew"]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    assert!(store.get_owned("hold".into()).await.is_none(), "pruned");
    assert!(store.try_live_slot_picks().await.unwrap().is_empty());

    // A single episode.
    let f = pack_fixture(
        &[(1, q2160_remux())],
        &[2, 3],
        &[2, 3],
        q1080_web(),
        vec![(1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL"))],
        false,
    )
    .await;
    older_pick(
        &f.store,
        crate::store::episode_slot(SHOW_TMDB, 1, 1),
        "s1",
        &[],
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(*f.added.lock().unwrap(), ["hw1"]);
    assert_eq!(slot_hash(&f.store, 1).await, "hw1");
    assert!(f.store.get_owned("s1".into()).await.is_none(), "pruned");
    assert!(f.deleted.lock().unwrap().contains(&"ts1".to_string()));

    // A season pack, both of whose slots hold its mark.
    let h = show_harness_pack_2160_with_1080_candidate().await;
    for e in [1, 2] {
        older_pick(
            &h.app.store,
            crate::store::episode_slot(h.tmdb, 1, e),
            &h.pack_hash,
            &[],
        )
        .await;
    }
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        *h.added.lock().unwrap(),
        std::slice::from_ref(&h.cand_1080_hash)
    );
    for e in [1, 2] {
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash
        );
    }
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_none());
    assert!(h.deleted.lock().unwrap().contains(&"tpack2160".to_string()));
}

/// Rules 22 and 24: a pack of a resolution on "Never" picked for one of its two episodes goes
/// whole all the same, since the file of the other one is of a ruled-out kind too.
#[tokio::test]
async fn a_pack_on_never_picked_for_one_of_its_episodes_goes_whole() {
    let h = show_harness_pack_2160_with_1080_candidate().await;
    older_pick(
        &h.app.store,
        crate::store::episode_slot(h.tmdb, 1, 1),
        &h.pack_hash,
        &[],
    )
    .await;
    upgrade_show_episodes_and_packs(
        &UpgradePass::new(&h.app),
        h.tmdb,
        &h.group_hashes,
        Duration::from_secs(0),
    )
    .await;
    assert_eq!(
        *h.added.lock().unwrap(),
        std::slice::from_ref(&h.cand_1080_hash)
    );
    assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_none());
    for e in [1, 2] {
        let slot = crate::store::episode_slot(h.tmdb, 1, e);
        let serves = h.app.store.get_selection(slot).await.unwrap().hash;
        assert_eq!(serves, h.cand_1080_hash, "E{e}");
    }
}

/// Rule 12: such a pick is never replaced by a release it passed over, which are every allowed
/// release the list ranked: while only those are on offer, it stays.
#[tokio::test]
async fn a_pick_on_never_stays_while_every_allowed_release_was_passed_over() {
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &["hnew"]).await;
    let (_, added) = picked_film_upgrade(
        &store,
        &hold,
        vec![remux_candidate()],
        remux_info(),
        uhd_on_never,
    )
    .await;
    assert!(added.is_empty(), "never staged: {added:?}");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
}

/// Rule 18: the replacement must be ready; one the debrid service does not hold ready is not
/// staged, and the pick stays.
#[tokio::test]
async fn a_pick_on_never_stays_while_the_candidate_is_not_ready() {
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &[]).await;
    let not_ready = RawCandidate {
        description: "M.2020.1080p.BluRay.REMUX.x265\n👤 50".into(),
        ..remux_candidate()
    };
    let (_, added) =
        picked_film_upgrade(&store, &hold, vec![not_ready], remux_info(), uhd_on_never).await;
    assert!(added.is_empty(), "never staged: {added:?}");
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
}

/// Rule 18: the replacement must pass its probe. One whose sound is in the wrong language is
/// staged, rejected and deleted, and the pick stays and serves.
#[tokio::test]
async fn a_pick_on_never_stays_when_the_candidate_fails_its_probe() {
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &[]).await;
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        deleted: deleted.clone(),
        ..staging_mock(vec![hold_torrent()], remux_info())
    });
    let italian: Arc<dyn crate::acquire::Prober> = Arc::new(CannedProber(Ok(vec![Track {
        kind: TrackKind::Audio,
        language: Some("ita".into()),
        assumed: false,
        ..Default::default()
    }])));
    let app = app_with_prober(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
        italian,
    );
    let mut config = (*app.config.get()).clone();
    uhd_on_never(&mut config);
    app.config.set(config);
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(0),
    )
    .await;
    assert!(res.is_err(), "{res:?}");
    assert_eq!(
        *deleted.lock().unwrap(),
        ["tnew"],
        "the candidate is deleted"
    );
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hold"
    );
    assert!(store.get_owned("hold".into()).await.is_some());
    assert!(store.get_owned("hnew".into()).await.is_none());
}

/// A 720p BluRay release `h720` of the film 27205, ready.
fn hd_candidate() -> RawCandidate {
    RawCandidate {
        name: "Torrentio\n720p".into(),
        description: "M.2020.720p.BluRay.x265\nRD+".into(),
        info_hash: "h720".into(),
        file_idx: Some(0),
        file_name: Some("M.2020.720p.BluRay.mkv".into()),
    }
}

/// Rules 12 and 26: a pick whose resolution was put on "Never" only after it was picked is
/// replaced like one picked anyway, whichever build marked it, and stays while it is allowed.
#[tokio::test]
async fn a_pick_whose_resolution_is_put_on_never_later_is_replaced() {
    for (from_an_older_build, never) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        if from_an_older_build {
            older_pick(&store, movie_slot(27205), "hold", &[]).await;
        } else {
            pick(&store, movie_slot(27205), "hold", &[]).await;
        }
        let (_, added) = picked_film_upgrade(
            &store,
            &hold,
            vec![hd_candidate()],
            staged_movie_info("h720", "M.2020.720p.BluRay.mkv"),
            |config| config.acquisition.prefs.points.p1080.never = never,
        )
        .await;
        let served = store.get_selection(movie_slot(27205)).await.unwrap().hash;
        if never {
            assert_eq!(added, ["h720"]);
            assert_eq!(served, "h720");
        } else {
            assert!(added.is_empty(), "never staged: {added:?}");
            assert_eq!(served, "hold");
        }
    }
}

/// Rules 22 and 26: another copy of the film at 2160p, on "Never", goes with the pick once an
/// allowed release has replaced it.
#[tokio::test]
async fn another_copy_on_never_is_pruned_with_the_pick() {
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &[]).await;
    store
        .put_read(
            "hother".into(),
            TitleCopy {
                quality: Some(QualitySummary {
                    cached: true,
                    source_tier: 3_000,
                    resolution: 2160,
                    unverified: false,
                    ..Default::default()
                }),
                ..hold.clone()
            },
        )
        .await
        .unwrap();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        deleted: deleted.clone(),
        ..staging_mock(listing_of(&["hold", "hother"]), remux_info())
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let mut config = (*app.config.get()).clone();
    uhd_on_never(&mut config);
    app.config.set(config);
    let res = try_upgrade_movie(
        &UpgradePass::new(&app),
        27205,
        &["hold".to_string(), "hother".to_string()],
        &hold,
        Duration::from_secs(0),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(*added.lock().unwrap(), ["hnew"]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    assert!(store.get_owned("hold".into()).await.is_none(), "pruned");
    assert!(store.get_owned("hother".into()).await.is_none(), "pruned");
    assert_eq!(*deleted.lock().unwrap(), ["thold", "thother"]);
}

/// A pick on "Never" beside an allowed copy of the film that cannot serve it, since no file list
/// of it is cached. So that copy takes no slot (rule 12). The pick sets no bar, and a release
/// better than the allowed copy replaces both.
#[tokio::test]
async fn a_pick_on_never_beside_an_allowed_copy_is_replaced_with_it() {
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &[]).await;
    store
        .put_read(
            "hweb".into(),
            TitleCopy {
                quality: Some(q1080_web()),
                ..hold.clone()
            },
        )
        .await
        .unwrap();
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        deleted: deleted.clone(),
        ..staging_mock(listing_of(&["hold", "hweb"]), remux_info())
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let mut config = (*app.config.get()).clone();
    uhd_on_never(&mut config);
    app.config.set(config);
    let pass = UpgradePass::new(&app);
    let copies = ["hold".to_string(), "hweb".to_string()];
    let res = try_upgrade_movie(&pass, 27205, &copies, &hold, Duration::from_secs(0)).await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(*added.lock().unwrap(), ["hnew"]);
    assert_eq!(
        store.get_selection(movie_slot(27205)).await.unwrap().hash,
        "hnew"
    );
    assert!(store.get_owned("hold".into()).await.is_none(), "pruned");
    assert!(store.get_owned("hweb".into()).await.is_none(), "pruned");
    let mut gone = deleted.lock().unwrap().clone();
    gone.sort();
    assert_eq!(gone, ["thold", "thweb"]);
}

/// A picked pack on "Never" serving an episode's slot sets no bar: a better release than the
/// 720p singleton beside it takes the slot off it. While 2160p is allowed the pack keeps the
/// slot (`a_singleton_s_upgrade_moves_no_slot_off_a_better_2160p_copy`).
#[tokio::test]
async fn a_pick_on_never_serving_an_episode_does_not_hold_back_a_singleton() {
    let store = mem_store().await;
    let (app, group_hashes, pack_hash, cand_hash) =
        a_singleton_beside_a_served_over_ceiling_pack(&store).await;
    let slot = crate::store::episode_slot(SHOW_TMDB, 1, 1);
    older_pick(&store, slot.clone(), &pack_hash, &[]).await;
    let pass = UpgradePass::new(&app);
    upgrade_show_episodes_and_packs(&pass, SHOW_TMDB, &group_hashes, Duration::from_secs(0)).await;
    assert_eq!(store.get_selection(slot).await.unwrap().hash, cand_hash);
}

/// When the turned-away releases or the picks cannot be read, the steps of a pass that go on
/// without them read them once and warn once, however many ask; a title's
/// visit still reads them again (`the_pass_does_not_keep_a_read_of_the_picks_that_failed`).
#[tokio::test]
async fn a_pass_whose_picks_cannot_be_read_warns_once() {
    let store = mem_store().await;
    let hold = a_picked_2160p_film(&store, &[]).await;
    store.make_json_table_unreadable("slot_picks");
    let app = app_with(
        Arc::new(MockScraper::default()),
        Arc::new(MockProvider::default()),
        store.clone(),
    );
    let mut config = (*app.config.get()).clone();
    uhd_on_never(&mut config);
    app.config.set(config);
    let pass = UpgradePass::new(&app);
    let copies = ["hold".to_string()];
    let (qualities, logs) = crate::test_log::capture_async(tracing::Level::WARN, async {
        let copy = || title_copy(&pass, "hold", MediaKind::Movie, 27205);
        [copy().await, copy().await].map(|copy| copy.unwrap().quality.unwrap().resolution)
    })
    .await;
    assert_eq!(qualities, [2160, 2160]);
    assert_eq!(
        logs.matches("what an admin decided could not be read")
            .count(),
        1,
        "{logs}"
    );
    let (skip, logs) = crate::test_log::capture_async(
        tracing::Level::WARN,
        try_upgrade_movie(&pass, 27205, &copies, &hold, Duration::from_secs(0)),
    )
    .await;
    assert!(matches!(skip, Err(UpgradeSkip::Deferred(_))), "{skip:?}");
    assert!(
        logs.contains("what an admin decided could not be read"),
        "{logs}"
    );
}

/// Decision 20: a film one of whose copies belongs to a pick still open is left to the pick
/// job, as a film with a `Pending` copy is left to `observe`: the upgrade defers and stages
/// nothing. Once the pick has failed, the film is upgraded as before.
#[tokio::test]
async fn a_title_with_an_open_pick_is_deferred() {
    for open in [true, false] {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store
            .put_read(
                "hpicked".into(),
                TitleCopy {
                    quality: Some(q720_web()),
                    ..hold.clone()
                },
            )
            .await
            .unwrap();
        let state = if open {
            crate::picking::PickState::Checking
        } else {
            crate::picking::PickState::Failed {
                reason: "wrong title".into(),
                at: 1,
            }
        };
        pick_request(&store, "hpicked", state).await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..staging_mock(listing_of(&["hold", "hpicked"]), remux_info())
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string(), "hpicked".to_string()],
            &hold,
            Duration::from_secs(0),
        )
        .await;
        let added = added.lock().unwrap().clone();
        if open {
            assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
            assert!(added.is_empty(), "never staged: {added:?}");
            assert!(store.get_owned("hpicked".into()).await.is_some());
        } else {
            assert_eq!(added, ["hnew"]);
        }
    }
}

/// Decision 20 for a show: a show one of whose copies belongs to a pick still open is left to
/// the pick job, and nothing is staged for it.
#[tokio::test]
async fn a_show_with_an_open_pick_is_deferred() {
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
        .put_pick_request(crate::picking::PickRequest {
            scope: crate::picking::PickScope {
                title: crate::torrents::TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: SHOW_TMDB,
                },
                episode: Some((1, 1)),
            },
            hash: "s1".into(),
            holds: crate::release::Holds::ThisEpisode,
            passed_over: vec![],
            by: "a1".into(),
            by_name: "Admin".into(),
            at: 1,
            state: crate::picking::PickState::Passed { slot_files: vec![] },
            fetch_retakes: 0,
            check_put_off_at: None,
        })
        .await
        .unwrap();
    let aired = canned_aired(&[(1, 1), (1, 2), (1, 3)], Arc::new(AtomicUsize::new(0)));
    let res = try_upgrade_show(
        &UpgradePass::new(&f.app),
        SHOW_TMDB,
        &f.group_hashes,
        &[],
        Duration::ZERO,
        &aired,
    )
    .await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
    assert_eq!(slot_hash(&f.store, 1).await, "s1");
}

/// Decision 11: when the pick marks or the pick requests cannot be read, the film's upgrade is
/// put off to a later tick and nothing is staged.
#[tokio::test]
async fn a_title_whose_picks_cannot_be_read_is_deferred() {
    for table in ["slot_picks", "pick_requests"] {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store.make_json_table_unreadable(table);
        let (res, added) =
            film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
        assert!(
            matches!(res, Err(UpgradeSkip::Deferred(_))),
            "{table}: {res:?}"
        );
        assert!(added.is_empty(), "{table}: never staged: {added:?}");
    }
}

/// An app whose search finds the 2160p release `h4k` for the film 27205 held as `hold`, with
/// the ceiling at 2160p. Returns it and the releases it adds.
async fn uhd_film_app(store: &Store) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
    let added = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
        added: added.clone(),
        ..staging_mock(vec![hold_torrent()], uhd_info("h4k"))
    });
    let app = app_with(
        Arc::new(MockScraper {
            candidates: vec![uhd_candidate("h4k")],
            ..Default::default()
        }),
        provider,
        store.clone(),
    );
    let mut config = (*app.config.get()).clone();
    uhd_allowed(&mut config);
    app.config.set(config);
    (app, added)
}

/// The pass reads the turned-away releases and the picks once: a step after the first read
/// uses what it read, though the table has become unreadable since.
#[tokio::test]
async fn the_pass_reads_the_picks_once() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    let (app, added) = uhd_film_app(&store).await;
    let pass = UpgradePass::new(&app);
    decided(&pass).await.unwrap();
    store.make_json_table_unreadable("pick_requests");
    let res = try_upgrade_movie(
        &pass,
        27205,
        &["hold".to_string()],
        &hold,
        Duration::from_secs(0),
    )
    .await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(*added.lock().unwrap(), ["h4k"]);
}

/// A read of the picks that fails is not kept: the title deferred, the next step of the same
/// pass reads them again once they can be read, and stages.
#[tokio::test]
async fn the_pass_does_not_keep_a_read_of_the_picks_that_failed() {
    let store = mem_store().await;
    let hold = hold_the_film(&store).await;
    let (app, added) = uhd_film_app(&store).await;
    let pass = UpgradePass::new(&app);
    let owned = vec!["hold".to_string()];
    let visit = || try_upgrade_movie(&pass, 27205, &owned, &hold, Duration::from_secs(0));
    store.make_json_table_unreadable("pick_requests");
    let res = visit().await;
    assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
    assert!(added.lock().unwrap().is_empty());
    store.make_json_table_readable("pick_requests");
    let res = visit().await;
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(*added.lock().unwrap(), ["h4k"]);
}
