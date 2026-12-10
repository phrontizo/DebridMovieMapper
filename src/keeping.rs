//! What keeps a torrent in the library: which titles are kept, which torrents the list rule
//! removes, which titles wait to go on the designated user's list, and which torrents dedup leaves
//! alone. The rule numbers are those of the design
//! `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.
//!
//! Every function here is pure: the callers read the records, the lists and the provider listing.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::store::ListSnapshot;
use crate::tasks::media_type_of;
use crate::torrents::{Files, Origin, TorrentRecord};
use crate::vfs::MediaType;
use crate::wanted::removal_due;

/// A title, as `(media type, TMDB id)`.
pub type TitleKey = (MediaType, u64);

/// Rule 26 and ruling 21: every title that a counting torrent holds as its own
/// (`own_titles`) and that is on no list (`listed`) and has no leaving time (`leaving`): a title
/// a torrent added directly holds, or the title a torrent DMM fetched was fetched for. Such a title
/// goes on the designated user's list, and until it does it is kept. A title that only came along
/// inside torrents DMM fetched for other titles is not one (rule 27, [`only_came_along`]).
pub fn waiting_for_the_designated_user(
    records: &[(String, TorrentRecord)],
    listed: &HashSet<TitleKey>,
    leaving: &HashMap<TitleKey, u64>,
) -> BTreeSet<TitleKey> {
    records
        .iter()
        .filter(|(_, rec)| rec.counts())
        .flat_map(|(_, rec)| own_titles(rec))
        .filter(|key| !listed.contains(key) && !leaving.contains_key(key))
        .collect()
}

/// Rule 27: whether the title `key` is in the library only through torrents DMM fetched for other
/// titles: at least one counting record holds it, and none holds it as its own (`own_titles`).
/// Such a title goes on nobody's list and gets no leaving time, so first-start setup gives it no
/// row. A title a counting record holds, on no list and with no leaving time, therefore either
/// waits for the designated user or only came along, never both.
pub fn only_came_along(records: &[(String, TorrentRecord)], key: &TitleKey) -> bool {
    let mut holding = records
        .iter()
        .map(|(_, rec)| rec)
        .filter(|rec| rec.counts() && rec.title_keys().contains(key))
        .peekable();
    holding.peek().is_some() && holding.all(|rec| !own_titles(rec).contains(key))
}

/// The titles the record holds as its own (ruling 21): every title of a torrent added directly,
/// and of a torrent DMM fetched the title it was fetched for. That is the title `fetched_for` names
/// when the record holds it, else, while its files are unread, its one title. Whether DMM fetched
/// it is read from `origin` alone.
fn own_titles(rec: &TorrentRecord) -> Vec<TitleKey> {
    match rec.origin {
        Origin::AddedDirectly => rec.title_keys(),
        Origin::Fetched => {
            let named = rec
                .fetched_for
                .filter(|f| rec.holds(f.kind, f.tmdb_id))
                .map(|f| (media_type_of(f.kind), f.tmdb_id));
            let unread_one = match (&rec.files, rec.titles.as_slice()) {
                (Files::Unread { .. }, [only]) => Some((media_type_of(only.kind), only.tmdb_id)),
                _ => None,
            };
            named.or(unread_one).into_iter().collect()
        }
    }
}

/// Rule 23: the titles that are kept at `now`. A title is kept while it is on a list (`listed`),
/// while its leaving time is less than `removal_delay_secs` old ([`crate::wanted::removal_due`]),
/// or while it waits to go on the designated user's list ([`waiting_for_the_designated_user`]).
pub fn kept_titles(
    records: &[(String, TorrentRecord)],
    listed: &HashSet<TitleKey>,
    leaving: &HashMap<TitleKey, u64>,
    now: u64,
    removal_delay_secs: u64,
) -> HashSet<TitleKey> {
    let mut kept = listed.clone();
    kept.extend(
        leaving
            .iter()
            .filter(|(_, since)| !removal_due(Some(**since), now, removal_delay_secs))
            .map(|(key, _)| key.clone()),
    );
    kept.extend(waiting_for_the_designated_user(records, listed, leaving));
    kept
}

