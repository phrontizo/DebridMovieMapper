use super::*;
use crate::config::Config;
use crate::languages::fixtures::reading;
use crate::languages::Reading;
use crate::probe::ProbeError;
use crate::provider::MockProvider;
use crate::rd_client::{AddMagnetResponse, TorrentInfo};
use crate::release::QualitySummary;
use crate::scraper::MockScraper;
use crate::store::{movie_slot, AcquireRequest};
use crate::torrents::{Files, TorrentRecord};
use crate::upgrade::pass::{ADDS_PER_PASS, RETRIES_PER_PASS};
use crate::upgrade::picks::{stage_pick, PickStaging};
use crate::upgrade::staging::{stage_for_the_pass, FileSelection};
use crate::upgrade::test_support::*;
use crate::upgrade::UpgradeSkip;
use crate::vfs::MediaType;
use std::sync::atomic::Ordering;
use std::sync::Arc;

// ── copies of a resolution on "Never" ────────────────────────────────

/// Finding G1 of the re-review of Task 6: a fault that passes at the debrid service says nothing
/// of a release or of a search. The release is staged again on the next pass, and the file it
/// was for is searched for again: for a film, an episode alone and one of a pack, and for a pack
/// in place of a pack. Within one visit it is staged once.
#[tokio::test(start_paused = true)]
async fn a_fault_that_passes_costs_neither_a_release_nor_a_search_its_week() {
    for fault in [
        Fault::SelectionFails,
        Fault::NoFilesYet,
        Fault::ReadyWithNoFiles,
    ] {
        let offers = |wanted| {
            let new = offer(wanted, "hnew", "1080p.WEB-DL", english());
            vec![faulty(new, fault)]
        };
        let mut shelves = held_as_each(q1080_bluray(), english(), offers).await;
        let bluray = |ep: (u32, u32)| (ep, q1080_bluray(), english());
        let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&[E1, E2]));
        let held = vec![Shelf::episodes(&[bluray(E1), bluray(E2)])];
        let whole = Shelf::with_slots(held, vec![faulty(pack, fault)]).await;
        shelves.push((whole, slot_of(E1)));
        // The same release is found for each of two episodes.
        let held = vec![Shelf::episodes(&[bluray(E1), bluray(E2)])];
        let mut twice = offers(episode_wanted(E1));
        twice.extend(offers(episode_wanted(E2)));
        let twice = Shelf::with_slots(held, twice).await;
        shelves.push((twice, slot_of(E1)));
        for (n, (shelf, slot)) in shelves.into_iter().enumerate() {
            rule_out(&shelf, |p| p.bluray.never = true).await;
            let path = if slot == movie_slot(SET_FILM) {
                OLD_FILM.to_string()
            } else {
                Shelf::old_path(E1)
            };
            for pass in 1..=3 {
                shelf.pass().await;
                let case = format!("{fault:?}, shelf {n} ({slot}), pass {pass}");
                assert_eq!(shelf.added().len(), pass, "{case}: {:?}", shelf.added());
                assert_eq!(shelf.searched(&path).await, None, "{case}");
            }
        }
    }
}

/// Finding G3 of the re-review of Task 6 and ruling 61 of the points plan: a release that never
/// gets past such a fault, or whose add or first lookup the debrid service fails every time
/// (finding G4), is passed over from the fourth pass. 61 films without their subtitles, or the
/// 61 episodes of a torrent, have such a release each, one after another of `faults`, and the good
/// film behind them is reached.
async fn a_release_that_never_gets_past_a_fault_starves_no_title(
    faults: &[Fault],
    of_a_show: bool,
) {
    const MANY: u32 = 61;
    const GOOD: u64 = 500;
    let mut copies = Vec::new();
    let mut offers = vec![offer((GOOD, None), "hgood", "1080p.WEB-DL", english())];
    for (n, &fault) in (1..=MANY).zip(faults.iter().cycle()) {
        let wanted = if of_a_show {
            episode_wanted((1, n))
        } else {
            let without = reading(&["eng"], &[]);
            let held = format!("h{n:02}");
            copies.push(film_copy_at(&held, n.into(), q720_web(), without));
            (n.into(), None)
        };
        let bad = offer(wanted, &format!("hbad{n}"), "1080p.WEB-DL", english());
        offers.push(faulty(bad, fault));
    }
    if of_a_show {
        let held: Vec<_> = (1..=MANY)
            .map(|n| ((1, n), q720_web(), english()))
            .collect();
        let (hash, record, reads) = Shelf::episodes(&held);
        copies.push((hash.into(), record, reads));
    }
    copies.push(film_copy_at("hfilm", GOOD, q720_web(), english()));
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, GOOD..=GOOD).await;
    // Of those tried before, a pass tries 20 (ruling 97).
    for _ in 1..=9 {
        shelf.pass().await;
    }
    let case = format!("{faults:?}, of a show: {of_a_show}");
    assert_eq!(shelf.serves(movie_slot(GOOD)).await, "hgood", "{case}");
    let added = shelf.added();
    assert_eq!(added.len(), 3 * MANY as usize + 1, "{case}");
    let times = |hash: String| added.iter().filter(|h| **h == hash).count();
    for (n, fault) in (1..=MANY).zip(faults.iter().cycle()) {
        assert_eq!(times(format!("hbad{n}")), 3, "{fault:?} in {case}");
    }
}

#[tokio::test(start_paused = true)]
async fn films_whose_releases_never_get_past_a_fault_starve_no_title() {
    let faults = [
        Fault::SelectionFails,
        Fault::NoFilesYet,
        Fault::ReadyWithNoFiles,
        Fault::Refused(502),
        Fault::Refused(408),
        Fault::LookupFails(404),
    ];
    a_release_that_never_gets_past_a_fault_starves_no_title(&faults, false).await;
}

#[tokio::test(start_paused = true)]
async fn episodes_whose_releases_never_get_past_a_fault_starve_no_title() {
    for fault in [Fault::NoFilesYet, Fault::LookupFails(404)] {
        a_release_that_never_gets_past_a_fault_starves_no_title(&[fault], true).await;
    }
}

/// How the releases of [`many_bad_releases`] fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failing {
    /// The debrid service takes the add, and the check gives no answer.
    AtTheCheck,
    /// The debrid service does not hold the release ready.
    NotReady,
    /// The add is answered with this HTTP status.
    AtTheAdd(u16),
}

/// Films 2 to `many` + 1, or as many episodes of the show in torrents of 60 files, each at 720p
/// with one release on offer, `hbad` and its number, that fails so.
fn many_bad_releases(many: u32, of_a_show: bool, how: Failing) -> (Vec<HeldCopy>, Vec<Offer>) {
    let mut copies = Vec::new();
    let mut offers = Vec::new();
    for n in 2..=many + 1 {
        let held = format!("h{n:03}");
        let wanted = if of_a_show {
            episode_wanted((1, n))
        } else {
            copies.push(film_copy_at(&held, n.into(), q720_web(), english()));
            (n.into(), None)
        };
        let bad = offer(wanted, &format!("hbad{n}"), "1080p.WEB-DL", english());
        offers.push(match how {
            Failing::AtTheCheck => Offer {
                tracks: None,
                ..bad
            },
            Failing::NotReady => not_ready(bad),
            Failing::AtTheAdd(status) => faulty(bad, Fault::Refused(status)),
        });
    }
    if of_a_show {
        let episodes: Vec<_> = (2..=many + 1)
            .map(|n| ((1, n), q720_web(), english()))
            .collect();
        for (at, held) in episodes.chunks(60).enumerate() {
            let (_, record, reads) = Shelf::episodes(held);
            copies.push((format!("hset{at}"), record, reads));
        }
    }
    (copies, offers)
}

