//! What the library pages show: each title's status, the sentence that gives its reason, the
//! viewer's progress and what is coming of a show, and the cards built from the library, the lists,
//! the users and the viewer's watch state.

use crate::app_state::AppState;
use crate::error::AppError;
use crate::release::{quality_rank, QualitySummary};
use crate::store::{title_of_miss_slot, ListSnapshot, OwnedRecord, OwnedStatus};
use crate::tasks::{group_owned, multi_feature_hashes};
use crate::titles::TitleRecord;
use crate::tmdb_client::{NextEpisode, ShowStatus};
use crate::users::UserRecord;
use crate::vfs::{tmdb_id_of, MediaType};
use crate::wanted::is_regular_episode;
use crate::watch_state::{TitleWatch, MOVIE_ITEM};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tracing::warn;

/// What a title is doing in the library, as the pages show it. Each status of a listed title has
/// its words after whose list the title is on in [`listed_state_words`], and the ribbon's words
/// in `html::ribbon`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CardStatus {
    Listed,
    Kept,
    Leaving {
        on: u64,
    },
    /// A listed title the library holds no copy of, which no run has found it cannot fetch and
    /// no search has missed: DMM looks for it at its next run.
    Waiting,
    /// A listed title whose copy is coming in, or whose copy is not available.
    Fetching,
    /// A listed title with no available copy whose search found nothing. `again` is the time DMM
    /// searches again for a film, when that falls on a later day than the page's, and `None` for
    /// a show ([`TitleFacts::looks_again_on`]).
    NotFoundYet {
        again: Option<u64>,
    },
    /// A listed title with no copy that a run found has no IMDB id, so DMM cannot search for it:
    /// its details are incomplete.
    CannotBeFetched,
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
    /// A search of the title's slot, or of one of a show's, found nothing.
    pub missed: bool,
    /// When DMM next searches for a film a search missed, when that falls on a later day than the
    /// page's ([`on_a_later_day`]); `None` on the day itself, when it cannot be told, with no
    /// miss, and for a show, whose episode monitor can search an episode no search has missed yet
    /// sooner than any of its misses says.
    pub looks_again_on: Option<u64>,
    /// A run found that the title has no IMDB id, neither stored nor at TMDB, and marked one of
    /// its slots, which no search has ended since (`fetch_pacing::FetchMiss::no_imdb_id`).
    pub cannot_fetch: bool,
}

/// The status of a title, the first rule that matches: a collection copy keeps an unlisted title,
/// then a leaving time, then a title not in the library, then a listed title with no available
/// copy (one with no copy that DMM cannot fetch, then one a search missed, then one with no copy,
/// then one whose copy is coming in), then a kept or an ordinary listed title.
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
        return if !f.in_library && f.cannot_fetch {
            CardStatus::CannotBeFetched
        } else if f.missed {
            CardStatus::NotFoundYet {
                again: f.looks_again_on,
            }
        } else if !f.in_library {
            CardStatus::Waiting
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
/// when `viewer_is_lister`, then the other users who list the title. It is the one line of a card
/// that names who lists the title, so a title on a list says whose, also while it waits, is
/// fetched, is not found yet or cannot be fetched (finding 4 of the audit), in the words of
/// [`listed_state_words`].
pub(crate) fn reason_text(
    status: &CardStatus,
    lister_names: &[String],
    viewer_is_lister: bool,
) -> String {
    if let Some(then) = listed_state_words(status) {
        return whose_then(lister_names, viewer_is_lister, &then);
    }
    match status {
        CardStatus::Kept => format!(
            "{}, kept forever",
            who_lists(lister_names, viewer_is_lister)
        ),
        CardStatus::Leaving { on } => format!("Leaving on {}", short_date(*on)),
        CardStatus::Collection => "Collection: several films in one, so it stays".to_string(),
        CardStatus::Unmatched => "Unmatched: DMM could not identify this".to_string(),
        CardStatus::NotInLibrary => "Not in the library".to_string(),
        // A plain listed title says whose list it is on; the four states of a listed title with
        // no available copy are said above.
        CardStatus::Listed
        | CardStatus::Waiting
        | CardStatus::Fetching
        | CardStatus::NotFoundYet { .. }
        | CardStatus::CannotBeFetched => who_lists(lister_names, viewer_is_lister),
    }
}

/// What DMM is doing about a listed title with no available copy, as a line says it after whose
/// list the title is on: "waiting to be fetched" for one DMM looks for at its next run, "being
/// fetched" for one whose copy is coming in (the title does not fetch: DMM fetches it), "not found
/// yet. DMM looks again on 7 Dec." for a film a search missed whose next search falls on a later
/// day, "not found yet. DMM keeps looking." for any other title a search missed, and "cannot be
/// fetched: its details are incomplete" for one with no IMDB id (findings 34 and 37 of the
/// follow-up). `None` for every other status.
pub(crate) fn listed_state_words(status: &CardStatus) -> Option<String> {
    Some(match status {
        CardStatus::Waiting => "waiting to be fetched".to_string(),
        CardStatus::Fetching => "being fetched".to_string(),
        CardStatus::NotFoundYet { again: Some(on) } => {
            format!("not found yet. DMM looks again on {}.", short_date(*on))
        }
        CardStatus::NotFoundYet { again: None } => "not found yet. DMM keeps looking.".to_string(),
        CardStatus::CannotBeFetched => "cannot be fetched: its details are incomplete".to_string(),
        _ => return None,
    })
}

/// Whose list a title is on, then `then`: "On your list and Jo's, `then`", or `then` alone, with a
/// capital, when there is no name to give.
fn whose_then(lister_names: &[String], viewer_is_lister: bool, then: &str) -> String {
    match lister_names {
        [] => then[..1].to_uppercase() + &then[1..],
        _ => format!("{}, {then}", who_lists(lister_names, viewer_is_lister)),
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
    short_date_at(unix, local_offset(unix))
}

/// How far east of UTC the server's local time is at `unix`, in seconds; 0 when `unix` is out of
/// range.
fn local_offset(unix: u64) -> i32 {
    use chrono::{Local, Offset, TimeZone};
    i64::try_from(unix)
        .ok()
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map_or(0, |t| {
            Local
                .offset_from_utc_datetime(&t.naive_utc())
                .fix()
                .local_minus_utc()
        })
}

/// The day `unix` falls on in the server's local time, the clock [`short_date`] writes; `None`
/// when it cannot be told.
fn local_day(unix: u64) -> Option<chrono::NaiveDate> {
    let offset = chrono::FixedOffset::east_opt(local_offset(unix))?;
    let time = chrono::DateTime::from_timestamp(i64::try_from(unix).ok()?, 0)?;
    Some(time.with_timezone(&offset).date_naive())
}

/// Whether `at` falls on a later day than `now`, by the clock the cards write dates by
/// ([`short_date`]). False on the same day, on an earlier one, and when either day cannot be told.
pub(crate) fn on_a_later_day(at: u64, now: u64) -> bool {
    matches!((local_day(at), local_day(now)), (Some(at), Some(now)) if at > now)
}

/// Which group of My watchlist a title is in, from how far the viewer has got with it
/// ([`progress`]). The page draws the groups in [`Stage::IN_ORDER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Stage {
    /// A show with an aired episode watched and one not, or with any episode watched when its
    /// record cannot tell how many have aired; a film partway through.
    Continuing,
    /// Nothing of it watched.
    NotStarted,
    /// A show not known to have ended, with every episode that has aired watched.
    UpToDate,
    /// A film watched, or a show that has ended with every episode that aired watched.
    Watched,
}

impl Stage {
    /// The groups in the order My watchlist draws them.
    pub(crate) const IN_ORDER: [Stage; 4] = [
        Stage::Continuing,
        Stage::NotStarted,
        Stage::UpToDate,
        Stage::Watched,
    ];

    /// The heading the group is drawn under.
    pub(crate) fn heading(self) -> &'static str {
        match self {
            Stage::Continuing => "Continue watching",
            Stage::NotStarted => "Not started",
            Stage::UpToDate => "Up to date",
            Stage::Watched => "Watched",
        }
    }
}

