//! What a person said a file of a release is (rules 1 to 4 of the re-match design): one
//! correction per file, kept by the release's hash in the store's `corrections` table, apart from
//! the torrent's record, so that it outlives the record. This module finds a correction's file in
//! a debrid service's listing, and answers what the fetch and the check ask of a release's
//! corrections.

use crate::numbering::FileNumbering;
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::scraper::MediaKind;
use crate::store::AcquireRequest;
use crate::torrents::{FetchedFor, HeldTitle, Origin, Placement};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Whether a correction was made to one file, or as part of a correction to a whole title (rule
/// 9), which is one correction per file of the title, all with the same user and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    File,
    Title,
}

/// What a person said one file of a release is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Correction {
    /// The file's path when the correction was made, as the debrid service then listed it.
    pub path: String,
    /// The file's size.
    pub bytes: u64,
    /// The placement the file gets, so placing it again computes nothing.
    pub to: Placement,
    /// How the file's name was read for `to` when a whole show was corrected and its name gave the
    /// episodes (`numbering::read`). A file given its episodes or film by a person is as named, as
    /// is a row written before translations.
    #[serde(default, skip_serializing_if = "FileNumbering::is_as_named")]
    pub numbering: FileNumbering,
    /// The title `to` names or sits beside, read from TMDB when the correction was made (rule 4).
    pub title: Option<HeldTitle>,
    /// What DMM showed the file as before it was first corrected (decision 4).
    pub was: Placement,
    /// The title `was` names or sits beside.
    pub was_title: Option<HeldTitle>,
    pub scope: Scope,
    /// The id of the user who made it.
    pub by: String,
    /// That user's name when they made it.
    pub by_name: String,
    /// When it was made (unix seconds).
    pub at: u64,
    /// How the torrent had arrived before it was first corrected.
    pub origin: Origin,
    /// What the torrent was fetched for before it was first corrected.
    pub fetched_for: Option<FetchedFor>,
}

/// Every release's corrections, as [`crate::store::Store::try_all_corrections`] reads them, each
/// release by its lowercased hash. A release whose row does not decode is in `unreadable` and not
/// in `by_hash`: it is taken as corrected in a way DMM cannot read, so none of its files is placed
/// or served by its name, and no fetch takes it for any title.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllCorrections {
    pub by_hash: HashMap<String, Vec<Correction>>,
    pub unreadable: HashSet<String>,
}

impl AllCorrections {
    /// Whether the release `hash` has at least one correction, or a row that does not decode.
    pub fn has_any(&self, hash: &str) -> bool {
        let hash = hash.to_ascii_lowercase();
        self.unreadable.contains(&hash) || self.by_hash.get(&hash).is_some_and(|c| !c.is_empty())
    }

    /// The corrections of the release `hash`: none when it has none, and none when its row does
    /// not decode, so a caller that subtracts what a person placed subtracts nothing then.
    pub fn of(&self, hash: &str) -> &[Correction] {
        self.by_hash
            .get(&hash.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

/// Each correction under the path of the file of `info` it names (rule 3): the file listed at its
/// path, else one of its name and size at the closest path, as a record's files are paired with
/// another debrid service's listing (`torrents::pair_with_listing`). Each listed file takes one
/// correction at most, the closest pairs first, so two files of one name and size in two folders
/// each keep their own. A correction whose file is not listed is left out.
pub fn by_listed_path<'a>(
    corrections: &'a [Correction],
    info: &TorrentInfo,
) -> HashMap<String, &'a Correction> {
    let files: Vec<(&str, u64)> = corrections
        .iter()
        .map(|c| (c.path.as_str(), c.bytes))
        .collect();
    crate::torrents::pair_with_listing(info, &files)
        .into_iter()
        .zip(corrections)
        .filter_map(|(at, c)| at.map(|i| (info.files[i].path.clone(), c)))
        .collect()
}

/// What of a title a release's corrections moved its files away from (rule 20).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Away {
    /// The whole title: a film, or a show corrected as a whole.
    Whole,
    /// These episodes of a show, sorted.
    Episodes(Vec<(u32, u32)>),
}

