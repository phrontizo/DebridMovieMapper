//! A pick (rules 10 to 21 of the releases design): an admin's choice of a release for a film or an
//! episode. The store keeps each pick as a request in its `pick_requests` table, keyed by what was
//! searched ([`PickScope::key`]), and each slot a pick filled as a mark in its `slot_picks` table,
//! which is live while the slot names the pick's hash.

use crate::acquire::Added;
use crate::app_state::AppState;
use crate::config::Config;
use crate::error::AppError;
use crate::now_unix_secs as now_secs;
use crate::rd_client::Torrent;
use crate::release::Holds;
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::{AcquireRequest, OwnedStatus};
use crate::torrents::{Origin, TitleCopy, TitleRef, TorrentRecord};
use crate::vfs::MediaType;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// What a pick was searched for: a film, or one episode of a show (rule 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickScope {
    pub title: TitleRef,
    /// `(season, episode)` for a show; `None` for a film.
    pub episode: Option<(u32, u32)>,
}

impl PickScope {
    /// The request's key in `pick_requests`: `m|<id>` for a film, `s|<id>|<season>|<episode>` for
    /// the episode of a show that was searched. One request per key (decision 7).
    pub fn key(&self) -> String {
        let id = self.title.tmdb_id;
        match (self.title.kind, self.episode) {
            (MediaKind::Movie, _) => format!("m|{id}"),
            (MediaKind::Series, Some((season, episode))) => format!("s|{id}|{season}|{episode}"),
            (MediaKind::Series, None) => format!("s|{id}"),
        }
    }
}

/// How far a pick has got (rule 21).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PickState {
    /// Recorded; the job has not added the release yet.
    Waiting,
    /// Added, and not yet ready at the debrid service; `since` is when it was added (unix seconds).
    Fetching { since: u64 },
    /// Ready, and being checked.
    Checking,
    /// Passed its checks; `slot_files` are the slots it fills, each with its file's path, for the
    /// job to swap in (decision 4).
    Passed { slot_files: Vec<(String, String)> },
    /// Failed; `reason` is the blacklist's reason, `at` when it failed (unix seconds).
    Failed { reason: String, at: u64 },
}

impl PickState {
    /// Whether the pick is on its way, so that another pick of its scope is refused (decision 7).
    pub fn in_flight(&self) -> bool {
        matches!(
            self,
            PickState::Fetching { .. } | PickState::Checking | PickState::Passed { .. }
        )
    }
}

/// A pick request, the `pick_requests` value (rule 10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickRequest {
    pub scope: PickScope,
    /// The release's hash, in lower case.
    pub hash: String,
    pub holds: Holds,
    /// The hashes ranked above it in the list it was picked from.
    pub passed_over: Vec<String>,
    /// The id of the admin who picked it.
    pub by: String,
    /// That admin's name then.
    pub by_name: String,
    /// When it was picked (unix seconds).
    pub at: u64,
    pub state: PickState,
    /// How many times the job found it `Fetching` with no copy, no staging intent and no
    /// blacklist entry, and put it back to waiting to fetch again (ruling 21).
    #[serde(default)]
    pub fetch_retakes: u32,
    /// When the check of its copy where it is was first put off (unix seconds), kept while the
    /// check goes on being put off, so the job can fail it once that has lasted a day (ruling 22).
    #[serde(default)]
    pub check_put_off_at: Option<u64>,
    /// The admin picked it above the resolution cap ("Pick anyway"): the job takes it only while
    /// the cap alone drops it, and its copy is a stopgap (rules 19 and 20 of the numbering design).
    /// `false` for a request stored before the field existed.
    #[serde(default)]
    pub over_the_cap: bool,
}

/// The mark of a pick on one slot it filled, the `slot_picks` value (rule 16). Live while the
/// slot's `selection` row names `hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotPick {
    /// The picked release's hash, in lower case.
    pub hash: String,
    /// The releases passed over for this slot, which the upgrade engine never moves it to (rule 17).
    pub passed_over: Vec<String>,
    /// The id of the admin who picked it.
    pub by: String,
    /// When it was picked (unix seconds).
    pub at: u64,
    /// The pick went over the resolution cap: the copy is a stopgap, which the upgrade engine
    /// replaces with any release within the cap, whatever its points (rule 12 of the points design).
    /// `false` for a mark stored before the field existed.
    #[serde(default)]
    pub over_the_cap: bool,
}

/// What [`request`] did with a pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Requested {
    /// Recorded; the pick job takes it up at once.
    Recorded,
    /// Refused: a pick of the same scope is on its way (decision 7).
    InFlight,
    /// Recorded, and it waits until first-start setup is finished (rule 34).
    SetupNotFinished,
}

/// Why no pick may be made for a title (rule 32, ruling 25).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotPickable {
    /// It is on no list and has a leaving time.
    Leaving,
    /// It is in the library only inside releases DMM fetched for other titles.
    CameAlong,
    /// It is on no list, and the library does not hold it at all.
    NobodyLists,
}

/// Whether a pick may be made for the title `key` (rules 20 and 32, ruling 25): it is on a list,
/// or the library holds it as its own and it is not leaving, so it waits for the designated user
/// ([`keeping::waiting_for_the_designated_user`]). A pick for any other title would be fetched for
/// a title DMM is not keeping, and its copy would then put the title on the designated user's
/// list. `lists` and `records` are the lists and every torrent record, both read whole.
///
/// [`keeping::waiting_for_the_designated_user`]: crate::keeping::waiting_for_the_designated_user
pub(crate) fn may_pick(
    key: &crate::keeping::TitleKey,
    lists: &crate::store::ListSnapshot,
    records: &[(String, TorrentRecord)],
) -> Result<(), NotPickable> {
    use crate::keeping;
    let (listed, leaving) = keeping::listed_and_leaving(lists);
    if listed.contains(key) {
        return Ok(());
    }
    if leaving.contains_key(key) {
        return Err(NotPickable::Leaving);
    }
    if keeping::waiting_for_the_designated_user(records, &listed, &leaving).contains(key) {
        return Ok(());
    }
    if keeping::only_came_along(records, key) {
        return Err(NotPickable::CameAlong);
    }
    Err(NotPickable::NobodyLists)
}

/// Record the pick `req` and wake the pick job, answering at once (rule 10): the job fetches,
/// checks and swaps it in on its own.
pub(crate) async fn request(app: &AppState, req: PickRequest) -> Result<Requested, AppError> {
    if !app.store.put_pick_request(req).await? {
        return Ok(Requested::InFlight);
    }
    app.pick_nudge.send_modify(|n| *n = n.wrapping_add(1));
    Ok(match app.store.setup_finished_at().await {
        Some(_) => Requested::Recorded,
        None => Requested::SetupNotFinished,
    })
}

/// How long a failed pick stays, for its title's page to say why (decision 18).
const FAILED_KEPT_SECS: u64 = 7 * 86_400;

/// The pick job's own reasons, beside the blacklist's (`failure_words` words them).
const NOT_OFFERED: &str = "NotOffered";
pub(crate) const TURNED_AWAY: &str = "TurnedAway";
const CORRECTED_AWAY: &str = "CorrectedAway";
const ADD_FAILED: &str = "AddFailed";
const NOT_A_COPY: &str = "NotACopy";
/// The pick's copy went, for a reason no check gave: the job's generic reason.
pub(crate) const GONE: &str = "Gone";
/// The release has no file for the film picked.
pub(crate) const FILM_MISSING: &str = "FilmMissing";
/// The probe could not read the tracks of the pick's file (a `VerifyResult::Accept`).
pub(crate) const UNVERIFIABLE: &str = "Unverifiable";
/// The probe could not fetch the pick's file for a day (`observe`'s verify deadline, and the
/// job's bound on a check put off, ruling 22).
const PROBE_UNFETCHABLE: &str = "ProbeUnfetchable";
/// The title is one no pick may be made for when the job takes the pick up (rule 32): nobody lists
/// it, and the library does not hold it as its own.
const NOT_LISTED: &str = "NotListed";
/// TMDB knows no IMDB id for the title, so the search cannot be made.
const NO_IMDB_ID: &str = "NoImdbId";

/// The page's words for why a pick failed, from the reason its request holds (decision 23 and the
/// wording rules of DESIGN.md).
pub(crate) fn failure_words(reason: &str) -> &'static str {
    match reason {
        "WrongTitle" => "it is another title",
        "BadAudio" => "its sound is not in the language set",
        "EpisodeMissing" => "it lacks the episode",
        FILM_MISSING => "it lacks the film",
        "Dead" | "Stalled" | "NeverResolved" | "InfoUnfetchable" | "SelectStuck" | ADD_FAILED => {
            "the debrid service could not fetch it"
        }
        UNVERIFIABLE => "DMM could not check its sound",
        // The reason of a check put off for a day as well as of a file the probe could not fetch.
        PROBE_UNFETCHABLE => "DMM could not check it",
        NOT_OFFERED => "the search no longer offers this release",
        NOT_LISTED => "nobody lists the title",
        // As the pages word a title with no IMDB id elsewhere ("its details are incomplete").
        NO_IMDB_ID => "the title's details are incomplete",
        crate::upgrade::SEVERAL_SEASONS => "it holds several seasons",
        TURNED_AWAY => "it is turned away for this title",
        CORRECTED_AWAY => "a correction moved it to another title",
        _ => "something went wrong",
    }
}

/// One run of the pick job (decision 19): take each pick request a step on, under the
/// configuration the run started with. A failed pick older than [`FAILED_KEPT_SECS`] is dropped. A
/// waiting one is searched for again, then staged and checked when the debrid service holds it
/// ready, else fetched for `observe` to check; one that passed is swapped in, and its request
/// removed. A `Fetching` one is taken on from its release's record on every run (ruling 16), so no
/// request is left to `observe` alone ([`settle_fetching`]). One with no record waits while a
/// staging intent is open on its hash; with none, it waits again as one a stopped process left
/// `Checking` does, unless its release was blacklisted for the title since ([`wait_again`]).
/// Nothing runs before first-start setup is finished, or while the debrid service or the TMDB key
/// is missing. A busy debrid service ends the run.
pub(crate) async fn run_once(app: &AppState) {
    if app.store.setup_finished_at().await.is_none() || !app.connections.ready_to_run() {
        return;
    }
    let config = app.config.get();
    let requests = match app.store.try_pick_requests().await {
        Ok(requests) => requests,
        Err(e) => {
            warn!(
                "picking: the pick requests could not be read ({e}); trying again on the next run"
            );
            return;
        }
    };
    let intents: HashSet<String> = app
        .store
        .all_staging_intents()
        .await
        .into_iter()
        .map(|(hash, _)| hash.to_ascii_lowercase())
        .collect();
    let now = now_secs();
    for req in requests {
        let req = match &req.state {
            PickState::Failed { at, .. } => {
                if now.saturating_sub(*at) > FAILED_KEPT_SECS {
                    let _ = app.store.remove_pick_request(&req).await;
                }
                continue;
            }
            PickState::Passed { slot_files } => {
                let slot_files = slot_files.clone();
                swap(app, &config, &req, &slot_files).await;
                continue;
            }
            PickState::Fetching { .. } => match app.store.get_torrent(req.hash.clone()).await {
                Some(rec) => {
                    if settle_fetching(app, &config, &req, &rec).await == Step::Busy {
                        debug!("picking: the debrid service is busy; the other picks wait for the next run");
                        break;
                    }
                    continue;
                }
                None if intents.contains(&req.hash) => continue,
                None => match fetch_again(app, &req).await {
                    Some(req) => req,
                    None => continue,
                },
            },
            PickState::Checking => match wait_again(app, &req).await {
                Some(req) => req,
                None => continue,
            },
            PickState::Waiting => req,
        };
        if take_up(app, &config, &req).await == Step::Busy {
            debug!("picking: the debrid service is busy; the other picks wait for the next run");
            break;
        }
    }
}

/// What the record of a pick's release is to the pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordIs {
    /// A copy of the title the pick was searched for, still being checked (`Pending`).
    BeingChecked,
    /// A settled copy of that title (`Verified`).
    Settled,
    /// Not a copy of that title: it counts for nothing, or holds another title.
    NotACopy,
}

/// What `rec`, the record of the release of the pick `req`, is to the pick.
fn copy_of(rec: &TorrentRecord, req: &PickRequest) -> RecordIs {
    if !(rec.counts() && rec.holds(req.scope.title.kind, req.scope.title.tmdb_id)) {
        return RecordIs::NotACopy;
    }
    match rec.status {
        OwnedStatus::Pending => RecordIs::BeingChecked,
        OwnedStatus::Verified => RecordIs::Settled,
    }
}

/// Take the `Fetching` pick `req` on from `rec`, its release's record (ruling 16): a copy still
/// being checked waits for `observe`; a settled copy of the title is taken on under the run gate
/// with the account's listing ([`settle_copy`]), whether `observe` passed it as a pick or, having
/// read the picks before the request was `Fetching`, settled it as a plain copy, or could not note
/// the pass; a record that is no copy of the title fails the pick.
async fn settle_fetching(
    app: &AppState,
    config: &Arc<Config>,
    req: &PickRequest,
    rec: &TorrentRecord,
) -> Step {
    match copy_of(rec, req) {
        RecordIs::BeingChecked => Step::Done,
        RecordIs::NotACopy => {
            fail(app, req, NOT_A_COPY).await;
            Step::Done
        }
        RecordIs::Settled => {
            let Some(areq) = request_of(app, req).await else {
                return Step::Done;
            };
            let _run = app.run_gate.run().await;
            let Some(listing) = trusted_listing(app, req).await else {
                return Step::Done;
            };
            settle_copy(app, config, req, &areq, &listing).await
        }
    }
}

/// The debrid service's listing for the pick `req`, under the run gate, or `None` when it failed or
/// is suspect, and the pick waits.
async fn trusted_listing(app: &AppState, req: &PickRequest) -> Option<Vec<Torrent>> {
    let short = short_hash(&req.hash);
    let listing = match app.provider.get_torrents().await {
        Ok(listing) => listing,
        Err(e) => {
            warn!("picking: the listing failed ({e}); the pick {short} waits");
            return None;
        }
    };
    if crate::tasks::listing_is_suspect(&app.store, &listing).await {
        debug!("picking: the listing is empty while torrents are known; the pick {short} waits");
        return None;
    }
    Some(listing)
}

