//! Keeps each show's translation between the search's episode numbers (IMDb's) and TMDB's
//! ([`crate::numbering`]) read and stored ([`Refresher`]), and places a show's copies again when
//! the translation they are placed by changes ([`Refresher::place_again`]).

use crate::app_state::AppState;
use crate::cinemeta::CinemetaError;
use crate::correcting::listing_of_files;
use crate::corrections::{by_listed_path, Correction};
use crate::error::AppError;
use crate::numbering::{another_show, draw, same_counts, Drawn, Numbering, NumberingRow, Problem};
use crate::rd_client::{TorrentFile, TorrentInfo};
use crate::schema_v10::show_placements;
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::{episode_of_slot, OwnedStatus};
use crate::tasks::{group_owned, stored_imdb_id};
use crate::tmdb_client::{error_is_permanent, is_well_formed_imdb_id};
use crate::torrents::{FileRecord, Files, Placement, TitleRef, TorrentRecord};
use crate::vfs::{is_video_file, MediaType};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::{timeout, Instant};
use tracing::{debug, info, warn};

/// How long a pass goes on starting to read shows, and how long reading one show may take. The
/// reconcile run waits for the pass, and TMDB can ask for five minutes' patience ten times in one
/// call.
const TIME_LIMIT: Duration = Duration::from_secs(120);

/// How old a row gets before its show is read again. A new episode of a show numbered differently
/// is searched for by the right number only once it has been read.
const DIFFERING_MAX_AGE_SECS: u64 = 86_400;
const ALIKE_MAX_AGE_SECS: u64 = 7 * 86_400;

/// How long a show is left alone after an answer about it that could not be used.
const SHOW_PUT_OFF_SECS: u64 = 86_400;

/// How long every show is left alone after Cinemeta or TMDB gave no answer.
const PASS_PUT_OFF_SECS: u64 = 3_600;

/// Reads the translations of the shows that are listed or in the library, each when it is due, and
/// stores them, and brings each into force once the show's copies are placed by it
/// ([`Refresher::place_again`]). The reconcile job runs it at the start of each run and keeps one
/// for its life. What it puts off, and since when each show has waited to be placed again, it
/// keeps in memory, so a restart tries everything again.
#[derive(Default)]
pub(crate) struct Refresher {
    put_off: Mutex<PutOff>,
    /// The shows waiting to be placed again, by TMDB id ([`Refresher::place_again`]).
    waiting: Mutex<HashMap<u64, Waiting>>,
}

#[derive(Default)]
struct PutOff {
    /// No pass starts before this time.
    pass_until: u64,
    /// The shows not to ask for again before a time, by TMDB id.
    shows_until: HashMap<u64, u64>,
    /// When each show last ended a pass, until it is read. Such shows go last, the latest of them
    /// at the end: a service can fail on one show alone, and that show would otherwise end every
    /// pass before the shows after it.
    ended_a_pass: HashMap<u64, u64>,
    /// The shows a pass has tried to read since start-up, or would have had an outage not ended it.
    tried: HashSet<u64>,
    /// The shows the episode monitor was told to leave ([`Refresher::holds_back`]) and no pass has
    /// tried since.
    held_back: HashSet<u64>,
}

/// A show to read.
struct Due {
    show: u64,
    imdb_id: String,
    row: Option<NumberingRow>,
    listed: bool,
}

/// Why a show was not read. Nothing was written.
enum Failure {
    /// An answer about this show cannot be used, which says nothing of the others.
    OfTheShow(String),
    /// Cinemeta, TMDB or the database does not answer, or not in time, so the next show would fail
    /// as well.
    OfAll(String),
}

/// What Cinemeta and TMDB say of a show now.
enum Answer {
    /// Its translation, or `None` for a show numbered alike.
    Read(Option<Numbering>),
    /// Nothing to draw a translation from: lists that do not fit together, or, with no problem, a
    /// show Cinemeta does not have.
    Bad(Option<Problem>),
}

impl From<CinemetaError> for Failure {
    fn from(e: CinemetaError) -> Self {
        match e {
            CinemetaError::Undecodable => Self::OfTheShow(e.to_string()),
            CinemetaError::Unavailable(_) => Self::OfAll(e.to_string()),
        }
    }
}

impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        let why = format!("TMDB: {e}");
        if error_is_permanent(&e) {
            Self::OfTheShow(why)
        } else {
            Self::OfAll(why)
        }
    }
}

impl Refresher {
    /// Read every show that is due at `now` ([`due`]) and store what each read gives
    /// ([`refresh`]); returns how many were read. A show whose answer cannot be used is put off for
    /// a day. The first time Cinemeta or TMDB gives no answer ends the pass and puts the next off
    /// for an hour, so an outage costs one call's retries an hour. A failure changes no row, and
    /// the translation in force stays in force. Once the pass has run for [`TIME_LIMIT`] it starts
    /// no further show, and the next run goes on with those left. Listed shows with no row are read
    /// first, then the others from the one read longest ago, so a show left out of one pass is
    /// ahead of those that pass read. Until first-start setup is finished nothing is read, like the
    /// rest of the reconcile job.
    pub(crate) async fn run(&self, app: &AppState, now: u64) -> usize {
        let started = Instant::now();
        if self.let_go_if_put_off(now) {
            self.wake_for_those_tried(app);
            return 0;
        }
        if app.store.setup_finished_at().await.is_none() {
            return 0;
        }
        let mut due = match due(app, now).await {
            Ok(due) => due,
            Err(e) => {
                warn!(
                    "renumber: the library or the lists could not be read ({e}); reading no \
                     show's episode numbers"
                );
                return 0;
            }
        };
        {
            let put_off = self.put_off();
            due.retain(|d| put_off.shows_until.get(&d.show).is_none_or(|at| now >= *at));
            due.sort_by_key(|d| {
                let ended = put_off.ended_a_pass.get(&d.show).copied();
                let read_at = d.row.as_ref().map_or(0, |row| row.fetched_at);
                (ended, !(d.listed && d.row.is_none()), read_at, d.show)
            });
        }
        let all_due: Vec<u64> = due.iter().map(|d| d.show).collect();
        let mut read = 0;
        for d in due {
            if started.elapsed() >= TIME_LIMIT {
                info!("renumber: the rest of the shows' episode numbers are read at the next run");
                break;
            }
            let show = d.show;
            let outcome = refresh(app, d, now).await;
            self.put_off().tried.insert(show);
            match outcome {
                Ok(waits) => {
                    read += 1;
                    let mut put_off = self.put_off();
                    put_off.ended_a_pass.remove(&show);
                    // The episode monitor leaves it until it is in force, and the placing that
                    // brings it into force wakes the monitor, so this read wakes nothing for it.
                    if waits {
                        put_off.held_back.remove(&show);
                    }
                }
                Err(Failure::OfTheShow(why)) => {
                    info!(
                        "renumber: the episode numbers of TMDB id {show} could not be read \
                         ({why}); trying again in a day"
                    );
                    let until = now.saturating_add(SHOW_PUT_OFF_SECS);
                    self.put_off().shows_until.insert(show, until);
                }
                Err(Failure::OfAll(why)) => {
                    warn!(
                        "renumber: reading episode numbers stopped at TMDB id {show} ({why}); \
                         trying again in an hour, and what is stored stays in use"
                    );
                    let mut put_off = self.put_off();
                    put_off.pass_until = now.saturating_add(PASS_PUT_OFF_SECS);
                    put_off.ended_a_pass.insert(show, now);
                    put_off.tried.extend(all_due);
                    break;
                }
            }
        }
        self.wake_for_those_tried(app);
        if read > 0 {
            debug!("renumber: read the episode numbers of {read} show(s)");
        }
        read
    }

    /// Whether the episode monitor is to leave `show` for a later run, since a fetch now could ask
    /// for the wrong episode: it has no `numbering` row (`has_row`) and no pass has tried it since
    /// start-up. A try that failed counts, and so does a pass put off for an outage, so the show is
    /// then fetched by TMDB's numbers. `imdb_id` is the stored one ([`stored_imdb_id`]); a show
    /// with none, or with one that is not well formed, is never read and so never waited for. The
    /// pass that tries a show held back here wakes the watchlist jobs, unless what it read waits
    /// to come into force: [`Refresher::place_again`] wakes them then.
    pub(crate) fn holds_back(
        &self,
        show: u64,
        imdb_id: Option<&str>,
        has_row: bool,
        now: u64,
    ) -> bool {
        if has_row || !imdb_id.is_some_and(is_well_formed_imdb_id) {
            return false;
        }
        let mut put_off = self.put_off();
        if now < put_off.pass_until {
            put_off.tried.insert(show);
        }
        if put_off.tried.contains(&show) {
            return false;
        }
        put_off.held_back.insert(show);
        true
    }

    /// Whether an outage has put the next pass off beyond `now`, and if so let go of every show
    /// held back by counting it as tried: one added while the failed pass was under way was not
    /// among the shows that pass counted, and would otherwise wait for as long as the passes are
    /// put off.
    fn let_go_if_put_off(&self, now: u64) -> bool {
        let mut put_off = self.put_off();
        if now >= put_off.pass_until {
            return false;
        }
        let PutOff {
            tried, held_back, ..
        } = &mut *put_off;
        tried.extend(held_back.iter().copied());
        true
    }