/// How far a person has got with a title: the line a page shows and the group of My watchlist the
/// title is in. [`progress`] gives both from the same facts, so the two never disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Progress {
    pub stage: Stage,
    pub text: String,
}

/// How far a person whose watch state for a title is `watch` has got with it, by the title's
/// record `title`.
///
/// A movie is "Watched", "Partway through" or "Not started", in the groups of the same names
/// (partway through is under "Continue watching"). A show counts the regular episodes watched to
/// the end, out of those the record says have aired, or out of its episode count when it has no
/// aired count; a count of zero is no count, and specials are not counted. It is never out of
/// fewer than were watched: a watched episode has aired, though a record fetched days ago may not
/// know it yet.
///
/// A show with none watched is "Not started", unless a regular episode was stopped partway
/// through: then it reads "Partway through an episode" and is under way, as a film partway through
/// is. One with some watched and no count reads "3 watched" and is under way, since nothing tells
/// whether an episode that has aired is left. With a count, a show with fewer watched is under way
/// ("3 of 10 watched"), and one with all of them watched has seen every episode that aired:
/// watched to the end when TMDB says it has ended, and up to date otherwise, which takes in a show
/// TMDB lists as planned or gives no status for.
pub(crate) fn progress(
    media_type: MediaType,
    watch: Option<&TitleWatch>,
    title: Option<&TitleRecord>,
) -> Progress {
    let watched = watch.map(|w| w.watched(None)).unwrap_or_default();
    let (stage, text) = match media_type {
        MediaType::Movie => {
            if watched.contains(&MOVIE_ITEM) {
                (Stage::Watched, "Watched".to_string())
            } else if watch.is_some_and(|w| w.items.iter().any(|i| i.position_secs > 0)) {
                (Stage::Continuing, "Partway through".to_string())
            } else {
                (Stage::NotStarted, "Not started".to_string())
            }
        }
        MediaType::Show => {
            let n = watched.iter().filter(|e| is_regular_episode(e)).count();
            let out_of = title.and_then(|t| t.aired_episode_count.or(t.episode_count));
            let ended = title.is_some_and(|t| t.status == Some(ShowStatus::Ended));
            // An item with a resume position is not watched (`TitleWatch::watched`).
            let paused = watch.is_some_and(|w| {
                w.items
                    .iter()
                    .any(|i| i.position_secs > 0 && is_regular_episode(&(i.season, i.episode)))
            });
            match out_of.filter(|c| *c > 0) {
                _ if n == 0 && paused => {
                    (Stage::Continuing, "Partway through an episode".to_string())
                }
                _ if n == 0 => (Stage::NotStarted, "Not started".to_string()),
                Some(count) => {
                    let count = usize::try_from(count).unwrap_or(usize::MAX).max(n);
                    let stage = if n < count {
                        Stage::Continuing
                    } else if ended {
                        Stage::Watched
                    } else {
                        Stage::UpToDate
                    };
                    (stage, format!("{n} of {count} watched"))
                }
                None => (Stage::Continuing, format!("{n} watched")),
            }
        }
    };
    Progress { stage, text }
}

/// The line [`progress`] gives: "Watched", "Partway through", "Partway through an episode", "Not
/// started", "4 of 10 watched" or "4 watched".
pub(crate) fn progress_text(
    media_type: MediaType,
    watch: Option<&TitleWatch>,
    title: Option<&TitleRecord>,
) -> String {
    progress(media_type, watch, title).text
}

/// The season a running show waits for, as [`season_coming`] reads it from its record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SeasonComing {
    /// The season's first episode airs on a later day, written as [`day_text`] writes it.
    On { season: u32, day: String },
    /// The season's first episode airs today.
    Today { season: u32 },
    /// The last season has finished, and TMDB lists the next with no day for it.
    Soon { season: u32 },
}

impl SeasonComing {
    /// The words a page says it in: "season 2 coming on 14 Jan 2027", "season 2 starts today" or
    /// "season 2 coming soon".
    pub(crate) fn words(&self) -> String {
        match self {
            SeasonComing::On { season, day } => format!("season {season} coming on {day}"),
            SeasonComing::Today { season } => format!("season {season} starts today"),
            SeasonComing::Soon { season } => format!("season {season} coming soon"),
        }
    }
}

