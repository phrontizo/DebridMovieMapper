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

/// Rule 26 of the re-match design: the item `(season, episode)` of this title was moved to
/// another title or item by a correction at `at` (unix seconds), and a report of it counts only
/// when it is dated later.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MovedAway {
    pub season: u32,
    pub episode: u32,
    pub at: u64,
}

/// The items of one title a user has played or started, sorted by `(season, episode)`, and the
/// Jellyfin server they are reckoned against (rules 39 to 44 of the settings design).
///
/// `server` is the id of the server this state was last in step with (`JellyfinClient::server_id`),
/// and `unwritten` holds the items whose stored state is still to be written to it, sorted.
/// `moved_away` holds the cut-off of each item a correction moved away (rule 26 of the re-match
/// design), sorted, and a state that holds one is kept though it has no item. A state stored
/// before any of the three existed reads with none, and a state with none is stored as it was
/// before. The server's id names a household's server, so `Debug` says only whether it is set.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TitleWatch {
    pub items: Vec<ItemWatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unwritten: Vec<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub moved_away: Vec<MovedAway>,
}

impl std::fmt::Debug for TitleWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TitleWatch")
            .field("items", &self.items)
            .field("unwritten", &self.unwritten)
            .field("server", &self.server.as_ref().map(|_| "<set>"))
            .field("moved_away", &self.moved_away)
            .finish()
    }
}

/// Rule 42: what a stored item and a report of it from the server come to together. A report with
/// no play and no position is no news, and the stored item stands. Otherwise a played mark on
/// either side is kept, the position is the one of the side played later (the stored one when
/// both times are equal, a dated time being later than none), and the time is the later one.
pub fn merged(stored: &ItemWatch, reported: &ItemWatch) -> ItemWatch {
    if !reported.played && reported.position_secs == 0 {
        return stored.clone();
    }
    let later = if reported.last_played_at > stored.last_played_at {
        reported
    } else {
        stored
    };
    ItemWatch {
        season: stored.season,
        episode: stored.episode,
        played: stored.played || reported.played,
        position_secs: later.position_secs,
        last_played_at: stored.last_played_at.max(reported.last_played_at),
    }
}

/// One change to a user's watch state for a title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchUpdate {
    pub media_type: MediaType,
    pub tmdb_id: u64,
    pub item: ItemWatch,
}

impl TitleWatch {
    /// Replace the state of `item`'s (season, episode). An item neither played nor started is
    /// removed, and is no longer unwritten. Any cut-off for the item ends (rule 26 of the re-match
    /// design): a report from a sync reaches here only once `jellyfin_sync::updates_for` has found
    /// it dated later than the cut-off.
    pub fn apply(&mut self, item: ItemWatch) {
        let key = (item.season, item.episode);
        self.moved_away.retain(|m| (m.season, m.episode) != key);
        self.place(item);
    }

