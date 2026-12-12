//! Since when each unfinished torrent of the debrid account has been stuck (rules 1 to 3 of the
//! watchlist fetch states design).
//!
//! The scan notes every listing it trusts here ([`Unfinished::note_listing`]) and writes the
//! changes it returns to the `stuck_since` table, so that a restart restores the times
//! ([`Unfinished::restore`]). Times are unix seconds handed in by the caller; nothing here reads a
//! clock.

use crate::rd_client::Torrent;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The status of a torrent the debrid service holds whole.
const COMPLETE: &str = "downloaded";

/// The stored start of a torrent's present run of stuck listings: when the run started, and how
/// much of the torrent, in percent, had arrived by the last listing of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StuckSince {
    pub since: u64,
    pub progress: f64,
}

/// A change to the stored times that a noted listing made: a run that started or whose progress
/// changed, keyed by the lowercased hash, or a run that ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StuckChange {
    Put(String, StuckSince),
    Remove(String),
}

impl StuckChange {
    /// The lowercased hash the change is for.
    fn hash(&self) -> &str {
        match self {
            StuckChange::Put(hash, _) | StuckChange::Remove(hash) => hash,
        }
    }
}

/// What is kept of one torrent the last listing showed unfinished.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// How much of it had arrived, in percent, by the last listing.
    progress: f64,
    /// The start of its present run of stuck listings; `None` while it moves.
    since: Option<u64>,
}

/// The unfinished torrents of the last listing noted, by lowercased hash, with since when each has
/// been stuck. Never held across an await.
#[derive(Debug, Default)]
pub struct Unfinished {
    seen: std::sync::Mutex<HashMap<String, Seen>>,
    /// Changes whose write to the `stuck_since` table failed, to be written again.
    unwritten: std::sync::Mutex<Vec<StuckChange>>,
}

