use crate::config::QualityPrefs;
use crate::corrections::Correction;
use crate::error::AppError;
use crate::keeping::TitleKey;
use crate::points::{AKind, Points};
use crate::probe::{self, ProbeError, Probed, Track, Verify};
use crate::provider::{DebridProvider, FileLocator};
use crate::rd_client::TorrentInfo;
use crate::release::{self, ReleaseInfo};
use crate::scraper::{MediaKind, Scraper};
use crate::short_hash;
use crate::store::{AcquireRequest, OwnedStatus, Store};
use crate::torrents::{listed_file, Files, Origin, TitleCopy, TorrentRecord};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::numbering::{Ep, Numbering, Reading};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireOutcome {
    /// A torrent the library holds holds the title, whatever it was fetched for (rule 32), supplies
    /// the request (for a show, the requested episode, or coverage not yet known) and is present on
    /// the provider, so nothing was added. It may itself still be `Pending` (`observe` settles it).
    /// Presence is checked against the provider listing; when that listing can't be fetched, a
    /// torrent that supplies the request is assumed present. So is a `Pending` one added no more
    /// than `ACQUIRE_DEAD_TIMEOUT_SECS` ago, and one recorded by another stager while this acquire
    /// ran: the listing may not show either yet.
    Acquired(String),
    /// This candidate was added and recorded `Pending`; `observe` resolves it (title check, probe)
    /// once its files appear.
    Pending(String),
    /// No non-blacklisted candidate the filters let through could be added: none scraped or
    /// all filtered/blacklisted, every remaining candidate already in the account (rule 37) or, for
    /// a film, a release of several films none of whose files is named after it, the
    /// `MAX_ACQUIRE_ATTEMPTS` add attempts all spent, or the request names no episode for a show.
    NoAcceptableRelease,
    /// Retry later: the scraper or the provider listing was unreachable, the staging intent could
    /// not be written or another stager holds it (nothing was added), or an added candidate couldn't
    /// be recorded (the add was deleted again, or left for the staging sweep when that delete
    /// failed).
    TemporarilyUnavailable,
    /// Retry later, and add nothing else for now: the provider is busy (an add TorBox queued at the
    /// account's active-download limit, whose queued entry the client deleted, or a 429 that
    /// outlasted the client's retries). Any other title's add would fare no better, so the
    /// reconciler and the episode monitor stop acquiring for the rest of their run.
    ProviderBusy,
}

/// An outcome as a log line shows it: its `Debug` form, with the release it names cut to the first
/// eight characters of its hash.
impl std::fmt::Display for AcquireOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireOutcome::Acquired(hash) => write!(f, "Acquired({})", short_hash(hash)),
            AcquireOutcome::Pending(hash) => write!(f, "Pending({})", short_hash(hash)),
            other => write!(f, "{other:?}"),
        }
    }
}

/// How [`AcquisitionEngine::add_release`] ended.
#[derive(Debug)]
pub(crate) enum Added {
    /// Added and recorded `Pending`, for `observe` to check and settle.
    Pending,
    /// The staging intent could not be claimed (another stager holds it, or the write failed), so
    /// nothing was added.
    NotClaimed,
    /// The hash was recorded since the caller looked, so nothing was added.
    OwnedMeanwhile,
    /// The add failed, so nothing was added; `busy` when the provider is busy (TorBox queued the
    /// add at the account's active-download limit, or a 429 outlasted the client's retries), and
    /// `status` the provider's answer when it gave one.
    Failed {
        busy: bool,
        status: Option<reqwest::StatusCode>,
    },
    /// Added, but its record could not be written: the add was deleted again, or left for the
    /// staging sweep when that delete failed. Or the hash was recorded while it was added, and the
    /// torrent was left to that record.
    NotRecorded,
}

/// Why [`AcquisitionEngine::claim_and_add`] added nothing: [`Added`]'s cases, with the record
/// written since the caller looked.
#[derive(Debug)]
enum NotAdded {
    NotClaimed,
    OwnedMeanwhile(Box<TorrentRecord>),
    Failed {
        busy: bool,
        status: Option<reqwest::StatusCode>,
    },
}

impl From<NotAdded> for Added {
    fn from(not_added: NotAdded) -> Added {
        match not_added {
            NotAdded::NotClaimed => Added::NotClaimed,
            NotAdded::OwnedMeanwhile(_) => Added::OwnedMeanwhile,
            NotAdded::Failed { busy, status } => Added::Failed { busy, status },
        }
    }
}

/// What a fetch saw of the record of the hash it adds before it claimed the staging intent, which
/// [`AcquisitionEngine::claim_and_add`] checks again once the claim is held.
enum Seen<'a> {
    /// No record: any record written since, one that is only shown included, blocks the add.
    Nothing,
    /// This record of a torrent of the title no longer in the account, which the fetch writes
    /// again: one that differs now was written since.
    Lapsed(&'a TorrentRecord),
}

/// A release [`AcquisitionEngine::claim_and_add`] added: its torrent id, its file list when the
/// debrid service could list it at once, and whether it re-added the lapsed copy the caller saw,
/// whose record it writes again. The torrent of such an add may be one the account still holds.
struct Adding {
    torrent_id: String,
    info: Option<TorrentInfo>,
    replace: bool,
}

/// The verdict of a [`TitleValidator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleCheck {
    /// The file is the requested title (and, for a show, declares the requested episode).
    Match,
    /// The file is something else.
    Mismatch,
    /// No verdict: TMDB could not be reached (an outage past the client's retry budget, or a
    /// rejected API key). The caller must not reject the release on it; check again later.
    Unavailable,
}

/// A title's TMDB languages: what `AUDIO_LANGUAGE=original` resolves against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleLanguages {
    pub original_language: Option<String>,
    pub spoken_languages: Vec<String>,
}

/// Validates an acquired file genuinely matches the requested title: [`TmdbTitleValidator`]
/// identifies `identification::identification_name`'s pick (the file name, else the nearest titled
/// folder, else the torrent name) with `identification::identify_name_with_show_hint`.
#[async_trait]
pub trait TitleValidator: Send + Sync {
    /// `file_path` is the file's path in its torrent, or just its name, and `torrent_name` the
    /// torrent's name (empty when unknown). The title is identified from the file name, or, when that
    /// names no title (`E09 - Title.mkv`, `S01E05.mkv`, `05.mkv`), from the nearest directory that
    /// does, else the torrent name (`identification::identification_name`). The episode is read
    /// from the file itself: its code, or for a file with none the number it names, in the season a
    /// directory may give.
    async fn validate(
        &self,
        file_path: &str,
        torrent_name: &str,
        expected_tmdb_id: u64,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> TitleCheck;

    /// The title's TMDB original + spoken languages, or `None` when they can't be fetched. Used to
    /// complete a stored request recorded without them (an account-mirror record) before
    /// `observe` re-acquires from it. The default knows none.
    async fn title_languages(&self, _tmdb_id: u64, _kind: MediaKind) -> Option<TitleLanguages> {
        None
    }
}

/// Probes a cached file's tracks and video (seam over `probe::probe_tracks` for testability).
#[async_trait]
pub trait Prober: Send + Sync {
    async fn probe(&self, cdn_url: &str) -> Result<Probed, ProbeError>;
}

pub struct HttpProber {
    pub http: reqwest::Client,
}

#[async_trait]
impl Prober for HttpProber {
    async fn probe(&self, cdn_url: &str) -> Result<Probed, ProbeError> {
        probe::probe_tracks(&self.http, cdn_url).await
    }
}

pub struct TmdbTitleValidator {
    pub tmdb: Arc<crate::tmdb_client::TmdbClient>,
}

#[async_trait]
impl TitleValidator for TmdbTitleValidator {
    async fn validate(
        &self,
        file_path: &str,
        torrent_name: &str,
        expected: u64,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> TitleCheck {
        // Reuse the existing identification logic; confident == resolves to the expected tmdb id.
        // identify_name needs the file(s) for its show-vs-movie heuristic; the selected file
        // (whose name carries any SxxExx pattern) is enough to drive that for a single title, and a
        // show request settles it outright: its file may name the episode by a form the show guess
        // doesn't count (`Some Show Episode 12.mkv`), which would let a same-titled film win.
        let file_name = file_path.rsplit('/').next().unwrap_or(file_path);
        let files = [crate::rd_client::TorrentFile {
            id: 0,
            path: file_name.to_string(),
            bytes: 0,
            selected: 1,
        }];
        let found = crate::identification::identify_name_with_show_hint(
            crate::identification::identification_name(file_path, torrent_name),
            &files,
            &self.tmdb,
            kind == MediaKind::Series,
        )
        .await;
        title_check(&found, file_path, expected, kind, season, episode)
    }

    async fn title_languages(&self, tmdb_id: u64, kind: MediaKind) -> Option<TitleLanguages> {
        match self
            .tmdb
            .details(tmdb_id, crate::vfs::MediaType::from(kind))
            .await
        {
            Ok(d) => Some(TitleLanguages {
                original_language: d.original_language,
                spoken_languages: d.spoken_languages,
            }),
            Err(e) => {
                debug!("tmdb {} languages lookup failed: {}", tmdb_id, e);
                None
            }
        }
    }
}

/// The torrent name a title check passes for `info` ([`TitleValidator::validate`]): its `filename`,
/// else its `original_filename`.
pub(crate) fn torrent_name_of(info: &TorrentInfo) -> &str {
    if info.filename.is_empty() {
        &info.original_filename
    } else {
        &info.filename
    }
}

/// [`TmdbTitleValidator`]'s verdict for the identification `found` of the file at `file_path` (a
/// path in its torrent, or just a file name). A failed TMDB search, matched or not, is
/// `Unavailable`, never a `Mismatch`, so an outage can't get a correct release blacklisted. The
/// identification must carry the requested media type as well as the id: TMDB's movie and TV id
/// spaces overlap, so movie 42 and show 42 are unrelated titles.
fn title_check(
    found: &crate::identification::Identification,
    file_path: &str,
    expected: u64,
    kind: MediaKind,
    season: Option<u32>,
    episode: Option<u32>,
) -> TitleCheck {
    use crate::identification::Identification;
    let m = match found {
        Identification::Identified(m) => m,
        Identification::NoMatch => return TitleCheck::Mismatch,
        Identification::Unavailable => return TitleCheck::Unavailable,
    };
    if m.external_id.as_deref() != Some(format!("tmdb:{}", expected).as_str())
        || m.media_type != crate::vfs::MediaType::from(kind)
    {
        return TitleCheck::Mismatch;
    }
    // A show's file must declare the requested episode — a multi-episode file (e.g. `S01E01E02`)
    // requested for its second episode included, as must a file with no episode code that names it
    // by an episode word or an absolute number (`vfs::codeless_episode`).
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    let episode_ok = kind != MediaKind::Series
        || matches!(
            (season, episode),
            (Some(s), Some(e)) if crate::vfs::parse_se_all(name).contains(&(s, e))
                || crate::vfs::codeless_episode(file_path) == Some((s, e))
        );
    if episode_ok {
        TitleCheck::Match
    } else {
        TitleCheck::Mismatch
    }
}

use crate::now_unix_secs as now_secs;

/// One-line summary of a ranked candidate for debug logs (short hash + the ranking-relevant
/// signals). Contains no token/URL — safe to log.
fn release_summary(r: &ReleaseInfo) -> String {
    let short = short_hash(&r.info_hash);
    format!(
        "{short}({} {} {:?} s={})",
        if r.cached { "cached" } else { "uncached" },
        r.resolution
            .map(|p| format!("{p}p"))
            .unwrap_or_else(|| "?".into()),
        r.source,
        r.seeders
            .map(|s| s.to_string())
            .unwrap_or_else(|| "?".into()),
    )
}

/// What an upgrade found a release for, within its title.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum FoundFor {
    Film,
    /// The single of this episode.
    Episode((u32, u32)),
    /// The pack that replaces the pack of this lowercased hash whole.
    PackInPlaceOf(String),
    /// The pack that gathers this season.
    Season(u32),
}

/// The title, what the release was found for, and its lowercased hash
/// ([`AcquisitionEngine::note_undone_upgrade`]).
type UndoneKey = (TitleKey, FoundFor, String);

/// What one scrape for a request found: how many candidates it returned, those left after the
/// title's blacklist and the filters, best first, and the lowercased hashes of those whose search
/// result shows a torrent of several films ([`release::search_result_shows_a_set`]).
struct Scraped {
    found: usize,
    ranked: Vec<ReleaseInfo>,
    shown_sets: HashSet<String>,
}

/// Why [`AcquisitionEngine::rank_candidates`] has no candidates to give: the corrections table, the
/// turned-away releases or the readings could not be read, so no search was made, or the search
/// failed. A
/// single row that does not decode fails only its own release, which the ranking leaves out.
#[derive(Debug, thiserror::Error)]
pub enum RankError {
    #[error("the corrections could not be read ({0})")]
    Corrections(AppError),
    #[error("the turned-away releases could not be read ({0})")]
    TurnedAway(AppError),
    #[error("what DMM read from the releases before could not be read ({0})")]
    Readings(AppError),
    #[error("{0}")]
    Search(AppError),
}

/// The episodes a request asks for: the one it names, or none for a film or a request that names
/// none.
fn wanted_episodes(req: &AcquireRequest) -> Vec<(u32, u32)> {
    match (req.season, req.episode) {
        (Some(s), Some(e)) => vec![(s, e)],
        _ => Vec::new(),
    }
}

/// What `acquire` answers when it has no ranking to try for `req`, with the reason logged at warn:
/// a table it ranks by could not be read, so no search was made, or the search failed.
fn not_ranked(req: &AcquireRequest, e: RankError) -> AcquireOutcome {
    match e {
        RankError::Corrections(e) => warn!(
            "acquire: tmdb {} — the corrections table could not be read ({e}); no title is searched for until it can be",
            req.tmdb_id
        ),
        RankError::TurnedAway(e) => warn!(
            "acquire: tmdb {} — the turned-away releases could not be read ({e}); no title is searched for until they can be",
            req.tmdb_id
        ),
        RankError::Readings(e) => warn!(
            "acquire: tmdb {} — what was read from the releases before could not be read ({e}); no title is searched for until it can be",
            req.tmdb_id
        ),
        RankError::Search(e) => warn!("scrape failed for {}: {}", req.imdb_id, e),
    }
    AcquireOutcome::TemporarilyUnavailable
}

pub struct AcquisitionEngine {
    provider: Arc<dyn DebridProvider>,
    scraper: Arc<dyn Scraper>,
    validator: Arc<dyn TitleValidator>,
    prober: Arc<dyn Prober>,
    store: Store,
    /// The running configuration. [`AcquisitionEngine::acquire`], [`AcquisitionEngine::observe`]
    /// and [`AcquisitionEngine::rank_candidates`] each read it once, when they start: the quality
    /// prefs, `MAX_ACQUIRE_ATTEMPTS`, `STALL_TIMEOUT_SECS` and `ACQUIRE_DEAD_TIMEOUT_SECS` (how
    /// long an optimistically-added torrent may stay Pending without resolving its file list, or
    /// seeding, before `observe` reaps it as dead and re-scrapes).
    config: crate::config::ConfigHandle,
    /// lowercased hash -> the download progress, in percent, the last scan saw for a copy, `Pending`
    /// or settled, still downloading at the provider, for a title's page
    /// ([`Self::download_progress`]).
    /// `observe` writes it as soon as it has the copy's listing entry, and drops it as soon as it
    /// sees the copy is no longer downloading. In memory only, and never held across an await.
    downloading: std::sync::Mutex<HashMap<String, f64>>,
    /// The torrents the last listing the scan noted showed unfinished, and since when each has
    /// been stuck ([`Self::unfinished`]). `observe` replaces a copy stuck for `STALL_TIMEOUT_SECS`.
    unfinished: Arc<crate::unfinished::Unfinished>,
    /// hash -> deferred-probe state (count + last-probe time): bounds the initial fast re-probe
    /// burst then backs off. A transient-deferring probe is never accepted unverified.
    verify_attempts: Arc<Mutex<HashMap<String, DeferState>>>,
    /// hash -> consecutive title-validation mismatches. A TMDB outage, or any failed search, comes
    /// back `TitleCheck::Unavailable` and counts no strike; a `Mismatch` still needs two CONSECUTIVE
    /// results (≥2 scan ticks apart) before the release is rejected as WrongTitle, so a one-tick
    /// mismatch glitch (an identification that briefly resolves to another title, e.g. while TMDB's
    /// search results shift) rides out. A genuine mismatch is rejected one tick later. In-memory
    /// (best-effort).
    validate_fails: Arc<Mutex<HashMap<String, u32>>>,
    /// torrent_id -> when `get_torrent_info` FIRST started failing consecutively for a listed Pending
    /// torrent. Every other Pending arm in `observe` has a `dead_timeout` escape; the info-fetch arm
    /// keys its escape off how long info has been CONSECUTIVELY unfetchable (reset on any successful
    /// fetch) rather than the torrent's `added_at` age — so a single transient blip on a long, healthy
    /// download can't reap a good release, while a genuinely stuck listed torrent (present but its info
    /// endpoint persistently errors) is still reaped + re-scraped instead of stranding Pending forever.
    /// In-memory (best-effort), pruned to live listing ids each tick.
    info_fail_since: Arc<Mutex<HashMap<String, Instant>>>,
    /// When a link to each torrent listed as lost was last asked for ([`Self::has_no_link`]), by id.
    lost_asked_at: Arc<Mutex<HashMap<String, Instant>>>,
    /// Whether the last listing showed too many torrents lost ([`Self::too_many_lost`]).
    many_lost: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the engine may start a fetch (see [`Self::set_fetching_enabled`]). On by default.
    fetching_enabled: std::sync::atomic::AtomicBool,
    /// The lowercased hashes whose file lists showed a torrent of several films (rule 35): a fetch
    /// for a film tries them only once no single-film release is left ([`Self::is_known_set`]). A
    /// hash holds the same files in any account, so a switch of account keeps them. In memory
    /// only, for the life of the process, and never held across an await.
    known_sets: std::sync::Mutex<HashSet<String>>,
    /// `(lowercased hash, film's TMDB id)` of every set whose file list names no file after that
    /// film (`placing::fetch_target`), so a fetch for the film never adds it again. In memory, like
    /// `known_sets`, and not on the title's blacklist: a hash blacklisted for any title counts for
    /// nothing in the account mirror, and the set may well be added by hand for its other films.
    sets_lacking_films: std::sync::Mutex<HashSet<(String, u64)>>,
    /// The releases an upgrade dropped before its swap because dedup would have deleted them again,
    /// and the packs that would have gathered too few episodes ([`Self::upgrade_was_undone`]). In
    /// memory, like `known_sets`, and not on the title's blacklist: nothing is wrong with the
    /// release, and a title with no copy left may take it.
    /// With each the points it was judged by, since a change of them may change the answer, and
    /// when that was: it holds for a week, as what the upgrade pass remembers of other releases does
    /// (ruling 78 of the points plan). Older ones are dropped at each note.
    undone_upgrades: std::sync::Mutex<HashMap<UndoneKey, (Points, u64)>>,
    /// What the file of each release is that an upgrade dropped because it was not worth the swap,
    /// by the title and the release's lowercased hash ([`Self::found_to_be`]). In memory, like
    /// `known_sets`.
    found_to_be: std::sync::Mutex<HashMap<(TitleKey, String), crate::languages::FoundFile>>,
    /// The releases fetched for a title and deleted because their file is of a kind an admin ruled
    /// out ([`Self::ruled_out_as_read`]), each by the title and its lowercased hash. A search ranks
    /// them by their stored reading from then on, so none should be fetched again; one that is,
    /// since its reading does not fit what the search says of it, is kept this time. In memory,
    /// like `known_sets`.
    dropped_for_their_kind: std::sync::Mutex<HashSet<(TitleKey, String)>>,
    /// Wakes the reconcile job and the episode monitor (`scheduler::periodic_or_nudged`), which
    /// `AppState::reconcile_nudge` shares ([`Self::reconcile_nudge`]).
    reconcile_nudge: tokio::sync::watch::Sender<u64>,
    /// Wakes the pick job (`picking::run_once`), which `AppState::pick_nudge` shares
    /// ([`Self::pick_nudge`]): `observe` sends it once a pick it checked has passed.
    pick_nudge: tokio::sync::watch::Sender<u64>,
    /// Test only: run once right after [`Self::fail_and_reacquire`] forgets a reaped record, so a
    /// test can land another job's store write at that point (see [`Self::run_after_forget`]).
    #[cfg(test)]
    after_forget: std::sync::Mutex<Option<futures_util::future::BoxFuture<'static, ()>>>,
}

/// What [`AcquisitionEngine::leaving_verdict`] found of a reaped copy's title. Only the first two
/// let the copy be replaced.
enum LeavingVerdict {
    /// The title has no leaving time.
    NotLeaving,
    /// Its leaving time could not be read, but a user lists it.
    Listed(AppError),
    /// The title has a leaving time.
    Leaving,
    /// Its leaving time could not be read, and no user lists it.
    MayBeLeaving(AppError),
    /// Neither its leaving time nor the lists could be read.
    Unknown { leaving: AppError, lists: AppError },
}

/// Whether `rec`, the record of a torrent that holds the requested title, already supplies `req`, as
/// far as the record tells. A film's copy always does. For an episode, the torrent does when an
/// episode file of it is placed on the requested episode (while its files are unread, when the
/// episode is the one it was fetched for), or when no file of it is placed on an episode of the
/// show (rule 42): its files sit beside the show, or are unread with no episode known. Such a
/// torrent's coverage is unknown and assumed, as the tree still shows its files, and fetching a
/// single for every episode would duplicate them all. A `Pending` torrent is placed only once it is
/// complete, so its record names just the episode it was fetched for; whether it holds another is
/// [`supplies_as_listed`]'s question. A torrent that lost its episodes of the show
/// ([`TorrentRecord::lost_its_episodes`]) supplies none: its files name episodes TMDB does not
/// list, so its coverage is known, and the show's episodes are fetched.
fn supplies_request(rec: &TorrentRecord, req: &AcquireRequest) -> bool {
    match (req.kind, req.season, req.episode) {
        (MediaKind::Series, Some(s), Some(e)) => {
            let episodes = rec.episodes_of(req.tmdb_id);
            (episodes.is_empty() && !rec.lost_its_episodes(req.tmdb_id))
                || episodes.contains(&(s, e))
        }
        _ => true,
    }
}

/// Whether `rec`, the record of a torrent the release search returned for `req`, supplies it: as
/// [`supplies_request`] answers, or when it is still `Pending`, since the search listing an
/// in-flight torrent for this episode says it holds it too (a pack fetched for an earlier one).
fn supplies_as_listed(rec: &TorrentRecord, req: &AcquireRequest) -> bool {
    rec.status == OwnedStatus::Pending || supplies_request(rec, req)
}

/// Whether a copy of `status` recorded at `added_at` is an acquisition still in flight at `now`:
/// `Pending` and added no more than `dead_timeout` ago. The provider listing may not show its
/// torrent yet (TorBox lags an add by tens of seconds), so an unlisted one is not lapsed: `observe`
/// reaps an absent `Pending` record only once it is older, and `tasks::plan_episode_actions` counts
/// a `Pending` record as covering its episode whether listed or not.
fn in_flight(status: OwnedStatus, added_at: u64, now: u64, dead_timeout: Duration) -> bool {
    status == OwnedStatus::Pending && now.saturating_sub(added_at) <= dead_timeout.as_secs()
}

/// The request `observe` checks the torrent of `rec` against, and fetches again when it removes
/// it, with whether the record holds that title. It is the title the torrent was fetched for, with
/// the season and episode `fetched_for` names (rule 6), whatever the record's origin, since an item
/// an earlier build stored for a move brings over a pack added directly with the episode to check
/// it by; it never falls back to another title. While the record holds the title the request is
/// built from it as the record holds it. When the record no longer holds it (the scan placed the
/// files of a torrent still being checked, and none on that title, since the file the fetch checks
/// was missing), the request names the title by kind, id, season and episode alone, with no IMDB id
/// to search by. A record that names nothing it was fetched for is checked against its first title,
/// unless `observe` checks a torrent a move brought over by another ([`listed_copy`]). `None` for a
/// record that does not count, and for one that names nothing it was fetched for and holds no
/// title.
fn checked_request(rec: &TorrentRecord) -> Option<(AcquireRequest, bool)> {
    if !rec.counts() {
        return None;
    }
    let Some(fetched_for) = rec.fetched_for else {
        let title = rec.titles.first()?;
        return rec
            .copy_of(title.kind, title.tmdb_id)
            .map(|copy| (copy.request, true));
    };
    if let Some(copy) = rec.copy_of(fetched_for.kind, fetched_for.tmdb_id) {
        return Some((copy.request, true));
    }
    let not_held = AcquireRequest {
        imdb_id: String::new(),
        tmdb_id: fetched_for.tmdb_id,
        kind: fetched_for.kind,
        season: fetched_for.season,
        episode: fetched_for.episode,
        original_language: None,
        spoken_languages: None,
        metadata: crate::vfs::MediaMetadata {
            title: String::new(),
            year: None,
            media_type: crate::vfs::MediaType::from(fetched_for.kind),
            external_id: Some(format!("tmdb:{}", fetched_for.tmdb_id)),
        },
    };
    Some((not_held, false))
}

/// Whether `observe`, when it removes the torrent of `settling`, fetches again at once the title
/// it was checked against: the record holds that title, and DMM fetched the torrent or it is still
/// being checked (a move brings over a torrent added directly, which `observe` checks too). A
/// settled torrent added directly was fetched for no title, and neither was a lapsed one `acquire`
/// added back while it was settled (`re_added_unchecked`), which counts as the settled copy it was.
/// A record that no longer holds the title it was fetched for has nothing to search for it by. For
/// them the woken jobs alone fetch what is listed (rule 38).
fn fetched_again_at_once(settling: &Settling<'_>) -> bool {
    let rec = settling.rec;
    // A pick that fails says so on its request, and nothing is fetched in its place: the admin
    // picks again, and the copy the library holds stays meanwhile.
    settling.pick.is_none()
        && settling.holds_title
        && !re_added_unchecked(rec)
        && (rec.status == OwnedStatus::Pending || rec.origin == Origin::Fetched)
}

/// The content-loss guard of the reap of a dead or stuck torrent: whether the torrent of
/// `settling` is left in place because nothing of it could be searched for again. A torrent
/// fetched again at once needs the IMDB id of the title it is checked for. A settled torrent added
/// directly, fetched again for nothing, is kept only when no title it holds has one. A record that
/// no longer holds the title it was fetched for is never kept for this.
fn kept_for_want_of_an_imdb_id(settling: &Settling<'_>) -> bool {
    let no_id = |id: &str| id.trim().is_empty();
    if fetched_again_at_once(settling) {
        no_id(&settling.req.imdb_id)
    } else {
        settling.holds_title && settling.rec.titles.iter().all(|t| no_id(&t.imdb_id))
    }
}

/// A torrent `observe` settles: its record, the request it is checked against and fetched again
/// for, and whether the record holds that title ([`checked_request`]).
struct Settling<'a> {
    rec: &'a TorrentRecord,
    req: AcquireRequest,
    holds_title: bool,
    /// The pick this torrent is the copy of, while the pick job waits for `observe` to settle it
    /// (state `Fetching`, decision 3 of the releases plan).
    pick: Option<&'a crate::picking::PickRequest>,
    /// The translation of the show checked, read once for the tick: the release's file names are
    /// read in it for the check and for the slots alike ([`read_release`]). `None` for a film and
    /// for a show numbered alike.
    numbering: Option<&'a Numbering>,
}

/// Why `observe` removes a copy.
#[derive(Clone, Copy)]
enum Removal<'a> {
    /// A check failed, or the debrid service gave it up: the hash is blacklisted for this reason.
    Blacklisted(&'a str),
    /// Nothing is wrong with the release, so nothing is written on the blacklist: a set, a release
    /// of a kind an admin ruled out, or a pick turned down. The words say which, for the log.
    SetAside(&'a str),
}

/// The slots a pick's copy fills once its checks passed, each with its file's path: the slot of
/// the film the pick was searched for with `film_path`, or the slots of the episodes `episodes`
/// supplies in the season it was searched in, leaving out each episode the release is turned away
/// for (rule 29 of the releases design), whose slot stays with what serves it.
pub(crate) fn pick_slot_files(
    pick: &crate::picking::PickRequest,
    film_path: &str,
    episodes: &[(u32, u32, String)],
    turned_away: &crate::turned_away::TurnedAway,
) -> Vec<(String, String)> {
    let hash = pick.hash.as_str();
    let tmdb_id = pick.scope.title.tmdb_id;
    match pick.scope.title.kind {
        MediaKind::Movie => {
            if turned_away.refuses(hash, MediaKind::Movie, tmdb_id, &[]) {
                return Vec::new();
            }
            vec![(crate::store::movie_slot(tmdb_id), film_path.to_string())]
        }
        MediaKind::Series => {
            let season = pick.scope.episode.map(|(s, _)| s);
            episodes
                .iter()
                .filter(|(s, _, _)| season.is_none_or(|season| *s == season))
                .filter(|(s, e, _)| {
                    !turned_away.refuses(hash, MediaKind::Series, tmdb_id, &[(*s, *e)])
                })
                .map(|(s, e, path)| (crate::store::episode_slot(tmdb_id, *s, *e), path.clone()))
                .collect()
        }
    }
}

/// What people said of the releases that `observe` reads as it settles a copy: the corrections of
/// the copy's files (rule 16 of the re-match design), and the releases an admin turned away (rule
/// 29 of the releases design). With them the settings the sound of a file is judged by.
#[derive(Clone, Copy)]
struct Said<'a> {
    corrections: &'a [Correction],
    turned_away: &'a crate::turned_away::TurnedAway,
    prefs: &'a QualityPrefs,
}

/// `ACQUIRE_DEAD_TIMEOUT_SECS` from `config`.
fn dead_timeout(config: &crate::config::Config) -> Duration {
    Duration::from_secs(config.acquisition.acquire_dead_timeout_secs)
}

/// A show request that names no single episode (an account-mirror season pack's record). Shows are
/// acquired per episode, so such a request can't be scraped.
pub(crate) fn requests_no_episode(req: &AcquireRequest) -> bool {
    req.kind == MediaKind::Series && (req.season.is_none() || req.episode.is_none())
}

/// The file ids a fetch for `req` selects: for a film, the file it checks alone, which is the file
/// the release's `corrections` place on the film (rule 16 of the re-match design), else
/// [`crate::placing::fetch_target`]'s among the files no correction places ([`named_target`]), the
/// largest video unless the torrent holds several of feature length (rule 34), so on Real-Debrid
/// only the listed film's file is held; for a show,
/// ALL video files (so a season pack downloads fully on providers that don't auto-select, and every
/// episode it holds is placed). `observe` checks that same file, and the addon's file hint plays no
/// part in either, so a hint that points at a sample can't leave the checked file unselected (a
/// broken locator, a stuck `Pending`).
fn select_ids_for(
    info: &TorrentInfo,
    req: &AcquireRequest,
    corrections: &[Correction],
) -> Vec<u32> {
    match req.kind {
        MediaKind::Movie => crate::corrections::checked_file(corrections, info, req)
            .or_else(|| named_target(info, req, corrections, None))
            .map(|f| vec![f.id])
            .unwrap_or_default(),
        MediaKind::Series => info
            .files
            .iter()
            .filter(|f| crate::vfs::is_video_file(&f.path))
            .map(|f| f.id)
            .collect(),
    }
}

/// The file ids an add selects for `record`: each of its read files as `info` lists it
/// ([`listed_file`]), so the debrid service holds the files the record places, as it held them in
/// the account a move brings the torrent from. For a record whose files are unread, or none of
/// whose files `info` lists, the files a fetch for `req` selects ([`select_ids_for`]).
fn select_ids_for_record(
    info: &TorrentInfo,
    record: &TorrentRecord,
    req: &AcquireRequest,
    corrections: &[Correction],
) -> Vec<u32> {
    let mut ids: Vec<u32> = match &record.files {
        Files::Read(files) => files
            .iter()
            .filter_map(|f| listed_file(info, &f.path, f.bytes))
            .map(|f| f.id)
            .collect(),
        Files::Unread { .. } => Vec::new(),
    };
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        select_ids_for(info, req, corrections)
    } else {
        ids
    }
}

/// Whether `observe` settles the `Pending` record `rec` without a check: a lapsed copy added
/// directly that was `Verified` when `acquire` added it back. It was taken in without a check, and
/// the same hash is the same content, so no title check or probe of it may delete it.
fn re_added_unchecked(rec: &TorrentRecord) -> bool {
    rec.status == OwnedStatus::Pending
        && rec.origin == Origin::AddedDirectly
        && rec.re_added == Some(OwnedStatus::Verified)
}

/// What `observe` checks of a torrent a move brought over that DMM did not fetch for a title: a
/// `Pending` record that names nothing it was fetched for, which an account move writes (decision
/// 5, rule 45), and `acquire` when it re-adds a lapsed copy of a torrent added directly.
enum MovedCheck {
    /// The record's file at `path`, of `bytes`, checked as a copy of `req`'s title.
    Copy {
        req: Box<AcquireRequest>,
        path: String,
        bytes: u64,
    },
    /// Nothing to check it by: it is settled unchecked once the debrid service has all of it.
    Unchecked,
    /// A pack whose files are unread and whose record knows no episode it holds: checked by the
    /// first episode the new account's listing names once something is selected, or settled
    /// unchecked when it names none.
    ByListing,
}

/// Decision 5 for `rec`, a `Pending` record that names nothing it was fetched for, whose files are
/// read: the largest copy placed of the first title it holds that is on a list (`listed`), the
/// film's copy, or the largest file placed on the show's episodes (the first of them when several
/// are as large) checked by its first episode; an extra of an episode another file has is not that
/// file ([`TorrentRecord::episode_files_but_extras`]). [`MovedCheck::Unchecked`] when no title it
/// holds is on a list, or that title has no such copy, as for a show whose files all sit beside it
/// (rule 42).
fn listed_copy(rec: &TorrentRecord, listed: &HashSet<TitleKey>) -> MovedCheck {
    let Some(title) = rec
        .titles
        .iter()
        .find(|t| listed.contains(&(crate::vfs::MediaType::from(t.kind), t.tmdb_id)))
    else {
        return MovedCheck::Unchecked;
    };
    let Some(mut req) = rec.request_for(title.kind, title.tmdb_id) else {
        return MovedCheck::Unchecked;
    };
    let copy = match title.kind {
        MediaKind::Movie => rec.film_copy(title.tmdb_id),
        MediaKind::Series => {
            let mut largest: Option<(u32, u32, &crate::torrents::FileRecord)> = None;
            for (season, episode, file) in
                rec.episode_files_but_extras(title.tmdb_id, |_| true, |_| false)
            {
                if largest.is_none_or(|(_, _, l)| file.bytes > l.bytes) {
                    largest = Some((season, episode, file));
                }
            }
            largest.map(|(season, episode, file)| {
                req.season = Some(season);
                req.episode = Some(episode);
                file
            })
        }
    };
    match copy {
        Some(file) => MovedCheck::Copy {
            path: file.path.clone(),
            bytes: file.bytes,
            req: Box::new(req),
        },
        None => MovedCheck::Unchecked,
    }
}

/// The TMDB episode `req` names, which a release fetched for it was searched by: `None` for a film,
/// and for a request that names no single episode.
pub(crate) fn searched_episode(req: &AcquireRequest) -> Option<Ep> {
    (req.kind == MediaKind::Series)
        .then(|| req.season.zip(req.episode))
        .flatten()
}

/// The episodes of the show files of the release `info` as a check reads them, in one numbering
/// for all the files of one title ([`crate::numbering::read`]). Under the show's translation
/// `numbering`, for a release found by a search for the TMDB episode `searched`, it reads every
/// file the tree can show that no correction of `corrections` names, since a corrected file does
/// not choose the release's numbering. Each name group of those files is read apart
/// ([`crate::numbering::read_by_name_group`]), as the placing reads them, so another show's file
/// does not choose the numbering of the show's own. With no translation it
/// reads every selected video file by its name, as checks did before translations.
pub(crate) fn read_release(
    info: &TorrentInfo,
    corrections: &[Correction],
    numbering: Option<&Numbering>,
    searched: Option<Ep>,
) -> Reading {
    if numbering.is_none() {
        let videos: Vec<&crate::rd_client::TorrentFile> = info
            .files
            .iter()
            .filter(|f| f.selected == 1 && crate::vfs::is_video_file(&f.path))
            .collect();
        return crate::numbering::read(info, &videos, None, searched);
    }
    let corrected = crate::corrections::by_listed_path(corrections, info);
    let videos: Vec<&crate::rd_client::TorrentFile> = crate::vfs::emittable_video_files(info)
        .into_iter()
        .filter(|f| !corrected.contains_key(&f.path))
        .collect();
    crate::numbering::read_by_name_group(info, &videos, numbering, searched)
}

/// The season and episode the name of the file at `path` gives for the TMDB episode `checked`, in
/// the release's numbering ([`read_release`]): what the title check looks for in the name, while
/// everything else names the episode by TMDB's number. `checked` itself with no translation, for a
/// film, or for an episode the file is not read as.
pub(crate) fn number_as_named(
    info: &TorrentInfo,
    corrections: &[Correction],
    path: &str,
    checked: (Option<u32>, Option<u32>),
    numbering: Option<&Numbering>,
    searched: Option<Ep>,
) -> (Option<u32>, Option<u32>) {
    match (numbering, checked.0.zip(checked.1)) {
        (Some(_), Some(ep)) => {
            let (season, episode) =
                read_release(info, corrections, numbering, searched).as_written(path, ep);
            (Some(season), Some(episode))
        }
        _ => checked,
    }
}

/// The file of `info` that supplies the episode a show request names, in the release's numbering
/// under the show's translation `numbering` ([`read_release`]): the first selected video file
/// carrying its code, else a code-less file naming it.
pub(crate) fn requested_episode_file(
    info: &TorrentInfo,
    req: &AcquireRequest,
    numbering: Option<&Numbering>,
) -> Option<(u32, u32, String)> {
    read_release(info, &[], numbering, searched_episode(req))
        .episode_files()
        .into_iter()
        .find(|(s, e, _)| Some(*s) == req.season && Some(*e) == req.episode)
}

/// The file of `info` a fetch for `req` checks by its name ([`crate::placing::fetch_target`]),
/// among the listed files no correction of the release places: a file a person said is something
/// else is never taken for the request by its name (rule 16 of the re-match design). Called once
/// [`crate::corrections::checked_file`] has found no file the corrections place on the request.
/// `numbering` is the show's translation, and `None` for a film.
pub(crate) fn named_target<'a>(
    info: &'a TorrentInfo,
    req: &AcquireRequest,
    corrections: &[Correction],
    numbering: Option<&Numbering>,
) -> Option<&'a crate::rd_client::TorrentFile> {
    if corrections.is_empty() {
        return crate::placing::fetch_target(info, req, numbering);
    }
    let corrected = crate::corrections::by_listed_path(corrections, info);
    let uncorrected = TorrentInfo {
        files: info
            .files
            .iter()
            .filter(|f| !corrected.contains_key(&f.path))
            .cloned()
            .collect(),
        ..info.clone()
    };
    let path = crate::placing::fetch_target(&uncorrected, req, numbering)?
        .path
        .clone();
    info.files.iter().find(|f| f.path == path)
}

/// The selected files of `info` that supply the show `tmdb_id`'s episodes, in listing order: a file
/// a release's `corrections` place gives the episodes of the show its correction names, and nothing
/// when it names none (rule 16 of the re-match design); any other file the episodes its name gives
/// in the release's numbering, under the show's translation `numbering` for a release found by a
/// search for `searched` ([`read_release`]).
pub(crate) fn episode_files_as_corrected(
    info: &TorrentInfo,
    corrections: &[Correction],
    tmdb_id: u64,
    numbering: Option<&Numbering>,
    searched: Option<Ep>,
) -> Vec<(u32, u32, String)> {
    let named = read_release(info, corrections, numbering, searched).episode_files();
    if corrections.is_empty() {
        return named;
    }
    let corrected = crate::corrections::by_listed_path(corrections, info);
    let mut out = Vec::new();
    for f in info
        .files
        .iter()
        .filter(|f| f.selected == 1 && crate::vfs::is_video_file(&f.path))
    {
        match corrected.get(&f.path).map(|c| &c.to) {
            Some(crate::torrents::Placement::Episodes {
                tmdb_id: id,
                episodes,
            }) if *id == tmdb_id => {
                out.extend(episodes.iter().map(|&(s, e)| (s, e, f.path.clone())));
            }
            Some(_) => {}
            None => out.extend(named.iter().filter(|(_, _, p)| *p == f.path).cloned()),
        }
    }
    out
}

/// How many torrents may lose their files at the debrid service before a larger share than a tenth
/// of the account counts as a fault of the service ([`AcquisitionEngine::too_many_lost`]).
const MANY_LOST: usize = 5;

/// How long after a link to a lost torrent was asked for it is asked for again.
const LOST_ASKED_EVERY: Duration = Duration::from_secs(3600);

/// The size floor of a feature-length video: smaller ones are samples / extras / featurettes.
/// `pub(crate)` so every movie-pack / collection check counts features against the same floor.
pub(crate) const FEATURE_MIN_BYTES: u64 = 700_000_000;

/// Count feature-sized video files ([`FEATURE_MIN_BYTES`]). A real single-movie release has exactly
/// one; more than one signals a multi-movie pack.
/// `pub(crate)` so the upgrade engine can apply the same movie-pack guard when staging.
pub(crate) fn count_feature_videos(info: &TorrentInfo) -> usize {
    info.files
        .iter()
        .filter(|f| crate::vfs::is_video_file(&f.path) && f.bytes >= FEATURE_MIN_BYTES)
        .count()
}

/// Build a FileLocator for `path` within `info` (`vfs::locator_for_selected`), or, when no
/// selected file is at `path`, one with `file_id` 0 and no link.
/// `pub` so integration tests can resolve a real file's CDN URL through the exact engine logic.
pub fn locator_for(info: &TorrentInfo, hash: &str, path: &str) -> FileLocator {
    crate::vfs::locator_for_selected(info, hash, path).unwrap_or_else(|| FileLocator {
        hash: hash.to_string(),
        torrent_id: info.id.clone(),
        file_id: 0,
        file_path: path.to_string(),
        link: None,
    })
}

/// The size of the file `info` lists at `path`, 0 when it lists none there.
fn listed_bytes(info: &TorrentInfo, path: &str) -> u64 {
    info.files
        .iter()
        .find(|f| f.path == path)
        .map_or(0, |f| f.bytes)
}

/// The verdict of probing a cached file's tracks against the language requirement.
/// `pub` so the upgrade/consolidation engine can apply the same probe gate as acquisition.
pub enum VerifyResult {
    Pass,
    Accept,
    Reject(&'static str),
    /// No verdict: the file did not resolve, or its read failed. `of_the_release` is false when the
    /// answer spoke of the account or the line alone, and so says nothing against the release.
    Defer {
        of_the_release: bool,
    },
}

/// What a read of a library file's tracks and video gave ([`AcquisitionEngine::read_tracks`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TrackRead {
    /// The tracks and the video, now stored as the file's reading.
    Read(Probed),
    /// No track could be parsed from what came back. Nothing is stored for it, since one failed
    /// request, or an error page sent as a file, looks the same.
    Unparsed,
    /// Nothing about the file: its address did not resolve, the read was cut short, or what was
    /// read could not be stored.
    NoAnswer,
    /// The debrid service or its CDN is throttling: the account as a whole, or this file alone.
    Busy,
}

/// Whether a failed resolve says the debrid service is throttling (a 429 that outlasted the
/// client's retries).
fn says_busy(e: &AppError) -> bool {
    match e {
        AppError::RateLimited => true,
        AppError::Http(e) => crate::provider::is_provider_busy(e),
        _ => false,
    }
}

/// Whether a failed resolve can say anything of the release
/// ([`crate::provider::speaks_of_the_release`]). The clients give a lost connection and a 402 as
/// [`AppError::Unavailable`], as they do a 404 or a 5xx, so those two count as if they could.
fn resolve_speaks_of_the_release(e: &AppError) -> bool {
    match e {
        AppError::RateLimited => false,
        AppError::Http(e) => crate::provider::speaks_of_the_release(e.status()),
        _ => true,
    }
}

/// The verdict a check of a file with these `tracks` gives for `langreq`, whether they were read
/// just now or stored from an earlier read.
pub(crate) fn verdict_on(tracks: &[Track], langreq: &probe::LangReq) -> VerifyResult {
    match probe::verify(tracks, langreq) {
        Verify::Pass => VerifyResult::Pass,
        Verify::FailAudio => VerifyResult::Reject("BadAudio"),
        Verify::FailSubtitle => VerifyResult::Reject("BadSubtitle"),
        Verify::Inconclusive => VerifyResult::Accept,
    }
}

/// The languages a file is checked for: those `prefs` want, for the title `req` names.
pub(crate) fn lang_req(prefs: &QualityPrefs, req: &AcquireRequest) -> probe::LangReq {
    probe::LangReq {
        audio: prefs.audio.clone(),
        subtitle: prefs.subtitle.clone(),
        original_language: req.original_language.clone(),
        spoken_languages: req.spoken_languages.clone().unwrap_or_default(),
    }
}

/// Whether a check of a file for `req` checks no audio language at all: under
/// `AUDIO_LANGUAGE=original`, with the title's languages never fetched and no original language
/// recorded, the wanted set is empty and `probe::verify` skips the audio check, so its `Pass`
/// proves nothing about the audio.
pub(crate) fn audio_unchecked(prefs: &QualityPrefs, req: &AcquireRequest) -> bool {
    prefs.audio == crate::config::AudioReq::Original
        && req.spoken_languages.is_none()
        && crate::config::original_audio_languages(req.original_language.as_deref(), &[]).is_empty()
}

/// Number of consecutive deferred (transient-CDN) probes for a downloaded-but-Pending torrent
/// before `observe` stops re-probing it every scan tick and switches to the `VERIFY_BACKOFF`
/// cadence. The release is NEVER accepted unverified — accepting could freeze a wrong-language
/// release into the library; see the `VerifyResult::Defer` arm in `observe`.
const MAX_VERIFY_ATTEMPTS: u32 = 5;

/// Back-off between deferred re-probes once the initial fast burst (`MAX_VERIFY_ATTEMPTS`) is
/// spent, so a momentarily-unprobeable torrent isn't re-fetched (4 MB CDN read) every scan tick.
const VERIFY_BACKOFF: Duration = Duration::from_secs(3600);

/// Hard ceiling (anchored on the persisted `added_at`) on how long a downloaded-but-unprobeable
/// torrent may stay Pending before `observe` treats it as effectively broken and replaces it
/// (blacklist + re-acquire). Long enough to ride out an extended provider/CDN outage without
/// churning good releases, short enough that a genuinely-dead release is eventually swapped out.
/// It is only ever applied to a probe that has just deferred again, so a release is never replaced
/// on the strength of an old probe.
const VERIFY_DEADLINE_SECS: u64 = 24 * 3600;

/// How long a release must itself have been deferring before the verify deadline may replace it.
/// `added_at` is when the torrent was ADDED, so an uncached release that took more than
/// `VERIFY_DEADLINE_SECS` to download would otherwise be replaced after its first
/// `MAX_VERIFY_ATTEMPTS` re-probes (a few minutes of CDN trouble) — a day's download thrown away.
/// With the hourly back-off, the floor buys it at least one back-off re-probe after the fast burst;
/// it is replaced by the first re-probe that still defers once the floor has passed (about two
/// hours after its first deferral). In-memory like the rest of `DeferState`, so a restart starts
/// the floor (and the burst) over.
const VERIFY_DEADLINE_MIN_DEFER: Duration = Duration::from_secs(2 * 3600);

/// Per-hash deferred-probe state for transient (CDN-unavailable) probes: how many times we've
/// probed-and-deferred (to bound the fast burst), when we last probed (to back off afterwards) and
/// when it first deferred (for `VERIFY_DEADLINE_MIN_DEFER`), both in epoch seconds. In-memory only —
/// reset on restart; the hard deadline is anchored on the persisted `added_at`.
#[derive(Clone, Copy)]
struct DeferState {
    attempts: u32,
    last_probe_at: u64,
    first_defer_at: u64,
}

impl AcquisitionEngine {
    pub fn new(
        provider: Arc<dyn DebridProvider>,
        scraper: Arc<dyn Scraper>,
        validator: Arc<dyn TitleValidator>,
        prober: Arc<dyn Prober>,
        store: Store,
        config: crate::config::ConfigHandle,
    ) -> Self {
        Self {
            provider,
            scraper,
            validator,
            prober,
            store,
            config,
            downloading: std::sync::Mutex::new(HashMap::new()),
            unfinished: Arc::new(crate::unfinished::Unfinished::new()),
            verify_attempts: Arc::new(Mutex::new(HashMap::new())),
            validate_fails: Arc::new(Mutex::new(HashMap::new())),
            info_fail_since: Arc::new(Mutex::new(HashMap::new())),
            lost_asked_at: Arc::new(Mutex::new(HashMap::new())),
            many_lost: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fetching_enabled: std::sync::atomic::AtomicBool::new(true),
            known_sets: std::sync::Mutex::new(HashSet::new()),
            sets_lacking_films: std::sync::Mutex::new(HashSet::new()),
            undone_upgrades: std::sync::Mutex::new(HashMap::new()),
            found_to_be: std::sync::Mutex::new(HashMap::new()),
            dropped_for_their_kind: std::sync::Mutex::new(HashSet::new()),
            reconcile_nudge: tokio::sync::watch::channel(0).0,
            pick_nudge: tokio::sync::watch::channel(0).0,
            #[cfg(test)]
            after_forget: std::sync::Mutex::new(None),
        }
    }

    /// The sender that wakes the reconcile job and the episode monitor. `AppState::reconcile_nudge`
    /// is a clone of it, so a nudge the engine sends reaches the jobs the scheduler runs.
    pub fn reconcile_nudge(&self) -> &tokio::sync::watch::Sender<u64> {
        &self.reconcile_nudge
    }

    /// The sender that wakes the pick job. `AppState::pick_nudge` is a clone of it, so a nudge the
    /// engine sends reaches the job the scheduler runs.
    pub fn pick_nudge(&self) -> &tokio::sync::watch::Sender<u64> {
        &self.pick_nudge
    }

    /// The torrents the last listing the scan noted showed unfinished, and since when each has
    /// been stuck. The scan notes each listing in it, and start-up restores the stored times.
    pub fn unfinished(&self) -> &Arc<crate::unfinished::Unfinished> {
        &self.unfinished
    }

    /// Whether the file list of the torrent `hash` was found to hold several films (rule 35).
    pub(crate) fn is_known_set(&self, hash: &str) -> bool {
        self.sets().contains(hash.to_ascii_lowercase().as_str())
    }

    /// Note that the file list of the torrent `hash` holds several films (rule 35).
    pub(crate) fn note_set(&self, hash: &str) {
        self.sets().insert(hash.to_ascii_lowercase());
    }

    /// The hashes known to hold several films, for a moment's read or write.
    fn sets(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.known_sets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the set `hash` was found to name no file after the film `tmdb_id`.
    fn lacks_the_film(&self, hash: &str, tmdb_id: u64) -> bool {
        self.sets_lacking()
            .contains(&(hash.to_ascii_lowercase(), tmdb_id))
    }

    /// Note that the set `hash` names no file after the film `tmdb_id`.
    fn note_lacks_the_film(&self, hash: &str, tmdb_id: u64) {
        self.sets_lacking()
            .insert((hash.to_ascii_lowercase(), tmdb_id));
    }

    /// Whether an upgrade of `title` noted the release `hash`, found for `found_for`, as one whose
    /// swap would not last ([`Self::note_undone_upgrade`]), within the last week and under the points
    /// still in force.
    pub(crate) fn upgrade_was_undone(
        &self,
        title: &TitleKey,
        found_for: &FoundFor,
        hash: &str,
    ) -> bool {
        let key = (title.clone(), found_for.clone(), hash.to_ascii_lowercase());
        (self.undone().get(&key)).is_some_and(|(points, at)| {
            crate::languages::within_the_week(*at, now_secs())
                && *points == self.config.get().acquisition.prefs.points
        })
    }

    /// Note that a swap to the release `hash`, found for `found_for` of `title`, would not last: dedup
    /// would delete the release again (ruling V of the unread-files plan), or it would gather too few
    /// episodes of its season. It can still be taken for anything else.
    pub(crate) fn note_undone_upgrade(&self, title: &TitleKey, found_for: FoundFor, hash: &str) {
        let points = self.config.get().acquisition.prefs.points.clone();
        let now = now_secs();
        let mut undone = self.undone();
        undone.retain(|_, (_, at)| crate::languages::within_the_week(*at, now));
        let key = (title.clone(), found_for, hash.to_ascii_lowercase());
        undone.insert(key, (points, now));
    }

    /// Test only: make every note of [`Self::note_undone_upgrade`] `secs` older.
    #[cfg(test)]
    pub(crate) fn age_undone_upgrades(&self, secs: u64) {
        self.undone().values_mut().for_each(|(_, at)| *at -= secs);
    }

    /// What the file of the release `hash` is that would serve `title`, when an upgrade of the title
    /// read it and dropped the release for it (`upgrade::worth_the_swap`). A search ranks the release
    /// by that, whatever the result names, so it is judged afresh for each bar, by the settings of
    /// that moment (ruling 44 of the points plan) and by the sound track that counts under
    /// `wanted`.
    pub(crate) fn found_to_be(
        &self,
        title: &TitleKey,
        hash: &str,
        wanted: &crate::languages::Wanted<'_>,
    ) -> Option<crate::release::QualitySummary> {
        let found = self
            .found_to_be
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        found
            .get(&(title.clone(), hash.to_ascii_lowercase()))
            .map(|file| file.quality(wanted))
    }

    /// Note that `file` is the file of the release `hash` that would serve `title`
    /// ([`Self::found_to_be`]).
    pub(crate) fn note_found_to_be(
        &self,
        title: &TitleKey,
        hash: &str,
        file: crate::languages::FoundFile,
    ) {
        self.found_to_be
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((title.clone(), hash.to_ascii_lowercase()), file);
    }

    /// The releases fetched and deleted for their kind, for a moment's read or write.
    fn dropped_for_their_kind(&self) -> std::sync::MutexGuard<'_, HashSet<(TitleKey, String)>> {
        self.dropped_for_their_kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Rule 17 of the points design: the kind an admin ruled out that the copy `hash` turns out to
    /// be of, now that its check has read its file at `path`, when the copy is to be deleted for
    /// it and the next release fetched. Only a copy a fetch has just brought in is, which the
    /// library does not hold yet: neither a pick (planning decision 3 of the points plan) nor one
    /// `kept_before`, brought over by a move or added back after it had lapsed. Nor is one in the
    /// day after the points changed that was fetched before the change, since that may be a mistake
    /// (rule 27); nor one without a stored reading, since the next search would find it as good as
    /// this one did, or one deleted for this once already. Such a copy settles, and the upgrade
    /// pass replaces it.
    async fn ruled_out_as_read(
        &self,
        prefs: &QualityPrefs,
        hash: &str,
        settling: &Settling<'_>,
        path: &str,
        kept_before: bool,
    ) -> Option<AKind> {
        let (rec, req) = (settling.rec, &settling.req);
        if rec.origin != Origin::Fetched || settling.pick.is_some() || kept_before {
            return None;
        }
        let (readings, _) = self.store.try_languages_of(hash).await.ok()?;
        let reading =
            (readings.get(path)?.as_ref()).filter(|r| r.is_read_for(path, &prefs.points))?;
        let release = rec.quality_of(req.kind, req.tmdb_id)?;
        let wanted = crate::languages::Wanted::of(prefs, req);
        let file = crate::languages::file_quality(release, path, Some(reading), &wanted);
        let kind = prefs.points.ruled_out(&file.kinds())?;
        let changed_at = self.store.setting_changes().await.ok()?.points;
        let before_the_change = changed_at.is_some_and(|at| rec.added_at < at);
        if before_the_change && crate::languages::settling(changed_at, now_secs()) {
            return None;
        }
        let title = (crate::vfs::MediaType::from(req.kind), req.tmdb_id);
        let again = (title, hash.to_ascii_lowercase());
        if self.dropped_for_their_kind().contains(&again) {
            debug!(
                "observe: tmdb {} hash {} is of a kind an admin ruled out ({kind:?}) and was fetched again all the same; keeping it",
                req.tmdb_id,
                short_hash(hash)
            );
            return None;
        }
        Some(kind)
    }

    /// The upgrades dropped so, for a moment's read or write.
    fn undone(&self) -> std::sync::MutexGuard<'_, HashMap<UndoneKey, (Points, u64)>> {
        self.undone_upgrades
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The sets known to lack a film, for a moment's read or write.
    fn sets_lacking(&self) -> std::sync::MutexGuard<'_, HashSet<(String, u64)>> {
        self.sets_lacking_films
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Test only: run `step` once, right after the next reaped record is forgotten.
    #[cfg(test)]
    pub(crate) fn run_after_forget(
        &self,
        step: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        *self.after_forget.lock().unwrap() = Some(Box::pin(step));
    }

    /// Allow or stop new fetches. While they are stopped, [`Self::acquire`] scrapes and adds
    /// nothing and answers [`AcquireOutcome::TemporarilyUnavailable`], and [`Self::observe`] leaves
    /// a settled (`Verified`) copy whose torrent the provider reports dead, or that has been stuck
    /// for the stall timeout, in place and fetches no replacement for a copy it rejects (it still
    /// settles `Pending` copies, deleting the ones it rejects, a dead or stuck one included). On by
    /// default. The scan loop sets it on every tick whose listing comes back, from whether
    /// first-start setup is finished, and the reconcile job and the episode monitor turn it on once
    /// they find setup finished.
    pub fn set_fetching_enabled(&self, on: bool) {
        self.fetching_enabled
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    fn fetching_enabled(&self) -> bool {
        self.fetching_enabled
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether [`Self::observe`] would give up the torrent of `rec`, settled or still being checked,
    /// for a replacement once its files have stayed lost for the stall timeout: fetches are on, the
    /// last listing did not show too many torrents lost, and a title it holds could be searched for
    /// again. What the lists say of its titles is the caller's to ask.
    pub(crate) fn replaces_when_lost(&self, rec: &TorrentRecord) -> bool {
        let searchable = |(req, holds_title)| {
            !kept_for_want_of_an_imdb_id(&Settling {
                rec,
                req,
                holds_title,
                pick: None,
                numbering: None,
            })
        };
        self.fetching_enabled()
            && !self.many_lost.load(std::sync::atomic::Ordering::SeqCst)
            && checked_request(rec).is_some_and(searchable)
    }

    /// The download progress, in percent, that the last scan saw for the copy `hash`, `Pending` or
    /// settled, while it was still downloading at the provider, or `None`: a title's page shows it.
    /// It sends no request and holds the lock only to read.
    pub fn download_progress(&self, hash: &str) -> Option<f64> {
        self.downloads()
            .get(hash.to_ascii_lowercase().as_str())
            .copied()
    }

    /// The download progress by hash, for a moment's read or write.
    fn downloads(&self) -> std::sync::MutexGuard<'_, HashMap<String, f64>> {
        self.downloading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Note that the last scan saw the copy `hash` downloading at `progress` percent.
    fn note_downloading(&self, hash: &str, progress: f64) {
        self.downloads().insert(hash.to_ascii_lowercase(), progress);
    }

    /// Drop the download progress of the copy `hash`, which is no longer downloading.
    fn forget_downloading(&self, hash: &str) {
        self.downloads().remove(hash.to_ascii_lowercase().as_str());
    }

    /// Test only: note a copy's download progress as a scan would, for a page's test.
    #[cfg(test)]
    pub(crate) fn note_download_progress(&self, hash: &str, progress: f64) {
        self.note_downloading(hash, progress);
    }

    /// Forget what the engine keeps of the account it has read, at a switch to another account
    /// (`AppState::account_changed`): the lookup-failure timers, keyed by the old account's torrent
    /// ids, the download progress of its copies, its unfinished torrents and their stuck times, and
    /// the probe back-off and title-check strikes of its copies.
    pub(crate) async fn forget_account(&self) {
        self.downloads().clear();
        self.unfinished.clear();
        self.info_fail_since.lock().await.clear();
        self.lost_asked_at.lock().await.clear();
        self.verify_attempts.lock().await.clear();
        self.validate_fails.lock().await.clear();
    }

    /// The scrape, filter and rank that `acquire` starts with, on its own: the candidates
    /// [`Self::acquire`] would try for `req`, best first, without those on the title's blacklist,
    /// those turned away for it, or those the filters refuse. `acquire` runs these same steps. It
    /// adds and records nothing, so it runs whether or not fetching is on
    /// ([`Self::set_fetching_enabled`]). A failed scrape, or corrections or turned-away releases
    /// that could not be read, is the error. It ranks with the quality prefs the configuration
    /// holds when it starts.
    pub async fn rank_candidates(
        &self,
        req: &AcquireRequest,
    ) -> Result<Vec<ReleaseInfo>, RankError> {
        let config = self.config.get();
        self.rank_candidates_under(&config, req).await
    }

    /// [`Self::rank_candidates`] under `config`, the configuration of the caller's run or request.
    pub(crate) async fn rank_candidates_under(
        &self,
        config: &crate::config::Config,
        req: &AcquireRequest,
    ) -> Result<Vec<ReleaseInfo>, RankError> {
        let turned_away = self
            .store
            .try_turned_away()
            .await
            .map_err(RankError::TurnedAway)?;
        Ok(self
            .scrape_and_rank(&config.acquisition.prefs, req, &turned_away)
            .await?
            .ranked)
    }

    /// [`Self::rank_candidates`] under `prefs`, with how many candidates the scrape returned, which
    /// `acquire`'s log lines report. `turned_away` is the turned-away releases the caller read for
    /// its run: one turned away for this title, or for the requested episode, is left out (rule 29
    /// of the releases design).
    async fn scrape_and_rank(
        &self,
        prefs: &QualityPrefs,
        req: &AcquireRequest,
        turned_away: &crate::turned_away::TurnedAway,
    ) -> Result<Scraped, RankError> {
        // Rule 20 of the re-match design: a release a person corrected away from this title (or
        // the requested episode) is not taken for it, nor is one whose corrections row does not
        // decode, whatever the title. The table is read before the search, and a read that fails
        // as a whole makes none.
        let corrected_away = self
            .store
            .corrected_away_from(req.kind, req.tmdb_id)
            .await
            .map_err(RankError::Corrections)?;
        let wanted = wanted_episodes(req);
        let candidates = self
            .scraper
            .find(&req.imdb_id, req.kind, req.season, req.episode)
            .await
            .map_err(RankError::Search)?;
        debug!(
            "acquire: tmdb {} ({}) — scraped {} candidates",
            req.tmdb_id,
            req.imdb_id,
            candidates.len()
        );
        // Rule 17 of the points design: a release DMM read before is ranked by what its file says.
        // Without the readings one that was deleted for its kind would be fetched again.
        let found = candidates.iter().map(|c| c.info_hash.to_ascii_lowercase());
        let readings = self
            .store
            .try_readings_of(found.collect())
            .await
            .map_err(RankError::Readings)?;
        // Fetch the per-title blacklist ONCE and test membership in memory, rather than one awaited
        // redb read per candidate (Torrentio commonly returns dozens of streams per title).
        let blacklist = self
            .store
            .blacklisted_hashes_for(req.kind, req.tmdb_id)
            .await;
        let mut parsed: Vec<ReleaseInfo> = Vec::new();
        let mut blacklisted = 0usize;
        let mut refused = 0usize;
        let mut turned = 0usize;
        let mut shown_sets = HashSet::new();
        let track = crate::languages::Wanted::of(prefs, req);
        for c in &candidates {
            let mut r = release::parse(c);
            crate::languages::as_read(&mut r, &readings, &track);
            let hash = r.info_hash.to_ascii_lowercase();
            if blacklist.contains(&hash) {
                blacklisted += 1;
                continue;
            }
            if corrected_away
                .get(&hash)
                .is_some_and(|away| away.refuses(&wanted))
            {
                refused += 1;
                continue;
            }
            if turned_away.refuses(&hash, req.kind, req.tmdb_id, &wanted) {
                turned += 1;
                continue;
            }
            if release::search_result_shows_a_set(c) {
                shown_sets.insert(r.info_hash.to_ascii_lowercase());
            }
            parsed.push(r);
        }
        // Resolve `AUDIO_LANGUAGE=original` (the default) against this title's original + spoken
        // languages so a wrong-language release is down-ranked here, not just rejected later at probe
        // time (which would burn an acquire cycle). Matches `probe::verify`'s resolution of `Original`.
        let prefs = prefs.with_resolved_audio(
            req.original_language.as_deref(),
            req.spoken_languages.as_deref().unwrap_or_default(),
        );
        let ranked = release::rank(parsed, &prefs);
        debug!(
            "acquire: tmdb {} — {} ranked after filters ({} blacklisted, {} corrected away, {} turned away); top: [{}]",
            req.tmdb_id,
            ranked.len(),
            blacklisted,
            refused,
            turned,
            ranked
                .iter()
                .take(3)
                .map(release_summary)
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(Scraped {
            found: candidates.len(),
            ranked,
            shown_sets,
        })
    }

    /// Optimistically acquire `req`: unless a torrent the library holds holds it already (rule 32),
    /// scrape and rank ([`Self::rank_candidates`]), add the best non-blacklisted candidate (for a
    /// film, a release of several films only once no single-film release is left: rule 33),
    /// record it `Pending`, and return without validating or probing it (beyond a best-effort
    /// `select_files` for an already-cached add); that is `observe`'s job once the torrent's files
    /// resolve. A slow-to-seed release is therefore no longer judged or deleted prematurely. The
    /// record is `Origin::Fetched`. While fetching is off
    /// ([`Self::set_fetching_enabled`]) it does none of this and answers `TemporarilyUnavailable`.
    /// The call reads the configuration once, when it starts, and keeps it to its end: a change
    /// made meanwhile applies from the next call.
    pub async fn acquire(&self, req: AcquireRequest) -> AcquireOutcome {
        let config = self.config.get();
        self.acquire_under(&config, req).await
    }

    /// [`Self::acquire`] under `config`: the configuration of the caller's run, which the reconcile
    /// run, the episode monitor's run and `observe`'s re-acquire pass on from their own start.
    pub(crate) async fn acquire_under(
        &self,
        config: &crate::config::Config,
        req: AcquireRequest,
    ) -> AcquireOutcome {
        let dead_timeout = dead_timeout(config);
        if !self.fetching_enabled() {
            debug!(
                "acquire: tmdb {} — fetching is off until first-start setup is finished",
                req.tmdb_id
            );
            return AcquireOutcome::TemporarilyUnavailable;
        }
        // A show is acquired one episode at a time. A request naming none (an account-mirror season
        // pack's record) would scrape S1E1 — the scraper's default — whatever season it held, and
        // every candidate added could only end in EpisodeMissing → blacklist → delete → next.
        if requests_no_episode(&req) {
            warn!(
                "acquire: tmdb {} — show request names no episode; not scraping",
                req.tmdb_id
            );
            return AcquireOutcome::NoAcceptableRelease;
        }
        // The library's records, read once: an unread library is not an empty one, so a read that
        // fails fetches nothing.
        let records = match self.store.try_all_torrents().await {
            Ok(records) => records,
            Err(e) => {
                warn!(
                    "acquire: tmdb {} — the library's records could not be read ({}); not fetching, retrying later",
                    req.tmdb_id, e
                );
                return AcquireOutcome::TemporarilyUnavailable;
            }
        };
        let now = now_secs();
        // The turned-away releases, read once for the call (rule 29 of the releases design): a
        // copy turned away for the request does not hold it, and a release turned away for it is
        // not ranked. A read that fails searches nothing (decision 11 of the releases plan).
        let turned_away = match self.store.try_turned_away().await {
            Ok(turned_away) => turned_away,
            Err(e) => return not_ranked(&req, RankError::TurnedAway(e)),
        };
        let wanted = wanted_episodes(&req);

        // Rule 32: a title the library holds is not fetched, whatever torrent holds its copy. A
        // counting record that holds the title and supplies the request (`supplies_request`: for a
        // show, the requested episode, or unknown coverage) answers before any search, when its
        // torrent is in the account or still in flight: a young `Pending` copy the listing lacks
        // (TorBox lags an add by tens of seconds; `monitor_episodes` asks about a show's next
        // episode seconds after adding a pack for the last) is not lapsed, and `observe` and the
        // episode planner count it too. A listing that can't be fetched, or is suspect
        // (`trusted_listing`: empty while the scan still holds cached listings), keeps the old
        // idempotent answer (the record is taken as present) rather than fetching again on a
        // listing blip. A present torrent of the show that does not hold the episode (a pack with
        // only some files selected) answers nothing, and the add loop never adds it again (rule
        // 37). A copy turned away for the request counts as missing (rule 24 of the releases
        // design): the search runs, and leaves it out.
        let holding: Vec<&(String, TorrentRecord)> = records
            .iter()
            .filter(|(hash, rec)| {
                rec.counts()
                    && rec.holds(req.kind, req.tmdb_id)
                    && supplies_request(rec, &req)
                    && !turned_away.refuses(hash, req.kind, req.tmdb_id, &wanted)
            })
            .collect();
        if !holding.is_empty() {
            let listing = self.trusted_listing().await;
            for (hash, rec) in holding {
                let here = listing.as_ref().is_none_or(|p| {
                    p.contains(&hash.to_ascii_lowercase())
                        || in_flight(rec.status, rec.added_at, now, dead_timeout)
                });
                if here {
                    debug!(
                        "acquire: tmdb {} — {} already holds it (no fetch)",
                        req.tmdb_id,
                        short_hash(hash)
                    );
                    return AcquireOutcome::Acquired(hash.clone());
                }
            }
        }

        let Scraped {
            found,
            ranked,
            shown_sets,
        } = match self
            .scrape_and_rank(&config.acquisition.prefs, &req, &turned_away)
            .await
        {
            Ok(scraped) => scraped,
            Err(e) => return not_ranked(&req, e),
        };

        if ranked.is_empty() {
            debug!(
                "acquire: tmdb {} — no acceptable release ({} scraped, none passed filters)",
                req.tmdb_id, found
            );
            return AcquireOutcome::NoAcceptableRelease;
        }
        // A candidate already in the account that this title doesn't own must never be added: on
        // TorBox an add of a present infohash returns the EXISTING torrent's id, so the engine would
        // adopt a torrent it never added (a still-downloading manual add, an unidentified torrent)
        // as its own Pending record — and delete it on any rejection, or remove it later as an
        // engine copy. So the listing must be known before the first add: if it can't be fetched,
        // or is suspect (`trusted_listing`), add nothing and retry later (mirrors the upgrade
        // engine's `add_staging_candidate`). It is read here, after the search, even when rule 32
        // read it before: the search can wait on the scraper's limiter and back-off.
        let listing = self.trusted_listing().await;
        let listing = listing.as_ref();
        let by_hash: HashMap<String, &TorrentRecord> = records
            .iter()
            .map(|(hash, rec)| (hash.to_ascii_lowercase(), rec))
            .collect();

        // A torrent still coming in names only the episode it was fetched for, so rule 32 above
        // could not tell whether it holds this one. The search returning it for this episode says
        // it does (a pack fetched for an earlier episode), so it is the answer whatever its rank,
        // while it is in the account or in flight, or the listing can't be read.
        for cand in &ranked {
            let hash = cand.info_hash.to_ascii_lowercase();
            let Some(rec) = by_hash.get(&hash) else {
                continue;
            };
            let here = listing.is_none_or(|p| {
                p.contains(&hash) || in_flight(rec.status, rec.added_at, now, dead_timeout)
            });
            if here
                && rec.counts()
                && rec.holds(req.kind, req.tmdb_id)
                && supplies_as_listed(rec, &req)
            {
                debug!(
                    "acquire: tmdb {} — {} is still coming in and holds it (no fetch)",
                    req.tmdb_id,
                    short_hash(&cand.info_hash)
                );
                return AcquireOutcome::Acquired(cand.info_hash.clone());
            }
        }

        let Some(present_set) = listing else {
            warn!(
                "acquire: tmdb {} — provider listing unavailable, or empty while torrents are known; not adding a candidate this time",
                req.tmdb_id
            );
            return AcquireOutcome::TemporarilyUnavailable;
        };

        // Rule 37: a candidate whose torrent is already in the account is never added, whatever its
        // record holds. On TorBox an add of a present infohash returns the EXISTING torrent's id, so
        // the engine would take over a torrent it never added (a still-downloading manual add, an
        // unidentified torrent, a pack of the show without the episode) and delete it on any
        // rejection. Nor is one whose record is not a counting copy of this title, listed or not: a
        // copy of another title, still coming in (the listing may not show it yet) or gone, which a
        // fetch for this title would take over or write over; a record that is only shown, or one
        // that holds no title, whose torrent may have left the account while the record stays
        // until the absent-record reaper forgets it. No add is made under such a record, so the
        // staging sweep, which takes a hash with any record as recorded, never keeps an add cut
        // off before its record. A record of this title still coming in was the answer above.
        let listed =
            |cand: &ReleaseInfo| present_set.contains(&cand.info_hash.to_ascii_lowercase());
        let recorded_otherwise = |cand: &ReleaseInfo| {
            by_hash
                .get(&cand.info_hash.to_ascii_lowercase())
                .is_some_and(|rec| !(rec.counts() && rec.holds(req.kind, req.tmdb_id)))
        };

        // Rule 33: a film is fetched from a release of several films only when no single-film
        // release is left. Such a release waits in `sets`, in rank order, when its search result
        // shows it (`release::search_result_shows_a_set`), when an earlier file list did
        // (`Self::is_known_set`), or when its file list after the add does (rule 35). A release
        // found to name no file after this film is never tried for it again.
        let film = req.kind == MediaKind::Movie;
        let mut queue: std::collections::VecDeque<(usize, ReleaseInfo)> = Default::default();
        let mut sets: Vec<(usize, ReleaseInfo)> = Vec::new();
        for (rank, cand) in ranked.into_iter().enumerate() {
            let hash = cand.info_hash.to_ascii_lowercase();
            if film && self.lacks_the_film(&hash, req.tmdb_id) {
                debug!(
                    "acquire: tmdb {} — {} names no file after it; not trying it",
                    req.tmdb_id,
                    short_hash(&cand.info_hash)
                );
            } else if film && (shown_sets.contains(&hash) || self.is_known_set(&hash)) {
                sets.push((rank, cand));
            } else {
                queue.push_back((rank, cand));
            }
        }
        let mut last_resort = false;

        // Add the best eligible candidate, trying the next one only when the add itself fails or
        // finds a release of several films, for at most `MAX_ACQUIRE_ATTEMPTS` failed adds. A
        // release of several films deleted again spends no attempt: there is at most one per
        // candidate and pass, and the next run tries it last or not at all.
        let mut attempts = 0u32;
        loop {
            let Some((rank, cand)) = queue.pop_front() else {
                if last_resort || sets.is_empty() {
                    break;
                }
                last_resort = true;
                sets.sort_by_key(|(rank, _)| *rank);
                queue.extend(sets.drain(..));
                continue;
            };
            if listed(&cand) {
                debug!(
                    "acquire: tmdb {} — {} is already in the provider account; not adding it",
                    req.tmdb_id,
                    short_hash(&cand.info_hash)
                );
                continue;
            }
            if recorded_otherwise(&cand) {
                debug!(
                    "acquire: tmdb {} — {} has a record that is no copy of this title; not adding it",
                    req.tmdb_id, short_hash(&cand.info_hash)
                );
                continue;
            }
            if attempts >= config.acquisition.max_acquire_attempts {
                break;
            }
            // A record left here is a counting record of this title whose torrent is neither
            // listed nor coming in (lost, or deleted at the debrid service): a lapsed copy, which
            // this fetch adds again. The listing may have missed a torrent the account still
            // holds, and TorBox answers an add of a hash it holds with that torrent, so the
            // lapsed record is written again as it is, `Pending`, and its torrent is never
            // deleted as a set.
            let lapsed = by_hash.get(&cand.info_hash.to_ascii_lowercase()).copied();
            let seen = match lapsed {
                Some(lapsed) => {
                    debug!(
                        "acquire: tmdb {} — {} is recorded but absent (lapsed) — re-adding",
                        req.tmdb_id,
                        short_hash(&cand.info_hash)
                    );
                    Seen::Lapsed(lapsed)
                }
                None => Seen::Nothing,
            };
            // A film's release that a person corrected is never judged a set by the names of its
            // files (decision 8 of the re-match plan); its corrections are read before the add, and
            // a read that fails adds nothing.
            let corrected = if film {
                match self.store.corrections_of(cand.info_hash.clone()).await {
                    Ok(corrections) => !corrections.is_empty(),
                    Err(e) => {
                        warn!(
                            "acquire: tmdb {} — the corrections of {} could not be read ({e}); not adding it, retrying later",
                            req.tmdb_id,
                            short_hash(&cand.info_hash)
                        );
                        return AcquireOutcome::TemporarilyUnavailable;
                    }
                }
            } else {
                false
            };
            debug!(
                "acquire: tmdb {} — trying {}",
                req.tmdb_id,
                release_summary(&cand)
            );
            let adding = match self.claim_and_add(&req, &cand.info_hash, seen).await {
                Ok(adding) => adding,
                // Another stager may be adding this very torrent: retry later rather than add it or
                // the next candidate.
                Err(NotAdded::NotClaimed) => return AcquireOutcome::TemporarilyUnavailable,
                // The lapsed record was written again since it was read (the scan found its
                // torrent again, say): what this fetch read of it and of the listing no longer
                // holds, so a later run decides with fresh reads.
                Err(NotAdded::OwnedMeanwhile(_)) if lapsed.is_some() => {
                    debug!(
                        "acquire: tmdb {} — the record of {} changed while it was looked at; retrying later",
                        req.tmdb_id, short_hash(&cand.info_hash)
                    );
                    return AcquireOutcome::TemporarilyUnavailable;
                }
                Err(NotAdded::OwnedMeanwhile(rec)) => {
                    if rec.counts()
                        && rec.holds(req.kind, req.tmdb_id)
                        && supplies_as_listed(&rec, &req)
                    {
                        debug!(
                            "acquire: tmdb {} — {} was recorded since the scan; not adding it again",
                            req.tmdb_id, short_hash(&cand.info_hash)
                        );
                        return AcquireOutcome::Acquired(cand.info_hash.clone());
                    }
                    debug!(
                        "acquire: tmdb {} — {} was recorded since the scan for another request; skipping it",
                        req.tmdb_id, short_hash(&cand.info_hash)
                    );
                    continue;
                }
                // The next candidate's add, or another title's, would fare no better: stop.
                Err(NotAdded::Failed { busy: true, .. }) => return AcquireOutcome::ProviderBusy,
                Err(NotAdded::Failed { busy: false, .. }) => {
                    attempts += 1;
                    continue;
                }
            };
            // Rules 35 and 36: a film's release whose whole file list, before anything is
            // selected, holds more than one feature-sized video holds several films. It is deleted
            // again, and not blacklisted, while a single-film release is still untried, and set
            // aside as a last resort; and it is never fetched for a film none of its files is
            // named after (`placing::fetch_target`). A set that re-added a lapsed copy is only
            // noted: it may be the torrent the account still holds.
            if let Some(info) = adding
                .info
                .as_ref()
                .filter(|info| film && !corrected && count_feature_videos(info) > 1)
            {
                self.note_set(&cand.info_hash);
                let holds_the_film = crate::placing::fetch_target(info, &req, None).is_some();
                if !holds_the_film {
                    self.note_lacks_the_film(&cand.info_hash, req.tmdb_id);
                }
                let singles_left = !last_resort
                    && queue
                        .iter()
                        .any(|(_, c)| !listed(c) && !recorded_otherwise(c));
                if adding.replace {
                    debug!(
                        "acquire: tmdb {} — {} holds several films, and re-added a lapsed copy; keeping it",
                        req.tmdb_id, short_hash(&cand.info_hash)
                    );
                } else if !holds_the_film || singles_left {
                    debug!(
                        "acquire: tmdb {} — {} holds several films{}; deleting it again",
                        req.tmdb_id,
                        short_hash(&cand.info_hash),
                        if holds_the_film {
                            ", and single-film releases are untried"
                        } else {
                            ", none named after this film"
                        }
                    );
                    self.discard_added(&req, &cand.info_hash, &adding.torrent_id)
                        .await;
                    if holds_the_film {
                        sets.push((rank, cand));
                    }
                    continue;
                }
            }
            // The torrent's record (rule 6): the one title `req` names, as fetched for it, with its
            // files unread, holding the requested episode and the release's quality until the scan
            // places them. A lapsed copy keeps its own record, with its origin, its titles and its
            // files' placements, and `record_added` makes it `Pending` for `observe` to check.
            let record = match lapsed {
                Some(lapsed) => lapsed.clone(),
                None => {
                    let provides = match (req.kind, req.season, req.episode) {
                        (MediaKind::Series, Some(s), Some(e)) => vec![(s, e)],
                        _ => vec![],
                    };
                    let quality = release::QualitySummary::of(&cand);
                    TorrentRecord::single_title(&TitleCopy {
                        request: req.clone(),
                        origin: Origin::Fetched,
                        added_at: now,
                        status: OwnedStatus::Pending,
                        provides,
                        quality: Some(quality),
                    })
                }
            };
            let recorded = self
                .record_added(&req, &cand.info_hash, adding, record, None)
                .await;
            if !recorded {
                return AcquireOutcome::TemporarilyUnavailable;
            }
            // A DIFFERENT owned hash for this exact slot may have lapsed off the provider (we just
            // added a better/replacement release above it). Reap its orphaned records — but only
            // against a non-empty listing, so a spurious empty one can't reap a still-owned record.
            if !present_set.is_empty() {
                self.reap_lapsed_superseded(&req, &cand.info_hash, present_set, dead_timeout)
                    .await;
            }
            return AcquireOutcome::Pending(cand.info_hash);
        }
        debug!(
            "acquire: tmdb {} — no acceptable release ({} scraped, none could be added)",
            req.tmdb_id, found
        );
        AcquireOutcome::NoAcceptableRelease
    }

    /// The provider listing's info hashes, lowercased, as far as a fetch may trust them: `None`
    /// when the listing can't be fetched, or when it is suspect as the rest of the service judges
    /// one (`tasks::listing_is_suspect`, as the upgrade engine's `add_staging_candidate` does):
    /// empty while the scan still holds cached listings, so that every torrent of the library would
    /// read as gone. The scan keeps them through a run of empty listings and drops them once it
    /// accepts the account as empty; from then on an empty listing is trusted, and a lapsed copy is
    /// fetched again. A new account's listing, empty before the scan has cached anything, is
    /// trusted at once, even while it lags the run's first fetches.
    async fn trusted_listing(&self) -> Option<HashSet<String>> {
        let listing = self.provider.get_torrents().await.ok()?;
        if crate::tasks::listing_is_suspect(&self.store, &listing).await {
            return None;
        }
        Some(
            listing
                .iter()
                .map(|t| t.hash.to_ascii_lowercase())
                .collect(),
        )
    }

    /// Add the release `hash` for `req` and record it as `record` says, `Pending` and added now, for
    /// `observe` to check and settle: the path every fetched copy takes, which `acquire` takes for
    /// its candidate ([`Self::claim_and_add`], then [`Self::record_added`]) and
    /// `account_move::run_once` for a release it brings over, with the torrent's record as the old
    /// account held it (rule 45).
    /// The caller has checked a provider listing first, so that nothing adds a hash already in the
    /// account. The staging intent is claimed before the add, and the store is asked once more
    /// under it whether the hash is recorded now, since another stager may have recorded it since
    /// the caller looked (the provider listing can lag that add by tens of seconds, the store
    /// doesn't), and adding it then would return that torrent's id on TorBox.
    /// Once recorded, a best-effort `select_files` makes a cached add resolvable at once.
    pub(crate) async fn add_release(
        &self,
        req: &AcquireRequest,
        hash: &str,
        record: TorrentRecord,
    ) -> Added {
        self.add_release_by(req, hash, record, None).await
    }

    /// [`Self::add_release`] of a record whose files were placed by the numberings `read_by`
    /// gives, each with its show, when there are any: the record is written only while each of
    /// those is in force ([`Store::put_torrent_if_absent_by`], ruling 26 of the episode numbering
    /// plan). When one has come into force since, nothing is recorded and the add is deleted
    /// again ([`Added::NotRecorded`]), as when the write fails.
    pub(crate) async fn add_release_by(
        &self,
        req: &AcquireRequest,
        hash: &str,
        record: TorrentRecord,
        read_by: Option<Vec<(u64, Option<crate::numbering::Numbering>)>>,
    ) -> Added {
        let adding = match self.claim_and_add(req, hash, Seen::Nothing).await {
            Ok(adding) => adding,
            Err(not_added) => return not_added.into(),
        };
        let recorded = self.record_added(req, hash, adding, record, read_by).await;
        if recorded {
            Added::Pending
        } else {
            Added::NotRecorded
        }
    }

    /// The add [`Self::add_release`] makes, up to its record: claim the hash's staging intent, ask
    /// the store again under it whether the hash's record is still what the caller saw (`seen`),
    /// add the release, note its torrent id on the intent, and read its file list. On `Err` nothing
    /// was added, and the intent is closed unless another stager holds it.
    async fn claim_and_add(
        &self,
        req: &AcquireRequest,
        hash: &str,
        seen: Seen<'_>,
    ) -> Result<Adding, NotAdded> {
        // Claim the hash's staging intent BEFORE the add, as the upgrade engine's
        // `add_staging_candidate` does: from the add until `record_added` writes the Pending record
        // the account holds a torrent no record names (nothing is added under a record, but a
        // lapsed copy of this title, which the fetch writes again), and an add cut off in between (a
        // dropped job on shutdown, a caught panic, an OOM kill) must leave a trace, or the account
        // mirror would adopt the never-checked release as a `Verified` copy. The scan loop's
        // staging sweep deletes the torrent of an intent left open whose hash has no record.
        // Nothing is added without it. The claim is exclusive: while another stager (the upgrade
        // job, another acquire) holds the hash, it may be adding this very torrent, which on
        // TorBox an add of ours would return the id of.
        match self
            .store
            .claim_staging_intent(hash.to_string(), now_secs())
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                debug!(
                    "acquire: tmdb {} — {} is being staged or acquired elsewhere; retrying later",
                    req.tmdb_id,
                    short_hash(hash)
                );
                return Err(NotAdded::NotClaimed);
            }
            Err(e) => {
                warn!(
                    "acquire: tmdb {} — staging intent write failed for {} ({}); not adding, retrying later",
                    req.tmdb_id, short_hash(hash), e
                );
                return Err(NotAdded::NotClaimed);
            }
        }
        let replace = matches!(seen, Seen::Lapsed(_));
        let now = self.store.get_torrent(hash.to_string()).await;
        let since = match seen {
            Seen::Nothing => now,
            Seen::Lapsed(lapsed) => now.filter(|now| now != lapsed),
        };
        if let Some(rec) = since {
            let _ = self.store.clear_staging_intent(hash.to_string()).await;
            return Err(NotAdded::OwnedMeanwhile(Box::new(rec)));
        }
        debug!(
            "acquire: tmdb {} — adding {}",
            req.tmdb_id,
            short_hash(hash)
        );
        let magnet = format!("magnet:?xt=urn:btih:{hash}");
        let added = match self.provider.add_magnet(&magnet).await {
            Ok(a) => a,
            Err(e) => {
                // Nothing was added: close the intent, or a later sweep would delete a torrent of
                // this hash the user adds by hand.
                let _ = self.store.clear_staging_intent(hash.to_string()).await;
                // Busy (TorBox queued the add at the account's active-download limit, and its
                // client deleted the queued entry) or throttled.
                if crate::provider::is_provider_busy(&e) {
                    warn!(
                        "acquire: tmdb {} — the provider is busy ({}); not adding more, retrying later",
                        req.tmdb_id, e
                    );
                    return Err(NotAdded::Failed {
                        busy: true,
                        status: e.status(),
                    });
                }
                warn!("add_magnet failed for {}: {}", short_hash(hash), e);
                return Err(NotAdded::Failed {
                    busy: false,
                    status: e.status(),
                });
            }
        };
        if let Err(e) = self
            .store
            .set_staging_torrent_id(hash.to_string(), added.id.clone())
            .await
        {
            // The sweep still finds the torrent by its hash in the listing.
            warn!(
                "acquire: failed to record added torrent id {} for {}: {}",
                added.id,
                short_hash(hash),
                e
            );
        }
        // The whole file list, before anything is selected (rule 36): a cached add lists it at
        // once, and an uncached one lists none until its metadata resolves.
        let info = self.provider.get_torrent_info(&added.id).await.ok();
        Ok(Adding {
            torrent_id: added.id,
            info,
            replace,
        })
    }

    /// Record the release `hash` that [`Self::claim_and_add`] added for `req` as `record`, `Pending`
    /// and added now, and return whether it is recorded. `acquire` gives the record of a torrent
    /// fetched for the one title `req` names (rule 6), or the lapsed copy's own record when it
    /// re-adds one, and a move the torrent's record as the old account held it (rule 45). With
    /// `adding.replace` the record the hash has now (the lapsed copy, as any correction made during
    /// the add left it) is made `Pending` in one write, noting in `re_added` the status it had, and
    /// `record` is written only should that record have gone; otherwise `record` is written only
    /// where the hash has none. With `read_by`, a write of `record` is also made only while each
    /// numbering it gives is in force ([`Self::add_release_by`]); a refusal is handled as a write
    /// that failed.
    async fn record_added(
        &self,
        req: &AcquireRequest,
        hash: &str,
        adding: Adding,
        record: TorrentRecord,
        read_by: Option<Vec<(u64, Option<crate::numbering::Numbering>)>>,
    ) -> bool {
        // A lapsed copy's record notes the status it had, or the one an earlier re-add noted.
        let re_added = adding
            .replace
            .then(|| record.re_added.unwrap_or(record.status));
        let mut record = TorrentRecord {
            status: OwnedStatus::Pending,
            re_added,
            ..record
        };
        let now = now_secs();
        record.written_again(now);
        // Ruling 25: a record a move brings over or a lapsed copy's, whose files are read, names
        // them as the debrid service lists them, when the add returns that listing; `observe` does
        // it otherwise for a move's.
        if let Some(info) = &adding.info {
            record.name_files_as_listed(info);
            // The kept files and the readings are named with them, before the record is written: a
            // crash between the two leaves them under the names the next add gives. When it fails,
            // it is done before the record's files are read (`tasks::place_listed`), or by
            // `observe` for a move's.
            if let Err(e) = self
                .store
                .name_languages_as_listed(hash.to_string(), info.clone())
                .await
            {
                warn!(
                    "acquire: tmdb {} — the kept files of {} could not be named as the debrid service lists them ({e})",
                    req.tmdb_id,
                    short_hash(hash)
                );
            }
        }
        // The file a correction places on the film is the one selected (rule 16 of the re-match
        // design). When the corrections cannot be read nothing is selected here; `observe` selects
        // once it can read them.
        let corrections = match &adding.info {
            Some(_) => match self.store.corrections_of(hash.to_string()).await {
                Ok(corrections) => Some(corrections),
                Err(e) => {
                    warn!(
                        "acquire: tmdb {} — the corrections of {} could not be read ({e}); selecting its files later",
                        req.tmdb_id,
                        short_hash(hash)
                    );
                    None
                }
            },
            None => None,
        };
        let selected_for = |record: &TorrentRecord| match (&adding.info, &corrections) {
            (Some(info), Some(corrections)) => {
                Some(select_ids_for_record(info, record, req, corrections))
            }
            _ => None,
        };
        // Record Pending immediately (the verdict belongs to observe). If a write fails, roll the
        // add back (as the upgrade engine's `record_staged` does): an untracked torrent would be
        // skipped by every later acquire as already in the account, and the account mirror would
        // adopt it unchecked (never title-checked or probed). The hash was absent from the
        // listing before the add, so the added torrent is ours to delete, on TorBox too, unless
        // the add re-added a lapsed copy: the listing may have missed it, and the torrent stays
        // under the lapsed record.
        // A lapsed copy's record is changed as it is stored when the add returns, not written over
        // with the one read before it: a correction made while the debrid service added it stands,
        // and the copy is checked as the copy the correction left. Should its record have gone
        // meanwhile, the one read before is written where the hash has none.
        let mut selected = None;
        // `record` where the hash has none, and, when `read_by` gives numberings, only while each
        // is in force: `None` when one is not.
        let put_new = |record: TorrentRecord| async move {
            match read_by {
                Some(read_by) => {
                    self.store
                        .put_torrent_if_absent_by(hash.to_string(), record, read_by)
                        .await
                }
                None => self
                    .store
                    .put_torrent_if_absent(hash.to_string(), record)
                    .await
                    .map(Some),
            }
        };
        let written = if adding.replace {
            let info = adding.info.clone();
            let stored = Arc::new(std::sync::Mutex::new(None));
            let kept = stored.clone();
            let changed = self
                .store
                .update_torrent(hash.to_string(), move |stored| {
                    stored.re_added = Some(stored.re_added.unwrap_or(stored.status));
                    stored.status = OwnedStatus::Pending;
                    stored.written_again(now);
                    if let Some(info) = &info {
                        stored.name_files_as_listed(info);
                    }
                    *kept.lock().unwrap_or_else(|e| e.into_inner()) = Some(stored.clone());
                    true
                })
                .await;
            let stored = stored.lock().unwrap_or_else(|e| e.into_inner()).take();
            match (changed, stored) {
                (Ok(true), Some(stored)) => {
                    selected = selected_for(&stored);
                    Ok(Some(true))
                }
                (Ok(_), _) => {
                    selected = selected_for(&record);
                    put_new(record).await
                }
                (Err(e), _) => Err(e),
            }
        } else {
            selected = selected_for(&record);
            put_new(record).await
        };
        match written {
            Ok(Some(true)) => {}
            // Recorded since the look under the claim: the torrent the add returned is that
            // record's, so it stays, and so does the record.
            Ok(Some(false)) => {
                warn!(
                    "acquire: tmdb {} — {} was recorded while it was added; leaving it to its record",
                    req.tmdb_id, short_hash(hash)
                );
                let _ = self.store.clear_staging_intent(hash.to_string()).await;
                return false;
            }
            // The lapsed record stays as it was, and the staging sweep closes an intent whose hash
            // has a record without deleting anything.
            Err(e) if adding.replace => {
                warn!(
                    "acquire: tmdb {} — re-added lapsed {} but its record write failed ({}); leaving it to its record, retrying later",
                    req.tmdb_id, short_hash(hash), e
                );
                let _ = self.store.clear_staging_intent(hash.to_string()).await;
                return false;
            }
            // A show the record holds came into force by other numbers while it was added. Its
            // placings are not written; the caller places it again by those and asks once more.
            // Only the account move gives `read_by`, and it re-adds no lapsed copy, so the add is
            // its own to delete.
            Ok(None) => {
                info!(
                    "acquire: tmdb {} — added {}, but a show it holds has other episode numbers now; deleting the add, retrying later",
                    req.tmdb_id, short_hash(hash)
                );
                self.discard_added(req, hash, &adding.torrent_id).await;
                return false;
            }
            Err(e) => {
                warn!(
                    "acquire: tmdb {} — added {} but its record write failed ({}); deleting the add, retrying later",
                    req.tmdb_id, short_hash(hash), e
                );
                self.discard_added(req, hash, &adding.torrent_id).await;
                return false;
            }
        }
        // Recorded `Pending`: the intent is done. A failed clear is harmless — the sweep closes an
        // intent whose hash is owned without deleting anything.
        let _ = self.store.clear_staging_intent(hash.to_string()).await;
        // Best-effort: if the file list is already present (cached), select now so it is
        // immediately resolvable; otherwise observe selects once metadata resolves. The addon's
        // file hint is not used: the files are chosen from the torrent's own list
        // (`select_ids_for_record`), as `observe` chooses them, so a hint that points at a sample
        // can't leave the checked file unselected (a broken locator, a stuck Pending).
        if let Some(ids) = selected {
            if !ids.is_empty() {
                let csv = ids
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let _ = self.provider.select_files(&adding.torrent_id, &csv).await;
            }
        }
        true
    }

    /// Delete again the release `hash` that [`Self::claim_and_add`] added as `torrent_id` and that
    /// is not recorded. Once the torrent is gone, the hash gets a removal mark, and any record of
    /// it goes in the same write (`Store::mark_removed_and_forget`), before its staging intent is
    /// closed: the provider's listing can lag a delete as it lags an add, and the mark keeps the
    /// account mirror from recording a torrent it still lists as added directly (for a set, its
    /// films would then go on the designated user's list). A failed delete, or a mark that can't be
    /// written, keeps the intent, so the mirror leaves the torrent alone and the staging sweep
    /// deletes it (as the upgrade engine's `discard_staged` does). Nothing is blacklisted. Never
    /// called for an add that re-added a lapsed copy: TorBox may have answered it with the torrent
    /// the account still holds, which the listing missed.
    async fn discard_added(&self, req: &AcquireRequest, hash: &str, torrent_id: &str) {
        if let Err(e) = self.provider.delete_torrent(torrent_id).await {
            warn!(
                "acquire: tmdb {} — deleting the add {} ({}) again failed: {}; the staging sweep retries it",
                req.tmdb_id, short_hash(hash), torrent_id, e
            );
            return;
        }
        match self
            .store
            .mark_removed_and_forget(hash.to_string(), now_secs())
            .await
        {
            Ok(_) => {
                let _ = self.store.clear_staging_intent(hash.to_string()).await;
            }
            Err(e) => warn!(
                "acquire: tmdb {} — the removal mark of {} failed: {}; its staging intent stays for the sweep",
                req.tmdb_id, short_hash(hash), e
            ),
        }
    }

    /// Validate a file against the expected title: `file_path` is the file's path in its torrent and
    /// `torrent_name` the torrent's name (`torrent_name_of`), as for [`TitleValidator::validate`]:
    /// a file name that names no title is identified by its directory or torrent name, and a file
    /// with no episode code may take its season from a directory. The upgrade engine calls it after
    /// it has staged (added) a candidate, before adopting it: a `Mismatch` discards and blacklists
    /// the candidate, an `Unavailable` defers it.
    pub async fn validate_title(
        &self,
        file_path: &str,
        torrent_name: &str,
        tmdb_id: u64,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> TitleCheck {
        self.validator
            .validate(file_path, torrent_name, tmdb_id, kind, season, episode)
            .await
    }

    /// Probe a specific selected file (by path) within `info` and return the verify verdict against
    /// the languages `prefs` want. Used by the upgrade/consolidation engine to apply the same probe
    /// gate as acquisition, with the prefs of its own pass.
    pub async fn probe_file(
        &self,
        prefs: &QualityPrefs,
        info: &TorrentInfo,
        hash: &str,
        file_path: &str,
        req: &AcquireRequest,
    ) -> VerifyResult {
        let locator = locator_for(info, hash, file_path);
        let bytes = listed_bytes(info, file_path);
        self.verify_file(prefs, &locator, bytes, req).await
    }

    /// Read the tracks of the file at `locator`, of `bytes`, and judge them for `req`. The tracks,
    /// and the video read with them, are stored whatever the verdict (`Store::put_reading`), so the
    /// file is not read again (rule 10 of the unread-files design); a store that cannot be written
    /// changes no verdict.
    async fn verify_file(
        &self,
        prefs: &QualityPrefs,
        locator: &FileLocator,
        bytes: u64,
        req: &AcquireRequest,
    ) -> VerifyResult {
        let url = match self.provider.resolve_url(locator).await {
            Ok(u) => u,
            Err(e) => {
                // Distinguish a resolve failure (provider/requestdl) from a probe fetch failure —
                // both defer, but only this branch means we never even got a CDN url.
                debug!(
                    "verify: resolve_url failed for tmdb {} hash {} (torrent_id={} file_id={}): {} — defer",
                    req.tmdb_id, short_hash(&locator.hash), locator.torrent_id, locator.file_id, e
                );
                return VerifyResult::Defer {
                    of_the_release: resolve_speaks_of_the_release(&e),
                };
            }
        };
        let langreq = lang_req(prefs, req);
        match self.prober.probe(&url).await {
            Ok(probed) => {
                let (hash, path) = (locator.hash.clone(), locator.file_path.clone());
                if let Err(e) = self
                    .store
                    .put_reading(hash, path, bytes, probed.clone(), now_secs())
                    .await
                {
                    warn!(
                        "verify: tmdb {} hash {}: the languages read from its file could not be stored: {e}",
                        req.tmdb_id, short_hash(&locator.hash)
                    );
                }
                verdict_on(&probed.tracks, &langreq)
            }
            Err(ProbeError::Corrupt) => VerifyResult::Reject("Corrupt"),
            Err(ProbeError::Unsupported) | Err(ProbeError::TracksNotFound) => VerifyResult::Accept,
            Err(
                failed @ (ProbeError::Transient
                | ProbeError::NotReached
                | ProbeError::Busy
                | ProbeError::Refused),
            ) => {
                debug!(
                    "verify: probe transient for tmdb {} hash {} (file_id={}) — fetched url ok but the probe window read failed; defer",
                    req.tmdb_id, short_hash(&locator.hash), locator.file_id
                );
                // The URL may be the bad part (stale, or a 403/404/410): drop the provider's cached
                // resolution so the next attempt resolves a fresh one instead of re-fetching the same
                // URL for the hours the provider caches it.
                self.provider.invalidate(locator).await;
                VerifyResult::Defer {
                    of_the_release: !matches!(failed, ProbeError::Busy | ProbeError::NotReached),
                }
            }
        }
    }

    /// Read the tracks and the video of the library's file at `locator`, of `bytes`, and store them,
    /// for the reading job (`language_check`). It judges nothing, resolves the file once and probes
    /// it once. Nothing is stored for a file that cannot be parsed, which is the job's to decide
    /// ([`Self::store_unparsed`]). The address the provider cached is dropped only when the CDN
    /// refused it: players share it, and a timeout or a 5xx says nothing against it.
    ///
    /// Nothing is stored either once the scan has taken up other file numbers than `locator`'s
    /// ([`Self::has_its_number`]): what was read may be another file.
    pub(crate) async fn read_tracks(&self, locator: &FileLocator, bytes: u64) -> TrackRead {
        let named = short_hash(&locator.hash);
        let url = match self.provider.resolve_url(locator).await {
            Ok(url) => url,
            Err(e) if says_busy(&e) => return TrackRead::Busy,
            Err(e) => {
                debug!("languages: a file of {named} did not resolve ({e})");
                return TrackRead::NoAnswer;
            }
        };
        match self.prober.probe(&url).await {
            Ok(_) if !self.has_its_number(locator).await => TrackRead::NoAnswer,
            Ok(probed) => {
                let (hash, path) = (locator.hash.clone(), locator.file_path.clone());
                let stored = self
                    .store
                    .put_reading(hash, path, bytes, probed.clone(), now_secs())
                    .await;
                Self::read_if_stored(locator, probed, stored)
            }
            Err(ProbeError::Busy) => TrackRead::Busy,
            Err(ProbeError::Transient | ProbeError::NotReached) => TrackRead::NoAnswer,
            Err(ProbeError::Refused) => {
                self.provider.invalidate(locator).await;
                TrackRead::NoAnswer
            }
            Err(
                e @ (ProbeError::Corrupt | ProbeError::Unsupported | ProbeError::TracksNotFound),
            ) => {
                debug!("languages: a file of {named} could not be parsed ({e:?})");
                TrackRead::Unparsed
            }
        }
    }

    /// Whether the stored file list still gives the file at `locator` its number. A torrent with no
    /// stored list has given it none other.
    async fn has_its_number(&self, locator: &FileLocator) -> bool {
        let Some(info) = self.store.get_info(locator.torrent_id.clone()).await else {
            return true;
        };
        let mut files = info.files.iter();
        files.any(|f| f.path == locator.file_path && f.id == locator.file_id)
    }

    /// Store that the library's file at `locator`, of `bytes`, was read and cannot be parsed
    /// (`Store::put_unparsed_reading`): `Read` with no tracks and no video, or `NoAnswer` when that
    /// cannot be stored.
    pub(crate) async fn store_unparsed(&self, locator: &FileLocator, bytes: u64) -> TrackRead {
        if !self.has_its_number(locator).await {
            return TrackRead::NoAnswer;
        }
        let (hash, path) = (locator.hash.clone(), locator.file_path.clone());
        let stored = self
            .store
            .put_unparsed_reading(hash, path, bytes, now_secs())
            .await;
        Self::read_if_stored(locator, Probed::default(), stored)
    }

    /// `Read` with `probed`, read from the file at `locator`, or `NoAnswer` when it could not be
    /// `stored`, which leaves the file unread.
    fn read_if_stored(
        locator: &FileLocator,
        probed: Probed,
        stored: Result<(), AppError>,
    ) -> TrackRead {
        if let Err(e) = stored {
            warn!(
                "languages: the tracks of a file of {} could not be stored ({e})",
                short_hash(&locator.hash)
            );
            return TrackRead::NoAnswer;
        }
        TrackRead::Read(probed)
    }

    /// Settle the torrent `observe` checked ([`Store::settle_fetched`]) and write the `selection`
    /// slots of the title it was checked for. For a movie: one `movie_slot` entry naming the file
    /// it checked, which in a set is the film's own file (rule 34). For a show: `episode_slot`
    /// entries for every SE-mapped selected file, and the record's episodes are that set while its
    /// files are unread. `unverified` is stamped on the quality of the title's copy so the upgrade
    /// pass can later replace an unchecked release with a checked one: `true` for an `Accept` (the
    /// tracks couldn't be checked) or for a `Pass` that checked no audio language
    /// ([`Self::audio_unchecked`]), otherwise `false`. Returns whether the record was settled:
    /// `false`, with nothing written, when it is gone (removed while the probe ran), when it no
    /// longer holds the title it was fetched for (the next tick rejects it for that title), or when
    /// the write failed (the next tick checks it again). A file the release's `corrections` place
    /// supplies the episodes they name, and none its name gives (rule 16 of the re-match design).
    /// A copy takes the slot of a film or an episode its release is turned away for (rule 29 of
    /// the releases design) only when the slot is empty or already names it, never one another
    /// copy holds (ruling 9). A film's slot stays with a file an admin keeps
    /// ([`Self::keeps_the_film_slot`]). An episode's slot held by a copy turned away for that episode
    /// goes to this copy whatever their quality (rule 25). Between two copies that are not turned
    /// away the languages of the two files, judged by the settings `prefs`, come before their
    /// quality ([`crate::languages::takes_slot`]).
    async fn record_verified(
        &self,
        hash: &str,
        settling: &Settling<'_>,
        info: &TorrentInfo,
        selected_path: &str,
        unverified: bool,
        said: Said<'_>,
    ) -> bool {
        let Said {
            corrections,
            turned_away,
            prefs,
        } = said;
        let req = &settling.req;
        // Compute the episode set for a series (this hash's `provides` — the season-pack churn fix);
        // a movie supplies none. Code-less files that name their episode (`read_release`, how
        // `observe` found the requested one) count, so `monitor_episodes` sees them covered. In a
        // torrent a move brought over that DMM did not fetch for a title, whose files are read, the
        // files its record places on the show's episodes, so a file of another show in it takes
        // no slot of this one.
        let eps: Vec<(u32, u32, String)> = match req.kind {
            MediaKind::Movie => Vec::new(),
            MediaKind::Series
                if settling.rec.fetched_for.is_none() && settling.rec.files_read() =>
            {
                // The record can place an extra on the episode of another file too, and of two files
                // of one episode the slot goes to the one listed last.
                let is_listed = |f: &crate::torrents::FileRecord| {
                    listed_file(info, &f.path, f.bytes).is_some_and(|listed| listed.selected == 1)
                };
                let placed = crate::keeping::placed_by_a_person(settling.rec, corrections);
                let by_a_person = |path: &str| placed.contains(path);
                (settling.rec)
                    .episode_files_but_extras(req.tmdb_id, is_listed, by_a_person)
                    .into_iter()
                    .filter_map(|(s, e, f)| {
                        listed_file(info, &f.path, f.bytes)
                            .filter(|listed| listed.selected == 1)
                            .map(|listed| (s, e, listed.path.clone()))
                    })
                    .collect()
            }
            MediaKind::Series => episode_files_as_corrected(
                info,
                corrections,
                req.tmdb_id,
                settling.numbering,
                searched_episode(req),
            ),
        };

        // One atomic read-modify-write FIRST, so status (+ series `provides`) and the cached-quality
        // refresh commit together, a record removed concurrently is never written back, AND the
        // slot-overwrite gate below sees this hash's REFRESHED quality. A torrent reaching this
        // point is `downloaded` (present on the provider), so it IS cached, whatever the snapshot
        // taken when it was added says.
        let episodes = eps.iter().map(|(s, e, _)| (*s, *e)).collect();
        // The settle writes the quality of the copy of the record's primary title. A torrent a
        // move brought over may be checked by another title it holds (decision 5): its primary
        // title's copy then keeps its own quality, marked cached, and takes no other copy's.
        let checks_its_primary = settling
            .rec
            .primary()
            .is_some_and(|t| t.kind == req.kind && t.tmdb_id == req.tmdb_id);
        let handed = settling
            .rec
            .quality_of(req.kind, req.tmdb_id)
            .filter(|_| checks_its_primary)
            .cloned()
            .map(|mut q| {
                q.mark_cached();
                q.unverified = unverified;
                q
            });
        match self
            .store
            .settle_fetched(hash.to_string(), (req.kind, req.tmdb_id), episodes, handed)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                // Record vanished (removed concurrently while the probe ran, e.g. by
                // `execute_remove`, which deleted its torrent): write no selection, or a slot would
                // point at a hash nothing owns. Or it no longer holds the title it was fetched for:
                // write no slot of that title on it either, since the next tick rejects it.
                debug!(
                    "observe: tmdb {} hash {} record vanished or no longer holds the title before it was verified; not writing selection",
                    req.tmdb_id, short_hash(hash)
                );
                return false;
            }
            Err(e) => {
                // Still Pending: the next tick verifies it again.
                warn!(
                    "observe: tmdb {} hash {} could not be marked verified ({}); retrying next tick",
                    req.tmdb_id, short_hash(hash), e
                );
                return false;
            }
        };
        // The quality the settle wrote, which is the one stored then: a quality written while the
        // probe ran was settled in place of the one handed, and is the one a slot is judged by.
        let new_quality = self
            .store
            .get_torrent(hash.to_string())
            .await
            .and_then(|rec| rec.quality_of(req.kind, req.tmdb_id).cloned());

        // Write the selection slot(s). For a MOVIE the acquire path is authoritative for the single
        // title slot (re-acquire repoints to the fresh copy), so write it unless another copy holds
        // the slot and this one is turned away for the film or that one's file is kept. For a SERIES
        // pack, DON'T let a pack take a sibling-episode slot that already serves a different,
        // BETTER release: it would serve a worse file, and the scan loop's selection repoint would
        // move the slot straight back. `provides` (set above) already covers the whole pack
        // regardless of which slots we (re)point, so re-acquire churn is unaffected.
        let Some(id) = crate::vfs::tmdb_id_of(&req.metadata) else {
            return true;
        };
        // A pick's copy writes no slot (decision 4 of the releases plan): the slots it fills go to
        // its request, and the pick job swaps it in.
        if let Some(pick) = settling.pick {
            let slot_files = pick_slot_files(pick, selected_path, &eps, turned_away);
            self.pass_pick(pick, slot_files).await;
            return true;
        }
        // A copy turned away for a slot (rule 29 of the releases design) takes it only when the
        // slot is empty or already names this copy: it serves until a replacement passes (rule 25)
        // and never writes over another copy (ruling 9).
        // A slot a live pick of another release holds stays with it (rule 18 of the releases
        // design): each write gives way to one, unless the picked copy is turned away for the slot,
        // which then holds nothing.
        match req.kind {
            MediaKind::Movie => {
                let slot = crate::store::movie_slot(id);
                let existing = self.store.get_selection(slot.clone()).await;
                if turned_away.refuses(hash, MediaKind::Movie, id, &[])
                    && existing
                        .as_ref()
                        .is_some_and(|existing| !existing.hash.eq_ignore_ascii_case(hash))
                {
                    debug!(
                        "observe: tmdb {} hash {} is turned away for the film; its slot stays with another copy",
                        id,
                        short_hash(hash)
                    );
                    return true;
                }
                // Nor does any copy take the slot from a file an admin keeps for the film (rule 34
                // of the unread-files design), unless that copy is turned away for it.
                if let Some(held) = existing.as_ref().filter(|held| {
                    !held.hash.eq_ignore_ascii_case(hash)
                        && !turned_away.refuses(&held.hash, MediaKind::Movie, id, &[])
                }) {
                    if self.keeps_the_film_slot(&slot, id, held, prefs).await {
                        return true;
                    }
                }
                let unless = existing
                    .map(|existing| existing.hash)
                    .filter(|held| turned_away.refuses(held, MediaKind::Movie, id, &[]));
                self.write_slot_unless_picked(
                    slot,
                    crate::store::SelectionEntry {
                        hash: hash.to_string(),
                        file_path: selected_path.to_string(),
                    },
                    unless,
                )
                .await;
            }
            MediaKind::Series => {
                // What the languages of the library's files count as, read once a slot needs it.
                let mut judged: Option<Option<crate::selection::DecidedTables>> = None;
                for (s, e, path) in &eps {
                    let slot = crate::store::episode_slot(id, *s, *e);
                    let turned_away_for_it =
                        turned_away.refuses(hash, MediaKind::Series, id, &[(*s, *e)]);
                    let existing = self.store.get_selection(slot.clone()).await;
                    let mut unless = existing
                        .as_ref()
                        .map(|existing| existing.hash.clone())
                        .filter(|held| {
                            turned_away.refuses(held, MediaKind::Series, id, &[(*s, *e)])
                        });
                    let overwrite = match existing {
                        // Empty slot → take it.
                        None => true,
                        // Already ours → idempotent re-point (e.g. file_path refresh).
                        Some(existing) if existing.hash.eq_ignore_ascii_case(hash) => true,
                        // Another copy's, and this pack is turned away for the episode → keep it.
                        Some(existing) if turned_away_for_it => {
                            debug!(
                                "observe: tmdb {} hash {} is turned away for S{:02}E{:02}; its slot stays with {}",
                                id,
                                short_hash(hash),
                                s,
                                e,
                                short_hash(&existing.hash)
                            );
                            false
                        }
                        Some(existing) => match self
                            .store
                            .get_torrent(existing.hash.clone())
                            .await
                            .filter(|old| old.counts() && old.holds(MediaKind::Series, id))
                        {
                            // The slot points at a release we no longer own, or one that no longer
                            // holds the show (stale) → repoint to this present pack, which supplies
                            // the episode.
                            None => true,
                            // A different, still-owned release holds this episode: overwrite only
                            // when this pack is NOT a downgrade, judged as the scan loop's
                            // selection repoint judges a slot (`selection::takes_slot_from`), so
                            // that pass never moves the slot back: by the rank of the file each
                            // copy serves, and only once both files were read for their picture. At
                            // equal rank the slot stays. The old holder's file counts at its own
                            // quality, read as the repoint reads the file a slot serves
                            // (`selection::episode_slot_quality`: a file its record does not place
                            // on the show at the copy's), and this pack's at the quality the settle
                            // wrote with the kinds of its file. The scan has not placed this
                            // pack's files yet, so a file the check above did not read leaves the
                            // slot to a later repoint.
                            // A holder turned away for the episode ranks below any copy that is
                            // not (rule 25 of the releases design), so this copy takes the slot
                            // whatever their quality.
                            Some(_)
                                if turned_away.refuses(
                                    &existing.hash,
                                    MediaKind::Series,
                                    id,
                                    &[(*s, *e)],
                                ) =>
                            {
                                true
                            }
                            // Before the quality, the languages of the two files: a kept file
                            // keeps its slot, one with the wrong sound gives it up to any other,
                            // and this copy takes none with the wrong sound, nor with a file nobody
                            // has read from a checked one (rules 16, 17 and 34 of the unread-files
                            // design). While they cannot be told the slot stays.
                            Some(old) => {
                                if judged.is_none() {
                                    judged = Some(self.judged_for_a_slot(prefs).await);
                                }
                                if let Some(Some(tables)) = &judged {
                                    let standing = |hash: &str, path: &str| {
                                        tables.judged.standing(hash, path, &slot)
                                    };
                                    let by_sound = crate::languages::takes_slot(
                                        standing(hash, path),
                                        standing(&existing.hash, &existing.file_path),
                                    );
                                    // The mark of a pick with the wrong sound holds nothing.
                                    if tables.void_picks.contains(&slot) {
                                        unless = Some(existing.hash.clone());
                                    }
                                    by_sound.unwrap_or_else(|| {
                                        let old = tables.judged.as_judged(&existing.hash, &old);
                                        // A torrent whose files are unplaced gives its file's own
                                        // kinds, since a slot names the file.
                                        let of_the_file =
                                            |hash: &str, path: &str, q: &release::QualitySummary| {
                                                tables.judged.as_the_file(hash, path, q)
                                            };
                                        let old_path = existing.file_path.as_str();
                                        let old_quality = crate::selection::episode_slot_quality(
                                            &old, id, old_path,
                                        )
                                        .map(|q| of_the_file(&existing.hash, old_path, q));
                                        let new_quality = new_quality
                                            .as_ref()
                                            .map(|q| of_the_file(hash, path, q));
                                        crate::selection::takes_slot_from(
                                            (new_quality.as_ref(), path),
                                            (old_quality.as_ref(), old_path),
                                            prefs,
                                        )
                                    })
                                } else {
                                    false
                                }
                            }
                        },
                    };
                    if overwrite {
                        self.write_slot_unless_picked(
                            slot,
                            crate::store::SelectionEntry {
                                hash: hash.to_string(),
                                file_path: path.clone(),
                            },
                            unless,
                        )
                        .await;
                    }
                }
            }
        }
        true
    }

    /// Whether the slot `slot` of the film `tmdb_id` stays with `held`, the copy that serves it,
    /// because an admin keeps that copy's file for the film: the film's copy in its torrent, which
    /// the library plays whatever file the slot names. It stays too when what is kept cannot be
    /// read. A copy with no record any more keeps no slot.
    async fn keeps_the_film_slot(
        &self,
        slot: &str,
        tmdb_id: u64,
        held: &crate::store::SelectionEntry,
        prefs: &QualityPrefs,
    ) -> bool {
        let Some(rec) = self.store.get_torrent(held.hash.clone()).await else {
            return false;
        };
        let keeps = match self.store.try_all_keeps().await {
            Ok(keeps) => keeps,
            Err(e) => {
                warn!("observe: tmdb {tmdb_id} the files an admin keeps could not be read ({e}); the film's slot stays with another copy");
                return true;
            }
        };
        let path = rec
            .film_copy(tmdb_id)
            .map_or(held.file_path.clone(), |copy| copy.path.clone());
        let records = [(held.hash.clone(), rec)];
        let judged = crate::languages::Judged::of(&records, &Default::default(), &keeps, prefs);
        let kept = judged.standing(&held.hash, &path, slot) == crate::languages::Standing::Kept;
        if kept {
            debug!("observe: tmdb {tmdb_id} an admin keeps the file its slot names; the slot stays with it");
        }
        kept
    }

    /// What each file of the library counts as under `prefs`, read now for a slot another copy
    /// serves. `None`, and no such slot is taken, when it cannot be read or a language setting or the
    /// points changed less than a day ago (rule 14 of the unread-files design, rule 27 of the points
    /// design).
    async fn judged_for_a_slot(
        &self,
        prefs: &QualityPrefs,
    ) -> Option<crate::selection::DecidedTables> {
        let read = async {
            let records = self.store.try_all_torrents().await?;
            let now = now_secs();
            crate::selection::DecidedTables::read_all_but_open_picks(
                &self.store,
                &records,
                prefs,
                now,
            )
            .await
        };
        match read.await {
            Ok(tables) if tables.settling => {
                debug!(
                    "observe: {}; no slot moves to the copy just checked",
                    crate::selection::SETTLING
                );
                None
            }
            Ok(tables) => Some(tables),
            Err(e) => {
                warn!("observe: what an admin decided could not be read ({e}); no slot another copy serves moves to the copy just checked");
                None
            }
        }
    }

    /// Write `entry` to `slot` as `record_verified` writes the slots of a copy it settled, unless a
    /// live pick of another release holds the slot ([`Store::put_selection_unless_picked`]; the
    /// pick of `unless` does not).
    async fn write_slot_unless_picked(
        &self,
        slot: String,
        entry: crate::store::SelectionEntry,
        unless: Option<String>,
    ) {
        let hash = entry.hash.clone();
        match self
            .store
            .put_selection_unless_picked(slot.clone(), entry, unless)
            .await
        {
            Ok(true) => {}
            Ok(false) => debug!(
                "observe: {} holds a pick of another release; {} does not take it",
                slot,
                short_hash(&hash)
            ),
            Err(e) => warn!("observe: writing {slot} failed: {e}"),
        }
    }

    /// Note on the request `pick` that its copy passed, with the slots it fills, and wake the pick
    /// job to swap it in (decision 4 of the releases plan). A pick that fills no slot fails. A
    /// request a new pick replaced meanwhile is left as it is. A note that could not be written
    /// leaves the request `Fetching` beside its settled copy, which the pick job takes on from the
    /// copy's record on its next run (ruling 16).
    async fn pass_pick(
        &self,
        pick: &crate::picking::PickRequest,
        slot_files: Vec<(String, String)>,
    ) {
        let short = short_hash(&pick.hash);
        let to = if slot_files.is_empty() {
            crate::picking::PickState::Failed {
                reason: crate::picking::TURNED_AWAY.into(),
                at: now_secs(),
            }
        } else {
            crate::picking::PickState::Passed { slot_files }
        };
        match self.store.set_pick_state(pick, to).await {
            Ok(true) => {
                info!("observe: the pick {short} passed its checks; waking the pick job");
                self.pick_nudge.send_modify(|n| *n = n.wrapping_add(1));
            }
            Ok(false) => debug!("observe: the pick {short} changed since it was read; left as it is"),
            Err(e) => warn!("observe: the pick {short} could not be noted as passed ({e}); the pick job takes it on from its copy's record on its next run"),
        }
    }

    /// Note on the request `pick` that its copy failed for `reason`, after `observe` removed it.
    async fn fail_pick(&self, pick: &crate::picking::PickRequest, reason: &str) {
        let to = crate::picking::PickState::Failed {
            reason: reason.to_string(),
            at: now_secs(),
        };
        if let Err(e) = self.store.set_pick_state(pick, to).await {
            warn!(
                "observe: the pick {} could not be noted as failed ({e})",
                short_hash(&pick.hash)
            );
        }
    }

    /// Called each scan tick with the current torrent list. Works from the torrents' records
    /// ([`Store::try_all_torrents`]), one record at a time, each checked against the title it was
    /// fetched for ([`checked_request`]). Resolves optimistically-added Pending torrents (a set
    /// the add could not judge → select files → title-validation → probe of the file the fetch
    /// selected → Verified + episodes + quality + selection), reaps genuinely-dead/never-resolving
    /// ones after `dead_timeout`, and recovers by re-scraping. A torrent the provider reports dead,
    /// or one not complete that [`Self::unfinished`] has held stuck for `STALL_TIMEOUT_SECS`, is
    /// reaped whatever its record's status or origin (rule 5 of the watchlist fetch states design).
    /// A torrent it removes that held other titles wakes the reconcile job for them (rule 38). No
    /// scraping on the happy path. A read of the records that fails settles and reaps nothing.
    /// Returns the lowercased hashes whose listed torrents it deleted, so the caller can drop them
    /// from this tick's listing before anything shows or adopts them (`torrents` is the listing from
    /// before the deletes). While fetching is off ([`Self::set_fetching_enabled`]) a `Verified` copy
    /// whose torrent is dead or stuck is left in place, and a copy it rejects (a dead or stuck
    /// `Pending` one included) is deleted but not replaced. The call reads the configuration once,
    /// when it starts, and keeps it to its end, its re-acquires included.
    pub async fn observe(
        &self,
        torrents: &[crate::rd_client::Torrent],
    ) -> std::collections::HashSet<String> {
        let config = self.config.get();
        self.observe_under(&config, torrents, || false).await
    }

    /// [`Self::observe`] under `config`, the configuration of the caller's scan tick, which its
    /// re-acquires use too. `stop` is asked before each copy and ends the pass when it holds; the
    /// copies it did not reach are left as they were.
    pub(crate) async fn observe_under(
        &self,
        config: &crate::config::Config,
        torrents: &[crate::rd_client::Torrent],
        stop: impl Fn() -> bool,
    ) -> std::collections::HashSet<String> {
        let dead_timeout = dead_timeout(config);
        let stall_timeout_secs = config.acquisition.stall_timeout_secs;
        let mut deleted = std::collections::HashSet::new();
        // An unread library is not an empty one: a read that fails settles and reaps nothing, and
        // keeps the timers and strikes for the next tick.
        let records = match self.store.try_all_torrents().await {
            Ok(records) => records,
            Err(e) => {
                warn!("observe: the library's records could not be read ({e}); retrying next tick");
                return deleted;
            }
        };
        // Key by lowercased provider hash so it matches the lowercased candidate hashes we store.
        // When the listing contains DUPLICATE entries for a hash (a repair leak or an external
        // re-add — exactly what the scan loop's dedup deletes), resolve each hash to its BEST entry
        // by HEALTH: a `downloaded` torrent beats a still-downloading/queued one, which beats a
        // dead/error one — and among equal health keep the newest (the provider lists newest-first, so
        // the first-seen). Ranking by health (not just "downloaded vs not") is essential: otherwise a
        // newest `error`/`dead` duplicate masks an older but LIVE `downloading` one, and `observe`
        // then reaps+blacklists the hash (`fail_and_reacquire`), abandoning the in-flight download.
        fn dup_rank(t: &crate::rd_client::Torrent) -> u8 {
            match t.status.as_str() {
                "downloaded" if t.lost => 0,
                "downloaded" => 2,
                "magnet_error" | "dead" | "error" | "virus" => 0,
                _ => 1, // downloading / queued / waiting_files_selection / …
            }
        }
        let mut by_hash: HashMap<String, &crate::rd_client::Torrent> = HashMap::new();
        // Every listing id of each hash: a rejected hash is deleted under all of them (a retried
        // add or a manual re-add can list it twice), not only under the entry `by_hash` keeps, which
        // would leave the other copy in the account untracked (blacklisted, so never mirrored).
        let mut ids_by_hash: HashMap<String, Vec<&str>> = HashMap::new();
        for t in torrents {
            let key = t.hash.to_ascii_lowercase();
            ids_by_hash
                .entry(key.clone())
                .or_default()
                .push(t.id.as_str());
            match by_hash.get(&key) {
                // Keep the existing entry only when it ranks at least as healthy (first-seen = newest
                // wins ties); a strictly-healthier incoming entry replaces it.
                Some(existing) if dup_rank(existing) >= dup_rank(t) => {}
                _ => {
                    by_hash.insert(key, t);
                }
            }
        }

        // A completely empty listing is untrustworthy as a reap signal: a spurious empty-but-OK
        // provider response (eventual consistency) would otherwise mark EVERY in-flight Pending
        // "absent" and, past the dead-timeout, blacklist + reap it. Treat empty like a failed listing
        // for reaping (the reconciler already skips a *failed* get_torrents tick for the same reason).
        let listing_empty = torrents.is_empty();
        // The titles on a list, which decide what is checked of a torrent DMM did not fetch for a
        // title whose files are read (decision 5): one a move brought over, or a lapsed copy added
        // directly that `acquire` added back before it had settled. Read only when there is such a
        // torrent; when the read fails, such a torrent waits for the next tick.
        let moved_and_read = |rec: &TorrentRecord| {
            rec.counts()
                && rec.status == OwnedStatus::Pending
                && rec.fetched_for.is_none()
                && rec.files_read()
        };
        let listed: Option<HashSet<TitleKey>> = if records.iter().any(|(_, r)| moved_and_read(r)) {
            match self.store.list_snapshot().await {
                Ok(lists) => Some(crate::keeping::listed_and_leaving(&lists).0),
                Err(e) => {
                    warn!("observe: the lists could not be read ({e}); the torrents DMM did not fetch for a title, which a move brought over or DMM added back, wait for the next tick");
                    None
                }
            }
        } else {
            Some(HashSet::new())
        };
        // The releases a move to another account brought over and still waits for, by lowercased
        // hash (ruling 25), read when a copy is still being checked. When the read fails, the
        // copies being checked wait for the next tick.
        let moving: Option<HashSet<String>> = if records
            .iter()
            .any(|(_, r)| r.counts() && r.status == OwnedStatus::Pending)
        {
            match crate::account_move::waiting_hashes(&self.store).await {
                Ok(hashes) => Some(hashes.into_iter().collect()),
                Err(e) => {
                    warn!("observe: the state of the account move could not be read ({e}); the copies being checked wait for the next tick");
                    None
                }
            }
        } else {
            Some(HashSet::new())
        };
        // The shows' translations, read once for the tick, so a release is checked and slotted in
        // one numbering.
        let numberings = self.store.numberings();
        // What people said the files of each release are, by lowercased hash, read when a copy is
        // still being checked: a copy is checked by its corrections before any name (rule 16 of
        // the re-match design). When the read fails, the copies being checked wait for the next
        // tick.
        let corrections: Option<crate::corrections::AllCorrections> = if records
            .iter()
            .any(|(_, r)| r.counts() && r.status == OwnedStatus::Pending)
        {
            match self.store.try_all_corrections().await {
                Ok(all) => Some(all),
                Err(e) => {
                    warn!("observe: the corrections could not be read ({e}); the copies being checked wait for the next tick");
                    None
                }
            }
        } else {
            Some(Default::default())
        };
        // The turned-away releases, read when a copy is still being checked: a pack takes no slot
        // of an episode it is turned away for (rule 29 of the releases design). When the read
        // fails, the copies being checked wait for the next tick.
        let turned_away: Option<crate::turned_away::TurnedAway> = if records
            .iter()
            .any(|(_, r)| r.counts() && r.status == OwnedStatus::Pending)
        {
            match self.store.try_turned_away().await {
                Ok(all) => Some(all),
                Err(e) => {
                    warn!("observe: the turned-away releases could not be read ({e}); the copies being checked wait for the next tick");
                    None
                }
            }
        } else {
            Some(Default::default())
        };
        // The picks whose copies are coming in, by lowercased hash (decision 3 of the releases
        // plan), read when a copy is still being checked: a pick's copy writes no slot, its slot
        // files go to its request for the pick job to swap in (decision 4), and a pick that fails
        // says why on its request. When the read fails, the copies being checked wait for the next
        // tick.
        let picks: Option<HashMap<String, crate::picking::PickRequest>> = if records
            .iter()
            .any(|(_, r)| r.counts() && r.status == OwnedStatus::Pending)
        {
            match self.store.try_pick_requests().await {
                Ok(requests) => Some(
                    requests
                        .into_iter()
                        .filter(|req| {
                            matches!(req.state, crate::picking::PickState::Fetching { .. })
                        })
                        .map(|req| (req.hash.to_ascii_lowercase(), req))
                        .collect(),
                ),
                Err(e) => {
                    warn!("observe: the pick requests could not be read ({e}); the copies being checked wait for the next tick");
                    None
                }
            }
        } else {
            Some(HashMap::new())
        };
        let too_many_lost = self.too_many_lost(torrents);
        // Set once a title check this tick finds TMDB unreachable (see the validation step).
        let mut tmdb_down = false;
        for (hash, rec) in &records {
            // Each torrent is settled on its own, so the pass can end before any of them: one it
            // does not reach is left as it was, for the next tick.
            if stop() {
                debug!("observe: told to stop; the copies left wait for the next tick");
                break;
            }
            // A torrent that is only shown counts for nothing (rule 7): nothing settles or removes
            // it. One that holds no title has nothing to be checked against.
            let Some((mut req, holds_title)) = checked_request(rec) else {
                continue;
            };
            // A torrent DMM did not fetch for a title, which a move brought over or `acquire` added
            // back while it had not settled (decision 5): with its files read, the copy of its
            // first listed title, or nothing; with its files unread, a film is checked as a fetch
            // is, and a pack by the first episode its record knows it holds, else by the first its
            // listing names. A lapsed copy added directly that was `Verified` when `acquire` added
            // it back is settled as it was, unchecked, once the debrid service has all of it
            // (`re_added_unchecked`).
            let moved = if re_added_unchecked(rec) {
                Some(MovedCheck::Unchecked)
            } else if rec.status == OwnedStatus::Pending && rec.fetched_for.is_none() {
                if moved_and_read(rec) {
                    let Some(listed) = &listed else {
                        continue;
                    };
                    Some(listed_copy(rec, listed))
                } else if requests_no_episode(&req) {
                    match rec.episodes_of(req.tmdb_id).first() {
                        Some(&(season, episode)) => {
                            req.season = Some(season);
                            req.episode = Some(episode);
                            None
                        }
                        None => Some(MovedCheck::ByListing),
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let req = match &moved {
                Some(MovedCheck::Copy { req, .. }) => AcquireRequest::clone(req),
                _ => req,
            };
            let numbering = match req.kind {
                MediaKind::Series => numberings.of(req.tmdb_id),
                MediaKind::Movie => None,
            };
            let mut settling = Settling {
                rec,
                req,
                holds_title,
                pick: picks
                    .as_ref()
                    .and_then(|picks| picks.get(&hash.to_ascii_lowercase())),
                numbering,
            };
            let req = &settling.req;
            let Some(t) = by_hash.get(hash.as_str()).copied() else {
                // Not in the listing, so not downloading there either.
                self.forget_downloading(hash);
                // A Pending torrent that never registered/resolved is dead once it has been
                // waiting longer than the dead-timeout — but only trust "absent" when the listing
                // isn't wholesale empty.
                if rec.status == OwnedStatus::Pending {
                    let age = now_secs().saturating_sub(rec.added_at);
                    if age > dead_timeout.as_secs() && !listing_empty {
                        self.reject(config, hash, &[], &settling, "NeverResolved", &mut deleted)
                            .await;
                    } else {
                        debug!(
                            "observe: tmdb {} hash {} absent from listing ({}s/{}s before reap, listing_empty={}) — waiting",
                            req.tmdb_id, short_hash(hash), age, dead_timeout.as_secs(), listing_empty
                        );
                    }
                }
                continue;
            };
            let ids: &[&str] = ids_by_hash
                .get(hash.as_str())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let dead = matches!(
                t.status.as_str(),
                "magnet_error" | "dead" | "error" | "virus"
            );
            // A title's page gives a copy's download progress only while the last scan saw it
            // downloading: a copy the provider lists as neither downloaded nor dead gets this
            // scan's figure here, whichever way the pass leaves it below, a settled copy whose
            // torrent went back to unfinished among them, and one listed as downloaded or dead has
            // none.
            if !dead && t.status != "downloaded" {
                self.note_downloading(hash, t.progress);
            } else {
                self.forget_downloading(hash);
            }
            // Rule 5: a torrent not complete that the scan's listings have shown stuck for the
            // stall timeout is given up as a dead one is, whatever the record's status or origin.
            // The time survives a restart (`Unfinished::restore`), so it is not counted again.
            // One listed as finished whose files the service has lost counts as stuck too.
            let lost = t.status == "downloaded" && t.lost;
            let stuck_since = if dead || (t.status == "downloaded" && !lost) {
                None
            } else {
                self.unfinished
                    .stuck_since(hash)
                    .filter(|since| now_secs().saturating_sub(*since) >= stall_timeout_secs)
            };
            if dead || stuck_since.is_some() {
                let (state, reason) = match stuck_since {
                    Some(since) => (format!("stuck since {since}"), "Stalled"),
                    None => (format!("provider status={:?}", t.status), "Dead"),
                };
                // Reaping a settled dead or stuck copy deletes something that may be the user's,
                // so it waits for first-start setup. A `Pending` copy is the engine's own fetch
                // still in flight, and is settled as usual: rejected, deleted, and (while fetching
                // is off) not replaced.
                if !self.fetching_enabled() && rec.status == OwnedStatus::Verified {
                    debug!(
                        "observe: tmdb {} hash {} {state} — left in place until first-start setup is finished",
                        req.tmdb_id, short_hash(hash)
                    );
                    continue;
                }
                // A torrent nothing of which could be searched for again (a title with no IMDB id,
                // e.g. a mirror torrent whose id didn't resolve) can't be re-scraped, so don't
                // delete-without-replace — leave it for on-read repair (dav_fs).
                if kept_for_want_of_an_imdb_id(&settling) {
                    debug!(
                        "observe: tmdb {} hash {} {state} but no IMDB id to re-scrape — leaving in place",
                        req.tmdb_id, short_hash(hash)
                    );
                    continue;
                }
                if lost {
                    if !too_many_lost && self.has_no_link(t).await {
                        self.reject(config, hash, ids, &settling, "Lost", &mut deleted)
                            .await;
                    }
                    continue;
                }
                debug!(
                    "observe: tmdb {} hash {} {state} — {reason}",
                    req.tmdb_id,
                    short_hash(hash)
                );
                self.reject(config, hash, ids, &settling, reason, &mut deleted)
                    .await;
                continue;
            }
            if rec.status == OwnedStatus::Verified {
                continue;
            }
            // A release whose corrections row does not decode is corrected in a way DMM cannot
            // read, so no check of it may judge it by its names: it is left as it is, and checked
            // once its row reads again. A dead or stuck copy of it was reaped above, as any is.
            if corrections
                .as_ref()
                .is_some_and(|c| c.unreadable.contains(&hash.to_ascii_lowercase()))
            {
                debug!(
                    "observe: tmdb {} — the corrections of {} cannot be read; leaving it as it is",
                    req.tmdb_id,
                    short_hash(hash)
                );
                continue;
            }
            // A lapsed copy added directly that `acquire` added back while it was settled, which
            // the debrid service already holds whole, has nothing left to show: it is settled at
            // once, so a lookup of its file list that fails cannot delete it. The checks below
            // apply to it only while it still comes in.
            if re_added_unchecked(rec) && t.status == "downloaded" {
                self.settle_unchecked(hash, t, &settling).await;
                continue;
            }
            // The scan placed the files of this torrent still being checked, and none on the title
            // it was fetched for, since the file the fetch checks is missing (rule 13). There is
            // nothing to check it by: it is rejected for that title, which the woken jobs fetch.
            if !settling.holds_title {
                self.reject(config, hash, ids, &settling, "WrongTitle", &mut deleted)
                    .await;
                continue;
            }
            // Whether a move to another account brought this torrent over (ruling 25).
            let Some(moving) = &moving else {
                continue;
            };
            let brought_by_a_move = moving.contains(hash.as_str());
            let Some(corrections) = &corrections else {
                continue;
            };
            let Some(turned_away) = &turned_away else {
                continue;
            };
            if picks.is_none() {
                continue;
            }
            let corrected: &[Correction] = corrections
                .by_hash
                .get(&hash.to_ascii_lowercase())
                .map(Vec::as_slice)
                .unwrap_or_default();
            // Pending: fetch info to inspect files.
            let info = match self.provider.get_torrent_info(&t.id).await {
                Ok(i) => {
                    // Info resolved — clear any consecutive-failure timer for this id.
                    self.info_fail_since.lock().await.remove(&t.id);
                    i
                }
                Err(e) => {
                    // A listed torrent whose info endpoint keeps erroring is genuinely stuck. Reap it
                    // once the failures have PERSISTED past the dead-timeout (anchored on the first
                    // consecutive failure, not the record's age), so a single transient blip on a
                    // healthy long download rides out but a stuck one doesn't strand Pending forever.
                    let first = {
                        let mut map = self.info_fail_since.lock().await;
                        *map.entry(t.id.clone()).or_insert_with(Instant::now)
                    };
                    if !listing_empty && first.elapsed() >= dead_timeout {
                        self.reject(
                            config,
                            hash,
                            ids,
                            &settling,
                            "InfoUnfetchable",
                            &mut deleted,
                        )
                        .await;
                    } else {
                        debug!(
                            "observe: hash {} get_torrent_info({}) failed: {} — retry next tick ({}s unfetchable)",
                            short_hash(hash), t.id, e, first.elapsed().as_secs()
                        );
                    }
                    continue;
                }
            };
            let has_files = info
                .files
                .iter()
                .any(|f| crate::vfs::is_video_file(&f.path));
            if !has_files {
                let age = now_secs().saturating_sub(rec.added_at);
                if age > dead_timeout.as_secs() {
                    self.reject(config, hash, ids, &settling, "NeverResolved", &mut deleted)
                        .await;
                } else {
                    debug!(
                        "observe: hash {} no video files yet ({}s/{}s before reap) — waiting",
                        short_hash(hash),
                        age,
                        dead_timeout.as_secs()
                    );
                }
                continue;
            }
            // Ruling 25: a torrent a move brought over names its files as the new account lists
            // them, once that listing is in hand. What follows finds its files by name and size
            // too, so it reads the record as it was read. When the write fails, nothing of the
            // torrent is checked or settled this tick: settled, it would keep the old paths for good.
            if brought_by_a_move && rec.files_read() {
                let mut named = rec.clone();
                if named.name_files_as_listed(&info) {
                    if let Err(e) = self
                        .store
                        .name_files_as_listed(hash.clone(), info.clone())
                        .await
                    {
                        warn!(
                            "observe: hash {}: its files could not be named as the new account lists them ({e}); trying again next tick",
                            short_hash(hash)
                        );
                        continue;
                    }
                }
            }
            // The kept files and the readings are named so too, whether the record needed it or
            // not: the add may have named the record's files and failed at these. Only the kept
            // files hold the torrent back: settled, it could lose the decision to keep one.
            if brought_by_a_move {
                if let Err(e) = self
                    .store
                    .name_languages_as_listed(hash.clone(), info.clone())
                    .await
                {
                    warn!(
                        "observe: hash {}: its kept files could not be named as the new account lists them ({e}); trying again next tick",
                        short_hash(hash)
                    );
                    continue;
                }
            }
            // Rules 35 and 36: a film's release whose whole file list, before anything is
            // selected, holds more than one feature-sized video holds several films. The fetch
            // judges a release by the file list the add returns; one it could not judge (its list
            // came later) is judged here, once, and noted. While a single-film release is untried
            // it is deleted again and set aside without a blacklisting, and the film is fetched
            // again, the singles first now; so is one none of whose files is named after the film
            // (`placing::fetch_target`), which is never fetched for it (rule 34). Otherwise it is
            // the last resort and is checked like any other copy. Only a torrent DMM fetched is
            // judged so (ruling 14 reads that from `origin`): one added directly was never fetched
            // as a set. Nor is one a move brought over, whether DMM fetched it or not (ruling 25):
            // the old account had accepted it, and it may hold other titles that are kept. Nor is
            // a lapsed copy `acquire` added back (`re_added`): the listing may have missed the
            // torrent, and TorBox answers the add of a hash it holds with that torrent. Nor is a
            // release a person corrected, which its file names do not judge (decision 8 of the
            // re-match plan).
            // Nor is a pick: an admin chose the release, and its checks pass or fail it.
            if rec.origin == Origin::Fetched
                && settling.pick.is_none()
                && !brought_by_a_move
                && rec.re_added.is_none()
                && corrected.is_empty()
                && req.kind == MediaKind::Movie
                && !self.is_known_set(hash)
                && count_feature_videos(&info) > 1
            {
                self.note_set(hash);
                let names_the_film = crate::placing::fetch_target(&info, req, None).is_some();
                if !names_the_film {
                    // As at the add: a fetch for this film never adds it again.
                    self.note_lacks_the_film(hash, req.tmdb_id);
                }
                // A candidate a fetch would not add: its torrent is in the account or still coming
                // in, or the library records it for another title (as `acquire` skips it).
                let not_addable = |candidate: &str| {
                    by_hash.contains_key(candidate)
                        || records.iter().any(|(h, r)| {
                            h == candidate
                                && (in_flight(r.status, r.added_at, now_secs(), dead_timeout)
                                    || (r.counts() && !r.holds(req.kind, req.tmdb_id)))
                        })
                };
                if !names_the_film
                    || (self.fetching_enabled()
                        && self
                            .single_film_untried(config, req, turned_away, not_addable)
                            .await)
                {
                    debug!(
                        "observe: tmdb {} hash {} holds several films{}; setting it aside",
                        req.tmdb_id,
                        short_hash(hash),
                        if names_the_film {
                            ", and single-film releases are untried"
                        } else {
                            ", none named after this film"
                        }
                    );
                    let why = Removal::SetAside("holds several films");
                    self.remove(config, hash, ids, &settling, why, &mut deleted)
                        .await;
                    continue;
                }
            }
            // Ensure something is selected so it downloads (RD: nothing downloads until selected).
            let none_selected = info.files.iter().all(|f| f.selected != 1);
            if none_selected {
                // If selection never takes effect across the whole dead-timeout window, the hash is
                // genuinely stuck (the provider lists files but won't honour select_files for it) —
                // reap + re-acquire rather than retrying selection forever, consistent with the
                // !has_files / missing-selected-path branches. Checked FIRST so the give-up tick
                // doesn't waste a select_files round-trip on a hash we're about to reap. A provider
                // OUTAGE instead fails the get_torrent_info above and skips this branch, so this only
                // fires on a stuck hash.
                if now_secs().saturating_sub(rec.added_at) > dead_timeout.as_secs() {
                    self.reject(config, hash, ids, &settling, "SelectStuck", &mut deleted)
                        .await;
                    continue;
                }
                // No candidate hint preserved in the record; select as the add selects: the files
                // a record whose files are read places (a torrent a move brought over), else what a
                // fetch selects (the film's file, all videos for series).
                let ids = select_ids_for_record(&info, rec, req, corrected);
                debug!(
                    "observe: hash {} nothing selected yet — selecting {} file(s)",
                    short_hash(hash),
                    ids.len()
                );
                if !ids.is_empty() {
                    let csv = ids
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let _ = self.provider.select_files(&t.id, &csv).await;
                }
                continue; // re-inspect next tick after selection settles
            }
            // An unread pack a move brought over whose record knows no episode it holds: checked
            // by the first episode its selected files supply, as the release's corrections say
            // and else as their names do (`episode_files_as_corrected`), or, when they supply
            // none, settled unchecked.
            let moved = match moved {
                Some(MovedCheck::ByListing) => {
                    match episode_files_as_corrected(
                        &info,
                        corrected,
                        settling.req.tmdb_id,
                        settling.numbering,
                        searched_episode(&settling.req),
                    )
                    .into_iter()
                    .map(|(s, e, _)| (s, e))
                    .min()
                    {
                        Some((season, episode)) => {
                            settling.req.season = Some(season);
                            settling.req.episode = Some(episode);
                            None
                        }
                        None => Some(MovedCheck::Unchecked),
                    }
                }
                other => other,
            };
            let req = &settling.req;
            // Choose the file to validate + probe: the file a fetch for the request selects
            // (`placing::fetch_target`, rule 34). Movie: the feature video, or in a set the listed
            // film's own file. Series: the file matching the REQUESTED episode (validating a pack's
            // largest file against the requested (s,e) would misfire — a pack holds many
            // episodes), or a file with no episode code that names it (`read_release`). A
            // torrent a move brought over that DMM did not fetch for a title: the record's copy of
            // its first listed title, as the debrid service lists it (decision 5). Before all of
            // these, the file the release's corrections place on the request, whatever its name
            // says; and a file they place elsewhere is never taken by its name (rule 16 of the
            // re-match design, `named_target`).
            let corrected_file = match &moved {
                Some(MovedCheck::Unchecked) => None,
                _ => crate::corrections::checked_file(corrected, &info, req),
            };
            // A corrected file the debrid service lists but does not hold selected is selected,
            // and the copy waits for the next tick rather than be judged by a name meanwhile. One
            // whose selection never takes is given up as stuck once the dead-timeout is past.
            if let Some(file) = corrected_file.filter(|f| f.selected != 1) {
                if now_secs().saturating_sub(rec.added_at) > dead_timeout.as_secs() {
                    self.reject(config, hash, ids, &settling, "SelectStuck", &mut deleted)
                        .await;
                    continue;
                }
                let mut select = select_ids_for_record(&info, rec, req, corrected);
                if !select.contains(&file.id) {
                    select.push(file.id);
                }
                debug!(
                    "observe: hash {} its corrected file is not selected — selecting {} file(s)",
                    short_hash(hash),
                    select.len()
                );
                let csv = select
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let _ = self.provider.select_files(&t.id, &csv).await;
                continue;
            }
            let corrected_file = corrected_file.map(|f| f.path.clone());
            let checked_by_correction = corrected_file.is_some();
            let selected_path = match &moved {
                _ if corrected_file.is_some() => corrected_file,
                Some(MovedCheck::Copy { path, bytes, .. }) => listed_file(&info, path, *bytes)
                    .filter(|f| f.selected == 1)
                    .map(|f| f.path.clone()),
                Some(MovedCheck::Unchecked) => None,
                Some(MovedCheck::ByListing) | None => {
                    named_target(&info, req, corrected, settling.numbering).map(|f| f.path.clone())
                }
            };
            let Some(selected_path) = selected_path else {
                // Rule 45: a torrent DMM did not fetch for a title with no copy to check, or whose
                // copy the debrid service no longer lists, is settled unchecked, and so is a lapsed
                // copy added directly that was `Verified` when `acquire` added it back.
                if moved.is_some() {
                    self.settle_unchecked(hash, t, &settling).await;
                    continue;
                }
                // The requested episode isn't present (or no video resolved). Past the dead-timeout,
                // treat it as a wrong/incomplete pick and re-acquire; otherwise wait (metadata may
                // still be settling).
                if now_secs().saturating_sub(rec.added_at) > dead_timeout.as_secs() {
                    self.reject(config, hash, ids, &settling, "EpisodeMissing", &mut deleted)
                        .await;
                } else {
                    debug!(
                        "observe: tmdb {} hash {} target file (s={:?} e={:?}) not present yet — waiting",
                        req.tmdb_id, short_hash(hash), req.season, req.episode
                    );
                }
                continue;
            };
            if t.status != "downloaded" {
                // Still downloading: a stuck one was given up above. Defer title-validation +
                // probe until the torrent is downloaded so we don't burn a TMDB lookup (and a 4 MB
                // CDN probe) on EVERY scan tick for the whole download. A wrong-title torrent is
                // still caught — just once it finishes.
                debug!(
                    "observe: tmdb {} hash {} downloading (status={:?}, progress={:.0}%) — waiting",
                    req.tmdb_id,
                    short_hash(hash),
                    t.status,
                    t.progress
                );
                continue;
            }
            // A pick of a pack whose files span seasons fails here as it fails at staging
            // (`upgrade::stage_pick`, decision 8 of the releases plan): deleted, not blacklisted.
            if settling.pick.is_some() && req.kind == MediaKind::Series {
                let seasons: std::collections::BTreeSet<u32> = episode_files_as_corrected(
                    &info,
                    corrected,
                    req.tmdb_id,
                    settling.numbering,
                    searched_episode(req),
                )
                .iter()
                .map(|(s, _, _)| *s)
                .collect();
                if seasons.len() > 1 {
                    self.remove_pick(
                        config,
                        hash,
                        ids,
                        &settling,
                        crate::upgrade::SEVERAL_SEASONS,
                        &mut deleted,
                    )
                    .await;
                    continue;
                }
            }
            // Deferred-probe back-off. A downloaded torrent whose probe keeps coming back Transient
            // (CDN momentarily unavailable) is re-probed every tick for the first
            // MAX_VERIFY_ATTEMPTS (to catch a quick blip), then only on a back-off (so we don't
            // re-fetch 4 MB every tick). It is NEVER accepted unverified; the hard deadline that
            // replaces it is applied in the `VerifyResult::Defer` arm below, on a re-probe that has
            // just deferred again, so a CDN that recovered since the last probe is given its chance.
            let defer_state = self.verify_attempts.lock().await.get(hash).copied();
            if let Some(st) = defer_state.filter(|st| st.attempts >= MAX_VERIFY_ATTEMPTS) {
                if now_secs().saturating_sub(st.last_probe_at) < VERIFY_BACKOFF.as_secs() {
                    debug!(
                        "observe: tmdb {} hash {} probe still deferring (attempts={}) — backing off",
                        req.tmdb_id, short_hash(hash), st.attempts
                    );
                    continue; // within the back-off window — wait before re-probing
                }
            }
            // Downloaded → validate the title (ONCE), then probe and finalise.
            let file_name = selected_path
                .rsplit('/')
                .next()
                .unwrap_or(&selected_path)
                .to_string();
            // Validate ONLY on the first downloaded tick (`defer_state.is_none()`). The file name is
            // invariant, so re-validating adds nothing — but `validate` makes an UNCACHED live TMDB
            // call, and a glitch that reads as a mismatch would `fail_and_reacquire` (blacklist +
            // delete) an already-validated, correct, cached release. A probe only runs after
            // validation passes, so a recorded `defer_state` already implies a prior pass.
            if defer_state.is_none() {
                // Once one check this tick found TMDB unreachable, don't spend another full retry
                // cycle on each remaining record: they wait for the next tick too. A file a person
                // said is this title's is not judged by its name.
                let check = if checked_by_correction {
                    TitleCheck::Match
                } else if tmdb_down {
                    TitleCheck::Unavailable
                } else {
                    // The whole path and the torrent name: a file with no episode code may take its
                    // season from a directory, as the VFS places it, and a file name that names no
                    // title (`Season 04/E09 - Title.mkv`) is identified by its folder or torrent.
                    // The name is looked for the number it gives the episode in the release's
                    // numbering.
                    let (season, episode) = number_as_named(
                        &info,
                        corrected,
                        &selected_path,
                        (req.season, req.episode),
                        settling.numbering,
                        searched_episode(req),
                    );
                    self.validator
                        .validate(
                            &selected_path,
                            torrent_name_of(&info),
                            req.tmdb_id,
                            req.kind,
                            season,
                            episode,
                        )
                        .await
                };
                if check == TitleCheck::Match {
                    // Passed → clear any prior mismatch count and fall through to the probe.
                    self.validate_fails.lock().await.remove(hash);
                } else if check == TitleCheck::Unavailable {
                    // No verdict (TMDB outage / rejected key): no strike, nothing blacklisted. The
                    // record stays Pending and is checked again next tick, however long TMDB is down.
                    tmdb_down = true;
                    debug!(
                        "observe: tmdb {} hash {} title check unavailable (TMDB unreachable) — re-checking next tick",
                        req.tmdb_id, short_hash(hash)
                    );
                    continue;
                } else {
                    // Only blacklist+delete after TWO CONSECUTIVE mismatches (a single-tick glitch —
                    // incl. the first observe after a restart — rides out); a genuine WrongTitle is
                    // rejected on the next tick. The record stays Pending meanwhile (a title with no
                    // managed slot still shows it, through the VFS fallback; the scan loop drops a
                    // torrent from the listing in the tick `observe` deletes it). The strike count
                    // is kept until the delete succeeds, so a failed one is retried next tick.
                    let fails = {
                        let mut m = self.validate_fails.lock().await;
                        let c = m.entry(hash.to_string()).or_insert(0);
                        *c += 1;
                        *c
                    };
                    if fails >= 2 {
                        if self
                            .reject(config, hash, ids, &settling, "WrongTitle", &mut deleted)
                            .await
                        {
                            self.validate_fails.lock().await.remove(hash);
                        }
                    } else {
                        debug!(
                            "observe: tmdb {} hash {} title-validation mismatch ({}/2) — re-checking next tick",
                            req.tmdb_id, short_hash(hash), fails
                        );
                    }
                    continue;
                }
            }
            let locator = locator_for(&info, hash, &selected_path);
            let bytes = listed_bytes(&info, &selected_path);
            match self
                .verify_file(&config.acquisition.prefs, &locator, bytes, req)
                .await
            {
                // The tracks couldn't be read, so the release's own name is the only evidence of
                // its audio, and it tags only languages the title doesn't want (a `Rus` dub in an
                // `.avi`). Accepting it would count the title as owned, and nothing would look for
                // another release until the daily upgrade pass.
                VerifyResult::Accept
                    if self.named_wrong_audio(
                        &config.acquisition.prefs,
                        &info,
                        &selected_path,
                        req,
                    ) =>
                {
                    self.reject(config, hash, ids, &settling, "BadAudio", &mut deleted)
                        .await;
                }
                // Ruling 18 of the releases plan: a pick is served only on a probe `Pass`. Tracks
                // that could not be checked fail it as `upgrade::stage_pick`'s staging probe fails
                // it, a `Pass` with no audio language to check included: the copy is deleted, not
                // blacklisted, and nothing is fetched in its place.
                verdict @ (VerifyResult::Pass | VerifyResult::Accept)
                    if settling.pick.is_some()
                        && (matches!(verdict, VerifyResult::Accept)
                            || self.audio_unchecked(&config.acquisition.prefs, req)) =>
                {
                    self.remove_pick(
                        config,
                        hash,
                        ids,
                        &settling,
                        crate::picking::UNVERIFIABLE,
                        &mut deleted,
                    )
                    .await;
                }
                verdict @ (VerifyResult::Pass | VerifyResult::Accept) => {
                    // Acquisition policy is unchanged — an unverifiable release (`Accept`: unreadable
                    // container / no tracks) is still accepted when nothing better was found — but it
                    // is FLAGGED so the upgrade pass replaces it with a checked copy. So is a `Pass`
                    // that had no audio language to check (a re-acquire whose title languages could
                    // not be looked up, see `fill_missing_languages`).
                    let unverified = matches!(verdict, VerifyResult::Accept)
                        || self.audio_unchecked(&config.acquisition.prefs, req);
                    let prefs = &config.acquisition.prefs;
                    let kept_before = brought_by_a_move || rec.re_added.is_some();
                    let ruled_out =
                        self.ruled_out_as_read(prefs, hash, &settling, &selected_path, kept_before);
                    if let Some(kind) = ruled_out.await {
                        info!(
                            "observe: tmdb {} hash {} is {kind:?}, which an admin ruled out; deleting it, not blacklisted, and trying the next release",
                            req.tmdb_id,
                            short_hash(hash)
                        );
                        // Noted before the title is fetched again, which the removal does.
                        let title = (crate::vfs::MediaType::from(req.kind), req.tmdb_id);
                        let dropped = (title, hash.to_ascii_lowercase());
                        self.dropped_for_their_kind().insert(dropped.clone());
                        let why = Removal::SetAside("is of a kind an admin ruled out");
                        let removed = self.remove(config, hash, ids, &settling, why, &mut deleted);
                        if !removed.await {
                            self.dropped_for_their_kind().remove(&dropped);
                        }
                        continue;
                    }
                    if self
                        .record_verified(
                            hash,
                            &settling,
                            &info,
                            &selected_path,
                            unverified,
                            Said {
                                corrections: corrected,
                                turned_away,
                                prefs: &config.acquisition.prefs,
                            },
                        )
                        .await
                    {
                        info!(
                            "observe: tmdb {} hash {} verified ({}{})",
                            req.tmdb_id,
                            short_hash(hash),
                            file_name,
                            if unverified { ", tracks unchecked" } else { "" }
                        );
                        self.verify_attempts.lock().await.remove(hash);
                    }
                }
                VerifyResult::Defer { .. } => {
                    // Record the deferred attempt + when we probed (drives the back-off gate above).
                    // Crucially we do NOT accept-unverified: the record stays Pending (so the upgrade
                    // engine's Verified gate skips it and the VFS keeps the prior selection), is
                    // re-probed on the back-off, and is replaced only by a re-probe that still defers
                    // past the deadline. This prevents freezing a wrong-language release into the
                    // library.
                    let now = now_secs();
                    let mut m = self.verify_attempts.lock().await;
                    let st = m.entry(hash.to_string()).or_insert(DeferState {
                        attempts: 0,
                        last_probe_at: now,
                        first_defer_at: now,
                    });
                    st.attempts += 1;
                    st.last_probe_at = now;
                    let (attempts, first_defer_at) = (st.attempts, st.first_defer_at);
                    drop(m);
                    // Hard deadline: still unfetchable past `VERIFY_DEADLINE_SECS` since it was added,
                    // and deferring for at least `VERIFY_DEADLINE_MIN_DEFER` itself → effectively
                    // broken; replace it (blacklist + re-acquire), bounded by the blacklist so it
                    // can't churn.
                    if attempts >= MAX_VERIFY_ATTEMPTS
                        && now.saturating_sub(rec.added_at) > VERIFY_DEADLINE_SECS
                        && now.saturating_sub(first_defer_at) >= VERIFY_DEADLINE_MIN_DEFER.as_secs()
                    {
                        self.reject(
                            config,
                            hash,
                            ids,
                            &settling,
                            "ProbeUnfetchable",
                            &mut deleted,
                        )
                        .await;
                    } else {
                        debug!(
                            "observe: tmdb {} hash {} probe deferred (attempt {}) — CDN transient, will re-probe",
                            req.tmdb_id, short_hash(hash), attempts
                        );
                    }
                }
                VerifyResult::Reject(reason) => {
                    self.reject(config, hash, ids, &settling, reason, &mut deleted)
                        .await;
                }
            }
        }

        // Bound the in-memory maps to live torrents / owned hashes (avoid unbounded growth
        // when torrents disappear from the listing).
        let live_ids: std::collections::HashSet<&str> =
            torrents.iter().map(|t| t.id.as_str()).collect();
        // An id-keyed bound for the info-fetch failure timer (dropped when a torrent leaves the
        // listing, so it can't grow unbounded as ids churn).
        self.info_fail_since
            .lock()
            .await
            .retain(|tid, _| live_ids.contains(tid.as_str()));
        let owned_hashes: std::collections::HashSet<&str> = records
            .iter()
            .filter(|(_, rec)| rec.counts())
            .map(|(h, _)| h.as_str())
            .collect();
        self.verify_attempts
            .lock()
            .await
            .retain(|h, _| owned_hashes.contains(h.as_str()));
        // Bound `validate_fails` to owned hashes too — a stale per-hash count from a prior lifecycle
        // would otherwise let a single transient validate blip on a re-acquired hash trip the
        // two-strikes reap on its first tick (see `observe_prunes_stale_validate_fails_for_unowned_hash`).
        self.validate_fails
            .lock()
            .await
            .retain(|h, _| owned_hashes.contains(h.as_str()));
        // And the download progress, for a copy whose record another job removed.
        self.downloads()
            .retain(|h, _| owned_hashes.contains(h.as_str()));
        deleted
    }

    /// Rule 45 for `hash`, a torrent a move brought over that `observe` has no copy to check by
    /// (decision 5), listed as `t`: once the debrid service has all of it, its record is marked
    /// `Verified` and the quality of its copy unchecked (`Store::settle_unchecked`), so the
    /// upgrade pass may replace it with a checked copy. A lapsed copy added directly that
    /// `acquire` added back while it was `Verified` (`re_added_unchecked`) is marked `Verified`
    /// again as it was (`Store::settle_re_added`). While it still comes in it waits; one stuck for
    /// the stall timeout was given up before it got here, as any copy is.
    async fn settle_unchecked(
        &self,
        hash: &str,
        t: &crate::rd_client::Torrent,
        settling: &Settling<'_>,
    ) {
        if t.status != "downloaded" {
            debug!(
                "observe: hash {} downloading (status={:?}, progress={:.0}%), nothing to check — waiting",
                short_hash(hash), t.status, t.progress
            );
            return;
        }
        if re_added_unchecked(settling.rec) {
            match self.store.settle_re_added(hash.to_string()).await {
                Ok(true) => {
                    info!(
                        "observe: hash {} verified again unchecked (added directly, and added back while it was settled)",
                        short_hash(hash)
                    )
                }
                Ok(false) => debug!(
                    "observe: hash {} vanished before it was verified",
                    short_hash(hash)
                ),
                Err(e) => {
                    warn!(
                        "observe: hash {} could not be marked verified ({e}); retrying next tick",
                        short_hash(hash)
                    )
                }
            }
            return;
        }
        match self.store.settle_unchecked(hash.to_string()).await {
            Ok(true) => {
                info!(
                    "observe: hash {} verified unchecked (DMM did not fetch it for a title, and no copy of a listed title in it could be checked)",
                    short_hash(hash)
                )
            }
            Ok(false) => debug!(
                "observe: hash {} vanished before it was verified",
                short_hash(hash)
            ),
            Err(e) => {
                warn!(
                    "observe: hash {} could not be marked verified ({e}); retrying next tick",
                    short_hash(hash)
                )
            }
        }
    }

    /// [`Self::remove`] of `hash` with its hash blacklisted for `reason`: a check of the torrent
    /// failed, or the debrid service reports it dead.
    async fn reject(
        &self,
        config: &crate::config::Config,
        hash: &str,
        torrent_ids: &[&str],
        settling: &Settling<'_>,
        reason: &str,
        deleted: &mut std::collections::HashSet<String>,
    ) -> bool {
        let why = Removal::Blacklisted(reason);
        self.remove(config, hash, torrent_ids, settling, why, deleted)
            .await
    }

    /// [`Self::fail_and_reacquire`] of `hash`, settled as `settling`, for `observe` under its
    /// `config`, noting in `deleted` a hash whose listed torrents it deleted. `why` says whether the
    /// hash is blacklisted. Returns whether the removal went through (every delete succeeded). A
    /// removed copy has no download progress, whether or not the removal went through. Once it went
    /// through, while fetching is on, the reconcile job and the episode monitor are woken when the
    /// removal leaves a title to them: every title the torrent held but the one fetched again at
    /// once ([`fetched_again_at_once`]), and the title it was fetched for when the record no longer
    /// holds it. They fetch each listed one, and nothing for a title nobody lists (rule 38). The
    /// title fetched again at once is not left to them, even when it is leaving and nothing is
    /// fetched for it.
    async fn remove(
        &self,
        config: &crate::config::Config,
        hash: &str,
        torrent_ids: &[&str],
        settling: &Settling<'_>,
        why: Removal<'_>,
        deleted: &mut std::collections::HashSet<String>,
    ) -> bool {
        let pick_reason = match why {
            Removal::Blacklisted(reason) => reason,
            // A pick removed for no check's reason fails with the pick job's generic one.
            Removal::SetAside(_) => crate::picking::GONE,
        };
        let why = (why, pick_reason);
        self.remove_as(config, hash, torrent_ids, settling, why, deleted)
            .await
    }

    /// The pick's copy `hash`, settled as `settling`, removed unblacklisted for `reason` as
    /// `upgrade::stage_pick` discards a staged pick it turns down (rule 13 and decision 8 of the
    /// releases plan): its files span seasons, or its tracks could not be read (ruling 18). The pick
    /// fails for `reason`, and nothing is fetched in its place.
    async fn remove_pick(
        &self,
        config: &crate::config::Config,
        hash: &str,
        torrent_ids: &[&str],
        settling: &Settling<'_>,
        reason: &str,
        deleted: &mut std::collections::HashSet<String>,
    ) -> bool {
        let why = (Removal::SetAside("was turned down by its checks"), reason);
        self.remove_as(config, hash, torrent_ids, settling, why, deleted)
            .await
    }

    /// [`Self::remove`] with `(why, pick_reason)`: why the copy goes, and the reason a pick the
    /// torrent is the copy of fails for.
    async fn remove_as(
        &self,
        config: &crate::config::Config,
        hash: &str,
        torrent_ids: &[&str],
        settling: &Settling<'_>,
        (why, pick_reason): (Removal<'_>, &str),
        deleted: &mut std::collections::HashSet<String>,
    ) -> bool {
        self.forget_downloading(hash);
        let removed = self
            .fail_and_reacquire(config, hash, torrent_ids, settling, why)
            .await;
        if removed && !torrent_ids.is_empty() {
            deleted.insert(hash.to_ascii_lowercase());
        }
        if let Some(pick) = settling.pick.filter(|_| removed) {
            self.fail_pick(pick, pick_reason).await;
        }
        let req = &settling.req;
        let fetched_again = fetched_again_at_once(settling).then_some((req.kind, req.tmdb_id));
        let leaves_a_title = !settling.holds_title
            || settling
                .rec
                .titles
                .iter()
                .any(|t| Some((t.kind, t.tmdb_id)) != fetched_again);
        if removed && leaves_a_title && self.fetching_enabled() {
            debug!(
                "observe: {} leaves titles to the reconcile job; waking it",
                short_hash(hash)
            );
            self.reconcile_nudge.send_modify(|n| *n = n.wrapping_add(1));
        }
        removed
    }

    /// Whether so many finished torrents of the listing `torrents` have lost their files at once
    /// ([`crate::rd_client::Torrent::lost`]) that the debrid service itself is at fault: more than
    /// [`MANY_LOST`] and more than a tenth. None of them is removed then. Logged when it begins.
    fn too_many_lost(&self, torrents: &[crate::rd_client::Torrent]) -> bool {
        let finished = torrents.iter().filter(|t| t.status == "downloaded");
        let (all, lost) = finished.fold((0usize, 0usize), |(all, lost), t| {
            (all + 1, lost + usize::from(t.lost))
        });
        let too_many = lost > MANY_LOST && lost * 10 > all;
        let already = (self.many_lost).swap(too_many, std::sync::atomic::Ordering::SeqCst);
        if too_many && !already {
            warn!("observe: the debrid service says it has lost the files of {lost} of {all} torrents; removing none of them for that");
        }
        too_many
    }

    /// Whether the debrid service refuses a link to the largest video file of the torrent `t`, whose
    /// files it says it has lost. Asked at most once in [`LOST_ASKED_EVERY`]; in between, and when
    /// the answer says nothing of the torrent, it is `false` and the torrent stays.
    async fn has_no_link(&self, t: &crate::rd_client::Torrent) -> bool {
        {
            let mut asked = self.lost_asked_at.lock().await;
            asked.retain(|_, at| at.elapsed() < LOST_ASKED_EVERY);
            if asked.contains_key(&t.id) {
                return false;
            }
            asked.insert(t.id.clone(), Instant::now());
        }
        let info = match self.provider.get_torrent_info(&t.id).await {
            Ok(info) => info,
            Err(e) => {
                debug!(
                    "observe: the files of {}, which the debrid service lost, could not be listed ({e}); asking again later",
                    short_hash(&t.hash)
                );
                return false;
            }
        };
        let videos = crate::vfs::emittable_video_files(&info);
        let Some(video) = videos.iter().max_by_key(|f| f.bytes) else {
            debug!(
                "observe: {}, listed as lost, lists no video file to ask a link for; leaving it",
                short_hash(&t.hash)
            );
            return false;
        };
        let locator = locator_for(&info, &t.hash, &video.path);
        self.provider.invalidate(&locator).await;
        match self.provider.resolve_url(&locator).await {
            Err(AppError::Unavailable) => true,
            Ok(_) => {
                debug!(
                    "observe: {} is listed as lost but still gives a link; leaving it",
                    short_hash(&t.hash)
                );
                false
            }
            Err(e) => {
                debug!(
                    "observe: a link to {}, which is listed as lost, could not be asked for ({e}); asking again later",
                    short_hash(&t.hash)
                );
                false
            }
        }
    }

    /// Remove the torrent `hash` that `observe` settles as `settling`: delete it from the provider
    /// under every listing id in `torrent_ids` (empty = absent from the listing, nothing to
    /// delete), then blacklist it for the title it was checked against when `why` says so (not a
    /// set set aside, rule 35, nor a release of a ruled-out kind), drop its record and mark the hash
    /// removed, and fetch that title again under `config`, the configuration `observe` started with
    /// (unless fetching is off, see [`Self::set_fetching_enabled`]). A settled torrent added
    /// directly was fetched for no title, and a record that no longer holds the title it was fetched
    /// for has nothing to search by, so nothing is fetched for them here
    /// ([`fetched_again_at_once`]). Returns `false` when a delete
    /// failed: then nothing else happens, and the state that led to the rejection (the stuck time,
    /// the info-failure timer, the probe back-off) is kept, so the next `observe` that sees the
    /// hash in that state rejects it again and retries the delete.
    async fn fail_and_reacquire(
        &self,
        config: &crate::config::Config,
        hash: &str,
        torrent_ids: &[&str],
        settling: &Settling<'_>,
        why: Removal<'_>,
    ) -> bool {
        let req = &settling.req;
        match why {
            Removal::Blacklisted(reason) => warn!(
                "owned torrent {} failed ({}) — blacklist + re-acquire",
                short_hash(hash),
                reason
            ),
            Removal::SetAside(why) if settling.pick.is_some() => info!(
                "observe: the pick {} {why}; deleting it, not blacklisted",
                short_hash(hash)
            ),
            Removal::SetAside(why) => info!(
                "owned torrent {} {why} — set aside for tmdb {}, not blacklisted",
                short_hash(hash),
                req.tmdb_id
            ),
        }
        // Delete the provider torrent BEFORE dropping the store records (the `execute_remove`
        // ordering), under every listing id of the hash (a retried add or a manual re-add can list
        // it twice). If any delete fails, KEEP the records so a later `observe` retries the delete
        // rather than leaving a present-but-untracked torrent behind; the kept record is what stops
        // `record_mirror_owned` re-adopting it (the mirror never adopts an owned hash).
        let mut removed = true;
        for id in torrent_ids {
            if let Err(e) = self.provider.delete_torrent(id).await {
                warn!(
                    "observe: delete_torrent {} ({}) failed: {}; the delete is retried on a later tick",
                    id, short_hash(hash), e
                );
                removed = false;
            }
        }
        if !removed {
            return false;
        }
        for id in torrent_ids {
            self.info_fail_since.lock().await.remove(*id);
        }
        self.verify_attempts.lock().await.remove(hash);
        // Blacklist only once the torrent is gone: the entry records a completed removal, and until
        // then the kept record (not the blacklist) is what stops the mirror re-adopting the torrent.
        // A kept `Pending` record may also still settle `Verified` (a stalled download that resumes,
        // a probe that recovers). A `Pending` copy recorded as added directly is one an account
        // move brought over or a lapsed one `acquire` re-added; for it, and for a settled copy added
        // directly that is given up as stuck, a non-"Dead" entry written before the failed delete
        // would let `record_mirror_owned`'s phantom reaper drop that present copy. A set set aside
        // is not blacklisted: it waits as the last resort (rule 35).
        if let Removal::Blacklisted(reason) = why {
            let _ = self
                .store
                .blacklist_add(req.kind, req.tmdb_id, hash.to_string(), reason, now_secs())
                .await;
        }
        // Whether the title is leaving is read here, while the reaped record still exists, and acted
        // on below. Once the record is forgotten the title may have none left, and a reconcile run
        // (`Store::clear_leaving_where_unowned`) may then drop its leaving time: a read after that
        // would take a leaving title for one that is not, and fetch a copy nothing would remove.
        let leaving = if fetched_again_at_once(settling) {
            Some(
                self.leaving_verdict(crate::vfs::MediaType::from(req.kind), req.tmdb_id)
                    .await,
            )
        } else {
            None
        };
        // Drop the torrent's record and every selection slot naming the hash (so the VFS stops
        // showing the dead release), and mark the hash removed, in one transaction: a failure
        // leaves all of it in place, never a slot serving a forgotten record. The torrent is
        // already gone, so a kept record is reaped again on a later tick. The mark keeps the
        // account mirror from taking the deleted torrent up from a later listing that still shows
        // it (TorBox's lags a delete by tens of seconds); a set set aside has no blacklist entry
        // that would.
        if let Err(e) = self
            .store
            .mark_removed_and_forget(hash.to_string(), now_secs())
            .await
        {
            warn!(
                "observe: dropping the records of reaped {} failed: {e}",
                short_hash(hash)
            );
        }
        #[cfg(test)]
        {
            let step = self.after_forget.lock().unwrap().take();
            if let Some(step) = step {
                step.await;
            }
        }
        // Rule 38: a settled torrent added directly was fetched for no title, and a record that no
        // longer holds the title it was fetched for has nothing to search it by. The jobs
        // [`Self::remove`] wakes fetch whatever is listed.
        let Some(leaving) = leaving else {
            debug!(
                "observe: reaped {} is fetched again for nothing at once; the woken jobs fetch what is listed",
                short_hash(hash)
            );
            return true;
        };
        // Re-acquire ONLY once the dead record was actually cleared (a failed delete returned above
        // with the record kept for the retry): adding a replacement then would leave the dead hash
        // present alongside a second torrent for the title, re-scraped on every stuck tick until the
        // delete succeeds. The re-acquire records the replacement as `Fetched`.
        //
        // SCOPE for a multi-episode pack: `req` carries only the single episode the record names
        // (the one an acquired pack was added for, a consolidated pack's S{n}E01 sentinel, or the
        // episode a pack that replaced another whole took over from it), so this immediately
        // restores that ONE episode, with whatever ranks best for it, possibly a single. The pack's
        // OTHER episodes (whose selection slots were cleared above) are left un-selected here — but
        // the pack is only reaped when the provider actually lost it, so those episodes were
        // already gone. Only `monitor_episodes` re-acquires the rest of the season (owned-episode
        // coverage via the `provides` union), and it runs only for a show a user's list wants and
        // only once first-start setup is finished: then the gap is bounded latency; for a show no
        // list wants nothing brings those episodes back. A show record naming no episode is left to
        // it entirely: there is no single episode to restore (see `acquire`).
        if requests_no_episode(req) {
            debug!(
                "observe: tmdb {} reaped {} names no episode; leaving re-acquisition to monitor_episodes",
                req.tmdb_id, short_hash(hash)
            );
            return true;
        }
        if !self.fetching_enabled() {
            debug!(
                "observe: tmdb {} reaped {}; no replacement is fetched until first-start setup is finished",
                req.tmdb_id, short_hash(hash)
            );
            return true;
        }
        // A title on no list is leaving, and is removed once its delay is over, so it gets no
        // replacement (the verdict read above, see [`Self::leaving_verdict`]).
        match leaving {
            LeavingVerdict::NotLeaving => {}
            LeavingVerdict::Listed(e) => {
                debug!(
                    "observe: tmdb {} reaped {}; its leaving time could not be read ({e}), but a user lists it, so it is not leaving and is replaced",
                    req.tmdb_id, short_hash(hash)
                );
            }
            LeavingVerdict::Leaving => {
                debug!(
                    "observe: tmdb {} reaped {}; the title is on no list and leaving, so no replacement is fetched",
                    req.tmdb_id, short_hash(hash)
                );
                return true;
            }
            LeavingVerdict::MayBeLeaving(e) => {
                warn!(
                    "observe: tmdb {} reaped {}; its leaving time could not be read ({e}) and no user lists it, so it may be leaving and no replacement is fetched",
                    req.tmdb_id, short_hash(hash)
                );
                return true;
            }
            LeavingVerdict::Unknown { leaving, lists } => {
                warn!(
                    "observe: tmdb {} reaped {}; neither its leaving time ({leaving}) nor the lists ({lists}) could be read, so no replacement is fetched now",
                    req.tmdb_id, short_hash(hash)
                );
                return true;
            }
        }
        let mut req = req.clone();
        // A show is searched by the IMDb id its translation in force was read under, so the search
        // translates the episode by the numbering the replacement is checked and placed by.
        if req.kind == MediaKind::Series {
            if let Some(imdb_id) = self.store.numberings().imdb_id_of(req.tmdb_id) {
                req.imdb_id = imdb_id.to_string();
            }
        }
        self.fill_missing_languages(&config.acquisition.prefs, &mut req)
            .await;
        // Promotes the next candidate (the bad hash is now blacklisted).
        let _ = self.acquire_under(config, req).await;
        true
    }

    /// Whether the title of a reaped copy is leaving, for [`Self::fail_and_reacquire`]. It asks
    /// about this one title only: it reads the title's own leaving row, so a row of another title
    /// that cannot be read does not matter. When that row cannot be read, a title some user lists is
    /// not leaving, since the store keeps a leaving time only while nobody lists the title, and a
    /// title nobody lists may be. When the lists cannot be read either, the verdict is unknown; no
    /// other job fetches for the title then, and once the tables read again the reconcile job
    /// fetches a listed movie the library lacks, and the episode monitor a listed show's episode.
    async fn leaving_verdict(
        &self,
        media_type: crate::vfs::MediaType,
        tmdb_id: u64,
    ) -> LeavingVerdict {
        match self
            .store
            .try_leaving_since(media_type.clone(), tmdb_id)
            .await
        {
            Ok(Some(_)) => LeavingVerdict::Leaving,
            Ok(None) => LeavingVerdict::NotLeaving,
            Err(leaving) => match self.store.try_title_is_listed(media_type, tmdb_id).await {
                Ok(true) => LeavingVerdict::Listed(leaving),
                Ok(false) => LeavingVerdict::MayBeLeaving(leaving),
                Err(lists) => LeavingVerdict::Unknown { leaving, lists },
            },
        }
    }

    /// Complete a stored request recorded without the title's TMDB languages (an account-mirror
    /// record: `spoken_languages` is `None` until the upgrade pass backfills it) before it is
    /// re-acquired. Under `AUDIO_LANGUAGE=original` ranking resolves the audio requirement against
    /// them and `observe` probes against them; with none, a dub could rank first and pass a probe
    /// that checks no language. The languages are persisted on the replacement's record. A failed
    /// lookup leaves the request as it is: `observe` then records the replacement's probe `Pass` as
    /// unchecked (see [`Self::audio_unchecked`]), so the upgrade pass replaces it with a checked copy.
    async fn fill_missing_languages(&self, prefs: &QualityPrefs, req: &mut AcquireRequest) {
        if prefs.audio != crate::config::AudioReq::Original || req.spoken_languages.is_some() {
            return;
        }
        match self.validator.title_languages(req.tmdb_id, req.kind).await {
            Some(langs) => {
                debug!(
                    "observe: tmdb {} languages looked up for the re-acquire (original {:?}, spoken {:?})",
                    req.tmdb_id, langs.original_language, langs.spoken_languages
                );
                if req.original_language.is_none() {
                    req.original_language = langs.original_language;
                }
                req.spoken_languages = Some(langs.spoken_languages);
            }
            None => debug!(
                "observe: tmdb {} languages unknown; re-acquiring with the recorded ones",
                req.tmdb_id
            ),
        }
    }

    /// Whether the names of a release tag it with the wrong audio language for `req`'s title
    /// ([`release::wrong_audio_language`], under the audio requirement `acquire` ranks with): its
    /// torrent name and `file_path`, the file `observe` picked, name audio languages and none is
    /// one the title wants. `observe` asks it of a release whose tracks it couldn't read. A language
    /// word in the title itself is no evidence (every release of "Russian Doll" carries `Russian`),
    /// so the languages the title's own words tag don't count.
    fn named_wrong_audio(
        &self,
        prefs: &QualityPrefs,
        info: &TorrentInfo,
        file_path: &str,
        req: &AcquireRequest,
    ) -> bool {
        let prefs = prefs.with_resolved_audio(
            req.original_language.as_deref(),
            req.spoken_languages.as_deref().unwrap_or_default(),
        );
        let parse_names = |name: &str, description: &str| {
            release::parse(&release::RawCandidate {
                name: name.to_string(),
                description: description.to_string(),
                info_hash: String::new(),
                file_idx: None,
                file_name: None,
            })
        };
        let in_title = parse_names(&req.metadata.title, "").languages;
        let mut named = parse_names(torrent_name_of(info), file_path);
        named.languages.retain(|l| !in_title.contains(l));
        release::wrong_audio_language(&named, &prefs)
    }

    /// Whether a probe of a file for `req` checked no audio language at all ([`audio_unchecked`]).
    /// The upgrade engine asks the same, with the prefs of its own pass, before it stages or adopts
    /// anything (`upgrade::staging_probe`).
    pub(crate) fn audio_unchecked(&self, prefs: &QualityPrefs, req: &AcquireRequest) -> bool {
        audio_unchecked(prefs, req)
    }

    /// Whether a single-film release of `req`'s film is still untried (rule 35): one the search
    /// returns, ranked as `acquire` ranks it, off the title's blacklist and not in `turned_away` for
    /// it, that neither its search result nor an earlier file list shows to be a set, and that
    /// `acquire` would add (`not_addable` says which it would not: one in the account or still
    /// coming in, or one the library records for another title). A search that fails tells nothing
    /// and answers `false`, so the set is checked as it is.
    async fn single_film_untried(
        &self,
        config: &crate::config::Config,
        req: &AcquireRequest,
        turned_away: &crate::turned_away::TurnedAway,
        not_addable: impl Fn(&str) -> bool,
    ) -> bool {
        match self
            .scrape_and_rank(&config.acquisition.prefs, req, turned_away)
            .await
        {
            Ok(Scraped {
                ranked, shown_sets, ..
            }) => ranked.iter().any(|cand| {
                let hash = cand.info_hash.to_ascii_lowercase();
                !shown_sets.contains(&hash) && !self.is_known_set(&hash) && !not_addable(&hash)
            }),
            Err(e) => {
                debug!(
                    "observe: tmdb {} — the search for a single-film release failed ({}); checking the set as it is",
                    req.tmdb_id, e
                );
                false
            }
        }
    }

    /// After adding a NEW hash for `req`, reap a DIFFERENT torrent's record for this EXACT slot that
    /// has lapsed off the provider (absent from `present`). The reaped record is any record for the
    /// exact slot, however it arrived: fetched by DMM or added directly. `dedup`/`observe` ignore an
    /// absent hash, and the only other absent-record reaper (`reap_absent_mirror_owned`) is for
    /// copies added directly only and daily, so a fetched copy's lapse would otherwise linger as a
    /// `Verified`-but-absent zombie until the daily upgrade or the removal of its title once nobody
    /// lists it, while a mirror lapse is merely cleaned sooner here than on the next daily prune.
    /// Store-only — the torrent is already gone, so there is no provider delete and no
    /// stream to interrupt (hence no idle-gate). Conservative to avoid ever reaping a live record:
    /// only an EXACT slot supersede is reaped: for a movie, a record that holds the film's copy, or,
    /// its files unread, the film as its one title (one that holds the film only beside another
    /// title's copy is not its copy); for an episode, a record that supplies that one episode of the
    /// show and no other. A pack covering other episodes, any still-present copy, a `Pending`
    /// record still in flight ([`in_flight`]: the listing may not show it yet), a record that only
    /// shows its torrent, and `new_hash` itself are all kept. So is a copy a pick request still open
    /// names, since the pick job bounds an open pick whose copy stays missing (ruling 30 of the
    /// releases plan). A copy only a live mark names is reaped like any other: its mark goes with
    /// its slot, and nothing else would ever end it. A read of the requests that fails reaps
    /// nothing. `present` must be a confirmed, non-empty listing (the caller
    /// guards off an unknown/empty one, like `observe`).
    async fn reap_lapsed_superseded(
        &self,
        req: &AcquireRequest,
        new_hash: &str,
        present: &std::collections::HashSet<String>,
        dead_timeout: Duration,
    ) {
        let picked = match self.store.try_pick_requests().await {
            Ok(requests) => requests
                .into_iter()
                .filter(|r| !matches!(r.state, crate::picking::PickState::Failed { .. }))
                .map(|r| r.hash.to_ascii_lowercase())
                .collect::<std::collections::HashSet<String>>(),
            Err(e) => {
                warn!(
                    "acquire: tmdb {} — the pick requests could not be read ({e}); reaping no lapsed copy",
                    req.tmdb_id
                );
                return;
            }
        };
        for (hash, rec) in self.store.all_torrents().await {
            if hash.eq_ignore_ascii_case(new_hash) || !rec.counts() {
                continue;
            }
            if picked.contains(&hash.to_ascii_lowercase()) {
                continue;
            }
            let same_slot = match (req.kind, req.season, req.episode) {
                (MediaKind::Series, Some(s), Some(e)) => {
                    rec.holds(MediaKind::Series, req.tmdb_id)
                        && rec.episodes_of(req.tmdb_id) == [(s, e)]
                }
                (MediaKind::Movie, _, _) => {
                    rec.film_copy(req.tmdb_id).is_some()
                        || matches!(rec.titles.as_slice(), [only]
                            if only.kind == MediaKind::Movie && only.tmdb_id == req.tmdb_id)
                }
                _ => false,
            };
            if !same_slot {
                continue;
            }
            if present.contains(&hash.to_ascii_lowercase()) {
                continue; // still present on the provider → keep
            }
            if in_flight(rec.status, rec.added_at, now_secs(), dead_timeout) {
                // A young `Pending` add the listing may not show yet: keep it (`observe` reaps it
                // if it is still absent past the dead timeout).
                continue;
            }
            debug!(
                "acquire: tmdb {} — reaping lapsed superseded owned {} (replaced by {})",
                req.tmdb_id,
                short_hash(&hash),
                short_hash(new_hash)
            );
            // One transaction for the record and its slots (`forget_torrent`).
            if let Err(e) = self.store.forget_torrent(hash.clone()).await {
                warn!(
                    "acquire: tmdb {} — dropping the records of lapsed {} failed: {}",
                    req.tmdb_id,
                    short_hash(&hash),
                    e
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AudioReq, SubReq};
    use crate::provider::MockProvider;
    use crate::rd_client::{AddMagnetResponse, TorrentFile, TorrentInfo as TI};
    use crate::release::RawCandidate;
    use crate::scraper::MockScraper;
    use crate::torrents::Origin;
    use crate::vfs::{MediaMetadata, MediaType};

    #[test]
    fn an_outcome_names_its_release_by_eight_characters_in_a_log_line() {
        let hash = "abf2c46e0bce83ab23895c1c3a8def560931419f";
        assert_eq!(
            AcquireOutcome::Acquired(hash.into()).to_string(),
            "Acquired(abf2c46e)"
        );
        assert_eq!(
            AcquireOutcome::Pending(hash.into()).to_string(),
            "Pending(abf2c46e)"
        );
        assert_eq!(
            AcquireOutcome::ProviderBusy.to_string(),
            format!("{:?}", AcquireOutcome::ProviderBusy)
        );
    }

    #[test]
    fn a_film_fetch_selects_the_largest_video_so_acquire_and_observe_agree() {
        // Rule 34: `acquire` selects and `observe` checks the SAME film file,
        // `placing::fetch_target`'s, which takes no hint and, in a torrent with one feature, is the
        // largest video. A hint/index-driven selector (the old behaviour) could pick a smaller
        // SAMPLE, leaving the file observe checks unselected → a broken locator → a stuck Pending.
        let info = TI {
            files: vec![
                TorrentFile {
                    id: 1,
                    path: "Movie.2020.SAMPLE.mkv".into(),
                    bytes: 50_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 2,
                    path: "Movie.2020.1080p.x265.mkv".into(),
                    bytes: 8_000_000_000,
                    selected: 1,
                },
            ],
            ..Default::default()
        };
        // The feature (largest video) is always chosen — never the smaller sample.
        assert_eq!(select_ids_for(&info, &req(), &[]), vec![2]);
    }

    /// Rule 16 at the add: a fetch for a film selects the file the release's corrections place on
    /// it, though no file's name gives the film and a larger feature is there.
    #[test]
    fn the_corrected_file_is_the_one_selected_at_the_add() {
        let info = TI {
            files: vec![
                TorrentFile {
                    id: 1,
                    path: "Skyfall.2012.1080p.mkv".into(),
                    bytes: 9_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 2,
                    path: "Casino.Royale.2006.1080p.mkv".into(),
                    bytes: 8_000_000_000,
                    selected: 1,
                },
            ],
            ..Default::default()
        };
        let corrections = [crate::corrections::fixtures::correction(
            "Casino.Royale.2006.1080p.mkv",
            8_000_000_000,
            crate::torrents::Placement::Film { tmdb_id: 36557 },
            crate::torrents::Placement::Film { tmdb_id: 27205 },
        )];
        assert_eq!(select_ids_for(&info, &req(), &[]), Vec::<u32>::new());
        assert_eq!(select_ids_for(&info, &req(), &corrections), vec![2]);
    }

    #[test]
    fn count_feature_videos_excludes_sub_floor_sample() {
        // The ~700MB `FEATURE_MIN_BYTES` floor distinguishes a real feature from a bundled sample.
        // The sub-floor file here is a VALID video (a neutral name, so `is_video_file` accepts it —
        // a name like "sample.mkv" would be rejected by `is_video_file` regardless of size, which
        // would NOT exercise the floor): it is excluded purely because it falls below the byte floor,
        // so a feature + a small clip reads as ONE feature (not a multi-movie pack).
        let info = TI {
            files: vec![
                TorrentFile {
                    id: 1,
                    path: "Movie.2020.1080p.BluRay.mkv".into(),
                    bytes: 8_000_000_000, // > 700MB → a feature
                    selected: 1,
                },
                TorrentFile {
                    id: 2,
                    path: "Movie.2020.720p.WEBRip.mkv".into(),
                    bytes: 50_000_000, // < 700MB → below the floor, excluded
                    selected: 1,
                },
            ],
            ..Default::default()
        };
        assert_eq!(count_feature_videos(&info), 1);
    }

    #[test]
    fn count_feature_videos_counts_two_features_as_a_pack() {
        // Two >=floor videos = a multi-movie pack → the guard must see count == 2 so a movie request
        // never silently acquires a bundle of features (the reject gated on this floor in both
        // `acquire` and `upgrade`).
        let info = TI {
            files: vec![
                TorrentFile {
                    id: 1,
                    path: "Movie.A.2020.1080p.mkv".into(),
                    bytes: 4_000_000_000, // > 700MB → a feature
                    selected: 1,
                },
                TorrentFile {
                    id: 2,
                    path: "Movie.B.2021.1080p.mkv".into(),
                    bytes: 5_000_000_000, // > 700MB → a second feature
                    selected: 1,
                },
            ],
            ..Default::default()
        };
        assert_eq!(count_feature_videos(&info), 2);
    }

    #[test]
    fn locator_for_pairs_link_by_selected_position() {
        // The per-file CDN link is paired by position among the SELECTED files only — an unselected
        // file must NOT advance the link index, or playback resolves the wrong file's bytes.
        let info = TI {
            id: "tid".into(),
            hash: "h".into(),
            files: vec![
                TorrentFile {
                    id: 9,
                    path: "Unselected.mkv".into(),
                    bytes: 1,
                    selected: 0,
                },
                TorrentFile {
                    id: 5,
                    path: "A.mkv".into(),
                    bytes: 1,
                    selected: 1,
                },
                TorrentFile {
                    id: 6,
                    path: "B.mkv".into(),
                    bytes: 1,
                    selected: 1,
                },
            ],
            links: vec!["urlA".into(), "urlB".into()],
            ..Default::default()
        };
        // A is selected-position 0 (the unselected file does not consume a link slot).
        let a = locator_for(&info, "h", "A.mkv");
        assert_eq!(a.file_id, 5);
        assert_eq!(a.link.as_deref(), Some("urlA"));
        // B is selected-position 1, NOT 2 — only selected files advance the index.
        let b = locator_for(&info, "h", "B.mkv");
        assert_eq!(b.file_id, 6);
        assert_eq!(b.link.as_deref(), Some("urlB"));
        // A path that matches nothing → a safe default (file_id 0, no link).
        let missing = locator_for(&info, "h", "Nope.mkv");
        assert_eq!(missing.file_id, 0);
        assert_eq!(missing.link, None);
        // A provider with no per-file links (TorBox) → link None, but the file_id is still correct.
        let no_links = TI {
            links: vec![],
            ..info.clone()
        };
        let tb = locator_for(&no_links, "h", "B.mkv");
        assert_eq!(tb.file_id, 6);
        assert_eq!(tb.link, None);
    }

    fn store() -> Store {
        Store::in_memory()
    }
    /// An engine's configuration: `prefs`, `attempts` add attempts, a `stall_secs` stall timeout
    /// and a `dead_secs` dead timeout, each set as given (no clamp).
    fn config_with(
        prefs: QualityPrefs,
        attempts: u32,
        stall_secs: u64,
        dead_secs: u64,
    ) -> crate::config::ConfigHandle {
        let mut config = crate::config::Config::from_parts(
            None,
            Some("tb".into()),
            Some("k".into()),
            None,
            None,
            None,
        )
        .unwrap();
        config.acquisition.prefs = prefs;
        config.acquisition.max_acquire_attempts = attempts;
        config.acquisition.stall_timeout_secs = stall_secs;
        config.acquisition.acquire_dead_timeout_secs = dead_secs;
        crate::config::ConfigHandle::new(config)
    }
    fn prefs() -> QualityPrefs {
        QualityPrefs {
            audio: AudioReq::Original,
            subtitle: SubReq::None,
            points: Default::default(),
        }
    }
    fn meta() -> MediaMetadata {
        MediaMetadata {
            title: "Movie".into(),
            year: Some("2023".into()),
            media_type: MediaType::Movie,
            external_id: Some("tmdb:27205".into()),
        }
    }
    fn req() -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: meta(),
        }
    }
    fn cand(hash: &str, cached: bool) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("Movie.2023.1080p.x265{}", if cached { "\nRD+" } else { "" }),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some("Movie.2023.1080p.x265.mkv".into()),
        }
    }
    /// Like [`provider_returning`] for a FRESH add: the account listing does not hold the hash yet
    /// (`acquire` never adds a hash already in the account that the title doesn't own).
    fn provider_adding(status: &str, hash: &str) -> Arc<dyn DebridProvider> {
        Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: format!("tid_{hash}"),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: format!("tid_{hash}"),
                hash: hash.into(),
                status: status.into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        })
    }
    fn provider_returning(status: &str, hash: &str) -> Arc<dyn DebridProvider> {
        Arc::new(MockProvider {
            // List the torrent so `get_torrents()` reports the hash as PRESENT — an owned+present
            // title short-circuits as idempotent, whereas an owned-but-absent (lapsed) one re-adds.
            torrents: vec![torrent(&format!("tid_{hash}"), hash, status, 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: format!("tid_{hash}"),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: format!("tid_{hash}"),
                hash: hash.into(),
                status: status.into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        })
    }

    /// `true` → `Match`, `false` → `Mismatch`.
    struct OkValidator(bool);
    #[async_trait]
    impl TitleValidator for OkValidator {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            if self.0 {
                TitleCheck::Match
            } else {
                TitleCheck::Mismatch
            }
        }
    }
    /// Validator that returns `Mismatch` for its first `fail_first` calls, then `Match` — a one-tick
    /// mismatch glitch, then recovery.
    struct FailThenPassValidator {
        fail_first: u32,
        calls: std::sync::atomic::AtomicU32,
    }
    #[async_trait]
    impl TitleValidator for FailThenPassValidator {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n >= self.fail_first {
                TitleCheck::Match
            } else {
                TitleCheck::Mismatch
            }
        }
    }
    /// Validator for a TMDB outage: every check is `Unavailable`. Counts its calls.
    #[derive(Default)]
    struct UnavailableValidator {
        calls: std::sync::atomic::AtomicU32,
    }
    #[async_trait]
    impl TitleValidator for UnavailableValidator {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            TitleCheck::Unavailable
        }
    }
    struct CannedProber(Result<Vec<Track>, ProbeError>);
    #[async_trait]
    impl Prober for CannedProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            self.0.clone().map(Probed::from)
        }
    }
    /// Records every URL it probes, then passes.
    #[derive(Default)]
    struct RecordingProber {
        urls: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Prober for RecordingProber {
        async fn probe(&self, url: &str) -> Result<Probed, ProbeError> {
            self.urls.lock().unwrap().push(url.to_string());
            Ok(Probed::default())
        }
    }
    /// Hash-aware provider for end-to-end re-acquire tests: `add_magnet` derives the torrent id from
    /// the magnet's infohash and `get_torrent_info` returns a downloaded single-file movie for that
    /// hash — so a blacklist→re-scrape→add-next-candidate round-trip resolves a DIFFERENT hash than
    /// the original (unlike `provider_returning`, which is pinned to one hash).
    #[derive(Debug, Default)]
    struct HashAwareProvider {
        deleted: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait]
    impl DebridProvider for HashAwareProvider {
        fn name(&self) -> &'static str {
            "hashaware"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            Ok(vec![])
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
            let hash = id.strip_prefix("tid_").unwrap_or(id).to_string();
            Ok(TI {
                id: id.to_string(),
                hash,
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            })
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            let hash = magnet.rsplit("btih:").next().unwrap_or("").to_string();
            Ok(AddMagnetResponse {
                id: format!("tid_{hash}"),
                uri: String::new(),
            })
        }
        async fn select_files(&self, _t: &str, _f: &str) -> Result<(), reqwest::Error> {
            Ok(())
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            self.deleted.lock().unwrap().push(t.to_string());
            Ok(())
        }
        async fn resolve_url(
            &self,
            _l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            Ok("https://cdn/file".into())
        }
        async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
    }

    fn engine(
        provider: Arc<dyn DebridProvider>,
        scraper: Arc<dyn Scraper>,
        validator: Arc<dyn TitleValidator>,
        prober: Arc<dyn Prober>,
        store: Store,
    ) -> AcquisitionEngine {
        AcquisitionEngine::new(
            provider,
            scraper,
            validator,
            prober,
            store,
            config_with(prefs(), 5, 1800, 600),
        )
    }

    fn engine_dead(
        provider: Arc<dyn DebridProvider>,
        scraper: Arc<dyn Scraper>,
        validator: Arc<dyn TitleValidator>,
        prober: Arc<dyn Prober>,
        store: Store,
        dead_secs: u64,
    ) -> AcquisitionEngine {
        AcquisitionEngine::new(
            provider,
            scraper,
            validator,
            prober,
            store,
            config_with(prefs(), 5, 1800, dead_secs),
        )
    }

    fn torrent(id: &str, hash: &str, status: &str, progress: f64) -> crate::rd_client::Torrent {
        crate::rd_client::Torrent {
            id: id.into(),
            hash: hash.into(),
            status: status.into(),
            progress,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn acquire_records_pending_and_quality_optimistically() {
        let st = store();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let eng = engine(
            provider_adding("downloaded", "h1"),
            scraper,
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(req()).await;
        assert_eq!(
            out,
            AcquireOutcome::Pending("h1".into()),
            "acquire is optimistic: always Pending"
        );
        let rec = st.get_owned("h1".into()).await.unwrap();
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(rec.origin, Origin::Fetched);
        assert!(
            rec.quality.unwrap().cached,
            "cached candidate's quality recorded"
        );
        assert!(
            st.all_staging_intents().await.is_empty(),
            "a recorded add leaves no staging intent"
        );
        assert_eq!(
            st.authoritative_meta("h1".into())
                .await
                .unwrap()
                .external_id
                .as_deref(),
            Some("tmdb:27205")
        );
    }

    /// Two cached candidates: `h1` (REMUX, ranked first) and `h2` (WEB).
    fn two_ranked_candidates() -> Vec<RawCandidate> {
        vec![
            RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Movie.2023.1080p.REMUX.x265\nRD+".into(),
                info_hash: "h1".into(),
                file_idx: Some(0),
                file_name: Some("Movie.2023.1080p.REMUX.mkv".into()),
            },
            RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Movie.2023.1080p.WEB.x265\nRD+".into(),
                info_hash: "h2".into(),
                file_idx: Some(0),
                file_name: Some("Movie.2023.1080p.WEB.mkv".into()),
            },
        ]
    }

    /// An engine over `scraper` and `store` with no resolution on "Never", and the list of hashes its
    /// provider was asked to add.
    fn engine_to_2160(
        scraper: Arc<dyn Scraper>,
        store: Store,
    ) -> (AcquisitionEngine, Arc<std::sync::Mutex<Vec<String>>>) {
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..Default::default()
        });
        let mut prefs = prefs();
        (prefs.points).turn_limit(crate::config::MaxResolution::P2160);
        let eng = AcquisitionEngine::new(
            provider,
            scraper,
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            store,
            config_with(prefs, 5, 1800, 600),
        );
        (eng, added)
    }

    /// A cached x265 candidate of `resolution`, such as `2160p`.
    fn cand_at(hash: &str, resolution: &str) -> RawCandidate {
        RawCandidate {
            name: format!("Torrentio\n{resolution}"),
            description: format!("Movie.2023.{resolution}.x265\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("Movie.2023.{resolution}.x265.mkv")),
        }
    }

    // Brief, Step 1
    #[tokio::test]
    async fn rank_candidates_returns_what_acquire_would_try_in_order() {
        // Two candidates, 1080p and 2160p, neither on "Never": the 2160p one is first.
        let st = store();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand_at("hash1080", "1080p"), cand_at("hash2160", "2160p")],
            ..Default::default()
        });
        let (engine, added) = engine_to_2160(scraper.clone(), st.clone());
        let req = req();
        let hashes = |ranked: Vec<ReleaseInfo>| -> Vec<String> {
            ranked.into_iter().map(|r| r.info_hash).collect()
        };
        let ranked = engine.rank_candidates(&req).await.unwrap();
        assert_eq!(
            ranked
                .iter()
                .map(|r| r.info_hash.as_str())
                .collect::<Vec<_>>(),
            vec!["hash2160", "hash1080"]
        );
        // One scrape, and nothing added or recorded.
        assert_eq!(scraper.asked(), vec!["tt1".to_string()]);
        assert!(added.lock().unwrap().is_empty());
        assert!(st.all_copies().await.is_empty());
        assert!(st.all_staging_intents().await.is_empty());
        // A scrape adds nothing, so fetching being off does not stop it.
        engine.set_fetching_enabled(false);
        assert_eq!(
            hashes(engine.rank_candidates(&req).await.unwrap()),
            hashes(ranked)
        );
        assert_eq!(scraper.call_count(), 2);
    }

    /// The engine takes its preferences from the configuration when it ranks, not from the
    /// configuration it was built with: once 2160p is taken off "Never", the 2160p candidate that
    /// was left out ranks first, for `rank_candidates` and for `acquire`.
    #[tokio::test]
    async fn the_engine_ranks_with_the_preferences_set_after_it_was_built() {
        let config = config_with(prefs(), 5, 1800, 600);
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand_at("hash1080", "1080p"), cand_at("hash2160", "2160p")],
            ..Default::default()
        });
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..Default::default()
        });
        let eng = AcquisitionEngine::new(
            provider,
            scraper,
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            store(),
            config.clone(),
        );
        let hashes = |ranked: Vec<ReleaseInfo>| -> Vec<String> {
            ranked.into_iter().map(|r| r.info_hash).collect()
        };
        assert_eq!(
            hashes(eng.rank_candidates(&req()).await.unwrap()),
            vec!["hash1080"]
        );

        let mut raised = (*config.get()).clone();
        let points = &mut raised.acquisition.prefs.points;
        points.turn_limit(crate::config::MaxResolution::P2160);
        config.set(raised);
        assert_eq!(
            hashes(eng.rank_candidates(&req()).await.unwrap()),
            vec!["hash2160", "hash1080"]
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("hash2160".into())
        );
        assert_eq!(*added.lock().unwrap(), vec!["hash2160".to_string()]);
    }

    /// A scraper offering `candidates` that, on its first `find`, sets `config` to `then`: a
    /// settings save that lands while an `acquire` scrapes.
    struct SavesOnFind {
        candidates: Vec<RawCandidate>,
        config: crate::config::ConfigHandle,
        then: std::sync::Mutex<Option<crate::config::Config>>,
    }

    #[async_trait]
    impl Scraper for SavesOnFind {
        async fn find(
            &self,
            _imdb_id: &str,
            _kind: MediaKind,
            _season: Option<u32>,
            _episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, AppError> {
            if let Some(then) = self.then.lock().unwrap().take() {
                self.config.set(then);
            }
            Ok(self.candidates.clone())
        }
    }

    /// Review focus 3: a save that lands in the middle of an `acquire` does not change that call's
    /// preferences. The call ranks with 2160p on "Never", as it was when it started, and adds the
    /// 1080p release; the next call starts with 2160p taken off it, and adds the 2160p one.
    #[tokio::test]
    async fn a_run_keeps_the_configuration_it_started_with() {
        let config = config_with(prefs(), 5, 1800, 600);
        let mut raised = (*config.get()).clone();
        let points = &mut raised.acquisition.prefs.points;
        points.turn_limit(crate::config::MaxResolution::P2160);
        let scraper = Arc::new(SavesOnFind {
            candidates: vec![cand_at("hash1080", "1080p"), cand_at("hash2160", "2160p")],
            config: config.clone(),
            then: std::sync::Mutex::new(Some(raised)),
        });
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..Default::default()
        });
        let eng = AcquisitionEngine::new(
            provider,
            scraper,
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            store(),
            config.clone(),
        );

        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("hash1080".into())
        );
        assert_eq!(
            config.get().acquisition.prefs.points.limit(),
            crate::config::MaxResolution::P2160,
            "the save landed during the call"
        );

        let mut other = req();
        other.tmdb_id = 999;
        other.imdb_id = "tt999".into();
        other.metadata.external_id = Some("tmdb:999".into());
        assert_eq!(
            eng.acquire(other).await,
            AcquireOutcome::Pending("hash2160".into())
        );
        assert_eq!(
            *added.lock().unwrap(),
            vec!["hash1080".to_string(), "hash2160".to_string()]
        );
    }

    // Notes, "Tests the brief does not list"
    #[tokio::test]
    async fn rank_candidates_leaves_out_a_candidate_on_the_titles_blacklist() {
        let st = store();
        st.blacklist_add(MediaKind::Movie, 27205, "H1".into(), "WrongTitle", 100)
            .await
            .unwrap();
        // An entry for another title leaves the candidate in.
        st.blacklist_add(MediaKind::Movie, 999, "h2".into(), "WrongTitle", 100)
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: two_ranked_candidates(),
            ..Default::default()
        });
        let (engine, _) = engine_to_2160(scraper, st);
        let ranked = engine.rank_candidates(&req()).await.unwrap();
        assert_eq!(
            ranked
                .iter()
                .map(|r| r.info_hash.as_str())
                .collect::<Vec<_>>(),
            vec!["h2"]
        );
    }

    #[tokio::test]
    async fn acquire_adds_nothing_when_the_listing_is_unavailable() {
        // Without the listing, presence can't be ruled out, so nothing is added (retry later).
        let st = store();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_get_torrents: true,
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: two_ranked_candidates(),
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(req()).await;
        assert_eq!(out, AcquireOutcome::TemporarilyUnavailable);
        assert!(added.lock().unwrap().is_empty());
    }

    fn dead_torrent(id: &str, hash: &str) -> crate::rd_client::Torrent {
        torrent(id, hash, "dead", 0.0)
    }

    /// With fetching disabled, `acquire` answers `TemporarilyUnavailable` without scraping or
    /// adding, and `observe` leaves an owned torrent the provider reports dead, record and all.
    /// Enabled again, the same `observe` reaps it and searches for a replacement.
    #[tokio::test]
    async fn with_fetching_disabled_acquire_adds_nothing_and_observe_leaves_a_dead_torrent() {
        let st = store();
        st.put_owned(
            "deadhash".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );

        eng.set_fetching_enabled(false);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
        eng.observe(&[dead_torrent("d1", "deadhash")]).await;
        assert!(deleted.lock().unwrap().is_empty());
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(scraper.call_count(), 0);
        assert!(st.get_owned("deadhash".into()).await.is_some());

        eng.set_fetching_enabled(true);
        eng.observe(&[dead_torrent("d1", "deadhash")]).await;
        assert_eq!(*deleted.lock().unwrap(), vec!["d1".to_string()]);
        assert!(st.get_owned("deadhash".into()).await.is_none());
        assert_eq!(scraper.call_count(), 1, "a replacement is searched for");
    }

    /// Owned records for `observe` with no provider: `Pending` copies whose torrents are listed
    /// downloaded (`aa`, `bb`) and downloading (`dd`), a `Verified` copy whose torrent is dead
    /// (`cc`) and a healthy `Verified` one (`ee`), all added long ago, and the listing taken while
    /// a provider was set, which lists every one of them.
    async fn records_for_an_empty_holder(
        st: &Store,
    ) -> (Vec<crate::rd_client::Torrent>, Vec<(String, OwnedStatus)>) {
        let records = [
            ("aa", OwnedStatus::Pending, "downloaded"),
            ("bb", OwnedStatus::Pending, "downloaded"),
            ("cc", OwnedStatus::Verified, "dead"),
            ("dd", OwnedStatus::Pending, "downloading"),
            ("ee", OwnedStatus::Verified, "downloaded"),
        ];
        let mut listing = Vec::new();
        for (hash, status, provider_status) in records {
            st.put_owned(
                hash.into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            listing.push(torrent(&format!("t_{hash}"), hash, provider_status, 50.0));
        }
        let kept = records
            .iter()
            .map(|(hash, status, _)| (hash.to_string(), *status))
            .collect();
        (listing, kept)
    }

    /// Whether every record of `kept` is still owned with its status, and the title's blacklist is
    /// empty.
    async fn nothing_forgotten(st: &Store, kept: &[(String, OwnedStatus)]) {
        for (hash, status) in kept {
            assert_eq!(
                st.get_owned(hash.clone()).await.map(|r| r.status),
                Some(*status),
                "{hash}"
            );
        }
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 27205)
            .await
            .is_empty());
    }

    /// With the provider holder empty, `observe` over owned records forgets, blacklists and
    /// replaces nothing, even with a zero dead timeout, which makes every reap that waits on one
    /// due at once: each delete it tries fails on the empty holder, and a failed delete keeps the
    /// record. The holder's error is never one a caller reads as a torrent gone.
    #[tokio::test]
    async fn observe_with_no_provider_set_forgets_and_deletes_nothing() {
        let st = store();
        let (listing, kept) = records_for_an_empty_holder(&st).await;
        let holder = Arc::new(crate::connections::SwitchProvider::new(None));
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h9", true)],
            ..Default::default()
        });
        let eng = engine_dead(
            holder.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0,
        );
        for _ in 0..2 {
            assert!(eng.observe(&listing).await.is_empty());
        }
        nothing_forgotten(&st, &kept).await;
        assert_eq!(scraper.call_count(), 0, "no replacement is searched for");
        assert!(
            holder.refused_calls() > 0,
            "the calls were made, and failed"
        );
    }

    /// The provider is cleared in the middle of an `observe`, by the first call of the run (a
    /// `Pending` copy's file list, which finishes on the old client). The calls that follow fail,
    /// and nothing is forgotten, blacklisted, deleted or replaced.
    #[tokio::test]
    async fn observe_with_the_provider_cleared_mid_run_forgets_and_deletes_nothing() {
        /// Clears `holder` at its first file-list request, then answers it from `inner`.
        #[derive(Debug)]
        struct ClearsTheHolder {
            inner: MockProvider,
            holder: std::sync::Mutex<std::sync::Weak<crate::connections::SwitchProvider>>,
        }
        #[async_trait::async_trait]
        impl DebridProvider for ClearsTheHolder {
            fn name(&self) -> &'static str {
                "clears-the-holder"
            }
            async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
                self.inner.get_torrents().await
            }
            async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
                if let Some(holder) = self.holder.lock().unwrap().upgrade() {
                    holder.set(None);
                }
                self.inner.get_torrent_info(id).await
            }
            async fn add_magnet(&self, m: &str) -> Result<AddMagnetResponse, reqwest::Error> {
                self.inner.add_magnet(m).await
            }
            async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
                self.inner.select_files(t, f).await
            }
            async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
                self.inner.delete_torrent(t).await
            }
            async fn resolve_url(
                &self,
                l: &crate::provider::FileLocator,
            ) -> Result<String, AppError> {
                self.inner.resolve_url(l).await
            }
            async fn invalidate(&self, l: &crate::provider::FileLocator) {
                self.inner.invalidate(l).await
            }
        }
        let st = store();
        let (listing, kept) = records_for_an_empty_holder(&st).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let client = Arc::new(ClearsTheHolder {
            inner: MockProvider {
                torrent_info: Some(TI {
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: "Movie.2023.1080p.x265.mkv".into(),
                        bytes: 10,
                        selected: 1,
                    }],
                    links: vec!["https://cdn/file".into()],
                    ..Default::default()
                }),
                resolved_url: Some("https://cdn/file".into()),
                deleted: deleted.clone(),
                added: added.clone(),
                ..Default::default()
            },
            holder: std::sync::Mutex::new(std::sync::Weak::new()),
        });
        let holder = Arc::new(crate::connections::SwitchProvider::new(Some(
            client.clone(),
        )));
        *client.holder.lock().unwrap() = Arc::downgrade(&holder);
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h9", true)],
            ..Default::default()
        });
        let eng = engine_dead(
            holder.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0,
        );
        assert!(eng.observe(&listing).await.is_empty());
        assert!(holder.get().is_none(), "the first call cleared the holder");
        nothing_forgotten(&st, &kept).await;
        assert!(deleted.lock().unwrap().is_empty());
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(scraper.call_count(), 0, "no replacement is searched for");
        assert!(
            holder.refused_calls() > 0,
            "the calls after the clear failed"
        );
    }

    /// With fetching disabled, `observe` still settles a `Pending` copy: one that never resolved
    /// a video file past the dead timeout is deleted and forgotten, and no replacement is searched
    /// for. With fetching enabled the same rejection searches for one.
    #[tokio::test]
    async fn with_fetching_disabled_a_rejected_copy_is_deleted_and_not_replaced() {
        for fetching in [false, true] {
            let st = store();
            st.put_owned(
                "hbad".into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            let scraper = Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            });
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let listing = vec![torrent("tbad", "hbad", "downloaded", 100.0)];
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: listing.clone(),
                torrent_info: Some(TI {
                    id: "tbad".into(),
                    hash: "hbad".into(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: "readme.txt".into(),
                        bytes: 10,
                        selected: 1,
                    }],
                    ..Default::default()
                }),
                deleted: deleted.clone(),
                ..Default::default()
            });
            let eng = engine_dead(
                provider,
                scraper.clone(),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
                60,
            );
            eng.set_fetching_enabled(fetching);

            eng.observe(&listing).await;

            assert_eq!(
                *deleted.lock().unwrap(),
                vec!["tbad".to_string()],
                "{fetching}"
            );
            assert!(st.get_owned("hbad".into()).await.is_none(), "{fetching}");
            assert_eq!(scraper.call_count(), usize::from(fetching), "{fetching}");
        }
    }

    /// With fetching disabled, a `Pending` copy whose torrent the provider reports dead is still the
    /// engine's own fetch to settle: `observe` rejects it, deletes and forgets it, and adds nothing
    /// in its place.
    #[tokio::test]
    async fn with_fetching_disabled_a_dead_pending_copy_is_rejected_and_not_replaced() {
        let st = store();
        st.put_owned(
            "deadhash".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.set_fetching_enabled(false);

        eng.observe(&[dead_torrent("d1", "deadhash")]).await;

        assert_eq!(*deleted.lock().unwrap(), vec!["d1".to_string()]);
        assert!(st.get_owned("deadhash".into()).await.is_none());
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(scraper.call_count(), 0);
    }

    // ── a title that is leaving gets no replacement ──────────────────────

    /// One step that sets up the lists in [`dead_copies_reaped`], applied in order.
    #[derive(Debug, Clone)]
    enum Lists {
        /// Put the title on u1's list.
        List(MediaType),
        /// Start the title leaving at 100 (it must be on no list).
        Leave(MediaType),
        /// Write a leaving row whose key names no title: another title's row that cannot be read.
        MalformedRowElsewhere,
        /// Make the whole leaving table unreadable.
        BreakLeaving,
        /// Make the whole watchlist table unreadable.
        BreakWatchlist,
    }

    /// The request of show 27205's S01E01, with IMDB id `tt2`: a show sharing the film's id.
    fn show_req() -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt2".into(),
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            metadata: MediaMetadata {
                media_type: MediaType::Show,
                ..meta()
            },
            ..req()
        }
    }

    /// A reaped show copy whose IMDb id is not the one the show's translation in force was read
    /// under: its replacement is searched by the translation's id, so the search translates the
    /// episode by the numbering `observe` then checks and places the replacement by.
    #[tokio::test]
    async fn a_reaped_shows_replacement_is_searched_by_the_id_its_translation_was_read_under() {
        let st = store();
        st.put_owned(
            "deadshow".into(),
            TitleCopy {
                request: show_req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![(1, 1)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let translation = crate::numbering::fixtures::of_pairs(&[((2, 1), (1, 1))]);
        let row = crate::numbering::fixtures::row_in_force("tt0000099", translation);
        st.put_numbering(27205, row).await.unwrap();
        let scraper = Arc::new(MockScraper::default());
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let eng = engine(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );

        eng.observe(&[dead_torrent("t-deadshow", "deadshow")]).await;

        assert!(st.get_owned("deadshow".into()).await.is_none());
        assert_eq!(scraper.asked(), ["tt0000099"]);
    }

    /// `Verified` copies of title 27205, the film's (`deadfilm`, [`req`]) and/or the show's
    /// (`deadshow`, [`show_req`]) as `copies` names them, which the provider reports dead, with the
    /// lists set up by `lists`, through one `observe` with fetching on. Returns the store, the
    /// torrent ids deleted, the torrents added and the scraper.
    async fn dead_copies_reaped(
        copies: &[MediaType],
        lists: &[Lists],
    ) -> (Store, Vec<String>, Vec<String>, Arc<MockScraper>) {
        let st = store();
        let mut listing = Vec::new();
        for media_type in copies {
            let (hash, request) = match media_type {
                MediaType::Movie => ("deadfilm", req()),
                MediaType::Show => ("deadshow", show_req()),
            };
            st.put_owned(
                hash.into(),
                TitleCopy {
                    request,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            listing.push(dead_torrent(&format!("t-{hash}"), hash));
        }
        for step in lists {
            match step {
                Lists::List(media_type) => {
                    let entry = crate::watchlist::new_entry(
                        "u1",
                        media_type.clone(),
                        27205,
                        crate::watchlist::EntryOrigin::Ui,
                        1,
                        false,
                    );
                    st.apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], 1)
                        .await
                        .unwrap();
                }
                Lists::Leave(media_type) => {
                    st.set_leaving_if_unlisted(vec![(media_type.clone(), 27205)], 100)
                        .await
                        .unwrap();
                }
                Lists::MalformedRowElsewhere => {
                    st.put_undecodable_list_row(crate::store::ListTable::Leaving)
                }
                Lists::BreakLeaving => st.make_leaving_table_unreadable(),
                Lists::BreakWatchlist => st.make_watchlist_table_unreadable(),
            }
        }
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );

        eng.observe(&listing).await;

        let deleted = deleted.lock().unwrap().clone();
        let added = added.lock().unwrap().clone();
        (st, deleted, added, scraper)
    }

    /// The film's dead copy reaped with the lists set up by `lists`.
    async fn dead_copy_reaped(
        lists: &[Lists],
    ) -> (Store, Vec<String>, Vec<String>, Arc<MockScraper>) {
        dead_copies_reaped(&[MediaType::Movie], lists).await
    }

    /// Whether the film's dead copy was deleted, forgotten and blacklisted, as every reap does.
    async fn film_copy_reaped(st: &Store, deleted: &[String]) -> bool {
        deleted == ["t-deadfilm".to_string()]
            && st.get_owned("deadfilm".into()).await.is_none()
            && st
                .is_blacklisted(MediaKind::Movie, 27205, "deadfilm".into())
                .await
    }

    use MediaType::{Movie, Show};

    /// A dead copy of a leaving title is deleted, blacklisted and forgotten as any dead copy is,
    /// and nothing is searched for in its place.
    #[tokio::test]
    async fn a_dead_copy_of_a_leaving_title_is_reaped_and_not_replaced() {
        let (st, deleted, added, scraper) = dead_copy_reaped(&[Lists::Leave(Movie)]).await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 0, "no search for a leaving title");
        assert!(added.is_empty(), "{added:?}");
    }

    /// A dead copy of a listed title is replaced as before: the reap searches, and adds the best
    /// candidate.
    #[tokio::test]
    async fn a_dead_copy_of_a_listed_title_is_replaced_as_before() {
        let (st, deleted, added, scraper) = dead_copy_reaped(&[Lists::List(Movie)]).await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 1);
        assert_eq!(added.len(), 1, "{added:?}");
    }

    /// The reap reads the title's own leaving row, so a row of another title that cannot be read
    /// does not matter: a title with no leaving time is replaced, and one with a leaving time is
    /// not.
    #[tokio::test]
    async fn the_reap_judges_a_title_by_its_own_leaving_row_whatever_another_row_holds() {
        let (st, deleted, _, scraper) = dead_copy_reaped(&[Lists::MalformedRowElsewhere]).await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 1, "not leaving, so replaced");

        let (st, deleted, _, scraper) =
            dead_copy_reaped(&[Lists::Leave(Movie), Lists::MalformedRowElsewhere]).await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 0, "leaving, so not replaced");
    }

    /// When the leaving table cannot be read at all, a title any user lists is replaced, since a
    /// listed title is never leaving. A title nobody lists may be leaving, so it is not.
    #[tokio::test]
    async fn with_the_leaving_table_unreadable_a_listed_title_is_replaced() {
        let (st, deleted, _, scraper) =
            dead_copy_reaped(&[Lists::List(Movie), Lists::BreakLeaving]).await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 1);

        let (st, deleted, _, scraper) = dead_copy_reaped(&[Lists::BreakLeaving]).await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 0);
    }

    /// When neither the leaving table nor the watchlist can be read, the dead copy is still reaped
    /// and nothing is searched for, though the title is listed: the reap cannot tell.
    #[tokio::test]
    async fn with_neither_the_leaving_times_nor_the_lists_readable_nothing_is_searched() {
        let (st, deleted, added, scraper) = dead_copy_reaped(&[
            Lists::List(Movie),
            Lists::BreakLeaving,
            Lists::BreakWatchlist,
        ])
        .await;
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 0);
        assert!(added.is_empty(), "{added:?}");
    }

    /// A dead episode copy of a leaving show gets no replacement, and one of a listed show does.
    #[tokio::test]
    async fn a_dead_episode_copy_of_a_leaving_show_is_not_replaced() {
        let (st, deleted, _, scraper) = dead_copies_reaped(&[Show], &[Lists::Leave(Show)]).await;
        assert_eq!(deleted, vec!["t-deadshow".to_string()]);
        assert!(st.get_owned("deadshow".into()).await.is_none());
        assert!(
            st.is_blacklisted(MediaKind::Series, 27205, "deadshow".into())
                .await
        );
        assert_eq!(scraper.call_count(), 0);

        let (_, _, _, scraper) = dead_copies_reaped(&[Show], &[Lists::List(Show)]).await;
        assert_eq!(scraper.asked(), vec!["tt2".to_string()]);
    }

    /// A film and a show share id 27205, one leaving and the other listed: each dead copy is judged
    /// by its own title, so only the listed one's is replaced.
    #[tokio::test]
    async fn a_film_and_a_show_sharing_an_id_are_judged_apart() {
        let (_, deleted, _, scraper) =
            dead_copies_reaped(&[Movie, Show], &[Lists::Leave(Movie), Lists::List(Show)]).await;
        assert_eq!(deleted.len(), 2, "{deleted:?}");
        assert_eq!(scraper.asked(), vec!["tt2".to_string()], "the show's only");

        let (_, deleted, _, scraper) =
            dead_copies_reaped(&[Movie, Show], &[Lists::List(Movie), Lists::Leave(Show)]).await;
        assert_eq!(deleted.len(), 2, "{deleted:?}");
        assert_eq!(scraper.asked(), vec!["tt1".to_string()], "the film's only");
    }

    /// A leaving title's last copy dies, and a reconcile run clears the title's leaving time once
    /// the record is forgotten (the title then has none left). The reap read the leaving time while
    /// the record still existed, so it fetches nothing: a copy fetched then would have no leaving
    /// time, for a title nobody lists, and would never be removed.
    #[tokio::test]
    async fn a_leaving_time_cleared_once_the_record_is_forgotten_still_stops_the_replacement() {
        let st = store();
        st.put_owned(
            "deadfilm".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        st.set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let cleared = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (reconcile_store, seen) = (st.clone(), cleared.clone());
        eng.run_after_forget(async move {
            *seen.lock().unwrap() = reconcile_store.clear_leaving_where_unowned().await.unwrap();
        });

        eng.observe(&[dead_torrent("t-deadfilm", "deadfilm")]).await;

        assert_eq!(
            *cleared.lock().unwrap(),
            vec![(MediaType::Movie, 27205)],
            "the reconcile run cleared the leaving time after the forget"
        );
        let deleted = deleted.lock().unwrap().clone();
        assert!(film_copy_reaped(&st, &deleted).await, "{deleted:?}");
        assert_eq!(scraper.call_count(), 0, "no search for a leaving title");
        assert!(added.lock().unwrap().is_empty());
    }

    /// A `Pending` copy of a leaving title that `observe` rejects (it resolved no video file past
    /// the dead timeout) is deleted and forgotten, and nothing is searched for in its place.
    #[tokio::test]
    async fn a_rejected_pending_copy_of_a_leaving_title_is_not_replaced() {
        let st = store();
        st.put_owned(
            "hbad".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        st.set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listing = vec![torrent("tbad", "hbad", "downloaded", 100.0)];
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing.clone(),
            torrent_info: Some(TI {
                id: "tbad".into(),
                hash: "hbad".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "readme.txt".into(),
                    bytes: 10,
                    selected: 1,
                }],
                ..Default::default()
            }),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let eng = engine_dead(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            60,
        );

        eng.observe(&listing).await;

        assert_eq!(*deleted.lock().unwrap(), vec!["tbad".to_string()]);
        assert!(st.get_owned("hbad".into()).await.is_none());
        assert!(
            st.is_blacklisted(MediaKind::Movie, 27205, "hbad".into())
                .await,
            "a rejected copy is blacklisted as before"
        );
        assert_eq!(scraper.call_count(), 0);
    }

    // ── a copy stuck for the stall timeout takes the dead path (rule 5) ──

    /// The stall timeout of the stuck-copy tests: a day, the default.
    const DAY: u64 = 86_400;

    /// What one `observe` did to the torrent `hstuck`: the torrent ids it deleted, the hashes it
    /// added, the scraper, and whether it woke the reconcile job.
    struct StuckObserved {
        deleted: Vec<String>,
        added: Vec<String>,
        scraper: Arc<MockScraper>,
        nudged: bool,
    }

    /// Restore `hstuck` as stuck at 40 percent since `secs` seconds before now, as a start-up
    /// restores a stored time.
    fn stuck_for(secs: u64) -> impl FnOnce(&crate::unfinished::Unfinished) {
        move |unfinished| {
            unfinished.restore(HashMap::from([(
                "hstuck".to_string(),
                crate::unfinished::StuckSince {
                    since: now_secs() - secs,
                    progress: 40.0,
                    torrent_id: "t-hstuck".into(),
                },
            )]))
        }
    }

    /// One `observe` under a stall timeout of [`DAY`], with fetching on or off as `fetching` says,
    /// over a listing that shows the torrent `hstuck` (id `t-hstuck`) "incomplete" at 40 percent,
    /// whatever record `st` holds of it, after `prepare` has set the engine's stuck times. The
    /// debrid service lists the film's file selected, so a `Pending` copy that is not rejected
    /// waits for the rest of it.
    async fn observe_stuck(
        st: &Store,
        fetching: bool,
        prepare: impl FnOnce(&crate::unfinished::Unfinished),
    ) -> StuckObserved {
        observe_stuck_listed(st, fetching, prepare, "incomplete").await
    }

    /// [`observe_stuck`] over a listing that shows `hstuck` with the provider status `listed`.
    async fn observe_stuck_listed(
        st: &Store,
        fetching: bool,
        prepare: impl FnOnce(&crate::unfinished::Unfinished),
        listed: &str,
    ) -> StuckObserved {
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrent_info_by_id: HashMap::from([(
                "t-hstuck".to_string(),
                TI {
                    id: "t-hstuck".into(),
                    hash: "hstuck".into(),
                    status: listed.into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: "Movie.2023.1080p.x265.mkv".into(),
                        bytes: 10,
                        selected: 1,
                    }],
                    ..Default::default()
                },
            )]),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = AcquisitionEngine::new(
            provider,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            config_with(prefs(), 5, DAY, 600),
        );
        eng.set_fetching_enabled(fetching);
        prepare(eng.unfinished());
        let nudges = eng.reconcile_nudge().subscribe();

        eng.observe(&[torrent("t-hstuck", "hstuck", listed, 40.0)])
            .await;

        let deleted = deleted.lock().unwrap().clone();
        let added = added.lock().unwrap().clone();
        StuckObserved {
            deleted,
            added,
            scraper,
            nudged: nudges.has_changed().unwrap(),
        }
    }

    /// Store DMM's fetch of the film `request` as `hstuck`, with `status`, added at `added_at`.
    async fn put_stuck_copy(
        st: &Store,
        request: AcquireRequest,
        status: OwnedStatus,
        added_at: u64,
    ) {
        st.put_owned(
            "hstuck".into(),
            TitleCopy {
                request,
                origin: Origin::Fetched,
                added_at,
                status,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
    }

    /// Whether `hstuck` was deleted, forgotten and blacklisted for the film as `"Stalled"`.
    async fn replaced_as_stalled(st: &Store, seen: &StuckObserved) -> bool {
        seen.deleted == ["t-hstuck".to_string()]
            && st.get_torrent("hstuck".into()).await.is_none()
            && st
                .is_blacklisted(MediaKind::Movie, 27205, "hstuck".into())
                .await
            && !st
                .blacklist_newest_at_by_hash(&["Stalled"])
                .await
                .contains_key("hstuck")
    }

    /// Whether `observe` left `hstuck` as it was: nothing deleted, added or searched for, and the
    /// record still there with `status`.
    async fn left_alone(st: &Store, seen: &StuckObserved, status: OwnedStatus) -> bool {
        seen.deleted.is_empty()
            && seen.added.is_empty()
            && seen.scraper.call_count() == 0
            && st.get_torrent("hstuck".into()).await.map(|r| r.status) == Some(status)
    }

    /// What [`observe_lost`] shows `observe` of `hstuck`, a finished torrent that is lost.
    #[derive(Clone, Copy)]
    struct LostCase {
        /// Whether the debrid service still gives a link to it, and whether it lists its video.
        plays: bool,
        lists_its_video: bool,
        /// How many more torrents are lost, and how many are whole.
        lost: usize,
        whole: usize,
        /// Whether the hash is listed a second time, whole.
        twice: bool,
        stuck_for: u64,
    }

    const LOST: LostCase = LostCase {
        plays: false,
        lists_its_video: true,
        lost: 0,
        whole: 0,
        twice: false,
        stuck_for: DAY,
    };

    /// Two `observe` passes with a stall timeout of [`DAY`] over the listing `case` describes, while
    /// the search offers `hstuck` itself first and `h1` after it. Returns what was deleted, what was
    /// added, and how many links were asked for.
    async fn observe_lost(st: &Store, case: LostCase) -> (Vec<String>, Vec<String>, usize) {
        put_stuck_copy(st, req(), OwnedStatus::Verified, 1).await;
        let whole = |id: String, hash: String| torrent(&id, &hash, "downloaded", 100.0);
        let lost = |id: String, hash: String| crate::rd_client::Torrent {
            lost: true,
            ..whole(id, hash)
        };
        let video = TorrentFile {
            id: 0,
            path: "Movie.2023.1080p.x265.mkv".into(),
            bytes: 10,
            selected: 1,
        };
        let info = TI {
            id: "t-hstuck".into(),
            hash: "hstuck".into(),
            status: "downloaded".into(),
            files: case.lists_its_video.then_some(video).into_iter().collect(),
            ..Default::default()
        };
        let refused = (!case.plays).then(|| "t-hstuck".to_string());
        let provider = Arc::new(MockProvider {
            torrent_info_by_id: HashMap::from([("t-hstuck".to_string(), info)]),
            unavailable_torrent_ids: refused.into_iter().collect(),
            resolved_url: Some("http://cdn/x".into()),
            ..Default::default()
        });
        let eng = AcquisitionEngine::new(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("hstuck", true), cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            config_with(prefs(), 5, DAY, 600),
        );
        eng.set_fetching_enabled(true);
        stuck_for(case.stuck_for)(eng.unfinished());
        let mut listing = vec![lost("t-hstuck".into(), "hstuck".into())];
        listing.extend((0..case.lost).map(|n| lost(format!("t-l{n}"), format!("l{n}"))));
        listing.extend((0..case.whole).map(|n| whole(format!("t-w{n}"), format!("w{n}"))));
        if case.twice {
            listing.push(whole("t-again".into(), "hstuck".into()));
        }
        eng.observe(&listing).await;
        let deleted = provider.deleted.lock().unwrap().clone();
        let added = provider.added.lock().unwrap().clone();
        eng.observe(&listing).await;
        let links = provider.resolve_calls.lock().unwrap().len();
        (deleted, added, links)
    }

    /// A settled copy whose files the debrid service has lost for the stall timeout, and gives no
    /// link to, is deleted and another release fetched: not the same one again, though the search
    /// offers it first. Five lost torrents never count as too many, nor does a tenth of the account.
    #[tokio::test]
    async fn a_copy_lost_for_the_timeout_is_replaced() {
        for (name, case) in [
            ("alone", LOST),
            ("five are lost", LostCase { lost: 4, ..LOST }),
            (
                "six of sixty are lost",
                LostCase {
                    lost: MANY_LOST,
                    whole: 54,
                    ..LOST
                },
            ),
        ] {
            let st = store();
            let (deleted, added, _) = observe_lost(&st, case).await;
            assert_eq!(deleted, ["t-hstuck"], "{name}");
            assert_eq!(added, ["h1"], "{name}");
            assert!(st.get_torrent("hstuck".into()).await.is_none(), "{name}");
            let film = MediaKind::Movie;
            assert!(
                st.is_blacklisted(film, 27205, "hstuck".into()).await,
                "{name}"
            );
        }
    }

    /// It stays before that time is up, while a link to it still works (asked for once in a while,
    /// not at every scan), while its files are not listed, while the same release is there whole,
    /// and while so many others are lost with it that the debrid service itself is at fault.
    #[tokio::test]
    async fn a_lost_copy_stays_while_it_may_come_back() {
        let a_minute_early = LostCase {
            stuck_for: DAY - 60,
            ..LOST
        };
        let six_of_fifty_nine = LostCase {
            lost: MANY_LOST,
            whole: 53,
            ..LOST
        };
        for (name, case, asked) in [
            ("a minute early", a_minute_early, 0),
            (
                "it plays",
                LostCase {
                    plays: true,
                    ..LOST
                },
                1,
            ),
            (
                "it lists no video",
                LostCase {
                    lists_its_video: false,
                    ..LOST
                },
                0,
            ),
            (
                "it is there whole too",
                LostCase {
                    twice: true,
                    ..LOST
                },
                0,
            ),
            ("six of 59 are lost", six_of_fifty_nine, 0),
        ] {
            let st = store();
            let (deleted, added, links) = observe_lost(&st, case).await;
            assert!(deleted.is_empty() && added.is_empty(), "{name}");
            assert!(st.get_torrent("hstuck".into()).await.is_some(), "{name}");
            assert_eq!(links, asked, "{name}");
        }
    }

    /// Rule 5: a `Pending` copy stuck for the stall timeout is deleted, blacklisted as stalled,
    /// and the next candidate is added in its place.
    #[tokio::test]
    async fn a_pending_copy_stuck_for_the_timeout_is_replaced() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Pending, now_secs()).await;
        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert_eq!(seen.added, vec!["h1".to_string()]);
    }

    /// Rule 5: so is a settled (`Verified`) copy, which the old check of a `Pending` copy's
    /// progress never touched.
    #[tokio::test]
    async fn a_verified_copy_stuck_for_the_timeout_is_replaced() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Verified, 1).await;
        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert_eq!(seen.added, vec!["h1".to_string()]);
    }

    /// Rule 5: so is a settled torrent added directly. It was fetched for no title, so nothing is
    /// searched for at once: the woken jobs fetch the titles it held that are on a list.
    #[tokio::test]
    async fn a_copy_added_directly_stuck_for_the_timeout_is_replaced() {
        let st = store();
        st.put_owned(
            "hstuck".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert_eq!(seen.scraper.call_count(), 0, "nothing searched for at once");
        assert!(seen.nudged, "the reconcile job is woken");
    }

    /// Rule 5: so is a set DMM could not split, which the list rule, dedup and an upgrade never
    /// remove.
    #[tokio::test]
    async fn a_set_dmm_could_not_split_stuck_for_the_timeout_is_replaced() {
        use crate::torrents::fixtures::{added_directly, film, film_file, unplaced};
        let set = added_directly(
            vec![film(27205, "Movie", "2023")],
            vec![
                film_file("Movie.2023.1080p.x265.mkv", 9 * FEATURE_MIN_BYTES, 27205),
                unplaced("Untitled.mkv", FEATURE_MIN_BYTES),
            ],
        );
        assert!(crate::keeping::is_unsplit_set(&set, &[]));
        let st = store();
        st.put_torrent("hstuck".into(), set).await.unwrap();
        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert!(seen.nudged, "the reconcile job is woken");
    }

    /// Rule 5: so is a lapsed copy added directly that DMM added back while it was settled, which
    /// is otherwise settled without a check once all of it has arrived. It is replaced as the
    /// settled copy added directly it was: nothing is searched for at once, and the woken jobs
    /// fetch the titles it held that are on a list.
    #[tokio::test]
    async fn a_re_added_copy_stuck_for_the_timeout_is_replaced() {
        let re_added = TorrentRecord {
            status: OwnedStatus::Pending,
            re_added: Some(OwnedStatus::Verified),
            ..film_added_directly()
        };
        assert!(re_added_unchecked(&re_added));
        let st = store();
        st.put_torrent("hstuck".into(), re_added).await.unwrap();
        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert_eq!(seen.scraper.call_count(), 0, "nothing searched for at once");
        assert!(seen.added.is_empty(), "{:?}", seen.added);
        assert!(seen.nudged, "the reconcile job is woken");
    }

    /// A copy stuck for 1801 seconds, past the old default of 1800, stays under a timeout of a
    /// day, settled or not.
    #[tokio::test]
    async fn a_copy_stuck_for_less_than_the_timeout_stays() {
        for status in [OwnedStatus::Pending, OwnedStatus::Verified] {
            let st = store();
            put_stuck_copy(&st, req(), status, now_secs()).await;
            let seen = observe_stuck(&st, true, stuck_for(1801)).await;
            assert!(left_alone(&st, &seen, status).await, "{status:?}");
        }
    }

    /// A copy stuck for a minute less than the timeout stays, settled or not.
    #[tokio::test]
    async fn a_copy_stuck_for_a_minute_less_than_the_timeout_stays() {
        for status in [OwnedStatus::Pending, OwnedStatus::Verified] {
            let st = store();
            put_stuck_copy(&st, req(), status, now_secs()).await;
            let seen = observe_stuck(&st, true, stuck_for(DAY - 60)).await;
            assert!(left_alone(&st, &seen, status).await, "{status:?}");
        }
    }

    /// A copy the listing shows complete stays, though a stuck time older than the timeout is
    /// still stored for it, as one from before it finished can be.
    #[tokio::test]
    async fn a_complete_copy_with_an_old_stuck_time_stays() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Verified, 1).await;
        let seen = observe_stuck_listed(&st, true, stuck_for(2 * DAY), "downloaded").await;
        assert!(left_alone(&st, &seen, OwnedStatus::Verified).await);
    }

    /// A torrent both dead and stuck for the timeout is rejected as dead, not as stalled.
    #[tokio::test]
    async fn a_dead_torrent_stuck_for_the_timeout_is_rejected_as_dead() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Verified, 1).await;
        let seen = observe_stuck_listed(&st, true, stuck_for(DAY), "dead").await;
        assert_eq!(seen.deleted, vec!["t-hstuck".to_string()]);
        assert!(st.get_torrent("hstuck".into()).await.is_none());
        assert!(st
            .blacklist_newest_at_by_hash(&[])
            .await
            .contains_key("hstuck"));
        assert!(
            !st.blacklist_newest_at_by_hash(&["Dead"])
                .await
                .contains_key("hstuck"),
            "every entry for the hash is \"Dead\""
        );
        assert_eq!(seen.added, vec!["h1".to_string()]);
    }

    /// A copy the listing shows moving has no stuck time, and stays however long ago it was
    /// added, settled or not.
    #[tokio::test]
    async fn a_copy_that_is_not_stuck_stays_however_long_it_takes() {
        for status in [OwnedStatus::Pending, OwnedStatus::Verified] {
            let st = store();
            put_stuck_copy(&st, req(), status, now_secs() - 7 * DAY).await;
            let moving = |unfinished: &crate::unfinished::Unfinished| {
                let listed = crate::rd_client::Torrent {
                    seeders: Some(2),
                    speed: Some(900),
                    ..torrent("t-hstuck", "hstuck", "incomplete", 40.0)
                };
                unfinished.note_listing(&[listed], now_secs());
                assert_eq!(unfinished.stuck_since("hstuck"), None);
            };
            let seen = observe_stuck(&st, true, moving).await;
            assert!(left_alone(&st, &seen, status).await, "{status:?}");
        }
    }

    /// A stuck copy whose torrent moves again has no stuck time any more, however long it was
    /// stuck before: more of it arrived since the time was stored.
    #[tokio::test]
    async fn a_stuck_copy_that_moves_again_stays() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Pending, now_secs()).await;
        let moved = |unfinished: &crate::unfinished::Unfinished| {
            stuck_for(2 * DAY)(unfinished);
            unfinished.note_listing(
                &[torrent("t-hstuck", "hstuck", "incomplete", 41.0)],
                now_secs(),
            );
            assert_eq!(unfinished.stuck_since("hstuck"), None);
        };
        let seen = observe_stuck(&st, true, moved).await;
        assert!(left_alone(&st, &seen, OwnedStatus::Pending).await);
    }

    /// Until first-start setup is finished a stuck settled copy stays, as a dead one does; once it
    /// is finished, the same copy is replaced.
    #[tokio::test]
    async fn a_stuck_verified_copy_stays_until_setup_is_finished() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Verified, 1).await;
        let seen = observe_stuck(&st, false, stuck_for(DAY)).await;
        assert!(left_alone(&st, &seen, OwnedStatus::Verified).await);

        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert_eq!(seen.added, vec!["h1".to_string()]);
    }

    /// Until first-start setup is finished a stuck `Pending` copy, the engine's own fetch, is
    /// deleted and blacklisted, and nothing is searched for in its place.
    #[tokio::test]
    async fn a_stuck_pending_copy_is_deleted_and_not_replaced_until_then() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Pending, now_secs()).await;
        let seen = observe_stuck(&st, false, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert!(seen.added.is_empty(), "{:?}", seen.added);
        assert_eq!(seen.scraper.call_count(), 0);
    }

    /// A stuck copy of a title with no IMDB id could not be searched for again, so it stays, as a
    /// dead one does, settled or not.
    #[tokio::test]
    async fn a_stuck_copy_of_a_title_with_no_imdb_id_stays() {
        for status in [OwnedStatus::Pending, OwnedStatus::Verified] {
            let st = store();
            let no_id = AcquireRequest {
                imdb_id: String::new(),
                ..req()
            };
            put_stuck_copy(&st, no_id, status, now_secs()).await;
            let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
            assert!(left_alone(&st, &seen, status).await, "{status:?}");
        }
    }

    /// A stuck copy of a title that is leaving the library is deleted and blacklisted, and nothing
    /// is searched for in its place.
    #[tokio::test]
    async fn a_stuck_copy_of_a_leaving_title_is_deleted_and_not_replaced() {
        let st = store();
        put_stuck_copy(&st, req(), OwnedStatus::Verified, 1).await;
        st.set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
            .await
            .unwrap();
        let seen = observe_stuck(&st, true, stuck_for(DAY)).await;
        assert!(replaced_as_stalled(&st, &seen).await, "{:?}", seen.deleted);
        assert_eq!(
            seen.scraper.call_count(),
            0,
            "no search for a leaving title"
        );
        assert!(seen.added.is_empty(), "{:?}", seen.added);
    }

    /// Rule 6: a torrent DMM holds no record of is left alone, however long it has been stuck.
    #[tokio::test]
    async fn a_stuck_torrent_with_no_record_is_left_alone() {
        let st = store();
        let seen = observe_stuck(&st, true, stuck_for(7 * DAY)).await;
        assert!(seen.deleted.is_empty(), "{:?}", seen.deleted);
        assert!(seen.added.is_empty(), "{:?}", seen.added);
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 27205)
            .await
            .is_empty());
    }

    /// Rule 37: the top candidate's torrent is in the account, recorded for a DIFFERENT title. It
    /// does not count as this title being acquired (it does not hold it), and it is not added
    /// again over that record: the next candidate is added instead.
    #[tokio::test]
    async fn a_candidate_already_in_the_account_is_skipped_whatever_title_it_holds() {
        let st = store();
        let other = AcquireRequest {
            tmdb_id: 999,
            metadata: MediaMetadata {
                external_id: Some("tmdb:999".into()),
                ..meta()
            },
            ..req()
        };
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: other,
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: two_ranked_candidates(),
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(req()).await;
        assert_eq!(out, AcquireOutcome::Pending("h2".into()));
        assert_eq!(*added.lock().unwrap(), vec!["h2".to_string()]);
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().request.tmdb_id,
            999,
            "the other title's record is untouched"
        );
    }

    /// The record of a torrent added directly that holds the film 999 and not the requested one.
    fn other_titles_record() -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        added_directly(
            vec![film(999, "Other", "2001")],
            vec![film_file("/Other.2001.1080p.mkv", 2_000_000_000, 999)],
        )
    }

    /// Note in the listing cache a torrent the scan identified, as the running service has for
    /// every torrent of its library: while the cache holds one, an empty listing is suspect
    /// (`tasks::listing_is_suspect`).
    async fn the_scan_has_identified_torrents(st: &Store) {
        st.put_infos(vec![(
            "tid_known".into(),
            TI {
                id: "tid_known".into(),
                hash: "known".into(),
                ..Default::default()
            },
        )])
        .await
        .unwrap();
    }

    /// A listing that comes back empty while the scan still holds cached listings is suspect
    /// (`tasks::listing_is_suspect`) and reads nothing as lapsed: nothing is added, and the record
    /// of another title among the candidates stays as it was.
    #[tokio::test]
    async fn an_empty_listing_adds_nothing_over_a_record_of_another_title() {
        let st = store();
        st.put_torrent("h1".into(), other_titles_record())
            .await
            .unwrap();
        the_scan_has_identified_torrents(&st).await;
        let provider = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
        assert!(provider.added.lock().unwrap().is_empty(), "nothing added");
        assert_eq!(
            st.get_torrent("h1".into()).await,
            Some(other_titles_record())
        );
    }

    /// The same on TorBox, which answers an add of a hash it holds with that torrent: the search
    /// lists the other title's torrent for Part II, and the listing that would have shown it came
    /// back empty. Nothing is added or selected, and its record stays as it was.
    #[tokio::test]
    async fn an_empty_listing_adds_nothing_where_the_add_would_return_the_existing_torrent() {
        let st = store();
        st.put_torrent("hother".into(), other_titles_record())
            .await
            .unwrap();
        the_scan_has_identified_torrents(&st).await;
        let existing = TI {
            id: "hother".into(),
            hash: "hother".into(),
            status: "downloaded".into(),
            files: vec![video(1, "/Other.2001.1080p.mkv", 2_000_000_000, 1)],
            ..Default::default()
        };
        let provider = Arc::new(OneTorrent::new("torbox", existing));
        let misattributed = part_two_result(
            "hother",
            "Other.2001.1080p.BluRay.REMUX",
            "Other.2001.1080p.BluRay.REMUX.mkv",
            false,
        );
        let eng = engine_on(
            provider.clone(),
            vec![misattributed, single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
        assert!(provider.selections.lock().unwrap().is_empty());
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hother".into()).await,
            Some(other_titles_record())
        );
    }

    /// A set the library holds for Part II, which a suspect empty listing leaves out, is taken as
    /// present: it answers, and TorBox's torrent of it is neither added again nor deleted.
    #[tokio::test]
    async fn an_empty_listing_never_deletes_a_set_the_library_holds() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let held = added_directly(
            vec![
                film(105, "Back to the Future", "1985"),
                film(165, "Back to the Future Part II", "1989"),
            ],
            vec![
                film_file("/Back.to.the.Future.1985.mkv", 30_000_000_000, 105),
                film_file("/Back.to.the.Future.Part.II.1989.mkv", 28_000_000_000, 165),
            ],
        );
        let st = store();
        st.put_torrent("hset".into(), held.clone()).await.unwrap();
        the_scan_has_identified_torrents(&st).await;
        let provider = Arc::new(OneTorrent::new("torbox", trilogy("hset", 1)));
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Acquired("hset".into())
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(st.get_torrent("hset".into()).await, Some(held));
    }

    /// The scan accepts an empty account once its listing has stayed empty long enough, and drops
    /// the identifications it held. Until then the record of a listed title's copy that left the
    /// account answers, and nothing is added. From then on an empty listing is trusted, and the
    /// copy is fetched again, its record kept as it was and made `Pending`.
    #[tokio::test]
    async fn a_lapsed_copy_is_fetched_again_once_the_scan_accepts_the_empty_account() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        the_scan_has_identified_torrents(&st).await;
        let provider = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), vec![cand("h1", true)], &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Acquired("h1".into())
        );
        assert!(provider.added.lock().unwrap().is_empty(), "nothing added");
        st.remove_infos(vec!["tid_known".into()]).await.unwrap();
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
        let fetched = st.get_torrent("h1".into()).await.expect("recorded");
        assert_eq!(fetched.origin, Origin::AddedDirectly);
        assert_eq!(fetched.status, OwnedStatus::Pending);
    }

    /// Once the scan has accepted the account as empty, the listing is trusted, and a settled
    /// record of another title among the candidates is still never claimed or written over: the
    /// fetch skips it and adds the next candidate.
    #[tokio::test]
    async fn an_accepted_empty_account_never_takes_a_record_of_another_title() {
        let st = store();
        st.put_torrent("h1".into(), other_titles_record())
            .await
            .unwrap();
        let provider = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["h2".to_string()]);
        assert_eq!(
            st.get_torrent("h1".into()).await,
            Some(other_titles_record())
        );
    }

    /// An empty listing in an account the library holds nothing of is a new account: the fetch
    /// goes ahead.
    #[tokio::test]
    async fn an_empty_listing_in_an_account_with_no_record_still_fetches() {
        let st = store();
        let provider = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), vec![cand("h1", true)], &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
    }

    /// A new account's listing can lag the first fetch of a run, and come back empty while the
    /// only record is that fetch, still coming in. The scan has identified nothing yet, so the
    /// listing is not suspect, and the run fetches its next title too (`h1`, the first title's, is
    /// skipped for the second).
    #[tokio::test]
    async fn an_empty_listing_while_every_record_is_still_coming_in_is_trusted() {
        let st = store();
        let provider = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_new".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
        let mut second = req();
        second.tmdb_id = 999;
        second.metadata.external_id = Some("tmdb:999".into());
        assert_eq!(
            eng.acquire(second).await,
            AcquireOutcome::Pending("h2".into())
        );
    }

    /// A lapsed record (its torrent neither listed nor coming in) of another title is skipped: a
    /// fetch for this title never writes over it. A lapsed record of this title is fetched again,
    /// and written again `Pending` with its origin and its files' placements.
    #[tokio::test]
    async fn a_lapsed_record_of_another_title_is_skipped_and_one_of_the_title_is_written_again() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let st = store();
        st.put_torrent("h1".into(), other_titles_record())
            .await
            .unwrap();
        let lapsed = added_directly(
            vec![film(27205, "Movie", "2023")],
            vec![film_file("/Movie.2023.1080p.WEB.mkv", 4_000_000_000, 27205)],
        );
        st.put_torrent("h2".into(), lapsed.clone()).await.unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["h2".to_string()]);
        assert_eq!(
            st.get_torrent("h1".into()).await,
            Some(other_titles_record())
        );
        let replaced = st.get_torrent("h2".into()).await.expect("recorded");
        assert_eq!(replaced.origin, Origin::AddedDirectly);
        assert_eq!(replaced.status, OwnedStatus::Pending);
        assert_eq!(replaced.files, lapsed.files);
    }

    /// A record that is only shown (rule 7) and has outlived its torrent blocks the add of its
    /// hash, as a record of another title does, even when it holds the requested film: the fetch
    /// skips it and adds the next candidate, so no add is ever made under such a record and the
    /// staging sweep can delete one that is cut off. The record stays as it was.
    #[tokio::test]
    async fn a_fetch_skips_a_candidate_whose_record_is_only_shown_and_takes_the_next() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let shown = TorrentRecord {
            shown_only: true,
            ..added_directly(
                vec![film(27205, "Movie", "2023")],
                vec![film_file(
                    "/Movie.2023.1080p.REMUX.mkv",
                    4_000_000_000,
                    27205,
                )],
            )
        };
        let st = store();
        st.put_torrent("h1".into(), shown.clone()).await.unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["h2".to_string()]);
        assert_eq!(st.get_torrent("h1".into()).await, Some(shown));
    }

    /// A record that holds no title (rule 7: a torrent of which DMM placed no file) blocks the add
    /// of its hash too, whether it counts or is only shown: the fetch skips it and adds the next
    /// candidate, and the record stays as it was.
    #[tokio::test]
    async fn a_fetch_skips_a_candidate_whose_record_holds_no_title_and_takes_the_next() {
        use crate::torrents::fixtures::{added_directly, unplaced};
        let counting = added_directly(vec![], vec![unplaced("/Home.Video.mkv", 900_000_000)]);
        let shown = TorrentRecord {
            shown_only: true,
            ..counting.clone()
        };
        for (case, rec) in [("counting", counting), ("only shown", shown)] {
            let st = store();
            st.put_torrent("h1".into(), rec.clone()).await.unwrap();
            let provider = Arc::new(MockProvider {
                torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_h2".into(),
                    uri: String::new(),
                }),
                ..Default::default()
            });
            let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
            assert_eq!(
                eng.acquire(req()).await,
                AcquireOutcome::Pending("h2".into()),
                "{case}"
            );
            assert_eq!(
                *provider.added.lock().unwrap(),
                vec!["h2".to_string()],
                "{case}"
            );
            assert_eq!(st.get_torrent("h1".into()).await, Some(rec), "{case}");
        }
    }

    /// A candidate whose record of another title is still coming in (young and `Pending`) is in
    /// the account though the listing doesn't show it yet: it is never added, so TorBox can't hand
    /// this fetch the other title's torrent.
    #[tokio::test]
    async fn a_candidate_still_coming_in_for_another_title_is_never_added() {
        let st = store();
        let mut other = req();
        other.tmdb_id = 999;
        other.metadata.external_id = Some("tmdb:999".into());
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: other,
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let coming_in = st.get_torrent("h1".into()).await;
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["h2".to_string()]);
        assert_eq!(st.get_torrent("h1".into()).await, coming_in);
    }

    /// The lapsed record `acquire` read is written again before the claim (the scan found its
    /// torrent again, say). The fetch adds nothing, writes nothing over it, and answers that it
    /// could not fetch this time, since what it read no longer holds.
    #[tokio::test]
    async fn a_lapsed_record_written_again_before_the_claim_is_left_alone() {
        let lapsed = TitleCopy {
            request: req(),
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        let written_again = TitleCopy {
            added_at: 2,
            ..lapsed.clone()
        };
        let st = store();
        st.put_owned("h1".into(), lapsed).await.unwrap();
        let provider = Arc::new(RecordsOnListing {
            inner: MockProvider {
                torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_h1".into(),
                    uri: String::new(),
                }),
                ..Default::default()
            },
            store: st.clone(),
            write: std::sync::Mutex::new(Some((
                "h1".into(),
                TorrentRecord::single_title(&written_again),
            ))),
        });
        let eng = engine_on(provider.clone(), vec![cand("h1", true)], &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
        assert!(provider.inner.added.lock().unwrap().is_empty());
        assert_eq!(
            record_json(st.get_owned("h1".into()).await),
            record_json(Some(written_again))
        );
        assert!(st.all_staging_intents().await.is_empty());
    }

    /// The record of a torrent added directly that holds Part II and a short film, whose files the
    /// debrid service lists as `held_by_hand` does.
    fn held_by_hand_record() -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        added_directly(
            vec![
                film(165, "Back to the Future Part II", "1989"),
                film(999, "A Short", "2001"),
            ],
            vec![
                film_file(
                    "/Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv",
                    28_000_000_000,
                    165,
                ),
                film_file("/A.Short.2001.1080p.mkv", 500_000_000, 999),
            ],
        )
    }

    fn held_by_hand(hash: &str) -> TI {
        TI {
            id: hash.into(),
            hash: hash.into(),
            filename: "Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX".into(),
            status: "downloaded".into(),
            files: vec![
                video(
                    1,
                    "/Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv",
                    28_000_000_000,
                    1,
                ),
                video(2, "/A.Short.2001.1080p.mkv", 500_000_000, 1),
            ],
            ..Default::default()
        }
    }

    /// The listing missed a torrent added directly that the account still holds, so its record
    /// reads as lapsed, and TorBox answers the re-add with that torrent. The record keeps its
    /// origin, both its titles and its files' placements, and nothing is deleted.
    #[tokio::test]
    async fn a_lapsed_re_add_keeps_a_directly_added_record() {
        let st = store();
        st.put_torrent("hheld".into(), held_by_hand_record())
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new("torbox", held_by_hand("hheld")));
        let eng = engine_on(provider.clone(), vec![unshown("hheld")], &st);
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hheld".into())
        );
        let rec = st
            .get_torrent("hheld".into())
            .await
            .expect("still recorded");
        let lapsed = held_by_hand_record();
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert_eq!(rec.titles, lapsed.titles);
        assert_eq!(rec.files, lapsed.files);
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// The torrent TorBox answers the re-add of a lapsed record with holds several films, and a
    /// single-film release is still untried, so rules 34 and 35 would delete it again. It may be
    /// the torrent the account still holds: it is not deleted, and its record stays.
    #[tokio::test]
    async fn a_lapsed_re_add_of_a_set_is_not_deleted_as_a_set() {
        let (titles, files) = trilogy_placed();
        let held = crate::torrents::fixtures::added_directly(titles, files);
        let st = store();
        st.put_torrent("hset".into(), held.clone()).await.unwrap();
        let provider = Arc::new(OneTorrent::new("torbox", trilogy("hset", 1)));
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["hset".to_string()]);
        assert!(provider.deleted.lock().unwrap().is_empty());
        let rec = st.get_torrent("hset".into()).await.expect("still recorded");
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert_eq!(rec.titles, held.titles);
    }

    /// The titles and placed files of a torrent of the trilogy, as `trilogy` lists its files.
    fn trilogy_placed() -> (
        Vec<crate::torrents::HeldTitle>,
        Vec<crate::torrents::FileRecord>,
    ) {
        use crate::torrents::fixtures::{film, film_file};
        (
            vec![
                film(105, "Back to the Future", "1985"),
                film(165, "Back to the Future Part II", "1989"),
                film(196, "Back to the Future Part III", "1990"),
            ],
            vec![
                film_file(
                    "/Back.to.the.Future.1985.1080p.BluRay.REMUX.mkv",
                    30_000_000_000,
                    105,
                ),
                film_file(
                    "/Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv",
                    28_000_000_000,
                    165,
                ),
                film_file(
                    "/Back.to.the.Future.Part.III.1990.1080p.BluRay.REMUX.mkv",
                    29_000_000_000,
                    196,
                ),
            ],
        )
    }

    /// The settled record of the trilogy, which DMM fetched for Part II.
    fn trilogy_fetched_for_part_two() -> TorrentRecord {
        let (titles, files) = trilogy_placed();
        let part_two = titles[1].clone();
        crate::torrents::fixtures::fetched(&part_two, titles, files)
    }

    /// A lapsed copy DMM fetched that is a set, re-added while TorBox's lookup of the torrent
    /// fails, so the add brings back no file list to judge. A single-film release is untried. The
    /// next `observe` reads the file list and does not set the torrent aside as a set: it may be
    /// the torrent the account still holds.
    #[tokio::test]
    async fn a_re_added_lapsed_set_whose_file_list_came_late_is_not_set_aside() {
        let st = store();
        st.put_torrent("hset".into(), trilogy_fetched_for_part_two())
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new("torbox", trilogy("hset", 1)));
        *provider.info_misses.lock().unwrap() = 1;
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );

        eng.observe(&[torrent("hset", "hset", "downloaded", 100.0)])
            .await;

        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(st.get_torrent("hset".into()).await.is_some());
    }

    /// The same set, whose file list the add did bring back, after a restart: the engine that
    /// noted it as a set is gone, and the next one's `observe` still does not set it aside.
    #[tokio::test]
    async fn a_re_added_lapsed_set_is_not_set_aside_after_a_restart() {
        let st = store();
        st.put_torrent("hset".into(), trilogy_fetched_for_part_two())
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new("torbox", trilogy("hset", 1)));
        let candidates = vec![unshown("hset"), single_film("hsingle")];
        let before = engine_on(provider.clone(), candidates.clone(), &st);
        assert_eq!(
            before.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );
        drop(before);

        let after = engine_on(provider.clone(), candidates, &st);
        after
            .observe(&[torrent("hset", "hset", "downloaded", 100.0)])
            .await;

        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(st.get_torrent("hset".into()).await.is_some());
    }

    /// A provider whose listing shows another torrent, whose add of `h1` answers with a new
    /// torrent `tid_new`, and whose file list of it is the film's one file.
    fn provider_re_adding_h1() -> Arc<MockProvider> {
        Arc::new(MockProvider {
            torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_new".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_new".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        })
    }

    /// A store whose user lists the film 27205 and that holds `lapsed` as the record of `h1`.
    async fn store_listing_the_film_with(lapsed: TorrentRecord) -> Store {
        let st = store();
        crate::tasks::test_support::list(
            &st,
            "alex",
            MediaType::Movie,
            27205,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        st.put_torrent("h1".into(), lapsed).await.unwrap();
        st
    }

    /// The settled record of a torrent of the film 27205 alone, as `provider_re_adding_h1` lists
    /// its file, that was added directly.
    fn film_added_directly() -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        added_directly(
            vec![film(27205, "Movie", "2023")],
            vec![film_file("Movie.2023.1080p.x265.mkv", 10, 27205)],
        )
    }

    /// A lapsed copy DMM fetched whose torrent really left the account: the re-add answers with a
    /// new torrent, the copy is recorded `Pending`, and `observe` checks it and settles it.
    #[tokio::test]
    async fn a_lapsed_re_add_of_a_torrent_that_really_left_is_recorded_as_today() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let movie = film(27205, "Movie", "2023");
        let lapsed = fetched(
            &movie,
            vec![movie.clone()],
            vec![film_file("Movie.2023.1080p.x265.mkv", 10, 27205)],
        );
        let st = store_listing_the_film_with(lapsed).await;
        let provider = provider_re_adding_h1();
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            prober.clone(),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["h1".to_string()]);
        let rec = st.get_torrent("h1".into()).await.expect("recorded");
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert!(rec.holds(MediaKind::Movie, 27205));

        eng.observe(&[torrent("tid_new", "h1", "downloaded", 100.0)])
            .await;

        assert_eq!(prober.urls.lock().unwrap().len(), 1, "checked");
        let settled = st.get_torrent("h1".into()).await.expect("still recorded");
        assert_eq!(settled.status, OwnedStatus::Verified);
        assert_eq!(settled.re_added, None);
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// A lapsed copy written again by its re-add is added now, so the checks of the add time from
    /// now, and keeps since when the release has been in the library (rule 25).
    #[tokio::test]
    async fn a_lapsed_re_add_keeps_since_when_the_release_is_in_the_library() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let movie = film(27205, "Movie", "2023");
        let lapsed = TorrentRecord {
            added_at: 100,
            ..fetched(
                &movie,
                vec![movie.clone()],
                vec![film_file("Movie.2023.1080p.x265.mkv", 10, 27205)],
            )
        };
        let st = store_listing_the_film_with(lapsed).await;
        let eng = engine(
            provider_re_adding_h1(),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        let before = now_secs();
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
        let rec = st.get_torrent("h1".into()).await.expect("recorded");
        assert!(rec.added_at >= before, "added now: {}", rec.added_at);
        assert_eq!(rec.in_library_since(), 100);
    }

    /// A lapsed copy added directly that was settled was taken in without a check, and its re-add
    /// is the same content. Once `observe` finds the torrent complete, the record is `Verified`
    /// again, though its probe would reject it: nothing is deleted, blacklisted or fetched in its
    /// place.
    #[tokio::test]
    async fn a_re_added_lapsed_copy_added_directly_is_verified_again_unchecked() {
        let st = store_listing_the_film_with(film_added_directly()).await;
        let provider = provider_re_adding_h1();
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Corrupt))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );

        eng.observe(&[torrent("tid_new", "h1", "downloaded", 100.0)])
            .await;

        let rec = st.get_torrent("h1".into()).await.expect("still recorded");
        let lapsed = film_added_directly();
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.re_added, None);
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert_eq!(rec.files, lapsed.files);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(st.all_blacklisted_hashes().await.is_empty());
        assert_eq!(*provider.added.lock().unwrap(), vec!["h1".to_string()]);
    }

    /// The same re-added copy while its torrent is still coming in stays `Pending`, and nothing
    /// is deleted.
    #[tokio::test]
    async fn a_re_added_lapsed_copy_added_directly_still_coming_in_stays_pending() {
        let st = store_listing_the_film_with(film_added_directly()).await;
        let provider = provider_re_adding_h1();
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Corrupt))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );

        eng.observe(&[torrent("tid_new", "h1", "downloading", 40.0)])
            .await;

        assert_eq!(
            st.get_torrent("h1".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// A re-added copy added directly that the listing already shows complete is settled at once,
    /// before the checks of a copy still coming in: a lookup of its file list that keeps failing,
    /// or that lists no video file, deletes nothing of it, even past the dead timeout.
    #[tokio::test]
    async fn a_re_added_copy_listed_complete_is_settled_whatever_its_file_list_says() {
        let unreadable = MockProvider {
            fail_info_ids: HashSet::from(["tid_h1".to_string()]),
            ..Default::default()
        };
        let no_video = MockProvider {
            torrent_info: Some(TI {
                id: "tid_h1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (case, provider) in [("unreadable", unreadable), ("no video", no_video)] {
            let re_added = TorrentRecord {
                status: OwnedStatus::Pending,
                re_added: Some(OwnedStatus::Verified),
                ..film_added_directly()
            };
            assert!(re_added_unchecked(&re_added));
            let st = store();
            st.put_torrent("h1".into(), re_added).await.unwrap();
            let deleted = provider.deleted.clone();
            let eng = AcquisitionEngine::new(
                Arc::new(provider),
                Arc::new(MockScraper {
                    candidates: vec![cand("h2", true)],
                    ..Default::default()
                }),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Err(ProbeError::Corrupt))),
                st.clone(),
                config_with(prefs(), 5, DAY, 0),
            );

            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;

            let rec = st.get_torrent("h1".into()).await.expect(case);
            assert_eq!(rec.status, OwnedStatus::Verified, "{case}");
            assert_eq!(rec.re_added, None, "{case}");
            assert!(deleted.lock().unwrap().is_empty(), "{case}");
            assert!(st.all_blacklisted_hashes().await.is_empty(), "{case}");
        }
    }

    /// The record of a lapsed copy can't be written after the re-add. The torrent the add answered
    /// with may be the one the account still holds, so it is not deleted, and the lapsed record
    /// stays as it was.
    #[tokio::test]
    async fn a_lapsed_re_add_whose_record_cannot_be_written_deletes_nothing() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        st.put_torrent("hheld".into(), held_by_hand_record())
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new("torbox", held_by_hand("hheld")));
        let eng = engine_on(provider.clone(), vec![unshown("hheld")], &st);
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        // The staging intent's claim and its torrent id go through; the record's write fails.
        switch.arm_after(2, per_commit);

        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );

        switch.disarm();
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            switch.reopen().get_torrent("hheld".into()).await,
            Some(held_by_hand_record())
        );
    }

    /// A provider whose listing is `listings`, one per call, the last one repeated.
    #[derive(Debug)]
    struct ListingChanges {
        listings: std::sync::Mutex<std::collections::VecDeque<Vec<crate::rd_client::Torrent>>>,
        inner: MockProvider,
    }
    #[async_trait]
    impl DebridProvider for ListingChanges {
        fn name(&self) -> &'static str {
            "listing-changes"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            let mut listings = self.listings.lock().unwrap();
            Ok(if listings.len() > 1 {
                listings.pop_front().unwrap_or_default()
            } else {
                listings.front().cloned().unwrap_or_default()
            })
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(t).await
        }
        async fn resolve_url(
            &self,
            l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(l).await
        }
        async fn invalidate(&self, l: &crate::provider::FileLocator) {
            self.inner.invalidate(l).await
        }
    }

    /// A record of the title whose torrent is gone has the listing read before the search; the
    /// listing that guards the add is read again after it, since the search can wait on its
    /// limiter and back-off. A torrent added by hand meanwhile is not added again.
    #[tokio::test]
    async fn the_listing_that_guards_the_add_is_read_after_the_search() {
        let st = store();
        st.put_owned(
            "hgone".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let other = torrent("tid_other", "other", "downloaded", 100.0);
        let by_hand = torrent("tid_h1", "h1", "downloaded", 100.0);
        let provider = Arc::new(ListingChanges {
            listings: std::sync::Mutex::new([vec![other.clone()], vec![other, by_hand]].into()),
            inner: MockProvider {
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_h2".into(),
                    uri: String::new(),
                }),
                ..Default::default()
            },
        });
        let eng = engine_on(provider.clone(), two_ranked_candidates(), &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(
            *provider.inner.added.lock().unwrap(),
            vec!["h2".to_string()]
        );
    }

    /// Back to the Future Part II, which the tests below find inside sets of the trilogy.
    fn part_two_req() -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt0096874".into(),
            tmdb_id: 165,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Back to the Future Part II".into(),
                year: Some("1989".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:165".into()),
            },
        }
    }

    /// A cached 1080p search result for Part II, in Torrentio's form: the torrent's name, then,
    /// with `file_line`, the file the result plays inside it (as for a film in a set), then the
    /// seeders and size. A REMUX ranks above a WEB-DL.
    fn part_two_result(
        hash: &str,
        torrent_name: &str,
        file_name: &str,
        file_line: bool,
    ) -> RawCandidate {
        let file = if file_line {
            format!("\n{file_name}")
        } else {
            String::new()
        };
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("{torrent_name}{file}\n👤 50 💾 4 GB\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(1),
            file_name: Some(file_name.into()),
        }
    }

    /// A REMUX of the trilogy whose search result shows the set.
    fn shown_set(hash: &str) -> RawCandidate {
        part_two_result(
            hash,
            "Back.to.the.Future.Trilogy.1985-1990.1080p.BluRay.REMUX",
            "Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv",
            true,
        )
    }

    /// A REMUX whose search result shows a single film: only its file list tells.
    fn unshown(hash: &str) -> RawCandidate {
        part_two_result(
            hash,
            "Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX",
            "Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv",
            false,
        )
    }

    /// A WEB-DL of Part II alone, ranked below the REMUXes.
    fn single_film(hash: &str) -> RawCandidate {
        part_two_result(
            hash,
            "Back.to.the.Future.Part.II.1989.1080p.WEB-DL.x264",
            "Back.to.the.Future.Part.II.1989.1080p.WEB-DL.x264.mkv",
            false,
        )
    }

    fn video(id: u32, path: &str, bytes: u64, selected: u32) -> TorrentFile {
        TorrentFile {
            id,
            path: path.into(),
            bytes,
            selected,
        }
    }

    /// The file list of a torrent of the trilogy, each file `selected` or not: Part II is not
    /// the largest film.
    fn trilogy(hash: &str, selected: u32) -> TI {
        TI {
            id: hash.into(),
            hash: hash.into(),
            filename: "Back.to.the.Future.Trilogy.1985-1990.1080p.BluRay.REMUX".into(),
            status: "downloaded".into(),
            files: vec![
                video(
                    1,
                    "/Back.to.the.Future.1985.1080p.BluRay.REMUX.mkv",
                    30_000_000_000,
                    selected,
                ),
                video(
                    2,
                    "/Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv",
                    28_000_000_000,
                    selected,
                ),
                video(
                    3,
                    "/Back.to.the.Future.Part.III.1990.1080p.BluRay.REMUX.mkv",
                    29_000_000_000,
                    selected,
                ),
            ],
            ..Default::default()
        }
    }

    /// The file list of a torrent of Part II alone.
    fn part_two_alone(hash: &str) -> TI {
        TI {
            id: hash.into(),
            hash: hash.into(),
            filename: "Back.to.the.Future.Part.II.1989.1080p.WEB-DL.x264".into(),
            status: "downloaded".into(),
            files: vec![video(
                1,
                "/Back.to.the.Future.Part.II.1989.1080p.WEB-DL.x264.mkv",
                4_000_000_000,
                1,
            )],
            ..Default::default()
        }
    }

    /// A provider whose adds answer with the hash as the torrent id, and whose file lists are
    /// `infos`; its listing is empty.
    fn provider_listing(infos: Vec<TI>) -> Arc<MockProvider> {
        Arc::new(MockProvider {
            torrent_info_by_id: infos.into_iter().map(|i| (i.id.clone(), i)).collect(),
            ..Default::default()
        })
    }

    fn engine_on(
        provider: Arc<dyn DebridProvider>,
        candidates: Vec<RawCandidate>,
        st: &Store,
    ) -> AcquisitionEngine {
        engine(
            provider,
            Arc::new(MockScraper {
                candidates,
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        )
    }

    /// Rule 32: a set fetched for Part I holds Part II too. Listing Part II fetches nothing, and
    /// the release search is not asked.
    #[tokio::test]
    async fn a_film_held_inside_another_titles_torrent_is_not_fetched() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let st = store();
        let part_one = film(105, "Back to the Future", "1985");
        let part_two = film(165, "Back to the Future Part II", "1989");
        st.put_torrent(
            "hset".into(),
            fetched(
                &part_one,
                vec![part_one.clone(), part_two],
                vec![
                    film_file("/Back.to.the.Future.1985.mkv", 30_000_000_000, 105),
                    film_file("/Back.to.the.Future.Part.II.1989.mkv", 28_000_000_000, 165),
                ],
            ),
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hset", "hset", "downloaded", 100.0)],
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![single_film("hsingle")],
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Acquired("hset".into())
        );
        assert!(provider.added.lock().unwrap().is_empty(), "nothing added");
        assert_eq!(scraper.call_count(), 0, "no search");
    }

    /// Rules 7 and 32: a torrent that is only shown counts for nothing, so the film it holds is
    /// still fetched.
    #[tokio::test]
    async fn a_torrent_that_is_only_shown_holds_nothing_a_fetch_counts() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let st = store();
        st.put_torrent(
            "hshown".into(),
            TorrentRecord {
                shown_only: true,
                ..added_directly(
                    vec![film(27205, "Movie", "2023")],
                    vec![film_file("/Movie.2023.1080p.mkv", 4_000_000_000, 27205)],
                )
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hshown", "hshown", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), vec![cand("h1", true)], &st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
    }

    /// Rule 32 for an episode: a torrent fetched for one show holds an episode of another. That
    /// episode is not fetched; one it does not hold is.
    #[tokio::test]
    async fn an_episode_a_set_already_holds_is_not_fetched() {
        use crate::torrents::fixtures::{episode_file, fetched, show};
        let st = store();
        let other_show = show(1399, "Other Show", "2011");
        let this_show = show(27205, "Show", "2023");
        st.put_torrent(
            "hset".into(),
            fetched(
                &other_show,
                vec![other_show.clone(), this_show],
                vec![
                    episode_file("/Other.Show.S01E01.mkv", 2_000_000_000, 1399, &[(1, 1)]),
                    episode_file("/Show.S01E01.mkv", 2_000_000_000, 27205, &[(1, 1)]),
                ],
            ),
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hset", "hset", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hep2".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let episode_two = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01E02.1080p.WEB.x265\nRD+".into(),
            info_hash: "hep2".into(),
            file_idx: Some(0),
            file_name: Some("Show.S01E02.1080p.WEB.x265.mkv".into()),
        };
        let eng = engine_on(provider.clone(), vec![episode_two], &st);
        assert_eq!(
            eng.acquire(series_req_for(1)).await,
            AcquireOutcome::Acquired("hset".into())
        );
        assert!(provider.added.lock().unwrap().is_empty(), "nothing added");
        assert_eq!(
            eng.acquire(series_req_for(2)).await,
            AcquireOutcome::Pending("hep2".into())
        );
    }

    /// Rule 33: the set ranks first, yet the single film is fetched while one passes. The set is
    /// fetched when the single's resolution is on "Never", or when it was rejected.
    #[tokio::test]
    async fn a_set_is_fetched_only_when_no_single_film_release_passes() {
        let over_ceiling = RawCandidate {
            name: "Torrentio\n4k".into(),
            ..part_two_result(
                "hsingle",
                "Back.to.the.Future.Part.II.1989.2160p.WEB-DL.x264",
                "Back.to.the.Future.Part.II.1989.2160p.WEB-DL.x264.mkv",
                false,
            )
        };
        for (single, rejected, fetched) in [
            (single_film("hsingle"), false, "hsingle"),
            (over_ceiling, false, "hset"),
            (single_film("hsingle"), true, "hset"),
        ] {
            let st = store();
            if rejected {
                st.blacklist_add(
                    MediaKind::Movie,
                    165,
                    "hsingle".into(),
                    "WrongTitle",
                    now_secs(),
                )
                .await
                .unwrap();
            }
            let provider = provider_listing(vec![trilogy("hset", 1), part_two_alone("hsingle")]);
            let eng = engine_on(provider.clone(), vec![shown_set("hset"), single], &st);
            assert_eq!(
                eng.acquire(part_two_req()).await,
                AcquireOutcome::Pending(fetched.into())
            );
            assert_eq!(*provider.added.lock().unwrap(), vec![fetched.to_string()]);
        }
    }

    /// Rule 35: the top release's search result shows one film, but its file list holds three.
    /// While a single-film release is untried it is deleted again, noted as a set and not
    /// blacklisted, and the single film is fetched.
    #[tokio::test]
    async fn a_set_found_after_the_add_is_removed_again_while_singles_remain_and_is_not_blacklisted(
    ) {
        let st = store();
        let provider = provider_listing(vec![trilogy("hset", 1), part_two_alone("hsingle")]);
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hsingle".into())
        );
        assert_eq!(
            *provider.added.lock().unwrap(),
            vec!["hset".to_string(), "hsingle".to_string()]
        );
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert!(eng.is_known_set("hset"));
        assert!(st.get_torrent("hset".into()).await.is_none());
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 165)
            .await
            .is_empty());
        assert!(st.all_staging_intents().await.is_empty());
    }

    /// Rule 35: the set set aside above is the last resort. Once the single film was rejected, it
    /// is fetched, and kept.
    #[tokio::test]
    async fn it_is_used_once_every_single_was_rejected() {
        let st = store();
        let provider = provider_listing(vec![trilogy("hset", 1), part_two_alone("hsingle")]);
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hsingle".into())
        );
        // `observe` rejects the single film: blacklisted for the title, and forgotten.
        st.blacklist_add(
            MediaKind::Movie,
            165,
            "hsingle".into(),
            "WrongTitle",
            now_secs(),
        )
        .await
        .unwrap();
        st.forget_torrent("hsingle".into()).await.unwrap();
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );
        assert_eq!(
            *provider.added.lock().unwrap(),
            vec![
                "hset".to_string(),
                "hsingle".to_string(),
                "hset".to_string()
            ]
        );
        assert_eq!(
            *provider.deleted.lock().unwrap(),
            vec!["hset".to_string()],
            "kept this time"
        );
        assert!(st.get_torrent("hset".into()).await.is_some());
    }

    /// A debrid service of one `kind` that holds one torrent, `info`, whatever is added. On
    /// Real-Debrid a selection is what the service holds of the torrent; TorBox holds every file of
    /// it whatever is selected.
    #[derive(Debug)]
    struct OneTorrent {
        kind: &'static str,
        info: std::sync::Mutex<TI>,
        selections: std::sync::Mutex<Vec<String>>,
        deleted: std::sync::Mutex<Vec<String>>,
        /// The infohash of every add, in call order.
        added: std::sync::Mutex<Vec<String>>,
        /// How many file-list lookups fail before they answer, as TorBox's lookup of a torrent
        /// it holds sometimes does.
        info_misses: std::sync::Mutex<usize>,
    }
    impl OneTorrent {
        fn new(kind: &'static str, info: TI) -> OneTorrent {
            OneTorrent {
                kind,
                info: std::sync::Mutex::new(info),
                selections: Default::default(),
                deleted: Default::default(),
                added: Default::default(),
                info_misses: Default::default(),
            }
        }
        /// The ids of the files the service holds.
        fn held(&self) -> Vec<u32> {
            let info = self.info.lock().unwrap();
            info.files
                .iter()
                .filter(|f| f.selected == 1)
                .map(|f| f.id)
                .collect()
        }
    }
    #[async_trait]
    impl DebridProvider for OneTorrent {
        fn name(&self) -> &'static str {
            self.kind
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            Ok(vec![])
        }
        async fn get_torrent_info(&self, _id: &str) -> Result<TI, reqwest::Error> {
            {
                let mut misses = self.info_misses.lock().unwrap();
                if *misses > 0 {
                    *misses -= 1;
                    return Err(crate::provider::synthetic_bad_gateway(b"no such torrent"));
                }
            }
            Ok(self.info.lock().unwrap().clone())
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            let hash = magnet.rsplit("btih:").next().unwrap_or("").to_string();
            self.added.lock().unwrap().push(hash);
            Ok(AddMagnetResponse {
                id: self.info.lock().unwrap().id.clone(),
                uri: String::new(),
            })
        }
        async fn select_files(&self, _t: &str, ids: &str) -> Result<(), reqwest::Error> {
            self.selections.lock().unwrap().push(ids.to_string());
            if self.kind == "real-debrid" {
                let ids: Vec<&str> = ids.split(',').collect();
                for f in &mut self.info.lock().unwrap().files {
                    f.selected = u32::from(ids.contains(&f.id.to_string().as_str()));
                }
            }
            Ok(())
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            self.deleted.lock().unwrap().push(t.to_string());
            Ok(())
        }
        async fn resolve_url(
            &self,
            _l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            Err(crate::error::AppError::Unavailable)
        }
        async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
    }

    /// Rule 34: on Real-Debrid, which holds only what is selected, a fetch of Part II from the
    /// trilogy selects Part II's file alone, though Part I is larger.
    #[tokio::test]
    async fn on_real_debrid_a_film_fetch_selects_the_listed_films_file_alone() {
        let st = store();
        let provider = Arc::new(OneTorrent::new("real-debrid", trilogy("hset", 0)));
        let eng = engine_on(provider.clone(), vec![shown_set("hset")], &st);
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );
        assert_eq!(*provider.selections.lock().unwrap(), vec!["2".to_string()]);
        assert_eq!(provider.held(), vec![2]);
    }

    /// Rule 34: TorBox holds every file of a torrent, so a fetch of Part II from the trilogy
    /// brings the other two films along, and nothing is deleted.
    #[tokio::test]
    async fn on_torbox_the_whole_set_arrives() {
        let st = store();
        let provider = Arc::new(OneTorrent::new("torbox", trilogy("hset", 1)));
        let eng = engine_on(provider.clone(), vec![shown_set("hset")], &st);
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );
        assert_eq!(provider.held(), vec![1, 2, 3]);
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// Rule 6: the record of a set fetched for Part II is fetched, pending, and holds Part II as
    /// the title it was fetched for, its files unread until the scan places the other films.
    #[tokio::test]
    async fn the_record_of_a_fetched_set_names_the_film_it_was_fetched_for() {
        let st = store();
        let provider = provider_listing(vec![trilogy("hset", 1)]);
        let eng = engine_on(provider, vec![shown_set("hset")], &st);
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hset".into())
        );
        let rec = st.get_torrent("hset".into()).await.expect("recorded");
        assert_eq!(rec.origin, Origin::Fetched);
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(
            rec.fetched_for,
            Some(crate::torrents::FetchedFor {
                kind: MediaKind::Movie,
                tmdb_id: 165,
                season: None,
                episode: None,
            })
        );
        assert!(rec.counts());
        assert_eq!(
            rec.titles,
            vec![crate::torrents::HeldTitle::from_request(&part_two_req())]
        );
        assert!(!rec.files_read());
    }

    /// Rule 34: a set none of whose files is named after Part II is never fetched for it: neither
    /// one whose search result showed a single film, nor one whose result showed the set. Each is
    /// deleted again, and neither is blacklisted.
    #[tokio::test]
    async fn a_set_that_names_no_file_after_the_film_is_never_fetched_for_it() {
        let st = store();
        let provider = provider_listing(vec![
            godfather_collection("hunshown"),
            godfather_collection("hshown"),
        ]);
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hunshown"), shown_set("hshown")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::NoAcceptableRelease
        );
        assert_eq!(
            *provider.deleted.lock().unwrap(),
            vec!["hunshown".to_string(), "hshown".to_string()]
        );
        assert!(st.all_torrents().await.is_empty());
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 165)
            .await
            .is_empty());
        assert!(st.all_staging_intents().await.is_empty());
    }

    /// The file list of a collection of two other films, listed for Part II by mistake.
    fn godfather_collection(hash: &str) -> TI {
        TI {
            id: hash.into(),
            hash: hash.into(),
            filename: "The.Godfather.Collection.1080p.BluRay".into(),
            status: "downloaded".into(),
            files: vec![
                video(1, "/The.Godfather.1972.1080p.BluRay.mkv", 20_000_000_000, 1),
                video(
                    2,
                    "/The.Godfather.Part.II.1974.1080p.BluRay.mkv",
                    22_000_000_000,
                    1,
                ),
            ],
            ..Default::default()
        }
    }

    /// A set none of whose files is named after the film is remembered for that film, so a later
    /// fetch for it does not add it again.
    #[tokio::test]
    async fn a_set_without_the_film_is_not_tried_again_for_it() {
        let st = store();
        let provider = provider_listing(vec![godfather_collection("hunshown")]);
        let eng = engine_on(provider.clone(), vec![unshown("hunshown")], &st);
        for _ in 0..2 {
            assert_eq!(
                eng.acquire(part_two_req()).await,
                AcquireOutcome::NoAcceptableRelease
            );
        }
        assert_eq!(
            *provider.added.lock().unwrap(),
            vec!["hunshown".to_string()]
        );
    }

    /// A set set aside while a single-film release is untried spends no add attempt: with one
    /// attempt allowed, the single film behind it is still fetched.
    #[tokio::test]
    async fn a_set_set_aside_spends_no_add_attempt() {
        let st = store();
        let provider = provider_listing(vec![trilogy("hset", 1), part_two_alone("hsingle")]);
        let eng = AcquisitionEngine::new(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![unshown("hset"), single_film("hsingle")],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            config_with(prefs(), 1, 1800, 600),
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hsingle".into())
        );
    }

    /// Rule 33: once no single-film release is left (the one here fails to add), the sets are
    /// tried in rank order, a set found after its add among them: the REMUX found after the add
    /// goes before the BluRay the search showed.
    #[tokio::test]
    async fn sets_are_tried_in_rank_order_once_no_single_film_release_is_left() {
        let st = store();
        let shown_bluray = part_two_result(
            "hshown",
            "Back.to.the.Future.Trilogy.1985-1990.1080p.BluRay.x264",
            "Back.to.the.Future.Part.II.1989.1080p.BluRay.x264.mkv",
            true,
        );
        let provider = Arc::new(MockProvider {
            torrent_info_by_id: [
                ("hfound".to_string(), trilogy("hfound", 1)),
                ("hshown".to_string(), trilogy("hshown", 1)),
            ]
            .into_iter()
            .collect(),
            fail_add_magnet_hashes: ["hsingle".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hfound"), shown_bluray, single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hfound".into())
        );
        assert_eq!(
            *provider.added.lock().unwrap(),
            vec![
                "hfound".to_string(),
                "hsingle".to_string(),
                "hfound".to_string()
            ]
        );
    }

    /// Rule 36: Real-Debrid lists a torrent's files unselected right after the add, and the whole
    /// list counts: three unselected films still make a set.
    #[tokio::test]
    async fn a_release_whose_files_are_unselected_after_the_add_is_judged_on_all_of_them() {
        let st = store();
        let provider = provider_listing(vec![trilogy("hset", 0), part_two_alone("hsingle")]);
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hsingle".into())
        );
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert!(eng.is_known_set("hset"));
    }

    /// A set the fetch put back is gone from the account, but the next listing can still show it,
    /// as the provider's listing lags a delete. The fetch leaves a removal mark, so the account
    /// mirror does not record it as added directly, and none of its films comes into the library
    /// to go on the designated user's list (the scan gives the pass's new titles to
    /// `watchlist::assign_direct_adds`).
    #[tokio::test]
    async fn a_set_put_back_and_still_listed_is_not_recorded_by_the_mirror() {
        let st = store();
        let provider = provider_listing(vec![trilogy("hset", 1), part_two_alone("hsingle")]);
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        assert_eq!(
            eng.acquire(part_two_req()).await,
            AcquireOutcome::Pending("hsingle".into())
        );
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        let still_listed = TI {
            links: vec![
                "https://cdn/1".into(),
                "https://cdn/2".into(),
                "https://cdn/3".into(),
            ],
            ..trilogy("hset", 1)
        };
        let part_one = MediaMetadata {
            title: "Back to the Future".into(),
            year: Some("1985".into()),
            media_type: MediaType::Movie,
            external_id: Some("tmdb:105".into()),
        };
        let tmdb = crate::tmdb_client::TmdbClient::offline().await;
        // Shown to the mirror as if the scan had shown it: the scan itself hides a hash removed
        // this lately that it does not remember (`tasks::listed_torrent`).
        let pass = crate::tasks::record_mirror_owned(
            &st,
            &tmdb,
            &crate::tasks::test_support::shown_as_identified(vec![(still_listed, part_one)]),
            &st.numberings(),
            now_secs(),
            &|| false,
        )
        .await;
        assert!(
            st.get_torrent("hset".into()).await.is_none(),
            "not recorded"
        );
        assert!(pass.new_titles.is_empty(), "{:?}", pass.new_titles);
    }

    #[tokio::test]
    async fn acquire_rolls_back_an_add_whose_owned_record_cannot_be_written() {
        // The add succeeded but the Pending record couldn't be written: the torrent would sit in the
        // account untracked — skipped by every later acquire as "already in the account", then
        // adopted by the account mirror as a copy added directly (never title-checked or
        // probed). Delete it (it was absent before the add, so the id is ours) and retry later.
        // The staging intent and its torrent id are written; every write after them fails.
        for fail_delete in [false, true] {
            let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
            let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_h1".into(),
                    uri: String::new(),
                }),
                deleted: deleted.clone(),
                fail_delete,
                ..Default::default()
            });
            let eng = engine(
                provider,
                Arc::new(MockScraper {
                    candidates: vec![cand("h1", true)],
                    ..Default::default()
                }),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st,
            );
            switch.arm_after(2, per_commit);
            let out = eng.acquire(req()).await;
            assert_eq!(out, AcquireOutcome::TemporarilyUnavailable);
            assert_eq!(
                *deleted.lock().unwrap(),
                vec!["tid_h1".to_string()],
                "the untracked add is deleted"
            );
            switch.disarm();
            let st = switch.reopen();
            assert!(st.get_owned("h1".into()).await.is_none());
            if fail_delete {
                // The torrent is still there, unchecked: its intent stays open, so the account
                // mirror leaves it alone and the staging sweep deletes it.
                assert_eq!(
                    st.all_staging_intents().await,
                    vec![(
                        "h1".to_string(),
                        crate::store::StagingIntent {
                            torrent_id: Some("tid_h1".into()),
                            started_at: st.all_staging_intents().await[0].1.started_at,
                        }
                    )]
                );
            }
        }
    }

    /// A provider whose `add_magnet` never answers (the request is in flight when the job is cut
    /// off); its listing is empty.
    #[derive(Debug, Default)]
    struct HangingAdd;
    #[async_trait]
    impl DebridProvider for HangingAdd {
        fn name(&self) -> &'static str {
            "hanging-add"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            Ok(vec![])
        }
        async fn get_torrent_info(&self, _id: &str) -> Result<TI, reqwest::Error> {
            Ok(TI::default())
        }
        async fn add_magnet(&self, _magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            std::future::pending().await
        }
        async fn select_files(&self, _t: &str, _f: &str) -> Result<(), reqwest::Error> {
            Ok(())
        }
        async fn delete_torrent(&self, _t: &str) -> Result<(), reqwest::Error> {
            Ok(())
        }
        async fn resolve_url(
            &self,
            _l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            Err(crate::error::AppError::Unavailable)
        }
        async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
    }

    /// An acquire cut off while its add is in flight (the job dropped on shutdown, a caught panic)
    /// leaves a staging intent, so the account mirror never adopts the unchecked torrent if the add
    /// landed, and the staging sweep deletes it once it is listed.
    #[tokio::test]
    async fn an_acquire_cut_off_mid_add_leaves_an_intent_the_sweep_resolves() {
        let st = store();
        let eng = engine(
            Arc::new(HangingAdd),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let cut = tokio::time::timeout(Duration::from_millis(300), eng.acquire(req())).await;
        assert!(cut.is_err(), "the add never answers, so acquire is cut off");
        assert!(st.get_owned("h1".into()).await.is_none());
        let intents = st.all_staging_intents().await;
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert_eq!(intents[0].0, "h1");
        assert_eq!(intents[0].1.torrent_id, None);

        // The add did land: the mirror leaves it alone, and the next start's sweep deletes it.
        let listing = vec![torrent("tid_h1", "h1", "downloaded", 100.0)];
        let tmdb = crate::tmdb_client::TmdbClient::offline().await;
        let info = downloaded_movie("tid_h1", "h1");
        crate::tasks::record_mirror_owned(
            &st,
            &tmdb,
            &crate::tasks::test_support::shown_as_identified(vec![(info, meta())]),
            &st.numberings(),
            crate::now_unix_secs(),
            &|| false,
        )
        .await;
        assert!(st.get_owned("h1".into()).await.is_none(), "not mirrored");
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        };
        // The next start: this process's note of the intent is gone.
        st.forget_local_staging_intents();
        let swept =
            crate::upgrade::sweep_staging_intents(&st, &provider, &listing, now_secs() + 1).await;
        assert_eq!(
            swept.deleted,
            std::collections::HashSet::from(["h1".to_string()])
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["tid_h1".to_string()]);
        assert!(st.all_staging_intents().await.is_empty());
    }

    /// The episode monitor and the upgrade job stage through one staging table. While another
    /// stager holds the top candidate's intent, `acquire` adds nothing (on TorBox the add would
    /// return the other stager's torrent id, which either side might then delete) and retries
    /// later; the open intent is left as it was.
    #[tokio::test]
    async fn acquire_adds_nothing_while_another_stager_holds_the_candidate() {
        let st = store();
        assert!(st.claim_staging_intent("h1".into(), 7).await.unwrap());
        let provider = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(req()).await;
        assert_eq!(out, AcquireOutcome::TemporarilyUnavailable);
        assert!(provider.added.lock().unwrap().is_empty(), "nothing added");
        assert!(
            provider.deleted.lock().unwrap().is_empty(),
            "nothing deleted"
        );
        assert!(st.get_owned("h1".into()).await.is_none());
        let intents = st.all_staging_intents().await;
        assert_eq!(intents.len(), 1);
        assert_eq!((intents[0].0.as_str(), intents[0].1.started_at), ("h1", 7));
    }

    /// TorBox queued the add (the account is at its active-download limit; the client deleted the
    /// queued entry and reported the provider busy): `acquire` closes the intent and stops, rather
    /// than queueing every next candidate the same way, and says the provider is busy, so its caller
    /// stops acquiring other titles too.
    #[tokio::test]
    async fn acquire_stops_when_the_provider_is_busy() {
        let st = store();
        let provider = Arc::new(MockProvider {
            add_magnet_busy: true,
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(req()).await;
        assert_eq!(out, AcquireOutcome::ProviderBusy);
        assert_eq!(provider.added.lock().unwrap().len(), 1, "one add attempt");
        assert!(st.all_staging_intents().await.is_empty());
        assert!(st.all_copies().await.is_empty());
    }

    /// An owned record as JSON, to compare whole records (`TitleCopy` has no `PartialEq`).
    fn record_json(rec: Option<TitleCopy>) -> Option<String> {
        rec.map(|r| serde_json::to_string(&r).unwrap())
    }

    /// `monitor_episodes` asks `acquire` about every missing episode of a show in turn. A pack added
    /// for S01E01 seconds ago is `Pending`, and a lagging TorBox listing may not show it yet. Asked
    /// for S01E02, `acquire` counts that young record as in flight, as `observe` (which reaps an
    /// absent `Pending` record only past the dead timeout) and the episode planner do: it answers
    /// with the pack, adds nothing and leaves the record alone, instead of adding a duplicate single
    /// or re-adding the pack over its record. A `Pending` record past the dead timeout is a lapsed
    /// copy, and the episode is acquired again.
    #[tokio::test]
    async fn acquire_counts_a_young_unlisted_pending_pack_as_in_flight() {
        for (age, in_flight) in [(0, true), (601, false)] {
            let st = store();
            let pack = TitleCopy {
                request: series_req_for(1),
                origin: Origin::Fetched,
                added_at: now_secs() - age,
                status: OwnedStatus::Pending,
                provides: vec![(1, 1)],
                quality: None,
            };
            st.put_owned("hp".into(), pack.clone()).await.unwrap();
            let provider = Arc::new(MockProvider {
                torrents: vec![torrent("tother", "hother", "downloaded", 100.0)],
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_new".into(),
                    uri: String::new(),
                }),
                ..Default::default()
            });
            let eng = engine(
                provider.clone(),
                Arc::new(MockScraper {
                    candidates: vec![cand("hs2", true), cand("hp", true)],
                    ..Default::default()
                }),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            let out = eng.acquire(series_req_for(2)).await;
            if in_flight {
                assert_eq!(out, AcquireOutcome::Acquired("hp".into()));
                assert!(provider.added.lock().unwrap().is_empty(), "nothing added");
                assert_eq!(
                    record_json(st.get_owned("hp".into()).await),
                    record_json(Some(pack)),
                    "the pack's record is untouched"
                );
            } else {
                assert!(
                    matches!(out, AcquireOutcome::Pending(_)),
                    "a lapsed copy is acquired again, got {out:?}"
                );
                assert!(!provider.added.lock().unwrap().is_empty());
            }
        }
    }

    /// A provider that, on its first listing, writes `rec` as the record of `hash` (another stager
    /// recording the candidate between `acquire`'s read of the records and its claim, while a
    /// lagging listing doesn't show its torrent yet), then delegates to `inner`.
    struct RecordsOnListing {
        inner: MockProvider,
        store: Store,
        write: std::sync::Mutex<Option<(String, TorrentRecord)>>,
    }
    impl std::fmt::Debug for RecordsOnListing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RecordsOnListing").finish_non_exhaustive()
        }
    }
    #[async_trait]
    impl DebridProvider for RecordsOnListing {
        fn name(&self) -> &'static str {
            "records-on-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            let write = self.write.lock().unwrap().take();
            if let Some((hash, rec)) = write {
                self.store.put_torrent(hash, rec).await.unwrap();
            }
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(t).await
        }
        async fn resolve_url(
            &self,
            l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(l).await
        }
        async fn invalidate(&self, l: &crate::provider::FileLocator) {
            self.inner.invalidate(l).await
        }
    }

    /// The top candidate is recorded as owned after `acquire` read the records and saw it unowned:
    /// by the upgrade job, say, whose add a lagging listing doesn't show yet. Adding it would return that
    /// torrent's id on TorBox and overwrite its record, so `acquire` re-reads the store after its
    /// claim. A record of this title that supplies the request is the answer; one of another title
    /// is skipped, and the next candidate is added. No staging intent is left open either way.
    #[tokio::test]
    async fn acquire_never_adds_a_candidate_recorded_since_its_scan() {
        let mirror = TitleCopy {
            request: req(),
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        let mut other_title = req();
        other_title.tmdb_id = 99;
        other_title.metadata.external_id = Some("tmdb:99".into());
        let other = TitleCopy {
            request: other_title,
            ..mirror.clone()
        };
        for (rec, this_title) in [(mirror, true), (other, false)] {
            let st = store();
            let provider = Arc::new(RecordsOnListing {
                inner: MockProvider {
                    add_magnet: Some(AddMagnetResponse {
                        id: "tid_h2".into(),
                        uri: String::new(),
                    }),
                    ..Default::default()
                },
                store: st.clone(),
                write: std::sync::Mutex::new(Some((
                    "h1".into(),
                    TorrentRecord::single_title(&rec),
                ))),
            });
            let eng = engine(
                provider.clone(),
                Arc::new(MockScraper {
                    candidates: vec![cand("h1", true), cand("h2", true)],
                    ..Default::default()
                }),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            let out = eng.acquire(req()).await;
            let added = provider.inner.added.lock().unwrap().clone();
            if this_title {
                assert_eq!(out, AcquireOutcome::Acquired("h1".into()));
                assert!(added.is_empty(), "nothing added: {added:?}");
            } else {
                assert_eq!(out, AcquireOutcome::Pending("h2".into()));
                assert_eq!(added, vec!["h2".to_string()]);
            }
            assert_eq!(
                record_json(st.get_owned("h1".into()).await),
                record_json(Some(rec)),
                "the other stager's record is untouched"
            );
            assert!(st.all_staging_intents().await.is_empty());
        }
    }

    /// A record that is only shown, written for the top candidate after `acquire` read the records
    /// (the account mirror's record of a blacklisted torrent, say), is found again under the claim
    /// and blocks the add as any record does: the next candidate is added, and the record and the
    /// staging intents are left as they were.
    #[tokio::test]
    async fn acquire_never_adds_a_candidate_whose_record_written_since_its_scan_is_only_shown() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let shown = TorrentRecord {
            shown_only: true,
            ..added_directly(
                vec![film(27205, "Movie", "2023")],
                vec![film_file(
                    "/Movie.2023.1080p.x265.mkv",
                    4_000_000_000,
                    27205,
                )],
            )
        };
        let st = store();
        let provider = Arc::new(RecordsOnListing {
            inner: MockProvider {
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_h2".into(),
                    uri: String::new(),
                }),
                ..Default::default()
            },
            store: st.clone(),
            write: std::sync::Mutex::new(Some(("h1".into(), shown.clone()))),
        });
        let eng = engine_on(
            provider.clone(),
            vec![cand("h1", true), cand("h2", true)],
            &st,
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(
            *provider.inner.added.lock().unwrap(),
            vec!["h2".to_string()]
        );
        assert_eq!(st.get_torrent("h1".into()).await, Some(shown));
        assert!(st.all_staging_intents().await.is_empty());
    }

    #[tokio::test]
    async fn acquire_tries_next_candidate_when_add_magnet_fails() {
        // The top-ranked candidate's add_magnet fails (a provider hiccup / "already queued"); acquire
        // must fall through to the next-best candidate rather than giving up (the add-fail→continue
        // path at the top of the candidate loop).
        let st = store();
        let h1 = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Movie.2023.1080p.REMUX.x265\nRD+".into(), // REMUX tier → ranked FIRST
            info_hash: "h1".into(),
            file_idx: Some(0),
            file_name: Some("Movie.2023.1080p.REMUX.mkv".into()),
        };
        let h2 = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Movie.2023.1080p.WEB.x265\nRD+".into(),
            info_hash: "h2".into(),
            file_idx: Some(0),
            file_name: Some("Movie.2023.1080p.WEB.mkv".into()),
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![h1, h2],
            ..Default::default()
        });
        let mut info_by_id = std::collections::HashMap::new();
        info_by_id.insert(
            "h2".to_string(),
            TI {
                id: "h2".into(),
                hash: "h2".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.WEB.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            },
        );
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_add_magnet_hashes: ["h1".to_string()].into_iter().collect(),
            torrent_info_by_id: info_by_id,
            ..Default::default()
        });
        let eng = engine(
            provider,
            scraper,
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(req()).await;
        assert_eq!(
            out,
            AcquireOutcome::Pending("h2".into()),
            "falls through to the next candidate after the top candidate's add failure"
        );
        assert!(
            st.get_owned("h2".into()).await.is_some(),
            "the second candidate is recorded Pending"
        );
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "the failed candidate is not recorded owned"
        );
        assert!(
            st.all_staging_intents().await.is_empty(),
            "a failed add closes its staging intent, a recorded one too"
        );
    }

    #[tokio::test]
    async fn acquire_idempotent_when_already_owned_and_present() {
        // Owned AND present in the provider listing (provider_returning lists the hash) → idempotent.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Acquired("h1".into())
        );
        // Idempotent means the existing record is UNTOUCHED — a spurious re-add would overwrite it
        // (reset status to Pending, bump added_at, rewrite the origin). Assert it's intact.
        let rec = st.get_owned("h1".into()).await.expect("record kept");
        assert_eq!(
            rec.status,
            OwnedStatus::Verified,
            "status must not be reset"
        );
        assert_eq!(rec.added_at, 1, "added_at must not be bumped (no re-add)");
        assert_eq!(
            rec.origin,
            Origin::AddedDirectly,
            "the origin must be preserved"
        );
    }

    #[tokio::test]
    async fn acquire_short_circuits_on_a_lower_ranked_owned_present_candidate() {
        // ACQ1 regression: a higher-ranked NON-owned candidate is scraped FIRST, but a lower-ranked
        // candidate is already owned AND present. acquire must short-circuit as Acquired(owned)
        // regardless of rank order — NOT add_magnet the higher-ranked one as a DUPLICATE.
        let st = store();
        st.put_owned(
            "h_owned".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        // h_new ranks higher (BluRay source tier > the default's unknown tier); the provider lists
        // ONLY h_owned as present, not h_new.
        let h_new = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Movie.2023.1080p.BluRay.x265\nRD+".into(),
            info_hash: "h_new".into(),
            file_idx: Some(0),
            file_name: Some("Movie.2023.1080p.BluRay.x265.mkv".into()),
        };
        let eng = engine(
            provider_returning("downloaded", "h_owned"),
            Arc::new(MockScraper {
                candidates: vec![h_new, cand("h_owned", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Acquired("h_owned".into()),
            "must short-circuit on the owned+present candidate, not add the higher-ranked h_new"
        );
        let rec = st.get_owned("h_owned".into()).await.expect("record kept");
        assert_eq!(rec.added_at, 1, "no spurious re-add of the owned record");
    }

    #[tokio::test]
    async fn acquire_reacquires_owned_but_absent_title() {
        // Owned (Verified) record exists, but the torrent is NOT in the provider listing — it lapsed
        // (cache lost / externally deleted). acquire must RE-add it (Pending), not short-circuit as
        // already-acquired (the documented availability re-acquire). Regression guard.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        // Provider lists NOTHING (h1 absent), but add_magnet/info succeed.
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_h1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into()),
            "an owned-but-absent title must be re-acquired, not treated as already-acquired"
        );
    }

    #[tokio::test]
    async fn acquire_reaps_a_lapsed_superseded_owned_record() {
        // A watchlist-owned copy hB has lapsed off the provider (absent), while the scrape now tops
        // with a BETTER, un-owned release hA. acquire adds hA (Pending) and must reap hB's
        // now-orphaned record — otherwise it lingers as a Verified-but-absent zombie
        // (`reap_absent_mirror_owned` cleans only copies added directly).
        let st = store();
        st.put_owned(
            "hB".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        // Listing is non-empty (an unrelated torrent) but hB is absent; add/info succeed for hA.
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hA".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_hA".into(),
                hash: "hA".into(),
                status: "downloaded".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        // hA is 1080p (ranks above the 720p hB), both cached — so hA is added and hB is the lapsed
        // owned copy that must be reaped.
        let hb_720 = RawCandidate {
            name: "Torrentio\n720p".into(),
            description: "Movie.2023.720p.x265\nRD+".into(),
            info_hash: "hB".into(),
            file_idx: Some(0),
            file_name: Some("Movie.2023.720p.x265.mkv".into()),
        };
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("hA", true), hb_720],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("hA".into()),
        );
        assert!(
            st.get_owned("hB".into()).await.is_none(),
            "the lapsed superseded owned record must be reaped"
        );
        assert!(
            st.get_owned("hA".into()).await.is_some(),
            "the newly added hash must be recorded Pending"
        );
    }

    /// Rule 56 of the torrent-holds-files design: how a copy arrived plays no part in the reap. A
    /// lapsed record of the slot is forgotten whether it was fetched for a list, is the account's
    /// own.
    #[tokio::test]
    async fn a_lapsed_record_is_reaped_whatever_way_it_arrived() {
        for origin in [Origin::Fetched, Origin::AddedDirectly] {
            let st = store();
            st.put_owned(
                "hold".into(),
                TitleCopy {
                    request: req(),
                    origin,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            let eng = engine(
                Arc::new(MockProvider::default()),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            let present: std::collections::HashSet<String> = ["hnew".to_string()].into();
            eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
                .await;
            assert!(st.get_owned("hold".into()).await.is_none(), "{origin:?}");
        }
    }

    /// The reap takes a lapsed record for the film's when it holds the film's copy, or, its files
    /// unread, the film as its one title. A lapsed torrent that holds the film only beside another
    /// title's copy (an extra) is not the film's copy, and is kept.
    #[tokio::test]
    async fn the_reap_of_a_lapsed_copy_tells_a_films_record_by_its_copy_of_the_film() {
        use crate::torrents::fixtures::{added_directly, beside, film, film_file};
        let st = store();
        let movie = crate::torrents::HeldTitle::from_request(&req());
        let other = film(999, "Other", "2020");
        st.put_torrent(
            "hcopy".into(),
            added_directly(
                vec![other.clone(), movie.clone()],
                vec![
                    film_file("Other.2020.mkv", 2_000_000_000, 999),
                    film_file("Movie.2023.mkv", 2_000_000_000, 27205),
                ],
            ),
        )
        .await
        .unwrap();
        st.put_torrent(
            "hbeside".into(),
            added_directly(
                vec![other, movie],
                vec![
                    film_file("Other.2020.mkv", 2_000_000_000, 999),
                    beside(
                        "Movie.2023.Featurette.mkv",
                        900_000_000,
                        MediaKind::Movie,
                        27205,
                    ),
                ],
            ),
        )
        .await
        .unwrap();
        st.put_owned(
            "hunread".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine_on(Arc::new(MockProvider::default()), vec![], &st);
        let present = HashSet::from(["hnew".to_string()]);
        eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
            .await;
        assert_eq!(st.get_torrent("hcopy".into()).await, None);
        assert_eq!(st.get_torrent("hunread".into()).await, None);
        assert!(st.get_torrent("hbeside".into()).await.is_some());
    }

    /// A `Pending` record of the same slot that the listing doesn't show is kept while it is in
    /// flight ([`in_flight`]): a lagging TorBox listing may not show its torrent yet, and forgetting
    /// its record would leave that torrent in the account with no record and no staging intent, for
    /// the account mirror to adopt unchecked. `acquire` answers with it and fetches nothing (rule
    /// 32), and the reap after another add leaves it too. Once past the dead timeout it is lapsed: a
    /// new release is fetched, and the reap forgets the old record.
    #[tokio::test]
    async fn acquire_keeps_a_young_unlisted_pending_same_slot_record() {
        for (age, kept) in [(0, true), (601, false)] {
            let st = store();
            let old = TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs() - age,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            };
            st.put_owned("hOld".into(), old.clone()).await.unwrap();
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![torrent("tid_other", "other", "downloaded", 100.0)],
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_hNew".into(),
                    uri: String::new(),
                }),
                torrent_info: Some(TI {
                    id: "tid_hNew".into(),
                    hash: "hNew".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let eng = engine(
                provider,
                Arc::new(MockScraper {
                    candidates: vec![cand("hNew", true)],
                    ..Default::default()
                }),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            // Rule 32: a copy still coming in holds the title, so nothing is fetched for it.
            let expected = if kept {
                AcquireOutcome::Acquired("hold".into())
            } else {
                AcquireOutcome::Pending("hNew".into())
            };
            assert_eq!(eng.acquire(req()).await, expected, "age {age}");
            if kept {
                let present = HashSet::from(["other".to_string()]);
                eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
                    .await;
                assert_eq!(
                    record_json(st.get_owned("hOld".into()).await),
                    record_json(Some(old)),
                    "an in-flight record is kept"
                );
            } else {
                assert!(
                    st.get_owned("hOld".into()).await.is_none(),
                    "a lapsed Pending record past the dead timeout is reaped"
                );
            }
        }
    }

    #[tokio::test]
    async fn acquire_reaps_a_lapsed_superseded_episode_singleton() {
        // Series analogue of the movie reap: after adding a NEW hash hA for the S01E01 request, a
        // DIFFERENT owned record that is a SINGLETON for that EXACT (season, episode) and has lapsed
        // off the provider (absent) is reaped — while records that are NOT an exact-slot supersede are
        // KEPT: a singleton for a DIFFERENT episode and a PACK covering it plus others. While a
        // still-PRESENT singleton for the same episode is recorded, the episode is held and nothing
        // is fetched or reaped (rule 32).
        let st = store();
        let series_req = AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Show".into(),
                year: Some("2023".into()),
                media_type: MediaType::Show,
                external_id: Some("tmdb:27205".into()),
            },
        };
        // hB — lapsed singleton for the requested (1,1): the record that must be reaped.
        st.put_owned(
            "hB".into(),
            TitleCopy {
                request: series_req.clone(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![(1, 1)],
                quality: None,
            },
        )
        .await
        .unwrap();
        // hOther — lapsed singleton for a DIFFERENT episode (1,2): wrong slot → KEPT.
        st.put_owned(
            "hOther".into(),
            TitleCopy {
                request: series_req.clone(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![(1, 2)],
                quality: None,
            },
        )
        .await
        .unwrap();
        // hPack — lapsed PACK covering (1,1) plus another episode: not a singleton → KEPT.
        st.put_owned(
            "hPack".into(),
            TitleCopy {
                request: series_req.clone(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![(1, 1), (1, 2)],
                quality: None,
            },
        )
        .await
        .unwrap();
        // hPresent — singleton for the requested (1,1) but STILL PRESENT on the provider → KEPT.
        let present_singleton = TitleCopy {
            request: series_req.clone(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1)],
            quality: None,
        };
        st.put_owned("hPresent".into(), present_singleton.clone())
            .await
            .unwrap();
        // Listing is non-empty and contains hPresent (so it reads as still present); hB/hOther/hPack
        // are absent. add/info succeed for the newly-added hA.
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hPresent", "hPresent", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hA".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_hA".into(),
                hash: "hA".into(),
                status: "downloaded".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        // hA is 1080p (ranks above the 720p hB), both cached — so hA is added and hB is the lapsed
        // singleton that must be reaped. The records that hold the show have the listing fetched
        // before the search, exactly as in the movie case.
        let hb_720 = RawCandidate {
            name: "Torrentio\n720p".into(),
            description: "Show.S01E01.720p.x265\nRD+".into(),
            info_hash: "hB".into(),
            file_idx: Some(0),
            file_name: Some("Show.S01E01.720p.x265.mkv".into()),
        };
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("hA", true), hb_720],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(series_req.clone()).await,
            AcquireOutcome::Acquired("hpresent".into()),
        );
        for kept in ["hB", "hOther", "hPack", "hPresent"] {
            assert!(st.get_owned(kept.into()).await.is_some(), "{kept}");
        }
        assert!(st.get_owned("hA".into()).await.is_none(), "nothing fetched");
        // The present singleton's record goes (its torrent stays listed): the episode is fetched.
        st.forget_torrent("hPresent".into()).await.unwrap();
        assert_eq!(
            eng.acquire(series_req.clone()).await,
            AcquireOutcome::Pending("hA".into()),
        );
        assert!(
            st.get_owned("hB".into()).await.is_none(),
            "the lapsed singleton for the exact requested episode must be reaped"
        );
        assert!(
            st.get_owned("hOther".into()).await.is_some(),
            "a singleton for a DIFFERENT episode must be kept"
        );
        assert!(
            st.get_owned("hPack".into()).await.is_some(),
            "a pack covering the episode plus others must be kept"
        );
        assert!(
            st.get_owned("hA".into()).await.is_some(),
            "the newly added hash must be recorded Pending"
        );
        st.put_owned("hPresent".into(), present_singleton)
            .await
            .unwrap();
        let present = HashSet::from(["hpresent".to_string()]);
        eng.reap_lapsed_superseded(&series_req, "hA", &present, Duration::from_secs(600))
            .await;
        assert!(
            st.get_owned("hPresent".into()).await.is_some(),
            "a still-present singleton for the same episode must be kept"
        );
    }

    /// A show request for S01E`episode` of tmdb 27205.
    fn series_req_for(episode: u32) -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(episode),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Show".into(),
                year: Some("2023".into()),
                media_type: MediaType::Show,
                external_id: Some("tmdb:27205".into()),
            },
        }
    }

    /// Acquire S01E06 when the show's owned season pack `hpack` (with the given status and
    /// `provides`) is present and ranked first (1080p), with a 720p singleton `hs` ranked second.
    /// Returns the outcome, the hashes added, and the store.
    async fn acquire_e06_with_owned_pack(
        status: OwnedStatus,
        provides: Vec<(u32, u32)>,
    ) -> (AcquireOutcome, Vec<String>, Store) {
        let st = store();
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: series_req_for(1),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status,
                provides,
                quality: None,
            },
        )
        .await
        .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hpack", "hpack", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hs".into(),
                uri: String::new(),
            }),
            added: added.clone(),
            ..Default::default()
        });
        let pack = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01.1080p.BluRay.x265\nRD+".into(),
            info_hash: "hpack".into(),
            file_idx: Some(5),
            file_name: Some("Show.S01E06.1080p.BluRay.x265.mkv".into()),
        };
        let single = RawCandidate {
            name: "Torrentio\n720p".into(),
            description: "Show.S01E06.720p.WEB.x265\nRD+".into(),
            info_hash: "hs".into(),
            file_idx: Some(0),
            file_name: Some("Show.S01E06.720p.WEB.x265.mkv".into()),
        };
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![pack, single],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(series_req_for(6)).await;
        let added = added.lock().unwrap().clone();
        (out, added, st)
    }

    #[tokio::test]
    async fn acquire_adds_an_episode_an_owned_present_pack_does_not_provide() {
        // A present, settled pack of the show that doesn't provide S01E06 (a Real-Debrid pack with
        // only some files selected) is not this episode being acquired. It must not short-circuit
        // as Acquired — the episode would never be added — nor be re-added (on TorBox that adopts
        // the pack over its record); the next candidate is added instead.
        let (out, added, st) = acquire_e06_with_owned_pack(
            OwnedStatus::Verified,
            vec![(1, 1), (1, 2), (1, 3), (1, 4), (1, 5)],
        )
        .await;
        assert_eq!(out, AcquireOutcome::Pending("hs".into()));
        assert_eq!(added, vec!["hs".to_string()], "the pack is never re-added");
        let pack = st.get_owned("hpack".into()).await.expect("pack kept");
        assert_eq!(pack.status, OwnedStatus::Verified);
        assert_eq!(pack.added_at, 1, "the pack's record is untouched");
        assert_eq!(pack.provides.len(), 5);
        assert_eq!(pack.request.episode, Some(1));
    }

    #[tokio::test]
    async fn acquire_is_idempotent_on_a_present_pending_pack_of_the_show() {
        // A Pending pack's `provides` isn't settled yet (it lists only the episode it was added
        // for), so it still counts as acquiring the requested episode: nothing is added.
        let (out, added, _) = acquire_e06_with_owned_pack(OwnedStatus::Pending, vec![(1, 1)]).await;
        assert_eq!(out, AcquireOutcome::Acquired("hpack".into()));
        assert!(added.is_empty());
    }

    #[tokio::test]
    async fn acquire_is_idempotent_on_a_present_pack_with_unknown_coverage() {
        // A settled pack whose file names decode no episode (`provides` empty) may well hold the
        // episode — the VFS still emits its files — so it stays conservative: nothing is added.
        let (out, added, _) = acquire_e06_with_owned_pack(OwnedStatus::Verified, vec![]).await;
        assert_eq!(out, AcquireOutcome::Acquired("hpack".into()));
        assert!(added.is_empty());
    }

    /// Rule 42: a torrent whose files sit beside the show, no episode read from any of them, is
    /// taken to supply whatever episode is asked of it. One whose files are placed on episodes
    /// supplies those episodes only.
    #[test]
    fn a_torrent_whose_files_sit_beside_the_show_supplies_what_is_asked_of_it() {
        use crate::torrents::fixtures::{added_directly, beside, episode_file, show};
        let held = show(27205, "Show", "2023");
        let unread = added_directly(
            vec![held.clone()],
            vec![
                beside(
                    "/Show - 041 [1080p].mkv",
                    1_500_000_000,
                    MediaKind::Series,
                    27205,
                ),
                beside(
                    "/Show - 042 [1080p].mkv",
                    1_500_000_000,
                    MediaKind::Series,
                    27205,
                ),
            ],
        );
        for episode in [1, 6, 41] {
            assert!(
                supplies_request(&unread, &series_req_for(episode)),
                "E{episode}"
            );
        }
        let placed = added_directly(
            vec![held],
            vec![episode_file(
                "/Show.S01E01.mkv",
                1_500_000_000,
                27205,
                &[(1, 1)],
            )],
        );
        assert!(supplies_request(&placed, &series_req_for(1)));
        assert!(!supplies_request(&placed, &series_req_for(2)));
    }

    /// Rule 12 of the episode numbering design: a copy that lost its episodes, its files placed on
    /// none because TMDB lists none of the episodes their names give, covers no episode, so the
    /// show's episodes are still fetched. A request for the whole show is another question.
    #[test]
    fn a_copy_that_lost_its_episodes_covers_no_episode() {
        use crate::torrents::fixtures::{beside, fetched, show};
        let held = show(27205, "Show", "2023");
        let netflix_cut = crate::torrents::FileRecord {
            numbering: crate::numbering::FileNumbering::NotInTmdb,
            ..beside("/Show.S01E14.mkv", 1_500_000_000, MediaKind::Series, 27205)
        };
        let lost = fetched(&held, vec![held.clone()], vec![netflix_cut]);
        for episode in [1, 6, 14] {
            assert!(
                !supplies_request(&lost, &series_req_for(episode)),
                "E{episode}"
            );
        }
        let whole_show = AcquireRequest {
            season: None,
            episode: None,
            ..series_req_for(1)
        };
        assert!(supplies_request(&lost, &whole_show));
    }

    #[tokio::test]
    async fn acquire_returns_temporarily_unavailable_on_scrape_error() {
        // A scraper error (a retryable addon outage) must surface as TemporarilyUnavailable so the
        // reconciler retries next tick, NOT NoAcceptableRelease. MockScraper always succeeds, so this
        // uses a dedicated failing scraper.
        struct FailScraper;
        #[async_trait::async_trait]
        impl Scraper for FailScraper {
            async fn find(
                &self,
                _imdb_id: &str,
                _kind: crate::scraper::MediaKind,
                _season: Option<u32>,
                _episode: Option<u32>,
            ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
                Err(crate::error::AppError::Task("scrape boom".into()))
            }
        }
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(FailScraper),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            store(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
    }

    #[tokio::test]
    async fn acquire_idempotent_when_listing_unavailable() {
        // Owned record exists AND a ranked candidate matches it, but the provider listing FAILS
        // (get_torrents errors → inner `None`). The engine must preserve the old idempotent behaviour
        // (treat the owned record as present) and short-circuit as Acquired WITHOUT re-adding, rather
        // than duplicating the torrent on a transient listing blip. Exercises the whole point of the
        // `Option<Option<HashSet>>` "fetched? / succeeded?" shape.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 7,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        // Listing fails; add_magnet is left None so a wrongful re-add would NOT yield Acquired("h1").
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_get_torrents: true,
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Acquired("h1".into()),
            "a listing blip must preserve idempotency (treat owned as present), not re-add"
        );
        let rec = st.get_owned("h1".into()).await.expect("record kept");
        assert_eq!(rec.added_at, 7, "no spurious re-add on a listing blip");
        assert_eq!(
            rec.origin,
            Origin::AddedDirectly,
            "the origin must be preserved"
        );
    }

    #[tokio::test]
    async fn acquire_no_candidates_is_no_acceptable() {
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            store(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::NoAcceptableRelease
        );
    }

    #[tokio::test]
    async fn observe_deferred_probes_never_accept_unverified() {
        // A recently-added torrent whose probe keeps deferring (CDN momentarily unavailable) must
        // NEVER be marked Verified — accepting it could freeze a wrong-language release into the
        // library. Within the deadline it stays Pending (re-probed on a back-off), full stop.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(), // recent ⇒ well within the verify deadline
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let prober = Arc::new(CannedProber(Err(ProbeError::Transient))); // always defers
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            prober,
            st.clone(),
        );
        let torrents = vec![torrent("tid_h1", "h1", "downloaded", 100.0)];
        for _ in 0..(MAX_VERIFY_ATTEMPTS + 5) {
            eng.observe(&torrents).await;
        }
        let rec = st.get_owned("h1".into()).await.expect("still owned");
        assert_eq!(
            rec.status,
            OwnedStatus::Pending,
            "a perpetually-deferring probe must stay Pending, never accepted unverified"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "and not yet replaced — it is still within the verify deadline"
        );
    }

    #[tokio::test]
    async fn observe_unfetchable_past_deadline_replaces() {
        // A torrent added past the verify deadline whose probe has kept deferring is treated as
        // effectively broken: blacklisted + re-acquired (not accepted, not left forever) — but only
        // once it has been deferring for a while itself. A download that took longer than the
        // deadline must not lose its whole hourly re-probe window to a few minutes of CDN trouble.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1, // epoch ⇒ far past the verify deadline
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let prober = Arc::new(CannedProber(Err(ProbeError::Transient))); // always defers
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()), // no replacement ⇒ hash blacklisted, record removed
            Arc::new(OkValidator(true)),
            prober,
            st.clone(),
        );
        let torrents = vec![torrent("tid_h1", "h1", "downloaded", 100.0)];
        // Fast burst first (probes every tick while attempts < MAX). The record is past the deadline
        // by `added_at`, but it has only just started deferring: it is kept for the back-off.
        for _ in 0..(MAX_VERIFY_ATTEMPTS + 1) {
            eng.observe(&torrents).await;
        }
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "a release that has only just started deferring keeps its re-probe window"
        );
        assert!(st.get_owned("h1".into()).await.is_some());
        // Once it has been deferring for longer than the floor, the next back-off re-probe that
        // still defers replaces it.
        age_defer_state(&eng, "h1").await;
        eng.observe(&torrents).await;
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "an unfetchable release past the deadline should be blacklisted"
        );
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "and its owned record replaced (removed pending re-acquire)"
        );
    }

    /// Move `hash`'s deferred-probe state back so it has been deferring for longer than
    /// `VERIFY_DEADLINE_MIN_DEFER` and its last probe is past `VERIFY_BACKOFF`.
    async fn age_defer_state(eng: &AcquisitionEngine, hash: &str) {
        let mut m = eng.verify_attempts.lock().await;
        let st = m.get_mut(hash).expect("deferring");
        st.first_defer_at -= VERIFY_DEADLINE_MIN_DEFER.as_secs() + 1;
        st.last_probe_at -= VERIFY_BACKOFF.as_secs() + 1;
    }

    #[tokio::test]
    async fn observe_past_the_verify_deadline_reprobes_before_replacing() {
        // Past both deadlines the release is still probed once more before it is replaced: a CDN
        // that recovered since the last (hourly) probe gets the release verified, not blacklisted.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1, // epoch ⇒ far past the verify deadline
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        // The fast burst is spent, it has deferred for longer than the floor, and the back-off since
        // its last probe has passed.
        let now = now_secs();
        eng.verify_attempts.lock().await.insert(
            "h1".into(),
            DeferState {
                attempts: MAX_VERIFY_ATTEMPTS,
                last_probe_at: now,
                first_defer_at: now,
            },
        );
        age_defer_state(&eng, "h1").await;
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "a release whose re-probe now passes is not blacklisted"
        );
        assert_eq!(
            st.get_owned("h1".into()).await.expect("kept").status,
            OwnedStatus::Verified
        );
    }

    /// Finding 6 of the account move's review: `observe` asks `stop` before each copy and ends its
    /// pass when it holds (the scan tick stops it so for a waiting switch to another debrid
    /// account). A copy it did not reach is left as it was, for the next tick to settle. Here
    /// `stop` holds from its second asking: of two `Pending` copies, one is checked and recorded
    /// `Verified`, and the other is not looked up; the next pass settles it.
    #[tokio::test]
    async fn observe_stops_before_its_next_copy_when_told_to() {
        let st = store();
        for h in ["h1", "h2"] {
            st.put_owned(
                h.into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::AddedDirectly,
                    added_at: now_secs(),
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
        }
        let info = |h: &str| TI {
            id: format!("tid_{h}"),
            hash: h.into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Movie.2023.1080p.x265.mkv".into(),
                bytes: 10,
                selected: 1,
            }],
            links: vec!["https://cdn/file".into()],
            ..Default::default()
        };
        let provider = Arc::new(MockProvider {
            torrent_info_by_id: HashMap::from([
                ("tid_h1".to_string(), info("h1")),
                ("tid_h2".to_string(), info("h2")),
            ]),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        let listing = [
            torrent("tid_h1", "h1", "downloaded", 100.0),
            torrent("tid_h2", "h2", "downloaded", 100.0),
        ];
        let statuses = || async {
            let mut statuses = Vec::new();
            for h in ["h1", "h2"] {
                statuses.push(st.get_owned(h.into()).await.unwrap().status);
            }
            statuses.sort_by_key(|s| *s == OwnedStatus::Pending);
            statuses
        };

        let asked = std::sync::atomic::AtomicUsize::new(0);
        let stop = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 1;
        let config = eng.config.get();
        eng.observe_under(&config, &listing, stop).await;
        assert_eq!(
            statuses().await,
            [OwnedStatus::Verified, OwnedStatus::Pending],
            "one copy is settled, the other left as it was"
        );

        eng.observe(&listing).await;
        assert_eq!(
            statuses().await,
            [OwnedStatus::Verified, OwnedStatus::Verified]
        );
    }

    #[tokio::test]
    async fn a_transient_probe_drops_the_cached_cdn_url() {
        // probe_tracks' contract: on `Transient` the caller re-resolves. The provider caches resolved
        // URLs for hours, so without dropping the entry every re-probe would fetch the same bad URL.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let invalidated = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrent_info: Some(TI {
                id: "tid_h1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            invalidate_calls: invalidated.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Transient))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(
            invalidated.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the deferred probe's URL is dropped so the next attempt resolves a fresh one"
        );
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Pending
        );
    }

    #[tokio::test]
    async fn observe_verifies_pending_cached_and_writes_selection() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Verified
        );
        // movie selection slot written for tmdb 27205.
        assert_eq!(
            st.get_selection(crate::store::movie_slot(27205))
                .await
                .unwrap()
                .hash,
            "h1"
        );
    }

    /// Carried item 4 of the releases plan (rule 18 of the releases design): a copy `observe`
    /// settles takes no film slot a live pick of another release holds, though `put_selection`
    /// would have taken it and dropped the mark; with no pick on the slot it takes the slot as
    /// before.
    #[tokio::test]
    async fn observe_leaves_a_film_slot_a_pick_holds() {
        for picked in [true, false] {
            let st = store();
            st.put_owned(
                "h1".into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            let slot = crate::store::movie_slot(27205);
            st.put_selection(
                slot.clone(),
                crate::store::SelectionEntry {
                    hash: "hpick".into(),
                    file_path: "Picked.mkv".into(),
                },
            )
            .await
            .unwrap();
            if picked {
                st.put_slot_picks(vec![(
                    slot.clone(),
                    crate::selection::fixtures::mark("hpick"),
                )])
                .await
                .unwrap();
            }
            let eng = engine(
                provider_returning("downloaded", "h1"),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![Track {
                    kind: crate::probe::TrackKind::Audio,
                    language: Some("eng".into()),
                    assumed: false,
                    ..Default::default()
                }]))),
                st.clone(),
            );
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
            assert_eq!(
                st.get_owned("h1".into()).await.unwrap().status,
                OwnedStatus::Verified
            );
            let held = if picked { "hpick" } else { "h1" };
            assert_eq!(st.get_selection(slot).await.unwrap().hash, held, "{picked}");
            assert_eq!(
                st.try_live_slot_picks().await.unwrap().len(),
                usize::from(picked)
            );
        }
    }

    /// Rule 34 of the unread-files design: a copy `observe` settles takes no film slot from a file
    /// an admin keeps, nor from any other copy while what is kept cannot be read. A keep that has
    /// ended for the film holds nothing, and nor does one on a copy turned away for it, as with a
    /// pick. An empty slot is taken whatever can be read.
    #[tokio::test]
    async fn observe_leaves_a_film_slot_a_kept_file_holds() {
        use crate::languages::fixtures::keep;
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let slot = crate::store::movie_slot(27205);
        for (case, held_by) in [
            ("not kept", "h1"),
            ("kept", "hkept"),
            ("ended", "h1"),
            ("turned away", "h1"),
            ("unreadable", "hkept"),
            ("unreadable, no slot", "h1"),
        ] {
            let st = store();
            st.put_owned(
                "h1".into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            let title = film(27205, "Inception", "2010");
            let held = added_directly(vec![title], vec![film_file("Kept.mkv", 1, 27205)]);
            st.put_torrent("hkept".into(), held).await.unwrap();
            if case != "unreadable, no slot" {
                // The slot names another file than the film's, which the library plays all the same.
                let entry = crate::store::SelectionEntry {
                    hash: "hkept".into(),
                    file_path: "stale.mkv".into(),
                };
                st.put_selection(slot.clone(), entry).await.unwrap();
            }
            if case != "not kept" {
                let ended: &[&str] = if case == "ended" { &[&slot] } else { &[] };
                st.keep_files("hkept".into(), vec![("Kept.mkv".into(), keep(ended))])
                    .await
                    .unwrap();
            }
            if case == "turned away" {
                turn_away(&st, "hkept", crate::turned_away::Scope::Everything).await;
            }
            if case.starts_with("unreadable") {
                st.make_json_table_unreadable("kept_files");
            }
            let eng = engine(
                provider_returning("downloaded", "h1"),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![Track {
                    kind: crate::probe::TrackKind::Audio,
                    language: Some("eng".into()),
                    assumed: false,
                    ..Default::default()
                }]))),
                st.clone(),
            );
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
            let status = st.get_owned("h1".into()).await.unwrap().status;
            assert_eq!(status, OwnedStatus::Verified, "{case}");
            let named = st.get_selection(slot.clone()).await.unwrap().hash;
            assert_eq!(named, held_by, "{case}");
        }
    }

    #[tokio::test]
    async fn observe_marks_uncached_acquired_quality_as_cached_on_verify() {
        // Regression: a movie acquired while UNCACHED records `quality.cached = false`. Once it
        // downloads and `observe` verifies it, the record is present/cached on the provider, so the
        // snapshot is refreshed: the build before the points replaces an uncached copy by any
        // cached release, one of lower quality too, and would do so after a roll back.
        let st = store();
        let uncached_quality = crate::release::QualitySummary {
            cached: false,
            source_tier: 3_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: Some(uncached_quality),
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        let rec = st.get_owned("h1".into()).await.unwrap();
        assert_eq!(rec.status, OwnedStatus::Verified);
        let q = rec.quality.expect("quality preserved");
        assert!(
            q.cached,
            "verified (downloaded) record must be marked cached"
        );
    }

    /// The quality `acquire` records for the set fetched for Part II while it is not cached, and
    /// the quality `observe` settles it with: cached, and unchecked, since the probe reads no track.
    fn set_qualities() -> (release::QualitySummary, release::QualitySummary) {
        let fetched = release::QualitySummary {
            cached: false,
            source_tier: 6_000,
            resolution: 1080,
            unverified: false,
            ..Default::default()
        };
        let mut settled = fetched.clone();
        settled.mark_cached();
        settled.unverified = true;
        (fetched, settled)
    }

    /// Ruling 13: the scan placed the set's files while `observe` was still checking it. It is
    /// settled with every placement and title as the scan left them; only the copy of Part II,
    /// the film it was fetched for, takes the settled quality.
    #[tokio::test]
    async fn observe_settles_a_torrent_the_scan_has_already_placed() {
        let (fetched, settled) = set_qualities();
        let st = store();
        let placed = placed_set_for_part_two(OwnedStatus::Pending, Some(fetched));
        st.put_torrent("hset".into(), placed.clone()).await.unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine_on(provider.clone(), vec![], &st);
        eng.note_set("hset");
        eng.observe(&provider.torrents).await;
        let mut expected = TorrentRecord {
            status: OwnedStatus::Verified,
            ..placed
        };
        if let crate::torrents::Files::Read(files) = &mut expected.files {
            files[1].quality = Some(settled);
        }
        assert_eq!(st.get_torrent("hset".into()).await, Some(expected));
    }

    /// Ruling 13: a set whose files the scan has not placed yet is settled with its files still
    /// unread, holding Part II alone with the settled quality; the scan places them on its next
    /// tick.
    #[tokio::test]
    async fn observe_settles_a_torrent_the_scan_has_not_placed_yet() {
        let (fetched, settled) = set_qualities();
        let st = store();
        let unread = set_fetched_for_part_two(Some(fetched));
        st.put_torrent("hset".into(), unread.clone()).await.unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine_on(provider.clone(), vec![], &st);
        eng.note_set("hset");
        eng.observe(&provider.torrents).await;
        assert_eq!(
            st.get_torrent("hset".into()).await,
            Some(TorrentRecord {
                status: OwnedStatus::Verified,
                files: crate::torrents::Files::Unread {
                    episodes: vec![],
                    quality: Some(settled),
                },
                ..unread
            })
        );
    }

    #[tokio::test]
    async fn observe_one_tick_mismatch_recovers_without_blacklist() {
        // The title check reads as a Mismatch on the first tick (a one-tick glitch; a TMDB outage
        // would be `Unavailable` and count no strike) then matches on the second. The record must
        // NOT be blacklisted — it recovers and verifies. This is the restart window (in-memory defer
        // state lost → re-validate) made safe by the two-consecutive-mismatches rule.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(FailThenPassValidator {
                fail_first: 1,
                calls: std::sync::atomic::AtomicU32::new(0),
            }),
            Arc::new(CannedProber(Ok(vec![]))), // probe Accepts (unknown tracks) → Verified
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await; // tick 1: validate fails (1/2)
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "a transient validate failure must not reap the record"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await; // tick 2: validate passes → verified
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Verified,
            "once validation recovers, the record verifies (not blacklisted)"
        );
    }

    #[tokio::test]
    async fn observe_waits_out_a_tmdb_outage_without_rejecting_the_release() {
        // TMDB stays unreachable for many ticks (an outage, or a rejected API key): the title check
        // has no verdict, so the correct release must stay Pending — never blacklisted, never
        // deleted, never replaced — and verify once TMDB answers again.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "downloaded", 100.0)],
            torrent_info: Some(TI {
                id: "tid_h1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let validator = Arc::new(UnavailableValidator::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h2", true)],
                ..Default::default()
            }),
            validator.clone(),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        for _ in 0..5 {
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
        }
        assert_eq!(
            validator.calls.load(std::sync::atomic::Ordering::SeqCst),
            5,
            "the title is checked again every tick"
        );
        assert!(
            !st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await,
            "an unavailable title check must never blacklist the release"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "an unavailable title check must never delete the release"
        );
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Pending,
            "the release waits, Pending, for TMDB to answer"
        );
        assert!(
            st.get_owned("h2".into()).await.is_none(),
            "no replacement is acquired"
        );
        // TMDB answers again: the same release verifies.
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Verified
        );
    }

    #[tokio::test]
    async fn observe_checks_titles_against_an_unreachable_tmdb_once_per_tick() {
        // Each check against an unreachable TMDB costs a full retry cycle, so after the first one
        // comes back Unavailable the other Pending records wait for the next tick unchecked.
        let st = store();
        for h in ["h1", "h2"] {
            st.put_owned(
                h.into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
        }
        let validator = Arc::new(UnavailableValidator::default());
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            validator.clone(),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[
            torrent("tid_h1", "h1", "downloaded", 100.0),
            torrent("tid_h1", "h2", "downloaded", 100.0),
        ])
        .await;
        assert_eq!(
            validator.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one unavailable check per tick"
        );
        for h in ["h1", "h2"] {
            assert_eq!(
                st.get_owned(h.into()).await.unwrap().status,
                OwnedStatus::Pending
            );
        }
    }

    #[test]
    fn title_check_maps_an_unavailable_identification_to_no_verdict() {
        use crate::identification::Identification;
        let identified = |id: u64| {
            Identification::Identified(MediaMetadata {
                title: "Movie".into(),
                year: Some("2023".into()),
                media_type: MediaType::Movie,
                external_id: Some(format!("tmdb:{id}")),
            })
        };
        let movie = |found: &Identification| {
            title_check(found, "Movie.2023.mkv", 27205, MediaKind::Movie, None, None)
        };
        assert_eq!(movie(&identified(27205)), TitleCheck::Match);
        assert_eq!(movie(&identified(1)), TitleCheck::Mismatch);
        assert_eq!(movie(&Identification::NoMatch), TitleCheck::Mismatch);
        assert_eq!(
            movie(&Identification::Unavailable),
            TitleCheck::Unavailable,
            "a TMDB failure is no verdict, never a mismatch"
        );
        // A show's file must declare the requested episode.
        let show_identified = Identification::Identified(MediaMetadata {
            title: "Show".into(),
            year: Some("2023".into()),
            media_type: MediaType::Show,
            external_id: Some("tmdb:27205".into()),
        });
        let show = |e: u32| {
            title_check(
                &show_identified,
                "Show.S01E01E02.mkv",
                27205,
                MediaKind::Series,
                Some(1),
                Some(e),
            )
        };
        assert_eq!(show(2), TitleCheck::Match);
        assert_eq!(show(3), TitleCheck::Mismatch);
        // ...in any form `parse_se_all` reads, the `NxM` one included.
        assert_eq!(
            title_check(
                &show_identified,
                "Show - 2x05 - Title.mkv",
                27205,
                MediaKind::Series,
                Some(2),
                Some(5),
            ),
            TitleCheck::Match
        );
    }

    #[test]
    fn title_check_requires_the_requested_media_type() {
        // TMDB's movie and TV id spaces overlap: a file identified as the show that carries the
        // requested movie's numeric id (or the reverse) is another title.
        use crate::identification::Identification;
        let identified = |media_type: MediaType| {
            Identification::Identified(MediaMetadata {
                title: "Title".into(),
                year: Some("2023".into()),
                media_type,
                external_id: Some("tmdb:42".into()),
            })
        };
        let series = |found: &Identification| {
            title_check(
                found,
                "Show.S01E01.mkv",
                42,
                MediaKind::Series,
                Some(1),
                Some(1),
            )
        };
        let movie = |found: &Identification| {
            title_check(found, "Movie.2023.mkv", 42, MediaKind::Movie, None, None)
        };
        assert_eq!(series(&identified(MediaType::Movie)), TitleCheck::Mismatch);
        assert_eq!(movie(&identified(MediaType::Show)), TitleCheck::Mismatch);
        assert_eq!(series(&identified(MediaType::Show)), TitleCheck::Match);
        assert_eq!(movie(&identified(MediaType::Movie)), TitleCheck::Match);
    }

    #[test]
    fn title_check_reads_an_absolute_numbered_episode_file() {
        // The common anime form names the episode by a trailing ` - NN` number and no code: it is
        // that episode of the season the VFS places the file in (season 1 unless the name or a
        // directory names one).
        use crate::identification::Identification;
        let found = Identification::Identified(MediaMetadata {
            title: "Show".into(),
            year: None,
            media_type: MediaType::Show,
            external_id: Some("tmdb:42".into()),
        });
        let check = |path: &str, s: u32, e: u32| {
            title_check(&found, path, 42, MediaKind::Series, Some(s), Some(e))
        };
        assert_eq!(check("Show - 12 (1080p).mkv", 1, 12), TitleCheck::Match);
        assert_eq!(
            check(
                "[Group] Show - 12 (1080p) [ABCD1234]/Show - 12 (1080p).mkv",
                1,
                12
            ),
            TitleCheck::Match
        );
        assert_eq!(check("Show - 12 (1080p).mkv", 1, 13), TitleCheck::Mismatch);
        assert_eq!(check("Show S2 - 05 (1080p).mkv", 2, 5), TitleCheck::Match);
        assert_eq!(
            check("Show S2/Show - 05 (1080p).mkv", 2, 5),
            TitleCheck::Match
        );
        assert_eq!(check("Show - 05 (1080p).mkv", 2, 5), TitleCheck::Mismatch);
        // An episode word (`E09`, `Episode 9`) names the episode too, in the season a directory
        // names (a file of a code-less season pack).
        assert_eq!(
            check("Show.S04/Season 04/E09 - Title.mkv", 4, 9),
            TitleCheck::Match
        );
        assert_eq!(check("Season 04/Episode 9.mkv", 4, 9), TitleCheck::Match);
        assert_eq!(
            check("Show.S04/Season 04/E09 - Title.mkv", 4, 8),
            TitleCheck::Mismatch
        );
        // A number followed by a bracketed release year is no episode number.
        assert_eq!(check("Show - 12 (2008).mkv", 1, 12), TitleCheck::Mismatch);
        // A file with an episode code is read by its code alone.
        assert_eq!(
            check("Show S01E05 - 12 (1080p).mkv", 1, 12),
            TitleCheck::Mismatch
        );
    }

    #[tokio::test]
    async fn observe_prunes_stale_validate_fails_for_unowned_hash() {
        // The per-hash `validate_fails` counter (the transient-TMDB two-strikes tolerance) must be
        // bounded to currently-owned hashes each tick, exactly like `verify_attempts`/`progress`.
        // Otherwise a stale `=1` entry from a prior lifecycle of a hash survives after the title is
        // removed (nobody lists it / dedup / lapse) and, on a later re-acquire of the SAME release, a
        // single transient validate blip bumps it straight to 2 → wrongly blacklists + reaps a
        // correct cached release on its FIRST tick, defeating the documented one-blip tolerance.
        let st = store();
        let eng = engine(
            provider_returning("downloaded", "other"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        // A lingering counter for a hash that is no longer owned (its record was removed).
        eng.validate_fails.lock().await.insert("ghost".into(), 1);
        // A non-empty listing that doesn't include "ghost"; the store has no owned records.
        eng.observe(&[torrent("tid_other", "other", "downloaded", 100.0)])
            .await;
        assert!(
            !eng.validate_fails.lock().await.contains_key("ghost"),
            "a validate_fails entry for an unowned hash must be pruned each observe tick"
        );
    }

    /// Decision 5 of the account move: at a switch to another account the engine forgets its
    /// timers, keyed by the old account's torrent ids, the stuck times of its torrents, and the
    /// probe back-off and title-check strikes of the old account's copies, so none carries over to
    /// a torrent of the new account that has the same id or the same release.
    #[tokio::test]
    async fn forgetting_the_account_drops_every_timer_and_strike() {
        let eng = engine(
            provider_returning("downloaded", "h"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            store(),
        );
        eng.unfinished().restore(HashMap::from([(
            "h".to_string(),
            crate::unfinished::StuckSince {
                since: 1000,
                progress: 10.0,
                torrent_id: "t1".into(),
            },
        )]));
        eng.info_fail_since
            .lock()
            .await
            .insert("t1".into(), Instant::now());
        eng.verify_attempts.lock().await.insert(
            "h".into(),
            DeferState {
                attempts: 5,
                last_probe_at: 1,
                first_defer_at: 1,
            },
        );
        eng.validate_fails.lock().await.insert("h".into(), 1);

        eng.forget_account().await;

        assert_eq!(eng.unfinished().stuck_since("h"), None);
        assert!(eng.info_fail_since.lock().await.is_empty());
        assert!(eng.verify_attempts.lock().await.is_empty());
        assert!(eng.validate_fails.lock().await.is_empty());
    }

    /// A store holding `h1` as a `Pending` movie copy, and an engine over a provider that lists it,
    /// whose probe defers (`Transient`), after one scan saw it downloading at 42.9 percent.
    async fn seen_downloading() -> (Store, AcquisitionEngine) {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Transient))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 42.9)])
            .await;
        (st, eng)
    }

    /// A title's page reads, by hash, the download progress the last scan saw for a `Pending` copy
    /// still downloading, with any case of the hash.
    #[tokio::test]
    async fn a_copy_still_downloading_has_its_progress_by_hash() {
        let (_st, eng) = seen_downloading().await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        assert_eq!(eng.download_progress("H1"), Some(42.9));
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 50.0)])
            .await;
        assert_eq!(eng.download_progress("h1"), Some(50.0));
        assert_eq!(eng.download_progress("h2"), None);
    }

    /// A settled copy whose torrent the listing shows downloading again has the scan's figure
    /// too, so a title's page can say how far it has got, and it stays settled.
    #[tokio::test]
    async fn a_settled_copy_listed_downloading_has_its_progress() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloading", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Transient))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 42.9)])
            .await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Verified
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(eng.download_progress("h1"), None);
    }

    /// Once a scan sees the copy downloaded, about to be checked, it has no figure, though it is
    /// still `Pending` (here its probe defers).
    #[tokio::test]
    async fn a_copy_seen_downloaded_has_no_progress() {
        let (st, eng) = seen_downloading().await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Pending
        );
        assert_eq!(eng.download_progress("h1"), None);
    }

    /// A copy rejected (here, dead at the provider) has no figure.
    #[tokio::test]
    async fn a_rejected_copy_has_no_progress() {
        let (st, eng) = seen_downloading().await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        eng.observe(&[torrent("tid_h1", "h1", "dead", 42.9)]).await;
        assert!(st.get_owned("h1".into()).await.is_none());
        assert_eq!(eng.download_progress("h1"), None);
    }

    /// A copy the listing no longer holds has no figure, though its record waits for the dead
    /// timeout.
    #[tokio::test]
    async fn a_copy_gone_from_the_listing_has_no_progress() {
        let (st, eng) = seen_downloading().await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        eng.observe(&[torrent("tid_other", "other", "downloaded", 100.0)])
            .await;
        assert!(st.get_owned("h1".into()).await.is_some());
        assert_eq!(eng.download_progress("h1"), None);
    }

    /// A copy listed as downloading has the last scan's figure even when `observe` leaves it
    /// early, here because the lookup of its details fails: the figure is noted where the
    /// listing's entry is in hand.
    #[tokio::test]
    async fn a_copy_whose_details_cannot_be_read_still_has_the_last_scans_progress() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_info_ids: std::collections::HashSet::from(["tid_h1".to_string()]),
            ..Default::default()
        });
        let eng = engine_dead(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            3600,
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 42.9)])
            .await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 50.0)])
            .await;
        assert_eq!(eng.download_progress("h1"), Some(50.0));
    }

    /// A copy rejected for a stall has no figure: the rejection drops it, though the scan noted
    /// the copy downloading just before.
    #[tokio::test]
    async fn a_copy_rejected_for_a_stall_has_no_progress() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = AcquisitionEngine::new(
            provider_returning("downloading", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            config_with(prefs(), 5, DAY, 600),
        );
        // Stuck for the whole timeout.
        eng.unfinished().restore(HashMap::from([(
            "h1".to_string(),
            crate::unfinished::StuckSince {
                since: now_secs() - DAY,
                progress: 42.9,
                torrent_id: "tid_h1".into(),
            },
        )]));
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 42.9)])
            .await;
        assert!(st.get_owned("h1".into()).await.is_none());
        assert_eq!(eng.download_progress("h1"), None);
    }

    /// At a switch to another account the engine forgets the download progress too.
    #[tokio::test]
    async fn forgetting_the_account_drops_the_download_progress() {
        let (_st, eng) = seen_downloading().await;
        assert_eq!(eng.download_progress("h1"), Some(42.9));
        eng.forget_account().await;
        assert_eq!(eng.download_progress("h1"), None);
    }

    /// A show request naming no episode — the shape of an account-mirror series record (and of an
    /// replacement for a pack on "Never" built from one).
    fn episodeless_series_req() -> AcquireRequest {
        AcquireRequest {
            kind: MediaKind::Series,
            season: None,
            episode: None,
            metadata: MediaMetadata {
                media_type: MediaType::Show,
                ..meta()
            },
            ..req()
        }
    }

    #[tokio::test]
    async fn observe_reaps_a_dead_episodeless_series_record_without_reacquiring() {
        // A dead mirror season pack (series record with no requested episode) is reaped, but must NOT
        // re-acquire: the scraper would default the missing episode to S1E1, and every candidate it
        // added could only end in EpisodeMissing → blacklist → delete → next. `monitor_episodes`
        // re-acquires a wanted show's missing episodes through the `provides` union instead.
        let st = store();
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: episodeless_series_req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![(2, 1), (2, 2)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_pack", "hpack", "dead", 0.0)],
            deleted: deleted.clone(),
            added: added.clone(),
            add_magnet: Some(AddMagnetResponse {
                id: "tid_new".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("hs1e1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_pack", "hpack", "dead", 0.0)])
            .await;
        assert!(
            st.get_owned("hpack".into()).await.is_none(),
            "the dead record is reaped"
        );
        assert!(
            st.is_blacklisted(MediaKind::Series, 27205, "hpack".into())
                .await
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["tid_pack".to_string()]);
        assert!(
            added.lock().unwrap().is_empty(),
            "nothing is re-acquired for a record that names no episode"
        );
        assert!(st.get_owned("hs1e1".into()).await.is_none());
    }

    #[tokio::test]
    async fn acquire_refuses_a_series_request_without_an_episode() {
        // Defence in depth: no caller may turn an episode-less show request into an S1E1 scrape.
        let st = store();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            add_magnet: Some(AddMagnetResponse {
                id: "tid_new".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("hs1e1", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let out = eng.acquire(episodeless_series_req()).await;
        assert_eq!(out, AcquireOutcome::NoAcceptableRelease);
        assert!(added.lock().unwrap().is_empty());
        assert!(st.get_owned("hs1e1".into()).await.is_none());
    }

    #[tokio::test]
    async fn observe_dead_status_with_no_imdb_is_left_in_place() {
        // Content-loss guard (A19): a dead/error-status torrent whose record has NO imdb id (a mirror
        // torrent that can't be re-scraped) must be LEFT IN PLACE — deleting it would lose
        // un-rescrapable user content. Leave it for on-read repair instead.
        let st = store();
        let mut r = req();
        r.imdb_id = String::new(); // mirror torrent, no imdb id
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: r,
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "dead", 0.0)],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "a dead torrent with no imdb id must be left in place (content-loss guard)"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "must not delete an un-rescrapable record"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    /// Rule 38: a settled set fetched for Part II is found dead. It is deleted once, its record is
    /// forgotten and its hash blacklisted for Part II, which is fetched again at once. Part I and
    /// Part III are left to the reconcile job, which is woken and fetches only a title someone
    /// lists (`tasks::nothing_is_fetched_for_a_title_nobody_lists`).
    #[tokio::test]
    async fn a_dead_set_is_fetched_again_for_the_film_it_was_fetched_for_and_the_reconcile_job_is_woken(
    ) {
        let st = store();
        st.put_torrent(
            "hset".into(),
            placed_set_for_part_two(OwnedStatus::Verified, None),
        )
        .await
        .unwrap();
        let provider = provider_of_the_set("dead");
        let scraper = Arc::new(MockScraper {
            candidates: vec![single_film("hsingle")],
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(st.get_torrent("hset".into()).await, None);
        assert_eq!(
            st.blacklisted_hashes_for(MediaKind::Movie, 165).await,
            HashSet::from(["hset".to_string()])
        );
        assert_eq!(scraper.asked(), vec!["tt0096874".to_string()]);
        assert_eq!(*provider.added.lock().unwrap(), vec!["hsingle".to_string()]);
        assert!(nudged.has_changed().unwrap());
    }

    /// Rule 38 for a torrent added directly: DMM fetched it for no title, so it fetches nothing
    /// at once. Found dead, it is deleted, its record forgotten and its hash blacklisted for its
    /// first title, and the reconcile job is woken to fetch whatever it held that is listed.
    #[tokio::test]
    async fn a_dead_torrent_added_directly_wakes_the_reconcile_job_alone() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let st = store();
        st.put_torrent(
            "hset".into(),
            added_directly(
                vec![
                    film(105, "Back to the Future", "1985"),
                    film(165, "Back to the Future Part II", "1989"),
                ],
                vec![
                    film_file("/Back.to.the.Future.1985.mkv", 30_000_000_000, 105),
                    film_file(PART_TWO_FILE, 28_000_000_000, 165),
                ],
            ),
        )
        .await
        .unwrap();
        let provider = provider_of_the_set("dead");
        let scraper = Arc::new(MockScraper {
            candidates: vec![single_film("hsingle")],
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(st.get_torrent("hset".into()).await, None);
        assert!(
            st.is_blacklisted(MediaKind::Movie, 105, "hset".into())
                .await
        );
        assert_eq!(scraper.call_count(), 0, "nothing is searched for");
        assert!(provider.added.lock().unwrap().is_empty());
        assert!(nudged.has_changed().unwrap());
    }

    /// The content-loss guard for a torrent added directly, which is fetched again for nothing at
    /// once: it is left in place only when no title it holds has an IMDB id
    /// (`observe_dead_status_with_no_imdb_is_left_in_place`). One whose first title has none but
    /// another has one is reaped, and the reconcile job is woken for both.
    #[tokio::test]
    async fn a_dead_torrent_added_directly_is_reaped_when_any_title_it_held_has_an_imdb_id() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let st = store();
        st.put_torrent(
            "hset".into(),
            added_directly(
                vec![
                    crate::torrents::HeldTitle {
                        imdb_id: String::new(),
                        ..film(105, "Back to the Future", "1985")
                    },
                    film(165, "Back to the Future Part II", "1989"),
                ],
                vec![
                    film_file("/Back.to.the.Future.1985.mkv", 30_000_000_000, 105),
                    film_file(PART_TWO_FILE, 28_000_000_000, 165),
                ],
            ),
        )
        .await
        .unwrap();
        let provider = provider_of_the_set("dead");
        let eng = engine_on(provider.clone(), vec![], &st);
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(st.get_torrent("hset".into()).await, None);
        assert!(nudged.has_changed().unwrap());
    }

    #[tokio::test]
    async fn observe_dead_delete_failure_keeps_record_and_does_not_reacquire() {
        // When the provider delete FAILS transiently, fail_and_reacquire deliberately KEEPS the
        // owned/authoritative/selection records so a later tick retries the delete. It must NOT
        // also re-acquire a replacement in the same tick — doing so leaves the dead hash present
        // AND a second torrent for the title, and re-scrapes on every subsequent stuck tick until
        // the delete finally succeeds. The re-acquire is gated on the delete having succeeded.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(), // imdb tt1 → re-scrapable
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "dead", 0.0)],
            deleted: deleted.clone(),
            fail_delete: true, // the delete transiently fails → records must be kept, no re-acquire
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_h2".into(),
                hash: "h2".into(),
                status: "downloading".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 1,
                }],
                ..Default::default()
            }),
            ..Default::default()
        });
        // The scraper offers a cached replacement h2 — if re-acquire wrongly fired, h2 would become
        // an owned Pending record.
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;

        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["tid_h1".to_string()],
            "the delete was attempted"
        );
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "a failed delete keeps the owned record for a later retry tick"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "the hash is blacklisted only once its delete succeeds (the kept record stops re-adoption)"
        );
        assert!(
            st.get_owned("h2".into()).await.is_none(),
            "no replacement is acquired while the dead torrent's delete is still failing"
        );
    }

    /// An account-mirror movie record of `req()`'s film: empty provenance, `Verified`, and (unless
    /// the caller sets them) no TMDB languages ever fetched — the mirror writes
    /// `original_language`/`spoken_languages` `None`, and only the upgrade pass backfills them.
    fn mirror_movie_record(request: AcquireRequest) -> TitleCopy {
        TitleCopy {
            request,
            origin: Origin::AddedDirectly,
            added_at: now_secs(),
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        }
    }

    /// The record of a copy DMM fetched to replace an account-mirror movie of `request`'s film:
    /// `Fetched`, and holding the title as the mirror recorded it, with no TMDB languages until the
    /// upgrade pass backfills them.
    fn replaced_mirror_movie_record(request: AcquireRequest) -> TitleCopy {
        TitleCopy {
            origin: Origin::Fetched,
            ..mirror_movie_record(request)
        }
    }

    /// A downloaded single-file movie torrent `id` for `hash`.
    fn downloaded_movie(id: &str, hash: &str) -> TI {
        TI {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Movie.2023.1080p.x265.mkv".into(),
                bytes: 10,
                selected: 1,
            }],
            links: vec!["https://cdn/file".into()],
            ..Default::default()
        }
    }

    /// A Russian-dub REMUX (ranked first under the raw `Original` prefs, which penalise no
    /// language) and an English WEB release of `req()`'s film, both cached.
    fn dub_and_english_candidates() -> Vec<RawCandidate> {
        let mk = |hash: &str, desc: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("{desc}\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("{desc}.mkv")),
        };
        vec![
            mk("hrus", "Movie.2023.1080p.BluRay.REMUX.x265.RUS"),
            mk("heng", "Movie.2023.1080p.WEB.x265.English"),
        ]
    }

    /// A provider listing the dead mirror torrent `tid_h1` and resolving each added candidate of
    /// [`dub_and_english_candidates`] to a downloaded movie (its id = its hash).
    fn provider_with_dead_h1(
        added: Arc<std::sync::Mutex<Vec<String>>>,
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Arc<dyn DebridProvider> {
        Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "dead", 0.0)],
            torrent_info_by_id: ["hrus", "heng"]
                .into_iter()
                .map(|h| (h.to_string(), downloaded_movie(h, h)))
                .collect(),
            resolved_url: Some("https://cdn/file".into()),
            added,
            deleted,
            ..Default::default()
        })
    }

    /// Matches every title and reports `langs` as its TMDB languages; counts the lookups.
    struct LangValidator {
        langs: Option<TitleLanguages>,
        lookups: std::sync::atomic::AtomicU32,
    }
    #[async_trait]
    impl TitleValidator for LangValidator {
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
        async fn title_languages(&self, _tmdb_id: u64, _kind: MediaKind) -> Option<TitleLanguages> {
            self.lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.langs.clone()
        }
    }

    #[tokio::test]
    async fn a_dead_movie_with_no_languages_is_replaced_under_its_title_languages() {
        // A dead copy DMM fetched to replace an account-mirror movie is re-acquired from the title
        // its record holds, which the mirror wrote with no TMDB languages. Ranked with those,
        // `AUDIO_LANGUAGE=original` stays unresolved and penalises nothing, so the Russian dub
        // would be added — and later pass a probe that has no language to check. The title's
        // languages are looked up first, so the English release wins and the replacement record
        // carries them. (A dead mirror copy itself is fetched again by the reconcile job, rule 38.)
        let raw = release::rank(
            dub_and_english_candidates()
                .iter()
                .map(release::parse)
                .collect(),
            &prefs(),
        );
        assert_eq!(raw[0].info_hash, "hrus", "premise: the dub ranks first raw");

        let st = store();
        let no_langs = AcquireRequest {
            original_language: None,
            spoken_languages: None,
            ..req()
        };
        st.put_owned("h1".into(), replaced_mirror_movie_record(no_langs))
            .await
            .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let validator = Arc::new(LangValidator {
            langs: Some(TitleLanguages {
                original_language: Some("en".into()),
                spoken_languages: vec!["en".into()],
            }),
            lookups: Default::default(),
        });
        let eng = engine(
            provider_with_dead_h1(added.clone(), deleted.clone()),
            Arc::new(MockScraper {
                candidates: dub_and_english_candidates(),
                ..Default::default()
            }),
            validator.clone(),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;

        assert_eq!(*deleted.lock().unwrap(), vec!["tid_h1".to_string()]);
        assert_eq!(
            *added.lock().unwrap(),
            vec!["heng".to_string()],
            "ranked under the title's languages, the English release is added, not the dub"
        );
        let rec = st
            .get_owned("heng".into())
            .await
            .expect("replacement owned");
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(rec.request.original_language.as_deref(), Some("en"));
        assert_eq!(
            rec.request.spoken_languages,
            Some(vec!["en".to_string()]),
            "the languages are persisted, so observe's probe checks the audio"
        );
        assert_eq!(
            validator.lookups.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    /// Rule 2: a record DMM writes when it fetches again is `Fetched`, even where the copy it
    /// replaces was added directly: here one a move brought over, still being checked, which is
    /// found dead.
    #[tokio::test]
    async fn a_refetch_after_a_rejection_is_recorded_as_fetched() {
        let st = store();
        let brought_over = TitleCopy {
            status: OwnedStatus::Pending,
            ..mirror_movie_record(req())
        };
        st.put_owned("h1".into(), brought_over).await.unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let validator = Arc::new(LangValidator {
            langs: None,
            lookups: Default::default(),
        });
        let eng = engine(
            provider_with_dead_h1(added.clone(), deleted.clone()),
            Arc::new(MockScraper {
                candidates: dub_and_english_candidates(),
                ..Default::default()
            }),
            validator,
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;

        let added = added.lock().unwrap().clone();
        assert_eq!(added.len(), 1, "one replacement is added: {added:?}");
        let rec = st.get_owned(added[0].clone()).await.expect("recorded");
        assert_eq!(rec.origin, Origin::Fetched);
    }

    #[tokio::test]
    async fn a_replacement_with_unknown_languages_is_flagged_unverified() {
        // Backstop: when the title's languages can't be looked up, the replacement of a dead copy
        // whose title has none is ranked and probed with no audio requirement at all. Its probe
        // `Pass` checked no audio, so it must be recorded as unchecked (`unverified`), for the
        // upgrade pass to replace with a checked copy.
        let st = store();
        let no_langs = AcquireRequest {
            original_language: None,
            spoken_languages: None,
            ..req()
        };
        st.put_owned("h1".into(), replaced_mirror_movie_record(no_langs))
            .await
            .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let eng = engine(
            provider_with_dead_h1(added.clone(), deleted.clone()),
            Arc::new(MockScraper {
                candidates: dub_and_english_candidates(),
                ..Default::default()
            }),
            Arc::new(LangValidator {
                langs: None, // the lookup failed
                lookups: Default::default(),
            }),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("rus".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;
        assert_eq!(*added.lock().unwrap(), vec!["hrus".to_string()]);

        eng.observe(&[torrent("hrus", "hrus", "downloaded", 100.0)])
            .await;
        let rec = st
            .get_owned("hrus".into())
            .await
            .expect("replacement owned");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert!(
            rec.quality.expect("acquire-time quality").unverified,
            "a Pass that checked no audio language must be recorded unverified"
        );
    }

    #[tokio::test]
    async fn observe_pass_with_known_languages_is_not_flagged_by_the_backstop() {
        // The backstop only fires when no language could be checked: a request with its languages
        // looked up (even an empty spoken list) keeps a `Pass` checked.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: AcquireRequest {
                    original_language: None,
                    spoken_languages: Some(vec!["en".into()]),
                    ..req()
                },
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: Some(crate::release::QualitySummary {
                    cached: true,
                    source_tier: 3_000,
                    resolution: 1080,
                    unverified: false,
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        let rec = st.get_owned("h1".into()).await.expect("record kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert!(!rec.quality.expect("quality kept").unverified);
    }

    #[tokio::test]
    async fn dead_mirror_delete_failure_survives_the_mirror_pass_and_is_retried() {
        // The delete of a dead mirror torrent fails: the records are kept for the next tick's
        // retry, and the hash is blacklisted only once the delete succeeds. The same scan tick's
        // mirror pass must leave the kept record alone (its phantom reaper ignores "Dead" entries
        // and Pending records anyway), else the delete is never retried and the reconcile job never
        // woken to fetch the dead movie again.
        let st = store();
        st.put_owned("h1".into(), mirror_movie_record(req()))
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failing: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "dead", 0.0)],
            deleted: deleted.clone(),
            fail_delete: true,
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h2", true)],
            ..Default::default()
        });
        let eng = engine(
            failing,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;
        let tmdb = crate::tmdb_client::TmdbClient::offline().await;
        crate::tasks::record_mirror_owned(
            &st,
            &tmdb,
            &[],
            &st.numberings(),
            crate::now_unix_secs(),
            &|| false,
        )
        .await;
        assert_eq!(*deleted.lock().unwrap(), vec!["tid_h1".to_string()]);
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "the kept record survives the mirror pass"
        );
        assert!(
            !st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await,
            "not blacklisted while the delete is pending"
        );

        // Next tick: the delete succeeds → blacklisted and removed. The movie was added directly,
        // so nothing is fetched for it at once: the reconcile job, woken, fetches it while it is
        // listed (rule 38).
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let working: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "dead", 0.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            working,
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&[torrent("tid_h1", "h1", "dead", 0.0)]).await;
        assert_eq!(*deleted.lock().unwrap(), vec!["tid_h1".to_string()]);
        assert!(st.get_owned("h1".into()).await.is_none());
        assert!(
            st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await
        );
        assert!(added.lock().unwrap().is_empty());
        assert_eq!(scraper.call_count(), 0);
        assert!(nudged.has_changed().unwrap());
    }

    #[tokio::test]
    async fn a_rejected_release_is_deleted_under_every_listing_id_of_its_hash() {
        // The listing holds two torrents of the rejected hash (a retried add, a manual re-add).
        // Deleting only the entry observe picked would leave the other in the account, untracked
        // and blacklisted (never mirrored), still served by the VFS beside its replacement.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let listing = vec![
            torrent("t1", "h1", "downloaded", 100.0),
            torrent("t2", "H1", "downloaded", 100.0),
        ];
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing.clone(),
            torrent_info: Some(downloaded_movie("t1", "h1")),
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            resolved_url: Some("https://cdn/file".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Corrupt))),
            st.clone(),
        );
        eng.observe(&listing).await;
        let mut gone = deleted.lock().unwrap().clone();
        gone.sort();
        assert_eq!(gone, vec!["t1".to_string(), "t2".to_string()]);
        assert!(st.get_owned("h1".into()).await.is_none());
        assert_eq!(*added.lock().unwrap(), vec!["h2".to_string()]);
    }

    #[tokio::test]
    async fn a_failed_delete_of_a_duplicate_keeps_the_records() {
        // Every listing id of the hash must go before its records are dropped: a failed delete (every
        // one fails here; `a_partly_failed_delete_retries_only_what_is_left` covers one of two)
        // keeps them (and the hash unblacklisted) for the next tick's retry, and adds no replacement.
        let st = store();
        st.put_owned("h1".into(), mirror_movie_record(req()))
            .await
            .unwrap();
        let listing = vec![
            torrent("t1", "h1", "dead", 0.0),
            torrent("t2", "h1", "dead", 0.0),
        ];
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing.clone(),
            fail_delete: true,
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let gone = eng.observe(&listing).await;
        let mut tried = deleted.lock().unwrap().clone();
        tried.sort();
        assert_eq!(tried, vec!["t1".to_string(), "t2".to_string()]);
        assert!(st.get_owned("h1".into()).await.is_some());
        assert!(
            !st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await
        );
        assert!(added.lock().unwrap().is_empty());
        assert!(gone.is_empty(), "nothing was deleted: {gone:?}");
    }

    /// A [`MockProvider`] whose `delete_torrent` fails for the ids in `fail_ids` (changeable between
    /// ticks), recording every attempted id in `deleted`.
    #[derive(Debug)]
    struct FailSomeDeletes {
        inner: MockProvider,
        fail_ids: std::sync::Mutex<std::collections::HashSet<String>>,
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl FailSomeDeletes {
        fn new(inner: MockProvider, fail_ids: &[&str]) -> Self {
            Self {
                inner,
                fail_ids: std::sync::Mutex::new(fail_ids.iter().map(|s| s.to_string()).collect()),
                deleted: Arc::default(),
            }
        }
        fn heal(&self) {
            self.fail_ids.lock().unwrap().clear();
        }
        fn take_deleted(&self) -> Vec<String> {
            let mut d = std::mem::take(&mut *self.deleted.lock().unwrap());
            d.sort();
            d
        }
    }
    #[async_trait]
    impl DebridProvider for FailSomeDeletes {
        fn name(&self) -> &'static str {
            "fail-some-deletes"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.deleted.lock().unwrap().push(id.to_string());
            if self.fail_ids.lock().unwrap().contains(id) {
                return Err(crate::provider::synthetic_bad_gateway(b"delete failed"));
            }
            Ok(())
        }
        async fn resolve_url(
            &self,
            l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(l).await
        }
        async fn invalidate(&self, l: &crate::provider::FileLocator) {
            self.inner.invalidate(l).await
        }
    }

    /// One of a dead hash's two listing ids fails to delete: the records stay, the hash is not
    /// blacklisted and nothing is added. The next tick lists only the remaining id, deletes it, then
    /// blacklists the hash and re-acquires the film the copy was fetched for.
    #[tokio::test]
    async fn a_partly_failed_delete_retries_only_what_is_left() {
        let st = store();
        let fetched = TitleCopy {
            origin: Origin::Fetched,
            ..mirror_movie_record(req())
        };
        st.put_owned("h1".into(), fetched).await.unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = Arc::new(FailSomeDeletes::new(
            MockProvider {
                add_magnet: Some(AddMagnetResponse {
                    id: "tid_h2".into(),
                    uri: String::new(),
                }),
                added: added.clone(),
                ..Default::default()
            },
            &["t2"],
        ));
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let gone = eng
            .observe(&[
                torrent("t1", "h1", "dead", 0.0),
                torrent("t2", "h1", "dead", 0.0),
            ])
            .await;
        assert_eq!(provider.take_deleted(), vec!["t1", "t2"]);
        assert!(gone.is_empty(), "{gone:?}");
        assert!(st.get_owned("h1".into()).await.is_some());
        assert!(
            !st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await
        );
        assert!(added.lock().unwrap().is_empty());

        provider.heal();
        let gone = eng.observe(&[torrent("t2", "h1", "dead", 0.0)]).await;
        assert_eq!(provider.take_deleted(), vec!["t2"]);
        assert_eq!(gone, std::collections::HashSet::from(["h1".to_string()]));
        assert!(st.get_owned("h1".into()).await.is_none());
        assert!(
            st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await
        );
        assert_eq!(*added.lock().unwrap(), vec!["h2".to_string()]);
    }

    /// A stalled download whose delete failed is rejected again on the very next tick: its stuck
    /// time is kept, not restarted (which would wait out another `STALL_TIMEOUT_SECS` with the
    /// dead download still in the account).
    #[tokio::test]
    async fn a_stalled_download_whose_delete_failed_is_retried_next_tick() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(FailSomeDeletes::new(
            MockProvider {
                torrent_info: Some(TI {
                    id: "tid_h1".into(),
                    hash: "h1".into(),
                    status: "downloading".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: "Movie.2023.1080p.x265.mkv".into(),
                        bytes: 10,
                        selected: 1,
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            },
            &["tid_h1"],
        ));
        let eng = AcquisitionEngine::new(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            config_with(prefs(), 5, DAY, 600),
        );
        eng.unfinished().restore(HashMap::from([(
            "h1".to_string(),
            crate::unfinished::StuckSince {
                since: now_secs() - DAY,
                progress: 10.0,
                torrent_id: "tid_h1".into(),
            },
        )]));
        let listing = [torrent("tid_h1", "h1", "downloading", 10.0)];
        eng.observe(&listing).await; // stalled: the delete fails
        assert_eq!(provider.take_deleted(), vec!["tid_h1"]);
        assert!(st.get_owned("h1".into()).await.is_some());

        provider.heal();
        let gone = eng.observe(&listing).await;
        assert_eq!(provider.take_deleted(), vec!["tid_h1"], "retried at once");
        assert_eq!(gone, std::collections::HashSet::from(["h1".to_string()]));
        assert!(st.get_owned("h1".into()).await.is_none());
        assert!(
            st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    /// `observe` reports the hashes whose listed torrents it deleted (a probe reject, a second
    /// WrongTitle strike), so the scan loop drops them from the listing it shows that tick.
    #[tokio::test]
    async fn observe_returns_the_hashes_it_deleted() {
        let pending = TitleCopy {
            request: req(),
            origin: Origin::Fetched,
            added_at: now_secs(),
            status: OwnedStatus::Pending,
            provides: vec![],
            quality: None,
        };
        let provider = || -> Arc<dyn DebridProvider> {
            Arc::new(MockProvider {
                torrent_info: Some(downloaded_movie("t1", "h1")),
                resolved_url: Some("https://cdn/file".into()),
                ..Default::default()
            })
        };
        let listing = [torrent("t1", "H1", "downloaded", 100.0)];

        // A probe reject.
        let st = store();
        st.put_owned("h1".into(), pending.clone()).await.unwrap();
        let eng = engine(
            provider(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Corrupt))),
            st.clone(),
        );
        assert_eq!(
            eng.observe(&listing).await,
            std::collections::HashSet::from(["h1".to_string()])
        );

        // WrongTitle: nothing on the first strike, the hash on the second.
        let st = store();
        st.put_owned("h1".into(), pending).await.unwrap();
        let eng = engine(
            provider(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(false)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert!(eng.observe(&listing).await.is_empty());
        assert_eq!(
            eng.observe(&listing).await,
            std::collections::HashSet::from(["h1".to_string()])
        );
    }

    /// A second WrongTitle strike whose delete fails keeps the strike, so the next tick (one more
    /// mismatch) retries the delete instead of starting the two strikes over.
    #[tokio::test]
    async fn a_wrong_title_whose_delete_failed_keeps_its_strike() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(FailSomeDeletes::new(
            MockProvider {
                torrent_info: Some(downloaded_movie("t1", "h1")),
                ..Default::default()
            },
            &["t1"],
        ));
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(false)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let listing = [torrent("t1", "h1", "downloaded", 100.0)];
        eng.observe(&listing).await; // strike 1
        eng.observe(&listing).await; // strike 2: the delete fails
        assert_eq!(provider.take_deleted(), vec!["t1"]);
        assert!(st.get_owned("h1".into()).await.is_some());
        provider.heal();
        assert_eq!(
            eng.observe(&listing).await,
            std::collections::HashSet::from(["h1".to_string()])
        );
        assert_eq!(provider.take_deleted(), vec!["t1"]);
        assert!(st.get_owned("h1".into()).await.is_none());
    }

    /// Removes `hash`'s owned record while probing it (a concurrent `execute_remove`), then passes.
    struct RemovingProber {
        store: Store,
        hash: &'static str,
    }
    #[async_trait]
    impl Prober for RemovingProber {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            self.store.remove_owned(self.hash.into()).await.unwrap();
            Ok(Probed::default())
        }
    }

    #[tokio::test]
    async fn a_record_removed_mid_probe_gets_no_selection() {
        // The record vanished while its probe ran: pointing the title's slot at a hash nothing owns
        // (whose torrent was just deleted) would hide the title behind a stale slot nothing repoints.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(RemovingProber {
                store: st.clone(),
                hash: "h1",
            }),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert!(st.get_owned("h1".into()).await.is_none(), "not resurrected");
        assert!(
            st.get_selection(crate::store::movie_slot(27205))
                .await
                .is_none(),
            "no slot written for a vanished record"
        );
    }

    #[tokio::test]
    async fn observe_prefers_downloaded_duplicate_over_stale_error_entry() {
        // A hash with a healthy newest `downloaded` entry PLUS an older `error` duplicate (a repair
        // leak / external re-add). observe must resolve the hash to the downloaded copy and keep the
        // Verified record — NOT fail_and_reacquire off the stale error duplicate. (A naive
        // last-write-wins by_hash resolved to the oldest/errored entry and wrongly reaped it.)
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        // Provider lists newest-first: newest downloaded, then an older errored duplicate.
        eng.observe(&[
            torrent("tid_new", "h1", "downloaded", 100.0),
            torrent("tid_old", "h1", "error", 0.0),
        ])
        .await;
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "the Verified record must survive (resolved to the downloaded duplicate)"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "a title with a healthy downloaded copy must not be blacklisted"
        );
    }

    #[tokio::test]
    async fn observe_keeps_live_downloading_duplicate_over_newest_error_entry() {
        // A hash listed twice: a NEWEST error/dead entry plus an OLDER still-downloading one (a repair
        // leak / external re-add). observe must resolve to the LIVE download (rank by HEALTH, not just
        // downloaded-vs-not) and keep it Pending — NOT reap+blacklist off the dead duplicate, which
        // would abandon the in-flight download.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloading", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        // Provider lists newest-first: a newest errored duplicate, then the older live download.
        eng.observe(&[
            torrent("tid_err", "h1", "error", 0.0),
            torrent("tid_dl", "h1", "downloading", 42.0),
        ])
        .await;
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Pending,
            "the live download must survive (resolved to the downloading duplicate)"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "a live in-flight download must not be reaped/blacklisted off a dead duplicate"
        );
    }

    #[tokio::test]
    async fn observe_reaps_never_resolved_after_dead_timeout() {
        let st = store();
        // added_at far in the past; dead-timeout = 0 ⇒ immediately past it. Genuinely absent: the
        // listing is NON-empty (other torrents present) but doesn't contain h1.
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine_dead(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0,
        );
        // Non-empty listing lacking h1 ⇒ h1 is genuinely absent ⇒ reaped past the dead-timeout.
        eng.observe(&[torrent("other_id", "otherhash", "downloaded", 100.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "never-resolved Pending is reaped"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    #[tokio::test]
    async fn observe_does_not_reap_pending_on_empty_listing() {
        // A spurious empty-but-OK provider listing must NOT reap an in-flight Pending acquisition,
        // even past the dead-timeout — an empty listing is an untrustworthy "absent" signal (provider
        // eventual consistency), so the record is kept for a later tick with a real listing.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine_dead(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0, // dead-timeout 0 ⇒ would reap immediately IF empty were trusted
        );
        eng.observe(&[]).await; // empty listing
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "an empty listing must NOT reap an in-flight Pending"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "an empty listing must NOT blacklist an in-flight Pending"
        );
    }

    #[tokio::test]
    async fn observe_reaps_stuck_unselected_after_dead_timeout() {
        // Files are present but the provider never honours selection (selected stays 0). Past the
        // dead-timeout this genuinely-stuck hash must be reaped + blacklisted, not retried forever.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("tid_h1", "h1", "downloaded", 100.0)],
            torrent_info: Some(TI {
                id: "tid_h1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Movie.2023.1080p.x265.mkv".into(),
                    bytes: 10,
                    selected: 0, // never selected
                }],
                ..Default::default()
            }),
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let eng = engine_dead(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0,
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "stuck-unselected Pending is reaped past the dead-timeout"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    #[tokio::test]
    async fn observe_reaps_pending_when_info_persistently_unfetchable() {
        // A LISTED Pending torrent whose `get_torrent_info` keeps failing (it is present in the
        // listing, but its per-torrent info endpoint persistently errors) must eventually be reaped +
        // blacklisted. Every other Pending arm has a dead-timeout escape; without one here the record
        // is stranded Pending forever (and `acquire`'s owned-AND-present idempotency short-circuits any
        // reconciler retry). dead_timeout=0 ⇒ the very first failing tick is already past the deadline.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_info_ids: std::collections::HashSet::from(["tid_h1".to_string()]),
            ..Default::default()
        });
        let eng = engine_dead(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0,
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 50.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "a persistently-info-unfetchable Pending torrent past the dead-timeout is reaped"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "and its hash is blacklisted"
        );
    }

    #[tokio::test]
    async fn observe_does_not_reap_pending_on_transient_info_failure() {
        // A SINGLE transient `get_torrent_info` failure on a listed Pending torrent must NOT reap it,
        // even when the record is ancient (a legitimately-long download). The info-fetch reap keys off
        // how long info has been CONSECUTIVELY unfetchable, not the torrent's `added_at` age — so a
        // one-tick blip on an otherwise-healthy download can never blacklist a good release.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: 1, // ancient — a naive `age > dead_timeout` check would wrongly reap.
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_info_ids: std::collections::HashSet::from(["tid_h1".to_string()]),
            ..Default::default()
        });
        // Generous dead-timeout: one failing tick's elapsed (~0s) is far under it, so no reap.
        let eng = engine_dead(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            3600,
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 50.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_some(),
            "a single transient info failure must NOT reap a Pending torrent"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "a single transient info failure must NOT blacklist a Pending torrent"
        );
    }

    #[tokio::test]
    async fn observe_leaves_downloading_with_recent_progress_pending() {
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine_dead(
            provider_returning("downloading", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            600,
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 12.0)])
            .await;
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Pending,
            "slow-seed not judged early"
        );
    }

    #[tokio::test]
    async fn observe_reaps_a_stalled_download() {
        // A `downloading` torrent stuck for `stall_timeout` must be reaped + blacklisted (the
        // "Stalled" path), else a stuck download strands a Pending record forever.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = AcquisitionEngine::new(
            provider_returning("downloading", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            config_with(prefs(), 5, DAY, 600),
        );
        eng.unfinished().restore(HashMap::from([(
            "h1".to_string(),
            crate::unfinished::StuckSince {
                since: now_secs() - DAY,
                progress: 10.0,
                torrent_id: "tid_h1".into(),
            },
        )]));
        eng.observe(&[torrent("tid_h1", "h1", "downloading", 10.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "a stalled download must be reaped"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "a stalled hash must be blacklisted"
        );
    }

    #[tokio::test]
    async fn observe_corrupt_probe_blacklists_and_reacquires() {
        // A definitive corrupt-probe verdict reaps + blacklists on the first downloaded tick (no
        // two-strikes — unlike the title validator, a Corrupt structure is unambiguous). This is the
        // gate that keeps a broken file out of playback.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Corrupt))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "a corrupt probe must reap the record"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    #[tokio::test]
    async fn observe_wrong_audio_probe_blacklists_and_reacquires() {
        // A wrong-audio-language probe (required = original "eng", file carries only "fra") must be
        // rejected → reaped + blacklisted, so a wrong-language release can't freeze into the library.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(), // original_language = Some("eng"); prefs.audio = Original
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("fra".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "a wrong-audio probe must reap the record"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    #[tokio::test]
    async fn observe_verifies_spoken_language_audio_under_original() {
        // A `fi`-original film: TMDB original_language `fi`, spoken [en, fi]; the release's audio is
        // `eng`.
        // Under the default `AUDIO_LANGUAGE=original` an English track is acceptable (it is one of
        // the title's spoken languages) → Verified, NOT reaped/blacklisted as BadAudio.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: AcquireRequest {
                    original_language: Some("fi".into()),
                    spoken_languages: Some(vec!["en".into(), "fi".into()]),
                    ..req()
                },
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        assert_eq!(eng.config.get().acquisition.prefs.audio, AudioReq::Original);
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(
            st.get_owned("h1".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified),
            "a spoken-language audio track must verify under AUDIO_LANGUAGE=original"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await
        );
    }

    /// A Pending owned record carrying an acquire-time quality snapshot (so `record_verified` has a
    /// `quality` to flag), for the unverified-flag observe tests.
    async fn seed_pending_with_quality(st: &Store) {
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: Some(crate::release::QualitySummary {
                    cached: true,
                    source_tier: 3_000,
                    resolution: 1080,
                    unverified: false,
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn observe_flags_unverifiable_accept() {
        // A release whose tracks can't be read (an `.avi`, an unreadable MP4 `moov`) is still
        // accepted — acquisition policy is unchanged — but its quality is flagged `unverified` so the
        // upgrade pass later replaces it with a checked copy.
        let st = store();
        seed_pending_with_quality(&st).await;
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Unsupported))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        let rec = st.get_owned("h1".into()).await.expect("record kept");
        assert_eq!(rec.status, OwnedStatus::Verified, "Accept still verifies");
        assert!(
            rec.quality.expect("quality kept").unverified,
            "an unverifiable Accept must be flagged unverified"
        );
    }

    /// Rule 10: the check of a fetch stores the tracks it read, whatever its verdict, under the
    /// file's path and size as the debrid service lists it, so the file is not read a second time.
    /// A probe that gave no tracks stores nothing.
    #[tokio::test]
    async fn a_fetch_check_stores_what_it_read() {
        use crate::languages::fixtures::mkv;
        let started = now_secs();
        for (probed, kept) in [
            (Ok(mkv(&["eng"], &["eng"])), true),
            (Ok(mkv(&["rus"], &[])), false),
            (Err(ProbeError::Transient), true),
        ] {
            let st = store();
            seed_pending_with_quality(&st).await;
            let eng = engine(
                provider_returning("downloaded", "h1"),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(probed.clone())),
                st.clone(),
            );
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
            assert_eq!(st.get_owned("h1".into()).await.is_some(), kept);

            let mut readings = st.all_readings().await;
            let read = readings
                .remove("h1")
                .and_then(|mut files| files.remove("Movie.2023.1080p.x265.mkv"));
            match probed {
                Ok(tracks) => {
                    let read = read.expect("what the check read is stored");
                    assert!(read.at >= started);
                    assert_eq!((read.bytes, read.tracks), (10, tracks));
                }
                Err(_) => assert_eq!(read, None),
            }
            assert!(readings.is_empty(), "{readings:?}");
        }
    }

    /// A probe that the CDN throttled or refused defers a fetch's check, stores nothing and drops
    /// the address, as one that was cut short does.
    #[tokio::test]
    async fn a_fetch_check_defers_on_a_busy_cdn_and_a_refused_address_as_on_a_cut_read() {
        for failed in [
            ProbeError::Transient,
            ProbeError::NotReached,
            ProbeError::Busy,
            ProbeError::Refused,
        ] {
            let st = store();
            let info = provider_returning("downloaded", "h1")
                .get_torrent_info("tid_h1")
                .await
                .unwrap();
            let provider = Arc::new(MockProvider {
                resolved_url: Some("https://cdn/file".into()),
                ..Default::default()
            });
            let eng = engine(
                provider.clone(),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Err(failed))),
                st.clone(),
            );
            let verdict = eng
                .probe_file(&prefs(), &info, "h1", "Movie.2023.1080p.x265.mkv", &req())
                .await;
            assert!(matches!(verdict, VerifyResult::Defer { .. }), "{failed:?}");
            assert_eq!(
                provider
                    .invalidate_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{failed:?}"
            );
            assert!(st.all_readings().await.is_empty(), "{failed:?}");
        }
    }

    /// The read of a library file stores the tracks it gave, and nothing when none could be parsed,
    /// which is an answer of its own (ruling O). A resolve or a CDN that throttles is told apart
    /// from any other failure. The address is dropped only when the CDN refused it: players share
    /// it, and nothing else speaks against it.
    #[tokio::test]
    async fn reading_a_library_file_stores_it_and_tells_a_busy_service_from_no_answer() {
        use crate::languages::fixtures::mkv;
        const PATH: &str = "Movie.2023.1080p.x265.mkv";
        let tracks = mkv(&["rus"], &[]);
        for (resolve, probed, want, dropped) in [
            (None, Ok(tracks.clone()), TrackRead::Read(tracks.into()), 0),
            (None, Err(ProbeError::Corrupt), TrackRead::Unparsed, 0),
            (None, Err(ProbeError::Unsupported), TrackRead::Unparsed, 0),
            (
                None,
                Err(ProbeError::TracksNotFound),
                TrackRead::Unparsed,
                0,
            ),
            (None, Err(ProbeError::Transient), TrackRead::NoAnswer, 0),
            (None, Err(ProbeError::Refused), TrackRead::NoAnswer, 1),
            (None, Err(ProbeError::Busy), TrackRead::Busy, 0),
            (Some(429), Ok(vec![]), TrackRead::Busy, 0),
            (Some(401), Ok(vec![]), TrackRead::NoAnswer, 0),
        ] {
            let st = store();
            let provider = Arc::new(MockProvider {
                resolved_url: Some("https://cdn/file".into()),
                resolve_status: resolve.map(|s| ("t1".to_string(), s)).into_iter().collect(),
                ..Default::default()
            });
            let eng = engine(
                provider.clone(),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(probed.clone())),
                st.clone(),
            );
            let locator = FileLocator {
                hash: "H1".into(),
                torrent_id: "t1".into(),
                file_path: PATH.into(),
                ..Default::default()
            };
            let case = format!("{resolve:?} {probed:?}");

            let read = eng.read_tracks(&locator, 10).await;

            assert_eq!(read, want, "{case}");
            assert_eq!(
                provider.resolve_calls.lock().unwrap().len(),
                1,
                "{case}: asked once"
            );
            assert_eq!(
                provider
                    .invalidate_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                dropped,
                "{case}"
            );
            let stored = st
                .all_readings()
                .await
                .remove("h1")
                .and_then(|mut files| files.remove(PATH))
                .map(|r| (r.bytes, r.tracks, r.video));
            match want {
                TrackRead::Read(probed) => {
                    let want = (10, probed.tracks, Some(probed.video));
                    assert_eq!(stored, Some(want), "{case}")
                }
                _ => assert_eq!(stored, None, "{case}"),
            }
        }
        assert!(says_busy(&AppError::RateLimited));
        assert!(!says_busy(&AppError::Unavailable));
    }

    /// A run of the reading job goes on with the file numbers it began with. Once the scan has taken
    /// up others, what it read may be another file's, so nothing is stored for it.
    #[tokio::test]
    async fn a_file_read_under_a_number_it_no_longer_has_is_not_stored() {
        for (number, stored) in [(4, true), (5, false)] {
            let st = store();
            let file = TorrentFile {
                id: number,
                path: "S/E01.mkv".into(),
                bytes: 10,
                selected: 1,
            };
            let info = TI {
                id: "t1".into(),
                hash: "h1".into(),
                files: vec![file],
                ..Default::default()
            };
            st.put_infos(vec![("t1".into(), info)]).await.unwrap();
            let eng = engine(
                Arc::new(MockProvider {
                    resolved_url: Some("https://cdn/file".into()),
                    ..Default::default()
                }),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            let locator = FileLocator {
                hash: "h1".into(),
                torrent_id: "t1".into(),
                file_id: 4,
                file_path: "S/E01.mkv".into(),
                ..Default::default()
            };
            let read = eng.read_tracks(&locator, 10).await;
            assert_eq!(read != TrackRead::NoAnswer, stored, "{number}");
            assert_eq!(
                st.all_readings().await.contains_key("h1"),
                stored,
                "{number}"
            );
            let unparsed = eng.store_unparsed(&locator, 10).await;
            assert_eq!(unparsed != TrackRead::NoAnswer, stored, "{number}");
        }
    }

    /// A file whose tracks could not be stored is still unread, so the job counts the try and waits
    /// longer after each instead of reading it again at every run.
    #[tokio::test]
    async fn a_library_file_read_and_not_stored_gave_no_answer() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        switch.arm_after(0, per_commit);
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(crate::languages::fixtures::mkv(
                &["eng"],
                &[],
            )))),
            st,
        );
        let read = eng.read_tracks(&FileLocator::default(), 10).await;
        assert_eq!(read, TrackRead::NoAnswer);
    }

    /// The verdict comes from what was read, stored or not.
    #[tokio::test]
    async fn a_reading_that_cannot_be_stored_changes_no_verdict() {
        use crate::languages::fixtures::mkv;
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        switch.arm_after(0, per_commit);
        for (sound, passes) in [("eng", true), ("rus", false)] {
            let provider = provider_returning("downloaded", "h1");
            let info = provider.get_torrent_info("tid_h1").await.unwrap();
            let eng = engine(
                provider,
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(mkv(&[sound], &[])))),
                st.clone(),
            );
            let verdict = eng
                .probe_file(&prefs(), &info, "h1", "Movie.2023.1080p.x265.mkv", &req())
                .await;
            assert_eq!(matches!(verdict, VerifyResult::Pass), passes);
            assert_eq!(matches!(verdict, VerifyResult::Reject("BadAudio")), !passes);
        }
        switch.disarm();
        assert!(switch.reopen().all_readings().await.is_empty());
    }

    /// Run one `observe` tick over a downloaded torrent `hd` named `torrent_name`, whose one file
    /// `file_path` is in a container the probe can't read. The torrent is owned `Pending` for S01E06
    /// of an English-original show titled `title`. Returns the store and the provider.
    async fn observe_unprobeable_episode(
        title: &str,
        torrent_name: &str,
        file_path: &str,
    ) -> (Store, Arc<MockProvider>) {
        let st = store();
        let mut request = series_req_for(6);
        request.metadata.title = title.into();
        st.put_owned(
            "hd".into(),
            TitleCopy {
                request,
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 6)],
                quality: Some(crate::release::QualitySummary {
                    cached: true,
                    source_tier: 3_000,
                    resolution: 0,
                    unverified: false,
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hd", "hd", "downloaded", 100.0)],
            torrent_info: Some(TI {
                id: "tid_hd".into(),
                hash: "hd".into(),
                filename: torrent_name.into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: file_path.into(),
                    bytes: 400_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/file".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Err(ProbeError::Unsupported))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hd", "hd", "downloaded", 100.0)])
            .await;
        (st, provider)
    }

    /// On 2026-11-20 the only release of YAGA S01E06 (an English-original show) was a Russian dub in
    /// an `.avi`. The probe can't read an AVI's tracks, so the dub was accepted unverified, the
    /// episode counted as owned and nothing looked for another release until the daily upgrade pass.
    /// A release that can't be checked and whose own name tags only another audio language is
    /// rejected like a probed wrong-language one.
    #[tokio::test]
    async fn observe_rejects_an_unverifiable_release_named_as_another_audio_language() {
        let (st, provider) = observe_unprobeable_episode(
            "YAGA",
            "Yaga.s01.WEBRip.XviD.Rus.RuDub.tv",
            "Yaga.s01.WEBRip.XviD.Rus.RuDub.tv/Yaga.s01e06.WEBRip.XviD.Rus.RuDub.tv.avi",
        )
        .await;
        assert!(
            st.get_owned("hd".into()).await.is_none(),
            "the Russian dub must not be kept as the episode's copy"
        );
        assert!(
            st.is_blacklisted(MediaKind::Series, 27205, "hd".into())
                .await,
            "the dub is blacklisted so the next scrape skips it"
        );
        assert_eq!(
            *provider.deleted.lock().unwrap(),
            vec!["tid_hd".to_string()]
        );
        assert!(
            st.get_selection(crate::store::episode_slot(27205, 1, 6))
                .await
                .is_none(),
            "no slot serves the dub"
        );
    }

    /// A language word that is part of the show's own title says nothing about the audio: every
    /// release of "Russian Doll" carries `Russian`. Such a release stays acceptable when its tracks
    /// can't be read, flagged for the upgrade pass as before.
    #[tokio::test]
    async fn observe_accepts_an_unverifiable_release_whose_language_word_is_its_title() {
        let (st, provider) = observe_unprobeable_episode(
            "Russian Doll",
            "Russian.Doll.S01E06.XviD-AFG",
            "Russian.Doll.S01E06.XviD-AFG/Russian.Doll.S01E06.XviD-AFG.avi",
        )
        .await;
        let rec = st
            .get_owned("hd".into())
            .await
            .expect("the release is kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert!(rec.quality.expect("quality kept").unverified);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(
            !st.is_blacklisted(MediaKind::Series, 27205, "hd".into())
                .await
        );
    }

    #[tokio::test]
    async fn observe_pass_is_not_flagged() {
        let st = store();
        seed_pending_with_quality(&st).await;
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        let rec = st.get_owned("h1".into()).await.expect("record kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert!(
            !rec.quality.expect("quality kept").unverified,
            "a checked (Pass) release must not be flagged"
        );
    }

    #[tokio::test]
    async fn acquire_ranks_a_spoken_language_release_above_a_foreign_dub() {
        // Ranking resolves `Original` against original ∪ spoken: for a `fi`-original title that lists
        // English as spoken, an English-tagged release must not take the wrong-language penalty, so
        // it outranks an otherwise-better (HEVC) French dub. Before, the English release took the
        // same wrong-language penalty as the dub, so the dub's HEVC bonus won.
        let mk = |hash: &str, desc: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("{desc}\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("{desc}.mkv")),
        };
        let st = store();
        let eng = engine(
            provider_adding("downloaded", "heng"),
            Arc::new(MockScraper {
                candidates: vec![
                    mk("hfre", "Film.2026.1080p.WEB.x265.French"),
                    mk("heng", "Film.2026.1080p.WEB.x264.English"),
                ],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let request = AcquireRequest {
            original_language: Some("fi".into()),
            spoken_languages: Some(vec!["en".into(), "fi".into()]),
            ..req()
        };
        let out = eng.acquire(request).await;
        let hash = match out {
            AcquireOutcome::Pending(h) | AcquireOutcome::Acquired(h) => h,
            other => panic!("unexpected outcome: {other:?}"),
        };
        assert_eq!(
            hash, "heng",
            "the spoken-language (English) release must win"
        );
    }

    #[tokio::test]
    async fn acquire_skips_a_blacklisted_candidate_and_picks_the_next() {
        // `acquire` must filter a known-bad hash from the candidate set and add the next-best instead,
        // not re-add the blacklisted hash on every reconcile tick.
        let st = store();
        st.blacklist_add(
            crate::scraper::MediaKind::Movie,
            27205,
            "h1".into(),
            "WrongTitle",
            now_secs(),
        )
        .await
        .unwrap();
        let eng = engine(
            provider_adding("downloaded", "h2"),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let outcome = eng.acquire(req()).await;
        assert_eq!(
            outcome,
            AcquireOutcome::Pending("h2".into()),
            "the blacklisted h1 is skipped; h2 is added"
        );
        assert!(
            st.get_owned("h1".into()).await.is_none(),
            "a blacklisted hash must never be added"
        );
        assert!(st.get_owned("h2".into()).await.is_some());
    }

    #[tokio::test]
    async fn acquire_returns_no_acceptable_release_when_all_candidates_blacklisted() {
        let st = store();
        for h in ["h1", "h2"] {
            st.blacklist_add(
                crate::scraper::MediaKind::Movie,
                27205,
                h.into(),
                "WrongTitle",
                now_secs(),
            )
            .await
            .unwrap();
        }
        let eng = engine(
            provider_returning("downloaded", "h1"),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::NoAcceptableRelease,
            "all candidates blacklisted → nothing acquirable"
        );
    }

    /// A correction of `h1`'s file from the film [`req`] names (27205) to the film 99.
    fn h1_moved_away_from_the_film() -> crate::corrections::Correction {
        crate::corrections::fixtures::correction(
            "Movie.2023.1080p.x265.mkv",
            10,
            crate::torrents::Placement::Film { tmdb_id: 27205 },
            crate::torrents::Placement::Film { tmdb_id: 99 },
        )
    }

    /// An engine whose scraper offers `h1` alone and whose provider adds it, on `st`.
    fn engine_offering_h1(st: &Store) -> (AcquisitionEngine, Arc<MockScraper>) {
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let eng = engine(
            provider_adding("downloaded", "h1"),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        (eng, scraper)
    }

    /// Rule 20: a release a file of which was corrected away from a film is never fetched for that
    /// film again, though no record of it is left, and the search counts as one that found
    /// nothing.
    #[tokio::test]
    async fn a_release_corrected_away_from_a_film_is_not_fetched_for_it() {
        let st = store();
        st.put_corrections("h1".into(), vec![h1_moved_away_from_the_film()])
            .await
            .unwrap();
        let (eng, _) = engine_offering_h1(&st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::NoAcceptableRelease
        );
        assert!(st.get_torrent("h1".into()).await.is_none());
    }

    /// Rule 20 refuses the release only for the title it was corrected away from.
    #[tokio::test]
    async fn the_same_release_is_fetched_for_another_title() {
        let st = store();
        st.put_corrections("h1".into(), vec![h1_moved_away_from_the_film()])
            .await
            .unwrap();
        let (eng, _) = engine_offering_h1(&st);
        let film_99 = AcquireRequest {
            tmdb_id: 99,
            metadata: MediaMetadata {
                external_id: Some("tmdb:99".into()),
                ..meta()
            },
            ..req()
        };
        assert_eq!(
            eng.acquire(film_99).await,
            AcquireOutcome::Pending("h1".into())
        );
    }

    /// Rule 20: a file corrected away from one episode refuses the release for that episode and
    /// no other.
    #[tokio::test]
    async fn an_episode_corrected_away_refuses_only_that_episode() {
        let st = store();
        st.put_corrections(
            "h1".into(),
            vec![crate::corrections::fixtures::correction(
                "Movie.2023.1080p.x265.mkv",
                10,
                crate::torrents::Placement::Episodes {
                    tmdb_id: 27205,
                    episodes: vec![(1, 2)],
                },
                crate::torrents::Placement::Episodes {
                    tmdb_id: 1399,
                    episodes: vec![(1, 1)],
                },
            )],
        )
        .await
        .unwrap();
        let (eng, _) = engine_offering_h1(&st);
        let episode = |e: u32| AcquireRequest {
            episode: Some(e),
            ..show_req()
        };
        assert_eq!(
            eng.acquire(episode(2)).await,
            AcquireOutcome::NoAcceptableRelease
        );
        assert_eq!(
            eng.acquire(episode(3)).await,
            AcquireOutcome::Pending("h1".into())
        );
    }

    /// Rule 21: refusing a release a correction moved away from a title writes nothing to the
    /// blacklist.
    #[tokio::test]
    async fn the_blacklist_is_not_written() {
        let st = store();
        st.put_corrections("h1".into(), vec![h1_moved_away_from_the_film()])
            .await
            .unwrap();
        let (eng, _) = engine_offering_h1(&st);
        eng.acquire(req()).await;
        for tmdb_id in [27205, 99] {
            assert!(st
                .blacklisted_hashes_for(MediaKind::Movie, tmdb_id)
                .await
                .is_empty());
        }
    }

    /// Decision 7: when the corrections table cannot be read, the title is not searched for in
    /// this run, and nothing is added.
    #[tokio::test]
    async fn a_correction_read_that_fails_skips_the_search() {
        let st = store();
        st.make_corrections_table_unreadable();
        let (eng, scraper) = engine_offering_h1(&st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
        assert_eq!(scraper.call_count(), 0, "no search");
        assert!(st.get_torrent("h1".into()).await.is_none());
    }

    /// Ruling 9: a release whose corrections row does not decode is refused for any title, a film
    /// or an episode, as a release corrected away from the whole of it is, and the search still
    /// takes another release.
    #[tokio::test]
    async fn a_search_leaves_out_a_release_whose_corrections_row_does_not_decode() {
        for request in [req(), show_req()] {
            let st = store();
            st.put_raw_row("corrections", "h1", b"not a correction");
            let eng = engine(
                provider_adding("downloaded", "h2"),
                Arc::new(MockScraper {
                    candidates: vec![cand("h1", true), cand("h2", true)],
                    ..Default::default()
                }),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            assert_eq!(
                eng.acquire(request.clone()).await,
                AcquireOutcome::Pending("h2".into()),
                "{:?}",
                request.kind
            );
            assert!(st.get_torrent("h1".into()).await.is_none());
        }
    }

    // ── turned-away releases ──────────────────────────────────────────────────────────────────

    /// Turn the release `hash` away for `scope`, as an admin would.
    async fn turn_away(st: &Store, hash: &str, scope: crate::turned_away::Scope) {
        st.turn_away(vec![crate::turned_away::fixtures::row(
            hash,
            scope,
            vec![],
            1,
        )])
        .await
        .unwrap();
    }

    /// The scope of the episode `(1, episode)` of the show 27205.
    fn episode_of_27205(episode: u32) -> crate::turned_away::Scope {
        crate::turned_away::fixtures::episode(27205, 1, episode)
    }

    /// Rule 29: a release turned away for a film is left out of the ranking, and the next release
    /// is added in its place.
    #[tokio::test]
    async fn a_release_turned_away_for_a_film_is_not_fetched_for_it() {
        let st = store();
        turn_away(&st, "h1", crate::turned_away::Scope::Everything).await;
        let eng = engine(
            provider_adding("downloaded", "h2"),
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert!(st.get_torrent("h1".into()).await.is_none());
    }

    /// Rule 29 reads the table for the episode at hand: a release turned away for one episode is
    /// still a release of the others.
    #[tokio::test]
    async fn a_release_turned_away_for_one_episode_is_still_fetched_for_another() {
        let st = store();
        turn_away(&st, "h1", episode_of_27205(2)).await;
        let (eng, _) = engine_offering_h1(&st);
        assert_eq!(
            eng.acquire(series_req_for(2)).await,
            AcquireOutcome::NoAcceptableRelease
        );
        assert_eq!(
            eng.acquire(series_req_for(3)).await,
            AcquireOutcome::Pending("h1".into())
        );
    }

    /// Rule 24: a film whose only copy is turned away counts as missing. The copy counts, is in
    /// the listing and holds the film, yet the search runs and another release is added.
    #[tokio::test]
    async fn a_film_whose_only_copy_is_turned_away_is_fetched() {
        let st = store();
        st.put_owned(
            "hold".into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        turn_away(&st, "hold", crate::turned_away::Scope::Everything).await;
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hold", "hold", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h2".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("hold", true), cand("h2", true)],
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h2".into())
        );
        assert_eq!(scraper.call_count(), 1, "searched");
        assert_eq!(*provider.added.lock().unwrap(), ["h2"]);
        assert_eq!(
            st.get_owned("hold".into()).await.unwrap().status,
            OwnedStatus::Verified,
            "the copy turned away stays as it was"
        );
    }

    /// Rule 24 for an episode: an episode only a turned-away pack supplies is fetched, and one the
    /// same pack supplies that is not turned away is not.
    #[tokio::test]
    async fn an_episode_only_a_turned_away_pack_supplies_is_fetched() {
        let st = store();
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: series_req_for(1),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![(1, 1), (1, 2), (1, 3)],
                quality: None,
            },
        )
        .await
        .unwrap();
        turn_away(&st, "hpack", episode_of_27205(3)).await;
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hpack", "hpack", "downloaded", 100.0)],
            add_magnet: Some(AddMagnetResponse {
                id: "tid_h1".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand("h1", true)],
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(series_req_for(2)).await,
            AcquireOutcome::Acquired("hpack".into())
        );
        assert_eq!(
            scraper.call_count(),
            0,
            "no search for an episode the pack serves"
        );
        assert_eq!(
            eng.acquire(series_req_for(3)).await,
            AcquireOutcome::Pending("h1".into())
        );
        assert_eq!(*provider.added.lock().unwrap(), ["h1"]);
    }

    /// Decision 11: when the turned-away releases cannot be read, the title is not searched for in
    /// this run, and nothing is added.
    #[tokio::test]
    async fn a_turned_away_read_that_fails_searches_nothing() {
        let st = store();
        st.make_json_table_unreadable("turned_away");
        let (eng, scraper) = engine_offering_h1(&st);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::TemporarilyUnavailable
        );
        assert_eq!(scraper.call_count(), 0, "no search");
        assert!(st.get_torrent("h1".into()).await.is_none());
    }

    /// Rule 29 at `observe`'s check of a pack: a pack fetched for (1, 1) and turned away for
    /// (1, 3) is settled, and takes the slots of (1, 1) and (1, 2). The slot of (1, 3) names
    /// another copy, which it does not write over (ruling 9).
    #[tokio::test]
    async fn observe_writes_no_slot_of_an_episode_its_pack_is_turned_away_for() {
        let st = store();
        let (eng, listing) = a_pack_being_checked(&st).await;
        turn_away(&st, "hp", episode_of_27205(3)).await;
        st.put_selection(
            crate::store::episode_slot(27205, 1, 3),
            crate::store::SelectionEntry {
                hash: "hother".into(),
                file_path: "Other.S01E03.mkv".into(),
            },
        )
        .await
        .unwrap();
        eng.observe(&listing).await;
        assert_eq!(
            st.get_owned("hp".into()).await.unwrap().status,
            OwnedStatus::Verified,
            "settled"
        );
        let slot = |episode: u32| {
            let st = st.clone();
            async move {
                st.get_selection(crate::store::episode_slot(27205, 1, episode))
                    .await
                    .map(|s| s.hash)
            }
        };
        assert_eq!(slot(1).await.as_deref(), Some("hp"));
        assert_eq!(slot(2).await.as_deref(), Some("hp"));
        assert_eq!(
            slot(3).await.as_deref(),
            Some("hother"),
            "no slot of the episode it is turned away for"
        );
    }

    /// The pack `hp` of the show 27205, fetched for (1, 1), still being checked, whose listing
    /// holds (1, 1) to (1, 3), and an engine that passes it.
    async fn a_pack_being_checked(
        st: &Store,
    ) -> (AcquisitionEngine, Vec<crate::rd_client::Torrent>) {
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request: series_req_for(1),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 1)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let file = |id: u32, episode: u32| TorrentFile {
            id,
            path: format!("Show.S01E0{episode}.1080p.mkv"),
            bytes: 1_000_000_000,
            selected: 1,
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: vec![file(0, 1), file(1, 2), file(2, 3)],
                links: vec![
                    "https://cdn/e01".into(),
                    "https://cdn/e02".into(),
                    "https://cdn/e03".into(),
                ],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e01".into()),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        (eng, vec![torrent("tid_hp", "hp", "downloaded", 100.0)])
    }

    /// Decision 11 in `observe`: when the turned-away releases cannot be read, a copy still being
    /// checked waits for the next tick, and none of its slots is written.
    #[tokio::test]
    async fn a_copy_being_checked_waits_while_the_turned_away_releases_cannot_be_read() {
        let st = store();
        let (eng, listing) = a_pack_being_checked(&st).await;
        st.make_json_table_unreadable("turned_away");
        for _ in 0..2 {
            eng.observe(&listing).await;
        }
        assert_eq!(
            st.get_owned("hp".into()).await.unwrap().status,
            OwnedStatus::Pending,
            "it waits"
        );
        for episode in 1..=3 {
            assert_eq!(
                st.get_selection(crate::store::episode_slot(27205, 1, episode))
                    .await,
                None,
                "no slot of (1, {episode}) is written"
            );
        }
    }

    /// A 2160p pack `hpack` of (1, 1) and (1, 2) holds the slot of (1, 1), turned away for that
    /// episode when `turned`, and a 1080p single `hsingle` fetched for (1, 1) is settled. Returns
    /// the hash the slot of (1, 1) names after.
    async fn a_single_settled_beside_a_pack_serving_its_slot(turned: bool) -> String {
        let st = store();
        let q = |resolution: u16, source_tier: i64| {
            Some(crate::release::QualitySummary {
                cached: true,
                source_tier,
                resolution,
                unverified: false,
                ..Default::default()
            })
        };
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: series_req_for(1),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![(1, 1), (1, 2)],
                quality: q(2160, 8_000),
            },
        )
        .await
        .unwrap();
        st.put_selection(
            crate::store::episode_slot(27205, 1, 1),
            crate::store::SelectionEntry {
                hash: "hpack".into(),
                file_path: "Pack/Show.S01E01.2160p.REMUX.mkv".into(),
            },
        )
        .await
        .unwrap();
        if turned {
            turn_away(&st, "hpack", episode_of_27205(1)).await;
        }
        st.put_owned(
            "hsingle".into(),
            TitleCopy {
                request: series_req_for(1),
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 1)],
                quality: q(1080, 3_000),
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrent_info: Some(TI {
                id: "tid_hsingle".into(),
                hash: "hsingle".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Show.S01E01.1080p.WEB.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/e01".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e01".into()),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hsingle", "hsingle", "downloaded", 100.0)])
            .await;
        assert_eq!(
            st.get_owned("hsingle".into()).await.unwrap().status,
            OwnedStatus::Verified,
            "settled"
        );
        st.get_selection(crate::store::episode_slot(27205, 1, 1))
            .await
            .unwrap()
            .hash
    }

    /// Rule 25 at `observe`'s slot gate: a copy turned away for a slot ranks below any copy that
    /// is not, so a single settled to replace a pack turned away for its episode takes the slot,
    /// though the pack is 2160p and the single 1080p. Without the row the better pack keeps it.
    #[tokio::test]
    async fn a_replacement_takes_an_episode_slot_from_a_turned_away_pack() {
        assert_eq!(
            a_single_settled_beside_a_pack_serving_its_slot(false).await,
            "hpack"
        );
        assert_eq!(
            a_single_settled_beside_a_pack_serving_its_slot(true).await,
            "hsingle"
        );
    }

    /// The three states of a slot before a copy turned away for it is settled: empty, naming the
    /// copy itself (at a stale path), or naming another copy.
    const SLOT_BEFORE: [Option<&str>; 3] = [None, Some("self"), Some("other")];

    /// Ruling 9 for an episode: a pack just checked and turned away for (1, 3) takes the slot of
    /// (1, 3) only when the slot is empty or already names the pack. It never writes over another
    /// copy, whichever is better.
    #[tokio::test]
    async fn a_pack_turned_away_for_an_episode_takes_its_slot_only_when_empty_or_its_own() {
        for before in SLOT_BEFORE {
            let st = store();
            let (eng, listing) = a_pack_being_checked(&st).await;
            turn_away(&st, "hp", episode_of_27205(3)).await;
            let slot = crate::store::episode_slot(27205, 1, 3);
            let named = before.map(|who| if who == "self" { "hp" } else { "hother" });
            if let Some(hash) = named {
                st.put_selection(
                    slot.clone(),
                    crate::store::SelectionEntry {
                        hash: hash.into(),
                        file_path: "stale.mkv".into(),
                    },
                )
                .await
                .unwrap();
            }
            eng.observe(&listing).await;
            let after = st.get_selection(slot).await;
            match before {
                None | Some("self") => {
                    let after = after.unwrap_or_else(|| panic!("{before:?}: the slot is taken"));
                    assert_eq!(after.hash, "hp", "{before:?}");
                    assert_eq!(after.file_path, "Show.S01E03.1080p.mkv", "{before:?}");
                }
                Some(_) => assert_eq!(
                    after.map(|s| (s.hash, s.file_path)),
                    Some(("hother".to_string(), "stale.mkv".to_string())),
                    "another copy's slot is never written over"
                ),
            }
        }
    }

    /// Ruling 9 for a film: a copy just checked and turned away for its film takes the film's slot
    /// only when the slot is empty or already names the copy. It never writes over another copy.
    #[tokio::test]
    async fn a_film_copy_turned_away_takes_its_slot_only_when_empty_or_its_own() {
        for before in SLOT_BEFORE {
            let st = store();
            st.put_owned(
                "h1".into(),
                TitleCopy {
                    request: req(),
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
            turn_away(&st, "h1", crate::turned_away::Scope::Everything).await;
            let slot = crate::store::movie_slot(27205);
            let named = before.map(|who| if who == "self" { "h1" } else { "hother" });
            if let Some(hash) = named {
                st.put_selection(
                    slot.clone(),
                    crate::store::SelectionEntry {
                        hash: hash.into(),
                        file_path: "stale.mkv".into(),
                    },
                )
                .await
                .unwrap();
            }
            let eng = engine(
                provider_returning("downloaded", "h1"),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
            assert_eq!(
                st.get_owned("h1".into()).await.unwrap().status,
                OwnedStatus::Verified,
                "{before:?}: settled"
            );
            let after = st.get_selection(slot).await;
            match before {
                None | Some("self") => {
                    let after = after.unwrap_or_else(|| panic!("{before:?}: the slot is taken"));
                    assert_eq!(after.hash, "h1", "{before:?}");
                    assert_ne!(
                        after.file_path, "stale.mkv",
                        "{before:?}: its path is written"
                    );
                }
                Some(_) => assert_eq!(
                    after.map(|s| (s.hash, s.file_path)),
                    Some(("hother".to_string(), "stale.mkv".to_string())),
                    "another copy's slot is never written over"
                ),
            }
        }
    }

    /// Reads English sound from each file, and `reads` as their pictures, in turn; the last one
    /// stands for every read after it.
    struct PicturesInTurn(std::sync::Mutex<Vec<crate::points::Picture>>);

    #[async_trait]
    impl Prober for PicturesInTurn {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            let mut left = self.0.lock().unwrap();
            let picture = if left.len() > 1 {
                left.remove(0)
            } else {
                left[0]
            };
            Ok(Probed {
                video: crate::probe::Video {
                    picture: Some(picture),
                    ..Default::default()
                },
                ..crate::languages::fixtures::mkv(&["eng"], &["eng"]).into()
            })
        }
    }

    /// An engine over `candidates` under points that rule out Dolby Vision without HDR10, which the
    /// first file it reads has, with its configuration and the ids of the torrents it deleted.
    fn engine_without_dolby_vision_only(
        st: &Store,
        candidates: Vec<RawCandidate>,
    ) -> (
        AcquisitionEngine,
        crate::config::ConfigHandle,
        Arc<HashAwareProvider>,
    ) {
        use crate::points::Picture::{DolbyVisionOnly, Hdr10};
        let mut prefs = prefs();
        prefs.points.dolby_vision_only.never = true;
        let config = config_with(prefs, 5, 1800, 600);
        let provider = Arc::new(HashAwareProvider::default());
        let eng = AcquisitionEngine::new(
            provider.clone(),
            Arc::new(MockScraper {
                candidates,
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(PicturesInTurn(vec![DolbyVisionOnly, Hdr10].into())),
            st.clone(),
            config.clone(),
        );
        (eng, config, provider)
    }

    async fn status_of(st: &Store, hash: &str) -> Option<OwnedStatus> {
        st.get_owned(hash.into()).await.map(|rec| rec.status)
    }

    /// Rule 17 of the points design: a release whose name says nothing of its picture is fetched,
    /// and its file turns out to be of a kind that is never fetched. It is deleted and not
    /// blacklisted, and the next release is fetched and kept.
    #[tokio::test]
    async fn a_release_whose_file_is_ruled_out_is_deleted_and_the_next_is_fetched() {
        let st = store();
        let found = vec![cand("h1", true), cand("h2", true)];
        let (eng, _, provider) = engine_without_dolby_vision_only(&st, found);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(status_of(&st, "h1").await, None, "deleted");
        assert_eq!(*provider.deleted.lock().unwrap(), ["tid_h1"]);
        assert!(
            !st.is_blacklisted(MediaKind::Movie, 27205, "h1".into())
                .await
        );
        assert_eq!(status_of(&st, "h2").await, Some(OwnedStatus::Pending));

        eng.observe(&[torrent("tid_h2", "h2", "downloaded", 100.0)])
            .await;
        assert_eq!(status_of(&st, "h2").await, Some(OwnedStatus::Verified));
        assert_eq!(*provider.deleted.lock().unwrap(), ["tid_h1"]);
    }

    /// A copy the library held before is not deleted for its kind: one an account move brought over,
    /// and one that lapsed and was added back. Each may be the only copy of its title, so it
    /// settles, and the upgrade pass replaces it.
    #[tokio::test]
    async fn a_ruled_out_copy_the_library_held_before_is_kept() {
        for (moved, re_added, kept) in [
            (false, None, false),
            (true, None, true),
            (false, Some(OwnedStatus::Pending), true),
            (false, Some(OwnedStatus::Verified), true),
        ] {
            let case = format!("moved {moved}, added back {re_added:?}");
            let st = store();
            let (eng, _, provider) = engine_without_dolby_vision_only(&st, vec![cand("h1", true)]);
            eng.acquire(req()).await;
            let mut rec = st.get_torrent("h1".into()).await.unwrap();
            rec.re_added = re_added;
            st.put_torrent("h1".into(), rec).await.unwrap();
            if moved {
                waiting_in_a_move(&st, "h1").await;
            }
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
            let status = status_of(&st, "h1").await;
            assert_eq!(status, kept.then_some(OwnedStatus::Verified), "{case}");
            assert_eq!(provider.deleted.lock().unwrap().is_empty(), kept, "{case}");
        }
    }

    /// Rule 17 again: once it was read, the release counts by its file, so no search fetches it
    /// while the kind is ruled out, and one does as soon as "Never" is taken off.
    #[tokio::test]
    async fn it_is_not_fetched_again_until_never_is_taken_off() {
        let st = store();
        let found = vec![cand("h1", true)];
        let (eng, config, _) = engine_without_dolby_vision_only(&st, found);
        eng.acquire(req()).await;
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(status_of(&st, "h1").await, None, "deleted, nothing else");
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::NoAcceptableRelease
        );

        let mut allowed = (*config.get()).clone();
        allowed.acquisition.prefs.points.dolby_vision_only.never = false;
        config.set(allowed);
        assert_eq!(
            eng.acquire(req()).await,
            AcquireOutcome::Pending("h1".into())
        );
    }

    /// Planning decision 3 of the points plan: a release an admin picked goes through whatever kind
    /// its file turns out to be of.
    #[tokio::test]
    async fn a_pick_whose_file_is_ruled_out_passes() {
        let st = store();
        let (eng, _, provider) = engine_without_dolby_vision_only(&st, vec![cand("h1", true)]);
        eng.acquire(req()).await;
        let pick = crate::picking::PickRequest {
            scope: crate::picking::PickScope {
                title: crate::torrents::TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: 27205,
                },
                episode: None,
            },
            hash: "h1".into(),
            holds: crate::release::Holds::Film,
            passed_over: vec![],
            by: "u1".into(),
            by_name: "Admin".into(),
            at: 1,
            state: crate::picking::PickState::Fetching { since: 1 },
            fetch_retakes: 0,
            check_put_off_at: None,
        };
        st.put_pick_request(pick).await.unwrap();
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(status_of(&st, "h1").await, Some(OwnedStatus::Verified));
        assert!(provider.deleted.lock().unwrap().is_empty());
        let state = st.try_pick_requests().await.unwrap().remove(0).state;
        let passed = matches!(state, crate::picking::PickState::Passed { .. });
        assert!(passed, "{state:?}");
    }

    /// What does not delete a fetched copy for its kind: the day after the points changed, for one
    /// fetched before the change (rule 27), and having deleted the same release for it before,
    /// which would otherwise be fetched and deleted without end.
    #[tokio::test]
    async fn a_ruled_out_copy_is_kept_in_the_day_after_a_change_and_when_it_comes_back() {
        for (changed_ago, came_back, kept) in [
            (None, false, false),
            (None, true, true),
            (Some(60), false, true),
            (Some(3 * 86_400), false, false),
        ] {
            let st = store();
            let (eng, ..) = engine_without_dolby_vision_only(&st, vec![cand("h1", true)]);
            eng.acquire(req()).await;
            if let Some(ago) = changed_ago {
                // Fetched an hour before the change.
                let changed_at = now_secs() - ago;
                let mut rec = st.get_torrent("h1".into()).await.unwrap();
                rec.added_at = changed_at - 3_600;
                st.put_torrent("h1".into(), rec).await.unwrap();
                st.set_ui_setting("points_changed_at", changed_at.to_string())
                    .await
                    .unwrap();
            }
            if came_back {
                eng.dropped_for_their_kind()
                    .insert(((MediaType::Movie, 27205), "h1".into()));
            }
            eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
                .await;
            assert_eq!(
                status_of(&st, "h1").await,
                kept.then_some(OwnedStatus::Verified),
                "changed {changed_ago:?}, came back {came_back}"
            );
        }
    }

    #[tokio::test]
    async fn observe_wrong_title_reacquires_the_next_candidate_end_to_end() {
        // The self-healing round-trip: h1 fails title-validation (two strikes) → blacklist + delete +
        // re-scrape → the NEXT candidate (h2) is added as Pending. Proves the recovery promotes a
        // DIFFERENT hash (not a re-add of the just-blacklisted one) end to end.
        let st = store();
        st.put_owned(
            "h1".into(),
            TitleCopy {
                request: req(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(HashAwareProvider::default());
        let eng = engine(
            provider,
            Arc::new(MockScraper {
                candidates: vec![cand("h1", true), cand("h2", true)],
                ..Default::default()
            }),
            Arc::new(OkValidator(false)), // h1 fails title-validation
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        // Tick 1: one validation failure — not yet reaped (transient-TMDB tolerance).
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert_eq!(
            st.get_owned("h1".into()).await.unwrap().status,
            OwnedStatus::Pending
        );
        // Tick 2: second consecutive failure → reap h1 + re-acquire the next candidate.
        eng.observe(&[torrent("tid_h1", "h1", "downloaded", 100.0)])
            .await;
        assert!(st.get_owned("h1".into()).await.is_none(), "h1 reaped");
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Movie, 27205, "h1".into())
                .await,
            "h1 blacklisted"
        );
        let h2 = st
            .get_owned("h2".into())
            .await
            .expect("the next candidate (h2) must be acquired");
        assert_eq!(
            h2.status,
            OwnedStatus::Pending,
            "h2 is recorded Pending (its verdict is deferred to a later observe)"
        );
    }

    #[tokio::test]
    async fn observe_series_reaps_pack_missing_requested_episode() {
        // A downloaded series torrent that does NOT contain the requested (season, episode) must,
        // past the dead-timeout, be reaped + blacklisted as "EpisodeMissing" (a wrong/incomplete
        // pack must be replaced, not stuck forever).
        let st = store();
        let series_req = AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Show".into(),
                year: Some("2023".into()),
                media_type: MediaType::Show,
                external_id: Some("tmdb:27205".into()),
            },
        };
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request: series_req.clone(),
                origin: Origin::AddedDirectly,
                added_at: now_secs().saturating_sub(10), // older than the (0s) dead-timeout
                status: OwnedStatus::Pending,
                provides: vec![(1, 1)],
                quality: None,
            },
        )
        .await
        .unwrap();
        // The pack contains only S01E05 — the requested S01E01 is absent.
        let wrong_pack: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hp".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Show.S01E05.1080p.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/e05".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e05".into()),
            ..Default::default()
        });
        let eng = engine_dead(
            wrong_pack,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
            0,
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        assert!(
            st.get_owned("hp".into()).await.is_none(),
            "a pack missing the requested episode must be reaped past the dead-timeout"
        );
        assert!(
            st.is_blacklisted(crate::scraper::MediaKind::Series, 27205, "hp".into())
                .await,
            "the wrong-pack hash must be blacklisted"
        );
    }

    #[tokio::test]
    async fn observe_does_not_reap_episode_missing_within_dead_timeout() {
        // Same wrong-pack setup as observe_series_reaps_pack_missing_requested_episode, but the record
        // is fresh (added just now) and the engine's dead-timeout is the default 600s — so the
        // requested episode being absent is still WITHIN the window: observe must WAIT (metadata may
        // still be settling), NOT reap or blacklist. Guards the else-branch of the EpisodeMissing arm.
        let st = store();
        let series_req = AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Show".into(),
                year: Some("2023".into()),
                media_type: MediaType::Show,
                external_id: Some("tmdb:27205".into()),
            },
        };
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request: series_req.clone(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(), // fresh — well within the 600s dead-timeout
                status: OwnedStatus::Pending,
                provides: vec![(1, 1)],
                quality: None,
            },
        )
        .await
        .unwrap();
        // The pack contains only S01E05 — the requested S01E01 is absent.
        let wrong_pack: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hp".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Show.S01E05.1080p.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/e05".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e05".into()),
            ..Default::default()
        });
        // Default engine → 600s dead-timeout (NOT engine_dead(.., 0)).
        let eng = engine(
            wrong_pack,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("record must be kept while within the dead-timeout — wait, don't reap early");
        assert_eq!(
            rec.status,
            OwnedStatus::Pending,
            "the record must stay Pending (not reaped/finalised) while waiting"
        );
        assert!(
            !st.is_blacklisted(crate::scraper::MediaKind::Series, 27205, "hp".into())
                .await,
            "the hash must NOT be blacklisted while still within the dead-timeout"
        );
    }

    /// The path of Part II's file in [`trilogy`].
    const PART_TWO_FILE: &str = "/Back.to.the.Future.Part.II.1989.1080p.BluRay.REMUX.mkv";

    /// The record `acquire` writes for the set `hset` fetched for Part II (rule 6): `Pending`,
    /// added now, its files unread with `quality`.
    fn set_fetched_for_part_two(quality: Option<release::QualitySummary>) -> TorrentRecord {
        TorrentRecord::single_title(&TitleCopy {
            request: part_two_req(),
            origin: Origin::Fetched,
            added_at: now_secs(),
            status: OwnedStatus::Pending,
            provides: vec![],
            quality,
        })
    }

    /// The record of the set `hset` fetched for Part II once the scan has placed the three films
    /// of [`trilogy`], each file with `quality`, in `status` and added now.
    fn placed_set_for_part_two(
        status: OwnedStatus,
        quality: Option<release::QualitySummary>,
    ) -> TorrentRecord {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let part_two = crate::torrents::HeldTitle::from_request(&part_two_req());
        let with_quality = |f: crate::torrents::FileRecord| crate::torrents::FileRecord {
            quality: quality.clone(),
            ..f
        };
        TorrentRecord {
            status,
            added_at: now_secs(),
            ..fetched(
                &part_two,
                vec![
                    film(105, "Back to the Future", "1985"),
                    part_two.clone(),
                    film(196, "Back to the Future Part III", "1990"),
                ],
                vec![
                    with_quality(film_file(
                        "/Back.to.the.Future.1985.1080p.BluRay.REMUX.mkv",
                        30_000_000_000,
                        105,
                    )),
                    with_quality(film_file(PART_TWO_FILE, 28_000_000_000, 165)),
                    with_quality(film_file(
                        "/Back.to.the.Future.Part.III.1990.1080p.BluRay.REMUX.mkv",
                        29_000_000_000,
                        196,
                    )),
                ],
            )
        }
    }

    /// A debrid service that lists the set `hset` (its id is its hash) with `status`, holds the
    /// files of [`trilogy`], every one selected and each with a link that names its part
    /// (`https://cdn/part-2`), and those of Part II alone (`hsingle`), adds a release under its
    /// hash, and resolves a file to its link.
    fn provider_of_the_set(status: &str) -> Arc<MockProvider> {
        let set = TI {
            links: (1..=3)
                .map(|part| format!("https://cdn/part-{part}"))
                .collect(),
            ..trilogy("hset", 1)
        };
        Arc::new(MockProvider {
            torrents: vec![torrent("hset", "hset", status, 100.0)],
            torrent_info_by_id: [set, part_two_alone("hsingle")]
                .into_iter()
                .map(|info| (info.id.clone(), info))
                .collect(),
            resolve_by_link: true,
            ..Default::default()
        })
    }

    /// Rule 34: in a set fetched for Part II, `observe` checks Part II's own file, though Part I's
    /// is the largest, and probes no other.
    #[tokio::test]
    async fn observe_checks_the_listed_films_file_in_a_set_and_not_the_largest() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        let provider = provider_of_the_set("downloaded");
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            prober.clone(),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(
            *prober.urls.lock().unwrap(),
            vec!["https://cdn/part-2".to_string()]
        );
        assert_eq!(
            st.get_torrent("hset".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
    }

    /// Rule 17: Part II's slot names the set and Part II's own file, the file `observe` checked.
    #[tokio::test]
    async fn a_verified_film_in_a_set_gets_a_slot_that_names_its_own_file() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine_on(provider.clone(), vec![], &st);
        // Fetched as the last resort: the add's file list showed the set.
        eng.note_set("hset");
        eng.observe(&provider.torrents).await;
        let slot = st
            .get_selection(crate::store::movie_slot(165))
            .await
            .expect("Part II's slot");
        assert_eq!(
            (slot.hash.as_str(), slot.file_path.as_str()),
            ("hset", PART_TWO_FILE)
        );
    }

    /// Decision 5: a set a move brought over that DMM did not fetch for a title (no `fetched_for`)
    /// is checked by the largest copy of the first title it holds that is on a list: Part II's
    /// file, though Back to the Future comes first and its file is the largest. That file alone is
    /// title-checked, for Part II, and probed, and Part II's slot names it. The set still waits in
    /// the move, so it is not judged as a fetch's release is (ruling 25): a single-film release of
    /// Part II is found, and nothing is deleted or added. How it arrived and its placements stay as
    /// they were.
    #[tokio::test]
    async fn observe_checks_a_moved_torrents_copy_of_its_first_listed_title() {
        /// Matches every title and records the path and the TMDB id of each check.
        #[derive(Default)]
        struct Checked(std::sync::Mutex<Vec<(String, u64)>>);
        #[async_trait]
        impl TitleValidator for Checked {
            async fn validate(
                &self,
                file_path: &str,
                _torrent_name: &str,
                tmdb_id: u64,
                _kind: MediaKind,
                _season: Option<u32>,
                _episode: Option<u32>,
            ) -> TitleCheck {
                self.0
                    .lock()
                    .unwrap()
                    .push((file_path.to_string(), tmdb_id));
                TitleCheck::Match
            }
        }
        let st = store();
        crate::tasks::test_support::list(
            &st,
            "alex",
            crate::vfs::MediaType::Movie,
            165,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let moved = TorrentRecord {
            origin: Origin::AddedDirectly,
            fetched_for: None,
            ..placed_set_for_part_two(OwnedStatus::Pending, None)
        };
        st.put_torrent("hset".into(), moved.clone()).await.unwrap();
        waiting_in_a_move(&st, "hset").await;
        let provider = provider_of_the_set("downloaded");
        let validator = Arc::new(Checked::default());
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![single_film("hsingle")],
                ..Default::default()
            }),
            validator.clone(),
            prober.clone(),
            st.clone(),
        );

        eng.observe(&provider.torrents).await;

        assert_eq!(
            *validator.0.lock().unwrap(),
            vec![(PART_TWO_FILE.to_string(), 165)]
        );
        assert_eq!(
            *prober.urls.lock().unwrap(),
            vec!["https://cdn/part-2".to_string()]
        );
        assert_eq!(
            st.get_torrent("hset".into()).await,
            Some(TorrentRecord {
                status: OwnedStatus::Verified,
                ..moved
            })
        );
        let slot = st
            .get_selection(crate::store::movie_slot(165))
            .await
            .expect("Part II's slot");
        assert_eq!(
            (slot.hash.as_str(), slot.file_path.as_str()),
            ("hset", PART_TWO_FILE)
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(provider.added.lock().unwrap().is_empty());
    }

    /// The move's state with the release `hash` waiting, as a move to another account leaves it
    /// while the release is still being checked in the new account.
    async fn waiting_in_a_move(st: &Store, hash: &str) {
        crate::account_move::save_state(
            st,
            &crate::account_move::MoveState {
                waiting: vec![crate::account_move::MoveItem {
                    hash: hash.into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    /// Ruling 25: a set DMM fetched for Part II in the old account, which a move brought over, is
    /// never set aside as a set, though a single-film release of Part II is untried: the old
    /// account had accepted it. It is checked by Part II's file and kept, with Back to the Future,
    /// which is on a list too, and Part III.
    #[tokio::test]
    async fn a_moved_set_dmm_fetched_is_checked_and_kept_while_a_single_is_untried() {
        let st = store();
        for id in [105, 165] {
            crate::tasks::test_support::list(
                &st,
                "alex",
                crate::vfs::MediaType::Movie,
                id,
                crate::watchlist::EntryOrigin::Ui,
                1,
            )
            .await;
        }
        let moved = placed_set_for_part_two(OwnedStatus::Pending, None);
        st.put_torrent("hset".into(), moved.clone()).await.unwrap();
        waiting_in_a_move(&st, "hset").await;
        let provider = provider_of_the_set("downloaded");
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![unshown("hset"), single_film("hsingle")],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            prober.clone(),
            st.clone(),
        );

        eng.observe(&provider.torrents).await;

        assert_eq!(
            *prober.urls.lock().unwrap(),
            vec!["https://cdn/part-2".to_string()]
        );
        let kept = st.get_torrent("hset".into()).await.unwrap();
        assert_eq!(kept.status, OwnedStatus::Verified);
        assert_eq!(kept.titles, moved.titles, "the other films it holds stay");
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(provider.added.lock().unwrap().is_empty());
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 165)
            .await
            .is_empty());
    }

    /// Ruling 14 read for ruling 25: a torrent added directly was never fetched as a set, so it is
    /// never set aside as one, though a single-film release of its film is untried, and with no
    /// move stored at all, as when the move's state no longer reads.
    #[tokio::test]
    async fn a_set_added_directly_is_never_set_aside_as_a_set() {
        let st = store();
        crate::tasks::test_support::list(
            &st,
            "alex",
            crate::vfs::MediaType::Movie,
            165,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let added = TorrentRecord {
            origin: Origin::AddedDirectly,
            fetched_for: None,
            ..placed_set_for_part_two(OwnedStatus::Pending, None)
        };
        st.put_torrent("hset".into(), added).await.unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![unshown("hset"), single_film("hsingle")],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );

        eng.observe(&provider.torrents).await;

        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(provider.added.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hset".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
    }

    /// Ruling 25: when the write that names a moved torrent's files as the new account lists them
    /// fails, `observe` leaves the torrent for the next tick and checks and settles nothing, so it is
    /// never settled under the old paths; the next tick names the files and settles it.
    #[tokio::test]
    async fn a_failed_renaming_leaves_a_moved_torrent_for_the_next_tick() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        crate::tasks::test_support::list(
            &st,
            "alex",
            crate::vfs::MediaType::Movie,
            165,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        // As the other debrid service listed the set: under the torrent's own folder.
        let mut moved = TorrentRecord {
            origin: Origin::AddedDirectly,
            fetched_for: None,
            ..placed_set_for_part_two(OwnedStatus::Pending, None)
        };
        if let Files::Read(files) = &mut moved.files {
            for file in files {
                file.path = format!("Trilogy{}", file.path);
            }
        }
        st.put_torrent("hset".into(), moved).await.unwrap();
        waiting_in_a_move(&st, "hset").await;
        let provider = provider_of_the_set("downloaded");
        let first_tick = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            first_tick.clone(),
            st.clone(),
        );
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        switch.arm_after(0, per_commit);

        eng.observe(&provider.torrents).await;

        switch.disarm();
        assert!(
            first_tick.urls.lock().unwrap().is_empty(),
            "nothing is checked in the tick whose renaming failed"
        );
        let reopened = switch.reopen();
        let left = reopened.get_torrent("hset".into()).await.unwrap();
        assert_eq!(left.status, OwnedStatus::Pending);
        let next_tick = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            next_tick.clone(),
            reopened.clone(),
        );

        eng.observe(&provider.torrents).await;

        let settled = reopened.get_torrent("hset".into()).await.unwrap();
        assert_eq!(settled.status, OwnedStatus::Verified);
        assert_eq!(settled.film_copy(165).unwrap().path, PART_TWO_FILE);
        assert_eq!(
            *next_tick.urls.lock().unwrap(),
            vec!["https://cdn/part-2".to_string()]
        );
    }

    /// Rule 36: a moved torrent whose record names its files as the new account lists them, but
    /// whose kept file is still stored under its old path, as when the first write went in and the
    /// second did not, is not settled before the kept file is renamed: settled, it would lose the
    /// decision to keep the file.
    #[tokio::test]
    async fn a_moved_torrent_waits_until_its_kept_file_is_named_as_listed() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        crate::tasks::test_support::list(
            &st,
            "alex",
            crate::vfs::MediaType::Movie,
            165,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let moved = TorrentRecord {
            origin: Origin::AddedDirectly,
            fetched_for: None,
            ..placed_set_for_part_two(OwnedStatus::Pending, None)
        };
        st.put_torrent("hset".into(), moved).await.unwrap();
        let kept = crate::languages::Keep {
            by: "a1".into(),
            by_name: "Alex".into(),
            at: 1,
            bytes: 28_000_000_000,
            ended_for: vec![],
            slots: Vec::new(),
        };
        // As the other debrid service listed the set: under the torrent's own folder.
        st.keep_files(
            "hset".into(),
            vec![(format!("Trilogy{PART_TWO_FILE}"), kept.clone())],
        )
        .await
        .unwrap();
        waiting_in_a_move(&st, "hset").await;
        let provider = provider_of_the_set("downloaded");
        let first_tick = Arc::new(RecordingProber::default());
        let observed = |st: &Store, prober: Arc<RecordingProber>| {
            let eng = engine(
                provider.clone(),
                Arc::new(MockScraper::default()),
                Arc::new(OkValidator(true)),
                prober,
                st.clone(),
            );
            let torrents = provider.torrents.clone();
            async move { eng.observe(&torrents).await }
        };
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        switch.arm_after(0, per_commit);

        observed(&st, first_tick.clone()).await;

        switch.disarm();
        assert!(
            first_tick.urls.lock().unwrap().is_empty(),
            "nothing is checked in the tick whose renaming failed"
        );
        let reopened = switch.reopen();
        assert_eq!(
            reopened.get_torrent("hset".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );

        // Rule 11: readings that cannot be read hold no torrent back.
        reopened.make_json_table_unreadable("file_languages");
        observed(&reopened, Arc::default()).await;

        assert_eq!(
            reopened.get_torrent("hset".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
        assert_eq!(
            reopened.try_all_keeps().await.unwrap()["hset"],
            HashMap::from([(PART_TWO_FILE.to_string(), Some(kept))])
        );
    }

    /// Ruling 25 leaves a fetch in the new account alone: a set fetched there for Part II after a
    /// move, which the move does not wait for, is judged as before. While a single-film release is
    /// untried it is deleted again, not blacklisted, and Part II is fetched again.
    #[tokio::test]
    async fn a_fresh_fetch_of_a_set_after_a_move_is_judged_as_before() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        waiting_in_a_move(&st, "hother").await;
        let provider = provider_of_the_set("downloaded");
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![unshown("hset"), single_film("hsingle")],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );

        eng.observe(&provider.torrents).await;

        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(st.get_torrent("hset".into()).await, None);
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 165)
            .await
            .is_empty());
        assert_eq!(*provider.added.lock().unwrap(), vec!["hsingle".to_string()]);
    }

    // ── rule 16: a corrected copy is checked by its correction ────────────────────────────────

    /// Spectre, the film the corrected copies below are.
    const SPECTRE: u64 = 206647;
    /// Skyfall, the film their file's name gives.
    const SKYFALL: u64 = 37724;
    const SKYFALL_FILE: &str = "Skyfall.2012.1080p.BluRay.x264.mkv";
    const SKYFALL_BYTES: u64 = 9_000_000_000;

    fn spectre() -> crate::torrents::HeldTitle {
        crate::torrents::fixtures::film(SPECTRE, "Spectre", "2015")
    }

    /// A title check that never matches, counting the times it is asked.
    #[derive(Default)]
    struct NeverMatches(std::sync::atomic::AtomicU32);
    #[async_trait]
    impl TitleValidator for NeverMatches {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            TitleCheck::Mismatch
        }
    }
    impl NeverMatches {
        fn asked(&self) -> u32 {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// The correction of [`SKYFALL_FILE`], which DMM showed as Skyfall, to Spectre.
    fn skyfall_corrected_to_spectre() -> crate::corrections::Correction {
        crate::corrections::Correction {
            title: Some(spectre()),
            was_title: Some(crate::torrents::fixtures::film(SKYFALL, "Skyfall", "2012")),
            ..crate::corrections::fixtures::correction(
                SKYFALL_FILE,
                SKYFALL_BYTES,
                crate::torrents::Placement::Film { tmdb_id: SKYFALL },
                crate::torrents::Placement::Film { tmdb_id: SPECTRE },
            )
        }
    }

    /// The torrent `tid_<hash>` of `hash`, downloaded, as the debrid service lists it, holding
    /// `files` (path, bytes), each selected; it is added as that torrent too.
    fn listing_of_copy(hash: &str, files: &[(&str, u64)]) -> Arc<MockProvider> {
        Arc::new(copy_at_the_service(hash, files, true))
    }

    /// [`listing_of_copy`]'s provider, whose account lists the torrent when `listed`.
    fn copy_at_the_service(hash: &str, files: &[(&str, u64)], listed: bool) -> MockProvider {
        let id = format!("tid_{hash}");
        MockProvider {
            torrents: if listed {
                vec![torrent(&id, hash, "downloaded", 100.0)]
            } else {
                vec![]
            },
            add_magnet: Some(AddMagnetResponse {
                id: id.clone(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id,
                hash: hash.into(),
                status: "downloaded".into(),
                files: (1u32..)
                    .zip(files)
                    .map(|(id, (path, bytes))| TorrentFile {
                        id,
                        path: (*path).into(),
                        bytes: *bytes,
                        selected: 1,
                    })
                    .collect(),
                links: files
                    .iter()
                    .map(|(p, _)| format!("https://cdn/{p}"))
                    .collect(),
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        }
    }

    /// Spectre's copy `hcor`, its one file named for Skyfall and corrected to Spectre, `Pending`
    /// as `record` has it, with the corrections in `corrections`, checked by two ticks of
    /// `observe` whose title check never matches. Returns the provider, the title check and the
    /// prober.
    async fn corrected_copy_checked(
        st: &Store,
        record: TorrentRecord,
        corrections: Vec<crate::corrections::Correction>,
        prober: Arc<dyn Prober>,
    ) -> (Arc<MockProvider>, Arc<NeverMatches>) {
        st.put_torrent("hcor".into(), record).await.unwrap();
        st.put_corrections("hcor".into(), corrections)
            .await
            .unwrap();
        let provider = listing_of_copy("hcor", &[(SKYFALL_FILE, SKYFALL_BYTES)]);
        let validator = Arc::new(NeverMatches::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            prober,
            st.clone(),
        );
        for _ in 0..2 {
            eng.observe(&provider.torrents).await;
        }
        (provider, validator)
    }

    /// Spectre's copy added directly, its file read and placed on Spectre as its correction says,
    /// `Pending` again and added now, with Spectre on a list.
    async fn spectre_added_directly_pending(st: &Store) -> TorrentRecord {
        crate::tasks::test_support::list(
            st,
            "alex",
            crate::vfs::MediaType::Movie,
            SPECTRE,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        TorrentRecord {
            status: OwnedStatus::Pending,
            added_at: now_secs(),
            ..crate::torrents::fixtures::added_directly(
                vec![spectre()],
                vec![crate::torrents::fixtures::film_file(
                    SKYFALL_FILE,
                    SKYFALL_BYTES,
                    SPECTRE,
                )],
            )
        }
    }

    /// What every corrected copy that passes its check shows: the title check was not asked, the
    /// probe was, the copy is settled, nothing was deleted, and neither film's blacklist holds it.
    async fn settled_by_its_correction(
        st: &Store,
        provider: &MockProvider,
        validator: &NeverMatches,
        prober: &RecordingProber,
    ) {
        assert_eq!(validator.asked(), 0, "the title check reads the correction");
        assert_eq!(prober.urls.lock().unwrap().len(), 1, "the probe runs");
        assert_eq!(
            st.get_torrent("hcor".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        for film in [SPECTRE, SKYFALL] {
            assert!(st
                .blacklisted_hashes_for(MediaKind::Movie, film)
                .await
                .is_empty());
        }
    }

    /// Rule 16: a corrected copy added directly that a move brought over is checked by its
    /// correction and not by its file's name, which gives Skyfall; its probe still runs. Before
    /// the correction was read here, the check deleted it as the wrong title.
    #[tokio::test]
    async fn a_corrected_copy_brought_by_a_move_is_checked_by_its_correction() {
        let st = store();
        let record = spectre_added_directly_pending(&st).await;
        waiting_in_a_move(&st, "hcor").await;
        let prober = Arc::new(RecordingProber::default());
        let (provider, validator) = corrected_copy_checked(
            &st,
            record,
            vec![skyfall_corrected_to_spectre()],
            prober.clone(),
        )
        .await;
        settled_by_its_correction(&st, &provider, &validator, &prober).await;
    }

    /// Rule 16: so is a corrected copy added directly that lapsed while it was being checked, and
    /// that a fetch added back.
    #[tokio::test]
    async fn a_lapsed_corrected_copy_that_was_pending_is_checked_by_its_correction() {
        let st = store();
        let record = TorrentRecord {
            re_added: Some(OwnedStatus::Pending),
            ..spectre_added_directly_pending(&st).await
        };
        let prober = Arc::new(RecordingProber::default());
        let (provider, validator) = corrected_copy_checked(
            &st,
            record,
            vec![skyfall_corrected_to_spectre()],
            prober.clone(),
        )
        .await;
        settled_by_its_correction(&st, &provider, &validator, &prober).await;
    }

    /// Spectre's copy DMM fetched for Spectre, its file named for Skyfall and placed on Spectre,
    /// still being checked.
    fn spectre_fetched_pending() -> TorrentRecord {
        TorrentRecord {
            status: OwnedStatus::Pending,
            added_at: now_secs(),
            ..crate::torrents::fixtures::fetched(
                &spectre(),
                vec![spectre()],
                vec![crate::torrents::fixtures::film_file(
                    SKYFALL_FILE,
                    SKYFALL_BYTES,
                    SPECTRE,
                )],
            )
        }
    }

    /// Rule 16: a copy fetched for Spectre whose file is named for Skyfall and corrected to
    /// Spectre passes the title check, and Spectre's slot names that file.
    #[tokio::test]
    async fn a_corrected_copy_fetched_for_what_it_is_passes_the_title_check() {
        let st = store();
        let prober = Arc::new(RecordingProber::default());
        let (provider, validator) = corrected_copy_checked(
            &st,
            spectre_fetched_pending(),
            vec![skyfall_corrected_to_spectre()],
            prober.clone(),
        )
        .await;
        settled_by_its_correction(&st, &provider, &validator, &prober).await;
        let slot = st
            .get_selection(crate::store::movie_slot(SPECTRE))
            .await
            .expect("Spectre's slot");
        assert_eq!(
            (slot.hash.as_str(), slot.file_path.as_str()),
            ("hcor", SKYFALL_FILE)
        );
    }

    /// Rule 16: the probe of a corrected copy still runs, and a copy it rejects is rejected as any
    /// copy is.
    #[tokio::test]
    async fn a_corrected_copy_that_fails_its_probe_is_still_rejected() {
        let st = store();
        let prober = Arc::new(CannedProber(Ok(vec![Track {
            kind: crate::probe::TrackKind::Audio,
            language: Some("fra".into()),
            assumed: false,
            ..Default::default()
        }])));
        let (provider, validator) = corrected_copy_checked(
            &st,
            spectre_fetched_pending(),
            vec![skyfall_corrected_to_spectre()],
            prober,
        )
        .await;
        assert_eq!(validator.asked(), 0, "the title check reads the correction");
        assert_eq!(st.get_torrent("hcor".into()).await, None);
        assert_eq!(
            *provider.deleted.lock().unwrap(),
            vec!["tid_hcor".to_string()]
        );
        assert!(
            st.is_blacklisted(MediaKind::Movie, SPECTRE, "hcor".into())
                .await
        );
    }

    /// A provider that, while it adds a release, has an admin correct the copy's one file from
    /// Skyfall to Spectre: the copy becomes one added directly holding Spectre, and its
    /// corrections row says so, as `Store::apply_correction` writes them.
    struct CorrectedDuringTheAdd {
        inner: MockProvider,
        store: Store,
    }
    impl std::fmt::Debug for CorrectedDuringTheAdd {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("CorrectedDuringTheAdd")
                .finish_non_exhaustive()
        }
    }
    #[async_trait]
    impl DebridProvider for CorrectedDuringTheAdd {
        fn name(&self) -> &'static str {
            "corrected-during-the-add"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            let lapsed = self.store.get_torrent("hcor".into()).await.unwrap();
            let corrected =
                TorrentRecord {
                    origin: Origin::AddedDirectly,
                    fetched_for: None,
                    titles: vec![spectre()],
                    files: crate::torrents::Files::Read(vec![
                        crate::torrents::fixtures::film_file(SKYFALL_FILE, SKYFALL_BYTES, SPECTRE),
                    ]),
                    ..lapsed
                };
            self.store
                .put_torrent("hcor".into(), corrected)
                .await
                .unwrap();
            self.store
                .put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
                .await
                .unwrap();
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(t).await
        }
        async fn resolve_url(
            &self,
            l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(l).await
        }
        async fn invalidate(&self, l: &crate::provider::FileLocator) {
            self.inner.invalidate(l).await
        }
    }

    /// A probe during which an admin corrects copy `hcor`'s one file from Skyfall to Spectre, as
    /// [`CorrectedDuringTheAdd`] does during an add.
    struct CorrectedDuringTheProbe {
        store: Store,
    }
    #[async_trait]
    impl Prober for CorrectedDuringTheProbe {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            let checked = self.store.get_torrent("hcor".into()).await.unwrap();
            let corrected =
                TorrentRecord {
                    origin: Origin::AddedDirectly,
                    fetched_for: None,
                    titles: vec![spectre()],
                    files: crate::torrents::Files::Read(vec![
                        crate::torrents::fixtures::film_file(SKYFALL_FILE, SKYFALL_BYTES, SPECTRE),
                    ]),
                    ..checked
                };
            self.store
                .put_torrent("hcor".into(), corrected)
                .await
                .unwrap();
            self.store
                .put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
                .await
                .unwrap();
            Ok(Probed::default())
        }
    }

    /// A lapsed copy DMM fetched for Skyfall, added back and being checked for Skyfall, whose file
    /// an admin corrects to Spectre while it is probed, is not settled through Skyfall: Skyfall's
    /// slot is not written onto a release that no longer holds Skyfall.
    #[tokio::test]
    async fn a_copy_corrected_away_from_its_title_during_the_probe_takes_no_slot_of_it() {
        let st = store();
        let skyfall = crate::torrents::fixtures::film(SKYFALL, "Skyfall", "2012");
        st.put_torrent(
            "hcor".into(),
            TorrentRecord {
                status: OwnedStatus::Pending,
                re_added: Some(OwnedStatus::Verified),
                added_at: now_secs(),
                ..crate::torrents::fixtures::fetched(
                    &skyfall,
                    vec![skyfall.clone()],
                    vec![crate::torrents::fixtures::film_file(
                        SKYFALL_FILE,
                        SKYFALL_BYTES,
                        SKYFALL,
                    )],
                )
            },
        )
        .await
        .unwrap();
        let provider = listing_of_copy("hcor", &[(SKYFALL_FILE, SKYFALL_BYTES)]);
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CorrectedDuringTheProbe { store: st.clone() }),
            st.clone(),
        );

        eng.observe(&provider.torrents).await;

        assert_eq!(
            st.get_selection(crate::store::movie_slot(SKYFALL)).await,
            None
        );
        let stays = st.get_torrent("hcor".into()).await.expect("the copy stays");
        assert_eq!(
            (stays.origin, stays.titles),
            (Origin::AddedDirectly, vec![spectre()])
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// A lapsed copy DMM fetched for Skyfall is fetched again, and while the debrid service adds it
    /// an admin corrects its one file to Spectre. The re-add writes the copy as the correction
    /// left it, `Pending` again, and `observe` then settles it as the copy of Spectre it is: it
    /// never writes the lapsed record back over the correction, so the copy is never checked for
    /// Skyfall and deleted as missing it.
    #[tokio::test]
    async fn a_correction_made_while_a_lapsed_copy_is_added_back_stands() {
        let st = store();
        let skyfall = crate::torrents::fixtures::film(SKYFALL, "Skyfall", "2012");
        st.put_torrent(
            "hcor".into(),
            crate::torrents::fixtures::fetched(
                &skyfall,
                vec![skyfall.clone()],
                vec![crate::torrents::fixtures::film_file(
                    SKYFALL_FILE,
                    SKYFALL_BYTES,
                    SKYFALL,
                )],
            ),
        )
        .await
        .unwrap();
        let unlisted = copy_at_the_service("hcor", &[(SKYFALL_FILE, SKYFALL_BYTES)], false);
        let provider = Arc::new(CorrectedDuringTheAdd {
            inner: unlisted,
            store: st.clone(),
        });
        let validator = Arc::new(NeverMatches::default());
        let eng = engine_dead(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("hcor", true)],
                ..Default::default()
            }),
            validator,
            Arc::new(RecordingProber::default()),
            st.clone(),
            0,
        );
        let for_skyfall = AcquireRequest {
            tmdb_id: SKYFALL,
            ..req()
        };

        assert_eq!(
            eng.acquire(for_skyfall).await,
            AcquireOutcome::Pending("hcor".into())
        );
        // The time a copy may take to come in passes.
        st.update_torrent("hcor".into(), |rec| {
            rec.added_at -= 60;
            true
        })
        .await
        .unwrap();
        let listed = vec![torrent("tid_hcor", "hcor", "downloaded", 100.0)];
        for _ in 0..2 {
            eng.observe(&listed).await;
        }

        assert!(provider.inner.deleted.lock().unwrap().is_empty());
        let settled = st.get_torrent("hcor".into()).await.expect("the copy stays");
        assert_eq!(
            (settled.origin, settled.titles, settled.status),
            (
                Origin::AddedDirectly,
                vec![spectre()],
                OwnedStatus::Verified
            )
        );
    }

    /// Rule 16 for an episode: a copy fetched for S01E02 of a show whose only file is named
    /// S01E05 and corrected to S01E02 is not missing the episode, though the time it may take to
    /// come in is long past. Its file serves S01E02 and not S01E05.
    #[tokio::test]
    async fn a_corrected_episode_is_not_missing() {
        const SHOW: u64 = 1399;
        const FILE: &str = "Show.S01E05.1080p.mkv";
        let st = store();
        let show = crate::torrents::fixtures::show(SHOW, "Show", "2011");
        let record = TorrentRecord {
            status: OwnedStatus::Pending,
            added_at: 1,
            fetched_for: Some(crate::torrents::FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: SHOW,
                season: Some(1),
                episode: Some(2),
            }),
            ..crate::torrents::fixtures::fetched(
                &show,
                vec![show.clone()],
                vec![crate::torrents::fixtures::episode_file(
                    FILE,
                    2_000_000_000,
                    SHOW,
                    &[(1, 2)],
                )],
            )
        };
        st.put_torrent("hep".into(), record).await.unwrap();
        st.put_corrections(
            "hep".into(),
            vec![crate::corrections::fixtures::correction(
                FILE,
                2_000_000_000,
                crate::torrents::Placement::Episodes {
                    tmdb_id: SHOW,
                    episodes: vec![(1, 5)],
                },
                crate::torrents::Placement::Episodes {
                    tmdb_id: SHOW,
                    episodes: vec![(1, 2)],
                },
            )],
        )
        .await
        .unwrap();
        let provider = listing_of_copy("hep", &[(FILE, 2_000_000_000)]);
        let validator = Arc::new(NeverMatches::default());
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            prober.clone(),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(validator.asked(), 0);
        assert_eq!(prober.urls.lock().unwrap().len(), 1);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hep".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(SHOW, 1, 2))
                .await
                .map(|e| (e.hash, e.file_path)),
            Some(("hep".to_string(), FILE.to_string()))
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(SHOW, 1, 5))
                .await,
            None
        );
    }

    /// Two feature-length files, Skyfall's (corrected to Spectre) and Casino Royale's, as a
    /// release of several films lists them.
    const TWO_FILMS: [(&str, u64); 2] = [
        (SKYFALL_FILE, SKYFALL_BYTES),
        ("Casino.Royale.2006.1080p.mkv", 8_000_000_000),
    ];

    /// Decision 8: a release with a correction is never set aside as a set by the names of its
    /// files. Fetched for Spectre, though no file's name gives Spectre, it is checked by the
    /// correction and kept.
    #[tokio::test]
    async fn a_corrected_copy_is_not_deleted_as_a_set_in_observe() {
        let st = store();
        st.put_torrent("hcor".into(), spectre_fetched_pending())
            .await
            .unwrap();
        st.put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
            .await
            .unwrap();
        let provider = listing_of_copy("hcor", &TWO_FILMS);
        let validator = Arc::new(NeverMatches::default());
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            prober.clone(),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        settled_by_its_correction(&st, &provider, &validator, &prober).await;
        assert!(provider.added.lock().unwrap().is_empty());
    }

    /// Decision 8 at the add: a fetch for Spectre adds the corrected release and keeps it, though
    /// its file list holds two films and neither file's name gives Spectre.
    #[tokio::test]
    async fn a_corrected_copy_is_not_deleted_as_a_set_at_the_add() {
        let st = store();
        st.put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
            .await
            .unwrap();
        let provider = Arc::new(copy_at_the_service("hcor", &TWO_FILMS, false));
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("hcor", true)],
                ..Default::default()
            }),
            Arc::new(NeverMatches::default()),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(spectre_req()).await,
            AcquireOutcome::Pending("hcor".into())
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hcor".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );
    }

    /// A fetch's request for Spectre.
    fn spectre_req() -> AcquireRequest {
        let title = spectre();
        AcquireRequest {
            imdb_id: title.imdb_id.clone(),
            tmdb_id: SPECTRE,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: title.original_language.clone(),
            spoken_languages: Some(vec![]),
            metadata: title.metadata(),
        }
    }

    /// `hcor` as the debrid service lists it, downloaded, holding `files` (path, bytes,
    /// selected), with ids from 1.
    fn corrected_copy_info(files: &[(&str, u64, u32)]) -> TI {
        TI {
            id: "tid_hcor".into(),
            hash: "hcor".into(),
            status: "downloaded".into(),
            files: (1u32..)
                .zip(files)
                .map(|(id, (path, bytes, selected))| TorrentFile {
                    id,
                    path: (*path).into(),
                    bytes: *bytes,
                    selected: *selected,
                })
                .collect(),
            links: files
                .iter()
                .map(|(p, _, _)| format!("https://cdn/{p}"))
                .collect(),
            ..Default::default()
        }
    }

    /// Rule 16 at the add: on Real-Debrid, which holds only what is selected, a fetch for Spectre
    /// of a release of two films selects the file a correction places on Spectre, and that file
    /// alone, though no file's name gives Spectre.
    #[tokio::test]
    async fn the_add_selects_the_file_a_correction_places_on_the_film() {
        let st = store();
        st.put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new(
            "real-debrid",
            corrected_copy_info(&[
                (SKYFALL_FILE, SKYFALL_BYTES, 0),
                ("Casino.Royale.2006.1080p.mkv", 8_000_000_000, 0),
            ]),
        ));
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![cand("hcor", true)],
                ..Default::default()
            }),
            Arc::new(NeverMatches::default()),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        assert_eq!(
            eng.acquire(spectre_req()).await,
            AcquireOutcome::Pending("hcor".into())
        );
        assert_eq!(*provider.selections.lock().unwrap(), vec!["1".to_string()]);
        assert_eq!(provider.held(), vec![1]);
    }

    /// Rule 16 for a corrected file the debrid service lists but does not hold selected:
    /// `observe` selects it and waits a tick, and never judges the copy by a file's name
    /// meanwhile, so it is never rejected as the wrong title.
    #[tokio::test]
    async fn a_corrected_file_not_selected_is_selected_and_not_judged_by_a_name() {
        let st = store();
        st.put_torrent("hcor".into(), spectre_fetched_pending())
            .await
            .unwrap();
        st.put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new(
            "real-debrid",
            corrected_copy_info(&[
                (SKYFALL_FILE, SKYFALL_BYTES, 0),
                ("Featurette.mkv", 300_000_000, 1),
            ]),
        ));
        let validator = Arc::new(NeverMatches::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        let listing = vec![torrent("tid_hcor", "hcor", "downloaded", 100.0)];
        for _ in 0..2 {
            eng.observe(&listing).await;
        }
        assert_eq!(validator.asked(), 0, "no name was judged");
        assert_eq!(*provider.selections.lock().unwrap(), vec!["1".to_string()]);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(st.get_torrent("hcor".into()).await.is_some());
        assert!(
            !st.is_blacklisted(MediaKind::Movie, SPECTRE, "hcor".into())
                .await
        );
    }

    /// The line `observe` logs when it selects a corrected file names the release by eight
    /// characters of its hash, never the whole hash.
    #[tokio::test]
    async fn selecting_a_corrected_file_logs_eight_characters_of_the_hash() {
        const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
        let st = store();
        st.put_torrent(HASH.into(), spectre_fetched_pending())
            .await
            .unwrap();
        st.put_corrections(HASH.into(), vec![skyfall_corrected_to_spectre()])
            .await
            .unwrap();
        let provider = Arc::new(OneTorrent::new(
            "real-debrid",
            TI {
                hash: HASH.into(),
                ..corrected_copy_info(&[
                    (SKYFALL_FILE, SKYFALL_BYTES, 0),
                    ("Featurette.mkv", 300_000_000, 1),
                ])
            },
        ));
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(NeverMatches::default()),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        let listing = vec![torrent("tid_hcor", HASH, "downloaded", 100.0)];
        let (_, logs) =
            crate::test_log::capture_async(tracing::Level::DEBUG, eng.observe(&listing)).await;
        assert!(
            logs.contains("observe: hash 01234567 its corrected file is not selected"),
            "{logs}"
        );
        assert!(!logs.contains(HASH), "{logs}");
    }

    /// Rule 16 in the check by name: a release fetched for Spectre that holds two files named for
    /// Spectre, the larger of which a person corrected to Skyfall, lapsed and was added back. It is
    /// checked on the smaller file, and Spectre's slot names that file and not the one the person
    /// said is Skyfall.
    #[tokio::test]
    async fn a_file_corrected_to_another_film_is_not_checked_by_its_name() {
        const LARGER: &str = "Spectre.2015.2160p.UHD.BluRay.mkv";
        const LARGER_BYTES: u64 = 20_000_000_000;
        const SMALLER: &str = "Spectre.2015.1080p.BluRay.mkv";
        const SMALLER_BYTES: u64 = 9_000_000_000;
        let st = store();
        let skyfall = crate::torrents::fixtures::film(SKYFALL, "Skyfall", "2012");
        let record = TorrentRecord {
            status: OwnedStatus::Pending,
            added_at: now_secs(),
            re_added: Some(OwnedStatus::Pending),
            ..crate::torrents::fixtures::fetched(
                &spectre(),
                vec![spectre(), skyfall.clone()],
                vec![
                    crate::torrents::fixtures::film_file(LARGER, LARGER_BYTES, SKYFALL),
                    crate::torrents::fixtures::film_file(SMALLER, SMALLER_BYTES, SPECTRE),
                ],
            )
        };
        st.put_torrent("hcor".into(), record).await.unwrap();
        st.put_corrections(
            "hcor".into(),
            vec![crate::corrections::Correction {
                title: Some(skyfall),
                was_title: Some(spectre()),
                ..crate::corrections::fixtures::correction(
                    LARGER,
                    LARGER_BYTES,
                    crate::torrents::Placement::Film { tmdb_id: SPECTRE },
                    crate::torrents::Placement::Film { tmdb_id: SKYFALL },
                )
            }],
        )
        .await
        .unwrap();
        let provider = listing_of_copy("hcor", &[(LARGER, LARGER_BYTES), (SMALLER, SMALLER_BYTES)]);
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(
            st.get_torrent("hcor".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
        assert_eq!(
            st.get_selection(crate::store::movie_slot(SPECTRE))
                .await
                .map(|s| (s.hash, s.file_path)),
            Some(("hcor".to_string(), SMALLER.to_string()))
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// Decision 7 in `observe`: when the corrections table cannot be read, a copy still being
    /// checked waits for the next tick: nothing of it is checked, probed or deleted.
    #[tokio::test]
    async fn a_copy_being_checked_waits_while_the_corrections_cannot_be_read() {
        let st = store();
        st.put_torrent("hcor".into(), spectre_fetched_pending())
            .await
            .unwrap();
        st.make_corrections_table_unreadable();
        let provider = listing_of_copy("hcor", &[(SKYFALL_FILE, SKYFALL_BYTES)]);
        let validator = Arc::new(NeverMatches::default());
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            prober.clone(),
            st.clone(),
        );
        for _ in 0..2 {
            eng.observe(&provider.torrents).await;
        }
        assert_eq!(validator.asked(), 0);
        assert!(prober.urls.lock().unwrap().is_empty());
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hcor".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );
    }

    /// Ruling 9 in `observe`: a copy still being checked whose release's corrections row does
    /// not decode is left as it is, `Pending`: nothing of it is checked by its name, and nothing
    /// is deleted or blacklisted. Another copy is checked by its correction and settled in the
    /// same runs.
    #[tokio::test]
    async fn a_copy_whose_corrections_row_does_not_decode_is_left_as_it_is() {
        let st = store();
        for hash in ["hbroken", "hcor"] {
            st.put_torrent(hash.into(), spectre_fetched_pending())
                .await
                .unwrap();
        }
        st.put_corrections("hcor".into(), vec![skyfall_corrected_to_spectre()])
            .await
            .unwrap();
        st.put_raw_row("corrections", "hbroken", b"not a correction");
        let files = [(SKYFALL_FILE, SKYFALL_BYTES)];
        let broken = copy_at_the_service("hbroken", &files, true);
        let corrected = copy_at_the_service("hcor", &files, true);
        let provider = Arc::new(MockProvider {
            torrents: [broken.torrents.clone(), corrected.torrents.clone()].concat(),
            torrent_info_by_id: [broken.torrent_info, corrected.torrent_info.clone()]
                .into_iter()
                .flatten()
                .map(|info| (info.id.clone(), info))
                .collect(),
            ..corrected
        });
        let validator = Arc::new(NeverMatches::default());
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            prober.clone(),
            st.clone(),
        );
        for _ in 0..2 {
            eng.observe(&provider.torrents).await;
        }
        assert_eq!(validator.asked(), 0, "no name was checked");
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(
            !st.is_blacklisted(MediaKind::Movie, SPECTRE, "hbroken".into())
                .await
        );
        assert_eq!(
            st.get_torrent("hbroken".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );
        assert_eq!(
            st.get_torrent("hcor".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
    }

    /// Rule 16 for the record rule 17 leaves: a copy DMM fetched for Skyfall, corrected to
    /// Spectre and so now added directly with nothing it was fetched for, which a move brought
    /// over, is checked by its correction and kept. Nothing is fetched or blacklisted for either
    /// film.
    #[tokio::test]
    async fn a_fetched_copy_whose_wanted_title_a_correction_took_away_is_not_rejected() {
        let st = store();
        let record = spectre_added_directly_pending(&st).await;
        waiting_in_a_move(&st, "hcor").await;
        let fetched_for_skyfall = crate::corrections::Correction {
            origin: Origin::Fetched,
            fetched_for: Some(crate::torrents::FetchedFor {
                kind: MediaKind::Movie,
                tmdb_id: SKYFALL,
                season: None,
                episode: None,
            }),
            ..skyfall_corrected_to_spectre()
        };
        let prober = Arc::new(RecordingProber::default());
        let (provider, validator) = corrected_copy_checked(
            &st,
            record.clone(),
            vec![fetched_for_skyfall],
            prober.clone(),
        )
        .await;
        settled_by_its_correction(&st, &provider, &validator, &prober).await;
        assert!(provider.added.lock().unwrap().is_empty());
        let kept = st.get_torrent("hcor".into()).await.unwrap();
        assert_eq!(
            (kept.origin, kept.fetched_for, kept.titles),
            (Origin::AddedDirectly, None, record.titles)
        );
    }

    /// A pack added directly that a move brought over with its files unread names no episode it
    /// was fetched for (ruling 14), and `observe` checks it as before, by the file of an episode:
    /// the first one its record knows it holds, else the first one the new account's listing
    /// names. One whose listing names no episode is settled unchecked (rule 45).
    #[tokio::test]
    async fn observe_checks_a_moved_unread_pack_by_its_first_episode() {
        /// The path, season and episode of a title check.
        type Check = (String, Option<u32>, Option<u32>);
        /// Matches every title and records each check.
        #[derive(Default)]
        struct Checked(std::sync::Mutex<Vec<Check>>);
        #[async_trait]
        impl TitleValidator for Checked {
            async fn validate(
                &self,
                file_path: &str,
                _torrent_name: &str,
                _tmdb_id: u64,
                _kind: MediaKind,
                season: Option<u32>,
                episode: Option<u32>,
            ) -> TitleCheck {
                self.0
                    .lock()
                    .unwrap()
                    .push((file_path.to_string(), season, episode));
                TitleCheck::Match
            }
        }
        let st = store();
        let pack_request = AcquireRequest {
            season: None,
            episode: None,
            ..series_req_for(1)
        };
        let listing = |hash: &str, paths: &[&str]| TI {
            id: hash.into(),
            hash: hash.into(),
            filename: "Show.S01".into(),
            status: "downloaded".into(),
            files: (1u32..)
                .zip(paths)
                .map(|(id, path)| video(id, path, 900_000_000, 1))
                .collect(),
            ..Default::default()
        };
        let mut infos = HashMap::new();
        for (hash, known, paths) in [
            (
                "hknown",
                vec![(1, 2), (1, 3)],
                vec!["/Show.S01E02.mkv", "/Show.S01E03.mkv"],
            ),
            (
                "hnamed",
                vec![],
                vec!["/Show.S01E01.mkv", "/Show.S01E02.mkv"],
            ),
            ("hnone", vec![], vec!["/Show/Pilot.mkv", "/Show/Finale.mkv"]),
        ] {
            st.put_owned(
                hash.into(),
                TitleCopy {
                    request: pack_request.clone(),
                    origin: Origin::AddedDirectly,
                    added_at: now_secs(),
                    status: OwnedStatus::Pending,
                    provides: known,
                    quality: None,
                },
            )
            .await
            .unwrap();
            infos.insert(hash.to_string(), listing(hash, &paths));
        }
        let provider = Arc::new(MockProvider {
            torrents: ["hknown", "hnamed", "hnone"]
                .iter()
                .map(|h| torrent(h, h, "downloaded", 100.0))
                .collect(),
            torrent_info_by_id: infos,
            resolved_url: Some("https://cdn/episode".into()),
            ..Default::default()
        });
        let validator = Arc::new(Checked::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );

        eng.observe(&provider.torrents).await;

        assert_eq!(
            *validator.0.lock().unwrap(),
            vec![
                ("/Show.S01E02.mkv".to_string(), Some(1), Some(2)),
                ("/Show.S01E01.mkv".to_string(), Some(1), Some(1)),
            ]
        );
        for hash in ["hknown", "hnamed", "hnone"] {
            assert_eq!(
                st.get_torrent(hash.into()).await.map(|r| r.status),
                Some(OwnedStatus::Verified),
                "{hash}"
            );
        }
        assert!(provider.deleted.lock().unwrap().is_empty());
    }

    /// Rule 16 for a pack a move brought over unread: the episode it is checked by is the first
    /// its files supply as its corrections say. Its lowest-named file, S01E01, a person said is
    /// nothing, so it is checked by S01E02 and kept, though it was added long past the dead
    /// timeout, and not deleted as missing S01E01.
    #[tokio::test]
    async fn a_moved_unread_pack_is_checked_by_an_episode_its_corrections_leave_it() {
        /// The path, season and episode of a title check.
        type Check = (String, Option<u32>, Option<u32>);
        /// Matches every title and records each check.
        #[derive(Default)]
        struct Checked(std::sync::Mutex<Vec<Check>>);
        #[async_trait]
        impl TitleValidator for Checked {
            async fn validate(
                &self,
                file_path: &str,
                _torrent_name: &str,
                _tmdb_id: u64,
                _kind: MediaKind,
                season: Option<u32>,
                episode: Option<u32>,
            ) -> TitleCheck {
                self.0
                    .lock()
                    .unwrap()
                    .push((file_path.to_string(), season, episode));
                TitleCheck::Match
            }
        }
        let st = store();
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: AcquireRequest {
                    season: None,
                    episode: None,
                    ..series_req_for(1)
                },
                origin: Origin::AddedDirectly,
                added_at: 0,
                status: OwnedStatus::Pending,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        st.put_corrections(
            "hpack".into(),
            vec![crate::corrections::fixtures::correction(
                "/Show.S01E01.mkv",
                900_000_000,
                crate::torrents::Placement::Episodes {
                    tmdb_id: 27205,
                    episodes: vec![(1, 1)],
                },
                crate::torrents::Placement::Nothing { beside: None },
            )],
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("hpack", "hpack", "downloaded", 100.0)],
            torrent_info_by_id: HashMap::from([(
                "hpack".to_string(),
                TI {
                    id: "hpack".into(),
                    hash: "hpack".into(),
                    filename: "Show.S01".into(),
                    status: "downloaded".into(),
                    files: vec![
                        video(1, "/Show.S01E01.mkv", 900_000_000, 1),
                        video(2, "/Show.S01E02.mkv", 900_000_000, 1),
                    ],
                    ..Default::default()
                },
            )]),
            resolved_url: Some("https://cdn/episode".into()),
            ..Default::default()
        });
        let validator = Arc::new(Checked::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(
            *validator.0.lock().unwrap(),
            vec![("/Show.S01E02.mkv".to_string(), Some(1), Some(2))]
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hpack".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
    }

    /// Rules 33 to 35: a set fetched for a film while no single-film release is left is checked
    /// as any fetched copy is, and kept. Nothing rejects it as a pack: it is not deleted,
    /// blacklisted or replaced. (It takes the place of the rejection as `MoviePack`.)
    #[tokio::test]
    async fn a_fetched_set_is_no_longer_rejected_as_a_pack() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        let provider = provider_of_the_set("downloaded");
        // The search finds the set alone: no single-film release is left to try.
        let eng = engine_on(provider.clone(), vec![shown_set("hset")], &st);
        eng.observe(&provider.torrents).await;
        assert_eq!(
            st.get_torrent("hset".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(provider.added.lock().unwrap().is_empty());
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 165)
            .await
            .is_empty());
    }

    /// Rule 35: a release whose file list the add could not read is found to hold the trilogy
    /// only by `observe`. While a single-film release is untried it is deleted again, noted as a
    /// set and not blacklisted, and Part II is fetched again: the single film comes first now.
    #[tokio::test]
    async fn a_single_that_turns_out_to_be_a_set_is_set_aside_while_another_candidate_is_untried() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        let provider = provider_of_the_set("downloaded");
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper {
                candidates: vec![unshown("hset"), single_film("hsingle")],
                ..Default::default()
            }),
            Arc::new(OkValidator(true)),
            prober.clone(),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(st.get_torrent("hset".into()).await, None);
        assert!(eng.is_known_set("hset"));
        assert!(
            !eng.lacks_the_film("hset", 165),
            "it names Part II's file, so it stays the last resort for Part II"
        );
        assert!(st
            .blacklisted_hashes_for(MediaKind::Movie, 165)
            .await
            .is_empty());
        assert!(
            prober.urls.lock().unwrap().is_empty(),
            "nothing was checked"
        );
        assert_eq!(*provider.added.lock().unwrap(), vec!["hsingle".to_string()]);
        assert_eq!(
            st.get_torrent("hsingle".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );
    }

    /// Rule 35 counts as untried only a single-film release a fetch would add: one whose torrent
    /// the library records for another title is never added for Part II, so with it the only
    /// single, the set is the last resort and is checked like any other copy.
    #[tokio::test]
    async fn a_single_recorded_for_another_title_leaves_the_set_to_be_checked() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        st.put_torrent("hsingle".into(), other_titles_record())
            .await
            .unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        eng.observe(&provider.torrents).await;
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(provider.added.lock().unwrap().is_empty());
        assert_eq!(
            st.get_torrent("hset".into()).await.map(|r| r.status),
            Some(OwnedStatus::Verified)
        );
        assert_eq!(
            st.get_torrent("hsingle".into()).await,
            Some(other_titles_record())
        );
    }

    /// A single whose record holds Part II itself and whose torrent has left the account is still
    /// untried: the fetch adds a lapsed copy of the film again. So the set is set aside, and the
    /// single comes back.
    #[tokio::test]
    async fn a_lapsed_single_of_the_film_itself_is_still_untried() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        st.put_torrent(
            "hsingle".into(),
            TorrentRecord::single_title(&TitleCopy {
                request: part_two_req(),
                origin: Origin::Fetched,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            }),
        )
        .await
        .unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(*provider.added.lock().unwrap(), vec!["hsingle".to_string()]);
    }

    /// Rule 35 and the listing's lag: the next tick's listing still shows the set `observe` set
    /// aside. Its removal is marked, so the account mirror does not take it up as a torrent added
    /// directly, and none of the films that came with it goes on the designated user's list.
    #[tokio::test]
    async fn a_set_set_aside_is_not_taken_up_from_a_listing_that_still_shows_it() {
        let st = store();
        st.mark_setup_finished(1).await.unwrap();
        st.put_user(crate::users::UserRecord {
            id: "admin1".into(),
            name: "admin1".into(),
            role: crate::users::Role::Admin,
            password_hash: None,
            jellyfin_user_id: None,
            jellyfin_username: None,
            created_at: 1,
            tracking_since: None,
            credentials_version: 0,
        })
        .await
        .unwrap();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        let provider = provider_of_the_set("downloaded");
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);

        let set = provider.torrent_info_by_id["hset"].clone();
        let part_one = MediaMetadata {
            title: "Back to the Future".into(),
            year: Some("1985".into()),
            media_type: MediaType::Movie,
            external_id: Some("tmdb:105".into()),
        };
        let tmdb = crate::tmdb_client::TmdbClient::offline().await;
        crate::tasks::record_mirror_owned(
            &st,
            &tmdb,
            &crate::tasks::test_support::shown_as_identified(vec![(set, part_one)]),
            &st.numberings(),
            now_secs(),
            &|| false,
        )
        .await;
        crate::watchlist::maintain_lists(&st, now_secs())
            .await
            .unwrap();

        assert_eq!(st.get_torrent("hset".into()).await, None);
        let listed: Vec<u64> = st
            .all_list_entries()
            .await
            .iter()
            .map(|e| e.tmdb_id)
            .collect();
        assert_eq!(listed, vec![165], "only the film it was fetched for");
    }

    /// The Godfather films: a set none of whose files is named after Part II.
    fn godfather_set(hash: &str) -> TI {
        TI {
            id: hash.into(),
            hash: hash.into(),
            filename: "The.Godfather.Collection.1080p.BluRay".into(),
            status: "downloaded".into(),
            files: vec![
                video(1, "/The.Godfather.1972.1080p.BluRay.mkv", 20_000_000_000, 1),
                video(
                    2,
                    "/The.Godfather.Part.II.1974.1080p.BluRay.mkv",
                    22_000_000_000,
                    1,
                ),
            ],
            ..Default::default()
        }
    }

    /// Rules 34 and 35: a set fetched for Part II whose file list the add could not read names no
    /// file after Part II. `observe` deletes it again, notes it and blacklists nothing, and Part II
    /// is fetched again; before first-start setup is finished it is deleted and nothing is fetched.
    #[tokio::test]
    async fn a_set_that_names_no_file_after_the_film_is_set_aside_by_observe() {
        for fetching in [true, false] {
            let st = store();
            st.put_torrent("hgod".into(), set_fetched_for_part_two(None))
                .await
                .unwrap();
            let provider = Arc::new(MockProvider {
                torrents: vec![torrent("hgod", "hgod", "downloaded", 100.0)],
                torrent_info_by_id: [godfather_set("hgod"), part_two_alone("hsingle")]
                    .into_iter()
                    .map(|info| (info.id.clone(), info))
                    .collect(),
                ..Default::default()
            });
            let scraper = Arc::new(MockScraper {
                candidates: vec![single_film("hsingle")],
                ..Default::default()
            });
            let eng = engine(
                provider.clone(),
                scraper.clone(),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            eng.set_fetching_enabled(fetching);
            eng.observe(&provider.torrents).await;
            assert_eq!(
                *provider.deleted.lock().unwrap(),
                vec!["hgod".to_string()],
                "fetching: {fetching}"
            );
            assert_eq!(st.get_torrent("hgod".into()).await, None);
            assert!(eng.is_known_set("hgod"));
            assert!(
                eng.lacks_the_film("hgod", 165),
                "a fetch for Part II never adds it again"
            );
            assert!(st
                .blacklisted_hashes_for(MediaKind::Movie, 165)
                .await
                .is_empty());
            assert_eq!(scraper.call_count(), usize::from(fetching));
            let added = provider.added.lock().unwrap().clone();
            let expected: &[&str] = if fetching { &["hsingle"] } else { &[] };
            assert_eq!(added, expected, "fetching: {fetching}");
        }
    }

    /// A [`MockProvider`] that also records the torrent id of every `select_files` call.
    #[derive(Debug)]
    struct RecordsSelections {
        inner: MockProvider,
        selected: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait]
    impl DebridProvider for RecordsSelections {
        fn name(&self) -> &'static str {
            "records-selections"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TI, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.selected.lock().unwrap().push(t.to_string());
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(t).await
        }
        async fn resolve_url(
            &self,
            l: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(l).await
        }
        async fn invalidate(&self, l: &crate::provider::FileLocator) {
            self.inner.invalidate(l).await
        }
    }

    /// Rule 36: a set is judged on its whole file list before anything of it is selected. On
    /// Real-Debrid nothing of an uncached add is selected yet, and a selection would start its
    /// download: the set is set aside in the first tick that lists its files, with nothing of it
    /// selected.
    #[tokio::test]
    async fn observe_judges_a_set_before_it_selects_anything() {
        let st = store();
        st.put_torrent("hset".into(), set_fetched_for_part_two(None))
            .await
            .unwrap();
        let provider = Arc::new(RecordsSelections {
            inner: MockProvider {
                torrents: vec![torrent("hset", "hset", "downloaded", 100.0)],
                torrent_info_by_id: [trilogy("hset", 0), part_two_alone("hsingle")]
                    .into_iter()
                    .map(|info| (info.id.clone(), info))
                    .collect(),
                ..Default::default()
            },
            selected: Default::default(),
        });
        let eng = engine_on(
            provider.clone(),
            vec![unshown("hset"), single_film("hsingle")],
            &st,
        );
        eng.observe(&provider.inner.torrents).await;
        assert_eq!(
            *provider.inner.deleted.lock().unwrap(),
            vec!["hset".to_string()]
        );
        let selected = provider.selected.lock().unwrap().clone();
        assert!(!selected.contains(&"hset".to_string()), "{selected:?}");
    }

    /// Rule 6: until the scan places its files, a torrent still being checked counts for the one
    /// title it was fetched for. Found dead then, only that title is fetched again and the
    /// reconcile job is not woken. Once placed, it holds Part I and Part III too: found dead, Part
    /// II is still the one title fetched at once, and the reconcile job is woken for the others.
    #[tokio::test]
    async fn a_pending_torrent_counts_for_its_one_title_until_it_is_placed() {
        for placed in [false, true] {
            let st = store();
            let rec = if placed {
                placed_set_for_part_two(OwnedStatus::Pending, None)
            } else {
                set_fetched_for_part_two(None)
            };
            st.put_torrent("hset".into(), rec).await.unwrap();
            let provider = provider_of_the_set("dead");
            let scraper = Arc::new(MockScraper::default());
            let eng = engine(
                provider.clone(),
                scraper.clone(),
                Arc::new(OkValidator(true)),
                Arc::new(CannedProber(Ok(vec![]))),
                st.clone(),
            );
            let nudged = eng.reconcile_nudge().subscribe();
            eng.observe(&provider.torrents).await;
            assert_eq!(
                *provider.deleted.lock().unwrap(),
                vec!["hset".to_string()],
                "placed: {placed}"
            );
            assert_eq!(
                scraper.asked(),
                vec!["tt0096874".to_string()],
                "placed: {placed}"
            );
            assert_eq!(nudged.has_changed().unwrap(), placed, "placed: {placed}");
        }
    }

    /// While fetching is off (first-start setup not finished), a torrent still being checked that
    /// is found dead is deleted and not replaced, and no job is woken for the titles it held.
    #[tokio::test]
    async fn with_fetching_disabled_a_removal_wakes_no_job() {
        let st = store();
        st.put_torrent(
            "hset".into(),
            placed_set_for_part_two(OwnedStatus::Pending, None),
        )
        .await
        .unwrap();
        let provider = provider_of_the_set("dead");
        let eng = engine_on(provider.clone(), vec![], &st);
        eng.set_fetching_enabled(false);
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(st.get_torrent("hset".into()).await, None);
        assert!(!nudged.has_changed().unwrap());
    }

    /// The record of a torrent fetched for S01E01 of show 27205 whose files the scan placed while
    /// `observe` checked it, on episodes of another show and none of 27205: the episode is
    /// missing, and the files read as show 1399.
    fn pack_placed_on_another_show() -> TorrentRecord {
        use crate::torrents::fixtures::{episode_file, show};
        TorrentRecord {
            origin: Origin::Fetched,
            added_at: now_secs(),
            first_written: None,
            status: OwnedStatus::Pending,
            fetched_for: Some(crate::torrents::FetchedFor {
                kind: MediaKind::Series,
                tmdb_id: 27205,
                season: Some(1),
                episode: Some(1),
            }),
            shown_only: false,
            titles: vec![show(1399, "Other Show", "2011")],
            files: crate::torrents::Files::Read(vec![episode_file(
                "Other.Show.S01E05.mkv",
                1_000_000_000,
                1399,
                &[(1, 5)],
            )]),
            re_added: None,
        }
    }

    /// The record of the set `hset` fetched for Part II whose files the scan placed while
    /// `observe` checked it: the Godfather films, and no file of Part II. Its first title's IMDB id
    /// is `first_imdb_id`.
    fn godfather_set_fetched_for_part_two(
        status: OwnedStatus,
        first_imdb_id: &str,
    ) -> TorrentRecord {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let part_two = crate::torrents::HeldTitle::from_request(&part_two_req());
        TorrentRecord {
            status,
            added_at: now_secs(),
            titles: vec![
                crate::torrents::HeldTitle {
                    imdb_id: first_imdb_id.into(),
                    ..film(238, "The Godfather", "1972")
                },
                film(240, "The Godfather Part II", "1974"),
            ],
            ..fetched(
                &part_two,
                vec![],
                vec![
                    film_file("/The.Godfather.1972.1080p.BluRay.mkv", 20_000_000_000, 238),
                    film_file(
                        "/The.Godfather.Part.II.1974.1080p.BluRay.mkv",
                        22_000_000_000,
                        240,
                    ),
                ],
            )
        }
    }

    /// A pack fetched for S01E01 whose files the scan placed on another show is checked against
    /// the show it was fetched for, never the other: it is rejected and blacklisted for that show,
    /// nothing is searched for at once (the record holds nothing of the show to search by), and
    /// the jobs are woken to fetch it.
    #[tokio::test]
    async fn a_pack_placed_without_the_show_it_was_fetched_for_is_rejected_for_that_show() {
        let st = store();
        st.put_torrent("hpack".into(), pack_placed_on_another_show())
            .await
            .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("tid_hpack", "hpack", "downloaded", 100.0)],
            torrent_info: Some(TI {
                id: "tid_hpack".into(),
                hash: "hpack".into(),
                status: "downloaded".into(),
                files: vec![video(0, "Other.Show.S01E05.mkv", 1_000_000_000, 1)],
                links: vec!["https://cdn/e05".into()],
                ..Default::default()
            }),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper::default());
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(
            *provider.deleted.lock().unwrap(),
            vec!["tid_hpack".to_string()]
        );
        assert_eq!(st.get_torrent("hpack".into()).await, None);
        assert!(
            st.is_blacklisted(MediaKind::Series, 27205, "hpack".into())
                .await
        );
        assert!(
            !st.is_blacklisted(MediaKind::Series, 1399, "hpack".into())
                .await
        );
        assert_eq!(scraper.call_count(), 0);
        assert!(nudged.has_changed().unwrap());
    }

    /// A set fetched for Part II whose files the scan placed on the Godfather films and none on
    /// Part II is rejected and blacklisted for Part II alone; it never settles as another film's
    /// copy, nothing is searched for at once, and the jobs are woken.
    #[tokio::test]
    async fn a_set_placed_without_the_film_it_was_fetched_for_is_rejected_for_that_film() {
        let st = store();
        st.put_torrent(
            "hgod".into(),
            godfather_set_fetched_for_part_two(OwnedStatus::Pending, "tt0068646"),
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("hgod", "hgod", "downloaded", 100.0)],
            torrent_info_by_id: [godfather_set("hgod")]
                .into_iter()
                .map(|info| (info.id.clone(), info))
                .collect(),
            resolved_url: Some("https://cdn/file".into()),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper::default());
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hgod".to_string()]);
        assert_eq!(st.get_torrent("hgod".into()).await, None);
        assert_eq!(
            st.blacklisted_hashes_for(MediaKind::Movie, 165).await,
            HashSet::from(["hgod".to_string()])
        );
        for other in [238, 240] {
            assert!(st
                .blacklisted_hashes_for(MediaKind::Movie, other)
                .await
                .is_empty());
        }
        assert_eq!(scraper.call_count(), 0);
        assert!(nudged.has_changed().unwrap());
    }

    /// The dead reap's content-loss guard never keeps a settled torrent that no longer holds the
    /// title it was fetched for: a set fetched for Part II and placed without it, whose first title
    /// has no IMDB id, is reaped and blacklisted for Part II, and the jobs are woken.
    #[tokio::test]
    async fn a_dead_torrent_placed_without_its_title_is_reaped_though_its_first_title_has_no_imdb_id(
    ) {
        let st = store();
        st.put_torrent(
            "hgod".into(),
            godfather_set_fetched_for_part_two(OwnedStatus::Verified, ""),
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("hgod", "hgod", "dead", 0.0)],
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), vec![], &st);
        let nudged = eng.reconcile_nudge().subscribe();
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hgod".to_string()]);
        assert_eq!(st.get_torrent("hgod".into()).await, None);
        assert!(
            st.is_blacklisted(MediaKind::Movie, 165, "hgod".into())
                .await
        );
        assert!(nudged.has_changed().unwrap());
    }

    /// The same, when no title the torrent holds has an IMDB id: a torrent that no longer holds
    /// the title it was fetched for is fetched again for nothing at once, and is never kept for
    /// want of an id.
    #[tokio::test]
    async fn a_dead_torrent_placed_without_its_title_is_reaped_though_no_title_it_holds_has_an_imdb_id(
    ) {
        let st = store();
        let mut rec = godfather_set_fetched_for_part_two(OwnedStatus::Verified, "");
        for title in &mut rec.titles {
            title.imdb_id = String::new();
        }
        st.put_torrent("hgod".into(), rec).await.unwrap();
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("hgod", "hgod", "dead", 0.0)],
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), vec![], &st);
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hgod".to_string()]);
        assert_eq!(st.get_torrent("hgod".into()).await, None);
    }

    /// The guard for a torrent fetched again at once reads the IMDB id of the title it was fetched
    /// for, never its first title's: a settled set fetched for Part II whose Part I has no IMDB id
    /// is reaped, and Part II is searched for again by its own id.
    #[tokio::test]
    async fn the_dead_reap_reads_the_imdb_id_of_the_title_a_torrent_was_fetched_for() {
        let st = store();
        let mut rec = placed_set_for_part_two(OwnedStatus::Verified, None);
        rec.titles[0].imdb_id = String::new();
        st.put_torrent("hset".into(), rec).await.unwrap();
        let provider = provider_of_the_set("dead");
        let scraper = Arc::new(MockScraper::default());
        let eng = engine(
            provider.clone(),
            scraper.clone(),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&provider.torrents).await;
        assert_eq!(*provider.deleted.lock().unwrap(), vec!["hset".to_string()]);
        assert_eq!(scraper.asked(), vec!["tt0096874".to_string()]);
    }

    /// A torrent holding the requested episode twice (two language folders) is probed on its first
    /// copy, and that is the file its slot serves: never the second, unchecked one. `provides` lists
    /// the episode once, so a single-episode torrent is not mistaken for a pack.
    #[tokio::test]
    async fn observe_slots_the_episode_file_it_probed_when_a_pack_holds_it_twice() {
        let (st, _, prober) =
            observe_show_torrent(&["A/Show.S01E01.mkv", "B/Show.S01E01.mkv"], 1, 1).await;
        let rec = st.get_owned("hp".into()).await.unwrap();
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.provides, vec![(1, 1)]);
        assert_eq!(
            *prober.urls.lock().unwrap(),
            vec!["https://cdn/f0".to_string()],
            "observe probes the first copy"
        );
        let tmdb = crate::vfs::tmdb_id_of(&rec.request.metadata).unwrap();
        assert_eq!(
            st.get_selection(crate::store::episode_slot(tmdb, 1, 1))
                .await
                .unwrap()
                .file_path,
            "A/Show.S01E01.mkv",
            "the slot serves the file observe probed"
        );
    }

    /// An extra that carries an episode's code is no copy of it beside the episode's own file: that
    /// one is probed and gets the slot, though the extra is listed first. An episode the torrent
    /// holds in its extras folder alone is still supplied by it.
    #[tokio::test]
    async fn observe_slots_the_episode_and_not_an_extra_listed_before_it() {
        let extra = "Show S01/Extras/Animatics - S01E01 Pilot [720p].mkv";
        let own = "Show S01/[rls] Show S01E01 Pilot [1080p].mkv";
        let misplaced = "Show S01/Extras/Show S01E02 [1080p].mkv";
        for (episode, serves, probed) in
            [(1, own, "https://cdn/f1"), (2, misplaced, "https://cdn/f2")]
        {
            let (st, _, prober) = observe_show_torrent(&[extra, own, misplaced], 1, episode).await;
            let rec = st.get_owned("hp".into()).await.unwrap();
            assert_eq!(rec.status, OwnedStatus::Verified);
            assert_eq!(rec.provides, [(1, 1), (1, 2)]);
            assert_eq!(*prober.urls.lock().unwrap(), [probed]);
            let slot = crate::store::episode_slot(27205, 1, episode);
            let entry = st.get_selection(slot).await.unwrap();
            assert_eq!(entry.file_path, serves);
        }
    }

    /// A pack a move brought over, whose record places an extra on the episode of another file as
    /// an earlier build did, is checked by that other file, and its slot goes to it, though the
    /// extra is listed last.
    #[tokio::test]
    async fn a_moved_pack_gets_no_slot_on_an_extra_its_record_places_on_an_episode() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        let own = "Show S01/[rls] Show S01E01 Pilot [1080p].mkv";
        let extra = "Show S01/extras/Animatics - S01E01 Pilot [720p].mkv";
        let st = store();
        let title = crate::vfs::MediaType::Show;
        let origin = crate::watchlist::EntryOrigin::Ui;
        crate::tasks::test_support::list(&st, "alex", title, 27205, origin, 1).await;
        let files = vec![
            episode_file(own, 270_000_000, 27205, &[(1, 1)]),
            episode_file(extra, 40_000_000, 27205, &[(1, 1)]),
        ];
        let record = TorrentRecord {
            status: OwnedStatus::Pending,
            ..added_directly(vec![show(27205, "Show", "2023")], files)
        };
        st.put_torrent("hp".into(), record).await.unwrap();
        waiting_in_a_move(&st, "hp").await;
        let provider = Arc::new(MockProvider {
            torrents: vec![torrent("hp", "hp", "downloaded", 100.0)],
            torrent_info: Some(TI {
                id: "hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: vec![
                    video(1, own, 270_000_000, 1),
                    video(2, extra, 40_000_000, 1),
                ],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/f1".into()),
            ..Default::default()
        });
        let eng = engine_on(provider.clone(), vec![], &st);
        eng.observe(&provider.torrents).await;
        let settled = st.get_torrent("hp".into()).await.unwrap();
        assert_eq!(settled.status, OwnedStatus::Verified);
        let slot = crate::store::episode_slot(27205, 1, 1);
        let entry = st.get_selection(slot).await.unwrap();
        assert_eq!(entry.file_path, own);
    }

    /// A pack whose files carry `NxM` codes (`Show - 2x05 - Title.mkv`) supplies the episode it was
    /// added for: `observe` verifies it with every episode it holds and slots the requested one,
    /// rather than rejecting a correct release as EpisodeMissing once the dead timeout has passed.
    #[tokio::test]
    async fn observe_verifies_a_pack_whose_files_use_nxm_episode_codes() {
        let (st, provider, prober) = observe_show_torrent(
            &[
                "Show S02/Show - 2x04 - First.mkv",
                "Show S02/Show - 2x05 - Second.mkv",
                "Show S02/Show - 2x06 - Third.mkv",
            ],
            2,
            5,
        )
        .await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("the pack is kept, not rejected as EpisodeMissing");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.provides, vec![(2, 4), (2, 5), (2, 6)]);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            *prober.urls.lock().unwrap(),
            vec!["https://cdn/f1".to_string()],
            "the requested episode's file is probed"
        );
        let tmdb = crate::vfs::tmdb_id_of(&rec.request.metadata).unwrap();
        assert_eq!(
            st.get_selection(crate::store::episode_slot(tmdb, 2, 5))
                .await
                .unwrap()
                .file_path,
            "Show S02/Show - 2x05 - Second.mkv"
        );
    }

    /// Run one `observe` tick over a downloaded show torrent `hp` holding `paths`, owned `Pending`
    /// for S`season`E`episode` and added an hour ago (past the 600 s dead timeout, where a torrent
    /// lacking the episode is rejected). Each file resolves to its own link (`https://cdn/f<i>`), so
    /// the probed URL names the probed file. Returns the store, the provider and the prober.
    async fn observe_show_torrent(
        paths: &[&str],
        season: u32,
        episode: u32,
    ) -> (Store, Arc<MockProvider>, Arc<RecordingProber>) {
        let st = store();
        let mut request = series_req_for(episode);
        request.season = Some(season);
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request,
                origin: Origin::Fetched,
                added_at: now_secs() - 3_600,
                status: OwnedStatus::Pending,
                provides: vec![(season, episode)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            resolve_by_link: true,
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: paths
                    .iter()
                    .enumerate()
                    .map(|(id, path)| TorrentFile {
                        id: id as u32,
                        path: (*path).into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    })
                    .collect(),
                links: (0..paths.len())
                    .map(|i| format!("https://cdn/f{i}"))
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let prober = Arc::new(RecordingProber::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            prober.clone(),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        (st, provider, prober)
    }

    /// A single-file anime release named by its absolute number (`[Group] Show - 12 (1080p)`, no
    /// episode code) supplies the episode it names in season 1, where the VFS places it: `observe`
    /// verifies it and slots it, rather than rejecting it as EpisodeMissing once the dead timeout has
    /// passed (and blacklisting a correct release for 30 days).
    #[tokio::test]
    async fn observe_verifies_a_single_absolute_numbered_episode_file() {
        let path = "[Group] Show - 12 (1080p) [ABCD1234].mkv";
        let (st, provider, _) = observe_show_torrent(&[path], 1, 12).await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("the release is kept, not rejected as EpisodeMissing");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.provides, vec![(1, 12)]);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(
            !st.is_blacklisted(MediaKind::Series, 27205, "hp".into())
                .await
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 12))
                .await
                .unwrap()
                .file_path,
            path
        );
    }

    /// The fallback is narrow: a number naming another episode, a multi-file torrent of code-less
    /// files with no explicit season (whose absolute numbers can't be mapped past season 1 without
    /// TMDB's per-season episode counts), and a pack where two files name the same episode are still
    /// rejected as EpisodeMissing.
    #[tokio::test]
    async fn observe_rejects_an_absolute_numbered_file_for_another_episode_or_in_a_pack() {
        for (paths, season, episode) in [
            (vec!["[Group] Show - 12 (1080p) [ABCD1234].mkv"], 1, 13),
            (
                vec![
                    "Pack/[Group] Show - 12 (1080p).mkv",
                    "Pack/[Group] Show - 13 (1080p).mkv",
                ],
                1,
                12,
            ),
            (
                vec![
                    "[Group] Show - 01.mkv",
                    "[Group] Show - 02.mkv",
                    "[Group] Show - 03.mkv",
                ],
                1,
                2,
            ),
            (
                vec![
                    "EN/Season 04/E09 - Title.mkv",
                    "FR/Season 04/E09 - Title.mkv",
                ],
                4,
                9,
            ),
        ] {
            let (st, provider, _) = observe_show_torrent(&paths, season, episode).await;
            assert!(
                st.get_owned("hp".into()).await.is_none(),
                "{paths:?} requested as S{season}E{episode} is rejected"
            );
            assert!(
                st.is_blacklisted(MediaKind::Series, 27205, "hp".into())
                    .await
            );
            assert_eq!(
                *provider.deleted.lock().unwrap(),
                vec!["tid_hp".to_string()]
            );
        }
    }

    /// A multi-file pack whose files carry no episode code but name each episode under an explicit
    /// season (a `Season NN` directory, or a season token in the file name) supplies every episode it
    /// names: `observe` verifies it for the requested one, records them all in `provides` and slots
    /// the requested episode's file, in the season folder the VFS places that file in.
    #[tokio::test]
    async fn observe_verifies_a_codeless_pack_under_an_explicit_season() {
        for (paths, (season, episode), provides) in [
            (
                vec![
                    "Show.S04/Season 04/E08 - A.mkv",
                    "Show.S04/Season 04/E09 - B.mkv",
                ],
                (4, 9),
                vec![(4, 8), (4, 9)],
            ),
            (
                vec![
                    "Pack/[Group] Show S2 - 04 (1080p).mkv",
                    "Pack/[Group] Show S2 - 05 (1080p).mkv",
                ],
                (2, 5),
                vec![(2, 4), (2, 5)],
            ),
        ] {
            let (st, provider, prober) = observe_show_torrent(&paths, season, episode).await;
            let rec = st
                .get_owned("hp".into())
                .await
                .unwrap_or_else(|| panic!("{paths:?} is kept, not rejected as EpisodeMissing"));
            assert_eq!(rec.status, OwnedStatus::Verified);
            assert_eq!(rec.provides, provides);
            assert!(provider.deleted.lock().unwrap().is_empty());
            assert_eq!(
                *prober.urls.lock().unwrap(),
                vec!["https://cdn/f1".to_string()],
                "the requested episode's file is probed"
            );
            let slotted = st
                .get_selection(crate::store::episode_slot(27205, season, episode))
                .await
                .unwrap()
                .file_path;
            assert_eq!(slotted, paths[1]);
            let name = slotted.rsplit('/').next().unwrap();
            assert_eq!(
                crate::vfs::season_of_codeless_file(&slotted, name),
                season,
                "the VFS places the slotted file in the requested season"
            );
        }
    }

    /// Matches every title and records the `(file_path, torrent_name)` of each check.
    #[derive(Default)]
    struct RecordingValidator {
        seen: std::sync::Mutex<Vec<(String, String)>>,
    }
    #[async_trait]
    impl TitleValidator for RecordingValidator {
        async fn validate(
            &self,
            file_path: &str,
            torrent_name: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            self.seen
                .lock()
                .unwrap()
                .push((file_path.to_string(), torrent_name.to_string()));
            TitleCheck::Match
        }
    }

    /// `observe` title-checks a code-less pack's file by its whole path and the torrent's name, so a
    /// file name that names no title (`E09 - B.mkv`) is identified by the pack's folder, and the
    /// pack settles `Verified`.
    #[tokio::test]
    async fn observe_title_checks_a_codeless_pack_by_its_folder() {
        let st = store();
        let mut request = series_req_for(9);
        request.season = Some(4);
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request,
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(4, 9)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let paths = [
            "Some.Show.S04.1080p/Season 04/E08 - A.mkv",
            "Some.Show.S04.1080p/Season 04/E09 - B.mkv",
        ];
        let provider = Arc::new(MockProvider {
            resolve_by_link: true,
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                filename: "Some.Show.S04.1080p".into(),
                status: "downloaded".into(),
                files: paths
                    .iter()
                    .enumerate()
                    .map(|(id, path)| TorrentFile {
                        id: id as u32,
                        path: (*path).into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    })
                    .collect(),
                links: vec!["https://cdn/f0".into(), "https://cdn/f1".into()],
                ..Default::default()
            }),
            ..Default::default()
        });
        let validator = Arc::new(RecordingValidator::default());
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator.clone(),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        let seen = validator.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![(paths[1].to_string(), "Some.Show.S04.1080p".to_string())]
        );
        assert_eq!(
            crate::identification::identification_name(&seen[0].0, &seen[0].1),
            "Some.Show.S04.1080p",
            "the file name names no title, so the pack's folder is identified"
        );
        let rec = st.get_owned("hp".into()).await.unwrap();
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.provides, vec![(4, 8), (4, 9)]);
    }

    /// A keyword in the episode title after the code (`Bonus Round`) doesn't make the file an extras
    /// clip, so the episode is found and verified instead of being reaped as NeverResolved.
    #[tokio::test]
    async fn observe_verifies_an_episode_whose_title_holds_an_extras_keyword() {
        let path = "Show - S02E05 - Bonus Round.mkv";
        let (st, provider, _) = observe_show_torrent(&[path], 2, 5).await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("the release is kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.provides, vec![(2, 5)]);
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 2, 5))
                .await
                .unwrap()
                .file_path,
            path
        );
    }

    #[tokio::test]
    async fn observe_series_pack_writes_provides_and_episode_selection() {
        let st = store();
        let series_req = AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Show".into(),
                year: Some("2023".into()),
                media_type: MediaType::Show,
                external_id: Some("tmdb:27205".into()),
            },
        };
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request: series_req.clone(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 1)],
                quality: None,
            },
        )
        .await
        .unwrap();
        // Provider returns a season-pack TI: S01E01 + S01E02, both selected.
        let series_provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hp".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "Show.S01E01.1080p.mkv".into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "Show.S01E02.1080p.mkv".into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/e01".into(), "https://cdn/e02".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e01".into()),
            ..Default::default()
        });
        let eng = engine(
            series_provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        let rec = st.get_owned("hp".into()).await.unwrap();
        assert_eq!(
            rec.status,
            OwnedStatus::Verified,
            "series pack must be Verified after observe"
        );
        let mut provides = rec.provides.clone();
        provides.sort();
        assert_eq!(
            provides,
            vec![(1u32, 1u32), (1u32, 2u32)],
            "provides must cover both episodes"
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap()
                .hash,
            "hp",
            "selection slot for S01E01 must point to hp"
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 2))
                .await
                .unwrap()
                .hash,
            "hp",
            "selection slot for S01E02 must point to hp"
        );
    }

    // Shared setup for the pack-selection-gate tests: an E01 single ("hsingle") of the source tier
    // `single` and a pending pack ("hpack", E01+E02) of the tier `pack`. Runs observe and returns
    // the store.
    async fn run_pack_gate(single: i64, pack: i64) -> Store {
        let q = |source_tier: i64| {
            Some(crate::release::QualitySummary {
                cached: true,
                source_tier,
                resolution: 1080,
                unverified: false,
                ..Default::default()
            })
        };
        run_pack_gate_q(q(single), q(pack)).await
    }

    /// [`run_pack_gate`] with explicit (possibly unknown) qualities for the single and the pack. The
    /// pack's probe passes, so it is recorded checked.
    async fn run_pack_gate_q(
        single_q: Option<crate::release::QualitySummary>,
        pack_q: Option<crate::release::QualitySummary>,
    ) -> Store {
        run_pack_gate_probed(single_q, pack_q, true).await
    }

    /// [`run_pack_gate_q`], the pack's probe passing (`checked`) or finding no tracks (an `Accept`,
    /// so the pack is recorded unchecked).
    async fn run_pack_gate_probed(
        single_q: Option<crate::release::QualitySummary>,
        pack_q: Option<crate::release::QualitySummary>,
        checked: bool,
    ) -> Store {
        let st = store();
        // The files of E01 were read, so the points decide its slot.
        let english: &[&str] = &["eng"];
        let pack_sound = if checked { english } else { &[] };
        read_e01(&st, "hsingle", "E01.single.mkv", english).await;
        read_e01(&st, "hpack", "Show.S01E01.mkv", pack_sound).await;
        run_pack_gate_in(st, single_q, pack_q, checked).await
    }

    /// Store `sound` and English subtitles as what was read from the file `path` of `hash`.
    async fn read_e01(st: &Store, hash: &str, path: &str, sound: &[&str]) {
        let read = crate::languages::fixtures::mkv(sound, &["eng"]).into();
        st.put_reading(hash.into(), path.into(), 1, read, 1)
            .await
            .unwrap();
    }

    /// [`run_pack_gate_probed`] over the store `st`.
    async fn run_pack_gate_in(
        st: Store,
        single_q: Option<crate::release::QualitySummary>,
        pack_q: Option<crate::release::QualitySummary>,
        checked: bool,
    ) -> Store {
        let base = AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(2),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "Show".into(),
                year: Some("2023".into()),
                media_type: MediaType::Show,
                external_id: Some("tmdb:27205".into()),
            },
        };
        st.put_owned(
            "hsingle".into(),
            TitleCopy {
                request: AcquireRequest {
                    episode: Some(1),
                    ..base.clone()
                },
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![(1, 1)],
                quality: single_q,
            },
        )
        .await
        .unwrap();
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: base.clone(),
                origin: Origin::AddedDirectly,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 2)],
                quality: pack_q,
            },
        )
        .await
        .unwrap();
        st.put_selection(
            crate::store::episode_slot(27205, 1, 1),
            crate::store::SelectionEntry {
                hash: "hsingle".into(),
                file_path: "E01.single.mkv".into(),
            },
        )
        .await
        .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(AddMagnetResponse {
                id: "tid_hpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TI {
                id: "tid_hpack".into(),
                hash: "hpack".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "Show.S01E01.mkv".into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "Show.S01E02.mkv".into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/e01".into(), "https://cdn/e02".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e01".into()),
            ..Default::default()
        });
        let tracks = if checked {
            vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]
        } else {
            vec![]
        };
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(tracks))),
            st.clone(),
        );
        eng.observe(&[
            torrent("tid_hpack", "hpack", "downloaded", 100.0),
            torrent("tid_hsingle", "hsingle", "downloaded", 100.0),
        ])
        .await;
        st
    }

    /// Which copy serves S01E01 once the pack settled, with the single at `single` and the pack at
    /// `pack` pixels, the tracks of their files for the episode read as given, and `ready` run on
    /// the store before.
    async fn first_episode_served_by(
        (single, single_read): (u16, Option<&[&str]>),
        (pack, pack_read): (u16, Option<&[&str]>),
        ready: impl AsyncFnOnce(&Store),
    ) -> String {
        let q = |resolution: u16| {
            Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 6_000,
                resolution,
                unverified: false,
                ..Default::default()
            })
        };
        let st = store();
        let read = [
            ("hsingle", "E01.single.mkv", single_read),
            ("hpack", "Show.S01E01.mkv", pack_read),
        ];
        for (hash, path, sound) in read {
            if let Some(sound) = sound {
                read_e01(&st, hash, path, sound).await;
            }
        }
        ready(&st).await;
        let st = run_pack_gate_in(st, q(single), q(pack), true).await;
        let slot = |e| st.get_selection(crate::store::episode_slot(27205, 1, e));
        assert_eq!(
            slot(2).await.unwrap().hash,
            "hpack",
            "an empty slot is taken"
        );
        slot(1).await.unwrap().hash
    }

    /// Rule 17 in `observe`'s gate, before the quality: a holder with the wrong sound gives its slot
    /// to a worse file, and an unread file takes none from a checked holder.
    #[tokio::test]
    async fn observe_pack_slot_gate_asks_the_sound_before_the_quality() {
        let (eng, rus): (Option<&[&str]>, Option<&[&str]>) = (Some(&["eng"]), Some(&["rus"]));
        for (single, pack, served_by) in [
            ((1080, rus), (720, eng), "hpack"),
            ((1080, rus), (720, None), "hpack"),
            ((1080, rus), (1080, rus), "hsingle"),
            ((720, eng), (1080, None), "hsingle"),
            ((720, eng), (1080, eng), "hpack"),
            ((720, eng), (1080, rus), "hsingle"),
            // Neither read: the slot stays (rule 20 of the points design).
            ((720, None), (1080, None), "hsingle"),
        ] {
            let served = first_episode_served_by(single, pack, async |_| {}).await;
            assert_eq!(served, served_by, "{single:?} and {pack:?}");
        }
    }

    /// The gate leaves the slot of a kept file, moves none in the day after a language setting or
    /// the points changed (rule 27 of the points design), and none while what an admin keeps cannot
    /// be read.
    #[tokio::test]
    async fn observe_pack_slot_gate_leaves_a_kept_file_and_waits_out_a_changed_setting() {
        let (eng, rus): (Option<&[&str]>, Option<&[&str]>) = (Some(&["eng"]), Some(&["rus"]));
        let keep = async |st: &Store| {
            let keep = crate::languages::fixtures::keep(&[]);
            st.keep_files("hsingle".into(), vec![("E01.single.mkv".into(), keep)])
                .await
                .unwrap();
        };
        let served = first_episode_served_by((720, rus), (1080, eng), keep).await;
        assert_eq!(served, "hsingle");
        for key in ["languages_changed_at", "points_changed_at"] {
            for (ago, served_by) in [(6 * 3600, "hsingle"), (2 * 86_400, "hpack")] {
                let changed = async |st: &Store| {
                    let at = (now_secs() - ago).to_string();
                    st.set_ui_setting(key, at).await.unwrap();
                };
                let served = first_episode_served_by((720, rus), (1080, eng), changed).await;
                assert_eq!(served, served_by, "{key} {ago}");
            }
        }
        let unreadable = async |st: &Store| st.make_json_table_unreadable("kept_files");
        let served = first_episode_served_by((720, rus), (1080, eng), unreadable).await;
        assert_eq!(served, "hsingle");
    }

    /// The gate ranks like the scan loop's selection repoint (rule 20 of the points design), so
    /// that pass never moves the slot straight back: a 1080p BluRay x265 pack, whose codec earns
    /// less than the step between the sources, never takes the slot of a 1080p REMUX x264 single,
    /// and neither does an unchecked pack of the single's resolution with more points.
    #[tokio::test]
    async fn observe_pack_slot_gate_ranks_as_the_repoint_does() {
        use crate::points::Codec::{self, Hevc, H264};
        let q = |tier: i64, codec: Codec| {
            Some(crate::release::QualitySummary {
                cached: true,
                source_tier: tier,
                resolution: 1080,
                codec: Some(codec),
                unverified: false,
                ..Default::default()
            })
        };
        let slot = |st: Store| async move {
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap()
                .hash
        };
        let st = run_pack_gate_q(q(8_000, H264), q(6_000, Hevc)).await;
        assert_eq!(slot(st.clone()).await, "hsingle");
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 2))
                .await
                .unwrap()
                .hash,
            "hpack",
            "the pack still claims the empty E02 slot"
        );
        let st = run_pack_gate_probed(q(8_000, H264), q(8_000, Hevc), false).await;
        assert_eq!(slot(st.clone()).await, "hsingle", "an unchecked pack");
        // Nothing for the repoint planner to move back.
        let selection = st.all_selection().await;
        let single = TI {
            hash: "hsingle".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "E01.single.mkv".into(),
                bytes: 1_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let pack = TI {
            hash: "hpack".into(),
            files: vec![
                TorrentFile {
                    id: 0,
                    path: "Show.S01E01.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 1,
                    path: "Show.S01E02.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                },
            ],
            ..Default::default()
        };
        // The scan has placed both copies' files by the time the repoint plans.
        let records: Vec<(String, crate::torrents::TorrentRecord)> = st
            .all_torrents()
            .await
            .into_iter()
            .map(|(hash, record)| {
                let info = if hash == "hsingle" { &single } else { &pack };
                let title = record.titles[0].clone();
                let quality = record.quality_of(title.kind, title.tmdb_id).cloned();
                let files = crate::schema_v10::place_by_v9_reading(info, &title, quality.as_ref());
                let record = crate::torrents::TorrentRecord {
                    files: crate::torrents::Files::Read(files),
                    ..record
                };
                (hash, record)
            })
            .collect();
        let plan = crate::selection::plan_selection_repoints(
            &records,
            &selection,
            &[&single, &pack],
            &prefs(),
            crate::selection::DecidedTables::default().decided(),
        );
        assert!(plan.is_empty(), "{plan:?}");
    }

    #[tokio::test]
    async fn observe_pack_does_not_clobber_a_better_existing_episode_selection() {
        // A LOWER-quality season pack must claim the empty E02 slot but NOT steal E01 from a better
        // single — that would serve a worse file and let dedup delete the better copy.
        let st = run_pack_gate(8_000, 3_000).await;
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap()
                .hash,
            "hsingle",
            "the better E01 single must NOT be clobbered by the lower-quality pack"
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 2))
                .await
                .unwrap()
                .hash,
            "hpack",
            "the pack still claims the empty E02 slot"
        );
        let mut provides = st.get_owned("hpack".into()).await.unwrap().provides;
        provides.sort();
        assert_eq!(
            provides,
            vec![(1u32, 1u32), (1u32, 2u32)],
            "provides still covers both episodes (no re-acquire churn)"
        );
    }

    #[tokio::test]
    async fn observe_pack_overwrites_a_worse_existing_episode_selection() {
        // The symmetric direction: a pack that ranks above the single DOES repoint E01, so a genuine
        // consolidation/quality improvement still takes effect.
        let st = run_pack_gate(3_000, 8_000).await;
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap()
                .hash,
            "hpack",
            "a better pack repoints E01"
        );
    }

    /// A prober that, while it probes, has another job write `quality` on the unread record of
    /// `hash`, then reads English audio.
    struct WritesQualityWhileProbing {
        store: Store,
        hash: &'static str,
        quality: crate::release::QualitySummary,
    }
    #[async_trait]
    impl Prober for WritesQualityWhileProbing {
        async fn probe(&self, _url: &str) -> Result<Probed, ProbeError> {
            let quality = self.quality.clone();
            self.store
                .update_torrent(self.hash.into(), move |rec| match &mut rec.files {
                    crate::torrents::Files::Unread { quality: q, .. } => {
                        *q = Some(quality);
                        true
                    }
                    crate::torrents::Files::Read(_) => false,
                })
                .await
                .unwrap();
            Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]
            .into())
        }
    }

    /// The pack slot gate compares the quality `settle_fetched` wrote, not the one `observe` read
    /// before its probe: a 1080p REMUX quality written on the 720p pack while it was probed makes
    /// it better than the 1080p WEB single, so it takes the single's E01 slot.
    #[tokio::test]
    async fn the_pack_slot_gate_compares_the_quality_the_settle_wrote() {
        let q = |resolution: u16, source_tier: i64| crate::release::QualitySummary {
            cached: true,
            source_tier,
            resolution,
            unverified: false,
            ..Default::default()
        };
        let st = store();
        let base = AcquireRequest {
            season: Some(1),
            episode: Some(2),
            ..show_req()
        };
        st.put_owned(
            "hsingle".into(),
            TitleCopy {
                request: AcquireRequest {
                    episode: Some(1),
                    ..base.clone()
                },
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: vec![(1, 1)],
                quality: Some(q(1080, 3_000)),
            },
        )
        .await
        .unwrap();
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: base,
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 2)],
                quality: Some(q(720, 3_000)),
            },
        )
        .await
        .unwrap();
        st.put_selection(
            crate::store::episode_slot(27205, 1, 1),
            crate::store::SelectionEntry {
                hash: "hsingle".into(),
                file_path: "E01.single.mkv".into(),
            },
        )
        .await
        .unwrap();
        // Both files of the single's episode were read, so quality decides the slot.
        read_e01(&st, "hpack", "Show.S01E01.mkv", &["eng"]).await;
        read_e01(&st, "hsingle", "E01.single.mkv", &["eng"]).await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrent_info: Some(TI {
                id: "tid_hpack".into(),
                hash: "hpack".into(),
                status: "downloaded".into(),
                files: vec![
                    video(0, "Show.S01E01.mkv", 1_000_000_000, 1),
                    video(1, "Show.S01E02.mkv", 1_000_000_000, 1),
                ],
                links: vec!["https://cdn/e01".into(), "https://cdn/e02".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e02".into()),
            ..Default::default()
        });
        let prober = Arc::new(WritesQualityWhileProbing {
            store: st.clone(),
            hash: "hpack",
            quality: q(1080, 8_000),
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            prober,
            st.clone(),
        );
        eng.observe(&[
            torrent("tid_hpack", "hpack", "downloaded", 100.0),
            torrent("tid_hsingle", "hsingle", "downloaded", 100.0),
        ])
        .await;
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap()
                .hash,
            "hpack"
        );
    }

    /// A cached, checked quality of `resolution` and `source_tier`.
    fn quality_at(resolution: u16, source_tier: i64) -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier,
            resolution,
            unverified: false,
            ..Default::default()
        }
    }

    /// A pending pack of S01E01 and S01E02 ("hpack"), fetched at 1080p WEB, meets a torrent added
    /// directly ("hold") whose slots serve both episodes from its read files: its E01 file at
    /// `old_e01`, and its larger E02 file at `old_e02`, which is therefore its copy's quality. One
    /// `observe` settles the pack and judges each slot. The scan then places the pack's files as it
    /// places a fetched torrent's (`Store::place_unread`, each file of the copy taking the quality
    /// the fetch recorded). Returns the store and what the selection repoint plans next.
    async fn a_pack_meets_an_old_holder(
        old_e01: crate::release::QualitySummary,
        old_e02: crate::release::QualitySummary,
    ) -> (Store, Vec<crate::selection::SlotRepoint>) {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        let rated = |file: crate::torrents::FileRecord, quality| crate::torrents::FileRecord {
            quality: Some(quality),
            ..file
        };
        let st = store();
        let old = added_directly(
            vec![show(27205, "Show", "2023")],
            vec![
                rated(
                    episode_file("Old/Show.S01E02.mkv", 4_000_000_000, 27205, &[(1, 2)]),
                    old_e02.clone(),
                ),
                rated(
                    episode_file("Old/Show.S01E01.mkv", 2_000_000_000, 27205, &[(1, 1)]),
                    old_e01,
                ),
            ],
        );
        assert_eq!(
            old.quality_of(MediaKind::Series, 27205),
            Some(&old_e02),
            "the old holder's copy has its largest file's quality"
        );
        st.put_torrent("hold".into(), old).await.unwrap();
        for (hash, path) in [
            ("hold", "Old/Show.S01E01.mkv"),
            ("hold", "Old/Show.S01E02.mkv"),
            ("hpack", "Show.S01E01.mkv"),
        ] {
            read_e01(&st, hash, path, &["eng"]).await;
        }
        st.put_owned(
            "hpack".into(),
            TitleCopy {
                request: AcquireRequest {
                    season: Some(1),
                    episode: Some(2),
                    ..show_req()
                },
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Pending,
                provides: vec![(1, 2)],
                quality: Some(quality_at(1080, 3_000)),
            },
        )
        .await
        .unwrap();
        for (episode, path) in [(1, "Old/Show.S01E01.mkv"), (2, "Old/Show.S01E02.mkv")] {
            st.put_selection(
                crate::store::episode_slot(27205, 1, episode),
                crate::store::SelectionEntry {
                    hash: "hold".into(),
                    file_path: path.into(),
                },
            )
            .await
            .unwrap();
        }
        let pack_files = vec![
            video(0, "Show.S01E01.mkv", 1_000_000_000, 1),
            video(1, "Show.S01E02.mkv", 1_000_000_000, 1),
        ];
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrent_info: Some(TI {
                id: "tid_hpack".into(),
                hash: "hpack".into(),
                status: "downloaded".into(),
                files: pack_files.clone(),
                links: vec!["https://cdn/e01".into(), "https://cdn/e02".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/e02".into()),
            ..Default::default()
        });
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![Track {
                kind: crate::probe::TrackKind::Audio,
                language: Some("eng".into()),
                assumed: false,
                ..Default::default()
            }]))),
            st.clone(),
        );
        eng.observe(&[
            torrent("tid_hpack", "hpack", "downloaded", 100.0),
            torrent("tid_hold", "hold", "downloaded", 100.0),
        ])
        .await;

        let pack_info = TI {
            hash: "hpack".into(),
            files: pack_files,
            ..Default::default()
        };
        let title = st.get_torrent("hpack".into()).await.unwrap().titles[0].clone();
        let files = crate::schema_v10::place_by_v9_reading(&pack_info, &title, None);
        let placed = crate::torrents::Placed {
            titles: vec![title],
            files,
        };
        assert!(st.place_unread("hpack".into(), placed).await.unwrap());
        let old_info = TI {
            hash: "hold".into(),
            files: vec![
                video(0, "Old/Show.S01E02.mkv", 4_000_000_000, 1),
                video(1, "Old/Show.S01E01.mkv", 2_000_000_000, 1),
            ],
            ..Default::default()
        };
        let plan = crate::selection::plan_selection_repoints(
            &st.all_torrents().await,
            &st.all_selection().await,
            &[&old_info, &pack_info],
            &prefs(),
            crate::selection::DecidedTables::default().decided(),
        );
        (st, plan)
    }

    /// The pack slot gate ranks the file the slot serves at that file's own quality, as the
    /// selection repoint does, and not at the quality of its torrent's largest file: a 1080p WEB
    /// pack takes the E01 slot from a pack whose E01 file is 720p WEB, though that pack's largest
    /// file is 1080p BluRay, and leaves it the E02 slot its 1080p BluRay file serves. The repoint
    /// then has nothing to move back.
    #[tokio::test]
    async fn the_pack_slot_gate_ranks_the_old_holders_file_at_its_own_quality() {
        let (st, plan) =
            a_pack_meets_an_old_holder(quality_at(720, 3_000), quality_at(1080, 6_000)).await;
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap(),
            crate::store::SelectionEntry {
                hash: "hpack".into(),
                file_path: "Show.S01E01.mkv".into(),
            }
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 2))
                .await
                .unwrap()
                .hash,
            "hold",
            "the old holder's 1080p BluRay E02 keeps its slot"
        );
        assert!(plan.is_empty(), "{plan:?}");
    }

    /// The other way round: the old holder's E01 file is 1080p BluRay, better than its copy, whose
    /// larger E02 file is 720p WEB. The 1080p WEB pack ranks between the two, so it leaves the old
    /// holder the E01 slot and takes only E02, and the repoint has nothing to move back. Ranked at
    /// the copy's quality, the old holder would lose the E01 slot, and the repoint would move it
    /// back.
    #[tokio::test]
    async fn the_pack_slot_gate_keeps_a_slot_the_old_holders_own_file_serves_better() {
        let (st, plan) =
            a_pack_meets_an_old_holder(quality_at(1080, 6_000), quality_at(720, 3_000)).await;
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap(),
            crate::store::SelectionEntry {
                hash: "hold".into(),
                file_path: "Old/Show.S01E01.mkv".into(),
            }
        );
        assert_eq!(
            st.get_selection(crate::store::episode_slot(27205, 1, 2))
                .await
                .unwrap()
                .hash,
            "hpack",
            "the pack's 1080p WEB E02 takes the slot from the 720p WEB file"
        );
        assert!(plan.is_empty(), "{plan:?}");
    }

    /// Unknown quality is the lowest: a KNOWN pack takes a sibling slot held by an unknown-quality
    /// single (an untagged axis, or both), while an unknown pack never steals a slot from a known
    /// single. A single with no recorded quality counts as not read yet, and keeps its slot (rules
    /// 19 and 20 of the points design).
    #[tokio::test]
    async fn observe_pack_slot_gate_ranks_unknown_quality_lowest() {
        let q = |res: u16, tier: i64| {
            Some(crate::release::QualitySummary {
                cached: true,
                source_tier: tier,
                resolution: res,
                unverified: false,
                ..Default::default()
            })
        };
        let slot = |st: Store| async move {
            st.get_selection(crate::store::episode_slot(27205, 1, 1))
                .await
                .unwrap()
                .hash
        };
        for single in [q(0, 0), q(720, 0), q(0, 8_000)] {
            let st = run_pack_gate_q(single.clone(), q(720, 3_000)).await;
            assert_eq!(
                slot(st).await,
                "hpack",
                "{single:?}: the known pack takes the slot"
            );
        }
        let st = run_pack_gate_q(None, q(720, 3_000)).await;
        assert_eq!(slot(st).await, "hsingle");
        // A known resolution stays a floor: a 720p pack never takes the slot of a 1080p single
        // whose source is untagged.
        let st = run_pack_gate_q(q(1080, 0), q(720, 3_000)).await;
        assert_eq!(slot(st).await, "hsingle");
        for pack in [None, q(720, 0), q(0, 8_000)] {
            let st = run_pack_gate_q(q(720, 3_000), pack.clone()).await;
            assert_eq!(
                slot(st).await,
                "hsingle",
                "{pack:?}: an unknown pack never steals it at the same or a lower resolution"
            );
        }
        // The points come first, as dedup ranks copies: a 1080p pack whose source is untagged
        // outranks a 720p single.
        let st = run_pack_gate_q(q(720, 3_000), q(1080, 0)).await;
        assert_eq!(slot(st).await, "hpack");
    }

    /// Seed `hash` as an owned movie record of [`req`] with its authoritative id and the film's
    /// selection slot, plus an unrelated title's slot that must survive.
    async fn seed_owned_with_slot(st: &Store, hash: &str, status: OwnedStatus) {
        st.put_owned(
            hash.into(),
            TitleCopy {
                request: req(),
                origin: Origin::Fetched,
                added_at: 1,
                status,
                provides: vec![],
                quality: None,
            },
        )
        .await
        .unwrap();
        st.put_authoritative(hash.into(), meta()).await.unwrap();
        for (slot, h) in [
            (crate::store::movie_slot(27205), hash),
            (crate::store::movie_slot(4242), "other"),
        ] {
            st.put_selection(
                slot,
                crate::store::SelectionEntry {
                    hash: h.into(),
                    file_path: format!("{h}.mkv"),
                },
            )
            .await
            .unwrap();
        }
    }

    /// Assert `hash`'s owned record, authoritative id and slot are all gone, and the other title's
    /// slot kept.
    async fn assert_forgotten(st: &Store, hash: &str) {
        assert!(st.get_owned(hash.into()).await.is_none(), "owned row");
        assert!(
            st.authoritative_meta(hash.into()).await.is_none(),
            "authoritative id"
        );
        assert!(
            st.get_selection(crate::store::movie_slot(27205))
                .await
                .is_none(),
            "the film's slot"
        );
        assert_eq!(
            st.get_selection(crate::store::movie_slot(4242))
                .await
                .map(|e| e.hash),
            Some("other".to_string()),
            "another title's slot is untouched"
        );
    }

    /// A reaped torrent's owned row, authoritative id and slots go in ONE commit after the
    /// blacklist entry, so a write failure can't leave a slot serving a forgotten record (or an
    /// authoritative id for one): with only two commits let through, all three are gone. The mark
    /// that the hash was removed is written in that same commit.
    #[tokio::test]
    async fn fail_and_reacquire_forgets_the_record_in_one_commit() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        seed_owned_with_slot(&st, "h1", OwnedStatus::Pending).await;
        let rec = st.get_torrent("h1".into()).await.unwrap();
        let settling = Settling {
            rec: &rec,
            req: req(),
            holds_title: true,
            pick: None,
            numbering: None,
        };
        let eng = engine(
            Arc::new(MockProvider::default()),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st,
        );
        switch.arm_after(2, per_commit); // the blacklist entry, then the forget
        assert!(
            eng.fail_and_reacquire(
                &eng.config.get(),
                "h1",
                &["tid_h1"],
                &settling,
                Removal::Blacklisted("Dead")
            )
            .await
        );
        switch.disarm();
        let st = switch.reopen();
        assert!(st.blacklist_newest_at_by_hash(&[]).await.contains_key("h1"));
        assert_forgotten(&st, "h1").await;
        assert!(st.removed_hashes().await.contains_key("h1"));
    }

    /// The lapsed record `acquire` reaps for the same slot is forgotten in one commit too.
    #[tokio::test]
    async fn reap_lapsed_superseded_forgets_the_record_in_one_commit() {
        let (st, switch) = crate::store::fail_writes::fail_after_arm_store();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&st, &switch).await;
        seed_owned_with_slot(&st, "hold", OwnedStatus::Verified).await;
        let eng = engine(
            Arc::new(MockProvider::default()),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st,
        );
        switch.arm_after(1, per_commit);
        let present: std::collections::HashSet<String> = ["hnew".to_string()].into();
        eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
            .await;
        switch.disarm();
        assert_forgotten(&switch.reopen(), "hold").await;
    }

    /// Ruling 30 of the releases plan: a pick swapped in, its request gone, whose torrent then left
    /// the account, is not kept by its mark. The reap forgets the record, the mark goes with its
    /// slot (rule 20), and the replacement takes the slot with no mark standing over it.
    #[tokio::test]
    async fn reap_lapsed_superseded_forgets_a_swapped_in_pick_whose_torrent_left() {
        let st = store();
        seed_owned_with_slot(&st, "hold", OwnedStatus::Verified).await;
        let slot = crate::store::movie_slot(27205);
        st.put_slot_picks(vec![(
            slot.clone(),
            crate::selection::fixtures::mark("hold"),
        )])
        .await
        .unwrap();
        assert!(st.try_pick_requests().await.unwrap().is_empty());
        let eng = engine(
            Arc::new(MockProvider::default()),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let present: std::collections::HashSet<String> = ["hnew".to_string()].into();
        eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
            .await;

        assert!(st.get_torrent("hold".into()).await.is_none());
        assert!(st.get_selection(slot.clone()).await.is_none());
        assert!(st.try_live_slot_picks().await.unwrap().is_empty());
        st.put_selection(
            slot.clone(),
            crate::store::SelectionEntry {
                hash: "hnew".into(),
                file_path: "new.mkv".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            st.get_selection(slot).await.map(|e| e.hash),
            Some("hnew".to_string())
        );
        assert!(st.try_live_slot_picks().await.unwrap().is_empty());
    }

    /// Carried item 2 of the releases plan (rule 20), with ruling 30, at `acquire`'s reap of a
    /// lapsed copy: a copy a pick still open names stays, since the pick job bounds that pick
    /// (ruling 27); once the pick has failed, the lapsed copy is forgotten with its slot.
    #[tokio::test]
    async fn reap_lapsed_superseded_keeps_a_copy_an_open_pick_names() {
        let st = store();
        seed_owned_with_slot(&st, "hold", OwnedStatus::Verified).await;
        let eng = engine(
            Arc::new(MockProvider::default()),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let reap = |present: &[&str]| {
            let present: std::collections::HashSet<String> =
                present.iter().map(|h| h.to_string()).collect();
            let eng = &eng;
            async move {
                eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
                    .await
            }
        };

        let open = crate::picking::PickRequest {
            scope: crate::picking::PickScope {
                title: crate::torrents::TitleRef {
                    kind: MediaKind::Movie,
                    tmdb_id: 27205,
                },
                episode: None,
            },
            hash: "hold".into(),
            holds: crate::release::Holds::Film,
            passed_over: vec![],
            by: "u1".into(),
            by_name: "Admin".into(),
            at: 1,
            state: crate::picking::PickState::Waiting,
            fetch_retakes: 0,
            check_put_off_at: None,
        };
        st.put_pick_request(open.clone()).await.unwrap();
        reap(&["hnew", "hold"]).await;
        assert!(st.get_torrent("hold".into()).await.is_some());
        reap(&["hnew"]).await;
        assert!(
            st.get_torrent("hold".into()).await.is_some(),
            "an open pick keeps a lapsed copy"
        );
        for state in [
            crate::picking::PickState::Fetching { since: 1 },
            crate::picking::PickState::Checking,
        ] {
            let now = st
                .try_pick_requests()
                .await
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            assert!(st.set_pick_state(&now, state).await.unwrap());
            reap(&["hnew"]).await;
            assert!(st.get_torrent("hold".into()).await.is_some());
        }
        let open = st
            .try_pick_requests()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        let failed = crate::picking::PickState::Failed {
            reason: "Gone".into(),
            at: 2,
        };
        assert!(st.set_pick_state(&open, failed).await.unwrap());
        reap(&["hnew"]).await;
        assert!(
            st.get_torrent("hold".into()).await.is_none(),
            "named by no pick, a lapsed copy is forgotten"
        );
    }

    /// Ruling 29: a reap that cannot read the picks forgets nothing.
    #[tokio::test]
    async fn reap_lapsed_superseded_forgets_nothing_while_the_picks_cannot_be_read() {
        let st = store();
        seed_owned_with_slot(&st, "hold", OwnedStatus::Verified).await;
        st.make_json_table_unreadable("pick_requests");
        let eng = engine(
            Arc::new(MockProvider::default()),
            Arc::new(MockScraper::default()),
            Arc::new(OkValidator(true)),
            Arc::new(CannedProber(Ok(vec![]))),
            st.clone(),
        );
        let present: std::collections::HashSet<String> = ["hnew".to_string()].into();
        eng.reap_lapsed_superseded(&req(), "hnew", &present, Duration::from_secs(600))
            .await;
        assert!(st.get_torrent("hold".into()).await.is_some());
    }

    const MONEY_HEIST: u64 = 71446;

    /// A request DMM fetched for Money Heist's TMDB episode `(season, episode)`.
    fn money_heist_req(season: u32, episode: u32) -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt6468322".into(),
            tmdb_id: MONEY_HEIST,
            season: Some(season),
            ..series_req_for(episode)
        }
    }

    /// `observe` settles the release `hp` of `paths`, fetched for Money Heist's TMDB episode
    /// `(season, episode)` while the show's translation is in force, with `validator` checking it.
    async fn observe_money_heist(
        paths: &[&str],
        (season, episode): (u32, u32),
        validator: Arc<RecordingValidator>,
    ) -> (Store, Arc<MockProvider>) {
        let st = store();
        let row = crate::numbering::fixtures::row_in_force(
            "tt6468322",
            crate::numbering::fixtures::money_heist(),
        );
        st.put_numbering(MONEY_HEIST, row).await.unwrap();
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request: money_heist_req(season, episode),
                origin: Origin::Fetched,
                added_at: now_secs() - 3_600,
                status: OwnedStatus::Pending,
                provides: vec![(season, episode)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            resolve_by_link: true,
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                filename: "Money.Heist.1080p".into(),
                status: "downloaded".into(),
                files: paths
                    .iter()
                    .enumerate()
                    .map(|(id, path)| TorrentFile {
                        id: id as u32,
                        path: (*path).into(),
                        bytes: 1_000_000_000,
                        selected: 1,
                    })
                    .collect(),
                links: (0..paths.len())
                    .map(|i| format!("https://cdn/f{i}"))
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let eng = engine(
            provider.clone(),
            Arc::new(MockScraper::default()),
            validator,
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        (st, provider)
    }

    /// Every episode file of Money Heist's search seasons `seasons`, as the search numbers them.
    fn money_heist_files(seasons: &[(u32, u32)]) -> Vec<String> {
        seasons
            .iter()
            .flat_map(|&(season, episodes)| {
                (1..=episodes)
                    .map(move |e| format!("Money.Heist.1080p/Money.Heist.S{season:02}E{e:02}.mkv"))
            })
            .collect()
    }

    /// Rule 8 of the numbering design: a release found under the search's number for the TMDB
    /// episode asked for is read in the search's numbering. Its file `S05E09` is TMDB's S03E09, so
    /// it is checked under the number its name gives, verified, and slotted on TMDB's episode.
    #[tokio::test]
    async fn an_episode_found_under_the_searchs_number_is_verified_and_slotted() {
        const FILE: &str = "Money.Heist.S05E09.1080p.mkv";
        let validator = Arc::new(RecordingValidator::default());
        let (st, provider) = observe_money_heist(&[FILE], (3, 9), validator.clone()).await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("the release is kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(rec.provides, vec![(3, 9)]);
        assert_eq!(
            st.get_selection(crate::store::episode_slot(MONEY_HEIST, 3, 9))
                .await
                .unwrap()
                .file_path,
            FILE
        );
        assert_eq!(
            validator.seen.lock().unwrap().clone(),
            vec![(FILE.to_string(), "Money.Heist.1080p".to_string())]
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(
            !st.is_blacklisted(MediaKind::Series, MONEY_HEIST, "hp".into())
                .await
        );
    }

    /// Another show's file in the release is read apart from the show's own files, as the placing
    /// reads it: its number, which the search lacks, does not send the show's files to TMDB's
    /// numbering.
    #[tokio::test]
    async fn a_release_holding_another_shows_file_is_read_in_its_own_shows_numbering() {
        const FILE: &str = "Money.Heist.S05E09.1080p.mkv";
        let validator = Arc::new(RecordingValidator::default());
        let (st, provider) = observe_money_heist(
            &[FILE, "Other.Show.S10E01.1080p.mkv"],
            (3, 9),
            validator.clone(),
        )
        .await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("the release is kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(
            st.get_selection(crate::store::episode_slot(MONEY_HEIST, 3, 9))
                .await
                .unwrap()
                .file_path,
            FILE
        );
        assert_eq!(
            validator.seen.lock().unwrap().clone(),
            vec![(FILE.to_string(), "Money.Heist.1080p".to_string())]
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
        assert!(
            !st.is_blacklisted(MediaKind::Series, MONEY_HEIST, "hp".into())
                .await
        );
    }

    /// The title check is asked for the episode the file's name gives, not TMDB's number for it.
    #[tokio::test]
    async fn the_title_check_is_asked_for_the_number_the_name_gives() {
        #[derive(Default)]
        struct Asked(std::sync::Mutex<Vec<(Option<u32>, Option<u32>)>>);
        #[async_trait]
        impl TitleValidator for Asked {
            async fn validate(
                &self,
                _f: &str,
                _n: &str,
                _t: u64,
                _k: MediaKind,
                season: Option<u32>,
                episode: Option<u32>,
            ) -> TitleCheck {
                self.0.lock().unwrap().push((season, episode));
                TitleCheck::Match
            }
        }
        let st = store();
        let row = crate::numbering::fixtures::row_in_force(
            "tt6468322",
            crate::numbering::fixtures::money_heist(),
        );
        st.put_numbering(MONEY_HEIST, row).await.unwrap();
        st.put_owned(
            "hp".into(),
            TitleCopy {
                request: money_heist_req(3, 9),
                origin: Origin::Fetched,
                added_at: now_secs() - 3_600,
                status: OwnedStatus::Pending,
                provides: vec![(3, 9)],
                quality: None,
            },
        )
        .await
        .unwrap();
        let provider = Arc::new(MockProvider {
            resolve_by_link: true,
            torrent_info: Some(TI {
                id: "tid_hp".into(),
                hash: "hp".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Money.Heist.S05E09.1080p.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/f0".into()],
                ..Default::default()
            }),
            ..Default::default()
        });
        let asked = Arc::new(Asked::default());
        let eng = engine(
            provider,
            Arc::new(MockScraper::default()),
            asked.clone(),
            Arc::new(RecordingProber::default()),
            st.clone(),
        );
        eng.observe(&[torrent("tid_hp", "hp", "downloaded", 100.0)])
            .await;
        assert_eq!(asked.0.lock().unwrap().clone(), vec![(Some(5), Some(9))]);
    }

    /// A complete set of Money Heist is in the search's numbering, in which TMDB's S01E01 is no
    /// file's episode: fetched for S01E01, it is refused as a release of another episode is.
    #[tokio::test]
    async fn a_complete_set_fetched_for_an_episode_the_search_lacks_is_refused() {
        let files = money_heist_files(&[(1, 13), (2, 9), (3, 8), (4, 8), (5, 10)]);
        let paths: Vec<&str> = files.iter().map(String::as_str).collect();
        let validator = Arc::new(RecordingValidator::default());
        let (st, provider) = observe_money_heist(&paths, (1, 1), validator).await;
        assert!(st.get_owned("hp".into()).await.is_none());
        assert!(
            st.is_blacklisted(MediaKind::Series, MONEY_HEIST, "hp".into())
                .await
        );
        assert_eq!(
            *provider.deleted.lock().unwrap(),
            vec!["tid_hp".to_string()]
        );
    }

    /// A pack of the search's seasons 1 and 2 alone names only numbers TMDB lists, so fetched for
    /// TMDB's S01E01, which the search lacks, it is read as named.
    #[tokio::test]
    async fn a_pack_fetched_for_an_episode_the_search_lacks_is_read_as_named() {
        let files = money_heist_files(&[(1, 13), (2, 9)]);
        let paths: Vec<&str> = files.iter().map(String::as_str).collect();
        let validator = Arc::new(RecordingValidator::default());
        let (st, provider) = observe_money_heist(&paths, (1, 1), validator).await;
        let rec = st
            .get_owned("hp".into())
            .await
            .expect("the release is kept");
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert_eq!(
            st.get_selection(crate::store::episode_slot(MONEY_HEIST, 1, 1))
                .await
                .unwrap()
                .file_path,
            files[0]
        );
        assert!(provider.deleted.lock().unwrap().is_empty());
    }
}