    /// [`Self::apply`], except that any cut-off for the item stays: what a move or a write to the
    /// server stores is no report, so the mark Jellyfin holds for the item is still to be judged
    /// against the cut-off.
    fn place(&mut self, item: ItemWatch) {
        let key = (item.season, item.episode);
        match self
            .items
            .binary_search_by_key(&key, |i| (i.season, i.episode))
        {
            Ok(at) if !item.played && item.position_secs == 0 => {
                self.items.remove(at);
                self.unwritten.retain(|k| *k != key);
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

    /// The stored state of the item `(season, episode)`.
    pub fn item(&self, season: u32, episode: u32) -> Option<&ItemWatch> {
        self.items
            .iter()
            .find(|i| i.season == season && i.episode == episode)
    }

    /// Whether the item `(season, episode)` is still to be written to the server.
    pub fn is_unwritten(&self, season: u32, episode: u32) -> bool {
        self.unwritten.contains(&(season, episode))
    }

    /// Decision 3 and rule 44: reckon this state against the server `server`. A state with no
    /// server recorded counts as in step with it: the id is recorded and nothing is marked. A
    /// state of another server has every item marked unwritten for this one ([`Self::note_unwritten`]).
    /// The same server, its id compared as `jellyfin_client::same_id` compares ids, changes nothing.
    /// Returns whether anything changed.
    pub fn reckon_against(&mut self, server: &str) -> bool {
        match self.server.as_deref() {
            Some(known) if crate::jellyfin_client::same_id(known, server) => false,
            Some(_) => {
                self.note_unwritten(server);
                true
            }
            None => {
                self.server = Some(server.to_string());
                true
            }
        }
    }

    /// Mark every item as still to be written to the server `server`, which this state is reckoned
    /// against from now on.
    pub fn note_unwritten(&mut self, server: &str) {
        self.unwritten = self.items.iter().map(|i| (i.season, i.episode)).collect();
        self.server = Some(server.to_string());
    }

    /// Take a report of `item` from the server this state is reckoned against. For an item still
    /// unwritten the stored state takes the merge of the two ([`merged`], rule 42), so a report
    /// that the item is unplayed does not clear the stored mark (rule 41), and the item stays
    /// unwritten. Any other item takes the report as [`Self::apply`] does.
    pub fn take_report(&mut self, item: ItemWatch) {
        if self.is_unwritten(item.season, item.episode) {
            if let Some(stored) = self.item(item.season, item.episode) {
                let merged = merged(stored, &item);
                self.apply(merged);
            }
            return;
        }
        self.apply(item);
    }

    /// The item `written` has been written to the server: store it and take it off the unwritten
    /// items, while the stored item is still `planned`, the one the write was worked out from, or
    /// is already `written`. Returns whether it settled; when the stored item changed meanwhile
    /// it stays unwritten, and the next run works it out again.
    pub fn settle(&mut self, planned: &ItemWatch, written: ItemWatch) -> bool {
        let key = (written.season, written.episode);
        if !self.is_unwritten(key.0, key.1) {
            return false;
        }
        match self.item(key.0, key.1) {
            Some(stored) if stored == planned || *stored == written => {}
            _ => return false,
        }
        self.unwritten.retain(|k| *k != key);
        self.place(written);
        true
    }

    /// Whether the state holds nothing to keep: no item and no cut-off. Its row is then removed.
    pub fn holds_nothing(&self) -> bool {
        self.items.is_empty() && self.moved_away.is_empty()
    }

    /// Take the item `(season, episode)` out, for a correction at `at` that moves it to another
    /// title or item: it is no longer unwritten here, and a cut-off at `at` is kept for it (rule
    /// 26 of the re-match design). Returns the item; with none stored, nothing changes.
    pub fn take_out(&mut self, season: u32, episode: u32, at: u64) -> Option<ItemWatch> {
        let key = (season, episode);
        let found = self
            .items
            .binary_search_by_key(&key, |i| (i.season, i.episode))
            .ok()?;
        let item = self.items.remove(found);
        self.unwritten.retain(|k| *k != key);
        let cut_off = MovedAway {
            season,
            episode,
            at,
        };
        match self
            .moved_away
            .binary_search_by_key(&key, |m| (m.season, m.episode))
        {
            Ok(i) => self.moved_away[i] = cut_off,
            Err(i) => self.moved_away.insert(i, cut_off),
        }
        Some(item)
    }

    /// Put `item`, moved here by a correction, in its place, and mark it still to be written to
    /// the server when `unwritten` says so. A cut-off already kept for it stays (rule 26 of the
    /// re-match design): the mark Jellyfin holds for this item is still the one from before the
    /// correction that moved its own play away, as in a swap of two items within one title.
    pub fn put_moved(&mut self, item: ItemWatch, unwritten: bool) {
        let key = (item.season, item.episode);
        self.place(item);
        if unwritten && self.item(key.0, key.1).is_some() {
            if let Err(i) = self.unwritten.binary_search(&key) {
                self.unwritten.insert(i, key);
            }
        }
    }

    /// The time of the correction that moved the item `(season, episode)` away, while no report
    /// dated later has ended the cut-off (rule 26 of the re-match design).
    pub fn moved_away_at(&self, season: u32, episode: u32) -> Option<u64> {
        self.moved_away
            .iter()
            .find(|m| m.season == season && m.episode == episode)
            .map(|m| m.at)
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

    fn item(
        season: u32,
        episode: u32,
        played: bool,
        position_secs: u64,
        at: Option<u64>,
    ) -> ItemWatch {
        ItemWatch {
            season,
            episode,
            played,
            position_secs,
            last_played_at: at,
        }
    }

    /// A state of two episodes, played and started, reckoned against `server`.
    fn on(server: Option<&str>) -> TitleWatch {
        let mut w = TitleWatch::default();
        w.apply(item(1, 1, true, 0, Some(100)));
        w.apply(item(1, 2, false, 600, Some(200)));
        w.server = server.map(str::to_string);
        w
    }

    /// Decision 3: a state with no server recorded counts as in step with the server it is first
    /// reckoned against, which is recorded and marks nothing unwritten; the same server, its id
    /// written with dashes or capitals, changes nothing; another server marks every item
    /// unwritten for it.
    #[test]
    fn a_state_is_reckoned_against_one_server() {
        let mut w = on(None);
        assert!(w.reckon_against("a1b2c3d4e5f60718293a4b5c6d7e8f90"));
        assert_eq!(
            w.server.as_deref(),
            Some("a1b2c3d4e5f60718293a4b5c6d7e8f90")
        );
        assert!(w.unwritten.is_empty());

        assert!(!w.reckon_against("A1B2C3D4-E5F6-0718-293A-4B5C6D7E8F90"));
        assert!(w.unwritten.is_empty());

        assert!(w.reckon_against("99999999999999999999999999999999"));
        assert_eq!(
            w.server.as_deref(),
            Some("99999999999999999999999999999999")
        );
        assert_eq!(w.unwritten, vec![(1, 1), (1, 2)]);
        assert!(!w.reckon_against("99999999999999999999999999999999"));

        let mut moved = on(Some("a"));
        moved.note_unwritten("b");
        assert_eq!(
            (moved.server.as_deref(), moved.unwritten.len()),
            (Some("b"), 2)
        );
    }

    /// Rule 41: a report of an item still unwritten that it is unplayed and unstarted does not
    /// clear the stored mark. Once the item is written, such a report clears it as before.
    #[test]
    fn an_unplayed_report_clears_a_mark_only_once_it_is_written() {
        let mut w = on(Some("a"));
        w.note_unwritten("b");
        w.take_report(item(1, 1, false, 0, None));
        w.take_report(item(1, 2, false, 0, Some(900)));
        assert_eq!(w, {
            let mut kept = on(Some("b"));
            kept.unwritten = vec![(1, 1), (1, 2)];
            kept
        });

        let stored = w.items[0].clone();
        assert!(w.settle(&stored, stored.clone()));
        assert_eq!(w.unwritten, vec![(1, 2)]);
        w.take_report(item(1, 1, false, 0, None));
        assert_eq!(
            w.items.len(),
            1,
            "the written item's unplayed report clears it"
        );
        assert_eq!(w.items[0].episode, 2);
    }

    /// Rule 42: of a stored item and a report from the server, a played mark on either side is
    /// kept, the later play's position wins, and the time is the later one. A report with no play
    /// and no position changes nothing.
    #[test]
    fn a_merge_never_undoes_a_played_mark_and_the_later_position_wins() {
        let finished = item(1, 1, true, 0, Some(300));
        let later_start = item(1, 1, false, 900, Some(400));
        assert_eq!(
            merged(&finished, &later_start),
            item(1, 1, true, 900, Some(400))
        );
        let earlier_start = item(1, 1, false, 900, Some(100));
        assert_eq!(merged(&finished, &earlier_start), finished);

        let at_600 = item(1, 1, false, 600, Some(100));
        assert_eq!(
            merged(&at_600, &item(1, 1, false, 1200, Some(500))),
            item(1, 1, false, 1200, Some(500))
        );
        assert_eq!(
            merged(&item(1, 1, false, 1200, Some(500)), &at_600),
            item(1, 1, false, 1200, Some(500))
        );
        assert_eq!(
            merged(&at_600, &item(1, 1, true, 0, Some(200))),
            item(1, 1, true, 0, Some(200))
        );

        let undated = item(1, 1, true, 0, None);
        assert_eq!(merged(&undated, &item(1, 1, false, 0, None)), undated);
        assert_eq!(
            merged(&undated, &item(1, 1, false, 300, Some(50))),
            item(1, 1, true, 300, Some(50))
        );

        // An unwritten item takes the merge, and stays unwritten.
        let mut w = on(Some("a"));
        w.note_unwritten("b");
        w.take_report(item(1, 2, true, 0, Some(250)));
        assert_eq!(w.items[1], item(1, 2, true, 0, Some(250)));
        assert_eq!(w.unwritten, vec![(1, 1), (1, 2)]);
    }

    /// Settling a written item stores what was written and takes it off the unwritten items, while
    /// the stored item is still the one the write was planned from, or already what was written.
    /// Otherwise it changes nothing and the item stays unwritten.
    #[test]
    fn a_written_item_settles_only_while_it_is_as_it_was_planned() {
        let mut w = on(Some("a"));
        w.note_unwritten("b");
        let planned = w.items[1].clone();
        let written = item(1, 2, false, 900, Some(400));
        let mut changed = w.clone();
        changed.items[1].position_secs = 700;
        assert!(!changed.settle(&planned, written.clone()));
        assert_eq!(changed.unwritten.len(), 2);

        assert!(w.settle(&planned, written.clone()));
        assert_eq!(
            (w.items[1].clone(), w.unwritten.clone()),
            (written.clone(), vec![(1, 1)])
        );
        assert!(!w.settle(&planned, written), "settled once");
    }

    /// Rule 26 of the re-match design: an item a correction takes out leaves the state and is no
    /// longer unwritten there, and a cut-off at the correction's time is kept for it alone. Taking
    /// out an item that is not stored changes nothing.
    #[test]
    fn an_item_taken_out_is_returned_and_leaves_a_cut_off() {
        let mut w = on(Some("a"));
        w.note_unwritten("b");
        assert_eq!(w.take_out(1, 1, 5000), Some(item(1, 1, true, 0, Some(100))));
        assert_eq!(w.items, vec![item(1, 2, false, 600, Some(200))]);
        assert_eq!(w.unwritten, vec![(1, 2)]);
        assert_eq!(w.moved_away_at(1, 1), Some(5000));
        assert_eq!(w.moved_away_at(1, 2), None);

        let before = w.clone();
        assert_eq!(w.take_out(1, 1, 6000), None);
        assert_eq!(w.take_out(3, 3, 6000), None);
        assert_eq!(w, before);
    }

    /// A state whose last item a correction took out still holds the cut-off, is not a state with
    /// nothing to keep, and is stored and read back with it.
    #[test]
    fn a_state_whose_last_item_left_still_holds_its_cut_off() {
        let mut w = TitleWatch::default();
        w.apply(item(0, 0, true, 0, Some(100)));
        assert!(w.take_out(0, 0, 5000).is_some());
        assert!(w.items.is_empty());
        assert!(!w.holds_nothing());
        let back: TitleWatch = serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert_eq!(back.moved_away_at(0, 0), Some(5000));
        assert!(TitleWatch::default().holds_nothing());
    }

    /// Rule 26 of the re-match design: an item a correction moves here goes in order and is
    /// unwritten only when told. A cut-off already kept for it stays, since the mark Jellyfin
    /// holds for the item is still the old one; only a report dated later ends it.
    #[test]
    fn a_moved_item_goes_in_order_and_keeps_its_cut_off() {
        let mut w = TitleWatch::default();
        for (s, e) in [(1, 1), (1, 2), (1, 3)] {
            w.apply(item(s, e, true, 0, Some(100)));
        }
        w.take_out(1, 2, 5000);
        w.put_moved(item(1, 2, false, 300, Some(400)), true);
        w.put_moved(item(2, 1, true, 0, Some(450)), false);
        let order: Vec<(u32, u32)> = w.items.iter().map(|i| (i.season, i.episode)).collect();
        assert_eq!(order, [(1, 1), (1, 2), (1, 3), (2, 1)]);
        assert_eq!(w.item(1, 2), Some(&item(1, 2, false, 300, Some(400))));
        assert_eq!(w.unwritten, vec![(1, 2)]);
        assert_eq!(w.moved_away_at(1, 2), Some(5000));
        assert_eq!(w.moved_away_at(2, 1), None);
    }

    /// Rule 26 of the re-match design: settling a moved item written to the server is no report
    /// from it, so the item's cut-off stays.
    #[test]
    fn settling_a_moved_item_keeps_its_cut_off() {
        let mut w = on(Some("a"));
        w.take_out(1, 2, 5000);
        let moved = item(1, 2, true, 0, Some(100));
        w.put_moved(moved.clone(), true);
        assert!(w.settle(&moved, moved.clone()));
        assert!(w.unwritten.is_empty());
        assert_eq!(w.moved_away_at(1, 2), Some(5000));
    }

    /// A report the state takes for an item ends that item's cut-off, and no other.
    #[test]
    fn applying_an_item_ends_its_cut_off() {
        let mut w = on(None);
        w.take_out(1, 1, 5000);
        w.take_out(1, 2, 5000);
        w.apply(item(1, 1, true, 0, Some(6000)));
        assert_eq!(w.moved_away_at(1, 1), None);
        assert_eq!(w.moved_away_at(1, 2), Some(5000));
    }

    /// A row stored before this record existed reads with no unwritten item, no server and no
    /// cut-off, and a state that has none of them is stored exactly as before. `Debug` shows
    /// whether a server is set, never its id.
    #[test]
    fn a_state_from_before_reads_and_is_stored_as_it_was() {
        let old = r#"{"items":[{"season":0,"episode":0,"played":true,"position_secs":0,"last_played_at":5}]}"#;
        let w: TitleWatch = serde_json::from_str(old).unwrap();
        assert!(w.unwritten.is_empty() && w.server.is_none());
        assert!(w.moved_away.is_empty());
        assert_eq!(serde_json::to_string(&w).unwrap(), old);

        let mut moved = w.clone();
        moved.note_unwritten("4f1c9e2a7b3d4e5f8a9b0c1d2e3f4a5b");
        let back: TitleWatch =
            serde_json::from_str(&serde_json::to_string(&moved).unwrap()).unwrap();
        assert_eq!(back, moved);
        assert!(!format!("{moved:?}").contains("4f1c9e2a"), "{moved:?}");
    }
}