impl Unfinished {
    pub fn new() -> Self {
        Self::default()
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, HashMap<String, Seen>> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take in the times the `stuck_since` table holds, at start-up. Each counts as a torrent the
    /// last listing showed stuck, so the next listing goes on with its run when nothing more of it
    /// has arrived, and ends the run when something has (rule 3).
    pub(crate) fn restore(&self, stored: HashMap<String, StuckSince>) {
        let mut seen = self.seen();
        for (hash, s) in stored {
            seen.insert(
                hash.to_ascii_lowercase(),
                Seen {
                    progress: s.progress,
                    since: Some(s.since),
                },
            );
        }
    }

    /// Note `torrents`, a listing of the account fetched at `now`, and return the changes to the
    /// stored times, the ended runs first (rules 1 and 2).
    ///
    /// An unfinished torrent moves when more of it has arrived than at the listing before, or when
    /// the listing gives seeders and a speed that are both above 0. Otherwise it is stuck, from the
    /// first listing of its present run of stuck listings: a torrent seen for the first time has no
    /// listing before it, so with no seeders, a speed of 0 or neither figure it is stuck from this
    /// one. A torrent the listing shows complete, or does not show, is forgotten. Two torrents with
    /// the same hash count as one: complete when either is, with the larger progress, and moving by
    /// their figures when either is.
    pub(crate) fn note_listing(&self, torrents: &[Torrent], now: u64) -> Vec<StuckChange> {
        let mut listed: Vec<(String, Listed)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for t in torrents.iter().filter(|t| !t.hash.is_empty()) {
            let hash = t.hash.to_ascii_lowercase();
            let this = Listed {
                progress: t.progress,
                figures_moving: t.seeders.is_some_and(|n| n > 0) && t.speed.is_some_and(|n| n > 0),
                complete: t.status == COMPLETE,
            };
            match index.get(&hash) {
                Some(&i) => {
                    let l = &mut listed[i].1;
                    l.progress = l.progress.max(this.progress);
                    l.figures_moving |= this.figures_moving;
                    l.complete |= this.complete;
                }
                None => {
                    index.insert(hash.clone(), listed.len());
                    listed.push((hash, this));
                }
            }
        }

        let mut seen = self.seen();
        let mut changes = Vec::new();
        let mut gone: Vec<String> = seen
            .keys()
            .filter(|h| index.get(*h).is_none_or(|&i| listed[i].1.complete))
            .cloned()
            .collect();
        gone.sort();
        for hash in gone {
            if seen.remove(&hash).is_some_and(|s| s.since.is_some()) {
                changes.push(StuckChange::Remove(hash));
            }
        }
        for (hash, l) in listed.into_iter().filter(|(_, l)| !l.complete) {
            let before = seen.get(&hash).copied();
            let arrived = before.is_some_and(|b| l.progress > b.progress);
            if arrived || l.figures_moving {
                if before.is_some_and(|b| b.since.is_some()) {
                    changes.push(StuckChange::Remove(hash.clone()));
                }
                seen.insert(
                    hash,
                    Seen {
                        progress: l.progress,
                        since: None,
                    },
                );
                continue;
            }
            // Stuck: the run goes on, or starts at this listing. Less of it than before (a
            // service that started it again) keeps the run and stores the lower figure, which the
            // next listing, or a restart, compares with.
            let run = before.and_then(|b| b.since.map(|since| (since, b.progress)));
            let since = run.map_or(now, |(since, _)| since);
            seen.insert(
                hash.clone(),
                Seen {
                    progress: l.progress,
                    since: Some(since),
                },
            );
            if run.is_none_or(|(_, stored)| stored != l.progress) {
                changes.push(StuckChange::Put(
                    hash,
                    StuckSince {
                        since,
                        progress: l.progress,
                    },
                ));
            }
        }
        changes
    }

    /// Since when the torrent `hash` has been stuck; `None` when it is moving, complete, or was not
    /// in the last listing noted.
    pub(crate) fn stuck_since(&self, hash: &str) -> Option<u64> {
        self.seen()
            .get(hash.to_ascii_lowercase().as_str())
            .and_then(|s| s.since)
    }

    /// Whether the last listing noted showed the torrent `hash` not complete, stuck or moving. A
    /// restored time counts as such a listing until the first listing is noted.
    pub(crate) fn is_unfinished(&self, hash: &str) -> bool {
        self.seen().contains_key(hash.to_ascii_lowercase().as_str())
    }

    /// Keep `changes`, whose write failed, behind any changes already kept, to be written again
    /// ([`Self::take_unwritten`]). Only each hash's last change is kept, in the order the changes
    /// came: the table's row of a hash depends only on its last change, so writing what is kept
    /// leaves the table as writing every batch in turn would have.
    pub(crate) fn keep_unwritten(&self, changes: Vec<StuckChange>) {
        let mut unwritten = self.unwritten();
        unwritten.extend(changes);
        let mut later: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut kept: Vec<StuckChange> = unwritten
            .drain(..)
            .rev()
            .filter(|change| later.insert(change.hash().to_string()))
            .collect();
        kept.reverse();
        *unwritten = kept;
    }

    /// The changes a failed write left to write again, in order, which the caller writes ahead of
    /// a new listing's changes. Nothing is kept once they are taken.
    pub(crate) fn take_unwritten(&self) -> Vec<StuckChange> {
        std::mem::take(&mut *self.unwritten())
    }

    fn unwritten(&self) -> std::sync::MutexGuard<'_, Vec<StuckChange>> {
        self.unwritten
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Forget every torrent, and every change left to write, at a switch to another debrid
    /// account.
    pub(crate) fn clear(&self) {
        self.seen().clear();
        self.unwritten().clear();
    }
}

/// One hash of a listing, as [`Unfinished::note_listing`] reads it.
struct Listed {
    progress: f64,
    /// Whether the listing gives seeders and a speed that are both above 0.
    figures_moving: bool,
    complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use StuckChange::{Put, Remove};

    fn t(
        hash: &str,
        status: &str,
        progress: f64,
        seeders: Option<u64>,
        speed: Option<u64>,
    ) -> Torrent {
        Torrent {
            id: format!("id-{hash}"),
            hash: hash.into(),
            status: status.into(),
            progress,
            seeders,
            speed,
            ..Default::default()
        }
    }

    fn stuck(hash: &str, progress: f64) -> Torrent {
        t(hash, "incomplete", progress, Some(0), Some(0))
    }

    fn put(hash: &str, since: u64, progress: f64) -> StuckChange {
        Put(hash.into(), StuckSince { since, progress })
    }

    #[test]
    fn a_torrent_is_stuck_from_the_first_listing_that_shows_it_so() {
        let u = Unfinished::new();
        assert_eq!(
            u.note_listing(&[stuck("a", 40.0)], 1000),
            vec![put("a", 1000, 40.0)]
        );
        assert_eq!(u.stuck_since("a"), Some(1000));
        assert_eq!(u.note_listing(&[stuck("a", 40.0)], 50_000), vec![]);
        assert_eq!(u.stuck_since("a"), Some(1000));
    }

