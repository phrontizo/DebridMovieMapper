//! Record types for per-user watchlist entries, the record of entries that left, and the changes
//! the store applies to them.

use crate::error::AppError;
use crate::store::Store;
use crate::titles::TitleRecord;
use crate::tmdb_client::ShowStatus;
use crate::users::UserRecord;
use crate::vfs::MediaType;
use crate::wanted::is_regular_episode;
use crate::watch_state::{TitleWatch, MOVIE_ITEM};
use std::collections::{BTreeMap, BTreeSet};
use tracing::{info, warn};

// `EntryOrigin`, `ListEntry`, `LeftReason` and `LeftRecord` are stored as JSON rows (the
// `watchlist` and `list_left` tables). A new enum variant, or a new field without
// `#[serde(default)]`, needs a schema version step (`store::SCHEMA_VERSION`): an earlier build
// cannot read a row holding a variant it does not know, and the build that adds a required field
// cannot read the rows written before it.

/// How an entry got onto a user's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryOrigin {
    Ui,
    StartedWatching,
    /// Made at setup. An entry a Trakt setup carried over was stored as `Trakt` before schema 10,
    /// whose step rewrote it as this.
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
    /// The entry as it was when it left, so that it can be put back as it was. A row written by
    /// an earlier build holds none.
    #[serde(default)]
    pub entry: Option<ListEntry>,
}

