//! What keeps a torrent in the library: which titles are kept, which torrents the list rule
//! removes, which titles wait to go on the designated user's list, and which torrents dedup leaves
//! alone. The rule numbers are those of the design
//! `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.
//!
//! Every function here is pure: the callers read the records, the lists and the provider listing.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::acquire::FEATURE_MIN_BYTES;
use crate::corrections::{by_listed_path, AllCorrections, Correction};
use crate::numbering::FileNumbering;
use crate::placing::names_the_film;
use crate::scraper::MediaKind;
use crate::store::ListSnapshot;
use crate::tasks::media_type_of;
use crate::torrents::{Files, Origin, Placement, TitleRef, TorrentRecord};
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
pub(crate) fn own_titles(rec: &TorrentRecord) -> Vec<TitleKey> {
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
/// account whose files are unread is left alone. A record that is only shown is never named, and
/// nor is a set DMM could not split ([`is_unsplit_set`], ruling 23 of the plan, read with the
/// release's `corrections`), whatever is due and whether or not `present` holds it: the account
/// mirror forgets the record of a torrent added directly that two listings in a row lack
/// (`tasks::reap_absent_mirror_owned`).
pub fn list_rule_removals(
    records: &[(String, TorrentRecord)],
    kept: &HashSet<TitleKey>,
    due: &HashSet<TitleKey>,
    present: &HashSet<String>,
    corrections: &AllCorrections,
) -> Vec<ListRemoval> {
    records
        .iter()
        .filter(|(hash, rec)| rec.counts() && !is_unsplit_set(rec, corrections.of(hash)))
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

/// Whether the torrent is protected, so that dedup never removes it (`tasks::plan_dedup`), in one
/// of two ways. By rule 31, when it was added directly and holds a file DMM could not place
/// ([`TorrentRecord::holds_unplaced_file`]); the list rule still removes such a torrent
/// ([`list_rule_removals`]), unless it is also a set DMM could not split. By ruling 23 of the
/// plan, when it is a set DMM could not split ([`is_unsplit_set`]), which the list rule never
/// removes either. A torrent in both is never removed by the list rule. A torrent DMM fetched is
/// never protected. A file a person placed ([`placed_by_a_person`], from `corrections`, the
/// release's corrections) is not one DMM could not place, wherever they placed it, so a corrected
/// copy takes part in the removals like any other (rule 19 of the re-match design). With no
/// corrections, as for a release whose row does not decode, every file counts (ruling 9).
///
/// A torrent that holds a file whose name gives only episodes TMDB does not list
/// ([`FileNumbering::NotInTmdb`]) is protected too, however it arrived, while it places no episode
/// of that file's show (rule 12 of `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`
/// and ruling 21): such a file fills no slot, so a copy left with no episode would otherwise be
/// judged by nothing. A copy DMM fetched that places episodes of the show is weighed on them like
/// any other; one added directly keeps rule 31, since such a file is one DMM could not place.
pub fn protected(rec: &TorrentRecord, corrections: &[Correction]) -> bool {
    (rec.origin == Origin::AddedDirectly
        && rec.holds_unplaced_file(&placed_by_a_person(rec, corrections)))
        || is_unsplit_set(rec, corrections)
        || holds_a_file_tmdb_lacks(rec)
}

/// Whether a file of the record has a name that gives only episodes TMDB does not list, beside a
/// show the record places no episode of (ruling 21). It is asked of every record, but it decides
/// only for a copy DMM fetched: one added directly that holds such a file is already kept by rule
/// 31 above. A copy that places episodes of the show is weighed on them like any other.
fn holds_a_file_tmdb_lacks(rec: &TorrentRecord) -> bool {
    let Files::Read(files) = &rec.files else {
        return false;
    };
    let places_episodes_of = |show: Option<u64>| {
        files.iter().any(|f| match f.placement {
            Placement::Episodes { tmdb_id, .. } => show.is_none_or(|id| id == tmdb_id),
            Placement::Nothing { .. } | Placement::Film { .. } => false,
        })
    };
    files
        .iter()
        .filter(|f| f.numbering == FileNumbering::NotInTmdb)
        .any(|f| {
            let show = match f.placement {
                Placement::Nothing { beside } => beside.map(|t| t.tmdb_id),
                Placement::Episodes { tmdb_id, .. } => Some(tmdb_id),
                Placement::Film { .. } => None,
            };
            !places_episodes_of(show)
        })
}

/// The paths of the record's files a person placed: those its release's `corrections` name,
/// paired with the record's files as a listing's files are (`corrections::by_listed_path`, ruling 4
/// of the re-match plan). None while its files are unread.
pub(crate) fn placed_by_a_person(
    rec: &TorrentRecord,
    corrections: &[Correction],
) -> HashSet<String> {
    match &rec.files {
        Files::Read(files) if !corrections.is_empty() => {
            by_listed_path(corrections, &crate::correcting::listing_of_files(files))
                .into_keys()
                .collect()
        }
        _ => HashSet::new(),
    }
}

/// Ruling 23 of the plan: whether the torrent is a set DMM could not split. It was added
/// directly, its files are read, it holds one title, a file is placed on that title as a film, and
/// another video file of at least [`FEATURE_MIN_BYTES`] is a copy of nothing, beside the film or
/// beside no title, whose name does not show it to be the film itself ([`names_the_film`]: the
/// film's own title with the film's year). Ruling 17 splits a torrent only when its names tell two
/// titles apart, so a hand-added torrent of several films whose names give no year, or of an
/// undated film and a smaller dated one, is read as one film with the others beside it. A second
/// cut named with the film's title and year is the film itself, and rule 31 lets its torrent go. A
/// torrent DMM fetched is never one. A file a person placed ([`placed_by_a_person`], from
/// `corrections`) is not such a copy of nothing: a person said what it is.
pub fn is_unsplit_set(rec: &TorrentRecord, corrections: &[Correction]) -> bool {
    let (Origin::AddedDirectly, [film], Files::Read(files)) =
        (rec.origin, rec.titles.as_slice(), &rec.files)
    else {
        return false;
    };
    let by_a_person = placed_by_a_person(rec, corrections);
    let the_films_copy = Placement::Film {
        tmdb_id: film.tmdb_id,
    };
    let the_film = TitleRef {
        kind: MediaKind::Movie,
        tmdb_id: film.tmdb_id,
    };
    let a_copy_of_nothing = |placement: &Placement| match placement {
        Placement::Nothing { beside } => beside.is_none_or(|title| title == the_film),
        Placement::Film { .. } | Placement::Episodes { .. } => false,
    };
    files.iter().any(|f| f.placement == the_films_copy)
        && files.iter().any(|f| {
            f.bytes >= FEATURE_MIN_BYTES
                && a_copy_of_nothing(&f.placement)
                && !by_a_person.contains(&f.path)
                && !names_the_film(&f.path, &film.title, film.year.as_deref())
        })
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

/// The set that keeps a title nobody keeps (rules 24 and 57): a torrent that holds the title and a
/// kept title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaysWith {
    /// The one kept title the set holds, when it holds exactly one.
    pub named: Option<TitleKey>,
    /// How many titles the set holds, the title that stays among them (ruling 10 of the plan).
    pub titles_in_set: usize,
    /// Whether every title the set holds is a film.
    pub all_films: bool,
}

/// Rule 23, with when each kept title stops being kept: the titles [`kept_titles`] gives at `now`,
/// each with `None` for one that stays kept while the lists do not change (on a list, or waiting
/// for the designated user), and with the end of its delay for one kept by its delay, the moment
/// from which [`crate::wanted::removal_due`] calls it due.
pub fn kept_until(
    records: &[(String, TorrentRecord)],
    listed: &HashSet<TitleKey>,
    leaving: &HashMap<TitleKey, u64>,
    now: u64,
    removal_delay_secs: u64,
) -> HashMap<TitleKey, Option<u64>> {
    let mut until: HashMap<TitleKey, Option<u64>> = listed
        .iter()
        .cloned()
        .chain(waiting_for_the_designated_user(records, listed, leaving))
        .map(|key| (key, None))
        .collect();
    for (key, since) in leaving {
        if !until.contains_key(key) && !removal_due(Some(*since), now, removal_delay_secs) {
            until.insert(key.clone(), since.checked_add(removal_delay_secs));
        }
    }
    until
}

/// The counting torrents in the account, by the titles they hold, read once for a page and asked
/// by [`stays_with`] and [`stays_in_an_unsplit_set`] for each title on no list. A placed torrent
/// DMM is still checking (`Pending`) holds its titles as one that is in does, since the tree
/// serves them all (rule 6).
pub struct TorrentsByTitle {
    /// Each such torrent, in the order of its lowercased hash.
    torrents: Vec<HeldTitles>,
    /// Where the torrents that hold each title are in `torrents`, in that order.
    by_title: HashMap<TitleKey, Vec<usize>>,
}

/// One torrent of [`TorrentsByTitle`].
struct HeldTitles {
    /// The titles it holds.
    titles: BTreeSet<TitleKey>,
    /// Whether every title it holds is a film.
    all_films: bool,
    /// Whether it is a set DMM could not split ([`is_unsplit_set`]).
    unsplit: bool,
}

impl TorrentsByTitle {
    /// The counting records of `records` whose torrent is in `present`, the lowercased hashes of
    /// the provider listing, each read with its release's `corrections`.
    pub fn new(
        records: &[(String, TorrentRecord)],
        present: &HashSet<String>,
        corrections: &AllCorrections,
    ) -> Self {
        let mut in_account: Vec<(String, &TorrentRecord)> = records
            .iter()
            .filter(|(_, rec)| rec.counts())
            .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec))
            .filter(|(hash, _)| present.contains(hash))
            .collect();
        in_account.sort_by(|a, b| a.0.cmp(&b.0));
        let torrents: Vec<HeldTitles> = in_account
            .into_iter()
            .map(|(hash, rec)| {
                let titles: BTreeSet<TitleKey> = rec.title_keys().into_iter().collect();
                let all_films = titles
                    .iter()
                    .all(|(media_type, _)| *media_type == MediaType::Movie);
                HeldTitles {
                    titles,
                    all_films,
                    unsplit: is_unsplit_set(rec, corrections.of(&hash)),
                }
            })
            .collect();
        let mut by_title: HashMap<TitleKey, Vec<usize>> = HashMap::new();
        for (place, torrent) in torrents.iter().enumerate() {
            for title in &torrent.titles {
                by_title.entry(title.clone()).or_default().push(place);
            }
        }
        TorrentsByTitle { torrents, by_title }
    }
}

