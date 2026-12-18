//! Pacing for searches: a budget per job run, a back-off after a search that finds nothing, and
//! the same back-off for a title that has no IMDB id, which no search can start without.

use std::collections::HashMap;

use crate::acquire::AcquireOutcome;
use crate::store::{title_of_miss_slot, Store};

/// How often fetching one slot has failed, and when it last did. With `no_imdb_id`, each of those
/// tries found that the title has no IMDB id anywhere, so no search started (a mark); without it,
/// each was a search that found nothing (a miss). A record written before the mark existed has no
/// such field and reads as a miss, and a miss is written without it, as it was then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FetchMiss {
    pub misses: u32,
    pub last_at: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_imdb_id: bool,
}

impl FetchMiss {
    /// The record after one more failed try at `now`: a search that found nothing, or, with
    /// `no_imdb_id`, a try that found no IMDB id. The count goes on from `previous` when it failed
    /// the same way, and starts again at one when it did not, so each kind of failure waits a day
    /// after its first and a week after the ones that follow. For a miss, `previous` is the slot's
    /// own record; for a mark, the highest-counted mark of the slot's title, on whichever slot.
    pub fn after(previous: Option<&FetchMiss>, now: u64, no_imdb_id: bool) -> FetchMiss {
        let before = previous
            .filter(|p| p.no_imdb_id == no_imdb_id)
            .map_or(0, |p| p.misses);
        FetchMiss {
            misses: before.saturating_add(1),
            last_at: now,
            no_imdb_id,
        }
    }
}

/// How long after one miss the slot is searched again.
pub const FIRST_RETRY_SECS: u64 = 86_400;
/// How long after the last of two or more misses the slot is searched again.
pub const LATER_RETRY_SECS: u64 = 7 * 86_400;

/// When the slot is due again: a day after one miss, a week after the last of two or more, and
/// at once with none.
pub fn next_try_at(miss: &FetchMiss) -> u64 {
    let wait = match miss.misses {
        0 => return 0,
        1 => FIRST_RETRY_SECS,
        _ => LATER_RETRY_SECS,
    };
    miss.last_at.saturating_add(wait)
}

/// One miss is due a day after it; two or more are due a week after the last.
pub fn miss_due(miss: &FetchMiss, now: u64) -> bool {
    now >= next_try_at(miss)
}

/// Stable sort: items with `Some(added_at)` first, oldest first, then the rest in their existing order.
pub fn ui_first<T>(ops: &mut [T], ui_added_at: impl Fn(&T) -> Option<u64>) {
    ops.sort_by_key(|op| match ui_added_at(op) {
        Some(at) => (0u8, at),
        None => (1u8, 0),
    });
}

/// Admits the searches of one job run: a fixed budget, no slot whose last miss is not yet due, and
/// no slot of a title one of whose slots holds a mark of no IMDB id that is not yet due.
pub struct FetchPacer {
    budget_left: usize,
    misses: HashMap<String, FetchMiss>,
    /// What each title's marks say together, built at `load` and kept in step with `misses`.
    marks: HashMap<Title, TitleMarks>,
    now: u64,
    deferred: usize,
}

/// A title: a movie or a show and its TMDB id.
type Title = (crate::vfs::MediaType, u64);

/// What a title's marks of no IMDB id say together, whichever of its slots hold them: the latest
/// of their next tries, until which every slot of the title waits, and the highest of their
/// counts, which a new mark of the title continues.
#[derive(Debug, Clone, Copy)]
struct TitleMarks {
    next_try: u64,
    count: u32,
}

impl FetchPacer {
    pub async fn load(store: &Store, budget: usize, now: u64) -> Self {
        let misses = store.all_fetch_misses().await;
        let mut marks = HashMap::new();
        for (slot, miss) in &misses {
            if let (true, Some(title)) = (miss.no_imdb_id, title_of_miss_slot(slot)) {
                note_mark(&mut marks, title, miss);
            }
        }
        Self {
            budget_left: budget,
            misses,
            marks,
            now,
            deferred: 0,
        }
    }

