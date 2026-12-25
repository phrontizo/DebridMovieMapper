//! The releases of a title on an admin's title page (the releases design): the list one search
//! finds, best first, with how each scored and its marks; the pick of one, "Never fetch this" and
//! "Allow again"; the releases DMM never fetches for the title; and how far a pick has got, on the
//! lines of "What the library holds". A member's page has none of it, and every change here is
//! refused to a member (rule 33).
//!
//! Opening the page searches nothing (rule 1): the list is searched only when the page is asked
//! for with `releases=1`, once, through the scraper's limiter, and never stored (rule 9). A pick
//! is recorded and the pick job fetches it on its own (rule 10); nothing here fetches.

use super::copy::{code, size_text};
use super::{form_error, message, thousands};
use crate::corrections::Away;
use crate::languages::{KindsFrom, SaidBy};
use crate::picking::{self, NotPickable, PickRequest, PickScope, PickState, Requested};
use crate::points::{kind_words, part_words};
use crate::points::{AKind, Channels, Codec, Parts, Picture, Points, Sound};
use crate::release::{HardFilter, Holds, Source};
use crate::releases::{self, Facts, Line, Mark, Pick, ReleaseList, Unpickable, MOST_PASSED_OVER};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::{episode_of_slot, episode_slot, movie_slot, AcquireRequest, ListSnapshot};
use crate::tasks::{build_acquire_request, group_owned, stored_imdb_id};
use crate::torrents::{copies, TitleRef, TorrentRecord};
use crate::turned_away::{Reason, Scope, TurnedAway, TurnedAwayRow};
use crate::ui::html::{title_path, Notice};
use crate::ui::http::{redirect, Form, FormError};
use crate::ui::model::{in_a_sentence, short_date};
use crate::ui::Ctx;
use crate::users::Role;
use crate::vfs::MediaType;
use dav_server::body::Body;
use hyper::{Response, StatusCode};
use maud::{html, Markup};
use std::collections::{BTreeSet, HashMap, HashSet};
use tracing::{info, warn};

/// What the list's button says while the search runs (decision 23).
const SEARCHING: &str = "Searching…";

/// What a pick's button says while the pick is recorded (decision 23).
const PICKING: &str = "Picking…";

/// How long the title's page says why a pick failed (decision 18), as long as the pick job keeps
/// a failed request.
const FAILED_SHOWN_SECS: u64 = 7 * 86_400;

/// The sentence of a pick refused because one of its film or episode is on its way (decision 7),
/// whether it waits, is being fetched or is being checked.
const PICK_ON_ITS_WAY: &str = "A pick of this is still on its way. Pick again once it is done.";

/// The id of the box of the releases, which "Show the releases" and "Pick another release" lead to.
pub(crate) const RELEASES_ID: &str = "releases";

/// The sentence of a release of several seasons (decision 23).
const SEVERAL_SEASONS: &str = "This release holds several seasons, so it cannot be picked.";

/// The sentence beside "Pick anyway" (rule 32 of the points design).
const OF_AN_ALLOWED_KIND: &str = "DMM replaces it when a release of a kind you allow turns up.";
/// In place of it while the upgrade engine is off.
const NOT_REPLACED: &str = "The upgrade engine is off, so DMM does not replace it.";

/// The `did` of the page a change here leads back to, which says what it did.
const DID_PICKED: &str = "picked";
const DID_PICK_WAITS: &str = "pick-waits";
const DID_NEVER: &str = "never";
const DID_ALLOWED: &str = "allowed";

// ── the picks of a title ─────────────────────────────────────────────────────

/// The picks of one title an admin's page shows: its open and failed requests, and the hashes a
/// live mark of a pick names on one of its slots.
pub(super) struct Picks {
    requests: Vec<PickRequest>,
    live: HashSet<String>,
}

impl Picks {
    /// The picks of `title`. A read that fails gives none and is logged: the page then says nothing
    /// of a pick, as the title's card does not.
    pub(super) async fn read(ctx: &Ctx, title: &(MediaType, u64)) -> Picks {
        let store = &ctx.app.store;
        let kind = MediaKind::from(&title.0);
        let requests = match store.try_pick_requests().await {
            Ok(requests) => requests
                .into_iter()
                .filter(|r| r.scope.title.kind == kind && r.scope.title.tmdb_id == title.1)
                .collect(),
            Err(e) => {
                warn!("A title's page could not read the pick requests: {e}");
                Vec::new()
            }
        };
        let live = match store.try_live_slot_picks().await {
            Ok(marks) => marks
                .into_iter()
                .filter(|(slot, _)| slot_is_of(slot, title))
                .map(|(_, mark)| mark.hash.to_ascii_lowercase())
                .collect(),
            Err(e) => {
                warn!("A title's page could not read the marks of picks: {e}");
                HashSet::new()
            }
        };
        Picks { requests, live }
    }

    /// The request still open for `hash`: recorded and neither swapped in nor failed.
    fn open(&self, hash: &str) -> Option<&PickRequest> {
        self.requests
            .iter()
            .find(|r| r.hash.eq_ignore_ascii_case(hash) && !is_failed(r))
    }

    /// The words that end the line of the copy `hash` in "What the library holds" in place of how
    /// it came, while a pick of it is open: how far the pick has got (rule 21), `progress` being
    /// the copy's download progress and `settled` whether the copy is in the library and no
    /// longer on its way, which the pick job checks where it is.
    pub(super) fn on_its_way(
        &self,
        hash: &str,
        progress: Option<f64>,
        settled: bool,
    ) -> Option<String> {
        self.open(hash)
            .map(|r| progress_words(r, progress, settled))
    }

    /// Whether a live mark of a pick names the copy `hash`: it was picked and swapped in.
    pub(super) fn is_live(&self, hash: &str) -> bool {
        self.live.contains(&hash.to_ascii_lowercase())
    }

    /// The lines of "What the library holds" that no copy carries: each open pick whose release
    /// the library holds no copy of yet (`copies`), and each pick that failed within
    /// [`FAILED_SHOWN_SECS`] of `now`, which says why, and that the library keeps the copy it had
    /// when `holds_a_copy`.
    pub(super) fn own_lines(
        &self,
        copies: &HashSet<String>,
        holds_a_copy: bool,
        now: u64,
    ) -> Vec<String> {
        let mut requests: Vec<&PickRequest> = self.requests.iter().collect();
        requests.sort_by_key(|r| (r.scope.episode, r.at));
        requests
            .into_iter()
            .filter_map(|r| match &r.state {
                PickState::Failed { reason, at } => {
                    if now.saturating_sub(*at) > FAILED_SHOWN_SECS {
                        return None;
                    }
                    let why = picking::failure_words(reason);
                    let failed = match r.scope.episode {
                        Some(episode) => format!("The pick for {} failed: {why}.", code(episode)),
                        None => format!("The pick failed: {why}."),
                    };
                    Some(if holds_a_copy {
                        format!("{failed} The library keeps the copy it had.")
                    } else {
                        failed
                    })
                }
                _ if copies.contains(&r.hash.to_ascii_lowercase()) => None,
                _ => Some(progress_words(r, None, false)),
            })
            .collect()
    }
}

fn is_failed(r: &PickRequest) -> bool {
    matches!(r.state, PickState::Failed { .. })
}