/// Which season a running show waits for, from `record` at `now`, in this order:
///
/// 1. The next episode is in a season after the last episode's (season 1 when nothing has
///    aired). On a later day, that season starts then; today, it starts today. When its day has
///    passed, the season has started, and a season is under way: `None`.
/// 2. No episode is known to air today or later, the last episode's season has none more to air,
///    and TMDB lists the season after it: that season is coming, with no day yet.
/// 3. Otherwise a season is under way, or TMDB may yet list more of it: `None`.
///
/// `None` too when the record cannot tell, because it holds no last season: it was written
/// before the field, or TMDB's last episode could not be read.
pub(crate) fn season_coming(record: &TitleRecord, now: u64) -> Option<SeasonComing> {
    let last = record.last_season?;
    let today = crate::titles::utc_date(now);
    match record.next_episode.as_ref() {
        Some(next) if next.season > last.season => {
            if next.air_date < today {
                None
            } else if next.air_date == today {
                Some(SeasonComing::Today {
                    season: next.season,
                })
            } else {
                Some(SeasonComing::On {
                    season: next.season,
                    day: day_text(&next.air_date)?,
                })
            }
        }
        Some(next) if next.air_date >= today => None,
        _ => (!last.more_to_air && last.next_season_listed).then(|| SeasonComing::Soon {
            season: last.season.saturating_add(1),
        }),
    }
}

/// A day as TMDB gives it (`YYYY-MM-DD`), as a page writes it: "14 Jan 2027".
fn day_text(air_date: &str) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(air_date, "%Y-%m-%d").ok()?;
    Some(date.format("%-d %b %Y").to_string())
}

/// When a show's next episode airs: "S01E05 airs on 30 Nov 2026", or "S01E05 airs today". `None`
/// once its day has passed, by the date in UTC, which is the day TMDB gives.
pub(crate) fn next_episode_text(next: &NextEpisode, now: u64) -> Option<String> {
    let today = crate::titles::utc_date(now);
    if next.air_date < today {
        return None;
    }
    let code = format!("S{:02}E{:02}", next.season, next.episode);
    if next.air_date == today {
        return Some(format!("{code} airs today"));
    }
    Some(format!("{code} airs on {}", day_text(&next.air_date)?))
}

/// What a card says is coming of a show that has not ended, from its record at `now`, in the
/// words of the lines under the title's name on its page: for a running show the season that is
/// coming ([`season_coming`]), "Season 2 coming on 14 Jan 2027", "Season 2 starts today" or
/// "Season 2 coming soon", and otherwise its next episode and its day ([`next_episode_text`]),
/// "S01E05 airs on 30 Nov 2026" or "S01E05 airs today". `None` for a film, for a show TMDB says
/// has ended, and for a show whose record names nothing still to come.
pub(crate) fn coming_text(
    media_type: &MediaType,
    record: Option<&TitleRecord>,
    now: u64,
) -> Option<String> {
    let record = record?;
    if *media_type == MediaType::Movie || record.status == Some(ShowStatus::Ended) {
        return None;
    }
    let season = match record.status {
        Some(ShowStatus::Returning) => season_coming(record, now),
        _ => None,
    };
    match season {
        Some(coming) => {
            let words = coming.words();
            let mut letters = words.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
        }
        None => record
            .next_episode
            .as_ref()
            .and_then(|next| next_episode_text(next, now)),
    }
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
    /// Lines a page adds under the reason, such as the watchlist's note on a kept title the
    /// viewer has finished.
    pub notes: Vec<String>,
    /// How far the viewer has got with the title, when they list it ([`progress`]). Nobody else's
    /// progress is ever on a card.
    pub progress: Option<Progress>,
    /// What is coming of a show the viewer lists that has not ended ([`coming_text`]).
    pub coming: Option<String>,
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
    /// Whether `name` came from the title's record or an identified copy, rather than standing
    /// for a title whose name is not known.
    named: bool,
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
/// identify, read together for one page, as its viewer sees them.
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
    /// The stored title records, by title.
    records: HashMap<(MediaType, u64), TitleRecord>,
    /// Who the cards are drawn for.
    viewer: UserRecord,
    /// The viewer's watch state, by title, read once for the whole page; `None` when it was not
    /// read, or could not be, so that no card says anything of the viewer's progress.
    watch: Option<HashMap<(MediaType, u64), TitleWatch>>,
    /// When the page is drawn, which decides whether a show's next episode is still to come.
    now: u64,
}

/// Read the library as `viewer` sees it at `now`, with the removal delay of `config`, the
/// request's reading of the configuration, behind each leaving date. Each store table it needs is
/// read once, whatever the number of titles: the lists, the owned records, the title records, the
/// fetch misses, the identifications, the users and the viewer's watch state. Fails when the
/// lists cannot be read, so a title is never shown as on no list because of a failed read. When
/// the viewer's watch state cannot be read, the failure is logged at warn and the library is read
/// without it ([`Library::progress_read`]).
pub(crate) async fn load_library(
    app: &AppState,
    config: &crate::config::Config,
    viewer: &UserRecord,
    now: u64,
) -> Result<Library, AppError> {
    let watch = match app.store.watch_of_user(viewer.id.clone()).await {
        Ok(watch) => Some(watch),
        Err(e) => {
            warn!("The watch state of the user a page is drawn for could not be read: {e}");
            None
        }
    };
    read_library(app, config, viewer, now, watch).await
}

/// [`load_library`] without the viewer's watch state, for a page that draws no card and shows no
/// progress, such as the Finished titles page: it reads one table fewer.
pub(crate) async fn load_library_without_progress(
    app: &AppState,
    config: &crate::config::Config,
    viewer: &UserRecord,
    now: u64,
) -> Result<Library, AppError> {
    read_library(app, config, viewer, now, None).await
}

/// The library as `viewer` sees it at `now`, with `watch` as their watch state.
async fn read_library(
    app: &AppState,
    config: &crate::config::Config,
    viewer: &UserRecord,
    now: u64,
    watch: Option<HashMap<(MediaType, u64), TitleWatch>>,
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
    // What the runs recorded of each title's slots, a movie's or any of a show's episodes': when
    // the earliest slot a search missed is searched again, and whether a try found no IMDB id.
    let mut recorded: HashMap<(MediaType, u64), (Option<u64>, bool)> = HashMap::new();
    for (slot, miss) in store.all_fetch_misses().await {
        let Some(title) = title_of_miss_slot(&slot) else {
            continue;
        };
        let (next_try, no_imdb_id) = recorded.entry(title).or_default();
        if miss.no_imdb_id {
            *no_imdb_id = true;
        } else {
            let at = crate::fetch_pacing::next_try_at(&miss);
            *next_try = Some(next_try.map_or(at, |earlier| earlier.min(at)));
        }
    }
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
        let named = record.is_some() || identified.is_some();
        let (name, year) = match (record, identified) {
            (Some(r), _) => (r.title.clone(), r.year.clone()),
            (None, Some(m)) => (m.title.clone(), m.year.clone()),
            (None, None) => (UNKNOWN_TITLE.to_string(), None),
        };
        let poster = records
            .get(&key)
            .and_then(|r| poster_file(r.poster_path.as_deref()));
        let who = listed.get(&key).map(Vec::as_slice).unwrap_or_default();
        let (next_try, cannot_fetch) = recorded.get(&key).copied().unwrap_or_default();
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
            missed: next_try.is_some(),
            // Only a film names the day: its one slot's miss is its next search. The episode
            // monitor goes on to a show's episodes no search has missed yet, sooner than any of
            // its misses says (fix round 1, P-I1).
            looks_again_on: next_try
                .filter(|at| key.0 == MediaType::Movie && on_a_later_day(*at, now)),
            cannot_fetch,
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
            named,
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
        records,
        viewer: viewer.clone(),
        watch,
        now,
    })
}