/// Take on the pick `req` (`Waiting` or `Fetching`) whose release the account holds as a settled
/// copy of the title, for `areq`, under the run gate and `config`, with the account's `listing`.
/// The copy is checked where it is, by its title and its probe, with nothing added or deleted, and
/// fails on anything but a `Pass` (rulings 17 and 20): only a pick's own check, `stage_pick`'s or
/// `observe`'s, both of which leave the request `Passed`, lets a copy pass unprobed, and nothing is
/// inferred from the record. One that passes is swapped in with the slots its files fill
/// ([`crate::upgrade::pick_in_the_account`]); one turned away for every slot it would fill fails.
/// A check that is put off leaves the request `Fetching`, so the next run takes it up again from
/// its copy without searching (ruling 21), and counts against the put-off bound ([`put_off`]), as
/// a copy the account's listing does not hold does (ruling 27): that leaves the request as it is.
async fn settle_copy(
    app: &AppState,
    config: &Arc<Config>,
    req: &PickRequest,
    areq: &AcquireRequest,
    listing: &[Torrent],
) -> Step {
    let Some(torrent) = listing
        .iter()
        .find(|t| t.hash.eq_ignore_ascii_case(&req.hash))
    else {
        put_off(
            app,
            req,
            "the account does not list its copy",
            req.state.clone(),
        )
        .await;
        return Step::Done;
    };
    let Some(req) = move_to(app, req, PickState::Checking).await else {
        return Step::Done;
    };
    let checking = &req;
    let waits = |why: String| async move {
        let to = PickState::Fetching { since: now_secs() };
        put_off(app, checking, &why, to).await;
    };
    match crate::upgrade::pick_in_the_account(app, config, &req, areq, &torrent.id).await {
        Ok(slot_files) if slot_files.is_empty() => {
            fail(app, &req, TURNED_AWAY).await;
            Step::Done
        }
        Ok(slot_files) => {
            let to = PickState::Passed {
                slot_files: slot_files.clone(),
            };
            if let Some(passed) = move_to(app, &req, to).await {
                swap_held(app, config, &passed, &slot_files, false).await;
            }
            Step::Done
        }
        Err(crate::upgrade::PickStaging::Failed(reason)) => {
            fail(app, &req, &reason).await;
            Step::Done
        }
        Err(crate::upgrade::PickStaging::Deferred(why)) => {
            waits(why).await;
            Step::Done
        }
        Err(crate::upgrade::PickStaging::NotReady) => {
            waits("the copy is not ready".into()).await;
            Step::Done
        }
        Err(crate::upgrade::PickStaging::Busy) => {
            waits("the debrid service is busy".into()).await;
            Step::Busy
        }
    }
}

/// Put the request `req`, which a stopped process left on its way, back to waiting, unless its
/// release has since been blacklisted for the title, which fails it with that entry's reason.
async fn wait_again(app: &AppState, req: &PickRequest) -> Option<PickRequest> {
    if failed_as_blacklisted(app, req).await {
        return None;
    }
    move_to(app, req, PickState::Waiting).await
}

/// How long a pick may go on being put off before it fails as `ProbeUnfetchable` (rulings 22 and
/// 27), as `observe`'s verify deadline bounds a fetched copy.
const CHECK_PUT_OFF_LIMIT_SECS: u64 = 24 * 3600;

/// Put the pick `req` off for `why`, moving it to `to` (rulings 22 and 27): a check of its copy
/// that gave no verdict, a staging check put off, or a copy the account's listing does not hold.
/// The time of the first put-off is kept, and the next put-off a day or more after it fails the
/// pick `ProbeUnfetchable` with nothing deleted, so no request stays in flight, and no staged
/// release is added again and again, for good.
async fn put_off(app: &AppState, req: &PickRequest, why: &str, to: PickState) {
    let short = short_hash(&req.hash);
    let now = now_secs();
    let first = req.check_put_off_at.unwrap_or(now);
    if now.saturating_sub(first) >= CHECK_PUT_OFF_LIMIT_SECS {
        info!("picking: the pick {short} has been put off for a day ({why}); it fails");
        fail(app, req, PROBE_UNFETCHABLE).await;
        return;
    }
    debug!("picking: the pick {short} is put off: {why}");
    if let Err(e) = app.store.put_pick_off(req, now, to).await {
        warn!("picking: the pick {short} could not be put off ({e})");
    }
}

/// How many times a request found `Fetching` with its copy gone may be fetched again (ruling 21).
const FETCH_RETAKES: u32 = 2;

/// Put the `Fetching` request `req`, whose copy is gone with no staging intent open, back to
/// waiting to be fetched again, and count the time ([`Store::put_pick_back`]). A release since
/// blacklisted fails it with that entry's reason, and the third time it would go back fails it
/// with the generic reason, so a copy that keeps going is not fetched without end (ruling 21).
///
/// [`Store::put_pick_back`]: crate::store::Store::put_pick_back
async fn fetch_again(app: &AppState, req: &PickRequest) -> Option<PickRequest> {
    if failed_as_blacklisted(app, req).await {
        return None;
    }
    if req.fetch_retakes >= FETCH_RETAKES {
        fail(app, req, GONE).await;
        return None;
    }
    match app.store.put_pick_back(req).await {
        Ok(true) => Some(PickRequest {
            state: PickState::Waiting,
            fetch_retakes: req.fetch_retakes + 1,
            ..req.clone()
        }),
        Ok(false) => None,
        Err(e) => {
            warn!(
                "picking: the pick {} could not be put back to waiting ({e})",
                short_hash(&req.hash)
            );
            None
        }
    }
}

/// Fail the request `req` when its release has been blacklisted for the title since it was
/// picked, with that entry's reason. Answers whether it did.
async fn failed_as_blacklisted(app: &AppState, req: &PickRequest) -> bool {
    let entries = app
        .store
        .blacklist_entries_for(req.scope.title.kind, req.scope.title.tmdb_id)
        .await;
    match entries.get(&req.hash) {
        Some((reason, _)) => {
            fail(app, req, reason).await;
            true
        }
        None => false,
    }
}

/// Whether [`take_up`] ended the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Done,
    Busy,
}

/// Take up the waiting pick `req` under `config`: check again that a pick may be made for its
/// title ([`still_pickable`]), search what it was picked for again (decision 5), then, under the
/// run gate, find it in the account, stage it when it is ready, or fetch it. The search must still
/// rank the release, or drop it for a ruled-out kind (rule 32 of the points design), or, for a pick
/// made above the cap, for that (rule 19 of the numbering design), and for nothing else; such a pick
/// whose release the cap no longer drops is taken as a plain pick.
async fn take_up(app: &AppState, config: &Arc<Config>, req: &PickRequest) -> Step {
    let short = short_hash(&req.hash);
    if !still_pickable(app, req).await {
        return Step::Done;
    }
    let Some(areq) = request_of(app, req).await else {
        return Step::Done;
    };
    let kind = req.scope.title.kind;
    let tmdb_id = req.scope.title.tmdb_id;
    let wanted: Vec<(u32, u32)> = req.scope.episode.into_iter().collect();
    // The search goes through the scraper's own limiter, outside the run gate and outside
    // `FETCH_BUDGET_PER_RUN`.
    let numberings = app.store.numberings();
    let readings = match app.store.try_all_readings().await {
        Ok(readings) => readings,
        Err(e) => {
            warn!("picking: what was read from the releases before could not be read ({e}); the pick {short} waits for the next run");
            return Step::Done;
        }
    };
    let list = match crate::releases::search(
        app.scraper.as_ref(),
        &config.acquisition.prefs,
        &areq,
        numberings.by_imdb(&areq.imdb_id),
        &readings,
    )
    .await
    {
        Ok(list) => list,
        Err(e) => {
            warn!("picking: the search for the pick {short} failed ({e}); trying again on the next run");
            return Step::Done;
        }
    };
    let crate::releases::ReleaseList { ranked, filtered } = list;
    let is_it = |line: &crate::releases::Line| line.info.info_hash.eq_ignore_ascii_case(&req.hash);
    // Rule 19 of the numbering design: a pick made above the cap takes its release while only the
    // settings drop it. One the cap no longer drops is taken as a plain pick. A kind an admin ruled
    // out drops no pick, whether it was so when the release was picked or only since (rule 32 of
    // the points design).
    use crate::release::HardFilter::AboveMaxResolution;
    let above_the_cap =
        |line: &crate::releases::Line| matches!(line.filter, Some(AboveMaxResolution(_)));
    let may_take = |line: &crate::releases::Line| {
        line.settings_alone && (req.over_the_cap || !above_the_cap(line))
    };
    let picked = (ranked.into_iter().find(is_it)).or_else(|| {
        filtered
            .into_iter()
            .find(|line| is_it(line) && may_take(line))
    });
    let (line, req) = match picked {
        Some(line) if req.over_the_cap && !above_the_cap(&line) => {
            match app.store.take_pick_as_plain(req).await {
                Ok(true) => {
                    info!(
                        "picking: the pick {short} was made above the cap, which no longer drops it; it is taken as a plain pick, and its copy is no stopgap"
                    );
                    let plain = PickRequest {
                        over_the_cap: false,
                        ..req.clone()
                    };
                    (line, std::borrow::Cow::Owned(plain))
                }
                Ok(false) => return Step::Done,
                Err(e) => {
                    warn!("picking: the pick {short} could not be taken as a plain pick ({e}); it waits");
                    return Step::Done;
                }
            }
        }
        Some(line) => (line, std::borrow::Cow::Borrowed(req)),
        None => {
            fail(app, req, NOT_OFFERED).await;
            return Step::Done;
        }
    };
    let req: &PickRequest = &req;
    if matches!(line.holds, crate::release::Holds::Seasons(..)) {
        fail(app, req, crate::upgrade::SEVERAL_SEASONS).await;
        return Step::Done;
    }
    match app.store.try_turned_away().await {
        Ok(turned_away) if turned_away.refuses(&req.hash, kind, tmdb_id, &wanted) => {
            fail(app, req, TURNED_AWAY).await;
            return Step::Done;
        }
        Ok(_) => {}
        Err(e) => {
            warn!(
                "picking: the turned-away releases could not be read ({e}); the pick {short} waits"
            );
            return Step::Done;
        }
    }
    match app.store.corrected_away_from(kind, tmdb_id).await {
        Ok(away)
            if away
                .get(&req.hash)
                .is_some_and(|away| away.refuses(&wanted)) =>
        {
            fail(app, req, CORRECTED_AWAY).await;
            return Step::Done;
        }
        Ok(_) => {}
        Err(e) => {
            warn!("picking: the corrections could not be read ({e}); the pick {short} waits");
            return Step::Done;
        }
    }
    // Rule 8: picking a release that failed a check for this title clears that entry; another
    // title's entry stays.
    if let Err(e) = app
        .store
        .blacklist_remove(kind, tmdb_id, req.hash.clone())
        .await
    {
        warn!("picking: the blacklist entry of {short} could not be cleared ({e}); the pick waits");
        return Step::Done;
    }
    let _run = app.run_gate.run().await;
    let Some(listing) = trusted_listing(app, req).await else {
        return Step::Done;
    };
    if listing
        .iter()
        .any(|t| t.hash.eq_ignore_ascii_case(&req.hash))
    {
        return in_the_account(app, config, req, &areq, &listing).await;
    }
    if line.info.cached {
        let Some(checking) = move_to(app, req, PickState::Checking).await else {
            return Step::Done;
        };
        match crate::upgrade::stage_pick(app, config, &checking, &areq, &line.info, line.holds)
            .await
        {
            Ok(staged) => {
                let to = PickState::Passed {
                    slot_files: staged.slot_files.clone(),
                };
                if let Some(passed) = move_to(app, &checking, to).await {
                    swap_held(app, config, &passed, &staged.slot_files, true).await;
                }
                Step::Done
            }
            Err(crate::upgrade::PickStaging::NotReady) => {
                // Decision 6: staging deleted it again; it is fetched at once as a fetch is.
                fetch(app, &checking, &areq, &line.info).await
            }
            Err(crate::upgrade::PickStaging::Failed(reason)) => {
                fail(app, &checking, &reason).await;
                Step::Done
            }
            Err(crate::upgrade::PickStaging::Deferred(why)) => {
                // Staging deleted the copy again. The next run adds it again, so the put-off is
                // bounded as a check where it is (ruling 27).
                put_off(app, &checking, &why, PickState::Waiting).await;
                Step::Done
            }
            Err(crate::upgrade::PickStaging::Busy) => {
                move_to(app, &checking, PickState::Waiting).await;
                Step::Busy
            }
        }
    } else {
        fetch(app, req, &areq, &line.info).await
    }
}

/// Whether the title of the waiting pick `req` is still one a pick may be made for ([`may_pick`]),
/// as the page checked when the pick was made (rule 32): a title that started leaving since, or
/// whose copy went, fails the pick `NotListed`, so nothing is fetched for a title DMM is not
/// keeping. The lists and the records are read whole, and a read that fails leaves the pick
/// waiting: an unread library is not taken for an empty one.
async fn still_pickable(app: &AppState, req: &PickRequest) -> bool {
    let short = short_hash(&req.hash);
    let lists = match app.store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            warn!("picking: the lists could not be read ({e}); the pick {short} waits");
            return false;
        }
    };
    let records = match app.store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!("picking: the records could not be read ({e}); the pick {short} waits");
            return false;
        }
    };
    let key = (
        MediaType::from(req.scope.title.kind),
        req.scope.title.tmdb_id,
    );
    match may_pick(&key, &lists, &records) {
        Ok(()) => true,
        Err(why) => {
            debug!("picking: no pick may be made for the title of {short} now ({why:?})");
            fail(app, req, NOT_LISTED).await;
            false
        }
    }
}

/// The request a fetch of what `req` was picked for would be built from: a copy the library holds
/// of the title gives it, else TMDB, as a fetch builds it; the episode is the one searched. `None`
/// when neither can, and the pick then waits, or fails `NoImdbId` when TMDB knows no IMDB id for
/// the title.
async fn request_of(app: &AppState, req: &PickRequest) -> Option<AcquireRequest> {
    let kind = req.scope.title.kind;
    let tmdb_id = req.scope.title.tmdb_id;
    let (season, episode) = req.scope.episode.unzip();
    // A copy whose record has no IMDB id for the title (one a user added directly may not) gives
    // no request; another copy's may.
    let held = app.store.try_all_torrents().await.ok().and_then(|records| {
        records
            .iter()
            .filter(|(_, rec)| rec.counts())
            .filter_map(|(_, rec)| rec.request_for(kind, tmdb_id))
            .find(|r| !r.imdb_id.trim().is_empty())
    });
    if let Some(held) = held {
        return Some(AcquireRequest {
            season,
            episode,
            ..held
        });
    }
    let media_type = MediaType::from(kind);
    let hint = app
        .store
        .get_title(media_type, tmdb_id)
        .await
        .and_then(|t| t.imdb_id);
    match crate::tasks::build_acquire_request(
        &app.tmdb_client,
        tmdb_id,
        kind,
        season,
        episode,
        hint,
    )
    .await
    {
        Ok(Some(areq)) => Some(areq),
        Ok(None) => {
            fail(app, req, NO_IMDB_ID).await;
            None
        }
        Err(e) => {
            debug!(
                "picking: TMDB could not be read for the pick {} ({e}); it waits",
                short_hash(&req.hash)
            );
            None
        }
    }
}