/// Ruling 97 of the points plan: `many` films, or as many episodes of one show, whose releases
/// always fail, come before a film with a good one, and that is replaced within so many daily
/// passes: a week for 240 of them. Each pass takes 40 new releases or more, so 80 of them take
/// two passes, and four without the rule (ruling 151). A refused add (403) counts so as long as
/// the debrid service takes another (ruling 98), here one a pass for the first film, whose
/// releases give no answer.
async fn a_title_behind_many_that_fail_waits_no_week(
    (many, within): (u32, usize),
    how: Failing,
    of_a_show: bool,
) {
    const GOOD: u64 = 500;
    let (mut copies, mut offers) = many_bad_releases(many, of_a_show, how);
    // Without subtitles the first film is searched for before the others.
    let first = film_copy_at("h001", 1, q720_web(), reading(&["eng"], &[]));
    copies.insert(0, first);
    for quality in ["REMUX", "BluRay", "WEB-DL"] {
        let silent = format!("hsilent{quality}");
        let bad = offer((1, None), &silent, &format!("1080p.{quality}"), english());
        offers.push(Offer {
            tracks: None,
            ..bad
        });
    }
    copies.push(film_copy_at("hfilm", GOOD, q720_web(), english()));
    offers.push(offer((GOOD, None), "hgood", "1080p.WEB-DL", english()));
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, GOOD..=GOOD).await;
    let mut passes = 0;
    while shelf.serves(movie_slot(GOOD)).await != "hgood" {
        assert!(passes < within, "{how:?}, of a show: {of_a_show}");
        let before = shelf.added().len();
        shelf.pass().await;
        passes += 1;
        assert!(shelf.added().len() - before <= ADDS_PER_PASS);
        days_pass_in_memory(&shelf.app, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn films_whose_releases_never_answer_hold_back_no_title_for_a_week() {
    a_title_behind_many_that_fail_waits_no_week((80, 2), Failing::AtTheCheck, false).await;
}

#[tokio::test(start_paused = true)]
async fn episodes_whose_releases_never_answer_hold_back_no_title_for_a_week() {
    a_title_behind_many_that_fail_waits_no_week((240, 7), Failing::AtTheCheck, true).await;
}

#[tokio::test(start_paused = true)]
async fn films_whose_releases_are_refused_hold_back_no_title_for_a_week() {
    a_title_behind_many_that_fail_waits_no_week((80, 2), Failing::AtTheAdd(403), false).await;
}

#[tokio::test(start_paused = true)]
async fn episodes_whose_releases_are_refused_hold_back_no_title_for_a_week() {
    a_title_behind_many_that_fail_waits_no_week((80, 2), Failing::AtTheAdd(403), true).await;
}

/// Ruling 97: a pass tries at most 20 releases that failed before. One over that is passed over
/// for the visit, and the title's next release is tried.
#[tokio::test(start_paused = true)]
async fn a_pass_tries_at_most_twenty_releases_that_failed_before() {
    let (copies, mut offers) = many_bad_releases(22, false, Failing::AtTheCheck);
    offers.push(offer((22, None), "hnext", "720p.BluRay", english()));
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, 2..=23).await;
    shelf.pass().await;
    assert_eq!(shelf.added().len(), 22, "each is new");
    shelf.pass().await;
    let bad = |n: u32| format!("hbad{n}");
    let mut expected: Vec<String> = (2..=21).map(bad).collect();
    assert_eq!(expected.len(), RETRIES_PER_PASS);
    expected.push("hnext".into());
    assert_eq!(shelf.added()[22..], expected);
    assert_eq!(shelf.serves(movie_slot(22)).await, "hnext");
}

/// A title whose only release is passed over so is not noted as searched in vain, so it is
/// searched for again on the next pass and not a week later.
#[tokio::test(start_paused = true)]
async fn a_release_passed_over_for_having_failed_costs_no_search_its_week() {
    let (mut copies, offers) = many_bad_releases(21, false, Failing::AtTheCheck);
    for (_, _, reads) in &mut copies {
        *reads = vec![reading(&["eng"], &[])];
    }
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, 2..=22).await;
    for _ in 1..=2 {
        shelf.pass().await;
    }
    assert_eq!(shelf.added().len(), 21 + RETRIES_PER_PASS);
    let path = format!("h022/{OLD_FILM}");
    assert_eq!(shelf.searched_in("h022", &path).await, None);
}

/// A release counts as one that failed for 30 days after it last did, which is longer than the
/// week it is passed over for, and no longer once it passes.
#[tokio::test(start_paused = true)]
async fn a_release_that_failed_counts_so_for_thirty_days_or_until_it_passes() {
    let (copies, offers) = many_bad_releases(21, false, Failing::NotReady);
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    let added_after = async |days: u64| {
        days_pass_in_memory(&shelf.app, days);
        let before = shelf.added().len();
        shelf.pass().await;
        shelf.added().len() - before
    };
    assert_eq!(added_after(0).await, 21);
    assert_eq!(added_after(8).await, 20, "the week is over");
    assert_eq!(added_after(21).await, 20, "29 days for the one left out");
    assert_eq!(added_after(31).await, 21, "the thirty days are over");

    let bad = offer(FILM_WANTED, "hbad", "1080p.WEB-DL", english());
    let shelf = Shelf::film(q720_web(), english(), vec![bad]).await;
    let failed = || with_memo(&FAILED, &shelf.app, |m| m.len());
    let url = "https://cdn/hbad".to_string();
    shelf.prober.silent.lock().unwrap().insert(url);
    shelf.pass().await;
    assert_eq!((shelf.added().len(), failed()), (1, 1));
    shelf.prober.silent.lock().unwrap().clear();
    shelf.pass().await;
    assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hbad");
    assert_eq!(failed(), 0);
}

/// Ruling 98: when the debrid service refuses every add of a pass, that says nothing of the
/// releases, whatever it answers, so none is remembered and the next pass tries as many again.
#[tokio::test(start_paused = true)]
async fn a_pass_whose_every_add_is_refused_remembers_no_release_as_failing() {
    for status in [403, 502, 401] {
        let (copies, offers) = many_bad_releases(30, false, Failing::AtTheAdd(status));
        let shelf = Shelf::with_slots(by_name(&copies), offers).await;
        for pass in 1..=2 {
            shelf.pass().await;
            assert_eq!(shelf.added().len(), 30 * pass, "{status}, pass {pass}");
        }
        let failed = with_memo(&FAILED, &shelf.app, |m| m.len());
        assert_eq!(failed, 0, "{status}");
    }
}

