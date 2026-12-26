//! A title's page: how far the viewer has got with it, why it is in the library, what copies the
//! library holds, and, for a title it does not hold, what could be fetched for it.
//!
//! Every check of what is available is a scrape through the limiter the fetch engine shares, and
//! any signed-in user can open any title's page, so the checks are limited: an answer is kept for a
//! while, one check runs at a time, and a title the library holds is never checked.

use super::copy;
use super::releases;
use super::{form_error, message, not_found};
use crate::app_state::AppState;
use crate::config::Config;
use crate::correcting::{self, Refused, Subject};
use crate::keeping::{self, TitleKey};
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::store::ListSnapshot;
use crate::tasks::{build_acquire_request, group_owned, stored_imdb_id, RecordCoverage};
use crate::titles::{ensure_title_for_page, TitleRecord};
use crate::tmdb_client::{is_youtube_key, ShowStatus};
use crate::torrents::{HeldTitle, Origin, Placement, TitleCopy, TitleRef, TorrentRecord};
use crate::turned_away::{Reason, Scope, TurnedAwayRow};
use crate::ui::html::{layout, list_form, ribbon_mark, title_path, Nav, Notice, ADDING};
use crate::ui::http::{media_code, page, read_form, redirect, safe_back, Form, MAX_FORM_BYTES};
use crate::ui::model::{
    a_set_of, copy_standing, episodes_fetched_again, is_poster_file, load_library,
    next_episode_text, possessives, progress_text, reason_text, season_coming, short_date, Card,
    CardStatus, CopyStanding, SeasonComing, Stage, UNKNOWN_TITLE,
};
use crate::ui::pages::steps::{Steps, Words};
use crate::ui::pages::watchlist::{fate_of, listed_since, Whose};
use crate::ui::Ctx;
use crate::unfinished::Shown;
use crate::users::{Role, UserRecord};
use crate::vfs::MediaType;
use crate::watchlist::LeftReason;
use dav_server::body::Body;
use hyper::{Method, Request, Response, StatusCode};
use maud::{html, Markup};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// How long a request waits for the check that is running before it answers
/// [`Availability::Unknown`] without scraping.
pub(crate) const CHECK_WAIT: Duration = Duration::from_secs(10);

/// How long an answer is kept: an `Unknown` is asked again sooner than the others.
const KEEP_ANSWER: Duration = Duration::from_secs(600);
const KEEP_UNKNOWN: Duration = Duration::from_secs(60);

/// The most titles the answers are kept for.
const KEPT_TITLES: usize = 500;

/// What the line of "What can be fetched" says while the page's script asks what is available, in
/// place of the link that checks without the script (finding 7).
const CHECKING: &str = "Checking what can be fetched…";

/// What the availability line says beside its link when the check `app.js` makes fails (the small
/// fault the follow-up files under finding 7). The script holds no sentence of its own.
const CHECK_FAILED: &str = "DMM could not check. Try again.";

/// The sentence under the line of a copy whose files the debrid service has lost, alone and where
/// `observe` would have another copy fetched ([`lost_words`]). `observe` waits a day by default for
/// the files to come back.
const FILES_LOST: &str = "The debrid service no longer has its files.";
const FILES_LOST_FETCHED_AGAIN: &str = "The debrid service no longer has its files. DMM fetches \
     another copy if they do not come back.";

/// What could be fetched for a title the library does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Availability {
    /// At least one candidate passed the filters; `best` is the quality label of the one the fetch
    /// engine would try first.
    Available { best: String },
    /// The scrape found nothing that passes the filters.
    Nothing,
    /// The title has no IMDB id, so the IMDB-keyed scraper cannot look for it.
    NoImdbId,
    /// TMDB or the scraper failed, or another check took too long.
    Unknown,
}

impl Availability {
    fn kept_for(&self) -> Duration {
        match self {
            Availability::Unknown => KEEP_UNKNOWN,
            _ => KEEP_ANSWER,
        }
    }
}

/// The sentence the page shows for `answer`, the same for a movie and a show, though a show is
/// checked at its first episode. A best candidate whose quality is not known names none.
pub(crate) fn sentence(answer: &Availability) -> String {
    match answer {
        Availability::Available { best } => {
            if *best == QualitySummary::unknown().label() {
                "Available now".to_string()
            } else {
                format!("Available now, up to {best}")
            }
        }
        Availability::Nothing => "Nothing available yet".to_string(),
        Availability::NoImdbId => {
            "This title cannot be fetched: its details are incomplete".to_string()
        }
        Availability::Unknown => "Could not check just now".to_string(),
    }
}

/// The answers of recent checks, by title.
#[derive(Default)]
struct AnswerCache {
    answers: HashMap<(MediaType, u64), (Availability, Instant)>,
}

impl AnswerCache {
    /// The answer for `title` while it is still kept at `now`.
    fn get(&self, title: &(MediaType, u64), now: Instant) -> Option<Availability> {
        let (answer, at) = self.answers.get(title)?;
        (now.saturating_duration_since(*at) < answer.kept_for()).then(|| answer.clone())
    }

    /// Keep `answer` for `title` from `now`. Answers no longer kept are dropped, and then the
    /// oldest until at most [`KEPT_TITLES`] are left.
    fn put(&mut self, title: (MediaType, u64), answer: Availability, now: Instant) {
        self.answers
            .retain(|_, (kept, at)| now.saturating_duration_since(*at) < kept.kept_for());
        self.answers.insert(title, (answer, now));
        while self.answers.len() > KEPT_TITLES {
            let Some(oldest) = self
                .answers
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(title, _)| title.clone())
            else {
                break;
            };
            self.answers.remove(&oldest);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.answers.len()
    }
}

/// The answers kept and the one check that may run, held once per process like the poster cache.
pub(crate) struct AvailabilityChecks {
    answers: Mutex<AnswerCache>,
    running: tokio::sync::Mutex<()>,
    wait: Duration,
}

impl AvailabilityChecks {
    /// A request that finds a check running waits `wait` for it.
    pub(crate) fn new(wait: Duration) -> Self {
        Self {
            answers: Mutex::new(AnswerCache::default()),
            running: tokio::sync::Mutex::new(()),
            wait,
        }
    }

    fn kept(&self, title: &(MediaType, u64)) -> Option<Availability> {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(title, Instant::now())
    }

    fn keep(&self, title: (MediaType, u64), answer: Availability) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(title, answer, Instant::now());
    }
}

/// Whether the library holds a copy of `title`: a counting torrent holds it, and the torrent is
/// still in the account ([`held_copies`]). A title whose only copies have left the account is
/// checked as one with no copy.
async fn in_library(app: &AppState, title: &(MediaType, u64)) -> bool {
    let present: HashSet<String> = app
        .store
        .load_all_infos()
        .await
        .values()
        .map(|info| info.hash.to_ascii_lowercase())
        .collect();
    let unfinished = app.engine.unfinished();
    !held_copies(
        &app.store.all_torrents().await,
        title,
        |hash| unfinished.shown(hash),
        |hash| present.contains(hash),
    )
    .is_empty()
}

/// The copies of `title` the counting torrents of `records` hold that are in the account, by
/// lowercased hash, judged by the standing the title's card counts them by ([`copy_standing`]):
/// `shown` says by a copy's hash how the last listing showed its torrent, and `in_details` whether
/// its torrent is among the stored details. A copy whose torrent has left the account
/// ([`CopyStanding::Gone`]) is not among them; one whose files are lost is.
fn held_copies(
    records: &[(String, TorrentRecord)],
    title: &TitleKey,
    shown: impl Fn(&str) -> Shown,
    in_details: impl Fn(&str) -> bool,
) -> Vec<(String, TitleCopy)> {
    let kind = MediaKind::from(&title.0);
    records
        .iter()
        .filter_map(|(hash, rec)| {
            let hash = hash.to_ascii_lowercase();
            rec.copy_of(kind, title.1).map(|copy| (hash, copy))
        })
        .filter(|(hash, copy)| {
            copy_standing(copy.status, in_details(hash), shown(hash)) != CopyStanding::Gone
        })
        .collect()
}

/// What could be fetched for a title, or `None` when the library holds it: such a title is never
/// checked. An answer kept from a recent check is given again. Otherwise the check waits up to the
/// `checks`' wait for any other check to finish, and answers `Unknown` without scraping when that
/// runs out. A check ranks and labels under `config`, the request's reading of the configuration,
/// and waits for its reads of TMDB no longer than `tmdb_wait` (`Ctx::tmdb_wait`).
pub(crate) async fn availability(
    app: &AppState,
    config: &Config,
    checks: &AvailabilityChecks,
    media_type: MediaType,
    tmdb_id: u64,
    tmdb_wait: Duration,
) -> Option<Availability> {
    let title = (media_type, tmdb_id);
    if in_library(app, &title).await {
        return None;
    }
    check_unheld(app, config, checks, title, tmdb_wait).await
}

/// What could be fetched for `title`, which the caller has found the library holds no copy of, as
/// [`availability`] answers it: the title's page, which has read what the library holds already,
/// asks it without reading the library first. A check that waited for another reads it again,
/// since the title may have come into the library meanwhile, and answers `None` then.
async fn check_unheld(
    app: &AppState,
    config: &Config,
    checks: &AvailabilityChecks,
    title: (MediaType, u64),
    tmdb_wait: Duration,
) -> Option<Availability> {
    if let Some(answer) = checks.kept(&title) {
        return Some(answer);
    }
    let Ok(_running) = tokio::time::timeout(checks.wait, checks.running.lock()).await else {
        debug!(
            "What is available for {:?} {} was not checked: another check is still running",
            title.0, title.1
        );
        if let Some(answer) = checks.kept(&title) {
            return Some(answer);
        }
        checks.keep(title, Availability::Unknown);
        return Some(Availability::Unknown);
    };
    // While this request waited, the title may have come into the library, or another request
    // may have checked it.
    if in_library(app, &title).await {
        return None;
    }
    if let Some(answer) = checks.kept(&title) {
        return Some(answer);
    }
    let answer = check(app, config, &title, tmdb_wait).await;
    checks.keep(title, answer.clone());
    Some(answer)
}

/// Ask the scraper what the fetch engine would try for `title`: a movie, or a show's first
/// episode. The request is built as the fetch engine builds it, from the IMDB id a fetch takes
/// ([`stored_imdb_id`]): that of a copy, such as one whose torrent has left the account, else the
/// title record's, else TMDB's. Records that cannot be read give no copy. The check ranks and labels
/// under `config`, the request's reading of the configuration, so a save that lands while it runs
/// changes neither. It waits for the request's build, which only reads TMDB (its external ids and
/// its details), no longer than `tmdb_wait`, and answers as when it cannot read TMDB when that runs
/// out, which also frees the one check that may run; a read dropped so keeps the place it reserved
/// in the client's pacing (fix round 1 of task 13, F-1). The run's own builds are not bounded, and
/// the scrape keeps its own limits.
async fn check(
    app: &AppState,
    config: &Config,
    title: &(MediaType, u64),
    tmdb_wait: Duration,
) -> Availability {
    let (media_type, tmdb_id) = title.clone();
    let (kind, season, episode) = match media_type {
        MediaType::Movie => (MediaKind::Movie, None, None),
        MediaType::Show => (MediaKind::Series, Some(1), Some(1)),
    };
    let owned = group_owned(&app.store.all_copies().await);
    let hint = stored_imdb_id(&app.store, title.0.clone(), tmdb_id, owned.get(title)).await;
    let build = build_acquire_request(&app.tmdb_client, tmdb_id, kind, season, episode, hint);
    let Ok(built) = tokio::time::timeout(tmdb_wait, build).await else {
        debug!(
            "The check of {media_type:?} {tmdb_id} got no answer from TMDB within {tmdb_wait:?}"
        );
        return Availability::Unknown;
    };
    let req = match built {
        Ok(Some(req)) => req,
        Ok(None) => return Availability::NoImdbId,
        Err(e) => {
            debug!("The check of {media_type:?} {tmdb_id} could not read TMDB: {e}");
            return Availability::Unknown;
        }
    };
    match app.engine.rank_candidates_under(config, &req).await {
        Ok(ranked) => match ranked.first() {
            Some(best) => Availability::Available {
                best: QualitySummary::of_candidate(best).label(),
            },
            None => Availability::Nothing,
        },
        Err(crate::acquire::RankError::Corrections(e)) => {
            debug!("The check of {media_type:?} {tmdb_id} could not read the corrections: {e}");
            Availability::Unknown
        }
        Err(crate::acquire::RankError::TurnedAway(e)) => {
            debug!("The check of {media_type:?} {tmdb_id} could not read the turned-away releases: {e}");
            Availability::Unknown
        }
        Err(crate::acquire::RankError::Readings(e)) => {
            debug!("The check of {media_type:?} {tmdb_id} could not read what the releases' files hold: {e}");
            Availability::Unknown
        }
        Err(crate::acquire::RankError::Search(e)) => {
            debug!("The check of {media_type:?} {tmdb_id} could not scrape: {e}");
            Availability::Unknown
        }
    }
}

// ── the page ─────────────────────────────────────────────────────────────────

const TITLE_PREFIX: &str = "/ui/title/";

/// How far back the page names the users whose entry left.
const LEFT_SHOWN_SECS: u64 = 7 * 86_400;

pub(crate) fn is_title_path(path: &str) -> bool {
    path.starts_with(TITLE_PREFIX)
}

/// What a path under `/ui/title/` asks for.
enum Target {
    /// `/ui/title/{m|s}/{id}`.
    Page,
    /// `/ui/title/{m|s}/{id}/availability`.
    Availability,
    /// `/ui/title/{m|s}/{id}/change`: the steps of a correction of a title on the viewer's own list
    /// that they started, GET, and the change itself, POST (rules 29 and 36 of the re-match design).
    Change,
    /// `/ui/title/s/{id}/started`: the episodes of the show the viewer started, each a link to its
    /// change.
    Started,
    /// `/ui/title/{m|s}/{id}/pick`: an admin's pick of a release, POST (rule 10 of the releases
    /// design).
    Pick,
    /// `/ui/title/{m|s}/{id}/never`: an admin's "Never fetch this", POST (rule 27).
    Never,
    /// `/ui/title/{m|s}/{id}/allow`: an admin's "Allow again", POST (rule 31).
    Allow,
}

/// The title and the target a path names, read as `Form::title` reads a title: `m` or `s`, and
/// an id of digits only that fits a `u64`. Any other path gives `None`.
fn target(path: &str) -> Option<((MediaType, u64), Target)> {
    let mut parts = path.strip_prefix(TITLE_PREFIX)?.split('/');
    let media_type = match parts.next()? {
        "m" => MediaType::Movie,
        "s" => MediaType::Show,
        _ => return None,
    };
    let id = parts.next()?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = id.parse().ok()?;
    let target = match (parts.next(), parts.next()) {
        (None, _) => Target::Page,
        (Some("availability"), None) => Target::Availability,
        (Some("change"), None) => Target::Change,
        (Some("started"), None) => Target::Started,
        (Some("pick"), None) => Target::Pick,
        (Some("never"), None) => Target::Never,
        (Some("allow"), None) => Target::Allow,
        _ => return None,
    };
    Some(((media_type, id), target))
}

/// Answer `GET /ui/title/{m|s}/{id}`, which checks what is available when the query carries
/// `check=1` (the way to check without the script) and lists the releases on an admin's page when
/// it carries `releases=1`, `GET /ui/title/{m|s}/{id}/availability`, a member's change of the
/// title: `GET` and `POST …/change` and `GET /ui/title/s/{id}/started`, and an admin's `POST
/// …/pick`, `…/never` and `…/allow`, which anyone else is refused before the form is read.
pub(crate) async fn handle<B>(ctx: Ctx, req: Request<B>) -> Response<Body>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let Some((title, target)) = target(req.uri().path()) else {
        return not_found(Some(&ctx.user));
    };
    let method = req.method().clone();
    match (method, target) {
        (Method::GET, Target::Availability) => fragment(&ctx, title).await,
        (Method::GET, Target::Page) => {
            let check = req
                .uri()
                .query()
                .and_then(|q| Form::parse(q.as_bytes()).ok())
                .is_some_and(|form| form.get("check") == Some("1"));
            show(&ctx, title, check, req.uri().query()).await
        }
        (Method::GET, Target::Started) => started_screen(&ctx, title).await,
        (method @ (Method::GET | Method::POST), Target::Change) => {
            let form = if method == Method::POST {
                read_form(req.into_body(), MAX_FORM_BYTES).await
            } else {
                Form::parse(req.uri().query().unwrap_or_default().as_bytes())
            };
            let form = match form {
                Ok(form) => form,
                Err(e) => {
                    return form_error(
                        e,
                        Some(&ctx.user),
                        &title_path(&title),
                        "Back to the title.",
                    )
                }
            };
            let Ok(item) = item_of(&form) else {
                return not_found(Some(&ctx.user));
            };
            let mine = Mine::of(&ctx, title, item).await;
            if method == Method::POST {
                make_my_change(&mine, &form).await
            } else {
                my_change_screen(&mine, &form).await
            }
        }
        (Method::POST, target @ (Target::Pick | Target::Never | Target::Allow)) => {
            if let Some(refused) = releases::refuse_member(&ctx) {
                return refused;
            }
            let form = match read_form(req.into_body(), MAX_FORM_BYTES).await {
                Ok(form) => form,
                Err(e) => {
                    return form_error(
                        e,
                        Some(&ctx.user),
                        &title_path(&title),
                        "Back to the title.",
                    )
                }
            };
            match target {
                Target::Pick => releases::pick(&ctx, title, &form).await,
                Target::Never => releases::never(&ctx, title, &form).await,
                _ => releases::allow(&ctx, title, &form).await,
            }
        }
        _ => not_found(Some(&ctx.user)),
    }
}

// ── a member's change of a title on their own list ───────────────────────────

/// The way back from each screen of a member's change, which changes nothing.
const BACK_TO_TITLE: &str = "Back to the title";

/// What a user reads when their own change is refused after they sent it: the copy's page's
/// sentences where they name no copy, and otherwise sentences that name no copy, no file and no
/// release. A title served from no copy DMM can correct (ruling 18), from more than one file
/// (ruling 19), or by a tree older than the last correction is one sentence, which says that an
/// admin can correct it.
fn members_refusal(refused: Refused) -> &'static str {
    match refused {
        Refused::NoSuchCopy => "DMM cannot tell which file in the library you watched, so nothing was changed. An admin can correct it.",
        Refused::StillChecking => "DMM is still checking the library's copy of it. It can be changed once the check is done.",
        Refused::NotReadYet => "DMM has not read the library's copy of it yet. It can be changed once it has.",
        Refused::NotAllowed => "This is not on your list, or you have not started it, so nothing was changed.",
        Refused::Changed => "The library changed while this page was open, so nothing was changed. Look at it again.",
        Refused::Unreadable => "Something DMM needs to read could not be read, so nothing was changed.",
        Refused::NoSuchEpisode
        | Refused::TmdbUnavailable
        | Refused::NothingToChange
        | Refused::Unsaved => copy::refusal(refused),
    }
}

/// [`members_refusal`] on a screen loaded, which changed nothing and so does not say it: the copy's
/// page's sentences of a screen loaded where they name no copy.
fn members_refusal_unsent(refused: Refused) -> &'static str {
    match refused {
        Refused::NoSuchCopy => {
            "DMM cannot tell which file in the library you watched. An admin can correct it."
        }
        Refused::NotAllowed => "This is not on your list, or you have not started it.",
        Refused::Unreadable => {
            "Something DMM needs to read could not be read, so it cannot be changed now."
        }
        Refused::StillChecking | Refused::NotReadYet | Refused::Changed => members_refusal(refused),
        Refused::NoSuchEpisode
        | Refused::TmdbUnavailable
        | Refused::NothingToChange
        | Refused::Unsaved => copy::refusal_unsent(refused),
    }
}

/// What the screens of a user's own change say: the sentences above, the way back to the title, and
/// the confirming sentences told to the user.
static MEMBERS_WORDS: Words = Words {
    unsent: members_refusal_unsent,
    sent: members_refusal,
    status: members_status,
    back: BACK_TO_TITLE,
    which: "it",
    class: "change-page",
    asker: "A change of a title on a list",
    searcher: "The search of a change of a title on a list",
};

/// The status of a refused screen of a member's change: the copy's page's, but 409 where DMM
/// cannot tell which file the library serves, since the title's page exists.
fn members_status(refused: Refused) -> StatusCode {
    match refused {
        Refused::NoSuchCopy => StatusCode::CONFLICT,
        other => copy::refusal_status(other),
    }
}

/// An episode as an address carries it, `S01E02`: `Ok(None)` when the form names none, `Err`
/// when what it names is not one.
fn item_of(form: &Form) -> Result<Option<(u32, u32)>, ()> {
    let Some(item) = form.get("item") else {
        return Ok(None);
    };
    let (season, episode) = item
        .strip_prefix('S')
        .and_then(|rest| rest.split_once('E'))
        .ok_or(())?;
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u32>().ok())
            .flatten()
            .ok_or(())
    };
    Ok(Some((number(season)?, number(episode)?)))
}

/// A user's own change of a title on their list (rules 29 and 30): the whole title, or one episode
/// of a show they started. Its screens name the title and the episode only; the copy the library
/// serves it from is found by `correcting::plan`, so nothing the user is sent names a copy, a file,
/// a release or a hash.
struct Mine<'a> {
    ctx: &'a Ctx,
    title: (MediaType, u64),
    item: Option<(u32, u32)>,
    /// The title's name with its year.
    name: String,
}

impl<'a> Mine<'a> {
    async fn of(ctx: &'a Ctx, title: (MediaType, u64), item: Option<(u32, u32)>) -> Mine<'a> {
        let name = ctx
            .app
            .store
            .get_title(title.0.clone(), title.1)
            .await
            .and_then(|r| copy::record_name(&r))
            .unwrap_or_else(|| UNKNOWN_TITLE.to_string());
        Mine {
            ctx,
            title,
            item,
            name,
        }
    }

    fn title_ref(&self) -> TitleRef {
        TitleRef {
            kind: MediaKind::from(&self.title.0),
            tmdb_id: self.title.1,
        }
    }

    fn subject(&self) -> Subject {
        Subject::Mine {
            title: self.title_ref(),
            episode: self.item,
        }
    }

    /// The address of the title's page, where every screen leads back to.
    fn back(&self) -> String {
        title_path(&self.title)
    }

    /// The field that names the episode, when the change is of one.
    fn item_field(&self) -> Option<(&'static str, String)> {
        self.item.map(|item| ("item", copy::code(item)))
    }

    fn heading(&self) -> String {
        match self.item {
            Some(item) => format!("Change {} of {}", copy::code(item), self.name),
            None => format!("Change {}", self.name),
        }
    }

    /// The screens of the change, headed with what it changes; `sent` when they answer a change
    /// sent.
    fn steps(&self, sent: bool) -> Steps<'a> {
        Steps {
            ctx: self.ctx,
            words: &MEMBERS_WORDS,
            base: self.back(),
            heading: self.heading(),
            subject: html! {},
            carried: self.item_field().into_iter().collect(),
            sent,
        }
    }

    /// Whether the user may change what the screens are drawn for, as `correcting::may_correct`
    /// answers: the title is on their list and they have a play of it, and the episode, when one is
    /// named, is a show's episode they have a play of. `again` when it is read after a change sent
    /// was refused, which a failed read logs.
    async fn allowed(&self, again: bool) -> Result<(), Refused> {
        let items = correcting::may_correct(&self.ctx.app.store, &self.ctx.user, self.title_ref())
            .await
            .map_err(|e| {
                if again {
                    warn!("A change of a title on a list could not read the list or the plays again after a refusal: {e}");
                } else {
                    warn!(
                        "A change of a title on a list could not read the list or the plays: {e}"
                    );
                }
                Refused::Unreadable
            })?;
        correcting::asked_of(items, self.title_ref(), self.item).map(|_| ())
    }

    /// The target a change to `to` names, with the season and episodes `form` gives for a show
    /// chosen for one episode; `Err` when it gives none or what it gives is not a season and
    /// episodes. A user's own change never sets a title aside as nothing.
    fn target(&self, to: copy::To, form: &Form) -> Option<Result<correcting::Target, bool>> {
        Some(Ok(match (to, self.item) {
            (copy::To::Film(id), _) => correcting::Target::Film(id),
            (copy::To::Show(id), None) => correcting::Target::Show(id),
            (copy::To::Show(id), Some(_)) => match copy::episodes_of(form) {
                Some(Ok((season, first, last))) => correcting::Target::Episodes {
                    show: id,
                    season,
                    first,
                    last,
                },
                given => return Some(Err(given.is_some())),
            },
            (copy::To::Nothing, _) => return None,
        }))
    }
}

/// `GET …/change`: by the fields given, the search for what the title or the episode really is,
/// the season and episode of a show chosen for one episode, or the confirming screen.
async fn my_change_screen(mine: &Mine<'_>, form: &Form) -> Response<Body> {
    let steps = mine.steps(false);
    if let Err(refused) = mine.allowed(false).await {
        return steps.refuse(refused);
    }
    // What `correcting` refuses before it asks TMDB, such as a title the library serves from no
    // copy it can name (rulings 18 and 19), is said before the search.
    let ctx = mine.ctx;
    if let Err(refused) = correcting::names_a_copy(&ctx.app, &ctx.user, &mine.subject()).await {
        return steps.refuse(refused);
    }
    let Some(to) = form.get("to") else {
        // A change of the whole title to that title itself would change nothing.
        let now = mine.item.is_none().then(|| mine.title_ref());
        return steps.search(form, now).await;
    };
    let Some(to) = copy::To::parse(to) else {
        return not_found(Some(&mine.ctx.user));
    };
    match mine.target(to, form) {
        None => not_found(Some(&mine.ctx.user)),
        Some(Ok(target)) => my_confirm_screen(mine, &steps, to, target, None).await,
        Some(Err(given)) => my_episode_screen(mine, &steps, to, given).await,
    }
}

/// The season and episode of the show `to` chosen for one episode, filled in from that episode,
/// with what was not a season and episode said in the problem colour when `given`.
async fn my_episode_screen(
    mine: &Mine<'_>,
    steps: &Steps<'_>,
    to: copy::To,
    given: bool,
) -> Response<Body> {
    let (season, episode) = mine.item.map_or((String::new(), String::new()), |(s, e)| {
        (s.to_string(), e.to_string())
    });
    steps
        .episode(to, [season, episode, String::new()], given)
        .await
}

/// The confirming screen: what the change does, in the sentences the copy's page says, told to the
/// user ("your list", "your play"), and a form that carries the episode, the target and the plan's
/// fingerprint, with one filled button. `problem` is a refusal of the change just sent, drawn above
/// the screen as it is now.
async fn my_confirm_screen(
    mine: &Mine<'_>,
    steps: &Steps<'_>,
    to: copy::To,
    target: correcting::Target,
    problem: Option<Refused>,
) -> Response<Body> {
    let ctx = mine.ctx;
    let planned = correcting::plan(
        &ctx.app,
        &ctx.user,
        &mine.subject(),
        Some(&target),
        ctx.now,
        ctx.tmdb_wait,
    )
    .await;
    steps.confirm_change(planned, problem, to, target).await
}

/// `POST …/change`: make the change the confirming screen was drawn for. `correcting::apply`
/// checks again, under the lock, that the title is still on the user's list and the play still
/// stored. It answers 303 to the title's page with the notice of what was done; a refusal draws
/// the screen as it is now under its sentence.
async fn make_my_change(mine: &Mine<'_>, form: &Form) -> Response<Body> {
    let ctx = mine.ctx;
    let steps = mine.steps(true);
    let Some(to) = form.get("to").and_then(copy::To::parse) else {
        return not_found(Some(&ctx.user));
    };
    let target = match mine.target(to, form) {
        None => return not_found(Some(&ctx.user)),
        Some(Ok(target)) => target,
        // A show for one episode sent with no season and episodes, or with ones that are not
        // numbers: the screen that asks for them, with 422, to a user who may change it.
        Some(Err(_)) => {
            return match mine.allowed(false).await {
                Ok(()) => my_episode_screen(mine, &steps, to, true).await,
                Err(refused) => steps.refuse(refused),
            }
        }
    };
    let made = correcting::apply(
        &ctx.app,
        &ctx.user,
        &mine.subject(),
        Some(&target),
        form.get("drawn").unwrap_or_default(),
        ctx.now,
        ctx.tmdb_wait,
    )
    .await;
    match made {
        Ok(_) => {
            let mut back = format!("{}?did=changed&to={}", mine.back(), to.value());
            if let Some((field, value)) = mine.item_field() {
                back.push_str(&format!("&{field}={value}"));
            }
            redirect(&back)
        }
        Err(refused) => {
            // The screen as it is now, read afresh: the user may no longer change it.
            if let Err(now) = mine.allowed(true).await {
                return steps.refuse(now);
            }
            // TMDB was asked once already within the bound; the screen is drawn without its
            // sentences rather than ask again.
            if refused == Refused::TmdbUnavailable {
                return steps.refuse(refused);
            }
            my_confirm_screen(mine, &steps, to, target, Some(refused)).await
        }
    }
}

/// `GET /ui/title/s/{id}/started`: the episodes of the show the user may change one of, by season
/// and number, each a link to the change of that episode. A film has no such screen.
async fn started_screen(ctx: &Ctx, title: (MediaType, u64)) -> Response<Body> {
    if title.0 != MediaType::Show {
        return not_found(Some(&ctx.user));
    }
    let mine = Mine::of(ctx, title, None).await;
    let steps = Steps {
        heading: format!("Which episode of {} is something else?", mine.name),
        ..mine.steps(false)
    };
    let items = match correcting::may_correct(&ctx.app.store, &ctx.user, mine.title_ref()).await {
        Ok(items) => items,
        Err(e) => {
            warn!("The episodes started of a show could not be read: {e}");
            return steps.refuse(Refused::Unreadable);
        }
    };
    if items.is_empty() {
        return steps.refuse(Refused::NotAllowed);
    }
    let mut seasons: Vec<(u32, Vec<(u32, u32)>)> = Vec::new();
    for item in items {
        match seasons.last_mut() {
            Some((season, episodes)) if *season == item.0 => episodes.push(item),
            _ => seasons.push((item.0, vec![item])),
        }
    }
    let address = steps.address("change");
    steps.screen(
        StatusCode::OK,
        html! {
            @for (season, episodes) in &seasons {
                h2 {
                    @if *season == 0 { "Specials" } @else { "Season " (season) }
                }
                ul.picks {
                    @for item in episodes {
                        li {
                            a href=(format!("{address}?item={}", copy::code(*item))) {
                                (copy::code(*item))
                            }
                        }
                    }
                }
            }
            p.alone { a href=(mine.back()) { (BACK_TO_TITLE) } }
        },
    )
}

/// What the title's page says after the viewer's own change of it, drawn only while the store
/// holds a correction the viewer made to the title the address names: of those, one made from the
/// episode the address names first, then the latest. A file corrected before keeps what DMM showed
/// before its first correction (decision 4), so what it was is not tested otherwise.
async fn my_change_notice(
    ctx: &Ctx,
    title: &(MediaType, u64),
    query: Option<&str>,
) -> Option<Notice> {
    let form = Form::parse(query?.as_bytes()).ok()?;
    if form.get("did")? != "changed" {
        return None;
    }
    let to = form.get("to").and_then(copy::To::parse)?;
    let item = item_of(&form).ok()?;
    let (to_kind, to_id) = match to {
        copy::To::Film(id) => (MediaKind::Movie, id),
        copy::To::Show(id) => (MediaKind::Series, id),
        copy::To::Nothing => return None,
    };
    let from = TitleRef {
        kind: MediaKind::from(&title.0),
        tmdb_id: title.1,
    };
    let is = |t: &Option<HeldTitle>, kind: MediaKind, id: u64| {
        t.as_ref()
            .is_some_and(|t| t.kind == kind && t.tmdb_id == id)
    };
    let all = ctx.app.store.try_all_corrections().await.ok()?;
    let from_the_item = |c: &crate::corrections::Correction| match item {
        None => true,
        Some(item) => matches!(
            &c.was,
            Placement::Episodes { tmdb_id, episodes } if *tmdb_id == title.1 && episodes.contains(&item)
        ),
    };
    let made = all
        .by_hash
        .values()
        .flatten()
        .filter(|c| c.by == ctx.user.id && is(&c.title, to_kind, to_id))
        .max_by_key(|c| (from_the_item(c), c.at))?;
    let mut names = copy::Names::default();
    names.add(made.title.iter().chain(&made.was_title));
    let page_name = ctx
        .app
        .store
        .get_title(title.0.clone(), title.1)
        .await
        .and_then(|r| copy::record_name(&r));
    let name_of = |key: &(MediaType, u64)| (key == title).then(|| page_name.clone()).flatten();
    let name = |t: TitleRef| names.of(t, &name_of);
    let was = match item {
        None => name(from),
        Some(item) => format!("{} of {}", copy::code(item), name(from)),
    };
    // Of a whole title, the files beside it were changed too, so the notice names what the title
    // now is, not what one file is.
    let to_name = name(TitleRef {
        kind: to_kind,
        tmdb_id: to_id,
    });
    let now = match (item, to_kind) {
        (None, MediaKind::Movie) => format!("the film {to_name}"),
        (None, _) => format!("the show {to_name}"),
        (Some(_), _) => copy::what(&made.to, &name),
    };
    Some(Notice::worked(format!(
        "Changed: what DMM showed as {was} is now {now}."
    )))
}

/// What is available, as one element holding one sentence of plain text: the fragment route's
/// whole answer, and the page's own line once it has checked.
fn answer_markup(answer: &Availability) -> Markup {
    html! { p.availability { (sentence(answer)) } }
}

/// Answer the fragment route. A title the library holds is never checked, and answers 404.
async fn fragment(ctx: &Ctx, title: (MediaType, u64)) -> Response<Body> {
    let answer = availability(
        &ctx.app,
        &ctx.config,
        &ctx.checks,
        title.0.clone(),
        title.1,
        ctx.tmdb_wait,
    )
    .await;
    match answer {
        Some(answer) => page(StatusCode::OK, answer_markup(&answer)),
        None => not_found(Some(&ctx.user)),
    }
}

/// One line of the "Who lists it" box.
struct WhyLine {
    text: String,
    /// The user whose entry the line names, and whether they keep the title forever, when the
    /// viewer may change that entry: their own, or anyone's for an admin.
    controls: Option<(String, bool)>,
}

/// The lines of the "Who lists it" box: one per user who lists the title, the viewer's first and
/// then the others by name, each giving its date once, and one per user whose entry left in the
/// last seven days, newest first, the viewer as "You". The viewer's own line says since when and
/// how the title is on their list ("On your list since 3 Dec, added here."), since their progress
/// has a line of its own under the title's kind; another lister's adds theirs ("On Jo's list since
/// 3 Dec, added here. Not started."). The viewer's own lines speak of "your list", anyone else's
/// of "their list".
async fn why_lines(
    ctx: &Ctx,
    lists: &ListSnapshot,
    title: &(MediaType, u64),
    record: Option<&TitleRecord>,
    users: &HashMap<String, UserRecord>,
) -> (Vec<WhyLine>, Vec<String>) {
    let whose = |user: &UserRecord| {
        if user.id == ctx.user.id {
            Whose::Yours
        } else {
            Whose::Theirs
        }
    };
    let who = |user: &UserRecord| match whose(user) {
        Whose::Yours => "You".to_string(),
        Whose::Theirs => user.name.clone(),
    };
    let list = |user: &UserRecord| match whose(user) {
        Whose::Yours => "your list",
        Whose::Theirs => "their list",
    };
    // Whose list an entry is on: "your list", or "Jo's list".
    let named_list = |user: &UserRecord| match whose(user) {
        Whose::Yours => "your list".to_string(),
        Whose::Theirs => format!("{} list", possessives(std::slice::from_ref(&user.name))),
    };
    let mut entries: Vec<_> = lists
        .entries
        .iter()
        .filter(|e| e.media_type == title.0 && e.tmdb_id == title.1)
        .filter_map(|e| users.get(&e.user_id).map(|user| (e, user)))
        .collect();
    entries.sort_by_cached_key(|(_, user)| (user.id != ctx.user.id, user.name.to_lowercase()));
    let mut listers = Vec::with_capacity(entries.len());
    for (entry, user) in entries {
        let since = listed_since(entry, whose(user), &named_list(user));
        let text = match whose(user) {
            Whose::Yours => since,
            Whose::Theirs => {
                let watch = ctx
                    .app
                    .store
                    .get_watch(user.id.clone(), title.0.clone(), title.1)
                    .await;
                format!(
                    "{since} {}.",
                    progress_text(title.0.clone(), watch.as_ref(), record)
                )
            }
        };
        let may_change = ctx.user.role == Role::Admin || user.id == ctx.user.id;
        listers.push(WhyLine {
            text,
            controls: may_change.then(|| (user.id.clone(), entry.keep_forever)),
        });
    }
    let since = ctx.now.saturating_sub(LEFT_SHOWN_SECS);
    let mut left: Vec<_> = lists
        .left
        .iter()
        .filter(|l| l.media_type == title.0 && l.tmdb_id == title.1 && l.left_at >= since)
        .filter_map(|l| users.get(&l.user_id).map(|user| (l, user)))
        .collect();
    left.sort_by_cached_key(|(l, user)| (std::cmp::Reverse(l.left_at), user.name.to_lowercase()));
    let left = left
        .into_iter()
        .map(|(l, user)| {
            let day = short_date(l.left_at);
            match l.reason {
                LeftReason::Finished => format!(
                    "{} finished it on {day}, so it left {}.",
                    who(user),
                    list(user)
                ),
                LeftReason::Removed => format!("{} removed it on {day}.", who(user)),
            }
        })
        .collect();
    (listers, left)
}

/// The two lines under a title's name: what it is, and when a show's next episode airs
/// ([`next_episode_text`]).
///
/// The first is "Film", "Show (ended)" (TMDB's ended or cancelled), or "Show" alone when TMDB
/// lists the show as planned or as a pilot, gives a status the service does not read, or the
/// record has none. A running show (returning, or in production) says which season is coming
/// when its record can tell ([`season_coming`]): "Show (season 2 coming on 14 Jan 2027)", "Show
/// (season 2 starts today)" or "Show (season 2 coming soon)". Otherwise it is "Show (still
/// running)". The second line is left out when the first names the day a season starts, since it
/// would say the same.
fn kind_lines(
    media_type: &MediaType,
    record: Option<&TitleRecord>,
    now: u64,
) -> (String, Option<String>) {
    let status = record.and_then(|r| r.status);
    let coming = match (media_type, status) {
        (MediaType::Show, Some(ShowStatus::Returning)) => {
            record.and_then(|r| season_coming(r, now))
        }
        _ => None,
    };
    let names_the_day = matches!(
        coming,
        Some(SeasonComing::On { .. } | SeasonComing::Today { .. })
    );
    let kind = match (media_type, status, coming) {
        (MediaType::Movie, _, _) => "Film".to_string(),
        (MediaType::Show, Some(ShowStatus::Ended), _) => "Show (ended)".to_string(),
        (MediaType::Show, Some(ShowStatus::Returning), Some(coming)) => {
            format!("Show ({})", coming.words())
        }
        (MediaType::Show, Some(ShowStatus::Returning), None) => "Show (still running)".to_string(),
        (MediaType::Show, Some(ShowStatus::Other) | None, _) => "Show".to_string(),
    };
    let next = match media_type {
        MediaType::Show if !names_the_day => record
            .and_then(|r| r.next_episode.as_ref())
            .and_then(|next| next_episode_text(next, now)),
        _ => None,
    };
    (kind, next)
}

/// What a show copy holds: "13 episodes, seasons 1 to 2", "1 episode, season 3", or, for a copy
/// whose episodes could not be read from its file names, "Episodes not known".
fn episodes_text(episodes: &[(u32, u32)]) -> String {
    let episodes: BTreeSet<&(u32, u32)> = episodes.iter().collect();
    let (Some(first), Some(last)) = (episodes.first(), episodes.last()) else {
        return "Episodes not known".to_string();
    };
    let count = match episodes.len() {
        1 => "1 episode".to_string(),
        n => format!("{n} episodes"),
    };
    if first.0 == last.0 {
        format!("{count}, season {}", first.0)
    } else {
        format!("{count}, seasons {} to {}", first.0, last.0)
    }
}

/// One copy of `title` as "What the library holds" says it, in parts, from `torrent`, the record
/// of the torrent that holds it: what it holds and its quality; then "part of a set of 24 films"
/// when the torrent holds more than one title (ruling 10 of the plan); then, once it is in
/// (`Verified`), how the torrent came to hold it (rule 58), or, while it is on its way, that it is
/// being fetched. `standing` is the copy's, as its title's card counts it; one whose files are lost
/// is not on its way, and says how it came. `progress` is the percentage the fetch engine's last
/// scan saw it downloading at (`AcquisitionEngine::download_progress`), shown rounded down in
/// brackets while it is below 100: "being fetched (42%)". `name_of` names a title as its card does.
/// How the copy came, or that it is being fetched, is the last part, so that an admin's page can
/// say in its place how far a pick of the copy has got ([`HeldLine::text`]); the parts are joined
/// by " · ".
fn copy_parts(
    title: &TitleKey,
    episodes: &[(u32, u32)],
    torrent: &TorrentRecord,
    standing: CopyStanding,
    progress: Option<f64>,
    name_of: impl Fn(&TitleKey) -> Option<String>,
) -> Vec<String> {
    let holds = match title.0 {
        MediaType::Movie => "Film".to_string(),
        MediaType::Show => episodes_text(episodes),
    };
    let quality = torrent
        .quality_of(MediaKind::from(&title.0), title.1)
        .cloned()
        .unwrap_or_else(QualitySummary::unknown)
        .label();
    let mut parts = vec![holds, quality];
    let held: BTreeSet<TitleKey> = torrent.title_keys().into_iter().collect();
    if held.len() > 1 {
        let all_films = held
            .iter()
            .all(|(media_type, _)| *media_type == MediaType::Movie);
        parts.push(format!("part of {}", a_set_of(held.len(), all_films)));
    }
    // While the copy is coming in, "being fetched" says it, and "fetched for a list" would say
    // "fetched" again in another tense (fix round 1, P-M7).
    let on_its_way = standing == CopyStanding::OnItsWay;
    parts.push(match progress {
        Some(percent) if on_its_way && percent < 100.0 => {
            format!("being fetched ({}%)", percent.floor() as u32)
        }
        _ if on_its_way => "being fetched".to_string(),
        _ => arrival(title, torrent, name_of),
    });
    parts
}

/// How `torrent` came to hold its copy of `title` (rule 58): "fetched for a list" when DMM fetched
/// it for this title (`keeping::holds_as_its_own`), "came with Skyfall" when DMM fetched it for
/// another title, which `name_of` names, or "came with another title" when the record names none
/// it holds, and "added directly" when it was added at the debrid service. Whether DMM fetched it
/// is read from its origin alone (ruling 14), so a torrent added directly whose record names an
/// episode, as a move writes one, still reads "added directly".
fn arrival(
    title: &TitleKey,
    torrent: &TorrentRecord,
    name_of: impl Fn(&TitleKey) -> Option<String>,
) -> String {
    match torrent.origin {
        Origin::AddedDirectly => "added directly".to_string(),
        Origin::Fetched if keeping::holds_as_its_own(torrent, title) => {
            "fetched for a list".to_string()
        }
        Origin::Fetched => {
            let fetched_for = torrent
                .fetched_for
                .filter(|f| torrent.holds(f.kind, f.tmdb_id))
                .and_then(|f| name_of(&(crate::tasks::media_type_of(f.kind), f.tmdb_id)));
            format!(
                "came with {}",
                fetched_for.as_deref().unwrap_or("another title")
            )
        }
    }
}

/// One line per copy of `title` the library holds, in `order`, the copy the library plays or the
/// best one first, or `None` when it holds none. Each copy is a counting torrent of `records` that
/// holds the title (`TorrentRecord::copy_of`), and a show copy holds the episodes its record
/// supplies, as the episode monitor counts them (`tasks::group_owned`). `shown` says by a copy's
/// hash how the last listing showed its torrent, and `in_details` whether its torrent is among the
/// stored details: a copy whose torrent has left the account has no line ([`held_copies`]), and one
/// whose files are lost keeps its line, which [`lost_words`] adds to. `progress` gives a
/// copy's download progress by its hash, and `name_of` names a title as its card does. Each line
/// comes with its copy's hash, which only an admin's page turns into the address of the copy's
/// page, and the episodes it supplies, and is given in its parts ([`copy_parts`]).
fn holds_lines(
    records: &[(String, TorrentRecord)],
    title: &TitleKey,
    order: &crate::selection::CopyOrder,
    shown: impl Fn(&str) -> Shown,
    in_details: impl Fn(&str) -> bool,
    progress: impl Fn(&str) -> Option<f64>,
    name_of: impl Fn(&TitleKey) -> Option<String>,
) -> Option<Vec<HeldLine>> {
    let kind = MediaKind::from(&title.0);
    let owned = held_copies(records, title, &shown, &in_details);
    let groups = group_owned(&owned);
    let group = groups.get(title)?;
    let by_hash: HashMap<String, &TorrentRecord> = records
        .iter()
        .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec))
        .collect();
    let mut copies: Vec<(&RecordCoverage, &TorrentRecord)> = group
        .coverage
        .iter()
        .filter_map(|c| by_hash.get(&c.hash).map(|rec| (c, *rec)))
        .collect();
    // A place is worked out from the names of the copy's files, so once for each copy.
    copies
        .sort_by_cached_key(|(c, rec)| std::cmp::Reverse(order.place(&c.hash, rec, kind, title.1)));
    Some(
        copies
            .into_iter()
            .map(|(c, rec)| {
                let progress = progress(&c.hash);
                let standing = copy_standing(rec.status, in_details(&c.hash), shown(&c.hash));
                let rec = order.as_judged(&c.hash, rec);
                HeldLine {
                    parts: copy_parts(title, &c.episodes, rec, standing, progress, &name_of),
                    hash: c.hash.clone(),
                    episodes: c.episodes.clone(),
                    progress,
                    standing,
                    lost: kind == MediaKind::Series && rec.lost_its_episodes(title.1),
                }
            })
            .collect(),
    )
}

/// One copy's line of "What the library holds" ([`holds_lines`]).
struct HeldLine {
    /// The copy's lowercased hash.
    hash: String,
    /// The episodes a show's copy supplies.
    episodes: Vec<(u32, u32)>,
    /// Its line, in parts.
    parts: Vec<String>,
    /// Its download progress.
    progress: Option<f64>,
    /// Where the copy stands, as the title's card counts it.
    standing: CopyStanding,
    /// Whether the show's copy lost its episodes (`TorrentRecord::lost_its_episodes`): an admin's
    /// page says so in [`copy::LOST_ITS_EPISODES`] under its line, and a member's draws neither.
    lost: bool,
}

impl HeldLine {
    /// The line as `picks` has an admin's page say it: how far a pick of the copy has got in place
    /// of how it came while one is open, and "Picked" at its end once a pick of it is swapped in
    /// (rule 21 of the releases design); then, from the title's turned-away rows `turned`, whether
    /// the copy was marked as bad. Without `picks`, as everyone else's page says it.
    fn text(&self, picks: Option<&releases::Picks>, turned: &[&TurnedAwayRow]) -> String {
        let mut parts = self.parts.clone();
        if let Some(picks) = picks {
            let settled = self.standing != CopyStanding::OnItsWay;
            if let Some(words) = picks.on_its_way(&self.hash, self.progress, settled) {
                parts.pop();
                parts.push(words);
            } else if picks.is_live(&self.hash) {
                parts.push("Picked".to_string());
            }
            parts.extend(marked_as_bad(turned, &self.hash));
        }
        parts.join(" · ")
    }
}

/// The sentence under the line of each copy among `lines`, those of `title`, whose files the debrid
/// service has lost, by the copy's hash. It says that DMM fetches another only where that would
/// happen once `observe` gives the copy up: `searched_for`, the title is on a list and has an IMDb
/// id; the engine would give the copy up (`AcquisitionEngine::replaces_when_lost`); and no other
/// copy plays or comes in, for a show with one of the lost episodes at least that the episode
/// monitor would fetch.
async fn lost_words(
    ctx: &Ctx,
    lists: &ListSnapshot,
    records: &[(String, TorrentRecord)],
    title: &TitleKey,
    lines: &[HeldLine],
    searched_for: bool,
) -> HashMap<String, &'static str> {
    let mut words = HashMap::new();
    let supplied = || lines.iter().filter(|line| line.standing.counts());
    for line in lines.iter().filter(|l| l.standing == CopyStanding::Lost) {
        let given_up = records.iter().any(|(hash, rec)| {
            hash.eq_ignore_ascii_case(&line.hash) && ctx.app.engine.replaces_when_lost(rec)
        });
        let another = match title.0 {
            _ if !searched_for || !given_up => false,
            MediaType::Movie => supplied().next().is_none(),
            MediaType::Show => {
                let held: HashSet<&(u32, u32)> = supplied().flat_map(|l| &l.episodes).collect();
                let missing = line.episodes.iter().filter(|e| !held.contains(e));
                let missing: Vec<(u32, u32)> = missing.copied().collect();
                let store = &ctx.app.store;
                match episodes_fetched_again(store, &lists.entries, title.1, &missing).await {
                    Ok(fetched) => !fetched.is_empty(),
                    Err(e) => {
                        warn!("A title's page could not read who watched its lost episodes: {e}");
                        false
                    }
                }
            }
        };
        let said = if another {
            FILES_LOST_FETCHED_AGAIN
        } else {
            FILES_LOST
        };
        words.insert(line.hash.clone(), said);
    }
    words
}

/// What of the copy `hash` its rows in `turned` mark as bad: "marked as bad" for the whole copy,
/// "S02E03 marked as bad" for episodes of it. A row "Never fetch this" wrote is no mark as bad.
fn marked_as_bad(turned: &[&TurnedAwayRow], hash: &str) -> Option<String> {
    let marks: Vec<&&TurnedAwayRow> = turned
        .iter()
        .filter(|row| row.hash.eq_ignore_ascii_case(hash) && row.reason != Reason::TurnedAway)
        .collect();
    if marks.iter().any(|row| row.scope == Scope::Everything) {
        return Some("marked as bad".to_string());
    }
    let episodes: Vec<(u32, u32)> = marks
        .iter()
        .filter_map(|row| match row.scope {
            Scope::Episode {
                season, episode, ..
            } => Some((season, episode)),
            Scope::Everything => None,
        })
        .collect();
    (!episodes.is_empty()).then(|| format!("{} marked as bad", copy::codes(&episodes)))
}

/// Answer the page: 404 when TMDB gives no details and the library neither holds nor lists the
/// title; 503 when the lists cannot be read. Under the line that says what kind of title it is, a
/// line for the viewer alone says how far they have got, when they list it or have watched any of
/// it. The second box says what the library holds, or, for a title it does not hold, what is
/// available: checked here with `check`, else by `app.js` from the fragment route, with a link to
/// check for a browser without the script. A listed title DMM cannot fetch has no second box, since
/// its status line says so already, and a listed title whose check, here or kept from an earlier
/// one, found no IMDB id is drawn the same way; the page writes nothing for either. The title's
/// record is read from TMDB within `Ctx::tmdb_wait`, the stored record standing in for an answer
/// that does not come by then, before the library is read, so that the title's card, which says a
/// listed title whose record has no IMDB id cannot be fetched, reads the record the page shows
/// (finding 49 of the follow-up, fix round 1 of task 13). What a list change made here did, from the
/// page's own `query` ([`super::watchlist::list_notice`], judged against the library the page
/// loaded), stands under the title's name: the page draws no card, so the notice is never in one,
/// and its forms' way back names none.
async fn show(
    ctx: &Ctx,
    title: (MediaType, u64),
    check: bool,
    query: Option<&str>,
) -> Response<Body> {
    let path = title_path(&title);
    let store = &ctx.app.store;
    // TMDB is waited for no longer than the page's bound; the stored record stands in for an
    // answer that does not come, as for a failed one (finding 47 of the follow-up).
    let record = ensure_title_for_page(
        store,
        &ctx.app.tmdb_client,
        title.0.clone(),
        title.1,
        ctx.now,
        ctx.tmdb_wait,
    )
    .await;
    let library = match load_library(&ctx.app, &ctx.config, &ctx.user, ctx.now).await {
        Ok(library) => library,
        Err(e) => {
            warn!("A title's page could not read the library: {e}");
            return message(
                StatusCode::SERVICE_UNAVAILABLE,
                Some(&ctx.user),
                "Title unavailable",
                html! { "The library could not be read. Try again. " a href=(path) { "Back to the title." } },
            );
        }
    };
    // An admin's page shows the title's picks and the releases DMM never fetches for it; a
    // member's shows neither (rule 33 of the releases design).
    let admin = ctx.user.role == Role::Admin;
    let picks = match admin {
        true => Some(releases::Picks::read(ctx, &title).await),
        false => None,
    };
    let turned = match admin {
        true => match store.try_turned_away().await {
            Ok(turned) => Some(turned),
            Err(e) => {
                warn!("A title's page could not read the turned-away releases: {e}");
                None
            }
        },
        false => None,
    };
    let turned_rows = turned
        .as_ref()
        .map(|t| t.for_title(MediaKind::from(&title.0), title.1))
        .unwrap_or_default();
    let release_notice = match &picks {
        Some(picks) => releases::notice(ctx, query, picks, &title, turned.as_ref()).await,
        None => None,
    };
    let notice = match release_notice {
        Some(notice) => Some(notice),
        None => match my_change_notice(ctx, &title, query).await {
            Some(notice) => Some(notice),
            None => super::watchlist::list_notice(ctx, query, &library)
                .await
                .map(|n| n.notice),
        },
    };
    let card = library.card(title.clone());
    if record.is_none() && card.is_none() {
        return not_found(Some(&ctx.user));
    }
    // What the fetch engine's last scan saw, and the stored details the library was read with:
    // the page asks the debrid service nothing.
    let records = store.all_torrents().await;
    let holds = holds_lines(
        &records,
        &title,
        library.copy_order(),
        |hash| ctx.app.engine.unfinished().shown(hash),
        |hash| library.in_details(hash),
        |hash| ctx.app.engine.download_progress(hash),
        |key| library.name_of(key).map(str::to_string),
    );
    // A listed title DMM cannot fetch says so in its status line, so the page neither checks what
    // can be fetched for it nor draws that box, which would only say it again (finding 34 of the
    // follow-up). The card says so when a run marked the title, or when no run has tried it and
    // the record the page just read says TMDB gives it no IMDB id (finding 49).
    let marked = card
        .as_ref()
        .is_some_and(|c| c.status == CardStatus::CannotBeFetched);
    let answer = match (&holds, check) {
        (None, true) if !marked => {
            check_unheld(
                &ctx.app,
                &ctx.config,
                &ctx.checks,
                title.clone(),
                ctx.tmdb_wait,
            )
            .await
        }
        // An answer kept from an earlier check that found no IMDB id draws the page as that
        // check drew it (below).
        (None, false) if !marked => ctx
            .checks
            .kept(&title)
            .filter(|answer| *answer == Availability::NoImdbId),
        _ => None,
    };
    // A listed title with no copy whose check answers that it has no IMDB id is drawn as one a
    // run marked: the status line and the ribbon of "Cannot be fetched", and no box (fix round 1,
    // P-M3). Its status and the line the page says it in.
    let shown: Option<(CardStatus, String)> = card.as_ref().map(|c| {
        let checked_without_id = holds.is_none()
            && answer == Some(Availability::NoImdbId)
            && matches!(
                c.status,
                CardStatus::Waiting | CardStatus::NotFoundYet { .. }
            );
        if checked_without_id {
            let status = CardStatus::CannotBeFetched;
            let line = reason_text(&status, &c.lister_names, c.on_my_list);
            (status, line)
        } else {
            (c.status.clone(), c.reason.clone())
        }
    });
    let cannot_fetch = shown
        .as_ref()
        .is_some_and(|(status, _)| *status == CardStatus::CannotBeFetched);
    let users: HashMap<String, UserRecord> = store
        .all_users()
        .await
        .into_iter()
        .map(|u| (u.id.clone(), u))
        .collect();
    let (listers, left) = why_lines(ctx, library.lists(), &title, record.as_ref(), &users).await;
    let fate = listers.is_empty().then(|| match (&card, left.is_empty()) {
        (None, true) => "It is on no list.".to_string(),
        (card, _) => fate_of(card.as_ref()).0,
    });
    // An admin reaches each copy's page from its line (rule 34 of the re-match design).
    // Anyone else who lists the title and has started it may say it is something else (rule 36),
    // as `correcting::may_correct` answers; an admin has the copies' pages for that.
    let correctable = if admin || holds.is_none() {
        false
    } else {
        let asked = TitleRef {
            kind: MediaKind::from(&title.0),
            tmdb_id: title.1,
        };
        match correcting::may_correct(store, &ctx.user, asked).await {
            Ok(items) => !items.is_empty(),
            Err(e) => {
                warn!("A title's page could not read what its viewer may change: {e}");
                false
            }
        }
    };
    // An admin can put the title on the list of any other user who does not list it.
    let mut add_for: Vec<&UserRecord> = Vec::new();
    if admin {
        add_for =
            users
                .values()
                .filter(|u| u.id != ctx.user.id)
                .filter(|u| {
                    !library.lists().entries.iter().any(|e| {
                        e.user_id == u.id && e.media_type == title.0 && e.tmdb_id == title.1
                    })
                })
                .collect();
        add_for.sort_by_cached_key(|u| u.name.to_lowercase());
    }

    let name = record
        .as_ref()
        .map(|r| r.title.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| card.as_ref().map(|c| c.title.clone()))
        .unwrap_or_else(|| UNKNOWN_TITLE.to_string());
    let year = record
        .as_ref()
        .and_then(|r| r.year.clone())
        .or_else(|| card.as_ref().and_then(|c| c.year.clone()));
    let poster = record
        .as_ref()
        .and_then(|r| r.poster_path.as_deref())
        .map(|p| p.trim_start_matches('/').to_string())
        .or_else(|| card.as_ref().and_then(|c| c.poster.clone()))
        .filter(|p| is_poster_file(p));
    let status = shown.as_ref().map_or_else(
        || reason_text(&CardStatus::NotInLibrary, &[], false),
        |(_, line)| line.clone(),
    );
    // The poster carries the ribbon the title's card carries, so a state has one mark everywhere.
    let ribbon = ribbon_mark(
        shown
            .as_ref()
            .map_or(&CardStatus::NotInLibrary, |(status, _)| status),
        true,
    );
    let on_my_list = card.as_ref().is_some_and(|c: &Card| c.on_my_list);
    // The viewer's own line: how far they have got, as a card says it, when they list the title or
    // have watched any of it, and none when their watch state could not be read.
    let yours = library
        .viewer_progress(&title, record.as_ref())
        .filter(|p| on_my_list || p.stage != Stage::NotStarted)
        .map(|p| p.text);
    // A title on a list that the library holds no copy of, and that no search has missed, waits
    // for the next run, which looks for it, unless it has no IMDB id, which every search needs:
    // the id a fetch takes, a copy's before the record's (`stored_imdb_id`), read from this
    // title's copies and the record the page holds.
    let a_copy_gives_one = records
        .iter()
        .filter_map(|(_, rec)| rec.copy_of(MediaKind::from(&title.0), title.1))
        .any(|copy| !copy.request.imdb_id.trim().is_empty());
    let the_record_gives_one = record
        .as_ref()
        .and_then(|r| r.imdb_id.as_deref())
        .is_some_and(|id| !id.trim().is_empty());
    let has_imdb_id = (a_copy_gives_one || the_record_gives_one)
        && !matches!(answer, Some(Availability::NoImdbId));
    let looked_for_next_run = has_imdb_id
        && shown
            .as_ref()
            .is_some_and(|(status, _)| *status == CardStatus::Waiting);
    let on_a_list =
        |e: &crate::watchlist::ListEntry| (&e.media_type, e.tmdb_id) == (&title.0, title.1);
    // A title an earlier run marked as one it cannot fetch says so above, so its copy promises none.
    let searched_for =
        has_imdb_id && !cannot_fetch && library.lists().entries.iter().any(on_a_list);
    let lines = holds.as_deref().unwrap_or_default();
    let files_lost = lost_words(ctx, library.lists(), &records, &title, lines, searched_for).await;
    let overview = record.as_ref().map_or("", |r| r.overview.trim());
    let (kind, next_episode) = kind_lines(&title.0, record.as_ref(), ctx.now);
    // A key that is no YouTube id is never put in a link, whoever wrote the record.
    let trailer = record
        .as_ref()
        .and_then(|r| r.trailer_key.as_deref())
        .filter(|key| is_youtube_key(key));
    let back = safe_back(Some(path.as_str()), "/ui/library");
    // Each copy's line, as the viewer's page says it, and on an admin's page the lines of the
    // title's picks that no copy carries.
    let copy_lines: Vec<(String, String)> = holds
        .iter()
        .flatten()
        .filter(|line| !line.lost)
        .map(|line| (line.hash.clone(), line.text(picks.as_ref(), &turned_rows)))
        .collect();
    // A copy that lost its episodes is shown to an admin alone, who can correct it from the copy's
    // page: its line, with how far a pick of it has got and its marks as any copy's, and once, in a
    // sentence of its own under the last of these lines, that they lost them; a member's page says
    // nothing of them (rule 13 of the episode numbering design).
    let lost_copies: Vec<(String, String)> = holds
        .iter()
        .flatten()
        .filter(|line| admin && line.lost)
        .map(|line| (line.hash.clone(), line.text(picks.as_ref(), &turned_rows)))
        .collect();
    let pick_lines = picks.as_ref().map_or_else(Vec::new, |picks| {
        let copies: HashSet<String> = holds
            .iter()
            .flatten()
            .map(|line| line.hash.clone())
            .collect();
        picks.own_lines(&copies, holds.is_some(), ctx.now)
    });
    // A member's page of a show whose every copy lost its episodes has no line under "What the
    // library holds", so it draws that box only for the links that correct the title.
    let any_held_line = !copy_lines.is_empty() || !lost_copies.is_empty() || !pick_lines.is_empty();
    // An admin's page lists the title's releases on asking (rules 1 to 9 of the releases design),
    // and the releases DMM never fetches for it (rule 31).
    let releases_box = match &picks {
        Some(picks) => {
            let coverage: Vec<(String, Vec<(u32, u32)>)> = holds
                .iter()
                .flatten()
                .map(|line| (line.hash.clone(), line.episodes.clone()))
                .collect();
            let held = releases::Held {
                title: &title,
                coverage: &coverage,
                records: &records,
                lists: library.lists(),
                turned: turned.as_ref(),
                picks,
            };
            Some(releases::releases_box(ctx, &held, query).await)
        }
        None => None,
    };
    let turned_away_box = releases::turned_away_box(&title, &turned_rows);

    page(
        StatusCode::OK,
        layout(
            &name,
            Some(&ctx.user),
            Nav::None,
            html! {
                // The name first, then the poster, the lines about the title with the add button,
                // and the overview: the order a narrow screen shows them in, the name across the
                // width above a small poster, and the order the keyboard meets them in.
                article.title-page {
                    h1 {
                        (name)
                        @if let Some(year) = &year {
                            " " span.year { "(" (year) ")" }
                        }
                    }
                    @if let Some(notice) = &notice {
                        (notice)
                    }
                    @if let Some(file) = &poster {
                        div.poster {
                            img src=(format!("/ui/posters/w342/{file}")) alt=(name)
                                width="342" height="513";
                            span.fallback { (name) }
                            (ribbon)
                        }
                    } @else {
                        div.poster.noposter { span.fallback { (name) } (ribbon) }
                    }
                    div.about {
                        p.kind { (kind) }
                        @if let Some(collection) = record.as_ref().and_then(|r| r.collection.as_ref()) {
                            p.part-of {
                                "Part of "
                                a href=(super::collection::collection_path(collection.id)) { (collection.name) }
                            }
                        }
                        @if let Some(text) = &yours {
                            p.progress { (text) }
                        }
                        @if let Some(text) = &next_episode {
                            p.next-episode { (text) }
                        }
                        p.status { (status) }
                        @if !on_my_list {
                            div.buttons {
                                (list_form("/ui/list/add", &title, &[], back, "Add to my list", true, Some(ADDING)))
                            }
                        }
                    }
                    @if !overview.is_empty() || trailer.is_some() {
                        div.more {
                            @if !overview.is_empty() {
                                p.overview { (overview) }
                            }
                            @if let Some(key) = trailer {
                                p.trailer {
                                    a href=(format!("https://www.youtube.com/watch?v={key}"))
                                        target="_blank" rel="noopener noreferrer" {
                                        "Trailer on YouTube"
                                    }
                                }
                            }
                        }
                    }
                }
                section.box.why {
                    h2 { "Who lists it" }
                    ul {
                        @for line in &listers {
                            li {
                                span.line { (line.text) }
                                @if let Some((user_id, kept)) = &line.controls {
                                    " "
                                    @if *kept {
                                        (list_form("/ui/list/keep", &title, &[("keep", "0"), ("user_id", user_id)], back, "Stop keeping", false, None))
                                    } @else {
                                        (list_form("/ui/list/keep", &title, &[("keep", "1"), ("user_id", user_id)], back, "Keep forever", false, None))
                                    }
                                    " "
                                    (list_form("/ui/list/remove", &title, &[("user_id", user_id)], back, "Remove", false, None))
                                }
                            }
                        }
                        @for line in &left {
                            li { span.line { (line) } }
                        }
                        @if let Some(fate) = &fate {
                            li { span.line { (fate) } }
                        }
                    }
                    @if !add_for.is_empty() {
                        form.inline.add-for method="post" action="/ui/list/add" data-busy=(ADDING) {
                            input type="hidden" name="media_type" value=(media_code(&title.0));
                            input type="hidden" name="tmdb_id" value=(title.1);
                            input type="hidden" name="back" value=(back);
                            label for="add-for" { "Add to the list of" }
                            " "
                            select #add-for name="user_id" {
                                @for user in &add_for {
                                    option value=(user.id) { (user.name) }
                                }
                            }
                            " "
                            button type="submit" { "Add" }
                        }
                    }
                }
                @if any_held_line || correctable {
                    section.box.holds {
                        h2 { "What the library holds" }
                        @if any_held_line {
                            ul {
                                @for (hash, line) in &copy_lines {
                                    li {
                                        @if admin {
                                            a href=(super::copy::copy_path(hash)) { (line) }
                                        } @else {
                                            (line)
                                        }
                                        @if let Some(words) = files_lost.get(hash) {
                                            p.lost { (words) }
                                        }
                                    }
                                }
                                @for (i, (hash, line)) in lost_copies.iter().enumerate() {
                                    li {
                                        a href=(super::copy::copy_path(hash)) { (line) }
                                        @if let Some(words) = files_lost.get(hash) {
                                            p.lost { (words) }
                                        }
                                        @if i + 1 == lost_copies.len() {
                                            p.lost {
                                                @if lost_copies.len() == 1 {
                                                    (copy::LOST_ITS_EPISODES)
                                                } @else {
                                                    (copy::LOST_THEIR_EPISODES)
                                                }
                                            }
                                        }
                                    }
                                }
                                @for line in &pick_lines {
                                    li { (line) }
                                }
                            }
                        }
                        @if correctable {
                            div.actions {
                                a href=(format!("{path}/change")) { "This is not " (name) "?" }
                                @if title.0 == MediaType::Show {
                                    a href=(format!("{path}/started")) { "One episode is something else?" }
                                }
                            }
                        }
                    }
                }
                @if holds.is_none() && !cannot_fetch {
                    section.box.available
                        data-availability=[answer.is_none().then(|| format!("{path}/availability"))] {
                        h2 { "What can be fetched" }
                        @if let Some(answer) = &answer {
                            (answer_markup(answer))
                        } @else {
                            // `app.js` shows the words of `data-checking` while it asks, then the
                            // answer, which a screen reader hears once it is in; when the check
                            // fails, the words of `data-failed` beside the link.
                            p.availability aria-live="polite" data-checking=(CHECKING)
                                data-failed=(CHECK_FAILED) {
                                a href=(format!("{path}?check=1")) { "Check what can be fetched" }
                            }
                        }
                        @if looked_for_next_run {
                            p.next-run { "It is on a list, so DMM looks for it at its next run." }
                        }
                    }
                }
                @if let Some(releases_box) = &releases_box {
                    (releases_box)
                }
                (turned_away_box)
            },
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acquire::{AcquisitionEngine, HttpProber, TmdbTitleValidator};
    use crate::config::{AcquisitionConfig, MaxResolution, QualityPrefs};
    use crate::error::AppError;
    use crate::release::RawCandidate;
    use crate::scraper::{MediaKind, MockScraper, Scraper};
    use crate::store::Store;
    use crate::test_loopback::routes::{spawn, Reply, Server};
    use crate::titles::TitleRecord;
    use crate::tmdb_client::TmdbClient;
    use crate::ui::test_support::*;
    use crate::ui::UiService;
    use crate::users::{Role, UserRecord};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// How long the tests' checks wait for TMDB: as long as a page's do.
    const WAIT: Duration = crate::ui::pages::TMDB_WAIT;

    /// TMDB on loopback. It knows the details of movies 1 and 12 and show 2, the ten episodes of
    /// show 2's season 2, the title card of show 108545 (season 1 of 8 aired, season 2 of 6 still
    /// to come), and has no IMDB id for movies 3 and 7; anything else answers 404.
    async fn fake_tmdb() -> Server {
        spawn(vec![
            (
                "/tv/2/season/2?api_key=k",
                Reply::json(
                    r#"{"episodes":[{"episode_number":1},{"episode_number":2},{"episode_number":3},
                        {"episode_number":4},{"episode_number":5},{"episode_number":6},
                        {"episode_number":7},{"episode_number":8},{"episode_number":9},
                        {"episode_number":10}]}"#,
                ),
            ),
            (
                "/tv/108545?api_key=k&append_to_response=external_ids%2Cvideos",
                Reply::json(
                    r#"{"name":"Charlie","first_air_date":"2024-03-07","status":"Returning Series",
                        "seasons":[{"season_number":1,"episode_count":8},{"season_number":2,"episode_count":6}],
                        "last_episode_to_air":{"season_number":1,"episode_number":8,"air_date":"2024-03-28"},
                        "next_episode_to_air":{"season_number":2,"episode_number":1,"air_date":"2027-01-13"}}"#,
                ),
            ),
            (
                "/movie/1?api_key=k",
                Reply::json(
                    r#"{"title":"Alpha","release_date":"2010-01-01","original_language":"en",
                        "spoken_languages":[{"iso_639_1":"en"}]}"#,
                ),
            ),
            (
                "/tv/2?api_key=k",
                Reply::json(
                    r#"{"name":"Bravo","first_air_date":"2011-01-01","original_language":"en",
                        "spoken_languages":[{"iso_639_1":"en"}]}"#,
                ),
            ),
            (
                "/movie/12?api_key=k",
                Reply::json(
                    r#"{"title":"Lima","release_date":"2010-01-01","original_language":"en",
                        "spoken_languages":[{"iso_639_1":"en"}]}"#,
                ),
            ),
            (
                "/movie/13?api_key=k",
                Reply::json(
                    r#"{"title":"Mike","release_date":"2010-01-01","original_language":"en",
                        "spoken_languages":[{"iso_639_1":"en"}]}"#,
                ),
            ),
            (
                "/movie/3/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":null}"#),
            ),
            (
                "/movie/7/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":null}"#),
            ),
        ])
        .await
    }

    /// A UI after setup whose engine scrapes with `scraper`, with no resolution on "Never", and whose
    /// TMDB is [`fake_tmdb`], with one signed-in user, Sam, who is not an admin.
    struct Rig {
        ui: UiService,
        app: AppState,
        store: Store,
        sam: UserRecord,
        token: String,
        _tmdb: Server,
    }

    async fn rig(scraper: Arc<dyn Scraper>) -> Rig {
        let f = before_setup(None).await;
        crate::tasks::test_support::finish_setup(&f.store).await;
        let tmdb = fake_tmdb().await;
        let mut app = f.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base_url.clone()).unwrap());
        let prefs = QualityPrefs {
            points: crate::points::Points::seeded(true, false, MaxResolution::P2160),
            ..AcquisitionConfig::default().prefs
        };
        let mut config = (*app.config.get()).clone();
        config.acquisition.prefs = prefs;
        app.config.set(config);
        app.engine = Arc::new(AcquisitionEngine::new(
            app.provider.clone(),
            scraper.clone(),
            Arc::new(TmdbTitleValidator {
                tmdb: app.tmdb_client.clone(),
            }),
            Arc::new(HttpProber {
                http: reqwest::Client::new(),
            }),
            app.store.clone(),
            app.config.clone(),
        ));
        app.scraper = scraper;
        let sam = person(&f.store, "Sam", Role::User).await;
        let token = session(&f.store, &sam).await;
        Rig {
            ui: UiService::new(app.clone()),
            app,
            store: f.store,
            sam,
            token,
            _tmdb: tmdb,
        }
    }

    /// A title record fetched just now, so nothing asks TMDB for it, with `imdb` as its IMDB id.
    async fn known(store: &Store, media_type: MediaType, id: u64, name: &str, imdb: Option<&str>) {
        let rec = TitleRecord {
            title: name.into(),
            year: Some("2010".into()),
            status: None,
            overview: format!("What happens in {name}."),
            poster_path: None,
            imdb_id: imdb.map(str::to_string),
            episode_count: None,
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        };
        store.put_title(media_type, id, rec).await.unwrap();
    }

    /// A cached candidate of `release`, such as `Alpha.2010.2160p.REMUX.x265`, at `resolution`.
    fn candidate(hash: &str, release: &str, resolution: &str) -> RawCandidate {
        RawCandidate {
            name: format!("Torrentio\n{resolution}"),
            description: format!("{release}\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("{release}.mkv")),
        }
    }

    fn remux_2160() -> RawCandidate {
        candidate("a2160", "Alpha.2010.2160p.REMUX.x265", "2160p")
    }

    /// A scraper whose every scrape waits until the test lets one through. It counts the scrapes
    /// and says when one starts.
    struct HeldScraper {
        through: tokio::sync::Semaphore,
        started: tokio::sync::Notify,
        calls: AtomicUsize,
    }

    impl HeldScraper {
        fn new() -> Self {
            Self {
                through: tokio::sync::Semaphore::new(0),
                started: tokio::sync::Notify::new(),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Scraper for HeldScraper {
        async fn find(
            &self,
            _imdb_id: &str,
            _kind: MediaKind,
            _season: Option<u32>,
            _episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, AppError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            let _let_through = self.through.acquire().await;
            Ok(vec![remux_2160()])
        }
    }

    // ── what is available ────────────────────────────────────────────────────

    /// A check of what could be fetched ranks and labels under the request's one reading of the
    /// configuration, taken when the request came in. No resolution is on "Never"; a save that puts
    /// 2160p on it lands while the check asks TMDB for the title, and the answer still names the 4K
    /// release.
    #[tokio::test]
    async fn a_check_ranks_and_labels_under_the_configuration_the_request_came_in_with() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![
                remux_2160(),
                candidate("a1080", "Alpha.2010.1080p.REMUX.x265", "1080p"),
            ],
            ..Default::default()
        });
        let r = rig(scraper).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        assert_eq!(
            r.app.config.get().acquisition.prefs.points.limit(),
            MaxResolution::P2160
        );
        let mut lowered = (*r.app.config.get()).clone();
        (lowered.acquisition.prefs.points).turn_limit(MaxResolution::P1080);
        let save = std::sync::Mutex::new(Some((r.app.config.clone(), lowered)));
        let tmdb = crate::test_loopback::serve_fn(move |_request| {
            if let Some((handle, config)) = save.lock().unwrap().take() {
                handle.set(config);
            }
            crate::test_loopback::Reply::json(
                200,
                r#"{"title":"Alpha","release_date":"2010-01-01","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#,
            )
        })
        .await;
        let mut app = r.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        let ui = UiService::new(app);

        let resp = ui
            .handle(signed(get("/ui/title/m/1/availability"), &r.token))
            .await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            r.app.config.get().acquisition.prefs.points.limit(),
            MaxResolution::P1080,
            "the save landed during the check"
        );
        assert_eq!(
            body_text(resp).await,
            answer_markup(&Availability::Available {
                best: "4K Remux".into()
            })
            .into_string()
        );
    }

    // Notes ruling 4
    #[tokio::test]
    async fn a_second_check_of_a_title_within_ten_minutes_makes_no_second_scrape() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        let checks = AvailabilityChecks::new(CHECK_WAIT);
        let first = availability(
            &r.app,
            &r.app.config.get(),
            &checks,
            MediaType::Movie,
            1,
            WAIT,
        )
        .await;
        assert_eq!(
            first,
            Some(Availability::Available {
                best: "4K Remux".into()
            })
        );
        assert_eq!(
            availability(
                &r.app,
                &r.app.config.get(),
                &checks,
                MediaType::Movie,
                1,
                WAIT
            )
            .await,
            first
        );
        assert_eq!(scraper.call_count(), 1);
        // Another title is a check of its own.
        known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
        availability(
            &r.app,
            &r.app.config.get(),
            &checks,
            MediaType::Show,
            2,
            WAIT,
        )
        .await;
        assert_eq!(scraper.asked(), vec!["tt0000001", "tt0000002"]);
    }

    // Notes ruling 4
    #[tokio::test]
    async fn while_one_check_runs_a_check_of_another_title_waits_then_could_not_check_without_scraping(
    ) {
        let scraper = Arc::new(HeldScraper::new());
        let r = rig(scraper.clone()).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        // Show 2 would reach the scraper: its record holds an IMDB id and TMDB knows its details.
        known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
        let wait = Duration::from_millis(200);
        let checks = Arc::new(AvailabilityChecks::new(wait));
        let first = tokio::spawn({
            let (app, checks) = (r.app.clone(), checks.clone());
            async move {
                availability(&app, &app.config.get(), &checks, MediaType::Movie, 1, WAIT).await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), scraper.started.notified())
            .await
            .expect("the first check scrapes");

        let asked_at = Instant::now();
        // A check that scraped after the wait would block on the held scraper.
        let second = tokio::time::timeout(
            Duration::from_secs(5),
            availability(
                &r.app,
                &r.app.config.get(),
                &checks,
                MediaType::Show,
                2,
                WAIT,
            ),
        )
        .await
        .expect("the check that waited answers without scraping");
        assert!(asked_at.elapsed() >= wait, "{:?}", asked_at.elapsed());
        assert_eq!(second, Some(Availability::Unknown));
        assert_eq!(sentence(&Availability::Unknown), "Could not check just now");
        assert_eq!(scraper.calls(), 1, "the check that waited scraped nothing");

        scraper.through.add_permits(1);
        let first = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the first check finishes once let through")
            .unwrap();
        assert_eq!(
            first,
            Some(Availability::Available {
                best: "4K Remux".into()
            })
        );
        assert_eq!(scraper.calls(), 1);
    }

    // Notes ruling 5
    #[tokio::test]
    async fn a_check_tmdb_cannot_answer_could_not_check_and_scrapes_nothing() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        // An IMDB id is stored, but TMDB has no details for movie 6.
        known(&r.store, MediaType::Movie, 6, "Foxtrot", Some("tt0000006")).await;
        let checks = AvailabilityChecks::new(CHECK_WAIT);
        assert_eq!(
            availability(
                &r.app,
                &r.app.config.get(),
                &checks,
                MediaType::Movie,
                6,
                WAIT
            )
            .await,
            Some(Availability::Unknown)
        );
        assert_eq!(scraper.call_count(), 0);
    }

    /// Fix round 1 of task 13, F-1: a check of what can be fetched waits for TMDB no longer than the
    /// page's bound, then answers as a check that could not read TMDB does: a title's page with
    /// `?check=1` draws the box of a check that failed, and the fragment route answers the same.
    /// The one check that may run is then free again, so a check of another title, which TMDB
    /// answers, is answered from the scrape, and not "could not check" once the wait for a
    /// running check runs out.
    #[tokio::test]
    async fn a_check_waits_for_tmdb_no_longer_than_the_bound_and_then_frees_the_next_check() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        for (id, name) in [(6, "Foxtrot"), (12, "Lima"), (14, "November")] {
            known(
                &r.store,
                MediaType::Movie,
                id,
                name,
                Some(format!("tt{id:07}").as_str()),
            )
            .await;
        }
        // TMDB answers the details of movie 1 and holds every other request.
        let tmdb = crate::test_loopback::serve_fn_or_hold(|req| {
            req.starts_with("GET /movie/1?").then(|| {
                crate::test_loopback::Reply::json(
                    200,
                    r#"{"title":"Alpha","release_date":"2010-01-01","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#,
                )
            })
        })
        .await;
        let mut app = r.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        let wait = Duration::from_millis(300);
        let ui = UiService::new(app).with_tmdb_wait(wait);
        let ask = |path: &'static str| {
            let ui = ui.clone();
            let token = r.token.clone();
            async move {
                let at = Instant::now();
                let resp = tokio::time::timeout(
                    Duration::from_secs(8),
                    ui.handle(signed(get(path), &token)),
                )
                .await
                .unwrap_or_else(|_| panic!("{path} did not answer within 8 s"));
                let status = resp.status();
                (status, body_text(resp).await, at.elapsed())
            }
        };
        let failed = r#"<p class="availability">Could not check just now</p>"#;

        let (status, body, took) = ask("/ui/title/m/6?check=1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(took >= wait, "{took:?}");
        assert!(body.contains(failed), "{body}");
        let (status, fragment, took) = ask("/ui/title/m/12/availability").await;
        assert_eq!(status, StatusCode::OK);
        assert!(took >= wait, "{took:?}");
        assert_eq!(fragment, failed);

        // A check of movie 14 holds the one check that may run while TMDB holds its read; the
        // check of movie 1 asked meanwhile is answered once the bound ends the first.
        let asked = tmdb.requests.lock().unwrap().len();
        let held = tokio::spawn(ask("/ui/title/m/14/availability"));
        tokio::time::timeout(Duration::from_secs(5), tmdb.requests_reach(asked + 1))
            .await
            .expect("the check of movie 14 asks TMDB");
        let (status, fragment, _) = ask("/ui/title/m/1/availability").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            fragment,
            r#"<p class="availability">Available now, up to 4K Remux</p>"#
        );
        let (_, fragment, _) = held.await.unwrap();
        assert_eq!(fragment, failed);
        assert_eq!(scraper.asked(), vec!["tt0000001"]);
    }

    // Notes ruling 4
    #[test]
    fn an_answer_is_kept_ten_minutes_an_unknown_one_a_minute_and_the_oldest_of_500_goes_first() {
        let movie = |id: u64| (MediaType::Movie, id);
        let at = Instant::now();
        let secs = |n: u64| at + Duration::from_secs(n);
        let mut cache = AnswerCache::default();
        cache.put(movie(1), Availability::Nothing, at);
        cache.put(movie(2), Availability::Unknown, at);
        cache.put(movie(3), Availability::NoImdbId, at);
        let found = Availability::Available {
            best: "1080p WEB".into(),
        };
        cache.put(movie(4), found.clone(), at);
        let kept = |cache: &AnswerCache, now| -> Vec<u64> {
            (1..=4)
                .filter(|id| cache.get(&movie(*id), now).is_some())
                .collect()
        };
        assert_eq!(kept(&cache, secs(59)), vec![1, 2, 3, 4]);
        assert_eq!(cache.get(&movie(4), secs(59)), Some(found));
        assert_eq!(kept(&cache, secs(60)), vec![1, 3, 4]);
        assert_eq!(kept(&cache, secs(599)), vec![1, 3, 4]);
        assert_eq!(kept(&cache, secs(600)), Vec::<u64>::new());
        // A show and a movie with the same id are two titles.
        assert!(cache.get(&(MediaType::Show, 1), at).is_none());

        let mut cache = AnswerCache::default();
        for id in 0..=500 {
            cache.put(
                movie(id),
                Availability::Nothing,
                at + Duration::from_millis(id),
            );
        }
        assert_eq!(cache.len(), 500);
        let now = secs(1);
        assert!(cache.get(&movie(0), now).is_none(), "the oldest went");
        assert!(cache.get(&movie(1), now).is_some());
        assert!(cache.get(&movie(500), now).is_some());
    }

    // ── the page ──────────────────────────────────────────────────────────────

    use crate::release::QualitySummary;
    use crate::store::OwnedStatus;
    use crate::torrents::{Origin, TitleCopy};
    use crate::ui::model::short_date;
    use crate::ui::model::test_support::{hash, hold, record};
    use crate::watch_state::{ItemWatch, WatchUpdate};
    use crate::watchlist::{new_entry, EntryOrigin, LeftReason, ListChange};
    use dav_server::body::Body;
    use hyper::{Response, StatusCode};

    const DAY: u64 = 86_400;

    impl Rig {
        async fn get_as(&self, token: &str, path: &str) -> Response<Body> {
            self.ui.handle(signed(get(path), token)).await
        }

        /// A page as Sam sees it.
        async fn page(&self, path: &str) -> (StatusCode, String) {
            let resp = self.get_as(&self.token, path).await;
            (resp.status(), body_text(resp).await)
        }
    }

    /// Put a title on `user`'s list as `origin`, added at `at`.
    async fn listed(
        store: &Store,
        user: &UserRecord,
        title: (MediaType, u64),
        origin: EntryOrigin,
        at: u64,
    ) {
        let entry = new_entry(&user.id, title.0, title.1, origin, at, false);
        store
            .apply_list_changes(vec![ListChange::Add(entry)], at)
            .await
            .unwrap();
    }

    /// `user` played the movie to the end.
    async fn watched_movie(store: &Store, user: &UserRecord, id: u64) {
        let update = WatchUpdate {
            media_type: MediaType::Movie,
            tmdb_id: id,
            item: ItemWatch {
                season: 0,
                episode: 0,
                played: true,
                position_secs: 0,
                last_played_at: Some(1_000),
            },
        };
        store
            .merge_watch(user.id.clone(), vec![update])
            .await
            .unwrap();
    }

    /// The text of each line of the "Who lists it" box, in order.
    fn why_lines(body: &str) -> Vec<String> {
        let section = body
            .split(r#"<section class="box why">"#)
            .nth(1)
            .unwrap_or_else(|| panic!("no why box in {body}"));
        let section = section.split("</section>").next().unwrap();
        section
            .split(r#"<span class="line">"#)
            .skip(1)
            .map(|s| s.split("</span>").next().unwrap().to_string())
            .collect()
    }

    /// Each `<li>` of the box whose class is `class`, from its opening tag to its closing one.
    fn items<'a>(body: &'a str, class: &str) -> Vec<&'a str> {
        let marker = format!(r#"<section class="box {class}">"#);
        let Some(section) = body.split(marker.as_str()).nth(1) else {
            return Vec::new();
        };
        let section = section.split("</section>").next().unwrap();
        section
            .split("<li>")
            .skip(1)
            .map(|li| li.split("</li>").next().unwrap())
            .collect()
    }

    /// The page under the content security policy, in the library's words.
    fn reads_as_a_page_should(body: &str) {
        for forbidden in [" style=", "onclick", "onerror", "onload", "<script>"] {
            assert!(!body.contains(forbidden), "{forbidden}");
        }
        // "Debrid" only in "the debrid service", where a copy was added.
        let lower = body.to_lowercase().replace("the debrid service", "");
        for word in ["torrent", "debrid", "cached", "account"] {
            assert!(!lower.contains(word), "{word} in {body}");
        }
        crate::ui::html::wording::assert_wording(body);
    }

    #[tokio::test]
    async fn the_page_names_each_lister_and_who_finished_recently() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let jo = person(store, "Jo", Role::User).await;
        let alex = person(store, "Alex", Role::User).await;
        let kim = person(store, "Kim", Role::User).await;
        let lee = person(store, "Lee", Role::User).await;
        let alpha = (MediaType::Movie, 1);
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        hold(store, MediaType::Movie, 1).await;
        listed(store, &jo, alpha.clone(), EntryOrigin::Setup, 10).await;
        listed(store, &r.sam, alpha.clone(), EntryOrigin::Ui, 10).await;
        watched_movie(store, &r.sam, 1).await;
        let now = crate::now_unix_secs();
        for user in [&alex, &kim, &lee] {
            listed(store, user, alpha.clone(), EntryOrigin::Ui, 10).await;
        }
        let finished = ListChange::RemoveFinished {
            user_id: alex.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: 1,
            added_at: 10,
            counts_from: None,
        };
        store
            .apply_list_changes(vec![finished], now - DAY)
            .await
            .unwrap();
        let removed = |user: &UserRecord| ListChange::Remove {
            user_id: user.id.clone(),
            media_type: MediaType::Movie,
            tmdb_id: 1,
            reason: LeftReason::Removed,
        };
        store
            .apply_list_changes(vec![removed(&kim)], now - 2 * DAY)
            .await
            .unwrap();
        // Too long ago to show.
        store
            .apply_list_changes(vec![removed(&lee)], now - 8 * DAY)
            .await
            .unwrap();

        let (status, body) = r.page("/ui/title/m/1").await;

        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h1>Alpha"), "{body}");
        assert!(body.contains("What happens in Alpha."), "{body}");
        assert!(body.contains("On your list and Jo's"), "{body}");
        let d10 = short_date(10);
        // The viewer's progress is on a line of its own under the kind line (finding 18), and
        // every other lister's stays in their line.
        assert!(
            body.contains(r#"<p class="kind">Film</p><p class="progress">Watched</p>"#),
            "{body}"
        );
        assert_eq!(
            why_lines(&body),
            vec![
                format!("On your list since {d10}, added here."),
                format!("On Jo's list since {d10}, added when DMM was set up. Not started."),
                format!(
                    "Alex finished it on {}, so it left their list.",
                    short_date(now - DAY)
                ),
                format!("Kim removed it on {}.", short_date(now - 2 * DAY)),
            ]
        );
        assert!(!body.contains("Lee"), "{body}");
        // Finding 37 of the follow-up: the box is headed for what it says on every title.
        assert!(
            body.contains(r#"<section class="box why"><h2>Who lists it</h2>"#),
            "{body}"
        );
        assert!(!body.contains("Why it is here"), "{body}");
        // Sam lists it, so the page offers no add, and its buttons are all plain (finding 13).
        assert!(!body.contains(">Add to my list</button>"), "{body}");
        assert_eq!(filled_buttons(&body), Vec::<String>::new(), "{body}");
        reads_as_a_page_should(&body);
    }

    /// An owned copy of `title` with `quality`, arrived with `origin` and settled or not.
    fn copy(
        title: (MediaType, u64),
        status: OwnedStatus,
        origin: Origin,
        quality: Option<(u16, i64)>,
        provides: Vec<(u32, u32)>,
    ) -> TitleCopy {
        let mut rec = record(title.0, title.1, status);
        rec.origin = origin;
        rec.quality = quality.map(|(resolution, source_tier)| QualitySummary {
            resolution,
            source_tier,
            ..QualitySummary::default()
        });
        rec.provides = provides;
        rec
    }

    #[tokio::test]
    async fn each_copy_says_what_it_holds_its_quality_and_how_it_arrived() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let (movie, show) = ((MediaType::Movie, 1), (MediaType::Show, 2));
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        known(store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
        let fetched = Origin::Fetched;
        let direct = Origin::AddedDirectly;
        let copies = [
            (
                hash(11),
                copy(
                    movie.clone(),
                    OwnedStatus::Pending,
                    direct,
                    Some((1080, 3_000)),
                    vec![],
                ),
            ),
            (
                hash(12),
                copy(
                    movie.clone(),
                    OwnedStatus::Verified,
                    fetched,
                    Some((2160, 8_000)),
                    vec![],
                ),
            ),
            (
                hash(21),
                copy(
                    show.clone(),
                    OwnedStatus::Verified,
                    fetched,
                    Some((1080, 6_000)),
                    (1..=10)
                        .map(|e| (1, e))
                        .chain((1..=3).map(|e| (2, e)))
                        .collect(),
                ),
            ),
            (
                hash(22),
                copy(
                    show.clone(),
                    OwnedStatus::Verified,
                    direct,
                    None,
                    vec![(3, 4)],
                ),
            ),
        ];
        for (h, rec) in copies {
            store.put_owned(h, rec).await.unwrap();
        }
        // The settled show copies are in the account, so they are held (rule 8).
        for h in [hash(21), hash(22)] {
            let listed = crate::ui::model::test_support::info(&h, "pack");
            store
                .put_infos(vec![(listed.id.clone(), listed)])
                .await
                .unwrap();
        }
        let named_file =
            crate::ui::model::test_support::info(&hash(12), "Alpha.2010.2160p.REMUX.mkv");
        let meta = crate::vfs::MediaMetadata {
            title: "Alpha".into(),
            year: None,
            media_type: MediaType::Movie,
            external_id: Some("tmdb:1".into()),
        };
        store
            .put_matches(vec![("id-a".into(), named_file, meta)])
            .await
            .unwrap();

        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>What the library holds</h2>"), "{body}");
        // A copy coming in says so in place of how it arrived (fix round 1, P-M7).
        assert_eq!(
            items(&body, "holds"),
            vec![
                "Film · 4K Remux · fetched for a list",
                "Film · 1080p WEB · being fetched",
            ]
        );
        // Neither a hash nor a file name, and no check of what is available.
        for h in [hash(11), hash(12)] {
            assert!(!body.contains(&h), "{body}");
        }
        assert!(!body.contains("Alpha.2010.2160p.REMUX"), "{body}");
        assert!(!body.contains("availability"), "{body}");
        reads_as_a_page_should(&body);

        let (_, body) = r.page("/ui/title/s/2").await;
        // Rule 58: a copy added at the debrid service says so.
        assert_eq!(
            items(&body, "holds"),
            vec![
                "13 episodes, seasons 1 to 2 · 1080p BluRay · fetched for a list",
                "1 episode, season 3 · Unknown quality · added directly",
            ]
        );
        reads_as_a_page_should(&body);
    }

    /// "What the library holds" lists the copy the library plays first, as the film's card names it,
    /// and a show's copies as the planners rank them: a season in Russian that is larger and has
    /// more points comes after one in English, and so does one DMM has not read for its languages, as
    /// `plan_missing_episode_slots` has it.
    #[tokio::test]
    async fn the_copies_stand_in_the_order_dmm_ranks_them() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        use crate::ui::model::test_support::{hold_torrent, two_copies_of_a_film, Case};
        let never = |r: &Rig| {
            let mut config = (*r.app.config.get()).clone();
            config.acquisition.prefs.points.dolby_vision_only.never = true;
            r.app.config.set(config);
        };
        let bluray = "Film · 1080p BluRay · added directly";
        let web = "Film · 1080p WEB · added directly";
        for case in Case::ALL {
            let r = rig(Arc::new(MockScraper::default())).await;
            never(&r);
            known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
            two_copies_of_a_film(&r.store, case).await;
            let (_, body) = r.page("/ui/title/m/1").await;
            let order = if case.plays_the_bluray() {
                [bluray, web]
            } else {
                [web, bluray]
            };
            assert_eq!(items(&body, "holds"), order, "{case:?}");
        }

        /// What DMM read of a copy's sound: `None` for a file it has not read, and no language for
        /// one whose tracks tell nothing, which is unchecked.
        type Sound = Option<&'static [&'static str]>;
        const ENGLISH: Sound = Some(&["eng"]);
        const RUSSIAN: Sound = Some(&["rus"]);
        const UNCHECKED: Sound = Some(&[]);
        const UNREAD: Sound = None;
        /// The copies, each its resolution and its sound, and their resolutions in the order listed.
        type Listed = (&'static [(u16, Sound)], &'static [u16]);
        let cases: [Listed; 4] = [
            (&[(1080, RUSSIAN), (720, ENGLISH)], &[720, 1080]),
            (&[(1080, UNREAD), (720, ENGLISH)], &[720, 1080]),
            // With none that passed, an unread copy goes by its points as any other does.
            (&[(1080, UNREAD), (720, UNCHECKED)], &[1080, 720]),
            (
                &[(1080, UNREAD), (720, UNCHECKED), (576, ENGLISH)],
                &[720, 576, 1080],
            ),
        ];
        for (copies, order) in cases {
            let r = rig(Arc::new(MockScraper::default())).await;
            known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
            for (n, &(resolution, sound)) in (41..).zip(copies) {
                let path = format!("Bravo.S01.{resolution}p/Bravo.S01E01.mkv");
                let file = crate::torrents::FileRecord {
                    quality: Some(QualitySummary {
                        cached: true,
                        resolution,
                        source_tier: 6_000,
                        ..Default::default()
                    }),
                    ..episode_file(&path, 1_000 * u64::from(resolution), 2, &[(1, 1)])
                };
                let bravo = crate::languages::fixtures::in_english(show(2, "Bravo", "2011"));
                hold_torrent(
                    &r.store,
                    &hash(n),
                    added_directly(vec![bravo], vec![file.clone()]),
                )
                .await;
                let listed = crate::rd_client::TorrentInfo {
                    bytes: file.bytes,
                    files: vec![crate::rd_client::TorrentFile {
                        id: 1,
                        path: path.clone(),
                        bytes: file.bytes,
                        selected: 1,
                    }],
                    ..crate::ui::model::test_support::info(&hash(n), "Bravo")
                };
                let row = vec![(listed.id.clone(), listed)];
                r.store.put_infos(row).await.unwrap();
                let Some(sound) = sound else { continue };
                let subtitles: &[&str] = if sound.is_empty() { &[] } else { &["eng"] };
                let read = crate::languages::fixtures::mkv(sound, subtitles).into();
                r.store
                    .put_reading(hash(n), path, file.bytes, read, 1)
                    .await
                    .unwrap();
            }
            let (_, body) = r.page("/ui/title/s/2").await;
            let lines: Vec<String> = order
                .iter()
                .map(|p| match p {
                    576 => "SD".to_string(),
                    p => format!("{p}p"),
                })
                .map(|p| format!("1 episode, season 1 · {p} BluRay · added directly"))
                .collect();
            assert_eq!(items(&body, "holds"), lines, "{copies:?}");

            // The copy the planner gives the episode's slot is the one listed first.
            let prefs = r.app.config.get().acquisition.prefs.clone();
            let records = r.store.try_all_torrents().await.unwrap();
            let infos = r.store.load_all_infos().await;
            let present: Vec<_> = infos.values().collect();
            let tables = crate::selection::DecidedTables::read(&r.store, &records, &prefs, 5)
                .await
                .unwrap();
            let made = crate::selection::plan_missing_episode_slots(
                &records,
                &[],
                &present,
                &prefs,
                tables.decided(),
            );
            let slots: Vec<&str> = made.iter().map(|m| m.to.file_path.as_str()).collect();
            let first = format!("Bravo.S01.{}p/Bravo.S01E01.mkv", order[0]);
            assert_eq!(slots, [first], "{copies:?}");
        }
    }

    /// The copies of a show are ordered by what each episode would be served from. A copy due to be
    /// read stands behind one that passed only when that one has most of its episodes. A dub by its
    /// name stands behind a copy that is none, one with the wrong sound included, and so does a copy
    /// that cannot play because the instant repair hides it, behind every copy that can.
    #[tokio::test]
    async fn a_shows_copies_stand_in_the_order_its_episodes_are_served() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        /// The languages of the sound DMM read, `None` for a copy it has not read.
        type Sound = Option<&'static str>;
        struct Copy {
            name: &'static str,
            resolution: u16,
            season: u32,
            episodes: std::ops::RangeInclusive<u32>,
            sound: Sound,
            hidden: bool,
        }
        let of = |resolution, season, episodes, sound| Copy {
            name: "Bravo",
            resolution,
            season,
            episodes,
            sound,
            hidden: false,
        };
        const ENGLISH: Sound = Some("eng");
        const RUSSIAN: Sound = Some("rus");
        const UNSTATED: Sound = Some("?");
        const UNREAD: Sound = None;
        let dub = |resolution| Copy {
            name: "Bravo.S01.RUS",
            ..of(resolution, 1, 1..=1, UNSTATED)
        };
        let hidden = |copy| Copy {
            hidden: true,
            ..copy
        };
        // The copies of each case in the order the page should list them.
        let cases: [(&str, Vec<Copy>); 9] = [
            (
                "another season passed",
                vec![of(1080, 2, 1..=1, UNREAD), of(720, 1, 1..=1, ENGLISH)],
            ),
            (
                "one of its three episodes passed",
                vec![of(1080, 1, 1..=3, UNREAD), of(720, 1, 1..=1, ENGLISH)],
            ),
            (
                "two of its three episodes passed",
                vec![of(720, 1, 1..=2, ENGLISH), of(1080, 1, 1..=3, UNREAD)],
            ),
            ("a dub", vec![of(720, 1, 1..=1, ENGLISH), dub(1080)]),
            (
                "a dub beside the wrong sound",
                vec![of(720, 1, 1..=1, RUSSIAN), dub(1080)],
            ),
            (
                "a dub that passed holds no unread copy back",
                vec![
                    of(1080, 1, 1..=1, UNREAD),
                    of(720, 1, 1..=1, Some("")),
                    dub(576),
                ],
            ),
            (
                "hidden",
                vec![
                    of(720, 1, 1..=1, ENGLISH),
                    hidden(of(1080, 1, 1..=1, ENGLISH)),
                ],
            ),
            (
                "hidden beside a dub",
                vec![dub(720), hidden(of(1080, 1, 1..=1, ENGLISH))],
            ),
            (
                "a hidden copy that passed holds no unread copy back",
                vec![
                    of(1080, 1, 1..=1, UNREAD),
                    of(720, 1, 1..=1, Some("")),
                    hidden(of(576, 1, 1..=1, ENGLISH)),
                ],
            ),
        ];
        let mut wrong = Vec::new();
        for (case, copies) in cases {
            let r = rig(Arc::new(MockScraper::default())).await;
            known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
            let mut lines = Vec::new();
            // The hashes run against the order, so that no tie is broken by them for the test.
            for (n, copy) in (41..=49).rev().zip(&copies) {
                let files: Vec<_> = (copy.episodes.clone())
                    .map(|e| crate::torrents::FileRecord {
                        quality: Some(QualitySummary {
                            cached: true,
                            resolution: copy.resolution,
                            source_tier: 6_000,
                            ..Default::default()
                        }),
                        ..episode_file(
                            &format!("Bravo/Bravo.S{:02}E{e:02}.mkv", copy.season),
                            1_000,
                            2,
                            &[(copy.season, e)],
                        )
                    })
                    .collect();
                let bravo = crate::languages::fixtures::in_english(show(2, "Bravo", "2011"));
                r.store
                    .put_torrent(hash(n), added_directly(vec![bravo], files.clone()))
                    .await
                    .unwrap();
                let listed: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
                let id = format!("id-{n}");
                let info = crate::rd_client::TorrentInfo {
                    filename: copy.name.into(),
                    ..crate::vfs::test_support::torrent_of(&id, &hash(n), &listed)
                };
                r.store.put_infos(vec![(id.clone(), info)]).await.unwrap();
                if copy.hidden {
                    r.app.repair_manager.mark_broken(&id).await;
                }
                if let Some(sound) = copy.sound {
                    let sound: Vec<&str> = [sound].into_iter().filter(|s| !s.is_empty()).collect();
                    let subtitles: &[&str] = if sound.is_empty() { &[] } else { &["eng"] };
                    for file in &files {
                        let read = crate::languages::fixtures::mkv(&sound, subtitles).into();
                        r.store
                            .put_reading(hash(n), file.path.clone(), file.bytes, read, 1)
                            .await
                            .unwrap();
                    }
                }
                let held = match files.len() {
                    1 => "1 episode".to_string(),
                    n => format!("{n} episodes"),
                };
                let quality = match copy.resolution {
                    576 => "SD".to_string(),
                    p => format!("{p}p"),
                };
                lines.push(format!(
                    "{held}, season {} · {quality} BluRay · added directly",
                    copy.season
                ));
            }
            let (_, body) = r.page("/ui/title/s/2").await;
            let listed = items(&body, "holds");
            if listed != lines {
                wrong.push(format!("{case}: {listed:#?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Rule 32 of the re-match design: an admin reaches each copy's page from its line of "What the
    /// library holds", by an address that names no title; a member's lines link nowhere.
    #[tokio::test]
    async fn an_admins_lines_lead_to_each_copys_page_and_a_members_do_not() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        let movie = (MediaType::Movie, 1);
        for (n, quality) in [(31, (2160, 8_000)), (32, (1080, 3_000))] {
            let rec = copy(
                movie.clone(),
                OwnedStatus::Verified,
                Origin::Fetched,
                Some(quality),
                vec![],
            );
            store.put_owned(hash(n), rec).await.unwrap();
            let listed = crate::ui::model::test_support::info(&hash(n), "film");
            store
                .put_infos(vec![(listed.id.clone(), listed)])
                .await
                .unwrap();
        }
        let ada = person(store, "Ada", Role::Admin).await;
        let ada_token = session(store, &ada).await;

        let body = body_text(r.get_as(&ada_token, "/ui/title/m/1").await).await;
        assert_eq!(
            items(&body, "holds"),
            vec![
                format!(
                    r#"<a href="/ui/copy/{}">Film · 4K Remux · fetched for a list</a>"#,
                    &hash(31)[..16]
                ),
                format!(
                    r#"<a href="/ui/copy/{}">Film · 1080p WEB · fetched for a list</a>"#,
                    &hash(32)[..16]
                ),
            ]
        );
        assert!(!body.contains(&hash(31)), "{body}");
        reads_as_a_page_should(&body);

        let (_, body) = r.page("/ui/title/m/1").await;
        assert_eq!(
            items(&body, "holds"),
            vec![
                "Film · 4K Remux · fetched for a list",
                "Film · 1080p WEB · fetched for a list",
            ]
        );
        assert!(!body.contains("/ui/copy/"), "{body}");
    }

    /// A member's correction of a title on their own list that they have started (rules 29, 30
    /// and 36 of the re-match design): the links under "What the library holds", the screen of the
    /// episodes they started, and the steps of the change, which name no file, no release, no hash
    /// and no copy's address.
    mod members_change {
        use super::*;
        use crate::test_loopback::{serve_fn_or_hold, Loopback, Reply};
        use crate::torrents::fixtures::{
            added_directly, beside, episode_file, film, film_file, show,
        };
        use crate::torrents::{Files, Placement, TorrentRecord};
        use crate::ui::html::wording::readable;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        const SKYFALL: &str = "abcdef0123456789abcdef0123456789abcdef01";
        const BREAKING_BAD: &str = "0123456789abcdef0123456789abcdef01234567";
        const GB: u64 = 1_000_000_000;
        const FILM_FILE: &str = "Skyfall.2012.1080p.BluRay/Skyfall.2012.1080p.BluRay.mkv";
        const SMALL_FILE: &str = "Skyfall.2012.1080p.BluRay/Skyfall.2012.720p.mkv";
        /// When the plays were made: after the copies came to the library.
        const PLAYED_AT: u64 = 1_700_000_100;

        const NOT_YOURS: &str =
            "This is not on your list, or you have not started it, so nothing was changed.";
        const NO_SUCH_COPY: &str = "DMM cannot tell which file in the library you watched, so nothing was changed. An admin can correct it.";
        const CHANGED: &str =
            "The library changed while this page was open, so nothing was changed. Look at it again.";
        /// The sentences of a screen loaded, which changed nothing and so does not say it.
        const NOT_YOURS_LOADED: &str = "This is not on your list, or you have not started it.";
        const NO_SUCH_COPY_LOADED: &str =
            "DMM cannot tell which file in the library you watched. An admin can correct it.";

        /// TMDB's answer to a request for `path`: Skyfall and Spectre, Breaking Bad with the seven
        /// episodes of its first season, a search that finds Spectre and Breaking Bad whatever was
        /// typed, and a 404 for anything else.
        fn tmdb_answer(path: &str) -> Reply {
            let film = |title: &str, date: &str| {
                format!(
                    r#"{{"title":"{title}","release_date":"{date}","original_language":"en","spoken_languages":[{{"iso_639_1":"en"}}]}}"#
                )
            };
            let body = match path {
                "/movie/37724" => Some(film("Skyfall", "2012-10-25")),
                "/movie/37724/external_ids" => Some(r#"{"imdb_id":"tt1074638"}"#.to_string()),
                "/movie/206647" => Some(film("Spectre", "2015-10-26")),
                "/movie/206647/external_ids" => Some(r#"{"imdb_id":"tt2379713"}"#.to_string()),
                "/tv/1396" => Some(
                    r#"{"name":"Breaking Bad","first_air_date":"2008-01-20","original_language":"en","spoken_languages":[{"iso_639_1":"en"}]}"#.to_string(),
                ),
                "/tv/1396/external_ids" => Some(r#"{"imdb_id":"tt0903747"}"#.to_string()),
                "/tv/1396/season/1" => {
                    let episodes: Vec<String> = (1..=7)
                        .map(|e| format!(r#"{{"episode_number":{e},"air_date":"2008-01-20"}}"#))
                        .collect();
                    Some(format!(r#"{{"episodes":[{}]}}"#, episodes.join(",")))
                }
                "/search/movie" => Some(
                    r#"{"results":[{"id":206647,"title":"Spectre","release_date":"2015-10-26"}],"total_pages":1,"total_results":1}"#.to_string(),
                ),
                "/search/tv" => Some(
                    r#"{"results":[{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20"}],"total_pages":1,"total_results":1}"#.to_string(),
                ),
                _ => None,
            };
            match body {
                Some(body) => Reply::json(200, body),
                None => Reply::json(404, r#"{"status_code":34}"#),
            }
        }

        /// The path of a request, without its query.
        fn path_of(request: &str) -> String {
            let target = request
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or_default();
            target.split('?').next().unwrap_or_default().to_string()
        }

        /// Skyfall's copy, added at the debrid service: the film, and a smaller stream beside it.
        fn skyfall_copy() -> TorrentRecord {
            added_directly(
                vec![film(37724, "Skyfall", "2012")],
                vec![
                    film_file(FILM_FILE, 8 * GB, 37724),
                    beside(SMALL_FILE, 2 * GB, MediaKind::Movie, 37724),
                ],
            )
        }

        /// Breaking Bad's copy, added at the debrid service: the first three episodes of season 1.
        fn breaking_bad_copy() -> TorrentRecord {
            added_directly(
                vec![show(1396, "Breaking Bad", "2008")],
                (1..=3)
                    .map(|e| {
                        episode_file(
                            &format!("Breaking.Bad.S01.1080p/Breaking.Bad.S01E0{e}.1080p.mkv"),
                            GB,
                            1396,
                            &[(1, e)],
                        )
                    })
                    .collect(),
            )
        }

        /// The copies as the debrid service lists them.
        fn listing(hash: &str, record: &TorrentRecord) -> crate::rd_client::TorrentInfo {
            let Files::Read(files) = &record.files else {
                panic!("{hash}'s files are unread");
            };
            let listed: Vec<(&str, u64)> =
                files.iter().map(|f| (f.path.as_str(), f.bytes)).collect();
            crate::vfs::test_support::torrent_of(&format!("id-{hash}"), hash, &listed)
        }

        /// Build the served tree as a scan does, from the records of `hashes` and their listings.
        async fn serve(app: &AppState, hashes: &[&str]) {
            let mut shown = Vec::new();
            for hash in hashes {
                let record = app.store.get_torrent((*hash).into()).await.unwrap();
                let Files::Read(files) = &record.files else {
                    panic!("{hash}'s files are unread");
                };
                shown.push(crate::vfs::ShownTorrent {
                    info: listing(hash, &record),
                    placed: crate::torrents::Placed {
                        titles: record.titles.clone(),
                        files: files.clone(),
                    },
                    fallback: crate::vfs::MediaMetadata {
                        title: hash.to_string(),
                        year: None,
                        media_type: MediaType::Movie,
                        external_id: None,
                    },
                });
            }
            let selection = app.store.all_selection().await.into_iter().collect();
            *app.vfs.write().await = crate::vfs::DebridVfs::build_placed(
                shown,
                &selection,
                crate::vfs::EpisodeNames::Original,
            );
        }

        struct Rig {
            ui: UiService,
            app: AppState,
            store: Store,
            users: HashMap<&'static str, (UserRecord, String)>,
            /// While set, TMDB answers nothing.
            tmdb_down: Arc<AtomicBool>,
            /// How many requests TMDB was sent.
            tmdb_asked: Arc<AtomicUsize>,
            _tmdb: Loopback,
        }

        /// Ada, an admin, and Sam, a member, list Skyfall and have stopped it ten minutes in; Kim
        /// lists it and has not started it; Lee has stopped it and does not list it. Sam and Kim
        /// list Breaking Bad, of which Sam has started S01E01 and S01E02. The library holds one
        /// copy of each, which the served tree serves.
        async fn rig() -> Rig {
            let f = before_setup(None).await;
            crate::tasks::test_support::finish_setup(&f.store).await;
            let (down, asked) = (
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicUsize::new(0)),
            );
            let (held, counted) = (down.clone(), asked.clone());
            let tmdb = serve_fn_or_hold(move |request| {
                counted.fetch_add(1, Ordering::SeqCst);
                (!held.load(Ordering::SeqCst)).then(|| tmdb_answer(&path_of(request)))
            })
            .await;
            let mut app = f.app.clone();
            app.tmdb_client =
                Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
            let store = f.store;
            for (hash, record) in [
                (SKYFALL, skyfall_copy()),
                (BREAKING_BAD, breaking_bad_copy()),
            ] {
                let info = listing(hash, &record);
                store.put_torrent(hash.into(), record).await.unwrap();
                store
                    .put_infos(vec![(info.id.clone(), info)])
                    .await
                    .unwrap();
            }
            for (media_type, id, name, year) in [
                (MediaType::Movie, 37724, "Skyfall", "2012"),
                (MediaType::Show, 1396, "Breaking Bad", "2008"),
            ] {
                let rec = TitleRecord {
                    title: name.into(),
                    year: Some(year.into()),
                    overview: format!("What happens in {name}."),
                    imdb_id: Some(format!("tt{id}")),
                    fetched_at: crate::now_unix_secs(),
                    ..Default::default()
                };
                store.put_title(media_type, id, rec).await.unwrap();
            }
            serve(&app, &[SKYFALL, BREAKING_BAD]).await;
            let mut users = HashMap::new();
            for (name, role) in [
                ("Ada", Role::Admin),
                ("Sam", Role::User),
                ("Kim", Role::User),
                ("Lee", Role::User),
            ] {
                let user = person(&store, name, role).await;
                let token = session(&store, &user).await;
                users.insert(name, (user, token));
            }
            let user = |name: &str| users[name].0.clone();
            let (skyfall, breaking_bad) = ((MediaType::Movie, 37724), (MediaType::Show, 1396));
            for who in ["Ada", "Sam", "Kim"] {
                listed(&store, &user(who), skyfall.clone(), EntryOrigin::Ui, 10).await;
            }
            for who in ["Sam", "Kim"] {
                listed(
                    &store,
                    &user(who),
                    breaking_bad.clone(),
                    EntryOrigin::Ui,
                    10,
                )
                .await;
            }
            for who in ["Ada", "Sam", "Lee"] {
                stopped(&store, &user(who), &skyfall, (0, 0)).await;
            }
            for episode in [(1, 1), (1, 2)] {
                stopped(&store, &user("Sam"), &breaking_bad, episode).await;
            }
            Rig {
                ui: UiService::new(app.clone()).with_tmdb_wait(Duration::from_secs(5)),
                app,
                store,
                users,
                tmdb_down: down,
                tmdb_asked: asked,
                _tmdb: tmdb,
            }
        }

        /// `user` stopped `item` of `title` ten minutes in, at [`PLAYED_AT`].
        async fn stopped(
            store: &Store,
            user: &UserRecord,
            title: &(MediaType, u64),
            (season, episode): (u32, u32),
        ) {
            let update = WatchUpdate {
                media_type: title.0.clone(),
                tmdb_id: title.1,
                item: ItemWatch {
                    season,
                    episode,
                    played: false,
                    position_secs: 600,
                    last_played_at: Some(PLAYED_AT),
                },
            };
            store
                .merge_watch(user.id.clone(), vec![update])
                .await
                .unwrap();
        }

        impl Rig {
            fn user(&self, name: &str) -> &UserRecord {
                &self.users[name].0
            }

            async fn page_as(&self, who: &str, path: &str) -> (StatusCode, String) {
                let resp = self.ui.handle(signed(get(path), &self.users[who].1)).await;
                (resp.status(), body_text(resp).await)
            }

            async fn post_as(&self, who: &str, path: &str, form: &str) -> Response<Body> {
                self.ui
                    .handle(signed(post(path, form), &self.users[who].1))
                    .await
            }

            /// The copies and the corrections are as the rig wrote them.
            async fn nothing_was_changed(&self) {
                assert_eq!(
                    self.store.get_torrent(SKYFALL.into()).await.unwrap(),
                    skyfall_copy()
                );
                assert_eq!(
                    self.store.get_torrent(BREAKING_BAD.into()).await.unwrap(),
                    breaking_bad_copy()
                );
                let all = self.store.try_all_corrections().await.unwrap();
                assert!(all.by_hash.is_empty(), "{all:?}");
            }
        }

        /// The page's own content, without the bar, whose form signs out.
        fn main_of(body: &str) -> &str {
            let start = body.find("<main>").expect("a main");
            let end = body.find("</main>").expect("the end of main");
            &body[start..end]
        }

        /// The box of the title's page whose class is `class`.
        fn section<'a>(body: &'a str, class: &str) -> &'a str {
            let marker = format!(r#"<section class="box {class}">"#);
            let start = body
                .find(&marker)
                .unwrap_or_else(|| panic!("no {class} in {body}"));
            let rest = &body[start..];
            &rest[..rest.find("</section>").unwrap()]
        }

        /// The name and value of each hidden field of the page's own content.
        fn hidden_fields(body: &str) -> Vec<(String, String)> {
            main_of(body)
                .split(r#"<input type="hidden" name=""#)
                .skip(1)
                .map(|rest| {
                    let name = rest.split('"').next().unwrap().to_string();
                    let value = rest
                        .split(r#"value=""#)
                        .nth(1)
                        .and_then(|v| v.split('"').next())
                        .unwrap_or_default()
                        .to_string();
                    (name, value)
                })
                .collect()
        }

        /// The fingerprint a confirming screen carries.
        fn drawn_of(body: &str) -> String {
            hidden_fields(body)
                .into_iter()
                .find(|(name, _)| name == "drawn")
                .map(|(_, value)| value)
                .unwrap_or_default()
        }

        /// A member's page: in the library's words, and with no file's name, no release's name, no
        /// hash and no copy's address, in its text, its links or its hidden fields.
        fn names_no_copy(body: &str) {
            for hash in [SKYFALL, BREAKING_BAD] {
                assert!(!body.contains(&hash[..16]), "{hash}: {body}");
                assert!(!body.contains(&hash[..8]), "{hash}: {body}");
            }
            for name in [".mkv", "Skyfall.2012", "Breaking.Bad", "1080p", "/ui/copy/"] {
                assert!(!body.contains(name), "{name}: {body}");
            }
            reads_as_a_page_should(body);
        }

        /// A screen of a member's change: [`names_no_copy`], and its hidden fields name the
        /// episode, the target and the fingerprint only, never a copy or a file.
        fn a_change_screen(body: &str) {
            names_no_copy(body);
            for (name, _) in hidden_fields(body) {
                assert!(
                    ["item", "to", "season", "episode", "last", "drawn"].contains(&name.as_str()),
                    "{name}: {body}"
                );
            }
        }

        /// Rules 29 and 36: a member who lists a film and has started it is asked under "What the
        /// library holds" whether it is not that film. One who lists it and has not started it,
        /// one who started it and does not list it, and an admin, who has the copy's page, are not.
        #[tokio::test]
        async fn a_member_who_lists_a_film_and_started_it_is_asked_whether_it_is_not_that_film() {
            let r = rig().await;
            let (status, body) = r.page_as("Sam", "/ui/title/m/37724").await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                section(&body, "holds")
                    .contains(r#"<a href="/ui/title/m/37724/change">This is not Skyfall?</a>"#),
                "{body}"
            );
            assert!(!body.contains("One episode is something else?"), "{body}");
            names_no_copy(&body);
            for who in ["Kim", "Lee", "Ada"] {
                let (status, body) = r.page_as(who, "/ui/title/m/37724").await;
                assert_eq!(status, StatusCode::OK, "{who}");
                assert!(!body.contains("This is not"), "{who}: {body}");
                assert!(!body.contains("/ui/title/m/37724/change"), "{who}: {body}");
            }
        }

        /// Rule 36: for a show the member started, a second link leads to the episodes they started,
        /// by season and number, each a link to its change. Nobody else is given that screen, and
        /// a film has none.
        #[tokio::test]
        async fn a_member_who_started_a_show_is_led_to_the_episodes_they_started() {
            let r = rig().await;
            let (_, body) = r.page_as("Sam", "/ui/title/s/1396").await;
            let holds = section(&body, "holds");
            for link in [
                r#"<a href="/ui/title/s/1396/change">This is not Breaking Bad?</a>"#,
                r#"<a href="/ui/title/s/1396/started">One episode is something else?</a>"#,
            ] {
                assert!(holds.contains(link), "{link}: {body}");
            }
            let (_, body) = r.page_as("Kim", "/ui/title/s/1396").await;
            assert!(!body.contains("/started"), "{body}");

            let (status, body) = r.page_as("Sam", "/ui/title/s/1396/started").await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(
                body.contains("<h1>Which episode of Breaking Bad (2008) is something else?</h1>"),
                "{body}"
            );
            assert!(body.contains("<h2>Season 1</h2>"), "{body}");
            for (item, words) in [("S01E01", "S01E01"), ("S01E02", "S01E02")] {
                assert!(
                    body.contains(&format!(
                        r#"<a href="/ui/title/s/1396/change?item={item}">{words}</a>"#
                    )),
                    "{item}: {body}"
                );
            }
            assert!(!body.contains("S01E03"), "{body}");
            assert!(
                body.contains(r#"<a href="/ui/title/s/1396">Back to the title</a>"#),
                "{body}"
            );
            assert_eq!(filled_buttons(&body), Vec::<String>::new(), "{body}");
            names_no_copy(&body);

            let (status, body) = r.page_as("Kim", "/ui/title/s/1396/started").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(body.contains(NOT_YOURS_LOADED), "{body}");
            let (status, _) = r.page_as("Sam", "/ui/title/m/37724/started").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        /// Rules 35 to 37 for a member: the search, for an episode the season and episode, and the
        /// confirming screen, whose sentences tell the member what changes for them and for others'
        /// lists and plays. None of them names a file, a release, a hash or a copy's address.
        #[tokio::test]
        async fn the_steps_of_a_members_change_name_no_copy() {
            let r = rig().await;
            for path in [
                "/ui/title/m/37724/change",
                "/ui/title/m/37724/change?q=spectre",
                "/ui/title/s/1396/change?q=spectre",
                "/ui/title/s/1396/change?item=S01E02",
                "/ui/title/s/1396/change?item=S01E02&q=spectre",
                "/ui/title/s/1396/change?item=S01E02&to=s.1396",
                "/ui/title/m/37724/change?to=m.206647",
                "/ui/title/s/1396/change?item=S01E02&to=s.1396&season=1&episode=5&last=",
                "/ui/title/s/1396/change?to=m.206647",
            ] {
                let (status, body) = r.page_as("Sam", path).await;
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
                a_change_screen(&body);
            }

            // The search: the Search page's form, sent to the change's own address, with one filled
            // button and the way back to the title.
            let (_, body) = r.page_as("Sam", "/ui/title/m/37724/change").await;
            assert!(body.contains("<h1>Change Skyfall (2012)</h1>"), "{body}");
            assert!(
                body.contains(r#"action="/ui/title/m/37724/change""#),
                "{body}"
            );
            assert!(body.contains(r#"data-busy="Searching…""#), "{body}");
            assert!(
                body.contains(r#"<label for="q">Search for the film or show it really is</label>"#),
                "{body}"
            );
            assert_eq!(filled_buttons(&body), vec!["Search".to_string()], "{body}");
            assert!(
                body.contains(r#"<a href="/ui/title/m/37724">Back to the title</a>"#),
                "{body}"
            );
            assert!(hidden_fields(&body).is_empty(), "{body}");

            // Its results carry the choice, and the item for one episode.
            let (_, body) = r.page_as("Sam", "/ui/title/m/37724/change?q=spectre").await;
            for href in [
                "/ui/title/m/37724/change?to=m.206647",
                "/ui/title/m/37724/change?to=s.1396",
            ] {
                assert!(
                    body.contains(&format!(r#"href="{href}""#)),
                    "{href}: {body}"
                );
            }
            let (_, body) = r.page_as("Sam", "/ui/title/s/1396/change?q=spectre").await;
            assert!(
                readable(&body).contains("Breaking Bad (2008) · Show · DMM shows it as this now"),
                "{body}"
            );
            let (_, body) = r
                .page_as("Sam", "/ui/title/s/1396/change?item=S01E02&q=spectre")
                .await;
            assert!(
                body.contains("<h1>Change S01E02 of Breaking Bad (2008)</h1>"),
                "{body}"
            );
            assert!(
                body.contains(r#"<input type="hidden" name="item" value="S01E02">"#),
                "{body}"
            );
            for href in [
                "/ui/title/s/1396/change?item=S01E02&amp;to=m.206647",
                "/ui/title/s/1396/change?item=S01E02&amp;to=s.1396",
            ] {
                assert!(
                    body.contains(&format!(r#"href="{href}""#)),
                    "{href}: {body}"
                );
            }

            // The season and episode of a show chosen for one episode, filled in from the episode.
            let (_, body) = r
                .page_as("Sam", "/ui/title/s/1396/change?item=S01E02&to=s.1396")
                .await;
            assert!(body.contains(r#"name="season" value="1""#), "{body}");
            assert!(body.contains(r#"name="episode" value="2""#), "{body}");
            assert!(body.contains(r#"data-busy="Checking…""#), "{body}");
            assert_eq!(filled_buttons(&body), vec!["Next".to_string()], "{body}");

            // The confirming screens.
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724/change?to=m.206647")
                .await;
            let text = readable(&body);
            for sentence in [
                "The 2 files shown as or beside Skyfall (2012) become the film Spectre (2015) and files beside it.",
                "Spectre (2015) goes on your list and on Ada's and Lee's.",
                "DMM fetches Skyfall (2012) again, since a list still holds it.",
                "Your play of Skyfall (2012) moves to Spectre (2015).",
                "Ada's play of Skyfall (2012) moves to Spectre (2015).",
                "Lee's play of Skyfall (2012) moves to Spectre (2015).",
            ] {
                assert!(text.contains(sentence), "{sentence}: {text}");
            }
            assert!(!text.contains("Sam's"), "{text}");
            assert_eq!(
                filled_buttons(&body),
                vec!["Change it".to_string()],
                "{body}"
            );
            assert!(body.contains(r#"data-busy="Changing…""#), "{body}");
            assert!(body.contains(r#"method="post""#), "{body}");
            assert_eq!(drawn_of(&body).len(), 16, "{body}");
            let (_, body) = r
                .page_as(
                    "Sam",
                    "/ui/title/s/1396/change?item=S01E02&to=s.1396&season=1&episode=5&last=",
                )
                .await;
            let text = readable(&body);
            for sentence in [
                "The file shown as S01E02 of Breaking Bad (2008) becomes S01E05 of Breaking Bad (2008).",
                "Your play of Breaking Bad (2008) moves to another episode of it.",
            ] {
                assert!(text.contains(sentence), "{sentence}: {text}");
            }
            let fields = hidden_fields(&body);
            for field in [
                ("item", "S01E02"),
                ("to", "s.1396"),
                ("season", "1"),
                ("episode", "5"),
                ("last", "5"),
            ] {
                assert!(
                    fields.contains(&(field.0.to_string(), field.1.to_string())),
                    "{field:?}: {body}"
                );
            }
            let (_, body) = r
                .page_as("Sam", "/ui/title/s/1396/change?to=m.206647")
                .await;
            assert!(
                readable(&body).contains("become the film Spectre (2015)"),
                "{body}"
            );
            // Drawing them changed nothing.
            r.nothing_was_changed().await;
        }

        /// A member's search for what a title really is searches as the person types, as an
        /// admin's does: its form alone carries the mark, the results region is on every load,
        /// empty with nothing searched for, and it says how many lines it lists.
        #[tokio::test]
        async fn a_members_search_searches_as_the_person_types() {
            let r = rig().await;
            let said_line = r#"<p class="said" id="results-said" aria-live="polite"></p>"#;
            let (_, body) = r.page_as("Sam", "/ui/title/m/37724/change").await;
            assert!(
                body.contains(r#"<form method="get" action="/ui/title/m/37724/change" data-live="results" role="search" class="search" data-busy="Searching…">"#),
                "{body}"
            );
            assert_eq!(body.matches("data-live").count(), 1, "{body}");
            assert!(body.contains(r#"<div id="results"></div>"#), "{body}");
            assert!(body.contains(said_line), "{body}");
            for (path, said) in [
                ("/ui/title/m/37724/change?q=spectre", "2 results."),
                ("/ui/title/s/1396/change?q=spectre", "2 results."),
                (
                    "/ui/title/s/1396/change?item=S01E02&q=spectre",
                    "2 results.",
                ),
            ] {
                let (_, body) = r.page_as("Sam", path).await;
                assert!(
                    body.contains(&format!(
                        r#"<div id="results" data-said="{said}"><ul class="picks">"#
                    )),
                    "{path}: {body}"
                );
                assert!(body.contains(said_line), "{path}: {body}");
                assert_eq!(body.matches("data-live").count(), 1, "{body}");
                crate::ui::html::wording::assert_wording(&body);
            }
        }

        /// A member's whole-show search that finds the show itself lists it without a link, "DMM
        /// shows it as this now", and counts it with the others: the screen reader hears as many
        /// results as the screen lists.
        #[tokio::test]
        async fn a_members_search_counts_the_title_it_already_is_among_its_results() {
            let r = rig().await;
            let (_, body) = r.page_as("Sam", "/ui/title/s/1396/change?q=spectre").await;
            assert!(
                readable(&body).contains("Breaking Bad (2008) · Show · DMM shows it as this now"),
                "{body}"
            );
            assert_eq!(body.matches("<li>").count(), 2, "{body}");
            assert!(
                body.contains(r#"<div id="results" data-said="2 results.">"#),
                "{body}"
            );
        }

        /// Rule 39: the confirmed change answers 303 to the title's page, which says what was done
        /// while the store agrees that this member made it.
        #[tokio::test]
        async fn a_confirmed_change_answers_303_to_the_titles_page_with_its_notice() {
            let r = rig().await;
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724/change?to=m.206647")
                .await;
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/m/37724/change",
                    &format!("to=m.206647&drawn={}", drawn_of(&body)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let back = location(&resp).to_string();
            assert_eq!(back, "/ui/title/m/37724?did=changed&to=m.206647");
            let record = r.store.get_torrent(SKYFALL.into()).await.unwrap();
            let Files::Read(files) = &record.files else {
                unreachable!()
            };
            assert_eq!(files[0].placement, Placement::Film { tmdb_id: 206647 });
            let (status, body) = r.page_as("Sam", &back).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                body.contains(
                    r#"<p class="notice good" role="status">Changed: what DMM showed as Skyfall (2012) is now the film Spectre (2015).</p>"#
                ),
                "{body}"
            );
            names_no_copy(&body);
            // A notice the store does not agree with is not drawn: one of a change the viewer did
            // not make, and one to another title.
            let (_, body) = r.page_as("Kim", &back).await;
            assert!(!body.contains("Changed:"), "{body}");
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724?did=changed&to=m.1")
                .await;
            assert!(!body.contains("Changed:"), "{body}");

            // One episode.
            let path = "/ui/title/s/1396/change?item=S01E02&to=s.1396&season=1&episode=5&last=";
            let (_, body) = r.page_as("Sam", path).await;
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/s/1396/change",
                    &format!(
                        "item=S01E02&to=s.1396&season=1&episode=5&last=5&drawn={}",
                        drawn_of(&body)
                    ),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let back = location(&resp).to_string();
            assert_eq!(back, "/ui/title/s/1396?did=changed&to=s.1396&item=S01E02");
            let (_, body) = r.page_as("Sam", &back).await;
            assert!(
                body.contains(
                    r#"<p class="notice good" role="status">Changed: what DMM showed as S01E02 of Breaking Bad (2008) is now S01E05 of Breaking Bad (2008).</p>"#
                ),
                "{body}"
            );
            names_no_copy(&body);
        }

        /// Rule 39: the notice follows a member's change of a file that had an earlier
        /// correction, whose row keeps what DMM showed before the first (decision 4): here an
        /// admin had said the film was Casino Royale, and Sam said it is Spectre.
        #[tokio::test]
        async fn a_change_of_a_file_corrected_before_has_its_notice() {
            let r = rig().await;
            let sam = r.users["Sam"].0.clone();
            let mut made = crate::corrections::fixtures::correction(
                FILM_FILE,
                8 * GB,
                Placement::Film { tmdb_id: 36557 },
                Placement::Film { tmdb_id: 206647 },
            );
            made.was_title = Some(film(36557, "Casino Royale", "2006"));
            made.title = Some(film(206647, "Spectre", "2015"));
            made.by = sam.id.clone();
            made.by_name = sam.name.clone();
            r.store
                .put_corrections(SKYFALL.into(), vec![made])
                .await
                .unwrap();
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724?did=changed&to=m.206647")
                .await;
            assert!(
                body.contains(
                    r#"<p class="notice good" role="status">Changed: what DMM showed as Skyfall (2012) is now the film Spectre (2015).</p>"#
                ),
                "{body}"
            );
            // Not for another member, who made no correction.
            let (_, body) = r
                .page_as("Kim", "/ui/title/m/37724?did=changed&to=m.206647")
                .await;
            assert!(!body.contains("Changed:"), "{body}");
        }

        /// Rule 29: a change posted by hand for a title the member does not list, has not
        /// started, or for an episode they have not started, answers 403 and changes nothing, and
        /// so does one asked of a film for an episode. Their screens are refused the same way.
        #[tokio::test]
        async fn a_change_posted_by_hand_for_what_the_member_may_not_change_is_refused() {
            let r = rig().await;
            for (who, path, form) in [
                ("Kim", "/ui/title/m/37724/change", "to=m.206647"),
                ("Lee", "/ui/title/m/37724/change", "to=m.206647"),
                ("Sam", "/ui/title/s/1396/change", "item=S01E03&to=m.206647"),
                ("Sam", "/ui/title/m/37724/change", "item=S01E01&to=m.206647"),
            ] {
                let resp = r
                    .post_as(who, path, &format!("{form}&drawn=0123456789abcdef"))
                    .await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{who} {form}");
                let body = body_text(resp).await;
                assert!(
                    body.contains(&format!(
                        r#"<p class="problem" role="alert">{NOT_YOURS}</p>"#
                    )),
                    "{who} {form}: {body}"
                );
                assert!(!main_of(&body).contains("<button"), "{who} {form}: {body}");
                assert!(!main_of(&body).contains("<form"), "{who} {form}: {body}");
                names_no_copy(&body);
                let (status, _) = r.page_as(who, &format!("{path}?{form}")).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{who} {form}");
            }
            // Nor may a member name a copy.
            let resp = r
                .post_as(
                    "Sam",
                    &format!("/ui/copy/{}/change", &SKYFALL[..16]),
                    "file=0&to=m.206647&drawn=0123456789abcdef",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            r.nothing_was_changed().await;
        }

        /// `Refused::NotAllowed` again at the press: a member whose title left their list, or whose
        /// play was cleared, after the confirming screen was drawn is refused with 403, and nothing
        /// is changed.
        #[tokio::test]
        async fn a_member_who_may_no_longer_change_it_when_they_press_is_refused() {
            let r = rig().await;
            let sam = r.user("Sam").clone();
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724/change?to=m.206647")
                .await;
            let drawn = drawn_of(&body);
            r.store
                .apply_list_changes(
                    vec![ListChange::Remove {
                        user_id: sam.id.clone(),
                        media_type: MediaType::Movie,
                        tmdb_id: 37724,
                        reason: LeftReason::Removed,
                    }],
                    20,
                )
                .await
                .unwrap();
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/m/37724/change",
                    &format!("to=m.206647&drawn={drawn}"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            let body = body_text(resp).await;
            assert!(body.contains(NOT_YOURS), "{body}");
            assert!(!main_of(&body).contains("<button"), "{body}");

            let path = "/ui/title/s/1396/change?item=S01E02&to=s.1396&season=1&episode=5&last=";
            let (_, body) = r.page_as("Sam", path).await;
            let drawn = drawn_of(&body);
            // Sam's play of S01E02 is cleared; that of S01E01 stays.
            let first_only = crate::watch_state::TitleWatch {
                items: vec![ItemWatch {
                    season: 1,
                    episode: 1,
                    played: false,
                    position_secs: 600,
                    last_played_at: Some(PLAYED_AT),
                }],
                ..Default::default()
            };
            r.store.put_raw_watch_row(
                &sam.id,
                MediaType::Show,
                1396,
                &serde_json::to_vec(&first_only).unwrap(),
            );
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/s/1396/change",
                    &format!("item=S01E02&to=s.1396&season=1&episode=5&last=5&drawn={drawn}"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(body_text(resp).await.contains(NOT_YOURS));
            r.nothing_was_changed().await;
        }

        /// Rule 38: a change sent with a fingerprint that no confirming screen drew is refused with
        /// 409, and the screen as it is now under the sentence, with a fresh fingerprint.
        #[tokio::test]
        async fn a_change_sent_with_a_fingerprint_no_screen_drew_is_refused_with_409() {
            let r = rig().await;
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/m/37724/change",
                    "to=m.206647&drawn=0123456789abcdef",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = body_text(resp).await;
            assert!(
                body.contains(&format!(r#"<p class="problem" role="alert">{CHANGED}</p>"#)),
                "{body}"
            );
            assert!(
                readable(&body).contains("become the film Spectre (2015)"),
                "{body}"
            );
            let drawn = drawn_of(&body);
            assert_eq!(drawn.len(), 16, "{body}");
            assert_ne!(drawn, "0123456789abcdef");
            a_change_screen(&body);
            r.nothing_was_changed().await;
        }

        /// Rule 38: the fingerprint a screen drew for one episode, or for one target, sent with
        /// another is refused with 409 and changes nothing, since the plan of what was sent is not
        /// the plan the screen said.
        #[tokio::test]
        async fn a_fingerprint_drawn_for_one_episode_or_target_is_refused_for_another() {
            let r = rig().await;
            let (_, body) = r
                .page_as(
                    "Sam",
                    "/ui/title/s/1396/change?item=S01E01&to=s.1396&season=1&episode=5&last=",
                )
                .await;
            let for_the_first = drawn_of(&body);
            assert_eq!(for_the_first.len(), 16, "{body}");
            let (_, body) = r
                .page_as(
                    "Sam",
                    "/ui/title/s/1396/change?item=S01E02&to=s.1396&season=1&episode=5&last=",
                )
                .await;
            let for_the_fifth = drawn_of(&body);
            assert_eq!(for_the_fifth.len(), 16, "{body}");
            for (what, form) in [
                (
                    "another episode",
                    format!(
                        "item=S01E02&to=s.1396&season=1&episode=5&last=5&drawn={for_the_first}"
                    ),
                ),
                (
                    "another target",
                    format!(
                        "item=S01E02&to=s.1396&season=1&episode=6&last=6&drawn={for_the_fifth}"
                    ),
                ),
            ] {
                let resp = r.post_as("Sam", "/ui/title/s/1396/change", &form).await;
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{what}");
                let body = body_text(resp).await;
                assert!(
                    body.contains(&format!(r#"<p class="problem" role="alert">{CHANGED}</p>"#)),
                    "{what}: {body}"
                );
                a_change_screen(&body);
                r.nothing_was_changed().await;
            }
        }

        /// Rule 38: a confirming screen drawn before the library's record of the copy changed is
        /// refused with 409 when it is sent, and nothing more is written.
        #[tokio::test]
        async fn a_change_drawn_before_the_copys_record_changed_is_refused_with_409() {
            let r = rig().await;
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724/change?to=m.206647")
                .await;
            let drawn = drawn_of(&body);
            assert_eq!(drawn.len(), 16, "{body}");
            // The smaller stream is no longer shown beside the film.
            let mut now = skyfall_copy();
            let Files::Read(files) = &mut now.files else {
                unreachable!()
            };
            files[1].placement = Placement::Nothing { beside: None };
            r.store
                .put_torrent(SKYFALL.into(), now.clone())
                .await
                .unwrap();
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/m/37724/change",
                    &format!("to=m.206647&drawn={drawn}"),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = body_text(resp).await;
            assert!(
                body.contains(&format!(r#"<p class="problem" role="alert">{CHANGED}</p>"#)),
                "{body}"
            );
            a_change_screen(&body);
            assert_ne!(drawn_of(&body), drawn, "{body}");
            assert_eq!(r.store.get_torrent(SKYFALL.into()).await.unwrap(), now);
            assert!(r
                .store
                .try_all_corrections()
                .await
                .unwrap()
                .by_hash
                .is_empty());
        }

        /// The episodes started cannot be listed while the plays cannot be read: 503, with the
        /// sentence of a screen loaded, logged at warn.
        #[tokio::test]
        async fn the_episodes_started_answer_503_while_the_plays_cannot_be_read() {
            let r = rig().await;
            let sam = r.user("Sam").clone();
            r.store
                .put_raw_watch_row(&sam.id, MediaType::Show, 1396, b"from a later build");
            let ((status, body), logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                r.page_as("Sam", "/ui/title/s/1396/started"),
            )
            .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(
                body.contains(
                    r#"<p class="problem" role="alert">Something DMM needs to read could not be read, so it cannot be changed now.</p>"#
                ),
                "{body}"
            );
            assert!(!main_of(&body).contains("<form"), "{body}");
            assert!(
                logs.contains("The episodes started of a show could not be read"),
                "{logs}"
            );
            names_no_copy(&body);
        }

        /// A kind in the address that is not the title's names another title, which the member
        /// does not list: 403 on the screen and on a change sent, and nothing changes.
        #[tokio::test]
        async fn a_kind_in_the_address_that_is_not_the_titles_is_refused() {
            let r = rig().await;
            for path in [
                "/ui/title/s/37724/change",
                "/ui/title/s/37724/change?to=m.206647",
                "/ui/title/m/1396/change?to=m.206647",
            ] {
                let (status, body) = r.page_as("Sam", path).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
                assert!(body.contains(NOT_YOURS_LOADED), "{path}: {body}");
            }
            for path in ["/ui/title/s/37724/change", "/ui/title/m/1396/change"] {
                let resp = r
                    .post_as("Sam", path, "to=m.206647&drawn=0123456789abcdef")
                    .await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
                let body = body_text(resp).await;
                assert!(body.contains(NOT_YOURS), "{path}: {body}");
                assert!(!main_of(&body).contains("<form"), "{path}: {body}");
            }
            r.nothing_was_changed().await;
        }

        /// The confirming sentences told to the member: "your list" alone, "your list and Lee's"
        /// with one other list, and "Your plays" of several episodes.
        #[tokio::test]
        async fn the_confirming_sentences_tell_the_member_of_their_own_list_and_plays() {
            use crate::correcting::{plan, Subject, Target};
            use crate::watchlist::ListChange;
            let r = rig().await;
            let users: HashMap<String, UserRecord> = ["Ada", "Sam", "Kim", "Lee"]
                .into_iter()
                .map(|name| (r.user(name).id.clone(), r.user(name).clone()))
                .collect();
            let (sam, lee) = (r.user("Sam").clone(), r.user("Lee").clone());
            let mine = |kind, tmdb_id| Subject::Mine {
                title: TitleRef { kind, tmdb_id },
                episode: None,
            };
            let film = plan(
                &r.app,
                &sam,
                &mine(MediaKind::Movie, 37724),
                Some(&Target::Film(206647)),
                crate::now_unix_secs(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let added_for = |ids: &[&str]| {
                let mut plan = film.clone();
                plan.lists.retain(
                    |c| matches!(c, ListChange::Add(e) if ids.contains(&e.user_id.as_str())),
                );
                let listings = HashMap::new();
                copy::sentences_for(&plan, &users, &listings, None, &|_| None, Some(&sam.id))
            };
            let said = added_for(&[&sam.id]);
            assert!(
                said.contains(&"Spectre (2015) goes on your list.".to_string()),
                "{said:#?}"
            );
            let said = added_for(&[&sam.id, &lee.id]);
            assert!(
                said.contains(&"Spectre (2015) goes on your list and Lee's.".to_string()),
                "{said:#?}"
            );

            // S01E02 to S01E05 moves one play; a file of two episodes moved to two others moves
            // two, as this second move makes it.
            let mut episodes = plan(
                &r.app,
                &sam,
                &Subject::Mine {
                    title: TitleRef {
                        kind: MediaKind::Series,
                        tmdb_id: 1396,
                    },
                    episode: Some((1, 2)),
                },
                Some(&Target::Episodes {
                    show: 1396,
                    season: 1,
                    first: 5,
                    last: 5,
                }),
                crate::now_unix_secs(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            assert_eq!(episodes.plays.len(), 1, "{:?}", episodes.plays);
            let mut second = episodes.plays[0].clone();
            second.from.2 = (1, 1);
            second.to.2 = (1, 6);
            episodes.plays.push(second);
            let listings = HashMap::new();
            let viewer = Some(sam.id.as_str());
            let said = copy::sentences_for(&episodes, &users, &listings, None, &|_| None, viewer);
            assert!(
                said.contains(
                    &"Your plays of 2 episodes of Breaking Bad (2008) move to other episodes of it."
                        .to_string()
                ),
                "{said:#?}"
            );
            r.nothing_was_changed().await;
        }

        /// Rulings 18 and 19: when the library serves the film from no copy DMM can name, or the
        /// tree is older than a correction, the member is told that DMM cannot tell which file
        /// they watched and that an admin can correct it, from the first screen on, before any
        /// search, with nothing that would send the change again.
        #[tokio::test]
        async fn a_film_the_library_serves_from_no_copy_it_can_name_says_an_admin_can_correct_it() {
            let r = rig().await;
            *r.app.vfs.write().await = crate::vfs::DebridVfs::new();
            // The first screen says so before the search, and every later one.
            for path in [
                "/ui/title/m/37724/change",
                "/ui/title/m/37724/change?to=m.206647",
            ] {
                let (_, body) = r.page_as("Sam", path).await;
                assert!(
                    body.contains(&format!(
                        r#"<p class="problem" role="alert">{NO_SUCH_COPY_LOADED}</p>"#
                    )),
                    "{path}: {body}"
                );
                assert!(!main_of(&body).contains("<form"), "{path}: {body}");
            }
            let (_, body) = r
                .page_as("Sam", "/ui/title/m/37724/change?to=m.206647")
                .await;
            assert!(
                body.contains(r#"<a href="/ui/title/m/37724">Back to the title</a>"#),
                "{body}"
            );
            names_no_copy(&body);
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/m/37724/change",
                    "to=m.206647&drawn=0123456789abcdef",
                )
                .await;
            let body = body_text(resp).await;
            assert!(body.contains(NO_SUCH_COPY), "{body}");
            assert!(!main_of(&body).contains("<form"), "{body}");
            r.nothing_was_changed().await;
        }

        /// A screen loaded changes nothing, so its refusal says why the change cannot be made and
        /// not that nothing was changed; the refusal of a change sent says that (Task 10's rule for
        /// a copy's screens).
        #[tokio::test]
        async fn a_screen_loaded_says_why_it_cannot_be_changed_without_saying_nothing_was_changed()
        {
            let r = rig().await;
            for (who, path) in [
                ("Kim", "/ui/title/m/37724/change"),
                ("Kim", "/ui/title/m/37724/change?to=m.206647"),
                ("Kim", "/ui/title/s/1396/started"),
                ("Lee", "/ui/title/m/37724/change"),
                ("Sam", "/ui/title/s/1396/change?item=S01E03"),
            ] {
                let (status, body) = r.page_as(who, path).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{who} {path}");
                assert!(
                    body.contains(&format!(
                        r#"<p class="problem" role="alert">{NOT_YOURS_LOADED}</p>"#
                    )),
                    "{who} {path}: {body}"
                );
                assert!(
                    !body.contains("nothing was changed"),
                    "{who} {path}: {body}"
                );
            }
            *r.app.vfs.write().await = crate::vfs::DebridVfs::new();
            let (status, body) = r
                .page_as("Sam", "/ui/title/m/37724/change?to=m.206647")
                .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(body.contains(NO_SUCH_COPY_LOADED), "{body}");
            assert!(!body.contains("nothing was changed"), "{body}");
        }

        /// Ruling 21: an episode set to the episode it is shown as is nothing to change. The screen
        /// loaded says so with no button, and a change sent anyway says nothing was changed.
        #[tokio::test]
        async fn an_episode_set_to_what_it_is_shown_as_is_nothing_to_change() {
            let r = rig().await;
            let path = "/ui/title/s/1396/change?item=S01E02&to=s.1396&season=1&episode=2&last=";
            let (status, body) = r.page_as("Sam", path).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(
                body.contains(
                    r#"<p class="problem" role="alert">DMM shows it as that already, so there is nothing to change.</p>"#
                ),
                "{body}"
            );
            assert!(!main_of(&body).contains("<form"), "{body}");
            a_change_screen(&body);
            let resp = r
                .post_as(
                    "Sam",
                    "/ui/title/s/1396/change",
                    "item=S01E02&to=s.1396&season=1&episode=2&last=2&drawn=0123456789abcdef",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"<p class="problem" role="alert">DMM shows it as that already, so nothing was changed.</p>"#
                ),
                "{body}"
            );
            assert!(!main_of(&body).contains("<form"), "{body}");
            r.nothing_was_changed().await;
        }

        /// A change sent with a season or episode that is not numbers, or with none, answers 422
        /// with the screen that asks for them, and changes nothing; one sent by a member who may
        /// not change the title is refused first, with 403.
        #[tokio::test]
        async fn a_change_sent_with_a_season_or_episode_that_is_not_numbers_answers_422() {
            let r = rig().await;
            for form in [
                "item=S01E02&to=s.1396&season=one&episode=5&last=",
                "item=S01E02&to=s.1396&season=1&episode=5&last=3",
                "item=S01E02&to=s.1396",
            ] {
                let resp = r
                    .post_as(
                        "Sam",
                        "/ui/title/s/1396/change",
                        &format!("{form}&drawn=0123456789abcdef"),
                    )
                    .await;
                assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "{form}");
                let body = body_text(resp).await;
                assert!(
                    body.contains("Give the season and the episode as numbers, the last episode no earlier than the first."),
                    "{form}: {body}"
                );
                a_change_screen(&body);
            }
            let resp = r
                .post_as(
                    "Kim",
                    "/ui/title/s/1396/change",
                    "item=S01E02&to=s.1396&season=one&episode=5&drawn=0123456789abcdef",
                )
                .await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(body_text(resp).await.contains(NOT_YOURS));
            r.nothing_was_changed().await;
        }

        /// A refused change whose list and plays then cannot be read again answers 503, logged at
        /// warn by the read after the refusal, and changes nothing.
        #[tokio::test]
        async fn a_refused_change_whose_plays_cannot_be_read_again_answers_503() {
            let r = rig().await;
            let sam = r.user("Sam").clone();
            r.store
                .put_raw_watch_row(&sam.id, MediaType::Movie, 37724, b"from a later build");
            let (resp, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                r.post_as(
                    "Sam",
                    "/ui/title/m/37724/change",
                    "to=m.206647&drawn=0123456789abcdef",
                ),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = body_text(resp).await;
            assert!(!main_of(&body).contains("<form"), "{body}");
            assert!(
                logs.contains("could not read the list or the plays again after a refusal"),
                "{logs}"
            );
            names_no_copy(&body);
            r.nothing_was_changed().await;
        }

        /// A change refused because TMDB gave no answer is drawn without asking TMDB again, so the
        /// press waits no longer than one bound.
        #[tokio::test]
        async fn a_change_tmdb_does_not_answer_asks_it_once() {
            let r = rig().await;
            r.tmdb_down.store(true, Ordering::SeqCst);
            r.tmdb_asked.store(0, Ordering::SeqCst);
            let ui = UiService::new(r.app.clone()).with_tmdb_wait(Duration::from_millis(300));
            let resp = ui
                .handle(signed(
                    post(
                        "/ui/title/m/37724/change",
                        "to=m.206647&drawn=0123456789abcdef",
                    ),
                    &r.users["Sam"].1,
                ))
                .await;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"<p class="problem" role="alert">TMDB gave no answer, so nothing was changed. Try again in a minute.</p>"#
                ),
                "{body}"
            );
            assert!(!main_of(&body).contains("<button"), "{body}");
            assert_eq!(r.tmdb_asked.load(Ordering::SeqCst), 1);
            r.nothing_was_changed().await;
        }

        /// Every refusal a member can read names no copy's name, file or release, and keeps to the
        /// library's words.
        #[test]
        fn every_refusal_a_member_reads_is_in_the_librarys_words() {
            use crate::correcting::Refused;
            for refused in [
                Refused::NoSuchCopy,
                Refused::StillChecking,
                Refused::NotReadYet,
                Refused::NotAllowed,
                Refused::NoSuchEpisode,
                Refused::TmdbUnavailable,
                Refused::NothingToChange,
                Refused::Changed,
                Refused::Unreadable,
                Refused::Unsaved,
            ] {
                for said in [members_refusal(refused), members_refusal_unsent(refused)] {
                    assert!(said.ends_with('.'), "{refused:?}: {said}");
                    for word in ["this copy", "release", "hash", ".mkv", "/ui/copy/"] {
                        assert!(!said.contains(word), "{refused:?}: {said}");
                    }
                    crate::ui::html::wording::assert_wording(said);
                }
                // A screen loaded changed nothing and does not say so; only a change sent is
                // refused as `Changed`.
                let loaded = members_refusal_unsent(refused);
                if refused != Refused::Changed {
                    assert!(
                        !loaded.contains("nothing was changed"),
                        "{refused:?}: {loaded}"
                    );
                }
            }
            assert_eq!(members_refusal(Refused::NotAllowed), NOT_YOURS);
            assert_eq!(members_refusal(Refused::NoSuchCopy), NO_SUCH_COPY);
            assert_eq!(members_refusal(Refused::Changed), CHANGED);
            assert_eq!(
                members_refusal_unsent(Refused::NotAllowed),
                NOT_YOURS_LOADED
            );
            assert_eq!(
                members_refusal_unsent(Refused::NoSuchCopy),
                NO_SUCH_COPY_LOADED
            );
        }
    }

    /// Rule 8: a settled copy whose torrent has left the account, no longer among the stored
    /// details, is not one the library holds, so the page does not list it. With a copy on its way
    /// beside it, only that copy is listed; with none, the page has nothing the library holds and
    /// draws the title as one with no copy, waiting to be fetched.
    #[tokio::test]
    async fn a_copy_whose_torrent_left_the_account_is_not_said_to_be_held() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        crate::ui::model::test_support::list(store, &r.sam, MediaType::Movie, 1, false).await;
        let gone = copy(
            (MediaType::Movie, 1),
            OwnedStatus::Verified,
            Origin::Fetched,
            Some((2160, 8_000)),
            vec![],
        );
        store.put_owned(hash(11), gone).await.unwrap();

        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("What the library holds"), "{body}");
        assert!(
            body.contains(r#"<p class="status">On your list, waiting to be fetched</p>"#),
            "{body}"
        );

        let coming = copy(
            (MediaType::Movie, 1),
            OwnedStatus::Pending,
            Origin::Fetched,
            Some((1080, 3_000)),
            vec![],
        );
        store.put_owned(hash(12), coming).await.unwrap();
        let (_, body) = r.page("/ui/title/m/1").await;
        assert_eq!(
            items(&body, "holds"),
            vec!["Film · 1080p WEB · being fetched"]
        );
        assert!(
            body.contains(r#"<p class="status">On your list, being fetched</p>"#),
            "{body}"
        );
        reads_as_a_page_should(&body);
    }

    /// A title whose only copy has left the account counts as one with no copy for what could be
    /// fetched too, as its card counts it: the page links to its check and loads it, `?check=1`
    /// checks it, and the fragment route answers it.
    #[tokio::test]
    async fn a_title_whose_only_copy_left_the_account_is_checked_for_what_could_be_fetched() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        let store = &r.store;
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        crate::ui::model::test_support::list(store, &r.sam, MediaType::Movie, 1, false).await;
        store
            .put_owned(hash(11), record(MediaType::Movie, 1, OwnedStatus::Verified))
            .await
            .unwrap();

        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<p class="status">On your list, waiting to be fetched</p>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"data-availability="/ui/title/m/1/availability""#),
            "{body}"
        );
        assert!(body.contains(r#"href="/ui/title/m/1?check=1""#), "{body}");
        assert_eq!(scraper.call_count(), 0, "the page itself checks nothing");

        let (status, body) = r.page("/ui/title/m/1?check=1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<p class="availability">Available now, up to 4K Remux</p>"#),
            "{body}"
        );
        assert_eq!(scraper.call_count(), 1);
        reads_as_a_page_should(&body);

        let resp = r.get_as(&r.token, "/ui/title/m/1/availability").await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A copy's line ends "being fetched" while its record is `Pending`, with how far its download
    /// had got when the last scan saw it downloading, rounded down and only below 100. A checked
    /// copy whose torrent the last listing showed complete has no such ending, whatever the engine
    /// holds. Finding 38 of the follow-up: the share stands in brackets after "being fetched",
    /// which is the one word the pages use for the act. Fix round 1, P-M7: while a copy is coming
    /// in, its line leaves out "fetched for a list", which would say "fetched" twice in two tenses;
    /// once it is in, the line ends with it.
    #[test]
    fn a_copy_being_fetched_says_how_far_its_download_has_got() {
        let line = |status: OwnedStatus, progress: Option<f64>| {
            let rec = copy(
                (MediaType::Movie, 1),
                status,
                Origin::Fetched,
                Some((1080, 3_000)),
                vec![],
            );
            let torrent = TorrentRecord::single_title(&rec);
            copy_parts(
                &(MediaType::Movie, 1),
                &[],
                &torrent,
                copy_standing(status, true, Shown::Whole),
                progress,
                |_| None,
            )
            .join(" · ")
        };
        let fetching = "Film · 1080p WEB · being fetched";
        assert_eq!(
            line(OwnedStatus::Pending, Some(42.9)),
            format!("{fetching} (42%)")
        );
        assert_eq!(line(OwnedStatus::Pending, None), fetching);
        assert_eq!(line(OwnedStatus::Pending, Some(100.0)), fetching);
        let checked = "Film · 1080p WEB · fetched for a list";
        assert_eq!(line(OwnedStatus::Verified, Some(42.9)), checked);
        assert_eq!(line(OwnedStatus::Verified, None), checked);
    }

    /// Rule 8: a checked copy whose torrent the last listing showed not complete is coming in
    /// again, so its line ends "being fetched" as a `Pending` copy's does, with the engine's figure
    /// when it has one below 100.
    #[test]
    fn a_checked_copy_shown_unfinished_is_being_fetched() {
        let line = |progress: Option<f64>| {
            let rec = copy(
                (MediaType::Movie, 1),
                OwnedStatus::Verified,
                Origin::Fetched,
                Some((1080, 3_000)),
                vec![],
            );
            let torrent = TorrentRecord::single_title(&rec);
            copy_parts(
                &(MediaType::Movie, 1),
                &[],
                &torrent,
                copy_standing(OwnedStatus::Verified, true, Shown::Unfinished),
                progress,
                |_| None,
            )
            .join(" · ")
        };
        let fetching = "Film · 1080p WEB · being fetched";
        assert_eq!(line(Some(42.9)), format!("{fetching} (42%)"));
        assert_eq!(line(None), fetching);
        assert_eq!(line(Some(100.0)), fetching);
    }

    /// When the lists cannot be read, a title's page answers 503, says so in the pages' words and
    /// leads back to the title.
    #[tokio::test]
    async fn a_failed_read_of_the_lists_gives_503_and_a_way_back_to_the_title() {
        let r = rig(Arc::new(MockScraper::default())).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        r.store
            .put_undecodable_list_row(crate::store::ListTable::Entries);
        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            body.contains(
                r#"The library could not be read. Try again. <a href="/ui/title/m/1">Back to the title.</a>"#
            ),
            "{body}"
        );
        reads_as_a_page_should(&body);
    }

    /// The line of a copy of the film `id` in `torrent`, with the names the set's films have.
    fn line_of(id: u64, torrent: &TorrentRecord) -> String {
        let standing = copy_standing(torrent.status, true, Shown::Whole);
        let line = copy_parts(
            &(MediaType::Movie, id),
            &[],
            torrent,
            standing,
            None,
            |key| {
                torrent
                    .titles
                    .iter()
                    .find(|t| t.tmdb_id == key.1)
                    .map(|t| t.title.clone())
            },
        )
        .join(" · ");
        crate::ui::html::wording::assert_wording(&format!("<li>{line}</li>"));
        line
    }

    /// A single copy of `origin`, settled, of film 1 in 1080p WEB.
    fn single_copy(origin: Origin) -> TorrentRecord {
        TorrentRecord::single_title(&copy(
            (MediaType::Movie, 1),
            OwnedStatus::Verified,
            origin,
            Some((1080, 3_000)),
            vec![],
        ))
    }

    /// A set of `count` films, 1 to `count`, each file in 1080p BluRay.
    fn set_of(count: u64, origin: Origin, fetched_for: u64) -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, fetched, film, film_file};
        let titles: Vec<_> = (1..=count)
            .map(|id| match id {
                1 => film(1, "Quantum of Solace", "2008"),
                2 => film(2, "Skyfall", "2012"),
                _ => film(id, &format!("Film {id}"), "2001"),
            })
            .collect();
        let files = (1..=count)
            .map(|id| crate::torrents::FileRecord {
                quality: Some(QualitySummary {
                    resolution: 1080,
                    source_tier: 6_000,
                    ..QualitySummary::default()
                }),
                ..film_file(&format!("{id}.mkv"), 8_000_000_000, id)
            })
            .collect();
        match origin {
            Origin::Fetched => {
                let for_title = titles[fetched_for as usize - 1].clone();
                fetched(&for_title, titles, files)
            }
            Origin::AddedDirectly => added_directly(titles, files),
        }
    }

    /// Rule 58: a copy in a torrent DMM fetched for this title reads "fetched for a list".
    #[test]
    fn a_copy_dmm_fetched_reads_fetched_for_a_list() {
        assert_eq!(
            line_of(1, &single_copy(Origin::Fetched)),
            "Film · 1080p WEB · fetched for a list"
        );
    }

    /// Rule 58: a copy in a torrent added at the debrid service says so. Until the records knew
    /// it, such a line ended after the quality (finding 38 of the follow-up).
    #[test]
    fn a_hand_added_single_copy_ends_added_directly() {
        assert_eq!(
            line_of(1, &single_copy(Origin::AddedDirectly)),
            "Film · 1080p WEB · added directly"
        );
    }

    /// Rule 58 and ruling 10: a copy in a set DMM fetched for another film says it is part of the
    /// set and names the film it came with.
    #[test]
    fn a_copy_in_a_set_dmm_fetched_for_another_film_says_what_it_came_with() {
        assert_eq!(
            line_of(2, &set_of(24, Origin::Fetched, 1)),
            "Film · 1080p BluRay · part of a set of 24 films · came with Quantum of Solace"
        );
    }

    /// Rule 58: a copy in a set added directly says it is part of the set, and how it arrived.
    #[test]
    fn a_copy_in_a_set_added_directly_says_so() {
        assert_eq!(
            line_of(2, &set_of(24, Origin::AddedDirectly, 0)),
            "Film · 1080p BluRay · part of a set of 24 films · added directly"
        );
    }

    /// Rule 58: the copy of the film DMM fetched a set for reads "fetched for a list" after the set.
    #[test]
    fn a_copy_of_the_film_a_set_was_fetched_for_reads_fetched_for_a_list() {
        assert_eq!(
            line_of(1, &set_of(2, Origin::Fetched, 1)),
            "Film · 1080p BluRay · part of a set of 2 films · fetched for a list"
        );
    }

    /// Ruling 10: a set that holds a show is a set of titles, on the line of each of its copies.
    #[test]
    fn a_copy_in_a_set_of_films_and_shows_is_part_of_a_set_of_titles() {
        use crate::torrents::fixtures::{episode_file, show};
        let mut torrent = set_of(2, Origin::AddedDirectly, 0);
        torrent.titles.push(show(3, "Breaking Bad", "2008"));
        if let crate::torrents::Files::Read(files) = &mut torrent.files {
            files.push(episode_file("BB.S01E01.mkv", 1_000_000_000, 3, &[(1, 1)]));
        }
        assert_eq!(
            line_of(2, &torrent),
            "Film · 1080p BluRay · part of a set of 3 titles · added directly"
        );
        assert_eq!(
            copy_parts(
                &(MediaType::Show, 3),
                &[(1, 1)],
                &torrent,
                CopyStanding::Available,
                None,
                |_| None
            )
            .join(" · "),
            "1 episode, season 1 · Unknown quality · part of a set of 3 titles · added directly"
        );
    }

    /// Ruling 14: a torrent added directly whose record names a fetch, as a move writes one, still
    /// reads "added directly", and a fetched torrent whose record names no title it holds names
    /// none as the one its copies came with.
    #[test]
    fn whether_dmm_fetched_a_copy_is_read_from_its_origin() {
        let moved = TorrentRecord {
            fetched_for: Some(crate::torrents::FetchedFor {
                kind: MediaKind::Movie,
                tmdb_id: 1,
                season: None,
                episode: None,
            }),
            ..set_of(2, Origin::AddedDirectly, 0)
        };
        assert_eq!(
            line_of(1, &moved),
            "Film · 1080p BluRay · part of a set of 2 films · added directly"
        );
        let for_none = TorrentRecord {
            fetched_for: None,
            ..set_of(2, Origin::Fetched, 1)
        };
        assert_eq!(
            line_of(2, &for_none),
            "Film · 1080p BluRay · part of a set of 2 films · came with another title"
        );
    }

    /// On the page, a copy the engine's last scan saw downloading says how far it had got.
    #[tokio::test]
    async fn the_page_says_how_far_a_copy_being_fetched_has_got() {
        let r = rig(Arc::new(MockScraper::default())).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        let rec = copy(
            (MediaType::Movie, 1),
            OwnedStatus::Pending,
            Origin::Fetched,
            Some((1080, 3_000)),
            vec![],
        );
        r.store.put_owned(hash(11), rec).await.unwrap();
        r.app.engine.note_download_progress(&hash(11), 42.9);

        let (status, body) = r.page("/ui/title/m/1").await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            items(&body, "holds"),
            vec!["Film · 1080p WEB · being fetched (42%)"]
        );
        reads_as_a_page_should(&body);
    }

    /// Rule 8: a settled copy whose torrent the last listing showed not complete is coming in
    /// again, so its line says "being fetched", with how far it had got when the engine's last
    /// scan gave a figure, in place of how it arrived.
    #[tokio::test]
    async fn the_page_says_a_settled_copy_shown_unfinished_is_being_fetched() {
        let r = rig(Arc::new(MockScraper::default())).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        let rec = copy(
            (MediaType::Movie, 1),
            OwnedStatus::Verified,
            Origin::Fetched,
            Some((1080, 3_000)),
            vec![],
        );
        r.store.put_owned(hash(11), rec).await.unwrap();
        let listing = crate::rd_client::Torrent {
            id: "tid-11".into(),
            hash: hash(11),
            status: "downloading".into(),
            progress: 42.9,
            seeders: Some(0),
            speed: Some(0),
            ..Default::default()
        };
        r.app.engine.unfinished().note_listing(&[listing], 100);

        let (_, body) = r.page("/ui/title/m/1").await;
        assert_eq!(
            items(&body, "holds"),
            vec!["Film · 1080p WEB · being fetched"]
        );

        r.app.engine.note_download_progress(&hash(11), 42.9);
        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            items(&body, "holds"),
            vec!["Film · 1080p WEB · being fetched (42%)"]
        );
        reads_as_a_page_should(&body);
    }

    /// What a copy's line says under it once the debrid service has lost its files.
    const FILES_LOST: &str = "The debrid service no longer has its files.";
    /// What it goes on to say while DMM would fetch another copy.
    const FETCHED_AGAIN: &str = "DMM fetches another copy if they do not come back.";

    /// `hash` as the debrid service lists a finished torrent whose files it has lost.
    fn lost_torrent(hash: &str) -> crate::rd_client::Torrent {
        crate::rd_client::Torrent {
            lost: true,
            ..whole_torrent(hash)
        }
    }

    /// `hash` as the debrid service lists a finished torrent.
    fn whole_torrent(hash: &str) -> crate::rd_client::Torrent {
        crate::rd_client::Torrent {
            id: format!("tid-{hash}"),
            hash: hash.into(),
            status: "downloaded".into(),
            progress: 100.0,
            ..Default::default()
        }
    }

    /// The status line of the page `body`.
    fn status_of_page(body: &str) -> &str {
        body.split(r#"<p class="status">"#)
            .nth(1)
            .and_then(|s| s.split("</p>").next())
            .unwrap_or_else(|| panic!("no status line in {body}"))
    }

    /// What differs between the films of [`a_lost_film_says_so_and_whether_dmm_fetches_another`].
    #[derive(Clone, Copy)]
    struct LostFilm {
        listed: bool,
        imdb_id: &'static str,
        fetching: bool,
        /// How many other torrents of the account are lost with it.
        others_lost: usize,
        /// Whether the library holds a second copy, which plays.
        a_second_copy: bool,
        /// Whether a run marked the film as one with no IMDb id.
        marked: bool,
        status: OwnedStatus,
    }

    /// The page of a film whose copy the debrid service has lost.
    async fn page_of_a_lost_film(film: LostFilm) -> String {
        let r = rig(Arc::new(MockScraper::default())).await;
        let record = TitleRecord {
            title: "Alpha".into(),
            imdb_id: Some(film.imdb_id.to_string()).filter(|id| !id.is_empty()),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        r.store
            .put_title(MediaType::Movie, 1, record)
            .await
            .unwrap();
        let mut rec = copy(
            (MediaType::Movie, 1),
            film.status,
            Origin::Fetched,
            Some((1080, 3_000)),
            vec![],
        );
        rec.request.imdb_id = film.imdb_id.into();
        r.store.put_owned(hash(11), rec.clone()).await.unwrap();
        let mut listing = vec![lost_torrent(&hash(11))];
        listing.extend((0..film.others_lost).map(|n| lost_torrent(&format!("other-{n}"))));
        if film.a_second_copy {
            rec.quality = None;
            r.store.put_owned(hash(12), rec).await.unwrap();
            let held = crate::ui::model::test_support::info(&hash(12), "Alpha.mkv");
            r.store
                .put_infos(vec![(format!("tid-{}", hash(12)), held)])
                .await
                .unwrap();
            listing.push(whole_torrent(&hash(12)));
        }
        if film.listed {
            let title = (MediaType::Movie, 1);
            listed(&r.store, &r.sam, title, EntryOrigin::Ui, 100).await;
        }
        r.app.engine.set_fetching_enabled(film.fetching);
        let now = crate::now_unix_secs();
        r.app.engine.unfinished().note_listing(&listing, now);
        if film.marked {
            let slot = crate::store::movie_slot(1);
            r.store.record_no_imdb_id(slot, now).await.unwrap();
        }
        // `observe` is what counts the lost; it would also check a copy still being checked.
        if film.others_lost > 0 {
            r.app.engine.observe(&listing).await;
        }
        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        reads_as_a_page_should(&body);
        assert!(!body.contains("being fetched"), "{body}");
        body
    }

    /// A copy whose files the debrid service has lost is not coming in: its line says how it came
    /// to the library, and a sentence under it that its files are gone. The page says another copy
    /// is fetched only where `observe` would have one fetched: for a listed film with an IMDb id,
    /// with fetches on, few enough copies lost at once and no other copy to play. The film's state is
    /// that of a film with no copy, or, beside a copy that plays, a plain listed one.
    #[tokio::test]
    async fn a_lost_film_says_so_and_whether_dmm_fetches_another() {
        const FILM: LostFilm = LostFilm {
            listed: true,
            imdb_id: "tt0000001",
            fetching: true,
            others_lost: 0,
            a_second_copy: false,
            marked: false,
            status: OwnedStatus::Verified,
        };
        let waiting = "On your list, waiting to be fetched";
        for (case, film, state, again) in [
            ("listed", FILM, waiting, true),
            (
                "marked as one with no IMDb id by an earlier run",
                LostFilm {
                    marked: true,
                    ..FILM
                },
                "On your list, cannot be fetched: its details are incomplete",
                false,
            ),
            (
                "still being checked",
                LostFilm {
                    status: OwnedStatus::Pending,
                    ..FILM
                },
                waiting,
                true,
            ),
            (
                "on no list",
                LostFilm {
                    listed: false,
                    ..FILM
                },
                "Not in the library",
                false,
            ),
            (
                "with no IMDb id",
                LostFilm {
                    imdb_id: "",
                    ..FILM
                },
                "On your list, cannot be fetched: its details are incomplete",
                false,
            ),
            (
                "with fetches off",
                LostFilm {
                    fetching: false,
                    ..FILM
                },
                waiting,
                false,
            ),
            (
                "lost with many others",
                LostFilm {
                    others_lost: 9,
                    ..FILM
                },
                waiting,
                false,
            ),
            (
                "beside a copy that plays",
                LostFilm {
                    a_second_copy: true,
                    ..FILM
                },
                "On your list",
                false,
            ),
        ] {
            let body = page_of_a_lost_film(film).await;
            assert_eq!(status_of_page(&body), state, "{case}");
            let says = if again {
                format!("{FILES_LOST} {FETCHED_AGAIN}")
            } else {
                FILES_LOST.to_string()
            };
            let line =
                format!(r#"Film · 1080p WEB · fetched for a list<p class="lost">{says}</p>"#);
            let lines = items(&body, "holds");
            assert!(lines.contains(&line.as_str()), "{case}: {lines:?}");
            assert_eq!(body.matches(FILES_LOST).count(), 1, "{case}: {body}");
        }
    }

    /// A lost pack says so as a lost film does. Another copy is promised only for an episode the
    /// episode monitor would fetch: none for a pack every lister has watched, and none for one whose
    /// episodes another copy holds. An admin's line still leads to the copy's page.
    #[tokio::test]
    async fn a_lost_pack_is_fetched_again_only_for_episodes_that_are_wanted() {
        for (case, watched, held_elsewhere, again) in [
            ("nothing watched", vec![], vec![], true),
            ("one of two watched", vec![(1, 1)], vec![], true),
            ("all watched", vec![(1, 1), (1, 2)], vec![], false),
            ("all held elsewhere", vec![], vec![(1, 1), (1, 2)], false),
            ("the rest watched", vec![(1, 1)], vec![(1, 2)], false),
        ] {
            let r = rig(Arc::new(MockScraper::default())).await;
            known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
            let show = (MediaType::Show, 2);
            let pack = |episodes: Vec<(u32, u32)>, quality| {
                let mut rec = copy(
                    show.clone(),
                    OwnedStatus::Verified,
                    Origin::AddedDirectly,
                    quality,
                    episodes,
                );
                rec.request.imdb_id = "tt0000002".into();
                rec
            };
            let lost = pack(vec![(1, 1), (1, 2)], Some((1080, 3_000)));
            r.store.put_owned(hash(11), lost).await.unwrap();
            let mut listing = vec![lost_torrent(&hash(11))];
            if !held_elsewhere.is_empty() {
                let other = pack(held_elsewhere, None);
                r.store.put_owned(hash(12), other).await.unwrap();
                let held = crate::ui::model::test_support::info(&hash(12), "Bravo.mkv");
                r.store
                    .put_infos(vec![(format!("tid-{}", hash(12)), held)])
                    .await
                    .unwrap();
                listing.push(whole_torrent(&hash(12)));
            }
            listed(&r.store, &r.sam, show.clone(), EntryOrigin::Ui, 100).await;
            let played = watched
                .into_iter()
                .map(|(season, episode)| WatchUpdate {
                    media_type: MediaType::Show,
                    tmdb_id: 2,
                    item: ItemWatch {
                        season,
                        episode,
                        played: true,
                        position_secs: 0,
                        last_played_at: Some(1_000),
                    },
                })
                .collect();
            r.store.merge_watch(r.sam.id.clone(), played).await.unwrap();
            let now = crate::now_unix_secs();
            r.app.engine.unfinished().note_listing(&listing, now);

            let ada = person(&r.store, "Ada", Role::Admin).await;
            let admin = session(&r.store, &ada).await;
            let says = if again {
                format!("{FILES_LOST} {FETCHED_AGAIN}")
            } else {
                FILES_LOST.to_string()
            };
            let words = "2 episodes, season 1 · 1080p WEB · added directly";
            let path = crate::ui::pages::copy::copy_path(&hash(11));
            let (_, body) = r.page("/ui/title/s/2").await;
            let line = format!(r#"{words}<p class="lost">{says}</p>"#);
            let lines = items(&body, "holds");
            assert!(lines.contains(&line.as_str()), "{case}: {lines:?}");
            let resp = r.get_as(&admin, "/ui/title/s/2").await;
            let body = body_text(resp).await;
            let line = format!(r#"<a href="{path}">{words}</a><p class="lost">{says}</p>"#);
            let lines = items(&body, "holds");
            assert!(lines.contains(&line.as_str()), "{case}: {lines:?}");
        }
    }

    /// The page of the title `title`, held in a set the debrid service lists under `hash`, whose
    /// record is `set`: its status line, its last line under "Who lists it", its ribbon's words and
    /// its copy lines.
    async fn page_of_a_set(
        r: &Rig,
        title: (MediaType, u64),
        hash: &str,
        set: TorrentRecord,
    ) -> (String, String, String, Vec<String>) {
        crate::ui::model::test_support::hold_torrent(&r.store, hash, set).await;
        let path = crate::ui::html::title_path(&title);
        let (status, body) = r.page(&path).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        reads_as_a_page_should(&body);
        let line = body
            .split(r#"<p class="status">"#)
            .nth(1)
            .and_then(|s| s.split("</p>").next())
            .unwrap_or_else(|| panic!("no status line in {body}"))
            .to_string();
        let fate = why_lines(&body).pop().unwrap_or_default();
        let ribbon = body
            .split(r#"<span class="ribbon ribbon-other" aria-hidden="true">"#)
            .nth(1)
            .and_then(|s| s.split("</span>").next())
            .unwrap_or_default()
            .to_string();
        let holds = items(&body, "holds")
            .into_iter()
            .map(str::to_string)
            .collect();
        (line, fate, ribbon, holds)
    }

    /// The films of the set tests, by TMDB id.
    const SET_FILMS: [(u64, &str, &str); 3] = [
        (1, "Skyfall", "2012"),
        (2, "Quantum of Solace", "2008"),
        (3, "Spectre", "2015"),
    ];

    /// Rule 57: the page of a film on no list that a set keeps for its one kept film names that
    /// film in its status line, as its card does, and in the sentence under "Who lists it"; its
    /// ribbon is "In a set", and its copy's line says it came with that film (rule 58).
    #[tokio::test]
    async fn the_page_of_a_film_a_set_keeps_for_one_kept_film_names_that_film() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let r = rig(Arc::new(MockScraper::default())).await;
        for (id, name, _) in SET_FILMS {
            known(&r.store, MediaType::Movie, id, name, Some("tt0000001")).await;
        }
        let films: Vec<_> = SET_FILMS[..2]
            .iter()
            .map(|(id, name, year)| film(*id, name, year))
            .collect();
        let files = vec![
            film_file("Skyfall.mkv", 8_000_000_000, 1),
            film_file("Quantum.of.Solace.mkv", 8_000_000_000, 2),
        ];
        listed(&r.store, &r.sam, (MediaType::Movie, 1), EntryOrigin::Ui, 10).await;
        let set = fetched(&films[0], films.clone(), files);

        let (line, fate, ribbon, holds) =
            page_of_a_set(&r, (MediaType::Movie, 2), &hash(70), set).await;

        assert_eq!(line, "In a set with Skyfall, so it stays");
        assert_eq!(
            fate,
            "It is on no list, but stays: it is part of a set with Skyfall, and leaves when the \
             set does."
        );
        assert_eq!(ribbon, "In a set");
        assert_eq!(
            holds,
            ["Film · Unknown quality · part of a set of 2 films · came with Skyfall"]
        );
    }

    /// Rule 57: the page of a film on no list that a set keeps for several kept films gives the
    /// set's size, in its status line and its sentence, and its copy's line says the set was added
    /// directly (rule 58).
    #[tokio::test]
    async fn the_page_of_a_film_a_set_keeps_for_several_kept_films_gives_the_sets_size() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let r = rig(Arc::new(MockScraper::default())).await;
        for (id, name, _) in SET_FILMS {
            known(&r.store, MediaType::Movie, id, name, Some("tt0000001")).await;
        }
        let films: Vec<_> = SET_FILMS
            .iter()
            .map(|(id, name, year)| film(*id, name, year))
            .collect();
        let files = SET_FILMS
            .iter()
            .map(|(id, name, _)| film_file(&format!("{name}.mkv"), 8_000_000_000, *id))
            .collect();
        for id in [1, 2, 3] {
            listed(
                &r.store,
                &r.sam,
                (MediaType::Movie, id),
                EntryOrigin::Ui,
                10,
            )
            .await;
        }
        r.store
            .apply_list_changes(
                vec![ListChange::Remove {
                    user_id: r.sam.id.clone(),
                    media_type: MediaType::Movie,
                    tmdb_id: 2,
                    reason: LeftReason::Removed,
                }],
                crate::now_unix_secs(),
            )
            .await
            .unwrap();

        let (line, fate, ribbon, holds) = page_of_a_set(
            &r,
            (MediaType::Movie, 2),
            &hash(71),
            added_directly(films, files),
        )
        .await;

        assert_eq!(line, "In a set of 3 films, so it stays");
        assert_eq!(
            fate,
            "It is on no list, but stays: it is part of a set of 3 films, and leaves when the set \
             does."
        );
        assert_eq!(ribbon, "In a set");
        assert_eq!(
            holds,
            ["Film · Unknown quality · part of a set of 3 films · added directly"]
        );
    }

    /// Rule 6: a set whose files are placed counts for each of its films while DMM still checks
    /// it, since the tree already serves them all. The page of the film that came along in it says
    /// the set keeps it and draws its copy as being fetched, with no check of what can be fetched;
    /// the page of the film it was fetched for says the same of its copy.
    #[tokio::test]
    async fn a_film_in_a_placed_set_still_being_checked_shows_its_copy_being_fetched() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let r = rig(Arc::new(MockScraper::default())).await;
        for (id, name, _) in &SET_FILMS[..2] {
            known(&r.store, MediaType::Movie, *id, name, Some("tt0000001")).await;
        }
        let skyfall = film(1, "Skyfall", "2012");
        let files = vec![
            film_file("Skyfall.mkv", 8_000_000_000, 1),
            film_file("Quantum.of.Solace.mkv", 8_000_000_000, 2),
        ];
        let set = TorrentRecord {
            status: OwnedStatus::Pending,
            ..fetched(
                &skyfall,
                vec![skyfall.clone(), film(2, "Quantum of Solace", "2008")],
                files,
            )
        };
        crate::ui::model::test_support::hold_torrent(&r.store, &hash(73), set).await;
        listed(&r.store, &r.sam, (MediaType::Movie, 1), EntryOrigin::Ui, 10).await;

        let copy = "Film · Unknown quality · part of a set of 2 films · being fetched";
        let (status, body) = r.page("/ui/title/m/2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains(r#"<p class="status">In a set with Skyfall, so it stays</p>"#),
            "{body}"
        );
        assert_eq!(items(&body, "holds"), vec![copy]);
        assert!(!body.contains("What can be fetched"), "{body}");
        reads_as_a_page_should(&body);

        let (_, body) = r.page("/ui/title/m/1").await;
        assert!(
            body.contains(r#"<p class="status">On your list, being fetched</p>"#),
            "{body}"
        );
        assert_eq!(items(&body, "holds"), vec![copy]);
        reads_as_a_page_should(&body);
    }

    /// Rule 15 of the watchlist-fetch-states design: the page of a listed show with an available
    /// season, a stored plan of two episodes and a miss on the first says what its card says, the
    /// missing episodes by state, in its status line under the name, under the ribbon of the first.
    #[tokio::test]
    async fn a_shows_page_names_the_episodes_it_is_missing() {
        use crate::store::{episode_plan, episode_slot};
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        let r = rig(Arc::new(MockScraper::default())).await;
        known(
            &r.store,
            MediaType::Show,
            7,
            "Long Night",
            Some("tt0000007"),
        )
        .await;
        let season_one = added_directly(
            vec![show(7, "Long Night", "2020")],
            (1..=3)
                .map(|e| {
                    episode_file(
                        &format!("/Long.Night.S01E0{e}.mkv"),
                        1_000_000_000,
                        7,
                        &[(1, e)],
                    )
                })
                .collect(),
        );
        crate::ui::model::test_support::hold_torrent(&r.store, &hash(77), season_one).await;
        listed(&r.store, &r.sam, (MediaType::Show, 7), EntryOrigin::Ui, 10).await;
        r.store
            .put_episode_plan(7, episode_plan(&[(2, 1), (2, 2)], 50))
            .await
            .unwrap();
        r.store
            .record_fetch_miss(episode_slot(7, 2, 1), 40)
            .await
            .unwrap();

        let (status, body) = r.page("/ui/title/s/7").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains(
                r#"<p class="status">On your list, S02E01 not found yet, S02E02 waiting to be fetched. DMM keeps looking.</p>"#
            ),
            "{body}"
        );
        assert!(
            body.contains(
                r#"<span class="ribbon ribbon-miss" aria-hidden="true">Not found yet</span>"#
            ),
            "{body}"
        );
        reads_as_a_page_should(&body);
    }

    /// Rule 7 and ruling 16: a record that is only shown, as the scan writes one for a torrent the
    /// engine rejected, counts for nothing, so the page of the title it holds says the library
    /// does not hold it, draws no copy of it and offers the check of what can be fetched.
    #[tokio::test]
    async fn a_title_held_only_by_a_record_that_is_only_shown_is_not_in_the_library() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let r = rig(Arc::new(MockScraper::default())).await;
        known(
            &r.store,
            MediaType::Movie,
            2,
            "Quantum of Solace",
            Some("tt0000002"),
        )
        .await;
        let shown = TorrentRecord {
            shown_only: true,
            ..added_directly(
                vec![film(2, "Quantum of Solace", "2008")],
                vec![film_file("Quantum.of.Solace.mkv", 8_000_000_000, 2)],
            )
        };
        crate::ui::model::test_support::hold_torrent(&r.store, &hash(74), shown).await;

        let (status, body) = r.page("/ui/title/m/2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains(r#"<p class="status">Not in the library</p>"#),
            "{body}"
        );
        assert!(!body.contains("What the library holds"), "{body}");
        assert!(body.contains("<h2>What can be fetched</h2>"), "{body}");
        reads_as_a_page_should(&body);
    }

    /// Ruling 10: a set that holds a show is a set of titles, in the status line, the sentence and
    /// the copy's line.
    #[tokio::test]
    async fn the_page_of_a_film_a_set_of_films_and_shows_keeps_says_titles() {
        use crate::torrents::fixtures::{episode_file, fetched, film, film_file, show};
        let r = rig(Arc::new(MockScraper::default())).await;
        for (id, name, _) in SET_FILMS {
            known(&r.store, MediaType::Movie, id, name, Some("tt0000001")).await;
        }
        known(
            &r.store,
            MediaType::Show,
            4,
            "Breaking Bad",
            Some("tt0000004"),
        )
        .await;
        let skyfall = film(1, "Skyfall", "2012");
        let titles = vec![
            skyfall.clone(),
            film(2, "Quantum of Solace", "2008"),
            show(4, "Breaking Bad", "2008"),
        ];
        let files = vec![
            film_file("Skyfall.mkv", 8_000_000_000, 1),
            film_file("Quantum.of.Solace.mkv", 8_000_000_000, 2),
            episode_file("Breaking.Bad.S01E01.mkv", 1_000_000_000, 4, &[(1, 1)]),
        ];
        listed(&r.store, &r.sam, (MediaType::Movie, 1), EntryOrigin::Ui, 10).await;
        listed(&r.store, &r.sam, (MediaType::Show, 4), EntryOrigin::Ui, 10).await;

        let (line, fate, ribbon, holds) = page_of_a_set(
            &r,
            (MediaType::Movie, 2),
            &hash(72),
            fetched(&skyfall, titles, files),
        )
        .await;

        assert_eq!(line, "In a set of 3 titles, so it stays");
        assert_eq!(
            fate,
            "It is on no list, but stays: it is part of a set of 3 titles, and leaves when the \
             set does."
        );
        assert_eq!(ribbon, "In a set");
        assert_eq!(
            holds,
            ["Film · Unknown quality · part of a set of 3 titles · came with Skyfall"]
        );
    }

    /// Ruling 23: the page of a film on no list whose leaving time has passed and whose copy is in
    /// a set DMM could not split says in its status line what its card says, says why under "Who
    /// lists it", and carries the ribbon "In a set"; its copy's line keeps its form. With a second,
    /// ordinary copy besides the set it still says so, since the set serves it for good. On a list
    /// it reads as any listed film does.
    #[tokio::test]
    async fn the_page_of_a_film_in_a_set_dmm_could_not_split_says_it_stays() {
        use crate::acquire::FEATURE_MIN_BYTES;
        use crate::torrents::fixtures::{added_directly, beside, film, film_file};
        let r = rig(Arc::new(MockScraper::default())).await;
        known(
            &r.store,
            MediaType::Movie,
            1,
            "Toy Story 3",
            Some("tt0000001"),
        )
        .await;
        let toy_story_3 = || film(1, "Toy Story 3", "2010");
        let set = added_directly(
            vec![toy_story_3()],
            vec![
                beside(
                    "Toy.Story.Collection/Toy.Story.2.mkv",
                    FEATURE_MIN_BYTES,
                    MediaKind::Movie,
                    1,
                ),
                film_file("Toy.Story.Collection/Toy.Story.3.mkv", 9_000_000_000, 1),
            ],
        );
        r.store
            .set_leaving_if_unlisted(
                vec![(MediaType::Movie, 1)],
                crate::now_unix_secs() - 30 * 86_400,
            )
            .await
            .unwrap();
        let stays = "In a set DMM could not split, so it stays";
        let why = "It is on no list, but stays: its copy is in a set whose other films DMM could \
                   not tell apart, and DMM never removes such a set.";

        let (line, fate, ribbon, holds) =
            page_of_a_set(&r, (MediaType::Movie, 1), &hash(75), set).await;
        assert_eq!(line, stays);
        assert_eq!(fate, why);
        assert_eq!(ribbon, "In a set");
        assert_eq!(holds, ["Film · Unknown quality · added directly"]);

        let ordinary = added_directly(
            vec![toy_story_3()],
            vec![crate::torrents::FileRecord {
                quality: Some(QualitySummary {
                    resolution: 1080,
                    source_tier: 6_000,
                    ..QualitySummary::default()
                }),
                ..film_file("Toy.Story.3.1080p.BluRay.mkv", 8_000_000_000, 1)
            }],
        );
        let (line, fate, ribbon, holds) =
            page_of_a_set(&r, (MediaType::Movie, 1), &hash(76), ordinary).await;
        assert_eq!(line, stays);
        assert_eq!(fate, why);
        assert_eq!(ribbon, "In a set");
        assert_eq!(
            holds,
            [
                "Film · 1080p BluRay · added directly",
                "Film · Unknown quality · added directly"
            ]
        );

        listed(&r.store, &r.sam, (MediaType::Movie, 1), EntryOrigin::Ui, 10).await;
        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.contains(r#"<p class="status">On your list</p>"#),
            "{body}"
        );
        assert!(!body.contains("could not split"), "{body}");
        assert!(!body.contains("never removes"), "{body}");
        reads_as_a_page_should(&body);
    }

    /// The box of a title the library holds no copy of is "What can be fetched" (finding 38 of
    /// the follow-up: the pages say "fetch" for the act, and never "download"). A title on a list
    /// that no search has missed waits for DMM's next run (its ribbon is "Waiting", finding 37 of
    /// the follow-up), and says under the sentence that DMM looks for it then, before the check
    /// and after it. A title on no list, one a search missed, and one with no IMDB id, which no
    /// run can look for, do not. The fragment route still answers the one sentence alone.
    #[tokio::test]
    async fn a_listed_title_with_no_copy_says_the_library_looks_for_it_at_the_next_run() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper).await;
        let store = &r.store;
        let now = crate::now_unix_secs();
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        known(store, MediaType::Movie, 4, "Delta", Some("tt0000004")).await;
        known(store, MediaType::Movie, 5, "Echo", Some("tt0000005")).await;
        known(store, MediaType::Movie, 12, "Lima", Some("tt0000012")).await;
        listed(store, &r.sam, (MediaType::Movie, 1), EntryOrigin::Ui, now).await;
        listed(store, &r.sam, (MediaType::Movie, 5), EntryOrigin::Ui, now).await;
        listed(store, &r.sam, (MediaType::Movie, 12), EntryOrigin::Ui, now).await;
        // Echo missed a day ago, so DMM searches again today; Lima missed twice, the last a day
        // ago, so DMM searches again in six days.
        store
            .record_fetch_miss(crate::store::movie_slot(5), now - DAY)
            .await
            .unwrap();
        for at in [now - 2 * DAY, now - DAY] {
            store
                .record_fetch_miss(crate::store::movie_slot(12), at)
                .await
                .unwrap();
        }
        let heading = "<h2>What can be fetched</h2>";
        let next_run =
            r#"<p class="next-run">It is on a list, so DMM looks for it at its next run.</p>"#;

        let (_, body) = r.page("/ui/title/m/1").await;
        assert!(body.contains(heading), "{body}");
        assert!(
            body.contains(r#"<span class="ribbon ribbon-other" aria-hidden="true">Waiting</span>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<p class="status">On your list, waiting to be fetched</p>"#),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                r#"<a href="/ui/title/m/1?check=1">Check what can be fetched</a></p>{next_run}"#
            )),
            "{body}"
        );
        // Finding 7: the line the script fills holds the words it shows while the check runs, and
        // those it puts beside the link when the check fails (the small fault under finding 7 of
        // the follow-up), and is announced when it changes.
        assert!(
            body.contains(concat!(
                r#"<p class="availability" aria-live="polite" "#,
                r#"data-checking="Checking what can be fetched…" "#,
                r#"data-failed="DMM could not check. Try again.">"#,
                r#"<a href="/ui/title/m/1?check=1">"#
            )),
            "{body}"
        );
        reads_as_a_page_should(&body);
        let (_, body) = r.page("/ui/title/m/1?check=1").await;
        assert!(
            body.contains(&format!(
                r#"<p class="availability">Available now, up to 4K Remux</p>{next_run}"#
            )),
            "{body}"
        );
        let resp = r.get_as(&r.token, "/ui/title/m/1/availability").await;
        let fragment = body_text(resp).await;
        assert_eq!(
            fragment,
            r#"<p class="availability">Available now, up to 4K Remux</p>"#
        );
        crate::ui::html::wording::assert_wording(&fragment);

        let (_, body) = r.page("/ui/title/m/4").await;
        assert!(body.contains(heading), "{body}");
        assert!(!body.contains("next-run"), "{body}");
        let (_, body) = r.page("/ui/title/m/5").await;
        assert!(body.contains(heading), "{body}");
        assert!(
            body.contains("On your list, not found yet. DMM keeps looking."),
            "{body}"
        );
        assert!(!body.contains("next-run"), "{body}");
        reads_as_a_page_should(&body);
        // Finding 37 of the follow-up: above "Available now", the page says when DMM looks again.
        let (_, body) = r.page("/ui/title/m/12?check=1").await;
        assert!(
            body.contains(&format!(
                r#"<p class="status">On your list, not found yet. DMM looks again on {}.</p>"#,
                short_date(now + 6 * DAY)
            )),
            "{body}"
        );
        assert!(
            body.contains(r#"<p class="availability">Available now, up to 4K Remux</p>"#),
            "{body}"
        );
        assert!(!body.contains("next-run"), "{body}");
        reads_as_a_page_should(&body);

        // Movie 3 has no IMDB id in its record or at TMDB, and no run has marked it yet: listed,
        // it waits, and the page does not say DMM looks for it at its next run.
        known(store, MediaType::Movie, 3, "Charlie", None).await;
        listed(store, &r.sam, (MediaType::Movie, 3), EntryOrigin::Ui, now).await;
        let (_, body) = r.page("/ui/title/m/3").await;
        assert!(body.contains(heading), "{body}");
        assert!(!body.contains("next-run"), "{body}");
        // Fix round 1, P-M3: once its check answers that it has no IMDB id, the page is drawn as
        // the page of a title a run marked: the status line and the ribbon of "Cannot be
        // fetched", said once, and no box. A later visit draws it so from the answer kept.
        for path in ["/ui/title/m/3?check=1", "/ui/title/m/3"] {
            let (_, body) = r.page(path).await;
            assert!(
                body.contains(
                    r#"<p class="status">On your list, cannot be fetched: its details are incomplete</p>"#
                ),
                "{path}: {body}"
            );
            assert!(
                body.contains(
                    r#"<span class="ribbon ribbon-miss" aria-hidden="true">Cannot be fetched</span>"#
                ),
                "{path}: {body}"
            );
            assert_eq!(
                body.matches("its details are incomplete").count(),
                1,
                "{path}: {body}"
            );
            for absent in [heading, "data-availability", "next-run", "Waiting"] {
                assert!(!body.contains(absent), "{path}: {absent}: {body}");
            }
            reads_as_a_page_should(&body);
        }
    }

    /// Finding 34 of the follow-up: a listed title DMM found it cannot fetch says so once, in its
    /// status line under the "Cannot be fetched" ribbon, and the page draws no box of what can be
    /// fetched, which would only say it again; nothing is checked for it, with the script or
    /// without. A title on no list whose check finds no IMDB id still has the box, which says it.
    #[tokio::test]
    async fn a_listed_title_dmm_cannot_fetch_says_so_once() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let now = crate::now_unix_secs();
        known(store, MediaType::Movie, 3, "Charlie", None).await;
        listed(store, &r.sam, (MediaType::Movie, 3), EntryOrigin::Ui, now).await;
        store
            .record_no_imdb_id(crate::store::movie_slot(3), now)
            .await
            .unwrap();
        let said = "cannot be fetched: its details are incomplete";

        for path in ["/ui/title/m/3", "/ui/title/m/3?check=1"] {
            let (status, body) = r.page(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                body.contains(&format!(r#"<p class="status">On your list, {said}</p>"#)),
                "{body}"
            );
            assert!(
                body.contains(
                    r#"<span class="ribbon ribbon-miss" aria-hidden="true">Cannot be fetched</span>"#
                ),
                "{body}"
            );
            assert_eq!(
                body.matches("its details are incomplete").count(),
                1,
                "{body}"
            );
            for absent in [
                "What can be fetched",
                "data-availability",
                "?check=1",
                "next-run",
            ] {
                assert!(!body.contains(absent), "{absent}: {body}");
            }
            assert!(body.contains("<h2>Who lists it</h2>"), "{body}");
            reads_as_a_page_should(&body);
        }
        assert_eq!(
            r._tmdb.hits("/movie/3/external_ids"),
            0,
            "nothing was checked"
        );

        // On no list, the check of a title with no IMDB id says it in the box.
        known(store, MediaType::Movie, 7, "Golf", None).await;
        let (_, body) = r.page("/ui/title/m/7?check=1").await;
        assert!(body.contains("<h2>What can be fetched</h2>"), "{body}");
        assert!(
            body.contains(
                r#"<p class="availability">This title cannot be fetched: its details are incomplete</p>"#
            ),
            "{body}"
        );
        assert!(
            body.contains(r#"<p class="status">Not in the library</p>"#),
            "{body}"
        );
        assert!(
            body.contains(r#"<section class="box why"><h2>Who lists it</h2><ul><li><span class="line">It is on no list.</span>"#),
            "{body}"
        );
        reads_as_a_page_should(&body);
    }

    /// A title record as this build fetches it from TMDB, with its external ids, read `now`, and
    /// with no IMDB id: TMDB gave none.
    fn read_without_imdb_id(name: &str, now: u64) -> TitleRecord {
        TitleRecord {
            title: name.into(),
            year: Some("2010".into()),
            overview: format!("What happens in {name}."),
            fetched_at: now,
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        }
    }

    /// Finding 49 of the follow-up, as fix round 1 of task 13 rules it: a listed title the library
    /// holds no copy of, which no run has tried and whose record, read from TMDB, gives no IMDB
    /// id, reads "Cannot be fetched" from its first view, the ribbon, the status line and no box,
    /// with the check's address or without it, since the page draws it so from the record before
    /// any script runs; and it writes nothing. The title's card says the same, read from the same
    /// record. The next run tries the title once, asks TMDB for its external ids, searches nothing
    /// and records the first mark, due a day later, and a second run inside that day asks TMDB
    /// nothing for it.
    #[tokio::test]
    async fn a_listed_title_tmdb_gave_no_imdb_id_reads_cannot_be_fetched_and_the_page_writes_nothing(
    ) {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        let store = &r.store;
        let now = crate::now_unix_secs();
        store
            .put_title(MediaType::Movie, 3, read_without_imdb_id("Charlie", now))
            .await
            .unwrap();
        listed(store, &r.sam, (MediaType::Movie, 3), EntryOrigin::Ui, now).await;
        assert!(store.all_fetch_misses().await.is_empty());

        for view in [
            "/ui/title/m/3",
            "/ui/title/m/3",
            "/ui/title/m/3?check=1",
            "/ui/title/m/3?check=1",
        ] {
            let (status, body) = r.page(view).await;
            assert_eq!(status, StatusCode::OK, "{view}");
            assert!(
                body.contains(
                    r#"<span class="ribbon ribbon-miss" aria-hidden="true">Cannot be fetched</span>"#
                ),
                "{view}: {body}"
            );
            assert!(
                body.contains(
                    r#"<p class="status">On your list, cannot be fetched: its details are incomplete</p>"#
                ),
                "{view}: {body}"
            );
            for absent in [
                "What can be fetched",
                "data-availability",
                "?check=1",
                "next-run",
                "Waiting",
            ] {
                assert!(!body.contains(absent), "{view}: {absent}: {body}");
            }
            reads_as_a_page_should(&body);
            // The page writes nothing.
            assert!(
                store.all_fetch_misses().await.is_empty(),
                "{view}: {:?}",
                store.all_fetch_misses().await
            );
        }
        assert_eq!(r._tmdb.hits("/movie/3/external_ids"), 0, "nothing checked");

        // The title's card says the same, from the same record.
        let (_, watchlist) = r.page("/ui/watchlist").await;
        let card = card_of(&watchlist, "Charlie");
        assert!(card.contains(">Cannot be fetched</span>"), "{card}");
        assert!(!card.contains("Waiting"), "{card}");

        // The next run tries the title once: it asks TMDB for the external ids, finds none,
        // searches nothing, and records the first mark, due a day later.
        let config = r.app.config.get();
        let run = |at: u64| {
            let config = config.clone();
            let app = r.app.clone();
            async move {
                crate::tasks::reconcile_wanted(
                    &app.engine,
                    &app.provider,
                    &app.tmdb_client,
                    &app.store,
                    &app.read_activity,
                    Duration::from_secs(300),
                    crate::tasks::WatchlistRun {
                        now: at,
                        config: &config,
                        gate: &app.run_gate,
                        // It has no record of the title either.
                        cinemeta: &crate::cinemeta::CinemetaClient::offline().await,
                    },
                )
                .await;
            }
        };
        let first = crate::now_unix_secs();
        run(first).await;
        assert_eq!(r._tmdb.hits("/movie/3/external_ids"), 1);
        assert_eq!(scraper.call_count(), 0);
        let marks = store.all_fetch_misses().await;
        assert_eq!(marks.len(), 1, "{marks:?}");
        let mark = marks[&crate::store::movie_slot(3)];
        assert_eq!((mark.misses, mark.no_imdb_id), (1, true), "{mark:?}");
        assert_eq!(crate::fetch_pacing::next_try_at(&mark), mark.last_at + DAY);
        // A second run inside that day asks TMDB nothing for the title.
        run(first + DAY - 60).await;
        assert_eq!(r._tmdb.hits("/movie/3/external_ids"), 1);
        assert_eq!(scraper.call_count(), 0);
        let (_, body) = r.page("/ui/title/m/3").await;
        assert!(body.contains(">Cannot be fetched</span>"), "{body}");
    }

    /// A fetch searches by the IMDB id of a copy before the title record's
    /// (`tasks::stored_imdb_id`), so a listed film whose record says TMDB gives it no id, but
    /// whose copy, one whose torrent has left the account, holds one, is a film DMM looks for:
    /// its page says DMM looks for it at the next run, and neither the page nor its card says it
    /// cannot be fetched.
    #[tokio::test]
    async fn a_title_whose_only_id_is_a_copys_is_looked_for_at_the_next_run() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let now = crate::now_unix_secs();
        store
            .put_title(MediaType::Movie, 6, read_without_imdb_id("Foxtrot", now))
            .await
            .unwrap();
        listed(store, &r.sam, (MediaType::Movie, 6), EntryOrigin::Ui, now).await;
        let mut foxtrot = film(6, "Foxtrot", "2010");
        foxtrot.imdb_id = "tt0000006".into();
        let gone = added_directly(vec![foxtrot], vec![film_file("Foxtrot.mkv", 1_000_000, 6)]);
        store.put_torrent("6".repeat(40), gone).await.unwrap();

        let (status, body) = r.page("/ui/title/m/6").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(
                r#"<p class="next-run">It is on a list, so DMM looks for it at its next run.</p>"#
            ),
            "{body}"
        );
        assert!(!body.contains("annot be fetched"), "{body}");
        reads_as_a_page_should(&body);
        let (_, watchlist) = r.page("/ui/watchlist").await;
        let card = card_of(&watchlist, "Foxtrot");
        assert!(!card.contains("annot be fetched"), "{card}");
    }

    /// Finding 49 of the follow-up, as fix round 1 of task 13 rules it: a show none of whose
    /// episodes has aired, whose record says TMDB gives it no IMDB id, reads "Cannot be fetched",
    /// and "Waiting" once its record holds an id, and neither view writes a row. A title whose
    /// record was written by no read of TMDB waits on its first view, and its check without the
    /// script draws it as one DMM cannot fetch, as before, and writes nothing. A title a search
    /// missed keeps its miss and its state, and one on no list keeps its box.
    #[tokio::test]
    async fn a_show_with_nothing_aired_reads_from_its_record_and_no_view_writes_a_row() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let now = crate::now_unix_secs();
        let mut show = read_without_imdb_id("Bravo", now);
        show.aired_episode_count = Some(0);
        show.episode_count = Some(8);
        store
            .put_title(MediaType::Show, 2, show.clone())
            .await
            .unwrap();
        listed(store, &r.sam, (MediaType::Show, 2), EntryOrigin::Ui, now).await;
        let (_, body) = r.page("/ui/title/s/2").await;
        assert!(body.contains(">Cannot be fetched</span>"), "{body}");
        assert!(store.all_fetch_misses().await.is_empty());
        show.imdb_id = Some("tt0000002".into());
        store.put_title(MediaType::Show, 2, show).await.unwrap();
        let (_, body) = r.page("/ui/title/s/2").await;
        assert!(body.contains(">Waiting</span>"), "{body}");
        assert!(!body.contains("Cannot be fetched"), "{body}");
        assert!(store.all_fetch_misses().await.is_empty());

        // Movie 7's record was written by no read of TMDB, which has no IMDB id for it: listed,
        // its first view waits, and the check without the script draws it as one DMM cannot
        // fetch, writing nothing.
        known(store, MediaType::Movie, 7, "Golf", None).await;
        listed(store, &r.sam, (MediaType::Movie, 7), EntryOrigin::Ui, now).await;
        let (_, body) = r.page("/ui/title/m/7").await;
        assert!(body.contains("data-availability"), "{body}");
        let (_, body) = r.page("/ui/title/m/7?check=1").await;
        assert!(body.contains(">Cannot be fetched</span>"), "{body}");
        assert!(store.all_fetch_misses().await.is_empty());

        // A title a search missed keeps its miss and its state, and one on no list its box.
        store
            .put_title(MediaType::Movie, 4, read_without_imdb_id("Delta", now))
            .await
            .unwrap();
        listed(store, &r.sam, (MediaType::Movie, 4), EntryOrigin::Ui, now).await;
        store
            .record_fetch_miss(crate::store::movie_slot(4), now - DAY)
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 5, read_without_imdb_id("Echo", now))
            .await
            .unwrap();
        for path in ["/ui/title/m/4", "/ui/title/m/5"] {
            let (status, body) = r.page(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                !body.contains(">Cannot be fetched</span>"),
                "{path}: {body}"
            );
        }
        let marks = store.all_fetch_misses().await;
        assert!(!marks[&crate::store::movie_slot(4)].no_imdb_id);
        assert!(!marks.contains_key(&crate::store::movie_slot(5)));
    }

    /// The viewer's progress, between the dimmed kind line and the dimmed next-episode line, is
    /// the page's main fact about the viewer, so it is in the text colour and the strong weight,
    /// where the lines around it are dimmed and regular. Nothing moves for it.
    #[test]
    fn the_viewers_progress_stands_apart_from_the_lines_around_it() {
        let rules = css_rules(crate::ui::APP_CSS);
        // Everything the rules that select `selector` declare, one rule after another.
        let all = |selector: &str| {
            rules
                .iter()
                .filter(|r| r.selects(selector))
                .map(|r| r.body.as_str())
                .collect::<String>()
        };
        let progress = all(".title-page .progress");
        assert!(progress.contains("font-weight: 600"), "{progress}");
        assert!(!progress.contains("color:"), "{progress}");
        assert!(!progress.contains("font-size"), "{progress}");
        for dimmed in [".title-page .kind", ".title-page .next-episode"] {
            let around = all(dimmed);
            assert!(around.contains("color: var(--text-dim)"), "{dimmed}");
            assert!(around.contains("font-weight: 400"), "{dimmed}");
        }
    }

    /// The line about the next run is spaced and dimmed by a rule of its own, beside the
    /// availability sentence's, rather than the browser's paragraph margins.
    #[test]
    fn the_stylesheet_has_a_rule_for_the_next_run_line() {
        let css = crate::ui::APP_CSS;
        let rule = css
            .split(".next-run {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .unwrap_or_else(|| panic!("no .next-run rule"));
        assert!(rule.contains("margin:"), "{rule}");
        let availability = css.find(".availability {").unwrap();
        assert!(css.find(".next-run {").unwrap() > availability);
    }

    /// Finding 47 of the follow-up: a title's page that reads its title from TMDB before it draws
    /// waits no longer than the page's bound, then draws what it draws when that read fails: the
    /// stored record, here a search's, with the name, the year and the overview it holds; and a
    /// title it has no record of and the library neither holds nor lists answers 404, as when
    /// TMDB does not know it.
    #[tokio::test]
    async fn a_titles_page_waits_for_tmdb_no_longer_than_the_bound() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let tmdb = crate::test_loopback::serve(
            Vec::new(),
            Some(crate::test_loopback::Step::HangUntilClosed),
        )
        .await;
        let mut app = r.app.clone();
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        let wait = Duration::from_millis(300);
        let ui = UiService::new(app).with_tmdb_wait(wait);
        let stub = TitleRecord {
            title: "Stub Film".into(),
            year: Some("2011".into()),
            overview: "What happens in it.".into(),
            fetched_at: 0,
            ..Default::default()
        };
        r.store
            .put_title(MediaType::Movie, 8, stub.clone())
            .await
            .unwrap();
        for (path, status) in [
            ("/ui/title/m/8", StatusCode::OK),
            ("/ui/title/m/9", StatusCode::NOT_FOUND),
        ] {
            let at = Instant::now();
            let resp = tokio::time::timeout(
                Duration::from_secs(8),
                ui.handle(signed(get(path), &r.token)),
            )
            .await
            .expect("the page answers within the bound");
            let took = at.elapsed();
            assert_eq!(resp.status(), status, "{path}");
            assert!(took >= wait, "{path}: {took:?}");
            let body = body_text(resp).await;
            if status == StatusCode::OK {
                assert!(
                    body.contains(r#"<h1>Stub Film <span class="year">(2011)</span></h1>"#),
                    "{body}"
                );
                assert!(
                    body.contains(r#"<p class="overview">What happens in it.</p>"#),
                    "{body}"
                );
                reads_as_a_page_should(&body);
            } else {
                assert!(body.contains("There is no page at this address."), "{body}");
            }
        }
        assert_eq!(r.store.get_title(MediaType::Movie, 8).await, Some(stub));
    }

    #[tokio::test]
    async fn a_title_tmdb_does_not_know_answers_404() {
        // The fake TMDB gives no title's details for the page, so nothing has a record but what
        // a test stores.
        let r = rig(Arc::new(MockScraper::default())).await;
        for path in [
            "/ui/title/m/404",
            "/ui/title/s/404",
            "/ui/title/x/1",
            "/ui/title/m/abc",
            "/ui/title/m/",
            "/ui/title/m/1/other",
            "/ui/title/m/18446744073709551616",
        ] {
            let (status, body) = r.page(path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert!(body.contains("There is no page at this address."), "{body}");
        }
        // A title the library holds or a list names is shown without a record, named as the
        // library page names it.
        hold(&r.store, MediaType::Movie, 3).await;
        listed(&r.store, &r.sam, (MediaType::Show, 5), EntryOrigin::Ui, 10).await;
        let (status, body) = r.page("/ui/title/m/3").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h1>Identified 3"), "{body}");
        // One whose name is not known says so, wherever the name is shown.
        let (status, body) = r.page("/ui/title/s/5").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("<title>Title not known yet · DMM</title>"),
            "{body}"
        );
        assert!(body.contains("<h1>Title not known yet"), "{body}");
        reads_as_a_page_should(&body);
    }

    #[tokio::test]
    async fn a_title_in_the_library_is_never_checked_with_the_scraper() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        let alex = person(&r.store, "Alex", Role::Admin).await;
        let alex_token = session(&r.store, &alex).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
        hold(&r.store, MediaType::Movie, 1).await;
        // A copy still being checked is in the library too.
        r.store
            .put_owned(hash(2), record(MediaType::Show, 2, OwnedStatus::Pending))
            .await
            .unwrap();
        for token in [&r.token, &alex_token] {
            for media in ["m", "s"] {
                let id = if media == "m" { 1 } else { 2 };
                for path in [
                    format!("/ui/title/{media}/{id}"),
                    format!("/ui/title/{media}/{id}?check=1"),
                ] {
                    let resp = r.get_as(token, &path).await;
                    assert_eq!(resp.status(), StatusCode::OK, "{path}");
                    let body = body_text(resp).await;
                    assert!(!body.contains("Available now"), "{body}");
                    assert!(!body.contains("?check=1"), "{body}");
                }
                let path = format!("/ui/title/{media}/{id}/availability");
                let resp = r.get_as(token, &path).await;
                assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            }
        }
        let checks = AvailabilityChecks::new(CHECK_WAIT);
        assert_eq!(
            availability(
                &r.app,
                &r.app.config.get(),
                &checks,
                MediaType::Movie,
                1,
                WAIT
            )
            .await,
            None
        );
        assert_eq!(scraper.call_count(), 0);
    }

    /// The forms in `html`, each from its opening tag to its closing one.
    fn forms(html: &str) -> Vec<&str> {
        html.match_indices("<form")
            .map(|(at, _)| &html[at..at + html[at..].find("</form>").unwrap()])
            .collect()
    }

    /// The `<li>` of the "Who lists it" box whose line starts with `who`.
    fn why_item<'a>(body: &'a str, who: &str) -> &'a str {
        items(body, "why")
            .into_iter()
            .find(|li| li.contains(&format!(r#"<span class="line">{who}"#)))
            .unwrap_or_else(|| panic!("no line for {who} in {body}"))
    }

    // Notes ruling 7
    #[tokio::test]
    async fn a_non_admin_sees_no_control_for_another_users_entry_and_an_admin_sees_them() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let jo = person(store, "Jo", Role::User).await;
        let kim = person(store, "Kim", Role::User).await;
        let alex = person(store, "Alex", Role::Admin).await;
        let alex_token = session(store, &alex).await;
        let alpha = (MediaType::Movie, 1);
        known(store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        hold(store, MediaType::Movie, 1).await;
        listed(store, &r.sam, alpha.clone(), EntryOrigin::Ui, 10).await;
        listed(store, &jo, alpha.clone(), EntryOrigin::Ui, 10).await;
        store
            .apply_list_changes(
                vec![ListChange::SetKeep {
                    user_id: jo.id.clone(),
                    media_type: MediaType::Movie,
                    tmdb_id: 1,
                    keep: true,
                }],
                20,
            )
            .await
            .unwrap();
        let back = r#"name="back" value="/ui/title/m/1""#;
        let posts_for = |form: &str, user: &UserRecord| {
            form.contains(&format!(r#"name="user_id" value="{}""#, user.id))
                && form.contains(back)
                && form.contains(r#"name="media_type" value="m""#)
                && form.contains(r#"name="tmdb_id" value="1""#)
        };

        // Sam has the controls of his own entry only.
        let (_, body) = r.page("/ui/title/m/1").await;
        let mine = forms(why_item(&body, "On your list"));
        assert_eq!(mine.len(), 2, "{body}");
        assert!(
            mine[0].contains(r#"action="/ui/list/keep""#)
                && mine[0].contains(">Keep forever</button>")
        );
        assert!(mine[0].contains(r#"name="keep" value="1""#), "{}", mine[0]);
        assert!(
            mine[1].contains(r#"action="/ui/list/remove""#) && mine[1].contains(">Remove</button>")
        );
        assert!(mine.iter().all(|f| posts_for(f, &r.sam)), "{mine:?}");
        assert!(forms(why_item(&body, "On Jo's list")).is_empty(), "{body}");
        assert!(!body.contains(&jo.id), "{body}");
        assert!(!body.contains(&kim.id), "{body}");

        // Alex, an admin, has the controls of every entry and can add the title for Kim.
        let resp = r.get_as(&alex_token, "/ui/title/m/1").await;
        let body = body_text(resp).await;
        let sams = forms(why_item(&body, "On Sam's list"));
        assert_eq!(sams.len(), 2, "{body}");
        assert!(sams.iter().all(|f| posts_for(f, &r.sam)), "{sams:?}");
        let jos = forms(why_item(&body, "On Jo's list"));
        assert_eq!(jos.len(), 2, "{body}");
        assert!(
            jos[0].contains(">Stop keeping</button>")
                && jos[0].contains(r#"name="keep" value="0""#)
        );
        assert!(jos.iter().all(|f| posts_for(f, &jo)), "{jos:?}");
        let add_for = forms(&body)
            .into_iter()
            .find(|f| f.contains("<select"))
            .expect("the form that adds the title to another list");
        assert!(add_for.contains(r#"action="/ui/list/add""#), "{add_for}");
        assert!(add_for.contains(back), "{add_for}");
        assert!(add_for.contains(&format!(r#"<option value="{}">Kim</option>"#, kim.id)));
        for listing in [&r.sam, &jo, &alex] {
            assert!(
                !add_for.contains(&format!(r#"value="{}""#, listing.id)),
                "{add_for}"
            );
        }
        // Alex does not list it, so he can add it to his own list: the page's one filled button,
        // where the controls of the other lists are plain (finding 13).
        assert!(body.contains(">Add to my list</button>"), "{body}");
        assert_eq!(filled_buttons(&body), ["Add to my list"], "{body}");
        // Finding 6: both adds ask TMDB for the title first, so their forms carry the words their
        // buttons show while they wait; the forms that keep or remove wait on nothing. The admin's
        // "Show the releases", which reads TMDB and searches, waits too.
        let words = busy_words(&body);
        assert_eq!(
            words.iter().filter(|(a, _)| a == "/ui/list/add").count(),
            2,
            "{words:?}"
        );
        for (action, said) in words {
            let want = match action.as_str() {
                "/ui/list/add" => Some("Adding…".to_string()),
                "/ui/title/m/1#releases" => Some("Searching…".to_string()),
                _ => None,
            };
            assert_eq!(said, want, "{action}");
        }

        // The form Alex is shown removes Jo's entry.
        let resp =
            r.ui.handle(signed(
                post(
                    "/ui/list/remove",
                    &format!(
                        "media_type=m&tmdb_id=1&user_id={}&back=/ui/title/m/1",
                        jo.id
                    ),
                ),
                &alex_token,
            ))
            .await;
        assert_eq!(
            location(&resp),
            format!("/ui/title/m/1?did=removed&title=m.1&user={}", jo.id)
        );
        assert!(store
            .all_list_entries()
            .await
            .iter()
            .all(|e| e.user_id != jo.id));
    }

    #[tokio::test]
    async fn a_title_not_in_the_library_links_to_its_check_and_check_1_shows_the_answer() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"data-availability="/ui/title/m/1/availability""#),
            "{body}"
        );
        assert!(body.contains(r#"href="/ui/title/m/1?check=1""#), "{body}");
        assert!(body.contains(">Add to my list</button>"), "{body}");
        assert!(body.contains("Not in the library"), "{body}");
        assert!(!body.contains("What the library holds"), "{body}");
        assert_eq!(scraper.call_count(), 0, "the page itself checks nothing");
        reads_as_a_page_should(&body);

        let (status, body) = r.page("/ui/title/m/1?check=1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"<p class="availability">Available now, up to 4K Remux</p>"#),
            "{body}"
        );
        assert!(!body.contains("data-availability"), "{body}");
        assert_eq!(scraper.call_count(), 1);
        reads_as_a_page_should(&body);
    }

    // ── the fragment route ────────────────────────────────────────────────────

    /// A scraper whose every scrape fails.
    struct FailingScraper;

    #[async_trait]
    impl Scraper for FailingScraper {
        async fn find(
            &self,
            _imdb_id: &str,
            _kind: MediaKind,
            _season: Option<u32>,
            _episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, AppError> {
            Err(AppError::Upstream("the addon is down".into()))
        }
    }

    /// A title to check, the IMDB id its record holds, and the scraper the check meets.
    struct Case {
        scraper: Arc<dyn Scraper>,
        title: (MediaType, u64),
        imdb: Option<&'static str>,
    }

    fn scraping(candidates: Vec<RawCandidate>) -> Arc<dyn Scraper> {
        Arc::new(MockScraper {
            candidates,
            ..Default::default()
        })
    }

    fn two_candidates_best_2160_remux() -> Case {
        Case {
            scraper: scraping(vec![
                candidate("a1080", "Alpha.2010.1080p.WEB-DL.x265", "1080p"),
                remux_2160(),
            ]),
            title: (MediaType::Movie, 1),
            imdb: Some("tt0000001"),
        }
    }

    fn show_with_one_candidate_1080_web() -> Case {
        Case {
            scraper: scraping(vec![candidate(
                "b1080",
                "Bravo.S01E01.1080p.WEB-DL.x265",
                "1080p",
            )]),
            title: (MediaType::Show, 2),
            imdb: Some("tt0000002"),
        }
    }

    fn no_candidates() -> Case {
        Case {
            scraper: scraping(Vec::new()),
            title: (MediaType::Movie, 1),
            imdb: Some("tt0000001"),
        }
    }

    /// Movie 3: its record has no IMDB id, and TMDB has none either.
    fn title_without_an_imdb_id() -> Case {
        Case {
            scraper: scraping(vec![remux_2160()]),
            title: (MediaType::Movie, 3),
            imdb: None,
        }
    }

    fn scraper_that_fails() -> Case {
        Case {
            scraper: Arc::new(FailingScraper),
            title: (MediaType::Movie, 1),
            imdb: Some("tt0000001"),
        }
    }

    /// The sentence the fragment route answers for `case`. The answer must be one element holding
    /// one sentence of plain text.
    async fn text_for(case: Case) -> String {
        let r = rig(case.scraper).await;
        known(
            &r.store,
            case.title.0.clone(),
            case.title.1,
            "Title",
            case.imdb,
        )
        .await;
        let path = format!("{}/availability", title_path(&case.title));
        let resp = r.get_as(&r.token, &path).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert_eq!(resp.headers()["content-type"], "text/html; charset=utf-8");
        let body = body_text(resp).await;
        let text = body
            .strip_prefix(r#"<p class="availability">"#)
            .and_then(|rest| rest.strip_suffix("</p>"))
            .unwrap_or_else(|| panic!("not one element: {body}"));
        assert!(!text.contains(['<', '>', '&', '"']), "{body}");
        text.to_string()
    }

    #[tokio::test]
    async fn the_availability_fragment_texts() {
        assert_eq!(
            text_for(two_candidates_best_2160_remux()).await,
            "Available now, up to 4K Remux"
        );
        assert_eq!(
            text_for(show_with_one_candidate_1080_web()).await,
            "Available now, up to 1080p WEB"
        );
        assert_eq!(text_for(no_candidates()).await, "Nothing available yet");
        assert_eq!(
            text_for(title_without_an_imdb_id()).await,
            "This title cannot be fetched: its details are incomplete"
        );
        assert_eq!(
            text_for(scraper_that_fails()).await,
            "Could not check just now"
        );
    }

    // Notes, "Tests the brief does not list"
    #[tokio::test]
    async fn the_fragment_route_for_a_title_in_the_library_answers_404_and_makes_no_scrape() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        hold(&r.store, MediaType::Movie, 1).await;
        let resp = r.get_as(&r.token, "/ui/title/m/1/availability").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(resp.headers().contains_key("content-security-policy"));
        let body = body_text(resp).await;
        assert!(!body.contains("Available now"), "{body}");
        assert_eq!(scraper.call_count(), 0);
        // A title the library does not hold is checked.
        known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
        let resp = r.get_as(&r.token, "/ui/title/s/2/availability").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(scraper.asked(), vec!["tt0000002"]);
    }

    // Notes, "Tests the brief does not list"
    #[tokio::test]
    async fn the_fragment_route_with_no_session_answers_as_other_ui_gets_do() {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_2160()],
            ..Default::default()
        });
        let r = rig(scraper.clone()).await;
        known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
        for (path, next) in [
            (
                "/ui/title/m/1/availability",
                "/ui/signin?next=%2Fui%2Ftitle%2Fm%2F1%2Favailability",
            ),
            (
                "/ui/title/m/1?check=1",
                "/ui/signin?next=%2Fui%2Ftitle%2Fm%2F1%3Fcheck%3D1",
            ),
        ] {
            let resp = r.ui.handle(get(path)).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
            assert_eq!(location(&resp), next);
            assert!(resp.headers().contains_key("content-security-policy"));
        }
        assert_eq!(scraper.call_count(), 0);
    }

    // Notes ruling 3
    // The owner allowed DOMParser for the search as the person types on 15 December 2026: it
    // reads the service's own answer to a search, once, inside that block alone.
    #[test]
    fn the_script_puts_what_is_available_in_as_text_and_parses_markup_only_in_the_live_search() {
        let js = crate::ui::APP_JS;
        assert!(js.contains("[data-availability]"), "{js}");
        assert!(js.contains("textContent"), "{js}");
        for markup in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "createContextualFragment",
            "document.write",
        ] {
            assert!(!js.contains(markup), "{markup}");
        }
        let begins = "// Search as the person types (begins).";
        let ends = "// Search as the person types (ends).";
        assert_eq!(js.matches(begins).count(), 1, "{js}");
        assert_eq!(js.matches(ends).count(), 1, "{js}");
        let (before, rest) = js.split_once(begins).unwrap();
        let (live, after) = rest.split_once(ends).expect("the end mark after the start");
        assert_eq!(js.matches("DOMParser").count(), 1, "{js}");
        assert_eq!(live.matches("DOMParser").count(), 1, "{live}");
        assert!(!before.contains("DOMParser") && !after.contains("DOMParser"));
    }

    /// The search as the person types asks only for the form's own address, on the page's own
    /// origin, sends the session's cookie and takes a redirect (to sign-in, once a session has
    /// ended) for a failure, not an answer.
    #[test]
    fn the_live_search_asks_only_the_forms_own_address_on_this_origin() {
        // The live block alone, so that another fetch of the script cannot stand in for it.
        let (_, rest) = crate::ui::APP_JS
            .split_once("// Search as the person types (begins).")
            .unwrap();
        let (live, _) = rest
            .split_once("// Search as the person types (ends).")
            .unwrap();
        assert!(
            live.contains(r#"new URL(form.getAttribute("action"), location.href)"#),
            "{live}"
        );
        assert!(
            live.contains("new URL(address).origin !== location.origin"),
            "{live}"
        );
        assert_eq!(live.matches("fetch(").count(), 1, "{live}");
        assert!(
            live.contains(
                r#"fetch(address, { credentials: "same-origin", redirect: "error", signal: request.signal })"#
            ),
            "{live}"
        );
    }

    /// The script takes an image for one that failed before it ran only when it is `complete`, has
    /// a source and has no width. A lazy poster the page has not asked for yet is not `complete` in
    /// Chromium, Firefox or WebKit, so it is never taken for one that failed; Chromium and Firefox
    /// give it no current source, WebKit one.
    #[test]
    fn the_script_hides_only_a_poster_that_tried_to_load_and_failed() {
        let js = crate::ui::APP_JS;
        assert!(
            js.contains("image.complete && image.currentSrc && image.naturalWidth === 0"),
            "{js}"
        );
        assert!(
            !js.contains("image.complete && image.naturalWidth === 0"),
            "{js}"
        );
    }

    // Notes ruling 10
    #[tokio::test]
    async fn a_title_an_overview_and_a_name_like_markup_are_escaped() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let rec = TitleRecord {
            title: "<script>alert(1)</script>".into(),
            year: Some("<b>2010</b>".into()),
            status: None,
            overview: "<img src=x onerror=alert(2)>".into(),
            poster_path: Some("/../x.jpg".into()),
            imdb_id: Some("tt0000001".into()),
            episode_count: None,
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        };
        r.store.put_title(MediaType::Movie, 1, rec).await.unwrap();
        let jo = person(&r.store, "<i>Jo</i>", Role::User).await;
        listed(&r.store, &jo, (MediaType::Movie, 1), EntryOrigin::Ui, 10).await;
        let (status, body) = r.page("/ui/title/m/1").await;
        assert_eq!(status, StatusCode::OK);
        for raw in [
            "<script>alert",
            "<b>2010",
            "<img src=x",
            "<i>Jo",
            "../x.jpg",
        ] {
            assert!(!body.contains(raw), "{raw} in {body}");
        }
        assert!(
            body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{body}"
        );
        assert!(
            body.contains("On &lt;i&gt;Jo&lt;/i&gt;'s list since"),
            "{body}"
        );
    }

    // ── fix round 1 ──────────────────────────────────────────────────────────

    /// `user`'s entry for movie `id`, added at 10, leaves at `at`, finished or removed.
    async fn left_at(store: &Store, user: &UserRecord, id: u64, reason: LeftReason, at: u64) {
        let change = match reason {
            LeftReason::Finished => ListChange::RemoveFinished {
                user_id: user.id.clone(),
                media_type: MediaType::Movie,
                tmdb_id: id,
                added_at: 10,
                counts_from: None,
            },
            LeftReason::Removed => ListChange::Remove {
                user_id: user.id.clone(),
                media_type: MediaType::Movie,
                tmdb_id: id,
                reason: LeftReason::Removed,
            },
        };
        store.apply_list_changes(vec![change], at).await.unwrap();
    }

    // Fix round 1, finding 2
    #[tokio::test]
    async fn who_added_a_title_and_whose_entry_left_is_said_in_the_readers_terms() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let jo = person(store, "Jo", Role::User).await;
        let kim = person(store, "Kim", Role::User).await;
        let d = short_date(10);
        // Each line gives its date once, and how the entry came ends the sentence that gives it.
        let origins = [
            (1, EntryOrigin::Ui, "added here", "added here"),
            (
                2,
                EntryOrigin::StartedWatching,
                "added when you started watching it",
                "added when they started watching it",
            ),
            (
                4,
                EntryOrigin::Setup,
                "added when DMM was set up",
                "added when DMM was set up",
            ),
            (
                5,
                EntryOrigin::DirectAdd,
                "because it was added at the debrid service",
                "because it was added at the debrid service",
            ),
        ];
        for (id, origin, yours, theirs) in origins {
            known(store, MediaType::Movie, id, "Title", Some("tt0000001")).await;
            listed(store, &r.sam, (MediaType::Movie, id), origin, 10).await;
            listed(store, &jo, (MediaType::Movie, id), origin, 10).await;
            let (_, body) = r.page(&format!("/ui/title/m/{id}")).await;
            assert_eq!(
                why_lines(&body),
                vec![
                    format!("On your list since {d}, {yours}."),
                    format!("On Jo's list since {d}, {theirs}. Not started."),
                ],
                "{origin:?}"
            );
            reads_as_a_page_should(&body);
        }

        // The viewer's entry that left, and another user's. Kim still lists both titles.
        let now = crate::now_unix_secs();
        let (yesterday, before) = (short_date(now - DAY), short_date(now - 2 * DAY));
        for (id, sams, jos) in [
            (6, LeftReason::Finished, LeftReason::Removed),
            (7, LeftReason::Removed, LeftReason::Finished),
        ] {
            known(store, MediaType::Movie, id, "Title", Some("tt0000001")).await;
            for user in [&r.sam, &jo, &kim] {
                listed(store, user, (MediaType::Movie, id), EntryOrigin::Ui, 10).await;
            }
            left_at(store, &r.sam, id, sams, now - DAY).await;
            left_at(store, &jo, id, jos, now - 2 * DAY).await;
        }
        let kims = format!("On Kim's list since {d}, added here. Not started.");
        let (_, body) = r.page("/ui/title/m/6").await;
        assert_eq!(
            why_lines(&body),
            vec![
                kims.clone(),
                format!("You finished it on {yesterday}, so it left your list."),
                format!("Jo removed it on {before}."),
            ]
        );
        let (_, body) = r.page("/ui/title/m/7").await;
        assert_eq!(
            why_lines(&body),
            vec![
                kims,
                format!("You removed it on {yesterday}."),
                format!("Jo finished it on {before}, so it left their list."),
            ]
        );
    }

    /// A show's status from TMDB stands after "Show", on the line under the name, and nothing
    /// follows the year in the heading.
    #[tokio::test]
    async fn a_show_says_after_its_kind_whether_it_has_ended() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let record = |status: Option<ShowStatus>| TitleRecord {
            title: "Bravo".into(),
            year: Some("2011".into()),
            status,
            overview: String::new(),
            poster_path: None,
            imdb_id: Some("tt0000002".into()),
            episode_count: Some(10),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        let heading = r#"<h1>Bravo <span class="year">(2011)</span></h1>"#;
        for (id, status, kind) in [
            (2, Some(ShowStatus::Ended), "Show (ended)"),
            (4, Some(ShowStatus::Returning), "Show (still running)"),
            (6, Some(ShowStatus::Other), "Show"),
            (8, None, "Show"),
        ] {
            r.store
                .put_title(MediaType::Show, id, record(status))
                .await
                .unwrap();
            let (status_code, body) = r.page(&format!("/ui/title/s/{id}")).await;
            assert_eq!(status_code, StatusCode::OK);
            assert!(body.contains(heading), "{kind}: {body}");
            assert!(
                body.contains(&format!(r#"<p class="kind">{kind}</p>"#)),
                "{kind}: {body}"
            );
        }
        // A movie says only that it is one, whatever its record holds.
        r.store
            .put_title(MediaType::Movie, 2, record(Some(ShowStatus::Ended)))
            .await
            .unwrap();
        let (_, body) = r.page("/ui/title/m/2").await;
        assert!(body.contains(heading), "{body}");
        assert!(body.contains(r#"<p class="kind">Film</p>"#), "{body}");
        reads_as_a_page_should(&body);
    }

    /// A film in a TMDB collection says which under its kind, in a line that leads to the
    /// collection's page. The wording test gives the page leave to say the collection's name and
    /// nothing more.
    #[tokio::test]
    async fn a_films_page_names_its_collection() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let record = |collection: Option<&str>| TitleRecord {
            title: "Alpha".into(),
            imdb_id: Some("tt0000002".into()),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            collection: collection.map(|name| crate::tmdb_client::CollectionRef {
                id: 1729197,
                name: name.into(),
            }),
            ..Default::default()
        };
        for (id, name, drawn) in [
            (2, "The Cairo Trilogy", "The Cairo Trilogy"),
            (
                3,
                "Love & <b>War</b> Collection",
                "Love &amp; &lt;b&gt;War&lt;/b&gt; Collection",
            ),
        ] {
            r.store
                .put_title(MediaType::Movie, id, record(Some(name)))
                .await
                .unwrap();
            let (_, body) = r.page(&format!("/ui/title/m/{id}")).await;
            let line = format!(
                r#"<p class="kind">Film</p><p class="part-of">Part of <a href="/ui/collection/1729197">{drawn}</a></p>"#
            );
            assert!(body.contains(&line), "{line}: {body}");
            crate::ui::html::wording::assert_wording_naming(&body, &[name]);
        }
        for media_type in [MediaType::Movie, MediaType::Show] {
            let path = crate::ui::html::title_path(&(media_type.clone(), 4));
            r.store
                .put_title(media_type, 4, record(None))
                .await
                .unwrap();
            let (_, body) = r.page(&path).await;
            assert!(!body.contains("Part of"), "{path}: {body}");
        }
    }

    /// A show TMDB lists 14 regular episodes of, 8 of them aired, as the owner reported. A viewer
    /// who has watched those 8 reads "8 of 8 watched" once the page has fetched again the record
    /// the build before the aired count stored.
    #[tokio::test]
    async fn a_shows_page_counts_the_watched_episodes_out_of_those_that_have_aired() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let show = (MediaType::Show, 108545);
        let stored_before = TitleRecord {
            title: "Charlie".into(),
            status: Some(ShowStatus::Returning),
            episode_count: Some(14),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION - 1,
            ..Default::default()
        };
        r.store
            .put_title(MediaType::Show, 108545, stored_before)
            .await
            .unwrap();
        listed(&r.store, &r.sam, show.clone(), EntryOrigin::Ui, 10).await;
        let season_1 = (1..=8)
            .map(|episode| WatchUpdate {
                media_type: MediaType::Show,
                tmdb_id: 108545,
                item: ItemWatch {
                    season: 1,
                    episode,
                    played: true,
                    position_secs: 0,
                    last_played_at: Some(1_000),
                },
            })
            .collect();
        r.store
            .merge_watch(r.sam.id.clone(), season_1)
            .await
            .unwrap();

        let (status, body) = r.page("/ui/title/s/108545").await;

        assert_eq!(status, StatusCode::OK);
        let d10 = short_date(10);
        assert!(
            body.contains(r#"<p class="progress">8 of 8 watched</p>"#),
            "{body}"
        );
        assert_eq!(
            why_lines(&body),
            vec![format!("On your list since {d10}, added here.")]
        );
    }

    /// Under the line that says what kind of title it is, the page says how far the viewer has
    /// got, as a card says it, when they list the title or have watched any of it, and has no such
    /// line when they have done neither. "Who lists it" gives the viewer's own entry without it
    /// and every other lister's with theirs (finding 18).
    #[tokio::test]
    async fn the_page_says_under_its_kind_how_far_the_viewer_has_got() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let jo = person(store, "Jo", Role::User).await;
        let d10 = short_date(10);
        // A running show Sam and Jo list: Sam has watched 4 of its 10 aired episodes, Jo none.
        let show = TitleRecord {
            title: "Bravo".into(),
            status: Some(ShowStatus::Returning),
            episode_count: Some(12),
            aired_episode_count: Some(10),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        store.put_title(MediaType::Show, 2, show).await.unwrap();
        listed(store, &r.sam, (MediaType::Show, 2), EntryOrigin::Ui, 10).await;
        listed(store, &jo, (MediaType::Show, 2), EntryOrigin::Ui, 10).await;
        let four = [(1, 1), (1, 2), (1, 3), (1, 4)];
        played(store, &r.sam, MediaType::Show, 2, &four, 1_000).await;
        let (_, body) = r.page("/ui/title/s/2").await;
        assert!(
            body.contains(
                r#"<p class="kind">Show (still running)</p><p class="progress">4 of 10 watched</p>"#
            ),
            "{body}"
        );
        assert_eq!(
            why_lines(&body),
            vec![
                format!("On your list since {d10}, added here."),
                format!("On Jo's list since {d10}, added here. Not started."),
            ]
        );
        reads_as_a_page_should(&body);

        // A film Sam lists, in each state: not started, partway through, and watched.
        for id in [4, 5, 6] {
            known(store, MediaType::Movie, id, "Film", Some("tt0000001")).await;
            listed(store, &r.sam, (MediaType::Movie, id), EntryOrigin::Ui, 10).await;
        }
        partway(store, &r.sam, 5).await;
        played(store, &r.sam, MediaType::Movie, 6, &[(0, 0)], 1_000).await;
        for (id, state) in [(4, "Not started"), (5, "Partway through"), (6, "Watched")] {
            let (_, body) = r.page(&format!("/ui/title/m/{id}")).await;
            assert!(
                body.contains(&format!(
                    r#"<p class="kind">Film</p><p class="progress">{state}</p>"#
                )),
                "{state}: {body}"
            );
            assert_eq!(body.matches(r#"class="progress""#).count(), 1, "{body}");
        }

        // A film Sam does not list but has started: the line says how far Sam got.
        known(store, MediaType::Movie, 7, "Film", Some("tt0000001")).await;
        listed(store, &jo, (MediaType::Movie, 7), EntryOrigin::Ui, 10).await;
        partway(store, &r.sam, 7).await;
        let (_, body) = r.page("/ui/title/m/7").await;
        assert!(
            body.contains(r#"<p class="kind">Film</p><p class="progress">Partway through</p>"#),
            "{body}"
        );
        // A film Sam neither lists nor has watched has no such line, though Jo, who lists it, has
        // watched it.
        known(store, MediaType::Movie, 8, "Film", Some("tt0000001")).await;
        listed(store, &jo, (MediaType::Movie, 8), EntryOrigin::Ui, 10).await;
        played(store, &jo, MediaType::Movie, 8, &[(0, 0)], 1_000).await;
        let (_, body) = r.page("/ui/title/m/8").await;
        assert!(!body.contains(r#"class="progress""#), "{body}");
        assert_eq!(
            why_lines(&body),
            vec![format!("On Jo's list since {d10}, added here. Watched.")]
        );
        reads_as_a_page_should(&body);
    }

    /// A show Sam stopped partway through its first episode, and does not list, has Sam's line:
    /// Sam has watched some of it (finding P-I1 of round 1). When Sam's watch state cannot be
    /// read, the page leaves Sam's line out rather than say "Not started" (finding P-M2).
    #[tokio::test]
    async fn the_viewers_line_says_a_paused_episode_and_nothing_when_the_state_is_unread() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let show = TitleRecord {
            title: "Bravo".into(),
            status: Some(ShowStatus::Returning),
            episode_count: Some(8),
            aired_episode_count: Some(8),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        store.put_title(MediaType::Show, 2, show).await.unwrap();
        let paused = WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: 2,
            item: ItemWatch {
                season: 1,
                episode: 1,
                played: false,
                position_secs: 600,
                last_played_at: Some(1_000),
            },
        };
        store
            .merge_watch(r.sam.id.clone(), vec![paused])
            .await
            .unwrap();
        let (_, body) = r.page("/ui/title/s/2").await;
        assert!(
            body.contains(
                r#"<p class="kind">Show (still running)</p><p class="progress">Partway through S01E01</p>"#
            ),
            "{body}"
        );
        reads_as_a_page_should(&body);

        // Listed, and with Sam's watch state unreadable: no line for Sam, and the entry's own.
        listed(store, &r.sam, (MediaType::Show, 2), EntryOrigin::Ui, 10).await;
        store.put_raw_watch_row(&r.sam.id, MediaType::Movie, 9, b"from a later build");
        let (status, body) = r.page("/ui/title/s/2").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains(r#"class="progress""#), "{body}");
        assert_eq!(
            why_lines(&body),
            vec![format!(
                "On your list since {}, added here.",
                short_date(10)
            )]
        );
        reads_as_a_page_should(&body);
    }

    /// Another lister's line under "Who lists it" says how far they have got in the words of the
    /// progress line, so a show Jo stopped partway through its first episode, with none finished,
    /// names the episode, as the progress line has since round 1 of task 9 (W-M2), where it said
    /// "Partway through an episode".
    #[tokio::test]
    async fn another_listers_line_names_the_episode_they_stopped_in() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let store = &r.store;
        let jo = person(store, "Jo", Role::User).await;
        let show = TitleRecord {
            title: "Bravo".into(),
            status: Some(ShowStatus::Returning),
            episode_count: Some(8),
            aired_episode_count: Some(8),
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        store.put_title(MediaType::Show, 2, show).await.unwrap();
        listed(store, &jo, (MediaType::Show, 2), EntryOrigin::Ui, 10).await;
        let paused = WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: 2,
            item: ItemWatch {
                season: 1,
                episode: 1,
                played: false,
                position_secs: 600,
                last_played_at: Some(1_000),
            },
        };
        store
            .merge_watch(jo.id.clone(), vec![paused])
            .await
            .unwrap();
        let (status, body) = r.page("/ui/title/s/2").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            why_lines(&body),
            vec![format!(
                "On Jo's list since {}, added here. Partway through S01E01.",
                short_date(10)
            )]
        );
        reads_as_a_page_should(&body);
    }

    /// A show's next episode stands under its kind while its day has not passed, and a movie
    /// never has the line.
    #[tokio::test]
    async fn a_show_says_when_its_next_episode_airs() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let now = crate::now_unix_secs();
        let day = |offset_days: i64| {
            chrono::DateTime::from_timestamp(now as i64 + offset_days * 86_400, 0).unwrap()
        };
        let record = |air: Option<chrono::DateTime<chrono::Utc>>| TitleRecord {
            title: "Bravo".into(),
            status: Some(ShowStatus::Returning),
            fetched_at: now,
            next_episode: air.map(|air| crate::tmdb_client::NextEpisode {
                season: 1,
                episode: 5,
                air_date: air.format("%Y-%m-%d").to_string(),
            }),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        let line = |text: &str| format!(r#"<p class="next-episode">{text}</p>"#);
        let later = day(3);
        for (id, air, says) in [
            (
                2,
                Some(later),
                Some(format!("S01E05 airs on {}", later.format("%-d %b %Y"))),
            ),
            (4, Some(day(0)), Some("S01E05 airs today".to_string())),
            (6, Some(day(-1)), None),
            (8, None, None),
        ] {
            r.store
                .put_title(MediaType::Show, id, record(air))
                .await
                .unwrap();
            let (_, body) = r.page(&format!("/ui/title/s/{id}")).await;
            match says {
                Some(text) => assert!(body.contains(&line(&text)), "{text}: {body}"),
                None => assert!(!body.contains("next-episode"), "{id}: {body}"),
            }
        }
        r.store
            .put_title(MediaType::Movie, 2, record(Some(later)))
            .await
            .unwrap();
        let (_, body) = r.page("/ui/title/m/2").await;
        assert!(!body.contains("next-episode"), "{body}");
    }

    /// The record a page would hold for a TMDB answer of a show, fetched by this build just now.
    fn record_from(answer: serde_json::Value) -> TitleRecord {
        let card = crate::tmdb_client::parse_title_card(&answer, MediaType::Show);
        TitleRecord {
            title: card.title,
            status: card.status,
            episode_count: card.episode_count,
            aired_episode_count: card.aired_episode_count,
            next_episode: card.next_episode,
            last_season: card.last_season,
            fetched_at: crate::now_unix_secs(),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        }
    }

    /// The record of a running show (TMDB's "Returning Series"), as [`answer`] gives it.
    fn running(
        seasons: &[(u32, u32)],
        last: Option<(u32, u32)>,
        next: Option<(u32, u32, &str)>,
    ) -> TitleRecord {
        record_from(answer("Returning Series", seasons, last, next))
    }

    /// A show's TMDB answer with `status`, its `seasons` as (number, episode count), its last
    /// episode to air and its next one with a date, each as (season, episode) or none.
    fn answer(
        status: &str,
        seasons: &[(u32, u32)],
        last: Option<(u32, u32)>,
        next: Option<(u32, u32, &str)>,
    ) -> serde_json::Value {
        let seasons: Vec<_> = seasons
            .iter()
            .map(|(n, count)| serde_json::json!({"season_number":n,"episode_count":count}))
            .collect();
        let last = last.map(|(s, e)| serde_json::json!({"season_number":s,"episode_number":e}));
        let next = next.map(
            |(s, e, air)| serde_json::json!({"season_number":s,"episode_number":e,"air_date":air}),
        );
        serde_json::json!({"name":"Show","status":status,"seasons":seasons,
            "last_episode_to_air":last,"next_episode_to_air":next})
    }

    /// Midday UTC on a day.
    fn midday(y: i32, m: u32, d: u32) -> u64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp() as u64
    }

    /// The line under a running show's name says which season is coming and when, once the last
    /// one has finished; the next-episode line under it is left out when the first already names
    /// the day. A season under way, and a record that cannot tell, read "Show (still running)".
    #[test]
    fn the_line_under_a_running_shows_name_says_which_season_is_coming() {
        let nov_30 = midday(2026, 11, 30);
        let lines = |rec: &TitleRecord, now: u64| kind_lines(&MediaType::Show, Some(rec), now);
        let still = "Show (still running)".to_string();

        // TMDB's tv 108545: season 1 of 8 aired, season 2 first airs on 14 January 2027.
        let tv_108545 = running(&[(1, 8), (2, 6)], Some((1, 8)), Some((2, 1, "2027-01-14")));
        assert_eq!(
            lines(&tv_108545, nov_30),
            ("Show (season 2 coming on 14 Jan 2027)".to_string(), None)
        );
        assert_eq!(
            lines(&tv_108545, midday(2027, 1, 14)),
            ("Show (season 2 starts today)".to_string(), None)
        );
        // TMDB's tv 118642: season 1 of 8 aired, season 2 listed with no episode or date.
        let tv_118642 = running(&[(1, 8), (2, 0)], Some((1, 8)), None);
        assert_eq!(
            lines(&tv_118642, nov_30),
            ("Show (season 2 coming soon)".to_string(), None)
        );
        // A season under way, with its next episode dated, and with none known.
        assert_eq!(
            lines(
                &running(
                    &[(1, 10), (2, 10)],
                    Some((2, 4)),
                    Some((2, 5, "2026-12-03"))
                ),
                nov_30
            ),
            (still.clone(), Some("S02E05 airs on 3 Dec 2026".to_string()))
        );
        assert_eq!(
            lines(&running(&[(1, 10)], Some((1, 3)), None), nov_30),
            (still.clone(), None)
        );
        // A next episode whose day has passed: the first of a later season means that season has
        // started; one of the season under way is none.
        assert_eq!(
            lines(
                &running(&[(1, 8), (2, 6)], Some((1, 8)), Some((2, 1, "2026-11-29"))),
                nov_30
            ),
            (still.clone(), None)
        );
        assert_eq!(
            lines(
                &running(&[(1, 10)], Some((1, 3)), Some((1, 4, "2026-11-29"))),
                nov_30
            ),
            (still.clone(), None)
        );
        // The next season is "coming soon" only when TMDB lists it: a season whose four listed
        // episodes have all aired may simply have more to be announced.
        assert_eq!(
            lines(&running(&[(1, 4)], Some((1, 4)), None), nov_30),
            (still.clone(), None)
        );
        assert_eq!(
            lines(&running(&[(1, 4), (2, 0)], Some((1, 4)), None), nov_30),
            ("Show (season 2 coming soon)".to_string(), None)
        );
        // Nothing aired, and no season listed: nothing says one is coming.
        assert_eq!(
            lines(&running(&[], None, None), nov_30),
            (still.clone(), None)
        );
        // Nothing aired: season 1, on its first episode's day or soon.
        assert_eq!(
            lines(
                &running(&[(1, 8)], None, Some((1, 1, "2027-02-01"))),
                nov_30
            ),
            ("Show (season 1 coming on 1 Feb 2027)".to_string(), None)
        );
        assert_eq!(
            lines(&running(&[(1, 8)], None, None), nov_30),
            ("Show (season 1 coming soon)".to_string(), None)
        );
        // A record that cannot tell: one written before the last season was stored, and one
        // whose last episode TMDB gave without an episode number.
        let before = TitleRecord {
            last_season: None,
            details_version: crate::titles::TITLE_DETAILS_VERSION - 1,
            ..tv_108545.clone()
        };
        assert_eq!(
            lines(&before, nov_30),
            (
                still.clone(),
                Some("S02E01 airs on 14 Jan 2027".to_string())
            )
        );
        let mut unread = answer("Returning Series", &[(1, 8), (2, 6)], None, None);
        unread["last_episode_to_air"] = serde_json::json!({"season_number":1});
        assert_eq!(lines(&record_from(unread), nov_30), (still.clone(), None));
        // An ended show, one with another status or none, and a movie read as before.
        let ended = record_from(answer(
            "Ended",
            &[(1, 8), (2, 6)],
            Some((1, 8)),
            Some((2, 1, "2027-01-14")),
        ));
        assert_eq!(
            lines(&ended, nov_30),
            (
                "Show (ended)".to_string(),
                Some("S02E01 airs on 14 Jan 2027".to_string())
            )
        );
        let planned = record_from(answer("Planned", &[(1, 8)], None, None));
        assert_eq!(lines(&planned, nov_30), ("Show".to_string(), None));
        let no_status = TitleRecord {
            status: None,
            ..tv_118642.clone()
        };
        assert_eq!(lines(&no_status, nov_30), ("Show".to_string(), None));
        assert_eq!(
            kind_lines(&MediaType::Movie, Some(&tv_108545), nov_30),
            ("Film".to_string(), None)
        );
        assert_eq!(
            kind_lines(&MediaType::Show, None, nov_30),
            ("Show".to_string(), None)
        );
    }

    /// On the page: a season about to start is named with its day in the line under the name,
    /// with no next-episode line; one with no date is "coming soon"; a season under way keeps
    /// "Show (still running)" and the next-episode line; and so does a record stored before the
    /// last season, when TMDB cannot give a newer one.
    #[tokio::test]
    async fn a_running_shows_page_says_which_season_is_coming_and_when() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let now = crate::now_unix_secs();
        let day = |offset_days: i64| {
            chrono::DateTime::from_timestamp(now as i64 + offset_days * 86_400, 0).unwrap()
        };
        let later = day(45);
        let ymd = |at: chrono::DateTime<chrono::Utc>| at.format("%Y-%m-%d").to_string();
        let soon = running(&[(1, 8), (2, 6)], Some((1, 8)), Some((2, 1, &ymd(later))));
        let today = running(&[(1, 8), (2, 6)], Some((1, 8)), Some((2, 1, &ymd(day(0)))));
        let undated = running(&[(1, 8), (2, 0)], Some((1, 8)), None);
        let under_way = running(&[(1, 10), (2, 10)], Some((2, 4)), Some((2, 5, &ymd(later))));
        // TMDB has no answer for show 28 (the fake answers 404), so the page keeps the record.
        let before = TitleRecord {
            last_season: None,
            details_version: crate::titles::TITLE_DETAILS_VERSION - 1,
            ..soon.clone()
        };
        let later_text = later.format("%-d %b %Y");
        let next_line = |text: String| format!(r#"<p class="next-episode">{text}</p>"#);
        for (id, record, kind, next) in [
            (
                20,
                soon,
                format!("Show (season 2 coming on {later_text})"),
                None,
            ),
            (22, today, "Show (season 2 starts today)".to_string(), None),
            (24, undated, "Show (season 2 coming soon)".to_string(), None),
            (
                26,
                under_way,
                "Show (still running)".to_string(),
                Some(next_line(format!("S02E05 airs on {later_text}"))),
            ),
            (
                28,
                before,
                "Show (still running)".to_string(),
                Some(next_line(format!("S02E01 airs on {later_text}"))),
            ),
        ] {
            r.store
                .put_title(MediaType::Show, id, record)
                .await
                .unwrap();
            let (status, body) = r.page(&format!("/ui/title/s/{id}")).await;
            assert_eq!(status, StatusCode::OK, "{id}");
            assert!(
                body.contains(&format!(r#"<p class="kind">{kind}</p>"#)),
                "{id}: {kind} in {body}"
            );
            match next {
                Some(line) => assert!(body.contains(&line), "{id}: {line} in {body}"),
                None => assert!(!body.contains("next-episode"), "{id}: {body}"),
            }
        }
    }

    /// A title with a trailer links to it on YouTube, in a new tab that learns nothing of this
    /// page. A stored key that is no YouTube id is never put in the link.
    #[tokio::test]
    async fn a_title_links_to_its_trailer_on_youtube() {
        let r = rig(Arc::new(MockScraper::default())).await;
        let record = |key: Option<&str>| TitleRecord {
            title: "Alpha".into(),
            fetched_at: crate::now_unix_secs(),
            trailer_key: key.map(str::to_string),
            details_version: crate::titles::TITLE_DETAILS_VERSION,
            ..Default::default()
        };
        r.store
            .put_title(MediaType::Movie, 2, record(Some("abcDEF_-123")))
            .await
            .unwrap();
        let (_, body) = r.page("/ui/title/m/2").await;
        assert!(
            body.contains(
                r#"<p class="trailer"><a href="https://www.youtube.com/watch?v=abcDEF_-123" target="_blank" rel="noopener noreferrer">Trailer on YouTube</a></p>"#
            ),
            "{body}"
        );
        for (id, key) in [(4, None), (6, Some("a&b=c")), (8, Some(""))] {
            r.store
                .put_title(MediaType::Movie, id, record(key))
                .await
                .unwrap();
            let (_, body) = r.page(&format!("/ui/title/m/{id}")).await;
            assert!(!body.contains("youtube"), "{key:?}: {body}");
            assert!(!body.contains(r#"class="trailer""#), "{key:?}: {body}");
        }
    }

    /// Finding 10: the name comes first, before the poster, so that a narrow screen can run it
    /// across the width above a small poster. Beside the poster are the lines about the title and,
    /// for a title the viewer does not list, the add button; the overview and the trailer follow
    /// in a block of their own, so on a narrow screen they go under the poster. The order of the
    /// markup is the order on the screen at every width, so the keyboard meets the add button
    /// before the trailer.
    #[tokio::test]
    async fn a_titles_name_comes_before_its_poster_and_its_add_button_before_its_overview() {
        let r = rig(Arc::new(MockScraper::default())).await;
        r.store
            .put_title(
                MediaType::Movie,
                2,
                TitleRecord {
                    title: "Alpha".into(),
                    overview: "What happens.".into(),
                    fetched_at: crate::now_unix_secs(),
                    trailer_key: Some("abcDEF_-123".into()),
                    details_version: crate::titles::TITLE_DETAILS_VERSION,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let (_, body) = r.page("/ui/title/m/2").await;
        let start = body.find(r#"<article class="title-page">"#).unwrap();
        let article = &body[start..start + body[start..].find("</article>").unwrap()];
        assert!(
            article.starts_with(r#"<article class="title-page"><h1>Alpha</h1><div class="poster"#),
            "{article}"
        );
        let at = |part: &str| {
            article
                .find(part)
                .unwrap_or_else(|| panic!("{part}: {article}"))
        };
        assert!(at(r#"<div class="poster"#) < at(r#"<div class="about"><p class="kind">"#));
        assert!(
            article.contains(r#"</p><div class="buttons"><form class="inline" method="post" action="/ui/list/add" data-busy="Adding…">"#),
            "the add button closes the lines about the title: {article}"
        );
        assert!(
            article.ends_with(
                r#"</div></div><div class="more"><p class="overview">What happens.</p><p class="trailer"><a href="https://www.youtube.com/watch?v=abcDEF_-123" target="_blank" rel="noopener noreferrer">Trailer on YouTube</a></p></div>"#
            ),
            "{article}"
        );
        // A title with neither an overview nor a trailer has no block for them.
        r.store
            .put_title(
                MediaType::Movie,
                4,
                TitleRecord {
                    title: "Delta".into(),
                    fetched_at: crate::now_unix_secs(),
                    details_version: crate::titles::TITLE_DETAILS_VERSION,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let (_, body) = r.page("/ui/title/m/4").await;
        assert!(!body.contains(r#"class="more""#), "{body}");
    }

    /// Fix round 1, N-M1: a notice holds a title's name or a user's, so a long word in it breaks
    /// anywhere, as the title's name does on this page; and on this page the notice has its own
    /// place under the name.
    #[test]
    fn a_notice_breaks_a_long_word_and_stands_under_a_titles_name() {
        let rules = css_rules(crate::ui::APP_CSS);
        assert!(
            css_rule(&rules, ".notice")
                .declarations()
                .contains(&("overflow-wrap", "anywhere")),
            "{}",
            css_rule(&rules, ".notice").body
        );
        assert_eq!(
            css_rule(&rules, ".title-page .notice").declarations(),
            [("grid-area", "notice")]
        );
    }

    /// An admin's "Add to the list of" is a label, a select as wide as its names and its button in
    /// one row (`add-for`), the select and the button one height and the label's words level with
    /// theirs.
    #[test]
    fn the_add_for_row_is_one_line_of_one_height() {
        let rules = css_rules(crate::ui::APP_CSS);
        let rule = css_rule(&rules, ".box .add-for");
        for part in [("display", "flex"), ("align-items", "stretch")] {
            assert!(
                rule.declarations().contains(&part),
                "{part:?}: {}",
                rule.body
            );
        }
        assert_eq!(
            css_rule(&rules, ".box .add-for label").declarations(),
            [("align-self", "center")]
        );
        assert_eq!(
            css_rule(&rules, ".box .add-for select").declarations(),
            [("width", "auto")]
        );
    }

    // Fix round 1, finding 4
    #[tokio::test]
    async fn an_available_title_of_unknown_quality_says_available_now_alone() {
        let unknown = Availability::Available {
            best: QualitySummary::unknown().label(),
        };
        assert_eq!(sentence(&unknown), "Available now");
        // A candidate whose name gives neither a resolution nor a source.
        let untagged = RawCandidate {
            name: "Torrentio".into(),
            description: "Alpha\nRD+".into(),
            info_hash: "a0".into(),
            file_idx: Some(0),
            file_name: Some("Alpha.mkv".into()),
        };
        let case = Case {
            scraper: scraping(vec![untagged]),
            title: (MediaType::Movie, 1),
            imdb: Some("tt0000001"),
        };
        assert_eq!(text_for(case).await, "Available now");
        // A show's first episode, untagged too, reads the same.
        let untagged_episode = RawCandidate {
            name: "Torrentio".into(),
            description: "Bravo S01E01\nRD+".into(),
            info_hash: "b0".into(),
            file_idx: Some(0),
            file_name: Some("Bravo.S01E01.mkv".into()),
        };
        let case = Case {
            scraper: scraping(vec![untagged_episode]),
            title: (MediaType::Show, 2),
            imdb: Some("tt0000002"),
        };
        assert_eq!(text_for(case).await, "Available now");
    }

    // ── the releases of a title (rules 1 to 9, 21 and 31 to 34 of the releases design) ──

    mod releases_box {
        use super::*;
        use crate::config::MaxResolution;
        use crate::picking::{PickRequest, PickScope, PickState, SlotPick};
        use crate::release::Holds;
        use crate::store::{movie_slot, SelectionEntry};
        use crate::torrents::TitleRef;
        use crate::turned_away::{Reason, Scope, TurnedAwayRow};
        use crate::ui::html::wording::readable;

        const FILM: (MediaType, u64) = (MediaType::Movie, 1);
        const SHOW: (MediaType, u64) = (MediaType::Show, 2);

        /// A search result named `name`, with Torrentio's line of sources and size `rest`, under
        /// the hash `hash(n)`.
        fn result(n: u64, name: &str, rest: &str) -> RawCandidate {
            RawCandidate {
                name: "Torrentio".into(),
                description: format!("{name}\n{rest}"),
                info_hash: hash(n),
                file_idx: Some(0),
                file_name: Some(format!("{name}.mkv")),
            }
        }

        /// What a search for the film finds, with 2160p and 1440p on "Never": three releases it
        /// ranks (51, 53 and 52, in that order) and two a hard filter drops (54 at 2160p, 55 a
        /// camera recording), then one more (56) the marks test turns away.
        fn film_results() -> Vec<RawCandidate> {
            vec![
                result(
                    51,
                    "Alpha.2010.1080p.BluRay.HDR.x265.MULTi",
                    "👤 30 💾 12 GB\nRD+",
                ),
                result(52, "Alpha.2010.1080p.BluRay.x265", "👤 14 💾 10 GB"),
                result(53, "Alpha.2010.720p.WEB.x264.RUS", "👤 5 💾 4 GB\nRD+"),
                result(54, "Alpha.2010.2160p.REMUX.x265", "👤 9 💾 60 GB\nRD+"),
                result(55, "Alpha.2010.1080p.HDCAM.x264", "👤 50 💾 1 GB"),
            ]
        }

        /// The rig with `results` to find, points that prefer HEVC and HDR up to 1080p, the film and
        /// the show known, and an admin, Ada, with a session.
        async fn setup(results: Vec<RawCandidate>) -> (Rig, Arc<MockScraper>, UserRecord, String) {
            let scraper = Arc::new(MockScraper {
                candidates: results,
                ..Default::default()
            });
            let r = rig(scraper.clone()).await;
            let mut config = (*r.app.config.get()).clone();
            config.acquisition.prefs.points =
                crate::points::Points::seeded(true, true, MaxResolution::P1080);
            r.app.config.set(config);
            known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
            known(&r.store, MediaType::Show, 2, "Bravo", Some("tt0000002")).await;
            known(&r.store, MediaType::Movie, 12, "Lima", Some("tt0000012")).await;
            let ada = person(&r.store, "Ada", Role::Admin).await;
            let token = session(&r.store, &ada).await;
            (r, scraper, ada, token)
        }

        impl Rig {
            async fn send(&self, token: &str, path: &str, form: &str) -> Response<Body> {
                self.ui.handle(signed(post(path, form), token)).await
            }
        }

        async fn page_as(r: &Rig, token: &str, path: &str) -> String {
            let resp = r.get_as(token, path).await;
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            body_text(resp).await
        }

        /// Each line of the release list, from its opening tag to its closing one.
        fn release_lines(body: &str) -> Vec<&str> {
            body.split(r#"<li class="release"#)
                .skip(1)
                .map(|li| li.split("</li>").next().unwrap())
                .collect()
        }

        /// What a person reads of `markup`, its spaces made one.
        fn text(markup: &str) -> String {
            readable(markup)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        }

        /// The name of a line.
        fn name_of(line: &str) -> String {
            line.split(r#"<p class="name""#)
                .nth(1)
                .and_then(|s| s.split_once('>'))
                .and_then(|(_, s)| s.split("</p>").next())
                .unwrap_or_else(|| panic!("no name in {line}"))
                .to_string()
        }

        /// The rows of a line's "How it scored", each its label and its points.
        fn parts_of(line: &str) -> Vec<String> {
            line.split("<dt>")
                .skip(1)
                .map(|row| {
                    let label = row.split("</dt>").next().unwrap();
                    let points = row
                        .split("<dd>")
                        .nth(1)
                        .and_then(|s| s.split("</dd>").next())
                        .unwrap();
                    format!("{label} {points}")
                })
                .collect()
        }

        /// The rows of a "How it scored" whose name gives no sound: `parts`, its first four and the
        /// sum, with what stands for the sound and the channels before the sum.
        fn with_no_sound(parts: [&str; 5]) -> Vec<&str> {
            let [resolution, source, codec, picture, sum] = parts;
            let (sound, channels) = ("Sound not stated +0", "Channels not stated +0");
            vec![resolution, source, codec, picture, sound, channels, sum]
        }

        /// The words of each mark of a line.
        fn marks_of(line: &str) -> Vec<String> {
            line.split(r#"<span class="mark">"#)
                .skip(1)
                .map(|s| s.split("</span>").next().unwrap().to_string())
                .collect()
        }

        /// The words of each button of a line.
        fn buttons_of(line: &str) -> Vec<String> {
            line.split("<button")
                .skip(1)
                .map(|s| {
                    s.split_once('>')
                        .unwrap()
                        .1
                        .split("</button>")
                        .next()
                        .unwrap()
                        .to_string()
                })
                .collect()
        }

        fn film_scope() -> PickScope {
            PickScope {
                title: TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: 1,
                },
                episode: None,
            }
        }

        fn pick_of(scope: PickScope, h: &str, state: PickState) -> PickRequest {
            PickRequest {
                scope,
                hash: h.to_string(),
                holds: if scope.episode.is_some() {
                    Holds::ThisEpisode
                } else {
                    Holds::Film
                },
                passed_over: vec![],
                by: "ada".into(),
                by_name: "Ada".into(),
                at: crate::now_unix_secs() - 60,
                state,
                fetch_retakes: 0,
                check_put_off_at: None,
            }
        }

        /// A settled copy of the film under `hash(n)`, in the account.
        async fn hold_film(store: &Store, n: u64) {
            let rec = copy(
                FILM,
                OwnedStatus::Verified,
                Origin::Fetched,
                Some((1080, 6_000)),
                vec![],
            );
            store.put_owned(hash(n), rec).await.unwrap();
            let listed = crate::ui::model::test_support::info(&hash(n), "film");
            store
                .put_infos(vec![(listed.id.clone(), listed)])
                .await
                .unwrap();
        }

        fn row(n: u64, name: Option<&str>, scope: Scope, reason: Reason, at: u64) -> TurnedAwayRow {
            TurnedAwayRow {
                hash: hash(n),
                name: name.map(str::to_string),
                scope,
                titles: vec![TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: 1,
                }],
                reason,
                by: "ada".into(),
                by_name: "Ada".into(),
                at,
            }
        }

        // ── step 1: the list ──────────────────────────────────────────────────

        /// Rule 1: opening a title's page searches nothing, for an admin or a member, whether the
        /// library holds the title or not.
        #[tokio::test]
        async fn opening_the_page_searches_nothing() {
            let (r, scraper, _, token) = setup(film_results()).await;
            hold_film(&r.store, 51).await;
            for path in ["/ui/title/m/1", "/ui/title/s/2", "/ui/title/m/12"] {
                for who in [token.as_str(), r.token.as_str()] {
                    page_as(&r, who, path).await;
                }
            }
            assert_eq!(scraper.call_count(), 0);
        }

        /// Rules 1, 2 and 33: an admin's page has the box with "Show the releases", a form that
        /// asks the page again with `releases=1` and says "Searching…" while it waits; a show's
        /// asks for a season and an episode, filled with the first episode of the latest season
        /// the library holds, or with those the address names. The form leads to the box itself,
        /// `#releases`, so the page lands on the list. A member's page has no box.
        #[tokio::test]
        async fn an_admins_page_offers_the_releases_and_a_members_does_not() {
            let (r, scraper, _, token) = setup(film_results()).await;
            let body = page_as(&r, &token, "/ui/title/m/1").await;
            assert!(
                body.contains(r#"<section class="box releases" id="releases">"#),
                "{body}"
            );
            assert!(
                body.contains(
                    r#"<form class="inline ask" method="get" action="/ui/title/m/1#releases" data-busy="Searching…"><input type="hidden" name="releases" value="1">"#
                ),
                "{body}"
            );
            assert!(body.contains(">Show the releases</button>"), "{body}");
            assert!(!body.contains(r#"name="season""#), "{body}");
            reads_as_a_page_should(&body);

            let pack = copy(
                SHOW,
                OwnedStatus::Verified,
                Origin::Fetched,
                Some((1080, 6_000)),
                (1..=10).map(|e| (1, e)).chain([(2, 4), (2, 5)]).collect(),
            );
            r.store.put_owned(hash(60), pack).await.unwrap();
            let listed = crate::ui::model::test_support::info(&hash(60), "pack");
            r.store
                .put_infos(vec![(listed.id.clone(), listed)])
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/s/2").await;
            assert!(
                body.contains(r#"<label for="season">Season</label> <input id="season" type="number" name="season" min="0" value="2" required>"#),
                "{body}"
            );
            assert!(
                body.contains(r#"<label for="episode">Episode</label> <input id="episode" type="number" name="episode" min="1" value="4" required>"#),
                "{body}"
            );
            let body = page_as(&r, &token, "/ui/title/s/2?season=2&episode=3").await;
            assert!(
                body.contains(r#"name="season" min="0" value="2""#),
                "{body}"
            );
            assert!(
                body.contains(r#"name="episode" min="1" value="3""#),
                "{body}"
            );
            // A film the library holds nothing of and nobody lists has the box too.
            let body = page_as(&r, &token, "/ui/title/m/12").await;
            assert!(body.contains(">Show the releases</button>"), "{body}");

            for path in ["/ui/title/m/1", "/ui/title/s/2", "/ui/title/m/1?releases=1"] {
                let (status, body) = r.page(path).await;
                assert_eq!(status, StatusCode::OK);
                assert!(!body.contains("Show the releases"), "{body}");
                assert!(!body.contains("box releases"), "{body}");
                assert!(!body.contains(&hash(51)), "{body}");
            }
            // A member's `releases=1` searches nothing.
            assert_eq!(scraper.call_count(), 0);
        }

        /// A release's line names a language its flags give, from the names a copy's page uses:
        /// a release flagged 🇷🇴 says "Audio: Romanian".
        #[tokio::test]
        async fn a_line_names_the_language_of_a_release_flagged_ro() {
            let flagged = result(61, "Alpha.2010.1080p.WEB.x264", "👤 5 💾 4 GB 🇷🇴\nRD+");
            let (r, _, _, token) = setup(vec![flagged]).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            assert_eq!(lines.len(), 1, "{body}");
            let line = text(lines[0]);
            assert!(line.contains("4 GB · Audio: Romanian"), "{line}");
        }

        /// A page that shows the list asks for it again with the other of `releases=1` and
        /// `releases=2`, so its address differs by more than `#releases`: a browser only scrolls
        /// to a fragment of the address it is on, and the press would then search nothing. Both
        /// values list the releases.
        #[tokio::test]
        async fn a_list_shown_asks_again_with_another_address() {
            let (r, scraper, _, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let hidden =
                |value: &str| format!(r#"<input type="hidden" name="releases" value="{value}">"#);
            for (asked, sends) in [("1", "2"), ("2", "1")] {
                let body = page_as(&r, &token, &format!("/ui/title/m/1?releases={asked}")).await;
                assert!(!release_lines(&body).is_empty(), "{asked}: {body}");
                assert!(body.contains(&hidden(sends)), "{asked}: {body}");
            }
            assert_eq!(scraper.call_count(), 2);
            let body = page_as(&r, &token, "/ui/title/m/1").await;
            assert!(body.contains(&hidden("1")), "{body}");
        }

        /// Rules 2 to 5: `releases=1` searches once and draws every release, in rank order, then
        /// those a hard filter drops, greyed, each with its filter, and with no button unless the
        /// cap alone drops it. A line gives the release's name, its resolution, source, codec and
        /// picture, its size, its audio languages, whether it is ready, its points, and what each kind
        /// of it earns. The page names no hash and keeps to the pages' words.
        #[tokio::test]
        async fn the_list_is_searched_once_and_drawn_best_first() {
            let (r, scraper, _, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            assert_eq!(scraper.call_count(), 1);
            let lines = release_lines(&body);
            assert_eq!(
                lines.iter().map(|l| name_of(l)).collect::<Vec<_>>(),
                vec![
                    "Alpha.2010.1080p.BluRay.HDR.x265.MULTi",
                    "Alpha.2010.720p.WEB.x264.RUS",
                    "Alpha.2010.1080p.BluRay.x265",
                    "Alpha.2010.2160p.REMUX.x265",
                    "Alpha.2010.1080p.HDCAM.x264",
                ]
            );
            assert!(
                body.contains("<p class=\"dim\">5 releases found, best first.</p>"),
                "{body}"
            );
            let best = text(lines[0]);
            assert!(
                best.contains("1080p · BluRay · HEVC · HDR10 · 12 GB · Audio: several languages"),
                "{best}"
            );
            assert!(best.contains("Ready now · Points 1,159"), "{best}");
            assert_eq!(
                parts_of(lines[0]),
                with_no_sound([
                    "1080p +1,080",
                    "BluRay +60",
                    "HEVC +15",
                    "HDR10 +4",
                    "Points 1,159",
                ])
            );
            // A screen reader tells the summaries apart by the release each is about.
            for (i, line) in lines[..3].iter().enumerate() {
                let id = format!("release-{}", i + 1);
                assert!(line.contains(&format!(r#"<p class="name" id="{id}">"#)));
                let summary =
                    format!(r#"<summary aria-describedby="{id}">How it scored</summary>"#);
                assert!(line.contains(&summary), "{line}");
            }
            let russian = text(lines[1]);
            assert!(
                russian.contains("720p · WEB · H.264 · 4 GB · Audio: Russian"),
                "{russian}"
            );
            assert_eq!(
                parts_of(lines[1]).last().map(String::as_str),
                Some("Points 750"),
                "{russian}"
            );
            let not_ready = text(lines[2]);
            assert!(
                not_ready.contains("Not ready: 14 sources · Points 1,155"),
                "{not_ready}"
            );
            for line in &lines[..3] {
                assert!(line.starts_with("\">"), "{line}");
                assert_eq!(
                    buttons_of(line),
                    vec!["Pick this release", "Never fetch this"]
                );
            }
            // The filtered lines are greyed. The one whose resolution is on "Never" says so among
            // its marks and in "How it scored", and offers "Pick anyway" and "Never fetch this"
            // (rules 31 and 32 of the points design). The camera recording names its filter and
            // offers nothing.
            let never = lines[3];
            assert!(never.starts_with(" filtered\">"), "{never}");
            assert_eq!(marks_of(never), ["Never fetched: 2160p"]);
            assert!(!never.contains("class=\"filter\""), "{never}");
            assert_eq!(parts_of(never)[0], "2160p (never) +2,160");
            assert_eq!(buttons_of(never), ["Pick anyway", "Never fetch this"]);
            let camera = lines[4];
            assert!(camera.starts_with(" filtered\">"), "{camera}");
            assert!(
                camera.contains("<p class=\"filter\">A camera recording</p>"),
                "{camera}"
            );
            assert!(buttons_of(camera).is_empty(), "{camera}");
            assert!(!camera.contains("<details"), "{camera}");
            assert!(!camera.contains("Points"), "{camera}");
            // No hash is read on the page, and its words are the pages' own.
            for n in 51..=55 {
                assert!(!readable(&body).contains(&hash(n)), "{body}");
            }
            // The list adds no filled button: the page's one is still "Add to my list".
            assert_eq!(filled_buttons(&body), vec!["Add to my list"], "{body}");
            reads_as_a_page_should(&body);
        }

        /// Ruling 1: a release whose name is empty reads "A release with no name".
        #[tokio::test]
        async fn a_release_with_no_name_says_so() {
            let nameless = RawCandidate {
                name: "Torrentio".into(),
                description: String::new(),
                info_hash: hash(59),
                file_idx: Some(0),
                file_name: None,
            };
            let (r, _, _, token) = setup(vec![nameless]).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            assert_eq!(name_of(lines[0]), "A release with no name");
        }

        /// Rules 2 and 6, and decision 16: a show's list is of the episode chosen, and each line
        /// says what the release holds; a pack of one season counts the episodes TMDB lists for
        /// it, or says "every episode" when TMDB gives none, and a release of several seasons
        /// says it cannot be picked and has no pick.
        #[tokio::test]
        async fn a_shows_lines_say_what_each_release_holds() {
            let results = vec![
                result(61, "Bravo.S02E03.1080p.WEB.x265", "👤 20 💾 2 GB\nRD+"),
                result(62, "Bravo.S02.1080p.BluRay.x265", "👤 40 💾 30 GB\nRD+"),
                result(63, "Bravo.S01-S04.1080p.BluRay.x265", "👤 40 💾 70 GB\nRD+"),
                result(64, "Bravo.S03.1080p.BluRay.x265", "👤 40 💾 30 GB\nRD+"),
            ];
            let (r, scraper, _, token) = setup(results).await;
            let body = page_as(&r, &token, "/ui/title/s/2?releases=1&season=2&episode=3").await;
            assert_eq!(scraper.call_count(), 1);
            let said: Vec<(String, String)> = release_lines(&body)
                .into_iter()
                .map(|l| (name_of(l), text(l)))
                .collect();
            let line = |name: &str| {
                said.iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, t)| t.clone())
                    .unwrap_or_else(|| panic!("no {name} in {body}"))
            };
            assert!(line("Bravo.S02E03.1080p.WEB.x265").contains("This episode · 1080p"));
            assert!(
                line("Bravo.S02.1080p.BluRay.x265").contains("Season 2, all 10 episodes · 1080p"),
                "{body}"
            );
            assert!(line("Bravo.S03.1080p.BluRay.x265").contains("Season 3, every episode · 1080p"));
            let several = line("Bravo.S01-S04.1080p.BluRay.x265");
            assert!(several.contains("Seasons 1 to 4 · 1080p"), "{several}");
            assert!(
                several.contains("This release holds several seasons, so it cannot be picked."),
                "{several}"
            );
            let lines = release_lines(&body);
            let several = lines
                .iter()
                .find(|l| name_of(l) == "Bravo.S01-S04.1080p.BluRay.x265")
                .unwrap();
            assert_eq!(buttons_of(several), vec!["Never fetch this"]);
            reads_as_a_page_should(&body);
        }

        /// Rule 32 of the points design and decision 23: a release of several seasons that only
        /// "Never" on its resolution drops says so and that it cannot be picked, and offers "Never
        /// fetch this" alone, not "Pick anyway".
        #[tokio::test]
        async fn a_release_of_several_seasons_on_never_cannot_be_picked_anyway() {
            let results = vec![
                result(61, "Bravo.S02E03.1080p.WEB.x265", "👤 20 💾 2 GB\nRD+"),
                result(
                    65,
                    "Bravo.S01-S04.2160p.BluRay.x265",
                    "👤 40 💾 140 GB\nRD+",
                ),
            ];
            let (r, _, _, token) = setup(results).await;
            let body = page_as(&r, &token, "/ui/title/s/2?releases=1&season=2&episode=3").await;
            let lines = release_lines(&body);
            let several = *lines
                .iter()
                .find(|l| name_of(l) == "Bravo.S01-S04.2160p.BluRay.x265")
                .unwrap_or_else(|| panic!("no 2160p line in {body}"));
            assert!(several.starts_with(" filtered\">"), "{several}");
            assert_eq!(marks_of(several), ["Never fetched: 2160p"]);
            assert!(
                several.contains(
                    r#"<p class="hint">This release holds several seasons, so it cannot be picked.</p>"#
                ),
                "{several}"
            );
            assert_eq!(buttons_of(several), vec!["Never fetch this"]);
            assert!(!several.contains("DMM replaces it"), "{several}");
            reads_as_a_page_should(&body);
        }

        /// A show the search numbers differently: a pack of one of the search's seasons can be part
        /// of a season of TMDB's, and a pack of two can be the whole of it. A pack of the search's
        /// season 2, which is no season of TMDB's, holds nothing known.
        #[tokio::test]
        async fn a_line_says_which_season_a_release_is_part_of() {
            let results = vec![
                result(61, "Bravo.S03-S04.1080p.BluRay.x265", "👤 40 💾 30 GB\nRD+"),
                result(62, "Bravo.S03.1080p.BluRay.x265", "👤 40 💾 15 GB\nRD+"),
                result(63, "Bravo.S02.1080p.BluRay.x265", "👤 40 💾 15 GB\nRD+"),
            ];
            let (r, _, _, token) = setup(results).await;
            let numbering = crate::numbering::fixtures::money_heist();
            let row = crate::numbering::fixtures::row_in_force("tt0000002", numbering);
            r.store.put_numbering(2, row).await.unwrap();
            let body = page_as(&r, &token, "/ui/title/s/2?releases=1&season=2&episode=3").await;
            let mut said: Vec<(String, String)> = release_lines(&body)
                .into_iter()
                .map(|l| (name_of(l), text(l)))
                .collect();
            said.sort();
            for ((name, line), (of, holds)) in said.iter().zip([
                ("Bravo.S02.1080p.BluRay.x265", "Episodes not known · 1080p"),
                (
                    "Bravo.S03-S04.1080p.BluRay.x265",
                    "Season 2, all 10 episodes · 1080p",
                ),
                ("Bravo.S03.1080p.BluRay.x265", "Part of season 2 · 1080p"),
            ]) {
                assert_eq!(name, of);
                assert!(line.contains(holds), "{line}");
            }
            assert_eq!(said.len(), 3);
            reads_as_a_page_should(&body);
        }

        /// Rule 7, decision 8 and ruling 2: each mark in its words, the date with "Never fetched"
        /// and with a failed check; a release turned away offers "Allow again" in place of a pick,
        /// and one a correction moved away offers neither a pick nor "Never fetch this". A row
        /// with no time shows no date.
        #[tokio::test]
        async fn each_mark_is_drawn_in_its_words() {
            let mut results = film_results();
            results.push(result(56, "Alpha.2010.1080p.WEB.x265", "👤 8 💾 3 GB\nRD+"));
            results.push(result(
                57,
                "Alpha.2010.1080p.WEB.x265.GRP",
                "👤 8 💾 3 GB\nRD+",
            ));
            let (r, _, _, token) = setup(results).await;
            let store = &r.store;
            listed(store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            hold_film(store, 51).await;
            let now = crate::now_unix_secs();
            store
                .blacklist_add(MediaKind::Movie, 1, hash(53), "BadAudio", now - 1000)
                .await
                .unwrap();
            store
                .put_pick_request(pick_of(film_scope(), &hash(52), PickState::Waiting))
                .await
                .unwrap();
            store
                .turn_away(vec![row(
                    56,
                    None,
                    Scope::Everything,
                    Reason::PoorSound,
                    now - 2000,
                )])
                .await
                .unwrap();
            store
                .put_corrections(
                    hash(57),
                    vec![crate::corrections::fixtures::correction(
                        "Alpha.mkv",
                        10,
                        crate::torrents::Placement::Film { tmdb_id: 1 },
                        crate::torrents::Placement::Film { tmdb_id: 12 },
                    )],
                )
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            let of = |name: &str| {
                *lines
                    .iter()
                    .find(|l| name_of(l) == name)
                    .unwrap_or_else(|| panic!("no {name} in {body}"))
            };
            let held = of("Alpha.2010.1080p.BluRay.HDR.x265.MULTi");
            assert_eq!(marks_of(held), vec!["In the library", "DMM's choice"]);
            let failed = of("Alpha.2010.720p.WEB.x264.RUS");
            assert_eq!(
                marks_of(failed),
                vec![format!(
                    "Failed a check on {}: its sound is not in the language set",
                    short_date(now - 1000)
                )]
            );
            // Rule 8: a release that failed a check can be picked.
            assert_eq!(
                buttons_of(failed),
                vec!["Pick this release", "Never fetch this"]
            );
            assert_eq!(marks_of(of("Alpha.2010.1080p.BluRay.x265")), vec!["Picked"]);
            let turned = of("Alpha.2010.1080p.WEB.x265");
            assert_eq!(
                marks_of(turned),
                vec![format!(
                    "Never fetched since {}: Poor sound",
                    short_date(now - 2000)
                )]
            );
            assert_eq!(buttons_of(turned), vec!["Allow again"]);
            let corrected = of("Alpha.2010.1080p.WEB.x265.GRP");
            assert_eq!(marks_of(corrected), vec!["Corrected to another title"]);
            assert!(buttons_of(corrected).is_empty(), "{corrected}");
            reads_as_a_page_should(&body);
        }

        /// Rule 7: a line a hard filter dropped keeps its marks. The library's copy of a resolution
        /// on "Never" reads "In the library" too, a live pick of it "Picked", and a camera
        /// recording turned away "Never fetched", with no button.
        #[tokio::test]
        async fn a_filtered_line_keeps_its_marks() {
            let (r, _, _, token) = setup(film_results()).await;
            let store = &r.store;
            listed(store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            hold_film(store, 54).await;
            store
                .put_selection(
                    movie_slot(1),
                    SelectionEntry {
                        hash: hash(54),
                        file_path: "Alpha.mkv".into(),
                    },
                )
                .await
                .unwrap();
            store
                .put_slot_picks(vec![(
                    movie_slot(1),
                    SlotPick {
                        hash: hash(54),
                        passed_over: vec![],
                        by: "ada".into(),
                        at: 1,
                    },
                )])
                .await
                .unwrap();
            let now = crate::now_unix_secs();
            store
                .turn_away(vec![row(
                    55,
                    None,
                    Scope::Everything,
                    Reason::PoorPicture,
                    now - 2000,
                )])
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            let of = |name: &str| {
                *lines
                    .iter()
                    .find(|l| name_of(l) == name)
                    .unwrap_or_else(|| panic!("no {name} in {body}"))
            };
            let held = of("Alpha.2010.2160p.REMUX.x265");
            assert!(held.starts_with(" filtered\">"), "{held}");
            assert_eq!(
                marks_of(held),
                vec!["Never fetched: 2160p", "In the library", "Picked"]
            );
            // Its kind alone drops it, so it can be picked anyway (rule 32 of the points design),
            // as a ranked release the library holds can be picked.
            assert_eq!(buttons_of(held), vec!["Pick anyway", "Never fetch this"]);
            let cam = of("Alpha.2010.1080p.HDCAM.x264");
            assert_eq!(
                marks_of(cam),
                vec![format!(
                    "Never fetched since {}: Poor picture",
                    short_date(now - 2000)
                )]
            );
            assert!(buttons_of(cam).is_empty(), "{cam}");
            reads_as_a_page_should(&body);
        }

        // ── picks of a ruled-out kind, and the search's numbers (episode numbering design) ──

        /// Rule 32 of the points design: a line that "Never" on its resolution alone drops says so,
        /// and offers "Pick anyway", a plain button whose form posts what "Pick this release"
        /// posts, passing over every release the list ranks, with the sentence that says DMM
        /// replaces the copy beside it, and "Never fetch this".
        #[tokio::test]
        async fn a_line_never_alone_drops_offers_pick_anyway() {
            let (r, _, _, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            let above = *lines
                .iter()
                .find(|l| name_of(l) == "Alpha.2010.2160p.REMUX.x265")
                .unwrap_or_else(|| panic!("no 2160p line in {body}"));
            assert!(above.starts_with(" filtered\">"), "{above}");
            assert_eq!(marks_of(above), ["Never fetched: 2160p"]);
            assert_eq!(buttons_of(above), vec!["Pick anyway", "Never fetch this"]);
            assert!(
                text(above).contains(
                    "Pick anyway DMM replaces it when a release of a kind you allow turns up. Never fetch this"
                ),
                "{above}"
            );
            let passed = [51, 53, 52].map(hash).join(",");
            for field in [
                r#"<form class="inline" method="post" action="/ui/title/m/1/pick" data-busy="Picking…">"#.to_string(),
                format!(r#"<input type="hidden" name="hash" value="{}">"#, hash(54)),
                r#"<input type="hidden" name="holds" value="film">"#.to_string(),
                format!(r#"<input type="hidden" name="passed" value="{passed}">"#),
            ] {
                assert!(above.contains(&field), "{field} in {above}");
            }
            // No line posts an `over`, and the page keeps its one filled button.
            assert!(!body.contains(r#"name="over""#), "{body}");
            assert_eq!(filled_buttons(&body), vec!["Add to my list"], "{body}");
            reads_as_a_page_should(&body);
        }

        /// Rule 32 of the points design: so does a line of any other ruled-out kind.
        #[tokio::test]
        async fn a_line_of_a_ruled_out_kind_offers_pick_anyway() {
            let results = vec![result(
                83,
                "Alpha.2010.1080p.WEB.x265",
                "👤 50 💾 9 GB\nRD+",
            )];
            let (r, _, _, token) = setup(results).await;
            let mut config = (*r.app.config.get()).clone();
            config.acquisition.prefs.points.hevc.never = true;
            r.app.config.set(config);
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let line = release_lines(&body)[0];
            assert!(line.starts_with(" filtered\">"), "{line}");
            assert!(line.contains("Never fetched: "), "{line}");
            assert_eq!(buttons_of(line), vec!["Pick anyway", "Never fetch this"]);
            assert!(!line.contains(r#"name="over""#), "{line}");
            reads_as_a_page_should(&body);
        }

        // ── how a release scored (the points design) ──────────────────────────

        /// The sentences under the rows of a line's "How it scored".
        fn notes_of(line: &str) -> Vec<String> {
            line.split("</dl>")
                .nth(1)
                .and_then(|after| after.split("</details>").next())
                .unwrap_or_else(|| panic!("no \"How it scored\" in {line}"))
                .split("<p>")
                .skip(1)
                .map(|p| p.split("</p>").next().unwrap().to_string())
                .collect()
        }

        /// What a line says the release is, under its name.
        fn facts_of(line: &str) -> &str {
            let facts = line
                .split(r#"<p class="facts">"#)
                .nth(1)
                .expect("the facts");
            facts.split("</p>").next().unwrap()
        }

        /// The sentence beside the button of a line.
        fn hint_of(line: &str) -> Option<&str> {
            let hint = line.split(r#"<span class="hint">"#).nth(1)?;
            hint.split("</span>").next()
        }

        /// The film's list as Ada sees it, with the points as `set` leaves DMM's own.
        async fn film_list(
            results: Vec<RawCandidate>,
            set: impl FnOnce(&mut crate::points::Points),
        ) -> (Rig, String, String) {
            let (r, _, _, token) = setup(results).await;
            let mut config = (*r.app.config.get()).clone();
            config.acquisition.prefs.points = Default::default();
            set(&mut config.acquisition.prefs.points);
            r.app.config.set(config);
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            reads_as_a_page_should(&body);
            (r, token, body)
        }

        /// The line of the release `name` on `body`.
        fn line_of<'a>(body: &'a str, name: &str) -> &'a str {
            release_lines(body)
                .into_iter()
                .find(|l| name_of(l) == name)
                .unwrap_or_else(|| panic!("no {name} in {body}"))
        }

        /// Rules 31, 37 and 42 of the points design: "How it scored" has a row for the sound and one
        /// for the channels, the line above names both, and a release DMM read before says what of
        /// the sound its name alone gives, and that the sound is not read yet where a build before
        /// it was read stored the file. A kind on "Never" is marked as in any row.
        #[tokio::test]
        async fn the_sound_and_the_channels_score_and_are_named() {
            use crate::points::Sound;
            const NAMED: &str = "Alpha.2010.1080p.WEB-DL.DDP5.1.Atmos.H.264";
            const DTS: &str = "Alpha.2010.1080p.BluRay.DTS.x264";
            const READ: &str = "Alpha.2010.720p.WEB-DL.DDP.Atmos.x264";
            const STATED: &str = "Alpha.2010.720p.BluRay.DTS-HD.MA.7.1.x264";
            const BEFORE: &str = "Alpha.2010.720p.HDTV.AAC2.0.x264";
            // Two that 99f926c read, without their sound.
            const SILENT: &str = "Alpha.2010.720p.HDTV.x264";
            const NOT_HEARD: &str = "Alpha.2010.720p.WEB-DL.AAC2.0.x264";
            let names = [NAMED, DTS, READ, STATED, BEFORE, SILENT, NOT_HEARD];
            let results = names.into_iter().zip(91..);
            let results = results
                .map(|(name, n)| result(n, name, "👤 5 💾 2 GB\nRD+"))
                .collect();
            let (r, token, _) = film_list(results, |points| {
                points.dd_plus_atmos.points = 12;
                points.five_one.points = 5;
                points.mono.points = -3;
                points.dts.never = true;
            })
            .await;
            let read = [
                (93, READ, Some(Sound::DdPlus), Some(2)),
                (94, STATED, Some(Sound::Dts), Some(8)),
                (95, BEFORE, None, None),
            ];
            for (n, name, format, channels) in read {
                let mut tracks = crate::languages::fixtures::mkv(&["eng"], &["eng"]);
                (tracks[0].format, tracks[0].channels) = (format, channels);
                let video = crate::probe::Video {
                    codec: Some(crate::points::Codec::H264),
                    ..Default::default()
                };
                let probed = crate::probe::Probed { tracks, video };
                let path = format!("{name}/{name}.mkv");
                let stored = r.store.put_reading(hash(n), path, 1, probed, 1);
                stored.await.unwrap();
            }
            for (n, name) in [(96, SILENT), (97, NOT_HEARD)] {
                let key = format!("{}|{name}/{name}.mkv", hash(n));
                let row = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"eng"}],"video":{"codec":"H264","picture":null,"width":0,"height":0}}"#;
                r.store.put_raw_row("file_languages", &key, row.as_bytes());
            }
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            for (name, facts, sound, channels, from) in [
                (
                    NAMED,
                    "1080p · WEB · H.264 · DD+ Atmos · 5.1 · 2 GB",
                    "DD+ Atmos +12",
                    "5.1 +5",
                    None,
                ),
                (
                    DTS,
                    "1080p · BluRay · H.264 · DTS · 2 GB",
                    "DTS (never) +0",
                    "Channels not stated −3",
                    None,
                ),
                (
                    READ,
                    "720p · WEB · H.264 · DD+ Atmos · Stereo · 2 GB",
                    "DD+ Atmos +12",
                    "Stereo +0",
                    Some("From the file itself, but the Atmos of its sound from its name only."),
                ),
                (
                    STATED,
                    "720p · BluRay · H.264 · DTS-HD MA · 7.1 · 2 GB",
                    "DTS-HD MA +0",
                    "7.1 or more +0",
                    Some("From the file itself, but the HD MA of DTS-HD MA from its name only."),
                ),
                (
                    BEFORE,
                    "720p · HDTV · H.264 · AAC · Stereo · 2 GB",
                    "AAC +0",
                    "Stereo +0",
                    Some("From the file itself, but its sound and channels from its name only."),
                ),
                (
                    SILENT,
                    "720p · HDTV · H.264 · 2 GB",
                    "Sound not read yet +0",
                    "Channels not read yet −3",
                    Some("From the file itself."),
                ),
                (
                    NOT_HEARD,
                    "720p · WEB · H.264 · AAC · Stereo · 2 GB",
                    "AAC +0",
                    "Stereo +0",
                    Some("From the file itself, but its sound and channels from its name only. DMM has not read the format of its sound yet."),
                ),
            ] {
                let line = line_of(&body, name);
                assert_eq!(facts_of(line), facts, "{name}");
                assert_eq!(parts_of(line)[4..6], [sound, channels], "{name}");
                let notes: Vec<&str> = from.into_iter().chain(["Ready now"]).collect();
                assert_eq!(notes_of(line), notes, "{name}");
            }
            assert_eq!(marks_of(line_of(&body, DTS)), ["Never fetched: DTS"]);
            reads_as_a_page_should(&body);
        }

        /// Rule 31 of the points design: "How it scored" lists the kinds with their points and
        /// the total, then what DMM asks before the points: whether the release is ready, and why
        /// it comes after every other as ready, when its name gives only other languages or its
        /// file is too small to be one (ruling 33 of the points plan).
        #[tokio::test]
        async fn the_parts_are_the_kinds_and_their_total() {
            const ANOTHER_LANGUAGE: &str =
                "Audio in another language: it comes after every other release that is as ready.";
            const TOO_SMALL: &str =
                "Smaller than 50 MB: it comes after every other release that is as ready.";
            let results = vec![
                result(
                    91,
                    "Alpha.2010.1080p.BluRay.DV.HDR10.x265",
                    "👤 30 💾 12 GB\nRD+",
                ),
                result(92, "Alpha.2010.720p.WEB.SDR.x264", "👤 14 💾 3 GB"),
                result(93, "Alpha.2010.1080p.WEB.SDR.AV1.RUS", "👤 5 💾 4 GB\nRD+"),
                result(94, "Alpha.2010.1080p.REMUX.HLG.VC-1", "👤 5 💾 20 MB\nRD+"),
                result(95, "Alpha.2010.1080p.HDTV.SDR.x264.RUS", "👤 5 💾 20 MB"),
            ];
            let (_, _, body) = film_list(results, |points| {
                points.dolby_vision_with_hdr10.points = -1_200;
            })
            .await;
            for (name, parts, notes) in [
                (
                    "Alpha.2010.1080p.BluRay.DV.HDR10.x265",
                    [
                        "1080p +1,080",
                        "BluRay +60",
                        "HEVC +15",
                        "Dolby Vision with an HDR10 picture −1,200",
                        "Points −45",
                    ],
                    vec!["Ready now"],
                ),
                (
                    "Alpha.2010.720p.WEB.SDR.x264",
                    ["720p +720", "WEB +30", "H.264 +0", "SDR +0", "Points 750"],
                    vec![],
                ),
                (
                    "Alpha.2010.1080p.WEB.SDR.AV1.RUS",
                    [
                        "1080p +1,080",
                        "WEB +30",
                        "AV1 +0",
                        "SDR +0",
                        "Points 1,110",
                    ],
                    vec!["Ready now", ANOTHER_LANGUAGE],
                ),
                (
                    "Alpha.2010.1080p.REMUX.HLG.VC-1",
                    [
                        "1080p +1,080",
                        "Remux +80",
                        "Another codec +0",
                        "HLG +0",
                        "Points 1,160",
                    ],
                    vec!["Ready now", TOO_SMALL],
                ),
                (
                    "Alpha.2010.1080p.HDTV.SDR.x264.RUS",
                    [
                        "1080p +1,080",
                        "HDTV +10",
                        "H.264 +0",
                        "SDR +0",
                        "Points 1,090",
                    ],
                    vec![ANOTHER_LANGUAGE, TOO_SMALL],
                ),
            ] {
                let line = line_of(&body, name);
                assert_eq!(parts_of(line), with_no_sound(parts), "{name}");
                assert_eq!(notes_of(line), notes, "{name}");
            }
            // The line above the points names the codec and the picture as the rows do, and leaves
            // out a codec of no name and a picture that is SDR.
            for (name, facts) in [
                (
                    "Alpha.2010.1080p.BluRay.DV.HDR10.x265",
                    "1080p · BluRay · HEVC · Dolby Vision with an HDR10 picture · 12 GB",
                ),
                ("Alpha.2010.720p.WEB.SDR.x264", "720p · WEB · H.264 · 3 GB"),
                (
                    "Alpha.2010.1080p.WEB.SDR.AV1.RUS",
                    "1080p · WEB · AV1 · 4 GB · Audio: Russian",
                ),
                (
                    "Alpha.2010.1080p.REMUX.HLG.VC-1",
                    "1080p · Remux · HLG · 20 MB",
                ),
            ] {
                assert_eq!(facts_of(line_of(&body, name)), facts, "{name}");
            }
        }

        /// Rules 6 and 7 of the points design: a codec or a picture the name does not give is "not
        /// stated", and a resolution or a source DMM does not know from it is "not known": a DVD rip
        /// states a source that is none of the four. A picture nobody states counts as SDR, and says
        /// so. Without a source or a resolution the codec and the picture count as the lowest of
        /// their row, so a picture not stated is no SDR then, and a sentence says why HEVC earns
        /// less than its points.
        #[tokio::test]
        async fn a_kind_the_name_does_not_give_says_so() {
            let results = vec![
                result(91, "Alpha.2010.1080p.BluRay", "👤 30 💾 12 GB"),
                result(92, "Alpha.2010.1080p.x265", "👤 30 💾 12 GB"),
                result(93, "Alpha.2010.BluRay.x265", "👤 30 💾 12 GB"),
                result(94, "Alpha.2010", "👤 30 💾 12 GB"),
                result(95, "Alpha.2010.576p.DVDRip.x264", "👤 30 💾 2 GB"),
            ];
            let (_, _, body) = film_list(results, |points| points.hlg.points = -7).await;
            for (name, parts, notes) in [
                (
                    "Alpha.2010.1080p.BluRay",
                    [
                        "1080p +1,080",
                        "BluRay +60",
                        "Codec not stated +0",
                        "SDR (not stated) +0",
                        "Points 1,140",
                    ],
                    vec![],
                ),
                (
                    "Alpha.2010.1080p.x265",
                    [
                        "1080p +1,080",
                        "Source not known +10",
                        "HEVC +0",
                        "Picture not stated −7",
                        "Points 1,083",
                    ],
                    vec!["Its source is not known, so its codec, picture, sound and channels each get the fewest points any of their kinds has."],
                ),
                (
                    "Alpha.2010.576p.DVDRip.x264",
                    [
                        "576p +576",
                        "Source not known +10",
                        "H.264 +0",
                        "Picture not stated −7",
                        "Points 579",
                    ],
                    vec!["Its source is not known, so its codec, picture, sound and channels each get the fewest points any of their kinds has."],
                ),
                (
                    "Alpha.2010.BluRay.x265",
                    [
                        "Resolution not known +480",
                        "BluRay +60",
                        "HEVC +0",
                        "Picture not stated −7",
                        "Points 533",
                    ],
                    vec!["Its resolution is not known, so its codec, picture, sound and channels each get the fewest points any of their kinds has."],
                ),
                (
                    "Alpha.2010",
                    [
                        "Resolution not known +480",
                        "Source not known +10",
                        "Codec not stated +0",
                        "Picture not stated −7",
                        "Points 483",
                    ],
                    vec!["Its resolution and source are not known, so its codec, picture, sound and channels each get the fewest points any of their kinds has."],
                ),
            ] {
                let line = line_of(&body, name);
                assert_eq!(parts_of(line), with_no_sound(parts), "{name}");
                assert_eq!(notes_of(line), notes, "{name}");
            }
        }

        /// The reading of the file of the release `hash(n)`, named `name`, whose picture is `video`.
        async fn read_before(store: &Store, n: u64, name: &str, video: crate::probe::Video) {
            let probed = crate::probe::Probed {
                tracks: crate::languages::fixtures::mkv(&["eng"], &["eng"]),
                video,
            };
            store
                .put_reading(hash(n), format!("{name}/{name}.mkv"), 1, probed, 1)
                .await
                .unwrap();
        }

        /// Rules 17 and 31 of the points design: a release DMM read before is scored by its file,
        /// and says so, whether it can be fetched or its file turned out to be of a kind marked
        /// "Never". One whose file says nothing of its codec or picture is scored by its name, and
        /// one whose file leaves out one of them says which its name alone gives, since that can be
        /// the kind that rules it out. One named 720p whose image is 1080p is 1080p. The line above the points says what they are counted from.
        #[tokio::test]
        async fn a_release_read_before_says_its_kinds_are_the_files() {
            use crate::points::{Codec, Picture};
            use crate::probe::Video;
            let names = [
                "Alpha.2010.1080p.WEB.x264",
                "Alpha.2010.1080p.BluRay.HDR.x265",
                "Alpha.2010.720p.WEB.x264",
                "Alpha.2010.720p.HDTV.x264",
                "Alpha.2010.1080p.WEB.DV.x264",
                "Alpha.2010.720p.BluRay.SDR.x265",
                "Alpha.2010.WEB.HDR.x264",
            ];
            let results = (91..)
                .zip(names)
                .map(|(n, name)| result(n, name, "👤 30 💾 12 GB\nRD+"))
                .collect();
            let (r, token, _) = film_list(results, |p| p.dolby_vision_only.never = true).await;
            let video = |codec, picture| Video {
                codec: Some(codec),
                picture,
                width: 1920,
                height: 1080,
                ..Default::default()
            };
            read_before(
                &r.store,
                91,
                names[0],
                video(Codec::Hevc, Some(Picture::Hdr10)),
            )
            .await;
            read_before(
                &r.store,
                92,
                names[1],
                video(Codec::Hevc, Some(Picture::DolbyVisionOnly)),
            )
            .await;
            read_before(&r.store, 93, names[2], Video::default()).await;
            read_before(&r.store, 95, names[4], video(Codec::Hevc, None)).await;
            let no_codec = Video {
                codec: None,
                ..video(Codec::Hevc, Some(Picture::Hdr10))
            };
            read_before(&r.store, 96, names[5], no_codec).await;
            let the_size_alone = Video {
                picture: None,
                ..no_codec
            };
            read_before(&r.store, 97, names[6], the_size_alone).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            const FROM_THE_FILE: &str = "From the file itself.";
            for (name, facts, parts, notes) in [
                (
                    names[0],
                    "1080p · WEB · HEVC · HDR10 · 12 GB",
                    [
                        "1080p +1,080",
                        "WEB +30",
                        "HEVC +15",
                        "HDR10 +0",
                        "Points 1,125",
                    ],
                    vec![FROM_THE_FILE, "Ready now"],
                ),
                (
                    names[4],
                    "1080p · WEB · HEVC · Dolby Vision only · 12 GB",
                    [
                        "1080p +1,080",
                        "WEB +30",
                        "HEVC +15",
                        "Dolby Vision only (never) +0",
                        "Points 1,125",
                    ],
                    vec![
                        "From the file itself, but its picture from its name only.",
                        "Ready now",
                    ],
                ),
                (
                    names[5],
                    "1080p · BluRay · HEVC · HDR10 · 12 GB",
                    [
                        "1080p +1,080",
                        "BluRay +60",
                        "HEVC +15",
                        "HDR10 +0",
                        "Points 1,155",
                    ],
                    vec![
                        "From the file itself, but its codec from its name only.",
                        "Ready now",
                    ],
                ),
                (
                    names[6],
                    "1080p · WEB · H.264 · HDR10 · 12 GB",
                    [
                        "1080p +1,080",
                        "WEB +30",
                        "H.264 +0",
                        "HDR10 +0",
                        "Points 1,110",
                    ],
                    vec![
                        "From the file itself, but its codec and picture from its name only.",
                        "Ready now",
                    ],
                ),
                (
                    names[1],
                    "1080p · BluRay · HEVC · Dolby Vision only · 12 GB",
                    [
                        "1080p +1,080",
                        "BluRay +60",
                        "HEVC +15",
                        "Dolby Vision only (never) +0",
                        "Points 1,155",
                    ],
                    vec![FROM_THE_FILE, "Ready now"],
                ),
                (
                    names[2],
                    "720p · WEB · H.264 · 12 GB",
                    [
                        "720p +720",
                        "WEB +30",
                        "H.264 +0",
                        "SDR (not stated) +0",
                        "Points 750",
                    ],
                    vec!["Ready now"],
                ),
                (
                    names[3],
                    "720p · HDTV · H.264 · 12 GB",
                    [
                        "720p +720",
                        "HDTV +10",
                        "H.264 +0",
                        "SDR (not stated) +0",
                        "Points 730",
                    ],
                    vec!["Ready now"],
                ),
            ] {
                let line = line_of(&body, name);
                assert_eq!(parts_of(line), with_no_sound(parts), "{name}");
                assert_eq!(notes_of(line), notes, "{name}");
                assert_eq!(facts_of(line), facts, "{name}");
            }
            for name in [names[1], names[4]] {
                assert_eq!(
                    marks_of(line_of(&body, name)),
                    ["Never fetched: Dolby Vision only"]
                );
            }
        }

        /// Ruling 86 of the points plan: the line above the points gives the resolution and the
        /// source they are counted from too. The file of one release is named 720p WEB inside a
        /// release named 1080p BluRay, and another file is named a DVD rip, whose source is none DMM
        /// knows, so the line gives none. A camera recording goes on saying that it is one.
        #[tokio::test]
        async fn the_line_above_the_points_never_says_another_kind() {
            let results = vec![
                RawCandidate {
                    file_name: Some("Alpha.720p.WEB.mkv".into()),
                    ..result(91, "Alpha.2010.1080p.BluRay.x265", "👤 5 💾 2 GB\nRD+")
                },
                RawCandidate {
                    file_name: Some("Alpha.DVDRip.mkv".into()),
                    ..result(92, "Alpha.2010.1080p.WEB.x265", "👤 5 💾 2 GB\nRD+")
                },
                result(93, "Alpha.2010.HDCAM.x264", "👤 5 💾 2 GB"),
            ];
            let (r, token, _) = film_list(results, |_| {}).await;
            for (n, path) in [(91, "Set/Alpha.720p.WEB.mkv"), (92, "Set/Alpha.DVDRip.mkv")] {
                let video = crate::probe::Video {
                    codec: Some(crate::points::Codec::Hevc),
                    ..Default::default()
                };
                let probed = crate::probe::Probed {
                    tracks: crate::languages::fixtures::mkv(&["eng"], &["eng"]),
                    video,
                };
                r.store
                    .put_reading(hash(n), path.into(), 1, probed, 1)
                    .await
                    .unwrap();
            }
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            for (name, facts, parts) in [
                (
                    "Alpha.2010.1080p.BluRay.x265",
                    "720p · WEB · HEVC · 2 GB",
                    ["720p +720", "WEB +30"],
                ),
                (
                    "Alpha.2010.1080p.WEB.x265",
                    "576p · HEVC · 2 GB",
                    ["576p +576", "Source not known +10"],
                ),
            ] {
                let line = line_of(&body, name);
                assert_eq!(parts_of(line)[..2], parts, "{name}");
                assert_eq!(facts_of(line), facts, "{name}");
            }
            let camera = line_of(&body, "Alpha.2010.HDCAM.x264");
            assert_eq!(facts_of(camera), "Camera · H.264 · 2 GB");
        }

        /// A release named with a height between two of the resolutions that have points is called
        /// by the lower one everywhere: in its line, in "How it scored" and among its marks where
        /// that one is on "Never" (ruling 164), whether DMM read it before or not.
        #[tokio::test]
        async fn a_release_of_an_odd_height_is_called_by_one_resolution() {
            use crate::config::MaxResolution::{P1080, P2160, P720};
            use crate::points::Codec;
            const HD: &str = "Alpha.2010.1200p.WEB.x265";
            const UHD: &str = "Alpha.2010.4320p.WEB.x265";
            for read in [false, true] {
                let results = vec![
                    result(91, HD, "👤 5 💾 9 GB\nRD+"),
                    result(92, UHD, "👤 5 💾 9 GB\nRD+"),
                ];
                let (r, token, _) = film_list(results, |_| {}).await;
                if read {
                    let video = crate::probe::Video {
                        codec: Some(Codec::Hevc),
                        ..Default::default()
                    };
                    read_before(&r.store, 91, HD, video).await;
                    read_before(&r.store, 92, UHD, video).await;
                }
                for (name, resolution, up_to, scored, never) in [
                    (HD, "1080p", P2160, "1080p +1,080", None),
                    (HD, "1080p", P1080, "1080p +1,080", None),
                    (
                        HD,
                        "1080p",
                        P720,
                        "1080p (never) +1,080",
                        Some("Never fetched: 1080p"),
                    ),
                    (
                        UHD,
                        "2160p",
                        P1080,
                        "2160p (never) +2,160",
                        Some("Never fetched: 2160p"),
                    ),
                    (UHD, "2160p", P2160, "2160p +2,160", None),
                ] {
                    let mut config = (*r.app.config.get()).clone();
                    (config.acquisition.prefs.points).turn_limit(up_to);
                    r.app.config.set(config);
                    let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
                    let line = line_of(&body, name);
                    let case = format!("{name} up to {up_to:?}, read: {read}");
                    let facts = format!("{resolution} · WEB · HEVC · 9 GB");
                    assert_eq!(facts_of(line), facts, "{case}");
                    assert_eq!(parts_of(line)[0], scored, "{case}");
                    assert!(!line.contains(r#"class="filter""#), "{case}: {line}");
                    let marks = marks_of(line);
                    let named = marks.iter().find(|m| m.starts_with("Never fetched"));
                    assert_eq!(named.map(String::as_str), never, "{case}");
                    // A pick of one on "Never" is what the upgrade engine replaces later.
                    let replaced = "DMM replaces it when a release of a kind you allow turns up.";
                    assert_eq!(line.contains(replaced), never.is_some(), "{case}: {line}");
                }
            }
        }

        /// Rule 14 of the points design: DMM cannot read the plus of HDR10+ from a file, so a
        /// release read as HDR10 and named HDR10+ says that the plus is its name's, and its codec
        /// too where the file left that out.
        #[tokio::test]
        async fn a_release_read_as_hdr10_and_named_hdr10_plus_says_where_the_plus_is_from() {
            use crate::points::{Codec, Picture};
            let names = [
                "Alpha.2010.1080p.WEB.HDR10+.x265",
                "Alpha.2010.720p.WEB.HDR10+.x265",
            ];
            let results = (91..)
                .zip(names)
                .map(|(n, name)| result(n, name, "👤 30 💾 12 GB\nRD+"))
                .collect();
            let (r, token, _) = film_list(results, |_| {}).await;
            for (n, name, codec) in [(91, names[0], Some(Codec::Hevc)), (92, names[1], None)] {
                let video = crate::probe::Video {
                    codec,
                    picture: Some(Picture::Hdr10),
                    ..Default::default()
                };
                read_before(&r.store, n, name, video).await;
            }
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            for (name, says) in [
                (
                    names[0],
                    "From the file itself, but the plus of HDR10+ from its name only.",
                ),
                (
                    names[1],
                    "From the file itself, but its codec and the plus of HDR10+ from its name only.",
                ),
            ] {
                let line = line_of(&body, name);
                assert_eq!(parts_of(line)[3], "HDR10+ +0", "{name}");
                assert_eq!(notes_of(line), [says, "Ready now"], "{name}");
            }
        }

        /// Rules 31 and 32 of the points design: a release of a ruled-out kind comes last and
        /// greyed, says the kind among its marks and in "How it scored", and offers "Pick anyway"
        /// beside what DMM does with the copy later (ruling 69 of the points plan). One of two such
        /// kinds names the first of the page among its marks, and both in "How it scored". With the
        /// upgrade engine off nothing replaces any of them, and each says that.
        #[tokio::test]
        async fn a_ruled_out_release_says_which_kind_and_can_be_picked_anyway() {
            let results = vec![
                result(91, "Alpha.2010.1080p.WEB.DV.x265", "👤 50 💾 9 GB\nRD+"),
                result(92, "Alpha.2010.2160p.WEB.DV.x265", "👤 50 💾 9 GB\nRD+"),
                result(93, "Alpha.2010.2160p.WEB.HDR.x265", "👤 50 💾 9 GB\nRD+"),
                result(94, "Alpha.2010.720p.WEB.x264", "👤 50 💾 9 GB\nRD+"),
                result(95, "Alpha.2010.720p.WEB.DV.x265", "👤 0 💾 9 GB"),
                result(96, "Alpha.2010.1080p.HDCAM.DV.x265", "👤 5 💾 9 GB"),
            ];
            let (r, token, body) = film_list(results, |p| p.dolby_vision_only.never = true).await;
            const NEVER: &str = "Never fetched: Dolby Vision only";
            const NEVER_2160P: &str = "Never fetched: 2160p";
            const REPLACED: &str = "DMM replaces it when a release of a kind you allow turns up.";
            let anyway = || vec!["Pick anyway".to_string(), "Never fetch this".to_string()];

            let ruled_out = line_of(&body, "Alpha.2010.1080p.WEB.DV.x265");
            assert!(ruled_out.starts_with(" filtered\">"), "{ruled_out}");
            assert_eq!(marks_of(ruled_out), [NEVER]);
            assert!(
                text(ruled_out).contains("Ready now · Points 1,125"),
                "{ruled_out}"
            );
            assert!(!ruled_out.contains(r#"class="filter""#), "{ruled_out}");
            assert_eq!(parts_of(ruled_out)[3], "Dolby Vision only (never) +0");
            assert_eq!(buttons_of(ruled_out), anyway());
            assert_eq!(hint_of(ruled_out), Some(REPLACED));

            let both = line_of(&body, "Alpha.2010.2160p.WEB.DV.x265");
            assert_eq!(marks_of(both), [NEVER_2160P]);
            assert_eq!(parts_of(both)[0], "2160p (never) +2,160");
            assert_eq!(parts_of(both)[3], "Dolby Vision only (never) +0");
            assert_eq!(buttons_of(both), anyway());
            assert_eq!(hint_of(both), Some(REPLACED));

            let above = line_of(&body, "Alpha.2010.2160p.WEB.HDR.x265");
            assert_eq!(marks_of(above), [NEVER_2160P]);
            assert_eq!(parts_of(above)[3], "HDR10 +0");
            assert_eq!(buttons_of(above), anyway());
            assert_eq!(hint_of(above), Some(REPLACED));

            // One nobody shares cannot be fetched at all, and a camera recording is never fetched
            // whatever its kinds, so neither offers a pick.
            let dead = line_of(&body, "Alpha.2010.720p.WEB.DV.x265");
            assert_eq!(marks_of(dead), [NEVER]);
            assert!(text(dead).contains("Not ready: 0 sources"), "{dead}");
            let cam = line_of(&body, "Alpha.2010.1080p.HDCAM.DV.x265");
            assert!(marks_of(cam).is_empty(), "{cam}");
            for line in [dead, cam] {
                assert!(buttons_of(line).is_empty(), "{line}");
            }

            let lines = release_lines(&body);
            assert_eq!(name_of(lines[0]), "Alpha.2010.720p.WEB.x264");
            assert!(
                lines[1..].iter().all(|l| l.starts_with(" filtered")),
                "{body}"
            );

            let mut config = (*r.app.config.get()).clone();
            config.upgrade.interval_secs = 0;
            r.app.config.set(config);
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            for name in [
                "Alpha.2010.1080p.WEB.DV.x265",
                "Alpha.2010.2160p.WEB.DV.x265",
                "Alpha.2010.2160p.WEB.HDR.x265",
            ] {
                assert_eq!(
                    hint_of(line_of(&body, name)),
                    Some("The upgrade engine is off, so DMM does not replace it."),
                    "{name}"
                );
            }
            assert_eq!(
                hint_of(line_of(&body, "Alpha.2010.720p.WEB.x264")),
                None,
                "{body}"
            );
            reads_as_a_page_should(&body);
        }

        /// Rules 9 to 11 and 17 of the points design: the list stands in the order DMM fetches in,
        /// which is `acquire`'s own ranking of the same search under the same settings.
        #[tokio::test]
        async fn the_order_of_the_list_is_the_order_dmm_fetches_in() {
            use crate::points::{Codec, Picture};
            let results = vec![
                result(91, "Alpha.2010.1080p.REMUX.x265", "👤 90 💾 30 GB"),
                result(92, "Alpha.2010.1080p.BluRay.x265", "👤 5 💾 20 MB\nRD+"),
                result(93, "Alpha.2010.1080p.BluRay.x265.RUS", "👤 5 💾 12 GB\nRD+"),
                result(94, "Alpha.2010.720p.WEB.x264", "👤 5 💾 2 GB\nRD+"),
                result(95, "Alpha.2010.1080p.WEB.x264", "👤 5 💾 6 GB\nRD+"),
                result(96, "Alpha.2010.1080p.WEB.HDR.x264", "👤 5 💾 5 GB\nRD+"),
                result(97, "Alpha.2010.720p.WEB.SDR.x264", "👤 5 💾 9 GB\nRD+"),
            ];
            let (r, token, _) = film_list(results, |points| {
                // An admin who wants no HDR, and 720p before 1080p.
                points.hdr10.points = -500;
                points.p720.points = 2_000;
            })
            .await;
            // Its name promises SDR, and its file is HDR10.
            let video = crate::probe::Video {
                codec: Some(Codec::H264),
                picture: Some(Picture::Hdr10),
                ..Default::default()
            };
            read_before(&r.store, 97, "Alpha.2010.720p.WEB.SDR.x264", video).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let shown: Vec<String> = release_lines(&body).into_iter().map(name_of).collect();
            assert_eq!(
                shown,
                [
                    "Alpha.2010.720p.WEB.x264",
                    "Alpha.2010.720p.WEB.SDR.x264",
                    "Alpha.2010.1080p.WEB.x264",
                    "Alpha.2010.1080p.WEB.HDR.x264",
                    "Alpha.2010.1080p.BluRay.x265.RUS",
                    "Alpha.2010.1080p.BluRay.x265",
                    "Alpha.2010.1080p.REMUX.x265",
                ]
            );
            let config = r.app.config.get();
            let req = crate::tasks::build_acquire_request(
                &r.app.tmdb_client,
                1,
                MediaKind::Movie,
                None,
                None,
                Some("tt0000001".into()),
            )
            .await
            .unwrap()
            .unwrap();
            let fetched = r.app.engine.rank_candidates_under(&config, &req).await;
            let fetched: Vec<String> = fetched.unwrap().into_iter().map(|c| c.name).collect();
            assert_eq!(shown, fetched);
        }

        /// Rule 32 of the points design: a camera recording of a resolution on "Never", and a
        /// release of one that is not ready and that no one shares, are dropped for more than
        /// their kind, and offer nothing to press.
        #[tokio::test]
        async fn a_camera_recording_has_no_pick_anyway() {
            let results = vec![
                result(81, "Alpha.2010.2160p.HDCAM.x264", "👤 50 💾 9 GB\nRD+"),
                result(82, "Alpha.2010.2160p.WEB.x265", "👤 0 💾 9 GB"),
            ];
            let (r, _, _, token) = setup(results).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            assert_eq!(lines.len(), 2, "{body}");
            let camera = r#"<p class="filter">A camera recording</p>"#;
            assert!(lines[0].contains(camera), "{body}");
            assert_eq!(marks_of(lines[1]), ["Never fetched: 2160p"]);
            assert!(text(lines[1]).contains("Not ready: 0 sources"), "{body}");
            for line in lines {
                assert!(buttons_of(line).is_empty(), "{line}");
                assert!(!line.contains("DMM replaces it"), "{line}");
            }
            reads_as_a_page_should(&body);
        }

        /// Rule 33 of the releases design: "Pick anyway" is an admin's. A member's page has no box
        /// even when its address asks for the list, and a member's pick is refused and records
        /// nothing.
        #[tokio::test]
        async fn a_members_page_has_no_pick_anyway() {
            let (r, scraper, _, _) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let (status, body) = r.page("/ui/title/m/1?releases=1").await;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains("Pick anyway"), "{body}");
            assert!(!body.contains("Never fetched"), "{body}");
            assert!(!body.contains("DMM replaces it"), "{body}");
            let form = format!("hash={}&holds=film&over=1", hash(54));
            let resp = r.send(&r.token, "/ui/title/m/1/pick", &form).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(r.store.try_pick_requests().await.unwrap().is_empty());
            assert_eq!(scraper.call_count(), 0);
        }

        /// Rule 32 of the points design: "Pick anyway" records the pick as "Pick this release" does,
        /// with the releases it passes over. A form that still sends `over`, from a page drawn
        /// while there was a highest resolution, is taken like any other.
        #[tokio::test]
        async fn pick_anyway_records_a_pick_like_any_other() {
            let (r, _, _, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            listed(&r.store, &r.sam, SHOW, EntryOrigin::Ui, 10).await;
            let form = format!(
                "hash={}&holds=film&passed={}&over=1",
                hash(54),
                [51, 53, 52].map(hash).join(",")
            );
            let resp = r.send(&token, "/ui/title/m/1/pick", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(location(&resp), "/ui/title/m/1?did=picked");
            let form = format!("hash={}&holds=episode&season=2&episode=3", hash(61));
            let resp = r.send(&token, "/ui/title/s/2/pick", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            let requests = r.store.try_pick_requests().await.unwrap();
            let of = |n: u64| requests.iter().find(|q| q.hash == hash(n)).unwrap();
            assert_eq!(of(54).passed_over, [51, 53, 52].map(hash));
            assert!(of(61).passed_over.is_empty());
        }

        /// Rule 22: the list of an episode the search numbers differently says once, above the
        /// list, what number the search knows it by.
        #[tokio::test]
        async fn the_list_says_what_the_search_knows_the_episode_as() {
            let (r, _, _, token) = setup(film_results()).await;
            let numbering = crate::numbering::fixtures::money_heist();
            let row = crate::numbering::fixtures::row_in_force("tt0000002", numbering);
            r.store.put_numbering(2, row).await.unwrap();
            let body = page_as(&r, &token, "/ui/title/s/2?releases=1&season=3&episode=9").await;
            let said = r#"<p class="hint">The search knows this episode as S05E09.</p>"#;
            assert_eq!(body.matches(said).count(), 1, "{body}");
            let at = body.find(said).unwrap();
            assert!(at < body.find("releases found").unwrap(), "{body}");
            assert!(
                at < body.find(r#"<ol class="releases">"#).unwrap(),
                "{body}"
            );
            reads_as_a_page_should(&body);
        }

        /// Rule 22: a list says nothing of the search's numbers for an episode the search numbers
        /// as TMDB does, one the search has no counterpart of, an episode of a show with no
        /// translation, or a film.
        #[tokio::test]
        async fn an_episode_numbered_alike_says_nothing_of_the_search() {
            let (r, _, _, token) = setup(film_results()).await;
            let body = page_as(&r, &token, "/ui/title/s/2?releases=1&season=3&episode=9").await;
            assert!(!release_lines(&body).is_empty(), "{body}");
            assert!(!body.contains("The search knows"), "{body}");
            let numbering = crate::numbering::fixtures::money_heist();
            let row = crate::numbering::fixtures::row_in_force("tt0000002", numbering);
            r.store.put_numbering(2, row).await.unwrap();
            for path in [
                "/ui/title/s/2?releases=1&season=1&episode=1",
                "/ui/title/m/1?releases=1",
            ] {
                let body = page_as(&r, &token, path).await;
                assert!(!release_lines(&body).is_empty(), "{path}: {body}");
                assert!(!body.contains("The search knows"), "{path}: {body}");
            }
        }

        /// The hashes of the two copies of [`hold_a_copy_that_lost_its_episodes`], which differ in
        /// the part a copy's page is addressed by.
        fn lost_hash() -> String {
            "80".repeat(20)
        }

        fn first_hash() -> String {
            "81".repeat(20)
        }

        /// A copy of Bravo whose files name only episodes TMDB does not list, beside a copy of
        /// its first episode.
        async fn hold_a_copy_that_lost_its_episodes(r: &Rig) {
            use crate::torrents::fixtures::{added_directly, beside, episode_file, show};
            let lost = crate::torrents::FileRecord {
                numbering: crate::numbering::FileNumbering::NotInTmdb,
                ..beside("Bravo.S05E01.mkv", 1_000_000_000, MediaKind::Series, 2)
            };
            let lost = added_directly(vec![show(2, "Bravo", "2011")], vec![lost]);
            assert!(lost.lost_its_episodes(2));
            let first = added_directly(
                vec![show(2, "Bravo", "2011")],
                vec![episode_file(
                    "Bravo.S01E01.mkv",
                    1_000_000_000,
                    2,
                    &[(1, 1)],
                )],
            );
            crate::ui::model::test_support::hold_torrent(&r.store, &lost_hash(), lost).await;
            crate::ui::model::test_support::hold_torrent(&r.store, &first_hash(), first).await;
        }

        /// The sentence of a copy that lost its episodes (rule 13, ruling 28).
        const LOST: &str =
            "None of the episodes in this copy is one TMDB lists, so they are not in \
                            the library. Correct it if you know which they are.";

        /// Rule 13: an admin's page of a show lists a copy that lost its episodes once, after the
        /// show's other copies: its own line, which leads to the copy's page, with the sentence
        /// that says so under it.
        #[tokio::test]
        async fn a_copy_that_lost_its_episodes_is_listed_once() {
            let (r, _, _, token) = setup(film_results()).await;
            hold_a_copy_that_lost_its_episodes(&r).await;
            let body = page_as(&r, &token, "/ui/title/s/2").await;
            let lines = items(&body, "holds");
            assert_eq!(lines.len(), 2, "{body}");
            assert_eq!(body.matches(LOST).count(), 1, "{body}");
            let path = crate::ui::pages::copy::copy_path(&lost_hash());
            let link = format!(
                r#"<a href="{path}">Episodes not known · Unknown quality · added directly</a><p class="lost">{LOST}</p>"#
            );
            assert_eq!(lines[1], link, "{body}");
            assert_eq!(body.matches(&path).count(), 1, "{body}");
            assert!(text(lines[0]).starts_with("1 episode, season 1"), "{body}");
            reads_as_a_page_should(&body);
        }

        /// Rule 13: an admin's page of a show with several copies that lost their episodes draws
        /// their lines together and says once, after the last, that none of their episodes is one
        /// TMDB lists.
        #[tokio::test]
        async fn several_copies_that_lost_their_episodes_are_said_so_once() {
            use crate::torrents::fixtures::{added_directly, beside, show};
            const SEVERAL: &str = "None of the episodes in these copies is one TMDB lists, so \
                                   they are not in the library. Correct them if you know which \
                                   they are.";
            let (r, _, _, token) = setup(film_results()).await;
            hold_a_copy_that_lost_its_episodes(&r).await;
            let second = crate::torrents::FileRecord {
                numbering: crate::numbering::FileNumbering::NotInTmdb,
                ..beside("Bravo.S05E02.mkv", 1_000_000_000, MediaKind::Series, 2)
            };
            let second = added_directly(vec![show(2, "Bravo", "2011")], vec![second]);
            assert!(second.lost_its_episodes(2));
            let second_hash = "82".repeat(20);
            crate::ui::model::test_support::hold_torrent(&r.store, &second_hash, second).await;

            let body = page_as(&r, &token, "/ui/title/s/2").await;
            let lines = items(&body, "holds");
            assert_eq!(lines.len(), 3, "{body}");
            assert_eq!(body.matches("None of the episodes").count(), 1, "{body}");
            assert!(!body.contains(LOST), "{body}");
            assert!(!lines[1].contains("None of the episodes"), "{body}");
            for hash in [lost_hash(), second_hash] {
                let path = crate::ui::pages::copy::copy_path(&hash);
                assert!(lines[1..].iter().any(|l| l.contains(&path)), "{body}");
            }
            assert!(
                lines[2].ends_with(&format!(r#"<p class="lost">{SEVERAL}</p>"#)),
                "{body}"
            );
            reads_as_a_page_should(&body);
        }

        /// Rule 13, review of task 9: the line of a copy that lost its episodes says what any
        /// copy's line says on an admin's page, how far an open pick of it has got and what of it
        /// was marked as bad, so a pick of such a copy is said on the page.
        #[tokio::test]
        async fn a_copy_that_lost_its_episodes_says_its_pick_and_its_mark() {
            let (r, _, _, token) = setup(film_results()).await;
            hold_a_copy_that_lost_its_episodes(&r).await;
            let show = TitleRef {
                kind: MediaKind::Series,
                tmdb_id: 2,
            };
            let scope = PickScope {
                title: show,
                episode: Some((1, 1)),
            };
            r.store
                .put_pick_request(pick_of(scope, &lost_hash(), PickState::Checking))
                .await
                .unwrap();
            r.store
                .turn_away(vec![TurnedAwayRow {
                    hash: lost_hash(),
                    titles: vec![show],
                    ..row(80, None, Scope::Everything, Reason::PoorSound, 5)
                }])
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/s/2").await;
            let lines = items(&body, "holds");
            assert_eq!(lines.len(), 2, "{body}");
            assert_eq!(
                text(lines[1]),
                format!("Episodes not known · Unknown quality · Picked for S01E01: being checked · marked as bad {LOST}"),
                "{body}"
            );
            assert_eq!(body.matches(LOST).count(), 1, "{body}");
            reads_as_a_page_should(&body);
        }

        /// Rule 13: a member's page says nothing of a copy that lost its episodes, and lists the
        /// show's other copies as before.
        #[tokio::test]
        async fn a_members_page_says_nothing_of_a_copy_that_lost_its_episodes() {
            let (r, _, _, _) = setup(film_results()).await;
            hold_a_copy_that_lost_its_episodes(&r).await;
            let (status, body) = r.page("/ui/title/s/2").await;
            assert_eq!(status, StatusCode::OK);
            let lines = items(&body, "holds");
            assert_eq!(lines.len(), 1, "{body}");
            assert!(text(lines[0]).starts_with("1 episode, season 1"), "{body}");
            assert!(!body.contains("None of the episodes"), "{body}");
            assert!(!body.contains("Episodes not known"), "{body}");
            assert!(!body.contains("/ui/copy/"), "{body}");
        }

        /// Rule 13: a member's page of a show whose only copy lost its episodes draws no box of
        /// what the library holds, which would stand empty; an admin's page draws it, with the
        /// sentence that leads to the copy.
        #[tokio::test]
        async fn a_members_page_draws_no_empty_box_for_a_copy_that_lost_its_episodes() {
            use crate::torrents::fixtures::{added_directly, beside, show};
            let (r, _, _, token) = setup(film_results()).await;
            let lost = crate::torrents::FileRecord {
                numbering: crate::numbering::FileNumbering::NotInTmdb,
                ..beside("Bravo.S05E01.mkv", 1_000_000_000, MediaKind::Series, 2)
            };
            let lost = added_directly(vec![show(2, "Bravo", "2011")], vec![lost]);
            crate::ui::model::test_support::hold_torrent(&r.store, &lost_hash(), lost).await;
            let (status, body) = r.page("/ui/title/s/2").await;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains("What the library holds"), "{body}");
            assert!(!body.contains(r#"class="box holds""#), "{body}");
            reads_as_a_page_should(&body);
            let admin = page_as(&r, &token, "/ui/title/s/2").await;
            assert_eq!(items(&admin, "holds").len(), 1, "{admin}");
        }

        /// The wording rules: a title TMDB gives no IMDB id cannot be searched, and its box says
        /// so as the pages word such a title, searching nothing.
        #[tokio::test]
        async fn a_title_with_incomplete_details_cannot_be_searched() {
            let (r, scraper, _, token) = setup(film_results()).await;
            known(&r.store, MediaType::Movie, 3, "Charlie", None).await;
            let body = page_as(&r, &token, "/ui/title/m/3?releases=1").await;
            assert!(
                body.contains(
                    r#"<p class="problem" role="alert">This title cannot be searched: its details are incomplete.</p>"#
                ),
                "{body}"
            );
            assert_eq!(scraper.call_count(), 0);
            reads_as_a_page_should(&body);
        }

        /// The film and the show each held by a copy under another IMDB id than the title record's,
        /// `tt0000011` and `tt0000022`, both turned away for everything. Neither torrent is among
        /// the stored details, so what can be fetched is checked for both titles.
        async fn hold_under_other_ids(r: &Rig) {
            use crate::torrents::fixtures::{added_directly, episode_file, film, film_file, show};
            use crate::turned_away::fixtures::row;
            let mut alpha = film(1, "Alpha", "2010");
            alpha.imdb_id = "tt0000011".into();
            let mut bravo = show(2, "Bravo", "2011");
            bravo.imdb_id = "tt0000022".into();
            let film = film_file("Alpha.mkv", 1_000_000, 1);
            let episode = episode_file("Bravo.S03E09.mkv", 1_000_000, 2, &[(3, 9)]);
            for (n, title, file) in [(71, alpha, film), (72, bravo, episode)] {
                let record = added_directly(vec![title], vec![file]);
                r.store.put_torrent(hash(n), record).await.unwrap();
                let turned_away = row(&hash(n), Scope::Everything, vec![], 1);
                r.store.turn_away(vec![turned_away]).await.unwrap();
            }
        }

        /// The release list and the check of what can be fetched search by the IMDB id a fetch
        /// searches by, a copy's before the title record's, so a show's translation is found.
        #[tokio::test]
        async fn both_searches_of_the_page_take_the_imdb_id_of_a_copy() {
            let (r, scraper, _, token) = setup(film_results()).await;
            hold_under_other_ids(&r).await;
            for (path, asked) in [
                ("m/1?releases=1", ("tt0000011", None, None)),
                (
                    "s/2?releases=1&season=3&episode=9",
                    ("tt0000022", Some(3), Some(9)),
                ),
                ("m/1/availability", ("tt0000011", None, None)),
                ("s/2/availability", ("tt0000022", Some(1), Some(1))),
            ] {
                let before = scraper.call_count();
                page_as(&r, &token, &format!("/ui/title/{path}")).await;
                let (id, season, episode) = asked;
                let asked = (id.to_string(), season, episode);
                assert_eq!(scraper.finds()[before..], [asked], "{path}");
            }
        }

        /// Records that cannot be read read as none, as the rest of the page takes them, so both
        /// searches go by the title record's id.
        #[tokio::test]
        async fn both_searches_take_the_title_records_id_when_the_copies_cannot_be_read() {
            let (r, scraper, _, token) = setup(film_results()).await;
            hold_under_other_ids(&r).await;
            r.store.make_json_table_unreadable("torrents");
            page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            page_as(&r, &token, "/ui/title/m/1/availability").await;
            assert_eq!(scraper.asked(), ["tt0000001"; 2]);
        }

        /// A search that never answers.
        struct Stalls;

        #[async_trait::async_trait]
        impl Scraper for Stalls {
            async fn find(
                &self,
                _imdb_id: &str,
                _kind: MediaKind,
                _season: Option<u32>,
                _episode: Option<u32>,
            ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
                std::future::pending().await
            }
        }

        /// The list is bounded as a whole: a search that does not answer by then says so in place
        /// of the list. With the page's read of its title from TMDB before it, the request ends
        /// inside the minute after which `app.js` puts a waiting button back, so the button comes
        /// back only once the page has answered.
        #[tokio::test]
        async fn a_search_that_does_not_answer_in_time_says_so() {
            assert!(include_str!("../static/app.js").contains("var GIVE_UP = 60000;"));
            assert!(
                crate::ui::pages::TMDB_WAIT + crate::ui::pages::LIST_WAIT < Duration::from_secs(60)
            );
            let r = rig(Arc::new(Stalls)).await;
            known(&r.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
            let ada = person(&r.store, "Ada", Role::Admin).await;
            let token = session(&r.store, &ada).await;
            let ui = UiService::new(r.app.clone()).with_list_wait(Duration::from_millis(200));
            let page = ui.handle(signed(get("/ui/title/m/1?releases=1"), &token));
            let resp = tokio::time::timeout(Duration::from_secs(5), page)
                .await
                .expect("the page came within its bound");
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"<p class="problem" role="alert">The search took too long. Try again.</p>"#
                ),
                "{body}"
            );
            reads_as_a_page_should(&body);
        }

        /// "Allow again" on a film's line sends only the scope a film's page reads: "all" for its
        /// row of everything, and nothing for a row of an episode of a show that has the film's
        /// number. A row that does not decode refuses its release for everything (decision 11);
        /// its line offers "Allow again", which deletes it.
        #[tokio::test]
        async fn allow_again_on_a_line_sends_only_what_the_page_reads() {
            let (r, _, _, token) = setup(film_results()).await;
            let store = &r.store;
            listed(store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            store
                .turn_away(vec![
                    row(52, None, Scope::Everything, Reason::PoorSound, 100),
                    row(
                        52,
                        None,
                        Scope::Episode {
                            show: 1,
                            season: 1,
                            episode: 3,
                        },
                        Reason::PoorSound,
                        100,
                    ),
                ])
                .await
                .unwrap();
            store.put_raw_row("turned_away", &hash(53), b"not a row");
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let lines = release_lines(&body);
            let of = |name: &str| {
                *lines
                    .iter()
                    .find(|l| name_of(l) == name)
                    .unwrap_or_else(|| panic!("no {name} in {body}"))
            };
            let turned = of("Alpha.2010.1080p.BluRay.x265");
            assert_eq!(buttons_of(turned), vec!["Allow again"]);
            assert!(
                turned.contains(r#"<input type="hidden" name="scope" value="all">"#),
                "{turned}"
            );
            assert!(!turned.contains("S01E03"), "{turned}");
            let unreadable = of("Alpha.2010.720p.WEB.x264.RUS");
            assert_eq!(marks_of(unreadable), vec!["Never fetched"]);
            assert_eq!(buttons_of(unreadable), vec!["Allow again"]);
            for n in [52, 53] {
                let form = format!("hash={}&scope=all", hash(n));
                let resp = r.send(&token, "/ui/title/m/1/allow", &form).await;
                assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{n}");
            }
            let turned = store.try_turned_away().await.unwrap();
            assert!(turned.unreadable.is_empty(), "{turned:?}");
            // The row of the show's episode is no row of this film's, and stays.
            assert_eq!(turned.of(&hash(52)).len(), 1);
        }

        /// The id of the name of `line`, which its buttons are described by.
        fn name_id(line: &str) -> String {
            let tag = line
                .split(r#"<p class="name""#)
                .nth(1)
                .and_then(|s| s.split('>').next())
                .unwrap_or_else(|| panic!("no name in {line}"));
            tag.split(r#"id=""#)
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or_else(|| panic!("no id in {tag}"))
                .to_string()
        }

        /// Each button of a line, and of a row of the releases turned away, is described by the
        /// release's name, and so is "How it scored", so a screen reader that moves from one to the
        /// next names the release.
        #[tokio::test]
        async fn each_button_is_described_by_its_releases_name() {
            let (r, _, _, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            r.store
                .turn_away(vec![row(
                    52,
                    Some("Alpha.2010.1080p.BluRay.x265"),
                    Scope::Everything,
                    Reason::PoorSound,
                    100,
                )])
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/m/1?releases=1").await;
            let mut ids = HashSet::new();
            let lines: Vec<&str> = release_lines(&body)
                .into_iter()
                .chain(items(&body, "turned-away"))
                .collect();
            assert_eq!(lines.len(), 6, "{body}");
            for line in lines {
                let id = name_id(line);
                assert!(ids.insert(id.clone()), "{id} twice: {body}");
                let opened = line.matches("<button").count() + line.matches("<summary").count();
                let described = line.matches(&format!(r#"aria-describedby="{id}""#)).count();
                assert_eq!(opened, described, "{line}");
            }
            reads_as_a_page_should(&body);
        }

        // ── step 2: the changes ───────────────────────────────────────────────

        /// Rule 10: a pick records a request with the releases passed over, and leads back to the
        /// title's page, which says so.
        #[tokio::test]
        async fn a_pick_records_a_request_and_leads_back_to_the_title() {
            let (r, scraper, ada, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            listed(&r.store, &r.sam, SHOW, EntryOrigin::Ui, 10).await;
            let form = format!(
                "hash={}&holds=film&passed={},{}",
                hash(52),
                hash(51),
                hash(53)
            );
            let resp = r.send(&token, "/ui/title/m/1/pick", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(location(&resp), "/ui/title/m/1?did=picked");
            let requests = r.store.try_pick_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let req = &requests[0];
            assert_eq!(req.scope, film_scope());
            assert_eq!(req.hash, hash(52));
            assert_eq!(req.holds, Holds::Film);
            assert_eq!(req.passed_over, vec![hash(51), hash(53)]);
            assert_eq!(
                (req.by.as_str(), req.by_name.as_str()),
                (ada.id.as_str(), "Ada")
            );
            assert_eq!(req.state, PickState::Waiting);
            // It searches nothing itself: the pick job takes it up.
            assert_eq!(scraper.call_count(), 0);
            let body = page_as(&r, &token, "/ui/title/m/1?did=picked").await;
            assert!(
                body.contains(
                    r#"<p class="notice good" role="status">DMM fetches the release you picked. This page says how far it has got.</p>"#
                ),
                "{body}"
            );
            // A show's pick names its episode and leads back to it.
            let form = format!(
                "hash={}&holds=season-2&season=2&episode=3&passed=",
                hash(62)
            );
            let resp = r.send(&token, "/ui/title/s/2/pick", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                location(&resp),
                "/ui/title/s/2?did=picked&season=2&episode=3"
            );
            let requests = r.store.try_pick_requests().await.unwrap();
            let show = requests.iter().find(|q| q.hash == hash(62)).unwrap();
            assert_eq!(show.scope.episode, Some((2, 3)));
            assert_eq!(show.holds, Holds::Season(2));
            assert!(show.passed_over.is_empty());
        }

        /// Decisions 7, 8 and 14, rules 6, 8 and 32: a pick of a release turned away, moved away
        /// by a correction or of several seasons is refused with 409; one with a malformed hash or
        /// more than 200 releases passed over with 400; one while a pick of the scope is on its
        /// way with decision 7's sentence. None records anything.
        #[tokio::test]
        async fn a_pick_that_cannot_be_is_refused_and_records_nothing() {
            let (r, _, _, token) = setup(film_results()).await;
            let store = &r.store;
            listed(store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            store
                .turn_away(vec![row(
                    56,
                    None,
                    Scope::Everything,
                    Reason::PoorSound,
                    100,
                )])
                .await
                .unwrap();
            store
                .put_corrections(
                    hash(57),
                    vec![crate::corrections::fixtures::correction(
                        "Alpha.mkv",
                        10,
                        crate::torrents::Placement::Film { tmdb_id: 1 },
                        crate::torrents::Placement::Film { tmdb_id: 12 },
                    )],
                )
                .await
                .unwrap();
            let many = (0..201).map(hash).collect::<Vec<_>>().join(",");
            for (path, form, status) in [
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}&holds=film", hash(56)),
                    StatusCode::CONFLICT,
                ),
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}&holds=film", hash(57)),
                    StatusCode::CONFLICT,
                ),
                (
                    "/ui/title/s/2/pick",
                    format!("hash={}&holds=seasons-1-4&season=2&episode=3", hash(63)),
                    StatusCode::CONFLICT,
                ),
                (
                    "/ui/title/m/1/pick",
                    "hash=xyz&holds=film".to_string(),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}", hash(52)),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}&holds=film&passed={many}", hash(52)),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}&holds=film&passed=abc", hash(52)),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    "/ui/title/s/2/pick",
                    format!("hash={}&holds=episode", hash(61)),
                    StatusCode::BAD_REQUEST,
                ),
            ] {
                let resp = r.send(&token, path, &form).await;
                assert_eq!(resp.status(), status, "{path} {form}");
                reads_as_a_page_should(&body_text(resp).await);
            }
            assert!(store.try_pick_requests().await.unwrap().is_empty());

            store
                .put_pick_request(pick_of(film_scope(), &hash(51), PickState::Checking))
                .await
                .unwrap();
            let resp = r
                .send(
                    &token,
                    "/ui/title/m/1/pick",
                    &format!("hash={}&holds=film", hash(52)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = body_text(resp).await;
            assert!(
                body.contains("A pick of this is still on its way. Pick again once it is done."),
                "{body}"
            );
            let requests = store.try_pick_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].hash, hash(51));
        }

        /// Rule 33: every change of the box is an admin's; a member is refused with 403 and
        /// nothing changes.
        #[tokio::test]
        async fn a_member_is_refused_every_change() {
            let (r, scraper, _, _) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            r.store
                .turn_away(vec![row(
                    56,
                    None,
                    Scope::Everything,
                    Reason::PoorSound,
                    100,
                )])
                .await
                .unwrap();
            for (path, form) in [
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}&holds=film", hash(52)),
                ),
                ("/ui/title/m/1/never", format!("hash={}", hash(52))),
                (
                    "/ui/title/m/1/allow",
                    format!("hash={}&scope=all", hash(56)),
                ),
            ] {
                let resp = r.send(&r.token, path, &form).await;
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
                let body = body_text(resp).await;
                assert!(!body.contains(&hash(52)), "{body}");
            }
            assert!(r.store.try_pick_requests().await.unwrap().is_empty());
            let turned = r.store.try_turned_away().await.unwrap();
            assert_eq!(turned.rows.len(), 1);
            assert_eq!(turned.of(&hash(56)).len(), 1);
            assert_eq!(scraper.call_count(), 0);
        }

        /// A change asked for by a visitor who is not signed in is refused, and writes nothing.
        #[tokio::test]
        async fn a_signed_out_change_is_refused_and_writes_nothing() {
            let (r, scraper, _, _) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            r.store
                .turn_away(vec![row(
                    56,
                    None,
                    Scope::Everything,
                    Reason::PoorSound,
                    100,
                )])
                .await
                .unwrap();
            let before = r.store.try_turned_away().await.unwrap();
            for (path, form) in [
                (
                    "/ui/title/m/1/pick",
                    format!("hash={}&holds=film", hash(52)),
                ),
                ("/ui/title/m/1/never", format!("hash={}", hash(52))),
                (
                    "/ui/title/m/1/allow",
                    format!("hash={}&scope=all", hash(56)),
                ),
            ] {
                let resp = r.ui.handle(post(path, &form)).await;
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
                let body = body_text(resp).await;
                assert!(body.contains("You are not signed in."), "{body}");
            }
            assert!(r.store.try_pick_requests().await.unwrap().is_empty());
            assert_eq!(r.store.try_turned_away().await.unwrap(), before);
            assert_eq!(scraper.call_count(), 0);
        }

        /// Each notice of a change is shown only while what it says holds, so an address typed
        /// by hand says nothing false: "allowed" needs the release no longer turned away for the
        /// scopes allowed, and "never" the release turned away.
        #[tokio::test]
        async fn a_notice_typed_by_hand_says_nothing_false() {
            let (r, _, _, token) = setup(film_results()).await;
            r.store
                .turn_away(vec![row(
                    52,
                    None,
                    Scope::Everything,
                    Reason::TurnedAway,
                    100,
                )])
                .await
                .unwrap();
            for query in [
                "did=allowed".to_string(),
                format!("did=allowed&hash={}&scope=all", hash(52)),
                "did=never".to_string(),
                format!("did=never&hash={}", hash(53)),
            ] {
                let body = page_as(&r, &token, &format!("/ui/title/m/1?{query}")).await;
                assert!(!body.contains(r#"class="notice"#), "{query}: {body}");
            }
            // A release of one title that the library does not hold says only that.
            let body = page_as(
                &r,
                &token,
                &format!("/ui/title/m/1?did=never&hash={}", hash(52)),
            )
            .await;
            assert!(
                body.contains(r#"<p class="notice good" role="status">DMM never fetches that release again.</p>"#),
                "{body}"
            );
            let form = format!("hash={}&scope=all", hash(52));
            let resp = r.send(&token, "/ui/title/m/1/allow", &form).await;
            let back = location(&resp);
            assert_eq!(
                back,
                format!("/ui/title/m/1?did=allowed&hash={}&scope=all", hash(52))
            );
            let body = page_as(&r, &token, back).await;
            assert!(
                body.contains(
                    r#"<p class="notice good" role="status">DMM may fetch that release again.</p>"#
                ),
                "{body}"
            );
        }

        /// Rule 27 and decision 10: "Never fetch this" turns the release away for everything, as
        /// "Turned away", under this title and the titles its record holds, with its name, and
        /// fetches nothing; "Allow again" deletes the row and fetches nothing (rule 31).
        #[tokio::test]
        async fn never_fetch_this_turns_a_release_away_and_allow_again_undoes_it() {
            use crate::torrents::fixtures::{fetched, film, film_file};
            let (r, scraper, ada, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            let set = fetched(
                &film(1, "Alpha", "2010"),
                vec![film(1, "Alpha", "2010"), film(12, "Lima", "2010")],
                vec![
                    film_file("Alpha.mkv", 8_000_000_000, 1),
                    film_file("Lima.mkv", 8_000_000_000, 12),
                ],
            );
            crate::ui::model::test_support::hold_torrent(&r.store, &hash(52), set).await;
            let form = format!("hash={}&name=Alpha.2010.1080p.BluRay.x265", hash(52));
            let resp = r.send(&token, "/ui/title/m/1/never", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                location(&resp),
                format!("/ui/title/m/1?did=never&hash={}", hash(52))
            );
            let turned = r.store.try_turned_away().await.unwrap();
            let rows = turned.of(&hash(52));
            assert_eq!(rows.len(), 1);
            let stored = &rows[0];
            assert_eq!(stored.scope, Scope::Everything);
            assert_eq!(stored.reason, Reason::TurnedAway);
            assert_eq!(stored.name.as_deref(), Some("Alpha.2010.1080p.BluRay.x265"));
            assert_eq!(
                (stored.by.as_str(), stored.by_name.as_str()),
                (ada.id.as_str(), "Ada")
            );
            let mut titles = stored.titles.clone();
            titles.sort_by_key(|t| t.tmdb_id);
            assert_eq!(
                titles,
                vec![
                    TitleRef {
                        kind: MediaKind::Movie,
                        tmdb_id: 1
                    },
                    TitleRef {
                        kind: MediaKind::Movie,
                        tmdb_id: 12
                    },
                ]
            );
            // The release is a set the library holds, so the notice says so, and that a replacement
            // is fetched, in the copy page's words.
            let body = page_as(&r, &token, location(&resp)).await;
            assert!(
                body.contains(r#"<p class="notice good" role="status">DMM never fetches that set again, for any of its titles. DMM fetches a replacement and keeps this copy until one passes its checks.</p>"#),
                "{body}"
            );

            let form = format!("hash={}&scope=all", hash(52));
            let resp = r.send(&token, "/ui/title/m/1/allow", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                location(&resp),
                format!("/ui/title/m/1?did=allowed&hash={}&scope=all", hash(52))
            );
            assert!(r
                .store
                .try_turned_away()
                .await
                .unwrap()
                .of(&hash(52))
                .is_empty());
            let body = page_as(&r, &token, location(&resp)).await;
            assert!(
                body.contains(
                    r#"<p class="notice good" role="status">DMM may fetch that release again.</p>"#
                ),
                "{body}"
            );
            assert_eq!(scraper.call_count(), 0);
            assert!(r.store.try_pick_requests().await.unwrap().is_empty());
            // A malformed hash or scope is refused.
            for form in [
                "hash=xyz&scope=all".to_string(),
                format!("hash={}&scope=x", hash(52)),
            ] {
                let resp = r.send(&token, "/ui/title/m/1/allow", &form).await;
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{form}");
            }
        }

        /// Ruling AF of the unread-files plan: "Never fetch this" ends every decision to keep a file
        /// of the release it turns away, from a film's page and from an episode of a show, and
        /// leaves another release's alone.
        #[tokio::test]
        async fn never_fetch_this_ends_the_keeps_of_the_release() {
            use crate::torrents::fixtures::{episode_file, fetched, film, film_file, show};
            let (r, _, _, token) = setup(film_results()).await;
            let keep = |path: &str| {
                let keep = crate::languages::Keep {
                    by: "a1".into(),
                    by_name: "Ada".into(),
                    at: 1,
                    bytes: 1,
                    ended_for: vec![],
                    slots: Vec::new(),
                };
                (path.to_string(), keep)
            };
            let alpha = fetched(
                &film(1, "Alpha", "2010"),
                vec![film(1, "Alpha", "2010")],
                vec![film_file("Alpha.mkv", 8_000_000_000, 1)],
            );
            crate::ui::model::test_support::hold_torrent(&r.store, &hash(52), alpha).await;
            let a_show = show(7, "Seven", "2019");
            let files = vec![
                episode_file("S01E01.mkv", 1, 7, &[(1, 1)]),
                episode_file("S01E02.mkv", 1, 7, &[(1, 2)]),
            ];
            let pack = fetched(&a_show, vec![a_show.clone()], files);
            crate::ui::model::test_support::hold_torrent(&r.store, &hash(53), pack).await;
            r.store
                .keep_files(hash(52), vec![keep("Alpha.mkv")])
                .await
                .unwrap();
            r.store
                .keep_files(hash(53), vec![keep("S01E01.mkv"), keep("S01E02.mkv")])
                .await
                .unwrap();
            r.store
                .keep_files(hash(54), vec![keep("Other.mkv")])
                .await
                .unwrap();
            let kept = || async {
                let mut hashes: Vec<String> =
                    r.store.try_all_keeps().await.unwrap().into_keys().collect();
                hashes.sort_unstable();
                hashes
            };

            let resp = r
                .send(&token, "/ui/title/m/1/never", &format!("hash={}", hash(52)))
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(kept().await, [hash(53), hash(54)]);

            let form = format!("hash={}&season=1&episode=2", hash(53));
            let resp = r.send(&token, "/ui/title/s/7/never", &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(kept().await, [hash(54)]);
            assert!(!r
                .store
                .try_turned_away()
                .await
                .unwrap()
                .of(&hash(53))
                .is_empty());
        }

        /// Rule 32 and ruling 25: a title that is leaving, that only came along inside a set, or
        /// that nobody lists and the library does not hold as its own offers no pick and refuses
        /// one. A title the library holds as its own, on no list, still offers one.
        #[tokio::test]
        async fn a_title_leaving_only_come_along_or_unlisted_offers_no_pick() {
            use crate::torrents::fixtures::{fetched, film, film_file};
            let (r, _, _, token) = setup(film_results()).await;
            known(&r.store, MediaType::Movie, 13, "Mike", Some("tt0000013")).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            r.store
                .apply_list_changes(
                    vec![ListChange::Remove {
                        user_id: r.sam.id.clone(),
                        media_type: MediaType::Movie,
                        tmdb_id: 1,
                        reason: LeftReason::Removed,
                    }],
                    crate::now_unix_secs(),
                )
                .await
                .unwrap();
            hold_film(&r.store, 51).await;
            let set = fetched(
                &film(3, "Charlie", "2010"),
                vec![film(3, "Charlie", "2010"), film(12, "Lima", "2010")],
                vec![
                    film_file("Charlie.mkv", 8_000_000_000, 3),
                    film_file("Lima.mkv", 8_000_000_000, 12),
                ],
            );
            crate::ui::model::test_support::hold_torrent(&r.store, &hash(70), set).await;
            for (id, why) in [
                (1, "Nothing can be picked for a title that is leaving."),
                (
                    12,
                    "Nothing can be picked for a title that only came with another one.",
                ),
                (13, "Nothing can be picked for a title nobody lists."),
            ] {
                let body = page_as(&r, &token, &format!("/ui/title/m/{id}?releases=1")).await;
                let lines = release_lines(&body);
                assert!(!lines.is_empty(), "{body}");
                assert!(!body.contains("Pick this release"), "{body}");
                assert!(body.contains(why), "{body}");
                let resp = r
                    .send(
                        &token,
                        &format!("/ui/title/m/{id}/pick"),
                        &format!("hash={}&holds=film", hash(52)),
                    )
                    .await;
                assert_eq!(resp.status(), StatusCode::CONFLICT, "{id}");
                assert!(body_text(resp).await.contains(why), "{id}");
            }
            assert!(r.store.try_pick_requests().await.unwrap().is_empty());
            // Once the library holds Mike as its own, still on no list, it waits for the designated
            // user and offers a pick.
            let own = fetched(
                &film(13, "Mike", "2010"),
                vec![film(13, "Mike", "2010")],
                vec![film_file("Mike.mkv", 8_000_000_000, 13)],
            );
            crate::ui::model::test_support::hold_torrent(&r.store, &hash(71), own).await;
            let body = page_as(&r, &token, "/ui/title/m/13?releases=1").await;
            assert!(body.contains("Pick this release"), "{body}");
        }

        /// Rule 32 needs the records to tell a title that only came along inside a set: a pick
        /// whose records cannot be read answers 503 and records nothing, rather than taking an
        /// unread library for an empty one.
        #[tokio::test]
        async fn a_pick_whose_records_cannot_be_read_answers_503_and_records_nothing() {
            use crate::torrents::fixtures::{fetched, film, film_file};
            let (r, _, _, token) = setup(film_results()).await;
            let set = fetched(
                &film(3, "Charlie", "2010"),
                vec![film(3, "Charlie", "2010"), film(12, "Lima", "2010")],
                vec![
                    film_file("Charlie.mkv", 8_000_000_000, 3),
                    film_file("Lima.mkv", 8_000_000_000, 12),
                ],
            );
            crate::ui::model::test_support::hold_torrent(&r.store, &hash(70), set).await;
            r.store.fail_torrent_reads_after(0);
            let resp = r
                .send(
                    &token,
                    "/ui/title/m/12/pick",
                    &format!("hash={}&holds=film", hash(52)),
                )
                .await;
            r.store.fail_torrent_reads_after(usize::MAX);
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = body_text(resp).await;
            assert!(
                body.contains("DMM could not read or save what it needed, so nothing was changed."),
                "{body}"
            );
            assert!(r.store.try_pick_requests().await.unwrap().is_empty());
        }

        /// Rule 34: before setup is finished, a pick is recorded and waits, and the title's page
        /// says so. The pages lead to setup until then, so the handlers are called as a request
        /// after setup would call them.
        #[tokio::test]
        async fn before_setup_a_pick_is_recorded_and_the_page_says_it_waits() {
            let f = before_setup(None).await;
            known(&f.store, MediaType::Movie, 1, "Alpha", Some("tt0000001")).await;
            // Before setup no title is on a list: the library's own copy makes it one to pick for.
            hold_film(&f.store, 51).await;
            let ada = person(&f.store, "Ada", Role::Admin).await;
            let ctx = || Ctx {
                app: f.app.clone(),
                config: f.app.config.get(),
                user: ada.clone(),
                now: crate::now_unix_secs(),
                origin: None,
                posters: Arc::new(crate::ui::pages::library::PosterCache::new(1024)),
                checks: Arc::new(AvailabilityChecks::new(Duration::from_millis(10))),
                moves: Arc::new(crate::ui::pages::settings::PendingMoves::new()),
                tmdb_wait: Duration::from_millis(10),
                list_wait: Duration::from_millis(10),
            };
            let form = Form::parse(format!("hash={}&holds=film", hash(52)).as_bytes()).unwrap();
            let resp = crate::ui::pages::releases::pick(&ctx(), FILM, &form).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert_eq!(location(&resp), "/ui/title/m/1?did=pick-waits");
            assert_eq!(f.store.try_pick_requests().await.unwrap().len(), 1);
            let resp = show(&ctx(), FILM, false, Some("did=pick-waits")).await;
            let body = body_text(resp).await;
            assert!(
                body.contains(
                    r#"<p class="notice" role="status">Picks wait until setup is finished.</p>"#
                ),
                "{body}"
            );
        }

        // ── step 3: how far a pick has got ────────────────────────────────────

        /// Rule 21: the pick's line under "What the library holds", in the words of a fetch, and
        /// the card's ribbon "Fetching" while the pick is on its way and the title is held
        /// (decision 22).
        #[tokio::test]
        async fn a_picks_progress_is_said_on_its_line() {
            for (state, record, said) in [
                (PickState::Waiting, false, "Picked: waiting to be fetched"),
                (
                    PickState::Fetching { since: 1 },
                    true,
                    "Film · 1080p WEB · Picked: being fetched (42%)",
                ),
                (
                    PickState::Checking,
                    true,
                    "Film · 1080p WEB · Picked: being checked",
                ),
                (
                    PickState::Passed { slot_files: vec![] },
                    true,
                    "Film · 1080p WEB · Picked: being checked",
                ),
            ] {
                let (r, _, _, token) = setup(film_results()).await;
                listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
                hold_film(&r.store, 51).await;
                if record {
                    let rec = copy(
                        FILM,
                        OwnedStatus::Pending,
                        Origin::Fetched,
                        Some((1080, 3_000)),
                        vec![],
                    );
                    r.store.put_owned(hash(52), rec).await.unwrap();
                    r.app.engine.note_download_progress(&hash(52), 42.7);
                }
                r.store
                    .put_pick_request(pick_of(film_scope(), &hash(52), state.clone()))
                    .await
                    .unwrap();
                let body = page_as(&r, &token, "/ui/title/m/1").await;
                let lines: Vec<String> = items(&body, "holds").into_iter().map(text).collect();
                assert!(lines.contains(&said.to_string()), "{state:?}: {lines:?}");
                assert!(
                    body.contains(
                        r#"<span class="ribbon ribbon-fetch" aria-hidden="true">Fetching</span>"#
                    ),
                    "{state:?}: {body}"
                );
                reads_as_a_page_should(&body);
                // A member reads no pick.
                let (_, body) = r.page("/ui/title/m/1").await;
                assert!(!body.contains("Picked"), "{body}");
            }
        }

        /// Rule 21, ruling 26: a pick of the copy the library already holds is checked where it
        /// is, so its line says it is being checked from the start, not fetched, and so does one
        /// that passed and waits to be swapped in.
        #[tokio::test]
        async fn a_pick_of_the_copy_held_waits_to_be_checked() {
            for state in [PickState::Waiting, PickState::Passed { slot_files: vec![] }] {
                let (r, _, _, token) = setup(film_results()).await;
                listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
                hold_film(&r.store, 51).await;
                r.store
                    .put_pick_request(pick_of(film_scope(), &hash(51), state.clone()))
                    .await
                    .unwrap();
                let body = page_as(&r, &token, "/ui/title/m/1").await;
                let lines: Vec<String> = items(&body, "holds").into_iter().map(text).collect();
                assert_eq!(
                    lines,
                    vec!["Film · 1080p BluRay · Picked: being checked".to_string()],
                    "{state:?}"
                );
                reads_as_a_page_should(&body);
            }
        }

        /// Rule 21: once the pick is swapped in, its copy's line ends "Picked"; a pick that failed
        /// says why, and that the library keeps the copy it had.
        #[tokio::test]
        async fn a_live_pick_is_marked_and_a_failed_one_says_why() {
            let (r, _, _, token) = setup(film_results()).await;
            listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
            hold_film(&r.store, 51).await;
            r.store
                .put_selection(
                    movie_slot(1),
                    SelectionEntry {
                        hash: hash(51),
                        file_path: "Alpha.mkv".into(),
                    },
                )
                .await
                .unwrap();
            r.store
                .put_slot_picks(vec![(
                    movie_slot(1),
                    SlotPick {
                        hash: hash(51),
                        passed_over: vec![],
                        by: "ada".into(),
                        at: 1,
                    },
                )])
                .await
                .unwrap();
            r.store
                .put_pick_request(pick_of(
                    film_scope(),
                    &hash(52),
                    PickState::Failed {
                        reason: "BadAudio".into(),
                        at: crate::now_unix_secs() - 60,
                    },
                ))
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/m/1").await;
            let lines: Vec<String> = items(&body, "holds").into_iter().map(text).collect();
            assert_eq!(
                lines,
                vec![
                    "Film · 1080p BluRay · fetched for a list · Picked".to_string(),
                    "The pick failed: its sound is not in the language set. The library keeps the copy it had.".to_string(),
                ]
            );
            // A failed pick is no pick on its way.
            assert!(!body.contains("ribbon-fetch"), "{body}");
            let (_, body) = r.page("/ui/title/m/1").await;
            assert!(!body.contains("Picked"), "{body}");
            assert!(!body.contains("The pick failed"), "{body}");
        }

        /// A copy marked as bad says so at the end of its line on an admin's page, as a pick does;
        /// a release turned away with "Never fetch this" was not marked, and a member's page says
        /// neither.
        #[tokio::test]
        async fn a_copy_marked_as_bad_says_so_on_its_line() {
            for (reason, said) in [
                (
                    Reason::PoorSound,
                    "Film · 1080p BluRay · fetched for a list · marked as bad",
                ),
                (
                    Reason::TurnedAway,
                    "Film · 1080p BluRay · fetched for a list",
                ),
            ] {
                let (r, _, _, token) = setup(film_results()).await;
                listed(&r.store, &r.sam, FILM, EntryOrigin::Ui, 10).await;
                hold_film(&r.store, 51).await;
                r.store
                    .turn_away(vec![row(51, None, Scope::Everything, reason, 5)])
                    .await
                    .unwrap();
                let body = page_as(&r, &token, "/ui/title/m/1").await;
                let lines: Vec<String> = items(&body, "holds").into_iter().map(text).collect();
                assert_eq!(lines, vec![said.to_string()], "{reason:?}");
                let (_, body) = r.page("/ui/title/m/1").await;
                assert!(!body.contains("marked as bad"), "{body}");
            }
        }

        // ── step 4: the releases turned away ──────────────────────────────────

        /// Rule 31: under the list box, the releases DMM never fetches for the title, each with its
        /// name, or the day it was turned away, never its hash; its reason, who and when, its
        /// episode for an episode's row, and "Allow again". A member sees none of it.
        #[tokio::test]
        async fn the_releases_turned_away_are_listed_with_allow_again() {
            let (r, _, _, token) = setup(film_results()).await;
            let now = crate::now_unix_secs();
            r.store
                .turn_away(vec![
                    row(
                        52,
                        Some("Alpha.2010.1080p.BluRay.x265"),
                        Scope::Everything,
                        Reason::PoorPicture,
                        now - 100,
                    ),
                    row(56, None, Scope::Everything, Reason::TurnedAway, now - 200),
                    TurnedAwayRow {
                        titles: vec![],
                        ..row(
                            61,
                            Some("Bravo.S01E03.1080p.WEB.x265"),
                            Scope::Episode {
                                show: 2,
                                season: 1,
                                episode: 3,
                            },
                            Reason::WrongLanguage,
                            now - 300,
                        )
                    },
                ])
                .await
                .unwrap();
            let body = page_as(&r, &token, "/ui/title/m/1").await;
            assert!(
                body.contains(r#"<section class="box turned-away"><h2>Releases DMM never fetches for this title</h2>"#),
                "{body}"
            );
            let rows: Vec<String> = items(&body, "turned-away").into_iter().map(text).collect();
            assert_eq!(
                rows,
                vec![
                    format!(
                        "Alpha.2010.1080p.BluRay.x265 Poor picture, by Ada on {} Allow again",
                        short_date(now - 100)
                    ),
                    format!(
                        "A release turned away on {} Turned away, by Ada Allow again",
                        short_date(now - 200)
                    ),
                ]
            );
            assert!(!readable(&body).contains(&hash(56)), "{body}");
            let rows = items(&body, "turned-away");
            assert!(
                rows[0].contains(r#"<input type="hidden" name="scope" value="all">"#),
                "{}",
                rows[0]
            );
            reads_as_a_page_should(&body);
            let body = page_as(&r, &token, "/ui/title/s/2").await;
            let rows: Vec<String> = items(&body, "turned-away").into_iter().map(text).collect();
            assert_eq!(
                rows,
                vec![format!(
                    "Bravo.S01E03.1080p.WEB.x265 S01E03: Wrong language, by Ada on {} Allow again",
                    short_date(now - 300)
                )]
            );
            assert!(
                items(&body, "turned-away")[0]
                    .contains(r#"<input type="hidden" name="scope" value="S01E03">"#),
                "{body}"
            );
            // Allowed again from an episode's row, the row goes.
            let resp = r
                .send(
                    &token,
                    "/ui/title/s/2/allow",
                    &format!("hash={}&scope=S01E03", hash(61)),
                )
                .await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER);
            assert!(r
                .store
                .try_turned_away()
                .await
                .unwrap()
                .of(&hash(61))
                .is_empty());

            let (_, body) = r.page("/ui/title/m/1").await;
            assert!(!body.contains("turned-away"), "{body}");
            assert!(!body.contains("Alpha.2010.1080p.BluRay.x265"), "{body}");
            assert!(!body.contains(&hash(52)), "{body}");
        }
    }
}
