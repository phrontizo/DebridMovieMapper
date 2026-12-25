use super::*;
use crate::languages::fixtures::reading;
use crate::languages::Reading;
use crate::provider::MockProvider;
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::release::RawCandidate;
use crate::scraper::MockScraper;
use crate::store::movie_slot;
use crate::upgrade::test_support::*;
use std::sync::Arc;

/// A film, an episode or a season of two held in 1080p WEB HEVC, and one release found, `hnew`,
/// whose name says 1080p BluRay HEVC and whose files are in H.264. By its name it is worth 30
/// points more than what is held, and by its files 15, which is less than the step. For the
/// season H.264 costs 50 points, since a pack is gathered unless it loses the step.
async fn a_lesser_file_than_its_name(holding: Holding) -> Shelf {
    let web = || hevc(q1080_web());
    let name = "1080p.BluRay";
    let (shelf, urls) = match holding {
        Holding::Film => {
            let new = offer(FILM_WANTED, "hnew", name, english());
            let shelf = Shelf::film(web(), english(), vec![new]).await;
            (shelf, vec!["https://cdn/hnew".to_string()])
        }
        Holding::Episode => {
            let new = offer(episode_wanted(E1), "hnew", name, english());
            let copies = vec![Shelf::episodes(&[(E1, web(), english())])];
            let shelf = Shelf::with_slots(copies, vec![new]).await;
            (shelf, vec!["https://cdn/hnew".to_string()])
        }
        Holding::Pack => {
            let copies = vec![
                single("hold", E1, web(), english()),
                single("hold2", E2, web(), english()),
            ];
            let files = [(E1, Some(english())), (E2, Some(english()))];
            let new = pack_offer("hnew", name, &files);
            let shelf = Shelf::with_slots(copies, vec![new]).await;
            shelf.airs(&[E1, E2]);
            shelf
                .change_config(|c| c.acquisition.prefs.points.h264.points = -50)
                .await;
            let urls = (0..2).map(|index| pack_file_url("hnew", index));
            (shelf, urls.collect())
        }
    };
    let h264 = urls
        .into_iter()
        .map(|url| (url, crate::points::Codec::H264));
    shelf.prober.codecs.lock().unwrap().extend(h264);
    shelf
}

const HOLDINGS: [Holding; 3] = [Holding::Film, Holding::Episode, Holding::Pack];

// ── the points of the points design ──────────────────────────────────

/// Rule 17: a release taken for its name whose file, once it was read, is no longer worth the
/// swap is deleted and not blacklisted, and every copy and slot stays.
#[tokio::test]
async fn a_staged_release_whose_file_scores_less_than_its_name_is_dropped() {
    for holding in HOLDINGS {
        let shelf = a_lesser_file_than_its_name(holding).await;
        let store = &shelf.app.store;
        let before = (store.all_torrents().await, store.all_selection().await);
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew"], "{holding:?}: taken for its name");
        assert_eq!(*shelf.deleted.lock().unwrap(), ["hnew"], "{holding:?}");
        let after = (store.all_torrents().await, store.all_selection().await);
        assert_eq!(after, before, "{holding:?}");
        for (kind, id) in [(MediaKind::Movie, SET_FILM), (MediaKind::Series, SHOW_TMDB)] {
            let listed = store.is_blacklisted(kind, id, "hnew".into()).await;
            assert!(!listed, "{holding:?}");
        }
    }
}