/// One change to the lists, applied with `Store::apply_list_changes`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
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
    /// Take an entry off with no record of its leaving: it writes no `list_left` row and keeps
    /// any the user already has for the title. Applied only while the stored entry is the one the
    /// decision was made on, as for `RemoveFinished`: the same `added_at` and `counts_from`, and
    /// not kept forever. Otherwise it changes nothing.
    Drop {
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

/// Whether a movie entry is finished by `watch`, its user's watch state of the title. An entry
/// made because the user started the film counts every play from its `counts_from` on, so a film
/// they go on to finish comes off. Any other entry counts only the plays at or after both its
/// `added_at` and its `counts_from`: a play older than the entry happened before the user put the
/// film on their list, even when no reading had stored it yet when the entry was made.
pub(crate) fn movie_entry_finished(entry: &ListEntry, watch: Option<&TitleWatch>) -> bool {
    let counts_from = match entry.origin {
        EntryOrigin::StartedWatching => entry.counts_from,
        _ => Some(entry.added_at.max(entry.counts_from.unwrap_or(0))),
    };
    movie_finished(watch, counts_from)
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
    show_probably_finished_from(watch, None, title)
}

/// [`show_probably_finished`] over the plays an entry counts: the regular episodes watched at or
/// after `counts_from` when it is set. [`show_probably_finished`] is it with none.
pub fn show_probably_finished_from(
    watch: Option<&TitleWatch>,
    counts_from: Option<u64>,
    title: Option<&TitleRecord>,
) -> bool {
    let Some(title) = title else { return false };
    let Some(count) = title.episode_count.filter(|c| *c > 0) else {
        return false;
    };
    if title.status != Some(ShowStatus::Ended) {
        return false;
    }
    let watched = watch
        .map(|w| {
            w.watched(counts_from)
                .iter()
                .filter(|e| is_regular_episode(e))
                .count()
        })
        .unwrap_or(0);
    watched >= count as usize
}

/// Whether `watch` says its user has finished the title: a played movie, or a show
/// [`show_probably_finished`] judges done from its title record. First-start setup's labels and its
/// suggestions use this estimate, and so do a Jellyfin link and the "Finished titles" screen,
/// through `users::finished_by_history`.
pub(crate) fn probably_finished(
    watch: Option<&TitleWatch>,
    media_type: &MediaType,
    title: Option<&TitleRecord>,
) -> bool {
    match media_type {
        MediaType::Movie => movie_finished(watch, None),
        MediaType::Show => show_probably_finished(watch, title),
    }
}

/// Whether an entry made or kept against `watch` counts watching from now: the title is
/// [`probably_finished`], or it is a show whose record cannot tell (missing, or with no status or
/// no episode count) and the user has watched one of its regular episodes. The episode monitor
/// judges such a show from fresh data, and without `counts_from` it would take the entry off at
/// once for plays made before the entry counted them. First-start setup, a UI add and a direct add
/// share this rule. A Jellyfin link does not: it takes a finished title off instead
/// (`users::link_jellyfin_with_reading`).
pub(crate) fn counts_as_finished(
    watch: Option<&TitleWatch>,
    media_type: &MediaType,
    title: Option<&TitleRecord>,
) -> bool {
    if probably_finished(watch, media_type, title) {
        return true;
    }
    let unjudged = title.is_none_or(|t| t.status.is_none() || t.episode_count.unwrap_or(0) == 0);
    *media_type == MediaType::Show
        && unjudged
        && watch.is_some_and(|w| w.watched(None).iter().any(is_regular_episode))
}

/// Whether a user has started a title: their watch state of it holds any item, played or with a
/// resume position. First-start setup sorts its users into started, partway and finished by it, and
/// [`offered_as_finished`] uses the same notion.
pub(crate) fn has_started(watch: Option<&TitleWatch>) -> bool {
    watch.is_some_and(|w| !w.items.is_empty())
}

/// Whether the "Finished titles" screen offers `title` to take off the lists. It does when all of
/// these hold:
///
/// 1. At least one of `entries` is for the title; entries for other titles are ignored.
/// 2. None of the title's entries is kept forever.
/// 3. Every one of them was made at setup (`Setup`), and its user has finished the title
///    by their whole watch history ([`crate::users::finished_by_history`], the judgement a Jellyfin
///    link makes), whatever the entry's `added_at` and `counts_from`.
/// 4. No user in `users` who does not list it is partway through it: [`has_started`] it and not
///    finished it by the same judgement.
///
/// `watch` gives a user's watch state of the title, and `record` is the title's record, which judges
/// a show. The list rules take an entry off when its user finishes the title, so an entry of any
/// other origin that is still on a list is unfinished or a deliberate re-add of a finished title,
/// and a title with one is never offered.
pub(crate) fn offered_as_finished<'w>(
    title: &(MediaType, u64),
    entries: &[&ListEntry],
    watch: impl Fn(&str) -> Option<&'w TitleWatch>,
    record: Option<&TitleRecord>,
    users: &[&str],
) -> bool {
    let (media_type, id) = title;
    let finished = |user: &str| crate::users::finished_by_history(watch(user), media_type, record);
    let listed: Vec<&ListEntry> = entries
        .iter()
        .copied()
        .filter(|e| &e.media_type == media_type && e.tmdb_id == *id)
        .collect();
    let listers_finished = !listed.is_empty()
        && listed
            .iter()
            .all(|e| !e.keep_forever && e.origin == EntryOrigin::Setup && finished(&e.user_id));
    listers_finished
        && users
            .iter()
            .filter(|u| !listed.iter().any(|e| e.user_id == **u))
            .all(|u| !has_started(watch(u)) || finished(u))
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
/// entry. A movie entry is removed when it is finished ([`movie_entry_finished`]: for an entry the
/// user did not make by starting the film, only a play at or after the entry and its `counts_from`
/// counts) and not kept forever, with a `RemoveFinished` naming the entry's `added_at` and `counts_from`, so the store leaves an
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
            && movie_entry_finished(e, find_watch(&e.user_id, &e.media_type, e.tmdb_id))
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

/// The `ui_settings` key whose value is the id of the user who gets titles added to the library
/// directly.
pub const DIRECT_ADD_USER: &str = "direct_add_user";

/// Applies the list rules at `now`: the changes [`plan_list_changes`] makes from the stored users,
/// entries, left records and watch state over the titles in the library, then the safety net,
/// which gives the designated user exactly the titles
/// [`crate::keeping::waiting_for_the_designated_user`] names: those on no list and with no leaving
/// time that a torrent added directly holds, or that a torrent DMM fetched was fetched for (rule 26
/// of the torrent-holds-files design, and ruling 21 of its plan). A title that is in the library
/// only through torrents DMM fetched for other titles goes on nobody's list (rule 27), though a
/// user who starts watching it gets it on their list by the list rules.
/// The safety net reads the lists again after the planned changes, so a title whose last entry
/// those changes took is leaving and stays off.
///
/// The torrent records are read through [`Store::try_all_torrents`], and both reads of the lists
/// through [`Store::list_snapshot`]. When the records' read or the first list read fails it returns
/// the error and writes nothing; when the second fails it returns the error after the planned
/// changes, and the safety net writes nothing.
///
/// Returns how many changes it passed to the store. The store skips one that no longer matches
/// (an `Add` for an entry that exists, a `RemoveFinished` for an entry changed since the read).
/// Does nothing and returns 0 until first-start setup is finished.
pub async fn maintain_lists(store: &Store, now: u64) -> Result<usize, AppError> {
    if store.setup_finished_at().await.is_none() {
        return Ok(0);
    }
    // An unread library taken for an empty one would change the lists against nothing owned, so
    // the error goes back to the caller, which logs it and ends its run.
    let records = store.try_all_torrents().await?;
    let in_library: BTreeSet<(MediaType, u64)> = records
        .iter()
        .filter(|(_, rec)| rec.counts())
        .flat_map(|(_, rec)| rec.title_keys())
        .collect();
    // A title missing from a partial read of the lists would look unlisted, so the lists are read
    // whole or not at all.
    let lists = store.list_snapshot().await?;
    let users = store.all_users().await;
    let watch = store.all_watch().await;
    let changes = plan_list_changes(
        &ListInputs {
            users: &users,
            entries: &lists.entries,
            left: &lists.left,
            watch: &watch,
            in_library: &in_library,
        },
        now,
    );
    let planned = changes.len();
    if planned > 0 {
        store.apply_list_changes(changes, now).await?;
    }
    let given = give_to_designated_user(store, now, |listed, leaving| {
        crate::keeping::waiting_for_the_designated_user(&records, listed, leaving)
    })
    .await?;
    Ok(planned + given)
}

/// Adds each of `titles`, the titles new to the library that the torrents the account mirror
/// recorded as added directly hold (every title of each, rule 26 of the design
/// `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`), to the designated user's
/// list with origin [`EntryOrigin::DirectAdd`], unless the title is already on
/// any user's list or has a leaving time. A title with a leaving time is one nobody lists, on its
/// way out. A completed removal clears the leaving time in the same reconcile run, so a copy the
/// user adds back after it does go on the list. It reads the lists through
/// [`Store::list_snapshot`], and when that fails it returns the error and writes nothing.
///
/// The designated user is the user [`DIRECT_ADD_USER`] names, else the admin created first. With
/// neither, nothing is added and one warning is logged. An entry for a title the user has already
/// finished (by their stored watch state) counts watching from `now` ([`new_entry`]). Returns how
/// many entries it passed to the store. Does nothing and returns 0 until first-start setup is
/// finished.
pub async fn assign_direct_adds(
    store: &Store,
    titles: &[(MediaType, u64)],
    now: u64,
) -> Result<usize, AppError> {
    if store.setup_finished_at().await.is_none() || titles.is_empty() {
        return Ok(0);
    }
    give_to_designated_user(store, now, |listed, leaving| {
        titles
            .iter()
            .filter(|t| !listed.contains(*t) && !leaving.contains_key(*t))
            .cloned()
            .collect()
    })
    .await
}

/// The designated user among `users`, given the stored [`DIRECT_ADD_USER`] value: the user it names
/// while that user is among them, else the admin with the earliest `created_at` (the lower id on a
/// tie). `None` when there is no admin.
pub(crate) fn designated_among<'a>(
    users: &'a [UserRecord],
    setting: Option<&str>,
) -> Option<&'a UserRecord> {
    if let Some(named) = setting.and_then(|id| users.iter().find(|u| u.id == id)) {
        return Some(named);
    }
    users
        .iter()
        .filter(|u| u.role == crate::users::Role::Admin)
        .min_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)))
}

