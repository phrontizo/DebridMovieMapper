//! What the library pages show: each title's status, the sentence that gives its reason, and the
//! cards built from the library, the lists and the users.

use crate::app_state::AppState;
use crate::error::AppError;
use crate::release::{quality_rank, QualitySummary};
use crate::store::{title_of_miss_slot, ListSnapshot, OwnedRecord, OwnedStatus};
use crate::tasks::{group_owned, multi_feature_hashes};
use crate::titles::TitleRecord;
use crate::users::UserRecord;
use crate::vfs::{tmdb_id_of, MediaType};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// What a title is doing in the library, as the pages show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CardStatus {
    Listed,
    Kept,
    Leaving { on: u64 },
    Fetching,
    NotFoundYet,
    Collection,
    Unmatched,
    NotInLibrary,
}

/// What is known about one title, enough to decide its status.
pub(crate) struct TitleFacts {
    pub listed: bool,
    pub kept: bool,
    pub in_library: bool,
    pub available: bool,
    pub leaving_since: Option<u64>,
    pub has_collection_copy: bool,
    pub missed: bool,
}

/// The status of a title, the first rule that matches: a collection copy keeps an unlisted title,
/// then a leaving time, then a title not in the library, then a listed title with no available
/// copy, then a kept or an ordinary listed title.
pub(crate) fn status_of(f: &TitleFacts, removal_delay_secs: u64) -> CardStatus {
    if !f.listed {
        if f.has_collection_copy {
            return CardStatus::Collection;
        }
        if let Some(since) = f.leaving_since {
            return CardStatus::Leaving {
                on: since.saturating_add(removal_delay_secs),
            };
        }
        if !f.in_library {
            return CardStatus::NotInLibrary;
        }
    }
    if f.listed && (!f.in_library || !f.available) {
        return if f.missed {
            CardStatus::NotFoundYet
        } else {
            CardStatus::Fetching
        };
    }
    if f.listed && f.kept {
        CardStatus::Kept
    } else {
        CardStatus::Listed
    }
}