/// Ruling 134 of the points plan: a release that failed once gets its turn among many that always
/// fail. 80 films have a release that never answers, and behind them stands one whose release
/// gave no answer once and is good from then on. With one pass a day it is served by the 7th.
/// Without the queue it takes 10 passes when the 80 go first, and more than 30 otherwise.
/// Films without their subtitles are visited before it, in whatever order they were checked.
async fn a_release_that_failed_once_gets_its_turn(without_subtitles: bool) {
    const GOOD: u64 = 500;
    let (mut copies, mut offers) = many_bad_releases(80, false, Failing::AtTheCheck);
    if without_subtitles {
        for (_, _, reads) in &mut copies {
            *reads = vec![reading(&["eng"], &[])];
        }
    }
    copies.push(film_copy_at("hfilm", GOOD, q720_web(), english()));
    offers.push(offer((GOOD, None), "hgood", "1080p.WEB-DL", english()));
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, GOOD..=GOOD).await;
    let url = "https://cdn/hgood".to_string();
    shelf.prober.silent.lock().unwrap().insert(url);
    let mut passes = 0;
    while shelf.serves(movie_slot(GOOD)).await != "hgood" {
        assert!(passes < 7, "{:?}", shelf.added().len());
        let before = shelf.added();
        shelf.pass().await;
        passes += 1;
        let added = shelf.added();
        let again = added[before.len()..].iter().filter(|h| before.contains(h));
        assert!(again.count() <= RETRIES_PER_PASS, "pass {passes}");
        if added.contains(&"hgood".to_string()) {
            shelf.prober.silent.lock().unwrap().clear();
        }
        days_pass_in_memory(&shelf.app, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_release_that_failed_once_gets_its_turn_behind_many_that_never_answer() {
    a_release_that_failed_once_gets_its_turn(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_release_that_failed_once_gets_its_turn_behind_films_without_subtitles() {
    a_release_that_failed_once_gets_its_turn(true).await;
}

/// Every release on offer failed for its title a day ago.
fn every_offer_failed_before(shelf: &Shelf) {
    with_memo(&FAILED, &shelf.app, |failed| {
        for ((id, episode), candidate) in &shelf.offers.found {
            let kind = if episode.is_some() {
                MediaKind::Series
            } else {
                MediaKind::Movie
            };
            let key = unanswered_key(kind, *id, &candidate.info_hash);
            failed.insert(key, now_secs() - DAY);
        }
    });
}

/// The releases that wait for their turn, the first to have it first.
fn waiting_for_their_turn(shelf: &Shelf) -> Vec<String> {
    with_memo(&TURNS, &shelf.app, |turns| {
        turns.queue.iter().map(|(.., hash)| hash.clone()).collect()
    })
}

/// Ruling 146 of the points plan: an episode whose better release never answers gets the turn
/// of its good one, as a film does. It stands behind 60 films whose releases never answer, and
/// every release failed once before. It is served by the 5th pass, and by the 11th when the
/// good release loses each turn the better one keeps it from using.
#[tokio::test(start_paused = true)]
async fn an_episode_whose_better_release_never_answers_gets_the_turn_of_its_good_one() {
    let (mut copies, mut offers) = many_bad_releases(60, false, Failing::AtTheCheck);
    let (hash, record, reads) = single("hown", E1, q720_web(), english());
    copies.push((hash.into(), record, reads));
    let better = offer(episode_wanted(E1), "hbetter", "1080p.BluRay", english());
    offers.push(Offer {
        tracks: None,
        ..better
    });
    let good = offer(episode_wanted(E1), "hgood", "1080p.WEB-DL", english());
    offers.push(good);
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    let store = &shelf.app.store;
    let checked = store.set_upgrade_checked(&MediaType::Show, SHOW_TMDB, 1);
    checked.await.unwrap();
    every_offer_failed_before(&shelf);
    let mut passes = 0;
    while shelf.serves(slot_of(E1)).await != "hgood" {
        assert!(passes < 5, "{:?}", waiting_for_their_turn(&shelf));
        let before = shelf.added().len();
        shelf.pass().await;
        passes += 1;
        assert!(shelf.added().len() - before <= RETRIES_PER_PASS, "{passes}");
        days_pass_in_memory(&shelf.app, 1);
    }
}

/// Ruling 150 of the points plan: the sample of a pack does not stand for the pack's other files
/// while the show has a place it has not used. Every release failed once before, and all but
/// one are not ready. Once the sample's release is out for its week the sample finds nothing,
/// and the visit still gets to the good release of a later episode.
#[tokio::test(start_paused = true)]
async fn a_good_release_for_a_late_episode_of_a_pack_gets_its_turn() {
    for (films, episodes, good) in [(0, 24, 23), (0, 40, 30), (15, 10, 8)] {
        let (mut copies, mut offers) = many_bad_releases(films, false, Failing::NotReady);
        let (pack, mut singles) = many_bad_releases(episodes, true, Failing::NotReady);
        copies.extend(pack);
        // The films' releases have the other names.
        for (n, single) in singles.iter_mut().enumerate() {
            single.candidate.info_hash = format!("hsingle{}", n + 1);
        }
        singles[good - 1].ready = true;
        let hash = format!("hsingle{good}");
        // The episodes start at the second.
        let slot = slot_of((1, good as u32 + 1));
        offers.extend(singles);
        let shelf = Shelf::with_slots(by_name(&copies), offers).await;
        every_offer_failed_before(&shelf);
        let mut passes = 0;
        while shelf.serves(slot.clone()).await != hash {
            assert!(passes < 2, "{films} films, {episodes} episodes");
            let before = shelf.added().len();
            shelf.pass().await;
            passes += 1;
            assert!(shelf.added().len() - before <= RETRIES_PER_PASS, "{passes}");
            days_pass_in_memory(&shelf.app, 1);
        }
    }
}

/// The releases `hashes` failed for the show before, and wait for their turn in that order.
fn wait_for_their_turn(shelf: &Shelf, hashes: impl IntoIterator<Item = String>) {
    for hash in hashes {
        let key = unanswered_key(MediaKind::Series, SHOW_TMDB, &hash);
        with_memo(&FAILED, &shelf.app, |m| m.insert(key.clone(), now_secs()));
        with_memo(&TURNS, &shelf.app, |turns| turns.queue.push_back(key));
    }
}

/// Ruling 150: past a sample that finds nothing, or nothing but a set of episodes named as a
/// single, a pack is searched only when its show has a place, and costs one search when it has
/// none. Each file but the one replaced counts as searched for either way.
#[tokio::test(start_paused = true)]
async fn a_pack_is_searched_past_its_sample_only_when_its_show_has_a_place() {
    let episodes: Vec<(u32, u32)> = (1..=5).map(|n| (1, n)).collect();
    let held = |&episode: &(u32, u32)| (episode, q720_web(), reading(&["eng"], &[]));
    let held: Vec<_> = episodes.iter().map(held).collect();
    for (a_set, has_a_place) in [(false, true), (false, false), (true, true), (true, false)] {
        let case = format!("a set: {a_set}, has a place: {has_a_place}");
        let mut offers = vec![offer(episode_wanted(E3), "hnew", "1080p.WEB-DL", english())];
        if a_set {
            offers.push(Offer {
                pack: pack_offer("hset", "1080p.BluRay", &in_english_pack(&[E1, E2])).pack,
                ..offer(episode_wanted(E1), "hset", "1080p.BluRay", english())
            });
        }
        let shelf = Shelf::with_slots(vec![Shelf::episodes(&held)], offers).await;
        if has_a_place {
            wait_for_their_turn(&shelf, ["hnew".to_string()]);
        }
        shelf.pass().await;
        assert_eq!(shelf.added().contains(&"hset".to_string()), a_set, "{case}");
        let asked: Vec<(u32, u32)> = shelf.asked().iter().filter_map(|(_, ep)| *ep).collect();
        let searched = if has_a_place { &episodes[..] } else { &[E1] };
        assert_eq!(asked, searched, "{case}");
        let serves = if has_a_place { "hnew" } else { "hold" };
        assert_eq!(shelf.serves(slot_of(E3)).await, serves, "{case}");
        for episode in [E1, E2, (1, 4), (1, 5)] {
            let at = shelf.searched(&Shelf::old_path(episode)).await;
            assert!(at.is_some(), "{case}: {episode:?}");
        }
    }
}

/// A file of a pack does not count as searched for before its own search, when that is still to
/// come: here its release is passed over for want of a place, which costs no search its week.
#[tokio::test(start_paused = true)]
async fn a_file_still_to_be_searched_for_has_not_had_its_search_with_the_sample() {
    let without = || reading(&["eng"], &[]);
    let held: Vec<_> = (1..=5).map(|n| ((1, n), q720_web(), without())).collect();
    let new = offer(episode_wanted((1, 5)), "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::with_slots(vec![Shelf::episodes(&held)], vec![new]).await;
    let gone = (1..=RETRIES_PER_PASS).map(|n| format!("hgone{n}"));
    wait_for_their_turn(&shelf, gone.chain(["hnew".to_string()]));
    shelf.pass().await;
    assert_eq!(shelf.asked().len(), 5);
    assert!(shelf.added().is_empty());
    assert_eq!(waiting_for_their_turn(&shelf), ["hnew"]);
    let at = async |episode| shelf.searched(&Shelf::old_path(episode)).await;
    assert!(at((1, 4)).await.is_some());
    assert_eq!(at((1, 5)).await, None);
    shelf.pass().await;
    assert_eq!(shelf.serves(slot_of((1, 5))).await, "hnew");
}

/// Ruling 146: a show one of whose searches fails was not looked at to the end, so its releases
/// keep their turn: a single for an episode alone, one for an episode of a pack, and a pack in
/// place of one whose every file has the wrong sound, or of one picked above the highest
/// resolution. Once a search is answered without the release, it gives its turn up.
#[tokio::test(start_paused = true)]
async fn a_show_whose_search_fails_keeps_the_turns_of_its_releases() {
    let pack = |quality: QualitySummary, read: Reading| {
        Shelf::episodes(&[E1, E2].map(|episode| (episode, quality.clone(), read.clone())))
    };
    for (case, held) in [
        ("alone", single("hold", E1, q720_web(), english())),
        ("of a pack", pack(q720_web(), english())),
        ("a whole pack", pack(q720_web(), russian())),
        ("a picked pack", pack(q2160_remux(), english())),
    ] {
        for down in [true, false] {
            let shelf = Shelf::with_slots(vec![held.clone()], vec![]).await;
            if case == "a picked pack" {
                for episode in [E1, E2] {
                    older_pick(&shelf.app.store, slot_of(episode), "hold", &[]).await;
                }
            }
            wait_for_their_turn(&shelf, ["hnew".to_string()]);
            shelf.offers.down.store(down, Ordering::SeqCst);
            shelf.pass().await;
            assert!(!shelf.asked().is_empty(), "{case}");
            let waits = waiting_for_their_turn(&shelf);
            assert_eq!(waits.len(), usize::from(down), "{case}, down: {down}");
        }
    }
}

/// A show keeps the place of a release that is no longer offered for one pass on which one of its
/// searches fails, and then gives it up. Until then its packs are searched whole, and afterwards
/// a pack costs one search, though the same search goes on failing.
#[tokio::test(start_paused = true)]
async fn a_show_whose_search_always_fails_is_searched_whole_on_two_passes_only() {
    const PACKS: [&str; 3] = ["hold1", "hold2", "hold3"];
    let packs = PACKS.iter().zip(1..).map(|(hash, season)| {
        let held = [1, 2, 3, 4].map(|n| ((season, n), q720_web(), english()));
        let (_, record, reads) = Shelf::episodes(&held);
        (hash.to_string(), record, reads)
    });
    let packs: Vec<_> = packs.collect();
    let shelf = Shelf::with_slots(by_name(&packs), vec![]).await;
    *shelf.offers.fails_for.lock().unwrap() = Some(episode_wanted(E2));
    wait_for_their_turn(&shelf, ["hgone".to_string()]);
    let mut searches = Vec::new();
    for _ in 1..=4 {
        shelf.pass().await;
        searches.push(shelf.asked().len());
        days_pass_in_memory(&shelf.app, 1);
    }
    assert_eq!(searches, [12, 12, 3, 3]);
    assert!(waiting_for_their_turn(&shelf).is_empty());
}

/// Passes on which no search is answered cost a release no turn: a later episode of a pack is
/// not searched for once its show has no place, so the release would never be asked for again.
#[tokio::test(start_paused = true)]
async fn a_release_keeps_its_turn_while_the_search_is_down() {
    for passes_down in 1..=3 {
        let held = [1, 2, 3, 4, 5].map(|n| ((1, n), q720_web(), english()));
        let new = offer(episode_wanted(E3), "hnew", "1080p.WEB-DL", english());
        let shelf = Shelf::with_slots(vec![Shelf::episodes(&held)], vec![new]).await;
        wait_for_their_turn(&shelf, ["hnew".to_string()]);
        shelf.offers.down.store(true, Ordering::SeqCst);
        for _ in 1..=passes_down {
            shelf.pass().await;
            days_pass_in_memory(&shelf.app, 1);
        }
        shelf.offers.down.store(false, Ordering::SeqCst);
        shelf.pass().await;
        let serves = shelf.serves(slot_of(E3)).await;
        assert_eq!(serves, "hnew", "{passes_down} passes down");
    }
}

/// The log line about copies with nothing to replace them leaves out those a release may replace
/// once it has its turn: one for a film, for an episode held alone or in a pack, a pack in place
/// of a pack, and a pack a season is gathered into.
#[tokio::test(start_paused = true)]
async fn a_copy_whose_release_waits_for_its_turn_is_not_one_with_nothing_to_replace_it() {
    let bluray = |episode| (episode, q1080_bluray(), english());
    let film = |hash, id| film_copy_at(hash, id, q1080_bluray(), english());
    let single = |hash, episode| single(hash, episode, q1080_bluray(), english());
    let pack = || vec![Shelf::episodes(&[E1, E2].map(bluray))];
    let singles = || vec![single("h1", E1), single("h2", E2)];
    let for_the_first = || offer(episode_wanted(E1), "hnew", "720p.WEB-DL", english());
    let a_pack = || pack_offer("hnew", "720p.WEB-DL", &in_english_pack(&[E1, E2]));
    let films = [film("h1", 1), film("h2", 2)];
    let for_a_film = offer((1, None), "hnew", "720p.WEB-DL", english());
    for (case, copies, new, said) in [
        ("a film", by_name(&films), for_a_film, Some("1 copies")),
        ("singles", singles(), for_the_first(), Some("1 copies")),
        ("in a pack", pack(), for_the_first(), Some("1 copies")),
        ("a whole pack", pack(), a_pack(), None),
        ("a season gathered", singles(), a_pack(), None),
    ] {
        let of_a_film = case == "a film";
        let shelf = Shelf::with_slots(copies, vec![new]).await;
        shelf.airs(&[E1, E2]);
        rule_out(&shelf, |p| p.bluray.never = true).await;
        // Twenty others have the places of the pass.
        let others = (1..=RETRIES_PER_PASS).map(|n| format!("hgone{n}"));
        for hash in others.chain(["hnew".to_string()]) {
            let key = match of_a_film {
                true => unanswered_key(MediaKind::Movie, 1, &hash),
                false => unanswered_key(MediaKind::Series, SHOW_TMDB, &hash),
            };
            with_memo(&FAILED, &shelf.app, |m| m.insert(key.clone(), now_secs()));
            with_memo(&TURNS, &shelf.app, |turns| turns.queue.push_back(key));
        }
        let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, shelf.pass()).await;
        assert!(shelf.added().is_empty(), "{case}");
        assert_eq!(waiting_for_their_turn(&shelf), ["hnew"], "{case}");
        let line = logs.lines().find(|l| l.contains("nothing to replace them"));
        assert_eq!(line.is_some(), said.is_some(), "{case}: {logs}");
        if let (Some(line), Some(said)) = (line, said) {
            assert!(line.contains(said), "{case}: {line}");
        }
    }
}

/// Ruling 147 of the points plan: the places go to releases whose titles the pass visits. With
/// 100 films whose release failed before, and 40 titles a pass, every pass tries 20, and a film
/// passed over has its turn at its next visit.
#[tokio::test(start_paused = true)]
async fn a_pass_of_a_few_titles_tries_twenty_releases_that_failed_before() {
    let (copies, offers) = many_bad_releases(100, false, Failing::NotReady);
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, 2..=101).await;
    let budget = |config: &mut Config| config.upgrade.budget_per_tick = Some(40);
    shelf.change_config(budget).await;
    every_offer_failed_before(&shelf);
    for pass in 1..=5 {
        let before = shelf.added().len();
        shelf.pass().await;
        assert_eq!(shelf.added().len() - before, RETRIES_PER_PASS, "{pass}");
        // The films just visited are the ones checked last.
        for id in 2..=101 {
            let store = &shelf.app.store;
            if store.get_upgrade_checked(&MediaType::Movie, id).await > 1_000_000 {
                let checked = store.set_upgrade_checked(&MediaType::Movie, id, pass * 1000 + id);
                checked.await.unwrap();
            }
        }
    }
    let tried: std::collections::HashSet<String> = shelf.added().into_iter().collect();
    assert_eq!(tried.len(), 100, "each had its turn");
}

/// Ruling 135 of the points plan: a 429, a 401, a 402 and a lost connection speak of the account
/// or the line, so wherever they come after an add, the release does not count as one that
/// failed. It is counted as one that gave no answer as before. Any other failure there counts.
#[tokio::test(start_paused = true)]
async fn an_answer_about_the_account_or_the_line_makes_no_release_one_that_failed() {
    #[derive(Debug, Clone, Copy)]
    enum At {
        Service(Fault),
        TheCdn(ProbeError),
    }
    let mut cases = vec![
        (At::Service(Fault::SelectionFails), false),
        (At::Service(Fault::LaterLookupsFail(None)), false),
        (At::TheCdn(ProbeError::Busy), false),
        (At::TheCdn(ProbeError::NotReached), false),
        (At::TheCdn(ProbeError::Transient), true),
        (At::TheCdn(ProbeError::Refused), true),
    ];
    for (status, counts) in [(429, false), (401, false), (402, false), (502, true)] {
        cases.extend([
            (At::Service(Fault::SelectionAnswers(status)), counts),
            (At::Service(Fault::LaterLookupsFail(Some(status))), counts),
            (At::Service(Fault::DoesNotResolve(status)), counts),
        ]);
    }
    for (at, counts) in cases {
        for whole in [false, true] {
            let case = format!("{at:?}, a pack: {whole}");
            let bad = if whole {
                pack_offer("hbad", "1080p.BluRay", &in_english_pack(&[E1, E2]))
            } else {
                offer(FILM_WANTED, "hbad", "1080p.BluRay", english())
            };
            let bad = match at {
                At::Service(fault) => faulty(bad, fault),
                At::TheCdn(_) => bad,
            };
            let shelf = if whole {
                let held = [E1, E2].map(|ep| (ep, q720_web(), english()));
                Shelf::with_slots(vec![Shelf::episodes(&held)], vec![bad]).await
            } else {
                Shelf::film(q720_web(), english(), vec![bad]).await
            };
            if let At::TheCdn(error) = at {
                let url = if whole {
                    pack_file_url("hbad", 0)
                } else {
                    "https://cdn/hbad".into()
                };
                shelf.prober.fails.lock().unwrap().insert(url, error);
            }
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hbad"], "{case}");
            let failed = with_memo(&FAILED, &shelf.app, |m| m.len());
            assert_eq!(failed, usize::from(counts), "{case}");
            let unanswered = with_memo(&UNANSWERED, &shelf.app, |m| m.len());
            assert_eq!(unanswered, 1, "{case}");
        }
    }
}

/// A release that failed for one episode counts so, though a 429 kept it from being judged for
/// the next one in the same pass.
#[tokio::test(start_paused = true)]
async fn a_release_that_failed_stays_so_when_the_line_fails_for_it_later_in_the_pass() {
    let copies = vec![
        single("h1", E1, q720_web(), english()),
        single("h2", E2, q720_web(), english()),
    ];
    let of_the_second = || offer(episode_wanted(E2), "hnew", "1080p.WEB-DL", english());
    let misfiled = Offer {
        wanted: episode_wanted(E1),
        ..of_the_second()
    };
    let shelf = Shelf::with_slots(copies, vec![misfiled, of_the_second()]).await;
    let url = "https://cdn/hnew".to_string();
    let busy = ProbeError::Busy;
    shelf.prober.fails.lock().unwrap().insert(url, busy);
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hnew", "hnew"]);
    assert_eq!(with_memo(&FAILED, &shelf.app, |m| m.len()), 1);
}

/// Ruling 98: an add counts as taken once the debrid service answered it with an id, whatever it
/// says to the lookup after it.
#[tokio::test(start_paused = true)]
async fn an_add_whose_lookup_fails_counts_as_one_the_debrid_service_took() {
    for status in [401, 402, 403, 429] {
        let refused = offer(FILM_WANTED, "hbad", "1080p.BluRay", english());
        let taken = offer((1, None), "htaken", "1080p.BluRay", english());
        let offers = vec![
            faulty(refused, Fault::Refused(403)),
            faulty(taken, Fault::LookupFails(status)),
        ];
        let copies = [
            film_copy_at("hold", SET_FILM, q720_web(), english()),
            film_copy_at("hother", 1, q720_web(), english()),
        ];
        let shelf = Shelf::with_slots(by_name(&copies), offers).await;
        for _ in 1..=5 {
            shelf.pass().await;
        }
        let tries = |hash: &str| shelf.added().iter().filter(|h| *h == hash).count();
        assert_eq!((tries("hbad"), tries("htaken")), (3, 5), "{status}");
        let failed = with_memo(&FAILED, &shelf.app, |m| m.len());
        assert_eq!(failed, 1, "{status}: the refused one");
    }
}

/// Ruling 134: who has a place, who joins the queue and who leaves it.
mod turns {
    use super::super::Turns;

    fn all(_: &u32) -> bool {
        true
    }

    /// Ask for each of `keys` in turn, and give those that got a place.
    fn ask(turns: &mut Turns<u32>, keys: impl IntoIterator<Item = u32>) -> Vec<u32> {
        keys.into_iter().filter(|key| turns.takes(key)).collect()
    }

    #[test]
    fn the_first_who_ask_take_the_places_while_nobody_waits() {
        let mut turns = Turns::default();
        turns.start(3, all, all);
        assert_eq!(ask(&mut turns, 1..=5), [1, 2, 3]);
    }

    #[test]
    fn those_who_wait_longest_have_the_places_of_the_next_pass() {
        let mut turns = Turns::default();
        turns.start(3, all, all);
        ask(&mut turns, 1..=8);
        for expected in [[4, 5, 6], [7, 8, 1], [2, 3, 4]] {
            turns.end(all);
            turns.start(3, all, all);
            let got = ask(&mut turns, 1..=8);
            let mut expected = expected.to_vec();
            expected.sort();
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn what_is_left_of_the_places_goes_to_whoever_asks() {
        let mut turns = Turns::default();
        turns.start(3, all, all);
        ask(&mut turns, 1..=4);
        turns.end(all);
        turns.start(3, all, all);
        assert_eq!(ask(&mut turns, [1, 2, 3, 4]), [1, 2, 4]);
    }

    #[test]
    fn a_place_nobody_asked_for_is_given_up() {
        let mut turns = Turns::default();
        turns.start(2, all, all);
        ask(&mut turns, 1..=6);
        turns.end(all);
        // 3 and 4 have the places, and no search offers them any more.
        turns.start(2, all, all);
        assert!(ask(&mut turns, [1, 2]).is_empty());
        turns.end(all);
        turns.start(2, all, all);
        assert_eq!(ask(&mut turns, 1..=6), [5, 6]);
    }

    #[test]
    fn one_whose_title_was_not_looked_at_keeps_its_place() {
        let mut turns = Turns::default();
        turns.start(2, all, all);
        ask(&mut turns, 1..=4);
        turns.end(all);
        turns.start(2, all, all);
        turns.end(|key| *key != 3);
        turns.start(2, all, all);
        assert_eq!(ask(&mut turns, 1..=4), [1, 3]);
    }

    /// A place nobody asked for is given up at the second visit that is cut short. A pass that
    /// does not get to the title is none.
    #[test]
    fn one_whose_title_was_cut_short_keeps_its_place_once() {
        let mut turns = Turns::default();
        turns.start(1, all, all);
        ask(&mut turns, 1..=3);
        turns.end(all);
        for cut_short in [false, true, false, true] {
            turns.start(1, all, all);
            assert!(turns.has_a_place(|key| *key == 2));
            turns.were_cut_short(|_| cut_short);
            turns.end(|_| false);
        }
        // 2 joins at the back when it is offered after all, and may be kept once again.
        for expected in [3, 2] {
            turns.start(1, all, all);
            turns.were_cut_short(|_| true);
            turns.end(|_| false);
            turns.start(1, all, all);
            assert_eq!(ask(&mut turns, [2, 3]), [expected]);
            turns.end(all);
        }
    }

    #[test]
    fn those_not_visited_wait_where_they_are_and_leave_their_places_to_others() {
        let mut turns = Turns::default();
        turns.start(2, all, all);
        ask(&mut turns, 1..=7);
        turns.end(all);
        // 3 to 7 wait, and the pass visits the titles of 5, 6 and 1.
        let visited = [5, 6, 1];
        turns.start(2, all, |key| visited.contains(key));
        assert_eq!(ask(&mut turns, visited), [5, 6]);
        turns.end(|key| visited.contains(key));
        turns.start(4, all, |key| *key == 7);
        assert_eq!(ask(&mut turns, [7, 8, 9, 10, 11]), [7, 8, 9, 10]);
        turns.end(all);
        for expected in [[3, 4], [1, 11]] {
            turns.start(2, all, all);
            let mut got = ask(&mut turns, expected);
            got.sort();
            assert_eq!(got, expected);
            turns.end(all);
        }
    }

    #[test]
    fn one_that_no_longer_counts_as_failed_leaves_the_queue() {
        let mut turns = Turns::default();
        turns.start(1, all, all);
        ask(&mut turns, 1..=4);
        turns.end(all);
        turns.start(1, |key| *key != 2, all);
        assert_eq!(ask(&mut turns, [1, 3, 4]), [3]);
    }

    #[test]
    fn one_that_asks_twice_in_a_pass_has_one_place_in_the_queue() {
        let mut turns = Turns::default();
        turns.start(1, all, all);
        ask(&mut turns, [1, 2, 2, 1, 3]);
        turns.end(all);
        for expected in [2, 1, 3] {
            turns.start(1, all, all);
            assert_eq!(ask(&mut turns, [1, 2, 3]), [expected]);
            turns.end(all);
        }
    }
}

/// Ruling 98: a 403 counts as a fault that passes in a pass that took another add. From the
/// fourth such pass on the release is passed over for the title, and the next one is tried.
#[tokio::test(start_paused = true)]
async fn a_refusal_counts_as_a_fault_in_a_pass_that_took_another_add() {
    for another in [true, false] {
        let bad = offer(FILM_WANTED, "hbad", "1080p.BluRay", english());
        let mut offers = vec![
            faulty(bad, Fault::Refused(403)),
            offer(FILM_WANTED, "hnext", "1080p.WEB-DL", english()),
        ];
        let mut copies = vec![film_copy_at("hold", SET_FILM, q720_web(), english())];
        copies.push(film_copy_at("hother", 1, q720_web(), english()));
        for quality in ["REMUX", "BluRay"] {
            let hash = format!("hsilent{quality}");
            let silent = offer((1, None), &hash, &format!("1080p.{quality}"), english());
            offers.extend(another.then_some(Offer {
                tracks: None,
                ..silent
            }));
        }
        let shelf = Shelf::with_slots(by_name(&copies), offers).await;
        for pass in 1..=4 {
            shelf.pass().await;
            let refused = shelf.added().iter().filter(|h| *h == "hbad").count();
            let expected = if another { pass.min(3) } else { pass };
            assert_eq!(refused, expected, "another: {another}, pass {pass}");
        }
        let serves = shelf.serves(movie_slot(SET_FILM)).await;
        assert_eq!(serves, if another { "hnext" } else { "hold" });
    }
}

/// Ruling 61, the other side: an answer about the account or the rate, to the add or to the
/// first lookup, and an add that never reached the debrid service, count nothing against the
/// release, however often they come.
#[tokio::test]
async fn an_add_that_fails_for_the_account_or_unsent_is_never_counted() {
    let mut faults = [401, 402, 403, 429].map(Fault::Refused).to_vec();
    faults.extend([401, 402, 403, 429].map(Fault::LookupFails));
    faults.push(Fault::NeverSent);
    for fault in faults {
        let bad = offer(FILM_WANTED, "hbad", "1080p.BluRay", english());
        let offers = vec![
            faulty(bad, fault),
            offer(FILM_WANTED, "hnext", "1080p.WEB-DL", english()),
        ];
        let shelf = Shelf::film(q720_web(), english(), offers).await;
        for pass in 1..=5 {
            shelf.pass().await;
            assert_eq!(shelf.added(), vec!["hbad"; pass], "{fault:?}");
        }
    }
}

/// Ruling 61: a release that lists files but no video is of no use to the title at once, and not
/// counted as a fault, whether it counts as ready or goes on waiting for its files to be
/// selected: for an episode, and for a pack in place of a pack. The search counts.
#[tokio::test(start_paused = true)]
async fn a_release_with_no_video_is_not_staged_again_for_a_week() {
    for fault in [None, Some(Fault::SelectionFails)] {
        for whole in [false, true] {
            let archive = ("S.S01.rar".to_string(), E1, None);
            let bad = if whole {
                pack_offer("hbad", "1080p.WEB-DL", &in_english_pack(&[E1, E2]))
            } else {
                offer(episode_wanted(E1), "hbad", "1080p.WEB-DL", english())
            };
            let bad = Offer {
                pack: vec![archive],
                fault,
                ..bad
            };
            let bluray = |ep: (u32, u32)| (ep, q1080_bluray(), english());
            let held = vec![Shelf::episodes(&[bluray(E1), bluray(E2)])];
            let shelf = Shelf::with_slots(held, vec![bad]).await;
            rule_out(&shelf, |p| p.bluray.never = true).await;
            let case = format!("{fault:?}, a pack: {whole}");
            for pass in 1..=3 {
                shelf.pass().await;
                assert_eq!(shelf.added(), ["hbad"], "{case}, pass {pass}");
            }
            let show = (MediaKind::Series, SHOW_TMDB);
            let noted = was_of_no_use(&shelf.app, show.0, show.1, "hbad", NoUse::Title);
            assert!(noted, "{case}");
            let searched = shelf.searched(&Shelf::old_path(E1)).await;
            assert!(searched.is_some(), "{case}");
        }
    }
}

/// Ruling 61: the count of the passes on which a release gave no answer is the title's alone, a
/// release that is judged after all starts afresh, and a pick and a fetch do not ask it.
#[tokio::test(start_paused = true)]
async fn the_count_of_faults_is_the_title_s_and_ends_with_an_answer() {
    let never = |app: &AppState, film| never_answers(app, MediaKind::Movie, film, "hnew");
    let count = |app: &AppState| {
        let key = unanswered_key(MediaKind::Movie, SET_FILM, "hnew");
        with_memo(&UNANSWERED, app, |m| m.get(&key).map(|noted| noted.passes))
    };
    // Its check gives no answer on two passes and passes on the third.
    let new = offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english());
    let shelf = Shelf::film(q720_web(), english(), vec![new]).await;
    let silent = |on: bool| {
        let mut silent = shelf.prober.silent.lock().unwrap();
        silent.clear();
        silent.extend(on.then(|| "https://cdn/hnew".to_string()));
    };
    silent(true);
    shelf.pass().await;
    shelf.pass().await;
    assert_eq!(count(&shelf.app), Some(2));
    silent(false);
    shelf.pass().await;
    assert_eq!(shelf.serves(movie_slot(SET_FILM)).await, "hnew");
    assert_eq!(count(&shelf.app), None, "judged after all");

    let new = faulty(
        offer(FILM_WANTED, "hnew", "1080p.WEB-DL", english()),
        Fault::SelectionFails,
    );
    let shelf = Shelf::film(q720_web(), english(), vec![new]).await;
    for _ in 1..=4 {
        shelf.pass().await;
    }
    assert_eq!(shelf.added().len(), 3);
    assert!(never(&shelf.app, SET_FILM) && !never(&shelf.app, SET_FILM + 1));
    let request = AcquireRequest {
        imdb_id: format!("tt{SET_FILM}"),
        ..movie_req()
    };
    let store = &shelf.app.store;
    pick_request(store, "hnew", crate::picking::PickState::Checking).await;
    let picks = store.try_pick_requests().await.unwrap();
    let cand = release::parse(&shelf.offers.found[0].1);
    let (config, film) = (shelf.app.config.get(), release::Holds::Film);
    let staged = stage_pick(&shelf.app, &config, &picks[0], &request, &cand, film).await;
    assert!(matches!(staged, Err(PickStaging::NotReady)));
    assert_eq!(shelf.added().len(), 4, "a pick stages it");
    assert_eq!(count(&shelf.app), Some(3), "and counts nothing");
    store.forget_torrent("hold".into()).await.unwrap();
    shelf.app.engine.acquire(request).await;
    assert_eq!(shelf.added().len(), 5, "and so does a fetch");
}

/// Ruling 57 of the points plan: a release whose add the debrid service refuses for the release
/// is remembered for the title for a week, and the next one is tried. Each of 61 films has such
/// a release, and a film behind them a good one; the first has a lesser good one as well.
#[tokio::test]
async fn a_release_whose_add_is_refused_is_passed_over_for_a_week() {
    const GOOD: u64 = 500;
    let mut copies = Vec::new();
    let mut offers = vec![
        offer((GOOD, None), "hgood", "1080p.WEB-DL", english()),
        offer((1, None), "hnext", "1080p.WEB-DL", english()),
    ];
    for id in 1..=61 {
        let held = film_copy_at(&format!("h{id:02}"), id, q720_web(), english());
        copies.push(held);
        let bad = offer((id, None), &format!("hbad{id}"), "1080p.BluRay", english());
        offers.push(faulty(bad, Fault::Refused(451)));
    }
    copies.push(film_copy_at("hfilm", GOOD, q720_web(), english()));
    let shelf = Shelf::with_slots(by_name(&copies), offers).await;
    checked_in_order(&shelf, 1..=61).await;
    checked_in_order(&shelf, GOOD..=GOOD).await;
    for _ in 1..=3 {
        shelf.pass().await;
    }
    let mut added = shelf.added();
    added.sort();
    assert_eq!(added.len(), 63, "{added:?}");
    added.dedup();
    assert_eq!(added.len(), 63, "each once");
    assert_eq!(shelf.serves(movie_slot(1)).await, "hnext");
    assert_eq!(shelf.serves(movie_slot(GOOD)).await, "hgood");
    days_pass_in_memory(&shelf.app, 7);
    shelf.pass().await;
    assert!(shelf.added().len() > 63, "a week later");
}

/// Ruling 57, the other side: an answer about the account or the rate, trouble of the service's
/// own and no answer say nothing of the release. The title waits, no lesser release is tried and
/// the next pass stages the release again.
#[tokio::test]
async fn an_add_that_fails_for_no_fault_of_the_release_is_not_remembered() {
    for status in [401, 402, 403, 408, 429, 500, 503] {
        for wanted in [FILM_WANTED, episode_wanted(E1)] {
            let offers = vec![
                faulty(
                    offer(wanted, "hbad", "1080p.BluRay", english()),
                    Fault::Refused(status),
                ),
                offer(wanted, "hnext", "1080p.WEB-DL", english()),
            ];
            let shelf = match wanted.1 {
                None => Shelf::film(q720_web(), english(), offers).await,
                Some(ep) => {
                    let held = vec![Shelf::episodes(&[(ep, q720_web(), english())])];
                    Shelf::with_slots(held, offers).await
                }
            };
            for pass in 1..=2 {
                shelf.pass().await;
                assert_eq!(shelf.added(), vec!["hbad"; pass], "{status}, {wanted:?}");
            }
        }
    }
}

/// Ruling 51 of the points plan: a release that turned out not to be ready, or whose tracks
/// cannot be read, is not staged again for the title for a week, or the same ones would use up
/// the adds of every pass and the titles behind them would never be reached. Here a show of 61
/// single episodes has such a release for each, and a film behind it a good one.
#[tokio::test(start_paused = true)]
async fn a_release_that_was_of_no_use_is_not_staged_again_for_a_week() {
    const EPISODES: u32 = 61;
    for ready in [false, true] {
        let case = format!("ready: {ready}");
        let names: Vec<String> = (1..=EPISODES).map(|e| format!("h{e:02}")).collect();
        let mut copies: Vec<_> = (names.iter().zip(1..))
            .map(|(hash, e)| single(hash, (1, e), q720_web(), english()))
            .collect();
        let film = film_copy_at("hfilm", 1, q720_web(), english());
        copies.push((&film.0, film.1.clone(), film.2.clone()));
        let mut offers = vec![offer((1, None), "hgood", "1080p.WEB-DL", english())];
        for new in english_singles(&season(EPISODES), "1080p.WEB-DL") {
            offers.push(Offer {
                // No tracks at all: the check cannot tell what the file holds.
                tracks: Some(vec![]),
                ready,
                ..new
            });
        }
        let shelf = Shelf::with_slots(copies, offers).await;
        checked_in_order(&shelf, 1..=1).await;
        for _ in 1..=3 {
            shelf.pass().await;
        }
        let mut added = shelf.added();
        added.sort();
        let each_once = EPISODES as usize + 1;
        assert_eq!(added.len(), each_once, "{case}: {added:?}");
        added.dedup();
        assert_eq!(added.len(), each_once, "{case}: each once");
        assert_eq!(shelf.serves(movie_slot(1)).await, "hgood", "{case}");
        days_pass_in_memory(&shelf.app, 6);
        shelf.pass().await;
        assert_eq!(shelf.added().len(), each_once, "{case}: six days later");
        days_pass_in_memory(&shelf.app, 1);
        shelf.pass().await;
        // They are due again, and a pass tries 20 of those that failed (ruling 97).
        assert_eq!(
            shelf.added().len(),
            each_once + RETRIES_PER_PASS,
            "{case}: a week later"
        );
        // What is older than a week goes at the next note.
        let noted = with_memo(&OF_NO_USE, &shelf.app, |m| m.len());
        assert_eq!(noted, RETRIES_PER_PASS, "{case}");
    }
}

/// Ruling 55 of the points plan: nor is a release staged again within the week that turned out
/// to be no single where one was wanted, or to have no file for the film or the episode it was
/// staged for. Each of 61 films or episodes has such a release, and a film behind them a good
/// one.
#[tokio::test(start_paused = true)]
async fn a_release_with_no_file_for_what_was_wanted_is_not_staged_again_for_a_week() {
    const MANY: u32 = 61;
    const GOOD: u64 = 500;
    for case in [
        "no film",
        "several episodes",
        "another episode",
        "no episode",
    ] {
        let of_a_film = case == "no film";
        let mut copies = Vec::new();
        let mut offers = vec![offer((GOOD, None), "hgood", "1080p.WEB-DL", english())];
        for n in 1..=MANY {
            let (hash, held) = (format!("hbad{n}"), format!("h{n:02}"));
            let wanted = if of_a_film {
                copies.push(film_copy_at(&held, n.into(), q720_web(), english()));
                (n.into(), None)
            } else {
                let copy = single(&held, (1, n), q720_web(), english());
                copies.push((held.clone(), copy.1, copy.2));
                episode_wanted((1, n))
            };
            let file = |path: &str, ep| (path.to_string(), ep, Some(english().tracks));
            let first = file("S.S01E90.1080p.WEB-DL.mkv", (1, 90));
            let second = file("S.S01E91.1080p.WEB-DL.mkv", (1, 91));
            let mut bad = offer(wanted, &hash, "1080p.WEB-DL", english());
            bad.pack = match case {
                "no film" => vec![file("M.2020.txt", (1, 90))],
                "several episodes" => vec![first, second],
                "another episode" => vec![first],
                _ => vec![file("S.Extras.mkv", (1, 90))],
            };
            offers.push(bad);
        }
        copies.push(film_copy_at("hfilm", GOOD, q720_web(), english()));
        let shelf = Shelf::with_slots(by_name(&copies), offers).await;
        if of_a_film {
            checked_in_order(&shelf, 1..=u64::from(MANY)).await;
        }
        checked_in_order(&shelf, GOOD..=GOOD).await;
        for _ in 1..=3 {
            shelf.pass().await;
        }
        let mut added = shelf.added();
        added.sort();
        let each_once = MANY as usize + 1;
        assert_eq!(added.len(), each_once, "{case}: {added:?}");
        added.dedup();
        assert_eq!(added.len(), each_once, "{case}: each once");
        assert_eq!(shelf.serves(movie_slot(GOOD)).await, "hgood", "{case}");
        days_pass_in_memory(&shelf.app, 7);
        shelf.pass().await;
        assert!(shelf.added().len() > each_once, "{case}: a week later");
    }
}

/// Ruling 55: only the use that failed is remembered. A release that was no single where one was
/// wanted is still taken as a pack: one that gathers a season, and one in place of a pack.
#[tokio::test]
async fn a_pack_that_was_no_single_is_still_taken_as_a_pack() {
    for gathers in [true, false] {
        let copies = if gathers {
            vec![
                single("h1", E1, q720_web(), english()),
                single("h2", E2, q720_web(), english()),
            ]
        } else {
            // It holds a file DMM could not place, so no pack replaces it whole for now.
            let mut held =
                Shelf::episodes(&[(E1, q720_web(), english()), (E2, q720_web(), english())]);
            if let Files::Read(files) = &mut held.1.files {
                files.push(crate::torrents::fixtures::unplaced("extras.mkv", 1_000));
            }
            vec![held]
        };
        let mut pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&[E1, E2]));
        pack.candidate.description = "S.2019.Complete.1080p.WEB-DL.x265\nRD+".into();
        let shelf = Shelf::with_slots(copies, vec![pack]).await;
        for pass in 1..=3 {
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hpack"], "gathers: {gathers}, pass {pass}");
        }
        if gathers {
            shelf.airs(&[E1, E2]);
        } else {
            let without = |rec: &mut TorrentRecord| {
                if let Files::Read(files) = &mut rec.files {
                    files.pop();
                }
                true
            };
            let store = &shelf.app.store;
            store.update_torrent("hold".into(), without).await.unwrap();
        }
        shelf.pass().await;
        assert_eq!(shelf.added(), ["hpack", "hpack"], "gathers: {gathers}");
        assert_eq!(shelf.holds().await, ["hpack"], "gathers: {gathers}");
    }
}

/// Ruling 55: a release that holds another episode than the one it was staged for is that
/// episode's single, and is still taken for it.
#[tokio::test]
async fn a_single_of_another_episode_is_still_taken_for_that_one() {
    let copies = vec![
        single("h1", E1, q720_web(), english()),
        single("h2", E2, q720_web(), english()),
    ];
    let of_the_second = || offer(episode_wanted(E2), "hnew", "1080p.WEB-DL", english());
    let misfiled = Offer {
        wanted: episode_wanted(E1),
        ..of_the_second()
    };
    // Listed last: its file is the one the torrent has.
    let shelf = Shelf::with_slots(copies, vec![misfiled, of_the_second()]).await;
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hnew", "hnew"]);
    assert_eq!(shelf.serves(slot_of(E1)).await, "h1");
    assert_eq!(shelf.serves(slot_of(E2)).await, "hnew");
    shelf.pass().await;
    assert_eq!(shelf.added(), ["hnew", "hnew"], "the next pass");
}

/// Ruling 62 of the points plan: a release passed over because it gave no answer on three passes
/// is tried again a week after the third, and its count starts from nothing. A count that never
/// got to three goes a week after its last pass, at the next note of any release.
#[tokio::test(start_paused = true)]
async fn a_release_that_gave_no_answer_is_tried_again_after_a_week() {
    for fault in [
        Some(Fault::SelectionFails),
        Some(Fault::Refused(502)),
        Some(Fault::LookupFails(404)),
        Some(Fault::LookupFails(408)),
        Some(Fault::LookupFails(502)),
        None,
    ] {
        // Without a fault its check gives no answer.
        let mute = Offer {
            tracks: fault.map(|_| english().tracks),
            fault,
            ..offer(FILM_WANTED, "hmute", "1080p.WEB-DL", english())
        };
        let shelf = Shelf::film(q720_web(), english(), vec![mute]).await;
        let key = |hash: &str| unanswered_key(MediaKind::Movie, SET_FILM, hash);
        let other = Unanswered {
            passes: 2,
            last: now_secs(),
        };
        with_memo(&UNANSWERED, &shelf.app, |m| m.insert(key("hother"), other));
        let added_after = async |days: u64, passes: usize| {
            days_pass_in_memory(&shelf.app, days);
            for _ in 0..passes {
                shelf.pass().await;
            }
            shelf.added().len()
        };
        assert_eq!(added_after(0, 5).await, 3, "{fault:?}");
        assert_eq!(added_after(6, 1).await, 3, "{fault:?}: six days later");
        assert_eq!(added_after(1, 5).await, 6, "{fault:?}: a week later");
        let held = with_memo(&UNANSWERED, &shelf.app, |m| m.clone());
        assert_eq!(held.len(), 1, "{fault:?}: {held:?}");
        assert_eq!(held[&key("hmute")].passes, 3, "{fault:?}");
    }
}

/// Ruling 62: three passes count only when no two of them are a week or more apart.
#[tokio::test(start_paused = true)]
async fn passes_with_no_answer_a_week_apart_do_not_add_up() {
    let bad = offer(FILM_WANTED, "hbad", "1080p.WEB-DL", english());
    let bad = faulty(bad, Fault::SelectionFails);
    let shelf = Shelf::film(q720_web(), english(), vec![bad]).await;
    for pass in 1..=5 {
        shelf.pass().await;
        assert_eq!(shelf.added().len(), pass);
        days_pass_in_memory(&shelf.app, 7);
    }
}

/// Ruling 51: a release is remembered only when the debrid service says it is not ready. When
/// every lookup after the add fails, that says nothing of the release.
#[tokio::test(start_paused = true)]
async fn a_release_nobody_answered_for_is_not_remembered_as_of_no_use() {
    for (answered, remembered) in [(None, true), (Some(1), false)] {
        let provider = MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "t1".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                status: "downloading".into(),
                ..Default::default()
            }),
            fail_info_after: answered,
            ..Default::default()
        };
        let scraper = Arc::new(MockScraper::default());
        let app = app_with(scraper, Arc::new(provider), mem_store().await);
        let film = (MediaKind::Movie, SET_FILM);
        let all = FileSelection::AllVideos;
        let staged = stage_for_the_pass(&UpgradePass::new(&app), film, "hnew", all).await;
        assert!(matches!(staged, Err(UpgradeSkip::NoChange(_))));
        let noted = was_of_no_use(&app, film.0, film.1, "hnew", NoUse::Title);
        assert_eq!(noted, remembered, "answered: {answered:?}");
    }
}