impl Library {
    /// The entries, left records and leaving times the cards were built from, read in one go.
    pub fn lists(&self) -> &ListSnapshot {
        &self.lists
    }

    /// The name of `title` as its card gives it: the record's, or else the identified copy's.
    /// `None` when neither gives one, where the card reads "Title not known yet", and for a title
    /// the library does not know.
    pub fn name_of(&self, title: &(MediaType, u64)) -> Option<&str> {
        if let Some(&at) = self.index.get(title) {
            let entry = &self.titles[at];
            return entry.named.then_some(entry.name.as_str());
        }
        self.records
            .get(title)
            .map(|r| r.title.as_str())
            .filter(|name| !name.trim().is_empty())
    }

    /// Whether the library knows `title`: a card is drawn for it, or its record is stored.
    pub fn knows(&self, title: &(MediaType, u64)) -> bool {
        self.index.contains_key(title) || self.records.contains_key(title)
    }

    /// Whether the viewer's watch state was read, so that the cards can say how far they have
    /// got.
    pub fn progress_read(&self) -> bool {
        self.watch.is_some()
    }

    /// How far the viewer has got with `title`, by `record`, from the one read of their watch
    /// state; `None` when it was not read.
    pub fn viewer_progress(
        &self,
        title: &(MediaType, u64),
        record: Option<&TitleRecord>,
    ) -> Option<Progress> {
        let watch = self.watch.as_ref()?;
        Some(progress(title.0.clone(), watch.get(title), record))
    }