impl Away {
    /// Whether a request for `wanted`, the episodes it asks for (none for a film), is refused:
    /// `Whole` refuses any request, `Episodes` one that asks for any of its episodes.
    pub fn refuses(&self, wanted: &[(u32, u32)]) -> bool {
        match self {
            Away::Whole => true,
            Away::Episodes(away) => wanted.iter().any(|w| away.contains(w)),
        }
    }
}

/// What the corrections of one release moved away from the title `kind` `tmdb_id` (rule 20): a
/// film a file was shown as gives `Whole`; a show's episodes a file was shown as give `Whole` when
/// the correction is part of a correction to the whole title, else those episodes. What the same
/// corrections place on the title again does not count, so a release whose film or episode was
/// only moved to another of its files is not refused for it, and a show corrected as a whole that
/// a later correction places a file on again gives the episodes moved and not placed again. A file
/// that was beside a title or on nothing moved nothing away. `None` when nothing was moved away.
pub fn away_from(corrections: &[Correction], kind: MediaKind, tmdb_id: u64) -> Option<Away> {
    let mut whole = false;
    let mut moved: Vec<(u32, u32)> = Vec::new();
    let mut placed_again: Vec<(u32, u32)> = Vec::new();
    let mut film_placed_again = false;
    for c in corrections {
        match (kind, &c.was) {
            (MediaKind::Movie, Placement::Film { tmdb_id: id }) if *id == tmdb_id => whole = true,
            (
                MediaKind::Series,
                Placement::Episodes {
                    tmdb_id: id,
                    episodes,
                },
            ) if *id == tmdb_id => {
                whole |= c.scope == Scope::Title;
                moved.extend(episodes);
            }
            _ => {}
        }
        match (kind, &c.to) {
            (MediaKind::Movie, Placement::Film { tmdb_id: id }) if *id == tmdb_id => {
                film_placed_again = true
            }
            (
                MediaKind::Series,
                Placement::Episodes {
                    tmdb_id: id,
                    episodes,
                },
            ) if *id == tmdb_id => placed_again.extend(episodes),
            _ => {}
        }
    }
    match kind {
        MediaKind::Movie => (whole && !film_placed_again).then_some(Away::Whole),
        MediaKind::Series if whole && placed_again.is_empty() => Some(Away::Whole),
        MediaKind::Series => {
            moved.retain(|e| !placed_again.contains(e));
            moved.sort_unstable();
            moved.dedup();
            (!moved.is_empty()).then_some(Away::Episodes(moved))
        }
    }
}

