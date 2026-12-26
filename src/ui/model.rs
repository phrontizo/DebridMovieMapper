//! What the library pages show: each title's status, the sentence that gives its reason, the
//! viewer's progress and what is coming of a show, and the cards built from the library, the lists,
//! the users and the viewer's watch state.

use crate::app_state::AppState;
use crate::error::AppError;
use crate::keeping::{self, StaysWith, TitleKey};
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::store::{episode_of_slot, title_of_miss_slot, ListSnapshot, OwnedStatus, Store};
use crate::tasks::media_type_of;
use crate::titles::TitleRecord;
use crate::tmdb_client::{NextEpisode, ShowStatus};
use crate::torrents::{Placement, TitleCopy, TorrentRecord};
use crate::unfinished::Shown;
use crate::users::UserRecord;
use crate::vfs::MediaType;
use crate::wanted::is_regular_episode;
use crate::watch_state::{TitleWatch, MOVIE_ITEM};
use crate::watchlist::ListEntry;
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
    /// A listed title with a copy on its way and none available.
    Fetching,
    /// A listed title with no available copy whose search found nothing. `again` is the time DMM
    /// searches again for a film, when that falls on a later day than the page's, and `None` for
    /// a show ([`TitleFacts::looks_again_on`]).
    NotFoundYet {
        again: Option<u64>,
    },
    /// A listed title with no copy that a run found has no IMDB id, or whose record says TMDB
    /// gives it none while no run has tried it, so DMM cannot search for it: its details are
    /// incomplete.
    CannotBeFetched,
    /// A title on no list that stays because a set that holds it holds a kept title (rules 24
    /// and 57, [`keeping::stays_with`]). Its card names that title when it is the set's only kept
    /// one ([`Card::set_with`]).
    InASet(StaysWith),
    /// A title on no list whose copy is in a set DMM could not split, which DMM never removes
    /// (ruling 23 of the plan, [`keeping::stays_in_an_unsplit_set`]).
    InAnUnsplitSet,
    Unmatched,
    /// A copy that holds no title because a person said each of its video files is not a film or
    /// an episode (rule 34 of the re-match design).
    SetAside,
    NotInLibrary,
}

/// Where one copy of a title stands, as the pages count it (rules 7 and 8 of the
/// watchlist-fetch-states design).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyStanding {
    /// One to watch: settled, among the stored details, and shown complete by the last listing.
    Available,
    /// Coming in: its record is `Pending`, or the last listing showed its torrent not complete.
    OnItsWay,
    /// In the account with its files lost, so it neither plays nor comes in.
    Lost,
    /// None of these: a settled copy whose torrent has left the account.
    Gone,
}

impl CopyStanding {
    /// Whether the copy plays or is coming in. Any other counts for nothing in its title's state
    /// (rule 8).
    pub(crate) fn counts(self) -> bool {
        matches!(self, CopyStanding::Available | CopyStanding::OnItsWay)
    }
}

/// The standing of a copy whose record is `status`, whose torrent is among the stored details
/// when `in_details`, and which the last listing the scan noted showed as `shown`. A copy whose
/// files are lost is lost whatever its record says, one that is `Pending` or unfinished is on its
/// way (rule 8), a `Verified` one among the stored details is available, and any other is gone. A
/// title's page asks it of each copy's line too, so the line and the card agree.
pub(crate) fn copy_standing(status: OwnedStatus, in_details: bool, shown: Shown) -> CopyStanding {
    match shown {
        Shown::Lost => CopyStanding::Lost,
        Shown::Unfinished => CopyStanding::OnItsWay,
        Shown::Whole if status == OwnedStatus::Pending => CopyStanding::OnItsWay,
        Shown::Whole if in_details => CopyStanding::Available,
        Shown::Whole => CopyStanding::Gone,
    }
}

/// Those of `episodes` of the show `show` that the episode monitor would fetch were no copy to
/// supply them, by the rule it fetches by (`wanted::reconcile_title`), for the users whose
/// `entries` list the show: never a special, and not an episode every lister has watched unless one
/// of them keeps the show forever, since the library owned it. A show nobody lists yet is fetched
/// for once it goes on the designated user's list, so its episodes count as fetched. A read of the
/// plays that fails is an `Err`.
pub(crate) async fn episodes_fetched_again(
    store: &Store,
    entries: &[ListEntry],
    show: u64,
    episodes: &[(u32, u32)],
) -> Result<Vec<(u32, u32)>, AppError> {
    let mut listers = Vec::new();
    for entry in entries
        .iter()
        .filter(|e| e.media_type == MediaType::Show && e.tmdb_id == show)
    {
        let watched = store
            .try_watch_of_titles(entry.user_id.clone(), vec![(MediaType::Show, show)])
            .await?
            .get(&(MediaType::Show, show))
            .map(|w| w.watched(entry.counts_from))
            .unwrap_or_default();
        listers.push(crate::wanted::Lister {
            user_id: entry.user_id.clone(),
            watched_episodes: watched,
            keep_forever: entry.keep_forever,
            ui_added_at: None,
        });
    }
    if listers.is_empty() {
        let regular = episodes.iter().copied().filter(is_regular_episode);
        return Ok(regular.collect());
    }
    let view = crate::wanted::TitleView {
        tmdb_id: show,
        media_type: MediaType::Show,
        listers,
        owned: Some(crate::wanted::Owned {
            available: true,
            owned_episodes: episodes.to_vec(),
            covered_episodes: Vec::new(),
        }),
        aired_episodes: episodes.to_vec(),
    };
    let fetched = crate::wanted::reconcile_title(&view).into_iter();
    let fetched = fetched.filter_map(|action| match action {
        crate::wanted::Action::AcquireEpisode {
            season, episode, ..
        } => Some((season, episode)),
        crate::wanted::Action::AcquireMovie { .. } => None,
    });
    Ok(fetched.collect())
}

/// What is known about one title, enough to decide its status.
pub(crate) struct TitleFacts {
    pub listed: bool,
    pub kept: bool,
    /// One of its copies is available or on its way: a copy whose torrent has left the account, or
    /// whose files the debrid service has lost, counts for nothing ([`CopyStanding::counts`]).
    pub in_library: bool,
    /// One of its copies is available ([`CopyStanding::Available`]).
    pub available: bool,
    pub leaving_since: Option<u64>,
    /// The set that keeps the title, when it is on no list and stays because of one.
    pub stays_with: Option<StaysWith>,
    /// The title is on no list and stays because its copy is in a set DMM could not split.
    pub in_an_unsplit_set: bool,
    /// A search of the title's slot, or of one of a show's, found nothing.
    pub missed: bool,
    /// When DMM next searches for a film a search missed, when that falls on a later day than the
    /// page's ([`on_a_later_day`]); `None` on the day itself, when it cannot be told, with no
    /// miss, and for a show, whose episode monitor can search an episode no search has missed yet
    /// sooner than any of its misses says.
    pub looks_again_on: Option<u64>,
    /// A run found that the title has no IMDB id, neither stored nor at TMDB nor at Cinemeta, and
    /// marked one of its slots, which no search has ended since
    /// (`fetch_pacing::FetchMiss::no_imdb_id`); or no run has tried it, none of its slots holds a
    /// miss or a mark, no copy of it gives an IMDB id, and its record says TMDB gives it none
    /// (`titles::says_no_imdb_id`).
    pub cannot_fetch: bool,
    /// An admin's pick of the title, or of one of a show's episodes, is on its way: recorded and
    /// neither swapped in nor failed (decision 22 of the releases design).
    pub pick_on_its_way: bool,
}