/// How far the open pick `r` has got, as its line says it (rule 21): "Picked: waiting to be
/// fetched", "Picked: being fetched (42%)", "Picked: being checked", with the episode for a show's
/// pick: "Picked for S01E03: being checked". A pick of a copy `settled` in the library is checked
/// where it is, with nothing to fetch, so it reads "Picked: being checked" from the start, and a
/// pick that passed keeps those words until it is swapped in (ruling 26).
fn progress_words(r: &PickRequest, progress: Option<f64>, settled: bool) -> String {
    let how = match &r.state {
        PickState::Waiting if settled => "being checked".to_string(),
        PickState::Waiting => "waiting to be fetched".to_string(),
        PickState::Fetching { .. } if settled => "being checked".to_string(),
        PickState::Fetching { .. } => match progress {
            Some(percent) if percent < 100.0 => {
                format!("being fetched ({}%)", percent.floor() as u32)
            }
            _ => "being fetched".to_string(),
        },
        PickState::Checking | PickState::Passed { .. } | PickState::Failed { .. } => {
            "being checked".to_string()
        }
    };
    match r.scope.episode {
        Some(episode) => format!("Picked for {}: {how}", code(episode)),
        None => format!("Picked: {how}"),
    }
}

/// Whether the `selection` slot `slot` is one of `title`'s.
fn slot_is_of(slot: &str, title: &(MediaType, u64)) -> bool {
    match title.0 {
        MediaType::Movie => slot == movie_slot(title.1),
        MediaType::Show => episode_of_slot(slot).is_some_and(|(id, _, _)| id == title.1),
    }
}

// ── the notices ──────────────────────────────────────────────────────────────

/// What a change here did, from the `did` of the page's `query`, on an admin's page of `title`.
/// Each notice is shown only while what it says holds, so an address typed by hand says nothing
/// false: "picked" needs an open pick of the title, "pick-waits" a setup not finished, "never" the
/// release the query's `hash` names turned away, and "allowed" that release turned away for none
/// of the query's `scope`s. `turned` is `None` when the turned-away releases could not be read.
pub(super) async fn notice(
    ctx: &Ctx,
    query: Option<&str>,
    picks: &Picks,
    title: &(MediaType, u64),
    turned: Option<&TurnedAway>,
) -> Option<Notice> {
    if ctx.user.role != Role::Admin {
        return None;
    }
    let form = Form::parse(query.unwrap_or_default().as_bytes()).ok()?;
    let hash = hash_field(form.get("hash"));
    match form.get("did")? {
        DID_PICKED if picks.requests.iter().any(|r| !is_failed(r)) => Some(Notice::worked(
            "DMM fetches the release you picked. This page says how far it has got.",
        )),
        DID_PICK_WAITS if ctx.app.store.setup_finished_at().await.is_none() => {
            Some(Notice::plain("Picks wait until setup is finished."))
        }
        DID_NEVER
            if turned
                .zip(hash.as_deref())
                .is_some_and(|(t, h)| is_turned_away(t, h)) =>
        {
            let (turned, hash) = turned.zip(hash.as_deref())?;
            Some(Notice::worked(never_words(ctx, turned, hash).await))
        }
        DID_ALLOWED
            if turned
                .zip(hash.as_deref())
                .is_some_and(|(t, h)| allowed(t, h, title, &form)) =>
        {
            Some(Notice::worked("DMM may fetch that release again."))
        }
        _ => None,
    }
}

/// The notice once "Never fetch this" turned the release `hash` away, in the copy page's words for
/// a mark of a whole copy: a release of several titles is "that set", and for a release the library
/// holds the notice goes on to say what DMM does next ([`super::copy::next_after_never`]).
async fn never_words(ctx: &Ctx, turned: &TurnedAway, hash: &str) -> String {
    let titles: Vec<(MediaType, u64)> = turned
        .of(hash)
        .iter()
        .find(|row| row.scope == Scope::Everything)
        .map(|row| {
            row.titles
                .iter()
                .map(|t| (crate::tasks::media_type_of(t.kind), t.tmdb_id))
                .collect()
        })
        .unwrap_or_default();
    let done = match titles.len() {
        0 | 1 => "DMM never fetches that release again.",
        _ => "DMM never fetches that set again, for any of its titles.",
    };
    let held = ctx
        .app
        .store
        .get_torrent(hash.to_string())
        .await
        .is_some_and(|rec| rec.counts());
    if !held || titles.is_empty() {
        return done.to_string();
    }
    match super::copy::next_after_never(ctx, hash, &titles).await {
        Some(next) => format!("{done} {next}"),
        None => done.to_string(),
    }
}

/// Whether the release `hash` has a row in `turned`, or one that does not decode.
fn is_turned_away(turned: &TurnedAway, hash: &str) -> bool {
    !turned.of(hash).is_empty() || turned.unreadable.contains(hash)
}

/// Whether "Allow again" of the release `hash` for the `scope`s `form` names on the page of
/// `title` holds in `turned`: the form names at least one, each is one that page reads, and no row
/// of the release is left for any of them, a row that does not decode counting as one of
/// everything.
fn allowed(turned: &TurnedAway, hash: &str, title: &(MediaType, u64), form: &Form) -> bool {
    let Some(scopes) = form
        .all("scope")
        .into_iter()
        .map(|v| scope_of_value(title, v))
        .collect::<Option<Vec<Scope>>>()
        .filter(|scopes| !scopes.is_empty())
    else {
        return false;
    };
    let rows = turned.of(hash);
    scopes.iter().all(|scope| {
        !rows.iter().any(|row| row.scope == *scope)
            && !(*scope == Scope::Everything && turned.unreadable.contains(hash))
    })
}

// ── the box of the releases ──────────────────────────────────────────────────

/// What the box of the releases is drawn from: the title, the copies the library holds of it by
/// hash with the episodes each supplies, the counting records, the lists the library was read
/// with, the turned-away releases (`None` when they could not be read) and the title's picks.
pub(super) struct Held<'a> {
    pub title: &'a (MediaType, u64),
    pub coverage: &'a [(String, Vec<(u32, u32)>)],
    pub records: &'a [(String, TorrentRecord)],
    pub lists: &'a ListSnapshot,
    pub turned: Option<&'a TurnedAway>,
    pub picks: &'a Picks,
}

/// Whether a pick may be made for `title` ([`picking::may_pick`]). `Err` holds the sentence that
/// says why not.
fn may_pick(
    title: &(MediaType, u64),
    lists: &ListSnapshot,
    records: &[(String, TorrentRecord)],
) -> Result<(), &'static str> {
    picking::may_pick(title, lists, records).map_err(|why| match why {
        NotPickable::Leaving => "Nothing can be picked for a title that is leaving.",
        NotPickable::CameAlong => {
            "Nothing can be picked for a title that only came with another one."
        }
        NotPickable::NobodyLists => "Nothing can be picked for a title nobody lists.",
    })
}

/// Whether DMM fetches for `title` (rule 32): the title a pick may be made for, and not one that
/// is leaving, only came along inside releases DMM fetched for other titles, or is on no list and
/// not held as the library's own, for which a mark as bad fetches nothing.
pub(super) fn is_fetched_for(
    title: &(MediaType, u64),
    lists: &ListSnapshot,
    records: &[(String, TorrentRecord)],
) -> bool {
    may_pick(title, lists, records).is_ok()
}

/// The episode a show's list asks for: the one `query` names, else the first episode of the
/// latest season the library holds, else the first of the first season (decision 15).
fn episode_asked(query: Option<&Form>, coverage: &[(String, Vec<(u32, u32)>)]) -> (u32, u32) {
    let number = |name| {
        query
            .and_then(|q| q.get(name))
            .and_then(|v: &str| v.trim().parse::<u32>().ok())
    };
    if let (Some(season), Some(episode)) = (number("season"), number("episode")) {
        if episode >= 1 {
            return (season, episode);
        }
    }
    let held: BTreeSet<(u32, u32)> = coverage
        .iter()
        .flat_map(|(_, episodes)| episodes.iter().copied())
        .collect();
    held.last()
        .and_then(|&(latest, _)| held.iter().find(|(s, _)| *s == latest).copied())
        .unwrap_or((1, 1))
}