/// The file of `info` a release's corrections place as the film `req` names, or on the episode it
/// names (rule 16): the largest of them, and none when no correction does. A request for a show
/// that names no episode gives none.
pub fn checked_file<'a>(
    corrections: &[Correction],
    info: &'a TorrentInfo,
    req: &AcquireRequest,
) -> Option<&'a TorrentFile> {
    let corrected = by_listed_path(corrections, info);
    let names_the_request = |to: &Placement| match (req.kind, to) {
        (MediaKind::Movie, Placement::Film { tmdb_id }) => *tmdb_id == req.tmdb_id,
        (MediaKind::Series, Placement::Episodes { tmdb_id, episodes }) => {
            *tmdb_id == req.tmdb_id
                && matches!((req.season, req.episode),
                    (Some(s), Some(e)) if episodes.contains(&(s, e)))
        }
        _ => false,
    };
    info.files
        .iter()
        .filter(|f| {
            corrected
                .get(&f.path)
                .is_some_and(|c| names_the_request(&c.to))
        })
        .max_by_key(|f| f.bytes)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// An admin's correction of the file at `path`, of `bytes`, from `was` to `to`, made to the
    /// one file of a torrent added directly.
    pub(crate) fn correction(path: &str, bytes: u64, was: Placement, to: Placement) -> Correction {
        Correction {
            path: path.to_string(),
            bytes,
            to,
            numbering: FileNumbering::AsNamed,
            title: None,
            was,
            was_title: None,
            scope: Scope::File,
            by: "a0a0a0a0a0a0a0a0".to_string(),
            by_name: "admin".to_string(),
            at: 1_700_000_000,
            origin: Origin::AddedDirectly,
            fetched_for: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::correction;
    use super::*;
    use crate::torrents::fixtures::{film, show};
    use crate::torrents::TitleRef;

    const GB: u64 = 1_000_000_000;

    /// A debrid service's listing of a torrent's `files`, `(path, bytes)`, each selected.
    fn listing(files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            files: (1u32..)
                .zip(files)
                .map(|(id, (path, bytes))| TorrentFile {
                    id,
                    path: path.to_string(),
                    bytes: *bytes,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn film_of(tmdb_id: u64) -> Placement {
        Placement::Film { tmdb_id }
    }

    fn episodes_of(tmdb_id: u64, episodes: &[(u32, u32)]) -> Placement {
        Placement::Episodes {
            tmdb_id,
            episodes: episodes.to_vec(),
        }
    }

    /// Skyfall's file, corrected to Spectre.
    fn skyfall_to_spectre(path: &str) -> Correction {
        Correction {
            title: Some(film(206647, "Spectre", "2015")),
            was_title: Some(film(37724, "Skyfall", "2012")),
            ..correction(path, 9 * GB, film_of(37724), film_of(206647))
        }
    }

    /// The corrections `by_listed_path` gives the files of `listed`, by the index of each in
    /// `corrections`.
    fn found(corrections: &[Correction], listed: &[(&str, u64)]) -> Vec<(String, Option<usize>)> {
        let info = listing(listed);
        let index_of = |c: &Correction| corrections.iter().position(|o| std::ptr::eq(o, c));
        let by_path = by_listed_path(corrections, &info);
        info.files
            .iter()
            .map(|f| {
                (
                    f.path.clone(),
                    by_path.get(&f.path).and_then(|c| index_of(c)),
                )
            })
            .collect()
    }

    fn at(path: &str, index: Option<usize>) -> (String, Option<usize>) {
        (path.to_string(), index)
    }

    #[test]
    fn a_correction_finds_its_file_by_its_path() {
        let corrections = [skyfall_to_spectre("/Skyfall.mkv")];
        assert_eq!(
            found(
                &corrections,
                &[("/Skyfall.mkv", 9 * GB), ("/Skyfall.Extras.mkv", GB)]
            ),
            [at("/Skyfall.mkv", Some(0)), at("/Skyfall.Extras.mkv", None)]
        );
    }

    /// Rule 3: Real-Debrid lists a torrent's files without its folder and TorBox with it, so a
    /// correction made under one service finds its file under the other's folders.
    #[test]
    fn a_correction_finds_its_file_under_the_other_services_folders() {
        assert_eq!(
            found(
                &[skyfall_to_spectre("/Skyfall.mkv")],
                &[("Bond/Skyfall.mkv", 9 * GB), ("Bond/Extras.mkv", GB)]
            ),
            [at("Bond/Skyfall.mkv", Some(0)), at("Bond/Extras.mkv", None)]
        );
        assert_eq!(
            found(
                &[skyfall_to_spectre("Bond/Skyfall.mkv")],
                &[("/Extras.mkv", GB), ("/Skyfall.mkv", 9 * GB)]
            ),
            [at("/Extras.mkv", None), at("/Skyfall.mkv", Some(0))]
        );
    }

    /// Two files of one name and size in two seasons' folders, corrected to two episodes, are each
    /// found under their own folder, whichever order the listing or the corrections give them in.
    #[test]
    fn two_files_of_one_name_and_size_each_keep_their_own_correction() {
        let to_episode = |path: &str, episode: (u32, u32)| {
            correction(
                path,
                2 * GB,
                Placement::Nothing { beside: None },
                episodes_of(1396, &[episode]),
            )
        };
        let first = to_episode("S01/Pilot.mkv", (1, 1));
        let second = to_episode("S02/Pilot.mkv", (2, 1));
        let s01 = ("Show/S01/Pilot.mkv", 2 * GB);
        let s02 = ("Show/S02/Pilot.mkv", 2 * GB);
        let ordered = [first.clone(), second.clone()];
        let reversed = [second, first];
        assert_eq!(
            found(&ordered, &[s01, s02]),
            [at(s01.0, Some(0)), at(s02.0, Some(1))]
        );
        assert_eq!(
            found(&ordered, &[s02, s01]),
            [at(s02.0, Some(1)), at(s01.0, Some(0))]
        );
        assert_eq!(
            found(&reversed, &[s01, s02]),
            [at(s01.0, Some(1)), at(s02.0, Some(0))]
        );
        assert_eq!(
            found(&reversed, &[s02, s01]),
            [at(s02.0, Some(0)), at(s01.0, Some(1))]
        );
    }

    #[test]
    fn a_file_of_another_name_or_size_has_no_correction() {
        assert_eq!(
            found(
                &[skyfall_to_spectre("/Skyfall.mkv")],
                &[
                    ("Bond/Skyfall.mkv", 8 * GB),
                    ("Bond/Skyfall.2012.mkv", 9 * GB)
                ]
            ),
            [
                at("Bond/Skyfall.mkv", None),
                at("Bond/Skyfall.2012.mkv", None)
            ]
        );
    }

    /// Rule 20: a film a file was shown as is refused whole; the film it now is is not.
    #[test]
    fn a_film_moved_away_refuses_any_request_for_it() {
        let corrections = [skyfall_to_spectre("/Skyfall.mkv")];
        let away = away_from(&corrections, MediaKind::Movie, 37724);
        assert_eq!(away, Some(Away::Whole));
        assert!(away.unwrap().refuses(&[]));
        assert_eq!(away_from(&corrections, MediaKind::Movie, 206647), None);
        assert_eq!(away_from(&corrections, MediaKind::Series, 37724), None);
    }

    /// Rule 20: one episode moved away refuses a request for that episode, and a season's request
    /// that holds it, and no other.
    #[test]
    fn one_episode_moved_away_refuses_only_that_episode() {
        let corrections = [correction(
            "S02E05.mkv",
            GB,
            episodes_of(1396, &[(2, 5)]),
            episodes_of(1399, &[(1, 1)]),
        )];
        let away = away_from(&corrections, MediaKind::Series, 1396).unwrap();
        assert_eq!(away, Away::Episodes(vec![(2, 5)]));
        assert!(away.refuses(&[(2, 5)]));
        assert!(away.refuses(&[(2, 4), (2, 5)]));
        assert!(!away.refuses(&[(2, 4)]));
        assert_eq!(away_from(&corrections, MediaKind::Series, 1399), None);
    }

    /// Rule 20: a show corrected as a whole is refused whole.
    #[test]
    fn a_show_corrected_as_a_whole_refuses_any_request_for_it() {
        let as_part_of_the_title = |path: &str, episode: (u32, u32)| Correction {
            scope: Scope::Title,
            ..correction(
                path,
                GB,
                episodes_of(1396, &[episode]),
                episodes_of(1399, &[episode]),
            )
        };
        let corrections = [
            as_part_of_the_title("S01E01.mkv", (1, 1)),
            as_part_of_the_title("S01E02.mkv", (1, 2)),
        ];
        let away = away_from(&corrections, MediaKind::Series, 1396).unwrap();
        assert_eq!(away, Away::Whole);
        assert!(away.refuses(&[(3, 1)]));
    }

    #[test]
    fn a_file_that_was_beside_a_title_or_on_nothing_moves_nothing_away() {
        let beside_skyfall = Placement::Nothing {
            beside: Some(TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: 37724,
            }),
        };
        let corrections = [
            correction("Extras.mkv", GB, beside_skyfall, film_of(206647)),
            correction(
                "Home.Video.mkv",
                GB,
                Placement::Nothing { beside: None },
                film_of(206647),
            ),
        ];
        assert_eq!(away_from(&corrections, MediaKind::Movie, 37724), None);
        assert_eq!(away_from(&corrections, MediaKind::Movie, 206647), None);
    }

    /// A release whose corrections only moved a film or an episode to another of its files still
    /// holds it, so it is not refused for it.
    #[test]
    fn a_title_the_corrections_place_on_another_file_is_not_moved_away() {
        let beside_skyfall = Placement::Nothing {
            beside: Some(TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: 37724,
            }),
        };
        let the_film_is_the_other_file = [
            correction("Sample.mkv", GB, film_of(37724), beside_skyfall.clone()),
            correction("Skyfall.mkv", 9 * GB, beside_skyfall, film_of(37724)),
        ];
        assert_eq!(
            away_from(&the_film_is_the_other_file, MediaKind::Movie, 37724),
            None
        );

        let two_episodes_swapped = [
            correction(
                "a.mkv",
                GB,
                episodes_of(1396, &[(1, 1)]),
                episodes_of(1396, &[(1, 2)]),
            ),
            correction(
                "b.mkv",
                GB,
                episodes_of(1396, &[(1, 2)]),
                episodes_of(1396, &[(1, 1)]),
            ),
            correction("c.mkv", GB, episodes_of(1396, &[(1, 3)]), film_of(37724)),
        ];
        assert_eq!(
            away_from(&two_episodes_swapped, MediaKind::Series, 1396),
            Some(Away::Episodes(vec![(1, 3)]))
        );
    }

    fn request(kind: MediaKind, tmdb_id: u64, episode: Option<(u32, u32)>) -> AcquireRequest {
        let title = match kind {
            MediaKind::Movie => film(tmdb_id, "Film", "2015"),
            MediaKind::Series => show(tmdb_id, "Show", "2015"),
        };
        AcquireRequest {
            imdb_id: title.imdb_id.clone(),
            tmdb_id,
            kind,
            season: episode.map(|(s, _)| s),
            episode: episode.map(|(_, e)| e),
            original_language: None,
            spoken_languages: None,
            metadata: title.metadata(),
        }
    }

    /// Rule 16: the file a check of the film or the episode a correction names reads is the
    /// corrected one, found in the listing as rule 3 finds it; a title no correction names has
    /// none.
    #[test]
    fn checked_file_gives_the_file_the_corrections_place_on_the_request() {
        let corrections = [
            skyfall_to_spectre("/Skyfall.mkv"),
            correction(
                "/Skyfall.Extras.mkv",
                GB,
                Placement::Nothing { beside: None },
                episodes_of(1399, &[(1, 3), (1, 4)]),
            ),
        ];
        let info = listing(&[
            ("Bond/Skyfall.Extras.mkv", GB),
            ("Bond/Skyfall.mkv", 9 * GB),
            ("Bond/Sample.mkv", GB / 10),
        ]);
        let path =
            |req: AcquireRequest| checked_file(&corrections, &info, &req).map(|f| f.path.clone());
        assert_eq!(
            path(request(MediaKind::Movie, 206647, None)).as_deref(),
            Some("Bond/Skyfall.mkv")
        );
        assert_eq!(
            path(request(MediaKind::Series, 1399, Some((1, 3)))).as_deref(),
            Some("Bond/Skyfall.Extras.mkv")
        );
        assert_eq!(path(request(MediaKind::Movie, 37724, None)), None);
        assert_eq!(path(request(MediaKind::Series, 1399, Some((1, 5)))), None);
        assert_eq!(path(request(MediaKind::Series, 1399, None)), None);
        assert_eq!(path(request(MediaKind::Movie, 1399, None)), None);
    }

    #[test]
    fn a_correction_round_trips_through_json() {
        let c = Correction {
            scope: Scope::Title,
            origin: Origin::Fetched,
            fetched_for: Some(FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 1396,
                season: Some(2),
                episode: Some(5),
            }),
            ..correction(
                "S02E05.mkv",
                GB,
                episodes_of(1396, &[(2, 5)]),
                Placement::Nothing {
                    beside: Some(TitleRef {
                        kind: MediaKind::Series,
                        tmdb_id: 1399,
                    }),
                },
            )
        };
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(
            serde_json::from_str::<Correction>(&json).unwrap(),
            c,
            "{json}"
        );
    }

    /// A correction stored before a whole-show correction kept how it read a name reads as named,
    /// and one that read a name as named is stored without the field. One read in the show's
    /// translation keeps how.
    #[test]
    fn a_correction_without_the_numbering_reads_as_named() {
        let named = correction("S02E05.mkv", GB, film_of(1), episodes_of(1396, &[(2, 5)]));
        let mut json: serde_json::Value = serde_json::to_value(&named).unwrap();
        assert!(json.get("numbering").is_none(), "{json}");
        json.as_object_mut().unwrap().remove("numbering");
        assert_eq!(serde_json::from_value::<Correction>(json).unwrap(), named);
        let translated = Correction {
            numbering: FileNumbering::Translated,
            ..named
        };
        let json = serde_json::to_string(&translated).unwrap();
        assert_eq!(
            serde_json::from_str::<Correction>(&json).unwrap(),
            translated
        );
    }
}
