//! Releases an admin turned away (rules 23, 27 and 28 of the releases design): a release marked
//! bad on the copy page, or told never to be fetched from the release list, kept by its hash in the
//! store's `turned_away` table. A row turns the release away for everything, or for one episode of
//! one show. This module answers whether a release is refused for a title or an episode, which
//! every site of rule 29 asks.

use crate::scraper::MediaKind;
use crate::torrents::{TitleCopy, TitleRef};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Why a release was turned away. It is shown and changes nothing else (rule 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    WrongLanguage,
    PoorPicture,
    PoorSound,
    WrongVersion,
    SomethingElse,
    /// "Never fetch this" on the release list (rule 27); no form offers it.
    TurnedAway,
}

/// The reasons the "Mark as bad" form offers, in its order (rule 22).
pub(crate) const FORM_REASONS: [Reason; 5] = [
    Reason::WrongLanguage,
    Reason::PoorPicture,
    Reason::PoorSound,
    Reason::WrongVersion,
    Reason::SomethingElse,
];

impl Reason {
    /// The reason as a page shows it.
    pub fn words(self) -> &'static str {
        match self {
            Reason::WrongLanguage => "Wrong language",
            Reason::PoorPicture => "Poor picture",
            Reason::PoorSound => "Poor sound",
            Reason::WrongVersion => "Wrong version or cut",
            Reason::SomethingElse => "Something else",
            Reason::TurnedAway => "Turned away",
        }
    }

    /// The value the "Mark as bad" form sends for the reason.
    pub fn form_value(self) -> &'static str {
        match self {
            Reason::WrongLanguage => "wrong-language",
            Reason::PoorPicture => "poor-picture",
            Reason::PoorSound => "poor-sound",
            Reason::WrongVersion => "wrong-version",
            Reason::SomethingElse => "something-else",
            Reason::TurnedAway => "turned-away",
        }
    }

    /// The reason a "Mark as bad" form sent as `s` ([`Self::form_value`]); `None` for any other
    /// value, "turned-away" too, which only "Never fetch this" gives.
    pub fn from_form(s: &str) -> Option<Reason> {
        FORM_REASONS.into_iter().find(|r| r.form_value() == s)
    }
}

/// What a release is turned away for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    /// Every title and episode it holds (rule 23, rule 27).
    Everything,
    /// One episode of one show (rule 23).
    Episode {
        show: u64,
        season: u32,
        episode: u32,
    },
}

/// One row of the `turned_away` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnedAwayRow {
    /// The release's hash, in lower case.
    pub hash: String,
    /// The release's name, when it was known.
    pub name: Option<String>,
    pub scope: Scope,
    /// For a row of [`Scope::Everything`], the titles its page lists it under (decision 10): those
    /// the copy's record held when it was marked, or the title of the page "Never fetch this" was
    /// pressed on. Refusal never reads it.
    pub titles: Vec<TitleRef>,
    pub reason: Reason,
    /// The id of the admin who turned it away.
    pub by: String,
    /// That admin's name then.
    pub by_name: String,
    /// When (unix seconds).
    pub at: u64,
}

/// Every turned-away release, as [`crate::store::Store::try_turned_away`] reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnedAway {
    /// Each release's rows, by its lowercased hash.
    pub rows: HashMap<String, Vec<TurnedAwayRow>>,
    /// The lowercased hashes with a row that does not decode: each is refused for everything
    /// (decision 11), as a corrections row that does not decode is.
    pub unreadable: HashSet<String>,
}

impl TurnedAway {
    /// Whether the release `hash` is turned away for everything: a row of [`Scope::Everything`], or
    /// a row that does not decode.
    fn refuses_whole(&self, hash: &str) -> bool {
        self.unreadable.contains(hash)
            || self
                .of(hash)
                .iter()
                .any(|row| row.scope == Scope::Everything)
    }