/// Rules 24 and 57: why the title `key` stays in the library at `at` although it is not kept
/// then: a torrent of `torrents` that holds it and a title kept at `at`, by `kept`
/// ([`kept_until`]), which the list rule does not remove then. Of several, one with a title kept
/// while the lists do not change comes first, then the one whose kept titles are kept longest,
/// then the first by hash, so that the title a page names is kept at least as long as any other
/// that keeps `key`. `None` for a title kept at `at`, and for one no such torrent holds.
pub fn stays_with(
    key: &TitleKey,
    torrents: &TorrentsByTitle,
    kept: &HashMap<TitleKey, Option<u64>>,
    at: u64,
) -> Option<StaysWith> {
    let kept_at = |title: &TitleKey| kept_end(kept, title, at);
    if kept_at(key).is_some() {
        return None;
    }
    torrents
        .by_title
        .get(key)?
        .iter()
        .filter_map(|&place| {
            let torrent = &torrents.torrents[place];
            let kept_here: Vec<(&TitleKey, u64)> = torrent
                .titles
                .iter()
                .filter_map(|title| kept_at(title).map(|end| (title, end)))
                .collect();
            let lasts = kept_here.iter().map(|(_, end)| *end).max()?;
            let named = match kept_here.as_slice() {
                [(only, _)] => Some((*only).clone()),
                _ => None,
            };
            let set = StaysWith {
                named,
                titles_in_set: torrent.titles.len(),
                all_films: torrent.all_films,
            };
            Some((Reverse(lasts), place, set))
        })
        .min_by_key(|(lasts, place, _)| (*lasts, *place))
        .map(|(_, _, set)| set)
}

