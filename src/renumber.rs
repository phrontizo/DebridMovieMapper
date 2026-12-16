//! Keeps each show's translation between the search's episode numbers (IMDb's) and TMDB's
//! ([`crate::numbering`]) read and stored ([`Refresher`]).

use crate::app_state::AppState;
use crate::cinemeta::CinemetaError;
use crate::error::AppError;
use crate::numbering::{another_show, draw, same_counts, Drawn, Numbering, NumberingRow, Problem};
use crate::scraper::MediaKind;
use crate::tasks::{group_owned, stored_imdb_id};
use crate::tmdb_client::{error_is_permanent, is_well_formed_imdb_id};
use crate::vfs::MediaType;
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
/// stores them. The reconcile job runs it at the start of each run and keeps one for its life.
/// What it puts off it keeps in memory, so a restart tries everything again.
#[derive(Default)]
pub(crate) struct Refresher {
    put_off: Mutex<PutOff>,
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
        if self.is_put_off(now) {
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
                Ok(()) => {
                    read += 1;
                    self.put_off().ended_a_pass.remove(&show);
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
    /// pass that tries a show held back here wakes the watchlist jobs.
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

    /// Whether an outage has put the next pass off beyond `now`. Every show held back then counts
    /// as tried: one added while the failed pass was under way was not among the shows that pass
    /// counted, and would otherwise wait for as long as the passes are put off.
    fn is_put_off(&self, now: u64) -> bool {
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

/// Read one show and store its row. What was read comes into force at once only while no counting
/// record holds the show: otherwise its copies are still placed by the translation before, and
/// that one stays in force. A bad answer changes no translation read under the same IMDb id, since
/// dropping one would move the show's files.
async fn refresh(app: &AppState, due: Due, now: u64) -> Result<(), Failure> {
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
    let (read, in_force, problem) = match answer {
        Answer::Bad(problem) if keeps => (was_read, was_in_force, problem),
        answer => {
            let (read, problem) = match answer {
                Answer::Read(read) => (read, None),
                Answer::Bad(problem) => (None, problem),
            };
            let in_force = if read == was_in_force || is_held(app, due.show).await {
                was_in_force
            } else {
                read.clone()
            };
            (read, in_force, problem)
        }
    };
    let row = NumberingRow {
        imdb_id: due.imdb_id,
        fetched_at: now,
        read,
        in_force,
        problem,
    };
    let imdb_id = row.imdb_id.clone();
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
    Ok(())
}

/// Whether a counting record holds the show now. The records are read again here, since a torrent
/// can have been recorded while the show was read. When they cannot be read, it counts as held.
async fn is_held(app: &AppState, show: u64) -> bool {
    match app.store.try_all_torrents().await {
        Ok(records) => records
            .iter()
            .any(|(_, record)| record.counts() && record.holds(MediaKind::Series, show)),
        Err(e) => {
            debug!("renumber: the records could not be read ({e}); TMDB id {show} counts as held");
            true
        }
    }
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

    /// A listed show with no copy has nothing placed by the old numbers. A torrent that is only
    /// shown holds nothing, and neither does a film with the show's number.
    #[tokio::test]
    async fn a_show_nothing_holds_takes_its_numbering_at_once() {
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
        assert_eq!(
            rig.row(MONEY_HEIST).await,
            Some(money_heist_row(Some(money_heist())))
        );
        let in_force = rig.app.store.numberings();
        assert_eq!(in_force.of(MONEY_HEIST), Some(&money_heist()));
        assert_eq!(in_force.by_imdb("tt6468322"), Some(&money_heist()));
    }

    /// A torrent recorded while the show is being read was placed by the old numbers too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_that_comes_during_the_read_is_waited_for() {
        let mut rig = Rig::new(money_heist_at_cinemeta("tt6468322"), Vec::new()).await;
        rig.list(MONEY_HEIST, "tt6468322").await;
        let routes = money_heist_at_tmdb();
        let store = rig.app.store.clone();
        let tmdb = crate::test_loopback::serve_fn(move |request| {
            let target = request.split(' ').nth(1).unwrap();
            if target == season_target(MONEY_HEIST, 3) {
                let put = store.put_torrent("h1".into(), holding(MONEY_HEIST));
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
    /// new one does not keep it. A held show's copies are still placed by what is in force.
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
                    in_force: held.then(|| split_after(1)),
                    problem,
                    ..alike_row(&imdb(7), T + 1)
                };
                assert_eq!(rig.row(7).await, Some(now), "{held} {problem:?}");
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
        assert_eq!(
            rig.row(MONEY_HEIST).await,
            Some(money_heist_row(Some(money_heist())))
        );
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
        assert_eq!((row.imdb_id, row.fetched_at), (imdb(7), T + 2));
        assert_eq!(
            rig.app.store.numberings().of(7).unwrap().asked_as((1, 3)),
            (2, 1)
        );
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
        rig.app.store.fail_torrent_reads_after(1);
        assert_eq!(rig.run(T).await, 1);
        let row = rig.row(7).await.unwrap();
        assert!(row.read.is_some());
        assert_eq!(row.in_force, None, "the second read of the records failed");
    }
}