/// The box of the releases (rules 1 to 9): the form that asks for the list, a show's with the
/// season and the episode, and, when `query` carries `releases=1` or `releases=2`, the list one
/// search finds, within `Ctx::list_wait` as a whole.
pub(super) async fn releases_box(ctx: &Ctx, held: &Held<'_>, query: Option<&str>) -> Markup {
    let title = held.title;
    let path = title_path(title);
    let query = Form::parse(query.unwrap_or_default().as_bytes()).ok();
    let show = title.0 == MediaType::Show;
    let (season, episode) = episode_asked(query.as_ref(), held.coverage);
    let asked_with = query.as_ref().and_then(|q| q.get("releases"));
    let asked = matches!(asked_with, Some("1" | "2"));
    // The form leads to the box itself, `#releases`, so the page lands on the list, which sits at
    // its end. A browser only scrolls to a fragment of the address it is on, so a page that shows
    // the list asks again with the other value, and a press searches again.
    let asks_with = if asked_with == Some("1") { "2" } else { "1" };
    let list = match asked {
        true => {
            let list = list(ctx, held, show.then_some((season, episode)));
            Some(match tokio::time::timeout(ctx.list_wait, list).await {
                Ok(list) => list,
                Err(_) => {
                    warn!(
                        "A title's release list took longer than {:?}; it was dropped",
                        ctx.list_wait
                    );
                    html! { p.problem role="alert" { "The search took too long. Try again." } }
                }
            })
        }
        false => None,
    };
    html! {
        section.box.releases #(RELEASES_ID) {
            h2 { "Releases" }
            form.inline.ask method="get" action=(format!("{path}#{RELEASES_ID}")) data-busy=(SEARCHING) {
                input type="hidden" name="releases" value=(asks_with);
                @if show {
                    label for="season" { "Season" }
                    " "
                    input #season type="number" name="season" min="0" value=(season) required;
                    " "
                    label for="episode" { "Episode" }
                    " "
                    input #episode type="number" name="episode" min="1" value=(episode) required;
                    " "
                }
                button type="submit" { "Show the releases" }
            }
            @if let Some(list) = list {
                (list)
            }
        }
    }
}

/// The list for the film `held.title`, or for `episode` of the show: one search, every release it
/// found best first, then those a hard filter dropped. What it cannot read says so in place of the
/// list, and searches nothing.
async fn list(ctx: &Ctx, held: &Held<'_>, episode: Option<(u32, u32)>) -> Markup {
    let title = held.title;
    let problem = |text: &str| html! { p.problem role="alert" { (text) } };
    let Some(turned) = held.turned else {
        return problem(
            "DMM could not read the releases it never fetches, so it searched nothing. Try again.",
        );
    };
    let req = match request_for(ctx, title, held.records, episode).await {
        Ok(req) => req,
        Err(text) => return problem(text),
    };
    let store = &ctx.app.store;
    let kind = MediaKind::from(&title.0);
    let corrected_away: HashMap<String, Away> = match store.corrected_away_from(kind, title.1).await
    {
        Ok(away) => away,
        Err(e) => {
            warn!("A title's release list could not read the corrections: {e}");
            return problem(
                "DMM could not read the corrections, so it searched nothing. Try again.",
            );
        }
    };
    let blacklist = store.blacklist_entries_for(kind, title.1).await;
    let numberings = store.numberings();
    let numbering = numberings.by_imdb(&req.imdb_id);
    // The number the search asked for the episode by, as `scraper::NumberedScraper` asks it, when
    // it is not TMDB's (rule 22 of the episode numbering design).
    let asked_as = episode
        .zip(numbering)
        .map(|(e, numbering)| numbering.asked_as(e))
        .filter(|asked| Some(*asked) != episode);
    // Without them each release is shown by what its name says.
    let readings = store.try_all_readings().await.unwrap_or_else(|e| {
        warn!("A title's release list could not read what its files hold: {e}");
        Default::default()
    });
    let found = match releases::search(
        &*ctx.app.scraper,
        &ctx.config.acquisition.prefs,
        &req,
        numbering,
        &readings,
    )
    .await
    {
        Ok(found) => found,
        Err(e) => {
            warn!("A title's release list got no answer from the search: {e}");
            return problem("The search got no answer. Try again.");
        }
    };
    let held_hashes: HashSet<String> = held
        .coverage
        .iter()
        .filter(|(_, episodes)| episode.is_none_or(|e| episodes.contains(&e)))
        .map(|(hash, _)| hash.to_ascii_lowercase())
        .collect();
    let scope = scope_of(title, episode).key();
    let mut picked: HashSet<String> = held
        .picks
        .requests
        .iter()
        .filter(|r| !is_failed(r) && r.scope.key() == scope)
        .map(|r| r.hash.to_ascii_lowercase())
        .collect();
    let slot = match episode {
        None => movie_slot(title.1),
        Some((season, e)) => episode_slot(title.1, season, e),
    };
    match store.try_live_slot_picks().await {
        Ok(marks) => picked.extend(marks.get(&slot).map(|m| m.hash.to_ascii_lowercase())),
        Err(e) => warn!("A title's release list could not read the marks of picks: {e}"),
    }
    let facts = Facts {
        held: &held_hashes,
        picked: &picked,
        turned_away: turned,
        blacklist: &blacklist,
        corrected_away: &corrected_away,
    };
    let counts = season_counts(ctx, title, &found).await;
    let choice = releases::dmms_choice(&found, &req, &facts);
    let pick_allowed = may_pick(title, held.lists, held.records);
    let count = found.ranked.len() + found.filtered.len();
    let drawn = |line, number: usize| Drawn {
        title,
        episode,
        list: &found,
        req: &req,
        facts: &facts,
        counts: &counts,
        pick_allowed: pick_allowed.is_ok(),
        turned,
        points: &ctx.config.acquisition.prefs.points,
        engine_on: ctx.config.upgrade.enabled(),
        line,
        name_id: format!("release-{number}"),
    };
    let ranked = found.ranked.len();
    html! {
        @if let Some(asked) = asked_as {
            p.hint { "The search knows this episode as " (code(asked)) "." }
        }
        @match count {
            0 => p.dim { "The search found no release." },
            1 => p.dim { "1 release found." },
            n => p.dim { (n) " releases found, best first." },
        }
        @if count > 0 {
            @if let Err(why) = pick_allowed {
                p.hint { (why) }
            }
            ol.releases {
                @for (i, line) in found.ranked.iter().enumerate() {
                    (drawn(line, i + 1).markup(choice == Some(i)))
                }
                @for (i, line) in found.filtered.iter().enumerate() {
                    (drawn(line, ranked + i + 1).markup(false))
                }
            }
        }
    }
}