    /// Wake the reconcile job and the episode monitor when a show held back since the last pass
    /// was tried, so it is fetched now and not at the monitor's next run. Each show held back
    /// wakes them once.
    fn wake_for_those_tried(&self, app: &AppState) {
        let mut put_off = self.put_off();
        let PutOff {
            tried, held_back, ..
        } = &mut *put_off;
        let waiting = held_back.len();
        held_back.retain(|show| !tried.contains(show));
        if held_back.len() < waiting {
            app.reconcile_nudge.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// One that counts every show as tried: its passes are put off for good.
    #[cfg(test)]
    pub(crate) fn put_off_for_good() -> Self {
        let refresher = Self::default();
        refresher.put_off().pass_until = u64::MAX;
        refresher
    }

    fn put_off(&self) -> MutexGuard<'_, PutOff> {
        self.put_off.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The shows that are listed, or held by a counting record, and due at `now` ([`is_due`]), each with
/// the IMDb id a fetch searches by ([`stored_imdb_id`]). A show with none, or with one that is not
/// well formed, is left out: Cinemeta has nothing to be asked for.
async fn due(app: &AppState, now: u64) -> Result<Vec<Due>, AppError> {
    let listed: BTreeSet<u64> = app
        .store
        .try_all_list_entries()
        .await?
        .into_iter()
        .filter(|entry| entry.media_type == MediaType::Show)
        .map(|entry| entry.tmdb_id)
        .collect();
    let owned = group_owned(&app.store.try_all_copies().await?);
    let mut shows = listed.clone();
    shows.extend(
        owned
            .keys()
            .filter(|(media_type, _)| *media_type == MediaType::Show)
            .map(|(_, show)| *show),
    );
    let mut rows: HashMap<u64, NumberingRow> =
        app.store.numbering_rows().await?.into_iter().collect();
    let mut due = Vec::new();
    for show in shows {
        let copies = owned.get(&(MediaType::Show, show));
        let imdb_id = stored_imdb_id(&app.store, MediaType::Show, show, copies).await;
        let Some(imdb_id) = imdb_id.filter(|id| is_well_formed_imdb_id(id)) else {
            continue;
        };
        let row = rows.remove(&show);
        if is_due(row.as_ref(), &imdb_id, now) {
            due.push(Due {
                show,
                imdb_id,
                row,
                listed: listed.contains(&show),
            });
        }
    }
    Ok(due)
}

/// Whether a show with the IMDb id `imdb_id` is to be read at `now`: it has no `row`, its row was
/// read under another id, or its row is too old, which one with a translation is after a day.
fn is_due(row: Option<&NumberingRow>, imdb_id: &str, now: u64) -> bool {
    row.is_none_or(|row| {
        let max_age = if has_translation(row) {
            DIFFERING_MAX_AGE_SECS
        } else {
            ALIKE_MAX_AGE_SECS
        };
        row.imdb_id != imdb_id || now.saturating_sub(row.fetched_at) >= max_age
    })
}

/// Whether `row` holds a translation, in use or not.
fn has_translation(row: &NumberingRow) -> bool {
    row.read.is_some() || row.in_force.is_some()
}

/// Read one show and store its row. What was read does not come into force here: the row keeps the
/// translation in force when the pass read it, and [`Refresher::place_again`] brings the new one into force
/// once the show's copies are placed by it. That write-back is safe only while the reconcile job,
/// which runs both one after the other, is the table's one writer. A bad answer changes no
/// translation read under the same IMDb id, since dropping one would move the show's files.
/// Returns whether what was read waits to come into force.
async fn refresh(app: &AppState, due: Due, now: u64) -> Result<bool, Failure> {
    let answer = timeout(TIME_LIMIT, read_answer(app, due.show, &due.imdb_id))
        .await
        .map_err(|_| Failure::OfAll("no full answer within two minutes".into()))??;
    let keeps = due
        .row
        .as_ref()
        .is_some_and(|row| row.imdb_id == due.imdb_id && has_translation(row));
    let (was_read, was_in_force, was_problem) = due
        .row
        .map(|row| (row.read, row.in_force, row.problem))
        .unwrap_or_default();
    let (read, problem) = match answer {
        Answer::Bad(problem) if keeps => (was_read, problem),
        Answer::Read(read) => (read, None),
        Answer::Bad(problem) => (None, problem),
    };
    let row = NumberingRow {
        imdb_id: due.imdb_id,
        fetched_at: now,
        read,
        in_force: was_in_force,
        problem,
    };
    let imdb_id = row.imdb_id.clone();
    let waits = row.read != row.in_force;
    app.store
        .put_numbering(due.show, row)
        .await
        .map_err(|e| Failure::OfAll(format!("the row could not be written: {e}")))?;
    if let Some(problem) = problem.filter(|p| was_problem != Some(*p)) {
        warn!(
            "renumber: the episode numbers of TMDB id {} ({imdb_id}) cannot be translated: {}",
            due.show,
            what_is_wrong(problem)
        );
    }
    Ok(waits)
}

/// What Cinemeta and TMDB say now of the show `show`, whose IMDb id is `imdb_id`. A record of
/// another show is refused first, since the two can have as many episodes in each season. TMDB's
/// seasons are read only when Cinemeta counts different episodes in them.
async fn read_answer(app: &AppState, show: u64, imdb_id: &str) -> Result<Answer, Failure> {
    let Some(search) = app.cinemeta.show(imdb_id).await? else {
        return Ok(Answer::Bad(None));
    };
    if let Some(problem) = another_show(&search, show) {
        return Ok(Answer::Bad(Some(problem)));
    }
    let counts = app.tmdb_client.show_season_counts(show).await?;
    if same_counts(&search, &counts) {
        return Ok(Answer::Read(None));
    }
    let mut episodes = Vec::new();
    for (season, count) in counts {
        let listed = app.tmdb_client.season_episodes(show, season).await?;
        // A season cut short would leave its last episodes with no counterpart. More episodes than
        // the count is no such sign, since TMDB's counts can be behind its seasons.
        if season > 0 && listed.len() < count as usize {
            return Err(Failure::OfTheShow(format!(
                "TMDB gave {} of the {count} episodes of season {season}",
                listed.len()
            )));
        }
        episodes.extend(listed);
    }
    Ok(match draw(&search, show, &episodes) {
        Drawn::Alike => Answer::Read(None),
        Drawn::Differs(numbering) => Answer::Read(Some(numbering)),
        Drawn::Unusable(problem) => Answer::Bad(Some(problem)),
    })
}

/// Where [`Refresher::place_again_pausing`] lets a test act as another job would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// A show's copies are drawn, and nothing is written yet.
    Drawn,
    /// The show's translation has just come into force.
    InForce,
    /// The show's copies are drawn again once it is in force, and nothing of that draw is written
    /// yet.
    DrawnAgain,
}

type Pause = dyn Fn(Stage) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync;

impl Refresher {
    /// Bring every show whose translation read differs from the one in force into force, once its
    /// copies are placed by it (rules 10 to 12 of
    /// `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`); returns how many shows
    /// came into force. The reconcile job runs it under the run gate, after the list rules and
    /// before its fetches, and it holds `AppState::redundant_removal`, so neither dedup nor an
    /// upgrade's prune judges copies while they move. Until first-start setup is finished it does
    /// nothing.
    ///
    /// A show waits for a later run while a copy of it is `Pending` or a pick of it is open, since
    /// either was searched for by the old numbers and would be judged by the new ones, and, when a
    /// copy of it would move, while a torrent that holds it is being read
    /// ([`ReadActivity::torrents_idle`], ruling 25), so that nothing moves under a player; a read
    /// of another title's torrent holds nothing back. The refresher remembers since when each show
    /// has waited, and the first run that finds one has waited a day says so at info, once.
    /// Otherwise every record that holds the show with its files read is placed again
    /// ([`placed_again`]), and all the records that change are written in one transaction, with
    /// the slots of the show they no longer fill cleared (a pick's mark goes with its slot).
    /// Nothing is deleted, no correction is made or read again, and nothing keyed by an episode
    /// (plays, turned-away rows, fetch marks) moves. When the write is refused because a record
    /// changed meanwhile, or fails, the show is left for the next run with its translation as it
    /// was. Once the translation is in force the records are drawn once more, since a scan tick
    /// shares the run gate and may have placed a torrent by the old numbers meanwhile; a copy
    /// checked meanwhile stops nothing then, and when that write is refused because a record
    /// changed, the records are drawn and written once more before a warning
    /// ([`place_meanwhile`]). Copies that moved wake the scan, so the tree serves them so at once,
    /// and a show brought into force wakes the watchlist jobs, as the episode monitor leaves a
    /// show until its read is in force.
    ///
    /// [`ReadActivity::torrents_idle`]: crate::read_activity::ReadActivity::torrents_idle
    pub(crate) async fn place_again(&self, app: &AppState, now: u64) -> usize {
        self.place_again_pausing(app, now, &|_| Box::pin(async {}))
            .await
    }

    /// [`Refresher::place_again`], which awaits `pause` at each [`Stage`] of each show.
    async fn place_again_pausing(&self, app: &AppState, now: u64, pause: &Pause) -> usize {
        if app.store.setup_finished_at().await.is_none() {
            return 0;
        }
        let rows = match app.store.numbering_rows().await {
            Ok(rows) => rows,
            Err(e) => {
                warn!("renumber: the episode numberings could not be read ({e}); placing no copy again");
                return 0;
            }
        };
        let changed: Vec<(u64, NumberingRow)> = rows
            .into_iter()
            .filter(|(_, row)| row.read != row.in_force)
            .collect();
        // A show no longer waiting starts afresh the next time it waits.
        self.waiting_shows()
            .retain(|show, _| changed.iter().any(|(changed, _)| changed == show));
        if changed.is_empty() {
            return 0;
        }
        let (in_force, waits) = place_again_pausing(app, changed, now, pause).await;
        let mut waiting = self.waiting_shows();
        for (show, wait) in waits {
            let Some(wait) = wait else {
                waiting.remove(&show);
                continue;
            };
            let since = waiting.entry(show).or_insert(Waiting {
                since: now,
                said: false,
            });
            if !since.said && now.saturating_sub(since.since) >= WAIT_SAID_AFTER_SECS {
                since.said = true;
                info!(
                    "renumber: TMDB id {show} has waited a day for its copies to be placed by its new episode numbers ({}); the episode monitor fetches nothing of it until they are",
                    wait.why()
                );
            }
        }
        in_force
    }

    fn waiting_shows(&self) -> MutexGuard<'_, HashMap<u64, Waiting>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Why [`bring_into_force`] left a show for a later run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// A pick of it is open.
    Picked,
    /// A copy of it is `Pending`.
    Checked,
    /// A torrent that holds it was read within the idle window.
    Read,
    /// Its records could not be read or written, or one changed while they were placed again.
    Failed,
}

impl Wait {
    fn why(self) -> &'static str {
        match self {
            Wait::Picked => "a pick of it is open",
            Wait::Checked => "a copy of it is being checked",
            Wait::Read => "a torrent of it is being read",
            Wait::Failed => "its copies could not be placed again",
        }
    }
}

/// How long a show waits to be placed again before the refresher says so at info.
const WAIT_SAID_AFTER_SECS: u64 = 86_400;

/// Since when a show has waited to be placed again, and whether that has been said at info.
struct Waiting {
    since: u64,
    said: bool,
}

/// Bring each show of `changed`, whose translation read differs from the one in force, into force
/// once its copies are placed by it ([`Refresher::place_again`]). Returns how many came into force,
/// and each show with why it waits, or `None` when it came into force.
async fn place_again_pausing(
    app: &AppState,
    changed: Vec<(u64, NumberingRow)>,
    now: u64,
    pause: &Pause,
) -> (usize, Vec<(u64, Option<Wait>)>) {
    let _judging = app.redundant_removal.lock().await;
    let picked = match app.store.try_pick_requests().await {
        Ok(requests) => requests
            .into_iter()
            .filter(|req| {
                req.scope.title.kind == MediaKind::Series
                    && !matches!(req.state, crate::picking::PickState::Failed { .. })
            })
            .map(|req| req.scope.title.tmdb_id)
            .collect::<HashSet<u64>>(),
        Err(e) => {
            warn!("renumber: the picks could not be read ({e}); placing no copy again");
            let waits = changed.iter().map(|(show, _)| (*show, Some(Wait::Failed)));
            return (0, waits.collect());
        }
    };
    let idle_window = Duration::from_secs(app.config.get().upgrade.idle_secs);
    let (mut in_force, mut moved, mut waits) = (0, 0, Vec::new());
    for (show, row) in changed {
        if picked.contains(&show) {
            debug!("renumber: TMDB id {show} has an open pick; its copies are placed again later");
            waits.push((show, Some(Wait::Picked)));
            continue;
        }
        match bring_into_force(app, show, row, idle_window, now, pause).await {
            Ok(moved_of_the_show) => {
                in_force += 1;
                moved += moved_of_the_show;
                waits.push((show, None));
            }
            Err(wait) => waits.push((show, Some(wait))),
        }
    }
    // The tree serves the copies moved by the next scan tick, and that tick is now.
    if moved > 0 {
        app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
    }
    // The episode monitor leaves a show whose read is not in force, so it is woken once one is.
    if in_force > 0 {
        app.reconcile_nudge.send_modify(|n| *n = n.wrapping_add(1));
    }
    (in_force, waits)
}

/// Place the copies of the show `show` by what `row` read and bring it into force
/// ([`Refresher::place_again`]). Returns how many of its copies moved once it came into force, or
/// why it waits.
async fn bring_into_force(
    app: &AppState,
    show: u64,
    row: NumberingRow,
    idle_window: Duration,
    now: u64,
    pause: &Pause,
) -> Result<usize, Wait> {
    let numbering = row.read.clone();
    let drawn = match draw_show(app, show, numbering.as_ref()).await {
        Ok(drawn) => drawn,
        Err(e) => {
            warn!("renumber: the copies of TMDB id {show} could not be read ({e}); they are placed again later");
            return Err(Wait::Failed);
        }
    };
    if drawn.pending {
        debug!("renumber: a copy of TMDB id {show} is being checked; its copies are placed again later");
        return Err(Wait::Checked);
    }
    if !drawn.changes.is_empty()
        && !app
            .read_activity
            .torrents_idle(&drawn.own, idle_window)
            .await
    {
        debug!("renumber: a torrent of TMDB id {show} is being read; its copies are placed again later");
        return Err(Wait::Read);
    }
    pause(Stage::Drawn).await;
    let (moved, left) = drawn.counts(show);
    let row = NumberingRow {
        in_force: numbering.clone(),
        ..row
    };
    // The copies and the row are written together, so no copy is ever placed by numbers that are
    // not in force.
    let written = if drawn.changes.is_empty() {
        app.store.put_numbering(show, row).await.map(|()| true)
    } else {
        let write = crate::store::CorrectionWrite {
            copies: drawn.changes,
            lists: Vec::new(),
            plays: Vec::new(),
            now,
            numbering: Some((show, row)),
        };
        app.store.apply_correction(write).await
    };
    match written {
        Ok(true) => {}
        Ok(false) => {
            info!("renumber: a copy of TMDB id {show} changed while it was placed again; trying again at the next run");
            return Err(Wait::Failed);
        }
        Err(e) => {
            warn!("renumber: the episode numbering of TMDB id {show} could not be brought into force ({e}); trying again at the next run");
            return Err(Wait::Failed);
        }
    }
    pause(Stage::InForce).await;
    let (more, more_left, checked) =
        place_meanwhile(app, show, numbering.as_ref(), now, pause).await;
    let (moved, left) = (moved + more, left + more_left);
    let checked = if checked {
        "; a copy of it that came meanwhile is checked by the new numbers"
    } else {
        ""
    };
    info!("renumber: TMDB id {show} is placed by its episode numbering: {moved} copies moved, {left} of them left with no episode{checked}");
    Ok(moved)
}

/// Once the show `show` is in force by `numbering`, place each record a scan tick wrote by the old
/// numbers since the first draw. A copy that came to be checked meanwhile stops nothing here: the
/// translation is in force, so it is checked by it. A write refused because a record changed
/// meanwhile, as `observe` settling a copy, is drawn and tried once more. Returns how many records
/// moved, how many of them place no episode of the show, and whether a copy of it is `Pending`.
async fn place_meanwhile(
    app: &AppState,
    show: u64,
    numbering: Option<&Numbering>,
    now: u64,
    pause: &Pause,
) -> (usize, usize, bool) {
    let mut tries = 2;
    loop {
        tries -= 1;
        let again = match draw_show(app, show, numbering).await {
            Ok(again) => again,
            Err(e) => {
                warn!("renumber: the copies of TMDB id {show} could not be read again ({e})");
                return (0, 0, false);
            }
        };
        if again.changes.is_empty() {
            return (0, 0, again.pending);
        }
        let (moved, left) = again.counts(show);
        pause(Stage::DrawnAgain).await;
        if write(app, again.changes, now).await {
            return (moved, left, again.pending);
        }
        if tries == 0 {
            warn!("renumber: a copy of TMDB id {show} recorded while it was placed again could not be placed by its numbering");
            return (0, 0, again.pending);
        }
    }
}

/// What [`draw_show`] drew of a show.
struct ShowDrawn {
    /// Each record that changes, with the slots it no longer fills.
    changes: Vec<crate::correcting::CopyChange>,
    /// A copy of the show is `Pending`. Its record is drawn as the others are.
    pending: bool,
    /// The hash of every record that holds the show: the torrents whose reads hold its placing back.
    own: Vec<String>,
}

impl ShowDrawn {
    /// How many records change, and how many of them place no episode of `show` afterwards.
    fn counts(&self, show: u64) -> (usize, usize) {
        let left = self
            .changes
            .iter()
            .filter(|change| change.after.episodes_of(show).is_empty())
            .count();
        (self.changes.len(), left)
    }
}

/// Every record that holds the show `show` with its files read, placed again under `numbering`
/// ([`placed_again`]), each with the episode slots of the show that name a file of it no longer
/// placed on that episode. A release whose corrections row does not decode is left out, as
/// nothing can tell which of its files a person placed.
async fn draw_show(
    app: &AppState,
    show: u64,
    numbering: Option<&Numbering>,
) -> Result<ShowDrawn, AppError> {
    let records = app.store.try_all_torrents().await?;
    let pending = records.iter().any(|(_, record)| {
        let fetched_for_it = record
            .fetched_for
            .is_some_and(|f| f.kind == MediaKind::Series && f.tmdb_id == show);
        record.counts()
            && record.status == OwnedStatus::Pending
            && (fetched_for_it || record.holds(MediaKind::Series, show))
    });
    let own = records
        .iter()
        .filter(|(_, record)| record.holds(MediaKind::Series, show))
        .map(|(hash, _)| hash.clone())
        .collect();
    let corrections = app.store.try_all_corrections().await?;
    let selection = app.store.try_all_selection().await?;
    let infos = app.store.load_all_infos().await;
    let mut changes = Vec::new();
    for (hash, record) in &records {
        let Files::Read(files) = &record.files else {
            continue;
        };
        if !record.holds(MediaKind::Series, show) {
            continue;
        }
        let key = hash.to_ascii_lowercase();
        if corrections.unreadable.contains(&key) {
            info!(
                "renumber: the corrections of {} cannot be read; it is not placed again",
                short_hash(hash)
            );
            continue;
        }
        let row = corrections.of(hash);
        let listing = crate::correcting::listing_among(infos.values(), hash, files);
        let Some(after) = placed_again(record, show, &listing, row, numbering) else {
            continue;
        };
        let slots = selection
            .iter()
            .filter(|(slot, entry)| {
                entry.hash.eq_ignore_ascii_case(hash)
                    && episode_of_slot(slot).is_some_and(|(id, _, _)| id == show)
                    && !crate::correcting::serves(&after, slot, entry)
            })
            .cloned()
            .collect();
        changes.push(crate::correcting::CopyChange {
            hash: key,
            before: record.clone(),
            after,
            corrections: row.to_vec(),
            corrections_before: row.to_vec(),
            slots,
        });
    }
    Ok(ShowDrawn {
        changes,
        pending,
        own,
    })
}

/// The record `record` with its files of the show `show` placed again under `numbering`, or
/// `None` when nothing changes. Every video file on or beside the show that no correction of
/// `corrections` names is read again in one numbering, as the scan reads a release's files
/// ([`show_placements`]), for the episode the copy was fetched for, from `listing`, the release's
/// cached listing or its files as one. Each keeps its quality, and a corrected file is left where
/// its correction put it.
fn placed_again(
    record: &TorrentRecord,
    show: u64,
    listing: &TorrentInfo,
    corrections: &[Correction],
    numbering: Option<&Numbering>,
) -> Option<TorrentRecord> {
    let Files::Read(files) = &record.files else {
        return None;
    };
    let corrected = by_listed_path(corrections, &listing_of_files(files));
    let the_show = TitleRef {
        kind: MediaKind::Series,
        tmdb_id: show,
    };
    let of_the_show = |file: &FileRecord| match &file.placement {
        Placement::Episodes { tmdb_id, .. } => *tmdb_id == show,
        Placement::Nothing { beside } => *beside == Some(the_show),
        Placement::Film { .. } => false,
    };
    let read: Vec<usize> = (0..files.len())
        .filter(|&i| {
            let file = &files[i];
            of_the_show(file) && !corrected.contains_key(&file.path) && is_video_file(&file.path)
        })
        .collect();
    let videos = read
        .iter()
        .map(|&i| listing.files.iter().find(|l| l.path == files[i].path))
        .collect::<Option<Vec<&TorrentFile>>>()?;
    let searched = record.fetched_for.and_then(|f| f.episode_of(show));
    let mut placed = files.clone();
    for (i, (placement, read_as)) in read
        .into_iter()
        .zip(show_placements(listing, &videos, show, numbering, searched))
    {
        placed[i].placement = placement;
        placed[i].numbering = read_as;
    }
    (placed != *files).then(|| TorrentRecord {
        files: Files::Read(placed),
        ..record.clone()
    })
}

/// Ruling 26 of the episode numbering plan: `record`, whose files may have been placed by numbers
/// that are no longer in force, with its files of each show it holds or was fetched for placed
/// again by what `numberings` has in force ([`placed_again`], from its files as one listing and
/// with the release's `corrections`), and the numbering of each such show the placing read, for a
/// write checked against what is in force then (`Store::put_torrent_if_absent_by`). A record whose
/// files are unread is given back as it is, with no show to check: the scan places its files.
pub(crate) fn placed_by_numbers_in_force(
    record: TorrentRecord,
    corrections: &[Correction],
    numberings: &crate::numbering::Numberings,
) -> (TorrentRecord, Vec<(u64, Option<Numbering>)>) {
    if !record.files_read() {
        return (record, Vec::new());
    }
    let shows: BTreeSet<u64> = record
        .titles
        .iter()
        .filter(|title| title.kind == MediaKind::Series)
        .map(|title| title.tmdb_id)
        .chain(
            record
                .fetched_for
                .filter(|f| f.kind == MediaKind::Series)
                .map(|f| f.tmdb_id),
        )
        .collect();
    let mut record = record;
    let mut read_by = Vec::with_capacity(shows.len());
    for show in shows {
        let numbering = numberings.of(show);
        if let Files::Read(files) = &record.files {
            let listing = listing_of_files(files);
            if let Some(after) = placed_again(&record, show, &listing, corrections, numbering) {
                record = after;
            }
        }
        read_by.push((show, numbering.cloned()));
    }
    (record, read_by)
}

/// Write `changes` in one transaction, with the corrections rows, the lists and the plays as they
/// are. Returns whether they were written; nothing to write is written.
async fn write(app: &AppState, changes: Vec<crate::correcting::CopyChange>, now: u64) -> bool {
    if changes.is_empty() {
        return true;
    }
    let write = crate::store::CorrectionWrite {
        copies: changes,
        lists: Vec::new(),
        plays: Vec::new(),
        now,
        numbering: None,
    };
    match app.store.apply_correction(write).await {
        Ok(written) => written,
        Err(e) => {
            warn!("renumber: the copies placed again could not be written ({e})");
            false
        }
    }
}

/// `problem` in the words of a log line.
fn what_is_wrong(problem: Problem) -> String {
    match problem {
        Problem::SameEpisodeTwice => "Cinemeta's list names one episode twice".into(),
        Problem::NothingMatches => "Cinemeta's list names no episode TMDB has".into(),
        Problem::AnotherShow(id) => format!("Cinemeta's record is of TMDB id {id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cinemeta::CinemetaClient;
    use crate::numbering::fixtures::money_heist;
    use crate::numbering::{Ep, Numbering, NumberingRow, Problem};
    use crate::provider::MockProvider;
    use crate::store::Store;
    use crate::test_log::capture_async;
    use crate::test_loopback::routes::{spawn, Reply, Server};
    use crate::titles::TitleRecord;
    use crate::tmdb_client::TmdbClient;
    use crate::torrents::{fixtures, TorrentRecord};
    use crate::vfs::MediaType;
    use crate::watchlist::EntryOrigin;
    use std::sync::Arc;

    const MONEY_HEIST: u64 = 71446;
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    /// When the first run of a test starts.
    const T: u64 = 1_800_000_000;

    /// The IMDb id the tests give show `id`.
    fn imdb(id: u64) -> String {
        format!("tt{id:07}")
    }

    type Route = (String, Reply);

    /// TMDB's answers for show `id` with these seasons, as (season, episodes). An episode's id is
    /// its season times 100 plus its number.
    fn at_tmdb(id: u64, seasons: &[(u32, u32)]) -> Vec<Route> {
        let counts: Vec<_> = seasons
            .iter()
            .map(|(s, n)| serde_json::json!({"season_number": s, "episode_count": n}))
            .collect();
        let show = serde_json::json!({ "seasons": counts });
        let mut routes = vec![(show_target(id), Reply::json(&show.to_string()))];
        routes.extend(
            seasons
                .iter()
                .map(|&(s, n)| (season_target(id, s), season_answer(s, n))),
        );
        routes
    }

    fn season_answer(season: u32, episodes: u32) -> Reply {
        let episodes: Vec<_> = (1..=episodes)
            .map(|e| serde_json::json!({"id": season * 100 + e, "episode_number": e}))
            .collect();
        Reply::json(&serde_json::json!({ "episodes": episodes }).to_string())
    }

    fn show_target(id: u64) -> String {
        format!("/tv/{id}?api_key=k")
    }

    fn season_target(id: u64, season: u32) -> String {
        format!("/tv/{id}/season/{season}?api_key=k")
    }

    fn record_target(imdb_id: &str) -> String {
        format!("/meta/series/{imdb_id}.json")
    }

    /// Cinemeta's record of show `id`, under the IMDb id `imdb_id`, with these episodes and the
    /// TMDB id each carries.
    fn at_cinemeta(imdb_id: &str, id: u64, episodes: &[(Ep, u64)]) -> Vec<Route> {
        let videos: Vec<_> = episodes
            .iter()
            .map(|((s, e), id)| serde_json::json!({"season": s, "episode": e, "moviedb_id": id}))
            .collect();
        let record = serde_json::json!({"meta": {"moviedb_id": id, "videos": videos}});
        vec![(record_target(imdb_id), Reply::json(&record.to_string()))]
    }

    /// Money Heist at Cinemeta, with the ids of [`at_tmdb`]. The 22 episodes of Netflix's cut carry
    /// ids TMDB does not list.
    fn money_heist_at_cinemeta(imdb_id: &str) -> Vec<Route> {
        let season = |season: u32, episodes: u64, first_id: u64| {
            (0..episodes).map(move |i| ((season, i as u32 + 1), first_id + i))
        };
        let episodes: Vec<_> = season(1, 13, 9001)
            .chain(season(2, 9, 9101))
            .chain(season(3, 8, 201))
            .chain(season(4, 8, 209))
            .chain(season(5, 10, 301))
            .collect();
        at_cinemeta(imdb_id, MONEY_HEIST, &episodes)
    }

    fn money_heist_at_tmdb() -> Vec<Route> {
        at_tmdb(MONEY_HEIST, &[(0, 2), (1, 15), (2, 16), (3, 10)])
    }

    /// A show TMDB has as one season of four episodes and the search as two of two.
    fn split_at_cinemeta(id: u64) -> Vec<Route> {
        let episodes = [((1, 1), 101), ((1, 2), 102), ((2, 1), 103), ((2, 2), 104)];
        at_cinemeta(&imdb(id), id, &episodes)
    }

    /// A show both have as one season of two episodes.
    fn alike_at_cinemeta(id: u64) -> Vec<Route> {
        at_cinemeta(&imdb(id), id, &[((1, 1), 101), ((1, 2), 102)])
    }

    /// An app with loopback servers for Cinemeta and TMDB, each answering 404 to anything it has no
    /// route for, and the refresher of its reconcile job.
    struct Rig {
        app: AppState,
        refresher: Refresher,
        cinemeta: Server,
        tmdb: Server,
    }

    async fn serve(routes: Vec<Route>) -> Server {
        spawn(
            routes
                .iter()
                .map(|(target, reply)| (target.as_str(), reply.clone()))
                .collect(),
        )
        .await
    }

    impl Rig {
        async fn new(cinemeta: Vec<Route>, tmdb: Vec<Route>) -> Rig {
            let mut rig = Rig {
                app: crate::tasks::test_support::test_app(
                    Store::in_memory(),
                    Arc::new(MockProvider::default()),
                    None,
                    false,
                )
                .await,
                refresher: Refresher::default(),
                cinemeta: serve(Vec::new()).await,
                tmdb: serve(Vec::new()).await,
            };
            rig.answer(cinemeta, tmdb).await;
            rig
        }

        /// From now on, answer with these routes, and count requests from none.
        async fn answer(&mut self, cinemeta: Vec<Route>, tmdb: Vec<Route>) {
            self.cinemeta = serve(cinemeta).await;
            self.tmdb = serve(tmdb).await;
            let base = &self.cinemeta.base_url;
            self.app.cinemeta = Arc::new(CinemetaClient::with_base_urls(base, base));
            let tmdb = TmdbClient::with_base_url("k".into(), self.tmdb.base_url.clone());
            self.app.tmdb_client = Arc::new(tmdb.unwrap());
        }

        async fn run(&self, now: u64) -> usize {
            self.refresher.run(&self.app, now).await
        }

        /// A user lists show `id`, whose title record has the IMDb id `imdb_id`.
        async fn list(&self, id: u64, imdb_id: &str) {
            let store = &self.app.store;
            crate::tasks::test_support::list(store, "u1", MediaType::Show, id, EntryOrigin::Ui, 1)
                .await;
            self.title(id, Some(imdb_id)).await;
        }

        async fn title(&self, id: u64, imdb_id: Option<&str>) {
            let record = TitleRecord {
                title: "A show".into(),
                imdb_id: imdb_id.map(String::from),
                ..Default::default()
            };
            self.app
                .store
                .put_title(MediaType::Show, id, record)
                .await
                .unwrap();
        }

        /// A torrent holds show `id`.
        async fn hold(&self, hash: &str, id: u64) {
            self.hold_as(hash, id, &imdb(id)).await;
        }

        /// A torrent holds show `id` under the IMDb id `imdb_id`.
        async fn hold_as(&self, hash: &str, id: u64, imdb_id: &str) {
            let mut record = holding(id);
            record.titles[0].imdb_id = imdb_id.into();
            self.app
                .store
                .put_torrent(hash.into(), record)
                .await
                .unwrap();
        }

        async fn row(&self, id: u64) -> Option<NumberingRow> {
            let rows = self.app.store.numbering_rows().await.unwrap();
            rows.into_iter()
                .find(|(show, _)| *show == id)
                .map(|(_, row)| row)
        }

        async fn put_row(&self, id: u64, row: &NumberingRow) {
            self.app.store.put_numbering(id, row.clone()).await.unwrap();
        }
    }

    /// The record of a torrent that holds show `id`, under the IMDb id `imdb(id)`.
    fn holding(id: u64) -> TorrentRecord {
        fixtures::added_directly(
            vec![fixtures::show(id, "A show", "2017")],
            vec![fixtures::episode_file(
                "S01E01.mkv",
                1_000_000_000,
                id,
                &[(1, 1)],
            )],
        )
    }

    /// Money Heist's translation, read at `T`.
    fn money_heist_row(in_force: Option<Numbering>) -> NumberingRow {
        NumberingRow {
            imdb_id: "tt6468322".into(),
            fetched_at: T,
            read: Some(money_heist()),
            in_force,
            problem: None,
        }
    }

    fn alike_row(imdb_id: &str, fetched_at: u64) -> NumberingRow {
        NumberingRow {
            imdb_id: imdb_id.into(),
            fetched_at,
            read: None,
            in_force: None,
            problem: None,
        }
    }

    #[tokio::test]
    async fn a_show_with_the_same_counts_reads_no_season() {
        let rig = Rig::new(alike_at_cinemeta(7), at_tmdb(7, &[(0, 3), (1, 2)])).await;
        rig.list(7, &imdb(7)).await;
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.cinemeta.requests(), [record_target(&imdb(7))]);
        assert_eq!(rig.tmdb.requests(), [show_target(7)]);
        assert_eq!(rig.row(7).await, Some(alike_row(&imdb(7), T)));
        assert!(rig.app.store.numberings().of(7).is_none());
    }

    /// Every season TMDB lists is read, the specials included. The library holds a copy of the
    /// show, placed by TMDB's numbers, so the translation is stored and not used.
    #[tokio::test]
    async fn a_show_numbered_differently_is_read_and_waits_for_its_copies() {
        let rig = Rig::new(money_heist_at_cinemeta("tt6468322"), money_heist_at_tmdb()).await;
        rig.hold_as("h1", MONEY_HEIST, "tt6468322").await;
        assert_eq!(rig.run(T).await, 1);
        let mut asked = vec![show_target(MONEY_HEIST)];
        asked.extend((0..=3).map(|s| season_target(MONEY_HEIST, s)));
        assert_eq!(rig.tmdb.requests(), asked);
        assert_eq!(rig.row(MONEY_HEIST).await, Some(money_heist_row(None)));
        assert!(rig.app.store.numberings().of(MONEY_HEIST).is_none());
        assert!(rig.app.store.numberings().by_imdb("tt6468322").is_none());
    }

    /// Ruling 17: the refresher only reads, and placing again brings every show into force. A
    /// listed show with no copy has nothing placed by the old numbers, so it comes into force at
    /// the next placing. A torrent that is only shown holds nothing, and neither does a film with
    /// the show's number.
    #[tokio::test]
    async fn a_show_nothing_holds_takes_its_numbering_at_the_placing() {
        let rig = Rig::new(money_heist_at_cinemeta("tt6468322"), money_heist_at_tmdb()).await;
        rig.list(MONEY_HEIST, "tt6468322").await;
        let shown = TorrentRecord {
            shown_only: true,
            ..holding(MONEY_HEIST)
        };
        let film = fixtures::added_directly(
            vec![fixtures::film(MONEY_HEIST, "A film", "2001")],
            vec![fixtures::film_file("Film.mkv", 1_000, MONEY_HEIST)],
        );
        for (hash, record) in [("shown", shown), ("film", film)] {
            rig.app
                .store
                .put_torrent(hash.into(), record)
                .await
                .unwrap();
        }
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.row(MONEY_HEIST).await, Some(money_heist_row(None)));
        assert!(rig.app.store.numberings().of(MONEY_HEIST).is_none());
        assert_eq!(place_again(&rig.app, T).await, 1);
        assert_eq!(
            rig.row(MONEY_HEIST).await,
            Some(money_heist_row(Some(money_heist())))
        );
        let in_force = rig.app.store.numberings();
        assert_eq!(in_force.of(MONEY_HEIST), Some(&money_heist()));
        assert_eq!(in_force.by_imdb("tt6468322"), Some(&money_heist()));
    }

    /// A torrent recorded while the show is being read was placed by the old numbers too, so the
    /// read is not in force until the placing has placed it by the new ones.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_that_comes_during_the_read_is_placed_by_the_new_numbers() {
        let mut rig = Rig::new(money_heist_at_cinemeta("tt6468322"), Vec::new()).await;
        rig.list(MONEY_HEIST, "tt6468322").await;
        let routes = money_heist_at_tmdb();
        let store = rig.app.store.clone();
        let tmdb = crate::test_loopback::serve_fn(move |request| {
            let target = request.split(' ').nth(1).unwrap();
            if target == season_target(MONEY_HEIST, 3) {
                let put = store.put_torrent(hash_of((3, 1)), single((3, 1)));
                tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(put))
                    .unwrap();
            }
            let (_, reply) = routes.iter().find(|(t, _)| t == target).unwrap();
            crate::test_loopback::Reply::json(reply.status, reply.body.clone())
        })
        .await;
        rig.app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.row(MONEY_HEIST).await, Some(money_heist_row(None)));
        assert_eq!(
            rig.app.store.get_torrent(hash_of((3, 1))).await,
            Some(single((3, 1)))
        );
        assert_eq!(place_again(&rig.app, T).await, 1);
        assert_eq!(
            rig.app.store.get_torrent(hash_of((3, 1))).await,
            Some(translated((3, 1), (3, 1), (2, 1)))
        );
        assert_eq!(
            rig.row(MONEY_HEIST).await,
            Some(money_heist_row(Some(money_heist())))
        );
    }

    /// The translation between a show TMDB has as one season of four episodes and the search as two,
    /// the first of `first` episodes.
    fn split_after(first: u32) -> Numbering {
        use crate::cinemeta::{CinemetaEpisode, CinemetaShow};
        use crate::tmdb_client::SeasonEpisode;
        let id = |episode: u32| 100 + u64::from(episode);
        let episodes = (1..=4)
            .map(|n| CinemetaEpisode {
                season: if n <= first { 1 } else { 2 },
                episode: if n <= first { n } else { n - first },
                tmdb_episode_id: Some(id(n)),
            })
            .collect();
        let show = CinemetaShow {
            tmdb_id: None,
            episodes,
        };
        let tmdb: Vec<_> = (1..=4)
            .map(|episode| SeasonEpisode {
                id: id(episode),
                season: 1,
                episode,
            })
            .collect();
        match crate::numbering::draw(&show, 7, &tmdb) {
            crate::numbering::Drawn::Differs(numbering) => numbering,
            other => panic!("{other:?}"),
        }
    }

    /// The copies of a held show are placed by the translation in force, so a new one waits.
    #[tokio::test]
    async fn a_held_show_keeps_the_translation_in_force_when_another_is_read() {
        let rig = Rig::new(split_at_cinemeta(7), at_tmdb(7, &[(1, 4)])).await;
        rig.hold("h7", 7).await;
        let row = NumberingRow {
            read: Some(split_after(1)),
            in_force: Some(split_after(1)),
            ..alike_row(&imdb(7), T)
        };
        rig.put_row(7, &row).await;
        assert_eq!(rig.run(T + DAY).await, 1);
        let read = NumberingRow {
            fetched_at: T + DAY,
            read: Some(split_after(2)),
            ..row
        };
        assert_eq!(rig.row(7).await, Some(read));
        assert_eq!(rig.app.store.numberings().of(7), Some(&split_after(1)));
    }

    /// Cinemeta's answers that give no translation: a list that names one episode twice, and none
    /// of the show.
    fn bad_answers() -> [(Vec<Route>, Option<Problem>); 2] {
        let twice = at_cinemeta(&imdb(7), 7, &[((1, 1), 101), ((2, 1), 101)]);
        [(twice, Some(Problem::SameEpisodeTwice)), (Vec::new(), None)]
    }

    /// One bad answer does not undo a translation read before it. What is wrong is stored and
    /// logged, and the show is read again the next day.
    #[tokio::test]
    async fn a_bad_answer_keeps_a_good_translation() {
        let one = || Some(split_after(1));
        for held in [true, false] {
            for (read, in_force) in [(one(), one()), (Some(split_after(2)), one()), (None, one())] {
                for (cinemeta, problem) in bad_answers() {
                    let what = format!("{held} {read:?} {problem:?}");
                    let rig = Rig::new(cinemeta, at_tmdb(7, &[(1, 4)])).await;
                    rig.list(7, &imdb(7)).await;
                    if held {
                        rig.hold("h7", 7).await;
                    }
                    let mut row = NumberingRow {
                        read: read.clone(),
                        in_force: in_force.clone(),
                        ..alike_row(&imdb(7), T)
                    };
                    rig.put_row(7, &row).await;
                    for (day, logged) in [(1, problem.is_some()), (2, false)] {
                        let at = T + day * DAY;
                        assert_eq!(rig.run(at - 1).await, 0, "{what}");
                        let (count, logs) = capture_async(tracing::Level::WARN, rig.run(at)).await;
                        assert_eq!(count, 1, "{what}");
                        (row.fetched_at, row.problem) = (at, problem);
                        assert_eq!(rig.row(7).await.as_ref(), Some(&row), "{what}");
                        let lines = logs.lines().filter(|l| l.contains("TMDB id 7 ")).count();
                        assert_eq!(lines, usize::from(logged), "{what}: {logs}");
                    }
                    assert_eq!(rig.app.store.numberings().of(7), one().as_ref(), "{what}");
                }
            }
        }
    }

    /// A translation read under another IMDb id may be another show's, so a bad answer under the
    /// new one does not keep it. What is in force stays until the show's copies are placed by TMDB's
    /// numbers, held or not (ruling 17).
    #[tokio::test]
    async fn a_bad_answer_keeps_nothing_read_under_another_imdb_id() {
        for held in [true, false] {
            for (cinemeta, problem) in bad_answers() {
                let rig = Rig::new(cinemeta, at_tmdb(7, &[(1, 4)])).await;
                rig.list(7, &imdb(7)).await;
                if held {
                    rig.hold("h7", 7).await;
                }
                let row = NumberingRow {
                    read: Some(split_after(1)),
                    in_force: Some(split_after(1)),
                    ..alike_row("tt0000999", T)
                };
                rig.put_row(7, &row).await;
                assert_eq!(rig.run(T + 1).await, 1);
                let now = NumberingRow {
                    in_force: Some(split_after(1)),
                    problem,
                    ..alike_row(&imdb(7), T + 1)
                };
                assert_eq!(rig.row(7).await, Some(now.clone()), "{held} {problem:?}");
                assert_eq!(place_again(&rig.app, T + 1).await, 1);
                let placed = NumberingRow {
                    in_force: None,
                    ..now
                };
                assert_eq!(rig.row(7).await, Some(placed), "{held} {problem:?}");
            }
        }
    }

    /// A record of another show is refused even when the two have as many episodes in each season.
    /// One that names no show is taken.
    #[tokio::test]
    async fn a_record_of_another_show_is_refused_whatever_its_counts() {
        let another = at_cinemeta(&imdb(7), 70, &[((1, 1), 101), ((1, 2), 102)]);
        let rig = Rig::new(another, at_tmdb(7, &[(1, 2)])).await;
        rig.list(7, &imdb(7)).await;
        assert_eq!(rig.run(T).await, 1);
        let problem = rig.row(7).await.unwrap().problem;
        assert_eq!(problem, Some(Problem::AnotherShow(70)));

        let videos = serde_json::json!([{"season": 1, "episode": 1}, {"season": 1, "episode": 2}]);
        let unnamed = serde_json::json!({"meta": {"videos": videos}}).to_string();
        let cinemeta = vec![(record_target(&imdb(7)), Reply::json(&unnamed))];
        let rig = Rig::new(cinemeta, at_tmdb(7, &[(1, 2)])).await;
        rig.list(7, &imdb(7)).await;
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.row(7).await, Some(alike_row(&imdb(7), T)));
    }

    /// A slow service holds the reconcile run up for a bounded time. TMDB lets each show through
    /// here only after 70 seconds, so the third is left for the next run, which need not wait.
    #[tokio::test(start_paused = true)]
    async fn a_pass_starts_no_show_after_two_minutes() {
        let cinemeta = (7..=9).flat_map(alike_at_cinemeta).collect();
        let mut rig = Rig::new(cinemeta, Vec::new()).await;
        for id in 7..=9 {
            rig.list(id, &imdb(id)).await;
        }
        let routes: Vec<_> = (7..=9).flat_map(|id| at_tmdb(id, &[(1, 2)])).collect();
        let asked = std::sync::Mutex::new(BTreeSet::new());
        let tmdb = crate::test_loopback::serve_fn(move |request| {
            let target = request.split(' ').nth(1).unwrap();
            if asked.lock().unwrap().insert(target.to_string()) {
                return crate::test_loopback::Reply::json(429, "").header("Retry-After", "70");
            }
            let (_, reply) = routes.iter().find(|(t, _)| t == target).unwrap();
            crate::test_loopback::Reply::json(reply.status, reply.body.clone())
        })
        .await;
        rig.app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        assert_eq!(rig.run(T).await, 2);
        let two = [7, 8].map(|id| record_target(&imdb(id)));
        assert_eq!(rig.cinemeta.requests(), two);
        assert!(held_back(&rig, 9, T + 1), "it waits for the next run");
        assert_eq!(rig.run(T + 1).await, 1);
        assert!(rig.row(9).await.is_some());
        assert!(!held_back(&rig, 9, T + 1));
    }

    /// A pass that has time for two shows, as in [`a_pass_starts_no_show_after_two_minutes`], reads
    /// those that have waited longest, whatever their numbers, so a show left out of one pass is
    /// not left out of every pass. A show no pass has tried goes first.
    #[tokio::test(start_paused = true)]
    async fn the_show_that_waited_longest_is_read_first() {
        let cinemeta = (6..=9).flat_map(alike_at_cinemeta).collect();
        let mut rig = Rig::new(cinemeta, Vec::new()).await;
        for (id, read) in [(6, 8), (7, 9), (8, 10)] {
            rig.hold(&format!("h{id}"), id).await;
            let row = alike_row(&imdb(id), T - read * DAY);
            rig.put_row(id, &row).await;
        }
        rig.hold("h9", 9).await;
        let routes: Vec<_> = (6..=9).flat_map(|id| at_tmdb(id, &[(1, 2)])).collect();
        let asked = std::sync::Mutex::new(BTreeSet::new());
        let tmdb = crate::test_loopback::serve_fn(move |request| {
            let target = request.split(' ').nth(1).unwrap();
            if asked.lock().unwrap().insert(target.to_string()) {
                return crate::test_loopback::Reply::json(429, "").header("Retry-After", "70");
            }
            let (_, reply) = routes.iter().find(|(t, _)| t == target).unwrap();
            crate::test_loopback::Reply::json(reply.status, reply.body.clone())
        })
        .await;
        rig.app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base.clone()).unwrap());
        assert_eq!(rig.run(T).await, 2);
        assert_eq!(rig.run(T + 1).await, 2);
        let asked = [9, 8, 7, 6].map(|id| record_target(&imdb(id)));
        assert_eq!(rig.cinemeta.requests(), asked);
    }

    /// Whether the refresher holds show `id` back, which has an IMDb id and no row.
    fn held_back(rig: &Rig, id: u64, now: u64) -> bool {
        rig.refresher.holds_back(id, Some(&imdb(id)), false, now)
    }

    /// A show is held back until a pass has tried it, whatever the try gave, and the jobs are woken
    /// once for it. An outage lets every show go.
    #[tokio::test]
    async fn a_show_is_held_back_until_it_was_tried() {
        let cinemeta = vec![
            (record_target(&imdb(7)), Reply::json("{}")),
            (record_target(&imdb(8)), Reply::status(403)),
        ];
        let rig = Rig::new(cinemeta, Vec::new()).await;
        let mut woken = rig.app.reconcile_nudge.subscribe();
        for id in [7, 9] {
            rig.list(id, &imdb(id)).await;
            assert!(held_back(&rig, id, T), "{id}");
        }
        assert!(
            !rig.refresher.holds_back(7, Some(&imdb(7)), true, T),
            "a row"
        );
        assert!(!rig.refresher.holds_back(7, None, false, T), "no IMDb id");
        assert!(
            !rig.refresher.holds_back(7, Some("seven"), false, T),
            "an id Cinemeta cannot be asked for"
        );
        rig.run(T).await;
        assert!(!held_back(&rig, 7, T), "its answer cannot be read");
        assert!(!held_back(&rig, 9, T), "Cinemeta does not have it");
        assert!(woken.has_changed().unwrap());
        woken.mark_unchanged();

        // Cinemeta does not answer for show 8, which ends the pass before show 10.
        rig.list(8, &imdb(8)).await;
        rig.list(10, &imdb(10)).await;
        assert!(held_back(&rig, 8, T) && held_back(&rig, 10, T));
        rig.run(T + 1).await;
        assert!(woken.has_changed().unwrap());
        woken.mark_unchanged();
        assert!(!held_back(&rig, 8, T + 1) && !held_back(&rig, 10, T + 1));

        // The pass is put off for an hour: a show listed now is not waited for, then or later.
        rig.list(11, &imdb(11)).await;
        assert!(!held_back(&rig, 11, T + HOUR));
        assert!(!held_back(&rig, 11, T + 2 * HOUR));
        assert!(held_back(&rig, 12, T + 2 * HOUR), "a show listed later");
        rig.run(T + 2 * HOUR).await;
        assert!(!woken.has_changed().unwrap(), "show 12 is not read yet");
    }

    /// A show added and held back while a pass is under way is not among the shows that pass
    /// listed. When an outage ends the pass, the next run is put off, lets the show go and wakes
    /// the jobs once, so the show does not wait for the outage to end.
    #[tokio::test]
    async fn a_run_that_is_put_off_lets_go_of_the_shows_held_back() {
        let down = vec![(record_target(&imdb(8)), Reply::status(403))];
        let rig = Rig::new(down, Vec::new()).await;
        let mut woken = rig.app.reconcile_nudge.subscribe();
        rig.list(8, &imdb(8)).await;
        // The pass does not list show 9, as if it was added once the pass had read the lists.
        assert!(held_back(&rig, 9, T));
        rig.run(T).await;
        rig.list(9, &imdb(9)).await;
        assert!(!woken.has_changed().unwrap(), "show 9 was not tried");

        assert_eq!(rig.run(T + 1).await, 0);
        assert_eq!(rig.cinemeta.requests().len(), 1, "the run was put off");
        assert!(woken.has_changed().unwrap());
        woken.mark_unchanged();
        assert!(
            !held_back(&rig, 9, T + HOUR),
            "nor once the put-off is over"
        );
        rig.run(T + 2).await;
        assert!(!woken.has_changed().unwrap(), "once");
    }

    /// TMDB can ask for five minutes' patience ten times in one call. The show is given up after
    /// two minutes, which ends the pass as an outage does.
    #[tokio::test(start_paused = true)]
    async fn a_show_is_cut_off_after_two_minutes() {
        let cinemeta = [alike_at_cinemeta(7), alike_at_cinemeta(8)].concat();
        let mut tmdb = at_tmdb(8, &[(1, 2)]);
        let wait = Reply::status(429).header("Retry-After", "300");
        tmdb.push((show_target(7), wait));
        let rig = Rig::new(cinemeta, tmdb).await;
        rig.list(7, &imdb(7)).await;
        rig.list(8, &imdb(8)).await;
        let started = tokio::time::Instant::now();
        assert_eq!(rig.run(T).await, 0);
        let took = started.elapsed().as_secs();
        assert!((120..125).contains(&took), "{took}");
        assert_eq!(rig.cinemeta.requests(), [record_target(&imdb(7))]);
        assert_eq!(rig.run(T + HOUR - 1).await, 0);
        assert_eq!(rig.cinemeta.requests().len(), 1, "the pass was put off");
        assert_eq!(rig.run(T + HOUR).await, 1);
        assert!(rig.row(8).await.is_some());
        assert!(rig.row(7).await.is_none());
    }

    /// Whatever fails, the row stays as it was and its translation in use.
    #[tokio::test]
    async fn a_failed_read_keeps_the_stored_translation() {
        let season_1_short = || {
            let mut routes = money_heist_at_tmdb();
            routes[2] = (season_target(MONEY_HEIST, 1), season_answer(1, 14));
            routes
        };
        let without = |target: String, reply: Reply| {
            let mut routes = money_heist_at_tmdb();
            routes.iter_mut().find(|(t, _)| *t == target).unwrap().1 = reply;
            routes
        };
        let record = || money_heist_at_cinemeta("tt6468322");
        let refused = || vec![(record_target("tt6468322"), Reply::status(403))];
        let nonsense = || vec![(record_target("tt6468322"), Reply::json("<html>"))];
        let show = show_target(MONEY_HEIST);
        let season_3 = season_target(MONEY_HEIST, 3);
        for (what, cinemeta, tmdb) in [
            ("Cinemeta is down", refused(), money_heist_at_tmdb()),
            ("no JSON", nonsense(), money_heist_at_tmdb()),
            (
                "TMDB refuses",
                record(),
                without(show.clone(), Reply::status(401)),
            ),
            (
                "TMDB lacks the show",
                record(),
                without(show, Reply::status(404)),
            ),
            (
                "TMDB lacks a season",
                record(),
                without(season_3.clone(), Reply::status(404)),
            ),
            (
                "a season with no list",
                record(),
                without(season_3, Reply::json("{}")),
            ),
            ("a season cut short", record(), season_1_short()),
        ] {
            let rig = Rig::new(cinemeta, tmdb).await;
            rig.list(MONEY_HEIST, "tt6468322").await;
            let row = money_heist_row(Some(money_heist()));
            rig.put_row(MONEY_HEIST, &row).await;
            assert_eq!(rig.run(T + DAY).await, 0, "{what}");
            assert_eq!(rig.cinemeta.requests().len(), 1, "{what}");
            assert_eq!(rig.row(MONEY_HEIST).await, Some(row), "{what}");
            assert!(rig.app.store.numberings().of(MONEY_HEIST).is_some());
        }
    }

    /// Only a regular season with fewer episodes than TMDB's count is an unfinished answer: the
    /// counts can be behind the seasons, and specials are not compared.
    #[tokio::test]
    async fn a_count_behind_its_season_holds_nothing_back() {
        let mut tmdb = money_heist_at_tmdb();
        let behind = serde_json::json!({"seasons": [
            {"season_number": 0, "episode_count": 5},
            {"season_number": 1, "episode_count": 15},
            {"season_number": 2, "episode_count": 16},
            {"season_number": 3, "episode_count": 2},
        ]});
        tmdb[0].1 = Reply::json(&behind.to_string());
        let rig = Rig::new(money_heist_at_cinemeta("tt6468322"), tmdb).await;
        rig.list(MONEY_HEIST, "tt6468322").await;
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.row(MONEY_HEIST).await, Some(money_heist_row(None)));
    }

    /// Cinemeta not answering, or TMDB, ends the pass at the first show and holds the next one off
    /// for an hour.
    #[tokio::test]
    async fn an_outage_costs_one_attempt_an_hour() {
        let down = |id| vec![(record_target(&imdb(id)), Reply::status(403))];
        let no_key = |id| vec![(show_target(id), Reply::status(401))];
        let both = |one: Vec<Route>, other: Vec<Route>| [one, other].concat();
        for (cinemeta, tmdb) in [
            (both(down(7), down(8)), vec![]),
            (
                both(alike_at_cinemeta(7), alike_at_cinemeta(8)),
                both(no_key(7), no_key(8)),
            ),
        ] {
            let mut rig = Rig::new(cinemeta, tmdb).await;
            rig.list(7, &imdb(7)).await;
            rig.list(8, &imdb(8)).await;
            assert_eq!(rig.run(T).await, 0);
            assert_eq!(rig.cinemeta.requests().len(), 1);
            assert_eq!(rig.run(T + HOUR - 1).await, 0);
            assert_eq!(rig.cinemeta.requests().len(), 1);
            assert_eq!(rig.run(T + HOUR).await, 0);
            assert_eq!(rig.cinemeta.requests().len(), 2);
            rig.answer(
                both(alike_at_cinemeta(7), alike_at_cinemeta(8)),
                both(at_tmdb(7, &[(1, 2)]), at_tmdb(8, &[(1, 2)])),
            )
            .await;
            assert_eq!(rig.run(T + 2 * HOUR).await, 2, "the outage is over");
        }
    }

    /// Cinemeta or TMDB can fail on one show alone. The shows after it are read all the same, an
    /// hour later.
    #[tokio::test]
    async fn a_show_that_ends_a_pass_goes_last_in_the_next() {
        let cinemeta = [
            vec![(record_target(&imdb(7)), Reply::status(403))],
            vec![(record_target(&imdb(8)), Reply::status(403))],
            alike_at_cinemeta(9),
        ]
        .concat();
        let rig = Rig::new(cinemeta, at_tmdb(9, &[(1, 2)])).await;
        for id in [7, 8, 9] {
            rig.list(id, &imdb(id)).await;
        }
        assert_eq!(rig.run(T).await, 0);
        assert_eq!(rig.run(T + HOUR).await, 0);
        assert_eq!(rig.run(T + 2 * HOUR).await, 1);
        assert!(rig.row(9).await.is_some());
        let asked = [7, 8, 9, 7].map(|id| record_target(&imdb(id)));
        assert_eq!(rig.cinemeta.requests(), asked);
    }

    /// An answer that cannot be read, from Cinemeta, or a show TMDB does not have, says nothing of
    /// the other shows.
    #[tokio::test]
    async fn an_undecodable_answer_puts_off_that_show_alone() {
        let cinemeta = [
            vec![(record_target(&imdb(6)), Reply::json("{}"))],
            alike_at_cinemeta(7),
            alike_at_cinemeta(8),
        ]
        .concat();
        let rig = Rig::new(cinemeta, at_tmdb(8, &[(1, 2)])).await;
        for id in [6, 7, 8] {
            rig.list(id, &imdb(id)).await;
        }
        assert_eq!(rig.run(T).await, 1);
        assert!(rig.row(6).await.is_none());
        assert!(rig.row(7).await.is_none());
        assert!(rig.row(8).await.is_some());
        assert_eq!(rig.cinemeta.requests().len(), 3);
        assert_eq!(rig.run(T + DAY - 1).await, 0);
        assert_eq!(rig.cinemeta.requests().len(), 3);
        assert_eq!(rig.run(T + DAY).await, 0);
        assert_eq!(rig.cinemeta.requests().len(), 5);
    }

    /// A translation belongs to the IMDb id it was read under. One Cinemeta does not have is stored
    /// as alike.
    #[tokio::test]
    async fn a_changed_imdb_id_is_read_again() {
        let rig = Rig::new(split_at_cinemeta(7), at_tmdb(7, &[(1, 4)])).await;
        rig.list(7, "tt0000999").await;
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.row(7).await, Some(alike_row("tt0000999", T)));
        assert!(rig.tmdb.requests().is_empty(), "{:?}", rig.tmdb.requests());
        assert_eq!(rig.run(T + 1).await, 0);
        rig.title(7, Some(&imdb(7))).await;
        assert_eq!(rig.run(T + 2).await, 1);
        let row = rig.row(7).await.unwrap();
        assert_eq!((&row.imdb_id, row.fetched_at), (&imdb(7), T + 2));
        assert_eq!(row.read.unwrap().asked_as((1, 3)), (2, 1));
    }

    #[tokio::test]
    async fn a_differing_show_is_read_daily_and_another_weekly() {
        let cinemeta = [split_at_cinemeta(7), alike_at_cinemeta(8)].concat();
        let tmdb = [at_tmdb(7, &[(1, 4)]), at_tmdb(8, &[(1, 2)])].concat();
        let rig = Rig::new(cinemeta, tmdb).await;
        rig.list(7, &imdb(7)).await;
        rig.list(8, &imdb(8)).await;
        assert_eq!(rig.run(T).await, 2);
        let reads = |id| rig.cinemeta.hits(&record_target(&imdb(id)));
        for (at, of_7, of_8) in [
            (T + DAY - 1, 1, 1),
            (T + DAY, 2, 1),
            (T + 2 * DAY - 1, 2, 1),
            (T + 7 * DAY - 1, 3, 1),
            (T + 7 * DAY, 3, 2),
        ] {
            rig.run(at).await;
            assert_eq!((reads(7), reads(8)), (of_7, of_8), "{}", at - T);
        }
    }

    /// Lists that do not fit together give no translation, and the log says so when it starts and
    /// when what is wrong changes.
    #[tokio::test]
    async fn a_problem_is_logged_once() {
        let twice = || at_cinemeta(&imdb(7), 7, &[((1, 1), 101), ((2, 1), 101)]);
        let another = || at_cinemeta(&imdb(7), 70, &[((1, 1), 101), ((2, 1), 102)]);
        let tmdb = || at_tmdb(7, &[(1, 2)]);
        let mut rig = Rig::new(twice(), tmdb()).await;
        rig.list(7, &imdb(7)).await;
        for (run, cinemeta, problem, logged) in [
            (0, twice(), Problem::SameEpisodeTwice, true),
            (1, twice(), Problem::SameEpisodeTwice, false),
            (2, another(), Problem::AnotherShow(70), true),
            (3, another(), Problem::AnotherShow(70), false),
        ] {
            rig.answer(cinemeta, tmdb()).await;
            let (read, logs) =
                capture_async(tracing::Level::WARN, rig.run(T + run * 7 * DAY)).await;
            assert_eq!(read, 1, "{run}");
            let row = rig.row(7).await.unwrap();
            assert_eq!((row.read, row.in_force), (None, None), "{run}");
            assert_eq!(row.problem, Some(problem), "{run}");
            let lines = logs.lines().filter(|l| l.contains("TMDB id 7 ")).count();
            assert_eq!(lines, usize::from(logged), "{run}: {logs}");
        }
    }

    /// Rule 16 of the episode numbering design: when the IMDb id TMDB gave leads to a record that
    /// names another show, the log says so once, at warn, and TMDB's id stays where it is stored:
    /// nothing searches the catalogue for another, whose record would name this show.
    #[tokio::test]
    async fn a_record_naming_another_show_is_logged_once_and_tmdbs_id_kept() {
        let another = || at_cinemeta(&imdb(7), 70, &[((1, 1), 101), ((1, 2), 102)]);
        let mut rig = Rig::new(another(), at_tmdb(7, &[(1, 2)])).await;
        rig.list(7, &imdb(7)).await;
        let mut warned = 0;
        for run in 0..3 {
            rig.answer(another(), at_tmdb(7, &[(1, 2)])).await;
            let (read, logs) =
                capture_async(tracing::Level::WARN, rig.run(T + run * 7 * DAY)).await;
            assert_eq!(read, 1, "{run}");
            warned += logs.lines().filter(|l| l.contains("TMDB id 7 ")).count();
            let asked = rig.cinemeta.requests();
            assert_eq!(asked, [record_target(&imdb(7))], "{run}");
        }
        assert_eq!(warned, 1);
        let row = rig.row(7).await.unwrap();
        assert_eq!(row.problem, Some(Problem::AnotherShow(70)));
        assert_eq!(row.imdb_id, imdb(7));
        let record = rig.app.store.get_title(MediaType::Show, 7).await.unwrap();
        assert_eq!(record.imdb_id, Some(imdb(7)));
    }

    /// Listed shows with no row go first, so a show just added is searched for by the right
    /// numbers soon.
    #[tokio::test]
    async fn a_listed_show_with_no_row_is_read_first() {
        let cinemeta = (5..=8).flat_map(alike_at_cinemeta).collect();
        let tmdb = (5..=8).flat_map(|id| at_tmdb(id, &[(1, 2)])).collect();
        let rig = Rig::new(cinemeta, tmdb).await;
        rig.hold("h5", 5).await;
        rig.list(6, &imdb(6)).await;
        rig.put_row(6, &alike_row(&imdb(6), T - 7 * DAY)).await;
        rig.list(7, &imdb(7)).await;
        rig.list(8, &imdb(8)).await;
        assert_eq!(rig.run(T).await, 4);
        let asked = [7, 8, 5, 6].map(|id| record_target(&imdb(id)));
        assert_eq!(rig.cinemeta.requests(), asked);
    }

    /// The IMDb id is the one a fetch searches by: a copy's, else the title record's. A show with
    /// neither, a film, and a show in no list and no counting record are not asked for.
    #[tokio::test]
    async fn a_show_is_asked_for_by_the_imdb_id_dmm_has() {
        let rig = Rig::new(Vec::new(), Vec::new()).await;
        rig.hold("h5", 5).await;
        rig.hold_as("h6", 6, "tt0000066").await;
        rig.title(6, Some("tt0000666")).await;
        rig.hold_as("h7", 7, "").await;
        rig.title(7, Some("tt0000777")).await;
        rig.list(8, "").await;
        rig.title(9, Some("tt0000009")).await;
        let store = &rig.app.store;
        let shown = TorrentRecord {
            shown_only: true,
            ..holding(10)
        };
        store.put_torrent("h10".into(), shown).await.unwrap();
        let film = EntryOrigin::Ui;
        crate::tasks::test_support::list(store, "u1", MediaType::Movie, 11, film, 1).await;
        assert_eq!(rig.run(T).await, 3);
        let asked = ["tt0000005", "tt0000066", "tt0000777"].map(record_target);
        assert_eq!(rig.cinemeta.requests(), asked);
    }

    /// A copy whose release is turned away still says which IMDb id the show is searched by, here
    /// and in the episode monitor.
    #[tokio::test]
    async fn a_turned_away_copy_gives_the_imdb_id() {
        use crate::turned_away::{fixtures::row, Scope};
        let rig = Rig::new(Vec::new(), Vec::new()).await;
        rig.list(6, "tt0000666").await;
        rig.hold_as("h6", 6, "tt0000066").await;
        let turned_away = row("h6", Scope::Everything, vec![], 1);
        rig.app.store.turn_away(vec![turned_away]).await.unwrap();
        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.cinemeta.requests(), [record_target("tt0000066")]);
    }

    /// The setup gate holds it back with the rest of the reconcile job.
    #[tokio::test]
    async fn nothing_is_read_before_setup_is_finished() {
        let mut rig = Rig::new(Vec::new(), Vec::new()).await;
        rig.app.store = Store::in_memory();
        rig.list(7, &imdb(7)).await;
        assert_eq!(rig.run(T).await, 0);
        assert!(rig.cinemeta.requests().is_empty());
        crate::tasks::test_support::finish_setup(&rig.app.store).await;
        assert_eq!(rig.run(T).await, 1);
    }

    /// Records that cannot be read say nothing of which shows are held, so nothing is asked for.
    #[tokio::test]
    async fn records_that_cannot_be_read_end_the_pass() {
        let rig = Rig::new(split_at_cinemeta(7), at_tmdb(7, &[(1, 4)])).await;
        rig.list(7, &imdb(7)).await;
        rig.app.store.fail_torrent_reads_after(0);
        assert_eq!(rig.run(T).await, 0);
        assert!(rig.cinemeta.requests().is_empty());
        rig.app.store.fail_torrent_reads_after(usize::MAX);
        assert_eq!(rig.run(T).await, 1);
        let row = rig.row(7).await.unwrap();
        assert!(row.read.is_some());
        assert_eq!(
            row.in_force, None,
            "the refresher brings nothing into force"
        );
    }

    // ── placing copies again ──────────────────────────────────────────────

    const GB: u64 = 1_000_000_000;

    type Deleted = Arc<std::sync::Mutex<Vec<String>>>;

    /// Money Heist as its records hold it.
    fn heist() -> crate::torrents::HeldTitle {
        crate::torrents::HeldTitle {
            imdb_id: "tt6468322".into(),
            ..fixtures::show(MONEY_HEIST, "Money Heist", "2017")
        }
    }

    /// A release's file of Money Heist whose name gives the episode `ep`.
    fn named(ep: Ep) -> String {
        format!("Money.Heist.S{:02}E{:02}.1080p.WEB.mkv", ep.0, ep.1)
    }

    /// The hash of the single [`single`] gives for `ep`.
    fn hash_of(ep: Ep) -> String {
        format!("h{}{:02}", ep.0, ep.1)
    }

    fn slot(ep: Ep) -> String {
        crate::store::episode_slot(MONEY_HEIST, ep.0, ep.1)
    }

    /// The single DMM fetched for TMDB's episode `ep` by TMDB's number, before the show was
    /// translated: its file's name gives `ep`, and it is placed there.
    fn single(ep: Ep) -> TorrentRecord {
        let mut record = fixtures::fetched(
            &heist(),
            vec![heist()],
            vec![fixtures::episode_file(&named(ep), GB, MONEY_HEIST, &[ep])],
        );
        record.fetched_for = Some(crate::torrents::FetchedFor {
            kind: MediaKind::Series,
            tmdb_id: MONEY_HEIST,
            season: Some(ep.0),
            episode: Some(ep.1),
        });
        record
    }

    /// An app whose setup is finished, whose library is idle, and whose debrid service notes each
    /// delete.
    async fn placing_app() -> (AppState, Deleted) {
        let deleted = Deleted::default();
        let provider = MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        };
        let store = Store::in_memory();
        let app =
            crate::tasks::test_support::test_app(store, Arc::new(provider), None, false).await;
        (app, deleted)
    }

    /// [`single`] of `ep` in the library, in its episode's slot.
    async fn hold_single(app: &AppState, ep: Ep) {
        put(app, &hash_of(ep), single(ep)).await;
        let entry = crate::store::SelectionEntry {
            hash: hash_of(ep),
            file_path: named(ep),
        };
        app.store.put_selection(slot(ep), entry).await.unwrap();
    }

    async fn put(app: &AppState, hash: &str, record: TorrentRecord) {
        app.store.put_torrent(hash.into(), record).await.unwrap();
    }

    async fn record(app: &AppState, hash: &str) -> TorrentRecord {
        app.store.get_torrent(hash.into()).await.unwrap()
    }

    async fn served(app: &AppState, ep: Ep) -> Option<String> {
        app.store.get_selection(slot(ep)).await.map(|e| e.hash)
    }

    /// The refresher has read Money Heist's translation, and the copies are still placed by
    /// TMDB's numbers.
    async fn read_heist(app: &AppState) {
        let row = money_heist_row(None);
        app.store.put_numbering(MONEY_HEIST, row).await.unwrap();
    }

    async fn heist_row(app: &AppState) -> NumberingRow {
        let rows = app.store.numbering_rows().await.unwrap();
        rows.into_iter()
            .find(|(show, _)| *show == MONEY_HEIST)
            .map(|(_, row)| row)
            .unwrap()
    }

    /// What `single(fetched_for)` holds once its file `named(as_named)` is read in Money Heist's
    /// translation and placed on TMDB's `placed`.
    fn translated(fetched_for: Ep, as_named: Ep, placed: Ep) -> TorrentRecord {
        let mut record = single(fetched_for);
        record.files = crate::torrents::Files::Read(vec![crate::torrents::FileRecord {
            numbering: crate::numbering::FileNumbering::Translated,
            ..fixtures::episode_file(&named(as_named), GB, MONEY_HEIST, &[placed])
        }]);
        record
    }

    /// [`Refresher::place_again`] by a refresher of its own, which remembers no wait.
    async fn place_again(app: &AppState, now: u64) -> usize {
        Refresher::default().place_again(app, now).await
    }

    /// Run [`Refresher::place_again_pausing`], which runs `act` at `when`.
    async fn place_again_with<F, Fut>(app: &AppState, when: Stage, act: F) -> usize
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let act = Arc::new(act);
        let pause = move |stage: Stage| -> futures_util::future::BoxFuture<'static, ()> {
            let act = act.clone();
            Box::pin(async move {
                if stage == when {
                    act().await;
                }
            })
        };
        Refresher::default()
            .place_again_pausing(app, T, &pause)
            .await
    }

    /// Hydra's Money Heist: 15 singles of season 1, 9 of season 2 and 8 of season 3, each fetched
    /// by TMDB's number and placed there. Read in Money Heist's numbering, season 1 stays, the nine
    /// are Netflix's cut and hold no episode, and the eight are Part 3, TMDB's S02E01..08. Every
    /// slot they no longer fill is cleared, the episode monitor plans the rest of seasons 2 and 3,
    /// and nothing is deleted.
    #[tokio::test]
    async fn hydras_money_heist_ends_in_the_right_slots() {
        let (app, deleted) = placing_app().await;
        let season = |s: u32, n: u32| (1..=n).map(move |e| (s, e));
        let held: Vec<Ep> = season(1, 15)
            .chain(season(2, 9))
            .chain(season(3, 8))
            .collect();
        for &ep in &held {
            hold_single(&app, ep).await;
        }
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 1);

        for ep in season(1, 15) {
            assert_eq!(record(&app, &hash_of(ep)).await, single(ep), "{ep:?}");
            assert_eq!(served(&app, ep).await, Some(hash_of(ep)), "{ep:?}");
        }
        for ep in season(2, 9) {
            let nine = record(&app, &hash_of(ep)).await;
            assert!(nine.episodes_of(MONEY_HEIST).is_empty(), "{ep:?}");
            assert!(nine.lost_its_episodes(MONEY_HEIST), "{ep:?}");
            assert_eq!(served(&app, ep).await, None, "{ep:?}");
        }
        for (e, ep) in (1..).zip(season(3, 8)) {
            let eight = record(&app, &hash_of(ep)).await;
            assert_eq!(eight, translated(ep, ep, (2, e)), "{ep:?}");
            assert_eq!(served(&app, ep).await, None, "{ep:?}");
        }
        let copies = app.store.try_all_copies().await.unwrap();
        let owned = crate::tasks::group_owned(&copies);
        let present = held.iter().map(|&ep| hash_of(ep)).collect();
        let aired = crate::tasks::AiredEpisodes {
            pairs: season(1, 15)
                .chain(season(2, 16))
                .chain(season(3, 10))
                .collect(),
            complete: true,
            absent_seasons: Vec::new(),
            complete_for_the_plan: true,
        };
        let lister = crate::wanted::Lister {
            user_id: "u1".into(),
            watched_episodes: Vec::new(),
            keep_forever: false,
            ui_added_at: None,
        };
        let planned = crate::tasks::plan_episode_actions(
            MONEY_HEIST,
            &[lister],
            owned.get(&(MediaType::Show, MONEY_HEIST)),
            &present,
            &aired,
            false,
        );
        let missing: Vec<_> = (9..=16)
            .map(|e| (2, e))
            .chain(season(3, 10))
            .map(|(season, episode)| crate::wanted::Action::AcquireEpisode {
                tmdb_id: MONEY_HEIST,
                season,
                episode,
            })
            .collect();
        assert_eq!(planned, missing);
        assert!(deleted.lock().unwrap().is_empty());
        assert_eq!(heist_row(&app).await, money_heist_row(Some(money_heist())));
        assert_eq!(app.store.numberings().of(MONEY_HEIST), Some(&money_heist()));
    }

    /// A translation is brought into force once, and the next run has nothing to do until another
    /// is read.
    #[tokio::test]
    async fn placing_again_runs_once_per_change() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        assert_eq!(place_again(&app, T).await, 1);
        let written = app.store.corrections_written();
        assert_eq!(place_again(&app, T).await, 0);
        assert_eq!(
            app.store.corrections_written(),
            written,
            "nothing is written"
        );
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );

        let alike = NumberingRow {
            read: None,
            ..money_heist_row(Some(money_heist()))
        };
        app.store.put_numbering(MONEY_HEIST, alike).await.unwrap();
        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
    }

    /// The copies placed again and the translation brought into force are one write: when the
    /// row cannot be written, no copy moves either, so no copy is placed by numbers not in force.
    /// The next run tries the whole write again.
    #[tokio::test]
    async fn a_failed_write_of_the_row_moves_no_copy() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        app.store.fail_numbering_writes(1);

        assert_eq!(place_again(&app, T).await, 0);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
        assert_eq!(served(&app, (3, 1)).await, Some(hash_of((3, 1))));
        assert_eq!(heist_row(&app).await, money_heist_row(None));
        assert_eq!(app.store.numberings().of(MONEY_HEIST), None);

        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );
        assert_eq!(heist_row(&app).await, money_heist_row(Some(money_heist())));
        assert_eq!(app.store.numberings().of(MONEY_HEIST), Some(&money_heist()));
    }

    /// Copies placed again wake the scan, so the tree serves them by the new numbers at once and not
    /// at the next tick. A show with nothing to move does not.
    #[tokio::test]
    async fn copies_placed_again_wake_the_scan() {
        let (app, _) = placing_app().await;
        read_heist(&app).await;
        let scan = app.scan_nudge.subscribe();
        assert_eq!(place_again(&app, T).await, 1);
        assert!(!scan.has_changed().unwrap(), "nothing moved");

        hold_single(&app, (3, 1)).await;
        let alike = NumberingRow {
            read: None,
            ..money_heist_row(Some(money_heist()))
        };
        app.store.put_numbering(MONEY_HEIST, alike).await.unwrap();
        put(&app, &hash_of((3, 1)), translated((3, 1), (3, 1), (2, 1))).await;
        assert_eq!(place_again(&app, T).await, 1);
        assert!(scan.has_changed().unwrap(), "a copy moved");
    }

    /// Ruling 25: nothing moves under a player. While a torrent of the show is being read, here one
    /// whose own files stay where they are, the show waits and the next run tries again. A show
    /// with nothing to move comes into force meanwhile.
    #[tokio::test]
    async fn placing_again_waits_while_a_torrent_of_the_show_is_read() {
        let (app, _) = placing_app().await;
        hold_single(&app, (1, 1)).await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        let other = NumberingRow {
            imdb_id: imdb(7),
            read: Some(split_after(1)),
            ..alike_row(&imdb(7), T)
        };
        app.store.put_numbering(7, other).await.unwrap();
        app.read_activity.touch(&hash_of((1, 1))).await;

        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
        assert_eq!(served(&app, (3, 1)).await, Some(hash_of((3, 1))));
        assert_eq!(heist_row(&app).await, money_heist_row(None));
        assert_eq!(app.store.numberings().of(7), Some(&split_after(1)));
    }

    /// Ruling 25: a read of another show's torrent holds nothing back, so a library read all day
    /// does not hold a show's fetches for good.
    #[tokio::test]
    async fn a_read_of_another_shows_torrent_does_not_hold_the_placing_back() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        let film = fixtures::fetched(
            &fixtures::film(603, "The Matrix", "1999"),
            vec![fixtures::film(603, "The Matrix", "1999")],
            vec![fixtures::film_file("The.Matrix.1999.mkv", GB, 603)],
        );
        put(&app, "hfilm", film).await;
        read_heist(&app).await;
        app.read_activity.touch("hfilm").await;

        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );
        assert_eq!(heist_row(&app).await, money_heist_row(Some(money_heist())));
    }

    /// Ruling 25: a show that has waited a day says so at info, once, and not again while it goes
    /// on waiting.
    #[tokio::test]
    async fn a_show_that_has_waited_a_day_says_so_once() {
        const DAY: u64 = 86_400;
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        app.read_activity.touch(&hash_of((3, 1))).await;
        let refresher = Refresher::default();
        let run = |at: u64| {
            crate::test_log::capture_async(tracing::Level::INFO, refresher.place_again(&app, at))
        };
        let said = |logs: &str| logs.contains("TMDB id 71446") && logs.contains("waited a day");

        for at in [T, T + DAY - 1] {
            let (in_force, logs) = run(at).await;
            assert_eq!(in_force, 0);
            assert!(!said(&logs), "{at}: {logs}");
        }
        let (in_force, logs) = run(T + DAY).await;
        assert_eq!(in_force, 0);
        assert!(said(&logs), "{logs}");
        assert_eq!(logs.matches("waited a day").count(), 1, "{logs}");
        let (_, logs) = run(T + DAY + 1).await;
        assert!(!said(&logs), "{logs}");
        assert_eq!(heist_row(&app).await, money_heist_row(None));
    }

    /// A copy being checked was searched for by the old numbers, so the show waits until it has
    /// settled: here `observe`'s replacement, staged before the translation was read.
    #[tokio::test]
    async fn placing_again_waits_for_a_pending_copy() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        let mut staged = single((3, 2));
        staged.status = crate::store::OwnedStatus::Pending;
        staged.files = crate::torrents::Files::Unread {
            episodes: vec![(3, 2)],
            quality: None,
        };
        put(&app, "staged", staged.clone()).await;
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 0);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
        assert_eq!(heist_row(&app).await, money_heist_row(None));

        staged.status = crate::store::OwnedStatus::Verified;
        put(&app, "staged", staged).await;
        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );
    }

    /// An open pick of the show was searched for by the old numbers too, so the show waits until
    /// it is swapped in or fails.
    #[tokio::test]
    async fn placing_again_waits_for_an_open_pick() {
        use crate::picking::{PickRequest, PickScope, PickState};
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        let mut pick = PickRequest {
            scope: PickScope {
                title: crate::torrents::TitleRef {
                    kind: MediaKind::Series,
                    tmdb_id: MONEY_HEIST,
                },
                episode: Some((3, 2)),
            },
            hash: "hpick".into(),
            holds: crate::release::Holds::ThisEpisode,
            passed_over: Vec::new(),
            by: "a".into(),
            by_name: "A".into(),
            at: T,
            state: PickState::Waiting,
            fetch_retakes: 0,
            check_put_off_at: None,
            over_the_cap: false,
        };
        app.store.put_pick_request(pick.clone()).await.unwrap();

        assert_eq!(place_again(&app, T).await, 0);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
        assert_eq!(heist_row(&app).await, money_heist_row(None));

        pick.state = PickState::Failed {
            reason: "gone".into(),
            at: T,
        };
        app.store.put_pick_request(pick).await.unwrap();
        assert_eq!(place_again(&app, T).await, 1);
    }

    /// The setup gate holds it back with the rest of the reconcile job.
    #[tokio::test]
    async fn placing_again_waits_for_setup() {
        let store = Store::in_memory();
        let provider = Arc::new(MockProvider::default());
        let app = crate::tasks::test_support::app_before_setup(store, provider, None, false).await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        assert_eq!(place_again(&app, T).await, 0);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
        assert_eq!(heist_row(&app).await, money_heist_row(None));
        crate::tasks::test_support::finish_setup(&app.store).await;
        assert_eq!(place_again(&app, T).await, 1);
    }

    /// Between the refresh and the placing, the search and the placing use TMDB's numbers: a
    /// translation read is not in force until the show's copies are placed by it.
    #[tokio::test]
    async fn a_numbering_is_not_used_before_its_copies_are_placed() {
        use crate::scraper::{MockScraper, NumberedScraper, Scraper};
        let rig = Rig::new(money_heist_at_cinemeta("tt6468322"), money_heist_at_tmdb()).await;
        rig.hold_as("h1", MONEY_HEIST, "tt6468322").await;
        rig.list(MONEY_HEIST, "tt6468322").await;
        let inner = Arc::new(MockScraper::default());
        let search = NumberedScraper {
            inner: inner.clone(),
            store: rig.app.store.clone(),
        };
        let asked = |ep: Ep| search.find("tt6468322", MediaKind::Series, Some(ep.0), Some(ep.1));

        assert_eq!(rig.run(T).await, 1);
        assert_eq!(rig.row(MONEY_HEIST).await, Some(money_heist_row(None)));
        assert!(rig.app.store.numberings().of(MONEY_HEIST).is_none());
        asked((3, 9)).await.unwrap();
        let as_named = crate::numbering::FileNumbering::AsNamed;
        assert_eq!(
            scan_places(&rig.app, &named((3, 9)), (3, 9)).await,
            [(on_episode((3, 9)), as_named)]
        );

        assert_eq!(place_again(&rig.app, T).await, 1);
        asked((3, 9)).await.unwrap();
        let finds: Vec<_> = inner.finds().into_iter().map(|(_, s, e)| (s, e)).collect();
        assert_eq!(finds, [(Some(3), Some(9)), (Some(5), Some(9))]);
        let translated = crate::numbering::FileNumbering::Translated;
        assert_eq!(
            scan_places(&rig.app, &named((5, 9)), (3, 9)).await,
            [(on_episode((3, 9)), translated)]
        );
    }

    /// Money Heist's episode `ep`, as a file is placed on it.
    fn on_episode(ep: Ep) -> crate::torrents::Placement {
        crate::torrents::Placement::Episodes {
            tmdb_id: MONEY_HEIST,
            episodes: vec![ep],
        }
    }

    /// What a scan tick places the release of one file `name`, fetched for TMDB's `fetched_for`,
    /// as: each file's placement and the numbering it was read in, by the numberings in force.
    async fn scan_places(
        app: &AppState,
        name: &str,
        fetched_for: Ep,
    ) -> Vec<(crate::torrents::Placement, crate::numbering::FileNumbering)> {
        let file = fixtures::episode_file(name, GB, MONEY_HEIST, &[fetched_for]);
        let listing = crate::correcting::listing_of_files(&[file]);
        let request = single(fetched_for).request_for(MediaKind::Series, MONEY_HEIST);
        let nothing = crate::torrents::Placed {
            titles: Vec::new(),
            files: Vec::new(),
        };
        let placing = crate::placing::place_torrent(
            &listing,
            request.as_ref(),
            &nothing,
            &[],
            &app.store.numberings(),
            &TmdbClient::offline().await,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .await;
        let crate::placing::Placing::Done(placed) = placing else {
            panic!("the scan could not place {name}");
        };
        placed
            .files
            .into_iter()
            .map(|f| (f.placement, f.numbering))
            .collect()
    }

    /// A file a person placed stays where they put it, and its correction is not read again: it
    /// does not choose the release's numbering either. The release's other file is placed again.
    #[tokio::test]
    async fn a_corrected_file_is_not_placed_again() {
        let (app, _) = placing_app().await;
        let mut pack = single((3, 1));
        let corrected = fixtures::episode_file(&named((3, 1)), GB, MONEY_HEIST, &[(3, 1)]);
        pack.files = crate::torrents::Files::Read(vec![
            corrected.clone(),
            fixtures::episode_file(&named((3, 2)), GB, MONEY_HEIST, &[(3, 2)]),
        ]);
        put(&app, "pack", pack.clone()).await;
        let correction = crate::corrections::fixtures::correction(
            &named((3, 1)),
            GB,
            crate::torrents::Placement::Episodes {
                tmdb_id: MONEY_HEIST,
                episodes: vec![(3, 4)],
            },
            corrected.placement.clone(),
        );
        app.store
            .put_corrections("pack".into(), vec![correction.clone()])
            .await
            .unwrap();
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 1);
        let crate::torrents::Files::Read(files) = record(&app, "pack").await.files else {
            panic!("the files are read");
        };
        assert_eq!(files[0], corrected);
        assert_eq!(
            files[1],
            crate::torrents::FileRecord {
                numbering: crate::numbering::FileNumbering::Translated,
                ..fixtures::episode_file(&named((3, 2)), GB, MONEY_HEIST, &[(2, 2)])
            }
        );
        assert_eq!(
            app.store.corrections_of("pack".into()).await.unwrap(),
            vec![correction]
        );
    }

    /// A pick whose slot is cleared ends with it; a pick of a slot that keeps its file stays.
    #[tokio::test]
    async fn a_pick_ends_when_its_slot_is_cleared() {
        let (app, _) = placing_app().await;
        hold_single(&app, (1, 1)).await;
        hold_single(&app, (2, 1)).await;
        let mark = |ep: Ep| {
            (
                slot(ep),
                crate::picking::SlotPick {
                    hash: hash_of(ep),
                    passed_over: Vec::new(),
                    by: "a".into(),
                    at: 1,
                    over_the_cap: false,
                },
            )
        };
        app.store
            .put_slot_picks(vec![mark((1, 1)), mark((2, 1))])
            .await
            .unwrap();
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 1);
        let marks = app.store.try_live_slot_picks().await.unwrap();
        assert_eq!(marks.into_iter().collect::<Vec<_>>(), vec![mark((1, 1))]);
        hold_single(&app, (2, 1)).await;
        let marks = app.store.try_live_slot_picks().await.unwrap();
        assert!(
            !marks.contains_key(&slot((2, 1))),
            "the mark went with its slot"
        );
    }

    /// A record changed between the draw and the write leaves the whole show, and its
    /// translation, for the next run.
    #[tokio::test]
    async fn a_record_changed_meanwhile_is_left_for_the_next_run() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        hold_single(&app, (3, 2)).await;
        read_heist(&app).await;
        let mut changed = single((3, 2));
        changed.added_at += 1;
        let store = app.store.clone();
        let written = changed.clone();
        let changing = move || {
            let store = store.clone();
            let written = written.clone();
            async move {
                store.put_torrent(hash_of((3, 2)), written).await.unwrap();
            }
        };

        assert_eq!(place_again_with(&app, Stage::Drawn, changing).await, 0);
        assert_eq!(record(&app, &hash_of((3, 1))).await, single((3, 1)));
        assert_eq!(record(&app, &hash_of((3, 2))).await, changed);
        assert_eq!(served(&app, (3, 1)).await, Some(hash_of((3, 1))));
        assert_eq!(heist_row(&app).await, money_heist_row(None));

        assert_eq!(place_again(&app, T).await, 1);
        let mut placed = translated((3, 2), (3, 2), (2, 2));
        placed.added_at += 1;
        assert_eq!(record(&app, &hash_of((3, 2))).await, placed);
    }

    /// Ruling 3: a scan tick shares the run gate, so it can place a torrent by the old numbers
    /// while the show is placed again. Once the translation is in force, the show's records are
    /// drawn once more and such a torrent is placed by it.
    #[tokio::test]
    async fn a_copy_placed_meanwhile_by_the_old_numbers_is_placed_again() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        let store = app.store.clone();
        let scanned = move || {
            let store = store.clone();
            async move {
                store
                    .put_torrent(hash_of((3, 2)), single((3, 2)))
                    .await
                    .unwrap();
            }
        };

        assert_eq!(place_again_with(&app, Stage::InForce, scanned).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );
        assert_eq!(
            record(&app, &hash_of((3, 2))).await,
            translated((3, 2), (3, 2), (2, 2))
        );
    }

    /// Ruling 17: a show no record holds comes into force at once, and a torrent a scan tick
    /// recorded by the old numbers meanwhile is placed by the new ones.
    #[tokio::test]
    async fn a_copy_recorded_as_an_unheld_show_comes_into_force_is_placed_again() {
        let (app, _) = placing_app().await;
        read_heist(&app).await;
        let store = app.store.clone();
        let scanned = move || {
            let store = store.clone();
            async move {
                store
                    .put_torrent(hash_of((3, 2)), single((3, 2)))
                    .await
                    .unwrap();
            }
        };

        assert_eq!(place_again_with(&app, Stage::InForce, scanned).await, 1);
        assert_eq!(heist_row(&app).await, money_heist_row(Some(money_heist())));
        assert_eq!(
            record(&app, &hash_of((3, 2))).await,
            translated((3, 2), (3, 2), (2, 2))
        );
    }

    /// A copy that comes to be checked after the first draw does not stop the second: the
    /// translation is in force by then, so the copy is checked by it, and a torrent a scan tick
    /// placed by the old numbers meanwhile is still placed by the new ones.
    #[tokio::test]
    async fn a_copy_checked_after_the_first_draw_does_not_stop_the_second() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        let mut staged = single((3, 3));
        staged.status = crate::store::OwnedStatus::Pending;
        staged.files = crate::torrents::Files::Unread {
            episodes: vec![(3, 3)],
            quality: None,
        };
        let store = app.store.clone();
        let meanwhile = move || {
            let (store, staged) = (store.clone(), staged.clone());
            async move {
                store.put_torrent("staged".into(), staged).await.unwrap();
                store
                    .put_torrent(hash_of((3, 2)), single((3, 2)))
                    .await
                    .unwrap();
            }
        };

        assert_eq!(place_again_with(&app, Stage::InForce, meanwhile).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 2))).await,
            translated((3, 2), (3, 2), (2, 2))
        );
        assert_eq!(heist_row(&app).await, money_heist_row(Some(money_heist())));
    }

    /// A copy a scan tick placed by the old numbers while it was being checked, and which `observe`
    /// settles between the second draw and its write: the write is refused, as a record changed,
    /// so the show's records are drawn once more and the copy is placed by the new numbers.
    #[tokio::test]
    async fn a_copy_settled_before_the_second_write_is_drawn_again() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        read_heist(&app).await;
        let mut checked = single((3, 2));
        checked.status = crate::store::OwnedStatus::Pending;
        let settled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = app.store.clone();
        let pause = move |stage: Stage| -> futures_util::future::BoxFuture<'static, ()> {
            let (store, checked, settled) = (store.clone(), checked.clone(), settled.clone());
            Box::pin(async move {
                match stage {
                    Stage::InForce => store.put_torrent(hash_of((3, 2)), checked).await.unwrap(),
                    Stage::DrawnAgain
                        if !settled.swap(true, std::sync::atomic::Ordering::SeqCst) =>
                    {
                        let verified = TorrentRecord {
                            status: crate::store::OwnedStatus::Verified,
                            ..checked
                        };
                        store.put_torrent(hash_of((3, 2)), verified).await.unwrap();
                    }
                    _ => {}
                }
            })
        };

        let in_force = Refresher::default()
            .place_again_pausing(&app, T, &pause)
            .await;
        assert_eq!(in_force, 1);
        assert_eq!(
            record(&app, &hash_of((3, 2))).await,
            translated((3, 2), (3, 2), (2, 2))
        );
    }

    /// A show whose new read says it is numbered alike has its copies placed back by TMDB's
    /// numbers, and the slots they leave are cleared.
    #[tokio::test]
    async fn a_show_that_becomes_alike_is_placed_back() {
        let (app, _) = placing_app().await;
        put(&app, &hash_of((2, 1)), translated((2, 1), (3, 1), (2, 1))).await;
        let entry = crate::store::SelectionEntry {
            hash: hash_of((2, 1)),
            file_path: named((3, 1)),
        };
        app.store.put_selection(slot((2, 1)), entry).await.unwrap();
        let alike = NumberingRow {
            read: None,
            ..money_heist_row(Some(money_heist()))
        };
        app.store.put_numbering(MONEY_HEIST, alike).await.unwrap();

        assert_eq!(place_again(&app, T).await, 1);
        let mut back = single((2, 1));
        back.files = crate::torrents::Files::Read(vec![fixtures::episode_file(
            &named((3, 1)),
            GB,
            MONEY_HEIST,
            &[(3, 1)],
        )]);
        assert_eq!(record(&app, &hash_of((2, 1))).await, back);
        assert_eq!(served(&app, (2, 1)).await, None);
        assert!(app.store.numberings().of(MONEY_HEIST).is_none());
    }

    /// Rule 11: what is said of an episode stays on it. Plays, turned-away rows and the marks of
    /// searches that found nothing do not follow a file that moves.
    #[tokio::test]
    async fn watch_state_turned_away_rows_and_fetch_marks_stay() {
        let (app, _) = placing_app().await;
        hold_single(&app, (2, 1)).await;
        hold_single(&app, (3, 1)).await;
        let play = crate::watch_state::WatchUpdate {
            media_type: MediaType::Show,
            tmdb_id: MONEY_HEIST,
            item: crate::watch_state::ItemWatch {
                season: 2,
                episode: 1,
                played: true,
                position_secs: 0,
                last_played_at: Some(5),
            },
        };
        app.store
            .merge_watch("u1".into(), vec![play])
            .await
            .unwrap();
        let row = crate::turned_away::fixtures::row(
            &hash_of((3, 1)),
            crate::turned_away::fixtures::episode(MONEY_HEIST, 3, 1),
            vec![crate::torrents::TitleRef {
                kind: MediaKind::Series,
                tmdb_id: MONEY_HEIST,
            }],
            5,
        );
        app.store.turn_away(vec![row]).await.unwrap();
        app.store.record_fetch_miss(slot((2, 9)), 5).await.unwrap();
        let watch = app.store.all_watch().await;
        let turned_away = app.store.try_turned_away().await.unwrap();
        let misses = app.store.all_fetch_misses().await;
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );
        assert_eq!(app.store.all_watch().await, watch);
        assert_eq!(app.store.try_turned_away().await.unwrap(), turned_away);
        assert_eq!(app.store.all_fetch_misses().await, misses);
    }

    /// Ruling 2: a copy whose corrections cannot be read is left as it is, and the show still
    /// comes into force.
    #[tokio::test]
    async fn a_copy_whose_corrections_cannot_be_read_is_left_out() {
        let (app, _) = placing_app().await;
        hold_single(&app, (3, 1)).await;
        hold_single(&app, (3, 2)).await;
        app.store
            .put_raw_row("corrections", &hash_of((3, 2)), b"not a row");
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 1);
        assert_eq!(
            record(&app, &hash_of((3, 1))).await,
            translated((3, 1), (3, 1), (2, 1))
        );
        assert_eq!(record(&app, &hash_of((3, 2))).await, single((3, 2)));
        assert_eq!(served(&app, (3, 2)).await, Some(hash_of((3, 2))));
        assert_eq!(heist_row(&app).await, money_heist_row(Some(money_heist())));
    }

    /// A copy placing again leaves with no episode, though TMDB lists the episodes of its name, is
    /// one of unknown coverage: dedup keeps it beside a better copy of the episode it filled, and
    /// it still covers the show's episodes.
    #[tokio::test]
    async fn a_copy_left_with_no_episode_by_its_name_is_kept() {
        let (app, _) = placing_app().await;
        let mut part = single((3, 1));
        part.files = crate::torrents::Files::Read(vec![fixtures::episode_file(
            "Money.Heist.Finale.mkv",
            GB,
            MONEY_HEIST,
            &[(3, 1)],
        )]);
        put(&app, "part", part).await;
        let better = translated((3, 1), (5, 1), (3, 1));
        put(&app, "better", better.clone()).await;
        read_heist(&app).await;

        assert_eq!(place_again(&app, T).await, 1);
        let part = record(&app, "part").await;
        assert!(part.episodes_of(MONEY_HEIST).is_empty());
        assert!(!part.lost_its_episodes(MONEY_HEIST));
        assert_eq!(record(&app, "better").await, better);
        let records = app.store.try_all_torrents().await.unwrap();
        let infos: std::collections::HashMap<String, crate::rd_client::TorrentInfo> = records
            .iter()
            .map(|(hash, rec)| {
                let crate::torrents::Files::Read(files) = &rec.files else {
                    panic!("read");
                };
                (hash.clone(), crate::correcting::listing_of_files(files))
            })
            .collect();
        let files = infos.iter().map(|(h, i)| (h.clone(), i)).collect();
        let kept = [(MediaType::Show, MONEY_HEIST)].into_iter().collect();
        let plan = crate::tasks::plan_dedup(
            &records,
            &kept,
            &app.store.all_selection().await,
            &files,
            (
                &crate::tasks::test_support::default_config()
                    .acquisition
                    .prefs,
                crate::selection::fixtures::OFF,
            ),
            &crate::corrections::AllCorrections::default(),
            crate::selection::DecidedTables::default().decided(),
        );
        assert!(plan.remove.is_empty(), "{:?}", plan.remove);
    }
}