/// `holding` in 1080p WEB HEVC, its files read as `held`, and one release found, `hnew`, whose
/// name says `name` and whose files are read as `new`. TrueHD and 7.1 have 30 points each and
/// mono costs 50.
async fn with_a_sound_on_offer(holding: Holding, held: Reading, name: &str, new: Reading) -> Shelf {
    let web = || hevc(q1080_web());
    let shelf = match holding {
        Holding::Film => {
            let new = offer(FILM_WANTED, "hnew", name, new);
            Shelf::film(web(), held, vec![new]).await
        }
        Holding::Episode => {
            let new = offer(episode_wanted(E1), "hnew", name, new);
            let copies = vec![Shelf::episodes(&[(E1, web(), held)])];
            Shelf::with_slots(copies, vec![new]).await
        }
        Holding::Pack => {
            let copies = vec![
                single("hold", E1, web(), held.clone()),
                single("hold2", E2, web(), held),
            ];
            let files = [(E1, Some(new.clone())), (E2, Some(new))];
            let shelf = Shelf::with_slots(copies, vec![pack_offer("hnew", name, &files)]);
            let shelf = shelf.await;
            shelf.airs(&[E1, E2]);
            shelf
        }
    };
    rule_out(&shelf, |p| {
        (p.truehd.points, p.seven_one.points, p.mono.points) = (30, 30, -50);
    })
    .await;
    shelf
}

/// The slot that `holding` is looked at by.
fn slot_of_holding(holding: Holding) -> String {
    match holding {
        Holding::Film => movie_slot(SET_FILM),
        _ => slot_of(E1),
    }
}

// ── the points of the sound and the channels ─────────────────────────

/// Rule 17 for the sound: a release whose name promises a better sound than its file has is
/// staged once, dropped, and not staged again on the days after.
#[tokio::test]
async fn a_release_that_promised_a_better_sound_than_it_has_is_staged_once() {
    use crate::points::Sound::Dd;
    for holding in HOLDINGS {
        let (name, new) = ("1080p.WEB-DL.TrueHD.7.1", heard(Dd, 1));
        let shelf = with_a_sound_on_offer(holding, heard(Dd, 2), name, new).await;
        for day in 1..=3 {
            shelf.day().await;
            assert_eq!(shelf.added(), ["hnew"], "{holding:?}, day {day}");
            let deleted = shelf.deleted.lock().unwrap().clone();
            assert_eq!(deleted, ["hnew"], "{holding:?}, day {day}");
            assert_eq!(shelf.serves(slot_of_holding(holding)).await, "hold");
        }
    }
}

/// A release whose file has the better sound takes the place of the copies, once, and dedup
/// leaves it there. With the points of the sound at 0 it is not even staged, but a season is
/// gathered as before.
#[tokio::test]
async fn a_release_with_a_better_sound_takes_the_place_of_a_copy() {
    use crate::points::Sound::{Dd, TrueHd};
    for holding in HOLDINGS {
        for counts in [true, false] {
            let (name, new) = ("1080p.WEB-DL.TrueHD.7.1", heard(TrueHd, 8));
            let shelf = with_a_sound_on_offer(holding, heard(Dd, 2), name, new).await;
            if !counts {
                rule_out(&shelf, |p| p.take_the_sound_of(&Default::default())).await;
            }
            let taken = counts || holding == Holding::Pack;
            for day in 1..=3 {
                shelf.day().await;
                let case = format!("{holding:?} {counts}, day {day}");
                let added: &[&str] = if taken { &["hnew"] } else { &[] };
                assert_eq!(shelf.added(), added, "{case}");
                let held = if taken { "hnew" } else { "hold" };
                assert_eq!(shelf.holds().await, [held], "{case}");
                assert_eq!(shelf.serves(slot_of_holding(holding)).await, held, "{case}");
            }
        }
    }
}

/// Rule 38: a file whose only wanted track is of a kind on "Never" is replaced by any allowed
/// release, and not by one whose file turns out to be of that kind too. One that has another
/// wanted track is not ruled out, so nothing is searched for in its place.
#[tokio::test]
async fn a_copy_ruled_out_for_its_sound_is_replaced() {
    use crate::points::Sound::{Aac, Dts};
    let mut both = heard(Dts, 6);
    both.tracks.push(heard(Aac, 2).tracks[0].clone());
    for (held, replaced) in [(heard(Dts, 6), true), (both, false)] {
        let offers = |wanted| {
            vec![
                offer(wanted, "hdts", "1080p.BluRay", heard(Dts, 6)),
                offer(wanted, "hnew", "720p.WEB-DL", heard(Aac, 2)),
            ]
        };
        for (shelf, slot) in held_as_each(q1080_bluray(), held.clone(), offers).await {
            rule_out(&shelf, |p| p.dts.never = true).await;
            for day in 1..=3 {
                shelf.day().await;
                let case = format!("{slot} {replaced}, day {day}");
                let added: &[&str] = if replaced { &["hdts", "hnew"] } else { &[] };
                assert_eq!(shelf.added(), added, "{case}");
                let serves = if replaced { "hnew" } else { "hold" };
                assert_eq!(shelf.serves(slot.clone()).await, serves, "{case}");
            }
        }
    }
}