/// The search request for the film `title`, or `episode` of the show, as the fetch engine builds
/// it, from the IMDB id a fetch takes ([`stored_imdb_id`]): that of a copy among `records`, the
/// turned-away ones included, else the title record's, else TMDB's. It waits for TMDB no longer
/// than `Ctx::tmdb_wait`. `Err` holds the sentence the box says in place of the list.
async fn request_for(
    ctx: &Ctx,
    title: &(MediaType, u64),
    records: &[(String, TorrentRecord)],
    episode: Option<(u32, u32)>,
) -> Result<AcquireRequest, &'static str> {
    const NO_ANSWER: &str = "TMDB gave no answer, so DMM could not search. Try again.";
    let owned = group_owned(&copies(records));
    let hint = stored_imdb_id(&ctx.app.store, title.0.clone(), title.1, owned.get(title)).await;
    let build = build_acquire_request(
        &ctx.app.tmdb_client,
        title.1,
        MediaKind::from(&title.0),
        episode.map(|e| e.0),
        episode.map(|e| e.1),
        hint,
    );
    match tokio::time::timeout(ctx.tmdb_wait, build).await {
        Ok(Ok(Some(req))) => Ok(req),
        Ok(Ok(None)) => Err("This title cannot be searched: its details are incomplete."),
        Ok(Err(e)) => {
            warn!("A title's release list could not read TMDB: {e}");
            Err(NO_ANSWER)
        }
        Err(_) => Err(NO_ANSWER),
    }
}

/// How many episodes TMDB lists for each season a line of `found` holds whole (decision 16), each
/// read within `Ctx::tmdb_wait`; a season TMDB gives no count for is left out.
async fn season_counts(
    ctx: &Ctx,
    title: &(MediaType, u64),
    found: &ReleaseList,
) -> HashMap<u32, usize> {
    let seasons: BTreeSet<u32> = found
        .ranked
        .iter()
        .chain(&found.filtered)
        .filter_map(|line| match line.holds {
            Holds::Season(season) => Some(season),
            _ => None,
        })
        .collect();
    let mut counts = HashMap::new();
    for season in seasons {
        let read = ctx.app.tmdb_client.season_air_dates(title.1, season);
        if let Ok(Ok(episodes)) = tokio::time::timeout(ctx.tmdb_wait, read).await {
            if !episodes.is_empty() {
                counts.insert(season, episodes.len());
            }
        }
    }
    counts
}

/// One line of the list and what it is drawn with.
struct Drawn<'a> {
    title: &'a (MediaType, u64),
    episode: Option<(u32, u32)>,
    list: &'a ReleaseList,
    req: &'a AcquireRequest,
    facts: &'a Facts<'a>,
    counts: &'a HashMap<u32, usize>,
    pick_allowed: bool,
    turned: &'a TurnedAway,
    /// The points an admin set, for the kinds that are marked "Never".
    points: &'a Points,
    /// The upgrade engine is on, so a pick of a release the settings drop is replaced later.
    engine_on: bool,
    line: &'a Line,
    /// The id of the line's name, which describes "How it scored" and each of its buttons, so that
    /// a screen reader moving from one to the next names the release.
    name_id: String,
}

impl Drawn<'_> {
    /// The line (rules 3 to 8): its name, what it is, whether it is ready and its points, its
    /// marks, how it scored, and its buttons. A line a hard filter dropped is greyed. It has no
    /// button unless only a ruled-out kind drops it, when it offers "Pick anyway" and "Never fetch
    /// this" (rule 32 of the points design). One of a ruled-out kind is drawn as a ranked one is,
    /// with the kind among its marks, since an admin can take "Never" off again (rule 31); any other
    /// names its filter in place of its points and of how it scored. `choice` says whether it is
    /// DMM's choice.
    fn markup(&self, choice: bool) -> Markup {
        let id = self.name_id.as_str();
        let line = self.line;
        let info = &line.info;
        let name = info.name.trim();
        let marks = releases::marks(line, self.req, self.facts, choice);
        let pickable = releases::pickable(line, &marks);
        let class = match line.filter {
            Some(_) => "release filtered",
            None => "release",
        };
        let dropped = line.filter.and_then(filter_words);
        let scored = dropped.is_none();
        let offers = line.filter.is_none() || line.settings_alone;
        // A camera recording is never fetched whatever its kinds are, so it names none.
        let never = line.ruled_out.filter(|_| scored || line.settings_alone);
        let words: Vec<String> = never
            .map(|kind| format!("Never fetched: {}", kind_words(kind)))
            .into_iter()
            .chain(marks.iter().map(mark_words))
            .collect();
        html! {
            li class=(class) {
                p.name id=(id) {
                    @if name.is_empty() { "A release with no name" } @else { (name) }
                }
                p.facts { (facts_text(line, self.episode.is_some(), self.counts)) }
                @match dropped {
                    Some(filter) => p.filter { (filter) },
                    None => p.ready {
                        (ready_text(info.cached, info.seeders))
                        " · Points " (signed(total(&line.parts), false))
                    },
                }
                @if !words.is_empty() {
                    p.marks {
                        @for (i, words) in words.iter().enumerate() {
                            @if i > 0 { " " }
                            span.mark { (words) }
                        }
                    }
                }
                @if offers && pickable == Err(Unpickable::SeveralSeasons) {
                    p.hint { (SEVERAL_SEASONS) }
                }
                @if scored {
                    (self.how_it_scored())
                }
                @if offers {
                    (self.actions(pickable))
                }
            }
        }
    }

    /// "How it scored" (rule 31 of the points design): the six kinds with their points, one marked
    /// "Never" saying so, and the total; then what the points come from and what comes before them
    /// ([`notes`]).
    fn how_it_scored(&self) -> Markup {
        let parts = &self.line.parts;
        let all_words = part_words(parts, self.line.kinds_from.sound_unread);
        html! {
            details.scored {
                summary aria-describedby=(self.name_id) { "How it scored" }
                dl {
                    @for ((kind, points), words) in parts.iter().zip(all_words) {
                        dt {
                            (words)
                            @if kind.is_some_and(|kind| self.points.is_never(kind)) { " (never)" }
                        }
                        dd { (signed(*points, true)) }
                    }
                    dt { "Points" }
                    dd { (signed(total(parts), false)) }
                }
                @for note in notes(self.line) {
                    p { (note) }
                }
            }
        }
    }

    /// The buttons of a line that can be `pickable`: its pick, "Pick this release", or for a
    /// release the settings drop "Pick anyway" with the sentence that says DMM replaces it, when the
    /// title may be picked for; then "Allow again" for a release turned away, or "Never fetch
    /// this" for one a correction did not move away.
    fn actions(&self, pickable: Result<Pick, Unpickable>) -> Markup {
        let id = self.name_id.as_str();
        let info = &self.line.info;
        let name = info.name.trim();
        let path = title_path(self.title);
        let hash = info.info_hash.to_ascii_lowercase();
        html! {
            div.actions {
                @if let (Ok(pick), true) = (pickable, self.pick_allowed) {
                    form.inline method="post" action=(format!("{path}/pick")) data-busy=(PICKING) {
                        input type="hidden" name="hash" value=(hash);
                        input type="hidden" name="holds" value=(holds_value(self.line.holds));
                        (self.episode_fields())
                        input type="hidden" name="passed"
                            value=(releases::passed_over(self.list, &hash).join(","));
                        @match pick {
                            Pick::Plain => {
                                button type="submit" aria-describedby=(id) { "Pick this release" }
                            },
                            Pick::RuledOut(_) => {
                                button type="submit" aria-describedby=(id) { "Pick anyway" }
                            },
                        }
                    }
                    @if let Some(when) = replaced_when(pick, self.engine_on) {
                        span.hint { (when) }
                    }
                }
                @if pickable == Err(Unpickable::TurnedAway) {
                    @let scopes = self.allow_scopes(&hash);
                    @if !scopes.is_empty() {
                        form.inline method="post" action=(format!("{path}/allow")) {
                            input type="hidden" name="hash" value=(hash);
                            @for scope in &scopes {
                                input type="hidden" name="scope" value=(scope);
                            }
                            (self.episode_fields())
                            button type="submit" aria-describedby=(id) { "Allow again" }
                        }
                    }
                } @else if pickable != Err(Unpickable::CorrectedAway) {
                    form.inline method="post" action=(format!("{path}/never")) {
                        input type="hidden" name="hash" value=(hash);
                        input type="hidden" name="name" value=(name);
                        (self.episode_fields())
                        button type="submit" aria-describedby=(id) { "Never fetch this" }
                    }
                }
            }
        }
    }

    /// The season and the episode a show's forms carry, so the page they lead back to asks for the
    /// same episode.
    fn episode_fields(&self) -> Markup {
        html! {
            @if let Some((season, episode)) = self.episode {
                input type="hidden" name="season" value=(season);
                input type="hidden" name="episode" value=(episode);
            }
        }
    }

    /// The `scope` values of the rows that turn the release `hash` away for what was searched, as
    /// "Allow again" sends them. A release with a row that does not decode is turned away for
    /// everything (decision 11), and "all" allows it again.
    fn allow_scopes(&self, hash: &str) -> Vec<String> {
        let mut scopes: Vec<String> = self
            .turned
            .of(hash)
            .iter()
            .filter_map(|row| scope_value(&row.scope, self.title, self.episode))
            .collect();
        let all = "all".to_string();
        if self.turned.unreadable.contains(hash) && !scopes.contains(&all) {
            scopes.push(all);
        }
        scopes
    }
}