/// The designated user's id, by [`designated_among`] over the stored users.
async fn designated_user(store: &Store) -> Option<String> {
    let users = store.all_users().await;
    let setting = store.ui_setting(DIRECT_ADD_USER).await;
    designated_among(&users, setting.as_deref()).map(|u| u.id.clone())
}

/// Whether an entry for `user_id` made now counts watching from now, by their stored watch state
/// and, for a show, its title record: [`counts_as_finished`], as setup and a UI add judge it (a
/// link sets no `counts_from`; it judges by `users::finished_by_history`). A show
/// whose record is missing or cannot tell counts as finished once one of its regular episodes is
/// watched. With no watch state it is not finished. Fails when the watch state cannot be read
/// ([`Store::try_get_watch`]), since an unread state taken for none would make a finished title
/// look unwatched.
async fn already_finished(
    store: &Store,
    user_id: &str,
    media_type: &MediaType,
    id: u64,
) -> Result<bool, AppError> {
    let watch = store
        .try_get_watch(user_id.to_string(), media_type.clone(), id)
        .await?;
    let title = match media_type {
        MediaType::Movie => None,
        MediaType::Show => store.get_title(MediaType::Show, id).await,
    };
    Ok(counts_as_finished(
        watch.as_ref(),
        media_type,
        title.as_ref(),
    ))
}