/// Rule 40: a file 99f926c read is not replaced for its points before it was read for its sound,
/// but only while the sound can make a difference. At 0 a better source takes its place at once,
/// as before.
#[tokio::test]
async fn a_copy_not_read_for_its_sound_waits_only_while_that_counts() {
    use crate::points::Sound::{Dd, TrueHd};
    for counts in [true, false] {
        let offers = |wanted| {
            let name = "1080p.BluRay.TrueHD.7.1";
            vec![offer(wanted, "hnew", name, heard(TrueHd, 8))]
        };
        for (shelf, slot) in held_as_each(q1080_web(), heard(Dd, 2), offers).await {
            if counts {
                rule_out(&shelf, |p| p.truehd.points = 30).await;
            }
            let path = match slot == movie_slot(SET_FILM) {
                true => OLD_FILM.to_string(),
                false => Shelf::old_path(E1),
            };
            read_before_the_sound(&shelf.app.store, "hold", &path);
            shelf.day().await;
            let added: &[&str] = if counts { &[] } else { &["hnew"] };
            assert_eq!(shelf.added(), added, "{slot} {counts}");
            if counts {
                // The reading job reads it, and the next pass goes on.
                let read = heard(Dd, 2).tracks.into();
                let store = &shelf.app.store;
                store
                    .put_reading("hold".into(), path, 9, read, 7)
                    .await
                    .unwrap();
                shelf.day().await;
                assert_eq!(shelf.added(), ["hnew"], "{slot}: once it is read");
            }
            assert_eq!(shelf.serves(slot).await, "hnew");
        }
    }
}

/// Rule 40 for a pack that was read before: its files are read once more for their sound while
/// that counts, and by what is stored of them while it does not.
#[tokio::test]
async fn a_pack_read_before_is_read_again_only_for_a_sound_that_counts() {
    use crate::points::Sound::{Dd, TrueHd};
    let (holding, name) = (Holding::Pack, "1080p.WEB-DL.TrueHD.7.1");
    for counts in [true, false] {
        let shelf = with_a_sound_on_offer(holding, heard(Dd, 2), name, heard(TrueHd, 8)).await;
        if !counts {
            rule_out(&shelf, |p| p.take_the_sound_of(&Default::default())).await;
        }
        for episode in [E1, E2] {
            let (s, e) = episode;
            let path = format!("S.S01.{name}/S.S{s:02}E{e:02}.{name}.mkv");
            read_before_the_sound(&shelf.app.store, "hnew", &path);
        }
        shelf.pass().await;
        let read = if counts { 2 } else { 0 };
        assert_eq!(shelf.probed().len(), read, "{counts}");
        assert_eq!(shelf.holds().await, ["hnew"], "{counts}");
    }
}