/// The status of a title, the first rule that matches: a set DMM could not split keeps an unlisted
/// title (ruling 23), then a set that holds a kept title keeps one (rule 57), then a leaving time,
/// then a title not in the library, then a title held whose pick is on its way, which is fetching,
/// then a listed title with no available copy (one with no copy
/// that DMM cannot fetch, then one a search missed, then one with no copy, then one whose copy is
/// coming in), then a kept or an ordinary listed title. The set DMM could not split comes first
/// because it keeps the title for good, and the other set only while a title of it is kept.
pub(crate) fn status_of(f: &TitleFacts, removal_delay_secs: u64) -> CardStatus {
    if !f.listed {
        if f.in_an_unsplit_set {
            return CardStatus::InAnUnsplitSet;
        }
        if let Some(set) = &f.stays_with {
            return CardStatus::InASet(set.clone());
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
    // An admin's pick on its way is DMM at work on a title the library holds, as a copy coming in
    // is (decision 22 of the releases design).
    if f.pick_on_its_way && f.in_library {
        return CardStatus::Fetching;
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
    in_a_sentence(&owned)
}

/// `words` as a sentence lists them: "A", "A and B" or "A, B and C".
pub(crate) fn in_a_sentence(words: &[String]) -> String {
    match words.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// Who lists a title, as a sentence. With `viewer_is_lister`, the first of `lister_names` is the
/// viewer and is written as "your list": "On your list", "On your list and Jo's", and with two
/// others or more "On your list and on James's and Jo's", which parses with any number of them
/// (finding 39 of the follow-up).
fn who_lists(lister_names: &[String], viewer_is_lister: bool) -> String {
    if viewer_is_lister {
        let others = lister_names.get(1..).unwrap_or_default();
        return match others {
            [] => "On your list".to_string(),
            [_] => format!("On your list and {}", possessives(others)),
            _ => format!("On your list and on {}", possessives(others)),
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
/// [`listed_state_words`]. A title a set keeps is said by the set's size, since no title's name
/// is given here; its card names the set's one kept title (`Library::card_of`).
pub(crate) fn reason_text(
    status: &CardStatus,
    lister_names: &[String],
    viewer_is_lister: bool,
) -> String {
    if let Some(then) = listed_state_words(status) {
        return whose_then(lister_names, viewer_is_lister, &then);
    }
    match status {
        CardStatus::Leaving { on } => format!("Leaving on {}", short_date(*on)),
        CardStatus::InASet(set) => in_a_set_line(set, None),
        CardStatus::InAnUnsplitSet => UNSPLIT_SET_LINE.to_string(),
        CardStatus::Unmatched => "Unmatched: DMM could not identify this".to_string(),
        CardStatus::SetAside => {
            "Set aside: someone said this is not a film or an episode".to_string()
        }
        CardStatus::NotInLibrary => "Not in the library".to_string(),
        // A plain listed title says whose list it is on; the states of a listed title are said
        // above.
        CardStatus::Listed
        | CardStatus::Kept
        | CardStatus::Waiting
        | CardStatus::Fetching
        | CardStatus::NotFoundYet { .. }
        | CardStatus::CannotBeFetched => who_lists(lister_names, viewer_is_lister),
    }
}

/// What a page calls a torrent of `titles` titles: "a set of 24 films", or "a set of 3 titles"
/// when it holds a show (ruling 10 of the plan). A page never says "torrent".
pub(crate) fn a_set_of(titles: usize, all_films: bool) -> String {
    let kind = if all_films { "films" } else { "titles" };
    format!("a set of {titles} {kind}")
}

/// A card's line for a title on no list that `set` keeps (rule 57): "In a set with Quantum of
/// Solace, so it stays", `with` naming the set's one kept title, or, when it is not given, "In a
/// set of 24 films, so it stays".
pub(crate) fn in_a_set_line(set: &StaysWith, with: Option<&str>) -> String {
    match with {
        Some(name) => format!("In a set with {name}, so it stays"),
        None => format!(
            "In {}, so it stays",
            a_set_of(set.titles_in_set, set.all_films)
        ),
    }
}

/// The sentence of a title's page and of My watchlist for a title on no list that `set` keeps
/// (rule 57 and ruling 28 of the plan): "It is on no list, but stays: it is part of a set with
/// Quantum of Solace, and leaves when the set does.", `with` naming the set's one kept title, or,
/// when it is not given, "… a set of 24 films, and leaves when the set does." The set can go before
/// its kept titles leave their lists: dedup removes it once DMM holds a copy at least as good of
/// each of them elsewhere, as an upgrade of one brings about.
pub(crate) fn in_a_set_sentence(set: &StaysWith, with: Option<&str>) -> String {
    let part_of = match with {
        Some(name) => format!("a set with {name}"),
        None => a_set_of(set.titles_in_set, set.all_films),
    };
    format!("It is on no list, but stays: it is part of {part_of}, and leaves when the set does.")
}

/// A card's line for a title on no list whose copy is in a set DMM could not split (ruling 23 of
/// the plan).
pub(crate) const UNSPLIT_SET_LINE: &str = "In a set DMM could not split, so it stays";

/// The sentence of a title's page and of My watchlist for a title on no list whose copy is in a set
/// DMM could not split (ruling 23 of the plan).
pub(crate) const UNSPLIT_SET_SENTENCE: &str = "It is on no list, but stays: its copy is in a set \
     whose other films DMM could not tell apart, and DMM never removes such a set.";

/// The state of a listed title, as a line says it after whose list the title is on: "kept
/// forever" for one a lister keeps, and what DMM is doing about one with no available copy,
/// "waiting to be fetched" for one DMM looks for at its next run, "being fetched" for one whose
/// copy is coming in (the title does not fetch: DMM fetches it), "not found yet. DMM looks again on
/// 7 Dec." for a film a search missed whose next search falls on a later day, "not found yet. DMM
/// keeps looking." for any other title a search missed, and "cannot be fetched: its details are
/// incomplete" for one with no IMDB id (findings 34 and 37 of the follow-up). `None` for a plain
/// listed title and for every status of a title on no list. The four states' words are
/// [`FetchState::words`], which a show's line for its missing episodes says too.
pub(crate) fn listed_state_words(status: &CardStatus) -> Option<String> {
    if *status == CardStatus::Kept {
        return Some("kept forever".to_string());
    }
    let words = FetchState::of_status(status)?.words();
    Some(match status {
        CardStatus::NotFoundYet { again: Some(on) } => {
            format!("{words}. DMM looks again on {}.", short_date(*on))
        }
        CardStatus::NotFoundYet { again: None } => format!("{words}. {KEEPS_LOOKING}"),
        CardStatus::CannotBeFetched => format!("{words}: its details are incomplete"),
        _ => words.to_string(),
    })
}

/// What closes the line of a title or an episode a search missed when the line names no day DMM
/// looks again ([`listed_state_words`], [`missing_words`]).
const KEEPS_LOOKING: &str = "DMM keeps looking.";

/// What keeps a person from watching a listed title, or one episode of a listed show, declared in
/// the order of rule 13 of the watchlist-fetch-states design: a show's ribbon is the first of them
/// that any of its episodes is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum FetchState {
    CannotBeFetched,
    NotFoundYet,
    Fetching,
    Waiting,
}

impl FetchState {
    /// The state a title's own status says; `None` for a status that is none of the four.
    pub(crate) fn of_status(status: &CardStatus) -> Option<FetchState> {
        match status {
            CardStatus::CannotBeFetched => Some(FetchState::CannotBeFetched),
            CardStatus::NotFoundYet { .. } => Some(FetchState::NotFoundYet),
            CardStatus::Fetching => Some(FetchState::Fetching),
            CardStatus::Waiting => Some(FetchState::Waiting),
            _ => None,
        }
    }

    /// The status of a card whose first state is this one. "Not found yet" names no day, as a
    /// show's never does ([`TitleFacts::looks_again_on`]).
    pub(crate) fn status(self) -> CardStatus {
        match self {
            FetchState::CannotBeFetched => CardStatus::CannotBeFetched,
            FetchState::NotFoundYet => CardStatus::NotFoundYet { again: None },
            FetchState::Fetching => CardStatus::Fetching,
            FetchState::Waiting => CardStatus::Waiting,
        }
    }

    /// The name of this state, in the one place that holds it: the ribbon of a card in it says it
    /// (`html::ribbon`), and so does My watchlist's filter for it.
    pub(crate) fn label(self) -> &'static str {
        match self {
            FetchState::CannotBeFetched => "Cannot be fetched",
            FetchState::NotFoundYet => "Not found yet",
            FetchState::Fetching => "Fetching",
            FetchState::Waiting => "Waiting",
        }
    }

    /// The words of this state, in the one place that holds them: a title's line says them
    /// ([`listed_state_words`]), and so does a show's line after the episodes in this state
    /// (rule 14). What follows them, the reason a title cannot be fetched or [`KEEPS_LOOKING`],
    /// is the caller's.
    fn words(self) -> &'static str {
        match self {
            FetchState::CannotBeFetched => "cannot be fetched",
            FetchState::NotFoundYet => "not found yet",
            FetchState::Fetching => "being fetched",
            FetchState::Waiting => "waiting to be fetched",
        }
    }
}

/// What is known about a listed show, enough to give each episode it is missing a state
/// ([`episode_states`]).
pub(crate) struct ShowFacts<'a> {
    /// The episodes the episode monitor last planned to fetch (`store::EpisodePlan`); `None` when
    /// the show has no stored plan.
    pub plan: Option<&'a [(u32, u32)]>,
    /// The show has no IMDB id, which holds back the whole of it ([`TitleFacts::cannot_fetch`]).
    pub marked: bool,
    /// The episodes whose slot holds a miss.
    pub missed: &'a HashSet<(u32, u32)>,
    /// Each copy of the show: the episodes it supplies, as the library's tree places its files
    /// (`TitleCopy::provides`, empty when DMM could not read them), and its standing.
    pub copies: &'a [(Vec<(u32, u32)>, CopyStanding)],
}

/// The state of each episode of a listed show that no available copy supplies, sorted by episode
/// (rules 10 to 12 of the watchlist-fetch-states design). An episode has one when the plan names
/// it or a copy of it is on its way, a special excepted, since the episode monitor never wants
/// one: "Cannot be fetched" when the plan names it and the show is
/// marked, "Not found yet" when the plan names it and its slot holds a miss, "Fetching" when a copy
/// of it is on its way, and "Waiting" when the plan names it. Empty for a show with no available
/// copy, which has the title's state, and for one with an available copy whose episodes DMM could
/// not read, since that copy may hold the very episodes the plan names.
pub(crate) fn episode_states(show: &ShowFacts) -> Vec<((u32, u32), FetchState)> {
    let supplied = |standing: CopyStanding| {
        show.copies
            .iter()
            .filter(move |(_, s)| *s == standing)
            .map(|(episodes, _)| episodes)
    };
    if supplied(CopyStanding::Available).next().is_none()
        || supplied(CopyStanding::Available).any(|episodes| episodes.is_empty())
    {
        return Vec::new();
    }
    let held: HashSet<(u32, u32)> = supplied(CopyStanding::Available)
        .flatten()
        .copied()
        .collect();
    // A special a copy on its way brings is not an episode DMM wants, as the episode monitor never
    // wants one.
    let coming: HashSet<(u32, u32)> = supplied(CopyStanding::OnItsWay)
        .flatten()
        .copied()
        .filter(is_regular_episode)
        .collect();
    let planned: HashSet<(u32, u32)> = show.plan.unwrap_or_default().iter().copied().collect();
    let episodes: BTreeSet<(u32, u32)> = planned
        .union(&coming)
        .filter(|episode| !held.contains(episode))
        .copied()
        .collect();
    episodes
        .into_iter()
        .map(|episode| {
            let state = if planned.contains(&episode) && show.marked {
                FetchState::CannotBeFetched
            } else if planned.contains(&episode) && show.missed.contains(&episode) {
                FetchState::NotFoundYet
            } else if coming.contains(&episode) {
                FetchState::Fetching
            } else {
                FetchState::Waiting
            };
            (episode, state)
        })
        .collect()
}

/// The episodes of a show in one state, for its card's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Missing {
    pub state: FetchState,
    /// Sorted.
    pub episodes: Vec<(u32, u32)>,
}

/// `states`, as [`episode_states`] gives them, gathered by state in the order of rule 13.
fn missing_of(states: Vec<((u32, u32), FetchState)>) -> Vec<Missing> {
    let mut by_state: BTreeMap<FetchState, Vec<(u32, u32)>> = BTreeMap::new();
    for (episode, state) in states {
        by_state.entry(state).or_default().push(episode);
    }
    by_state
        .into_iter()
        .map(|(state, episodes)| Missing { state, episodes })
        .collect()
}

/// A show's line for the episodes it is missing (rule 14): each state's episodes, in the order of
/// rule 13, up to three by their codes and beyond that by their number, then the state's words:
/// "S02E05 not found yet, S02E06 and S02E07 waiting to be fetched", "5 episodes being fetched".
/// "DMM keeps looking." ends a line that has an episode not found yet, as it ends the line of a
/// show not found yet, and "The show's details are incomplete." one that has an episode that
/// cannot be fetched. A show never has both, since its mark holds back every episode its plan
/// names (rule 10). The line takes the place of a title's state words after whose list the show
/// is on.
pub(crate) fn missing_words(missing: &[Missing]) -> String {
    let groups: Vec<String> = missing
        .iter()
        .map(|m| {
            let named = if m.episodes.len() > 3 {
                format!("{} episodes", m.episodes.len())
            } else {
                let codes: Vec<String> = m
                    .episodes
                    .iter()
                    .map(|&(season, episode)| episode_code(season, episode))
                    .collect();
                in_a_sentence(&codes)
            };
            format!("{named} {}", m.state.words())
        })
        .collect();
    let line = groups.join(", ");
    let has = |state: FetchState| missing.iter().any(|m| m.state == state);
    if has(FetchState::CannotBeFetched) {
        format!("{line}. The show's details are incomplete.")
    } else if has(FetchState::NotFoundYet) {
        format!("{line}. {KEEPS_LOOKING}")
    } else {
        line
    }
}

/// Whose list a title is on, then `then`: "On your list and Jo's, `then`", or `then` alone, with a
/// capital, when there is no name to give.
fn whose_then(lister_names: &[String], viewer_is_lister: bool, then: &str) -> String {
    match lister_names {
        [] => capitalised(then),
        _ => format!("{}, {then}", who_lists(lister_names, viewer_is_lister)),
    }
}

/// `words` with a capital at the start.
fn capitalised(words: &str) -> String {
    let mut letters = words.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

/// The others who list a title, for a card on the viewer's own list: "also on Jo's list" or "also
/// on James's and Jo's lists"; `None` when nobody else lists it.
fn also_on(others: &[String]) -> Option<String> {
    match others {
        [] => None,
        [_] => Some(format!("also on {} list", possessives(others))),
        _ => Some(format!("also on {} lists", possessives(others))),
    }
}

/// The line of a card outside My watchlist: [`reason_text`]'s, but for a kept title the viewer
/// lists and does not keep, which `keepers`, other users who list it, keep. Its line then says
/// whose keep it is after the lists, "On your list and Jo's, kept forever by Jo", so that it does
/// not read as the viewer's own mark above their "Keep forever" (round 1 of task 9, W-M3). Where
/// the viewer keeps the title, whoever else does, `keepers` is empty and the words are as before;
/// where the viewer does not list it, they are as before too.
pub(crate) fn card_reason(
    status: &CardStatus,
    lister_names: &[String],
    viewer_is_lister: bool,
    keepers: &[String],
) -> String {
    if *status == CardStatus::Kept && viewer_is_lister && !keepers.is_empty() {
        return format!(
            "{}, kept forever by {}",
            who_lists(lister_names, true),
            in_a_sentence(keepers)
        );
    }
    reason_text(status, lister_names, viewer_is_lister)
}

/// A card's line on My watchlist, where every title is the viewer's, so the line never says "your
/// list" and names only `others`, the other users who list the title (finding 39 of the
/// follow-up). A title with a state says it first, with a capital, in the words of
/// [`listed_state_words`], then the others: after a comma ("Kept forever, also on Jo's list"), or
/// as a sentence of their own after words that end in a full stop ("Not found yet. DMM looks again
/// on 7 Dec. Also on Jo's list.") or that hold a colon, after which "also" would read as said of
/// what follows the colon ("Cannot be fetched: its details are incomplete. Also on Jo's list.",
/// round 1 of task 9, W-I1). A plain listed title names the others alone ("Also on James's and
/// Jo's lists"), and has no line when nobody else lists it. A title on no list is never on My
/// watchlist, and its line is the library's.
///
/// `keepers` are the others who keep the title, given only when the viewer does not keep it
/// themselves. A kept title then says whose keep it is after the others (W-M3): "Also on Jo's
/// list, where it is kept forever" with one other, "Also on James's and Jo's lists, kept forever
/// by Jo", and "… kept forever by both" when the two others both keep it.
pub(crate) fn own_list_line(
    status: &CardStatus,
    others: &[String],
    keepers: &[String],
) -> Option<String> {
    let also = also_on(others);
    if *status == CardStatus::Kept && !keepers.is_empty() {
        if let Some(also) = &also {
            let whose = match (others.len(), keepers.len()) {
                (1, _) => "where it is kept forever".to_string(),
                (2, 2) => "kept forever by both".to_string(),
                _ => format!("kept forever by {}", in_a_sentence(keepers)),
            };
            return Some(format!("{}, {whose}", capitalised(also)));
        }
    }
    let Some(state) = listed_state_words(status) else {
        return match status {
            CardStatus::Listed => also.as_deref().map(capitalised),
            _ => Some(reason_text(status, others, false)),
        };
    };
    Some(state_then_others(capitalised(&state), also))
}

/// A state's words on My watchlist, then the others who list the title, `also` ([`also_on`]):
/// after a comma, or as a sentence of their own after words that end in a full stop or hold a
/// colon ([`own_list_line`]).
fn state_then_others(state: String, also: Option<String>) -> String {
    match also {
        None => state,
        Some(also) if state.ends_with('.') => format!("{state} {}.", capitalised(&also)),
        Some(also) if state.contains(':') => format!("{state}. {}.", capitalised(&also)),
        Some(also) => format!("{state}, {also}"),
    }
}

impl Card {
    /// The card as My watchlist draws it (finding 39 of the follow-up). Every title there is the
    /// viewer's, so the viewer, who leads `lister_names` on a title they list, leaves it, and with
    /// them their initial; the reason becomes [`own_list_line`]'s line, which is empty for a plain
    /// title nobody else lists, and the markup then draws no reason line. A title others keep and
    /// the viewer does not says whose keep it is. A show missing episodes says them in place of a
    /// title's state ([`missing_words`]), then the others.
    pub(crate) fn on_own_list(mut self) -> Card {
        if self.on_my_list && !self.lister_names.is_empty() {
            self.lister_names.remove(0);
        }
        let keepers: &[String] = if self.kept_by_me {
            &[]
        } else {
            &self.keeper_names
        };
        self.reason = if self.missing.is_empty() {
            own_list_line(&self.status, &self.lister_names, keepers).unwrap_or_default()
        } else {
            state_then_others(
                capitalised(&missing_words(&self.missing)),
                also_on(&self.lister_names),
            )
        };
        self
    }

    /// The states that keep the viewer from watching the title: those of the episodes a show is
    /// missing ([`Card::missing`]), and otherwise the title's own state when it has one.
    pub(crate) fn states(&self) -> Vec<FetchState> {
        if self.missing.is_empty() {
            FetchState::of_status(&self.status).into_iter().collect()
        } else {
            self.missing.iter().map(|m| m.state).collect()
        }
    }
}

/// An episode as the pages name it: "S01E07".
fn episode_code(season: u32, episode: u32) -> String {
    format!("S{season:02}E{episode:02}")
}

/// Where the viewer stopped in a show, from their watch state `watch` (finding 40 of the
/// follow-up): "Partway through S01E07" when the episode they played last has a resume position,
/// which [`TitleWatch::watched`] does not count as watched, and "Last watched S01E06" when they
/// watched it to the end. The episode played last is the one with the latest `last_played_at`; one
/// with a time was played after any with none, as `watch_state::merged` holds, and among episodes
/// with no time, or with one time, it is the highest season and episode. Specials are left out, as
/// the progress line leaves them out. `None` when no regular episode was played or started.
pub(crate) fn stopped_text(watch: &TitleWatch) -> Option<String> {
    let last = watch
        .items
        .iter()
        .filter(|i| i.played || i.position_secs > 0)
        .filter(|i| is_regular_episode(&(i.season, i.episode)))
        .max_by_key(|i| (i.last_played_at, i.season, i.episode))?;
    let code = episode_code(last.season, last.episode);
    Some(if last.position_secs > 0 {
        format!("Partway through {code}")
    } else {
        format!("Last watched {code}")
    })
}

/// What orders a card of a title the viewer lists inside its group of My watchlist
/// ([`in_group_order`], finding 16 of the follow-up), read with the rest of the card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GroupOrder {
    /// The latest `last_played_at` of the viewer's items of the title
    /// ([`TitleWatch::last_activity`]).
    pub last_played: Option<u64>,
    /// The day a show's next episode or season airs, as the card's line of what is coming names
    /// it ([`next_air_day`]).
    pub next_day: Option<chrono::NaiveDate>,
    /// When the title went on the viewer's list (`ListEntry::added_at`).
    pub listed_at: Option<u64>,
}

/// The day a show's next episode or season airs, from its record at `now`: the day of its next
/// episode, by the date in UTC, while that is today or later, which is when the card's line of
/// what is coming ([`coming_text`]) names a day. `None` for a film, for a show TMDB says has ended,
/// and for a show whose record names no such day.
pub(crate) fn next_air_day(
    media_type: &MediaType,
    record: Option<&TitleRecord>,
    now: u64,
) -> Option<chrono::NaiveDate> {
    let record = record?;
    if *media_type == MediaType::Movie || record.status == Some(ShowStatus::Ended) {
        return None;
    }
    let next = record.next_episode.as_ref()?;
    if next.air_date < crate::titles::utc_date(now) {
        return None;
    }
    chrono::NaiveDate::parse_from_str(&next.air_date, "%Y-%m-%d").ok()
}

/// What puts the library's cards in order, by name: the name without regard to case, then the
/// year, then the title's type and id.
type NameKey = (String, Option<String>, Option<(MediaType, u64)>);

/// A card's [`NameKey`].
fn name_key(card: &Card) -> NameKey {
    (
        card.title.to_lowercase(),
        card.year.clone(),
        card.title_ref.clone(),
    )
}

/// Put `cards`, the cards of the group `stage` of My watchlist, in the order a person reads that
/// group in (finding 16 of the follow-up): under "Continue watching" and "Watched" the title
/// played most recently first, under "Up to date" the show whose next episode or season comes
/// soonest first, and under "Not started" the title put on the list most recently first, each by
/// the card's [`GroupOrder`]. A title with nothing to order it by comes after those with
/// something, and those and ties are in the library's order, by name.
pub(crate) fn in_group_order(stage: Stage, cards: &mut [Card]) {
    cards.sort_by(|a, b| {
        let (a_order, b_order) = (
            a.group_order.unwrap_or_default(),
            b.group_order.unwrap_or_default(),
        );
        let first = match stage {
            // `Some` stands above `None`, so the reversed comparison puts the latest first and
            // no time last.
            Stage::Continuing | Stage::Watched => b_order.last_played.cmp(&a_order.last_played),
            Stage::NotStarted => b_order.listed_at.cmp(&a_order.listed_at),
            Stage::UpToDate => {
                let (a_day, b_day) = (a_order.next_day, b_order.next_day);
                a_day
                    .is_none()
                    .cmp(&b_day.is_none())
                    .then(a_day.cmp(&b_day))
            }
        };
        first.then_with(|| name_key(a).cmp(&name_key(b)))
    });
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
    /// The groups in the order My watchlist draws them: what a person picks up next first, the
    /// shows under way and then those with an episode coming, before the titles not started,
    /// which in a household are the long backlog (finding 16 of the follow-up).
    pub(crate) const IN_ORDER: [Stage; 4] = [
        Stage::Continuing,
        Stage::UpToDate,
        Stage::NotStarted,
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
/// through: then it is under way, as a film partway through is, and reads where the viewer
/// stopped, "Partway through S01E01" ([`stopped_text`]), so its card needs no second line to say
/// it (round 1 of task 9, W-M2). One with some watched and no count reads "3 watched" and is under
/// way, since nothing tells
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
            match out_of.filter(|c| *c > 0) {
                // With none watched to the end, every regular episode played or started has a
                // resume position, which `TitleWatch::watched` does not count, so the one played
                // last is one the viewer stopped partway through, and none means not started.
                _ if n == 0 => match watch.and_then(stopped_text) {
                    Some(stopped) => (Stage::Continuing, stopped),
                    None => (Stage::NotStarted, "Not started".to_string()),
                },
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

/// The line [`progress`] gives: "Watched", "Partway through", "Partway through S01E01", "Not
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
    let code = episode_code(next.season, next.episode);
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
        Some(coming) => Some(capitalised(&coming.words())),
        None => record
            .next_episode
            .as_ref()
            .and_then(|next| next_episode_text(next, now)),
    }
}

/// The line a card of a title the viewer lists has under their progress ([`Card::coming`]), by
/// `progress`, their progress with it: for a show they are partway through, where they stopped
/// ([`stopped_text`]), which is where they pick it up; for any other title what is coming
/// ([`coming_text`]), which a show they are up to date with or have not started waits for
/// (finding 40 of the follow-up). A film partway through says so in its progress line, and so does
/// a show with nothing finished, whose progress line already says where the viewer stopped: the
/// card then has no second line (round 1 of task 9, W-M2).
pub(crate) fn coming_line(
    media_type: &MediaType,
    progress: &Progress,
    watch: Option<&TitleWatch>,
    record: Option<&TitleRecord>,
    now: u64,
) -> Option<String> {
    match (media_type, progress.stage) {
        (MediaType::Show, Stage::Continuing) => watch
            .and_then(stopped_text)
            .filter(|stopped| *stopped != progress.text),
        _ => coming_text(media_type, record, now),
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
    /// Who lists the title: the viewer first when they do, then the others by name. On My
    /// watchlist, the others alone ([`Card::on_own_list`]).
    pub lister_names: Vec<String>,
    /// The users other than the viewer who keep the title forever, by name, in the order of
    /// `lister_names`, so a line can say whose keep it is ([`card_reason`]).
    pub keeper_names: Vec<String>,
    /// The name of the kept title a set keeps this title with ([`CardStatus::InASet`]), when the
    /// set holds exactly one and the library knows its name; the card's line and the sentence of
    /// its title's page name it.
    pub set_with: Option<String>,
    /// The line that says why the title is here and who lists it ([`reason_text`]). Empty where a
    /// card has no such line: a plain title on My watchlist that nobody else lists
    /// ([`own_list_line`]).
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
    /// The line under the viewer's progress ([`coming_line`]): where they stopped in a show they
    /// are partway through, or what is coming of a show they list that has not ended.
    pub coming: Option<String>,
    /// What orders the card inside its group of My watchlist ([`in_group_order`]); set with
    /// `progress`, so `None` on a title the viewer does not list and whenever their watch state
    /// was not read.
    pub group_order: Option<GroupOrder>,
    /// The episodes a listed show is missing, by state in the order of rule 13 of the
    /// watchlist-fetch-states design ([`episode_states`]); the card's status is the first one's,
    /// and its line names them. Empty for a film and for a show with no episode in a state.
    pub missing: Vec<Missing>,
    /// The address of the copy's page ([`super::pages::copy::copy_path`]) of an unmatched or set
    /// aside item, on an admin's page only; `None` on every title's card and on a member's page.
    pub copy: Option<String>,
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
    /// The episodes a listed show is missing ([`Card::missing`]).
    missing: Vec<Missing>,
}

/// A copy whose record holds no title, as its card names it.
struct Unmatched {
    name: String,
    /// The release's hash, which only an admin's card turns into the address of its page.
    hash: String,
    /// Whether a person said each of its video files is not a film or an episode.
    set_aside: bool,
}

/// Whether every video file of `record`, and at least one, is on nothing because one of
/// `corrections` says so. The corrections are paired with every file of the record at once
/// (ruling 4).
fn is_set_aside(record: &TorrentRecord, corrections: &[crate::corrections::Correction]) -> bool {
    let crate::torrents::Files::Read(files) = &record.files else {
        return false;
    };
    let paired = crate::corrections::by_listed_path(
        corrections,
        &crate::correcting::listing_of_files(files),
    );
    let mut videos = files
        .iter()
        .filter(|f| crate::vfs::is_video_file(&f.path))
        .peekable();
    videos.peek().is_some()
        && videos.all(|f| {
            f.placement == (Placement::Nothing { beside: None })
                && paired
                    .get(&f.path)
                    .is_some_and(|c| c.to == (Placement::Nothing { beside: None }))
        })
}

/// Every title in the library and every listed title, plus the items the library could not
/// identify, read together for one page, as its viewer sees them.
pub(crate) struct Library {
    titles: Vec<TitleEntry>,
    /// Where each title is in `titles`.
    index: HashMap<(MediaType, u64), usize>,
    /// The items the library could not identify, and those a person set aside.
    unmatched: Vec<Unmatched>,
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
    /// When each title the viewer lists went on their list, from the lists the cards were built
    /// from.
    viewer_listed_at: HashMap<(MediaType, u64), u64>,
    /// When the page is drawn, which decides whether a show's next episode is still to come.
    now: u64,
    /// The lowercased hashes of the torrents among the stored details.
    present: HashSet<String>,
    /// The order the cards name each title's best copy by.
    order: crate::selection::CopyOrder,
}

/// Read the library as `viewer` sees it at `now`, with the removal delay of `config`, the
/// request's reading of the configuration, behind each leaving date. Each store table it needs is
/// read once, whatever the number of titles: the lists, the torrent records, the title records, the
/// fetch misses, the episode plans, the cached listings, the users and the viewer's watch state.
/// Fails when the lists cannot be read, so a title is never shown as on no list because of a
/// failed read. When the viewer's watch state cannot be read, the failure is logged at warn and
/// the library is read without it ([`Library::progress_read`]).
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
    let torrents = store.all_torrents().await;
    let records: HashMap<(MediaType, u64), TitleRecord> = store
        .all_titles()
        .await
        .into_iter()
        .map(|(media_type, id, rec)| ((media_type, id), rec))
        .collect();
    // What the runs recorded of each title's slots, a movie's or any of a show's episodes': when
    // the earliest slot a search missed is searched again, and whether a try found no IMDB id.
    let mut recorded: HashMap<(MediaType, u64), (Option<u64>, bool)> = HashMap::new();
    // The episodes of each show whose slot holds a miss, by the show's TMDB id.
    let mut missed_episodes: HashMap<u64, HashSet<(u32, u32)>> = HashMap::new();
    for (slot, miss) in store.all_fetch_misses().await {
        let Some(title) = title_of_miss_slot(&slot) else {
            continue;
        };
        if let Some((show, season, episode)) = episode_of_slot(&slot).filter(|_| !miss.no_imdb_id) {
            missed_episodes
                .entry(show)
                .or_default()
                .insert((season, episode));
        }
        let (next_try, no_imdb_id) = recorded.entry(title).or_default();
        if miss.no_imdb_id {
            *no_imdb_id = true;
        } else {
            let at = crate::fetch_pacing::next_try_at(&miss);
            *next_try = Some(next_try.map_or(at, |earlier| earlier.min(at)));
        }
    }
    // The titles with a pick on its way (decision 22 of the releases design): recorded, and
    // neither swapped in nor failed. A read that fails marks none, and the title's page says
    // nothing of a pick then either.
    let picking: HashSet<TitleKey> = match store.try_pick_requests().await {
        Ok(requests) => requests
            .into_iter()
            .filter(|r| !matches!(r.state, crate::picking::PickState::Failed { .. }))
            .map(|r| (media_type_of(r.scope.title.kind), r.scope.title.tmdb_id))
            .collect(),
        Err(e) => {
            warn!("The library could not read the pick requests: {e}");
            HashSet::new()
        }
    };
    // The episodes the episode monitor last planned to fetch for each show.
    let plans = store.all_episode_plans().await;
    let infos = store.load_all_infos().await;
    let users = store.all_users().await;

    // The torrents among the stored details.
    let present: HashSet<String> = infos
        .values()
        .map(|info| info.hash.to_ascii_lowercase())
        .collect();
    // Each title's copies, by hash, each with its standing: a torrent of several titles gives a
    // copy of each of them (`TorrentRecord::copy_of`), with that title's own quality. What the
    // last listing showed comes from the fetch engine's memory; the page asks the debrid service
    // nothing.
    let unfinished = app.engine.unfinished();
    let mut copies_of: BTreeMap<TitleKey, Vec<(String, TitleCopy, CopyStanding)>> = BTreeMap::new();
    for (hash, rec) in &torrents {
        let hash = hash.to_ascii_lowercase();
        for title in &rec.titles {
            if let Some(copy) = rec.copy_of(title.kind, title.tmdb_id) {
                let standing = copy_standing(
                    copy.status,
                    present.contains(&hash),
                    unfinished.shown(&hash),
                );
                copies_of
                    .entry((media_type_of(title.kind), title.tmdb_id))
                    .or_default()
                    .push((hash.clone(), copy, standing));
            }
        }
    }
    // A file a person placed does not make a set DMM could not split, as the list rule reads it;
    // a read that fails leaves every such set as DMM read it, as the list rule does then.
    let corrections = store.try_all_corrections().await.unwrap_or_else(|e| {
        warn!("The library could not read the corrections: {e}");
        crate::corrections::AllCorrections::default()
    });
    // The torrents the tree serves: a card must not name a copy the library does not play.
    // It plays a lost one only while no whole one can.
    let mut hidden = app.repair_manager.hidden_torrent_ids().await;
    hidden.extend(unfinished.lost_ids());
    let served =
        crate::selection::servable_torrents(infos.values(), &hidden, &corrections.unreadable);
    let order =
        crate::selection::CopyOrder::read(store, &torrents, served, &config.acquisition.prefs)
            .await;
    let by_hash: HashMap<String, &TorrentRecord> = torrents
        .iter()
        .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec))
        .collect();
    // What keeps each title, and until when (rule 23), and the torrents in the account by the
    // titles they hold, for the titles on no list that a set keeps (rule 57 and ruling 23).
    let (on_a_list, leaving) = keeping::listed_and_leaving(&lists);
    let delay = config.watchlist.removal_delay_secs;
    let kept = keeping::kept_until(&torrents, &on_a_list, &leaving, now, delay);
    let sets = keeping::TorrentsByTitle::new(&torrents, &present, &corrections);
    let mut listed: BTreeMap<(MediaType, u64), Vec<(String, bool)>> = BTreeMap::new();
    let mut viewer_listed_at: HashMap<(MediaType, u64), u64> = HashMap::new();
    for e in &lists.entries {
        let key = (e.media_type.clone(), e.tmdb_id);
        if e.user_id == viewer.id {
            viewer_listed_at.insert(key.clone(), e.added_at);
        }
        listed
            .entry(key)
            .or_default()
            .push((e.user_id.clone(), e.keep_forever));
    }

    let keys: BTreeSet<(MediaType, u64)> = copies_of.keys().chain(listed.keys()).cloned().collect();
    let mut titles = Vec::with_capacity(keys.len());
    for key in keys {
        let copies: &[(String, TitleCopy, CopyStanding)] =
            copies_of.get(&key).map(Vec::as_slice).unwrap_or_default();
        let record = records.get(&key).filter(|r| !r.title.trim().is_empty());
        let identified = copies
            .iter()
            .map(|(_, r, _)| &r.request.metadata)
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
        let (next_try, marked) = recorded.get(&key).copied().unwrap_or_default();
        // A title no run has tried, with no miss and no mark on any of its slots, whose record says
        // TMDB gives it no IMDB id, cannot be fetched either: the run's first try would find that.
        // It is read from the record each time and written nowhere (finding 49 of the follow-up,
        // fix round 1 of task 13). A fetch takes a copy's IMDB id before the record's
        // (`tasks::stored_imdb_id`), so a title a copy gives one, whether or not its torrent is
        // still in the account, is one a fetch can search for.
        let a_copy_gives_an_id = copies
            .iter()
            .any(|(_, copy, _)| !copy.request.imdb_id.trim().is_empty());
        let cannot_fetch = marked
            || (!recorded.contains_key(&key)
                && !a_copy_gives_an_id
                && records
                    .get(&key)
                    .is_some_and(|r| crate::titles::says_no_imdb_id(r, now)));
        // A title on no list stays with a set that holds a title still kept when the list rule
        // would remove what holds this one: for a title with a leaving time, when its own delay
        // runs out, so that its card gives no day it does not leave on, and for any other, now.
        // It stays in a set DMM could not split from that moment on, since the list rule never
        // removes one. A title that waits for the designated user is kept, so no set keeps it: it
        // is being added to a list.
        let (stays_with, in_an_unsplit_set) = if who.is_empty() {
            let at = leaving
                .get(&key)
                .and_then(|since| since.checked_add(delay))
                .map_or(now, |end| now.max(end));
            (
                keeping::stays_with(&key, &sets, &kept, at),
                keeping::stays_in_an_unsplit_set(&key, &sets, &kept, at),
            )
        } else {
            (None, false)
        };
        let facts = TitleFacts {
            listed: !who.is_empty(),
            kept: who.iter().any(|(_, keep)| *keep),
            in_library: copies.iter().any(|(_, _, standing)| standing.counts()),
            available: copies
                .iter()
                .any(|(_, _, standing)| *standing == CopyStanding::Available),
            leaving_since: leaving.get(&key).copied(),
            stays_with,
            in_an_unsplit_set,
            missed: next_try.is_some(),
            // Only a film names the day: its one slot's miss is its next search. The episode
            // monitor goes on to a show's episodes no search has missed yet, sooner than any of
            // its misses says (fix round 1, P-I1).
            looks_again_on: next_try
                .filter(|at| key.0 == MediaType::Movie && on_a_later_day(*at, now)),
            cannot_fetch,
            pick_on_its_way: picking.contains(&key),
        };
        // A listed show's episodes in a state, from its stored plan, the misses on its episodes'
        // slots and the episodes each copy supplies, as the library's tree places its files. A
        // copy on its way whose files are placed on no episode yet supplies the episode it was
        // fetched for, as the title's page and the episode monitor count it; an available copy
        // placed on no episode supplies none, since its episodes are unknown (rule 11). The episode
        // monitor plans no episode a lost copy holds while the copy is in the account, so those DMM
        // would fetch count as planned here.
        let missing = if key.0 == MediaType::Show && facts.listed {
            let mut planned = plans.get(&key.1).map(|plan| plan.episodes.clone());
            let lost: Vec<(u32, u32)> = copies
                .iter()
                .filter(|(_, _, standing)| *standing == CopyStanding::Lost)
                .flat_map(|(_, copy, _)| crate::tasks::supplied_episodes(copy))
                .collect();
            if !lost.is_empty() && facts.available {
                match episodes_fetched_again(store, &lists.entries, key.1, &lost).await {
                    Ok(wanted) => planned.get_or_insert_default().extend(wanted),
                    Err(e) => warn!(
                        "The library could not read who watched the episodes of tmdb {} whose copy \
                         is lost: {e}",
                        key.1
                    ),
                }
            }
            let shown: Vec<(Vec<(u32, u32)>, CopyStanding)> = copies
                .iter()
                .map(|(_, copy, standing)| {
                    let episodes = if *standing == CopyStanding::OnItsWay {
                        crate::tasks::supplied_episodes(copy)
                    } else {
                        copy.provides.clone()
                    };
                    (episodes, *standing)
                })
                .collect();
            let none = HashSet::new();
            missing_of(episode_states(&ShowFacts {
                plan: planned.as_deref(),
                marked: cannot_fetch,
                missed: missed_episodes.get(&key.1).unwrap_or(&none),
                copies: &shown,
            }))
        } else {
            Vec::new()
        };
        // The copy the library plays, or else the one the planners rank best, before any whose
        // torrent has left the account or whose files are lost.
        let place = |(hash, _, standing): &&(String, TitleCopy, CopyStanding)| {
            let place = by_hash
                .get(hash)
                .map(|rec| order.place(hash, rec, MediaKind::from(&key.0), key.1));
            (standing.counts(), place)
        };
        let best = match copies {
            [only] => Some(only),
            several => several.iter().max_by_key(place),
        };
        let detail = best
            .and_then(|(_, r, _)| r.quality.as_ref())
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
            missing,
        });
    }

    // The items the library could not identify: the torrents whose record holds no title (rule
    // 7), one item each, named as the debrid service lists them (with the name a TMDB search that
    // finds nothing gives, `fallback_metadata`). A record whose torrent the listing does not show
    // is not in the library.
    let mut by_id: Vec<_> = infos.iter().collect();
    by_id.sort_by_key(|(id, _)| *id);
    let mut listing_of = HashMap::new();
    for (_, info) in by_id {
        listing_of
            .entry(info.hash.to_ascii_lowercase())
            .or_insert(info);
    }
    let unidentified: Vec<(&String, &TorrentRecord, &crate::rd_client::TorrentInfo)> = torrents
        .iter()
        .filter(|(_, rec)| rec.titles.is_empty())
        .filter_map(|(hash, rec)| {
            listing_of
                .get(&hash.to_ascii_lowercase())
                .map(|info| (hash, rec, *info))
        })
        .collect();
    // Which of them a person set aside is read from the corrections only when there are any;
    // a read that fails leaves each one unmatched.
    let corrections = if unidentified.is_empty() {
        None
    } else {
        match store.try_all_corrections().await {
            Ok(all) => Some(all),
            Err(e) => {
                warn!("The library could not read the corrections: {e}");
                None
            }
        }
    };
    // A member never reads a release's or a file's own name (ruling 24): when cleaning leaves
    // nothing of it, their name for the item is the neutral one.
    let admin = viewer.role == crate::users::Role::Admin;
    let mut unmatched: Vec<Unmatched> = unidentified
        .into_iter()
        .map(|(hash, rec, info)| {
            let meta = crate::identification::fallback_metadata(info);
            let name = meta.title.trim();
            let name = if !admin && !crate::identification::names_by_a_cleaned_name(info) {
                ""
            } else if name.is_empty() {
                info.filename.trim()
            } else {
                name
            };
            let hash = hash.to_ascii_lowercase();
            let set_aside = corrections
                .as_ref()
                .and_then(|all| all.by_hash.get(&hash))
                .is_some_and(|c| is_set_aside(rec, c));
            Unmatched {
                name: if name.is_empty() {
                    "Unnamed item".to_string()
                } else {
                    name.to_string()
                },
                hash,
                set_aside,
            }
        })
        .collect();
    unmatched.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.hash.cmp(&b.hash)));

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
        viewer_listed_at,
        now,
        present,
        order,
    })
}