/// "A's", "A's and B's" or "A's, B's and C's".
pub(crate) fn possessives(names: &[String]) -> String {
    let owned: Vec<String> = names.iter().map(|n| format!("{n}'s")).collect();
    match owned.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// Who lists a title, as a sentence. With `viewer_is_lister`, the first of `lister_names` is the
/// viewer and is written as "your list".
fn who_lists(lister_names: &[String], viewer_is_lister: bool) -> String {
    if viewer_is_lister {
        let others = lister_names.get(1..).unwrap_or_default();
        return match others {
            [] => "On your list".to_string(),
            [_] => format!("On your list and {}", possessives(others)),
            _ => format!("On your list, {}", possessives(others)),
        };
    }
    match lister_names {
        [] => "Being added to a list".to_string(),
        [_] => format!("On {} list", possessives(lister_names)),
        _ => format!("On {} lists", possessives(lister_names)),
    }
}

/// The sentence that says why a title is in the library. `lister_names` holds the viewer first
/// when `viewer_is_lister`, then the other users who list the title.
pub(crate) fn reason_text(
    status: &CardStatus,
    lister_names: &[String],
    viewer_is_lister: bool,
) -> String {
    match status {
        CardStatus::Listed => who_lists(lister_names, viewer_is_lister),
        CardStatus::Kept => format!(
            "{}, kept forever",
            who_lists(lister_names, viewer_is_lister)
        ),
        CardStatus::Leaving { on } => format!("Leaving on {}", short_date(*on)),
        CardStatus::Fetching => "Fetching".to_string(),
        CardStatus::NotFoundYet => "Not found yet. DMM keeps looking.".to_string(),
        CardStatus::Collection => "Collection: several films in one, so it stays".to_string(),
        CardStatus::Unmatched => "Unmatched: DMM could not identify this".to_string(),
        CardStatus::NotInLibrary => "Not in the library".to_string(),
    }
}

/// The name a page gives a title whose name is known neither from its title record nor from a
/// copy of it, where it would otherwise show TMDB's number for it. It lives with the title
/// records, so setup's tables use it without reaching into the UI.
pub(crate) use crate::titles::UNKNOWN_TITLE;

/// `unix` as "3 Dec" at `offset_secs` east of UTC.
pub(crate) fn short_date_at(unix: u64, offset_secs: i32) -> String {
    let Some(offset) = chrono::FixedOffset::east_opt(offset_secs) else {
        return String::new();
    };
    let Some(time) = i64::try_from(unix)
        .ok()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
    else {
        return String::new();
    };
    time.with_timezone(&offset).format("%-d %b").to_string()
}

/// `unix` as "3 Dec" in the server's local time.
pub(crate) fn short_date(unix: u64) -> String {
    use chrono::{Local, Offset, TimeZone};
    let offset = i64::try_from(unix)
        .ok()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map_or(0, |t| {
            Local
                .offset_from_utc_datetime(&t.naive_utc())
                .fix()
                .local_minus_utc()
        });
    short_date_at(unix, offset)
}

/// One title, or one unmatched item, as a page shows it.
#[derive(Debug, Clone)]
pub(crate) struct Card {
    /// The title's type and TMDB id; `None` for an unmatched item.
    pub title_ref: Option<(MediaType, u64)>,
    pub title: String,
    pub year: Option<String>,
    /// The poster's file name on TMDB's image host, such as `abc.jpg`.
    pub poster: Option<String>,
    pub status: CardStatus,
    /// Who lists the title: the viewer first when they do, then the others by name.
    pub lister_names: Vec<String>,
    pub reason: String,
    /// The quality of the best copy the library holds.
    pub detail: Option<String>,
    pub on_my_list: bool,
    pub kept_by_me: bool,
    /// Lines a page adds under the reason, such as the viewer's progress on their watchlist.
    pub notes: Vec<String>,
}

/// A poster file name TMDB's image host and this service's poster route both accept: letters,
/// digits, `_` and `-`, then `.jpg` or `.png`.
pub(crate) fn is_poster_file(file: &str) -> bool {
    let Some((stem, extension)) = file.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && matches!(extension, "jpg" | "png")
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The poster file name a stored TMDB poster path (such as `/abc.jpg`) names, when it is one the
/// poster route serves.
pub(crate) fn poster_file(path: Option<&str>) -> Option<String> {
    path.map(|p| p.trim_start_matches('/'))
        .filter(|p| is_poster_file(p))
        .map(str::to_string)
}

/// One title in the library or on a list.
struct TitleEntry {
    key: (MediaType, u64),
    name: String,
    year: Option<String>,
    poster: Option<String>,
    facts: TitleFacts,
    /// The ids of the users who list it.
    listers: Vec<String>,
    /// The ids of the users who keep it forever.
    keepers: Vec<String>,
    detail: Option<String>,
}

/// Every title in the library and every listed title, plus the items the library could not
/// identify, read together for one page.
pub(crate) struct Library {
    titles: Vec<TitleEntry>,
    /// Where each title is in `titles`.
    index: HashMap<(MediaType, u64), usize>,
    /// The names of the unmatched items.
    unmatched: Vec<String>,
    /// User id to name.
    names: HashMap<String, String>,
    removal_delay_secs: u64,
    /// The lists the cards were built from.
    lists: ListSnapshot,
}

/// Read the library, with the removal delay of `config`, the request's reading of the
/// configuration, behind each leaving date. Fails when the lists cannot be read, so a title is
/// never shown as on no list because of a failed read.
pub(crate) async fn load_library(
    app: &AppState,
    config: &crate::config::Config,
) -> Result<Library, AppError> {
    let store = &app.store;
    let lists = store.list_snapshot().await?;
    let owned = store.all_owned().await;
    let records: HashMap<(MediaType, u64), TitleRecord> = store
        .all_titles()
        .await
        .into_iter()
        .map(|(media_type, id, rec)| ((media_type, id), rec))
        .collect();
    // The titles a search missed: a movie's slot, or any of a show's episode slots.
    let missed_titles: HashSet<(MediaType, u64)> = store
        .all_fetch_misses()
        .await
        .keys()
        .filter_map(|slot| title_of_miss_slot(slot))
        .collect();
    let matches = store.load_all_matches().await;
    let users = store.all_users().await;

    let groups = group_owned(&owned);
    let by_hash: HashMap<String, &OwnedRecord> = owned
        .iter()
        .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec))
        .collect();
    // A copy is available when it is checked and the provider still lists it.
    let present: HashSet<String> = matches
        .values()
        .map(|(info, _)| info.hash.to_ascii_lowercase())
        .collect();
    let collections = multi_feature_hashes(matches.values().map(|(info, _)| info));
    let leaving: HashMap<(MediaType, u64), u64> = lists
        .leaving
        .iter()
        .map(|(media_type, id, since)| ((media_type.clone(), *id), *since))
        .collect();
    let mut listed: BTreeMap<(MediaType, u64), Vec<(String, bool)>> = BTreeMap::new();
    for e in &lists.entries {
        listed
            .entry((e.media_type.clone(), e.tmdb_id))
            .or_default()
            .push((e.user_id.clone(), e.keep_forever));
    }

    let keys: BTreeSet<(MediaType, u64)> = groups.keys().chain(listed.keys()).cloned().collect();
    let mut titles = Vec::with_capacity(keys.len());
    for key in keys {
        let group = groups.get(&key);
        let hashes: &[String] = group.map_or(&[], |g| g.hashes.as_slice());
        let copies: Vec<(&String, &OwnedRecord)> = hashes
            .iter()
            .filter_map(|h| by_hash.get(h).map(|r| (h, *r)))
            .collect();
        let record = records.get(&key).filter(|r| !r.title.trim().is_empty());
        let identified = copies
            .iter()
            .map(|(_, r)| &r.request.metadata)
            .find(|m| !m.title.trim().is_empty());
        let (name, year) = match (record, identified) {
            (Some(r), _) => (r.title.clone(), r.year.clone()),
            (None, Some(m)) => (m.title.clone(), m.year.clone()),
            (None, None) => (UNKNOWN_TITLE.to_string(), None),
        };
        let poster = records
            .get(&key)
            .and_then(|r| poster_file(r.poster_path.as_deref()));
        let who = listed.get(&key).map(Vec::as_slice).unwrap_or_default();
        let missed = missed_titles.contains(&key);
        let facts = TitleFacts {
            listed: !who.is_empty(),
            kept: who.iter().any(|(_, keep)| *keep),
            in_library: group.is_some(),
            available: copies
                .iter()
                .any(|(h, r)| r.status == OwnedStatus::Verified && present.contains(*h)),
            leaving_since: leaving.get(&key).copied(),
            // A show's season pack holds several large files too, but only a movie title is kept
            // for one (`tasks::plan_reconcile_ops`).
            has_collection_copy: key.0 == MediaType::Movie
                && hashes.iter().any(|h| collections.contains(h)),
            missed,
        };
        // The copy dedup and the selection pass call best.
        let detail = copies
            .iter()
            .max_by_key(|(_, r)| quality_rank(r.quality.as_ref()))
            .and_then(|(_, r)| r.quality.as_ref())
            .map(QualitySummary::label);
        titles.push(TitleEntry {
            key,
            name,
            year,
            poster,
            facts,
            listers: who.iter().map(|(user, _)| user.clone()).collect(),
            keepers: who
                .iter()
                .filter(|(_, keep)| *keep)
                .map(|(user, _)| user.clone())
                .collect(),
            detail,
        });
    }

    // Items the provider lists that no title claims.
    let held: HashSet<&String> = groups.values().flat_map(|g| g.hashes.iter()).collect();
    let mut unmatched: Vec<String> = matches
        .values()
        .filter(|(info, meta)| {
            tmdb_id_of(meta).is_none() && !held.contains(&info.hash.to_ascii_lowercase())
        })
        .map(|(info, meta)| {
            let name = meta.title.trim();
            let name = if name.is_empty() {
                info.filename.trim()
            } else {
                name
            };
            if name.is_empty() {
                "Unnamed item".to_string()
            } else {
                name.to_string()
            }
        })
        .collect();
    unmatched.sort();

    Ok(Library {
        index: titles
            .iter()
            .enumerate()
            .map(|(at, t)| (t.key.clone(), at))
            .collect(),
        titles,
        unmatched,
        names: users.into_iter().map(|u| (u.id, u.name)).collect(),
        removal_delay_secs: config.watchlist.removal_delay_secs,
        lists,
    })
}