/// A pack read by the build before commentaries were read is read again before its swap where its
/// files may hide one, whatever the points are. A dub that had passed by its English commentaries
/// is then deleted and blacklisted, and the English singles stay. A pack in English is taken, and
/// one that can no longer be read, or gives no answer, is staged no more often than any other.
#[tokio::test]
async fn a_staged_pack_does_not_pass_by_a_commentary_it_may_hide() {
    let name = "1080p.BluRay";
    let singles = ["hold", "hold2"];
    let dub = Some(reading(&["rus", "eng commentary"], &["eng"]));
    let film = Some(reading(&["eng", "eng commentary"], &["eng"]));
    let no_tracks = Some(reading(&[], &[]));
    // What was stored, what a read finds now, how many reads the first day and how many adds in
    // five days that takes, and what the library then holds.
    for (stored, found, reads, adds, holds) in [
        (&["rus", "eng"][..], dub, 1, 1, &singles[..]),
        (&["eng", "eng"], film.clone(), 2, 1, &["hnew"]),
        (&["eng"], film, 0, 1, &["hnew"]),
        (&["eng", "eng"], no_tracks, 1, 1, &singles),
        (&["eng", "eng"], None, 1, 3, &singles),
    ] {
        let case = format!("{stored:?}, now {:?}", found.as_ref().map(|r| &r.tracks));
        let is_a_dub = stored[0] == "rus";
        let copies = vec![
            single("hold", E1, q1080_web(), english()),
            single("hold2", E2, q1080_web(), english()),
        ];
        let files = [(E1, found.clone()), (E2, found)];
        let shelf = Shelf::with_slots(copies, vec![pack_offer("hnew", name, &files)]).await;
        shelf.airs(&[E1, E2]);
        for (s, e) in [E1, E2] {
            let path = format!("S.S01.{name}/S.S{s:02}E{e:02}.{name}.mkv");
            read_before_commentaries(&shelf.app.store, "hnew", &path, stored);
        }
        shelf.day().await;
        assert_eq!(shelf.probed().len(), reads, "{case}");
        for _ in 2..=5 {
            shelf.day().await;
        }
        assert_eq!(shelf.added(), vec!["hnew"; adds], "{case}");
        assert_eq!(shelf.holds().await, holds, "{case}");
        assert_eq!(shelf.blacklisted("hnew").await, is_a_dub, "{case}");
    }
}

/// Rule 17 where the search does not say what DMM read (ruling 31 of the points plan): the
/// result names no file, so its resolution goes on being the one its name promises. A single at
/// 1080p by its name whose file is named 720p is worth 15 points more than a 720p copy, for its
/// HEVC. It is staged once. When the points change it is judged by its file, without being
/// staged for that (ruling 44), and taken once those 15 are the step.
#[tokio::test]
async fn a_release_whose_search_result_names_no_file_is_not_staged_again_either() {
    let name = "S.S01E01.1080p.BluRay.x265\nRD+".to_string();
    let new = Offer {
        wanted: episode_wanted(E1),
        candidate: RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: name,
            info_hash: "hnew".into(),
            file_idx: None,
            file_name: None,
        },
        tracks: None,
        pack: vec![("S.S01E01.720p.mkv".into(), E1, Some(english().tracks))],
        ready: true,
        fault: None,
    };
    let held = QualitySummary {
        source_tier: 6_000,
        ..q720_web()
    };
    let copies = vec![Shelf::episodes(&[(E1, held, english())])];
    let shelf = Shelf::with_slots(copies, vec![new]).await;
    for pass in 1..=3 {
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew"], "pass {pass}");
        assert_eq!(*shelf.deleted.lock().unwrap(), ["hnew"], "pass {pass}");
    }
    assert_eq!(shelf.serves(slot_of(E1)).await, "hold");
    for (step, added, held) in [(25, vec!["hnew"], "hold"), (15, vec!["hnew"; 2], "hnew")] {
        shelf
            .change_config(|c| c.acquisition.prefs.points.step = step)
            .await;
        shelf.pass().await;
        assert_eq!(shelf.added(), added, "a step of {step}");
        assert_eq!(shelf.holds().await, [held], "a step of {step}");
    }
}