/// Ruling 51: an admin's pick and a fetch of a missing title do not ask whether a release was
/// of no use to an upgrade, and a pick that was not ready says nothing to the upgrades.
#[tokio::test(start_paused = true)]
async fn a_pick_and_a_fetch_do_not_ask_what_was_of_no_use() {
    let new = || {
        vec![not_ready(offer(
            FILM_WANTED,
            "hnew",
            "1080p.WEB-DL",
            english(),
        ))]
    };
    let shelf = Shelf::film(q720_web(), english(), new()).await;
    let remembered =
        |app: &AppState| was_of_no_use(app, MediaKind::Movie, SET_FILM, "hnew", NoUse::Title);
    let staged_by_a_pick = async || {
        let store = &shelf.app.store;
        pick_request(store, "hnew", crate::picking::PickState::Checking).await;
        let requests = store.try_pick_requests().await.unwrap();
        let areq = AcquireRequest {
            imdb_id: "tt0027205".into(),
            ..movie_req()
        };
        let cand = release::parse(&shelf.offers.found[0].1);
        let config = shelf.app.config.get();
        let film = release::Holds::Film;
        let staged = stage_pick(&shelf.app, &config, &requests[0], &areq, &cand, film).await;
        assert!(matches!(staged, Err(PickStaging::NotReady)));
        shelf.added().len()
    };
    assert_eq!(staged_by_a_pick().await, 1);
    assert!(!remembered(&shelf.app), "a pick notes nothing");
    shelf.pass().await;
    shelf.pass().await;
    assert_eq!(shelf.added().len(), 2, "an upgrade stages it once");
    assert!(remembered(&shelf.app));
    assert_eq!(staged_by_a_pick().await, 3, "a pick stages it all the same");
    let request = AcquireRequest {
        imdb_id: format!("tt{SET_FILM}"),
        ..movie_req()
    };
    shelf.app.store.forget_torrent("hold".into()).await.unwrap();
    shelf.app.engine.acquire(request).await;
    assert_eq!(shelf.added().len(), 4, "and so does a fetch");
}