/// Ruling 23: whether the title `key` stays in the library at `at` although it is not kept then,
/// because a torrent of `torrents` that holds it is a set DMM could not split ([`is_unsplit_set`]),
/// which the list rule never removes. `false` for a title kept at `at` by `kept` ([`kept_until`]),
/// as [`stays_with`] gives nothing for one.
pub fn stays_in_an_unsplit_set(
    key: &TitleKey,
    torrents: &TorrentsByTitle,
    kept: &HashMap<TitleKey, Option<u64>>,
    at: u64,
) -> bool {
    kept_end(kept, key, at).is_none()
        && torrents
            .by_title
            .get(key)
            .is_some_and(|places| places.iter().any(|&place| torrents.torrents[place].unsplit))
}

/// Until when the title is kept, by `kept` ([`kept_until`]), when it is kept at `at`; one kept
/// while the lists do not change counts as kept longest, until `u64::MAX`. `None` for a title not
/// kept at `at`.
fn kept_end(kept: &HashMap<TitleKey, Option<u64>>, title: &TitleKey, at: u64) -> Option<u64> {
    match kept.get(title) {
        Some(None) => Some(u64::MAX),
        Some(Some(end)) if at < *end => Some(*end),
        _ => None,
    }
}

/// Whether the record holds the title `key` as its own (ruling 21): every title of a torrent added
/// directly, and of a torrent DMM fetched the title it was fetched for ([`own_titles`]). A title's
/// page says of a fetched torrent's copy of such a title that it was fetched for a list (rule 58).
pub fn holds_as_its_own(rec: &TorrentRecord, key: &TitleKey) -> bool {
    own_titles(rec).contains(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::OwnedStatus;
    use crate::torrents::fixtures::{added_directly, fetched, film, film_file, show};
    use crate::torrents::{Files, HeldTitle};

    const SKYFALL: u64 = 37724;
    const QUANTUM: u64 = 10764;
    const SPECTRE: u64 = 206647;
    const BREAKING_BAD: u64 = 1396;
    const TOY_STORY_3: u64 = 10193;
    const GB: u64 = 1_000_000_000;

    /// [`super::protected`] of a release no person corrected.
    fn protected(rec: &TorrentRecord) -> bool {
        super::protected(rec, &[])
    }

    /// [`super::is_unsplit_set`] of a release no person corrected.
    fn is_unsplit_set(rec: &TorrentRecord) -> bool {
        super::is_unsplit_set(rec, &[])
    }

    /// [`super::list_rule_removals`] over releases no person corrected.
    fn list_rule_removals(
        records: &[(String, TorrentRecord)],
        kept: &HashSet<TitleKey>,
        due: &HashSet<TitleKey>,
        present: &HashSet<String>,
    ) -> Vec<ListRemoval> {
        super::list_rule_removals(records, kept, due, present, &AllCorrections::default())
    }

    /// [`TorrentsByTitle::new`] over releases no person corrected.
    fn by_title(records: &[(String, TorrentRecord)], present: &HashSet<String>) -> TorrentsByTitle {
        TorrentsByTitle::new(records, present, &AllCorrections::default())
    }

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

    fn casino() -> HeldTitle {
        film(36557, "Casino Royale", "2006")
    }

    /// [`stays_with`], with `kept` the titles on a list, which stay kept while the lists do not
    /// change.
    fn stays(
        key: &TitleKey,
        records: &[(String, TorrentRecord)],
        kept: &HashSet<TitleKey>,
        present: &HashSet<String>,
    ) -> Option<StaysWith> {
        let kept = kept.iter().map(|key| (key.clone(), None)).collect();
        stays_with(key, &by_title(records, present), &kept, 0)
    }

    /// Rule 57: a title nobody keeps stays with a torrent in the account that holds it and a kept
    /// title, the first by hash of those that keep it as long, and names that title when it is
    /// the set's one kept title. A set that is not in the account, or is only shown, keeps
    /// nothing.
    #[test]
    fn a_title_nobody_keeps_stays_with_the_one_kept_title_of_its_set() {
        let records = records(vec![
            (
                "b-set",
                set(Origin::Fetched, vec![skyfall(), quantum(), spectre()]),
            ),
            ("a-set", set(Origin::Fetched, vec![casino(), quantum()])),
            ("gone", set(Origin::Fetched, vec![spectre(), quantum()])),
            (
                "shown",
                TorrentRecord {
                    shown_only: true,
                    ..set(Origin::AddedDirectly, vec![spectre(), quantum()])
                },
            ),
        ]);
        let present = hashes(&["a-set", "b-set", "shown"]);

        assert_eq!(
            stays(
                &movie(QUANTUM),
                &records,
                &keys(&[movie(SKYFALL)]),
                &present
            ),
            Some(StaysWith {
                named: Some(movie(SKYFALL)),
                titles_in_set: 3,
                all_films: true,
            })
        );
        assert_eq!(
            stays(
                &movie(QUANTUM),
                &records,
                &keys(&[movie(SKYFALL), movie(36557)]),
                &present
            ),
            Some(StaysWith {
                named: Some(movie(36557)),
                titles_in_set: 2,
                all_films: true,
            }),
            "the first set by hash"
        );
        assert_eq!(
            stays(
                &movie(QUANTUM),
                &records,
                &keys(&[movie(SPECTRE)]),
                &hashes(&["a-set", "gone", "shown"])
            ),
            Some(StaysWith {
                named: Some(movie(SPECTRE)),
                titles_in_set: 2,
                all_films: true,
            }),
            "a set in the account that counts"
        );
        assert_eq!(
            stays(
                &movie(QUANTUM),
                &records,
                &keys(&[movie(SPECTRE)]),
                &hashes(&["a-set", "shown"])
            ),
            None,
            "neither a set gone from the account nor one only shown keeps it"
        );
    }

    /// Rule 57: with more than one kept title in the set, none is named.
    #[test]
    fn with_several_kept_titles_none_is_named() {
        let records = records(vec![(
            "set",
            set(
                Origin::AddedDirectly,
                vec![skyfall(), quantum(), spectre(), casino()],
            ),
        )]);
        assert_eq!(
            stays(
                &movie(QUANTUM),
                &records,
                &keys(&[movie(SKYFALL), movie(SPECTRE)]),
                &hashes(&["set"])
            ),
            Some(StaysWith {
                named: None,
                titles_in_set: 4,
                all_films: true,
            })
        );
    }

    #[test]
    fn a_kept_title_and_a_title_in_no_kept_torrent_stay_with_nothing() {
        let records = records(vec![
            ("set", set(Origin::Fetched, vec![skyfall(), quantum()])),
            ("single", single(Origin::Fetched, spectre())),
            ("other", set(Origin::Fetched, vec![spectre(), casino()])),
        ]);
        let kept = keys(&[movie(SKYFALL), movie(QUANTUM)]);
        let present = hashes(&["set", "single", "other"]);
        assert_eq!(
            stays(&movie(QUANTUM), &records, &kept, &present),
            None,
            "a kept title"
        );
        assert_eq!(
            stays(&movie(SPECTRE), &records, &kept, &present),
            None,
            "no torrent that holds it holds a kept title"
        );
        assert_eq!(
            stays(&movie(1), &records, &kept, &present),
            None,
            "not in the library at all"
        );
    }

    /// Ruling 10: a set that holds a show is a set of titles.
    #[test]
    fn a_set_of_films_and_shows_is_not_all_films() {
        let breaking_bad = show(BREAKING_BAD, "Breaking Bad", "2008");
        let records = records(vec![(
            "mixed",
            added_directly(
                vec![skyfall(), breaking_bad, quantum()],
                vec![film_file("Skyfall.mkv", 8 * GB, SKYFALL)],
            ),
        )]);
        assert_eq!(
            stays(
                &movie(QUANTUM),
                &records,
                &keys(&[(MediaType::Show, BREAKING_BAD)]),
                &hashes(&["mixed"])
            ),
            Some(StaysWith {
                named: Some((MediaType::Show, BREAKING_BAD)),
                titles_in_set: 3,
                all_films: false,
            })
        );
    }

    /// Rule 23: each kept title, and when it stops being kept: never while the lists do not change
    /// for a listed title or one waiting for the designated user, and at the end of its delay for
    /// one kept by its delay. The titles are those `kept_titles` gives.
    #[test]
    fn kept_until_says_when_each_kept_title_stops_being_kept() {
        let records = records(vec![
            ("listed", single(Origin::Fetched, skyfall())),
            ("in-delay", single(Origin::Fetched, quantum())),
            ("past", single(Origin::Fetched, casino())),
            ("hand", single(Origin::AddedDirectly, spectre())),
        ]);
        let listed = keys(&[movie(SKYFALL)]);
        let leaving = HashMap::from([(movie(QUANTUM), 500), (movie(36557), 0)]);
        let until = kept_until(&records, &listed, &leaving, 1_000, 1_000);
        assert_eq!(
            until,
            HashMap::from([
                (movie(SKYFALL), None),
                (movie(SPECTRE), None),
                (movie(QUANTUM), Some(1_500)),
            ])
        );
        assert_eq!(
            until.keys().cloned().collect::<HashSet<_>>(),
            kept_titles(&records, &listed, &leaving, 1_000, 1_000)
        );
    }

    /// `kept_until` at `now` 1000 with `listed`, `leaving` and `delay`, over one fetched film for
    /// each title they name, checked against `kept_titles`.
    fn kept_at_1000(
        listed: &[TitleKey],
        leaving: &[(TitleKey, u64)],
        delay: u64,
    ) -> HashMap<TitleKey, Option<u64>> {
        let named: BTreeSet<TitleKey> = listed
            .iter()
            .chain(leaving.iter().map(|(key, _)| key))
            .cloned()
            .collect();
        let records: Vec<(String, TorrentRecord)> = named
            .iter()
            .map(|(_, id)| {
                let title = film(*id, "Film", "2001");
                (format!("hash-{id}"), single(Origin::Fetched, title))
            })
            .collect();
        let listed = keys(listed);
        let leaving: HashMap<TitleKey, u64> = leaving.iter().cloned().collect();
        let until = kept_until(&records, &listed, &leaving, 1_000, delay);
        assert_eq!(
            until.keys().cloned().collect::<HashSet<_>>(),
            kept_titles(&records, &listed, &leaving, 1_000, delay)
        );
        until
    }

    /// With no delay, a title whose leaving time is now or before is due and not kept, and one
    /// whose leaving time is still ahead is kept until that time.
    #[test]
    fn with_no_delay_only_a_leaving_time_still_ahead_is_kept() {
        let until = kept_at_1000(
            &[],
            &[
                (movie(QUANTUM), 1_000),
                (movie(SPECTRE), 999),
                (movie(36557), 1_500),
            ],
            0,
        );
        assert_eq!(until, HashMap::from([(movie(36557), Some(1_500))]));
    }

    /// A leaving time ahead of `now` is kept until its delay has run from it.
    #[test]
    fn a_leaving_time_ahead_of_now_is_kept_until_its_delay_runs_out() {
        let until = kept_at_1000(&[], &[(movie(36557), 1_500)], 100);
        assert_eq!(until, HashMap::from([(movie(36557), Some(1_600))]));
    }

    /// A listed title is kept while the lists do not change, whatever leaving time is left over
    /// from before it went on a list again.
    #[test]
    fn a_listed_title_with_a_leaving_time_left_over_is_kept_with_no_end() {
        let until = kept_at_1000(&[movie(SKYFALL)], &[(movie(SKYFALL), 10)], 100);
        assert_eq!(until, HashMap::from([(movie(SKYFALL), None)]));
        let until = kept_at_1000(&[movie(SKYFALL)], &[(movie(SKYFALL), 950)], 100);
        assert_eq!(until, HashMap::from([(movie(SKYFALL), None)]));
    }

    /// Rule 57, as the controller rules it: of the sets that keep a title, a set with a title that
    /// stays kept while the lists do not change comes first, then the set whose kept titles are
    /// kept longest, then the order by hash. C is in a set with A, in its delay, and in a later
    /// set by hash with B, which is listed: it stays with B, whose set outlasts A's.
    #[test]
    fn a_title_in_two_sets_stays_with_the_set_that_keeps_it_longest() {
        let (a, b, c) = (skyfall(), spectre(), quantum());
        let records = records(vec![
            ("a-set", set(Origin::Fetched, vec![a.clone(), c.clone()])),
            ("b-set", set(Origin::Fetched, vec![b.clone(), c.clone()])),
        ]);
        let torrents = by_title(&records, &hashes(&["a-set", "b-set"]));
        let named = |kept: &HashMap<TitleKey, Option<u64>>| {
            stays_with(&movie(QUANTUM), &torrents, kept, 1_000).and_then(|set| set.named)
        };
        let listed_b = HashMap::from([(movie(SKYFALL), Some(2_000)), (movie(SPECTRE), None)]);
        assert_eq!(named(&listed_b), Some(movie(SPECTRE)));
        let b_later = HashMap::from([(movie(SKYFALL), Some(2_000)), (movie(SPECTRE), Some(3_000))]);
        assert_eq!(
            named(&b_later),
            Some(movie(SPECTRE)),
            "B's delay ends later"
        );
        let a_later = HashMap::from([(movie(SKYFALL), Some(3_000)), (movie(SPECTRE), Some(2_000))]);
        assert_eq!(
            named(&a_later),
            Some(movie(SKYFALL)),
            "A's delay ends later"
        );
        let both_listed = HashMap::from([(movie(SKYFALL), None), (movie(SPECTRE), None)]);
        assert_eq!(
            named(&both_listed),
            Some(movie(SKYFALL)),
            "as long, so the first by hash"
        );
    }

    /// Rule 57: a title stays with its set only while a title of the set is kept at `at`, the
    /// moment the caller asks about: for a title with a leaving time, when its own delay runs out.
    /// Of two titles of one set taken off their lists at different times, the one whose delay ends
    /// first stays with the other; the other is kept by nothing when its own delay ends.
    #[test]
    fn a_title_stays_with_its_set_only_while_a_title_of_it_is_kept_at_the_time_asked() {
        let records = records(vec![(
            "set",
            set(Origin::AddedDirectly, vec![skyfall(), quantum()]),
        )]);
        let torrents = by_title(&records, &hashes(&["set"]));
        let kept = HashMap::from([(movie(SKYFALL), Some(2_000)), (movie(QUANTUM), Some(3_000))]);
        assert_eq!(
            stays_with(&movie(SKYFALL), &torrents, &kept, 2_000).and_then(|set| set.named),
            Some(movie(QUANTUM))
        );
        assert_eq!(stays_with(&movie(QUANTUM), &torrents, &kept, 3_000), None);
        let together =
            HashMap::from([(movie(SKYFALL), Some(2_000)), (movie(QUANTUM), Some(2_000))]);
        assert_eq!(
            stays_with(&movie(SKYFALL), &torrents, &together, 2_000),
            None
        );
        assert_eq!(
            stays_with(&movie(QUANTUM), &torrents, &together, 2_000),
            None
        );
        assert_eq!(
            stays_with(&movie(QUANTUM), &torrents, &kept, 1_000),
            None,
            "a title kept at the time asked stays with nothing"
        );
    }

    /// Rule 6: a set whose files are placed counts for each of its films while DMM still checks
    /// it, as the tree already serves them all, so it keeps its other films as it does once it is
    /// in.
    #[test]
    fn a_placed_set_still_being_checked_keeps_its_films_as_a_settled_one_does() {
        let listed = HashMap::from([(movie(SKYFALL), None)]);
        for status in [OwnedStatus::Pending, OwnedStatus::Verified] {
            let records = records(vec![(
                "set",
                TorrentRecord {
                    status,
                    ..set(Origin::Fetched, vec![skyfall(), quantum()])
                },
            )]);
            let torrents = by_title(&records, &hashes(&["set"]));
            assert_eq!(
                stays_with(&movie(QUANTUM), &torrents, &listed, 0).and_then(|set| set.named),
                Some(movie(SKYFALL)),
                "{status:?}"
            );
        }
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
                beside(
                    "Skyfall.2012.Alternate.Cut.mkv",
                    GB,
                    MediaKind::Movie,
                    SKYFALL
                ),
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

    /// A file of Money Heist whose name gives an episode TMDB does not list: Netflix's cut.
    fn netflix_cut() -> crate::torrents::FileRecord {
        crate::torrents::FileRecord {
            numbering: crate::numbering::FileNumbering::NotInTmdb,
            ..crate::torrents::fixtures::beside(
                "MH/S01E05.mkv",
                GB,
                crate::scraper::MediaKind::Series,
                71446,
            )
        }
    }

    /// A file of Money Heist's Part 5, placed on TMDB's S03E01.
    fn part_5() -> crate::torrents::FileRecord {
        crate::torrents::FileRecord {
            numbering: crate::numbering::FileNumbering::Translated,
            ..crate::torrents::fixtures::episode_file("MH/S05E01.mkv", GB, 71446, &[(3, 1)])
        }
    }

    /// Rule 12 of the episode numbering design and ruling 21: a torrent holding a file whose name
    /// gives only episodes TMDB does not list is protected while it places no episode of that
    /// show, however it arrived, so that neither dedup nor an upgrade's prune removes a copy left
    /// with no episode. Another show's episodes in the torrent do not count.
    #[test]
    fn a_torrent_holding_only_files_tmdb_has_no_episode_for_is_protected() {
        let heist = show(71446, "Money Heist", "2017");
        let bb = show(BREAKING_BAD, "Breaking Bad", "2008");
        assert!(protected(&fetched(
            &heist,
            vec![heist.clone()],
            vec![netflix_cut()]
        )));
        assert!(protected(&fetched(
            &heist,
            vec![heist.clone(), bb],
            vec![
                netflix_cut(),
                crate::torrents::fixtures::episode_file(
                    "BB/S01E01.mkv",
                    GB,
                    BREAKING_BAD,
                    &[(1, 1)]
                ),
            ]
        )));
    }

    /// Ruling 21: a torrent that places episodes of the show is weighed on them like any other
    /// copy, whatever files of that show TMDB has no episode for it also holds. One added directly
    /// is still protected by rule 31, as it holds a file DMM could not place.
    #[test]
    fn a_torrent_placing_episodes_of_the_show_is_weighed_on_them() {
        let heist = show(71446, "Money Heist", "2017");
        assert!(!protected(&fetched(
            &heist,
            vec![heist.clone()],
            vec![netflix_cut(), part_5()]
        )));
        assert!(!protected(&fetched(
            &heist,
            vec![heist.clone()],
            vec![part_5()]
        )));
        assert!(protected(&added_directly(
            vec![heist.clone()],
            vec![netflix_cut(), part_5()]
        )));
        assert!(!protected(&added_directly(
            vec![heist.clone()],
            vec![part_5()]
        )));
    }

    /// Decision 4 of the episode numbering plan: a copy that lost its episodes goes with its show
    /// once the show has left every list and its delay is over, as every copy of it does. While
    /// the show is listed, or within its delay, it stays.
    #[test]
    fn a_copy_that_lost_its_episodes_leaves_with_its_show() {
        let heist = show(71446, "Money Heist", "2017");
        let lost = fetched(&heist, vec![heist.clone()], vec![netflix_cut()]);
        assert!(lost.lost_its_episodes(71446));
        let records = records(vec![("lost", lost)]);
        let key: TitleKey = (MediaType::Show, 71446);
        let present = hashes(&["lost"]);
        let delay = 100;
        let removed_at = |listed: &HashSet<TitleKey>, leaving: &HashMap<TitleKey, u64>, now| {
            let kept = kept_titles(&records, listed, leaving, now, delay);
            let due = titles_due(listed, leaving, now, delay);
            list_rule_removals(&records, &kept, &due, &present)
        };
        let leaving: HashMap<TitleKey, u64> = [(key.clone(), 1_000)].into_iter().collect();
        assert!(removed_at(&keys(std::slice::from_ref(&key)), &HashMap::new(), 2_000).is_empty());
        assert!(removed_at(&HashSet::new(), &leaving, 1_050).is_empty());
        assert_eq!(
            removed_at(&HashSet::new(), &leaving, 2_000),
            vec![removal("lost", true, &[key])]
        );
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

    /// A torrent added directly that ruling 17 read as the one film `title`, with another film's
    /// file of `other` bytes beside it, as the scan places a set of films whose names give no year.
    fn read_as_one_film(title: HeldTitle, other: u64) -> TorrentRecord {
        use crate::torrents::fixtures::beside;
        let id = title.tmdb_id;
        let own = format!("Films/{}.mkv", title.title.replace(' ', "."));
        added_directly(
            vec![title],
            vec![
                film_file(&own, 8 * GB, id),
                beside("Films/The.Other.Film.mkv", other, MediaKind::Movie, id),
            ],
        )
    }

    /// The films of a hand-added set whose names give no year, as ruling 17 places them: the
    /// largest file is the copy of the film the torrent is read as, and the other film sits beside
    /// it. `other` is the size of the other film's file.
    fn toy_story_set(other: u64) -> Vec<crate::torrents::FileRecord> {
        use crate::torrents::fixtures::beside;
        vec![
            beside(
                "Toy.Story.Collection/Toy.Story.2.mkv",
                other,
                MediaKind::Movie,
                TOY_STORY_3,
            ),
            film_file("Toy.Story.Collection/Toy.Story.3.mkv", 9 * GB, TOY_STORY_3),
        ]
    }

    fn toy_story_3() -> HeldTitle {
        film(TOY_STORY_3, "Toy Story 3", "2010")
    }

    /// Ruling 23: a hand-added torrent read as one film, with another video of feature length
    /// beside the film or beside no title whose name is not the film's own title and year, is a set
    /// DMM could not split. A file of exactly `FEATURE_MIN_BYTES` counts.
    #[test]
    fn a_hand_added_film_with_another_feature_sized_video_beside_it_is_an_unsplit_set() {
        use crate::torrents::fixtures::unplaced;
        assert!(is_unsplit_set(&added_directly(
            vec![toy_story_3()],
            toy_story_set(FEATURE_MIN_BYTES)
        )));
        let beside_nothing = added_directly(
            vec![toy_story_3()],
            vec![
                film_file("Toy.Story.3.mkv", 9 * GB, TOY_STORY_3),
                unplaced("Untitled.mkv", FEATURE_MIN_BYTES),
            ],
        );
        assert!(is_unsplit_set(&beside_nothing));
    }

    /// Ruling 23: a file one byte under `FEATURE_MIN_BYTES` is an extra and not another film, so a
    /// film with only such files beside it, or with none, is not a set DMM could not split.
    #[test]
    fn a_film_with_only_small_files_beside_it_is_not() {
        use crate::torrents::fixtures::unplaced;
        let just_under = FEATURE_MIN_BYTES - 1;
        assert!(!is_unsplit_set(&added_directly(
            vec![toy_story_3()],
            toy_story_set(just_under)
        )));
        let home_video = added_directly(
            vec![toy_story_3()],
            vec![
                film_file("Toy.Story.3.mkv", 9 * GB, TOY_STORY_3),
                unplaced("Home.Video.mkv", just_under),
            ],
        );
        assert!(!is_unsplit_set(&home_video));
        let alone = added_directly(
            vec![toy_story_3()],
            vec![film_file("Toy.Story.3.mkv", 9 * GB, TOY_STORY_3)],
        );
        assert!(!is_unsplit_set(&alone));
    }

    /// Ruling 23: a second file of feature length named with the film's own title and the film's
    /// year is the film itself, so the torrent is not a set DMM could not split. A second cut of
    /// the film is a smaller file of the film for rule 31, which lets its torrent go.
    #[test]
    fn a_second_copy_of_the_film_with_a_dated_name_is_not_an_unsplit_set() {
        use crate::torrents::fixtures::beside;
        let second_cut = added_directly(
            vec![skyfall()],
            vec![
                film_file("Skyfall/Skyfall.2012.1080p.mkv", 8 * GB, SKYFALL),
                beside(
                    "Skyfall/Skyfall.2012.Alternate.Cut.mkv",
                    3 * GB,
                    MediaKind::Movie,
                    SKYFALL,
                ),
            ],
        );
        assert!(!is_unsplit_set(&second_cut));
        assert!(!protected(&second_cut));
        let held = records(vec![("cut", second_cut)]);
        assert_eq!(
            list_rule_removals(
                &held,
                &HashSet::new(),
                &keys(&[movie(SKYFALL)]),
                &hashes(&["cut"])
            ),
            vec![removal("cut", true, &[movie(SKYFALL)])]
        );
    }

    /// Ruling 23: a second file of feature length named with no year and no episode code, such as
    /// `Extended Cut.mkv`, cannot be told from another film, so the torrent is a set DMM could not
    /// split and is kept.
    #[test]
    fn a_feature_sized_file_named_with_no_year_and_no_code_is_an_unsplit_set() {
        use crate::torrents::fixtures::beside;
        let extended = added_directly(
            vec![skyfall()],
            vec![
                film_file("Skyfall/Skyfall.2012.1080p.mkv", 8 * GB, SKYFALL),
                beside(
                    "Skyfall/Extended Cut.mkv",
                    3 * GB,
                    MediaKind::Movie,
                    SKYFALL,
                ),
            ],
        );
        assert!(is_unsplit_set(&extended));
        assert!(protected(&extended));
    }

    /// A torrent added directly read as the one film `title`, its 9 GB copy at `copy` and an 8 GB
    /// file at `other` beside it, as ruling 17 places a torrent of one key or none.
    fn one_film_with_a_file_beside(title: HeldTitle, copy: &str, other: &str) -> TorrentRecord {
        use crate::torrents::fixtures::beside;
        let id = title.tmdb_id;
        added_directly(
            vec![title],
            vec![
                film_file(copy, 9 * GB, id),
                beside(other, 8 * GB, MediaKind::Movie, id),
            ],
        )
    }

    /// Ruling 23: in a hand-added torrent of `Toy.Story.3.mkv` and `Toy.Story.2.1999.mkv`, one
    /// dated name makes one key, so ruling 17 reads it as the film its larger file names, with the
    /// other beside it. Whichever is larger, the file beside the film names another film, and the
    /// torrent is a set DMM could not split.
    #[test]
    fn a_dated_film_beside_an_undated_one_makes_an_unsplit_set_whichever_is_larger() {
        let read_as_3 = one_film_with_a_file_beside(
            toy_story_3(),
            "Toy.Story/Toy.Story.3.mkv",
            "Toy.Story/Toy.Story.2.1999.mkv",
        );
        assert!(is_unsplit_set(&read_as_3));
        let read_as_2 = one_film_with_a_file_beside(
            film(863, "Toy Story 2", "1999"),
            "Toy.Story/Toy.Story.2.1999.mkv",
            "Toy.Story/Toy.Story.3.mkv",
        );
        assert!(is_unsplit_set(&read_as_2));
    }

    /// Ruling 23: a file named with the film's own title and another year is another film, such as
    /// a remake, so the torrent is a set DMM could not split.
    #[test]
    fn a_file_named_with_the_films_title_and_another_year_makes_an_unsplit_set() {
        let remakes = one_film_with_a_file_beside(
            film(438631, "Dune", "2021"),
            "Dune/Dune.mkv",
            "Dune/Dune.1984.mkv",
        );
        assert!(is_unsplit_set(&remakes));
    }

    /// Ruling 23: a file named with another title and the film's year is another film of that
    /// year, so the torrent is a set DMM could not split.
    #[test]
    fn a_file_named_with_another_title_and_the_films_year_makes_an_unsplit_set() {
        let same_year =
            one_film_with_a_file_beside(skyfall(), "Films/Skyfall.mkv", "Films/Looper.2012.mkv");
        assert!(is_unsplit_set(&same_year));
    }

    /// Ruling 23: no number is cut from a title, so a sequel's name with its predecessor's year
    /// does not read as the predecessor: `Toy.Story.2.1995.mkv` beside Toy Story (1995) is another
    /// film, and the torrent is a set DMM could not split.
    #[test]
    fn a_sequel_named_with_its_predecessors_year_makes_an_unsplit_set() {
        let sequel = one_film_with_a_file_beside(
            film(862, "Toy Story", "1995"),
            "Toy.Story/Toy.Story.mkv",
            "Toy.Story/Toy.Story.2.1995.mkv",
        );
        assert!(is_unsplit_set(&sequel));
    }

    /// Ruling 23: a torrent DMM fetched is never a set DMM could not split, whatever it holds.
    #[test]
    fn a_fetched_torrent_is_never_an_unsplit_set() {
        let rec = fetched(
            &toy_story_3(),
            vec![toy_story_3()],
            toy_story_set(FEATURE_MIN_BYTES),
        );
        assert!(!is_unsplit_set(&rec));
    }

    /// Ruling 23: a torrent whose names told two titles apart was split, so it holds both and is
    /// not a set DMM could not split, even with a third video beside one of them. Nor is one whose
    /// one title is a show.
    #[test]
    fn a_torrent_that_holds_two_titles_is_not_an_unsplit_set() {
        use crate::torrents::fixtures::{beside, episode_file};
        let mut files = toy_story_set(FEATURE_MIN_BYTES);
        files.push(film_file("Up.2009.mkv", 8 * GB, 14160));
        let two = added_directly(vec![toy_story_3(), film(14160, "Up", "2009")], files);
        assert!(!is_unsplit_set(&two));

        let pack = added_directly(
            vec![show(BREAKING_BAD, "Breaking Bad", "2008")],
            vec![
                episode_file("BB/S01E01.mkv", 2 * GB, BREAKING_BAD, &[(1, 1)]),
                beside(
                    "BB/Movie.mkv",
                    FEATURE_MIN_BYTES,
                    MediaKind::Series,
                    BREAKING_BAD,
                ),
            ],
        );
        assert!(!is_unsplit_set(&pack));
    }

    /// Ruling 23: a torrent whose files DMM has not read is not a set DMM could not split; rule 25
    /// keeps it while it is in the account.
    #[test]
    fn a_torrent_whose_files_are_unread_is_not_an_unsplit_set() {
        let unread = TorrentRecord {
            files: Files::Unread {
                episodes: Vec::new(),
                quality: None,
            },
            ..added_directly(vec![toy_story_3()], Vec::new())
        };
        assert!(!is_unsplit_set(&unread));
    }

    /// Ruling 23: a set DMM could not split is protected, as a torrent rule 31 protects is, so
    /// dedup leaves it, and so does an upgrade's prune by rule 40. One whose other file is one byte
    /// too small to be a film is not.
    #[test]
    fn an_unsplit_set_is_protected() {
        assert!(protected(&read_as_one_film(skyfall(), FEATURE_MIN_BYTES)));
        assert!(!protected(&read_as_one_film(
            skyfall(),
            FEATURE_MIN_BYTES - 1
        )));
    }

    /// Skyfall added directly, with a making-of of `bytes` that a person set to "Not a film or
    /// an episode", and that correction.
    fn with_a_making_of_set_to_nothing(bytes: u64) -> (TorrentRecord, Vec<Correction>) {
        use crate::torrents::fixtures::unplaced;
        const MAKING_OF: &str = "Skyfall.Behind.The.Scenes.mkv";
        let rec = added_directly(
            vec![skyfall()],
            vec![
                film_file("Skyfall.2012.mkv", 8 * GB, SKYFALL),
                unplaced(MAKING_OF, bytes),
            ],
        );
        let correction = crate::corrections::fixtures::correction(
            MAKING_OF,
            bytes,
            Placement::Film { tmdb_id: SKYFALL },
            Placement::Nothing { beside: None },
        );
        (rec, vec![correction])
    }

    /// Rule 19 of the re-match design: a file a person set to nothing is not one DMM could not
    /// place. A copy of one film with a 1.4 GB making-of set to nothing is no set DMM could not
    /// split, and one with a 300 MB featurette set to nothing holds no unplaced file, so neither
    /// is protected. With no correction read, as for a row that does not decode (ruling 9), both
    /// stay protected.
    #[test]
    fn a_file_a_person_set_to_nothing_protects_nothing() {
        for bytes in [1_400_000_000, 300_000_000] {
            let (rec, corrections) = with_a_making_of_set_to_nothing(bytes);
            assert!(!super::protected(&rec, &corrections), "{bytes}");
            assert!(!super::is_unsplit_set(&rec, &corrections), "{bytes}");
            assert!(protected(&rec), "{bytes}: uncorrected");
        }
    }

    /// Rule 19 of the re-match design: the list rule removes a copy whose 1.4 GB making-of a person
    /// set to nothing once its film is due, as it removes any copy of one film, and a page asked
    /// why the film stays finds no set that keeps it.
    #[test]
    fn the_list_rule_removes_a_copy_whose_large_extra_a_person_set_to_nothing() {
        let (rec, corrections) = with_a_making_of_set_to_nothing(1_400_000_000);
        let held = records(vec![("copy", rec)]);
        let corrected = AllCorrections {
            by_hash: [("copy".to_string(), corrections)].into(),
            ..AllCorrections::default()
        };
        let due = keys(&[movie(SKYFALL)]);
        assert_eq!(
            super::list_rule_removals(&held, &HashSet::new(), &due, &hashes(&["copy"]), &corrected),
            vec![removal("copy", true, &[movie(SKYFALL)])]
        );
        let torrents = TorrentsByTitle::new(&held, &hashes(&["copy"]), &corrected);
        assert!(!stays_in_an_unsplit_set(
            &movie(SKYFALL),
            &torrents,
            &HashMap::new(),
            0
        ));
    }

    /// Ruling 23: the list rule never removes a set DMM could not split. Its film is due, nothing it
    /// holds is kept and its files are read, and it stays, while a plain torrent of one film in the
    /// same state goes. It stays once the listing no longer shows it too: the account mirror
    /// forgets the record of a torrent added directly that two listings in a row lack.
    #[test]
    fn the_list_rule_never_removes_an_unsplit_set() {
        let held = records(vec![
            ("set", read_as_one_film(skyfall(), FEATURE_MIN_BYTES)),
            ("single", single(Origin::AddedDirectly, quantum())),
        ]);
        let due = keys(&[movie(SKYFALL), movie(QUANTUM)]);
        assert_eq!(
            list_rule_removals(&held, &HashSet::new(), &due, &hashes(&["set", "single"])),
            vec![removal("single", true, &[movie(QUANTUM)])]
        );
        assert_eq!(
            list_rule_removals(&held, &HashSet::new(), &due, &hashes(&["single"])),
            vec![removal("single", true, &[movie(QUANTUM)])]
        );
        let not_a_set = records(vec![(
            "set",
            read_as_one_film(skyfall(), FEATURE_MIN_BYTES - 1),
        )]);
        assert_eq!(
            list_rule_removals(&not_a_set, &HashSet::new(), &due, &hashes(&["set"])),
            vec![removal("set", true, &[movie(SKYFALL)])],
            "control: with the other file under the floor"
        );
    }

    /// Ruling 23: a title on no list stays in a set DMM could not split while the listing shows
    /// the set and the title is not kept at the time asked. A kept title, one whose only torrent is
    /// a plain one, and one whose set the listing does not show, do not.
    #[test]
    fn a_title_on_no_list_stays_in_a_set_dmm_could_not_split() {
        let records = records(vec![
            ("set", read_as_one_film(skyfall(), FEATURE_MIN_BYTES)),
            ("single", single(Origin::AddedDirectly, quantum())),
        ]);
        let torrents = by_title(&records, &hashes(&["set", "single"]));
        let nothing_kept = HashMap::new();
        assert!(stays_in_an_unsplit_set(
            &movie(SKYFALL),
            &torrents,
            &nothing_kept,
            1_000
        ));
        assert!(!stays_in_an_unsplit_set(
            &movie(QUANTUM),
            &torrents,
            &nothing_kept,
            1_000
        ));
        let in_its_delay = HashMap::from([(movie(SKYFALL), Some(2_000))]);
        assert!(
            !stays_in_an_unsplit_set(&movie(SKYFALL), &torrents, &in_its_delay, 1_000),
            "kept at the time asked"
        );
        assert!(
            stays_in_an_unsplit_set(&movie(SKYFALL), &torrents, &in_its_delay, 2_000),
            "asked when its delay runs out"
        );
        let waiting = HashMap::from([(movie(SKYFALL), None)]);
        assert!(!stays_in_an_unsplit_set(
            &movie(SKYFALL),
            &torrents,
            &waiting,
            1_000
        ));
        let gone = by_title(&records, &hashes(&["single"]));
        assert!(!stays_in_an_unsplit_set(
            &movie(SKYFALL),
            &gone,
            &nothing_kept,
            1_000
        ));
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