    /// False when the slot's miss is not yet due, when its title holds a mark of no IMDB id that
    /// is not yet due ([`Self::title_waits`]), or when the budget is spent. Admitting spends one
    /// unit; a refusal spends none.
    pub fn admit(&mut self, slot: &str) -> bool {
        let due = self.misses.get(slot).is_none_or(|m| miss_due(m, self.now));
        if !due || self.title_waits(slot) || self.budget_left == 0 {
            self.deferred += 1;
            return false;
        }
        self.budget_left -= 1;
        true
    }

    /// Give back the unit the last [`Self::admit`] spent, for a fetch it admitted that started no
    /// search and leaves nothing to record: a show whose IMDB id that fetch found waits for its
    /// episode numbers (`tasks::monitor_episodes`), or a title with no IMDB id was not asked about
    /// because Cinemeta gave no answer earlier in the run (`tasks::Fetched::CinemetaNotAsked`).
    pub fn give_back(&mut self) {
        self.budget_left += 1;
    }

    /// Whether a slot of `slot`'s title holds a mark of no IMDB id that is not yet due. The id is
    /// the title's, so while one episode's mark waits, every episode of the show waits with it.
    fn title_waits(&self, slot: &str) -> bool {
        title_of_miss_slot(slot)
            .and_then(|title| self.marks.get(&title))
            .is_some_and(|marks| self.now < marks.next_try)
    }

    /// Any outcome is a search that started, so the title has an IMDB id now: every mark of the
    /// slot's title ends, on whichever of its slots (`Store::clear_no_imdb_id`), and its misses
    /// stay. Then NoAcceptableRelease records a miss for the slot, and Acquired or Pending clears
    /// the slot's record; any other outcome leaves a miss as it is. None changes nothing.
    pub async fn settle(&mut self, store: &Store, slot: &str, outcome: Option<&AcquireOutcome>) {
        let Some(outcome) = outcome else {
            return;
        };
        let title = title_of_miss_slot(slot);
        if let Some(title) = title.filter(|t| self.marks.contains_key(t)) {
            match store.clear_no_imdb_id(slot.to_string()).await {
                Ok(()) => self.forget_marks(&title),
                Err(e) => tracing::warn!(
                    "could not clear the marks that {slot}'s title has no IMDB id after a search \
                     started: {e}"
                ),
            }
        }
        match outcome {
            AcquireOutcome::NoAcceptableRelease => {
                match store.record_fetch_miss(slot.to_string(), self.now).await {
                    Ok(()) => {
                        let miss = FetchMiss::after(self.misses.get(slot), self.now, false);
                        self.misses.insert(slot.to_string(), miss);
                    }
                    Err(e) => tracing::warn!("could not record a fetch miss for {slot}: {e}"),
                }
            }
            AcquireOutcome::Acquired(_) | AcquireOutcome::Pending(_) => {
                match store.clear_fetch_miss(slot.to_string()).await {
                    Ok(()) => {
                        self.misses.remove(slot);
                    }
                    Err(e) => tracing::warn!("could not clear the fetch miss for {slot}: {e}"),
                }
            }
            AcquireOutcome::TemporarilyUnavailable | AcquireOutcome::ProviderBusy => {}
        }
    }

    /// Drop the pacer's copy of every mark of `title`, as `Store::clear_no_imdb_id` drops them.
    fn forget_marks(&mut self, title: &Title) {
        self.marks.remove(title);
        self.misses
            .retain(|slot, m| !(m.no_imdb_id && title_of_miss_slot(slot).as_ref() == Some(title)));
    }