    fn card_of(&self, t: &TitleEntry) -> Card {
        let viewer = &self.viewer;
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
        // Only the viewer's own progress, and only on a title they list. When their watch state
        // was not read, a card says neither how far they have got nor what is coming.
        let record = self.records.get(&t.key);
        let (progress, coming) = match self.viewer_progress(&t.key, record) {
            Some(progress) if on_my_list => {
                (Some(progress), coming_text(&t.key.0, record, self.now))
            }
            _ => (None, None),
        };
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
            progress,
            coming,
        }
    }

    /// Every title and unmatched item, sorted by title.
    pub fn cards(&self) -> Vec<Card> {
        let mut cards: Vec<Card> = self.titles.iter().map(|t| self.card_of(t)).collect();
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
            progress: None,
            coming: None,
        }));
        cards.sort_by_cached_key(|c| (c.title.to_lowercase(), c.year.clone(), c.title_ref.clone()));
        cards
    }

    /// One title's card.
    pub fn card(&self, title: (MediaType, u64)) -> Option<Card> {
        self.index
            .get(&title)
            .and_then(|at| self.titles.get(*at))
            .map(|t| self.card_of(t))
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
            CardStatus::Waiting,
            CardStatus::Fetching,
            CardStatus::NotFoundYet { again: None },
            CardStatus::NotFoundYet {
                again: Some(1_700_000_000),
            },
            CardStatus::CannotBeFetched,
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
            looks_again_on: None,
            cannot_fetch: false,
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
        // Finding 37 of the follow-up: a listed title with no copy and no miss waits for DMM's
        // next run; "Fetching" is for one whose copy is coming in.
        assert_eq!(
            with(TitleFacts {
                listed: true,
                in_library: false,
                available: false,
                ..base
            }),
            CardStatus::Waiting
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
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
            CardStatus::NotFoundYet { again: None }
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                in_library: false,
                available: false,
                missed: true,
                looks_again_on: Some(9_000),
                ..base
            }),
            CardStatus::NotFoundYet { again: Some(9_000) }
        );
        // Finding 34 of the follow-up: a listed title with no copy that DMM found it cannot
        // search for, whatever a search of another of its episodes found.
        for missed in [false, true] {
            assert_eq!(
                with(TitleFacts {
                    listed: true,
                    in_library: false,
                    available: false,
                    missed,
                    cannot_fetch: true,
                    ..base
                }),
                CardStatus::CannotBeFetched
            );
        }
        // With a copy, the copy says what DMM is doing.
        assert_eq!(
            with(TitleFacts {
                listed: true,
                available: false,
                cannot_fetch: true,
                ..base
            }),
            CardStatus::Fetching
        );
        // Unlisted, the mark says nothing.
        assert_eq!(
            with(TitleFacts {
                in_library: false,
                available: false,
                cannot_fetch: true,
                ..base
            }),
            CardStatus::NotInLibrary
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
        // A title being fetched, or not found yet, is on a list, and the line says whose, since
        // it is the one line of a card that names who lists the title (finding 4).
        // The title does not fetch, so the line says it is being fetched; the ribbon keeps
        // "Fetching", DMM at work.
        assert_eq!(
            reason_text(&CardStatus::Fetching, &n(&["Sam", "Jo"]), true),
            "On your list and Jo's, being fetched"
        );
        assert_eq!(
            reason_text(&CardStatus::Fetching, &n(&["Jo"]), false),
            "On Jo's list, being fetched"
        );
        let missed = CardStatus::NotFoundYet { again: None };
        assert_eq!(
            reason_text(&missed, &n(&["Sam"]), true),
            "On your list, not found yet. DMM keeps looking."
        );
        assert_eq!(
            reason_text(&missed, &n(&["Alex", "Jo"]), false),
            "On Alex's and Jo's lists, not found yet. DMM keeps looking."
        );
        // With no name to give, the line says only that.
        assert_eq!(
            reason_text(&CardStatus::Fetching, &[], false),
            "Being fetched"
        );
        assert_eq!(
            reason_text(&missed, &[], false),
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

    /// Findings 34 and 37 of the follow-up: the line of each state of a listed title, with the
    /// names in every form a card gives them, and with no name to give.
    #[test]
    fn the_lines_of_a_listed_titles_states_name_whose_list_it_is_on() {
        let n = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let on = 1_765_000_000;
        let day = short_date(on);
        for (status, then) in [
            (CardStatus::Waiting, "waiting to be fetched".to_string()),
            (CardStatus::Fetching, "being fetched".to_string()),
            (
                CardStatus::NotFoundYet { again: None },
                "not found yet. DMM keeps looking.".to_string(),
            ),
            (
                CardStatus::NotFoundYet { again: Some(on) },
                format!("not found yet. DMM looks again on {day}."),
            ),
            (
                CardStatus::CannotBeFetched,
                "cannot be fetched: its details are incomplete".to_string(),
            ),
        ] {
            for (names, yours, who) in [
                (n(&["Sam"]), true, "On your list"),
                (n(&["Sam", "Jo"]), true, "On your list and Jo's"),
                (
                    n(&["Sam", "Jo", "Alex"]),
                    true,
                    "On your list, Jo's and Alex's",
                ),
                (n(&["Alex"]), false, "On Alex's list"),
                (n(&["Alex", "Jo"]), false, "On Alex's and Jo's lists"),
            ] {
                assert_eq!(
                    reason_text(&status, &names, yours),
                    format!("{who}, {then}"),
                    "{status:?} {names:?}"
                );
            }
            let mut alone = then.clone();
            alone[..1].make_ascii_uppercase();
            assert_eq!(reason_text(&status, &[], false), alone, "{status:?}");
        }
        assert_eq!(
            reason_text(&CardStatus::CannotBeFetched, &[], false),
            "Cannot be fetched: its details are incomplete"
        );
        assert_eq!(
            reason_text(&CardStatus::Waiting, &n(&["Sam"]), true),
            "On your list, waiting to be fetched"
        );
    }

    /// Finding 37 of the follow-up: a day after today, by the clock the cards write dates by, is a
    /// later day; today, a day gone and a time that cannot be told are not.
    #[test]
    fn a_later_day_is_one_after_today_by_the_cards_clock() {
        let now = 1_765_022_400;
        assert!(on_a_later_day(now + 6 * 86_400, now));
        assert!(!on_a_later_day(now, now));
        assert!(!on_a_later_day(now - 3 * 86_400, now));
        assert!(!on_a_later_day(u64::MAX, now));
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

    // ── progress and what is coming ─────────────────────────────────────────

    use crate::tmdb_client::{LastSeason, NextEpisode, ShowStatus};
    use crate::watch_state::ItemWatch;

    /// A watch state with each of `items` played to the end.
    fn watched(items: &[(u32, u32)]) -> TitleWatch {
        let mut w = TitleWatch::default();
        for (season, episode) in items {
            w.apply(ItemWatch {
                season: *season,
                episode: *episode,
                played: true,
                position_secs: 0,
                last_played_at: Some(1_000),
            });
        }
        w
    }

    /// `done` played to the end, and `stopped` stopped ten minutes in.
    fn paused(done: &[(u32, u32)], stopped: (u32, u32)) -> TitleWatch {
        let mut w = watched(done);
        w.apply(ItemWatch {
            season: stopped.0,
            episode: stopped.1,
            played: false,
            position_secs: 600,
            last_played_at: Some(1_000),
        });
        w
    }

    /// The first `n` episodes of season 1, watched.
    fn first(n: u32) -> TitleWatch {
        watched(&(1..=n).map(|e| (1, e)).collect::<Vec<_>>())
    }

    /// A show's record: `episodes` regular episodes listed, `aired` of them aired.
    fn show(status: Option<ShowStatus>, episodes: Option<u32>, aired: Option<u32>) -> TitleRecord {
        TitleRecord {
            title: "Show".into(),
            status,
            episode_count: episodes,
            aired_episode_count: aired,
            ..Default::default()
        }
    }

    /// Which group of My watchlist a title is in comes from the same facts as its progress line,
    /// in one function, so the two never disagree (finding 16).
    #[test]
    fn a_titles_group_comes_from_the_facts_its_progress_line_gives() {
        let mut partway = TitleWatch::default();
        partway.apply(ItemWatch {
            season: 0,
            episode: 0,
            played: false,
            position_secs: 600,
            last_played_at: Some(1_000),
        });
        let running = Some(ShowStatus::Returning);
        let ended = Some(ShowStatus::Ended);
        use Stage::*;
        /// A title's type, its watch state and record, and the group and line they give.
        type Case = (
            MediaType,
            Option<TitleWatch>,
            Option<TitleRecord>,
            Stage,
            &'static str,
        );
        let cases: Vec<Case> = vec![
            // A film: nothing watched, partway through, or watched.
            (MediaType::Movie, None, None, NotStarted, "Not started"),
            (
                MediaType::Movie,
                Some(partway),
                None,
                Continuing,
                "Partway through",
            ),
            (
                MediaType::Movie,
                Some(watched(&[(0, 0)])),
                None,
                Watched,
                "Watched",
            ),
            // A show with nothing aired, and one with only a special watched.
            (
                MediaType::Show,
                None,
                Some(show(running, Some(8), Some(0))),
                NotStarted,
                "Not started",
            ),
            (
                MediaType::Show,
                Some(watched(&[(0, 1)])),
                Some(show(running, Some(8), Some(4))),
                NotStarted,
                "Not started",
            ),
            // A show stopped partway through a regular episode, none finished, is under way; one
            // stopped in a special only is not; one stopped in an episode beside others finished
            // keeps its count (finding P-I1 of round 1).
            (
                MediaType::Show,
                Some(paused(&[], (1, 1))),
                Some(show(running, Some(8), Some(4))),
                Continuing,
                "Partway through an episode",
            ),
            (
                MediaType::Show,
                Some(paused(&[], (1, 1))),
                None,
                Continuing,
                "Partway through an episode",
            ),
            (
                MediaType::Show,
                Some(paused(&[], (0, 1))),
                Some(show(running, Some(8), Some(4))),
                NotStarted,
                "Not started",
            ),
            (
                MediaType::Show,
                Some(paused(&[(1, 1), (1, 2)], (1, 3))),
                Some(show(running, Some(8), Some(4))),
                Continuing,
                "2 of 4 watched",
            ),
            // An aired episode watched and one not, running or ended.
            (
                MediaType::Show,
                Some(first(3)),
                Some(show(running, Some(16), Some(12))),
                Continuing,
                "3 of 12 watched",
            ),
            (
                MediaType::Show,
                Some(first(3)),
                Some(show(ended, Some(10), Some(10))),
                Continuing,
                "3 of 10 watched",
            ),
            // Every aired episode of a show that has not ended, whatever TMDB says of it otherwise.
            (
                MediaType::Show,
                Some(first(12)),
                Some(show(running, Some(16), Some(12))),
                UpToDate,
                "12 of 12 watched",
            ),
            (
                MediaType::Show,
                Some(first(12)),
                Some(show(Some(ShowStatus::Other), Some(16), Some(12))),
                UpToDate,
                "12 of 12 watched",
            ),
            (
                MediaType::Show,
                Some(first(12)),
                Some(show(None, Some(16), Some(12))),
                UpToDate,
                "12 of 12 watched",
            ),
            // Every episode of a show that has ended, and every one that aired before it ended.
            (
                MediaType::Show,
                Some(first(10)),
                Some(show(ended, Some(10), Some(10))),
                Watched,
                "10 of 10 watched",
            ),
            (
                MediaType::Show,
                Some(first(8)),
                Some(show(ended, Some(10), Some(8))),
                Watched,
                "8 of 8 watched",
            ),
            // No count of aired episodes: anything watched is under way, out of the episodes
            // TMDB lists when the record gives that count...
            (
                MediaType::Show,
                Some(first(3)),
                Some(show(running, Some(14), None)),
                Continuing,
                "3 of 14 watched",
            ),
            (
                MediaType::Show,
                Some(first(1)),
                Some(show(running, None, None)),
                Continuing,
                "1 watched",
            ),
            (
                MediaType::Show,
                Some(first(1)),
                Some(show(running, Some(8), Some(0))),
                Continuing,
                "1 watched",
            ),
            (
                MediaType::Show,
                Some(first(1)),
                None,
                Continuing,
                "1 watched",
            ),
            // ...but every episode TMDB lists, watched, is every one that has aired.
            (
                MediaType::Show,
                Some(first(14)),
                Some(show(running, Some(14), None)),
                UpToDate,
                "14 of 14 watched",
            ),
            (
                MediaType::Show,
                Some(first(14)),
                Some(show(ended, Some(14), None)),
                Watched,
                "14 of 14 watched",
            ),
        ];
        for (media_type, watch, record, stage, text) in cases {
            let p = progress(media_type.clone(), watch.as_ref(), record.as_ref());
            assert_eq!(
                (p.stage, p.text.as_str()),
                (stage, text),
                "{media_type:?} {record:?}"
            );
            assert_eq!(
                progress_text(media_type, watch.as_ref(), record.as_ref()),
                text
            );
        }
    }

    #[test]
    fn the_groups_are_in_order_under_plain_headings() {
        let headings: Vec<&str> = Stage::IN_ORDER.iter().map(|s| s.heading()).collect();
        assert_eq!(
            headings,
            ["Continue watching", "Not started", "Up to date", "Watched"]
        );
        for heading in headings {
            crate::ui::html::wording::assert_wording(heading);
        }
    }

    /// Noon UTC on a day of 2026.
    fn noon(month: u32, day: u32) -> u64 {
        chrono::NaiveDate::from_ymd_opt(2026, month, day)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp() as u64
    }

    /// What a card says is coming of a show, in the words of the lines under a title's name: the
    /// season that is coming and when, else the next episode and its day. A film, an ended show and
    /// a show with nothing known to come have no such line (finding 17).
    #[test]
    fn a_shows_card_says_what_is_coming_in_the_words_of_its_page() {
        let now = noon(11, 30);
        let next = |season, episode, air_date: &str| {
            Some(NextEpisode {
                season,
                episode,
                air_date: air_date.into(),
            })
        };
        let last = |season, more_to_air, next_season_listed| {
            Some(LastSeason {
                season,
                more_to_air,
                next_season_listed,
            })
        };
        let rec = |status, last_season, next_episode| TitleRecord {
            status,
            last_season,
            next_episode,
            ..show(None, Some(16), Some(8))
        };
        let running = Some(ShowStatus::Returning);
        for (record, says) in [
            (
                rec(running, last(1, true, false), next(1, 5, "2026-12-03")),
                Some("S01E05 airs on 3 Dec 2026"),
            ),
            (
                rec(running, last(1, true, false), next(1, 5, "2026-11-30")),
                Some("S01E05 airs today"),
            ),
            (
                rec(running, last(1, true, false), next(1, 5, "2026-11-29")),
                None,
            ),
            (
                rec(running, last(1, false, true), next(2, 1, "2027-01-14")),
                Some("Season 2 coming on 14 Jan 2027"),
            ),
            (
                rec(running, last(1, false, true), next(2, 1, "2026-11-30")),
                Some("Season 2 starts today"),
            ),
            (
                rec(running, last(1, false, true), None),
                Some("Season 2 coming soon"),
            ),
            (rec(running, last(1, true, false), None), None),
            // A show TMDB lists as planned names its next episode too, as its page does.
            (
                rec(Some(ShowStatus::Other), None, next(1, 1, "2026-12-03")),
                Some("S01E01 airs on 3 Dec 2026"),
            ),
            (
                rec(
                    Some(ShowStatus::Ended),
                    last(1, false, true),
                    next(2, 1, "2027-01-14"),
                ),
                None,
            ),
        ] {
            assert_eq!(
                coming_text(&MediaType::Show, Some(&record), now).as_deref(),
                says,
                "{record:?}"
            );
        }
        let film = rec(running, last(1, true, false), next(1, 5, "2026-12-03"));
        assert_eq!(coming_text(&MediaType::Movie, Some(&film), now), None);
        assert_eq!(coming_text(&MediaType::Show, None, now), None);
    }

    /// A card carries its viewer's progress, and for a show that has not ended what is coming,
    /// only when the viewer lists the title: never another person's (finding 17). When the viewer's
    /// watch state cannot be read, no card carries either (finding P-M2 of round 1).
    #[tokio::test]
    async fn a_card_carries_the_viewers_progress_only_for_a_title_they_list() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let jo = person(&l.store, "Jo").await;
        let alex = person(&l.store, "Alex").await;
        let now = noon(11, 30);
        // A running show Sam and Jo list: Sam has watched 3 of its 8 aired episodes, Jo none, and
        // Alex, who does not list it, all 8.
        let running = TitleRecord {
            title: "Bravo".into(),
            next_episode: Some(NextEpisode {
                season: 1,
                episode: 9,
                air_date: "2026-12-03".into(),
            }),
            ..show(Some(ShowStatus::Returning), Some(10), Some(8))
        };
        l.store
            .put_title(MediaType::Show, 1, running)
            .await
            .unwrap();
        hold(&l.store, MediaType::Show, 1).await;
        list(&l.store, &sam, MediaType::Show, 1, false).await;
        list(&l.store, &jo, MediaType::Show, 1, false).await;
        let watch = |user: &UserRecord, media_type: MediaType, id: u64, items: Vec<(u32, u32)>| {
            let store = l.store.clone();
            let user = user.id.clone();
            async move {
                let updates = items
                    .into_iter()
                    .map(|(season, episode)| crate::watch_state::WatchUpdate {
                        media_type: media_type.clone(),
                        tmdb_id: id,
                        item: ItemWatch {
                            season,
                            episode,
                            played: true,
                            position_secs: 0,
                            last_played_at: Some(1_000),
                        },
                    })
                    .collect();
                store.merge_watch(user, updates).await.unwrap();
            }
        };
        watch(&sam, MediaType::Show, 1, (1..=3).map(|e| (1, e)).collect()).await;
        watch(&alex, MediaType::Show, 1, (1..=8).map(|e| (1, e)).collect()).await;
        // A film Sam lists and has watched; an ended show Sam lists.
        hold(&l.store, MediaType::Movie, 2).await;
        list(&l.store, &sam, MediaType::Movie, 2, false).await;
        watch(&sam, MediaType::Movie, 2, vec![(0, 0)]).await;
        l.store
            .put_title(
                MediaType::Show,
                3,
                show(Some(ShowStatus::Ended), Some(2), Some(2)),
            )
            .await
            .unwrap();
        list(&l.store, &sam, MediaType::Show, 3, false).await;

        let config = l.app.config.get();
        let as_sam = load_library(&l.app, &config, &sam, now).await.unwrap();
        let card = |library: &Library, media_type: MediaType, id: u64| {
            let c = library.card((media_type, id)).unwrap();
            (c.progress.map(|p| p.text), c.coming)
        };
        assert_eq!(
            card(&as_sam, MediaType::Show, 1),
            (
                Some("3 of 8 watched".to_string()),
                Some("S01E09 airs on 3 Dec 2026".to_string())
            )
        );
        assert_eq!(
            card(&as_sam, MediaType::Movie, 2),
            (Some("Watched".to_string()), None)
        );
        assert_eq!(
            card(&as_sam, MediaType::Show, 3),
            (Some("Not started".to_string()), None)
        );
        assert_eq!(
            as_sam
                .cards()
                .iter()
                .filter(|c| c.progress.is_some())
                .count(),
            3
        );
        let as_jo = load_library(&l.app, &config, &jo, now).await.unwrap();
        assert_eq!(
            card(&as_jo, MediaType::Show, 1),
            (
                Some("Not started".to_string()),
                Some("S01E09 airs on 3 Dec 2026".to_string())
            )
        );
        assert_eq!(card(&as_jo, MediaType::Movie, 2), (None, None));
        let as_alex = load_library(&l.app, &config, &alex, now).await.unwrap();
        assert_eq!(card(&as_alex, MediaType::Show, 1), (None, None));
        // Sam's progress was read, so the library says it can give it.
        assert!(as_sam.progress_read());
        assert_eq!(
            as_sam
                .viewer_progress(&(MediaType::Movie, 2), None)
                .map(|p| p.text),
            Some("Watched".to_string())
        );

        // When Sam's watch state cannot be read, no card says anything of Sam's progress, or of
        // what is coming, and the library says so, so a page can say it (finding P-M2 of round 1).
        l.store
            .put_raw_watch_row(&sam.id, MediaType::Movie, 9, b"from a later build");
        let unread = load_library(&l.app, &config, &sam, now).await.unwrap();
        assert!(!unread.progress_read());
        for (media_type, id) in [
            (MediaType::Show, 1),
            (MediaType::Movie, 2),
            (MediaType::Show, 3),
        ] {
            assert_eq!(card(&unread, media_type.clone(), id), (None, None), "{id}");
            assert!(unread.card((media_type, id)).unwrap().on_my_list);
        }
        assert_eq!(unread.viewer_progress(&(MediaType::Movie, 2), None), None);
        // Jo's state is read on its own, and is not touched by Sam's row.
        let as_jo = load_library(&l.app, &config, &jo, now).await.unwrap();
        assert!(as_jo.progress_read());
    }

    use super::test_support::*;
    use crate::store::{movie_slot, ListTable};
    use crate::vfs::MediaMetadata;

    /// The library as `viewer` sees it now.
    async fn library_for(l: &Lib, viewer: &UserRecord) -> Library {
        load_library(&l.app, &l.app.config.get(), viewer, crate::now_unix_secs())
            .await
            .unwrap()
    }

    fn by_id(cards: &[Card], id: u64) -> &Card {
        cards
            .iter()
            .find(|c| c.title_ref.as_ref().is_some_and(|(_, i)| *i == id))
            .unwrap_or_else(|| panic!("no card for {id}"))
    }

    /// Round 2: a listed title with no copy yet waits for DMM's next run, and only one whose copy
    /// is still coming in is being fetched. The card tells them apart by whether the library holds
    /// a copy, with no read of its own. Finding 37 of the follow-up: each has a status of its own,
    /// "Waiting" and "Fetching", so the ribbon says what the line says.
    #[tokio::test]
    async fn a_listed_title_with_no_copy_waits_and_one_with_a_copy_coming_is_being_fetched() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        list(&l.store, &sam, MediaType::Movie, 2, false).await;
        l.store
            .put_owned(hash(6), record(MediaType::Movie, 6, OwnedStatus::Pending))
            .await
            .unwrap();
        list(&l.store, &sam, MediaType::Movie, 6, false).await;
        let cards = library_for(&l, &sam).await.cards();
        let (waiting, coming) = (by_id(&cards, 2), by_id(&cards, 6));
        assert_eq!(waiting.status, CardStatus::Waiting);
        assert_eq!(waiting.reason, "On your list, waiting to be fetched");
        assert_eq!(coming.status, CardStatus::Fetching);
        assert_eq!(coming.reason, "On your list, being fetched");
    }

    /// Findings 34 and 37 of the follow-up: what the runs recorded of a listed title's slots gives
    /// its state. A try that found no IMDB id makes a title with no copy "Cannot be fetched",
    /// even beside a search of another episode that found nothing, and says so to whoever lists
    /// it; with a copy coming in, the copy says what DMM is doing. A film a search did not find
    /// says the day DMM looks again when that is after today, and "DMM keeps looking." when the
    /// try is due today or was due before; a show always says "DMM keeps looking." (fix round 1,
    /// P-I1).
    #[tokio::test]
    async fn a_listed_titles_state_comes_from_its_copies_and_what_its_runs_recorded() {
        use crate::store::{episode_slot, movie_slot};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let jo = person(&l.store, "Jo").await;
        let now = noon(12, 6);
        let day = 86_400;
        let s = &l.store;
        // 1: no IMDB id, Sam's.
        list(s, &sam, MediaType::Movie, 1, false).await;
        s.record_no_imdb_id(movie_slot(1), now - day).await.unwrap();
        // 2: a show of Jo's, one episode with no IMDB id and another a search missed.
        list(s, &jo, MediaType::Show, 2, false).await;
        s.record_no_imdb_id(episode_slot(2, 1, 2), now - day)
            .await
            .unwrap();
        s.record_fetch_miss(episode_slot(2, 1, 1), now - day)
            .await
            .unwrap();
        // 3: a pending copy coming in, and a mark from before it.
        list(s, &sam, MediaType::Movie, 3, false).await;
        s.put_owned(hash(3), record(MediaType::Movie, 3, OwnedStatus::Pending))
            .await
            .unwrap();
        s.record_no_imdb_id(movie_slot(3), now - day).await.unwrap();
        // 4: missed twice, the last a day ago, so searched again in six days.
        list(s, &sam, MediaType::Movie, 4, false).await;
        for at in [now - 3 * day, now - day] {
            s.record_fetch_miss(movie_slot(4), at).await.unwrap();
        }
        // 5: missed once a day ago, so due now; 6, due three days ago.
        list(s, &sam, MediaType::Movie, 5, false).await;
        s.record_fetch_miss(movie_slot(5), now - day).await.unwrap();
        list(s, &sam, MediaType::Movie, 6, false).await;
        s.record_fetch_miss(movie_slot(6), now - 4 * day)
            .await
            .unwrap();
        // 7: a show whose episodes are searched again in six days and in three.
        list(s, &sam, MediaType::Show, 7, false).await;
        for at in [now - 3 * day, now - day] {
            s.record_fetch_miss(episode_slot(7, 1, 1), at)
                .await
                .unwrap();
        }
        for at in [now - 6 * day, now - 4 * day] {
            s.record_fetch_miss(episode_slot(7, 1, 2), at)
                .await
                .unwrap();
        }

        let config = l.app.config.get();
        let library = load_library(&l.app, &config, &sam, now).await.unwrap();
        let card = |media_type: MediaType, id: u64| library.card((media_type, id)).unwrap();
        let cannot = card(MediaType::Movie, 1);
        assert_eq!(cannot.status, CardStatus::CannotBeFetched);
        assert_eq!(
            cannot.reason,
            "On your list, cannot be fetched: its details are incomplete"
        );
        let show = card(MediaType::Show, 2);
        assert_eq!(show.status, CardStatus::CannotBeFetched);
        assert_eq!(
            show.reason,
            "On Jo's list, cannot be fetched: its details are incomplete"
        );
        let coming = card(MediaType::Movie, 3);
        assert_eq!(coming.status, CardStatus::Fetching);
        assert_eq!(coming.reason, "On your list, being fetched");
        let again = card(MediaType::Movie, 4);
        assert_eq!(
            again.status,
            CardStatus::NotFoundYet {
                again: Some(now + 6 * day)
            }
        );
        assert_eq!(
            again.reason,
            format!(
                "On your list, not found yet. DMM looks again on {}.",
                short_date(now + 6 * day)
            )
        );
        for id in [5, 6] {
            let due = card(MediaType::Movie, id);
            assert_eq!(due.status, CardStatus::NotFoundYet { again: None }, "{id}");
            assert_eq!(
                due.reason, "On your list, not found yet. DMM keeps looking.",
                "{id}"
            );
        }
        // Fix round 1, P-I1: a show names no day, though both of its missed episodes are searched
        // again on later days, since the monitor goes on to the episodes no search has missed
        // yet, sooner than any miss says.
        let show = card(MediaType::Show, 7);
        assert_eq!(show.status, CardStatus::NotFoundYet { again: None });
        assert_eq!(
            show.reason,
            "On your list, not found yet. DMM keeps looking."
        );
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

        let library = library_for(&l, &sam).await;
        let cards = library.cards();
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
        assert_eq!(bravo.status, CardStatus::Waiting);
        assert!(bravo.on_my_list);
        assert_eq!(bravo.lister_names, ["Sam"]);
        // Listed with no copy yet: nothing is being fetched, the title waits for DMM's next run.
        assert_eq!(bravo.reason, "On your list, waiting to be fetched");
        let unmatched = cards.iter().find(|c| c.title_ref.is_none()).unwrap();
        assert_eq!(unmatched.status, CardStatus::Unmatched);
        assert_eq!(unmatched.title, "Some Unknown Thing");
        assert_eq!(by_id(&cards, 3).year.as_deref(), Some("2001"));
        assert!(library.card((MediaType::Movie, 2)).is_some());
        assert!(library.card((MediaType::Movie, 404)).is_none());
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

        let cards = library_for(&l, &sam).await.cards();
        assert_eq!(by_id(&cards, 1).status, CardStatus::Fetching);
        // Missed at 50, long ago: their next searches were due before today.
        let missed = CardStatus::NotFoundYet { again: None };
        assert_eq!(by_id(&cards, 2).status, missed);
        assert_eq!(by_id(&cards, 3).status, missed);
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

        let cards = library_for(&l, &sam).await.cards();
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

        let cards = library_for(&l, &sam).await.cards();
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
        let mine = library_for(&l, &sam)
            .await
            .card((MediaType::Movie, 1))
            .unwrap();
        assert_eq!(mine.lister_names, ["Sam", "Jo"]);
        assert_eq!(mine.reason, "On your list and Jo's");
        assert!(mine.on_my_list);
        let theirs = library_for(&l, &alex)
            .await
            .card((MediaType::Movie, 1))
            .unwrap();
        assert_eq!(theirs.lister_names, ["Jo", "Sam"]);
        assert_eq!(theirs.reason, "On Jo's and Sam's lists");
        assert!(!theirs.on_my_list);
    }

    #[tokio::test]
    async fn an_unreadable_lists_table_fails_the_load_instead_of_showing_every_title_unlisted() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        hold(&l.store, MediaType::Movie, 1).await;
        l.store.put_undecodable_list_row(ListTable::Entries);
        let config = l.app.config.get();
        assert!(load_library(&l.app, &config, &sam, crate::now_unix_secs())
            .await
            .is_err());
    }
}
