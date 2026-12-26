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

/// The stored start of a torrent's present run of stuck listings: when the run started, how much
/// of the torrent, in percent, had arrived by the last listing of it, and its id at the debrid
/// service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StuckSince {
    pub since: u64,
    pub progress: f64,
    /// The id the debrid service listed the torrent under; empty in a row written before the id
    /// was stored, which takes the id of the next listing that shows its hash.
    #[serde(default)]
    pub torrent_id: String,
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
#[derive(Debug, Clone)]
struct Seen {
    /// How much of it had arrived, in percent, by the last listing.
    progress: f64,
    /// The start of its present run of stuck listings; `None` while it moves or is paused.
    since: Option<u64>,
    /// The id the debrid service listed it under; empty for a restored time stored without one.
    torrent_id: String,
    /// Whether it is finished and its files are lost ([`Torrent::lost`]). Not stored, so a restored
    /// time says it is not.
    lost: bool,
}

/// How the last listing noted showed a torrent, for the pages ([`Unfinished::shown`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shown {
    /// Complete, or not listed at all.
    Whole,
    /// Not complete, stuck or moving. A restored time counts as such a listing until the first
    /// listing is noted.
    Unfinished,
    /// Finished, with its files lost at the debrid service.
    Lost,
}

/// The unfinished torrents of the last listing noted, by lowercased hash, with since when each has
/// been stuck. Never held across an await.
#[derive(Debug, Default)]
pub struct Unfinished {
    seen: std::sync::Mutex<HashMap<String, Seen>>,
    /// The ids of the torrents that listing showed lost ([`Torrent::lost`]).
    lost: std::sync::Mutex<std::collections::HashSet<String>>,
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
    /// has arrived and it is listed under the same id, and ends the run otherwise (rule 3).
    pub(crate) fn restore(&self, stored: HashMap<String, StuckSince>) {
        let mut seen = self.seen();
        for (hash, s) in stored {
            seen.insert(
                hash.to_ascii_lowercase(),
                Seen {
                    progress: s.progress,
                    since: Some(s.since),
                    torrent_id: s.torrent_id,
                    lost: false,
                },
            );
        }
    }

