//! The pure reconcile core of the watchlist lifecycle.
//!
//! These functions do no I/O: no store, no provider, no network, no clock, no async. The caller
//! assembles one [`TitleView`] per title from the store and the provider listing, and passes the
//! time in. [`reconcile_title`] returns what to fetch and what to remove. `tasks::plan_reconcile_ops`
//! builds a view per movie and per show (movies fetched, both removed); `tasks::plan_episode_actions`
//! builds one per listed show with its aired episodes (episodes fetched).
//!
//! A title is kept while at least one user lists it. A title nobody lists has a leaving time, and
//! is removed [`removal_due`] after it, every copy whoever added it. A film with a copy that holds
//! several films is never removed, nor is any title while a copy of it in the provider listing is
//! not yet identified (`exempt_from_removal`).

use crate::vfs::MediaType;

/// One user whose watchlist holds the title, with what the reconciler needs from their entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lister {
    pub user_id: String,
    /// The episodes this user watched to the end, already filtered by the entry's `counts_from`.
    /// A movie watched to the end is `watch_state::MOVIE_ITEM`.
    pub watched_episodes: Vec<(u32, u32)>,
    /// The entry is kept forever: a lapsed episode the library owned is fetched again even when
    /// everyone has watched it.
    pub keep_forever: bool,
    /// `Some(added_at)` when the entry was added in the UI.
    pub ui_added_at: Option<u64>,
}

/// The title's owned group: every owned record of the title, engine-acquired and account-mirror
/// alike, aggregated by the caller from `owned_hashes` and the provider listing.
///
/// Shows (`tasks::plan_episode_actions`): availability is per episode. `owned_episodes` is every
/// episode the group owns (the union of its records' `provides`); `covered_episodes` is the subset
/// supplied by a copy that is present in the listing or still `Pending`, and only those count as
/// covered, so an episode whose only copy left the library is fetched again while the rest of the
/// show is present. `available` is false only when no copy of the show is present or pending (then
/// nothing is covered). A suspect empty listing counts every owned episode as covered. A kept
/// show restores a lapsed, already-watched episode from `owned_episodes` (see [`reconcile_title`]).
///
/// Movies (`tasks::plan_reconcile_ops`): `available` is group presence, and both episode lists are
/// empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owned {
    /// A representative hash of the group. The caller removes every hash of the group.
    pub hash: String,
    pub available: bool, // false → no copy present or pending in the listing → fetch again
    pub owned_episodes: Vec<(u32, u32)>, // shows: every (season, episode) the group owns
    pub covered_episodes: Vec<(u32, u32)>, // shows: owned episodes a present/pending copy supplies
}

/// Everything the reconciler needs about ONE title, assembled by the caller.
///
/// The view models one owned group per title: for a show held as several torrents, the caller
/// aggregates every hash into a single [`Owned`] (`owned_episodes` and `covered_episodes` are
/// unions across the group). Assembling one view per hash would plan one removal per copy and
/// read a partly covered show as missing.
#[derive(Debug, Clone)]
pub struct TitleView {
    pub tmdb_id: u64,
    pub media_type: MediaType,
    /// Every user who lists the title (empty → nobody lists it, and it is leaving).
    pub listers: Vec<Lister>,
    /// The title's owned group, or `None` if the library holds no copy.
    pub owned: Option<Owned>,
    /// Shows: the episodes aired as of now (from TMDB). The caller de-duplicates it, or a
    /// duplicate yields a duplicate fetch. Movies: ignored.
    pub aired_episodes: Vec<(u32, u32)>,
    /// When the title left its last list. `None` → it has no leaving time and is never removed.
    pub leaving_since: Option<u64>,
    /// Never removed while set: the title is a film with a copy that holds several films, or a
    /// copy of it in the provider listing is not yet identified.
    pub exempt_from_removal: bool,
}

/// An action the reconciler asks the jobs to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    AcquireMovie {
        tmdb_id: u64,
    },
    AcquireEpisode {
        tmdb_id: u64,
        season: u32,
        episode: u32,
    },
    /// Remove the title. `hash` is the group's representative; the caller removes every copy.
    Remove {
        tmdb_id: u64,
        hash: String,
    },
}

/// TMDB's "Specials" season number. Specials are not part of a show's regular run: they are never
/// fetched for a listed show, and they never count towards finishing one (`watchlist::show_finished`).
/// TMDB's aired set already leaves season 0 out (`tasks::aired_episodes` →
/// `tmdb_client::parse_season_numbers`); this keeps every caller consistent with it.
pub const SPECIALS_SEASON: u32 = 0;