/// Rule 24: the titles whose delay has run out at `now`: on no list (`listed`), with a leaving time
/// at least `removal_delay_secs` old ([`crate::wanted::removal_due`]). A title whose leaving time is
/// within its delay is kept instead ([`kept_titles`]).
pub fn titles_due(
    listed: &HashSet<TitleKey>,
    leaving: &HashMap<TitleKey, u64>,
    now: u64,
    removal_delay_secs: u64,
) -> HashSet<TitleKey> {
    leaving
        .iter()
        .filter(|(key, since)| {
            !listed.contains(*key) && removal_due(Some(**since), now, removal_delay_secs)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// The lists as the functions here read them: the titles on any user's list, and each leaving
/// title's leaving time.
pub fn listed_and_leaving(lists: &ListSnapshot) -> (HashSet<TitleKey>, HashMap<TitleKey, u64>) {
    let listed = lists
        .entries
        .iter()
        .map(|e| (e.media_type.clone(), e.tmdb_id))
        .collect();
    let leaving = lists
        .leaving
        .iter()
        .map(|(media_type, id, since)| ((media_type.clone(), *id), *since))
        .collect();
    (listed, leaving)
}

/// One torrent the list rule removes ([`list_rule_removals`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListRemoval {
    /// The torrent's hash, as the record is kept under it.
    pub hash: String,
    /// Whether the torrent is in the debrid account. One that is not has nothing to delete, and
    /// only its record goes.
    pub in_account: bool,
    /// The titles it holds whose delay has run out, sorted.
    pub due: Vec<TitleKey>,
}

/// Rules 22, 24 and 25: the torrents the list rule removes, each whole. A counting record is named
/// when it holds a title in `due` and no title in `kept`, and its files have been read or its
/// torrent is not in `present` (the lowercased hashes of the provider listing). A torrent in the
/// account whose files are unread is left alone. A record that is only shown is never named.
pub fn list_rule_removals(
    records: &[(String, TorrentRecord)],
    kept: &HashSet<TitleKey>,
    due: &HashSet<TitleKey>,
    present: &HashSet<String>,
) -> Vec<ListRemoval> {
    records
        .iter()
        .filter(|(_, rec)| rec.counts())
        .filter_map(|(hash, rec)| {
            let titles = rec.title_keys();
            if titles.iter().any(|t| kept.contains(t)) {
                return None;
            }
            let mut held_due: Vec<TitleKey> =
                titles.into_iter().filter(|t| due.contains(t)).collect();
            if held_due.is_empty() {
                return None;
            }
            let in_account = present.contains(&hash.to_ascii_lowercase());
            if in_account && !rec.files_read() {
                return None;
            }
            held_due.sort();
            held_due.dedup();
            Some(ListRemoval {
                hash: hash.clone(),
                in_account,
                due: held_due,
            })
        })
        .collect()
}

/// Rule 31: whether the torrent is protected: it was added directly and holds a file DMM could not
/// place ([`TorrentRecord::holds_unplaced_file`]). Dedup never removes a protected torrent
/// (`tasks::plan_dedup`), and the list rule still does ([`list_rule_removals`]). A torrent
/// DMM fetched is never protected.
pub fn protected(rec: &TorrentRecord) -> bool {
    rec.origin == Origin::AddedDirectly && rec.holds_unplaced_file()
}

/// The hashes of the counting records that hold the title `key` (rule 5), in the order of
/// `records`.
pub fn holders(records: &[(String, TorrentRecord)], key: &TitleKey) -> Vec<String> {
    records
        .iter()
        .filter(|(_, rec)| rec.counts() && rec.title_keys().contains(key))
        .map(|(hash, _)| hash.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrents::fixtures::{added_directly, fetched, film, film_file, show};
    use crate::torrents::{Files, HeldTitle};

    const SKYFALL: u64 = 37724;
    const QUANTUM: u64 = 10764;
    const SPECTRE: u64 = 206647;
    const BREAKING_BAD: u64 = 1396;
    const GB: u64 = 1_000_000_000;

    fn skyfall() -> HeldTitle {
        film(SKYFALL, "Skyfall", "2012")
    }

    fn quantum() -> HeldTitle {
        film(QUANTUM, "Quantum of Solace", "2008")
    }

    fn spectre() -> HeldTitle {
        film(SPECTRE, "Spectre", "2015")
    }

    fn movie(id: u64) -> TitleKey {
        (MediaType::Movie, id)
    }

    /// A torrent of one film, its file read.
    fn single(origin: Origin, title: HeldTitle) -> TorrentRecord {
        let file = film_file("film.mkv", 8 * GB, title.tmdb_id);
        match origin {
            Origin::Fetched => fetched(&title, vec![title.clone()], vec![file]),
            Origin::AddedDirectly => added_directly(vec![title], vec![file]),
        }
    }

    /// A torrent of several films, each file placed on its film.
    fn set(origin: Origin, titles: Vec<HeldTitle>) -> TorrentRecord {
        let files = titles
            .iter()
            .map(|t| film_file(&format!("{}.mkv", t.title), 8 * GB, t.tmdb_id))
            .collect();
        match origin {
            Origin::Fetched => fetched(&titles[0], titles.clone(), files),
            Origin::AddedDirectly => added_directly(titles, files),
        }
    }

    fn records(of: Vec<(&str, TorrentRecord)>) -> Vec<(String, TorrentRecord)> {
        of.into_iter().map(|(h, r)| (h.to_string(), r)).collect()
    }

    fn keys(of: &[TitleKey]) -> HashSet<TitleKey> {
        of.iter().cloned().collect()
    }

    fn hashes(of: &[&str]) -> HashSet<String> {
        of.iter().map(|h| h.to_string()).collect()
    }

    fn removal(hash: &str, in_account: bool, due: &[TitleKey]) -> ListRemoval {
        ListRemoval {
            hash: hash.to_string(),
            in_account,
            due: due.to_vec(),
        }
    }

    #[test]
    fn a_listed_title_a_title_inside_its_delay_and_one_waiting_for_the_designated_user_are_kept() {
        let records = records(vec![
            ("listed", single(Origin::Fetched, skyfall())),
            ("leaving", single(Origin::Fetched, quantum())),
            ("hand", single(Origin::AddedDirectly, spectre())),
        ]);
        let listed = keys(&[movie(SKYFALL)]);
        let leaving = HashMap::from([(movie(QUANTUM), 100)]);

        assert_eq!(
            waiting_for_the_designated_user(&records, &listed, &leaving),
            BTreeSet::from([movie(SPECTRE)])
        );
        assert_eq!(
            kept_titles(&records, &listed, &leaving, 100 + 999, 1_000),
            keys(&[movie(SKYFALL), movie(QUANTUM), movie(SPECTRE)])
        );
        assert!(
            kept_titles(&records, &HashSet::new(), &HashMap::new(), 0, 0).contains(&movie(SPECTRE)),
            "a hand-added title on no list and with no leaving time waits, and is kept"
        );
    }

    #[test]
    fn a_title_past_its_delay_is_not() {
        let records = records(vec![("leaving", single(Origin::Fetched, quantum()))]);
        let leaving = HashMap::from([(movie(QUANTUM), 100)]);
        assert!(
            kept_titles(&records, &HashSet::new(), &leaving, 100 + 999, 1_000)
                .contains(&movie(QUANTUM))
        );
        assert!(
            kept_titles(&records, &HashSet::new(), &leaving, 100 + 1_000, 1_000).is_empty(),
            "the delay has run out"
        );
        assert!(
            kept_titles(&records, &HashSet::new(), &leaving, 100, 0).is_empty(),
            "a zero delay runs out at once"
        );
        assert!(
            kept_titles(&records, &keys(&[movie(QUANTUM)]), &leaving, u64::MAX, 0)
                .contains(&movie(QUANTUM)),
            "a listed title is kept whatever its leaving time says"
        );
        assert!(titles_due(&HashSet::new(), &leaving, 100 + 999, 1_000).is_empty());
        assert_eq!(
            titles_due(&HashSet::new(), &leaving, 100 + 1_000, 1_000),
            keys(&[movie(QUANTUM)]),
            "due once its delay has run out"
        );
        assert!(
            titles_due(&keys(&[movie(QUANTUM)]), &leaving, u64::MAX, 0).is_empty(),
            "a listed title is never due"
        );
    }

    /// Rule 27: a film that is in the library only through a torrent DMM fetched for another film
    /// neither waits for the designated user nor is kept. Held by a torrent added directly too, it
    /// waits.
    #[test]
    fn a_title_that_only_came_along_is_not_kept_and_does_not_wait() {
        let came_along = records(vec![(
            "set",
            set(Origin::Fetched, vec![skyfall(), quantum()]),
        )]);
        let listed = keys(&[movie(SKYFALL)]);
        assert!(waiting_for_the_designated_user(&came_along, &listed, &HashMap::new()).is_empty());
        assert_eq!(
            kept_titles(&came_along, &listed, &HashMap::new(), 0, 0),
            keys(&[movie(SKYFALL)])
        );
        assert!(only_came_along(&came_along, &movie(QUANTUM)));
        assert!(
            !only_came_along(&came_along, &movie(SKYFALL)),
            "the set was fetched for Skyfall"
        );
        assert!(
            !only_came_along(&came_along, &movie(SPECTRE)),
            "not in the library at all"
        );

        let mut also_by_hand = came_along.clone();
        also_by_hand.push(("hand".to_string(), single(Origin::AddedDirectly, quantum())));
        assert_eq!(
            waiting_for_the_designated_user(&also_by_hand, &listed, &HashMap::new()),
            BTreeSet::from([movie(QUANTUM)])
        );
        assert!(!only_came_along(&also_by_hand, &movie(QUANTUM)));
    }

    /// Ruling 21: a title DMM fetched for itself that is on no list and has no leaving time waits
    /// for the designated user, as a title a torrent added directly holds does. In a set fetched
    /// for one film, the films that came along still wait for nobody. A record with unread files
    /// was fetched for its one title. A fetched record whose `fetched_for` names no title it holds
    /// was fetched for none of them. Every held title on no list and with no leaving time either
    /// waits or only came along, never both.
    #[test]
    fn a_title_dmm_fetched_for_itself_that_is_on_no_list_waits_for_the_designated_user() {
        let unread = TorrentRecord {
            fetched_for: None,
            files: Files::Unread {
                episodes: Vec::new(),
                quality: None,
            },
            ..fetched(&spectre(), vec![spectre()], Vec::new())
        };
        let none_held = TorrentRecord {
            fetched_for: None,
            ..single(Origin::Fetched, film(1, "Dr. No", "1962"))
        };
        let records = records(vec![
            ("set", set(Origin::Fetched, vec![skyfall(), quantum()])),
            ("unread", unread),
            ("none-held", none_held),
        ]);
        let nothing_listed = HashSet::new();
        let no_leaving = HashMap::new();

        let waiting = waiting_for_the_designated_user(&records, &nothing_listed, &no_leaving);
        assert_eq!(waiting, BTreeSet::from([movie(SKYFALL), movie(SPECTRE)]));
        assert_eq!(
            kept_titles(&records, &nothing_listed, &no_leaving, 0, 0),
            keys(&[movie(SKYFALL), movie(SPECTRE)])
        );
        for (_, rec) in &records {
            for title in rec.title_keys() {
                assert_ne!(
                    waiting.contains(&title),
                    only_came_along(&records, &title),
                    "{title:?} must either wait or only have come along"
                );
            }
        }
        assert!(only_came_along(&records, &movie(QUANTUM)));
        assert!(only_came_along(&records, &movie(1)));
    }

    #[test]
    fn a_torrent_goes_when_a_title_it_holds_is_due_and_none_is_kept() {
        let records = records(vec![
            ("fetched", set(Origin::Fetched, vec![skyfall(), quantum()])),
            (
                "hand",
                set(Origin::AddedDirectly, vec![spectre(), skyfall()]),
            ),
        ]);
        let due = keys(&[movie(SKYFALL), movie(SPECTRE)]);
        assert_eq!(
            list_rule_removals(
                &records,
                &HashSet::new(),
                &due,
                &hashes(&["fetched", "hand"])
            ),
            vec![
                removal("fetched", true, &[movie(SKYFALL)]),
                removal("hand", true, &[movie(SKYFALL), movie(SPECTRE)]),
            ]
        );
    }

    #[test]
    fn a_torrent_stays_while_it_holds_one_kept_title() {
        let records = records(vec![
            ("set", set(Origin::Fetched, vec![quantum(), skyfall()])),
            ("single", single(Origin::Fetched, skyfall())),
        ]);
        assert_eq!(
            list_rule_removals(
                &records,
                &keys(&[movie(QUANTUM)]),
                &keys(&[movie(SKYFALL)]),
                &hashes(&["set", "single"])
            ),
            vec![removal("single", true, &[movie(SKYFALL)])],
            "the set holds the kept Quantum of Solace"
        );
        assert_eq!(
            holders(&records, &movie(SKYFALL)),
            vec!["set".to_string(), "single".to_string()]
        );
        assert_eq!(holders(&records, &movie(QUANTUM)), vec!["set".to_string()]);
    }

    #[test]
    fn a_torrent_that_holds_no_due_title_is_never_named() {
        let unmatched = TorrentRecord {
            titles: Vec::new(),
            ..added_directly(Vec::new(), vec![film_file("x.mkv", GB, 1)])
        };
        let records = records(vec![
            ("set", set(Origin::Fetched, vec![skyfall(), quantum()])),
            ("unmatched", unmatched),
            (
                "show",
                added_directly(vec![show(BREAKING_BAD, "Breaking Bad", "2008")], Vec::new()),
            ),
        ]);
        assert!(list_rule_removals(
            &records,
            &HashSet::new(),
            &keys(&[movie(SPECTRE), (MediaType::Show, SKYFALL)]),
            &hashes(&["set", "unmatched", "show"])
        )
        .is_empty());
    }

    /// Review focus 5: a torrent whose files DMM has not read is left alone while it is in the
    /// account, and its record goes once the torrent is gone from it.
    #[test]
    fn a_torrent_in_the_account_with_unread_files_is_not_removed_and_one_gone_from_it_is() {
        let unread = TorrentRecord {
            files: Files::Unread {
                episodes: Vec::new(),
                quality: None,
            },
            ..fetched(&skyfall(), vec![skyfall()], Vec::new())
        };
        let records = records(vec![("unread", unread)]);
        let due = keys(&[movie(SKYFALL)]);
        assert!(
            list_rule_removals(&records, &HashSet::new(), &due, &hashes(&["unread"])).is_empty()
        );
        assert_eq!(
            list_rule_removals(&records, &HashSet::new(), &due, &HashSet::new()),
            vec![removal("unread", false, &[movie(SKYFALL)])]
        );
    }

    /// Rule 31: a torrent added directly is protected while it holds a file placed on nothing, or a
    /// show's file that maps to no episode. A smaller file of a film beside the film's copy does not
    /// protect it, and a torrent DMM fetched is never protected.
    #[test]
    fn a_torrent_added_directly_that_holds_a_file_dmm_could_not_place_is_protected() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{beside, episode_file, unplaced};
        let skyfall_file = || film_file("Skyfall.mkv", 8 * GB, SKYFALL);
        let home_video = || unplaced("Home.Video.mkv", GB);
        let bb = show(BREAKING_BAD, "Breaking Bad", "2008");
        let pack_files = || {
            vec![
                episode_file("BB/S01E01.mkv", GB, BREAKING_BAD, &[(1, 1)]),
                beside("BB/Special.mkv", GB, MediaKind::Series, BREAKING_BAD),
            ]
        };

        assert!(protected(&added_directly(
            vec![skyfall()],
            vec![skyfall_file(), home_video()]
        )));
        assert!(protected(&added_directly(vec![bb.clone()], pack_files())));
        assert!(!protected(&added_directly(
            vec![skyfall()],
            vec![
                skyfall_file(),
                beside("Skyfall.Alternate.Cut.mkv", GB, MediaKind::Movie, SKYFALL),
            ]
        )));
        assert!(!protected(&added_directly(
            vec![skyfall()],
            vec![skyfall_file()]
        )));
        assert!(!protected(&fetched(
            &skyfall(),
            vec![skyfall()],
            vec![skyfall_file(), home_video()]
        )));
        assert!(!protected(&fetched(&bb, vec![bb.clone()], pack_files())));
    }

    /// Ruling 14: whether DMM fetched a torrent is read from `origin` alone. A pack added directly
    /// that an account move brought over carries the episode it is checked by in `fetched_for`, and
    /// is still protected; a fetched pack that names nothing in `fetched_for` is still not.
    #[test]
    fn protected_reads_how_a_torrent_arrived_from_origin_alone() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{beside, episode_file};
        use crate::torrents::FetchedFor;
        let bb = show(BREAKING_BAD, "Breaking Bad", "2008");
        let pack_files = || {
            vec![
                episode_file("BB/S01E01.mkv", GB, BREAKING_BAD, &[(1, 1)]),
                beside("BB/Special.mkv", GB, MediaKind::Series, BREAKING_BAD),
            ]
        };
        let moved = TorrentRecord {
            fetched_for: Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: BREAKING_BAD,
                season: Some(1),
                episode: Some(1),
            }),
            ..added_directly(vec![bb.clone()], pack_files())
        };
        assert!(protected(&moved));
        let fetched_naming_nothing = TorrentRecord {
            fetched_for: None,
            ..fetched(&bb, vec![bb.clone()], pack_files())
        };
        assert!(!protected(&fetched_naming_nothing));
    }

    #[test]
    fn a_record_that_is_only_shown_keeps_nothing_and_is_never_removed() {
        let shown = |rec: TorrentRecord| TorrentRecord {
            shown_only: true,
            ..rec
        };
        let records = records(vec![
            (
                "shown-hand",
                shown(single(Origin::AddedDirectly, spectre())),
            ),
            (
                "shown-set",
                shown(set(Origin::AddedDirectly, vec![skyfall(), quantum()])),
            ),
            ("single", single(Origin::Fetched, skyfall())),
        ]);
        // Skyfall, the counting record's title, is leaving past its delay.
        let leaving = HashMap::from([(movie(SKYFALL), 0)]);
        assert!(waiting_for_the_designated_user(&records, &HashSet::new(), &leaving).is_empty());
        assert!(kept_titles(&records, &HashSet::new(), &leaving, 0, 0).is_empty());
        assert_eq!(
            list_rule_removals(
                &records,
                &HashSet::new(),
                &keys(&[movie(SKYFALL), movie(SPECTRE)]),
                &hashes(&["shown-hand", "shown-set", "single"])
            ),
            vec![removal("single", true, &[movie(SKYFALL)])]
        );
        assert_eq!(
            holders(&records, &movie(SKYFALL)),
            vec!["single".to_string()]
        );
        assert!(holders(&records, &movie(SPECTRE)).is_empty());
    }
}