/// Ruling 51 at the sites that stage a pack: for one in place of a pack, one in place of a pack
/// of a ruled-out kind that an admin picked or not, and one that gathers a season.
#[tokio::test(start_paused = true)]
async fn a_pack_that_was_not_ready_is_not_staged_again_for_a_week() {
    let episodes = season(2);
    let pack_of = |quality: QualitySummary| {
        vec![Shelf::episodes(&[
            (E1, quality.clone(), english()),
            (E2, quality, english()),
        ])]
    };
    for (case, held) in [
        ("a pack", pack_of(q720_web())),
        ("a pack on Never", pack_of(q2160_remux())),
        ("a picked pack on Never", pack_of(q2160_remux())),
        (
            "a season of singles",
            vec![
                single("h1", E1, q1080_web(), english()),
                single("h2", E2, q1080_web(), english()),
            ],
        ),
    ] {
        let pack = pack_offer("hpack", "1080p.WEB-DL", &in_english_pack(&episodes));
        let shelf = Shelf::with_slots(held, vec![not_ready(pack)]).await;
        if case == "a picked pack on Never" {
            pick_what_is_served(&shelf.app.store).await;
        }
        shelf.airs(&episodes);
        for pass in 1..=3 {
            shelf.pass().await;
            assert_eq!(shelf.added(), ["hpack"], "{case}, pass {pass}");
        }
    }
}