/// Ruling 44 of the points plan: what is remembered of a dropped release is what its file is, so
/// it is judged afresh for whatever bar the title has later. The release of the test above is
/// worth nothing beside a 1080p copy. Once that copy is found to have the wrong sound any
/// release in the right one will do, and it is taken; and once 1080p is above the highest
/// resolution and ruled out, this release is neither, for its file.
#[tokio::test]
async fn a_dropped_release_is_judged_again_when_the_bar_changes() {
    for the_sound in [true, false] {
        let name = "S.S01E01.1080p.BluRay.x265\nRD+".to_string();
        let new = Offer {
            wanted: episode_wanted(E1),
            candidate: RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: name,
                info_hash: "hnew".into(),
                file_idx: None,
                file_name: None,
            },
            tracks: None,
            pack: vec![("S.S01E01.720p.mkv".into(), E1, Some(english().tracks))],
            ready: true,
            fault: None,
        };
        let copies = vec![Shelf::episodes(&[(E1, q1080_web(), english())])];
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        for pass in 1..=2 {
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hnew"], "pass {pass}");
            assert_eq!(shelf.holds().await, ["hold"], "pass {pass}");
        }
        if the_sound {
            let path = Shelf::old_path(E1);
            let read = shelf.app.store.put_reading(
                "hold".into(),
                path,
                8_000_000_000,
                russian().tracks.into(),
                1,
            );
            read.await.unwrap();
        } else {
            shelf
                .change_config(|c| {
                    c.acquisition.prefs.points.p1080.never = true;
                })
                .await;
        }
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew", "hnew"], "the sound: {the_sound}");
        assert_eq!(shelf.holds().await, ["hnew"], "the sound: {the_sound}");
    }
}

/// Ruling 35 of the points plan: a release whose reading could not be stored says nothing of its
/// file, so it is deleted and the title waits for the next pass. No lesser release is taken in
/// its place, and the search does not count as one that found nothing. For a film and an
/// episode at 720p, one that lacks its subtitles, and one with the wrong sound.
#[tokio::test]
async fn a_release_whose_reading_is_not_stored_is_dropped_and_the_title_waits() {
    for (wanted, slot) in [
        (FILM_WANTED, movie_slot(SET_FILM)),
        (episode_wanted(E1), slot_of(E1)),
    ] {
        for held in [english(), reading(&["eng"], &[]), russian()] {
            let case = format!("{wanted:?} holding {:?}", held.tracks);
            let offers = vec![
                offer(wanted, "hbest", "1080p.BluRay", english()),
                offer(wanted, "hworse", "1080p.HDTV", english()),
            ];
            let old = QualitySummary {
                source_tier: 1_000,
                ..q720_web()
            };
            let (shelf, path) = match wanted.1 {
                None => (Shelf::film(old, held, offers).await, OLD_FILM.to_string()),
                Some(episode) => {
                    let copies = vec![Shelf::episodes(&[(episode, old, held)])];
                    let shelf = Shelf::with_slots(copies, offers).await;
                    (shelf, Shelf::old_path(episode))
                }
            };
            shelf.app.store.fail_readings_of(Some("hbest"));
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hbest"], "{case}");
            assert_eq!(*shelf.deleted.lock().unwrap(), ["hbest"], "{case}");
            assert_eq!(shelf.holds().await, ["hold"], "{case}");
            assert_eq!(shelf.serves(slot.clone()).await, "hold", "{case}");
            assert_eq!(shelf.searched(&path).await, None, "{case}");

            shelf.app.store.fail_readings_of(None);
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hbest", "hbest"], "{case}");
            assert_eq!(shelf.holds().await, ["hbest"], "{case}");
        }
    }
}