/// The waiting pick `req` whose release the account lists in `listing`, for `areq`, under the run
/// gate and `config`. A copy of the title still being checked is left to `observe`, the request
/// `Fetching`; a settled copy is taken on ([`settle_copy`]). A release with no record waits while a
/// staging intent is open on it: a stopped process left it mid-staging, for the staging sweep to
/// delete, or another job stages it now. Anything else fails.
async fn in_the_account(
    app: &AppState,
    config: &Arc<Config>,
    req: &PickRequest,
    areq: &AcquireRequest,
    listing: &[Torrent],
) -> Step {
    let Some(rec) = app.store.get_torrent(req.hash.clone()).await else {
        let staged = app
            .store
            .all_staging_intents()
            .await
            .iter()
            .any(|(hash, _)| hash.eq_ignore_ascii_case(&req.hash));
        if staged {
            debug!(
                "picking: the release of the pick {} is being staged; it waits",
                short_hash(&req.hash)
            );
        } else {
            fail(app, req, NOT_A_COPY).await;
        }
        return Step::Done;
    };
    match copy_of(&rec, req) {
        RecordIs::BeingChecked => {
            move_to(app, req, PickState::Fetching { since: now_secs() }).await;
            Step::Done
        }
        RecordIs::NotACopy => {
            fail(app, req, NOT_A_COPY).await;
            Step::Done
        }
        RecordIs::Settled => settle_copy(app, config, req, areq, listing).await,
    }
}

/// Fetch the release `info` of the pick `req` (state `Waiting` or `Checking`) for `areq`, as a fetch
/// adds a release that is not ready: recorded `Pending` and fetched for the title, for `observe` to
/// check and settle. The request is `Fetching` before the add, so `observe` never settles the copy
/// as a plain fetch. Called under the run gate, after a listing that does not hold it.
async fn fetch(
    app: &AppState,
    req: &PickRequest,
    areq: &AcquireRequest,
    info: &crate::release::ReleaseInfo,
) -> Step {
    let Some(fetching) = move_to(app, req, PickState::Fetching { since: now_secs() }).await else {
        return Step::Done;
    };
    let record = TorrentRecord::single_title(&TitleCopy {
        request: areq.clone(),
        origin: Origin::Fetched,
        added_at: now_secs(),
        status: OwnedStatus::Pending,
        provides: req.scope.episode.into_iter().collect(),
        // A release picked above the cap keeps its resolution (rule 20 of the numbering design).
        quality: Some(crate::release::QualitySummary::of(info)),
    });
    match app.engine.add_release(areq, &req.hash, record).await {
        Added::Pending => {
            info!("picking: fetching the pick {}", short_hash(&req.hash));
            Step::Done
        }
        Added::Failed { busy: true, .. } => {
            move_to(app, &fetching, PickState::Waiting).await;
            Step::Busy
        }
        Added::Failed { busy: false, .. } => {
            fail(app, &fetching, ADD_FAILED).await;
            Step::Done
        }
        Added::NotClaimed | Added::OwnedMeanwhile | Added::NotRecorded => {
            move_to(app, &fetching, PickState::Waiting).await;
            Step::Done
        }
    }
}

/// [`swap_held`] under the run gate, for a pick found `Passed` at the start of a run.
async fn swap(
    app: &AppState,
    config: &Arc<Config>,
    req: &PickRequest,
    slot_files: &[(String, String)],
) {
    let _run = app.run_gate.run().await;
    swap_held(app, config, req, slot_files, false).await;
}

/// Swap the pick `req`, which passed with `slot_files`, into its slots under `config`, and remove
/// its request once it is in. The caller holds the run gate: a second read of it here would wait
/// behind a switch that waits for the first. One whose copy no longer stands fails. One whose
/// torrent the account's listing does not hold is put off as it is, still `Passed` ([`put_off`],
/// ruling 27), unless it was `staged_now`, in this run, which a listing may not show yet. Any
/// other reason it could not be swapped in (a read in progress, a slot that changed) leaves it to
/// the next run.
async fn swap_held(
    app: &AppState,
    config: &Arc<Config>,
    req: &PickRequest,
    slot_files: &[(String, String)],
    staged_now: bool,
) {
    let short = short_hash(&req.hash);
    let kind = req.scope.title.kind;
    let tmdb_id = req.scope.title.tmdb_id;
    let stands = app
        .store
        .get_torrent(req.hash.clone())
        .await
        .is_some_and(|rec| {
            rec.counts() && rec.status == OwnedStatus::Verified && rec.holds(kind, tmdb_id)
        });
    if !stands {
        fail(app, req, GONE).await;
        return;
    }
    let seasons: HashSet<u32> = slot_files
        .iter()
        .filter_map(|(slot, _)| crate::store::episode_of_slot(slot).map(|(_, s, _)| s))
        .collect();
    if slot_files.is_empty() || seasons.len() > 1 {
        fail(app, req, crate::upgrade::SEVERAL_SEASONS).await;
        return;
    }
    // A pick turned away for every slot it fills since it passed has nothing left to swap in.
    if let Ok(turned_away) = app.store.try_turned_away().await {
        let refused = |slot: &str| match crate::store::episode_of_slot(slot) {
            Some((_, s, e)) => turned_away.refuses(&req.hash, kind, tmdb_id, &[(s, e)]),
            None => turned_away.refuses(&req.hash, kind, tmdb_id, &[]),
        };
        if slot_files.iter().all(|(slot, _)| refused(slot)) {
            fail(app, req, TURNED_AWAY).await;
            return;
        }
    }
    let marks = slot_files
        .iter()
        .map(|(slot, _)| {
            (
                slot.clone(),
                SlotPick {
                    hash: req.hash.clone(),
                    passed_over: req.passed_over.clone(),
                    by: req.by.clone(),
                    at: req.at,
                    over_the_cap: req.over_the_cap,
                },
            )
        })
        .collect();
    let title = (MediaType::from(kind), tmdb_id);
    let swapped =
        crate::upgrade::swap_in_pick(app, config, title, &req.hash, slot_files, marks, staged_now)
            .await;
    match swapped {
        Ok(()) => {
            if let Err(e) = app.store.remove_pick_request(req).await {
                warn!("picking: the request of the pick {short} could not be removed ({e})");
            }
        }
        Err(crate::upgrade::PickNotSwapped::NotInTheAccount) => {
            put_off(
                app,
                req,
                "the account does not list its copy",
                req.state.clone(),
            )
            .await;
        }
        Err(why) => debug!("picking: the pick {short} is not swapped in yet: {why}"),
    }
}

/// Move the request `req` to `to`, answering the request as it now stands, or `None` when it
/// changed meanwhile (a new pick replaced it) or the write failed.
async fn move_to(app: &AppState, req: &PickRequest, to: PickState) -> Option<PickRequest> {
    match app.store.set_pick_state(req, to.clone()).await {
        Ok(true) => Some(PickRequest {
            state: to,
            ..req.clone()
        }),
        Ok(false) => None,
        Err(e) => {
            warn!(
                "picking: the pick {} could not be moved on ({e})",
                short_hash(&req.hash)
            );
            None
        }
    }
}