impl Library {
    /// The entries, left records and leaving times the cards were built from, read in one go.
    pub fn lists(&self) -> &ListSnapshot {
        &self.lists
    }

    fn card_of(&self, t: &TitleEntry, viewer: &UserRecord) -> Card {
        let on_my_list = t.listers.contains(&viewer.id);
        let mut others: Vec<&String> = t
            .listers
            .iter()
            .filter(|id| **id != viewer.id)
            .filter_map(|id| self.names.get(id))
            .collect();
        others.sort_by_key(|n| n.to_lowercase());
        let mut lister_names: Vec<String> = Vec::new();
        if on_my_list {
            lister_names.push(viewer.name.clone());
        }
        lister_names.extend(others.into_iter().cloned());
        let status = status_of(&t.facts, self.removal_delay_secs);
        let reason = reason_text(&status, &lister_names, on_my_list);
        Card {
            title_ref: Some(t.key.clone()),
            title: t.name.clone(),
            year: t.year.clone(),
            poster: t.poster.clone(),
            status,
            lister_names,
            reason,
            detail: t.detail.clone(),
            on_my_list,
            kept_by_me: t.keepers.contains(&viewer.id),
            notes: Vec::new(),
        }
    }

    /// Every title and unmatched item, sorted by title.
    pub fn cards(&self, viewer: &UserRecord) -> Vec<Card> {
        let mut cards: Vec<Card> = self
            .titles
            .iter()
            .filter_map(|t| self.card(t.key.clone(), viewer))
            .collect();
        cards.extend(self.unmatched.iter().map(|name| Card {
            title_ref: None,
            title: name.clone(),
            year: None,
            poster: None,
            status: CardStatus::Unmatched,
            lister_names: Vec::new(),
            reason: reason_text(&CardStatus::Unmatched, &[], false),
            detail: None,
            on_my_list: false,
            kept_by_me: false,
            notes: Vec::new(),
        }));
        cards.sort_by_cached_key(|c| (c.title.to_lowercase(), c.year.clone(), c.title_ref.clone()));
        cards
    }

