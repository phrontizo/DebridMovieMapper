//! Record types for per-user watchlist entries, the record of entries that left, and the changes
//! the store applies to them.

use crate::titles::TitleRecord;
use crate::tmdb_client::ShowStatus;
use crate::users::UserRecord;
use crate::vfs::MediaType;
use crate::wanted::is_regular_episode;
use crate::watch_state::{TitleWatch, MOVIE_ITEM};
use std::collections::{BTreeMap, BTreeSet};

/// How an entry got onto a user's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryOrigin {
    Ui,
    StartedWatching,
    Trakt,
    Setup,
    DirectAdd,
}

/// One title on one user's list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListEntry {
    pub user_id: String,
    pub media_type: MediaType,
    pub tmdb_id: u64,
    /// When the entry was added (unix secs).
    pub added_at: u64,
    pub origin: EntryOrigin,
    /// The user asked to keep the title; finishing it does not remove it.
    pub keep_forever: bool,
    /// The time from which watching counts towards finishing the title, if one was set.
    pub counts_from: Option<u64>,
}

/// Why an entry left a user's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LeftReason {
    Removed,
    Finished,
}

/// The record that a user's entry left, kept so the title is not added to their list again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LeftRecord {
    pub user_id: String,
    pub media_type: MediaType,
    pub tmdb_id: u64,
    pub left_at: u64,
    pub reason: LeftReason,
}

/// One change to the lists, applied with `Store::apply_list_changes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListChange {
    Add(ListEntry),
    Remove {
        user_id: String,
        media_type: MediaType,
        tmdb_id: u64,
        reason: LeftReason,
    },
    SetKeep {
        user_id: String,
        media_type: MediaType,
        tmdb_id: u64,
        keep: bool,
    },
    /// Take an entry off because its user finished the title. Applied only while the stored entry
    /// is the one the decision was made on: the same `added_at` and `counts_from`, and not kept
    /// forever. Otherwise it changes nothing.
    RemoveFinished {
        user_id: String,
        media_type: MediaType,
        tmdb_id: u64,
        added_at: u64,
        counts_from: Option<u64>,
    },
}

/// New activity: the newest watch time is later than both `tracking_since` and `left_at`.
/// "Later" is strict, and a watch with no activity time never counts as started.
pub fn started_watching(watch: &TitleWatch, tracking_since: u64, left_at: Option<u64>) -> bool {
    watch
        .last_activity()
        .is_some_and(|at| at > tracking_since && left_at.is_none_or(|left| at > left))
}

/// A movie is finished once its single item is played to the end (and counts, given `counts_from`).
pub fn movie_finished(watch: Option<&TitleWatch>, counts_from: Option<u64>) -> bool {
    watch.is_some_and(|w| w.watched(counts_from).contains(&MOVIE_ITEM))
}

/// Ended, the aired set is complete and has a regular episode, and every aired regular episode is watched.
pub fn show_finished(
    watch: Option<&TitleWatch>,
    counts_from: Option<u64>,
    status: Option<ShowStatus>,
    aired: &[(u32, u32)],
    aired_complete: bool,
) -> bool {
    if status != Some(ShowStatus::Ended) || !aired_complete {
        return false;
    }
    let watched = watch.map(|w| w.watched(counts_from)).unwrap_or_default();
    let mut regular = aired.iter().filter(|e| is_regular_episode(e)).peekable();
    regular.peek().is_some() && regular.all(|e| watched.contains(e))
}

/// The estimate used when an entry is created: Ended, and at least `episode_count` regular episodes watched.
/// False when the count is unknown or zero.
pub fn show_probably_finished(watch: Option<&TitleWatch>, title: Option<&TitleRecord>) -> bool {
    let Some(title) = title else { return false };
    let Some(count) = title.episode_count.filter(|c| *c > 0) else {
        return false;
    };
    if title.status != Some(ShowStatus::Ended) {
        return false;
    }
    let watched = watch
        .map(|w| {
            w.watched(None)
                .iter()
                .filter(|e| is_regular_episode(e))
                .count()
        })
        .unwrap_or(0);
    watched >= count as usize
}