/// Ruling 33 of the points plan: a release of under 50 MB takes the place of no copy, not even
/// of one with the wrong sound, whatever its name promises.
#[tokio::test]
async fn a_release_too_small_to_be_one_replaces_no_copy() {
    for (size, taken) in [("20 MB", false), ("8 GB", true)] {
        let sized = |mut offer: Offer| {
            offer.candidate.description += &format!("\n\u{1f4be} {size}");
            offer
        };
        for held in [english(), russian()] {
            let case = format!("{size} for {:?}", held.tracks);
            let new = sized(offer(FILM_WANTED, "hnew", "1080p.BluRay", english()));
            let film = Shelf::film(q720_web(), held.clone(), vec![new]).await;
            let new = sized(offer(episode_wanted(E1), "hnew", "1080p.BluRay", english()));
            let copies = vec![Shelf::episodes(&[(E1, q720_web(), held.clone())])];
            let episode = Shelf::with_slots(copies, vec![new]).await;
            let files = [(E1, Some(english())), (E2, Some(english()))];
            let new = sized(pack_offer("hnew", "1080p.BluRay", &files));
            let copies = vec![
                single("hold", E1, q720_web(), held.clone()),
                single("hold2", E2, q720_web(), held.clone()),
            ];
            let pack = Shelf::with_slots(copies, vec![new]).await;
            pack.airs(&[E1, E2]);
            for shelf in [film, episode, pack] {
                shelf.pass().await;
                assert_eq!(shelf.added().len(), usize::from(taken), "{case}");
            }
        }
    }
}

/// Rule 17: from then on the release counts by its file, so no later pass stages it again.
#[tokio::test]
async fn the_next_pass_does_not_stage_it_again() {
    for holding in HOLDINGS {
        let shelf = a_lesser_file_than_its_name(holding).await;
        for pass in 1..=3 {
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hnew"], "{holding:?}, pass {pass}");
        }
    }
}

/// Rule 17: a change of the points judges it again, by its file and without another read of it.
#[tokio::test]
async fn a_changed_point_makes_it_a_candidate_again() {
    for holding in HOLDINGS {
        let shelf = a_lesser_file_than_its_name(holding).await;
        shelf.pass().await;
        shelf
            .change_config(|c| c.acquisition.prefs.points.h264.points = 15)
            .await;
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hnew", "hnew"], "{holding:?}");
        assert_eq!(shelf.holds().await, ["hnew"], "{holding:?}");
    }
}

/// A reading the staging probe stored, under the path the provider lists, is the one the check
/// of a staged pack finds on the next pass: on Real-Debrid, whose paths start with `/` and
/// pair a link with each selected file, and on TorBox, whose paths hold the torrent's folder.
#[tokio::test]
async fn a_pack_read_on_one_pass_is_not_read_again_on_the_next() {
    let rd = ["/S.S01E01.1080p.WEB-DL.mkv", "/S.S01E02.1080p.WEB-DL.mkv"];
    let torbox = [
        "S.S01.1080p.WEB-DL/S.S01E01.1080p.WEB-DL.mkv",
        "S.S01.1080p.WEB-DL/S.S01E02.1080p.WEB-DL.mkv",
    ];
    for (provider, paths, links) in [("Real-Debrid", rd, true), ("TorBox", torbox, false)] {
        let info = TorrentInfo {
            filename: "S.S01.1080p.WEB-DL".into(),
            links: if links {
                vec!["https://rd/1".into(), "https://rd/2".into()]
            } else {
                Vec::new()
            },
            ..listed_files("tpack", "hpack", &paths)
        };
        let url = "https://cdn/hpack".to_string();
        let mock = MockProvider {
            resolved_url_by_torrent_id: [("tpack".to_string(), url.clone())].into(),
            ..Default::default()
        };
        let prober = Arc::new(SoundAt {
            sounds: [(url, english().tracks)].into(),
            ..Default::default()
        });
        let store = mem_store().await;
        let scraper = Arc::new(MockScraper::default());
        let app = app_with_prober(scraper, Arc::new(mock), store, prober.clone());
        let mut config = (*app.config.get()).clone();
        config.acquisition.prefs = crate::languages::fixtures::prefs();
        app.config.set(config);
        let record = crate::torrents::fixtures::added_directly(vec![the_show()], Vec::new());
        let base = record.request_for(MediaKind::Series, SHOW_TMDB).unwrap();
        let quality = q1080_web();
        let searched = Some((1, 1));
        for pass in 1..=2 {
            let eps =
                crate::acquire::episode_files_as_corrected(&info, &[], SHOW_TMDB, None, searched);
            let in_slots: Vec<((u32, u32), String)> =
                eps.iter().map(|(s, e, p)| ((*s, *e), p.clone())).collect();
            let placed = staged_show_files(&info, SHOW_TMDB, &quality, &[], None, searched);
            let first = (in_slots[0].0, in_slots[0].1.as_str());
            let none = std::collections::HashSet::new();
            let files = pack_files_to_read(&in_slots, &placed, SHOW_TMDB, &none, first);
            let staged = StagedCandidate {
                hash: "hpack",
                torrent_id: "tpack",
                fresh: &info,
                corrections: &[],
                numbering: None,
                searched,
            };
            let upgrade = UpgradePass::new(&app);
            let checked = check_staged_pack(&upgrade, staged, &files, SHOW_TMDB, &base).await;
            assert!(checked.is_ok(), "{provider}, pass {pass}: {checked:?}");
            let probed = std::mem::take(&mut *prober.probed.lock().unwrap()).len();
            let expected = if pass == 1 { 2 } else { 0 };
            assert_eq!(probed, expected, "{provider}, pass {pass}");
        }
    }
}