/// The `scope` value "Allow again" sends for a row of `scope` on the page of `title`: "all" for a
/// row of everything, and, on a show's page, "S01E03" for one of an episode of that show, when
/// `episode`, the episode the list was asked for, is that one or none. `None` for any other row.
fn scope_value(
    scope: &Scope,
    title: &(MediaType, u64),
    episode: Option<(u32, u32)>,
) -> Option<String> {
    match *scope {
        Scope::Everything => Some("all".to_string()),
        Scope::Episode {
            show,
            season,
            episode: e,
        } if title.0 == MediaType::Show
            && show == title.1
            && episode.is_none_or(|asked| asked == (season, e)) =>
        {
            Some(code((season, e)))
        }
        Scope::Episode { .. } => None,
    }
}

/// A count of channels among the facts of a release or a file, where "7.1 or more", its name on the
/// Settings page and in "How it scored", would read as a condition.
pub(super) fn channels_in_a_line(channels: Channels) -> &'static str {
    match channels {
        Channels::SevenOne => "7.1",
        other => kind_words(AKind::Channels(other)),
    }
}

/// What a line holds and is: for a show, what the release holds; then its resolution, its source,
/// its codec, its picture unless that is SDR, the format and the channels of its sound, its size and
/// its sound's languages, each that it has. The six kinds are those its points are counted from, in
/// the same words but for 7.1 ([`channels_in_a_line`]), and one DMM does not know is left out. A
/// camera recording is of none of the sources that have points, and says that it is one.
fn facts_text(line: &Line, show: bool, counts: &HashMap<u32, usize>) -> String {
    let info = &line.info;
    let mut parts = Vec::new();
    if show {
        parts.push(match line.part_of {
            Some(season) => format!("Part of season {season}"),
            None => holds_words(line.holds, counts),
        });
    }
    let kinds = info.kinds();
    let words = |kind: Option<AKind>| kind.map(kind_words);
    let codec = kinds.codec.filter(|codec| *codec != Codec::Another);
    let picture = kinds.picture.filter(|picture| *picture != Picture::Sdr);
    let sound = kinds.sound.filter(|sound| *sound != Sound::Another);
    let named = [
        words(kinds.resolution.map(AKind::Resolution)),
        words(kinds.source.map(AKind::Source))
            .or_else(|| (info.source == Source::Cam).then_some("Camera")),
        words(codec.map(AKind::Codec)),
        words(picture.map(AKind::Picture)),
        words(sound.map(AKind::Sound)),
        kinds.channels.map(channels_in_a_line),
    ];
    parts.extend(named.into_iter().flatten().map(str::to_string));
    if let Some(bytes) = info.size_bytes {
        parts.push(size_text(bytes));
    }
    if let Some(audio) = audio_words(&info.languages) {
        parts.push(audio);
    }
    parts.join(" · ")
}

/// What a release of a show holds (decision 16).
fn holds_words(holds: Holds, counts: &HashMap<u32, usize>) -> String {
    match holds {
        Holds::Film => "Film".to_string(),
        Holds::ThisEpisode => "This episode".to_string(),
        Holds::Season(season) => match counts.get(&season) {
            Some(1) => format!("Season {season}, its one episode"),
            Some(n) => format!("Season {season}, all {n} episodes"),
            None => format!("Season {season}, every episode"),
        },
        Holds::Seasons(first, last) => format!("Seasons {first} to {last}"),
        Holds::Unknown => "Episodes not known".to_string(),
    }
}

/// The languages of a release's sound as its line says them: "Audio: English and French", or
/// "Audio: several languages" for a release that says it has many. None when it names none.
fn audio_words(codes: &[String]) -> Option<String> {
    if codes.iter().any(|c| c == "mul") {
        return Some("Audio: several languages".to_string());
    }
    let names: Vec<String> = codes
        .iter()
        .filter_map(|c| language_name(c))
        .map(str::to_string)
        .collect();
    (!names.is_empty()).then(|| format!("Audio: {}", in_a_sentence(&names)))
}

/// The English name of a language code `release::parse` reads from a release's name, or that
/// `probe::to_iso639_2` makes of a track's code, which a copy's page names. A language with two
/// three-letter codes, one for libraries and one for terminology, has its name under both.
pub(super) fn language_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "eng" => "English",
        "fre" | "fra" => "French",
        "ger" | "deu" => "German",
        "spa" => "Spanish",
        "ita" => "Italian",
        "rus" => "Russian",
        "hin" => "Hindi",
        "jpn" => "Japanese",
        "kor" => "Korean",
        "por" => "Portuguese",
        "pol" => "Polish",
        "ukr" => "Ukrainian",
        "dut" | "nld" => "Dutch",
        "cze" | "ces" => "Czech",
        "slo" | "slk" => "Slovak",
        "slv" => "Slovenian",
        "hrv" => "Croatian",
        "srp" => "Serbian",
        "bos" => "Bosnian",
        "hbs" => "Serbo-Croatian",
        "mac" | "mkd" => "Macedonian",
        "bul" => "Bulgarian",
        "rum" | "ron" => "Romanian",
        "hun" => "Hungarian",
        "fin" => "Finnish",
        "est" => "Estonian",
        "lav" => "Latvian",
        "lit" => "Lithuanian",
        "swe" => "Swedish",
        "dan" => "Danish",
        "nor" => "Norwegian",
        "nob" => "Norwegian Bokmål",
        "nno" => "Norwegian Nynorsk",
        "ice" | "isl" => "Icelandic",
        "gle" => "Irish",
        "wel" | "cym" => "Welsh",
        "cat" => "Catalan",
        "baq" | "eus" => "Basque",
        "glg" => "Galician",
        "alb" | "sqi" => "Albanian",
        "gre" | "ell" => "Greek",
        "tur" => "Turkish",
        "arm" | "hye" => "Armenian",
        "geo" | "kat" => "Georgian",
        "aze" => "Azerbaijani",
        "kaz" => "Kazakh",
        "uzb" => "Uzbek",
        "heb" => "Hebrew",
        "ara" => "Arabic",
        "per" | "fas" => "Persian",
        "kur" => "Kurdish",
        "urd" => "Urdu",
        "ben" => "Bengali",
        "pan" => "Punjabi",
        "guj" => "Gujarati",
        "mar" => "Marathi",
        "nep" => "Nepali",
        "sin" => "Sinhala",
        "tam" => "Tamil",
        "tel" => "Telugu",
        "mal" => "Malayalam",
        "kan" => "Kannada",
        "chi" | "zho" => "Chinese",
        "yue" => "Cantonese",
        "cmn" => "Mandarin",
        "mon" => "Mongolian",
        "tha" => "Thai",
        "lao" => "Lao",
        "khm" => "Khmer",
        "bur" | "mya" => "Burmese",
        "vie" => "Vietnamese",
        "ind" => "Indonesian",
        "may" | "msa" => "Malay",
        "fil" => "Filipino",
        "tgl" => "Tagalog",
        "swa" => "Swahili",
        "afr" => "Afrikaans",
        "lat" => "Latin",
        _ => return None,
    })
}