/// True iff `(season, episode)` belongs to a show's regular run (not a Specials episode).
pub fn is_regular_episode(e: &(u32, u32)) -> bool {
    e.0 != SPECIALS_SEASON
}

/// Whether a title that left its last list at `leaving_since` is due for removal at `now`: once
/// `delay_secs` have passed. A title with no leaving time is never due, and neither is one whose
/// leaving time is still ahead of `now`.
pub fn removal_due(leaving_since: Option<u64>, now: u64, delay_secs: u64) -> bool {
    leaving_since
        .and_then(|since| since.checked_add(delay_secs))
        .is_some_and(|due| now >= due)
}

/// True iff episode `e` is supplied by a present or pending copy (a lapsed copy → false, so the
/// episode is fetched again).
fn episode_covered(title: &TitleView, e: &(u32, u32)) -> bool {
    match &title.owned {
        Some(owned) => owned.available && owned.covered_episodes.contains(e),
        None => false,
    }
}

/// Decide the actions for ONE title at `now`.
///
/// - Nobody lists it: remove it once it is owned, not exempt, and [`removal_due`]. Otherwise
///   nothing.
/// - A movie someone lists: fetch it when the library has no copy, or no copy is present.
/// - A show someone lists: fetch each aired regular episode no present or pending copy covers,
///   except one every lister has watched. An episode the library owned is fetched even then when
///   any lister keeps the title forever.
///
/// A title with a lister is never removed, whatever its leaving time says.
pub fn reconcile_title(title: &TitleView, now: u64, removal_delay_secs: u64) -> Vec<Action> {
    if title.listers.is_empty() {
        return match &title.owned {
            Some(owned)
                if !title.exempt_from_removal
                    && removal_due(title.leaving_since, now, removal_delay_secs) =>
            {
                vec![Action::Remove {
                    tmdb_id: title.tmdb_id,
                    hash: owned.hash.clone(),
                }]
            }
            _ => vec![],
        };
    }

    match title.media_type {
        MediaType::Movie => {
            let needs_fetch = title.owned.as_ref().is_none_or(|owned| !owned.available);
            if needs_fetch {
                vec![Action::AcquireMovie {
                    tmdb_id: title.tmdb_id,
                }]
            } else {
                vec![]
            }
        }
        MediaType::Show => {
            use std::collections::HashSet;
            // An episode is skipped only when EVERY lister has watched it (the intersection of
            // their watched sets): one lister who hasn't seen it still gets it.
            let watched_by_all: HashSet<(u32, u32)> = {
                let mut sets = title
                    .listers
                    .iter()
                    .map(|l| l.watched_episodes.iter().copied().collect::<HashSet<_>>());
                let first = sets.next().unwrap_or_default();
                sets.fold(first, |acc, s| acc.intersection(&s).copied().collect())
            };
            let keep_forever = title.listers.iter().any(|l| l.keep_forever);
            let owned_eps: HashSet<(u32, u32)> = title
                .owned
                .as_ref()
                .map(|o| o.owned_episodes.iter().copied().collect())
                .unwrap_or_default();
            title
                .aired_episodes
                .iter()
                .filter(|e| is_regular_episode(e))
                .filter(|e| !episode_covered(title, e))
                .filter(|e| !watched_by_all.contains(e) || (keep_forever && owned_eps.contains(e)))
                .map(|&(season, episode)| Action::AcquireEpisode {
                    tmdb_id: title.tmdb_id,
                    season,
                    episode,
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── constructors ──────────────────────────────────────────────────────────

    /// A lister who has watched `watched` to the end, with no keep-forever mark, not added in the UI.
    fn lister(user: &str, watched: &[(u32, u32)]) -> Lister {
        Lister {
            user_id: user.to_string(),
            watched_episodes: watched.to_vec(),
            keep_forever: false,
            ui_added_at: None,
        }
    }

    /// The title's owned group, under the representative hash `h1`.
    fn owned(available: bool, owned_eps: Vec<(u32, u32)>, covered_eps: Vec<(u32, u32)>) -> Owned {
        Owned {
            hash: "h1".to_string(),
            available,
            owned_episodes: owned_eps,
            covered_episodes: covered_eps,
        }
    }

    fn movie_title(tmdb: u64, listers: Vec<Lister>, owned: Option<Owned>) -> TitleView {
        TitleView {
            tmdb_id: tmdb,
            media_type: MediaType::Movie,
            listers,
            owned,
            aired_episodes: vec![],
            leaving_since: None,
            exempt_from_removal: false,
        }
    }

    fn show_title(
        tmdb: u64,
        listers: Vec<Lister>,
        owned: Option<Owned>,
        aired: &[(u32, u32)],
    ) -> TitleView {
        TitleView {
            tmdb_id: tmdb,
            media_type: MediaType::Show,
            listers,
            owned,
            aired_episodes: aired.to_vec(),
            leaving_since: None,
            exempt_from_removal: false,
        }
    }

    fn episodes(tmdb_id: u64, eps: &[(u32, u32)]) -> Vec<Action> {
        eps.iter()
            .map(|&(season, episode)| Action::AcquireEpisode {
                tmdb_id,
                season,
                episode,
            })
            .collect()
    }

    // ── movies ────────────────────────────────────────────────────────────────

    #[test]
    fn listed_movie_not_owned_acquires() {
        let t = movie_title(1, vec![lister("a", &[])], None);
        assert_eq!(
            reconcile_title(&t, 0, 604_800),
            vec![Action::AcquireMovie { tmdb_id: 1 }]
        );
    }

    #[test]
    fn listed_movie_owned_and_available_does_nothing() {
        let t = movie_title(1, vec![lister("a", &[])], Some(owned(true, vec![], vec![])));
        assert!(reconcile_title(&t, 0, 604_800).is_empty());
    }

    #[test]
    fn listed_movie_lapsed_reacquires() {
        let t = movie_title(
            1,
            vec![lister("a", &[(0, 0)])],
            Some(owned(false, vec![], vec![])),
        );
        assert_eq!(
            reconcile_title(&t, 0, 604_800),
            vec![Action::AcquireMovie { tmdb_id: 1 }],
            "a lapsed copy is fetched again, watched or not"
        );
    }

    // ── removal ───────────────────────────────────────────────────────────────

    #[test]
    fn removal_due_counts_the_delay_from_the_leaving_time() {
        assert!(
            !removal_due(None, u64::MAX, 0),
            "no leaving time: never due"
        );
        assert!(!removal_due(Some(100), 100 + 604_799, 604_800));
        assert!(removal_due(Some(100), 100 + 604_800, 604_800));
        assert!(
            removal_due(Some(100), 100, 0),
            "a zero delay is due at once"
        );
        assert!(
            !removal_due(Some(100), 99, 0),
            "a leaving time later than now is not due yet"
        );
        assert!(
            !removal_due(Some(100), u64::MAX - 1, u64::MAX),
            "a delay past the end of time is never due"
        );
    }

    #[test]
    fn an_unlisted_title_is_removed_only_once_the_delay_has_passed() {
        let mut t = movie_title(1, vec![], Some(owned(true, vec![], vec![])));
        t.leaving_since = Some(100);
        assert!(reconcile_title(&t, 100 + 604_799, 604_800).is_empty());
        assert_eq!(
            reconcile_title(&t, 100 + 604_800, 604_800),
            vec![Action::Remove {
                tmdb_id: 1,
                hash: "h1".into()
            }]
        );
        assert_eq!(
            reconcile_title(&t, 100, 0).len(),
            1,
            "a zero delay removes at once"
        );
    }

    #[test]
    fn an_unlisted_title_with_no_leaving_time_is_kept() {
        let movie = movie_title(1, vec![], Some(owned(true, vec![], vec![])));
        assert!(reconcile_title(&movie, u64::MAX, 0).is_empty());
        let show = show_title(
            2,
            vec![],
            Some(owned(true, vec![(1, 1)], vec![(1, 1)])),
            &[(1, 1)],
        );
        assert!(reconcile_title(&show, u64::MAX, 0).is_empty());
    }

    #[test]
    fn an_unlisted_title_that_is_not_owned_needs_nothing() {
        let mut t = movie_title(1, vec![], None);
        t.leaving_since = Some(0);
        assert!(reconcile_title(&t, 10_000_000, 0).is_empty());
    }

    #[test]
    fn an_exempt_title_is_never_removed() {
        let mut t = show_title(
            3,
            vec![],
            Some(owned(true, vec![(1, 1)], vec![(1, 1)])),
            &[(1, 1)],
        );
        t.leaving_since = Some(100);
        t.exempt_from_removal = true;
        assert!(
            reconcile_title(&t, 100 + 100 * 604_800, 604_800).is_empty(),
            "exempt: kept long after the delay"
        );
        t.exempt_from_removal = false;
        assert_eq!(
            reconcile_title(&t, 100 + 100 * 604_800, 604_800),
            vec![Action::Remove {
                tmdb_id: 3,
                hash: "h1".into()
            }],
            "the same title without the exemption is removed"
        );
    }

    #[test]
    fn a_listed_title_ignores_a_stale_leaving_time() {
        let mut movie = movie_title(1, vec![lister("a", &[])], Some(owned(true, vec![], vec![])));
        movie.leaving_since = Some(0);
        assert!(
            reconcile_title(&movie, 10_000_000, 0).is_empty(),
            "listed, owned and available: nothing to do, and no removal"
        );
        let mut show = show_title(
            2,
            vec![lister("a", &[(1, 1)])],
            Some(owned(true, vec![(1, 1)], vec![(1, 1)])),
            &[(1, 1), (1, 2)],
        );
        show.leaving_since = Some(0);
        assert_eq!(
            reconcile_title(&show, 10_000_000, 0),
            episodes(2, &[(1, 2)]),
            "a listed show still fetches its missing episode and is not removed"
        );
    }

    // ── shows ─────────────────────────────────────────────────────────────────

    #[test]
    fn a_listed_show_fetches_what_some_lister_has_not_watched() {
        let t = show_title(
            7,
            vec![lister("a", &[(1, 1), (1, 2)]), lister("b", &[(1, 1)])],
            None,
            &[(0, 1), (1, 1), (1, 2), (1, 3)],
        );
        assert_eq!(
            reconcile_title(&t, 0, 604_800),
            vec![
                Action::AcquireEpisode {
                    tmdb_id: 7,
                    season: 1,
                    episode: 2
                },
                Action::AcquireEpisode {
                    tmdb_id: 7,
                    season: 1,
                    episode: 3
                },
            ]
        );
    }

    #[test]
    fn covered_episodes_are_not_fetched() {
        let t = show_title(
            7,
            vec![lister("a", &[(1, 1)])],
            Some(owned(true, vec![(1, 3)], vec![(1, 3)])),
            &[(1, 1), (1, 2), (1, 3)],
        );
        assert_eq!(reconcile_title(&t, 0, 604_800), episodes(7, &[(1, 2)]));
    }

    #[test]
    fn an_owned_episode_no_present_copy_covers_is_fetched_again() {
        // Owned but not covered: the copy that supplied (1, 2) left the library.
        let t = show_title(
            7,
            vec![lister("a", &[])],
            Some(owned(true, vec![(1, 1), (1, 2)], vec![(1, 1)])),
            &[(1, 1), (1, 2)],
        );
        assert_eq!(reconcile_title(&t, 0, 604_800), episodes(7, &[(1, 2)]));
        // With no copy present at all, nothing counts as covered.
        let lapsed = show_title(
            7,
            vec![lister("a", &[])],
            Some(owned(false, vec![(1, 1), (1, 2)], vec![(1, 1), (1, 2)])),
            &[(1, 1), (1, 2)],
        );
        assert_eq!(
            reconcile_title(&lapsed, 0, 604_800),
            episodes(7, &[(1, 1), (1, 2)])
        );
    }

    #[test]
    fn a_listed_show_never_fetches_specials() {
        let t = show_title(8, vec![lister("a", &[])], None, &[(0, 1), (0, 2), (1, 1)]);
        assert_eq!(reconcile_title(&t, 0, 604_800), episodes(8, &[(1, 1)]));
    }

    #[test]
    fn keep_forever_restores_a_lapsed_episode_everyone_has_watched() {
        let mut l = lister("a", &[(1, 1)]);
        l.keep_forever = true;
        let t = show_title(
            7,
            vec![l],
            Some(owned(true, vec![(1, 1)], vec![])),
            &[(1, 1)],
        );
        assert_eq!(
            reconcile_title(&t, 0, 604_800),
            vec![Action::AcquireEpisode {
                tmdb_id: 7,
                season: 1,
                episode: 1
            }]
        );
    }

    #[test]
    fn keep_forever_restores_only_episodes_the_library_owned() {
        // Everyone has watched the whole run. Keep-forever brings back the lapsed episodes the
        // library owned, not a watched episode it never held, and without the mark nothing is
        // fetched at all.
        let watched = [(1, 1), (1, 2), (1, 3)];
        let mut kept = lister("a", &watched);
        kept.keep_forever = true;
        let lapsed = || Some(owned(false, vec![(1, 1), (1, 2)], vec![]));
        let t = show_title(30, vec![kept, lister("b", &watched)], lapsed(), &watched);
        assert_eq!(
            reconcile_title(&t, 0, 604_800),
            episodes(30, &[(1, 1), (1, 2)])
        );
        let not_kept = show_title(30, vec![lister("a", &watched)], lapsed(), &watched);
        assert!(reconcile_title(&not_kept, 0, 604_800).is_empty());
    }
}