/// The body of [`assign_direct_adds`] and of the safety net of [`maintain_lists`]: an entry on the
/// designated user's list for each title `waiting` picks, given the titles on a list and the
/// leaving times as the lists read now.
async fn give_to_designated_user(
    store: &Store,
    now: u64,
    waiting: impl FnOnce(
        &std::collections::HashSet<crate::keeping::TitleKey>,
        &std::collections::HashMap<crate::keeping::TitleKey, u64>,
    ) -> BTreeSet<crate::keeping::TitleKey>,
) -> Result<usize, AppError> {
    let (listed, leaving) = crate::keeping::listed_and_leaving(&store.list_snapshot().await?);
    let unlisted = waiting(&listed, &leaving);
    if unlisted.is_empty() {
        return Ok(0);
    }
    let Some(user_id) = designated_user(store).await else {
        warn!(
            "watchlist: {} title(s) in the library are on no list, and there is no admin to give them to",
            unlisted.len()
        );
        return Ok(0);
    };
    let mut changes = Vec::with_capacity(unlisted.len());
    for (media_type, id) in &unlisted {
        // A title whose watch state cannot be read waits: the safety net of a later list
        // maintenance gives it to the user once the state reads again.
        let finished = match already_finished(store, &user_id, media_type, *id).await {
            Ok(finished) => finished,
            Err(e) => {
                warn!(
                    "watchlist: {media_type:?} {id} is on no list, and {user_id}'s watch state of it could not be read ({e}); not putting it on their list this time"
                );
                continue;
            }
        };
        changes.push(ListChange::Add(new_entry(
            &user_id,
            media_type.clone(),
            *id,
            EntryOrigin::DirectAdd,
            now,
            finished,
        )));
    }
    let given = changes.len();
    if given == 0 {
        return Ok(0);
    }
    store.apply_list_changes(changes, now).await?;
    info!("watchlist: put {given} title(s) that were on no list on {user_id}'s list");
    Ok(given)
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
            credentials_version: 0,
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
                entry: None,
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
            ..Default::default()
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

    // Task 19, fix round 1, finding 1
    #[test]
    fn the_shows_estimate_from_a_time_counts_only_the_plays_since_then() {
        // Every item played at 10.
        let all = watch_of(&[(0, 1), (1, 1), (1, 2)]);
        let ended = title(Some(ShowStatus::Ended), Some(2));
        assert!(show_probably_finished_from(
            Some(&all),
            Some(10),
            Some(&ended)
        ));
        assert!(!show_probably_finished_from(
            Some(&all),
            Some(11),
            Some(&ended)
        ));
        // With no time it is the estimate itself.
        for (watch, record) in [
            (Some(&all), Some(&ended)),
            (Some(&all), None),
            (None, Some(&ended)),
        ] {
            assert_eq!(
                show_probably_finished_from(watch, None, record),
                show_probably_finished(watch, record)
            );
        }
        // The same tests of the record as the estimate.
        let returning = title(Some(ShowStatus::Returning), Some(2));
        assert!(!show_probably_finished_from(
            Some(&all),
            Some(10),
            Some(&returning)
        ));
        let no_count = title(Some(ShowStatus::Ended), None);
        assert!(!show_probably_finished_from(
            Some(&all),
            Some(10),
            Some(&no_count)
        ));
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

    // ── the "Finished titles" screen ─────────────────────────────────────

    /// An entry for `user`, made with `origin` at 500, counting from then.
    fn entry_made(user: &str, mt: MediaType, id: u64, origin: EntryOrigin) -> ListEntry {
        ListEntry {
            user_id: user.into(),
            media_type: mt,
            tmdb_id: id,
            added_at: 500,
            origin,
            keep_forever: false,
            counts_from: Some(500),
        }
    }

    /// A film played to the end at 150.
    fn played_film() -> TitleWatch {
        let mut w = TitleWatch::default();
        w.apply(item(0, 0, true, 0, Some(150)));
        w
    }

    /// [`offered_as_finished`] for movie 1 with `entries`, each user's watch of it from `watch`, and
    /// the users `users`.
    fn film_offered(entries: &[ListEntry], watch: &[(&str, TitleWatch)], users: &[&str]) -> bool {
        let entries: Vec<&ListEntry> = entries.iter().collect();
        let of = |user: &str| watch.iter().find(|(u, _)| *u == user).map(|(_, w)| w);
        offered_as_finished(&(MediaType::Movie, 1), &entries, of, None, users)
    }

    #[test]
    fn a_title_on_no_list_is_not_offered() {
        assert!(!film_offered(&[], &[("u1", played_film())], &["u1"]));
        // An entry for another title does not list this one.
        let other = entry_made("u1", MediaType::Show, 1, EntryOrigin::Setup);
        assert!(!film_offered(
            std::slice::from_ref(&other),
            &[("u1", played_film())],
            &["u1"]
        ));
        // Listed, the same title with the same history is offered.
        let listed = entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup);
        assert!(film_offered(
            &[other, listed],
            &[("u1", played_film())],
            &["u1"]
        ));
    }

    #[test]
    fn a_title_one_lister_keeps_forever_is_not_offered_whatever_the_history() {
        let mut kept = entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup);
        kept.keep_forever = true;
        let finished = entry_made("u2", MediaType::Movie, 1, EntryOrigin::Setup);
        let watch = [("u1", played_film()), ("u2", played_film())];
        assert!(!film_offered(&[kept.clone()], &watch, &["u1", "u2"]));
        assert!(!film_offered(
            &[kept.clone(), finished.clone()],
            &watch,
            &["u1", "u2"]
        ));
        // Without the mark, the same entries are offered.
        kept.keep_forever = false;
        assert!(film_offered(&[kept.clone()], &watch, &["u1", "u2"]));
        assert!(film_offered(&[kept, finished], &watch, &["u1", "u2"]));
    }

    #[test]
    fn a_title_is_offered_when_its_one_lister_made_at_setup_played_the_film_before_the_entry() {
        // Played at 150, entry made at 500 and counting from then: the list rules count no play.
        let e = entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup);
        assert!(!movie_entry_finished(&e, Some(&played_film())));
        assert!(film_offered(&[e], &[("u1", played_film())], &["u1"]));
        // Not played at all, it is not offered.
        let e = entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup);
        assert!(!film_offered(&[e], &[], &["u1"]));
    }

    #[test]
    fn a_title_is_not_offered_when_one_of_two_listers_has_not_finished_it() {
        let entries = [
            entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup),
            entry_made("u2", MediaType::Movie, 1, EntryOrigin::Setup),
        ];
        let mut partway = TitleWatch::default();
        partway.apply(item(0, 0, false, 600, Some(150)));
        let users = ["u1", "u2"];
        assert!(!film_offered(&entries, &[("u1", played_film())], &users));
        assert!(!film_offered(
            &entries,
            &[("u1", played_film()), ("u2", partway)],
            &users
        ));
        assert!(film_offered(
            &entries,
            &[("u1", played_film()), ("u2", played_film())],
            &users
        ));
    }

    #[test]
    fn a_title_with_an_entry_added_in_the_ui_is_not_offered_though_its_user_finished_it() {
        for origin in [
            EntryOrigin::Ui,
            EntryOrigin::StartedWatching,
            EntryOrigin::DirectAdd,
        ] {
            let e = entry_made("u1", MediaType::Movie, 1, origin);
            assert!(
                !film_offered(&[e], &[("u1", played_film())], &["u1"]),
                "{origin:?}"
            );
        }
        // One such entry beside one made at setup is enough to keep the title off the screen.
        let mut entries = [
            entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup),
            entry_made("u2", MediaType::Movie, 1, EntryOrigin::Ui),
        ];
        let watch = [("u1", played_film()), ("u2", played_film())];
        assert!(!film_offered(&entries, &watch, &["u1", "u2"]));
        // Made at setup, the same entry with the same history is offered.
        entries[1].origin = EntryOrigin::Setup;
        assert!(film_offered(&entries, &watch, &["u1", "u2"]));
        assert!(film_offered(&entries[1..], &watch, &["u2"]));
    }

    #[test]
    fn a_title_someone_who_does_not_list_it_is_partway_through_is_not_offered_until_they_finish() {
        let entries = [entry_made("u1", MediaType::Movie, 1, EntryOrigin::Setup)];
        let mut partway = TitleWatch::default();
        partway.apply(item(0, 0, false, 600, Some(150)));
        let users = ["u1", "u2"];
        assert!(!film_offered(
            &entries,
            &[("u1", played_film()), ("u2", partway)],
            &users
        ));
        assert!(film_offered(
            &entries,
            &[("u1", played_film()), ("u2", played_film())],
            &users
        ));
        // A user who has not started it does not count, and nor does one who is no user.
        assert!(film_offered(&entries, &[("u1", played_film())], &users));
        let mut gone = TitleWatch::default();
        gone.apply(item(0, 0, false, 600, Some(150)));
        assert!(film_offered(
            &entries,
            &[("u1", played_film()), ("ghost", gone)],
            &users
        ));
    }

    #[test]
    fn a_running_show_with_every_aired_episode_watched_is_not_offered_and_an_ended_one_is() {
        let entries = [entry_made("u1", MediaType::Show, 7, EntryOrigin::Setup)];
        let entries: Vec<&ListEntry> = entries.iter().collect();
        let all = watch_of(&[(1, 1), (1, 2)]);
        let offered = |record: &TitleRecord| {
            offered_as_finished(
                &(MediaType::Show, 7),
                &entries,
                |u| (u == "u1").then_some(&all),
                Some(record),
                &["u1"],
            )
        };
        assert!(!offered(&title(Some(ShowStatus::Returning), Some(2))));
        assert!(offered(&title(Some(ShowStatus::Ended), Some(2))));
        // An ended show with an episode left to watch is not.
        assert!(!offered(&title(Some(ShowStatus::Ended), Some(3))));
    }

    #[test]
    fn an_item_with_no_time_never_counts_as_started() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Show, 1);
        f.watch("u1", MediaType::Show, 1, item(1, 1, true, 0, None));
        assert!(plan_list_changes(&f.inputs(), 200).is_empty());
    }

    // ── maintain_lists and direct adds ───────────────────────────────────

    use crate::scraper::MediaKind;
    use crate::store::{AcquireRequest, OwnedStatus};
    use crate::tasks::test_support::finish_setup;
    use crate::torrents::{Origin, TitleCopy};
    use crate::vfs::MediaMetadata;
    use crate::watch_state::WatchUpdate;

    /// Record an account-mirror copy of the title under `hash`.
    async fn own(store: &Store, hash: &str, media_type: MediaType, tmdb_id: u64) {
        let kind = match media_type {
            MediaType::Movie => MediaKind::Movie,
            MediaType::Show => MediaKind::Series,
        };
        let request = AcquireRequest {
            imdb_id: String::new(),
            tmdb_id,
            kind,
            season: None,
            episode: None,
            original_language: None,
            spoken_languages: None,
            metadata: MediaMetadata {
                title: "t".into(),
                year: None,
                media_type,
                external_id: Some(format!("tmdb:{tmdb_id}")),
            },
        };
        let rec = TitleCopy {
            request,
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        store.put_owned(hash.into(), rec).await.unwrap();
    }

    fn admin(id: &str, created_at: u64) -> UserRecord {
        UserRecord {
            role: Role::Admin,
            created_at,
            ..user(id, Some(100))
        }
    }

    async fn record_watch(
        store: &Store,
        user: &str,
        media_type: MediaType,
        id: u64,
        it: ItemWatch,
    ) {
        let update = WatchUpdate {
            media_type,
            tmdb_id: id,
            item: it,
        };
        store.merge_watch(user.into(), vec![update]).await.unwrap();
    }

    /// Put the title on `user`'s list, added in the UI at 120.
    async fn list(store: &Store, user: &str, media_type: MediaType, id: u64) {
        let entry = new_entry(user, media_type, id, EntryOrigin::Ui, 120, false);
        store
            .apply_list_changes(vec![ListChange::Add(entry)], 120)
            .await
            .unwrap();
    }

    /// Every entry as `(user, type, id, origin)`, sorted.
    async fn entries(store: &Store) -> Vec<(String, MediaType, u64, EntryOrigin)> {
        let mut out: Vec<_> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.user_id, e.media_type, e.tmdb_id, e.origin))
            .collect();
        out.sort_by(|a, b| (&a.0, &a.1, a.2).cmp(&(&b.0, &b.1, b.2)));
        out
    }

    /// Before setup is finished neither the list rules nor a direct add write anything. Once it
    /// is, the same store gets both entries: the show its watcher started, and the unlisted movie
    /// for the designated user.
    #[tokio::test]
    async fn nothing_is_maintained_before_setup_is_finished() {
        let store = Store::in_memory();
        store.put_user(admin("admin1", 10)).await.unwrap();
        store.put_user(user("u1", Some(100))).await.unwrap();
        own(&store, "h1", MediaType::Show, 1).await;
        record_watch(
            &store,
            "u1",
            MediaType::Show,
            1,
            item(1, 1, false, 600, Some(150)),
        )
        .await;
        own(&store, "h2", MediaType::Movie, 2).await;

        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 0);
        assert_eq!(
            assign_direct_adds(&store, &[(MediaType::Movie, 2)], 500)
                .await
                .unwrap(),
            0
        );
        assert!(store.all_list_entries().await.is_empty());

        finish_setup(&store).await;
        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 2);
        assert_eq!(
            entries(&store).await,
            vec![
                ("admin1".into(), MediaType::Movie, 2, EntryOrigin::DirectAdd),
                (
                    "u1".into(),
                    MediaType::Show,
                    1,
                    EntryOrigin::StartedWatching
                ),
            ]
        );
    }

    /// The safety net gives an owned, unlisted title with no leaving time to the user the setting
    /// names (here not the admin created first). A title that is leaving keeps its leaving time.
    #[tokio::test]
    async fn an_owned_title_on_no_list_with_no_leaving_time_goes_to_the_designated_user() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin0", 1)).await.unwrap();
        store.put_user(admin("admin1", 5)).await.unwrap();
        store
            .set_ui_setting(DIRECT_ADD_USER, "admin1".into())
            .await
            .unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        own(&store, "h2", MediaType::Movie, 2).await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 2)], 100)
            .await
            .unwrap();

        maintain_lists(&store, 500).await.unwrap();

        let e = store.all_list_entries().await;
        assert_eq!(
            (e.len(), e[0].tmdb_id, e[0].origin, e[0].user_id.as_str()),
            (1, 1, EntryOrigin::DirectAdd, "admin1")
        );
        assert_eq!(store.all_leaving().await, vec![(MediaType::Movie, 2, 100)]);
    }

    /// Skyfall (37724), a set DMM fetched for Skyfall that also holds Quantum of Solace (10764).
    fn set_fetched_for_skyfall() -> crate::torrents::TorrentRecord {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let skyfall = film(37724, "Skyfall", "2012");
        fetched(
            &skyfall,
            vec![skyfall.clone(), film(10764, "Quantum of Solace", "2008")],
            vec![
                film_file("Skyfall.mkv", 8_000_000_000, 37724),
                film_file("Quantum.mkv", 7_000_000_000, 10764),
            ],
        )
    }

    /// Rule 27: a film that is in the library only inside a set DMM fetched for another film goes
    /// on nobody's list, and gets no leaving time.
    #[tokio::test]
    async fn a_title_that_only_came_along_goes_on_no_list_and_gets_no_leaving_time() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        store
            .put_torrent("set".into(), set_fetched_for_skyfall())
            .await
            .unwrap();
        list(&store, "admin1", MediaType::Movie, 37724).await;

        maintain_lists(&store, 500).await.unwrap();

        assert_eq!(
            entries(&store).await,
            vec![("admin1".into(), MediaType::Movie, 37724, EntryOrigin::Ui)]
        );
        assert!(store.all_leaving().await.is_empty());
    }

    /// Ruling 21: a film DMM fetched that is on no list and has no leaving time goes to the
    /// designated user, while a film that came along in the same set goes on nobody's list.
    #[tokio::test]
    async fn a_title_dmm_fetched_for_itself_that_is_on_no_list_waits_for_the_designated_user() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        store
            .put_torrent("set".into(), set_fetched_for_skyfall())
            .await
            .unwrap();

        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 1);

        assert_eq!(
            entries(&store).await,
            vec![(
                "admin1".into(),
                MediaType::Movie,
                37724,
                EntryOrigin::DirectAdd
            )]
        );
        assert!(store.all_leaving().await.is_empty());
    }

    /// Rule 26: a set added at the debrid service directly puts every title it holds on the
    /// designated user's list.
    #[tokio::test]
    async fn every_title_of_a_hand_added_set_goes_to_the_designated_user() {
        use crate::torrents::fixtures::{added_directly, episode_file, film, film_file, show};
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        let set = added_directly(
            vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
                show(1396, "Breaking Bad", "2008"),
            ],
            vec![
                film_file("Skyfall.mkv", 8_000_000_000, 37724),
                film_file("Quantum.mkv", 7_000_000_000, 10764),
                episode_file("BB/S01E01.mkv", 2_000_000_000, 1396, &[(1, 1)]),
            ],
        );
        store.put_torrent("set".into(), set).await.unwrap();

        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 3);

        assert_eq!(
            entries(&store).await,
            vec![
                (
                    "admin1".into(),
                    MediaType::Movie,
                    10764,
                    EntryOrigin::DirectAdd
                ),
                (
                    "admin1".into(),
                    MediaType::Movie,
                    37724,
                    EntryOrigin::DirectAdd
                ),
                (
                    "admin1".into(),
                    MediaType::Show,
                    1396,
                    EntryOrigin::DirectAdd
                ),
            ]
        );
    }

    /// Rule 27: a film that only came along is still in the library, so a user who starts
    /// watching it gets it on their list by the existing rule.
    #[tokio::test]
    async fn starting_to_watch_a_title_that_came_along_puts_it_on_that_users_list() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        store.put_user(user("u1", Some(100))).await.unwrap();
        store
            .put_torrent("set".into(), set_fetched_for_skyfall())
            .await
            .unwrap();
        list(&store, "admin1", MediaType::Movie, 37724).await;
        record_watch(
            &store,
            "u1",
            MediaType::Movie,
            10764,
            item(0, 0, false, 600, Some(150)),
        )
        .await;

        maintain_lists(&store, 500).await.unwrap();

        assert_eq!(
            entries(&store).await,
            vec![
                ("admin1".into(), MediaType::Movie, 37724, EntryOrigin::Ui),
                (
                    "u1".into(),
                    MediaType::Movie,
                    10764,
                    EntryOrigin::StartedWatching
                ),
            ]
        );
        assert!(store.all_leaving().await.is_empty());
    }

    /// A direct add of a title another user lists changes no list. A title nobody lists does go on
    /// the designated user's list.
    #[tokio::test]
    async fn a_direct_add_of_a_title_someone_lists_changes_no_list() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        store.put_user(user("u2", Some(100))).await.unwrap();
        list(&store, "u2", MediaType::Movie, 1).await;
        let before = store.all_list_entries().await;

        assert_eq!(
            assign_direct_adds(&store, &[(MediaType::Movie, 1)], 500)
                .await
                .unwrap(),
            0
        );
        assert_eq!(store.all_list_entries().await, before);

        assert_eq!(
            assign_direct_adds(&store, &[(MediaType::Movie, 3)], 500)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            entries(&store).await,
            vec![
                ("admin1".into(), MediaType::Movie, 3, EntryOrigin::DirectAdd),
                ("u2".into(), MediaType::Movie, 1, EntryOrigin::Ui),
            ]
        );
    }

    /// A title with a leaving time that the mirror reports as new (a copy recorded again from a
    /// listing fetched just before its removal) goes on no list and keeps its leaving time.
    #[tokio::test]
    async fn a_leaving_title_reported_as_new_to_the_library_gets_no_entry() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 1)], 100)
            .await
            .unwrap();

        assert_eq!(
            assign_direct_adds(&store, &[(MediaType::Movie, 1)], 500)
                .await
                .unwrap(),
            0
        );
        assert!(store.all_list_entries().await.is_empty());
        assert_eq!(store.all_leaving().await, vec![(MediaType::Movie, 1, 100)]);
    }

    /// A finished movie comes off its watcher's list. Taking its last entry starts it leaving, and
    /// the safety net that runs after does not give it to the designated user. A movie another
    /// user still lists gets no leaving time.
    #[tokio::test]
    async fn a_finished_movie_comes_off_and_starts_leaving_when_no_one_else_lists_it() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        store.put_user(user("u1", Some(100))).await.unwrap();
        store.put_user(user("u2", Some(100))).await.unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        own(&store, "h2", MediaType::Movie, 2).await;
        list(&store, "u1", MediaType::Movie, 1).await;
        list(&store, "u1", MediaType::Movie, 2).await;
        list(&store, "u2", MediaType::Movie, 2).await;
        for id in [1, 2] {
            record_watch(
                &store,
                "u1",
                MediaType::Movie,
                id,
                item(0, 0, true, 0, Some(150)),
            )
            .await;
        }

        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 2);

        assert_eq!(
            entries(&store).await,
            vec![("u2".into(), MediaType::Movie, 2, EntryOrigin::Ui)]
        );
        assert_eq!(store.all_leaving().await, vec![(MediaType::Movie, 1, 500)]);
    }

    /// With no setting, or one naming a user who is gone, the admin created first gets the title.
    /// With no admin at all, nothing is added, and one warning says so.
    #[tokio::test]
    async fn without_a_valid_designated_user_the_first_admin_gets_the_title() {
        for setting in [None, Some("gone")] {
            let store = Store::in_memory();
            finish_setup(&store).await;
            store.put_user(user("u1", Some(100))).await.unwrap();
            store.put_user(admin("late", 30)).await.unwrap();
            store.put_user(admin("early", 20)).await.unwrap();
            if let Some(id) = setting {
                store
                    .set_ui_setting(DIRECT_ADD_USER, id.into())
                    .await
                    .unwrap();
            }
            assert_eq!(
                assign_direct_adds(&store, &[(MediaType::Movie, 1)], 500)
                    .await
                    .unwrap(),
                1,
                "{setting:?}"
            );
            assert_eq!(
                entries(&store).await,
                vec![("early".into(), MediaType::Movie, 1, EntryOrigin::DirectAdd)],
                "{setting:?}"
            );
        }

        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(user("u1", Some(100))).await.unwrap();
        own(&store, "h3", MediaType::Movie, 3).await;
        let titles = [(MediaType::Movie, 1), (MediaType::Movie, 2)];
        let (added, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            assign_direct_adds(&store, &titles, 500),
        )
        .await;
        assert_eq!(added.unwrap(), 0);
        assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 0);
        assert!(store.all_list_entries().await.is_empty());
    }

    /// A direct add of a title the designated user has already finished counts watching from the
    /// moment it is added, so the old watch does not take it straight off again.
    #[tokio::test]
    async fn a_direct_add_of_a_title_the_user_has_finished_counts_from_now() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        record_watch(
            &store,
            "admin1",
            MediaType::Movie,
            1,
            item(0, 0, true, 0, Some(150)),
        )
        .await;
        for e in [1, 2] {
            record_watch(
                &store,
                "admin1",
                MediaType::Show,
                3,
                item(1, e, true, 0, Some(150)),
            )
            .await;
        }
        store
            .put_title(MediaType::Show, 3, title(Some(ShowStatus::Ended), Some(2)))
            .await
            .unwrap();
        let titles = [
            (MediaType::Movie, 1),
            (MediaType::Movie, 2),
            (MediaType::Show, 3),
        ];

        assert_eq!(assign_direct_adds(&store, &titles, 500).await.unwrap(), 3);

        let counts_from: Vec<_> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.media_type, e.tmdb_id, e.counts_from))
            .collect();
        assert_eq!(
            counts_from,
            vec![
                (MediaType::Movie, 1, Some(500)),
                (MediaType::Movie, 2, None),
                (MediaType::Show, 3, Some(500)),
            ]
        );
    }

    /// A direct add whose watch state for the designated user cannot be read skips that title with
    /// a warning, since an entry made as if it were unwatched could come off at once; the other
    /// titles are added. Once the state reads again, the list maintenance's safety net gives the
    /// skipped title to the designated user, counting from then because it is finished.
    #[tokio::test]
    async fn a_direct_add_whose_watch_state_cannot_be_read_skips_the_title_until_it_can() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        store.put_raw_watch_row("admin1", MediaType::Movie, 1, b"not a watch state");
        let titles = [(MediaType::Movie, 1), (MediaType::Movie, 2)];

        let (added, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            assign_direct_adds(&store, &titles, 500),
        )
        .await;

        assert_eq!(added.unwrap(), 1);
        assert_eq!(
            entries(&store).await,
            vec![("admin1".into(), MediaType::Movie, 2, EntryOrigin::DirectAdd)]
        );
        assert!(logs.contains("WARN"), "{logs}");
        assert!(store.all_leaving().await.is_empty());

        let mut played = TitleWatch::default();
        played.apply(item(0, 0, true, 0, Some(150)));
        store.put_raw_watch_row(
            "admin1",
            MediaType::Movie,
            1,
            &serde_json::to_vec(&played).unwrap(),
        );
        maintain_lists(&store, 600).await.unwrap();
        let movie_1: Vec<_> = store
            .all_list_entries()
            .await
            .into_iter()
            .filter(|e| e.tmdb_id == 1)
            .map(|e| (e.user_id, e.origin, e.counts_from))
            .collect();
        assert_eq!(
            movie_1,
            vec![("admin1".to_string(), EntryOrigin::DirectAdd, Some(600))]
        );
    }

    /// A film played at 300 and added in the UI at 400, before any reading stored the play, gets
    /// no `counts_from`. The reading that then stores the play does not take the entry off, since
    /// the play is older than the entry.
    #[tokio::test]
    async fn a_film_added_after_it_was_played_stays_when_the_play_is_stored_later() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(user("u1", Some(100))).await.unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        let entry = new_entry("u1", MediaType::Movie, 1, EntryOrigin::Ui, 400, false);
        store
            .apply_list_changes(vec![ListChange::Add(entry.clone())], 400)
            .await
            .unwrap();
        record_watch(
            &store,
            "u1",
            MediaType::Movie,
            1,
            item(0, 0, true, 0, Some(300)),
        )
        .await;

        maintain_lists(&store, 500).await.unwrap();

        assert_eq!(store.all_list_entries().await, vec![entry]);
        assert!(store.all_left().await.is_empty());
        assert!(store.all_leaving().await.is_empty());
    }

    /// A film added at 400 and played to the end at 450 comes off its list as finished.
    #[tokio::test]
    async fn a_film_played_after_it_was_added_comes_off() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(user("u1", Some(100))).await.unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        let entry = new_entry("u1", MediaType::Movie, 1, EntryOrigin::Ui, 400, false);
        store
            .apply_list_changes(vec![ListChange::Add(entry)], 400)
            .await
            .unwrap();
        record_watch(
            &store,
            "u1",
            MediaType::Movie,
            1,
            item(0, 0, true, 0, Some(450)),
        )
        .await;

        maintain_lists(&store, 500).await.unwrap();

        assert!(store.all_list_entries().await.is_empty());
        assert_eq!(store.all_left().await[0].reason, LeftReason::Finished);
        assert_eq!(store.all_leaving().await, vec![(MediaType::Movie, 1, 500)]);
    }

    /// An entry made because the user started a film counts every play, as before: one the user
    /// then reports finished comes off, even with the finishing play dated before the entry.
    #[test]
    fn a_started_watching_film_finished_comes_off_whatever_the_plays_date() {
        let mut f = Fixture::with_user("u1", Some(100));
        f.in_library(MediaType::Movie, 1);
        f.entries.push(ListEntry {
            user_id: "u1".into(),
            media_type: MediaType::Movie,
            tmdb_id: 1,
            added_at: 400,
            origin: EntryOrigin::StartedWatching,
            keep_forever: false,
            counts_from: None,
        });
        f.watch("u1", MediaType::Movie, 1, item(0, 0, true, 0, Some(350)));
        assert_eq!(
            plan_list_changes(&f.inputs(), 500),
            vec![ListChange::RemoveFinished {
                user_id: "u1".into(),
                media_type: MediaType::Movie,
                tmdb_id: 1,
                added_at: 400,
                counts_from: None,
            }]
        );
    }

    /// Starting to watch a title that is leaving puts it back on the watcher's list and cancels
    /// its removal: the leaving-time rule covers only titles new to the library.
    #[tokio::test]
    async fn starting_a_leaving_title_puts_it_back_on_the_list() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(user("u1", Some(100))).await.unwrap();
        own(&store, "h1", MediaType::Show, 1).await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Show, 1)], 200)
            .await
            .unwrap();
        record_watch(
            &store,
            "u1",
            MediaType::Show,
            1,
            item(1, 1, false, 600, Some(300)),
        )
        .await;

        assert_eq!(maintain_lists(&store, 500).await.unwrap(), 1);

        assert_eq!(
            entries(&store).await,
            vec![(
                "u1".into(),
                MediaType::Show,
                1,
                EntryOrigin::StartedWatching
            )]
        );
        assert!(store.all_leaving().await.is_empty());
    }

    /// When the owned records cannot be read, the list rules fail and change no list, though they
    /// would otherwise take u1's finished movie off and put the show u1 started on their list.
    #[tokio::test]
    async fn the_list_rules_fail_when_the_owned_records_cannot_be_read() {
        let store = Store::in_memory();
        finish_setup(&store).await;
        store.put_user(admin("admin1", 1)).await.unwrap();
        store.put_user(user("u1", Some(100))).await.unwrap();
        own(&store, "h1", MediaType::Movie, 1).await;
        list(&store, "u1", MediaType::Movie, 1).await;
        record_watch(
            &store,
            "u1",
            MediaType::Movie,
            1,
            item(0, 0, true, 0, Some(150)),
        )
        .await;
        own(&store, "h2", MediaType::Show, 2).await;
        record_watch(
            &store,
            "u1",
            MediaType::Show,
            2,
            item(1, 1, false, 600, Some(150)),
        )
        .await;
        store.make_setup_table_unreadable(crate::store::SetupTable::Owned);
        let before = (
            store.all_list_entries().await,
            store.all_left().await,
            store.all_leaving().await,
        );

        assert!(maintain_lists(&store, 500).await.is_err());

        let after = (
            store.all_list_entries().await,
            store.all_left().await,
            store.all_leaving().await,
        );
        assert_eq!(after, before);
    }

    /// With a row that does not decode in any one of the three list tables, both functions fail
    /// and write nothing, though each would otherwise add entries: the owned movie 1 is on no list,
    /// u1 has started show 2, and movie 3 is leaving.
    #[tokio::test]
    async fn an_unreadable_list_table_fails_the_list_rules_and_writes_nothing() {
        use crate::store::ListTable;
        for table in [ListTable::Entries, ListTable::Left, ListTable::Leaving] {
            let store = Store::in_memory();
            finish_setup(&store).await;
            store.put_user(admin("admin1", 1)).await.unwrap();
            store.put_user(user("u1", Some(100))).await.unwrap();
            own(&store, "h1", MediaType::Movie, 1).await;
            own(&store, "h2", MediaType::Show, 2).await;
            record_watch(
                &store,
                "u1",
                MediaType::Show,
                2,
                item(1, 1, false, 600, Some(150)),
            )
            .await;
            own(&store, "h3", MediaType::Movie, 3).await;
            store
                .set_leaving_if_unlisted(vec![(MediaType::Movie, 3)], 100)
                .await
                .unwrap();
            store.put_undecodable_list_row(table);
            let before = (
                store.all_list_entries().await,
                store.all_left().await,
                store.all_leaving().await,
            );

            assert!(maintain_lists(&store, 500).await.is_err(), "{table:?}");
            let titles = [(MediaType::Movie, 1), (MediaType::Movie, 3)];
            assert!(
                assign_direct_adds(&store, &titles, 500).await.is_err(),
                "{table:?}"
            );

            let after = (
                store.all_list_entries().await,
                store.all_left().await,
                store.all_leaving().await,
            );
            assert_eq!(after, before, "{table:?}");
        }
    }
}