/// Whether a release is ready at the debrid service, and, when it is not, how many share it.
fn ready_text(ready: bool, seeders: Option<u32>) -> String {
    match (ready, seeders) {
        (true, _) => "Ready now".to_string(),
        (false, Some(n)) => format!("Not ready: {}", sources(n)),
        (false, None) => "Not ready".to_string(),
    }
}

/// How many share a release: "1 source", "14 sources".
fn sources(n: u32) -> String {
    match n {
        1 => "1 source".to_string(),
        n => format!("{} sources", thousands(n)),
    }
}

/// The filter that dropped a line (decision 17). None for a ruled-out kind, which stands among the
/// line's marks.
fn filter_words(filter: HardFilter) -> Option<&'static str> {
    match filter {
        HardFilter::Cam => Some("A camera recording"),
        HardFilter::RuledOut(_) => None,
        HardFilter::NotReadyNoSeeders => Some("Not ready and no one shares it"),
    }
}

/// What the page says beside a line's `pick` of what becomes of the copy; none for a release that is
/// ranked. With the upgrade engine off (`engine_on`) nothing replaces the copy.
fn replaced_when(pick: Pick, engine_on: bool) -> Option<&'static str> {
    match pick {
        Pick::Plain => None,
        _ if !engine_on => Some(NOT_REPLACED),
        Pick::RuledOut(_) => Some(OF_AN_ALLOWED_KIND),
    }
}

/// Which of its kinds a file whose `sound` counts has from its name only, though DMM read something
/// of it (rules 33 and 42 of the points design): "codec, sound and channels". Then what a name
/// adds to a kind the file states in part: "the plus of HDR10+", "the Atmos of its sound". Each is
/// `None` where there is none of it.
pub(super) fn by_name_only(
    from: &KindsFrom,
    sound: Option<Sound>,
) -> (Option<String>, Vec<&'static str>) {
    let rows = [
        (from.codec, "codec"),
        (from.picture, "picture"),
        (from.sound, "sound"),
        (from.channels, "channels"),
    ];
    let whole = rows
        .into_iter()
        .filter(|(said, _)| *said == SaidBy::TheName);
    let whole: Vec<&str> = whole.map(|(_, row)| row).collect();
    let mut in_part = Vec::new();
    if from.picture == SaidBy::TheFileInPart {
        in_part.push("the plus of HDR10+");
    }
    if from.sound == SaidBy::TheFileInPart {
        in_part.push(match sound {
            Some(Sound::DtsX) => "the X of DTS:X",
            Some(Sound::DtsHdMa) => "the HD MA of DTS-HD MA",
            _ => "the Atmos of its sound",
        });
    }
    let whole = (!whole.is_empty()).then(|| listed(&whole));
    (whole, in_part)
}