    /// The episodes of the show `show` the release `hash` is turned away for, one by one.
    fn episodes_refused(&self, hash: &str, show: u64) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.of(hash).iter().filter_map(move |row| match row.scope {
            Scope::Episode {
                show: s,
                season,
                episode,
            } if s == show => Some((season, episode)),
            _ => None,
        })
    }

    /// Whether the release `hash` is refused for the title `kind` `tmdb_id` at `episodes` (rule
    /// 29): turned away for everything, or, for a show, for any one of `episodes`.
    pub fn refuses(
        &self,
        hash: &str,
        kind: MediaKind,
        tmdb_id: u64,
        episodes: &[(u32, u32)],
    ) -> bool {
        let hash = hash.to_ascii_lowercase();
        if self.refuses_whole(&hash) {
            return true;
        }
        kind == MediaKind::Series
            && self
                .episodes_refused(&hash, tmdb_id)
                .any(|refused| episodes.contains(&refused))
    }

    /// Whether the release `hash` is refused as a pack of season `season` of the show `show`:
    /// turned away for everything, or for any episode of that season (decision 12).
    pub fn refuses_season(&self, hash: &str, show: u64, season: u32) -> bool {
        let hash = hash.to_ascii_lowercase();
        self.refuses_whole(&hash) || self.episodes_refused(&hash, show).any(|(s, _)| s == season)
    }

    /// `copies` without what is turned away: a copy whose release is turned away for everything is
    /// dropped, and a show's copy loses the episodes its release is turned away for. A copy that
    /// loses every episode it provides is dropped, never left with none, which would read as
    /// coverage unknown. A show's copy whose coverage is unknown already (no episodes) is kept.
    pub fn strip(&self, copies: Vec<(String, TitleCopy)>) -> Vec<(String, TitleCopy)> {
        copies
            .into_iter()
            .filter_map(|(hash, mut copy)| {
                let key = hash.to_ascii_lowercase();
                if self.refuses_whole(&key) {
                    return None;
                }
                if copy.request.kind == MediaKind::Series && !copy.provides.is_empty() {
                    let refused: Vec<(u32, u32)> =
                        self.episodes_refused(&key, copy.request.tmdb_id).collect();
                    copy.provides.retain(|ep| !refused.contains(ep));
                    if copy.provides.is_empty() {
                        return None;
                    }
                }
                Some((hash, copy))
            })
            .collect()
    }

    /// The rows the page of the title `kind` `tmdb_id` lists (rule 31): each row of
    /// [`Scope::Everything`] that names the title among its `titles`, and, for a show, each row of
    /// one of its episodes. The newest first.
    pub fn for_title(&self, kind: MediaKind, tmdb_id: u64) -> Vec<&TurnedAwayRow> {
        let title = TitleRef { kind, tmdb_id };
        let mut out: Vec<&TurnedAwayRow> = self
            .rows
            .values()
            .flatten()
            .filter(|row| match row.scope {
                Scope::Everything => row.titles.contains(&title),
                Scope::Episode { show, .. } => kind == MediaKind::Series && show == tmdb_id,
            })
            .collect();
        out.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.hash.cmp(&b.hash)));
        out
    }

    /// The rows of the release `hash`; none when it has none, and none when its row does not
    /// decode.
    pub fn of(&self, hash: &str) -> &[TurnedAwayRow] {
        self.rows
            .get(&hash.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

/// Rows for the tests of this module and of the store.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// A row turning `hash` away for `scope`, marked "Poor sound" by the admin "a1" at `at`.
    pub(crate) fn row(hash: &str, scope: Scope, titles: Vec<TitleRef>, at: u64) -> TurnedAwayRow {
        TurnedAwayRow {
            hash: hash.to_string(),
            name: Some(format!("{hash}.release")),
            scope,
            titles,
            reason: Reason::PoorSound,
            by: "a1".into(),
            by_name: "Admin".into(),
            at,
        }
    }

    /// The rows of `rows`, read as the store reads them.
    pub(crate) fn read(rows: Vec<TurnedAwayRow>) -> TurnedAway {
        let mut out = TurnedAway::default();
        for row in rows {
            out.rows.entry(row.hash.clone()).or_default().push(row);
        }
        out
    }

    /// The scope of the episode `(season, episode)` of the show `show`.
    pub(crate) fn episode(show: u64, season: u32, episode: u32) -> Scope {
        Scope::Episode {
            show,
            season,
            episode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{episode, read, row};
    use super::*;
    use crate::setup::test_support::owned;
    use crate::torrents::Origin;
    use crate::vfs::MediaType;

    const FILM: MediaKind = MediaKind::Movie;
    const SHOW: MediaKind = MediaKind::Series;

    #[test]
    fn the_form_reasons_read_back_and_turned_away_is_not_one_of_them() {
        for reason in FORM_REASONS {
            assert_eq!(Reason::from_form(reason.form_value()), Some(reason));
        }
        assert_eq!(Reason::from_form("turned-away"), None);
        assert_eq!(Reason::from_form(""), None);
        assert_eq!(Reason::from_form("WrongLanguage"), None);
        assert_eq!(Reason::WrongVersion.words(), "Wrong version or cut");
        assert_eq!(Reason::TurnedAway.words(), "Turned away");
    }

    #[test]
    fn a_release_turned_away_for_everything_is_refused_for_any_title() {
        let all = read(vec![row("aaaa", Scope::Everything, vec![], 1)]);
        assert!(all.refuses("aaaa", FILM, 7, &[]));
        assert!(all.refuses("AAAA", SHOW, 9, &[(1, 2)]));
        assert!(all.refuses("aaaa", SHOW, 9, &[]));
        assert!(!all.refuses("bbbb", FILM, 7, &[]));
    }

    #[test]
    fn a_release_turned_away_for_one_episode_is_refused_for_that_episode_only() {
        let all = read(vec![row("aaaa", episode(9, 2, 3), vec![], 1)]);
        assert!(all.refuses("aaaa", SHOW, 9, &[(2, 3)]));
        assert!(all.refuses("aaaa", SHOW, 9, &[(2, 2), (2, 3)]));
        assert!(!all.refuses("aaaa", SHOW, 9, &[(2, 2)]));
        assert!(!all.refuses("aaaa", SHOW, 8, &[(2, 3)]));
        assert!(!all.refuses("aaaa", FILM, 9, &[]));
        assert!(!all.refuses("aaaa", FILM, 9, &[(2, 3)]));
    }

    #[test]
    fn refuses_season_takes_any_episode_of_the_season() {
        let all = read(vec![row("aaaa", episode(9, 2, 3), vec![], 1)]);
        assert!(all.refuses_season("aaaa", 9, 2));
        assert!(!all.refuses_season("aaaa", 9, 1));
        assert!(!all.refuses_season("aaaa", 8, 2));
        let whole = read(vec![row("bbbb", Scope::Everything, vec![], 1)]);
        assert!(whole.refuses_season("bbbb", 9, 1));
    }

    #[test]
    fn an_unreadable_row_refuses_its_hash_for_everything() {
        let all = TurnedAway {
            unreadable: HashSet::from(["aaaa".to_string()]),
            ..TurnedAway::default()
        };
        assert!(all.refuses("AAAA", FILM, 7, &[]));
        assert!(all.refuses("aaaa", SHOW, 9, &[(1, 1)]));
        assert!(all.refuses_season("aaaa", 9, 1));
        assert!(all
            .strip(vec![(
                "aaaa".into(),
                owned(MediaType::Movie, 7, Origin::Fetched)
            )])
            .is_empty());
        assert!(all.of("aaaa").is_empty());
        assert!(!all.refuses("bbbb", FILM, 7, &[]));
    }

    #[test]
    fn strip_drops_a_whole_copy_and_the_turned_away_episodes_of_a_pack() {
        let show_copy = |provides: Vec<(u32, u32)>| {
            let mut copy = owned(MediaType::Show, 9, Origin::Fetched);
            copy.provides = provides;
            copy
        };
        let all = read(vec![
            row("pack", episode(9, 2, 3), vec![], 1),
            row("single", episode(9, 2, 3), vec![], 1),
            row("film", Scope::Everything, vec![], 1),
            row("other", episode(8, 2, 3), vec![], 1),
        ]);
        let stripped = all.strip(vec![
            ("PACK".into(), show_copy(vec![(2, 1), (2, 2), (2, 3)])),
            ("single".into(), show_copy(vec![(2, 3)])),
            ("film".into(), owned(MediaType::Movie, 7, Origin::Fetched)),
            ("other".into(), show_copy(vec![(2, 3)])),
            ("unknown".into(), show_copy(vec![])),
            ("kept".into(), owned(MediaType::Movie, 7, Origin::Fetched)),
        ]);
        let left: Vec<(&str, Vec<(u32, u32)>)> = stripped
            .iter()
            .map(|(hash, copy)| (hash.as_str(), copy.provides.clone()))
            .collect();
        assert_eq!(
            left,
            vec![
                ("PACK", vec![(2, 1), (2, 2)]),
                ("other", vec![(2, 3)]),
                ("unknown", vec![]),
                ("kept", vec![]),
            ]
        );
    }

    #[test]
    fn for_title_lists_whole_rows_by_their_titles_and_episode_rows_by_their_show() {
        let film = TitleRef {
            kind: FILM,
            tmdb_id: 9,
        };
        let show = TitleRef {
            kind: SHOW,
            tmdb_id: 9,
        };
        let all = read(vec![
            row("set", Scope::Everything, vec![film, show], 1),
            row("filmonly", Scope::Everything, vec![film], 2),
            row("ep", episode(9, 1, 1), vec![], 3),
            row("ep8", episode(8, 1, 1), vec![], 4),
            row("nowhere", Scope::Everything, vec![], 5),
        ]);
        let hashes = |rows: Vec<&TurnedAwayRow>| -> Vec<String> {
            rows.into_iter().map(|r| r.hash.clone()).collect()
        };
        assert_eq!(hashes(all.for_title(FILM, 9)), vec!["filmonly", "set"]);
        assert_eq!(hashes(all.for_title(SHOW, 9)), vec!["ep", "set"]);
        assert_eq!(hashes(all.for_title(SHOW, 8)), vec!["ep8"]);
        assert!(all.for_title(FILM, 8).is_empty());
        assert_eq!(all.of("EP").len(), 1);
        assert!(all.of("none").is_empty());
    }
}