    /// A try of `slot` that found that its title has no IMDB id, neither stored nor at TMDB, so no
    /// search could start: record the mark, which paces the next try as a miss does. The count
    /// goes on from the title's marks, whichever of its slots hold them, as `Store::record_no_imdb_id`
    /// counts. DMM says so at info when the title had no mark, and at debug when it marks it again.
    pub async fn settle_no_imdb_id(&mut self, store: &Store, slot: &str) {
        let title = title_of_miss_slot(slot);
        let known = title.as_ref().and_then(|t| self.marks.get(t)).copied();
        match store.record_no_imdb_id(slot.to_string(), self.now).await {
            Ok(()) => {
                let previous = known.map(|marks| FetchMiss {
                    misses: marks.count,
                    last_at: 0,
                    no_imdb_id: true,
                });
                let mark = FetchMiss::after(previous.as_ref(), self.now, true);
                let again = next_try_at(&mark).saturating_sub(self.now) / 86_400;
                if known.is_none() {
                    tracing::info!(
                        "DMM cannot fetch {slot}: neither its stored details nor TMDB give it an \
                         IMDB id, which every search needs. DMM asks TMDB again in {again} day(s)."
                    );
                } else {
                    tracing::debug!(
                        "DMM still finds no IMDB id for {slot}; it asks TMDB again in {again} \
                         day(s)"
                    );
                }
                self.misses.insert(slot.to_string(), mark);
                if let Some(title) = title {
                    note_mark(&mut self.marks, title, &mark);
                }
            }
            Err(e) => {
                tracing::warn!("could not record that {slot} has no IMDB id: {e}")
            }
        }
    }

    /// How many slots `admit` has refused so far.
    pub fn deferred(&self) -> usize {
        self.deferred
    }
}