/// Ruling 52 of the points plan: a file nothing can read has no reading to note a search on, so
/// the time of its search is kept in memory. Each AVI of a ruled-out kind, a film, and every
/// one of a pack, then waits its week like a file that was read, and so does an unchecked one.
#[tokio::test]
async fn an_avi_whose_search_found_nothing_waits_a_week_too() {
    let sd = QualitySummary {
        resolution: 480,
        ..unverified(q720_web())
    };
    let film = film_file_of("M.2020.avi", SET_FILM, sd.clone());
    let film = crate::torrents::fixtures::added_directly(vec![the_film(SET_FILM)], vec![film]);
    let files = season(10)
        .into_iter()
        .map(|ep| episode_file_of(&format!("S.S01E{:02}.avi", ep.1), &[ep], sd.clone()))
        .collect();
    let pack = crate::torrents::fixtures::added_directly(vec![the_show()], files);
    for (record, never, searches) in [
        (film.clone(), true, 1),
        (film, false, 1),
        (pack.clone(), true, 10),
        (pack, false, 1),
    ] {
        let case = format!("{} file(s), never: {never}", record.read_files().len());
        let shelf = Shelf::with_slots(vec![("hold", record, vec![])], vec![]).await;
        rule_out(&shelf, |p| p.p480.never = never).await;
        for (pass, days, searches) in [(1, 0, searches), (2, 6, 0), (3, 1, searches), (4, 0, 0)] {
            days_pass_in_memory(&shelf.app, days);
            shelf.pass().await;
            assert_eq!(shelf.asked().len(), searches, "{case}, pass {pass}");
        }
        if never {
            // A change of the points ends the wait once its day is over.
            days_pass_in_memory(&shelf.app, 2);
            points_changed(&shelf.app.store, 2 * DAY + 3600).await;
            shelf.pass().await;
            assert_eq!(shelf.asked().len(), searches, "{case}, other points");
        }
        let rows = shelf.app.store.all_readings().await;
        assert!(rows.is_empty(), "{case}: no row says a file was read");
    }
}

/// Ruling AL: a release whose check gives no answer ends the visit on three passes, as before.
/// On the fourth it is passed over, for a week (ruling 62 of the points plan,
/// `a_release_that_gave_no_answer_is_tried_again_after_a_week`), and the release below it is
/// staged. The file is a film's, an episode's held alone and one of a pack.
#[tokio::test]
async fn a_release_whose_check_never_answers_is_passed_over_from_the_fourth_pass() {
    let offers = |wanted| {
        let mute = Offer {
            tracks: None,
            ..offer(wanted, "hmute", "1080p.BluRay", english())
        };
        vec![mute, offer(wanted, "hnext", "1080p.WEB-DL", english())]
    };
    for (shelf, _, wanted) in held_in_russian(offers).await {
        for pass in 1..=3 {
            shelf.pass().await;
            assert_eq!(
                shelf.added(),
                vec!["hmute"; pass],
                "{wanted:?}, pass {pass}"
            );
        }
        shelf.pass().await;
        let added = shelf.added();
        assert_eq!(added, ["hmute", "hmute", "hmute", "hnext"], "{wanted:?}");
        assert!(
            shelf.holds().await.contains(&"hnext".to_string()),
            "{wanted:?}"
        );
    }
}