/// Rule 8: consolidation weighs a pack's files against the copies of the TMDB episodes its
/// names translate to, as the scan will place them.
#[test]
fn a_translated_pack_is_weighed_against_the_episodes_it_replaces() {
    let info = TorrentInfo {
        files: ["S.S05/S.S05E01.1080p.mkv", "S.S05/S.S05E02.1080p.mkv"]
            .iter()
            .zip(1u32..)
            .map(|(path, id)| TorrentFile {
                id,
                path: (*path).into(),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect(),
        ..Default::default()
    };
    let title = crate::torrents::HeldTitle::from_request(&ep_record(3, 1, q1080_web()).request);
    let numbering = crate::numbering::fixtures::money_heist();
    let weighed = |numbering, searched| {
        staged_episode_quality(
            &info,
            title.clone(),
            &q1080_bluray(),
            &[],
            numbering,
            searched,
            (
                &Default::default(),
                &crate::config::AcquisitionConfig::default().prefs,
            ),
        )
        .into_keys()
        .collect::<Vec<_>>()
    };
    assert_eq!(
        weighed(Some(&numbering), Some((3, 1))),
        vec![(3, 1), (3, 2)]
    );
    assert_eq!(weighed(None, Some((3, 1))), vec![(5, 1), (5, 2)]);
}

/// A pack whose names make several groups is weighed on the episodes the check reads in it,
/// each group read apart: the file named by its code alone is TMDB's S03E02, though the
/// titled file's `S10E01`, which the search lacks, would read it as TMDB's S05E02.
#[test]
fn a_pack_of_several_name_groups_is_weighed_as_the_check_reads_it() {
    let info = TorrentInfo {
        filename: "Mixed.Pack".into(),
        files: [
            "Money.Heist.S10E01.1080p.mkv",
            "Other.Show.S01E01.1080p.mkv",
            "S05E02.1080p.mkv",
        ]
        .iter()
        .zip(1u32..)
        .map(|(path, id)| TorrentFile {
            id,
            path: (*path).into(),
            bytes: 2_000_000_000,
            selected: 1,
        })
        .collect(),
        ..Default::default()
    };
    let title = crate::torrents::HeldTitle::from_request(&ep_record(3, 2, q1080_web()).request);
    let numbering = crate::numbering::fixtures::money_heist();
    let mut checked: Vec<(u32, u32)> =
        crate::acquire::read_release(&info, &[], Some(&numbering), Some((3, 2)))
            .episode_files()
            .into_iter()
            .map(|(s, e, _)| (s, e))
            .collect();
    checked.sort_unstable();
    assert_eq!(checked, vec![(3, 2), (10, 1)]);
    let weighed: Vec<(u32, u32)> = staged_episode_quality(
        &info,
        title,
        &q1080_bluray(),
        &[],
        Some(&numbering),
        Some((3, 2)),
        (
            &Default::default(),
            &crate::config::AcquisitionConfig::default().prefs,
        ),
    )
    .into_keys()
    .collect();
    assert_eq!(weighed, checked);
}