/// Count `mark`, a mark of no IMDB id of `title`, in what `marks` holds of the title.
fn note_mark(marks: &mut HashMap<Title, TitleMarks>, title: Title, mark: &FetchMiss) {
    let known = marks.entry(title).or_insert(TitleMarks {
        next_try: 0,
        count: 0,
    });
    known.next_try = known.next_try.max(next_try_at(mark));
    known.count = known.count.max(mark.misses);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acquire::AcquireOutcome;
    use crate::store::{episode_slot, movie_slot, Store};

    #[test]
    fn a_first_miss_waits_a_day_and_later_misses_wait_a_week() {
        assert!(!miss_due(&old_miss(1, 1000), 1000 + 86_399));
        assert!(miss_due(&old_miss(1, 1000), 1000 + 86_400));
        assert!(!miss_due(&old_miss(2, 1000), 1000 + 604_799));
        assert!(miss_due(&old_miss(2, 1000), 1000 + 604_800));
    }

    #[test]
    fn zero_misses_is_due() {
        assert!(miss_due(&old_miss(0, u64::MAX), 0));
    }

    #[test]
    fn ui_added_titles_go_first_oldest_first_and_the_rest_keep_their_order() {
        let mut ops = vec![("a", None), ("b", Some(300)), ("c", None), ("d", Some(100))];
        ui_first(&mut ops, |o| o.1);
        assert_eq!(
            ops.iter().map(|o| o.0).collect::<Vec<_>>(),
            vec!["d", "b", "a", "c"]
        );
    }

    #[test]
    fn ui_first_keeps_the_order_of_equal_added_at_values() {
        let mut ops = vec![
            ("a", Some(5)),
            ("b", Some(5)),
            ("c", Some(1)),
            ("d", Some(5)),
        ];
        ui_first(&mut ops, |o| o.1);
        assert_eq!(
            ops.iter().map(|o| o.0).collect::<Vec<_>>(),
            vec!["c", "a", "b", "d"]
        );
    }

    #[tokio::test]
    async fn the_pacer_spends_its_budget_skips_recent_misses_and_records_new_ones() {
        let st = Store::in_memory();
        st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
        let mut p = FetchPacer::load(&st, 2, 2000).await;
        assert!(!p.admit(&movie_slot(1)), "missed 1000 seconds ago");
        assert!(p.admit(&movie_slot(2)));
        assert!(p.admit(&movie_slot(3)));
        assert!(!p.admit(&movie_slot(4)), "budget of 2 is spent");
        assert_eq!(p.deferred(), 2);
        p.settle(
            &st,
            &movie_slot(2),
            Some(&AcquireOutcome::NoAcceptableRelease),
        )
        .await;
        p.settle(
            &st,
            &movie_slot(3),
            Some(&AcquireOutcome::TemporarilyUnavailable),
        )
        .await;
        let misses = st.all_fetch_misses().await;
        assert_eq!(misses[&movie_slot(2)], old_miss(1, 2000));
        assert!(!misses.contains_key(&movie_slot(3)));
    }

    #[tokio::test]
    async fn a_miss_survives_a_reload_and_a_later_success_clears_it() {
        let st = Store::in_memory();
        st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
        let mut p = FetchPacer::load(&st, 5, 1000 + 86_400).await;
        assert!(p.admit(&movie_slot(1)));
        p.settle(
            &st,
            &movie_slot(1),
            Some(&AcquireOutcome::Pending("h".into())),
        )
        .await;
        assert!(st.all_fetch_misses().await.is_empty());
    }

    #[tokio::test]
    async fn a_refused_not_due_slot_leaves_the_budget_untouched() {
        let st = Store::in_memory();
        st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
        let mut p = FetchPacer::load(&st, 1, 2000).await;
        assert!(!p.admit(&movie_slot(1)));
        assert!(p.admit(&movie_slot(2)));
        assert_eq!(p.deferred(), 1);
    }

    #[tokio::test]
    async fn a_slot_that_just_missed_is_refused_for_the_rest_of_the_run() {
        let st = Store::in_memory();
        let mut p = FetchPacer::load(&st, 5, 2000).await;
        assert!(p.admit(&movie_slot(1)));
        p.settle(
            &st,
            &movie_slot(1),
            Some(&AcquireOutcome::NoAcceptableRelease),
        )
        .await;
        assert!(!p.admit(&movie_slot(1)));
    }

    #[tokio::test]
    async fn a_busy_provider_and_no_outcome_change_nothing() {
        let st = Store::in_memory();
        st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
        let mut p = FetchPacer::load(&st, 5, 2000).await;
        p.settle(&st, &movie_slot(1), Some(&AcquireOutcome::ProviderBusy))
            .await;
        p.settle(&st, &movie_slot(1), None).await;
        p.settle(&st, &movie_slot(2), Some(&AcquireOutcome::ProviderBusy))
            .await;
        p.settle(&st, &movie_slot(2), None).await;
        let misses = st.all_fetch_misses().await;
        assert_eq!(misses.len(), 1);
        assert_eq!(misses[&movie_slot(1)], old_miss(1, 1000));
    }

    #[tokio::test]
    async fn a_zero_budget_admits_nothing() {
        let st = Store::in_memory();
        let mut p = FetchPacer::load(&st, 0, 2000).await;
        assert!(!p.admit(&movie_slot(1)));
        assert_eq!(p.deferred(), 1);
    }

    /// Finding 34 of the follow-up: a record written before the mark of no IMDB id existed reads
    /// as the ordinary miss it was, and an ordinary miss is written as it was then, so a build
    /// from before the mark reads it too. A mark reads back as written.
    #[tokio::test]
    async fn a_record_from_before_the_mark_reads_as_an_ordinary_miss() {
        let old: FetchMiss = serde_json::from_str(r#"{"misses":2,"last_at":1000}"#).unwrap();
        assert_eq!(
            old,
            FetchMiss {
                misses: 2,
                last_at: 1000,
                no_imdb_id: false
            }
        );
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"misses":2,"last_at":1000}"#
        );
        let mark = FetchMiss {
            misses: 1,
            last_at: 5,
            no_imdb_id: true,
        };
        let written = serde_json::to_string(&mark).unwrap();
        assert_eq!(serde_json::from_str::<FetchMiss>(&written).unwrap(), mark);

        // Stored as an older build stored it, it paces the slot as before.
        let st = Store::in_memory();
        st.put_raw_fetch_miss_row(&movie_slot(1), br#"{"misses":1,"last_at":1000}"#);
        assert_eq!(
            st.all_fetch_misses().await[&movie_slot(1)],
            old_miss(1, 1000)
        );
        let mut p = FetchPacer::load(&st, 5, 1000 + 86_399).await;
        assert!(!p.admit(&movie_slot(1)));
        let mut p = FetchPacer::load(&st, 5, 1000 + 86_400).await;
        assert!(p.admit(&movie_slot(1)));
    }

    /// An ordinary miss: `misses` searches that found nothing, the last at `last_at`.
    fn old_miss(misses: u32, last_at: u64) -> FetchMiss {
        FetchMiss {
            misses,
            last_at,
            no_imdb_id: false,
        }
    }

    /// A mark of no IMDB id: `misses` tries that found none, the last at `last_at`.
    fn mark(misses: u32, last_at: u64) -> FetchMiss {
        FetchMiss {
            no_imdb_id: true,
            ..old_miss(misses, last_at)
        }
    }

    /// The next try of a slot is a day after one miss and a week after the last of two or more;
    /// with none it is due at once.
    #[test]
    fn the_next_try_is_a_day_after_one_miss_and_a_week_after_two() {
        assert_eq!(next_try_at(&old_miss(1, 1000)), 1000 + 86_400);
        assert_eq!(next_try_at(&old_miss(3, 1000)), 1000 + 604_800);
        assert_eq!(next_try_at(&mark(1, 1000)), 1000 + 86_400);
        assert_eq!(next_try_at(&old_miss(0, u64::MAX)), 0);
    }

    /// Finding 34 of the follow-up: a try that finds no IMDB id records a mark that paces the next
    /// try as a miss does, a day and then a week. The id is the title's, so while one slot's mark
    /// is not due no slot of that title is admitted, and none of them spends the budget; another
    /// title, a film of the same number among them, is not held back.
    #[tokio::test]
    async fn a_mark_of_no_imdb_id_waits_as_a_miss_and_holds_back_its_whole_title() {
        let st = Store::in_memory();
        let first = episode_slot(7, 1, 1);
        let mut p = FetchPacer::load(&st, 4, 1000).await;
        assert!(p.admit(&first));
        p.settle_no_imdb_id(&st, &first).await;
        assert_eq!(st.all_fetch_misses().await[&first], mark(1, 1000));
        assert!(!p.admit(&first));
        assert!(!p.admit(&episode_slot(7, 1, 2)));
        assert!(!p.admit(&episode_slot(7, 2, 1)));
        assert_eq!(p.deferred(), 3);
        assert!(p.admit(&movie_slot(7)));
        assert!(p.admit(&episode_slot(70, 1, 1)));
        assert!(p.admit(&movie_slot(8)));
        assert!(!p.admit(&movie_slot(9)), "the budget of 4 is spent");

        // The next run before the day is up admits none of the show, and spends nothing on it.
        let mut p = FetchPacer::load(&st, 1, 1000 + 86_399).await;
        assert!(!p.admit(&first));
        assert!(!p.admit(&episode_slot(7, 1, 2)));
        assert!(p.admit(&movie_slot(8)));

        // A day on it is tried again, and a second mark waits a week.
        let mut p = FetchPacer::load(&st, 5, 1000 + 86_400).await;
        assert!(p.admit(&first));
        p.settle_no_imdb_id(&st, &first).await;
        assert_eq!(st.all_fetch_misses().await[&first], mark(2, 1000 + 86_400));
        let mut p = FetchPacer::load(&st, 5, 1000 + 86_400 + 604_799).await;
        assert!(!p.admit(&episode_slot(7, 1, 2)));
        let mut p = FetchPacer::load(&st, 5, 1000 + 86_400 + 604_800).await;
        assert!(p.admit(&episode_slot(7, 1, 2)));
    }

    /// Finding 34 of the follow-up: a search that starts ends the mark of no IMDB id. A copy
    /// clears the record, as for a miss; a search that finds nothing leaves an ordinary first
    /// miss, which waits a day; and a search the debrid service or the release search could not
    /// finish clears the mark, since the title now has an id. An ordinary miss is left as it was
    /// by those last two outcomes, as before.
    #[tokio::test]
    async fn a_search_that_starts_ends_the_mark() {
        // Fix round 1, E-M2: the mark settled is not yet due, so the pacer admits the slot again
        // in the same run only when its own copy of the mark went with the store's.
        let at = 2000 + 10;
        for (outcome, left) in [
            (AcquireOutcome::Pending("h".into()), None),
            (AcquireOutcome::Acquired("h".into()), None),
            (AcquireOutcome::NoAcceptableRelease, Some(old_miss(1, at))),
            (AcquireOutcome::TemporarilyUnavailable, None),
            (AcquireOutcome::ProviderBusy, None),
        ] {
            let st = Store::in_memory();
            st.record_no_imdb_id(movie_slot(1), 1000).await.unwrap();
            st.record_no_imdb_id(movie_slot(1), 2000).await.unwrap();
            assert_eq!(st.all_fetch_misses().await[&movie_slot(1)], mark(2, 2000));
            let mut p = FetchPacer::load(&st, 5, at).await;
            assert!(!p.admit(&movie_slot(1)), "the mark is not due");
            p.settle(&st, &movie_slot(1), Some(&outcome)).await;
            assert_eq!(
                st.all_fetch_misses().await.get(&movie_slot(1)).copied(),
                left,
                "{outcome:?}"
            );
            // The pacer's own copy follows the store's.
            assert_eq!(
                p.admit(&movie_slot(1)),
                left.is_none(),
                "{outcome:?}: admitted again in the same run"
            );
        }
        for outcome in [
            AcquireOutcome::TemporarilyUnavailable,
            AcquireOutcome::ProviderBusy,
        ] {
            let st = Store::in_memory();
            st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
            let mut p = FetchPacer::load(&st, 5, 1000 + 86_400).await;
            p.settle(&st, &movie_slot(1), Some(&outcome)).await;
            assert_eq!(
                st.all_fetch_misses().await[&movie_slot(1)],
                old_miss(1, 1000),
                "{outcome:?}"
            );
        }
    }

    /// A miss that a mark replaces starts the mark's count again, as a search that replaces a
    /// mark starts the miss's: each kind of failure waits a day after its first.
    #[tokio::test]
    async fn a_mark_after_a_miss_counts_from_one() {
        let st = Store::in_memory();
        st.record_fetch_miss(movie_slot(1), 1000).await.unwrap();
        st.record_fetch_miss(movie_slot(1), 2000).await.unwrap();
        let mut p = FetchPacer::load(&st, 5, 2000 + 604_800).await;
        assert!(p.admit(&movie_slot(1)));
        p.settle_no_imdb_id(&st, &movie_slot(1)).await;
        assert_eq!(
            st.all_fetch_misses().await[&movie_slot(1)],
            mark(1, 2000 + 604_800)
        );
    }

    /// Fix round 1, E-M1: a search that starts ends every mark of its title, not only its own
    /// slot's. Here a show's marked episode has left what is wanted (everyone watched it
    /// elsewhere), TMDB has since given the show an id, and another episode is searched: the mark
    /// on the first goes, in the store and in the pacer's copy, while the title's ordinary misses
    /// and another title's mark stay.
    #[tokio::test]
    async fn a_search_that_starts_ends_every_mark_of_its_title() {
        for (outcome, searched) in [
            (AcquireOutcome::NoAcceptableRelease, Some(old_miss(1, 5000))),
            (AcquireOutcome::Pending("h".into()), None),
            (AcquireOutcome::TemporarilyUnavailable, None),
        ] {
            let st = Store::in_memory();
            st.record_no_imdb_id(episode_slot(7, 1, 1), 4000)
                .await
                .unwrap();
            st.record_no_imdb_id(episode_slot(7, 2, 1), 4500)
                .await
                .unwrap();
            st.record_fetch_miss(episode_slot(7, 1, 3), 4000)
                .await
                .unwrap();
            st.record_no_imdb_id(movie_slot(7), 4000).await.unwrap();
            let mut p = FetchPacer::load(&st, 5, 5000).await;
            assert!(!p.admit(&episode_slot(7, 1, 4)), "the show's marks wait");
            p.settle(&st, &episode_slot(7, 1, 2), Some(&outcome)).await;

            let rows = st.all_fetch_misses().await;
            assert!(!rows.contains_key(&episode_slot(7, 1, 1)), "{outcome:?}");
            assert!(!rows.contains_key(&episode_slot(7, 2, 1)), "{outcome:?}");
            assert_eq!(
                rows.get(&episode_slot(7, 1, 2)).copied(),
                searched,
                "{outcome:?}"
            );
            assert_eq!(
                rows[&episode_slot(7, 1, 3)],
                old_miss(1, 4000),
                "{outcome:?}"
            );
            assert!(rows[&movie_slot(7)].no_imdb_id, "{outcome:?}");
            // The pacer's copy follows: the show's other episodes are admitted in the same run,
            // the film of the same number still waits.
            assert!(p.admit(&episode_slot(7, 1, 4)), "{outcome:?}");
            assert!(!p.admit(&movie_slot(7)), "{outcome:?}");
        }
    }

    /// Fix round 1, E-M5: the pacer knows each title's marks from `load` on. A title waits while
    /// any of its marks is not due, whichever slot it is on; and a new mark on another slot of a
    /// title that has one continues the title's count, so a show whose marked episode left what
    /// is wanted still waits a week after a second mark, not a day. The store counts the same way
    /// when the pacer is not involved.
    #[tokio::test]
    async fn a_titles_marks_are_known_from_load_and_a_new_mark_continues_its_count() {
        let st = Store::in_memory();
        // Episode 1 was marked twice; its next try is due a week after the second.
        st.record_no_imdb_id(episode_slot(7, 1, 1), 1000)
            .await
            .unwrap();
        st.record_no_imdb_id(episode_slot(7, 1, 1), 2000)
            .await
            .unwrap();
        // Episode 2 has a mark of its own that is due.
        st.put_raw_fetch_miss_row(
            &episode_slot(7, 1, 2),
            br#"{"misses":1,"last_at":0,"no_imdb_id":true}"#,
        );
        let mut p = FetchPacer::load(&st, 5, 2000 + 86_400).await;
        assert!(!p.admit(&episode_slot(7, 1, 3)), "episode 1's mark waits");
        assert!(!p.admit(&episode_slot(7, 1, 2)), "and holds episode 2 back");

        // A week on, episode 1 has left what is wanted, and episode 2 is tried and marked: its
        // mark continues the show's count of two, so it waits a week.
        let later = 2000 + 604_800;
        let mut p = FetchPacer::load(&st, 5, later).await;
        assert!(p.admit(&episode_slot(7, 1, 2)));
        p.settle_no_imdb_id(&st, &episode_slot(7, 1, 2)).await;
        assert_eq!(
            st.all_fetch_misses().await[&episode_slot(7, 1, 2)],
            mark(3, later)
        );
        assert!(
            !p.admit(&episode_slot(7, 1, 4)),
            "the new mark holds the show back"
        );
        let mut p = FetchPacer::load(&st, 5, later + 86_400).await;
        assert!(!p.admit(&episode_slot(7, 1, 4)), "a week, not a day");

        // The store continues the title's count on its own, and counts another title apart.
        st.record_no_imdb_id(episode_slot(7, 3, 1), later + 10)
            .await
            .unwrap();
        assert_eq!(
            st.all_fetch_misses().await[&episode_slot(7, 3, 1)],
            mark(4, later + 10)
        );
        st.record_no_imdb_id(episode_slot(70, 1, 1), later + 10)
            .await
            .unwrap();
        assert_eq!(
            st.all_fetch_misses().await[&episode_slot(70, 1, 1)],
            mark(1, later + 10)
        );
    }
}