/// "codec", "codec and sound", "codec, sound and channels".
fn listed(words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [one] => one.to_string(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

/// The sentence that says the kinds of a release or a file come from the file, with what of them
/// only its name says ([`by_name_only`]). `None` where nothing of the file itself counts.
pub(super) fn from_the_file(from: &KindsFrom, sound: Option<Sound>) -> Option<String> {
    if !from.has_the_file() {
        return None;
    }
    let (whole, in_part) = by_name_only(from, sound);
    // "its codec and sound, and the plus of HDR10+": the plus is none of the kinds in the list.
    let several = whole
        .as_deref()
        .is_some_and(|whole| whole.contains(" and "));
    let in_part = listed(&in_part);
    let by_name = match whole {
        None if in_part.is_empty() => return Some("From the file itself.".to_string()),
        None => in_part,
        Some(whole) if in_part.is_empty() => format!("its {whole}"),
        Some(whole) if several => format!("its {whole}, and {in_part}"),
        Some(whole) => format!("its {whole} and {in_part}"),
    };
    Some(format!(
        "From the file itself, but {by_name} from its name only."
    ))
}

/// After the sentence that the sound of a file is its name's, while the file is not read for its
/// sound yet (rule 40 of the points design).
pub(super) const SOUND_UNREAD: &str = "DMM has not read the format of its sound yet.";

/// The sentences under a line's points (rule 31 of the points design). First, of the points: that
/// its kinds come from its file, with what of them only its name says (rule 33), and that a name
/// without a source or a resolution costs the other kinds their points (rule 7). Then of
/// what DMM asks before the points: that it is ready, and why it comes after every other release as
/// ready (`release::comes_last`).
fn notes(line: &Line) -> Vec<String> {
    let [(resolution, _), (source, _), ..] = line.parts;
    let missing = match (resolution, source) {
        (Some(_), Some(_)) => None,
        (Some(_), None) => Some("source is"),
        (None, Some(_)) => Some("resolution is"),
        (None, None) => Some("resolution and source are"),
    };
    let said = |when: bool, words: &str| when.then(|| words.to_string());
    let from = &line.kinds_from;
    let from_the_file = from_the_file(from, line.info.kinds().sound);
    [
        from_the_file.map(|sentence| match from.names_an_unread_sound() {
            true => format!("{sentence} {SOUND_UNREAD}"),
            false => sentence,
        }),
        missing.map(|missing| {
            format!(
                "Its {missing} not known, so its codec, picture, sound and channels each get the \
                 fewest points any of their kinds has."
            )
        }),
        said(line.info.cached, "Ready now"),
        said(
            line.another_language,
            "Audio in another language: it comes after every other release that is as ready.",
        ),
        said(
            line.too_small,
            "Smaller than 50 MB: it comes after every other release that is as ready.",
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The points of a release or a file: the sum of its six kinds'.
pub(super) fn total(parts: &Parts) -> i64 {
    parts.iter().map(|(_, points)| points).sum()
}

/// Points with their thousands grouped and a minus sign below 0, and, with `plus`, a plus sign for
/// the rest: "+1,080", "−50".
pub(super) fn signed(points: i64, plus: bool) -> String {
    let digits = thousands(points.unsigned_abs());
    match points {
        p if p < 0 => format!("\u{2212}{digits}"),
        _ if plus => format!("+{digits}"),
        _ => digits,
    }
}

/// A mark's words (rule 7). A row turned away with no time shows no date (ruling 2).
fn mark_words(mark: &Mark) -> String {
    match mark {
        Mark::InTheLibrary => "In the library".to_string(),
        Mark::DmmsChoice => "DMM's choice".to_string(),
        Mark::Picked => "Picked".to_string(),
        Mark::NeverFetched { reason, at } => {
            let since = match at {
                Some(at) => format!("Never fetched since {}", short_date(*at)),
                None => "Never fetched".to_string(),
            };
            match reason {
                Reason::TurnedAway => since,
                reason => format!("{since}: {}", reason.words()),
            }
        }
        Mark::FailedCheck { reason, at } => format!(
            "Failed a check on {}: {}",
            short_date(*at),
            picking::failure_words(reason)
        ),
        Mark::CorrectedAway => "Corrected to another title".to_string(),
    }
}

/// The `holds` value a pick's form sends for what a release holds, which [`holds_of_value`] reads.
fn holds_value(holds: Holds) -> String {
    match holds {
        Holds::Film => "film".to_string(),
        Holds::ThisEpisode => "episode".to_string(),
        Holds::Season(season) => format!("season-{season}"),
        Holds::Seasons(first, last) => format!("seasons-{first}-{last}"),
        Holds::Unknown => "unknown".to_string(),
    }
}

/// What a release holds, from the `holds` value its pick's form sends.
fn holds_of_value(value: &str) -> Option<Holds> {
    match value {
        "film" => Some(Holds::Film),
        "episode" => Some(Holds::ThisEpisode),
        "unknown" => Some(Holds::Unknown),
        _ => match value.strip_prefix("seasons-") {
            Some(rest) => {
                let (first, last) = rest.split_once('-')?;
                Some(Holds::Seasons(number(first)?, number(last)?))
            }
            None => Some(Holds::Season(number(value.strip_prefix("season-")?)?)),
        },
    }
}

/// A number a form sends: digits only, that fit a `u32`.
fn number(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

// ── the releases DMM never fetches for the title ─────────────────────────────

/// The box of the releases DMM never fetches for `title` (rule 31): each of `rows` with the
/// release's name, or the day it was turned away when its name is not known, never its hash; its
/// episode for a row of one episode; its reason, who turned it away and, when the name did not
/// give it, the day; and "Allow again", described by the name. Nothing when there are no rows.
pub(super) fn turned_away_box(title: &(MediaType, u64), rows: &[&TurnedAwayRow]) -> Markup {
    let path = title_path(title);
    html! {
        @if !rows.is_empty() {
            section.box.turned-away {
                h2 { "Releases DMM never fetches for this title" }
                ul {
                    @for (i, row) in rows.iter().enumerate() {
                        @let id = format!("turned-away-{}", i + 1);
                        @let name = row.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
                        li {
                            p.name id=(id) {
                                @match name {
                                    Some(name) => (name),
                                    None => { "A release turned away on " (short_date(row.at)) },
                                }
                            }
                            p {
                                @if let Scope::Episode { season, episode, .. } = row.scope {
                                    (code((season, episode))) ": "
                                }
                                (row.reason.words()) ", by " (row.by_name)
                                @if name.is_some() {
                                    " on " (short_date(row.at))
                                }
                            }
                            @if let Some(scope) = scope_value(&row.scope, title, None) {
                                form.inline method="post" action=(format!("{path}/allow")) {
                                    input type="hidden" name="hash" value=(row.hash);
                                    input type="hidden" name="scope" value=(scope);
                                    button type="submit" aria-describedby=(id) { "Allow again" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ── the changes ──────────────────────────────────────────────────────────────

/// The refusal of a change here to anyone but an admin (rule 33); `None` for an admin.
pub(super) fn refuse_member(ctx: &Ctx) -> Option<Response<Body>> {
    (ctx.user.role != Role::Admin).then(|| {
        message(
            StatusCode::FORBIDDEN,
            Some(&ctx.user),
            "Admins only",
            html! { "Only an admin can pick a release or turn one away. " (super::home_link()) },
        )
    })
}

/// A refusal of a change, with the way back to the title.
fn refused(ctx: &Ctx, status: StatusCode, heading: &str, text: &str, back: &str) -> Response<Body> {
    message(
        status,
        Some(&ctx.user),
        heading,
        html! { (text) " " a href=(back) { "Back to the title." } },
    )
}

/// The answer to a form no page sends.
fn malformed(ctx: &Ctx, back: &str) -> Response<Body> {
    form_error(
        FormError::Malformed,
        Some(&ctx.user),
        back,
        "Back to the title.",
    )
}

/// The answer when the store could not be read or written.
fn unavailable(ctx: &Ctx, back: &str) -> Response<Body> {
    refused(
        ctx,
        StatusCode::SERVICE_UNAVAILABLE,
        "Nothing changed",
        "DMM could not read or save what it needed, so nothing was changed. Try again.",
        back,
    )
}

/// A release's hash as a form sends it: 40 hexadecimal digits, read in lower case.
fn hash_field(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

/// The episode a form names: `Some(None)` for a form that names none, and `Some(Some(_))` for a
/// show's form that names one; `None` for a film's form that names one, or a season or an episode
/// that is not a number, or not both.
fn episode_field(title: &(MediaType, u64), form: &Form) -> Option<Option<(u32, u32)>> {
    match (form.get("season"), form.get("episode")) {
        (None, None) => Some(None),
        (Some(season), Some(episode)) if title.0 == MediaType::Show => {
            let (season, episode) = (number(season)?, number(episode)?);
            (episode >= 1).then_some(Some((season, episode)))
        }
        _ => None,
    }
}

/// Where a change leads back to: the title's page with the notice `did` and the fields `also`,
/// which the notice reads to say only what holds, asking for the same episode of a show. Each
/// value of `also` is a hash or a scope's value, which need no escaping.
fn back_with(
    title: &(MediaType, u64),
    did: &str,
    also: &[(&str, &str)],
    episode: Option<(u32, u32)>,
) -> String {
    let mut back = format!("{}?did={did}", title_path(title));
    for (name, value) in also {
        back.push_str(&format!("&{name}={value}"));
    }
    if let Some((season, episode)) = episode {
        back.push_str(&format!("&season={season}&episode={episode}"));
    }
    back
}

/// What a pick of `title`, or of `episode` of the show, was searched for.
fn scope_of(title: &(MediaType, u64), episode: Option<(u32, u32)>) -> PickScope {
    PickScope {
        title: TitleRef {
            kind: MediaKind::from(&title.0),
            tmdb_id: title.1,
        },
        episode,
    }
}

/// `POST /ui/title/{m|s}/{id}/pick` (rules 10 and 32, decisions 7, 8 and 14): record a pick of the
/// release `hash` for the film, or for the episode the form names, with the releases `passed`
/// over, and lead back to the title, whose page says how far it has got. The hashes are checked
/// only for their form, and nothing is searched again. A pick of a release of several seasons, of
/// one turned away or moved away by a correction for what was searched, for a title that is
/// leaving or only came along, or while a pick of the same film or episode is on its way is
/// refused with 409 and records nothing. Before setup is finished the pick is recorded and waits
/// (rule 34). An `over`, which "Pick anyway" sent while there was a highest resolution, is not read.
pub(super) async fn pick(ctx: &Ctx, title: (MediaType, u64), form: &Form) -> Response<Body> {
    if let Some(refused) = refuse_member(ctx) {
        return refused;
    }
    let back = title_path(&title);
    let Some(hash) = hash_field(form.get("hash")) else {
        return malformed(ctx, &back);
    };
    // A show's pick is of the episode searched; a film's names none.
    let Some(episode) = episode_field(&title, form)
        .filter(|episode| episode.is_some() == (title.0 == MediaType::Show))
    else {
        return malformed(ctx, &back);
    };
    let Some(holds) = form.get("holds").and_then(holds_of_value) else {
        return malformed(ctx, &back);
    };
    if (title.0 == MediaType::Movie) != (holds == Holds::Film) {
        return malformed(ctx, &back);
    }
    let passed = form.get("passed").unwrap_or_default().trim();
    let passed: Vec<&str> = match passed {
        "" => Vec::new(),
        passed => passed.split(',').collect(),
    };
    if passed.len() > MOST_PASSED_OVER {
        return malformed(ctx, &back);
    }
    let Some(passed_over) = passed
        .into_iter()
        .map(|h| hash_field(Some(h)))
        .collect::<Option<Vec<String>>>()
    else {
        return malformed(ctx, &back);
    };
    let not_picked = |text: &str| refused(ctx, StatusCode::CONFLICT, "Not picked", text, &back);
    if matches!(holds, Holds::Seasons(..)) {
        return not_picked(SEVERAL_SEASONS);
    }
    let store = &ctx.app.store;
    let lists = match store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            warn!("A pick could not read the lists: {e}");
            return unavailable(ctx, &back);
        }
    };
    // Rule 32 reads the records to tell a title that only came along inside a set, so an
    // unread library is not taken for an empty one.
    let records = match store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!("A pick could not read the records: {e}");
            return unavailable(ctx, &back);
        }
    };
    if let Err(why) = may_pick(&title, &lists, &records) {
        return not_picked(why);
    }
    let kind = MediaKind::from(&title.0);
    let wanted: Vec<(u32, u32)> = episode.into_iter().collect();
    match store.try_turned_away().await {
        Ok(turned) if turned.refuses(&hash, kind, title.1, &wanted) => {
            return not_picked(
                "That release is turned away for this title, so it cannot be picked.",
            )
        }
        Ok(_) => {}
        Err(e) => {
            warn!("A pick could not read the turned-away releases: {e}");
            return unavailable(ctx, &back);
        }
    }
    match store.corrected_away_from(kind, title.1).await {
        Ok(away) if away.get(&hash).is_some_and(|a| a.refuses(&wanted)) => {
            return not_picked(
                "A correction moved that release to another title, so it cannot be picked.",
            )
        }
        Ok(_) => {}
        Err(e) => {
            warn!("A pick could not read the corrections: {e}");
            return unavailable(ctx, &back);
        }
    }
    let req = PickRequest {
        scope: scope_of(&title, episode),
        hash: hash.clone(),
        holds,
        passed_over,
        by: ctx.user.id.clone(),
        by_name: ctx.user.name.clone(),
        at: ctx.now,
        state: PickState::Waiting,
        fetch_retakes: 0,
        check_put_off_at: None,
    };
    match picking::request(&ctx.app, req).await {
        Ok(Requested::Recorded) => {
            info!(
                "{} picked the release {} for {:?} {}",
                ctx.user.name,
                short_hash(&hash),
                title.0,
                title.1
            );
            redirect(&back_with(&title, DID_PICKED, &[], episode))
        }
        Ok(Requested::SetupNotFinished) => {
            redirect(&back_with(&title, DID_PICK_WAITS, &[], episode))
        }
        Ok(Requested::InFlight) => not_picked(PICK_ON_ITS_WAY),
        Err(e) => {
            warn!("A pick could not be saved: {e}");
            unavailable(ctx, &back)
        }
    }
}

/// `POST /ui/title/{m|s}/{id}/never` (rule 27, decision 10): turn the release `hash` away for
/// everything it holds, as "Turned away", listed under this title and each title its record holds,
/// with the name the form sends, and lead back to the title. It ends every decision to keep a file
/// of the release. Nothing is fetched or removed here: the jobs that read the table do the rest.
pub(super) async fn never(ctx: &Ctx, title: (MediaType, u64), form: &Form) -> Response<Body> {
    if let Some(refused) = refuse_member(ctx) {
        return refused;
    }
    let back = title_path(&title);
    let Some(hash) = hash_field(form.get("hash")) else {
        return malformed(ctx, &back);
    };
    let Some(episode) = episode_field(&title, form) else {
        return malformed(ctx, &back);
    };
    let name = form
        .get("name")
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().take(500).collect::<String>());
    let mut titles = vec![TitleRef {
        kind: MediaKind::from(&title.0),
        tmdb_id: title.1,
    }];
    if let Some(rec) = ctx.app.store.get_torrent(hash.clone()).await {
        for (media_type, id) in rec.title_keys() {
            let held = TitleRef {
                kind: MediaKind::from(&media_type),
                tmdb_id: id,
            };
            if !titles.contains(&held) {
                titles.push(held);
            }
        }
    }
    let row = TurnedAwayRow {
        hash: hash.clone(),
        name,
        scope: Scope::Everything,
        titles,
        reason: Reason::TurnedAway,
        by: ctx.user.id.clone(),
        by_name: ctx.user.name.clone(),
        at: ctx.now,
    };
    // The newer decision of an admin wins: turning the release away ends every decision to keep a
    // file of it, in the same transaction (rule 37 of the unread-files design, ruling AF), so no
    // kept file holds a slot on a release an admin has refused.
    let saved = ctx
        .app
        .store
        .turn_away_and_stop_keeping(vec![row], hash.clone());
    match saved.await {
        Ok(()) => {
            info!(
                "{} turned the release {} away from the page of {:?} {}",
                ctx.user.name,
                short_hash(&hash),
                title.0,
                title.1
            );
            redirect(&back_with(&title, DID_NEVER, &[("hash", &hash)], episode))
        }
        Err(e) => {
            warn!("A release could not be turned away: {e}");
            unavailable(ctx, &back)
        }
    }
}

/// `POST /ui/title/{m|s}/{id}/allow` (rule 31): delete the rows of the release `hash` each `scope`
/// names, "all" for its row of everything and "S01E03" for one of an episode of this show, and
/// lead back to the title. Nothing is fetched here.
pub(super) async fn allow(ctx: &Ctx, title: (MediaType, u64), form: &Form) -> Response<Body> {
    if let Some(refused) = refuse_member(ctx) {
        return refused;
    }
    let back = title_path(&title);
    let Some(hash) = hash_field(form.get("hash")) else {
        return malformed(ctx, &back);
    };
    let Some(episode) = episode_field(&title, form) else {
        return malformed(ctx, &back);
    };
    let Some(scopes) = form
        .all("scope")
        .into_iter()
        .map(|v| scope_of_value(&title, v))
        .collect::<Option<Vec<Scope>>>()
        .filter(|scopes| !scopes.is_empty())
    else {
        return malformed(ctx, &back);
    };
    let mut allowed = Vec::new();
    for scope in scopes {
        if let Err(e) = ctx.app.store.allow_again(hash.clone(), scope).await {
            warn!("A release could not be allowed again: {e}");
            return unavailable(ctx, &back);
        }
        allowed.push(match scope {
            Scope::Everything => "all".to_string(),
            Scope::Episode {
                season, episode, ..
            } => code((season, episode)),
        });
    }
    info!(
        "{} allowed the release {} again from the page of {:?} {}",
        ctx.user.name,
        short_hash(&hash),
        title.0,
        title.1
    );
    let mut also = vec![("hash", hash.as_str())];
    also.extend(allowed.iter().map(|scope| ("scope", scope.as_str())));
    redirect(&back_with(&title, DID_ALLOWED, &also, episode))
}

/// The scope an "Allow again" form's `scope` value names on the page of `title`.
fn scope_of_value(title: &(MediaType, u64), value: &str) -> Option<Scope> {
    if value == "all" {
        return Some(Scope::Everything);
    }
    if title.0 != MediaType::Show {
        return None;
    }
    let (season, episode) = value.strip_prefix('S')?.split_once('E')?;
    Some(Scope::Episode {
        show: title.1,
        season: number(season)?,
        episode: number(episode)?,
    })
}