    #[test]
    fn no_seeders_or_no_speed_is_stuck() {
        for (seeders, speed) in [(Some(0), Some(500)), (Some(3), Some(0))] {
            let u = Unfinished::new();
            u.note_listing(&[t("a", "incomplete", 40.0, seeders, speed)], 1000);
            assert_eq!(u.stuck_since("a"), Some(1000), "{seeders:?} {speed:?}");
        }
    }

    #[test]
    fn seeders_and_speed_are_moving() {
        let u = Unfinished::new();
        let moving = t("a", "downloading", 40.0, Some(2), Some(900));
        assert_eq!(u.note_listing(std::slice::from_ref(&moving), 1000), vec![]);
        assert_eq!(u.note_listing(&[moving], 1060), vec![]);
        assert_eq!(u.stuck_since("a"), None);
        assert!(u.is_unfinished("a"));
    }

    #[test]
    fn a_torrent_that_moves_starts_again() {
        let u = Unfinished::new();
        u.note_listing(&[stuck("a", 40.0)], 1000);
        let moving = t("a", "downloading", 40.0, Some(2), Some(900));
        assert_eq!(u.note_listing(&[moving], 40_060), vec![Remove("a".into())]);
        assert_eq!(u.stuck_since("a"), None);
        assert_eq!(
            u.note_listing(&[stuck("a", 40.0)], 40_120),
            vec![put("a", 40_120, 40.0)]
        );
        assert_eq!(u.stuck_since("a"), Some(40_120));
    }

    #[test]
    fn more_of_it_arriving_is_moving() {
        let u = Unfinished::new();
        u.note_listing(&[stuck("a", 40.0)], 1000);
        assert_eq!(
            u.note_listing(&[stuck("a", 41.0)], 50_000),
            vec![Remove("a".into())]
        );
        assert_eq!(u.stuck_since("a"), None);
        u.note_listing(&[stuck("a", 41.0)], 50_060);
        assert_eq!(u.stuck_since("a"), Some(50_060));
    }

    #[test]
    fn a_torrent_that_gives_neither_figure_is_judged_by_what_arrives() {
        let u = Unfinished::new();
        u.note_listing(&[t("a", "downloading", 10.0, None, None)], 1000);
        assert_eq!(u.stuck_since("a"), Some(1000));
        u.note_listing(&[t("a", "downloading", 10.0, None, None)], 2000);
        assert_eq!(u.stuck_since("a"), Some(1000));
        u.note_listing(&[t("a", "downloading", 11.0, None, None)], 3000);
        assert_eq!(u.stuck_since("a"), None);
    }

    fn restored_at_1000() -> Unfinished {
        let u = Unfinished::new();
        u.restore(HashMap::from([(
            "a".to_string(),
            StuckSince {
                since: 1000,
                progress: 40.0,
            },
        )]));
        u
    }

    #[test]
    fn a_restored_time_stands_when_nothing_has_arrived() {
        let u = restored_at_1000();
        assert_eq!(u.note_listing(&[stuck("a", 40.0)], 90_000), vec![]);
        assert_eq!(u.stuck_since("a"), Some(1000));
    }

    #[test]
    fn a_restored_time_falls_when_something_has_arrived() {
        let u = restored_at_1000();
        assert_eq!(
            u.note_listing(&[stuck("a", 55.0)], 90_000),
            vec![Remove("a".into())]
        );
        assert_eq!(u.stuck_since("a"), None);
    }

    #[test]
    fn a_restored_torrent_the_listing_no_longer_shows_is_removed() {
        let u = restored_at_1000();
        let complete = t("b", "downloaded", 100.0, None, None);
        assert_eq!(
            u.note_listing(&[complete], 90_000),
            vec![Remove("a".into())]
        );
        assert_eq!(u.stuck_since("a"), None);
        assert!(!u.is_unfinished("a"));
    }

    #[test]
    fn a_restored_torrent_shown_moving_by_its_figures_is_removed() {
        let u = restored_at_1000();
        let moving = t("a", "downloading", 40.0, Some(2), Some(900));
        assert_eq!(u.note_listing(&[moving], 90_000), vec![Remove("a".into())]);
        assert_eq!(u.stuck_since("a"), None);
        assert!(u.is_unfinished("a"));
    }

