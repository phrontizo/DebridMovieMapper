//! A pick (rules 10 to 21 of the releases design): an admin's choice of a release for a film or an
//! episode. The store keeps each pick as a request in its `pick_requests` table, keyed by what was
//! searched ([`PickScope::key`]), and each slot a pick filled as a mark in its `slot_picks` table,
//! which is live while the slot names the pick's hash.

use crate::release::Holds;
use crate::scraper::MediaKind;
use crate::torrents::TitleRef;
use serde::{Deserialize, Serialize};

/// What a pick was searched for: a film, or one episode of a show (rule 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickScope {
    pub title: TitleRef,
    /// `(season, episode)` for a show; `None` for a film.
    pub episode: Option<(u32, u32)>,
}

impl PickScope {
    /// The request's key in `pick_requests`: `m|<id>` for a film, `s|<id>|<season>|<episode>` for
    /// the episode of a show that was searched. One request per key (decision 7).
    pub fn key(&self) -> String {
        let id = self.title.tmdb_id;
        match (self.title.kind, self.episode) {
            (MediaKind::Movie, _) => format!("m|{id}"),
            (MediaKind::Series, Some((season, episode))) => format!("s|{id}|{season}|{episode}"),
            (MediaKind::Series, None) => format!("s|{id}"),
        }
    }
}

/// How far a pick has got (rule 21).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PickState {
    /// Recorded; the job has not added the release yet.
    Waiting,
    /// Added, and not yet ready at the debrid service; `since` is when it was added (unix seconds).
    Fetching { since: u64 },
    /// Ready, and being checked.
    Checking,
    /// Passed its checks; `slot_files` are the slots it fills, each with its file's path, for the
    /// job to swap in (decision 4).
    Passed { slot_files: Vec<(String, String)> },
    /// Failed; `reason` is the blacklist's reason, `at` when it failed (unix seconds).
    Failed { reason: String, at: u64 },
}

impl PickState {
    /// Whether the pick is on its way, so that another pick of its scope is refused (decision 7).
    pub fn in_flight(&self) -> bool {
        matches!(
            self,
            PickState::Fetching { .. } | PickState::Checking | PickState::Passed { .. }
        )
    }
}

/// A pick request, the `pick_requests` value (rule 10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickRequest {
    pub scope: PickScope,
    /// The release's hash, in lower case.
    pub hash: String,
    pub holds: Holds,
    /// The hashes ranked above it in the list it was picked from.
    pub passed_over: Vec<String>,
    /// The id of the admin who picked it.
    pub by: String,
    /// That admin's name then.
    pub by_name: String,
    /// When it was picked (unix seconds).
    pub at: u64,
    pub state: PickState,
}

/// The mark of a pick on one slot it filled, the `slot_picks` value (rule 16). Live while the
/// slot's `selection` row names `hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotPick {
    /// The picked release's hash, in lower case.
    pub hash: String,
    /// The releases passed over for this slot, which the upgrade engine never moves it to (rule 17).
    pub passed_over: Vec<String>,
    /// The id of the admin who picked it.
    pub by: String,
    /// When it was picked (unix seconds).
    pub at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(kind: MediaKind, tmdb_id: u64, episode: Option<(u32, u32)>) -> PickScope {
        PickScope {
            title: TitleRef { kind, tmdb_id },
            episode,
        }
    }

    #[test]
    fn a_scope_is_keyed_by_its_title_and_the_episode_searched() {
        assert_eq!(scope(MediaKind::Movie, 7, None).key(), "m|7");
        assert_eq!(scope(MediaKind::Series, 7, Some((2, 3))).key(), "s|7|2|3");
        assert_eq!(scope(MediaKind::Series, 7, None).key(), "s|7");
    }

    #[test]
    fn only_a_pick_that_was_added_and_not_yet_ended_is_in_flight() {
        assert!(!PickState::Waiting.in_flight());
        assert!(PickState::Fetching { since: 1 }.in_flight());
        assert!(PickState::Checking.in_flight());
        assert!(PickState::Passed { slot_files: vec![] }.in_flight());
        assert!(!PickState::Failed {
            reason: "wrong title".into(),
            at: 1
        }
        .in_flight());
    }
}
