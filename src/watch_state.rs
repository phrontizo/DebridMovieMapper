//! What a user has watched: per-item play state, and the model that reads it.

use crate::vfs::MediaType;

/// The `(season, episode)` of a movie's single item.
pub const MOVIE_ITEM: (u32, u32) = (0, 0);

/// The play state of one movie or episode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ItemWatch {
    pub season: u32,
    pub episode: u32,
    pub played: bool,
    pub position_secs: u64,
    pub last_played_at: Option<u64>,
}

/// The items of one title a user has played or started, sorted by `(season, episode)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TitleWatch {
    pub items: Vec<ItemWatch>,
}

/// One change to a user's watch state for a title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchUpdate {
    pub media_type: MediaType,
    pub tmdb_id: u64,
    pub item: ItemWatch,
}

impl TitleWatch {
    /// Replace the state of `item`'s (season, episode). An item neither played nor started is removed.
    pub fn apply(&mut self, item: ItemWatch) {
        let key = (item.season, item.episode);
        match self
            .items
            .binary_search_by_key(&key, |i| (i.season, i.episode))
        {
            Ok(at) if !item.played && item.position_secs == 0 => {
                self.items.remove(at);
            }
            Ok(at) => self.items[at] = item,
            Err(_) if !item.played && item.position_secs == 0 => {}
            Err(at) => self.items.insert(at, item),
        }
    }

    /// Items watched to the end: played, no resume position, and last played at or after `counts_from` when it is set.
    pub fn watched(&self, counts_from: Option<u64>) -> Vec<(u32, u32)> {
        self.items
            .iter()
            .filter(|i| i.played && i.position_secs == 0)
            .filter(|i| match counts_from {
                Some(from) => i.last_played_at.is_some_and(|at| at >= from),
                None => true,
            })
            .map(|i| (i.season, i.episode))
            .collect()
    }

    /// The newest `last_played_at` among items that are played or have a resume position.
    pub fn last_activity(&self) -> Option<u64> {
        self.items
            .iter()
            .filter(|i| i.played || i.position_secs > 0)
            .filter_map(|i| i.last_played_at)
            .max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_item_with_a_resume_position_is_not_watched_even_when_marked_played() {
        let mut w = TitleWatch::default();
        w.apply(ItemWatch {
            season: 1,
            episode: 1,
            played: true,
            position_secs: 600,
            last_played_at: Some(50),
        });
        w.apply(ItemWatch {
            season: 1,
            episode: 2,
            played: true,
            position_secs: 0,
            last_played_at: Some(60),
        });
        assert_eq!(w.watched(None), vec![(1, 2)]);
        assert_eq!(w.last_activity(), Some(60));
    }

    #[test]
    fn counts_from_ignores_older_marks_and_marks_with_no_time() {
        let mut w = TitleWatch::default();
        w.apply(ItemWatch {
            season: 1,
            episode: 1,
            played: true,
            position_secs: 0,
            last_played_at: Some(50),
        });
        w.apply(ItemWatch {
            season: 1,
            episode: 2,
            played: true,
            position_secs: 0,
            last_played_at: None,
        });
        w.apply(ItemWatch {
            season: 1,
            episode: 3,
            played: true,
            position_secs: 0,
            last_played_at: Some(150),
        });
        assert_eq!(w.watched(Some(100)), vec![(1, 3)]);
        assert_eq!(w.watched(None).len(), 3);
    }

    #[test]
    fn applying_an_unplayed_unstarted_item_removes_it() {
        let mut w = TitleWatch::default();
        w.apply(ItemWatch {
            season: 1,
            episode: 1,
            played: true,
            position_secs: 0,
            last_played_at: Some(50),
        });
        w.apply(ItemWatch {
            season: 1,
            episode: 1,
            played: false,
            position_secs: 0,
            last_played_at: Some(70),
        });
        assert!(w.items.is_empty());
    }

    #[test]
    fn items_stay_sorted_and_a_replaced_item_keeps_one_row() {
        let mut w = TitleWatch::default();
        for (s, e) in [(2, 1), (1, 2), (1, 1), (1, 2)] {
            w.apply(ItemWatch {
                season: s,
                episode: e,
                played: true,
                position_secs: 0,
                last_played_at: Some(1),
            });
        }
        assert_eq!(w.watched(None), vec![(1, 1), (1, 2), (2, 1)]);
        assert_eq!(w.items.len(), 3);
    }
}
