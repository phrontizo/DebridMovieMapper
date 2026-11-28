//! Pacing for searches: a budget per job run and a back-off after a search that finds nothing.

use std::collections::HashMap;

use crate::acquire::AcquireOutcome;
use crate::store::Store;

/// How often fetching one slot has failed, and when it last did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FetchMiss {
    pub misses: u32,
    pub last_at: u64,
}

/// How long after one miss the slot is searched again.
pub const FIRST_RETRY_SECS: u64 = 86_400;
/// How long after the last of two or more misses the slot is searched again.
pub const LATER_RETRY_SECS: u64 = 7 * 86_400;

/// One miss is due a day after it; two or more are due a week after the last.
pub fn miss_due(miss: &FetchMiss, now: u64) -> bool {
    let wait = match miss.misses {
        0 => return true,
        1 => FIRST_RETRY_SECS,
        _ => LATER_RETRY_SECS,
    };
    now >= miss.last_at.saturating_add(wait)
}

/// Stable sort: items with `Some(added_at)` first, oldest first, then the rest in their existing order.
pub fn ui_first<T>(ops: &mut [T], ui_added_at: impl Fn(&T) -> Option<u64>) {
    ops.sort_by_key(|op| match ui_added_at(op) {
        Some(at) => (0u8, at),
        None => (1u8, 0),
    });
}

/// Admits the searches of one job run: a fixed budget, and no slot whose last miss is not yet due.
pub struct FetchPacer {
    budget_left: usize,
    misses: HashMap<String, FetchMiss>,
    now: u64,
    deferred: usize,
}

impl FetchPacer {
    pub async fn load(store: &Store, budget: usize, now: u64) -> Self {
        Self {
            budget_left: budget,
            misses: store.all_fetch_misses().await,
            now,
            deferred: 0,
        }
    }

    /// False when the slot's miss is not yet due, or the budget is spent. Admitting spends one unit.
    pub fn admit(&mut self, slot: &str) -> bool {
        let due = self.misses.get(slot).is_none_or(|m| miss_due(m, self.now));
        if !due || self.budget_left == 0 {
            self.deferred += 1;
            return false;
        }
        self.budget_left -= 1;
        true
    }

    /// NoAcceptableRelease records a miss. Acquired or Pending clears one. Any other outcome, or None, changes nothing.
    pub async fn settle(&mut self, store: &Store, slot: &str, outcome: Option<&AcquireOutcome>) {
        match outcome {
            Some(AcquireOutcome::NoAcceptableRelease) => {
                match store.record_fetch_miss(slot.to_string(), self.now).await {
                    Ok(()) => {
                        let m = self.misses.entry(slot.to_string()).or_insert(FetchMiss {
                            misses: 0,
                            last_at: 0,
                        });
                        m.misses = m.misses.saturating_add(1);
                        m.last_at = self.now;
                    }
                    Err(e) => tracing::warn!("could not record a fetch miss for {slot}: {e}"),
                }
            }
            Some(AcquireOutcome::Acquired(_) | AcquireOutcome::Pending(_)) => {
                match store.clear_fetch_miss(slot.to_string()).await {
                    Ok(()) => {
                        self.misses.remove(slot);
                    }
                    Err(e) => tracing::warn!("could not clear the fetch miss for {slot}: {e}"),
                }
            }
            _ => {}
        }
    }

    /// How many slots `admit` has refused so far.
    pub fn deferred(&self) -> usize {
        self.deferred
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acquire::AcquireOutcome;
    use crate::store::{movie_slot, Store};

    #[test]
    fn a_first_miss_waits_a_day_and_later_misses_wait_a_week() {
        assert!(!miss_due(
            &FetchMiss {
                misses: 1,
                last_at: 1000
            },
            1000 + 86_399
        ));
        assert!(miss_due(
            &FetchMiss {
                misses: 1,
                last_at: 1000
            },
            1000 + 86_400
        ));
        assert!(!miss_due(
            &FetchMiss {
                misses: 2,
                last_at: 1000
            },
            1000 + 604_799
        ));
        assert!(miss_due(
            &FetchMiss {
                misses: 2,
                last_at: 1000
            },
            1000 + 604_800
        ));
    }

    #[test]
    fn zero_misses_is_due() {
        assert!(miss_due(
            &FetchMiss {
                misses: 0,
                last_at: u64::MAX
            },
            0
        ));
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
        assert_eq!(
            misses[&movie_slot(2)],
            FetchMiss {
                misses: 1,
                last_at: 2000
            }
        );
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
        assert_eq!(
            misses[&movie_slot(1)],
            FetchMiss {
                misses: 1,
                last_at: 1000
            }
        );
    }

    #[tokio::test]
    async fn a_zero_budget_admits_nothing() {
        let st = Store::in_memory();
        let mut p = FetchPacer::load(&st, 0, 2000).await;
        assert!(!p.admit(&movie_slot(1)));
        assert_eq!(p.deferred(), 1);
    }
}