impl Library {
    /// The order of each title's copies, read once for the page.
    pub(crate) fn copy_order(&self) -> &crate::selection::CopyOrder {
        &self.order
    }

    /// Whether the torrent `hash` was among the stored details the cards were built from, read
    /// once for the page: a settled copy whose torrent is not is gone ([`copy_standing`]).
    pub(crate) fn in_details(&self, hash: &str) -> bool {
        self.present.contains(&hash.to_ascii_lowercase())
    }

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
        // The other users among `ids`, by name.
        let others_of = |ids: &[String]| {
            let mut names: Vec<String> = ids
                .iter()
                .filter(|id| **id != viewer.id)
                .filter_map(|id| self.names.get(id).cloned())
                .collect();
            names.sort_by_key(|n| n.to_lowercase());
            names
        };
        let mut lister_names: Vec<String> = Vec::new();
        if on_my_list {
            lister_names.push(viewer.name.clone());
        }
        lister_names.extend(others_of(&t.listers));
        let kept_by_me = t.keepers.contains(&viewer.id);
        let keeper_names = others_of(&t.keepers);
        // A show missing episodes takes the ribbon of the first state they are in, in place of
        // "Kept" or no ribbon (rule 13).
        let status = match t.missing.first() {
            Some(first) => first.state.status(),
            None => status_of(&t.facts, self.removal_delay_secs),
        };
        let others_keeping: &[String] = if kept_by_me { &[] } else { &keeper_names };
        // A set's one kept title is named by the name its own card gives it; `reason_text` knows
        // no title's name, so the card's line is written here.
        let set_with = match &status {
            CardStatus::InASet(set) => set
                .named
                .as_ref()
                .and_then(|named| self.name_of(named))
                .map(str::to_string),
            _ => None,
        };
        // A show's missing episodes take the place of a title's state words after whose list it is
        // on (rule 14).
        let reason = match &status {
            CardStatus::InASet(set) => in_a_set_line(set, set_with.as_deref()),
            _ if !t.missing.is_empty() => {
                whose_then(&lister_names, on_my_list, &missing_words(&t.missing))
            }
            _ => card_reason(&status, &lister_names, on_my_list, others_keeping),
        };
        // Only the viewer's own progress, and only on a title they list. When their watch state
        // was not read, a card says neither how far they have got nor what comes next, and
        // carries nothing to order it by on My watchlist.
        let record = self.records.get(&t.key);
        let watch = self.watch.as_ref().and_then(|w| w.get(&t.key));
        let (progress, coming, group_order) = match self.viewer_progress(&t.key, record) {
            Some(progress) if on_my_list => {
                let coming = coming_line(&t.key.0, &progress, watch, record, self.now);
                let order = GroupOrder {
                    last_played: watch.and_then(TitleWatch::last_activity),
                    next_day: next_air_day(&t.key.0, record, self.now),
                    listed_at: self.viewer_listed_at.get(&t.key).copied(),
                };
                (Some(progress), coming, Some(order))
            }
            _ => (None, None, None),
        };
        Card {
            title_ref: Some(t.key.clone()),
            title: t.name.clone(),
            year: t.year.clone(),
            poster: t.poster.clone(),
            status,
            lister_names,
            keeper_names,
            set_with,
            reason,
            detail: t.detail.clone(),
            on_my_list,
            kept_by_me,
            notes: Vec::new(),
            progress,
            coming,
            group_order,
            missing: t.missing.clone(),
            copy: None,
        }
    }

    /// Every title and unmatched item, sorted by title.
    pub fn cards(&self) -> Vec<Card> {
        let mut cards: Vec<Card> = self.titles.iter().map(|t| self.card_of(t)).collect();
        let admin = self.viewer.role == crate::users::Role::Admin;
        cards.extend(self.unmatched.iter().map(|item| {
            let status = if item.set_aside {
                CardStatus::SetAside
            } else {
                CardStatus::Unmatched
            };
            Card {
                title_ref: None,
                title: item.name.clone(),
                year: None,
                poster: None,
                reason: reason_text(&status, &[], false),
                status,
                lister_names: Vec::new(),
                keeper_names: Vec::new(),
                set_with: None,
                detail: None,
                on_my_list: false,
                kept_by_me: false,
                notes: Vec::new(),
                progress: None,
                coming: None,
                group_order: None,
                missing: Vec::new(),
                copy: admin.then(|| super::pages::copy::copy_path(&item.hash)),
            }
        }));
        cards.sort_by_cached_key(name_key);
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
    use crate::store::{AcquireRequest, Store};
    use crate::torrents::Origin;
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

    pub(crate) fn record(media_type: MediaType, id: u64, status: OwnedStatus) -> TitleCopy {
        TitleCopy {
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
            origin: Origin::AddedDirectly,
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

    /// A torrent the debrid service lists, under `hash`, whose record is `rec`: the library holds
    /// what the record holds. The listing is cached as the scan caches it.
    pub(crate) async fn hold_torrent(
        store: &Store,
        hash: &str,
        rec: crate::torrents::TorrentRecord,
    ) {
        store.put_torrent(hash.to_string(), rec).await.unwrap();
        store
            .put_infos(vec![(format!("id-{hash}"), info(hash, "set"))])
            .await
            .unwrap();
    }

    /// What can put the lesser named of two copies first ([`two_copies_of_a_film`]).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Case {
        NothingRead,
        /// DMM read that the BluRay copy is Dolby Vision only, which is marked "Never".
        RuledOutOnceRead,
        /// DMM read that the BluRay copy has Russian sound alone.
        WrongSound,
        TurnedAway,
        /// The film's slot names the WEB copy, as in the day after the points changed.
        SlotOnTheOther,
        /// The film's slot names a copy that has left the account.
        SlotOnNone,
        /// No slot, and the WEB copy is the larger torrent, which the library then plays.
        LargestIsTheOther,
        /// As [`Case::WrongSound`], but nothing DMM read can be read back.
        Unreadable,
        /// As [`Case::Unreadable`], and the BluRay copy is turned away.
        UnreadableAndTurnedAway,
        /// The film's slot names the BluRay copy, whose corrections row does not decode, so the
        /// library serves none of its files.
        SlotOnUnservable,
        /// As [`Case::LargestIsTheOther`], and the film's slot names a torrent that holds only
        /// another film.
        SlotOnAnotherFilm,
        /// As [`Case::LargestIsTheOther`], but the library plays a third torrent, larger still, that
        /// is only shown.
        LargestIsOnlyShown,
    }

    impl Case {
        pub(crate) const ALL: [Case; 12] = [
            Case::NothingRead,
            Case::RuledOutOnceRead,
            Case::WrongSound,
            Case::TurnedAway,
            Case::SlotOnTheOther,
            Case::SlotOnNone,
            Case::LargestIsTheOther,
            Case::Unreadable,
            Case::UnreadableAndTurnedAway,
            Case::SlotOnUnservable,
            Case::SlotOnAnotherFilm,
            Case::LargestIsOnlyShown,
        ];

        /// Whether the copy named BluRay, which has more points by its name, comes first: the
        /// library plays it, or neither of the two.
        pub(crate) fn plays_the_bluray(self) -> bool {
            matches!(
                self,
                Case::NothingRead | Case::SlotOnNone | Case::Unreadable | Case::LargestIsOnlyShown
            )
        }

        fn is_unreadable(self) -> bool {
            matches!(self, Case::Unreadable | Case::UnreadableAndTurnedAway)
        }

        fn is_turned_away(self) -> bool {
            matches!(self, Case::TurnedAway | Case::UnreadableAndTurnedAway)
        }

        /// Whether the listings give the two torrents their sizes, the WEB copy the larger, so that
        /// the library plays that one where no slot says otherwise.
        fn web_is_larger(self) -> bool {
            matches!(
                self,
                Case::LargestIsTheOther
                    | Case::SlotOnUnservable
                    | Case::SlotOnAnotherFilm
                    | Case::LargestIsOnlyShown
            )
        }
    }

    /// Two copies of the film 1, made in English, added at the debrid service: one named a 1080p
    /// BluRay, under `hash(1)`, and one a 1080p WEB release, under `hash(2)`, as `case` has them.
    /// "Never" for Dolby Vision only is for the caller to set.
    pub(crate) async fn two_copies_of_a_film(store: &Store, case: Case) {
        use crate::points::Picture;
        use crate::store::{movie_slot, SelectionEntry};
        use crate::torrents::fixtures::{added_directly, film, film_file};
        use crate::turned_away::{Reason, Scope, TurnedAwayRow};
        const GB: u64 = 1_000_000_000;
        let path =
            |source: &str| format!("Alpha.2010.1080p.{source}/Alpha.2010.1080p.{source}.mkv");
        // The debrid service's listing of the copy `n`, which says how large it is.
        let listed = async |n: u64, path: String, bytes: u64| {
            let listed = crate::rd_client::TorrentInfo {
                bytes,
                files: vec![crate::rd_client::TorrentFile {
                    id: 1,
                    path,
                    bytes,
                    selected: 1,
                }],
                ..info(&hash(n), "Alpha")
            };
            let row = vec![(listed.id.clone(), listed)];
            store.put_infos(row).await.unwrap();
        };
        for (n, source, source_tier) in [(1, "BluRay", 6_000), (2, "WEB", 3_000)] {
            let quality = QualitySummary {
                cached: true,
                resolution: 1080,
                source_tier,
                ..Default::default()
            };
            let larger = case.web_is_larger() && n == 2;
            let bytes = if larger { 9 * GB } else { 8 * GB };
            let file = crate::torrents::FileRecord {
                quality: Some(quality),
                ..film_file(&path(source), bytes, 1)
            };
            let alpha = crate::languages::fixtures::in_english(film(1, "Alpha", "2010"));
            hold_torrent(store, &hash(n), added_directly(vec![alpha], vec![file])).await;
            if case.web_is_larger() {
                listed(n, path(source), bytes).await;
            }
        }
        if matches!(case, Case::SlotOnAnotherFilm | Case::LargestIsOnlyShown) {
            let shown_only = case == Case::LargestIsOnlyShown;
            let (id, name) = if shown_only {
                (1, "Alpha")
            } else {
                (9, "Hotel")
            };
            let title = crate::languages::fixtures::in_english(film(id, name, "2010"));
            let file = film_file("Third.mkv", 10 * GB, id);
            let third = crate::torrents::TorrentRecord {
                shown_only,
                ..added_directly(vec![title], vec![file])
            };
            hold_torrent(store, &hash(3), third).await;
            listed(3, "Third.mkv".into(), 10 * GB).await;
        }
        let read = |sound: &str, picture| crate::probe::Probed {
            tracks: crate::languages::fixtures::mkv(&[sound], &["eng"]),
            video: crate::probe::Video {
                picture,
                ..Default::default()
            },
        };
        let bluray = match case {
            Case::RuledOutOnceRead => Some(read("eng", Some(Picture::DolbyVisionOnly))),
            Case::WrongSound => Some(read("rus", None)),
            _ if case.is_unreadable() => Some(read("rus", None)),
            _ => None,
        };
        if let Some(bluray) = bluray {
            for (n, source, probed) in [(1, "BluRay", bluray), (2, "WEB", read("eng", None))] {
                store
                    .put_reading(hash(n), path(source), 8 * GB, probed, 1)
                    .await
                    .unwrap();
            }
        }
        let slot_on = match case {
            Case::SlotOnTheOther => Some((2, path("WEB"))),
            Case::SlotOnNone => Some((3, path("WEB"))),
            Case::SlotOnUnservable => Some((1, path("BluRay"))),
            Case::SlotOnAnotherFilm => Some((3, "Third.mkv".to_string())),
            _ => None,
        };
        if let Some((n, file_path)) = slot_on {
            let entry = SelectionEntry {
                hash: hash(n),
                file_path,
            };
            store.put_selection(movie_slot(1), entry).await.unwrap();
        }
        if case == Case::SlotOnUnservable {
            store.put_raw_row("corrections", &hash(1), b"not a correction");
        }
        if case.is_turned_away() {
            let row = TurnedAwayRow {
                hash: hash(1),
                name: None,
                scope: Scope::Everything,
                titles: vec![],
                reason: Reason::PoorPicture,
                by: "ada".into(),
                by_name: "Ada".into(),
                at: 1,
            };
            store.turn_away(vec![row]).await.unwrap();
        }
        if case.is_unreadable() {
            store.make_json_table_unreadable("file_languages");
        }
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
            in_a_set(Some(1), 2, true),
            in_a_set(None, 24, true),
            in_a_set(None, 3, false),
            CardStatus::InAnUnsplitSet,
            CardStatus::Unmatched,
            CardStatus::SetAside,
            CardStatus::NotInLibrary,
        ]
    }

    /// The status of a title a set keeps, `named` naming the film the set keeps it with.
    fn in_a_set(named: Option<u64>, titles_in_set: usize, all_films: bool) -> CardStatus {
        CardStatus::InASet(StaysWith {
            named: named.map(|id| (MediaType::Movie, id)),
            titles_in_set,
            all_films,
        })
    }

    /// Decision 22 of the releases design: a title the library holds whose pick is on its way
    /// reads "Fetching", listed or not, where it would read "Listed" or "Kept"; a title it holds no
    /// copy of keeps its own state, and a leaving title stays "Leaving".
    #[test]
    fn a_held_title_whose_pick_is_on_its_way_is_fetching() {
        let facts = |listed: bool, in_library: bool, leaving_since: Option<u64>| TitleFacts {
            listed,
            kept: listed,
            in_library,
            available: in_library,
            leaving_since,
            stays_with: None,
            in_an_unsplit_set: false,
            missed: false,
            looks_again_on: None,
            cannot_fetch: false,
            pick_on_its_way: true,
        };
        let with = |f: TitleFacts| status_of(&f, 604_800);
        assert_eq!(with(facts(true, true, None)), CardStatus::Fetching);
        assert_eq!(with(facts(false, true, None)), CardStatus::Fetching);
        assert_eq!(with(facts(true, false, None)), CardStatus::Waiting);
        assert_eq!(
            with(facts(false, true, Some(100))),
            CardStatus::Leaving { on: 100 + 604_800 }
        );
        assert_eq!(
            with(TitleFacts {
                pick_on_its_way: false,
                ..facts(true, true, None)
            }),
            CardStatus::Kept
        );
    }

    #[test]
    fn status_precedence() {
        let base = || TitleFacts {
            listed: false,
            kept: false,
            in_library: true,
            available: true,
            leaving_since: None,
            stays_with: None,
            in_an_unsplit_set: false,
            missed: false,
            looks_again_on: None,
            cannot_fetch: false,
            pick_on_its_way: false,
        };
        let with = |f: TitleFacts| status_of(&f, 604_800);
        // Rule 57: a set that keeps a title on no list says so in place of "Leaving".
        let set = StaysWith {
            named: Some((MediaType::Movie, 10764)),
            titles_in_set: 2,
            all_films: true,
        };
        assert_eq!(
            with(TitleFacts {
                stays_with: Some(set.clone()),
                leaving_since: Some(100),
                ..base()
            }),
            CardStatus::InASet(set.clone())
        );
        assert_eq!(
            with(TitleFacts {
                stays_with: Some(set.clone()),
                ..base()
            }),
            CardStatus::InASet(set.clone())
        );
        // Ruling 23: a set DMM could not split keeps a title on no list for good, so it says so in
        // place of "Leaving" and of another set that keeps the title for a while.
        assert_eq!(
            with(TitleFacts {
                in_an_unsplit_set: true,
                stays_with: Some(set.clone()),
                leaving_since: Some(100),
                ..base()
            }),
            CardStatus::InAnUnsplitSet
        );
        // A listed title is said by its list, whatever set holds it.
        assert_eq!(
            with(TitleFacts {
                listed: true,
                stays_with: Some(set),
                in_an_unsplit_set: true,
                ..base()
            }),
            CardStatus::Listed
        );
        assert_eq!(
            with(TitleFacts {
                leaving_since: Some(100),
                ..base()
            }),
            CardStatus::Leaving { on: 604_900 }
        );
        assert_eq!(
            with(TitleFacts {
                in_library: false,
                available: false,
                ..base()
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
                ..base()
            }),
            CardStatus::Waiting
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                available: false,
                ..base()
            }),
            CardStatus::Fetching
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                available: false,
                missed: true,
                ..base()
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
                ..base()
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
                    ..base()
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
                ..base()
            }),
            CardStatus::Fetching
        );
        // Unlisted, the mark says nothing.
        assert_eq!(
            with(TitleFacts {
                in_library: false,
                available: false,
                cannot_fetch: true,
                ..base()
            }),
            CardStatus::NotInLibrary
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                kept: true,
                ..base()
            }),
            CardStatus::Kept
        );
        assert_eq!(
            with(TitleFacts {
                listed: true,
                ..base()
            }),
            CardStatus::Listed
        );
    }

    /// Rules 7 and 8: a copy is on its way while its record is `Pending` or the last listing showed
    /// its torrent not complete, available when it is `Verified`, among the stored details and
    /// shown complete, and gone when it is `Verified` and its torrent is neither among the stored
    /// details nor shown unfinished. One whose files are lost is lost whatever else holds.
    #[test]
    fn a_copys_standing_for_each_record_details_and_listing() {
        use CopyStanding::{Available, Gone, Lost, OnItsWay};
        for (status, in_details, shown, standing) in [
            (OwnedStatus::Pending, false, Shown::Whole, OnItsWay),
            (OwnedStatus::Pending, false, Shown::Unfinished, OnItsWay),
            (OwnedStatus::Pending, false, Shown::Lost, Lost),
            (OwnedStatus::Pending, true, Shown::Whole, OnItsWay),
            (OwnedStatus::Pending, true, Shown::Unfinished, OnItsWay),
            (OwnedStatus::Pending, true, Shown::Lost, Lost),
            (OwnedStatus::Verified, false, Shown::Whole, Gone),
            (OwnedStatus::Verified, false, Shown::Unfinished, OnItsWay),
            (OwnedStatus::Verified, false, Shown::Lost, Lost),
            (OwnedStatus::Verified, true, Shown::Whole, Available),
            (OwnedStatus::Verified, true, Shown::Unfinished, OnItsWay),
            (OwnedStatus::Verified, true, Shown::Lost, Lost),
        ] {
            assert_eq!(
                copy_standing(status, in_details, shown),
                standing,
                "{status:?}, in the details: {in_details}, {shown:?}"
            );
        }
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
        // Finding 39 of the follow-up: with two others or more the line still parses.
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Sam", "James", "Jo"]), true),
            "On your list and on James's and Jo's"
        );
        assert_eq!(
            reason_text(
                &CardStatus::Listed,
                &n(&["Sam", "Alex", "James", "Jo"]),
                true
            ),
            "On your list and on Alex's, James's and Jo's"
        );
        assert_eq!(
            reason_text(&CardStatus::Kept, &n(&["Sam", "James", "Jo"]), true),
            "On your list and on James's and Jo's, kept forever"
        );
        assert_eq!(
            reason_text(&CardStatus::Listed, &n(&["Alex", "James", "Jo"]), false),
            "On Alex's, James's and Jo's lists"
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

    /// Rule 57 and ruling 10: a card of a title a set keeps names the set's one kept title, or
    /// gives the set's size when it keeps several or the name is not known, in films, or in
    /// titles when the set holds a show; the title's page and My watchlist say it as a sentence.
    #[test]
    fn a_title_a_set_keeps_says_which_set_and_why_it_stays() {
        let one = StaysWith {
            named: Some((MediaType::Movie, 10764)),
            titles_in_set: 24,
            all_films: true,
        };
        let films = StaysWith {
            named: None,
            ..one.clone()
        };
        let titles = StaysWith {
            named: None,
            titles_in_set: 3,
            all_films: false,
        };
        assert_eq!(
            in_a_set_line(&one, Some("Quantum of Solace")),
            "In a set with Quantum of Solace, so it stays"
        );
        assert_eq!(
            in_a_set_line(&films, None),
            "In a set of 24 films, so it stays"
        );
        assert_eq!(
            in_a_set_line(&titles, None),
            "In a set of 3 titles, so it stays"
        );
        assert_eq!(
            in_a_set_line(&one, None),
            "In a set of 24 films, so it stays",
            "a kept title whose name is not known is not named"
        );
        assert_eq!(
            in_a_set_sentence(&one, Some("Quantum of Solace")),
            "It is on no list, but stays: it is part of a set with Quantum of Solace, and leaves \
             when the set does."
        );
        assert_eq!(
            in_a_set_sentence(&films, None),
            "It is on no list, but stays: it is part of a set of 24 films, and leaves when the set \
             does."
        );
        assert_eq!(
            in_a_set_sentence(&titles, None),
            "It is on no list, but stays: it is part of a set of 3 titles, and leaves when the set \
             does."
        );
        assert_eq!(
            reason_text(&CardStatus::InASet(titles), &[], false),
            "In a set of 3 titles, so it stays"
        );
        assert_eq!(a_set_of(2, true), "a set of 2 films");
        assert_eq!(a_set_of(2, false), "a set of 2 titles");
    }

    /// Ruling 23: a title on no list whose copy is in a set DMM could not split says on its card
    /// that it stays, and its page and My watchlist say why as a sentence.
    #[test]
    fn a_title_in_a_set_dmm_could_not_split_says_why_it_stays() {
        assert_eq!(
            reason_text(&CardStatus::InAnUnsplitSet, &[], false),
            "In a set DMM could not split, so it stays"
        );
        assert_eq!(
            UNSPLIT_SET_SENTENCE,
            "It is on no list, but stays: its copy is in a set whose other films DMM could not \
             tell apart, and DMM never removes such a set."
        );
    }

    /// Findings 34, 37 and 39 of the follow-up: the line of each state of a listed title, with the
    /// names in every form a card outside My watchlist gives them, the viewer's list with none,
    /// one, two and three others, and with no name to give.
    #[test]
    fn the_lines_of_a_listed_titles_states_name_whose_list_it_is_on() {
        let n = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let on = 1_765_000_000;
        let day = short_date(on);
        for (status, then) in [
            (CardStatus::Kept, "kept forever".to_string()),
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
                    n(&["Sam", "James", "Jo"]),
                    true,
                    "On your list and on James's and Jo's",
                ),
                (
                    n(&["Sam", "Alex", "James", "Jo"]),
                    true,
                    "On your list and on Alex's, James's and Jo's",
                ),
                (n(&["Alex"]), false, "On Alex's list"),
                (n(&["Alex", "Jo"]), false, "On Alex's and Jo's lists"),
                (
                    n(&["Alex", "James", "Jo"]),
                    false,
                    "On Alex's, James's and Jo's lists",
                ),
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

    /// Rules 10 to 12 of the watchlist-fetch-states design: an episode no available copy supplies
    /// has a state when the plan names it or a copy of it is on its way, the first of "Cannot be
    /// fetched", "Not found yet", "Fetching" and "Waiting" that fits. An episode an available copy
    /// supplies, or one only a gone copy holds, has none; a show whose available copy's episodes
    /// could not be read, or with no available copy, gives no episode a state.
    #[test]
    fn an_episodes_state_comes_from_the_plan_its_slot_and_the_shows_copies() {
        use CopyStanding::{Available, Gone, OnItsWay};
        use FetchState::*;
        let season_one: Vec<(u32, u32)> = (1..=6).map(|e| (1, e)).collect();
        let held = (season_one, Available);
        let no_miss = HashSet::new();
        let missed = HashSet::from([(2, 5)]);
        let states = |plan: &[(u32, u32)],
                      marked: bool,
                      missed: &HashSet<(u32, u32)>,
                      copies: &[(Vec<(u32, u32)>, CopyStanding)]| {
            episode_states(&ShowFacts {
                plan: Some(plan),
                marked,
                missed,
                copies,
            })
        };
        let only_held = [held.clone()];

        // The plan names it, and nothing else is known of it: it waits.
        assert_eq!(
            states(&[(2, 5)], false, &no_miss, &only_held),
            [((2, 5), Waiting)]
        );
        // Its slot holds a miss: not found yet.
        assert_eq!(
            states(&[(2, 5)], false, &missed, &only_held),
            [((2, 5), NotFoundYet)]
        );
        // The show is marked: every episode the plan names cannot be fetched, one with a miss too.
        assert_eq!(
            states(&[(2, 5), (2, 6)], true, &missed, &only_held),
            [((2, 5), CannotBeFetched), ((2, 6), CannotBeFetched)]
        );
        // A copy on its way holds an episode the plan does not name: it is being fetched, and the
        // states come sorted by episode.
        let coming = [held.clone(), (vec![(2, 6)], OnItsWay)];
        assert_eq!(
            states(&[(2, 5)], false, &no_miss, &coming),
            [((2, 5), Waiting), ((2, 6), Fetching)]
        );
        assert_eq!(
            episode_states(&ShowFacts {
                plan: None,
                marked: false,
                missed: &no_miss,
                copies: &coming,
            }),
            [((2, 6), Fetching)]
        );
        // A copy on its way holds an episode the plan still names and whose slot holds a miss: not
        // found yet comes first.
        let coming = [held.clone(), (vec![(2, 5)], OnItsWay)];
        assert_eq!(
            states(&[(2, 5)], false, &missed, &coming),
            [((2, 5), NotFoundYet)]
        );
        // A special on a copy on its way is not an episode DMM wants, as the episode monitor never
        // wants one: no state, beside a regular episode the same copy brings.
        let pack = [held.clone(), (vec![(0, 3), (2, 1)], OnItsWay)];
        assert_eq!(states(&[], false, &no_miss, &pack), [((2, 1), Fetching)]);
        let only_a_special = [held.clone(), (vec![(0, 3)], OnItsWay)];
        assert!(states(&[], false, &no_miss, &only_a_special).is_empty());
        // An available copy holds what the plan still names: no state.
        let arrived = [held.clone(), (vec![(2, 5)], Available)];
        assert!(states(&[(2, 5)], false, &missed, &arrived).is_empty());
        // A gone copy holds an episode the plan does not name: no state.
        let gone = [held.clone(), (vec![(3, 1)], Gone)];
        assert!(states(&[], false, &no_miss, &gone).is_empty());
        // Rule 11: an available copy whose episodes DMM could not read may hold the very episodes
        // the plan names, so no episode has a state, beside a copy that names its episodes too.
        let unread = (Vec::new(), Available);
        let plan = [(2, 1), (2, 2), (2, 3)];
        assert!(states(&plan, false, &no_miss, std::slice::from_ref(&unread)).is_empty());
        assert!(states(&plan, false, &no_miss, &[held, unread]).is_empty());
        // Rule 12: with no available copy the show has the title's state.
        let none_available = [(vec![(1, 1)], OnItsWay), (vec![(1, 2)], Gone)];
        assert!(states(&plan, false, &missed, &none_available).is_empty());
    }

    /// Rule 14 of the watchlist-fetch-states design: a show's line names the episodes of each
    /// state, in the order of rule 13, up to three by their codes and beyond that by their number,
    /// in the words of a title's state. "DMM keeps looking." ends a line with an episode not found,
    /// and "The show's details are incomplete." one with an episode that cannot be fetched.
    #[test]
    fn a_shows_line_names_its_missing_episodes_by_state() {
        let missing = |state: FetchState, episodes: &[(u32, u32)]| Missing {
            state,
            episodes: episodes.to_vec(),
        };
        let cases = [
            (
                vec![missing(FetchState::NotFoundYet, &[(2, 5)])],
                "S02E05 not found yet. DMM keeps looking.",
            ),
            (
                vec![missing(FetchState::Waiting, &[(2, 5), (2, 6)])],
                "S02E05 and S02E06 waiting to be fetched",
            ),
            (
                vec![missing(FetchState::Fetching, &[(2, 5), (2, 6), (2, 7)])],
                "S02E05, S02E06 and S02E07 being fetched",
            ),
            (
                vec![missing(
                    FetchState::Waiting,
                    &[(2, 5), (2, 6), (2, 7), (2, 8), (2, 9)],
                )],
                "5 episodes waiting to be fetched",
            ),
            (
                vec![
                    missing(FetchState::NotFoundYet, &[(2, 5)]),
                    missing(FetchState::Waiting, &[(2, 6), (2, 7)]),
                ],
                "S02E05 not found yet, S02E06 and S02E07 waiting to be fetched. DMM keeps looking.",
            ),
            (
                vec![missing(FetchState::CannotBeFetched, &[(2, 5)])],
                "S02E05 cannot be fetched. The show's details are incomplete.",
            ),
            (
                vec![
                    missing(FetchState::CannotBeFetched, &[(2, 1)]),
                    missing(FetchState::Fetching, &[(2, 2)]),
                ],
                "S02E01 cannot be fetched, S02E02 being fetched. The show's details are incomplete.",
            ),
        ];
        for (missing, words) in cases {
            assert_eq!(missing_words(&missing), words, "{missing:?}");
        }
    }

    /// The four states are declared in the order of rule 13, and each is a title's status and back.
    #[test]
    fn a_fetch_state_is_a_titles_status_and_back() {
        use FetchState::*;
        assert!(CannotBeFetched < NotFoundYet && NotFoundYet < Fetching && Fetching < Waiting);
        for state in [CannotBeFetched, NotFoundYet, Fetching, Waiting] {
            assert_eq!(FetchState::of_status(&state.status()), Some(state));
        }
        assert_eq!(
            NotFoundYet.status(),
            CardStatus::NotFoundYet { again: None }
        );
        assert_eq!(
            FetchState::of_status(&CardStatus::NotFoundYet {
                again: Some(1_700_000_000)
            }),
            Some(NotFoundYet)
        );
        for status in [
            CardStatus::Listed,
            CardStatus::Kept,
            CardStatus::Leaving { on: 1 },
            CardStatus::NotInLibrary,
        ] {
            assert_eq!(FetchState::of_status(&status), None, "{status:?}");
        }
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

    /// Finding 39 of the follow-up: on My watchlist, where every title is the viewer's, a card's
    /// line names only the others who list the title, never "your list". A state comes first,
    /// with a capital, and the others follow after a comma, or as a sentence of their own after
    /// words that end in a full stop. A plain listed title nobody else lists has no line.
    #[test]
    fn on_my_watchlist_a_cards_line_names_only_the_others_who_list_the_title() {
        let n = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let on = 1_765_000_000;
        let day = short_date(on);
        let others = [
            n(&[]),
            n(&["Jo"]),
            n(&["James", "Jo"]),
            n(&["Alex", "James", "Jo"]),
        ];
        let lines = |a: &str, b: &str, c: &str, d: &str| {
            [a, b, c, d].map(|s| (!s.is_empty()).then(|| s.to_string()))
        };
        let missed_later = |also: &str| format!("Not found yet. DMM looks again on {day}.{also}");
        for (status, want) in [
            (
                CardStatus::Listed,
                lines(
                    "",
                    "Also on Jo's list",
                    "Also on James's and Jo's lists",
                    "Also on Alex's, James's and Jo's lists",
                ),
            ),
            (
                CardStatus::Kept,
                lines(
                    "Kept forever",
                    "Kept forever, also on Jo's list",
                    "Kept forever, also on James's and Jo's lists",
                    "Kept forever, also on Alex's, James's and Jo's lists",
                ),
            ),
            (
                CardStatus::Waiting,
                lines(
                    "Waiting to be fetched",
                    "Waiting to be fetched, also on Jo's list",
                    "Waiting to be fetched, also on James's and Jo's lists",
                    "Waiting to be fetched, also on Alex's, James's and Jo's lists",
                ),
            ),
            (
                CardStatus::Fetching,
                lines(
                    "Being fetched",
                    "Being fetched, also on Jo's list",
                    "Being fetched, also on James's and Jo's lists",
                    "Being fetched, also on Alex's, James's and Jo's lists",
                ),
            ),
            (
                CardStatus::NotFoundYet { again: None },
                lines(
                    "Not found yet. DMM keeps looking.",
                    "Not found yet. DMM keeps looking. Also on Jo's list.",
                    "Not found yet. DMM keeps looking. Also on James's and Jo's lists.",
                    "Not found yet. DMM keeps looking. Also on Alex's, James's and Jo's lists.",
                ),
            ),
            (
                CardStatus::NotFoundYet { again: Some(on) },
                lines(
                    &missed_later(""),
                    &missed_later(" Also on Jo's list."),
                    &missed_later(" Also on James's and Jo's lists."),
                    &missed_later(" Also on Alex's, James's and Jo's lists."),
                ),
            ),
            // Round 1, W-I1: after a colon the subject is "its details", so the others follow as a
            // sentence of their own, as they do after a full stop.
            (
                CardStatus::CannotBeFetched,
                lines(
                    "Cannot be fetched: its details are incomplete",
                    "Cannot be fetched: its details are incomplete. Also on Jo's list.",
                    "Cannot be fetched: its details are incomplete. Also on James's and Jo's lists.",
                    "Cannot be fetched: its details are incomplete. Also on Alex's, James's and Jo's lists.",
                ),
            ),
        ] {
            for (others, want) in others.iter().zip(want) {
                // The viewer keeps whatever is kept here, so no other's keep is named.
                let line = own_list_line(&status, others, &[]);
                assert_eq!(line, want, "{status:?} {others:?}");
                if let Some(line) = line {
                    assert!(!line.contains("your list"), "{line}");
                    crate::ui::html::wording::assert_wording(&line);
                }
            }
        }
    }

    /// Finding 39 of the follow-up: a card made ready for My watchlist leaves the viewer out of
    /// its listers, so it draws no initial of theirs, and says the line of [`own_list_line`],
    /// which is empty for a plain title nobody else lists.
    #[test]
    fn a_card_on_my_watchlist_leaves_the_viewer_out_of_its_listers() {
        let card = |status: CardStatus, names: &[&str]| Card {
            title_ref: Some((MediaType::Movie, 1)),
            title: "Alpha".into(),
            year: None,
            poster: None,
            reason: reason_text(
                &status,
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                true,
            ),
            kept_by_me: status == CardStatus::Kept,
            status,
            lister_names: names.iter().map(|s| s.to_string()).collect(),
            keeper_names: Vec::new(),
            set_with: None,
            detail: None,
            on_my_list: true,
            notes: Vec::new(),
            progress: None,
            coming: None,
            group_order: None,
            missing: Vec::new(),
            copy: None,
        };
        let shared = card(CardStatus::Kept, &["Sam", "James", "Jo"]).on_own_list();
        assert_eq!(shared.lister_names, ["James", "Jo"]);
        assert_eq!(
            shared.reason,
            "Kept forever, also on James's and Jo's lists"
        );
        let alone = card(CardStatus::Listed, &["Sam"]).on_own_list();
        assert!(alone.lister_names.is_empty());
        assert_eq!(alone.reason, "");
        // Round 1, W-M3: a title only Jo keeps says whose keep it is.
        let theirs = Card {
            kept_by_me: false,
            keeper_names: vec!["Jo".into()],
            ..card(CardStatus::Kept, &["Sam", "James", "Jo"])
        }
        .on_own_list();
        assert_eq!(
            theirs.reason,
            "Also on James's and Jo's lists, kept forever by Jo"
        );
    }

    /// Round 1, W-M3: a kept title the viewer lists and does not keep says whose keep it is, so
    /// the line does not read as the viewer's own mark above their "Keep forever". Where the
    /// viewer keeps it, whoever else does, and where the viewer does not list it, the words stay
    /// as they were.
    #[test]
    fn a_title_the_viewer_lists_and_only_others_keep_says_whose_keep_it_is() {
        let n = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let kept = CardStatus::Kept;
        // On My watchlist: the others who list the title, and those of them who keep it.
        for (others, keepers, says) in [
            (
                n(&["Jo"]),
                n(&["Jo"]),
                "Also on Jo's list, where it is kept forever",
            ),
            (
                n(&["James", "Jo"]),
                n(&["Jo"]),
                "Also on James's and Jo's lists, kept forever by Jo",
            ),
            (
                n(&["James", "Jo"]),
                n(&["James", "Jo"]),
                "Also on James's and Jo's lists, kept forever by both",
            ),
            (
                n(&["Alex", "James", "Jo"]),
                n(&["James", "Jo"]),
                "Also on Alex's, James's and Jo's lists, kept forever by James and Jo",
            ),
            (
                n(&["Alex", "James", "Jo"]),
                n(&["Alex", "James", "Jo"]),
                "Also on Alex's, James's and Jo's lists, kept forever by Alex, James and Jo",
            ),
        ] {
            let line = own_list_line(&kept, &others, &keepers);
            assert_eq!(line.as_deref(), Some(says), "{others:?} {keepers:?}");
            crate::ui::html::wording::assert_wording(says);
        }
        // The viewer keeps it: the words stay, whoever else keeps it.
        assert_eq!(
            own_list_line(&kept, &n(&["Jo"]), &[]).as_deref(),
            Some("Kept forever, also on Jo's list")
        );
        // Elsewhere, the same after the lists.
        for (names, keepers, says) in [
            (
                n(&["Sam", "Jo"]),
                n(&["Jo"]),
                "On your list and Jo's, kept forever by Jo",
            ),
            (
                n(&["Sam", "James", "Jo"]),
                n(&["Jo"]),
                "On your list and on James's and Jo's, kept forever by Jo",
            ),
            (
                n(&["Sam", "James", "Jo"]),
                n(&["James", "Jo"]),
                "On your list and on James's and Jo's, kept forever by James and Jo",
            ),
        ] {
            assert_eq!(
                card_reason(&kept, &names, true, &keepers),
                says,
                "{names:?} {keepers:?}"
            );
            crate::ui::html::wording::assert_wording(says);
        }
        // The viewer keeps it, or does not list it: as before.
        assert_eq!(
            card_reason(&kept, &n(&["Sam", "Jo"]), true, &[]),
            "On your list and Jo's, kept forever"
        );
        assert_eq!(
            card_reason(&kept, &n(&["James", "Jo"]), false, &n(&["Jo"])),
            "On James's and Jo's lists, kept forever"
        );
        // Any other state says what it said.
        assert_eq!(
            card_reason(&CardStatus::Listed, &n(&["Sam", "Jo"]), true, &n(&["Jo"])),
            "On your list and Jo's"
        );
    }

    /// Round 1, W-M2: a show with nothing finished and an episode under way says where the viewer
    /// stopped in its progress line, so the card has no second line saying it again.
    #[test]
    fn a_show_with_nothing_finished_says_where_the_viewer_stopped_once() {
        let mut w = TitleWatch::default();
        w.apply(ItemWatch {
            season: 1,
            episode: 1,
            played: false,
            position_secs: 600,
            last_played_at: Some(1_000),
        });
        let record = TitleRecord {
            next_episode: Some(NextEpisode {
                season: 1,
                episode: 5,
                air_date: "2026-12-03".into(),
            }),
            ..show(Some(ShowStatus::Returning), Some(8), Some(4))
        };
        let p = progress(MediaType::Show, Some(&w), Some(&record));
        assert_eq!(
            (p.stage, p.text.as_str()),
            (Stage::Continuing, "Partway through S01E01")
        );
        assert_eq!(
            coming_line(&MediaType::Show, &p, Some(&w), Some(&record), noon(11, 30)),
            None
        );
        // With an episode finished, the progress line counts and the line under it says where.
        w.apply(ItemWatch {
            season: 1,
            episode: 2,
            played: true,
            position_secs: 0,
            last_played_at: Some(2_000),
        });
        let p = progress(MediaType::Show, Some(&w), Some(&record));
        assert_eq!(p.text, "1 of 4 watched");
        assert_eq!(
            coming_line(&MediaType::Show, &p, Some(&w), Some(&record), noon(11, 30)).as_deref(),
            Some("Last watched S01E02")
        );
    }

    /// Finding 40 of the follow-up: where the viewer stopped in a show. The episode played last
    /// is the one with the latest time, or with no time the highest episode, also between
    /// episodes played at one time; it is "Partway through" when it has a resume position, and
    /// "Last watched" when it was watched to the end. Specials are not counted, as the progress
    /// line does not count them.
    #[test]
    fn a_show_says_where_the_viewer_stopped() {
        let item = |season, episode, played, position_secs, at: Option<u64>| ItemWatch {
            season,
            episode,
            played,
            position_secs,
            last_played_at: at,
        };
        let state = |items: Vec<ItemWatch>| {
            let mut w = TitleWatch::default();
            for i in items {
                w.apply(i);
            }
            w
        };
        for (items, says) in [
            // With times: the latest.
            (
                vec![
                    item(1, 5, true, 0, Some(1_000)),
                    item(1, 6, true, 0, Some(2_000)),
                    item(1, 4, true, 0, Some(1_500)),
                ],
                Some("Last watched S01E06"),
            ),
            // An unfinished episode played after a finished one.
            (
                vec![
                    item(1, 6, true, 0, Some(1_000)),
                    item(1, 7, false, 600, Some(2_000)),
                ],
                Some("Partway through S01E07"),
            ),
            // A finished episode played after an unfinished one, as a viewer going back does.
            (
                vec![
                    item(1, 7, false, 600, Some(1_000)),
                    item(1, 3, true, 0, Some(2_000)),
                ],
                Some("Last watched S01E03"),
            ),
            // A played mark with a resume position is not watched to the end.
            (
                vec![
                    item(1, 1, true, 0, Some(1_000)),
                    item(1, 2, true, 900, Some(2_000)),
                ],
                Some("Partway through S01E02"),
            ),
            // One time for every episode: the highest of them.
            (
                vec![
                    item(1, 6, true, 0, Some(1_000)),
                    item(2, 1, true, 0, Some(1_000)),
                    item(1, 8, true, 0, Some(1_000)),
                ],
                Some("Last watched S02E01"),
            ),
            // Without times: the highest episode, finished or not.
            (
                vec![
                    item(1, 4, true, 0, None),
                    item(1, 5, true, 0, None),
                    item(1, 2, true, 0, None),
                ],
                Some("Last watched S01E05"),
            ),
            (
                vec![item(1, 5, true, 0, None), item(1, 6, false, 300, None)],
                Some("Partway through S01E06"),
            ),
            // An episode with a time was played after one with none.
            (
                vec![item(2, 1, true, 0, None), item(1, 8, true, 0, Some(500))],
                Some("Last watched S01E08"),
            ),
            // A special played last does not count.
            (
                vec![
                    item(1, 4, true, 0, Some(1_000)),
                    item(0, 1, true, 0, Some(3_000)),
                ],
                Some("Last watched S01E04"),
            ),
            (vec![item(0, 1, true, 0, Some(3_000))], None),
            (vec![], None),
        ] {
            let watch = state(items.clone());
            assert_eq!(stopped_text(&watch).as_deref(), says, "{items:?}");
            if let Some(says) = says {
                crate::ui::html::wording::assert_wording(says);
            }
        }
    }

    /// Finding 16 of the follow-up: the order inside each group of My watchlist. "Continue
    /// watching" and "Watched" put the title played most recently first, "Up to date" the show
    /// whose next episode or season comes soonest, and "Not started" the title put on the list
    /// most recently. A title with nothing to order it by comes after those with something, and
    /// ties and titles with nothing fall back to the name.
    #[test]
    fn each_group_of_my_watchlist_has_an_order_of_its_own() {
        let day = |d: u32| chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let card = |name: &str, id: u64, order: GroupOrder| Card {
            title_ref: Some((MediaType::Show, id)),
            title: name.into(),
            year: None,
            poster: None,
            status: CardStatus::Listed,
            lister_names: vec!["Sam".into()],
            keeper_names: Vec::new(),
            set_with: None,
            reason: String::new(),
            detail: None,
            on_my_list: true,
            kept_by_me: false,
            notes: Vec::new(),
            progress: None,
            coming: None,
            group_order: Some(order),
            missing: Vec::new(),
            copy: None,
        };
        let played = |at: Option<u64>| GroupOrder {
            last_played: at,
            ..GroupOrder::default()
        };
        let airs = |on: Option<chrono::NaiveDate>| GroupOrder {
            next_day: on,
            ..GroupOrder::default()
        };
        let listed = |at: Option<u64>| GroupOrder {
            listed_at: at,
            ..GroupOrder::default()
        };
        let names = |cards: &[Card]| cards.iter().map(|c| c.title.clone()).collect::<Vec<_>>();
        // The cards come in in the library's order, by name.
        for stage in [Stage::Continuing, Stage::Watched] {
            let mut cards = vec![
                card("Alpha", 1, played(None)),
                card("Bravo", 2, played(Some(1_000))),
                card("Charlie", 3, played(Some(3_000))),
                card("Delta", 4, played(Some(1_000))),
                card("Echo", 5, played(None)),
                card("Foxtrot", 6, played(Some(2_000))),
            ];
            in_group_order(stage, &mut cards);
            assert_eq!(
                names(&cards),
                ["Charlie", "Foxtrot", "Bravo", "Delta", "Alpha", "Echo"],
                "{stage:?}"
            );
        }
        let mut cards = vec![
            card("Alpha", 1, airs(None)),
            card("Bravo", 2, airs(Some(day(20)))),
            card("Charlie", 3, airs(Some(day(9)))),
            card("Delta", 4, airs(Some(day(9)))),
            card("Echo", 5, airs(None)),
            card("Foxtrot", 6, airs(Some(day(7)))),
        ];
        in_group_order(Stage::UpToDate, &mut cards);
        assert_eq!(
            names(&cards),
            ["Foxtrot", "Charlie", "Delta", "Bravo", "Alpha", "Echo"]
        );
        let mut cards = vec![
            card("Alpha", 1, listed(None)),
            card("Bravo", 2, listed(Some(10))),
            card("Charlie", 3, listed(Some(30))),
            card("Delta", 4, listed(Some(30))),
            card("Echo", 5, listed(Some(20))),
        ];
        in_group_order(Stage::NotStarted, &mut cards);
        assert_eq!(
            names(&cards),
            ["Charlie", "Delta", "Echo", "Bravo", "Alpha"]
        );
        // Each group reads only its own fact: a card's time of play does not order "Not started".
        let mut cards = vec![
            card(
                "Alpha",
                1,
                GroupOrder {
                    last_played: Some(9_000),
                    ..listed(Some(10))
                },
            ),
            card("Bravo", 2, listed(Some(20))),
        ];
        in_group_order(Stage::NotStarted, &mut cards);
        assert_eq!(names(&cards), ["Bravo", "Alpha"]);
        // Two names that differ only in case keep the library's order, by year.
        let mut cards = vec![
            Card {
                year: Some("2001".into()),
                ..card("alpha", 1, listed(None))
            },
            Card {
                year: Some("1999".into()),
                ..card("Alpha", 2, listed(None))
            },
        ];
        in_group_order(Stage::NotStarted, &mut cards);
        assert_eq!(
            cards
                .iter()
                .map(|c| c.title_ref.clone())
                .collect::<Vec<_>>(),
            [Some((MediaType::Show, 2)), Some((MediaType::Show, 1))]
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
            // A show stopped partway through a regular episode, none finished, is under way and
            // names the episode (round 1 of task 9, W-M2); one stopped in a special only is not;
            // one stopped in an episode beside others finished keeps its count (finding P-I1 of
            // round 1).
            (
                MediaType::Show,
                Some(paused(&[], (1, 1))),
                Some(show(running, Some(8), Some(4))),
                Continuing,
                "Partway through S01E01",
            ),
            (
                MediaType::Show,
                Some(paused(&[], (2, 3))),
                None,
                Continuing,
                "Partway through S02E03",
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
        // Finding 16 of the follow-up: what a person picks up next comes first, so the shows with
        // an episode coming stand before the backlog.
        assert_eq!(
            headings,
            ["Continue watching", "Up to date", "Not started", "Watched"]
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
        // Sam is partway through the show, so the card says where Sam stopped, where it said
        // what airs next (finding 40 of the follow-up).
        assert_eq!(
            card(&as_sam, MediaType::Show, 1),
            (
                Some("3 of 8 watched".to_string()),
                Some("Last watched S01E03".to_string())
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
        // Jo has not started the show, so Jo's card says what airs next.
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

    /// Findings 16 and 40 of the follow-up: a card of a title the viewer lists carries what orders
    /// it inside its group of My watchlist, from the one read of each table: when the viewer last
    /// played any of it, the day a show's next episode airs as the card names it, and when the
    /// title went on the viewer's list. A show the viewer is up to date with keeps the line of
    /// what airs next. A card of a title the viewer does not list carries none, and nor does any
    /// card when the viewer's watch state was not read.
    #[tokio::test]
    async fn a_card_carries_what_orders_it_inside_its_group() {
        use crate::watchlist::{new_entry, EntryOrigin, ListChange};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let jo = person(&l.store, "Jo").await;
        let now = noon(11, 30);
        let next = |air_date: &str| {
            Some(NextEpisode {
                season: 1,
                episode: 9,
                air_date: air_date.into(),
            })
        };
        // 1: a running show Sam is up to date with, the last episode played at 4000.
        l.store
            .put_title(
                MediaType::Show,
                1,
                TitleRecord {
                    next_episode: next("2026-12-03"),
                    ..show(Some(ShowStatus::Returning), Some(10), Some(8))
                },
            )
            .await
            .unwrap();
        // 2: a running show Sam has not started, whose next episode's day has passed.
        l.store
            .put_title(
                MediaType::Show,
                2,
                TitleRecord {
                    next_episode: next("2026-11-29"),
                    ..show(Some(ShowStatus::Returning), Some(10), Some(8))
                },
            )
            .await
            .unwrap();
        for id in [1, 2] {
            hold(&l.store, MediaType::Show, id).await;
        }
        // Sam put show 1 on the list at 10, show 2 at 500 and film 3 at 700; Jo lists film 4.
        for (id, media_type, at) in [
            (1, MediaType::Show, 10),
            (2, MediaType::Show, 500),
            (3, MediaType::Movie, 700),
        ] {
            let entry = new_entry(&sam.id, media_type, id, EntryOrigin::Ui, at, false);
            l.store
                .apply_list_changes(vec![ListChange::Add(entry)], at)
                .await
                .unwrap();
        }
        list(&l.store, &jo, MediaType::Movie, 4, false).await;
        let updates = (1..=8)
            .map(|e| crate::watch_state::WatchUpdate {
                media_type: MediaType::Show,
                tmdb_id: 1,
                item: ItemWatch {
                    season: 1,
                    episode: e,
                    played: true,
                    position_secs: 0,
                    last_played_at: Some(500 * u64::from(e)),
                },
            })
            .collect();
        l.store.merge_watch(sam.id.clone(), updates).await.unwrap();

        let config = l.app.config.get();
        let library = load_library(&l.app, &config, &sam, now).await.unwrap();
        let card = |media_type: MediaType, id: u64| library.card((media_type, id)).unwrap();
        let up_to_date = card(MediaType::Show, 1);
        assert_eq!(
            up_to_date.progress.as_ref().map(|p| p.stage),
            Some(Stage::UpToDate)
        );
        assert_eq!(
            up_to_date.coming.as_deref(),
            Some("S01E09 airs on 3 Dec 2026")
        );
        assert_eq!(
            up_to_date.group_order,
            Some(GroupOrder {
                last_played: Some(4_000),
                next_day: chrono::NaiveDate::from_ymd_opt(2026, 12, 3),
                listed_at: Some(10),
            })
        );
        assert_eq!(
            card(MediaType::Show, 2).group_order,
            Some(GroupOrder {
                last_played: None,
                next_day: None,
                listed_at: Some(500),
            })
        );
        assert_eq!(
            card(MediaType::Movie, 3).group_order,
            Some(GroupOrder {
                last_played: None,
                next_day: None,
                listed_at: Some(700),
            })
        );
        assert_eq!(card(MediaType::Movie, 4).group_order, None);

        l.store
            .put_raw_watch_row(&sam.id, MediaType::Movie, 9, b"from a later build");
        let unread = load_library(&l.app, &config, &sam, now).await.unwrap();
        for (media_type, id) in [(MediaType::Show, 1), (MediaType::Movie, 3)] {
            assert_eq!(unread.card((media_type, id)).unwrap().group_order, None);
        }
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

    /// Finding 49 of the follow-up, as fix round 1 of task 13 rules it: a listed title no run has
    /// tried, with no miss and no mark on any of its slots, whose record, read from TMDB by this
    /// build and young enough to serve, has no IMDB id, cannot be fetched, read from the record
    /// each time and written nowhere. With a record written without a fetch, or one a week old,
    /// it waits; with a miss on one of its slots it is not found yet; with a copy coming in it is
    /// being fetched; with an IMDB id it waits; and a show none of whose episodes has aired reads
    /// as a film does.
    #[tokio::test]
    async fn a_listed_title_whose_record_tmdb_gave_without_an_imdb_id_cannot_be_fetched() {
        use crate::store::movie_slot;
        use crate::titles::{TitleRecord, TITLE_DETAILS_VERSION};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let now = noon(12, 6);
        let day = 86_400;
        let s = &l.store;
        let read = |name: &str, at: u64| TitleRecord {
            title: name.into(),
            fetched_at: at,
            details_version: TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        let put = |media_type: MediaType, id: u64, rec: TitleRecord| async move {
            s.put_title(media_type, id, rec).await.unwrap();
        };
        put(MediaType::Movie, 1, read("One", now - day)).await;
        put(
            MediaType::Movie,
            2,
            TitleRecord {
                title: "Two".into(),
                fetched_at: 0,
                ..Default::default()
            },
        )
        .await;
        put(MediaType::Movie, 3, read("Three", now - 8 * day)).await;
        put(MediaType::Movie, 4, read("Four", now - day)).await;
        s.record_fetch_miss(movie_slot(4), now - day).await.unwrap();
        put(MediaType::Movie, 5, read("Five", now - day)).await;
        s.put_owned(hash(5), record(MediaType::Movie, 5, OwnedStatus::Pending))
            .await
            .unwrap();
        put(
            MediaType::Show,
            6,
            TitleRecord {
                aired_episode_count: Some(0),
                episode_count: Some(8),
                ..read("Six", now - day)
            },
        )
        .await;
        put(
            MediaType::Movie,
            7,
            TitleRecord {
                imdb_id: Some("tt0000007".into()),
                ..read("Seven", now - day)
            },
        )
        .await;
        for (media_type, id) in [
            (MediaType::Movie, 1),
            (MediaType::Movie, 2),
            (MediaType::Movie, 3),
            (MediaType::Movie, 4),
            (MediaType::Movie, 5),
            (MediaType::Show, 6),
            (MediaType::Movie, 7),
        ] {
            list(s, &sam, media_type, id, false).await;
        }

        let config = l.app.config.get();
        let library = load_library(&l.app, &config, &sam, now).await.unwrap();
        let status =
            |media_type: MediaType, id: u64| library.card((media_type, id)).unwrap().status;
        assert_eq!(status(MediaType::Movie, 1), CardStatus::CannotBeFetched);
        assert_eq!(
            library.card((MediaType::Movie, 1)).unwrap().reason,
            "On your list, cannot be fetched: its details are incomplete"
        );
        assert_eq!(status(MediaType::Movie, 2), CardStatus::Waiting);
        assert_eq!(status(MediaType::Movie, 3), CardStatus::Waiting);
        assert_eq!(
            status(MediaType::Movie, 4),
            CardStatus::NotFoundYet { again: None }
        );
        assert_eq!(status(MediaType::Movie, 5), CardStatus::Fetching);
        assert_eq!(status(MediaType::Show, 6), CardStatus::CannotBeFetched);
        assert_eq!(status(MediaType::Movie, 7), CardStatus::Waiting);
        // Nothing was written: the one row is the miss of 4.
        let rows: Vec<String> = s.all_fetch_misses().await.into_keys().collect();
        assert_eq!(rows, [movie_slot(4)]);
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
        // A torrent the library could not identify, shown under its own name.
        let meta = MediaMetadata {
            title: "Some Unknown Thing".into(),
            year: None,
            media_type: MediaType::Movie,
            external_id: None,
        };
        l.store
            .put_matches(vec![(
                "id-x".into(),
                info(&hash(99), "Some Unknown Thing.mkv"),
                meta,
            )])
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

    /// The unmatched items are the torrents whose record holds no title (rule 7), one item for
    /// each, named as the debrid service lists it, also when it lists the torrent twice. A record
    /// whose torrent the listing no longer shows is not in the library, and a torrent whose record
    /// holds a title is no unmatched item, also when it is only shown.
    #[tokio::test]
    async fn a_torrent_that_holds_no_title_is_listed_as_unmatched() {
        use crate::torrents::fixtures::{added_directly, film, unplaced};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let nothing = added_directly(Vec::new(), vec![unplaced("Home Video.mkv", 900_000_000)]);
        l.store
            .put_torrent(hash(90), nothing.clone())
            .await
            .unwrap();
        let unread = MediaMetadata {
            title: String::new(),
            year: None,
            media_type: MediaType::Movie,
            external_id: None,
        };
        l.store
            .put_matches(
                ["id-a", "id-b"]
                    .into_iter()
                    .map(|id| {
                        (
                            id.to_string(),
                            info(&hash(90), "Home Video.mkv"),
                            unread.clone(),
                        )
                    })
                    .collect(),
            )
            .await
            .unwrap();
        l.store.put_torrent(hash(91), nothing).await.unwrap();
        hold_torrent(
            &l.store,
            &hash(92),
            crate::torrents::TorrentRecord {
                shown_only: true,
                ..added_directly(vec![film(9, "Nine", "2009")], Vec::new())
            },
        )
        .await;

        let cards = library_for(&l, &sam).await.cards();
        let unmatched: Vec<&str> = cards
            .iter()
            .filter(|c| c.status == CardStatus::Unmatched)
            .map(|c| c.title.as_str())
            .collect();
        assert_eq!(unmatched, ["Home Video"]);
        assert!(cards.iter().all(|c| c.title != "Nine"), "{cards:?}");
    }

    /// Rule 34 of the re-match design: an admin's unmatched card carries the address of its copy's
    /// page, and a member's carries none. A copy whose every video file a person set to nothing is
    /// "Set aside", not unmatched, with the same address for an admin.
    #[tokio::test]
    async fn an_admins_unmatched_and_set_aside_cards_lead_to_their_copys_page() {
        use crate::corrections::fixtures::correction;
        use crate::torrents::fixtures::{added_directly, unplaced};
        use crate::torrents::Placement;
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let ada = crate::users::add_user(
            &l.store,
            crate::users::NewUser {
                name: "Ada".into(),
                role: crate::users::Role::Admin,
                password: Some("password1".into()),
                jellyfin: None,
            },
            2,
        )
        .await
        .unwrap();
        for (n, name, bytes) in [
            (93, "Home Video.mkv", 900_000_000),
            (94, "Clip.mkv", 700_000_000),
        ] {
            let rec = added_directly(Vec::new(), vec![unplaced(name, bytes)]);
            l.store.put_torrent(hash(n), rec).await.unwrap();
            let listed = info(&hash(n), name);
            l.store
                .put_infos(vec![(listed.id.clone(), listed)])
                .await
                .unwrap();
        }
        l.store
            .put_corrections(
                hash(94),
                vec![correction(
                    "Clip.mkv",
                    700_000_000,
                    Placement::Film { tmdb_id: 5 },
                    Placement::Nothing { beside: None },
                )],
            )
            .await
            .unwrap();

        let cards = library_for(&l, &ada).await.cards();
        let home = cards.iter().find(|c| c.title == "Home Video").unwrap();
        assert_eq!(home.status, CardStatus::Unmatched);
        assert_eq!(
            home.copy.as_deref(),
            Some(format!("/ui/copy/{}", &hash(93)[..16]).as_str())
        );
        let clip = cards.iter().find(|c| c.title == "Clip").unwrap();
        assert_eq!(clip.status, CardStatus::SetAside);
        assert_eq!(
            clip.reason,
            "Set aside: someone said this is not a film or an episode"
        );
        assert_eq!(
            clip.copy.as_deref(),
            Some(format!("/ui/copy/{}", &hash(94)[..16]).as_str())
        );

        let cards = library_for(&l, &sam).await.cards();
        let home = cards.iter().find(|c| c.title == "Home Video").unwrap();
        assert_eq!(home.status, CardStatus::Unmatched);
        assert_eq!(home.copy, None);
        let clip = cards.iter().find(|c| c.title == "Clip").unwrap();
        assert_eq!(clip.status, CardStatus::SetAside);
        assert_eq!(clip.copy, None);
    }

    /// Ruling 24: an unmatched item whose name cleaning leaves nothing of keeps its raw name for
    /// an admin, and a member reads a neutral name, never a release's or a file's own.
    #[tokio::test]
    async fn a_member_never_reads_the_raw_name_of_an_unmatched_item() {
        use crate::torrents::fixtures::{added_directly, unplaced};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let ada = crate::users::add_user(
            &l.store,
            crate::users::NewUser {
                name: "Ada".into(),
                role: crate::users::Role::Admin,
                password: Some("password1".into()),
                jellyfin: None,
            },
            2,
        )
        .await
        .unwrap();
        for (n, name) in [(95, "00000.mkv"), (96, "Home Video.mkv")] {
            let rec = added_directly(Vec::new(), vec![unplaced(name, 900_000_000)]);
            l.store.put_torrent(hash(n), rec).await.unwrap();
            let listed = info(&hash(n), name);
            l.store
                .put_infos(vec![(listed.id.clone(), listed)])
                .await
                .unwrap();
        }
        let names = |cards: Vec<Card>| {
            let mut names: Vec<String> = cards
                .into_iter()
                .filter(|c| c.status == CardStatus::Unmatched)
                .map(|c| c.title)
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            names(library_for(&l, &ada).await.cards()),
            ["00000.mkv", "Home Video"]
        );
        assert_eq!(
            names(library_for(&l, &sam).await.cards()),
            ["Home Video", "Unnamed item"]
        );
    }

    /// Ruling 4: the corrections are paired with every file of the record at once, so of two
    /// video files of one name and size in two folders, the one correction that names neither
    /// folder sets aside one file, and the copy is not set aside.
    #[test]
    fn one_correction_of_two_files_of_one_name_and_size_sets_aside_one() {
        use crate::corrections::fixtures::correction;
        use crate::torrents::fixtures::{added_directly, unplaced};
        use crate::torrents::Placement;
        let record = added_directly(
            Vec::new(),
            vec![
                unplaced("Holiday/One/Clip.mkv", 700_000_000),
                unplaced("Holiday/Two/Clip.mkv", 700_000_000),
            ],
        );
        let said = vec![correction(
            "Clip.mkv",
            700_000_000,
            Placement::Film { tmdb_id: 5 },
            Placement::Nothing { beside: None },
        )];
        assert!(!is_set_aside(&record, &said));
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

    /// The torrent `hash` as a listing of the account gives it, with `status` and `progress`, and
    /// with no seeders and a speed of 0.
    fn listed_torrent(hash: &str, status: &str, progress: f64) -> crate::rd_client::Torrent {
        crate::rd_client::Torrent {
            id: format!("id-{hash}"),
            hash: hash.into(),
            status: status.into(),
            progress,
            seeders: Some(0),
            speed: Some(0),
            ..Default::default()
        }
    }

    /// Rule 7: a `Verified` copy among the stored details whose torrent the last listing showed not
    /// complete is not one to watch. A listed film whose only copy it is is being fetched, where it
    /// was a plain listed film before that listing, and a second copy that is available makes the
    /// film a plain listed one.
    #[tokio::test]
    async fn a_settled_copy_the_last_listing_shows_unfinished_is_not_available() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        for id in [1, 2] {
            hold(&l.store, MediaType::Movie, id).await;
            list(&l.store, &sam, MediaType::Movie, id, false).await;
        }
        // Film 2 has a second copy, settled and complete.
        let second = hash(102);
        l.store
            .put_owned(
                second.clone(),
                record(MediaType::Movie, 2, OwnedStatus::Verified),
            )
            .await
            .unwrap();
        l.store
            .put_infos(vec![(format!("id-{second}"), info(&second, "file.mkv"))])
            .await
            .unwrap();
        let before = library_for(&l, &sam).await.cards();
        assert_eq!(by_id(&before, 1).status, CardStatus::Listed);

        l.app.engine.unfinished().note_listing(
            &[
                listed_torrent(&hash(1), "downloading", 40.0),
                listed_torrent(&hash(2), "downloading", 40.0),
                listed_torrent(&second, "downloaded", 100.0),
            ],
            100,
        );

        let cards = library_for(&l, &sam).await.cards();
        let only = by_id(&cards, 1);
        assert_eq!(only.status, CardStatus::Fetching);
        assert_eq!(only.reason, "On your list, being fetched");
        assert_eq!(by_id(&cards, 2).status, CardStatus::Listed);
    }

    /// After a restart, a torrent whose stuck time was restored from the database counts as not
    /// complete until the scan notes its first listing, as it was when DMM last looked: its copy is
    /// not one to watch until then.
    #[tokio::test]
    async fn a_settled_copy_whose_stuck_time_was_restored_is_not_available() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        hold(&l.store, MediaType::Movie, 1).await;
        list(&l.store, &sam, MediaType::Movie, 1, false).await;
        l.app.engine.unfinished().restore(HashMap::from([(
            hash(1),
            crate::unfinished::StuckSince {
                since: 50,
                progress: 40.0,
                torrent_id: String::new(),
            },
        )]));

        let cards = library_for(&l, &sam).await.cards();
        assert_eq!(by_id(&cards, 1).status, CardStatus::Fetching);

        // The first listing shows the torrent complete.
        l.app
            .engine
            .unfinished()
            .note_listing(&[listed_torrent(&hash(1), "downloaded", 100.0)], 100);
        let cards = library_for(&l, &sam).await.cards();
        assert_eq!(by_id(&cards, 1).status, CardStatus::Listed);
    }

    /// `hash` as the debrid service lists a finished torrent whose files it has lost.
    fn lost_torrent(hash: &str) -> crate::rd_client::Torrent {
        crate::rd_client::Torrent {
            lost: true,
            ..listed_torrent(hash, "downloaded", 100.0)
        }
    }

    /// A copy whose files the debrid service has lost is not coming in and counts for nothing in
    /// its title's state: a listed film whose only copy it is waits to be fetched, as one with no
    /// copy does, one on no list is not in the library, and a second copy that plays makes the film
    /// a plain listed one.
    #[tokio::test]
    async fn a_title_whose_only_copy_is_lost_reads_as_one_with_no_copy() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        for id in [1, 2, 3] {
            hold(&l.store, MediaType::Movie, id).await;
        }
        for id in [1, 2] {
            list(&l.store, &sam, MediaType::Movie, id, false).await;
        }
        let second = hash(102);
        l.store
            .put_owned(
                second.clone(),
                record(MediaType::Movie, 2, OwnedStatus::Verified),
            )
            .await
            .unwrap();
        l.store
            .put_infos(vec![(format!("id-{second}"), info(&second, "file.mkv"))])
            .await
            .unwrap();
        l.app.engine.unfinished().note_listing(
            &[
                lost_torrent(&hash(1)),
                lost_torrent(&hash(2)),
                lost_torrent(&hash(3)),
                listed_torrent(&second, "downloaded", 100.0),
            ],
            100,
        );

        let cards = library_for(&l, &sam).await.cards();
        let only = by_id(&cards, 1);
        assert_eq!(only.status, CardStatus::Waiting);
        assert_eq!(only.reason, "On your list, waiting to be fetched");
        assert_eq!(by_id(&cards, 2).status, CardStatus::Listed);
        assert_eq!(by_id(&cards, 3).status, CardStatus::NotInLibrary);
    }

    /// The episodes only a lost copy holds are missing though the plan does not name them, since the
    /// episode monitor counts the copy until `observe` removes it: each that DMM would fetch waits.
    /// One every lister has watched is not wanted, so the card does not say it is missing.
    #[tokio::test]
    async fn a_shows_card_names_the_wanted_episodes_only_a_lost_copy_holds() {
        use crate::watch_state::{ItemWatch, WatchUpdate};
        let l = lib().await;
        let s = &l.store;
        let sam = person(s, "Sam").await;
        hold_episodes(s, 1, &[(1, 1), (1, 2)]).await;
        list(s, &sam, MediaType::Show, 1, false).await;
        let pack = TitleCopy {
            provides: vec![(0, 1), (1, 2), (2, 1), (2, 2), (2, 3)],
            ..record(MediaType::Show, 1, OwnedStatus::Verified)
        };
        s.put_owned(hash(101), pack).await.unwrap();
        let watched = WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: 1,
            item: ItemWatch {
                season: 2,
                episode: 1,
                played: true,
                position_secs: 0,
                last_played_at: Some(500),
            },
        };
        s.merge_watch(sam.id.clone(), vec![watched]).await.unwrap();
        l.app.engine.unfinished().note_listing(
            &[
                listed_torrent(&hash(1), "downloaded", 100.0),
                lost_torrent(&hash(101)),
            ],
            100,
        );

        let card = library_for(&l, &sam)
            .await
            .card((MediaType::Show, 1))
            .unwrap();
        assert_eq!(card.status, CardStatus::Waiting);
        assert_eq!(
            card.reason,
            "On your list, S02E02 and S02E03 waiting to be fetched"
        );

        // A show TMDB gives no IMDB id cannot be searched for, as a film's card says of itself.
        let no_id = TitleRecord {
            title: "Identified 1".into(),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        s.put_title(MediaType::Show, 1, no_id).await.unwrap();
        let card = library_for(&l, &sam)
            .await
            .card((MediaType::Show, 1))
            .unwrap();
        assert_eq!(
            card.reason,
            "On your list, S02E02 and S02E03 cannot be fetched. The show's details are incomplete."
        );
    }

    /// Rule 8: a copy whose torrent has left the account, settled and no longer among the stored
    /// details, is neither available nor on its way, and counts for nothing in its title's state.
    /// A listed film whose only copy is gone waits to be fetched, as one with no copy does, and a
    /// film on no list whose only copy is gone is not in the library. A second copy on its way
    /// makes the listed film one being fetched again.
    #[tokio::test]
    async fn a_title_whose_only_copy_is_gone_reads_as_one_with_no_copy() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        for id in [1, 2] {
            l.store
                .put_owned(
                    hash(id),
                    record(MediaType::Movie, id, OwnedStatus::Verified),
                )
                .await
                .unwrap();
        }
        list(&l.store, &sam, MediaType::Movie, 1, false).await;

        let cards = library_for(&l, &sam).await.cards();
        let listed = by_id(&cards, 1);
        assert_eq!(listed.status, CardStatus::Waiting);
        assert_eq!(listed.reason, "On your list, waiting to be fetched");
        assert_eq!(by_id(&cards, 2).status, CardStatus::NotInLibrary);

        l.store
            .put_owned(hash(101), record(MediaType::Movie, 1, OwnedStatus::Pending))
            .await
            .unwrap();
        let cards = library_for(&l, &sam).await.cards();
        assert_eq!(by_id(&cards, 1).status, CardStatus::Fetching);
    }

    /// Hold a settled copy of the show `id`, which the debrid service lists, whose files the
    /// library places on `episodes`, read as `provides` is.
    async fn hold_episodes(store: &crate::store::Store, id: u64, episodes: &[(u32, u32)]) {
        let copy = TitleCopy {
            provides: episodes.to_vec(),
            ..record(MediaType::Show, id, OwnedStatus::Verified)
        };
        store.put_owned(hash(id), copy).await.unwrap();
        store
            .put_infos(vec![(format!("id-{}", hash(id)), info(&hash(id), "pack"))])
            .await
            .unwrap();
    }

    /// Rules 10 to 15 of the watchlist-fetch-states design, through the library: a listed show with
    /// an available season, a stored plan and a miss on one planned episode takes the ribbon of
    /// its first missing episode's state, and its line names the episodes of each state after
    /// whose list it is on, or, on My watchlist, alone. A kept show missing an episode takes that
    /// episode's ribbon in place of "Kept" (rule 13). A show with no stored plan and no copy on its
    /// way, and one whose available copy names no episode, read as before. A show's states are its
    /// missing episodes', and a film's its own. A marked show's line gives the reason after its
    /// episodes, in a sentence that names the show.
    #[tokio::test]
    async fn a_listed_shows_card_names_the_episodes_it_is_missing() {
        use crate::store::{episode_plan, episode_slot};
        let l = lib().await;
        let s = &l.store;
        let sam = person(s, "Sam").await;
        let season_one: Vec<(u32, u32)> = (1..=6).map(|e| (1, e)).collect();
        // 1: Sam's, an available season 1, a plan of two episodes of season 2 and a miss on the
        // first.
        hold_episodes(s, 1, &season_one).await;
        list(s, &sam, MediaType::Show, 1, false).await;
        s.put_episode_plan(1, episode_plan(&[(2, 1), (2, 2)], 50))
            .await
            .unwrap();
        s.record_fetch_miss(episode_slot(1, 2, 1), 40)
            .await
            .unwrap();
        // 2: the same, kept forever, with one episode planned.
        hold_episodes(s, 2, &season_one).await;
        list(s, &sam, MediaType::Show, 2, true).await;
        s.put_episode_plan(2, episode_plan(&[(2, 1)], 50))
            .await
            .unwrap();
        // 3: an available season 1, with no stored plan and no copy on its way.
        hold_episodes(s, 3, &season_one).await;
        list(s, &sam, MediaType::Show, 3, false).await;
        // 4: an available copy whose episodes DMM could not read, with a plan and a miss.
        hold_episodes(s, 4, &[]).await;
        list(s, &sam, MediaType::Show, 4, false).await;
        s.put_episode_plan(4, episode_plan(&[(2, 1)], 50))
            .await
            .unwrap();
        s.record_fetch_miss(episode_slot(4, 2, 1), 40)
            .await
            .unwrap();
        // 5: a film with no copy.
        list(s, &sam, MediaType::Movie, 5, false).await;
        // 6: Sam's and Jo's, an available season 1 and one episode of season 2 planned, marked
        // for having no IMDB id.
        let jo = person(s, "Jo").await;
        hold_episodes(s, 6, &season_one).await;
        list(s, &sam, MediaType::Show, 6, false).await;
        list(s, &jo, MediaType::Show, 6, false).await;
        s.put_episode_plan(6, episode_plan(&[(2, 1)], 50))
            .await
            .unwrap();
        s.record_no_imdb_id(episode_slot(6, 2, 1), 40)
            .await
            .unwrap();

        let library = library_for(&l, &sam).await;
        let card = |media_type: MediaType, id: u64| library.card((media_type, id)).unwrap();
        let missing = card(MediaType::Show, 1);
        assert_eq!(missing.status, CardStatus::NotFoundYet { again: None });
        assert_eq!(
            missing.missing,
            [
                Missing {
                    state: FetchState::NotFoundYet,
                    episodes: vec![(2, 1)],
                },
                Missing {
                    state: FetchState::Waiting,
                    episodes: vec![(2, 2)],
                },
            ]
        );
        assert_eq!(
            missing.states(),
            [FetchState::NotFoundYet, FetchState::Waiting]
        );
        assert_eq!(
            missing.reason,
            "On your list, S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking."
        );
        assert_eq!(
            missing.on_own_list().reason,
            "S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking."
        );
        let kept = card(MediaType::Show, 2);
        assert_eq!(kept.status, CardStatus::Waiting);
        assert_eq!(kept.reason, "On your list, S02E01 waiting to be fetched");
        assert!(kept.kept_by_me);
        for id in [3, 4] {
            let plain = card(MediaType::Show, id);
            assert_eq!(plain.status, CardStatus::Listed, "{id}");
            assert_eq!(plain.reason, "On your list", "{id}");
            assert!(plain.missing.is_empty(), "{id}");
            assert!(plain.states().is_empty(), "{id}");
        }
        let film = card(MediaType::Movie, 5);
        assert!(film.missing.is_empty());
        assert_eq!(film.states(), [FetchState::Waiting]);
        // The reason an episode cannot be fetched is a sentence of its own that names the show,
        // and the others who list it follow it as one more.
        let marked = card(MediaType::Show, 6);
        assert_eq!(marked.status, CardStatus::CannotBeFetched);
        assert_eq!(
            marked.reason,
            "On your list and Jo's, S02E01 cannot be fetched. The show's details are incomplete."
        );
        assert_eq!(
            marked.on_own_list().reason,
            "S02E01 cannot be fetched. The show's details are incomplete. Also on Jo's list."
        );
    }

    /// The episodes a show's copy supplies are those its files are placed on, as the library's tree
    /// serves them, a file of two episodes included, so a card never names as missing an episode
    /// the library holds. A copy on its way gives its episodes "Fetching", and another user's line
    /// names whose list the show is on.
    #[tokio::test]
    async fn a_shows_missing_episodes_are_those_no_placed_file_supplies() {
        use crate::store::episode_plan;
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        let l = lib().await;
        let s = &l.store;
        let sam = person(s, "Sam").await;
        let jo = person(s, "Jo").await;
        let pack = added_directly(
            vec![show(9, "Long Night", "2020")],
            vec![
                episode_file("/Long.Night.S02E01.mkv", 1_000, 9, &[(2, 1)]),
                episode_file("/Long.Night.S02E02E03.mkv", 2_000, 9, &[(2, 2), (2, 3)]),
            ],
        );
        hold_torrent(s, &hash(9), pack).await;
        // An episode on its way, which the plan does not name, as the monitor plans none a copy
        // supplies.
        let coming = TitleCopy {
            provides: vec![(2, 5)],
            ..record(MediaType::Show, 9, OwnedStatus::Pending)
        };
        s.put_owned(hash(109), coming).await.unwrap();
        list(s, &jo, MediaType::Show, 9, false).await;
        s.put_episode_plan(9, episode_plan(&[(2, 2), (2, 3), (2, 4)], 50))
            .await
            .unwrap();

        let card = library_for(&l, &sam)
            .await
            .card((MediaType::Show, 9))
            .unwrap();
        assert_eq!(card.status, CardStatus::Fetching);
        assert_eq!(
            card.missing,
            [
                Missing {
                    state: FetchState::Fetching,
                    episodes: vec![(2, 5)],
                },
                Missing {
                    state: FetchState::Waiting,
                    episodes: vec![(2, 4)],
                },
            ]
        );
        assert_eq!(
            card.reason,
            "On Jo's list, S02E05 being fetched, S02E04 waiting to be fetched"
        );
    }

    /// A copy on its way whose files are placed on no episode yet supplies the episode it was
    /// fetched for, as the title's page and the episode monitor count it (`tasks::group_owned`), so
    /// a kept show that misses that episode reads "Fetching" and not "Kept". An available copy
    /// placed on no episode supplies none (rule 11), which the card already reads that way.
    #[tokio::test]
    async fn a_copy_on_its_way_placed_on_no_episode_supplies_the_episode_it_was_fetched_for() {
        let l = lib().await;
        let s = &l.store;
        let sam = person(s, "Sam").await;
        let season_one: Vec<(u32, u32)> = (1..=6).map(|e| (1, e)).collect();
        hold_episodes(s, 1, &season_one).await;
        list(s, &sam, MediaType::Show, 1, true).await;
        let mut coming = record(MediaType::Show, 1, OwnedStatus::Pending);
        coming.request.season = Some(2);
        coming.request.episode = Some(5);
        s.put_owned(hash(101), coming).await.unwrap();

        let card = library_for(&l, &sam)
            .await
            .card((MediaType::Show, 1))
            .unwrap();
        assert_eq!(card.status, CardStatus::Fetching);
        assert_eq!(
            card.missing,
            [Missing {
                state: FetchState::Fetching,
                episodes: vec![(2, 5)],
            }]
        );
        assert_eq!(card.reason, "On your list, S02E05 being fetched");
    }

    #[tokio::test]
    async fn a_leaving_title_and_the_best_copys_quality_show_on_the_card() {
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
    }

    /// A card names the quality of the copy the library plays, as the planners rank the copies of a
    /// film: by what DMM read of the files, after their languages and what an admin decided, and
    /// not by their names alone. When what it read cannot be read back, the names decide.
    #[tokio::test]
    async fn a_card_names_the_copy_the_library_plays() {
        for case in Case::ALL {
            let l = lib().await;
            let sam = person(&l.store, "Sam").await;
            let mut config = (*l.app.config.get()).clone();
            config.acquisition.prefs.points.dolby_vision_only.never = true;
            l.app.config.set(config);
            two_copies_of_a_film(&l.store, case).await;
            let cards = library_for(&l, &sam).await.cards();
            let plays = if case.plays_the_bluray() {
                "1080p BluRay"
            } else {
                "1080p WEB"
            };
            assert_eq!(by_id(&cards, 1).detail.as_deref(), Some(plays), "{case:?}");
        }
    }

    /// Of two copies of a show with equal points the card names the one of the earlier episode, as
    /// its title's page lists first, and only then the one of the smaller hash.
    #[tokio::test]
    async fn a_card_names_the_copy_its_page_lists_first_where_two_are_equal() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let mut config = (*l.app.config.get()).clone();
        let points = &mut config.acquisition.prefs.points;
        points.hdtv.points = points.web.points;
        l.app.config.set(config);
        for (n, season, source_tier) in [(1, 2, 1_000), (2, 1, 3_000)] {
            let quality = QualitySummary {
                cached: true,
                resolution: 1080,
                source_tier,
                ..Default::default()
            };
            let file = crate::torrents::FileRecord {
                quality: Some(quality),
                ..episode_file(&format!("S0{season}E01.mkv"), 1_000, 9, &[(season, 1)])
            };
            let copy = added_directly(vec![show(9, "Long Night", "2020")], vec![file]);
            hold_torrent(&l.store, &hash(n), copy).await;
        }
        let cards = library_for(&l, &sam).await.cards();
        assert_eq!(by_id(&cards, 9).detail.as_deref(), Some("1080p WEB"));
    }

    /// A film whose slot names a copy the instant repair hides plays from the other one, so its
    /// card names that. With both hidden the library plays neither, and the points decide.
    #[tokio::test]
    async fn a_card_names_no_copy_the_repair_hides() {
        use crate::store::{movie_slot, SelectionEntry};
        for (hidden, plays) in [
            (&[][..], "1080p BluRay"),
            (&[1][..], "1080p WEB"),
            (&[1, 2][..], "1080p BluRay"),
        ] {
            let l = lib().await;
            let sam = person(&l.store, "Sam").await;
            two_copies_of_a_film(&l.store, Case::LargestIsTheOther).await;
            let bluray = SelectionEntry {
                hash: hash(1),
                file_path: "Alpha.2010.1080p.BluRay/Alpha.2010.1080p.BluRay.mkv".into(),
            };
            l.store.put_selection(movie_slot(1), bluray).await.unwrap();
            for n in hidden {
                let id = format!("id-{}", hash(*n));
                l.app.repair_manager.mark_broken(&id).await;
            }
            let cards = library_for(&l, &sam).await.cards();
            let detail = by_id(&cards, 1).detail.clone();
            assert_eq!(detail.as_deref(), Some(plays), "{hidden:?}");
        }
    }

    /// A film whose slot names a copy the debrid service has lost plays from the whole one, so its
    /// card names that.
    #[tokio::test]
    async fn a_card_names_the_whole_copy_in_place_of_a_lost_one() {
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        two_copies_of_a_film(&l.store, Case::LargestIsTheOther).await;
        let bluray = crate::store::SelectionEntry {
            hash: hash(1),
            file_path: "Alpha.2010.1080p.BluRay/Alpha.2010.1080p.BluRay.mkv".into(),
        };
        let slot = crate::store::movie_slot(1);
        l.store.put_selection(slot, bluray).await.unwrap();
        for (lost, plays) in [(false, "1080p BluRay"), (true, "1080p WEB")] {
            let listing = [1, 2].map(|n| crate::rd_client::Torrent {
                lost: lost && n == 1,
                ..listed_torrent(&hash(n), "downloaded", 100.0)
            });
            l.app.engine.unfinished().note_listing(&listing, 100);
            let cards = library_for(&l, &sam).await.cards();
            let detail = by_id(&cards, 1).detail.clone();
            assert_eq!(detail.as_deref(), Some(plays), "lost: {lost}");
        }
    }

    /// Rule 57: a film on no list that stays because its set holds a kept title says so in place
    /// of "Leaving", and names that title when it is the set's one kept title. Past its delay
    /// (Quantum of Solace) or within it (Spectre), the film stays while Skyfall is listed, so
    /// neither card gives a day it does not leave on. A film whose sets hold several kept titles
    /// gives the size of the first set by hash. Each card's quality is its own film's copy's, not
    /// another film's of the same set. A title waiting for the designated user is being added to
    /// a list, whatever set holds it, and a film in no kept set is leaving.
    #[tokio::test]
    async fn a_film_that_stays_because_of_its_set_shows_that_before_leaving() {
        use crate::torrents::fixtures::{added_directly, fetched, film, film_file};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let quality = |resolution: u16| {
            Some(QualitySummary {
                resolution,
                source_tier: 6_000,
                ..Default::default()
            })
        };
        let file = |id: u64, resolution: u16| crate::torrents::FileRecord {
            quality: quality(resolution),
            ..film_file(&format!("{id}.mkv"), 8_000_000_000, id)
        };
        let skyfall = film(1, "Skyfall", "2012");
        let quantum = film(2, "Quantum of Solace", "2008");
        let spectre = film(3, "Spectre", "2015");
        let casino = film(4, "Casino Royale", "2006");
        let dr_no = film(5, "Dr. No", "1962");
        let goldfinger = film(6, "Goldfinger", "1964");
        // DMM fetched a set for Skyfall, which Sam lists; Quantum of Solace and Spectre came with
        // it.
        hold_torrent(
            &l.store,
            &hash(81),
            fetched(
                &skyfall,
                vec![skyfall.clone(), quantum.clone(), spectre.clone()],
                vec![file(1, 2160), file(2, 720), file(3, 1080)],
            ),
        )
        .await;
        list(&l.store, &sam, MediaType::Movie, 1, false).await;
        // Casino Royale and Dr. No, which Sam lists, were added directly with Goldfinger and
        // Quantum of Solace, so the first set by hash keeps Quantum of Solace with neither named.
        hold_torrent(
            &l.store,
            &hash(80),
            added_directly(
                vec![
                    casino.clone(),
                    dr_no.clone(),
                    goldfinger.clone(),
                    quantum.clone(),
                ],
                vec![file(4, 1080), file(5, 1080), file(6, 1080), file(2, 720)],
            ),
        )
        .await;
        list(&l.store, &sam, MediaType::Movie, 4, false).await;
        list(&l.store, &sam, MediaType::Movie, 5, false).await;
        // A film added directly on its own, leaving with no set to keep it.
        let alone = film(7, "Thunderball", "1965");
        hold_torrent(
            &l.store,
            &hash(7),
            added_directly(vec![alone], vec![file(7, 1080)]),
        )
        .await;
        let now = crate::now_unix_secs();
        l.store
            .set_leaving_if_unlisted(
                vec![(MediaType::Movie, 2), (MediaType::Movie, 7)],
                now - 30 * 86_400,
            )
            .await
            .unwrap();
        l.store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 3)], now - 86_400)
            .await
            .unwrap();

        let cards = library_for(&l, &sam).await.cards();
        let quantum = by_id(&cards, 2);
        let several = StaysWith {
            named: None,
            titles_in_set: 4,
            all_films: true,
        };
        assert_eq!(quantum.status, CardStatus::InASet(several));
        assert_eq!(quantum.reason, "In a set of 4 films, so it stays");
        assert_eq!(quantum.set_with, None);
        assert_eq!(quantum.detail.as_deref(), Some("720p BluRay"));
        let spectre = by_id(&cards, 3);
        assert_eq!(
            spectre.status,
            CardStatus::InASet(StaysWith {
                named: Some((MediaType::Movie, 1)),
                titles_in_set: 3,
                all_films: true,
            })
        );
        assert_eq!(spectre.reason, "In a set with Skyfall, so it stays");
        assert_eq!(spectre.set_with.as_deref(), Some("Skyfall"));
        assert_eq!(spectre.detail.as_deref(), Some("1080p BluRay"));
        assert!(!spectre.on_my_list);
        // Goldfinger, added directly with no leaving time, waits for the designated user.
        let goldfinger = by_id(&cards, 6);
        assert_eq!(goldfinger.status, CardStatus::Listed);
        assert_eq!(goldfinger.reason, "Being added to a list");
        assert!(matches!(
            by_id(&cards, 7).status,
            CardStatus::Leaving { .. }
        ));
        assert_eq!(by_id(&cards, 1).detail.as_deref(), Some("4K BluRay"));
    }

    /// Rules 24 and 57: the films of a set that leave their lists are asked about when their own
    /// delay runs out. Two taken off together are both leaving on their day, since nothing then
    /// keeps the set. Of two taken off a day apart, the first stays with the second until the
    /// second's delay runs out, when the list rule removes the set, and the second is leaving on
    /// its own day.
    #[tokio::test]
    async fn the_films_of_a_set_that_leave_their_lists_leave_on_the_last_ones_day() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        use crate::watchlist::{LeftReason, ListChange};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let now = crate::now_unix_secs();
        let day = 86_400;
        let delay = l.app.config.get().watchlist.removal_delay_secs;
        let set = |ids: [u64; 2]| {
            added_directly(
                ids.iter()
                    .map(|id| film(*id, &format!("Film {id}"), "2001"))
                    .collect(),
                ids.iter()
                    .map(|id| film_file(&format!("{id}.mkv"), 8_000_000_000, *id))
                    .collect(),
            )
        };
        hold_torrent(&l.store, &hash(60), set([1, 2])).await;
        hold_torrent(&l.store, &hash(61), set([3, 4])).await;
        for id in 1..=4 {
            list(&l.store, &sam, MediaType::Movie, id, false).await;
        }
        let removed = |id: u64| ListChange::Remove {
            user_id: sam.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: id,
            reason: LeftReason::Removed,
        };
        for (ids, at) in [
            (vec![1, 2], now - day),
            (vec![3], now - 2 * day),
            (vec![4], now - day),
        ] {
            let changes = ids.into_iter().map(&removed).collect();
            l.store.apply_list_changes(changes, at).await.unwrap();
        }

        let cards = library_for(&l, &sam).await.cards();
        let leaves = CardStatus::Leaving {
            on: now - day + delay,
        };
        assert_eq!(by_id(&cards, 1).status, leaves);
        assert_eq!(by_id(&cards, 2).status, leaves);
        let first = by_id(&cards, 3);
        assert_eq!(
            first.status,
            CardStatus::InASet(StaysWith {
                named: Some((MediaType::Movie, 4)),
                titles_in_set: 2,
                all_films: true,
            })
        );
        assert_eq!(first.reason, "In a set with Film 4, so it stays");
        assert_eq!(by_id(&cards, 4).status, leaves);
    }

    /// Ruling 23: a film on no list whose copy is in a set DMM could not split stays, and its card
    /// says why in place of "Leaving", once its leaving time has passed and while its delay still
    /// runs. A film with a second, ordinary copy besides the set says so too, since the set serves
    /// it for good. The same set's film on a list reads as any listed film does, and one that waits
    /// for the designated user is being added to a list. A film whose other file is one byte too
    /// small to be a film is leaving.
    #[tokio::test]
    async fn a_film_in_a_set_dmm_could_not_split_stays_and_says_why() {
        use crate::acquire::FEATURE_MIN_BYTES;
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, film, film_file};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        // A hand-added torrent of films whose names give no year, read as the film `id` with the
        // other film's file beside it, of `other` bytes.
        let set = |id: u64, other: u64| {
            added_directly(
                vec![film(id, &format!("Film {id}"), "2001")],
                vec![
                    film_file(&format!("Films/Film.{id}.mkv"), 8_000_000_000, id),
                    beside("Films/The.Other.Film.mkv", other, MediaKind::Movie, id),
                ],
            )
        };
        for id in 1..=5 {
            hold_torrent(&l.store, &hash(90 + id), set(id, FEATURE_MIN_BYTES)).await;
        }
        hold_torrent(&l.store, &hash(96), set(6, FEATURE_MIN_BYTES - 1)).await;
        // Film 2 also has a copy of its own.
        hold_torrent(
            &l.store,
            &hash(2),
            added_directly(
                vec![film(2, "Film 2", "2001")],
                vec![film_file("Film.2.mkv", 8_000_000_000, 2)],
            ),
        )
        .await;
        list(&l.store, &sam, MediaType::Movie, 3, false).await;
        let now = crate::now_unix_secs();
        l.store
            .set_leaving_if_unlisted(
                vec![
                    (MediaType::Movie, 1),
                    (MediaType::Movie, 2),
                    (MediaType::Movie, 6),
                ],
                now - 30 * 86_400,
            )
            .await
            .unwrap();
        l.store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 4)], now - 86_400)
            .await
            .unwrap();

        let cards = library_for(&l, &sam).await.cards();
        for id in [1, 2, 4] {
            let card = by_id(&cards, id);
            assert_eq!(card.status, CardStatus::InAnUnsplitSet, "{id}");
            assert_eq!(
                card.reason, "In a set DMM could not split, so it stays",
                "{id}"
            );
            assert_eq!(card.set_with, None, "{id}");
        }
        let listed = by_id(&cards, 3);
        assert_eq!(listed.status, CardStatus::Listed);
        assert_eq!(listed.reason, "On your list");
        let waiting = by_id(&cards, 5);
        assert_eq!(waiting.status, CardStatus::Listed);
        assert_eq!(waiting.reason, "Being added to a list");
        assert!(matches!(
            by_id(&cards, 6).status,
            CardStatus::Leaving { .. }
        ));
    }

    /// Rule 6: a set whose files are placed counts for each of its films while DMM still checks
    /// it, since the tree already serves them all. Sam lists the film it was fetched for and another
    /// of its films, and both are being fetched; its third film is in the library, kept by the set.
    #[tokio::test]
    async fn the_films_of_a_placed_set_still_being_checked_are_in_the_library() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        let skyfall = film(1, "Skyfall", "2012");
        let titles = vec![
            skyfall.clone(),
            film(2, "Quantum of Solace", "2008"),
            film(3, "Spectre", "2015"),
        ];
        let files = (1..=3)
            .map(|id| film_file(&format!("{id}.mkv"), 8_000_000_000, id))
            .collect();
        hold_torrent(
            &l.store,
            &hash(62),
            crate::torrents::TorrentRecord {
                status: OwnedStatus::Pending,
                ..fetched(&skyfall, titles, files)
            },
        )
        .await;
        list(&l.store, &sam, MediaType::Movie, 1, false).await;
        list(&l.store, &sam, MediaType::Movie, 3, false).await;

        let cards = library_for(&l, &sam).await.cards();
        for id in [1, 3] {
            let card = by_id(&cards, id);
            assert_eq!(card.status, CardStatus::Fetching, "{id}");
            assert_eq!(card.reason, "On your list, being fetched", "{id}");
        }
        let quantum = by_id(&cards, 2);
        assert_eq!(
            quantum.status,
            CardStatus::InASet(StaysWith {
                named: None,
                titles_in_set: 3,
                all_films: true,
            })
        );
        assert_eq!(quantum.reason, "In a set of 3 films, so it stays");
    }

    /// A show held as a season pack is one title, whatever its files, so no set keeps it: on no
    /// list, with a clock, its card says it is leaving.
    #[tokio::test]
    async fn a_show_held_as_a_pack_is_one_title_and_leaving() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        let l = lib().await;
        let sam = person(&l.store, "Sam").await;
        hold_torrent(
            &l.store,
            &hash(3),
            added_directly(
                vec![show(3, "Show", "2020")],
                vec![
                    episode_file("Show.S01E01.1080p.mkv", 1_500_000_000, 3, &[(1, 1)]),
                    episode_file("Show.S01E02.1080p.mkv", 1_500_000_000, 3, &[(1, 2)]),
                ],
            ),
        )
        .await;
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

        // Round 1, W-M3: who keeps a title comes from the lists the library read. Film 2 only Jo
        // keeps; film 3 Sam and Jo both keep.
        for id in [2, 3] {
            hold(&l.store, MediaType::Movie, id).await;
            list(&l.store, &jo, MediaType::Movie, id, true).await;
        }
        list(&l.store, &sam, MediaType::Movie, 2, false).await;
        list(&l.store, &sam, MediaType::Movie, 3, true).await;
        let library = library_for(&l, &sam).await;
        let only_jo = library.card((MediaType::Movie, 2)).unwrap();
        assert_eq!(only_jo.keeper_names, ["Jo"]);
        assert_eq!(only_jo.reason, "On your list and Jo's, kept forever by Jo");
        assert_eq!(
            only_jo.on_own_list().reason,
            "Also on Jo's list, where it is kept forever"
        );
        let both = library.card((MediaType::Movie, 3)).unwrap();
        assert_eq!(both.keeper_names, ["Jo"]);
        assert_eq!(both.reason, "On your list and Jo's, kept forever");
        assert_eq!(both.on_own_list().reason, "Kept forever, also on Jo's list");
        // Alex lists neither: the words are as they were.
        let as_alex = library_for(&l, &alex).await;
        assert_eq!(
            as_alex.card((MediaType::Movie, 2)).unwrap().reason,
            "On Jo's and Sam's lists, kept forever"
        );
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