    /// One title's card.
    pub fn card(&self, title: (MediaType, u64), viewer: &UserRecord) -> Option<Card> {
        self.index
            .get(&title)
            .and_then(|at| self.titles.get(*at))
            .map(|t| self.card_of(t, viewer))
    }
}

/// Titles, copies, lists and users in a store, for the tests of the pages that show the library.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::scraper::MediaKind;
    use crate::store::{AcquireRequest, Provenance, Store};
    use crate::users::{add_user, NewUser, Role};
    use crate::vfs::MediaMetadata;
    use crate::watchlist::{new_entry, EntryOrigin, ListChange};
    use std::sync::Arc;

    pub(crate) struct Lib {
        pub store: Store,
        pub app: AppState,
    }

    pub(crate) async fn lib() -> Lib {
        let store = Store::in_memory();
        let provider: Arc<dyn crate::provider::DebridProvider> =
            Arc::new(crate::provider::MockProvider::default());
        let app = crate::tasks::test_support::test_app(store.clone(), provider, None, false).await;
        Lib { store, app }
    }

    pub(crate) async fn person(store: &Store, name: &str) -> UserRecord {
        let new = NewUser {
            name: name.into(),
            role: Role::User,
            password: Some("password1".into()),
            jellyfin: None,
        };
        add_user(store, new, 2).await.unwrap()
    }

    pub(crate) fn hash(n: u64) -> String {
        format!("{n:040x}")
    }

    pub(crate) fn record(media_type: MediaType, id: u64, status: OwnedStatus) -> OwnedRecord {
        OwnedRecord {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: id,
                kind: match media_type {
                    MediaType::Movie => MediaKind::Movie,
                    MediaType::Show => MediaKind::Series,
                },
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: format!("Identified {id}"),
                    year: Some("2001".into()),
                    media_type,
                    external_id: Some(format!("tmdb:{id}")),
                },
            },
            provenance: Provenance { entries: vec![] },
            added_at: 0,
            status,
            provides: vec![],
            quality: None,
        }
    }

    pub(crate) fn info(hash: &str, name: &str) -> crate::rd_client::TorrentInfo {
        crate::rd_client::TorrentInfo {
            id: format!("id-{hash}"),
            hash: hash.into(),
            filename: name.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// A copy of a title the library holds and has identified: owned, and in the identifications.
    pub(crate) async fn hold(store: &Store, media_type: MediaType, id: u64) {
        let h = hash(id);
        store
            .put_owned(
                h.clone(),
                record(media_type.clone(), id, OwnedStatus::Verified),
            )
            .await
            .unwrap();
        let meta = MediaMetadata {
            title: format!("Identified {id}"),
            year: None,
            media_type,
            external_id: Some(format!("tmdb:{id}")),
        };
        store
            .put_matches(vec![(format!("id-{h}"), info(&h, "file.mkv"), meta)])
            .await
            .unwrap();
    }

    pub(crate) async fn title(
        store: &Store,
        media_type: MediaType,
        id: u64,
        name: &str,
        poster: Option<&str>,
    ) {
        let rec = TitleRecord {
            title: name.into(),
            year: Some("2010".into()),
            status: None,
            overview: String::new(),
            poster_path: poster.map(str::to_string),
            imdb_id: None,
            episode_count: None,
            fetched_at: 5,
            ..Default::default()
        };
        store.put_title(media_type, id, rec).await.unwrap();
    }

    pub(crate) async fn list(
        store: &Store,
        user: &UserRecord,
        media_type: MediaType,
        id: u64,
        keep: bool,
    ) {
        let mut entry = new_entry(&user.id, media_type, id, EntryOrigin::Ui, 10, false);
        entry.keep_forever = keep;
        store
            .apply_list_changes(vec![ListChange::Add(entry)], 10)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_status() -> Vec<CardStatus> {
        vec![
            CardStatus::Listed,
            CardStatus::Kept,
            CardStatus::Leaving { on: 1_700_000_000 },
            CardStatus::Fetching,
            CardStatus::NotFoundYet,
            CardStatus::Collection,
            CardStatus::Unmatched,
            CardStatus::NotInLibrary,
        ]
    }

    #[test]
    fn status_precedence() {
        let base = TitleFacts {
            listed: false,
            kept: false,
            in_library: true,
            available: true,
            leaving_since: None,
            has_collection_copy: false,
            missed: false,
        };
        let with = |f: TitleFacts| status_of(&f, 604_800);
        assert_eq!(
            with(TitleFacts {
                has_collection_copy: true,
                leaving_since: Some(100),
                ..base
            }),
            CardStatus::Collection
        );
        assert_eq!(
            with(TitleFacts {
                leaving_since: Some(100),
                ..base
            }),
            CardStatus::Leaving { on: 604_900 }
        );
        assert_eq!(
            with(TitleFacts {
                in_library: false,
                available: false,
                ..base
            }),
            CardStatus::NotInLibrary
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                in_library: false,
                available: false,
                ..base
            }),
            CardStatus::Fetching
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                available: false,
                missed: true,
                ..base
            }),
            CardStatus::NotFoundYet
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                kept: true,
                ..base
            }),
            CardStatus::Kept
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                ..base
            }),
            CardStatus::Listed
        );
    }

    #[test]
    fn reason_texts() {
        let n = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Sam"]), true),
            "On your list"
        );
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Sam", "Jo"]), true),
            "On your list and Jo's"
        );
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Sam", "Jo", "Alex"]), true),
            "On your list, Jo's and Alex's"
        );
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Alex"]), false),
            "On Alex's list"
        );
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Alex", "Jo"]), false),
            "On Alex's and Jo's lists"
        );
        assert_eq!(
            reason_text(&CardStatus::Listed, &[], false),
            "Being added to a list"
        );
        assert_eq!(
            reason_text(&CardStatus::Kept, &n(&["Sam"]), true),
            "On your list, kept forever"
        );
        assert_eq!(reason_text(&CardStatus::Fetching, &[], false), "Fetching");
        assert_eq!(
            reason_text(&CardStatus::NotFoundYet, &[], false),
            "Not found yet. DMM keeps looking."
        );
        assert_eq!(
            reason_text(&CardStatus::Collection, &[], false),
            "Collection: several films in one, so it stays"
        );
        assert_eq!(
            reason_text(&CardStatus::Unmatched, &[], false),
            "Unmatched: DMM could not identify this"
        );
        assert_eq!(
            reason_text(&CardStatus::NotInLibrary, &[], false),
            "Not in the library"
        );
        assert!(
            reason_text(&CardStatus::Leaving { on: 1_700_000_000 }, &[], false)
                .starts_with("Leaving on ")
        );
    }

    #[test]
    fn no_reason_uses_a_word_the_pages_must_not_use() {
        for status in every_status() {
            let said = reason_text(&status, &["Sam".to_string()], true);
            let text = said.to_lowercase();
            for word in ["account", "torrent", "debrid", "cached"] {
                assert!(!text.contains(word), "{text}");
            }
            crate::ui::html::wording::assert_wording(&said);
        }
    }

    #[test]
    fn a_date_is_day_and_month_at_the_given_offset() {
        // 2023-12-03 23:30:00 UTC.
        let t = 1_701_646_200;
        assert_eq!(short_date_at(t, 0), "3 Dec");
        assert_eq!(short_date_at(t, 2 * 3600), "4 Dec");
        assert_eq!(short_date_at(t, -5 * 3600), "3 Dec");
        // 2024-01-05 00:10:00 UTC, five hours behind: the evening of the 4th.
        assert_eq!(short_date_at(1_704_413_400, -5 * 3600), "4 Jan");
    }

    use super::test_support::*;
    use crate::store::{movie_slot, ListTable};
    use crate::vfs::MediaMetadata;

    fn by_id(cards: &[Card], id: u64) -> &Card {
        cards
            .iter()
            .find(|c| c.title_ref.as_ref().is_some_and(|(_, i)| *i == id))
            .unwrap_or_else(|| panic!("no card for {id}"))
    }

    #[tokio::test]
    async fn the_library_includes_listed_titles_that_are_not_owned_yet_and_unmatched_torrents() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        hold(&l.store, MediaType::Movie, 1).await;
        title(&l.store, MediaType::Movie, 1, "Alpha", Some("/a.jpg")).await;
        // Listed, not in the library, with a title record.
        title(&l.store, MediaType::Movie, 2, "Bravo", None).await;
        list(&l.store, &sam, MediaType::Movie, 2, false).await;
        // Listed, not in the library, no record at all.
        list(&l.store, &sam, MediaType::Show, 5, false).await;
        // In the library with no title record: named as its copy was identified.
        hold(&l.store, MediaType::Movie, 3).await;
        // A torrent the library could not identify.
        let meta = MediaMetadata {
            title: "Some Unknown Thing".into(),
            year: None,
            media_type: MediaType::Movie,
            external_id: None,
        };
        l.store
            .put_matches(vec![("id-x".into(), info(&hash(99), "x.mkv"), meta)])
            .await
            .unwrap();

        let library = load_library(&l.app, &l.app.config.get()).await.unwrap();
        let cards = library.cards(&sam);
        assert_eq!(cards.len(), 5);
        let names: Vec<&str> = cards.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            names,
            [
                "Alpha",
                "Bravo",
                "Identified 3",
                "Some Unknown Thing",
                "Title not known yet"
            ]
        );
        let alpha = by_id(&cards, 1);
        assert_eq!(alpha.poster.as_deref(), Some("a.jpg"));
        assert_eq!(alpha.year.as_deref(), Some("2010"));
        let bravo = by_id(&cards, 2);
        assert_eq!(bravo.status, CardStatus::Fetching);
        assert!(bravo.on_my_list);
        assert_eq!(bravo.lister_names, ["Sam"]);
        assert_eq!(bravo.reason, "Fetching");
        let unmatched = cards.iter().find(|c| c.title_ref.is_none()).unwrap();
        assert_eq!(unmatched.status, CardStatus::Unmatched);
        assert_eq!(unmatched.title, "Some Unknown Thing");
        assert_eq!(by_id(&cards, 3).year.as_deref(), Some("2001"));
        assert!(library.card((MediaType::Movie, 2), &sam).is_some());
        assert!(library.card((MediaType::Movie, 404), &sam).is_none());
    }

    #[tokio::test]
    async fn a_title_with_a_pending_copy_is_fetching_and_one_with_a_miss_is_not_found_yet() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        // A pending copy is not available yet.
        l.store
            .put_owned(hash(1), record(MediaType::Movie, 1, OwnedStatus::Pending))
            .await
            .unwrap();
        list(&l.store, &sam, MediaType::Movie, 1, false).await;
        // No copy, and the last search found nothing.
        list(&l.store, &sam, MediaType::Movie, 2, false).await;
        l.store.record_fetch_miss(movie_slot(2), 50).await.unwrap();
        // A show whose episode search missed.
        list(&l.store, &sam, MediaType::Show, 3, false).await;
        l.store
            .record_fetch_miss(crate::store::episode_slot(3, 1, 2), 50)
            .await
            .unwrap();
        // A held title that is listed, kept.
        hold(&l.store, MediaType::Movie, 4).await;
        list(&l.store, &sam, MediaType::Movie, 4, true).await;

        let cards = load_library(&l.app, &l.app.config.get())
            .await
            .unwrap()
            .cards(&sam);
        assert_eq!(by_id(&cards, 1).status, CardStatus::Fetching);
        assert_eq!(by_id(&cards, 2).status, CardStatus::NotFoundYet);
        assert_eq!(by_id(&cards, 3).status, CardStatus::NotFoundYet);
        let kept = by_id(&cards, 4);
        assert_eq!(kept.status, CardStatus::Kept);
        assert!(kept.kept_by_me);
        assert_eq!(kept.reason, "On your list, kept forever");
    }

    #[tokio::test]
    async fn a_leaving_title_a_collection_and_the_best_copys_quality_show_on_the_card() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        // Leaving: owned, on no list, with a clock. The better copy replaces `hold`'s record.
        hold(&l.store, MediaType::Movie, 1).await;
        let mut rec = record(MediaType::Movie, 1, OwnedStatus::Verified);
        rec.quality = Some(QualitySummary {
            resolution: 1080,
            source_tier: 7_000,
            ..Default::default()
        });
        l.store.put_owned(hash(1), rec).await.unwrap();
        let mut worse = record(MediaType::Movie, 1, OwnedStatus::Verified);
        worse.quality = Some(QualitySummary {
            resolution: 720,
            source_tier: 4_000,
            ..Default::default()
        });
        l.store.put_owned(hash(11), worse).await.unwrap();
        l.store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 1)], 1_000)
            .await
            .unwrap();
        // A collection: one torrent holding several films, on no list, with a clock.
        l.store
            .put_owned(hash(2), record(MediaType::Movie, 2, OwnedStatus::Verified))
            .await
            .unwrap();
        let mut multi = info(&hash(2), "Trilogy");
        multi.files = ["A (2001)/a.mkv", "B (2003)/b.mkv", "C (2005)/c.mkv"]
            .iter()
            .enumerate()
            .map(|(i, p)| crate::rd_client::TorrentFile {
                id: i as u32,
                path: (*p).into(),
                bytes: 5_000_000_000,
                selected: 1,
            })
            .collect();
        assert!(crate::tasks::is_multi_feature_collection(&multi));
        let meta = MediaMetadata {
            title: "Trilogy".into(),
            year: None,
            media_type: MediaType::Movie,
            external_id: Some("tmdb:2".into()),
        };
        l.store
            .put_matches(vec![("id-trilogy".into(), multi, meta)])
            .await
            .unwrap();
        l.store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 2)], 1_000)
            .await
            .unwrap();

        let cards = load_library(&l.app, &l.app.config.get())
            .await
            .unwrap()
            .cards(&sam);
        let leaving = by_id(&cards, 1);
        assert_eq!(
            leaving.status,
            CardStatus::Leaving {
                on: 1_000 + 604_800
            }
        );
        assert_eq!(leaving.detail.as_deref(), Some("1080p BluRay"));
        assert!(!leaving.on_my_list);
        assert_eq!(by_id(&cards, 2).status, CardStatus::Collection);
    }

    /// A show held as a season pack of two large episode files is not a collection: on no list,
    /// with a clock, its card says it is leaving.
    #[tokio::test]
    async fn a_show_held_as_a_pack_is_leaving_not_a_collection() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        l.store
            .put_owned(hash(3), record(MediaType::Show, 3, OwnedStatus::Verified))
            .await
            .unwrap();
        let mut pack = info(&hash(3), "Show.S01");
        pack.files = ["Show.S01E01.1080p.mkv", "Show.S01E02.1080p.mkv"]
            .iter()
            .enumerate()
            .map(|(i, p)| crate::rd_client::TorrentFile {
                id: i as u32,
                path: (*p).into(),
                bytes: 1_500_000_000,
                selected: 1,
            })
            .collect();
        assert!(crate::tasks::is_multi_feature_collection(&pack));
        let meta = MediaMetadata {
            title: "Show".into(),
            year: None,
            media_type: MediaType::Show,
            external_id: Some("tmdb:3".into()),
        };
        l.store
            .put_matches(vec![("id-pack".into(), pack, meta)])
            .await
            .unwrap();
        l.store
            .set_leaving_if_unlisted(vec![(MediaType::Show, 3)], 1_000)
            .await
            .unwrap();

        let cards = load_library(&l.app, &l.app.config.get())
            .await
            .unwrap()
            .cards(&sam);
        let show = cards
            .iter()
            .find(|c| c.title_ref == Some((MediaType::Show, 3)))
            .expect("the show's card");
        assert_eq!(
            show.status,
            CardStatus::Leaving {
                on: 1_000 + 604_800
            }
        );
    }

    #[tokio::test]
    async fn the_viewer_comes_first_among_the_listers_and_the_reason_says_so() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let jo = person(&l.store, "Jo").await;
        let alex = person(&l.store, "Alex").await;
        hold(&l.store, MediaType::Movie, 1).await;
        list(&l.store, &jo, MediaType::Movie, 1, false).await;
        list(&l.store, &sam, MediaType::Movie, 1, false).await;
        let library = load_library(&l.app, &l.app.config.get()).await.unwrap();
        let mine = library.card((MediaType::Movie, 1), &sam).unwrap();
        assert_eq!(mine.lister_names, ["Sam", "Jo"]);
        assert_eq!(mine.reason, "On your list and Jo's");
        assert!(mine.on_my_list);
        let theirs = library.card((MediaType::Movie, 1), &alex).unwrap();
        assert_eq!(theirs.lister_names, ["Jo", "Sam"]);
        assert_eq!(theirs.reason, "On Jo's and Sam's lists");
        assert!(!theirs.on_my_list);
    }

    #[tokio::test]
    async fn an_unreadable_lists_table_fails_the_load_instead_of_showing_every_title_unlisted() {
        let l = lib().await;
        hold(&l.store, MediaType::Movie, 1).await;
        l.store.put_undecodable_list_row(ListTable::Entries);
        assert!(load_library(&l.app, &l.app.config.get()).await.is_err());
    }
}