    /// Note `torrents`, a listing of the account fetched at `now`, and return the changes to the
    /// stored times, the ended runs first (rules 1 and 2).
    ///
    /// An unfinished torrent moves when more of it has arrived than at the listing before, or when
    /// the listing gives a speed above 0, whatever it says of the seeders ([`figures_moving`]). One
    /// the user paused at the debrid service ([`paused`]) is never stuck. Otherwise it is stuck,
    /// from the first listing of its present run of stuck listings: a torrent seen for the first
    /// time has no listing before it, so with a speed of 0 or none it is stuck from this one. Less
    /// of it than before, or the hash listed under another id, is another add of the hash, so its
    /// run starts again. A torrent the listing shows complete, or does not show, is forgotten; one
    /// whose files the debrid service has lost ([`Torrent::lost`]) counts as stuck though it is
    /// listed as finished, so its run lasts as long as it stays lost. Two
    /// torrents with the same hash count as one: complete when either is, with the larger
    /// progress, not stuck when either is moving or paused, and the same torrent as before when
    /// either has the id it had.
    pub(crate) fn note_listing(&self, torrents: &[Torrent], now: u64) -> Vec<StuckChange> {
        *self.lost() = (torrents.iter().filter(|t| t.lost))
            .map(|t| t.id.clone())
            .collect();
        let mut listed: Vec<(String, Listed)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for t in torrents.iter().filter(|t| !t.hash.is_empty()) {
            let hash = t.hash.to_ascii_lowercase();
            let not_stuck = figures_moving(t) || paused(&t.status);
            let lost = t.status == COMPLETE && t.lost;
            let complete = t.status == COMPLETE && !t.lost;
            match index.get(&hash) {
                Some(&i) => {
                    let l = &mut listed[i].1;
                    l.lost &= lost;
                    l.progress = l.progress.max(t.progress);
                    l.not_stuck |= not_stuck;
                    l.complete |= complete;
                    l.ids.push(t.id.clone());
                }
                None => {
                    index.insert(hash.clone(), listed.len());
                    listed.push((
                        hash,
                        Listed {
                            progress: t.progress,
                            not_stuck,
                            complete,
                            lost,
                            ids: vec![t.id.clone()],
                        },
                    ));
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
            let old = seen.get(&hash).cloned();
            let had_run = old.as_ref().is_some_and(|b| b.since.is_some());
            // What the last listing showed of this torrent: the hash under an id this listing
            // shows too, or a time restored with no id, which takes the id listed now. The hash
            // under another id is another add, which nothing before it says anything of.
            let before = old.filter(|b| b.torrent_id.is_empty() || l.ids.contains(&b.torrent_id));
            let torrent_id = before
                .as_ref()
                .filter(|b| !b.torrent_id.is_empty())
                .map_or_else(|| l.ids[0].clone(), |b| b.torrent_id.clone());
            let arrived = before.as_ref().is_some_and(|b| l.progress > b.progress);
            if arrived || l.not_stuck {
                if had_run {
                    changes.push(StuckChange::Remove(hash.clone()));
                }
                seen.insert(
                    hash,
                    Seen {
                        progress: l.progress,
                        since: None,
                        torrent_id,
                        lost: l.lost,
                    },
                );
                continue;
            }
            // Stuck: the run goes on, or starts at this listing. A torrent cannot lose what has
            // arrived, so less of it than before is another add of the hash, whose run starts
            // here, restored time or not.
            let run = before
                .filter(|b| l.progress >= b.progress)
                .and_then(|b| b.since.map(|since| (since, b.torrent_id)));
            let since = run.as_ref().map_or(now, |(since, _)| *since);
            seen.insert(
                hash.clone(),
                Seen {
                    progress: l.progress,
                    since: Some(since),
                    torrent_id: torrent_id.clone(),
                    lost: l.lost,
                },
            );
            // A run that goes on is stored already, unless it was stored with no id.
            if run.is_none_or(|(_, stored_id)| stored_id != torrent_id) {
                changes.push(StuckChange::Put(
                    hash,
                    StuckSince {
                        since,
                        progress: l.progress,
                        torrent_id,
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

    /// How the last listing noted showed the torrent `hash`.
    pub(crate) fn shown(&self, hash: &str) -> Shown {
        match self.seen().get(hash.to_ascii_lowercase().as_str()) {
            None => Shown::Whole,
            Some(seen) if seen.lost => Shown::Lost,
            Some(_) => Shown::Unfinished,
        }
    }

    /// Test only: whether the last listing noted showed the torrent `hash` not complete, a lost one
    /// included.
    #[cfg(test)]
    pub(crate) fn is_unfinished(&self, hash: &str) -> bool {
        self.shown(hash) != Shown::Whole
    }

    /// The ids of the torrents whose files the debrid service has lost, by the last listing noted;
    /// none until one is.
    pub(crate) fn lost_ids(&self) -> std::collections::HashSet<String> {
        self.lost().clone()
    }

    fn lost(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        self.lost
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        self.lost().clear();
        self.unwritten().clear();
    }
}

/// One hash of a listing, as [`Unfinished::note_listing`] reads it.
struct Listed {
    progress: f64,
    /// Whether a torrent of the hash is moving by its figures, or paused.
    not_stuck: bool,
    complete: bool,
    /// Whether every torrent of the hash is finished and lost.
    lost: bool,
    /// The ids the listing shows the hash under, in the listing's order.
    ids: Vec<String>,
}

/// Whether the listing's figures show `t` arriving: a speed above 0, whatever the seeders say or
/// do not say (rule 1). Seeders with a speed of 0, or with no speed, do not.
fn figures_moving(t: &Torrent) -> bool {
    t.speed.is_some_and(|n| n > 0)
}

/// Whether `status` is that of a torrent the user paused at the debrid service, held there on
/// purpose and so never stuck: one that begins with "paused", in any letter case. Of the two
/// services only TorBox lists such a status (its `download_state`).
fn paused(status: &str) -> bool {
    status
        .get(..PAUSED.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PAUSED))
}

/// How the status of a paused torrent begins.
const PAUSED: &str = "paused";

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
            id: format!("id-{}", hash.to_ascii_lowercase()),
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

    /// The stored time of `hash`, listed under the id [`t`] gives it.
    fn at(hash: &str, since: u64, progress: f64) -> StuckSince {
        StuckSince {
            since,
            progress,
            torrent_id: format!("id-{hash}"),
        }
    }

    fn put(hash: &str, since: u64, progress: f64) -> StuckChange {
        Put(hash.into(), at(hash, since, progress))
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

    /// Rule 1: a speed of 0, or none, is stuck whatever the seeders say.
    #[test]
    fn no_speed_is_stuck_whatever_the_seeders() {
        for (seeders, speed) in [
            (Some(3), Some(0)),
            (Some(3), None),
            (Some(0), Some(0)),
            (None, Some(0)),
        ] {
            let u = Unfinished::new();
            u.note_listing(&[t("a", "incomplete", 40.0, seeders, speed)], 1000);
            assert_eq!(u.stuck_since("a"), Some(1000), "{seeders:?} {speed:?}");
        }
    }

    /// Rule 1: a speed above 0 is moving whatever the seeders say or do not say, and ends a run.
    #[test]
    fn a_speed_above_0_with_no_seeders_is_moving() {
        for seeders in [Some(0), None] {
            let u = Unfinished::new();
            let slow = t("a", "downloading", 40.0, seeders, Some(500));
            assert_eq!(
                u.note_listing(std::slice::from_ref(&slow), 1000),
                vec![],
                "{seeders:?}"
            );
            assert_eq!(u.stuck_since("a"), None, "{seeders:?}");
            assert!(u.is_unfinished("a"), "{seeders:?}");

            u.note_listing(&[stuck("a", 40.0)], 2000);
            assert_eq!(
                u.note_listing(&[slow], 3000),
                vec![Remove("a".into())],
                "{seeders:?}"
            );
            assert_eq!(u.stuck_since("a"), None, "{seeders:?}");
        }
    }

    /// A torrent the user paused at the debrid service is never stuck, and counts as unfinished.
    /// Pausing it ends its run, and one that is no longer paused starts a run afresh.
    #[test]
    fn a_paused_torrent_is_never_stuck() {
        for status in ["paused", "Paused", "PAUSED (user)", "pausedDL"] {
            let u = Unfinished::new();
            let held = t("a", status, 40.0, Some(0), Some(0));
            assert_eq!(
                u.note_listing(std::slice::from_ref(&held), 1000),
                vec![],
                "{status}"
            );
            assert_eq!(u.stuck_since("a"), None, "{status}");
            assert!(u.is_unfinished("a"), "{status}");
        }

        let u = restored_at_1000();
        let held = t("a", "paused", 40.0, Some(0), Some(0));
        assert_eq!(
            u.note_listing(std::slice::from_ref(&held), 2000),
            vec![Remove("a".into())]
        );
        assert_eq!(u.note_listing(&[held], 90_000), vec![]);
        assert_eq!(u.stuck_since("a"), None);
        assert_eq!(
            u.note_listing(&[stuck("a", 40.0)], 100_000),
            vec![put("a", 100_000, 40.0)]
        );
        assert_eq!(u.stuck_since("a"), Some(100_000));

        // A status that only holds the word elsewhere is judged by its figures.
        let u = Unfinished::new();
        u.note_listing(&[t("a", "unpaused", 40.0, Some(0), Some(0))], 1000);
        assert_eq!(u.stuck_since("a"), Some(1000));
    }

    #[test]
    fn the_lost_torrents_are_those_of_the_last_listing() {
        let unfinished = Unfinished::new();
        let mut torrent = t("a", "downloaded", 100.0, None, None);
        assert!(unfinished.lost_ids().is_empty());
        torrent.lost = true;
        unfinished.note_listing(std::slice::from_ref(&torrent), 1);
        assert_eq!(unfinished.lost_ids(), ["id-a".to_string()].into());
        torrent.lost = false;
        unfinished.note_listing(std::slice::from_ref(&torrent), 2);
        assert!(unfinished.lost_ids().is_empty());
        torrent.lost = true;
        unfinished.note_listing(&[torrent], 3);
        unfinished.clear();
        assert!(unfinished.lost_ids().is_empty());
    }

    /// A finished torrent whose files the debrid service has lost is stuck from the first listing
    /// that says so, and no longer once they are back.
    #[test]
    fn a_lost_torrent_is_stuck_until_its_files_are_back() {
        let whole = t("a", "downloaded", 100.0, Some(0), Some(0));
        let lost = Torrent {
            lost: true,
            ..whole.clone()
        };
        let u = Unfinished::new();
        assert_eq!(u.note_listing(std::slice::from_ref(&whole), 1000), vec![]);
        assert_eq!(
            u.note_listing(std::slice::from_ref(&lost), 2000),
            vec![put("a", 2000, 100.0)]
        );
        assert_eq!(u.note_listing(&[lost], 90_000), vec![]);
        assert_eq!(u.stuck_since("a"), Some(2000));
        assert_eq!(u.note_listing(&[whole], 90_060), vec![Remove("a".into())]);
        assert_eq!(u.stuck_since("a"), None);
    }

    /// A lost torrent is told apart from one still arriving, unless another torrent of its hash is
    /// arriving or whole. A restored time does not say which it was.
    #[test]
    fn a_lost_torrent_is_told_apart_from_an_unfinished_one() {
        let u = Unfinished::new();
        let whole = t("A", "downloaded", 100.0, Some(0), Some(0));
        let lost = Torrent {
            lost: true,
            ..whole.clone()
        };
        let arriving = t("a", "downloading", 40.0, Some(2), Some(900));
        for (listing, shown) in [
            (vec![lost.clone()], Shown::Lost),
            (vec![lost.clone(), lost.clone()], Shown::Lost),
            (vec![lost.clone(), arriving.clone()], Shown::Unfinished),
            (vec![arriving, lost.clone()], Shown::Unfinished),
            (vec![lost, whole], Shown::Whole),
            (vec![], Shown::Whole),
        ] {
            u.note_listing(&listing, 1000);
            assert_eq!(u.shown("a"), shown, "{listing:?}");
        }
        assert_eq!(restored_at_1000().shown("a"), Shown::Unfinished);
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
        u.restore(HashMap::from([("a".to_string(), at("a", 1000, 40.0))]));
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

    /// A torrent cannot lose what has arrived, so less of a stuck torrent than before is another
    /// add of the hash: its run starts again at that listing, here or after a restart, and stores
    /// the lower figure, which a rise then ends the run against.
    #[test]
    fn a_stuck_torrent_whose_progress_falls_starts_a_new_run() {
        let u = Unfinished::new();
        u.note_listing(&[stuck("a", 40.0)], 1000);
        assert_eq!(
            u.note_listing(&[stuck("a", 35.0)], 2000),
            vec![put("a", 2000, 35.0)]
        );
        assert_eq!(u.stuck_since("a"), Some(2000));
        assert_eq!(u.note_listing(&[stuck("a", 35.0)], 3000), vec![]);
        assert_eq!(u.stuck_since("a"), Some(2000));

        let restarted = restored_at_1000();
        assert_eq!(
            restarted.note_listing(&[stuck("a", 10.0)], 90_000),
            vec![put("a", 90_000, 10.0)]
        );
        assert_eq!(restarted.stuck_since("a"), Some(90_000));

        for u in [u, restarted] {
            assert_eq!(
                u.note_listing(&[stuck("a", 38.0)], 100_000),
                vec![Remove("a".into())]
            );
            assert_eq!(u.stuck_since("a"), None);
        }
    }

    /// The hash listed under another id is another add of it: the run starts again at that
    /// listing, here or after a restart, while a listing that also shows the id of the run goes on
    /// with it.
    #[test]
    fn a_hash_listed_under_another_id_starts_a_new_run() {
        let other = |progress| Torrent {
            id: "id-other".into(),
            ..stuck("a", progress)
        };
        let new_run = |since| {
            Put(
                "a".into(),
                StuckSince {
                    since,
                    progress: 40.0,
                    torrent_id: "id-other".into(),
                },
            )
        };
        let u = Unfinished::new();
        u.note_listing(&[stuck("a", 40.0)], 1000);
        assert_eq!(
            u.note_listing(&[stuck("a", 40.0), other(40.0)], 2000),
            vec![],
            "the run's own torrent is still listed"
        );
        assert_eq!(u.stuck_since("a"), Some(1000));
        assert_eq!(u.note_listing(&[other(40.0)], 3000), vec![new_run(3000)]);
        assert_eq!(u.stuck_since("a"), Some(3000));

        let restarted = restored_at_1000();
        assert_eq!(
            restarted.note_listing(&[other(40.0)], 90_000),
            vec![new_run(90_000)]
        );
        assert_eq!(restarted.stuck_since("a"), Some(90_000));

        // Another add that moves ends the run, though less of it has arrived.
        let moving = Torrent {
            speed: Some(900),
            ..other(5.0)
        };
        let u = restored_at_1000();
        assert_eq!(u.note_listing(&[moving], 90_000), vec![Remove("a".into())]);
        assert_eq!(u.stuck_since("a"), None);
    }

    /// A time stored before the id was takes the id of the first listing that shows its hash and
    /// keeps its time; a later listing under another id then starts a new run.
    #[test]
    fn a_time_stored_with_no_id_takes_the_listed_id_and_keeps_its_time() {
        let old_row: StuckSince =
            serde_json::from_str(r#"{"since":1000,"progress":40.0}"#).unwrap();
        assert_eq!(old_row.torrent_id, "");
        let u = Unfinished::new();
        u.restore(HashMap::from([("a".to_string(), old_row)]));
        assert_eq!(
            u.note_listing(&[stuck("a", 40.0)], 90_000),
            vec![put("a", 1000, 40.0)]
        );
        assert_eq!(u.stuck_since("a"), Some(1000));
        assert_eq!(u.note_listing(&[stuck("a", 40.0)], 91_000), vec![]);

        let other = Torrent {
            id: "id-other".into(),
            ..stuck("a", 40.0)
        };
        u.note_listing(&[other], 92_000);
        assert_eq!(u.stuck_since("a"), Some(92_000));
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
        r.restore(HashMap::from([("DEF".to_string(), at("def", 1000, 40.0))]));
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