/// Fail the pick `req` for `reason`.
async fn fail(app: &AppState, req: &PickRequest, reason: &str) {
    info!(
        "picking: the pick {} failed: {}",
        short_hash(&req.hash),
        failure_words(reason)
    );
    move_to(
        app,
        req,
        PickState::Failed {
            reason: reason.to_string(),
            at: now_secs(),
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(kind: MediaKind, tmdb_id: u64, episode: Option<(u32, u32)>) -> PickScope {
        PickScope {
            title: TitleRef { kind, tmdb_id },
            episode,
        }
    }

    #[test]
    fn a_scope_is_keyed_by_its_title_and_the_episode_searched() {
        assert_eq!(scope(MediaKind::Movie, 7, None).key(), "m|7");
        assert_eq!(scope(MediaKind::Series, 7, Some((2, 3))).key(), "s|7|2|3");
        assert_eq!(scope(MediaKind::Series, 7, None).key(), "s|7");
    }

    #[test]
    fn only_a_pick_that_was_added_and_not_yet_ended_is_in_flight() {
        assert!(!PickState::Waiting.in_flight());
        assert!(PickState::Fetching { since: 1 }.in_flight());
        assert!(PickState::Checking.in_flight());
        assert!(PickState::Passed { slot_files: vec![] }.in_flight());
        assert!(!PickState::Failed {
            reason: "wrong title".into(),
            at: 1
        }
        .in_flight());
    }
}

#[cfg(test)]
mod job_tests {
    use super::*;
    use crate::acquire::{Prober, TitleCheck, TitleValidator};
    use crate::probe::{ProbeError, Probed, Track, TrackKind};
    use crate::provider::{DebridProvider, MockProvider};
    use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
    use crate::release::RawCandidate;
    use crate::scraper::{MockScraper, Scraper};
    use crate::store::{episode_slot, movie_slot, SelectionEntry, Store};
    use crate::vfs::MediaMetadata;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const FILM: u64 = 27205;
    const SHOW: u64 = 77;
    const OTHER_FILM: u64 = 500;

    struct PassValidator;
    #[async_trait]
    impl TitleValidator for PassValidator {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            TitleCheck::Match
        }
    }

    struct CannedProber(Result<Vec<Track>, ProbeError>);
    #[async_trait]
    impl Prober for CannedProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            self.0.clone().map(Probed::from)
        }
    }

    fn audio(language: &str) -> Arc<dyn Prober> {
        Arc::new(CannedProber(Ok(vec![Track {
            kind: TrackKind::Audio,
            language: Some(language.into()),
            assumed: false,
        }])))
    }

    /// An app over `store` whose debrid service is `provider`, whose search finds `scraper`'s
    /// releases, whose title check passes every file and whose probe hears `prober`'s tracks.
    async fn app_with(
        scraper: Arc<dyn Scraper>,
        provider: MockProvider,
        store: Store,
        prober: Arc<dyn Prober>,
    ) -> AppState {
        let mut config = crate::config::Config::from_parts(
            None,
            Some("tb".into()),
            Some("k".into()),
            None,
            None,
            None,
        )
        .unwrap();
        config.acquisition = crate::config::AcquisitionConfig::default();
        let provider: Arc<dyn DebridProvider> = Arc::new(provider);
        let connections = Arc::new(crate::connections::Connections::with_clients(
            &config,
            Some(provider),
            Arc::new(crate::tmdb_client::TmdbClient::offline().await),
            Some(scraper),
            None,
        ));
        let provider: Arc<dyn DebridProvider> = connections.provider.clone();
        let scraper: Arc<dyn Scraper> = connections.scraper.clone();
        let config = crate::config::ConfigHandle::new(config);
        let engine = Arc::new(crate::acquire::AcquisitionEngine::new(
            provider.clone(),
            scraper.clone(),
            Arc::new(PassValidator),
            prober,
            store.clone(),
            config.clone(),
        ));
        let pick_nudge = engine.pick_nudge().clone();
        AppState {
            provider: provider.clone(),
            tmdb_client: connections.tmdb.clone(),
            cinemeta: Arc::new(crate::cinemeta::CinemetaClient::offline().await),
            vfs: Arc::new(tokio::sync::RwLock::new(crate::vfs::DebridVfs::new())),
            store,
            repair_manager: Arc::new(crate::repair::RepairManager::new(provider)),
            config,
            jellyfin_client: connections.jellyfin.clone(),
            connections,
            env: Arc::new(crate::config::EnvOnly::from_parts(
                None, None, None, None, None,
            )),
            http_client: reqwest::Client::new(),
            scraper,
            engine,
            read_activity: Arc::new(crate::read_activity::ReadActivity::without_startup_grace()),
            reconcile_nudge: tokio::sync::watch::channel(0).0,
            pick_nudge,
            scan_nudge: tokio::sync::watch::channel(0).0,
            run_gate: Arc::new(crate::account_move::RunGate::default()),
            jellyfin_gate: Arc::new(crate::account_move::RunGate::default()),
            redundant_removal: Arc::new(tokio::sync::Mutex::new(())),
            jellyfin_events: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dedup_wait_said: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            first_scan: Arc::new(crate::app_state::FirstScan::default()),
            env_moved: Arc::from([]),
        }
    }

    async fn mem_store() -> Store {
        let store = Store::in_memory();
        crate::tasks::test_support::finish_setup(&store).await;
        store
    }

    fn film_req() -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: FILM,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "M".into(),
                year: Some("2020".into()),
                media_type: MediaType::Movie,
                external_id: Some(format!("tmdb:{FILM}")),
            },
        }
    }

    fn q1080() -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        }
    }

    /// The library's copy `hold` of the film, serving its slot, which the debrid service lists as
    /// torrent `told`.
    async fn hold_film(store: &Store) {
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: film_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080()),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(FILM),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
    }

    fn listed(id: &str, hash: &str) -> Torrent {
        Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// A 720p release `hpick` of the film, which the debrid service holds ready when `ready`.
    fn film_release(ready: bool) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n720p".into(),
            description: format!(
                "M.2020.720p.WEB-DL.x264\n👤 50{}",
                if ready { " RD+" } else { "" }
            ),
            info_hash: "hpick".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.720p.WEB-DL.mkv".into()),
        }
    }

    /// The torrent `tpick` of `hpick` as the debrid service reports it, in `status`.
    fn pick_info(status: &str, files: &[&str]) -> TorrentInfo {
        TorrentInfo {
            id: "tpick".into(),
            hash: "hpick".into(),
            status: status.into(),
            files: files
                .iter()
                .enumerate()
                .map(|(i, path)| TorrentFile {
                    id: i as u32,
                    path: (*path).into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: vec!["https://cdn/pick".into()],
            ..Default::default()
        }
    }

    /// A debrid service listing `listing` whose add of a release returns `tpick`, reported as `info`.
    fn service(
        listing: Vec<Torrent>,
        info: TorrentInfo,
        deleted: &Arc<Mutex<Vec<String>>>,
        added: &Arc<Mutex<Vec<String>>>,
    ) -> MockProvider {
        MockProvider {
            torrents: listing,
            add_magnet: Some(AddMagnetResponse {
                id: info.id.clone(),
                uri: String::new(),
            }),
            torrent_info: Some(info),
            resolved_url: Some("https://cdn/pick".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        }
    }

    fn scraper(candidates: Vec<RawCandidate>) -> Arc<MockScraper> {
        Arc::new(MockScraper {
            candidates,
            ..Default::default()
        })
    }

    fn film_scope() -> PickScope {
        PickScope {
            title: TitleRef {
                kind: MediaKind::Movie,
                tmdb_id: FILM,
            },
            episode: None,
        }
    }

    fn pick(scope: PickScope, hash: &str, holds: Holds, state: PickState) -> PickRequest {
        PickRequest {
            scope,
            hash: hash.into(),
            holds,
            passed_over: vec!["hbest".into()],
            by: "u1".into(),
            by_name: "Admin".into(),
            at: now_secs(),
            state,
            fetch_retakes: 0,
            check_put_off_at: None,
            over_the_cap: false,
        }
    }

    fn film_pick() -> PickRequest {
        pick(film_scope(), "hpick", Holds::Film, PickState::Waiting)
    }

    async fn requests(store: &Store) -> Vec<PickRequest> {
        store.try_pick_requests().await.unwrap()
    }

    async fn served(store: &Store, slot: String) -> Option<String> {
        store.get_selection(slot).await.map(|s| s.hash)
    }

    /// A film app: the library holds `hold`, the search offers `release`, and the debrid service
    /// reports the pick's torrent in `status`.
    async fn film_app(
        release: RawCandidate,
        status: &str,
        prober: Arc<dyn Prober>,
    ) -> (
        AppState,
        Store,
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let store = mem_store().await;
        hold_film(&store).await;
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let added = Arc::new(Mutex::new(Vec::new()));
        let provider = service(
            vec![listed("told", "hold")],
            pick_info(status, &["M.2020.720p.WEB-DL.mkv"]),
            &deleted,
            &added,
        );
        let app = app_with(scraper(vec![release]), provider, store.clone(), prober).await;
        (app, store, deleted, added)
    }

    /// Rule 10: a pick is recorded and answered at once; nothing is searched or added before the
    /// job runs, and the job is woken.
    #[tokio::test]
    async fn a_request_is_recorded_and_answered_at_once() {
        let scraper = scraper(vec![film_release(true)]);
        let store = mem_store().await;
        let added = Arc::new(Mutex::new(Vec::new()));
        let app = app_with(
            scraper.clone(),
            service(
                vec![],
                pick_info("downloaded", &[]),
                &Arc::default(),
                &added,
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        let mut woken = app.pick_nudge.subscribe();
        woken.borrow_and_update();
        let pick = film_pick();
        assert_eq!(
            request(&app, pick.clone()).await.unwrap(),
            Requested::Recorded
        );
        assert!(woken.has_changed().unwrap(), "the job is woken");
        assert!(scraper.asked().is_empty());
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(requests(&store).await, vec![pick]);
    }

    /// Rule 34: before first-start setup is finished a pick is recorded and waits; the job adds
    /// nothing.
    #[tokio::test]
    async fn a_request_before_setup_waits() {
        let store = Store::in_memory();
        hold_film(&store).await;
        let added = Arc::new(Mutex::new(Vec::new()));
        let app = app_with(
            scraper(vec![film_release(true)]),
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &added,
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        assert_eq!(
            request(&app, film_pick()).await.unwrap(),
            Requested::SetupNotFinished
        );
        run_once(&app).await;
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(requests(&store).await[0].state, PickState::Waiting);
    }

    /// Rules 12 to 16 and decision 21: a pick the debrid service holds ready is staged, checked and
    /// swapped in within one run, though it is a 720p copy in place of a 1080p one; its slot carries
    /// the mark, the copy it replaced is pruned and the request is gone.
    #[tokio::test]
    async fn a_ready_pick_is_staged_checked_and_swapped_in_one_run() {
        let (app, store, deleted, _) =
            film_app(film_release(true), "downloaded", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        let marks = store.try_live_slot_picks().await.unwrap();
        assert_eq!(marks[&movie_slot(FILM)].hash, "hpick");
        assert_eq!(
            marks[&movie_slot(FILM)].passed_over,
            vec!["hbest".to_string()]
        );
        assert!(
            store.get_torrent("hold".into()).await.is_none(),
            "the old copy is pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"told".to_string()));
        assert!(requests(&store).await.is_empty(), "the request is gone");
    }

    /// Rule 12: a pick that is not ready is fetched as a fetch is: recorded `Pending`, fetched for
    /// the film, with nothing swapped. `observe` passes it and writes no slot; the next run swaps it.
    #[tokio::test]
    async fn a_pick_the_job_finds_not_ready_is_left_pending() {
        let (mut app, store, deleted, _) =
            film_app(film_release(false), "downloaded", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        let rec = store.get_torrent("hpick".into()).await.expect("recorded");
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(rec.origin, Origin::Fetched);
        assert_eq!(
            rec.fetched_for.map(|f| (f.kind, f.tmdb_id)),
            Some((MediaKind::Movie, FILM))
        );
        assert!(matches!(
            requests(&store).await[0].state,
            PickState::Fetching { .. }
        ));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );

        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;
        assert_eq!(
            requests(&store).await[0].state,
            PickState::Passed {
                slot_files: vec![(movie_slot(FILM), "M.2020.720p.WEB-DL.mkv".into())]
            }
        );
        assert_eq!(
            store.get_torrent("hpick".into()).await.unwrap().status,
            OwnedStatus::Verified
        );
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold"),
            "observe writes no slot"
        );

        listing_the_pick(&mut app, &deleted);
        run_once(&app).await;
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        assert!(requests(&store).await.is_empty());
        assert!(deleted.lock().unwrap().contains(&"told".to_string()));
    }

    /// Decision 6: a release the search said was ready that staging finds not ready is deleted
    /// again and fetched at once, in the same run, as a `Pending` copy.
    #[tokio::test(start_paused = true)]
    async fn a_ready_release_that_staging_finds_not_ready_is_fetched_as_pending() {
        let (app, store, deleted, added) =
            film_app(film_release(true), "downloading", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            deleted.lock().unwrap().as_slice(),
            ["tpick"],
            "staging deleted it"
        );
        assert_eq!(
            added.lock().unwrap().len(),
            2,
            "{:?}",
            added.lock().unwrap()
        );
        assert_eq!(
            store.get_torrent("hpick".into()).await.unwrap().status,
            OwnedStatus::Pending
        );
        assert!(matches!(
            requests(&store).await[0].state,
            PickState::Fetching { .. }
        ));
    }

    /// Carried item 3 and rule 29: a picked pack fills the slots of the episodes it holds, but not
    /// one it is turned away for, nor the episodes it lacks. A single that served a filled slot is
    /// pruned; one that also holds a kept film stays (rule 40).
    #[tokio::test]
    async fn a_picked_pack_fills_the_slots_of_the_episodes_it_holds() {
        use crate::torrents::fixtures::{episode_file, fetched, film, film_file, show};
        let store = mem_store().await;
        let held_show = show(SHOW, "Show", "2019");
        let single = |e: u32| {
            fetched(
                &held_show,
                vec![held_show.clone()],
                vec![episode_file(
                    &format!("Show.S02E{e:02}.mkv"),
                    1_000_000_000,
                    SHOW,
                    &[(2, e)],
                )],
            )
        };
        let mut listing = Vec::new();
        for e in [1, 9, 10] {
            store.put_torrent(format!("s{e}"), single(e)).await.unwrap();
        }
        let with_film = fetched(
            &held_show,
            vec![held_show.clone(), film(OTHER_FILM, "N", "2021")],
            vec![
                episode_file("Show.S02E02.mkv", 1_000_000_000, SHOW, &[(2, 2)]),
                film_file("N.2021.mkv", 8_000_000_000, OTHER_FILM),
            ],
        );
        store.put_torrent("s2".into(), with_film).await.unwrap();
        for e in [1, 2, 9, 10] {
            listing.push(listed(&format!("t-s{e}"), &format!("s{e}")));
            store
                .put_selection(
                    episode_slot(SHOW, 2, e),
                    SelectionEntry {
                        hash: format!("s{e}"),
                        file_path: format!("Show.S02E{e:02}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        crate::tasks::test_support::list(
            &store,
            "a",
            MediaType::Movie,
            OTHER_FILM,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        store
            .turn_away(vec![crate::turned_away::fixtures::row(
                "hpack",
                crate::turned_away::fixtures::episode(SHOW, 2, 3),
                vec![TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: SHOW,
                }],
                1,
            )])
            .await
            .unwrap();
        let files: Vec<String> = (1..=8)
            .map(|e| format!("Show.S02/Show.S02E{e:02}.mkv"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let info = TorrentInfo {
            hash: "hpack".into(),
            ..pick_info("downloaded", &files)
        };
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let release = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S02.1080p.WEB-DL.x264\n👤 50 RD+".into(),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        };
        let app = app_with(
            scraper(vec![release]),
            service(listing, info, &deleted, &Arc::default()),
            store.clone(),
            audio("eng"),
        )
        .await;
        let scope = PickScope {
            title: TitleRef {
                kind: MediaKind::Series,
                tmdb_id: SHOW,
            },
            episode: Some((2, 1)),
        };
        store
            .put_pick_request(pick(scope, "hpack", Holds::Season(2), PickState::Waiting))
            .await
            .unwrap();

        run_once(&app).await;

        let marks = store.try_live_slot_picks().await.unwrap();
        for e in 1..=10 {
            let slot = episode_slot(SHOW, 2, e);
            let filled = (1..=8).contains(&e) && e != 3;
            assert_eq!(
                served(&store, slot.clone()).await.as_deref() == Some("hpack"),
                filled,
                "episode {e}"
            );
            assert_eq!(marks.contains_key(&slot), filled, "episode {e}");
        }
        assert!(
            store.get_torrent("s1".into()).await.is_none(),
            "s1 is pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"t-s1".to_string()));
        assert!(
            store.get_torrent("s2".into()).await.is_some(),
            "s2 stays for its film"
        );
        assert!(!deleted.lock().unwrap().contains(&"t-s2".to_string()));
        assert!(requests(&store).await.is_empty());
    }

    /// Rule 12 of the episode numbering design: a pick's swap prunes the single that served the
    /// slot it filled, and keeps a copy of the show that lost its episodes, its one file named by
    /// an episode TMDB does not list.
    #[tokio::test]
    async fn a_picks_swap_keeps_a_copy_that_lost_its_episodes() {
        use crate::torrents::fixtures::{beside, episode_file, fetched, show};
        let store = mem_store().await;
        let held_show = show(SHOW, "Show", "2019");
        let single = fetched(
            &held_show,
            vec![held_show.clone()],
            vec![episode_file(
                "Show.S02E01.mkv",
                1_000_000_000,
                SHOW,
                &[(2, 1)],
            )],
        );
        store.put_torrent("s1".into(), single).await.unwrap();
        store
            .put_selection(
                episode_slot(SHOW, 2, 1),
                SelectionEntry {
                    hash: "s1".into(),
                    file_path: "Show.S02E01.mkv".into(),
                },
            )
            .await
            .unwrap();
        let lost = fetched(
            &held_show,
            vec![held_show.clone()],
            vec![crate::torrents::FileRecord {
                numbering: crate::numbering::FileNumbering::NotInTmdb,
                ..beside("Show.S04E01.mkv", 1_000_000_000, MediaKind::Series, SHOW)
            }],
        );
        assert!(lost.lost_its_episodes(SHOW));
        store
            .put_torrent("hlost".into(), lost.clone())
            .await
            .unwrap();
        let listing = vec![listed("t-s1", "s1"), listed("t-lost", "hlost")];
        let files: Vec<String> = (1..=8)
            .map(|e| format!("Show.S02/Show.S02E{e:02}.mkv"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let info = TorrentInfo {
            hash: "hpack".into(),
            ..pick_info("downloaded", &files)
        };
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let release = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S02.1080p.WEB-DL.x264\n👤 50 RD+".into(),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        };
        let app = app_with(
            scraper(vec![release]),
            service(listing, info, &deleted, &Arc::default()),
            store.clone(),
            audio("eng"),
        )
        .await;
        let scope = PickScope {
            title: TitleRef {
                kind: MediaKind::Series,
                tmdb_id: SHOW,
            },
            episode: Some((2, 1)),
        };
        store
            .put_pick_request(pick(scope, "hpack", Holds::Season(2), PickState::Waiting))
            .await
            .unwrap();

        run_once(&app).await;

        assert_eq!(
            served(&store, episode_slot(SHOW, 2, 1)).await.as_deref(),
            Some("hpack")
        );
        assert!(
            store.get_torrent("s1".into()).await.is_none(),
            "s1 is pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"t-s1".to_string()));
        assert_eq!(store.get_torrent("hlost".into()).await, Some(lost));
        assert!(!deleted.lock().unwrap().contains(&"t-lost".to_string()));
    }

    /// Rule 15: a pick whose probe fails is blacklisted for the title and says why; the copy the
    /// library holds and its slot are as they were.
    #[tokio::test]
    async fn a_pick_that_fails_its_probe_is_blacklisted_and_says_why() {
        let (app, store, deleted, _) =
            film_app(film_release(true), "downloaded", audio("rus")).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert!(matches!(
            &requests(&store).await[0].state,
            PickState::Failed { reason, .. } if reason == "BadAudio"
        ));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
        assert!(store.get_torrent("hold".into()).await.is_some());
        assert!(!deleted.lock().unwrap().contains(&"told".to_string()));
        assert!(
            deleted.lock().unwrap().contains(&"tpick".to_string()),
            "the staged copy is deleted"
        );
        assert!(
            store.get_torrent("hpick".into()).await.is_none(),
            "and leaves no record"
        );
        let entries = store.blacklist_entries_for(MediaKind::Movie, FILM).await;
        assert_eq!(
            entries.get("hpick").map(|(r, _)| r.as_str()),
            Some("BadAudio")
        );
        assert_eq!(
            failure_words("BadAudio"),
            "its sound is not in the language set"
        );
    }

    /// Rule 15 at `observe`: a pending pick `observe` rejects fails with the blacklist's reason,
    /// and `observe` fetches nothing else for the film.
    #[tokio::test]
    async fn a_pending_pick_observe_rejects_fails_with_the_blacklists_reason() {
        let (app, store, _, added) =
            film_app(film_release(false), "downloaded", audio("rus")).await;
        store.put_pick_request(film_pick()).await.unwrap();
        run_once(&app).await;
        assert_eq!(added.lock().unwrap().len(), 1);

        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;

        assert!(matches!(
            &requests(&store).await[0].state,
            PickState::Failed { reason, .. } if reason == "BadAudio"
        ));
        assert!(store.get_torrent("hpick".into()).await.is_none());
        assert_eq!(added.lock().unwrap().len(), 1, "nothing else is fetched");
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
    }

    /// Rule 8: picking a release that failed a check for the title clears that entry before the
    /// add; another title's entry for it stays.
    #[tokio::test]
    async fn a_pick_of_a_release_that_failed_a_check_clears_its_entry() {
        let (app, store, _, added) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .blacklist_add(MediaKind::Movie, FILM, "hpick".into(), "BadAudio", 1)
            .await
            .unwrap();
        store
            .blacklist_add(
                MediaKind::Movie,
                OTHER_FILM,
                "hpick".into(),
                "WrongTitle",
                1,
            )
            .await
            .unwrap();
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(added.lock().unwrap().as_slice(), ["hpick"]);
        assert!(store
            .blacklist_entries_for(MediaKind::Movie, FILM)
            .await
            .is_empty());
        assert!(store
            .blacklist_entries_for(MediaKind::Movie, OTHER_FILM)
            .await
            .contains_key("hpick"));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
    }

    /// Decision 5: a release the search no longer offers fails the pick, with nothing added.
    #[tokio::test]
    async fn a_release_the_search_no_longer_offers_fails_the_pick() {
        let other = RawCandidate {
            info_hash: "hother".into(),
            ..film_release(true)
        };
        let (app, store, _, added) = film_app(other, "downloaded", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert!(matches!(
            &requests(&store).await[0].state,
            PickState::Failed { reason, .. } if failure_words(reason) == "the search no longer offers this release"
        ));
        assert!(added.lock().unwrap().is_empty());
    }

    /// Decision 7: a new pick of a scope is refused while the scope's pick is being fetched.
    #[tokio::test]
    async fn a_new_pick_while_one_is_fetched_is_refused() {
        let (app, store, _, _) = film_app(film_release(false), "downloaded", audio("eng")).await;
        assert_eq!(
            request(&app, film_pick()).await.unwrap(),
            Requested::Recorded
        );
        run_once(&app).await;
        let other = PickRequest {
            hash: "hother".into(),
            ..film_pick()
        };
        assert_eq!(request(&app, other).await.unwrap(), Requested::InFlight);
        assert_eq!(requests(&store).await[0].hash, "hpick");
    }

    /// Decision 21: while a copy the swap changes is being read, the swap waits with nothing rolled
    /// back: the pick's copy stays and its request stays `Passed`; the next idle run swaps it.
    #[tokio::test]
    async fn a_read_in_progress_defers_the_swap_with_nothing_rolled_back() {
        let (mut app, store, deleted, _) =
            film_app(film_release(true), "downloaded", audio("eng")).await;
        let reads = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        reads.touch("hold").await;
        app.read_activity = reads;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert!(matches!(
            requests(&store).await[0].state,
            PickState::Passed { .. }
        ));
        assert!(
            store.get_torrent("hpick".into()).await.is_some(),
            "the pick's copy stays"
        );
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
        assert!(deleted.lock().unwrap().is_empty());

        app.read_activity = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        listing_the_pick(&mut app, &deleted);
        run_once(&app).await;
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        assert!(requests(&store).await.is_empty());
    }

    /// Make `app` read the account as it is once the pick's release is in it, as `tpick` beside
    /// `told`, deleting into `deleted`: a listing that lacks the pick's copy puts its swap off
    /// (ruling 27).
    fn listing_the_pick(app: &mut AppState, deleted: &Arc<Mutex<Vec<String>>>) {
        app.provider = Arc::new(service(
            vec![listed("told", "hold"), listed("tpick", "hpick")],
            pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
            deleted,
            &Arc::default(),
        ));
    }

    /// Carried item 5 of the releases plan (ruling 27): the pick's swap and its prune wait while
    /// dedup or an upgrade prune holds `redundant_removal`, and go on once it is let go.
    #[tokio::test]
    async fn the_swap_waits_for_redundant_removal() {
        let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();
        let judging = app.redundant_removal.clone().lock_owned().await;
        let job = {
            let app = app.clone();
            tokio::spawn(async move { run_once(&app).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!job.is_finished());
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
        assert!(store.get_torrent("hold".into()).await.is_some());
        drop(judging);
        job.await.unwrap();
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        assert!(store.get_torrent("hold".into()).await.is_none());
    }

    /// A search that, while it runs, has a switch to another account take the run gate, noting
    /// whether it could.
    struct GateCheckingScraper {
        inner: MockScraper,
        gate: Arc<crate::account_move::RunGate>,
        switched: Mutex<Option<bool>>,
    }
    #[async_trait]
    impl Scraper for GateCheckingScraper {
        async fn find(
            &self,
            imdb_id: &str,
            kind: MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, AppError> {
            let took = self.gate.switch(Duration::from_millis(200)).await.is_some();
            *self.switched.lock().unwrap() = Some(took);
            self.inner.find(imdb_id, kind, season, episode).await
        }
    }

    /// Decision 19: the job holds the run gate only around its listing and its writes, so a switch
    /// to another account can take it while the search waits on the limiter.
    #[tokio::test]
    async fn the_job_holds_the_run_gate_only_around_its_listing_and_writes() {
        let gate = Arc::new(crate::account_move::RunGate::default());
        let checking = Arc::new(GateCheckingScraper {
            inner: MockScraper {
                candidates: vec![film_release(true)],
                ..Default::default()
            },
            gate: gate.clone(),
            switched: Mutex::new(None),
        });
        let store = mem_store().await;
        hold_film(&store).await;
        let mut app = app_with(
            checking.clone(),
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &Arc::default(),
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        app.run_gate = gate;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(*checking.switched.lock().unwrap(), Some(true));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
    }

    /// A probe that, as it runs, has a switch to another account start waiting for the run gate,
    /// then passes every file.
    struct SwitchingProber {
        gate: Arc<crate::account_move::RunGate>,
    }
    #[async_trait]
    impl Prober for SwitchingProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            let gate = self.gate.clone();
            tokio::spawn(async move {
                let _switched = gate.switch(Duration::from_secs(10)).await;
            });
            while !self.gate.switch_waiting() {
                tokio::task::yield_now().await;
            }
            Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
            }]
            .into())
        }
    }

    /// A switch that starts waiting while a ready pick is staged under the run gate does not hold
    /// up the swap that follows in the same step: the swap reads the gate no second time, which
    /// would queue behind the waiting switch.
    #[tokio::test]
    async fn a_switch_waiting_during_staging_does_not_hold_up_the_swap() {
        let gate = Arc::new(crate::account_move::RunGate::default());
        let store = mem_store().await;
        hold_film(&store).await;
        let mut app = app_with(
            scraper(vec![film_release(true)]),
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &Arc::default(),
            ),
            store.clone(),
            Arc::new(SwitchingProber { gate: gate.clone() }),
        )
        .await;
        app.run_gate = gate;
        store.put_pick_request(film_pick()).await.unwrap();

        let ran = tokio::time::timeout(Duration::from_secs(3), run_once(&app)).await;

        assert!(ran.is_ok(), "the step ended before the switch gave up");
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
    }

    /// A pick turned away for every slot it fills after it passed fails, so its scope is free for
    /// another pick; the slot stays with the copy it had.
    #[tokio::test]
    async fn a_passed_pick_turned_away_since_fails() {
        let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .put_owned(
                "hpick".into(),
                TitleCopy {
                    request: film_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080()),
                },
            )
            .await
            .unwrap();
        store
            .put_pick_request(PickRequest {
                state: PickState::Passed {
                    slot_files: vec![(movie_slot(FILM), "M.2020.720p.WEB-DL.mkv".into())],
                },
                ..film_pick()
            })
            .await
            .unwrap();
        store
            .turn_away(vec![crate::turned_away::fixtures::row(
                "hpick",
                crate::turned_away::Scope::Everything,
                vec![film_scope().title],
                1,
            )])
            .await
            .unwrap();

        run_once(&app).await;

        assert!(matches!(
            &requests(&store).await[0].state,
            PickState::Failed { reason, .. } if reason == TURNED_AWAY
        ));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
    }

    /// Decision 18: a failed pick stays seven days, then the job drops it.
    #[tokio::test]
    async fn a_failed_pick_older_than_seven_days_is_dropped() {
        let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
        let failed = |at: u64| PickRequest {
            state: PickState::Failed {
                reason: "BadAudio".into(),
                at,
            },
            ..film_pick()
        };
        store
            .put_pick_request(failed(now_secs() - 6 * 86_400))
            .await
            .unwrap();
        run_once(&app).await;
        assert_eq!(requests(&store).await.len(), 1, "six days old stays");
        store
            .put_pick_request(failed(now_secs() - 8 * 86_400))
            .await
            .unwrap();
        run_once(&app).await;
        assert!(
            requests(&store).await.is_empty(),
            "eight days old is dropped"
        );
    }

    /// Rule 20: a pick puts nothing on a list and changes no list.
    #[tokio::test]
    async fn a_pick_does_not_put_the_title_on_a_list() {
        let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();
        run_once(&app).await;
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        assert!(store.all_list_entries().await.is_empty());
        assert!(store.all_left().await.is_empty());
        assert!(store.all_leaving().await.is_empty());
    }

    /// Step 3: a request a stopped process left `Checking`, or `Fetching` with no record and no
    /// staging intent, waits again and is taken up in the same run.
    #[tokio::test]
    async fn a_pick_a_stopped_process_left_on_its_way_is_taken_up_again() {
        for state in [PickState::Checking, PickState::Fetching { since: 1 }] {
            let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
            store
                .put_pick_request(PickRequest {
                    state: state.clone(),
                    ..film_pick()
                })
                .await
                .unwrap();
            run_once(&app).await;
            assert_eq!(
                served(&store, movie_slot(FILM)).await.as_deref(),
                Some("hpick"),
                "{state:?}"
            );
        }
    }

    /// A probe that hears one audio track in `language` and counts its calls.
    struct CountingProber {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        language: &'static str,
    }
    #[async_trait]
    impl Prober for CountingProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some(self.language.into()),
                assumed: false,
            }]
            .into())
        }
    }

    fn counting(language: &'static str) -> (Arc<dyn Prober>, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Arc::new(CountingProber {
                calls: calls.clone(),
                language,
            }),
            calls,
        )
    }

    fn probes(calls: &std::sync::atomic::AtomicUsize) -> usize {
        calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn failed_for(req: &PickRequest) -> Option<&str> {
        match &req.state {
            PickState::Failed { reason, .. } => Some(reason),
            _ => None,
        }
    }

    /// A film app as [`film_app`], whose debrid service also lists the pick's release as `tpick`.
    async fn film_app_holding_the_pick(
        prober: Arc<dyn Prober>,
    ) -> (
        AppState,
        Store,
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let store = mem_store().await;
        hold_film(&store).await;
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let added = Arc::new(Mutex::new(Vec::new()));
        let provider = service(
            vec![listed("told", "hold"), listed("tpick", "hpick")],
            pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
            &deleted,
            &added,
        );
        let app = app_with(
            scraper(vec![film_release(true)]),
            provider,
            store.clone(),
            prober,
        )
        .await;
        (app, store, deleted, added)
    }

    /// A copy of the film `hpick` that a user added directly: the account mirror wrote it
    /// `Verified`, and nothing checked it.
    fn added_directly_pick() -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        added_directly(
            vec![film(FILM, "M", "2020")],
            vec![film_file("M.2020.720p.WEB-DL.mkv", 2_000_000_000, FILM)],
        )
    }

    /// `hpick` as DMM fetched it for the film, in `status`, its probe passed.
    fn fetched_pick(status: OwnedStatus) -> TitleCopy {
        TitleCopy {
            request: film_req(),
            origin: Origin::Fetched,
            added_at: now_secs(),
            status,
            provides: vec![],
            quality: Some(q1080()),
        }
    }

    /// A probe that, as it runs, moves the waiting pick `waiting` to `Fetching`, as the job's
    /// `in_the_account` does for a copy still being checked, then hears English.
    struct FetchingProber {
        store: Store,
        waiting: PickRequest,
    }
    #[async_trait]
    impl Prober for FetchingProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            let _ = self
                .store
                .set_pick_state(&self.waiting, PickState::Fetching { since: now_secs() })
                .await;
            Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
            }]
            .into())
        }
    }

    /// Ruling 16, path (a): the job turns a request `Fetching` after `observe` read the picks, and
    /// `observe` settles the copy as a plain one. The next run takes the request on from its record
    /// and swaps the pick in, so the scope is not locked for good.
    #[tokio::test]
    async fn a_pick_observe_settled_as_a_plain_copy_is_swapped_in_on_the_next_run() {
        let store = mem_store().await;
        hold_film(&store).await;
        store
            .put_owned("hpick".into(), fetched_pick(OwnedStatus::Pending))
            .await
            .unwrap();
        let waiting = film_pick();
        store.put_pick_request(waiting.clone()).await.unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let app = app_with(
            scraper(vec![film_release(true)]),
            service(
                vec![listed("told", "hold"), listed("tpick", "hpick")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &deleted,
                &Arc::default(),
            ),
            store.clone(),
            Arc::new(FetchingProber {
                store: store.clone(),
                waiting,
            }),
        )
        .await;

        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;
        assert!(matches!(
            requests(&store).await[0].state,
            PickState::Fetching { .. }
        ));
        assert_eq!(
            store.get_torrent("hpick".into()).await.unwrap().status,
            OwnedStatus::Verified
        );

        run_once(&app).await;

        assert!(requests(&store).await.is_empty(), "the request is gone");
        let marks = store.try_live_slot_picks().await.unwrap();
        assert_eq!(marks[&movie_slot(FILM)].hash, "hpick");
        assert!(store.get_torrent("hold".into()).await.is_none());
    }

    /// A probe that hears English and, as it runs, arms `switch` to let two more commits through,
    /// the reading's and the settled copy's, and fail the next.
    struct ArmingProber {
        switch: crate::store::fail_writes::WriteFailSwitch,
        per_commit: usize,
    }
    #[async_trait]
    impl Prober for ArmingProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            self.switch.arm_after(2, self.per_commit);
            Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
            }]
            .into())
        }
    }

    /// Ruling 16, path (b): `observe` settles a pick's copy but cannot note on the request that
    /// it passed. The next run takes the request on from its record and swaps the pick in.
    #[tokio::test]
    async fn a_pick_whose_pass_could_not_be_noted_is_swapped_in_on_the_next_run() {
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        crate::tasks::test_support::finish_setup(&store).await;
        hold_film(&store).await;
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        let provider = || {
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &Arc::default(),
            )
        };
        let app = app_with(
            scraper(vec![film_release(false)]),
            provider(),
            store.clone(),
            Arc::new(ArmingProber {
                switch: switch.clone(),
                per_commit,
            }),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();
        run_once(&app).await;
        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;
        switch.disarm();
        let store = switch.reopen();
        assert!(matches!(
            requests(&store).await[0].state,
            PickState::Fetching { .. }
        ));
        assert_eq!(
            store.get_torrent("hpick".into()).await.unwrap().status,
            OwnedStatus::Verified
        );

        let mut listing = provider();
        listing.torrents.push(listed("tpick", "hpick"));
        let app = app_with(
            scraper(vec![film_release(false)]),
            listing,
            store.clone(),
            audio("eng"),
        )
        .await;
        run_once(&app).await;

        assert!(requests(&store).await.is_empty(), "the request is gone");
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
    }

    /// Ruling 17: a pick of a release a user added directly, which nothing checked, is checked
    /// where it is, by its title and its probe; one that fails is not swapped in, and nothing is
    /// added or deleted.
    #[tokio::test]
    async fn an_unchecked_copy_in_the_account_is_checked_where_it_is_and_fails_a_bad_probe() {
        let (prober, calls) = counting("rus");
        let (app, store, deleted, added) = film_app_holding_the_pick(prober).await;
        store
            .put_torrent("hpick".into(), added_directly_pick())
            .await
            .unwrap();
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(probes(&calls), 1, "probed where it is");
        assert_eq!(failed_for(&requests(&store).await[0]), Some("BadAudio"));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
        assert!(added.lock().unwrap().is_empty(), "nothing is added");
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
        assert!(store.get_torrent("hpick".into()).await.is_some());
    }

    /// Ruling 17: an unchecked copy in the account whose checks pass is swapped in, with nothing
    /// added.
    #[tokio::test]
    async fn an_unchecked_copy_in_the_account_that_passes_its_checks_is_swapped_in() {
        let (prober, calls) = counting("eng");
        let (app, store, _, added) = film_app_holding_the_pick(prober).await;
        store
            .put_torrent("hpick".into(), added_directly_pick())
            .await
            .unwrap();
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(probes(&calls), 1, "probed where it is");
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        assert!(requests(&store).await.is_empty());
        assert!(added.lock().unwrap().is_empty());
    }

    /// Ruling 20: a copy in the account that DMM fetched, `Verified`, its quality not marked
    /// unchecked, is still checked where it is: a record written before the flag existed reads as
    /// checked though its probe may have answered `Accept`, so nothing is inferred from it. One
    /// whose probe fails is not swapped in; one whose probe passes is.
    #[tokio::test]
    async fn a_fetched_copy_in_the_account_is_checked_where_it_is_whatever_its_record_says() {
        for (language, swapped) in [("rus", false), ("eng", true)] {
            let (prober, calls) = counting(language);
            let (app, store, deleted, added) = film_app_holding_the_pick(prober).await;
            store
                .put_owned("hpick".into(), fetched_pick(OwnedStatus::Verified))
                .await
                .unwrap();
            store.put_pick_request(film_pick()).await.unwrap();

            run_once(&app).await;

            assert_eq!(probes(&calls), 1, "{language}: probed where it is");
            assert_eq!(
                served(&store, movie_slot(FILM)).await.as_deref() == Some("hpick"),
                swapped,
                "{language}"
            );
            if !swapped {
                assert_eq!(failed_for(&requests(&store).await[0]), Some("BadAudio"));
                assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
            }
            assert!(
                added.lock().unwrap().is_empty(),
                "{language}: nothing is added"
            );
        }
    }

    /// Ruling 21: a request found `Fetching` with no copy, no staging intent and no blacklist
    /// entry is put back to waiting and fetched again, and the third time it would go back fails
    /// with the generic reason.
    #[tokio::test]
    async fn a_pick_whose_copy_keeps_going_is_fetched_again_twice_then_fails() {
        let (app, store, _, added) =
            film_app(film_release(false), "downloaded", audio("eng")).await;
        let lost = |retakes: u32| PickRequest {
            state: PickState::Fetching { since: 1 },
            fetch_retakes: retakes,
            ..film_pick()
        };

        store.put_pick_request(lost(0)).await.unwrap();
        run_once(&app).await;
        let req = requests(&store).await.remove(0);
        assert!(matches!(req.state, PickState::Fetching { .. }), "{req:?}");
        assert_eq!(req.fetch_retakes, 1, "the first time back is counted");
        assert_eq!(added.lock().unwrap().len(), 1, "and fetched again");

        store.forget_torrent("hpick".into()).await.unwrap();
        assert!(store.remove_pick_request(&req).await.unwrap());
        assert!(store.put_pick_request(lost(2)).await.unwrap());
        run_once(&app).await;
        assert_eq!(failed_for(&requests(&store).await[0]), Some(GONE));
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "the third time, nothing is fetched"
        );
    }

    /// Ruling 21: a request written before the count existed reads with none.
    #[test]
    fn a_request_stored_without_a_count_reads_with_none() {
        let mut json = serde_json::to_value(film_pick()).unwrap();
        json.as_object_mut().unwrap().remove("fetch_retakes");
        let read: PickRequest = serde_json::from_value(json).unwrap();
        assert_eq!(read.fetch_retakes, 0);
    }

    /// Ruling 21, with ruling 18: under `AUDIO_LANGUAGE=original`, a pending pick of a title
    /// whose languages are unknown fails as at staging though its probe passes, since the probe
    /// checked no audio: `Unverifiable`, deleted and not blacklisted.
    #[tokio::test]
    async fn a_pending_pick_whose_probe_checked_no_audio_fails_as_at_staging() {
        let store = mem_store().await;
        let unknown = AcquireRequest {
            original_language: None,
            spoken_languages: None,
            ..film_req()
        };
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: unknown,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080()),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let added = Arc::new(Mutex::new(Vec::new()));
        let app = app_with(
            scraper(vec![film_release(false)]),
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &deleted,
                &added,
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        let mut config = (*app.config.get()).clone();
        config.acquisition.prefs.audio = crate::config::AudioReq::Original;
        app.config.set(config);
        store.put_pick_request(film_pick()).await.unwrap();
        run_once(&app).await;
        assert_eq!(added.lock().unwrap().len(), 1);

        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(UNVERIFIABLE));
        assert!(store.get_torrent("hpick".into()).await.is_none());
        assert!(deleted.lock().unwrap().contains(&"tpick".to_string()));
        assert!(store
            .blacklist_entries_for(MediaKind::Movie, FILM)
            .await
            .is_empty());
    }

    /// A probe that defers on its first call, then hears English.
    struct DeferringOnceProber {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl Prober for DeferringOnceProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(ProbeError::Transient);
            }
            Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
            }]
            .into())
        }
    }

    /// A probe that always defers.
    struct AlwaysDeferringProber;
    #[async_trait]
    impl Prober for AlwaysDeferringProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            Err(ProbeError::Transient)
        }
    }

    /// Ruling 22: a check where it is that keeps being put off keeps the time it was first put
    /// off, stays in flight before a day has passed, and fails `ProbeUnfetchable` once it has,
    /// with nothing deleted, so the scope is free for another pick.
    #[tokio::test]
    async fn a_check_put_off_for_a_day_fails_the_pick() {
        let store = mem_store().await;
        hold_film(&store).await;
        store
            .put_torrent("hpick".into(), added_directly_pick())
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let search = scraper(vec![film_release(true)]);
        let app = app_with(
            search.clone(),
            service(
                vec![listed("told", "hold"), listed("tpick", "hpick")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &deleted,
                &Arc::default(),
            ),
            store.clone(),
            Arc::new(AlwaysDeferringProber),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();

        let before = now_secs();
        run_once(&app).await;
        let first = requests(&store).await.remove(0);
        assert!(
            matches!(first.state, PickState::Fetching { .. }),
            "{first:?}"
        );
        let at = first.check_put_off_at.expect("the first put-off is noted");
        assert!(at >= before);

        let put_off_since = |secs: u64| PickRequest {
            check_put_off_at: Some(now_secs() - secs),
            ..first.clone()
        };
        let restore = |req: PickRequest| {
            let store = store.clone();
            async move {
                let stored = requests(&store).await.remove(0);
                assert!(store.remove_pick_request(&stored).await.unwrap());
                assert!(store.put_pick_request(req).await.unwrap());
            }
        };
        let almost = put_off_since(CHECK_PUT_OFF_LIMIT_SECS - 3600);
        restore(almost.clone()).await;
        run_once(&app).await;
        let still = requests(&store).await.remove(0);
        assert!(still.state.in_flight(), "{still:?}");
        assert_eq!(
            still.check_put_off_at, almost.check_put_off_at,
            "the first put-off time is kept"
        );

        restore(put_off_since(CHECK_PUT_OFF_LIMIT_SECS + 1)).await;
        run_once(&app).await;
        let failed = requests(&store).await.remove(0);
        assert_eq!(failed_for(&failed), Some("ProbeUnfetchable"));
        assert!(!failed.state.in_flight());
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
        assert!(store.get_torrent("hpick".into()).await.is_some());
        assert_eq!(search.call_count(), 1, "no run after the first searched");
        assert!(
            store.put_pick_request(film_pick()).await.unwrap(),
            "the scope is free"
        );
    }

    /// Ruling 21: a check where it is that is put off leaves the request `Fetching`, so the next
    /// run takes it up from its copy without searching again.
    #[tokio::test]
    async fn a_check_in_the_account_that_is_put_off_is_taken_up_without_a_new_search() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store = mem_store().await;
        hold_film(&store).await;
        store
            .put_torrent("hpick".into(), added_directly_pick())
            .await
            .unwrap();
        let search = scraper(vec![film_release(true)]);
        let app = app_with(
            search.clone(),
            service(
                vec![listed("told", "hold"), listed("tpick", "hpick")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &Arc::default(),
            ),
            store.clone(),
            Arc::new(DeferringOnceProber {
                calls: calls.clone(),
            }),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;
        assert!(
            matches!(requests(&store).await[0].state, PickState::Fetching { .. }),
            "{:?}",
            requests(&store).await[0].state
        );

        run_once(&app).await;
        assert_eq!(search.call_count(), 1, "the second run does not search");
        assert_eq!(probes(&calls), 2);
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        assert!(requests(&store).await.is_empty());
    }

    /// Put `req` in place of the request stored for its scope, whatever state that one is in.
    async fn replace_request(store: &Store, req: PickRequest) {
        if let Some(stored) = requests(store).await.into_iter().next() {
            assert!(store.remove_pick_request(&stored).await.unwrap());
        }
        assert!(store.put_pick_request(req).await.unwrap());
    }

    /// Ruling 27 (engine I1): a `Fetching` request whose copy settled `Verified` and then left
    /// the account is put off, its first put-off time noted, and fails `ProbeUnfetchable` once
    /// that is a day old, so its scope is not locked for good. Nothing is added or deleted.
    #[tokio::test]
    async fn a_settled_copy_missing_from_the_account_is_put_off_then_fails_after_a_day() {
        let (app, store, deleted, added) =
            film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .put_owned("hpick".into(), fetched_pick(OwnedStatus::Verified))
            .await
            .unwrap();
        store
            .put_pick_request(PickRequest {
                state: PickState::Fetching { since: 1 },
                ..film_pick()
            })
            .await
            .unwrap();

        run_once(&app).await;
        let put_off = requests(&store).await.remove(0);
        assert!(put_off.state.in_flight(), "{put_off:?}");
        assert!(
            put_off.check_put_off_at.is_some(),
            "the missing copy counts as a put-off: {put_off:?}"
        );

        replace_request(
            &store,
            PickRequest {
                check_put_off_at: Some(now_secs() - CHECK_PUT_OFF_LIMIT_SECS - 1),
                ..put_off
            },
        )
        .await;
        run_once(&app).await;
        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some(PROBE_UNFETCHABLE)
        );
        assert!(added.lock().unwrap().is_empty());
        assert!(deleted.lock().unwrap().is_empty());
    }

    /// Ruling 27 (engine I2): a `Passed` pick whose torrent the account no longer lists swaps
    /// nothing in and prunes nothing: the slot keeps `hold`, which stays in the account. The pick
    /// is put off, and fails once that is a day old.
    #[tokio::test]
    async fn a_passed_pick_whose_copy_left_the_account_swaps_and_prunes_nothing() {
        let (app, store, deleted, _) =
            film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .put_owned("hpick".into(), fetched_pick(OwnedStatus::Verified))
            .await
            .unwrap();
        let passed = PickRequest {
            state: PickState::Passed {
                slot_files: vec![(movie_slot(FILM), "M.2020.720p.WEB-DL.mkv".into())],
            },
            ..film_pick()
        };
        store.put_pick_request(passed.clone()).await.unwrap();

        run_once(&app).await;
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
        assert!(store.try_live_slot_picks().await.unwrap().is_empty());
        assert!(store.get_torrent("hold".into()).await.is_some());
        assert!(deleted.lock().unwrap().is_empty(), "nothing is pruned");
        let put_off = requests(&store).await.remove(0);
        assert_eq!(put_off.state, passed.state, "it waits to be swapped in");
        assert!(put_off.check_put_off_at.is_some(), "{put_off:?}");

        replace_request(
            &store,
            PickRequest {
                check_put_off_at: Some(now_secs() - CHECK_PUT_OFF_LIMIT_SECS - 1),
                ..put_off
            },
        )
        .await;
        run_once(&app).await;
        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some(PROBE_UNFETCHABLE)
        );
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
        assert!(deleted.lock().unwrap().is_empty());
    }

    /// Ruling 27 (engine I3): a ready pick whose staging check is put off goes back to waiting
    /// with its first put-off time noted, and once that is a day old the next put-off fails it
    /// `ProbeUnfetchable`. Each staged copy is deleted again, so nothing is left in the account.
    #[tokio::test]
    async fn a_ready_pick_whose_staging_check_keeps_being_put_off_fails_after_a_day() {
        let (app, store, deleted, added) = film_app(
            film_release(true),
            "downloaded",
            Arc::new(AlwaysDeferringProber),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;
        let waiting = requests(&store).await.remove(0);
        assert_eq!(waiting.state, PickState::Waiting, "{waiting:?}");
        assert!(
            waiting.check_put_off_at.is_some(),
            "the put-off is noted: {waiting:?}"
        );

        replace_request(
            &store,
            PickRequest {
                check_put_off_at: Some(now_secs() - CHECK_PUT_OFF_LIMIT_SECS - 1),
                ..waiting
            },
        )
        .await;
        run_once(&app).await;
        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some(PROBE_UNFETCHABLE)
        );
        assert_eq!(added.lock().unwrap().len(), 2);
        assert_eq!(
            deleted.lock().unwrap().as_slice(),
            ["tpick", "tpick"],
            "every staged copy is deleted again"
        );
        assert!(store.get_torrent("hpick".into()).await.is_none());
    }

    /// The log of a pick put off for a day says what the debrid service answered to the first lookup
    /// after its add, by the status alone.
    #[tokio::test]
    async fn the_log_of_a_pick_put_off_for_a_day_says_what_the_lookup_answered() {
        for (status, said) in [(Some(502), "502"), (Some(401), "401"), (None, "no answer")] {
            let store = mem_store().await;
            hold_film(&store).await;
            let added = Arc::new(Mutex::new(Vec::new()));
            let provider = MockProvider {
                info_status: status
                    .map(|s| ("tpick".to_string(), s))
                    .into_iter()
                    .collect(),
                fail_info_ids: (status.is_none().then(|| "tpick".to_string()).into_iter())
                    .collect(),
                ..service(
                    vec![listed("told", "hold")],
                    pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                    &Arc::default(),
                    &added,
                )
            };
            let found = scraper(vec![film_release(true)]);
            let app = app_with(found, provider, store.clone(), audio("eng")).await;
            store
                .put_pick_request(PickRequest {
                    check_put_off_at: Some(now_secs() - CHECK_PUT_OFF_LIMIT_SECS - 1),
                    ..film_pick()
                })
                .await
                .unwrap();
            let run = run_once(&app);
            let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, run).await;
            assert_eq!(added.lock().unwrap().len(), 1);
            let line = logs.lines().find(|line| line.contains("put off for a day"));
            assert!(
                line.is_some_and(|line| line.contains(said)),
                "{said}: {logs}"
            );
        }
    }

    /// Ruling 29: a request whose copy went is fetched again with its put-off time cleared, so a
    /// put-off of the copy it had does not count against the new one.
    #[tokio::test]
    async fn a_pick_fetched_again_starts_its_put_off_afresh() {
        let (app, store, _, added) =
            film_app(film_release(false), "downloaded", audio("eng")).await;
        store
            .put_pick_request(PickRequest {
                state: PickState::Fetching { since: 1 },
                check_put_off_at: Some(1),
                ..film_pick()
            })
            .await
            .unwrap();

        run_once(&app).await;

        assert_eq!(added.lock().unwrap().len(), 1, "fetched again");
        let req = requests(&store).await.remove(0);
        assert!(matches!(req.state, PickState::Fetching { .. }), "{req:?}");
        assert_eq!(req.check_put_off_at, None);
    }

    /// Rule 32 and ruling 29: the job checks again, when it takes a request up, that the title is
    /// one a pick may be made for. A title that started leaving since the pick fails it, with
    /// nothing searched or added.
    #[tokio::test]
    async fn a_pick_of_a_title_that_started_leaving_fails_when_it_is_taken_up() {
        let (app, store, _, added) = film_app(film_release(true), "downloaded", audio("eng")).await;
        crate::tasks::test_support::list(
            &store,
            "a",
            MediaType::Movie,
            FILM,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();
        store
            .apply_list_changes(
                vec![crate::watchlist::ListChange::Remove {
                    user_id: "a".into(),
                    media_type: MediaType::Movie,
                    tmdb_id: FILM,
                    reason: crate::watchlist::LeftReason::Removed,
                }],
                now_secs(),
            )
            .await
            .unwrap();
        assert!(!store.all_leaving().await.is_empty(), "the film is leaving");

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(NOT_LISTED));
        assert_eq!(failure_words(NOT_LISTED), "nobody lists the title");
        assert!(added.lock().unwrap().is_empty());
    }

    /// A TMDB on loopback that knows the film, with `imdb` as its IMDB id, and the app made to
    /// read it. Keep the server for as long as the app reads it.
    async fn film_tmdb(
        app: &mut AppState,
        imdb: Option<&str>,
    ) -> crate::test_loopback::routes::Server {
        use crate::test_loopback::routes::{spawn, Reply};
        let ids = match imdb {
            Some(id) => format!(r#"{{"imdb_id":"{id}"}}"#),
            None => r#"{"imdb_id":null}"#.to_string(),
        };
        let tmdb = spawn(vec![
            ("/movie/27205/external_ids?api_key=k", Reply::json(&ids)),
            (
                "/movie/27205?api_key=k",
                Reply::json(
                    r#"{"title":"M","release_date":"2020-01-01","original_language":"en",
                        "spoken_languages":[{"iso_639_1":"en"}]}"#,
                ),
            ),
        ])
        .await;
        app.tmdb_client = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.base_url.clone())
                .unwrap(),
        );
        tmdb
    }

    /// Rule 32 needs the records to tell a title the library holds as its own: a run that cannot
    /// read them takes no request up, and the pick waits, though TMDB would give the search what
    /// it needs.
    #[tokio::test]
    async fn a_pick_waits_while_the_records_cannot_be_read() {
        let search = scraper(vec![film_release(true)]);
        let store = mem_store().await;
        hold_film(&store).await;
        let added = Arc::new(Mutex::new(Vec::new()));
        let mut app = app_with(
            search.clone(),
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &added,
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        let _tmdb = film_tmdb(&mut app, Some("tt1")).await;
        store.put_pick_request(film_pick()).await.unwrap();
        store.fail_torrent_reads_after(0);

        run_once(&app).await;

        store.fail_torrent_reads_after(usize::MAX);
        assert_eq!(requests(&store).await[0].state, PickState::Waiting);
        assert_eq!(search.call_count(), 0, "nothing is searched");
        assert!(added.lock().unwrap().is_empty());
    }

    /// Ruling 29: a title TMDB knows no IMDB id for fails the pick with a reason of its own, worded
    /// as the pages word such a title.
    #[tokio::test]
    async fn a_pick_of_a_title_with_no_imdb_id_says_its_details_are_incomplete() {
        let store = mem_store().await;
        crate::tasks::test_support::list(
            &store,
            "a",
            MediaType::Movie,
            FILM,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let added = Arc::new(Mutex::new(Vec::new()));
        let mut app = app_with(
            scraper(vec![film_release(true)]),
            service(
                vec![],
                pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
                &Arc::default(),
                &added,
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        let _tmdb = film_tmdb(&mut app, None).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(NO_IMDB_ID));
        assert_eq!(
            failure_words(NO_IMDB_ID),
            "the title's details are incomplete"
        );
        assert!(added.lock().unwrap().is_empty());
    }

    /// `in_the_account`'s pending arm: a copy in the account still being checked is left to
    /// `observe`, the request `Fetching`, with nothing added.
    #[tokio::test]
    async fn a_copy_in_the_account_still_being_checked_is_left_to_observe() {
        let (prober, calls) = counting("eng");
        let (app, store, _, added) = film_app_holding_the_pick(prober).await;
        store
            .put_owned("hpick".into(), fetched_pick(OwnedStatus::Pending))
            .await
            .unwrap();
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert!(matches!(
            requests(&store).await[0].state,
            PickState::Fetching { .. }
        ));
        assert_eq!(probes(&calls), 0);
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
    }

    /// Ruling 18: a pending pick whose tracks `observe` cannot read fails as `stage_pick` fails
    /// it: `Unverifiable`, its copy deleted and not blacklisted, and nothing fetched in its place.
    #[tokio::test]
    async fn a_pending_pick_whose_tracks_cannot_be_read_fails_and_is_deleted_unblacklisted() {
        let (app, store, deleted, added) = film_app(
            film_release(false),
            "downloaded",
            Arc::new(CannedProber(Err(ProbeError::Unsupported))),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();
        run_once(&app).await;

        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some("Unverifiable"));
        assert!(store.get_torrent("hpick".into()).await.is_none());
        assert!(deleted.lock().unwrap().contains(&"tpick".to_string()));
        assert!(store
            .blacklist_entries_for(MediaKind::Movie, FILM)
            .await
            .is_empty());
        assert_eq!(added.lock().unwrap().len(), 1, "nothing else is fetched");
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
    }

    /// `take_up`'s refusal of a release turned away for the title: the pick fails, nothing added.
    #[tokio::test]
    async fn a_pick_turned_away_for_its_title_fails_with_nothing_added() {
        let (app, store, _, added) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .turn_away(vec![crate::turned_away::fixtures::row(
                "hpick",
                crate::turned_away::Scope::Everything,
                vec![film_scope().title],
                1,
            )])
            .await
            .unwrap();
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(TURNED_AWAY));
        assert!(added.lock().unwrap().is_empty());
    }

    /// `take_up`'s refusal of a release a correction moved away from the title.
    #[tokio::test]
    async fn a_pick_corrected_away_from_its_title_fails_with_nothing_added() {
        let (app, store, _, added) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .put_corrections(
                "hpick".into(),
                vec![crate::corrections::fixtures::correction(
                    "M.2020.720p.WEB-DL.mkv",
                    10,
                    crate::torrents::Placement::Film { tmdb_id: FILM },
                    crate::torrents::Placement::Film {
                        tmdb_id: OTHER_FILM,
                    },
                )],
            )
            .await
            .unwrap();
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(CORRECTED_AWAY));
        assert!(added.lock().unwrap().is_empty());
    }

    /// A pick of an episode of the show: S02E01, of the pack `hpack`.
    fn show_pick() -> PickRequest {
        pick(
            PickScope {
                title: TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: SHOW,
                },
                episode: Some((2, 1)),
            },
            "hpack",
            Holds::Season(2),
            PickState::Waiting,
        )
    }

    /// A release `hpack` the search names `name`, which the debrid service holds ready when
    /// `ready`.
    fn pack_release(name: &str, ready: bool) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("{name}\n👤 50{}", if ready { " RD+" } else { "" }),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        }
    }

    /// A show app: the library holds the single `s9` of S02E09 and serves it, listed as `t-s9`;
    /// the search offers `release`, and the debrid service adds it as `tpick` holding `files`.
    async fn show_app(
        release: RawCandidate,
        files: &[&str],
        prober: Arc<dyn Prober>,
    ) -> (
        AppState,
        Store,
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<Vec<String>>>,
    ) {
        use crate::torrents::fixtures::{episode_file, fetched, show};
        let store = mem_store().await;
        let held = show(SHOW, "Show", "2019");
        store
            .put_torrent(
                "s9".into(),
                fetched(
                    &held,
                    vec![held.clone()],
                    vec![episode_file(
                        "Show.S02E09.mkv",
                        1_000_000_000,
                        SHOW,
                        &[(2, 9)],
                    )],
                ),
            )
            .await
            .unwrap();
        store
            .put_selection(
                episode_slot(SHOW, 2, 9),
                SelectionEntry {
                    hash: "s9".into(),
                    file_path: "Show.S02E09.mkv".into(),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let added = Arc::new(Mutex::new(Vec::new()));
        let info = TorrentInfo {
            hash: "hpack".into(),
            ..pick_info("downloaded", files)
        };
        let provider = service(vec![listed("t-s9", "s9")], info, &deleted, &added);
        let app = app_with(scraper(vec![release]), provider, store.clone(), prober).await;
        (app, store, deleted, added)
    }

    /// `take_up`'s refusal of a release the search says holds several seasons (decision 8).
    #[tokio::test]
    async fn a_release_the_search_says_holds_several_seasons_fails_the_pick() {
        let (app, store, _, added) = show_app(
            pack_release("Show.S01-S02.1080p.WEB-DL.x264", true),
            &["Show.S02/Show.S02E01.mkv"],
            audio("eng"),
        )
        .await;
        store.put_pick_request(show_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some(crate::upgrade::SEVERAL_SEASONS)
        );
        assert!(added.lock().unwrap().is_empty());
    }

    /// `stage_pick`'s refusal of a pack whose files span seasons, though the search named one: it
    /// fails, and the staged copy is deleted and leaves no record.
    #[tokio::test]
    async fn a_ready_pack_whose_files_span_seasons_fails_and_is_deleted() {
        let (app, store, deleted, _) = show_app(
            pack_release("Show.S02.1080p.WEB-DL.x264", true),
            &["Show.S02/Show.S02E01.mkv", "Show.S03/Show.S03E01.mkv"],
            audio("eng"),
        )
        .await;
        store.put_pick_request(show_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some(crate::upgrade::SEVERAL_SEASONS)
        );
        assert!(deleted.lock().unwrap().contains(&"tpick".to_string()));
        assert!(store.get_torrent("hpack".into()).await.is_none());
    }

    /// `stage_pick`'s refusal of a release that lacks the episode searched.
    #[tokio::test]
    async fn a_ready_release_that_lacks_the_episode_fails_and_is_deleted() {
        let (app, store, deleted, _) = show_app(
            pack_release("Show.S02.1080p.WEB-DL.x264", true),
            &["Show.S02/Show.S02E02.mkv"],
            audio("eng"),
        )
        .await;
        store.put_pick_request(show_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some("EpisodeMissing")
        );
        assert_eq!(failure_words("EpisodeMissing"), "it lacks the episode");
        assert!(deleted.lock().unwrap().contains(&"tpick".to_string()));
        assert!(store.get_torrent("hpack".into()).await.is_none());
    }

    /// Rule 8 of the numbering design: a picked pack of the search's season 3, which is TMDB's
    /// season 2, is read in the search's numbering for the episode picked, and fills the slots of
    /// TMDB's episodes with the files that hold them.
    #[tokio::test]
    async fn a_picked_pack_in_the_searchs_numbering_fills_tmdbs_slots() {
        const E1: &str = "Show.S03/Show.S03E01.mkv";
        const E2: &str = "Show.S03/Show.S03E02.mkv";
        use crate::torrents::fixtures::{episode_file, fetched, show};
        let store = mem_store().await;
        let row = crate::numbering::fixtures::row_in_force(
            "tt0000077",
            crate::numbering::fixtures::money_heist(),
        );
        store.put_numbering(SHOW, row).await.unwrap();
        let held = show(SHOW, "Show", "2019");
        let s9 = episode_file("Show.S04E01.mkv", 1_000_000_000, SHOW, &[(2, 9)]);
        store
            .put_torrent("s9".into(), fetched(&held, vec![held.clone()], vec![s9]))
            .await
            .unwrap();
        // As TorBox lists a torrent: with no links, so every file is one the library serves.
        let info = TorrentInfo {
            hash: "hpack".into(),
            links: Vec::new(),
            ..pick_info("downloaded", &[E1, E2])
        };
        let app = app_with(
            scraper(vec![pack_release("Show.S03.1080p.WEB-DL.x264", true)]),
            service(
                vec![listed("t-s9", "s9")],
                info,
                &Arc::default(),
                &Arc::default(),
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        store.put_pick_request(show_pick()).await.unwrap();

        run_once(&app).await;

        assert!(
            requests(&store).await.is_empty(),
            "{:?}",
            requests(&store).await
        );
        for (e, file) in [(1, E1), (2, E2)] {
            let slot = store.get_selection(episode_slot(SHOW, 2, e)).await.unwrap();
            assert_eq!(
                (slot.hash.as_str(), slot.file_path.as_str()),
                ("hpack", file)
            );
        }
        assert_eq!(
            store.get_owned("hpack".into()).await.unwrap().provides,
            vec![(2, 1), (2, 2)]
        );
    }

    /// Ruling 19: a ready release of the film with no file for it fails with a film's reason, worded
    /// as a film's.
    #[tokio::test]
    async fn a_ready_release_with_no_file_for_the_film_fails_saying_so() {
        let store = mem_store().await;
        hold_film(&store).await;
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let app = app_with(
            scraper(vec![film_release(true)]),
            service(
                vec![listed("told", "hold")],
                pick_info("downloaded", &["readme.txt"]),
                &deleted,
                &Arc::default(),
            ),
            store.clone(),
            audio("eng"),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        let reason = failed_for(&requests(&store).await[0]).map(str::to_string);
        assert_eq!(reason.as_deref(), Some("FilmMissing"));
        assert_eq!(failure_words("FilmMissing"), "it lacks the film");
        assert!(deleted.lock().unwrap().contains(&"tpick".to_string()));
    }

    /// Ruling 19, with rule 6 and decision 8: a pending pick of a pack whose files span seasons
    /// fails at `observe` as it fails at staging, its copy deleted and not blacklisted.
    #[tokio::test]
    async fn a_pending_pack_whose_files_span_seasons_fails_at_observe_as_at_staging() {
        let (app, store, deleted, added) = show_app(
            pack_release("Show.S02.1080p.WEB-DL.x264", false),
            &["Show.S02/Show.S02E01.mkv", "Show.S03/Show.S03E01.mkv"],
            audio("eng"),
        )
        .await;
        store.put_pick_request(show_pick()).await.unwrap();
        run_once(&app).await;
        assert_eq!(added.lock().unwrap().len(), 1);

        app.engine
            .observe(&[listed("t-s9", "s9"), listed("tpick", "hpack")])
            .await;

        assert_eq!(
            failed_for(&requests(&store).await[0]),
            Some(crate::upgrade::SEVERAL_SEASONS)
        );
        assert!(store.get_torrent("hpack".into()).await.is_none());
        assert!(deleted.lock().unwrap().contains(&"tpick".to_string()));
        assert!(store
            .blacklist_entries_for(MediaKind::Series, SHOW)
            .await
            .is_empty());
    }

    /// `wait_again`'s blacklisted arm: a pick a stopped process left on its way, whose release has
    /// since been blacklisted for the title, fails with that entry's reason, nothing added.
    #[tokio::test]
    async fn a_pick_left_on_its_way_whose_release_was_blacklisted_since_fails_with_that_reason() {
        let (app, store, _, added) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .put_pick_request(PickRequest {
                state: PickState::Checking,
                ..film_pick()
            })
            .await
            .unwrap();
        store
            .blacklist_add(MediaKind::Movie, FILM, "hpick".into(), "BadAudio", 1)
            .await
            .unwrap();

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some("BadAudio"));
        assert!(added.lock().unwrap().is_empty());
    }

    /// `swap_held`'s `Gone`: a passed pick whose copy has gone fails.
    #[tokio::test]
    async fn a_passed_pick_whose_copy_is_gone_fails() {
        let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store
            .put_pick_request(PickRequest {
                state: PickState::Passed {
                    slot_files: vec![(movie_slot(FILM), "M.2020.720p.WEB-DL.mkv".into())],
                },
                ..film_pick()
            })
            .await
            .unwrap();

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(GONE));
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hold")
        );
    }

    /// `fetch`'s `AddFailed`: a release the debrid service refuses to add fails the pick.
    #[tokio::test]
    async fn a_pick_the_debrid_service_will_not_add_fails() {
        let store = mem_store().await;
        hold_film(&store).await;
        let mut provider = service(
            vec![listed("told", "hold")],
            pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
            &Arc::default(),
            &Arc::default(),
        );
        provider.fail_add_magnet_hashes = ["hpick".to_string()].into();
        let app = app_with(
            scraper(vec![film_release(false)]),
            provider,
            store.clone(),
            audio("eng"),
        )
        .await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(failed_for(&requests(&store).await[0]), Some(ADD_FAILED));
        assert!(store.get_torrent("hpick".into()).await.is_none());
    }

    /// The `Busy` break: a busy debrid service puts the pick back to waiting and ends the run, so
    /// the next pick is not searched for.
    #[tokio::test]
    async fn a_busy_debrid_service_ends_the_run_with_the_pick_waiting() {
        let store = mem_store().await;
        hold_film(&store).await;
        let mut provider = service(
            vec![listed("told", "hold")],
            pick_info("downloaded", &["M.2020.720p.WEB-DL.mkv"]),
            &Arc::default(),
            &Arc::default(),
        );
        provider.add_magnet_busy = true;
        let search = scraper(vec![film_release(false)]);
        let app = app_with(search.clone(), provider, store.clone(), audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();
        let other = pick(
            PickScope {
                title: TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: OTHER_FILM,
                },
                episode: None,
            },
            "hother",
            Holds::Film,
            PickState::Waiting,
        );
        store.put_pick_request(other).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            search.call_count(),
            1,
            "the second pick is not searched for"
        );
        for req in requests(&store).await {
            assert_eq!(req.state, PickState::Waiting, "{}", req.hash);
        }
    }

    /// Ruling 19: a pick whose release the account lists while a staging intent is open on it, and
    /// which has no record (a stopped process left it mid-staging, or the upgrade pass is staging
    /// it now), waits rather than fails.
    #[tokio::test]
    async fn a_pick_whose_release_is_being_staged_waits() {
        for state in [PickState::Checking, PickState::Waiting] {
            let (app, store, _, added) = film_app_holding_the_pick(audio("eng")).await;
            assert!(store
                .claim_staging_intent("hpick".into(), now_secs())
                .await
                .unwrap());
            store
                .put_pick_request(PickRequest {
                    state: state.clone(),
                    ..film_pick()
                })
                .await
                .unwrap();

            run_once(&app).await;

            assert_eq!(
                requests(&store).await[0].state,
                PickState::Waiting,
                "{state:?}"
            );
            assert!(added.lock().unwrap().is_empty(), "{state:?}");
        }
    }

    /// A probe that hears English and, as it runs, sets the idle window to a day.
    struct ConfigChangingProber {
        config: Arc<std::sync::OnceLock<crate::config::ConfigHandle>>,
    }
    #[async_trait]
    impl Prober for ConfigChangingProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            let handle = self.config.get().expect("set before the run");
            let mut config = (*handle.get()).clone();
            config.upgrade.idle_secs = 86_400;
            handle.set(config);
            Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
            }]
            .into())
        }
    }

    /// Ruling 19: a run keeps the configuration it started with. The idle window changes while the
    /// pick is probed; the swap that follows reads the window the run started with.
    #[tokio::test]
    async fn a_run_keeps_the_configuration_it_started_with() {
        let config = Arc::new(std::sync::OnceLock::new());
        let (mut app, store, _, _) = film_app(
            film_release(true),
            "downloaded",
            Arc::new(ConfigChangingProber {
                config: config.clone(),
            }),
        )
        .await;
        let mut started = (*app.config.get()).clone();
        started.upgrade.idle_secs = 0;
        app.config.set(started);
        config.set(app.config.clone()).ok();
        let reads = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        reads.touch("hold").await;
        app.read_activity = reads;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
    }

    /// The pick job's words follow DESIGN.md: none says "download", "torrent" or "cached".
    #[test]
    fn the_failure_words_name_no_download_torrent_or_cache() {
        for reason in [
            "WrongTitle",
            "BadAudio",
            "BadSubtitle",
            "Corrupt",
            "EpisodeMissing",
            "FilmMissing",
            "Dead",
            "Stalled",
            "NeverResolved",
            "InfoUnfetchable",
            "SelectStuck",
            "ProbeUnfetchable",
            "Unverifiable",
            NOT_OFFERED,
            TURNED_AWAY,
            CORRECTED_AWAY,
            ADD_FAILED,
            NOT_A_COPY,
            GONE,
            crate::upgrade::SEVERAL_SEASONS,
            "",
        ] {
            let words = failure_words(reason).to_ascii_lowercase();
            for banned in ["download", "torrent", "cached"] {
                assert!(!words.contains(banned), "{reason}: {words}");
            }
        }
        assert_eq!(failure_words("WrongTitle"), "it is another title");
        assert_eq!(
            failure_words("Stalled"),
            "the debrid service could not fetch it"
        );
        assert_eq!(
            failure_words("Unverifiable"),
            "DMM could not check its sound"
        );
        // A check put off for a day fails as one whose file the probe could not fetch, so the
        // words cover both.
        assert_eq!(failure_words("ProbeUnfetchable"), "DMM could not check it");
        assert_eq!(failure_words("BadSubtitle"), "something went wrong");
    }

    // ── picks above the cap ──────────────────────────────────────────────────────────────────

    /// A 2160p release `hpick` of the film, above the default 1080p cap, which the debrid service
    /// holds ready when `ready`, shared by `seeders`.
    fn uhd_release(ready: bool, seeders: u32) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n4k".into(),
            description: format!(
                "M.2020.2160p.WEB-DL.x265\n👤 {seeders}{}",
                if ready { " RD+" } else { "" }
            ),
            ..film_release(ready)
        }
    }

    /// [`film_pick`] made with "Pick anyway".
    fn over_the_cap_pick() -> PickRequest {
        PickRequest {
            over_the_cap: true,
            ..film_pick()
        }
    }

    /// The quality a copy of `release` is recorded with: its own resolution, above the cap too.
    fn owned_quality(release: &RawCandidate) -> crate::release::QualitySummary {
        crate::release::QualitySummary::of(&crate::release::parse(release))
    }

    fn failed_not_offered(req: &PickRequest) -> bool {
        matches!(
            &req.state,
            PickState::Failed { reason, .. } if failure_words(reason) == "the search no longer offers this release"
        )
    }

    /// Rule 19 of the numbering design: a pick made above the cap is taken while the search still
    /// offers the release and the cap alone drops it. The copy is a stopgap: its slot's mark says
    /// it went over the cap.
    #[tokio::test]
    async fn the_job_takes_a_release_the_cap_alone_drops() {
        let release = uhd_release(true, 50);
        let (app, store, _, _) = film_app(release, "downloaded", audio("eng")).await;
        store.put_pick_request(over_the_cap_pick()).await.unwrap();

        run_once(&app).await;

        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        let marks = store.try_live_slot_picks().await.unwrap();
        assert!(marks[&movie_slot(FILM)].over_the_cap);
        assert!(requests(&store).await.is_empty());
    }

    /// Rule 19: a pick made above the cap whose release the search now drops for something else
    /// too, here as neither ready nor shared, is no longer offered.
    #[tokio::test]
    async fn the_job_refuses_one_now_dropped_for_something_else() {
        let (app, store, _, added) =
            film_app(uhd_release(false, 0), "downloaded", audio("eng")).await;
        store.put_pick_request(over_the_cap_pick()).await.unwrap();

        run_once(&app).await;

        assert!(failed_not_offered(&requests(&store).await[0]));
        assert!(added.lock().unwrap().is_empty());
    }

    /// A pick made with "Pick this release" never takes a release a hard filter drops, the cap
    /// included.
    #[tokio::test]
    async fn a_plain_pick_never_takes_a_filtered_release() {
        let (app, store, _, added) =
            film_app(uhd_release(true, 50), "downloaded", audio("eng")).await;
        store.put_pick_request(film_pick()).await.unwrap();

        run_once(&app).await;

        assert!(failed_not_offered(&requests(&store).await[0]));
        assert!(added.lock().unwrap().is_empty());
    }

    /// A pick made above the cap whose release the cap no longer drops (the cap was raised, or the
    /// search reads it at a lower resolution now) is taken as a plain pick: its mark is no
    /// stopgap's.
    #[tokio::test]
    async fn a_pick_above_the_cap_the_cap_no_longer_drops_is_taken_as_a_plain_pick() {
        let (app, store, _, _) = film_app(film_release(true), "downloaded", audio("eng")).await;
        store.put_pick_request(over_the_cap_pick()).await.unwrap();

        let ((), logs) = crate::test_log::capture_async(tracing::Level::INFO, run_once(&app)).await;

        let marks = store.try_live_slot_picks().await.unwrap();
        assert_eq!(marks[&movie_slot(FILM)].hash, "hpick");
        assert!(!marks[&movie_slot(FILM)].over_the_cap);
        // The log says why the copy is no stopgap.
        assert!(
            logs.lines()
                .any(|line| line.contains("hpick") && line.contains("taken as a plain pick")),
            "{logs}"
        );
    }

    /// Rule 32 of the points design: a release of a ruled-out kind that an admin picked is taken,
    /// whether the debrid service holds it ready or not, and its mark says nothing of the kind. So
    /// is one above the cap too, by a pick made above it; one made above a cap that was raised
    /// since is a plain pick then.
    #[tokio::test]
    async fn the_job_takes_a_picked_release_of_a_ruled_out_kind() {
        for (release, pick, above) in [
            (film_release(true), film_pick(), false),
            (film_release(false), film_pick(), false),
            (uhd_release(true, 50), over_the_cap_pick(), true),
            (film_release(true), over_the_cap_pick(), false),
        ] {
            let case = format!("{}, {above}", release.description);
            let (mut app, store, deleted, _) = film_app(release, "downloaded", audio("eng")).await;
            let mut config = (*app.config.get()).clone();
            config.acquisition.prefs.points.web.never = true;
            app.config.set(config);
            store.put_pick_request(pick).await.unwrap();
            run_once(&app).await;
            app.engine
                .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
                .await;
            listing_the_pick(&mut app, &deleted);
            run_once(&app).await;
            let serves = served(&store, movie_slot(FILM)).await;
            assert_eq!(serves.as_deref(), Some("hpick"), "{case}");
            let marks = store.try_live_slot_picks().await.unwrap();
            assert_eq!(marks[&movie_slot(FILM)].over_the_cap, above, "{case}");
        }
    }

    /// A probe that hears English in a file of this codec.
    struct InCodec(crate::points::Codec);
    #[async_trait]
    impl Prober for InCodec {
        async fn probe(&self, url: &str) -> Result<Probed, ProbeError> {
            let mut probed = audio("eng").probe(url).await?;
            probed.video.codec = Some(self.0);
            Ok(probed)
        }
    }

    /// Planning decision 3 of the points plan: an admin's pick goes through whatever its file turns
    /// out to be, whether it was ready or had to be fetched.
    #[tokio::test]
    async fn a_pick_whose_file_turns_out_ruled_out_goes_through() {
        for ready in [true, false] {
            let prober = Arc::new(InCodec(crate::points::Codec::Av1));
            let (mut app, store, deleted, _) =
                film_app(film_release(ready), "downloaded", prober).await;
            let mut config = (*app.config.get()).clone();
            config.acquisition.prefs.points.av1.never = true;
            app.config.set(config);
            store.put_pick_request(film_pick()).await.unwrap();
            run_once(&app).await;
            app.engine
                .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
                .await;
            listing_the_pick(&mut app, &deleted);
            run_once(&app).await;
            let serves = served(&store, movie_slot(FILM)).await;
            assert_eq!(serves.as_deref(), Some("hpick"), "ready: {ready}");
            let read = store.all_readings().await;
            let mut files = read["hpick"].values();
            let codec = files.next().and_then(|r| r.video).and_then(|v| v.codec);
            assert_eq!(codec, Some(crate::points::Codec::Av1), "ready: {ready}");
        }
    }

    /// A copy picked above the cap is recorded at its own resolution, as a copy the library holds
    /// is ([`crate::release::QualitySummary::of`]), whether the debrid service
    /// held it ready or fetched it and `observe` settled it. Neither rejects it for its resolution.
    #[tokio::test]
    async fn a_picked_copy_above_the_cap_keeps_its_resolution() {
        let ready = uhd_release(true, 50);
        let (app, store, _, _) = film_app(ready.clone(), "downloaded", audio("eng")).await;
        store.put_pick_request(over_the_cap_pick()).await.unwrap();
        run_once(&app).await;
        let rec = store.get_torrent("hpick".into()).await.expect("recorded");
        let quality = rec.quality_of(MediaKind::Movie, FILM).cloned().unwrap();
        assert_eq!(quality, owned_quality(&ready));
        assert_eq!(quality.resolution, 2160);

        let fetched = uhd_release(false, 50);
        let (mut app, store, deleted, _) =
            film_app(fetched.clone(), "downloaded", audio("eng")).await;
        store.put_pick_request(over_the_cap_pick()).await.unwrap();
        run_once(&app).await;
        let rec = store.get_torrent("hpick".into()).await.expect("recorded");
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(
            rec.quality_of(MediaKind::Movie, FILM).cloned(),
            Some(owned_quality(&fetched))
        );
        app.engine
            .observe(&[listed("told", "hold"), listed("tpick", "hpick")])
            .await;
        let rec = store.get_torrent("hpick".into()).await.expect("settled");
        assert_eq!(rec.status, OwnedStatus::Verified);
        let mut settled = owned_quality(&fetched);
        settled.mark_cached();
        assert_eq!(
            rec.quality_of(MediaKind::Movie, FILM).cloned(),
            Some(settled)
        );
        listing_the_pick(&mut app, &deleted);
        run_once(&app).await;
        assert_eq!(
            served(&store, movie_slot(FILM)).await.as_deref(),
            Some("hpick")
        );
        let marks = store.try_live_slot_picks().await.unwrap();
        assert!(marks[&movie_slot(FILM)].over_the_cap);
    }

    /// A request and a mark stored before "Pick anyway" existed read as plain picks.
    #[test]
    fn a_stored_pick_without_the_field_is_plain() {
        let mut json = serde_json::to_value(over_the_cap_pick()).unwrap();
        json.as_object_mut().unwrap().remove("over_the_cap");
        let read: PickRequest = serde_json::from_value(json).unwrap();
        assert!(!read.over_the_cap);

        let mark = SlotPick {
            over_the_cap: true,
            ..crate::selection::fixtures::mark("hpick")
        };
        let mut json = serde_json::to_value(mark).unwrap();
        json.as_object_mut().unwrap().remove("over_the_cap");
        let read: SlotPick = serde_json::from_value(json).unwrap();
        assert!(!read.over_the_cap);
    }
}