/// `counts_from` is `Some(now)` exactly when `already_finished`.
pub fn new_entry(
    user_id: &str,
    media_type: MediaType,
    tmdb_id: u64,
    origin: EntryOrigin,
    now: u64,
    already_finished: bool,
) -> ListEntry {
    ListEntry {
        user_id: user_id.to_string(),
        media_type,
        tmdb_id,
        added_at: now,
        origin,
        keep_forever: false,
        counts_from: already_finished.then_some(now),
    }
}

/// What `plan_list_changes` reads.
pub struct ListInputs<'a> {
    pub users: &'a [UserRecord],
    pub entries: &'a [ListEntry],
    pub left: &'a [LeftRecord],
    pub watch: &'a [(String, MediaType, u64, TitleWatch)],
    pub in_library: &'a BTreeSet<(MediaType, u64)>,
}

/// Entries to add because a user started watching, and movie entries to remove because the user finished.
/// Shows are finished by the episode monitor, which has the aired set.
///
/// An add needs a tracked user, a title in the library, no entry yet, and a watch newer than both
/// `tracking_since` and the title's last `left_at`. A movie the user has already finished gets no
/// entry. A movie entry is removed when it is finished (honouring `counts_from`) and not kept forever,
/// with a `RemoveFinished` naming the entry's `added_at` and `counts_from`, so the store leaves an
/// entry that changed in the meantime. Watch rows for unknown users are ignored.
/// The result is sorted by `(user_id, media_type, tmdb_id)` so it is deterministic. A key never
/// has both a remove and an add: removes need an entry, adds need none.
pub fn plan_list_changes(inp: &ListInputs<'_>, now: u64) -> Vec<ListChange> {
    let mut changes: BTreeMap<(String, MediaType, u64), ListChange> = BTreeMap::new();
    let listed: BTreeSet<(&str, &MediaType, u64)> = inp
        .entries
        .iter()
        .map(|e| (e.user_id.as_str(), &e.media_type, e.tmdb_id))
        .collect();
    let find_watch = |user: &str, mt: &MediaType, id: u64| {
        inp.watch
            .iter()
            .find(|(u, m, i, _)| u == user && m == mt && *i == id)
            .map(|(_, _, _, w)| w)
    };

    for e in inp.entries {
        if e.media_type == MediaType::Movie
            && !e.keep_forever
            && movie_finished(
                find_watch(&e.user_id, &e.media_type, e.tmdb_id),
                e.counts_from,
            )
        {
            changes.insert(
                (e.user_id.clone(), e.media_type.clone(), e.tmdb_id),
                ListChange::RemoveFinished {
                    user_id: e.user_id.clone(),
                    media_type: e.media_type.clone(),
                    tmdb_id: e.tmdb_id,
                    added_at: e.added_at,
                    counts_from: e.counts_from,
                },
            );
        }
    }

    for (user_id, media_type, tmdb_id, watch) in inp.watch {
        let Some(since) = inp
            .users
            .iter()
            .find(|u| &u.id == user_id)
            .and_then(|u| u.tracking_since)
        else {
            continue;
        };
        if !inp.in_library.contains(&(media_type.clone(), *tmdb_id))
            || listed.contains(&(user_id.as_str(), media_type, *tmdb_id))
        {
            continue;
        }
        let left_at = inp
            .left
            .iter()
            .filter(|l| {
                &l.user_id == user_id && &l.media_type == media_type && l.tmdb_id == *tmdb_id
            })
            .map(|l| l.left_at)
            .max();
        if !started_watching(watch, since, left_at) {
            continue;
        }
        if *media_type == MediaType::Movie && movie_finished(Some(watch), None) {
            continue;
        }
        changes.insert(
            (user_id.clone(), media_type.clone(), *tmdb_id),
            ListChange::Add(new_entry(
                user_id,
                media_type.clone(),
                *tmdb_id,
                EntryOrigin::StartedWatching,
                now,
                false,
            )),
        );
    }
    changes.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::Role;
    use crate::watch_state::ItemWatch;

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

    fn watch_of(items: &[(u32, u32)]) -> TitleWatch {
        let mut w = TitleWatch::default();
        for (s, e) in items {
            w.apply(item(*s, *e, true, 0, Some(10)));
        }
        w
    }

    fn user(id: &str, tracking_since: Option<u64>) -> UserRecord {
        UserRecord {
            id: id.into(),
            name: id.into(),
            role: Role::User,
            password_hash: None,
            jellyfin_user_id: None,
            jellyfin_username: None,
            created_at: 0,
            tracking_since,
        }
    }

    #[derive(Default)]
    struct Fixture {
        users: Vec<UserRecord>,
        entries: Vec<ListEntry>,
        left: Vec<LeftRecord>,
        watch: Vec<(String, MediaType, u64, TitleWatch)>,
        in_library: BTreeSet<(MediaType, u64)>,
    }

    impl Fixture {
        fn with_user(id: &str, tracking_since: Option<u64>) -> Self {
            let mut f = Self::default();
            f.user(id, tracking_since);
            f
        }
        fn user(&mut self, id: &str, tracking_since: Option<u64>) {
            self.users.push(user(id, tracking_since));
        }
        fn in_library(&mut self, mt: MediaType, id: u64) {
            self.in_library.insert((mt, id));
        }
        /// Adds `it` to the user's watch of the title, creating the row if needed.
        fn watch(&mut self, user: &str, mt: MediaType, id: u64, it: ItemWatch) {
            match self
                .watch
                .iter_mut()
                .find(|(u, m, i, _)| u == user && *m == mt && *i == id)
            {
                Some((_, _, _, w)) => w.apply(it),
                None => {
                    let mut w = TitleWatch::default();
                    w.apply(it);
                    self.watch.push((user.into(), mt, id, w));
                }
            }
        }
        fn entry(
            &mut self,
            user: &str,
            mt: MediaType,
            id: u64,
            keep: bool,
            counts_from: Option<u64>,
        ) {
            self.entries.push(ListEntry {
                user_id: user.into(),
                media_type: mt,
                tmdb_id: id,
                added_at: 120,
                origin: EntryOrigin::Ui,
                keep_forever: keep,
                counts_from,
            });
        }
        fn left(&mut self, user: &str, mt: MediaType, id: u64, at: u64, reason: LeftReason) {
            self.left.push(LeftRecord {
                user_id: user.into(),
                media_type: mt,
                tmdb_id: id,
                left_at: at,
                reason,
            });
        }
        fn inputs(&self) -> ListInputs<'_> {
            ListInputs {
                users: &self.users,
                entries: &self.entries,
                left: &self.left,
                watch: &self.watch,
                in_library: &self.in_library,
            }
        }
    }

    fn title(status: Option<ShowStatus>, episode_count: Option<u32>) -> TitleRecord {
        TitleRecord {
            title: "t".into(),
            year: None,
            status,
            overview: String::new(),
            poster_path: None,
            imdb_id: None,
            episode_count,
            fetched_at: 0,
        }
    }

    #[test]
    fn new_activity_on_a_library_title_adds_it_to_the_watchers_list() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1399);
        f.watch(
            "u1",
            MediaType::Show,
            1399,
            item(1, 1, false, 600, Some(150)),
        );
        let changes = plan_list_changes(&f.inputs(), 200);
        assert_eq!(
            changes,
            vec![ListChange::Add(ListEntry {
                user_id: "u1".into(),
                media_type: MediaType::Show,
                tmdb_id: 1399,
                added_at: 200,
                origin: EntryOrigin::StartedWatching,
                keep_forever: false,
                counts_from: None
            })]
        );
    }

    #[test]
    fn nothing_is_added_for_old_progress_a_title_outside_the_library_or_an_untracked_user() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch("u1", MediaType::Show, 1, item(1, 1, false, 600, Some(90)));
        f.watch("u1", MediaType::Show, 2, item(1, 1, false, 600, Some(150)));
        f.user("u2", None);
        f.watch("u2", MediaType::Show, 1, item(1, 1, false, 600, Some(150)));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn removing_a_title_by_hand_holds_until_the_user_watches_more() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1399);
        f.watch(
            "u1",
            MediaType::Show,
            1399,
            item(1, 1, false, 600, Some(150)),
        );
        f.left("u1", MediaType::Show, 1399, 160, LeftReason::Removed);
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
        f.watch(
            "u1",
            MediaType::Show,
            1399,
            item(1, 2, false, 300, Some(170)),
        );
        assert_eq!(plan_list_changes(&f.inputs(), 200).len(), 1);
    }

    #[test]
    fn a_finished_movie_leaves_the_list_unless_it_is_kept_forever() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Movie, 1);
        f.in_library(MediaType::Movie, 2);
        f.in_library(MediaType::Movie, 3);
        f.entry("u1", MediaType::Movie, 1, false, None);
        f.entry("u1", MediaType::Movie, 2, true, None);
        f.entry("u1", MediaType::Movie, 3, false, Some(130));
        f.watch("u1", MediaType::Movie, 1, item(0, 0, true, 0, Some(150)));
        f.watch("u1", MediaType::Movie, 2, item(0, 0, true, 0, Some(150)));
        f.watch("u1", MediaType::Movie, 3, item(0, 0, true, 0, Some(150)));
        // Each removal names the entry it was decided on, so the store applies it only while that
        // entry is unchanged.
        let finished = |tmdb_id, counts_from| ListChange::RemoveFinished {
            user_id: "u1".into(),
            media_type: MediaType::Movie,
            tmdb_id,
            added_at: 120,
            counts_from,
        };
        assert_eq!(
            plan_list_changes(&f.inputs(), 200),
            vec![finished(1, None), finished(3, Some(130))]
        );
    }

    #[test]
    fn a_rewatch_entry_ignores_the_old_watch_and_a_movie_finished_unlisted_gets_no_entry() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Movie, 1);
        f.entry("u1", MediaType::Movie, 1, false, Some(180));
        f.watch("u1", MediaType::Movie, 1, item(0, 0, true, 0, Some(150)));
        f.in_library(MediaType::Movie, 2);
        f.watch("u1", MediaType::Movie, 2, item(0, 0, true, 0, Some(190)));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn a_show_is_finished_only_when_ended_complete_and_every_regular_episode_is_watched() {
        let w = watch_of(&[(0, 1), (1, 1), (1, 2)]);
        let aired = [(0, 1), (1, 1), (1, 2)];
        assert!(show_finished(
            Some(&w),
            None,
            Some(ShowStatus::Ended),
            &aired,
            true
        ));
        assert!(!show_finished(
            Some(&w),
            None,
            Some(ShowStatus::Returning),
            &aired,
            true
        ));
        assert!(!show_finished(
            Some(&w),
            None,
            Some(ShowStatus::Ended),
            &aired,
            false
        ));
        assert!(!show_finished(
            Some(&w),
            None,
            Some(ShowStatus::Ended),
            &[(1, 1), (1, 2), (1, 3)],
            true
        ));
        assert!(
            !show_finished(Some(&w), None, Some(ShowStatus::Ended), &[(0, 1)], true),
            "no regular episode aired"
        );
    }

    #[test]
    fn new_entry_sets_counts_from_only_for_a_title_already_finished() {
        assert_eq!(
            new_entry("u1", MediaType::Movie, 1, EntryOrigin::Ui, 500, true).counts_from,
            Some(500)
        );
        assert_eq!(
            new_entry("u1", MediaType::Movie, 1, EntryOrigin::Ui, 500, false).counts_from,
            None
        );
    }

    #[test]
    fn a_watch_time_equal_to_tracking_since_adds_nothing() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch("u1", MediaType::Show, 1, item(1, 1, false, 600, Some(100)));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn a_watch_time_equal_to_left_at_adds_nothing() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch("u1", MediaType::Show, 1, item(1, 1, false, 600, Some(150)));
        f.left("u1", MediaType::Show, 1, 150, LeftReason::Finished);
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn a_started_show_is_added_even_when_every_stored_episode_is_watched() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch("u1", MediaType::Show, 1, item(1, 1, true, 0, Some(150)));
        f.watch("u1", MediaType::Show, 1, item(1, 2, true, 0, Some(160)));
        assert_eq!(plan_list_changes(&f.inputs(), 200).len(), 1);
    }

    #[test]
    fn a_listed_show_is_never_removed_by_the_plan() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.entry("u1", MediaType::Show, 1, false, None);
        f.watch("u1", MediaType::Show, 1, item(1, 1, true, 0, Some(150)));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn a_title_already_on_the_list_is_not_added_again() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.entry("u1", MediaType::Show, 1, false, None);
        f.watch("u1", MediaType::Show, 1, item(1, 1, false, 600, Some(150)));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn a_watch_row_for_an_unknown_user_is_ignored() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch(
            "ghost",
            MediaType::Show,
            1,
            item(1, 1, false, 600, Some(150)),
        );
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    #[test]
    fn changes_come_back_sorted_by_user_type_and_id() {
        let mut f = Fixture::with_user("u2", Some(100));
        f.user("u1", Some(100));
        for (u, mt, id) in [
            ("u2", MediaType::Show, 5),
            ("u1", MediaType::Show, 9),
            ("u1", MediaType::Movie, 9),
            ("u1", MediaType::Show, 3),
        ] {
            f.in_library(mt.clone(), id);
            f.watch(u, mt, id, item(1, 1, false, 600, Some(150)));
        }
        let keys: Vec<_> = plan_list_changes(&f.inputs(), 200)
            .into_iter()
            .map(|c| match c {
                ListChange::Add(e) => (e.user_id, e.media_type, e.tmdb_id),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                ("u1".to_string(), MediaType::Movie, 9),
                ("u1".to_string(), MediaType::Show, 3),
                ("u1".to_string(), MediaType::Show, 9),
                ("u2".to_string(), MediaType::Show, 5),
            ]
        );
    }

    #[test]
    fn a_movie_is_finished_only_when_played_and_counted() {
        let mut w = TitleWatch::default();
        w.apply(item(0, 0, true, 0, Some(150)));
        assert!(movie_finished(Some(&w), None));
        assert!(movie_finished(Some(&w), Some(150)));
        assert!(!movie_finished(Some(&w), Some(151)));
        assert!(!movie_finished(None, None));
    }

    #[test]
    fn a_show_is_probably_finished_only_when_ended_and_the_episode_count_is_watched() {
        let all = watch_of(&[(0, 1), (1, 1), (1, 2)]);
        let ended = title(Some(ShowStatus::Ended), Some(2));
        assert!(show_probably_finished(Some(&all), Some(&ended)));
        assert!(!show_probably_finished(
            Some(&all),
            Some(&title(Some(ShowStatus::Returning), Some(2)))
        ));
        assert!(!show_probably_finished(
            Some(&all),
            Some(&title(None, Some(2)))
        ));
        assert!(!show_probably_finished(
            Some(&all),
            Some(&title(Some(ShowStatus::Ended), None))
        ));
        assert!(!show_probably_finished(
            Some(&all),
            Some(&title(Some(ShowStatus::Ended), Some(0)))
        ));
        assert!(!show_probably_finished(Some(&all), None));
        assert!(!show_probably_finished(None, Some(&ended)));
        let special_only = watch_of(&[(0, 1), (0, 2)]);
        assert!(
            !show_probably_finished(Some(&special_only), Some(&ended)),
            "specials do not count"
        );
        let one = watch_of(&[(1, 1)]);
        assert!(!show_probably_finished(Some(&one), Some(&ended)));
    }

    #[test]
    fn show_finished_honours_counts_from() {
        let w = watch_of(&[(1, 1), (1, 2)]);
        let aired = [(1, 1), (1, 2)];
        let ended = Some(ShowStatus::Ended);
        assert!(!show_finished(Some(&w), Some(11), ended, &aired, true));
        assert!(show_finished(Some(&w), Some(10), ended, &aired, true));
    }

    #[test]
    fn an_unwatched_special_does_not_stop_a_show_finishing() {
        let w = watch_of(&[(1, 1), (1, 2)]);
        let aired = [(0, 1), (1, 1), (1, 2)];
        assert!(show_finished(
            Some(&w),
            None,
            Some(ShowStatus::Ended),
            &aired,
            true
        ));
    }

    #[test]
    fn a_movie_and_a_show_sharing_an_id_do_not_affect_each_other() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Movie, 9);
        f.in_library(MediaType::Show, 9);
        f.entry("u1", MediaType::Movie, 9, false, None);
        f.left("u1", MediaType::Movie, 9, 400, LeftReason::Removed);
        f.watch("u1", MediaType::Show, 9, item(1, 1, false, 600, Some(300)));
        let changes = plan_list_changes(&f.inputs(), 500);
        assert_eq!(
            changes,
            vec![ListChange::Add(new_entry(
                "u1",
                MediaType::Show,
                9,
                EntryOrigin::StartedWatching,
                500,
                false
            ))]
        );
    }

    #[test]
    fn an_item_with_no_time_never_counts_as_started() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch("u1", MediaType::Show, 1, item(1, 1, true, 0, None));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }
}