    /// Less of a stuck torrent than before (a service that started it again) keeps its run and
    /// stores the lower figure; a rise above that figure, here or after a restart, ends the run.
    #[test]
    fn a_stuck_torrent_whose_progress_falls_keeps_its_run() {
        let u = Unfinished::new();
        u.note_listing(&[stuck("a", 40.0)], 1000);
        assert_eq!(
            u.note_listing(&[stuck("a", 35.0)], 2000),
            vec![put("a", 1000, 35.0)]
        );
        assert_eq!(u.stuck_since("a"), Some(1000));
        assert_eq!(u.note_listing(&[stuck("a", 35.0)], 3000), vec![]);
        assert_eq!(u.stuck_since("a"), Some(1000));

        let restarted = Unfinished::new();
        restarted.restore(HashMap::from([(
            "a".to_string(),
            StuckSince {
                since: 1000,
                progress: 35.0,
            },
        )]));
        for u in [u, restarted] {
            assert_eq!(
                u.note_listing(&[stuck("a", 38.0)], 4000),
                vec![Remove("a".into())]
            );
            assert_eq!(u.stuck_since("a"), None);
        }
    }

    /// Changes a write could not store are kept, each hash's last change in the order the changes
    /// came, so writing them again leaves what writing each batch in turn would have left; a later
    /// failure keeps them behind the ones already kept, and `clear` drops them.
    #[test]
    fn unwritten_changes_keep_each_hashs_last_change_in_order() {
        let u = Unfinished::new();
        assert_eq!(u.take_unwritten(), vec![]);
        u.keep_unwritten(vec![Remove("a".into()), put("b", 1000, 10.0)]);
        u.keep_unwritten(vec![put("a", 2000, 40.0), Remove("c".into())]);
        assert_eq!(
            u.take_unwritten(),
            vec![
                put("b", 1000, 10.0),
                put("a", 2000, 40.0),
                Remove("c".into())
            ]
        );
        assert_eq!(u.take_unwritten(), vec![], "taken once");

        u.keep_unwritten(vec![Remove("a".into())]);
        u.clear();
        assert_eq!(u.take_unwritten(), vec![]);
    }

    #[test]
    fn a_complete_or_absent_torrent_is_forgotten() {
        let u = Unfinished::new();
        u.note_listing(&[stuck("a", 40.0), stuck("b", 40.0)], 1000);
        assert!(u.is_unfinished("a") && u.is_unfinished("b"));
        let changes = u.note_listing(&[t("a", "downloaded", 100.0, None, None)], 2000);
        assert_eq!(changes, vec![Remove("a".into()), Remove("b".into())]);
        for hash in ["a", "b"] {
            assert!(!u.is_unfinished(hash), "{hash}");
            assert_eq!(u.stuck_since(hash), None, "{hash}");
        }
    }

    #[test]
    fn is_unfinished_holds_for_a_moving_torrent_too() {
        let u = Unfinished::new();
        u.note_listing(&[t("a", "downloading", 40.0, Some(2), Some(900))], 1000);
        assert!(u.is_unfinished("a"));
        assert_eq!(u.stuck_since("a"), None);
        assert!(!u.is_unfinished("b"), "a torrent no listing showed");
    }

    #[test]
    fn hashes_are_kept_in_lower_case() {
        let u = Unfinished::new();
        assert_eq!(
            u.note_listing(&[stuck("ABC", 40.0)], 1000),
            vec![put("abc", 1000, 40.0)]
        );
        assert_eq!(u.stuck_since("abc"), Some(1000));
        assert_eq!(u.stuck_since("AbC"), Some(1000));
        assert!(u.is_unfinished("ABC"));
        assert_eq!(
            u.note_listing(&[stuck("aBc", 40.0)], 2000),
            vec![],
            "the same torrent"
        );

        let r = Unfinished::new();
        r.restore(HashMap::from([(
            "DEF".to_string(),
            StuckSince {
                since: 1000,
                progress: 40.0,
            },
        )]));
        assert_eq!(r.stuck_since("def"), Some(1000));
    }

    #[test]
    fn clear_forgets_everything() {
        let u = restored_at_1000();
        u.note_listing(
            &[
                stuck("a", 40.0),
                t("b", "downloading", 5.0, Some(2), Some(900)),
            ],
            2000,
        );
        assert_eq!(u.stuck_since("a"), Some(1000));
        assert!(u.is_unfinished("b"));
        u.clear();
        for hash in ["a", "b"] {
            assert!(!u.is_unfinished(hash), "{hash}");
            assert_eq!(u.stuck_since(hash), None, "{hash}");
        }
        assert_eq!(
            u.note_listing(&[], 3000),
            vec![],
            "nothing is left to remove"
        );
    }
}
