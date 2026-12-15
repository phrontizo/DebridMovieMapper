use crate::acquire::AcquisitionEngine;
use crate::app_state::AppState;
use crate::error::AppError;
use crate::placing::Placing;
use crate::provider::DebridProvider;
use crate::rd_client::Torrent;
use crate::repair::RepairManager;
use crate::scraper::MediaKind;
use crate::store::{AcquireRequest, OwnedStatus, Store};
use crate::tmdb_client::TmdbClient;
use crate::torrents::{Files, HeldTitle, Origin, Placed, TitleCopy, TorrentRecord};
use crate::vfs::{DebridVfs, MediaMetadata, MediaType, ShownTorrent};
use crate::wanted::Lister;
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

/// How long a torrent whose files a TMDB outage left unplaced waits before they are placed again
/// (rule 15). Every attempt during an outage spends the TMDB retry budget (~2.5 min per search
/// stage), so retrying it on every scan tick would stall the scan loop for the length of the
/// outage. Within one tick, the first such failure also stops the tick's other placings from
/// asking TMDB (the breaker [`crate::placing::place_torrent`] takes), so a tick costs one retry
/// budget however many are due. A torrent whose files are back after it listed none, but that
/// TMDB could not place, waits this long too ([`refresh_fileless_infos`]).
const TMDB_RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// How long the scan loop waits, after a fetch that still found none, before asking the provider
/// again for the files of a `downloaded` torrent whose cached listing shows no emittable video file
/// (see `scan_tick`). TorBox can report a finished torrent with no files (a lapsed entry, or a
/// transient `files: null`), and the listing is otherwise fetched once per torrent id and kept for
/// good, so the torrent's files would never be placed or shown after they came back. An hour keeps
/// an account of genuinely lapsed entries to a few requests a minute.
const INFO_REFRESH_AFTER: Duration = Duration::from_secs(60 * 60);

/// How long after the scan loop first notices such a torrent (in this process: the schedule is
/// in-memory, so a restart notices them all again) it asks for its files the first time. Short, so
/// a transient `files: null` on a just-added torrent keeps it out of the VFS for minutes, not an
/// hour; [`MAX_INFO_REFRESHES_PER_TICK`] still bounds a library of lapsed entries.
const FIRST_INFO_REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);

/// At most this many such refreshes per tick (the rest wait for a later one), so a library of
/// lapsed entries never holds a tick up for long.
const MAX_INFO_REFRESHES_PER_TICK: usize = 10;

/// What a torrent whose files have not been placed holds: no title and no file.
fn nothing_placed() -> Placed {
    Placed {
        titles: Vec::new(),
        files: Vec::new(),
    }
}

/// The name the tree shows a torrent under while none of its listed files is placed on a title or
/// beside one (`ShownTorrent::fallback`): its record's primary title ([`TorrentRecord::primary`]),
/// else what a TMDB search that finds nothing gives the torrent
/// ([`crate::identification::fallback_metadata`]), so its folder is not renamed when TMDB answers.
fn fallback_of(
    info: &crate::rd_client::TorrentInfo,
    record: Option<&TorrentRecord>,
) -> MediaMetadata {
    record
        .and_then(TorrentRecord::primary)
        .map(HeldTitle::metadata)
        .unwrap_or_else(|| crate::identification::fallback_metadata(info))
}

/// Rule 4: each file of `record` that gives a title's copy its quality
/// ([`TorrentRecord::quality_files`]), that `known` does not hold and that has no quality yet,
/// takes the quality of its own file ([`mirror_quality`]). Those are the files placed as the film
/// or on the show's episodes, and the files beside a show none of whose files is placed on an
/// episode (ruling 15), as the conversion of a version 9 record gives them a quality. A record
/// whose files are unread has none.
fn give_new_copies_quality(
    info: &crate::rd_client::TorrentInfo,
    record: &mut TorrentRecord,
    known: &Placed,
    prefs: &crate::config::QualityPrefs,
) {
    let known: std::collections::HashSet<&str> =
        known.files.iter().map(|f| f.path.as_str()).collect();
    let copies: std::collections::BTreeSet<usize> = record
        .titles
        .iter()
        .flat_map(|t| record.quality_files(t.kind, t.tmdb_id))
        .collect();
    let Files::Read(files) = &mut record.files else {
        return;
    };
    for i in copies {
        let copy = &mut files[i];
        if copy.quality.is_some() || known.contains(copy.path.as_str()) {
            continue;
        }
        if let Some(file) = info.files.iter().find(|f| f.path == copy.path) {
            copy.quality = Some(mirror_quality(info, file, prefs));
        }
    }
}

/// What a scan tick places torrents' files with: the store that holds their records, TMDB, the
/// quality preferences a new copy's quality is read under, the tick's TMDB circuit breaker
/// (`tmdb_down`, which [`crate::placing::place_torrent`] reads and sets), the hashes DMM removed
/// within the listing's lag ([`removed_since`]) and every release's corrections, by its lowercased
/// hash, read once for the tick ([`Store::try_all_corrections`]).
struct Placer<'a> {
    store: &'a Store,
    tmdb: &'a TmdbClient,
    prefs: &'a crate::config::QualityPrefs,
    tmdb_down: &'a std::sync::atomic::AtomicBool,
    removed_lately: &'a std::collections::HashSet<String>,
    corrections: &'a crate::corrections::AllCorrections,
}

impl Placer<'_> {
    /// The corrections of the release whose lowercased hash is `hash`.
    fn corrections_of(&self, hash: &str) -> &[crate::corrections::Correction] {
        self.corrections
            .by_hash
            .get(hash)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

/// Why [`place_listed`] placed and wrote nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unplaced {
    /// TMDB could not be asked, a search having failed now or earlier in the tick
    /// ([`Placing::TmdbUnavailable`]).
    TmdbUnavailable,
    /// A correction of the release finds no listed file while a file is listed with no size yet
    /// ([`Placing::SizesUnknown`]).
    SizesUnknown,
    /// The release's corrections could not be read: its row does not decode, so none of its files
    /// is placed until it reads again.
    CorrectionsUnread,
}

/// Rule 9 for one listed torrent whose files are to be placed, with rules 13 and 16. Its files are
/// placed with the request its record's `fetched_for` names (`TorrentRecord::request_for`, the
/// request `observe` checks the fetch by), with what is known of them as `known`: the record's
/// placements, else what the scan remembers placing of a torrent with no record (`remembered`),
/// and with the release's corrections, which decide for the files they name (rule 6 of the re-match
/// design). A record then takes what placing gave, each new copy with the quality of its own file
/// ([`give_new_copies_quality`]): one whose files were unread through [`Store::place_unread`], its
/// status unchanged, and one whose files are read through [`Store::replace_files`], which writes
/// only a change. A torrent with no record is left to the account mirror, and one that DMM removed
/// within the listing's lag is not placed afresh (ruling 9): what the scan remembers of it comes
/// back as it is. A release whose corrections row does not decode has none of its files placed
/// ([`Unplaced::CorrectionsUnread`]). An [`Unplaced`] error says why nothing was placed; nothing
/// is written then.
async fn place_listed(
    placer: &Placer<'_>,
    info: &crate::rd_client::TorrentInfo,
    record: Option<&TorrentRecord>,
    remembered: Option<&Placed>,
) -> Result<Placed, Unplaced> {
    let hash = info.hash.to_ascii_lowercase();
    if placer.corrections.unreadable.contains(&hash) {
        return Err(Unplaced::CorrectionsUnread);
    }
    if record.is_none() && placer.removed_lately.contains(&hash) {
        return Ok(remembered.cloned().unwrap_or_else(nothing_placed));
    }
    let request = record.and_then(|rec| {
        let wanted = rec.fetched_for?;
        rec.request_for(wanted.kind, wanted.tmdb_id)
    });
    let known = match record {
        Some(rec) => rec.placed().unwrap_or_else(nothing_placed),
        None => remembered.cloned().unwrap_or_else(nothing_placed),
    };
    let placed = match crate::placing::place_torrent(
        info,
        request.as_ref(),
        &known,
        placer.corrections_of(&hash),
        placer.tmdb,
        placer.tmdb_down,
    )
    .await
    {
        Placing::Done(placed) => placed,
        Placing::TmdbUnavailable => return Err(Unplaced::TmdbUnavailable),
        Placing::SizesUnknown => return Err(Unplaced::SizesUnknown),
    };
    let Some(rec) = record else {
        return Ok(placed);
    };
    // The record as it holds the placing, so its copies are read as the store will read them.
    let mut placed_record = TorrentRecord {
        origin: rec.origin,
        added_at: rec.added_at,
        first_written: rec.first_written,
        status: rec.status,
        fetched_for: rec.fetched_for,
        shown_only: rec.shown_only,
        titles: placed.titles.clone(),
        files: Files::Read(placed.files.clone()),
        re_added: rec.re_added,
    };
    give_new_copies_quality(info, &mut placed_record, &known, placer.prefs);
    let placed = placed_record.placed().unwrap_or(placed);
    let written = if rec.files_read() {
        placer
            .store
            .replace_files(hash.clone(), placed.clone())
            .await
    } else {
        placer
            .store
            .place_unread(hash.clone(), placed.clone())
            .await
    };
    if let Err(e) = written {
        warn!("scan: recording the placed files of {} failed: {}", hash, e);
    }
    Ok(placed)
}

/// How a scan tick shows a listed `downloaded` torrent whose listing it holds, before anything
/// asks TMDB ([`listed_torrent`]).
enum Listed {
    /// As it is: from its record, from what the scan remembers of it, or with nothing placed.
    Shown(Box<ShownTorrent>),
    /// Its files are to be placed ([`place_listed`]).
    ToPlace,
    /// Not shown (ruling 9).
    Hidden,
}

/// Rules 6, 7 and 9 for a listed torrent whose listing is `info`. A record whose files are read
/// shows them, and nothing asks TMDB. A record whose files are unread has them placed, as has a
/// torrent with no record whose placing the scan does not remember (`remembered`). A torrent whose
/// listing shows no video file is shown with nothing placed, and placed once its files are back
/// ([`refresh_fileless_infos`]). A torrent with no record that DMM removed within the listing's
/// lag (`removed_lately`, [`removed_since`]) is never placed afresh: it is shown only while the
/// scan remembers it.
fn listed_torrent(
    info: crate::rd_client::TorrentInfo,
    record: Option<&TorrentRecord>,
    remembered: Option<&Placed>,
    removed_lately: bool,
) -> Listed {
    let fileless = crate::vfs::emittable_video_files(&info).is_empty();
    let placed = match (record, remembered) {
        (Some(rec), _) => match rec.placed() {
            Some(placed) => placed,
            None if fileless => nothing_placed(),
            None => return Listed::ToPlace,
        },
        (None, Some(placed)) if removed_lately || !placed.files.is_empty() => placed.clone(),
        (None, None) if removed_lately => return Listed::Hidden,
        (None, _) if fileless => nothing_placed(),
        (None, _) => return Listed::ToPlace,
    };
    Listed::Shown(Box::new(ShownTorrent {
        fallback: fallback_of(&info, record),
        info,
        placed,
    }))
}

/// What became of a torrent of a scan tick's batch, whose listing the tick read or whose files it
/// placed.
enum Read {
    /// Shown, with its files placed or, when its listing shows no video file, with none placed.
    Shown(ShownTorrent),
    /// TMDB could not be asked: shown with nothing placed, under its fallback, and placed again
    /// after [`TMDB_RETRY_AFTER`] (rule 15).
    TmdbUnavailable(ShownTorrent),
    /// Not placed, as the tick could not read the corrections, or its release's row does not
    /// decode ([`Unplaced::CorrectionsUnread`]): kept with nothing placed, with its listing kept,
    /// and placed by the next tick that can read them. The tree serves none of it
    /// ([`served_torrents`]).
    CorrectionsUnread(ShownTorrent),
    /// Not placed, as a correction of it waits for a file's size ([`Unplaced::SizesUnknown`]):
    /// shown with nothing placed, under its fallback, with its listing kept, and read again on the
    /// backoff of [`refresh_fileless_infos`].
    SizesUnknown(ShownTorrent),
    /// Not shown (ruling 9).
    Hidden,
}

/// The hashes DMM removed (the reconcile job, a fetch that deletes its add again, dedup, `observe`,
/// or the upgrade pass) at or after `listing_at`, the time a scan tick asked for its listing, or
/// at most [`MIRROR_REMOVAL_LAG_SECS`] before it (`Store::removed_hashes`): that
/// listing may predate the delete, or lag it (TorBox's lags by tens of seconds), so a torrent it
/// shows may already be gone.
pub(crate) async fn removed_since(
    store: &Store,
    listing_at: u64,
) -> std::collections::HashSet<String> {
    store
        .removed_hashes()
        .await
        .into_iter()
        .filter(|(_, at)| listing_at <= at.saturating_add(MIRROR_REMOVAL_LAG_SECS))
        .map(|(hash, _)| hash)
        .collect()
}

/// Blacklist entries older than this are pruned (the table is otherwise append-only). A rejected
/// hash becomes eligible to retry again after the TTL — long enough that a wrong-title/corrupt hash
/// isn't re-tried constantly, short enough to bound the table and let a later better release through.
const BLACKLIST_TTL_SECS: u64 = 30 * 86_400;

/// What the scan loop logs at warn at start-up and once a day while first-start setup is not
/// finished.
const SETUP_PENDING: &str = "First-start setup is not finished: nothing is fetched, upgraded or \
                             removed until an admin finishes it at /ui.";

/// How long a removal is kept for the account mirror (`Store::removed_hashes`): one day.
const REMOVED_HASH_TTL_SECS: u64 = 86_400;

/// How long after a removal the account mirror still refuses the removed hash: the provider's
/// listing can lag a delete as it lags an add, so a listing fetched this soon after it may still
/// show the deleted torrent. The upgrade engine's figure for the same lag.
const MIRROR_REMOVAL_LAG_SECS: u64 = crate::upgrade::STAGING_LISTING_LAG_SECS;

// The daily prune must keep a removal mark for at least the lag window the mirror reads it for.
const _: () = assert!(REMOVED_HASH_TTL_SECS > MIRROR_REMOVAL_LAG_SECS);

/// How many wholesale-empty provider listings in a row it takes, while torrents were known, before
/// the scan loop accepts that the account really is empty.
const EMPTY_LISTINGS_BEFORE_TRUSTED: u32 = 3;

/// How long the listing must have stayed empty (since the first of those empty listings) before the
/// scan loop accepts it, whatever `SCAN_INTERVAL_SECS` is: three ticks are only 20 s at the 10 s
/// minimum interval, too short to ride out a provider glitch.
const MIN_EMPTY_DURATION: Duration = Duration::from_secs(10 * 60);

/// Whether this tick's provider listing is a suspect wholesale-empty one: `observe`, the mirror
/// reaper and the selection repoint already distrust a spurious empty-but-OK listing (a provider
/// glitch), and acting on it would empty the VFS (every title vanishes from WebDAV and Jellyfin is
/// told the whole library was deleted), drop the listing cache (the next good tick asks the debrid
/// service for every torrent's files again) and make every owned title read as lapsed. So
/// while torrents were known (`known > 0`), an empty listing is accepted only once it has been seen
/// [`EMPTY_LISTINGS_BEFORE_TRUSTED`] times in a row (`consecutive_empty` counts this one) AND the
/// listing has been empty for at least [`MIN_EMPTY_DURATION`] (`empty_for`, measured from the first
/// empty listing of the run).
fn empty_listing_is_suspect(
    listing_empty: bool,
    known: usize,
    consecutive_empty: u32,
    empty_for: Duration,
) -> bool {
    listing_empty
        && known > 0
        && (consecutive_empty < EMPTY_LISTINGS_BEFORE_TRUSTED || empty_for < MIN_EMPTY_DURATION)
}

/// Note `listing`, fetched at `listing_at`, in `unfinished`, which keeps since when each unfinished
/// torrent has been stuck, and store the changes it returns, behind the changes an earlier failed
/// write left (`None`: a listing not to note, whose tick still writes those). A failed write is
/// logged at warn and its changes are kept to be written again, and the scan goes on.
async fn note_unfinished(
    store: &Store,
    unfinished: &crate::unfinished::Unfinished,
    listing: Option<&[Torrent]>,
    listing_at: u64,
) {
    let mut changes = unfinished.take_unwritten();
    if let Some(torrents) = listing {
        changes.extend(unfinished.note_listing(torrents, listing_at));
    }
    if changes.is_empty() {
        return;
    }
    if let Err(e) = store.apply_stuck_changes(changes.clone()).await {
        warn!(
            "scan: the stuck times of unfinished torrents could not be stored, so {} change(s) wait for the next scan: {e}",
            changes.len()
        );
        unfinished.keep_unwritten(changes);
    }
}

/// Sleep until the next scan tick: `SCAN_INTERVAL_SECS`, read from `config` as the wait starts. A
/// change on `changed` that gives a new interval waits that out from the change, and a change of
/// `nudge` (`AppState::scan_nudge`) ends the wait at once (`scheduler::wait_interval`). `false` when
/// shutdown was requested meanwhile.
async fn sleep_until_next_scan(
    config: &crate::config::ConfigHandle,
    changed: &mut tokio::sync::watch::Receiver<u64>,
    nudge: &mut tokio::sync::watch::Receiver<u64>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    info!(
        "Scan task: sleeping {}s until next scan",
        config.get().scan_interval_secs
    );
    let interval = || Duration::from_secs(config.get().scan_interval_secs);
    if crate::scheduler::wait_interval(interval, changed, nudge, shutdown).await {
        return true;
    }
    info!("Scan task: shutdown requested, exiting");
    false
}

/// The scan loop: a [`scan_tick`] at once, then one each `SCAN_INTERVAL_SECS` or at a nudge. Each
/// tick holds the run gate (`AppState::run_gate`) from its start to its end, so no switch to another
/// debrid account comes between its listing and what it writes or deletes. A tick that finds the
/// account changed since the last one (`Connections::account_changes`) first starts from an empty
/// scan state, as a fresh process would ([`start_scan_state`]), so nothing it remembers by an old
/// id survives.
pub async fn run_scan_loop(app: AppState, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let mut state = start_scan_state(&app).await;
    info!("Scan task: running initial scan immediately");
    let mut changed = app.config.changed();
    let mut nudge = app.scan_nudge.subscribe();
    loop {
        if *shutdown.borrow() {
            info!("Scan task: shutdown requested, exiting");
            return;
        }
        // This tick covers every nudge so far; one that comes while it runs is seen afterwards.
        nudge.mark_unchanged();
        let run = app.run_gate.run().await;
        if state.account_changes != app.connections.account_changes() {
            info!("Scan task: the debrid account changed; this scan starts afresh");
            state = start_scan_state(&app).await;
        }
        let end = scan_tick(&app, &mut state, &mut shutdown).await;
        drop(run);
        if let TickEnd::Shutdown = end {
            return;
        }
        if !sleep_until_next_scan(&app.config, &mut changed, &mut nudge, &mut shutdown).await {
            return;
        }
    }
}

/// The scan loop's state at start-up, or after a change of account: the cached listings, each with
/// the placements its torrent's record holds (none for a record whose files are unread, or a
/// torrent with no record), with the VFS pre-populated from them ([`prepopulate_vfs`]) in the
/// episode naming the previous process served, which the state keeps as the naming served
/// (`ScanState::served_names`). With nothing cached the tree is left as it is and no naming is
/// served yet. The count of account changes is read before the listings, so a change that lands
/// meanwhile is found at the next tick.
async fn start_scan_state(app: &AppState) -> ScanState {
    let account_changes = app.connections.account_changes();
    let infos = app.store.load_all_infos().await;
    let records: HashMap<String, TorrentRecord> =
        app.store.all_torrents().await.into_iter().collect();
    let mut persisted: HashMap<String, (crate::rd_client::TorrentInfo, Placed)> = HashMap::new();
    let mut shown = Vec::with_capacity(infos.len());
    for (id, info) in infos {
        let record = records.get(&info.hash.to_ascii_lowercase());
        let placed = record
            .and_then(TorrentRecord::placed)
            .unwrap_or_else(nothing_placed);
        shown.push(ShownTorrent {
            fallback: fallback_of(&info, record),
            info: info.clone(),
            placed: placed.clone(),
        });
        persisted.insert(id, (info, placed));
    }
    let mut served_names = None;
    if !persisted.is_empty() {
        info!(
            "Loaded {} cached torrent listings from the database.",
            persisted.len()
        );
        // Pre-populate the VFS from persisted data so the first scan's diff
        // only captures genuinely new/changed content, not the entire library.
        served_names = prepopulate_vfs(app, &shown).await;
        if served_names.is_some() {
            info!("Pre-populated VFS with {} persisted entries", shown.len());
        }
    }
    ScanState {
        served_names,
        account_changes,
        ..ScanState::new(persisted)
    }
}

/// What the scan loop carries from one [`scan_tick`] to the next.
struct ScanState {
    /// What the scan last showed of each listed torrent, by torrent id: its listing and what its
    /// files are placed on (the cached listings and the records' placements are loaded at
    /// start-up).
    seen_torrents: HashMap<String, (crate::rd_client::TorrentInfo, Placed)>,
    /// Torrents whose files a TMDB outage left unplaced, of which nothing is recorded or cached
    /// (rule 15): their listing and when to place their files again.
    tmdb_retry: HashMap<String, (tokio::time::Instant, crate::rd_client::TorrentInfo)>,
    /// When the last daily prune tick started, `None` before the first: the start-up tick is one,
    /// and the next is the first tick that starts a day or more after it by the clock
    /// ([`PRUNE_EVERY`]), whatever the scan interval did meanwhile.
    last_prune_at: Option<tokio::time::Instant>,
    /// Consecutive wholesale-empty listings, and when the first of them came (see
    /// `empty_listing_is_suspect`).
    consecutive_empty: u32,
    first_empty_at: Option<tokio::time::Instant>,
    /// The daily maintenance that needs a trusted listing (the mirror-record reaper and the IMDB
    /// backfill) is due: set on the prune tick, cleared once it has run. A failed or suspect
    /// listing on the prune tick leaves it due, so the next trusted listing runs it instead of the
    /// next day's.
    maintenance_due: bool,
    /// The account-mirror records the daily maintenance found absent from its listing (lowercased
    /// hashes), waiting for the next trusted listing to confirm they are gone before the reaper
    /// drops them (see [`reap_absent_mirror_owned`]). Taken by that next listing.
    reap_candidates: Option<std::collections::HashSet<String>>,
    /// Listed `downloaded` torrents whose cached listing shows no emittable video file, by torrent
    /// id: when to fetch their files again ([`FIRST_INFO_REFRESH_AFTER`] after one is first
    /// noticed, then [`INFO_REFRESH_AFTER`] after a fetch that fails or still finds none, or
    /// [`TMDB_RETRY_AFTER`] after one whose files are back but that TMDB could not place).
    info_refresh: HashMap<String, tokio::time::Instant>,
    /// The episode naming the tree was last built in: by the start-up pre-populate
    /// ([`start_scan_state`]), then by each VFS update of a tick ([`update_tick_vfs`]). `None`
    /// until the tree is first built. Each tick compares the configured naming with it
    /// ([`tick_episode_names`]), so a tick's decision never reads the store, and a failed read of
    /// it cannot make a tick rename the library.
    served_names: Option<crate::vfs::EpisodeNames>,
    /// A change of episode naming is waiting for the library to be idle and has been logged, so a
    /// tick that still waits logs nothing more.
    names_change_waiting: bool,
    /// `Connections::account_changes` when this state was made: a tick that reads another starts
    /// from a fresh state (`run_scan_loop`).
    account_changes: u64,
    /// The Jellyfin client whose read of the server's id last failed, and when the scan ticks read
    /// it again through that client ([`record_missing_identity`]).
    server_id_failed: Option<(
        Arc<crate::jellyfin_client::JellyfinClient>,
        tokio::time::Instant,
    )>,
    /// The releases, by lowercased hash, whose corrections row did not decode at the last read of
    /// the corrections that did not fail as a whole, so each is logged when it is first found
    /// ([`note_unreadable_corrections`]) and not on every tick.
    unreadable_corrections: std::collections::HashSet<String>,
    /// How many of the next VFS builds fail as a failed build does, without building: a build that
    /// fails cannot be brought about otherwise.
    #[cfg(test)]
    failing_builds: usize,
}

impl ScanState {
    fn new(seen_torrents: HashMap<String, (crate::rd_client::TorrentInfo, Placed)>) -> Self {
        Self {
            seen_torrents,
            tmdb_retry: HashMap::new(),
            last_prune_at: None,
            consecutive_empty: 0,
            first_empty_at: None,
            maintenance_due: false,
            reap_candidates: None,
            info_refresh: HashMap::new(),
            served_names: None,
            names_change_waiting: false,
            account_changes: 0,
            server_id_failed: None,
            unreadable_corrections: std::collections::HashSet::new(),
            #[cfg(test)]
            failing_builds: 0,
        }
    }
}

/// Log at warn each release whose corrections row does not decode in `corrections` and did not at
/// the tick's last read, by the first eight characters of its hash, and remember the tick's set,
/// so a row that is repaired and later fails again is logged again.
fn note_unreadable_corrections(
    state: &mut ScanState,
    corrections: &crate::corrections::AllCorrections,
) {
    let mut found: Vec<&String> = corrections
        .unreadable
        .difference(&state.unreadable_corrections)
        .collect();
    found.sort();
    for hash in found {
        warn!(
            "scan: the corrections of release {} cannot be read; none of its files is placed or served, and nothing fetches it, until its row is repaired",
            hash.get(..8).unwrap_or(hash)
        );
    }
    state
        .unreadable_corrections
        .clone_from(&corrections.unreadable);
}

/// The episode naming a scan tick builds the tree in (rule 21 of the settings design). The tick's
/// first VFS update decides it ([`update_tick_vfs`]), so the idle check comes right before the
/// build that would rename: after the listing, `observe`, the sweeps and the placings, or, when
/// the listing holds more than ten torrents to place, after the first ten of them, since the tick
/// builds after every ten. Every later update of the tick uses the same answer, unless the build
/// that decided it failed: the next build then decides again. A tick that ends before any build
/// decides nothing. It is the configured `EPISODE_FILE_NAMES`, unless the tree is served in the other
/// naming (`ScanState::served_names`) while the library is not idle: a renamed file is pulled out
/// from under its player, so the tick keeps the names served. Idle is judged as dedup's removals
/// and the selection repoint judge it, `ReadActivity::all_idle` under the snapshot's
/// `UPGRADE_IDLE_SECS`, so for one window after start-up the library is not idle. A tree that
/// holds no file has nothing to rename and takes the configured naming at once, so a fresh install
/// does not rename everything once its first idle window has passed. A change that starts to wait
/// is logged once at info, and so is a change back to the names served while it waits, which
/// leaves nothing waiting. The build that applies a change logs it ([`update_tick_vfs`]).
async fn tick_episode_names(
    app: &AppState,
    state: &mut ScanState,
    config: &crate::config::Config,
) -> crate::vfs::EpisodeNames {
    use crate::settings::episode_names_text;
    let configured = config.episode_file_names;
    let Some(served) = state.served_names else {
        return configured;
    };
    if served == configured {
        if std::mem::take(&mut state.names_change_waiting) {
            info!(
                "scan: the episode file names are back to {}, the names the library is served \
                 with; the change that was waiting is dropped and nothing is renamed",
                episode_names_text(configured)
            );
        }
        return configured;
    }
    let tree_holds_no_file = holds_no_file(&app.vfs.read().await.root);
    let idle_window = Duration::from_secs(config.upgrade.idle_secs);
    if tree_holds_no_file || app.read_activity.all_idle(idle_window).await {
        return configured;
    }
    if !std::mem::replace(&mut state.names_change_waiting, true) {
        info!(
            "scan: a change of episode file names to {} is waiting for the library to be idle; \
             the files keep their {} names until then",
            episode_names_text(configured),
            episode_names_text(served)
        );
    }
    served
}

/// Whether `node` holds no file at any depth: a tree with none has no file name to change.
fn holds_no_file(node: &crate::vfs::VfsNode) -> bool {
    match node {
        crate::vfs::VfsNode::Directory { children } => children.values().all(holds_no_file),
        _ => false,
    }
}

/// [`update_vfs`] for a scan tick, in the tick's naming and with the tick's `corrections` (`None`
/// when the tick could not read them, which the tick logs once). `tick_names` holds the naming
/// once decided: the tick's first build decides it ([`tick_episode_names`] under `config`, the
/// tick's snapshot) and every later build of the tick reuses it. Once the tree is built in it,
/// that naming is the naming served, and a build that changes the naming served logs at info that
/// the change has been applied. A build that fails leaves the naming served as it was, as it
/// leaves the tree, and empties `tick_names`, so the tick's next build decides again with a fresh
/// check for an idle library. Without the corrections nothing is built and the tree is left as it
/// was, since a corrected file would be served under its own name (rule 14 of the re-match design).
async fn update_tick_vfs(
    app: &AppState,
    state: &mut ScanState,
    config: &crate::config::Config,
    tick_names: &mut Option<crate::vfs::EpisodeNames>,
    current_data: &[ShownTorrent],
    corrections: Option<&crate::corrections::AllCorrections>,
) {
    // The tick logged the failed read once, when it read them.
    let Some(corrections) = corrections else {
        return;
    };
    let names = match *tick_names {
        Some(names) => names,
        None => *tick_names.insert(tick_episode_names(app, state, config).await),
    };
    #[cfg(test)]
    let fails = {
        let fails = state.failing_builds > 0;
        state.failing_builds = state.failing_builds.saturating_sub(1);
        fails
    };
    #[cfg(not(test))]
    let fails = false;
    let built = if fails {
        None
    } else {
        update_vfs(
            &app.vfs,
            current_data,
            &app.repair_manager,
            app.jellyfin_client.get(),
            &app.store,
            names,
            corrections,
        )
        .await
    };
    if built.is_none() {
        // The tree was left as it was, so the naming decided for it is dropped: the next build of
        // the tick decides again, with a fresh check for an idle library.
        *tick_names = None;
        return;
    }
    if state.served_names.is_some_and(|served| served != names) {
        info!(
            "scan: the change of episode file names to {} has been applied",
            crate::settings::episode_names_text(names)
        );
        state.names_change_waiting = false;
    }
    state.served_names = Some(names);
}

/// How long after a daily prune tick the next one is due. The blacklist is pruned on start-up and
/// then roughly daily, so it can't grow unbounded over the deployment's lifetime (which would also
/// slow the O(total) blacklist read paths). With a scan interval of a day or more, every tick is a
/// prune tick.
const PRUNE_EVERY: Duration = Duration::from_secs(86_400);

/// Fetch again the files of the listed `downloaded` torrents in `fileless` (index into
/// `current_data`, torrent id), whose cached listing shows no emittable video file or one with no
/// size yet that a correction of the release waits for ([`crate::placing::waits_for_sizes`]), once
/// each is due ([`FIRST_INFO_REFRESH_AFTER`] after it is first noticed, then [`INFO_REFRESH_AFTER`]
/// after every fetch that fails or still finds none; at most [`MAX_INFO_REFRESHES_PER_TICK`] per
/// tick).
/// A fresh file list that holds an emittable video file replaces the cached one, in this tick's
/// data, the scan state and the listing cache, and the torrent's files are placed from it (rule 16,
/// [`place_listed`]): a record keeps the placements it holds and a file new to it is placed, a
/// record whose files are unread has them placed, and the account mirror records a torrent with no
/// record from what was placed. The tick's TMDB circuit breaker (`tmdb_down`, which
/// [`crate::placing::place_torrent`] reads and sets) is shared with the placings that follow, so
/// an outage costs one retry budget per tick. A refresh TMDB could not place changes nothing and
/// is tried again after [`TMDB_RETRY_AFTER`]; until then the torrent shows nothing, as it did
/// while it listed no file. One whose correction still waits for a file's size
/// ([`Unplaced::SizesUnknown`]) changes nothing either, is logged at warn and is fetched again
/// after [`INFO_REFRESH_AFTER`]. A fetch that fails or still lists none changes nothing either: a
/// cached list is never swapped for an empty one, and a record keeps its placements. A torrent
/// with no record that DMM removed within the listing's lag stays due and is not fetched until the
/// lag has passed, so its files are not placed afresh (ruling 9). A fresh list of a release whose
/// corrections row does not decode is kept with nothing placed, and a later tick places it from
/// that list once the row reads again. Torrents no longer listed, or whose files came back, are
/// forgotten.
async fn refresh_fileless_infos(
    provider: &dyn DebridProvider,
    placer: &Placer<'_>,
    state: &mut ScanState,
    current_data: &mut [ShownTorrent],
    fileless: Vec<(usize, String)>,
) {
    let now = tokio::time::Instant::now();
    let mut next = HashMap::new();
    let mut fetched = 0usize;
    for (idx, id) in fileless {
        let due = match state.info_refresh.get(&id) {
            None => {
                next.insert(id, now + FIRST_INFO_REFRESH_AFTER);
                continue;
            }
            Some(&at) => at,
        };
        if now < due || fetched >= MAX_INFO_REFRESHES_PER_TICK {
            next.insert(id, due);
            continue;
        }
        // Ruling 9: a torrent with no record that DMM removed within the listing's lag is not
        // placed afresh; it stays due, and is refreshed once the lag has passed.
        let hash = current_data[idx].info.hash.to_ascii_lowercase();
        if placer.removed_lately.contains(&hash)
            && placer.store.get_torrent(hash.clone()).await.is_none()
        {
            next.insert(id, due);
            continue;
        }
        fetched += 1;
        match provider.get_torrent_info(&id).await {
            Ok(fresh) if !crate::vfs::emittable_video_files(&fresh).is_empty() => {
                let record = placer.store.get_torrent(fresh.hash.clone()).await;
                let remembered = state.seen_torrents.get(&id).map(|(_, placed)| placed);
                let placed = match place_listed(placer, &fresh, record.as_ref(), remembered).await {
                    Ok(placed) => {
                        info!(
                            "scan: torrent {} ({}) lists its files again; placing them",
                            id, fresh.filename
                        );
                        placed
                    }
                    Err(Unplaced::TmdbUnavailable) => {
                        warn!(
                            "scan: torrent {} ({}) lists its files again, but TMDB is unreachable; placing them in {}s",
                            id,
                            fresh.filename,
                            TMDB_RETRY_AFTER.as_secs()
                        );
                        next.insert(id, now + TMDB_RETRY_AFTER);
                        continue;
                    }
                    // Its files are read again once the debrid service has given their sizes.
                    Err(Unplaced::SizesUnknown) => {
                        warn!(
                            "scan: corrected release {} is still waiting for its sizes: a correction of it finds no file while the debrid service lists one it may name with no size; reading its files again in {}s",
                            hash.get(..8).unwrap_or(&hash),
                            INFO_REFRESH_AFTER.as_secs()
                        );
                        next.insert(id, now + INFO_REFRESH_AFTER);
                        continue;
                    }
                    // Its files are back but none can be placed: the listing is kept with nothing
                    // placed, and a later tick places them from it once its row reads again.
                    Err(Unplaced::CorrectionsUnread) => {
                        debug!(
                            "scan: torrent {} lists its files again; its corrections cannot be read, so none is placed",
                            id
                        );
                        nothing_placed()
                    }
                };
                if let Err(e) = placer
                    .store
                    .put_infos(vec![(id.clone(), fresh.clone())])
                    .await
                {
                    warn!(
                        "scan: failed to persist the refreshed files of {}: {}",
                        id, e
                    );
                }
                let shown = ShownTorrent {
                    fallback: fallback_of(&fresh, record.as_ref()),
                    info: fresh,
                    placed,
                };
                state
                    .seen_torrents
                    .insert(id, (shown.info.clone(), shown.placed.clone()));
                current_data[idx] = shown;
            }
            Ok(_) => {
                debug!("scan: torrent {} still lists no video file", id);
                next.insert(id, now + INFO_REFRESH_AFTER);
            }
            Err(e) => {
                debug!("scan: refreshing the files of {} failed: {}", id, e);
                next.insert(id, now + INFO_REFRESH_AFTER);
            }
        }
    }
    state.info_refresh = next;
}

/// How a [`scan_tick`] ended.
enum TickEnd {
    /// Shutdown was requested during the identity reads (nothing was recorded) or while the tick
    /// placed files. The listings read so far are cached, and a record whose files were unread has
    /// them placed, but the account mirror never ran, so the placings of torrents with no record
    /// are lost, and the next start places them again.
    Shutdown,
    /// The service was not ready (no provider or no TMDB key: nothing ran), the listing failed
    /// (nothing after it ran), it was a suspect wholesale-empty one (only `observe` ran), or a
    /// switch to another debrid account waited for the tick (it ended at its next stage).
    Skipped,
    /// The library was refreshed from this tick's listing: what the VFS was built from.
    #[cfg_attr(not(test), allow(dead_code))]
    Done(Vec<ShownTorrent>),
}

/// The hashes among `open` (staging intents open when the tick started or still open after the
/// sweep, lowercased) that have no record (`Store::get_torrent`, as the staging sweep reads it):
/// the torrents the scan loop keeps out of its library until they are recorded (see `scan_tick`).
/// An intent whose hash is recorded only lost its clear (or was closed by `record_staged`
/// meanwhile), so that torrent is shown as usual. So is a torrent whose record is only shown,
/// which is in the account (rule 7): the account mirror reads the intents itself, and makes no
/// such record count while its intent is open.
async fn staging_unrecorded(
    store: &Store,
    open: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for hash in open {
        let recorded = store.get_torrent(hash.clone()).await.is_some();
        if !recorded {
            out.insert(hash.clone());
        }
    }
    out
}

/// `torrents` without those whose (lowercased) hash is in `hashes`: torrents deleted earlier in the
/// tick (by `observe`, or the staging sweep) must not be shown, mirrored or deduped from a listing
/// fetched before the delete.
fn drop_hashes(torrents: Vec<Torrent>, hashes: &std::collections::HashSet<String>) -> Vec<Torrent> {
    if hashes.is_empty() {
        return torrents;
    }
    torrents
        .into_iter()
        .filter(|t| !hashes.contains(&t.hash.to_ascii_lowercase()))
        .collect()
}

/// How long a scan tick waits for the identity reads of [`record_missing_identity`]: a provider or
/// Jellyfin server that takes the request and never answers holds the tick back no longer.
const IDENTITY_READ_BOUND: Duration = Duration::from_secs(10);

/// How long the scan ticks leave the Jellyfin server's id unread after a read of it failed through
/// the same client ([`record_missing_identity`]).
const SERVER_ID_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// Fill in the identity the settings record lacks (rules 14 and 16 of the settings design).
/// For each connection that is set and whose id the stored record does not hold, the id is read
/// through the long-lived client the holder holds (`DebridProvider::account_id`,
/// `JellyfinClient::server_id`), both at once and within [`IDENTITY_READ_BOUND`], holding no lock;
/// `AppState::record_identity` then writes it. A record that holds both ids, or a database with no
/// record, makes no request. A read that fails leaves the id unset for a later tick to try, and is
/// logged at debug, since it repeats while a provider or server is down. The account's id is read
/// again at the next tick: when it fails, the tick's listing fails too. The server's is read again
/// only [`SERVER_ID_RETRY_AFTER`] after a read through the same client failed (`server_failed`,
/// kept in the scan loop's state), so a Jellyfin server that is down does not add its bound to
/// every tick; another client, or a fresh state after a restart, is read at once. No log line holds
/// an id. Shutdown ends the reads at once, recording nothing: `false` then, so the tick ends too.
async fn record_missing_identity(
    app: &AppState,
    server_failed: &mut Option<(
        Arc<crate::jellyfin_client::JellyfinClient>,
        tokio::time::Instant,
    )>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    let stored = match crate::settings::load(&app.store).await {
        Ok(Some(record)) => record.identity,
        Ok(None) => return true,
        Err(e) => {
            debug!("scan: the settings record could not be read for its identity: {e}");
            return true;
        }
    };
    let provider = stored
        .debrid_account
        .is_none()
        .then(|| app.connections.provider.get())
        .flatten();
    let jellyfin = stored
        .jellyfin_server
        .is_none()
        .then(|| app.connections.jellyfin.get())
        .flatten()
        .filter(|client| {
            !server_failed.as_ref().is_some_and(|(failed, again)| {
                Arc::ptr_eq(failed, client) && tokio::time::Instant::now() < *again
            })
        });
    if provider.is_none() && jellyfin.is_none() {
        return true;
    }
    let read_through = jellyfin.clone();
    let account = async {
        let client = provider?;
        match tokio::time::timeout(IDENTITY_READ_BOUND, client.account_id()).await {
            Ok(Ok(id)) => Some((client, id)),
            Ok(Err(e)) => {
                debug!(
                    "scan: the debrid account the token belongs to could not be read; the next \
                     scan tries again: {e}"
                );
                None
            }
            Err(_) => {
                debug!(
                    "scan: the debrid account the token belongs to could not be read; the next \
                     scan tries again: no answer in {}s",
                    IDENTITY_READ_BOUND.as_secs()
                );
                None
            }
        }
    };
    let server = async {
        let client = jellyfin?;
        match tokio::time::timeout(IDENTITY_READ_BOUND, client.server_id()).await {
            Ok(Ok(id)) => Some((client, id)),
            Ok(Err(e)) => {
                debug!(
                    "scan: the Jellyfin server's id could not be read; the next scan tries \
                     again: {e}"
                );
                None
            }
            Err(_) => {
                debug!(
                    "scan: the Jellyfin server's id could not be read; the next scan tries \
                     again: no answer in {}s",
                    IDENTITY_READ_BOUND.as_secs()
                );
                None
            }
        }
    };
    let (account, server) = tokio::select! {
        read = async { tokio::join!(account, server) } => read,
        _ = shutdown.changed() => {
            info!("Scan task: shutdown while reading the identity of a connection");
            return false;
        }
    };
    if let Some(client) = read_through {
        *server_failed = server
            .is_none()
            .then(|| (client, tokio::time::Instant::now() + SERVER_ID_RETRY_AFTER));
    }
    if account.is_none() && server.is_none() {
        return true;
    }
    if let Err(e) = app.record_identity(account, server).await {
        warn!("scan: the identity read could not be saved in the settings record: {e}");
    }
    true
}

/// One scan tick: list the provider, note the listing's unfinished torrents unless it is a suspect
/// empty one ([`note_unfinished`]), resolve pending acquisitions (`observe`), and — on a trusted
/// listing — sweep abandoned staging intents, place the files of the torrents no record holds
/// placed, rebuild the VFS, mirror (and put the titles new to the library on the designated
/// user's list), dedup, repoint selections and
/// run the daily maintenance. Until first-start setup is finished the tick fetches nothing and
/// removes nothing from the library: the engine's fetching is off, and the same-hash duplicate
/// deletion and dedup's removals are skipped. The staging sweep, and `observe`'s deletion of a
/// `Pending` copy it rejects, still run. Each tick first records the identity of a connection the
/// settings record lacks ([`record_missing_identity`]), which needs only that connection, and
/// ends `Shutdown` if shutdown comes while it reads. Then,
/// while no provider or no TMDB key is set, the tick does nothing more and is `Skipped`
/// (`Connections::ready_to_run`, which logs the change once). Otherwise it takes its configuration
/// snapshot, and its first VFS update decides the one episode naming every update of the tick
/// builds in ([`tick_episode_names`]); with more than ten torrents to place in the listing, that
/// update comes after the first ten placings, and one whose build fails leaves the next to decide.
/// It also keeps `AppState::first_scan` until the first read is done: how many of the listing's
/// torrents are checked, whether the listing failed, and, once a tick has listed the account,
/// tried to place everything it holds and run the account mirror, that the read is done.
async fn scan_tick(
    app: &AppState,
    state: &mut ScanState,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> TickEnd {
    if !record_missing_identity(app, &mut state.server_id_failed, shutdown).await {
        return TickEnd::Shutdown;
    }
    if !app.connections.ready_to_run() {
        return TickEnd::Skipped;
    }
    let AppState {
        provider,
        tmdb_client,
        store,
        repair_manager,
        engine,
        ..
    } = app;
    // The tick's configuration: a change made while it runs applies from the next tick.
    let config = app.config.get();
    // The one episode naming every VFS update of this tick builds the tree in, decided by the
    // first of them (`update_tick_vfs`), right before the build that would rename, and decided
    // again by the next one when that build fails.
    let mut names = None;
    let is_prune_tick = state
        .last_prune_at
        .is_none_or(|at| at.elapsed() >= PRUNE_EVERY);
    if is_prune_tick {
        state.last_prune_at = Some(tokio::time::Instant::now());
        state.maintenance_due = true;
        // At start-up and once a day: the gate holds everything back until setup is finished, and
        // every job that skips for it says so at debug only.
        if store.setup_finished_at().await.is_none() {
            warn!("{SETUP_PENDING}");
        }
        let now = crate::now_unix_secs();
        let pruned = store
            .prune_blacklist_before(now.saturating_sub(BLACKLIST_TTL_SECS))
            .await;
        if pruned > 0 {
            info!(
                "Pruned {} stale blacklist entr{} (older than {}d)",
                pruned,
                if pruned == 1 { "y" } else { "ies" },
                BLACKLIST_TTL_SECS / 86_400
            );
        }
        // Bound the otherwise append-only upgrade_checks cursor table: drop rows for titles that
        // have left the library (removal / dedup / downgrade prune) so it can't grow unbounded
        // over the deployment's lifetime — same rationale as the blacklist prune above.
        let cursors = store.prune_upgrade_checks_not_owned().await;
        if cursors > 0 {
            info!("Pruned {cursors} upgrade-cursor row(s) for titles no longer owned");
        }
        // A removal matters to the mirror only against a listing fetched before it, which no tick
        // still works from a day later.
        match store
            .prune_removed_hashes_before(now.saturating_sub(REMOVED_HASH_TTL_SECS))
            .await
        {
            Ok(n) if n > 0 => info!("Pruned {n} removed-hash row(s) older than a day"),
            Ok(_) => {}
            Err(e) => warn!("Could not prune the removed hashes: {e}"),
        }
    }
    // Consume repair replacements (new_id → old_id) before the listing: `prune_health_status` keeps
    // a repaired torrent's health entry only while its replacement is waiting here, so a repair that
    // completes during this tick must still be waiting for the next one. A skipped tick puts them
    // back.
    let repair_replacements = repair_manager.take_repair_replacements().await;
    if !repair_replacements.is_empty() {
        info!(
            "Processing {} repair replacement(s)",
            repair_replacements.len()
        );
    }
    // The staging intents open before the listing (lowercased hashes). A candidate's intent is
    // opened before its add, so a listed candidate is in this set or still open at the sweep below
    // even when the upgrade job discards it (deleting the torrent, closing the intent) while
    // `observe` runs. Only a whole staging that starts after this read and ends before the sweep
    // escapes both.
    let staging_before: std::collections::HashSet<String> = store
        .all_staging_intents()
        .await
        .into_iter()
        .map(|(h, _)| h.to_ascii_lowercase())
        .collect();

    info!("Refreshing torrent list...");
    // Taken before the provider is asked: the mirror refuses a hash removed at or after this time,
    // since this listing may predate its delete.
    let listing_at = crate::now_unix_secs();
    let torrents = match provider.get_torrents().await {
        Ok(torrents) => torrents,
        Err(e) => {
            error!("Failed to get torrents: {}", e);
            app.first_scan.failed.store(true, Ordering::SeqCst);
            repair_manager
                .restore_repair_replacements(repair_replacements)
                .await;
            return TickEnd::Skipped;
        }
    };
    app.first_scan.failed.store(false, Ordering::SeqCst);
    state.consecutive_empty = if torrents.is_empty() {
        state.consecutive_empty.saturating_add(1)
    } else {
        0
    };
    if torrents.is_empty() {
        state
            .first_empty_at
            .get_or_insert_with(tokio::time::Instant::now);
    } else {
        state.first_empty_at = None;
    }
    let empty_for = state
        .first_empty_at
        .map(|t| t.elapsed())
        .unwrap_or_default();
    if torrents.is_empty() {
        warn!("No torrents found in {} account.", provider.name());
    }
    // From here on a switch to another debrid account that waits for this tick ends it at its next
    // stage: what is left is the old account's, which the switch forgets.
    if switch_waits(&app.run_gate, "scan") {
        repair_manager
            .restore_repair_replacements(repair_replacements)
            .await;
        return TickEnd::Skipped;
    }

    // Until first-start setup is finished nothing is fetched and nothing is removed from the
    // library: the engine starts no fetch (so `observe` reaps no dead or stuck settled copy and
    // replaces nothing it rejects), and the same-hash duplicates and dedup's redundant copies stay.
    // Read on every tick, so the tick after setup finishes runs as before.
    let setup_finished = store.setup_finished_at().await.is_some();
    engine.set_fetching_enabled(setup_finished);
    // A suspect empty listing is not noted: it would forget every stuck torrent and start its time
    // again at the next listing that shows it.
    let to_note = (!listing_is_suspect(store, &torrents).await).then_some(torrents.as_slice());
    note_unfinished(store, engine.unfinished(), to_note, listing_at).await;
    // The hashes whose listed torrents `observe` deleted (a rejected or dead release), dropped from
    // the listing below so this tick never shows, mirrors or dedups them.
    // A waiting switch ends `observe` before its next copy, the rest left for the next tick.
    let stop = || app.run_gate.switch_waiting();
    let observed_deleted = engine.observe_under(&config, &torrents, stop).await;
    if switch_waits(&app.run_gate, "scan") {
        repair_manager
            .restore_repair_replacements(repair_replacements)
            .await;
        return TickEnd::Skipped;
    }

    if empty_listing_is_suspect(
        torrents.is_empty(),
        state.seen_torrents.len(),
        state.consecutive_empty,
        empty_for,
    ) {
        warn!(
            "scan: empty listing while {} torrent(s) were known ({}/{} in a row, empty for {}s of {}s); treating it as suspect and leaving the library as it was",
            state.seen_torrents.len(),
            state.consecutive_empty,
            EMPTY_LISTINGS_BEFORE_TRUSTED,
            empty_for.as_secs(),
            MIN_EMPTY_DURATION.as_secs()
        );
        repair_manager
            .restore_repair_replacements(repair_replacements)
            .await;
        return TickEnd::Skipped;
    }
    let torrents = drop_hashes(torrents, &observed_deleted);

    // Delete the torrents whose add was cut off before they were checked or recorded (a shutdown,
    // panic or OOM kill mid-staging or mid-acquire: their staging intents are still open), before
    // anything shows or adopts them: every intent an earlier process left, and this process's
    // intents open longer than any live staging takes. With no such intent this is one store read.
    let swept = crate::upgrade::sweep_staging_intents(
        store,
        provider.as_ref(),
        &torrents,
        crate::now_unix_secs(),
    )
    .await;
    let torrents = drop_hashes(torrents, &swept.deleted);
    // A torrent whose staging intent is open is a candidate being staged or acquired (or one whose
    // rejection delete failed), not yet recorded: nothing has checked it, and no record names the
    // title it was fetched for yet. Keep it out of this tick's VFS, placing and mirror so it is
    // never shown (in place of the copy it may replace) or placed from its file names and recorded
    // for good; the tick after it is recorded places its files for the title it was fetched for.
    // An intent open before the listing counts even if it has been closed since: a candidate
    // discarded while `observe` ran is deleted, and showing it would let a read re-add it through
    // instant repair. Observe still sees the full listing, and dedup deletes a removed hash under
    // every listed id, but judges only the copies this tick identified with a video file.
    let staging_candidates: std::collections::HashSet<String> = staging_before
        .union(&swept.open)
        .filter(|h| !swept.deleted.contains(*h))
        .cloned()
        .collect();
    let staging = staging_unrecorded(store, &staging_candidates).await;

    // Deduplicate torrents by hash — keep the newest "downloaded" entry per hash.
    // Duplicates arise when repair's add_magnet leaks a torrent, or when
    // external tools (e.g. DebridMediaManager) re-add the same hash.
    let (mut deduped_torrents, duplicate_ids) = dedup_torrents_by_hash(&torrents);
    deduped_torrents.retain(|t| !staging.contains(&t.hash.to_ascii_lowercase()));
    // Idle-gate the provider-side deletion, like every other destructive path
    // (execute_remove / dedup_owned / the upgrade prune): a redundant same-hash duplicate
    // is never urgent, so defer its removal while any stream is active rather than risk
    // deleting a torrent id a playback read is still resolving against. The duplicate is
    // re-detected and removed on a later idle tick; `deduped_torrents` already hides it
    // from the VFS this tick regardless. Until first-start setup is finished it is kept.
    if !duplicate_ids.is_empty() {
        let idle_window = Duration::from_secs(config.upgrade.idle_secs);
        if !setup_finished {
            debug!(
                "scan: first-start setup is not finished; keeping {} duplicate torrent(s)",
                duplicate_ids.len()
            );
        } else if app.read_activity.all_idle(idle_window).await {
            for dup_id in duplicate_ids {
                info!("scan: deleting duplicate torrent {}", dup_id);
                let rd = provider.clone();
                tokio::spawn(async move {
                    if let Err(e) = rd.delete_torrent(&dup_id).await {
                        tracing::error!("Failed to delete duplicate torrent {}: {}", dup_id, e);
                    }
                });
            }
        } else {
            debug!(
                "scan: library active; deferring deletion of {} duplicate torrent(s)",
                duplicate_ids.len()
            );
        }
    }

    // What each listed torrent is shown as comes from its record, read once here: a record whose
    // files are read is shown as it is, and only the files of the others are placed.
    let records: HashMap<String, TorrentRecord> = store.all_torrents().await.into_iter().collect();
    let removed_lately = removed_since(store, listing_at).await;
    // The tick's TMDB circuit breaker: set by the first placing whose TMDB search failed, after
    // which no placing of the tick that would search asks TMDB again.
    let tmdb_down = std::sync::atomic::AtomicBool::new(false);
    // What people said files are decides before any name is read (rule 6 of the re-match design),
    // so a tick that cannot read the corrections places no torrent and leaves the tree as it was,
    // and the next one that can places them. A release whose own row does not decode has none of
    // its files placed or served, and every other release is placed as usual.
    let corrections = match store.try_all_corrections().await {
        Ok(corrections) => {
            note_unreadable_corrections(state, &corrections);
            Some(corrections)
        }
        Err(e) => {
            warn!("scan: the corrections could not be read ({e}); placing no torrent and leaving the tree as it was this tick");
            None
        }
    };
    let can_place = corrections.is_some();
    let no_corrections = crate::corrections::AllCorrections::default();
    let placer = Placer {
        store,
        tmdb: tmdb_client,
        prefs: &config.acquisition.prefs,
        tmdb_down: &tmdb_down,
        removed_lately: &removed_lately,
        corrections: corrections.as_ref().unwrap_or(&no_corrections),
    };
    let mut current_data: Vec<ShownTorrent> = Vec::new();
    // The torrents whose files are to be placed, each with its listing when the tick holds it.
    let mut to_place: Vec<(Torrent, Option<crate::rd_client::TorrentInfo>)> = Vec::new();
    // Due TMDB retries: their index in `current_data`, where each is shown with nothing placed
    // until its new result replaces it — so the checkpoint VFS builds below never drop it (which
    // would tell Jellyfin it was deleted, then re-added).
    let mut retry_slots: HashMap<String, usize> = HashMap::new();
    // Listings that show no emittable video file, with their index in `current_data`.
    let mut fileless: Vec<(usize, String)> = Vec::new();
    for torrent in &deduped_torrents {
        if torrent.status != "downloaded" {
            continue;
        }
        let (info, remembered) = if let Some((retry_at, info)) = state.tmdb_retry.get(&torrent.id) {
            // A TMDB outage left its files unplaced: it is shown as its record holds it, or with
            // nothing placed, and placed again once it is due.
            let record = records.get(&info.hash.to_ascii_lowercase());
            let shown = ShownTorrent {
                fallback: fallback_of(info, record),
                info: info.clone(),
                placed: record
                    .and_then(TorrentRecord::placed)
                    .unwrap_or_else(nothing_placed),
            };
            if tokio::time::Instant::now() >= *retry_at {
                retry_slots.insert(torrent.id.clone(), current_data.len());
                to_place.push(((*torrent).clone(), Some(info.clone())));
            }
            current_data.push(shown);
            continue;
        } else if let Some((info, placed)) = state.seen_torrents.get(&torrent.id) {
            (info.clone(), Some(placed.clone()))
        } else if let Some(old_id) = repair_replacements.get(&torrent.id) {
            // A repair replacement: the same hash under a new id. Its files are read again and
            // placed with what is known of them (rule 16), so nothing placed is placed again.
            let Some(old_placed) = state.seen_torrents.get(old_id).map(|(_, p)| p.clone()) else {
                info!(
                    "Repair replacement old_id {} not found in seen_torrents, placing the files of {} afresh",
                    old_id, torrent.id
                );
                to_place.push(((*torrent).clone(), None));
                continue;
            };
            let new_info = match provider.get_torrent_info(&torrent.id).await {
                Ok(new_info) => new_info,
                Err(e) => {
                    // Fully recovered this same tick (placed afresh below), so this is a warning,
                    // not an error.
                    warn!(
                        "Failed to get info for repair replacement {}: {}, placing its files afresh",
                        torrent.id, e
                    );
                    to_place.push(((*torrent).clone(), None));
                    continue;
                }
            };
            info!(
                "Keeping the placements of repair replacement {} → {} ({})",
                old_id, torrent.id, new_info.filename
            );
            if let Err(e) = store
                .replace_info(old_id.clone(), torrent.id.clone(), new_info.clone())
                .await
            {
                error!("Failed to persist repair replacement to database: {}", e);
            }
            let record = records.get(&new_info.hash.to_ascii_lowercase());
            let placing = if can_place {
                place_listed(&placer, &new_info, record, Some(&old_placed)).await
            } else {
                Err(Unplaced::CorrectionsUnread)
            };
            let placed = match placing {
                Ok(placed) => placed,
                // Nothing is placed while its corrections cannot be read: it is shown as it was.
                Err(Unplaced::CorrectionsUnread) => record
                    .and_then(TorrentRecord::placed)
                    .unwrap_or_else(|| old_placed.clone()),
                // The batch shows it with the listing read here, and it waits for the sizes there.
                Err(Unplaced::SizesUnknown) => {
                    to_place.push(((*torrent).clone(), Some(new_info)));
                    continue;
                }
                // TMDB could not place a file new to the torrent: the known ones keep their
                // placements. A record whose files are unread is placed again once TMDB may
                // answer.
                Err(Unplaced::TmdbUnavailable) => match record {
                    Some(rec) if !rec.files_read() => {
                        state.tmdb_retry.insert(
                            torrent.id.clone(),
                            (
                                tokio::time::Instant::now() + TMDB_RETRY_AFTER,
                                new_info.clone(),
                            ),
                        );
                        current_data.push(ShownTorrent {
                            fallback: fallback_of(&new_info, record),
                            info: new_info,
                            placed: nothing_placed(),
                        });
                        continue;
                    }
                    Some(rec) => rec.placed().unwrap_or(old_placed),
                    None => old_placed,
                },
            };
            if crate::vfs::emittable_video_files(&new_info).is_empty() {
                fileless.push((current_data.len(), torrent.id.clone()));
            }
            state
                .seen_torrents
                .insert(torrent.id.clone(), (new_info.clone(), placed.clone()));
            current_data.push(ShownTorrent {
                fallback: fallback_of(&new_info, record),
                info: new_info,
                placed,
            });
            continue;
        } else {
            match store.get_info(torrent.id.clone()).await {
                Some(info) => (info, None),
                None => {
                    to_place.push(((*torrent).clone(), None));
                    continue;
                }
            }
        };
        let hash = info.hash.to_ascii_lowercase();
        match listed_torrent(
            info.clone(),
            records.get(&hash),
            remembered.as_ref(),
            removed_lately.contains(&hash),
        ) {
            Listed::Shown(shown) => {
                if crate::vfs::emittable_video_files(&shown.info).is_empty() {
                    fileless.push((current_data.len(), torrent.id.clone()));
                }
                state.seen_torrents.insert(
                    torrent.id.clone(),
                    (shown.info.clone(), shown.placed.clone()),
                );
                current_data.push(*shown);
            }
            // Its corrections row does not decode: kept with nothing placed, which the tree does
            // not serve, and placed from this listing by the first tick that reads the row again.
            Listed::ToPlace if placer.corrections.unreadable.contains(&hash) => {
                current_data.push(ShownTorrent {
                    fallback: fallback_of(&info, records.get(&hash)),
                    info,
                    placed: nothing_placed(),
                });
            }
            // A correction of it waits for a file's size: shown with nothing placed, and its files
            // read again on the refresh's backoff, not placed on every tick.
            Listed::ToPlace
                if can_place
                    && crate::placing::waits_for_sizes(&info, placer.corrections_of(&hash)) =>
            {
                debug!(
                    "scan: corrected release {} waits for its sizes",
                    hash.get(..8).unwrap_or(&hash)
                );
                let shown = ShownTorrent {
                    fallback: fallback_of(&info, records.get(&hash)),
                    info,
                    placed: nothing_placed(),
                };
                fileless.push((current_data.len(), torrent.id.clone()));
                state.seen_torrents.insert(
                    torrent.id.clone(),
                    (shown.info.clone(), shown.placed.clone()),
                );
                current_data.push(shown);
            }
            Listed::ToPlace => to_place.push(((*torrent).clone(), Some(info))),
            Listed::Hidden => {}
        }
    }

    // Until the first read is done, how far it has got: every `downloaded` torrent the listing
    // shows, of which all but those still to place are checked already. Each placing tried counts
    // as checked, whether TMDB placed anything or not.
    let first_read = !app.first_scan.is_done();
    if first_read {
        let shown = current_data.len() + to_place.len() - retry_slots.len();
        app.first_scan.total.store(shown, Ordering::SeqCst);
        app.first_scan
            .checked
            .store(shown - to_place.len(), Ordering::SeqCst);
    }

    if can_place {
        refresh_fileless_infos(
            provider.as_ref(),
            &placer,
            state,
            &mut current_data,
            fileless,
        )
        .await;
    }

    if !to_place.is_empty() {
        let new_total = to_place.len();
        // A tick that cannot read the corrections places nothing, so it logs no placing.
        if can_place {
            info!("Placing the files of {} new torrents...", new_total);
        }
        let (records, removed_lately, placer) = (&records, &removed_lately, &placer);
        let mut stream = futures_util::stream::iter(to_place)
            .map(|(torrent, info)| async move {
                let info = match info {
                    Some(info) => info,
                    None => provider.get_torrent_info(&torrent.id).await?,
                };
                let hash = info.hash.to_ascii_lowercase();
                let record = records.get(&hash);
                let read = match listed_torrent(
                    info.clone(),
                    record,
                    None,
                    removed_lately.contains(&hash),
                ) {
                    Listed::Shown(shown) => Read::Shown(*shown),
                    Listed::Hidden => Read::Hidden,
                    Listed::ToPlace => {
                        let fallback = fallback_of(&info, record);
                        let placing = if can_place {
                            Some(place_listed(placer, &info, record, None).await)
                        } else {
                            None
                        };
                        let unplaced = ShownTorrent {
                            info,
                            placed: nothing_placed(),
                            fallback,
                        };
                        match placing {
                            Some(Ok(placed)) => Read::Shown(ShownTorrent { placed, ..unplaced }),
                            Some(Err(Unplaced::TmdbUnavailable)) => Read::TmdbUnavailable(unplaced),
                            Some(Err(Unplaced::SizesUnknown)) => Read::SizesUnknown(unplaced),
                            Some(Err(Unplaced::CorrectionsUnread)) | None => {
                                Read::CorrectionsUnread(unplaced)
                            }
                        }
                    }
                };
                Ok::<_, reqwest::Error>((torrent.id, read))
            })
            .buffer_unordered(1);

        let mut processed_new = 0;
        // Batch pending DB writes: (id, torrent info)
        let mut pending_db_writes: Vec<(String, crate::rd_client::TorrentInfo)> = Vec::new();

        while let Some(result) = tokio::select! {
            result = stream.next() => result,
            _ = shutdown.changed() => {
                info!("Scan task: shutdown while placing files, saving the listings read so far");
                // Flush pending writes before shutting down
                if !pending_db_writes.is_empty() {
                    flush_db_writes(store, &mut pending_db_writes).await;
                }
                update_tick_vfs(
                    app,
                    state,
                    &config,
                    &mut names,
                    &current_data,
                    corrections.as_ref(),
                )
                .await;
                return TickEnd::Shutdown;
            }
        } {
            if switch_waits(&app.run_gate, "scan") {
                flush_db_writes(store, &mut pending_db_writes).await;
                return TickEnd::Skipped;
            }
            processed_new += 1;
            if first_read {
                // A torrent the tick does not show (ruling 9) leaves the count of those it shows.
                if matches!(result, Ok((_, Read::Hidden))) {
                    app.first_scan.total.fetch_sub(1, Ordering::SeqCst);
                } else {
                    app.first_scan.checked.fetch_add(1, Ordering::SeqCst);
                }
            }
            let shown = match result {
                Ok((id, Read::Shown(shown))) => {
                    state.tmdb_retry.remove(&id);
                    pending_db_writes.push((id.clone(), shown.info.clone()));
                    state
                        .seen_torrents
                        .insert(id.clone(), (shown.info.clone(), shown.placed.clone()));
                    Some((id, shown))
                }
                Ok((id, Read::TmdbUnavailable(shown))) => {
                    warn!(
                        "TMDB unreachable while placing the files of {} ({}); showing it as \"{}\" and placing them in {}s",
                        id,
                        shown.info.filename,
                        shown.fallback.title,
                        TMDB_RETRY_AFTER.as_secs()
                    );
                    state.tmdb_retry.insert(
                        id.clone(),
                        (
                            tokio::time::Instant::now() + TMDB_RETRY_AFTER,
                            shown.info.clone(),
                        ),
                    );
                    Some((id, shown))
                }
                // Its listing is kept, so the next tick places it without asking for it again. A
                // TMDB retry it waited on ends: the next tick keeps it from that listing, and the
                // first tick that reads its corrections places it.
                Ok((id, Read::CorrectionsUnread(shown))) => {
                    state.tmdb_retry.remove(&id);
                    pending_db_writes.push((id.clone(), shown.info.clone()));
                    Some((id, shown))
                }
                // Its listing is kept, and the next tick puts it on the refresh's backoff.
                Ok((id, Read::SizesUnknown(shown))) => {
                    let hash = shown.info.hash.to_ascii_lowercase();
                    info!(
                        "scan: corrected release {} is waiting for its sizes: a correction of it finds no file while the debrid service lists one it may name with no size; placing its files once the size is listed",
                        hash.get(..8).unwrap_or(&hash)
                    );
                    state.tmdb_retry.remove(&id);
                    pending_db_writes.push((id.clone(), shown.info.clone()));
                    state
                        .seen_torrents
                        .insert(id.clone(), (shown.info.clone(), shown.placed.clone()));
                    Some((id, shown))
                }
                Ok((_, Read::Hidden)) => None,
                Err(e) => {
                    error!("Failed to read the files of a torrent: {}", e);
                    None
                }
            };
            // A due retry replaces what it was shown as in place.
            if let Some((id, shown)) = shown {
                match retry_slots.get(&id) {
                    Some(&i) => current_data[i] = shown,
                    None => current_data.push(shown),
                }
            }
            if processed_new % 10 == 0 || processed_new == new_total {
                // Flush batched DB writes at each progress checkpoint
                if !pending_db_writes.is_empty() {
                    flush_db_writes(store, &mut pending_db_writes).await;
                }
                if can_place {
                    info!(
                        "Progress: {}/{} new torrents placed",
                        processed_new, new_total
                    );
                }
                update_tick_vfs(
                    app,
                    state,
                    &config,
                    &mut names,
                    &current_data,
                    corrections.as_ref(),
                )
                .await;
            }
        }
    } else {
        update_tick_vfs(
            app,
            state,
            &config,
            &mut names,
            &current_data,
            corrections.as_ref(),
        )
        .await;
    }
    if switch_waits(&app.run_gate, "scan") {
        return TickEnd::Skipped;
    }

    // Account-mirror: record every present torrent with no record whose files the tick placed, as
    // added directly (rule 7), so the reconciler sees the user's pre-existing library (no duplicate
    // re-acquire; season-pack episodes count owned), and make count a torrent that was only shown
    // whose hash is not blacklisted. Every title such a torrent brings into the library
    // goes on the designated user's list (rule 26; once setup is finished, and unless it is listed
    // or leaving). It stops before its next TMDB lookup once a switch waits, and the tick then
    // ends, as at the other checkpoints, after the titles it did bring in are put on a list; the
    // next tick records the rest.
    let gate = app.run_gate.clone();
    let mirror = record_mirror_owned(
        store,
        tmdb_client,
        &config.acquisition.prefs,
        &current_data,
        listing_at,
        &move || gate.switch_waiting(),
    )
    .await;
    let new_titles = mirror.new_titles;
    if !new_titles.is_empty() {
        if let Err(e) =
            crate::watchlist::assign_direct_adds(store, &new_titles, crate::now_unix_secs()).await
        {
            warn!(
                "scan: putting {} title(s) new to the library on a list failed: {}",
                new_titles.len(),
                e
            );
        }
    }
    if mirror.stopped {
        info!("scan: a move to another debrid account is waiting; stopping this run here");
        return TickEnd::Skipped;
    }
    // The library is read once: listed, everything in the listing tried, and mirrored. The tick
    // holds the run gate, so a switch to another account, which starts the read again, comes
    // after this.
    if first_read && !app.first_scan.done.swap(true, Ordering::SeqCst) {
        info!("scan: the first read of the library is done");
    }

    // Duplicate-dedup: now the whole library is owned, plan + (if enabled, idle-gated)
    // remove redundant duplicate torrents. Dry-run (log only) unless
    // DEDUP_REMOVE_DUPLICATES is set and first-start setup is finished.
    // The torrents the instant repair hides (Broken/Failed): never served, so dedup never keeps
    // one in place of a playable copy and the repoint never moves a slot onto one.
    let hidden_ids = repair_manager.hidden_torrent_ids().await;
    // Dedup reads the listing of each torrent the tick shows, and nothing of the name it is shown
    // under.
    let shown_listings: Vec<(crate::rd_client::TorrentInfo, MediaMetadata)> = current_data
        .iter()
        .map(|shown| (shown.info.clone(), shown.fallback.clone()))
        .collect();
    dedup_owned(
        app,
        &config,
        &torrents,
        &hidden_ids,
        &shown_listings,
        config.dedup_remove_duplicates && setup_finished,
    )
    .await;

    // Serve the best copy present: a slot whose copy is beaten by another present,
    // settled copy of strictly better quality (e.g. a pre-existing or re-added REMUX
    // behind an engine-acquired BluRay pack, which gets no slot of its own) is repointed
    // to it, and an episode two such copies hold with no slot at all gets one on the
    // better copy. Idle-gated; the VFS shows the change on the next tick.
    crate::selection::repoint_to_better_copies(
        store,
        &app.read_activity,
        Duration::from_secs(config.upgrade.idle_secs),
        &hidden_ids,
        &current_data,
        crate::selection::RepointRules {
            max_resolution: config.acquisition.prefs.max_resolution.height(),
            allow_resolution_downgrade: config.allow_resolution_downgrade,
        },
        &config.acquisition.prefs,
    )
    .await;

    // Daily: reap dangling account-mirror records whose hash has left the provider listing
    // entirely. Without this, a `Verified` record of a deleted/lapsed torrent added directly is
    // never cleaned (dedup and observe ignore an absent mirror record, and the lifecycle removes
    // only a title nobody lists), so the `torrents` table grows unbounded
    // over the deployment's lifetime — slowing every O(all_copies) hot path (same rationale as the
    // blacklist / upgrade-cursor prunes above). Store-only cleanup: the torrent is already gone, so
    // there is nothing to delete and no active stream to interrupt. The first trusted listing on
    // or after the prune tick (`maintenance_due`) notes the absent records; the next trusted
    // listing reaps those still absent, so one listing that happens to miss a present torrent
    // never drops a record (and the selection slots, quality and languages it carries).
    let present: std::collections::HashSet<String> = torrents
        .iter()
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();
    if switch_waits(&app.run_gate, "scan") {
        return TickEnd::Skipped;
    }
    if let Some(confirmed) = state.reap_candidates.take() {
        let reaped =
            reap_absent_mirror_owned(store, &present, torrents.is_empty(), &confirmed).await;
        if reaped > 0 {
            info!("Reaped {reaped} account-mirror owned record(s) whose hash left the provider");
        }
    }
    if state.maintenance_due {
        state.maintenance_due = false;
        state.reap_candidates =
            Some(absent_mirror_hashes(store, &present, torrents.is_empty()).await);
        // The backfill and the refresh ask TMDB once per title, so a waiting switch ends each at
        // its next title. A maintenance cut short stays due: the next trusted listing runs it
        // again, rather than the next day.
        let cut_short = std::sync::atomic::AtomicBool::new(false);
        let stop = || {
            let waits = app.run_gate.switch_waiting();
            if waits {
                cut_short.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            waits
        };
        let still_due = |state: &mut ScanState| {
            let cut = cut_short.load(std::sync::atomic::Ordering::Relaxed);
            if cut {
                info!("scan: a move to another debrid account is waiting; the daily maintenance stops here and runs again at the next tick");
                state.maintenance_due = true;
            }
            cut
        };
        // A mirror record written while TMDB was failing has an empty IMDB id that
        // nothing else ever fills (the mirror skips a hash it already owns).
        backfill_missing_imdb_ids(store, tmdb_client, &present, stop).await;
        if still_due(state) {
            return TickEnd::Skipped;
        }
        // Title details and posters for the UI, for every owned and listed title.
        let mut titles: Vec<(MediaType, u64)> = store
            .all_copies()
            .await
            .into_iter()
            .map(|(_, r)| (media_type_of(r.request.kind), r.request.tmdb_id))
            .chain(
                store
                    .all_list_entries()
                    .await
                    .into_iter()
                    .map(|e| (e.media_type, e.tmdb_id)),
            )
            .collect();
        let mut seen = std::collections::HashSet::new();
        titles.retain(|t| seen.insert(t.clone()));
        let now = crate::now_unix_secs();
        let refreshed = crate::titles::refresh_titles(store, tmdb_client, &titles, now, stop).await;
        if refreshed > 0 {
            info!("Refreshed {refreshed} title record(s) from TMDB");
        }
        if still_due(state) {
            return TickEnd::Skipped;
        }
        // Searches and title pages store a record for any title asked about; one nothing names
        // any more is dropped, so the table does not only grow.
        match store.prune_unnamed_titles().await {
            Ok(n) if n > 0 => info!("Pruned {n} title record(s) nothing names"),
            Ok(_) => {}
            Err(e) => warn!("Could not prune the title records nothing names: {e}"),
        }
        match store.prune_sessions_before(now).await {
            Ok(n) if n > 0 => info!("Pruned {n} expired session(s)"),
            Ok(_) => {}
            Err(e) => warn!("Could not prune expired sessions: {e}"),
        }
    }

    let current_ids: std::collections::HashSet<&str> =
        deduped_torrents.iter().map(|t| t.id.as_str()).collect();
    // Collect stale IDs before retain so we can clean up redb
    let stale_ids = stale_ids(&state.seen_torrents, &current_ids);
    state
        .seen_torrents
        .retain(|id, _| current_ids.contains(id.as_str()));
    state
        .tmdb_retry
        .retain(|id, _| current_ids.contains(id.as_str()));
    // Prune health_status entries for torrents that no longer exist
    repair_manager.prune_health_status(&current_ids).await;
    // Remove stale entries from redb to prevent them from reloading on restart
    if !stale_ids.is_empty() {
        info!("Removing {} stale entries from database", stale_ids.len());
        if let Err(e) = store.remove_infos(stale_ids).await {
            error!("Failed to remove stale entries from database: {}", e);
        }
    }
    info!("VFS update complete.");
    TickEnd::Done(current_data)
}

/// Deduplicate torrents by hash, keeping the first-seen `downloaded` entry per hash.
/// The debrid API returns torrents newest-first, so "first seen" is the newest. Torrents
/// that are not `downloaded`, or that have no hash, are always kept (they can't be matched
/// as duplicates yet). Returns the kept torrents (in original order) plus the ids of the
/// duplicates that should be deleted.
fn dedup_torrents_by_hash(torrents: &[Torrent]) -> (Vec<&Torrent>, Vec<String>) {
    let mut seen_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut seen_hashes: HashMap<&str, usize> = HashMap::new();
    let mut deduped: Vec<&Torrent> = Vec::new();
    let mut duplicate_ids: Vec<String> = Vec::new();
    for torrent in torrents {
        // The SAME physical torrent can appear twice in ONE listing — a page-boundary repeat when a
        // paginated, newest-first listing races a concurrent add (the add shifts every entry up one,
        // so the boundary item reappears at the next offset). A provider id is unique per torrent, so
        // a repeated (non-empty) id is always such an artefact, never two distinct torrents. Skip the
        // repeat entirely: it must be neither kept twice NOR marked for deletion — deleting it would
        // remove the live torrent we already kept (data loss), and double-marking a genuine duplicate
        // would spawn a redundant (error-logging on TorBox) second delete. Both provider clients
        // already drop such repeats from the listing (`rd_client::drop_repeated_ids`), so this skip
        // is a second guard. The opposite race, a concurrent delete shifting entries back so one is
        // never returned, is handled in the provider clients: a multi-page listing that overlapped
        // one of our own deletes is re-listed (`provider::DeleteTracker`).
        if !torrent.id.is_empty() && !seen_ids.insert(torrent.id.as_str()) {
            continue;
        }
        // Keep (never dedup) anything that isn't a valid removal candidate: a not-yet-downloaded
        // torrent, a hashless one, OR one with an EMPTY id. An empty id can't be deleted
        // (`delete_torrent("")` targets nothing), so a same-hash empty-id pair must both be kept
        // rather than emitting `""` into the removal set — matching the hashless treatment.
        if torrent.status != "downloaded" || torrent.hash.is_empty() || torrent.id.is_empty() {
            deduped.push(torrent);
            continue;
        }
        if let Some(&existing_idx) = seen_hashes.get(torrent.hash.as_str()) {
            let kept = &deduped[existing_idx];
            // Planning only: the deletion itself is idle-gated by the caller and may be deferred.
            debug!(
                "duplicate hash {}: keeping torrent {} ({}), {} ({}) marked for deletion",
                torrent.hash, kept.id, kept.filename, torrent.id, torrent.filename
            );
            duplicate_ids.push(torrent.id.clone());
        } else {
            seen_hashes.insert(torrent.hash.as_str(), deduped.len());
            deduped.push(torrent);
        }
    }
    (deduped, duplicate_ids)
}

/// Compute the ids present in `seen` that are no longer in `current_ids` (stale entries to
/// prune from the in-memory map and the persisted cache).
fn stale_ids<V>(
    seen: &HashMap<String, V>,
    current_ids: &std::collections::HashSet<&str>,
) -> Vec<String> {
    seen.keys()
        .filter(|id| !current_ids.contains(id.as_str()))
        .cloned()
        .collect()
}

/// Flush a batch of pending listing writes to the listing cache (`Store::put_infos`), by torrent
/// id. Clears `pending_writes`.
async fn flush_db_writes(
    store: &Store,
    pending_writes: &mut Vec<(String, crate::rd_client::TorrentInfo)>,
) {
    if pending_writes.is_empty() {
        return;
    }
    let writes = std::mem::take(pending_writes);
    let count = writes.len();
    if let Err(e) = store.put_infos(writes).await {
        error!(
            "Failed to persist {} torrent listings to database: {}",
            count, e
        );
    }
}

/// Pre-populate the VFS from the cached listings and the records' placements, so the first scan's
/// diff holds only what changed. It is built in the episode naming the previous process served
/// (`Store::served_episode_names`), else in the torrents' own names, which every version before
/// `EPISODE_FILE_NAMES` served: when the naming changes, the diff of the scan that applies the
/// change ([`tick_episode_names`]) then holds every renamed folder and Jellyfin is told about them.
/// The corrected files are named as a scan names them, so a corrections read that fails builds
/// nothing. Returns the naming the tree is built in, or `None` when nothing was built and the tree
/// was left as it was.
async fn prepopulate_vfs(
    app: &AppState,
    persisted_data: &[ShownTorrent],
) -> Option<crate::vfs::EpisodeNames> {
    let names = app
        .store
        .served_episode_names()
        .await
        .unwrap_or(crate::vfs::EpisodeNames::Original);
    let corrections = match app.store.try_all_corrections().await {
        Ok(corrections) => corrections,
        Err(e) => {
            warn!("the corrections could not be read ({e}); the tree is left empty until a scan can read them");
            return None;
        }
    };
    update_vfs(
        &app.vfs,
        persisted_data,
        &app.repair_manager,
        None,
        &app.store,
        names,
        &corrections,
    )
    .await
    .map(|_| names)
}

/// Replace the served tree with an empty one through the build and swap a scan tick makes
/// ([`update_vfs`]), so Jellyfin is told which files went. A switch to another debrid account
/// (`account_move`) does it, so a read between the switch and the next scan finds no file of the
/// old account. The naming recorded as served is left as it is.
pub(crate) async fn empty_vfs(app: &AppState) {
    let names = app
        .store
        .served_episode_names()
        .await
        .unwrap_or(app.config.get().episode_file_names);
    update_vfs(
        &app.vfs,
        &[],
        &app.repair_manager,
        app.jellyfin_client.get(),
        &app.store,
        names,
        &crate::corrections::AllCorrections::default(),
    )
    .await;
}

/// Build the VFS from `current_data`, each torrent with its placements (less the torrents a repair
/// hides) and with the files `corrections` name ([`corrected_files`]), and swap it in, recording
/// the episode naming it serves, and, when it changed, tell `jellyfin` (the client the caller took
/// from the holder, if any) which files did. Returns the changes, or `None` when the build failed
/// and the previous tree was kept.
async fn update_vfs(
    vfs: &Arc<RwLock<DebridVfs>>,
    current_data: &[ShownTorrent],
    repair_manager: &Arc<RepairManager>,
    jellyfin: Option<Arc<crate::jellyfin_client::JellyfinClient>>,
    store: &Store,
    names: crate::vfs::EpisodeNames,
    corrections: &crate::corrections::AllCorrections,
) -> Option<Vec<crate::vfs::VfsChange>> {
    let hidden_ids = repair_manager.hidden_torrent_ids().await;
    let filtered = served_torrents(current_data, &hidden_ids, corrections);
    let corrected = corrected_files(&filtered, corrections);
    // SP3: resolve the live-selection map so build() shows the managed release per slot.
    let selection: crate::vfs::SelectionMap = store.all_selection().await.into_iter().collect();
    // Build the VFS off the async runtime: `build` is CPU-bound (groups + sorts + regex-matches every
    // file across the whole library), and the scan loop shares its runtime with the WebDAV server, so
    // doing it inline would stall byte-serving for large libraries. (The lock is also not held during
    // the build — only the cheap diff+swap below is.) A panic in the build task is logged and this
    // update is skipped, keeping the previous VFS rather than tearing down the scan.
    let new_vfs = match tokio::task::spawn_blocking(move || {
        DebridVfs::build_corrected(filtered, &selection, names, &corrected)
    })
    .await
    {
        Ok(v) => v,
        Err(e) => {
            error!("VFS build task failed: {e:?}; keeping previous VFS for this tick");
            return None;
        }
    };
    // Diff old vs new, then swap
    let mut vfs_lock = vfs.write().await;
    let changes = crate::vfs::diff_trees(&vfs_lock.root, &new_vfs.root, "");
    *vfs_lock = new_vfs;
    drop(vfs_lock);
    // Record the naming now served, so a restart pre-populates in it (`prepopulate_vfs`).
    if store.served_episode_names().await != Some(names) {
        if let Err(e) = store.record_served_episode_names(names).await {
            warn!("recording the episode naming the VFS serves failed: {e}");
        }
    }

    if !changes.is_empty() {
        if let Some(client) = jellyfin {
            let changes = changes.clone();
            tokio::spawn(async move {
                client.notify_changes(&changes).await;
            });
        }
    }
    Some(changes)
}

/// The torrents of `current_data` the tree serves: every one but those a repair hides
/// (`hidden_ids`), those whose release's corrections row does not decode, whatever a record places
/// of them, and those whose release has corrections and that would be shown by their fallback
/// ([`ShownTorrent::shown_by_fallback`]), under a folder named from the torrent and each file
/// under its own name, which a person said is not what it is (rule 14 of the re-match design). A
/// torrent with no corrections is shown by its fallback as before.
fn served_torrents(
    current_data: &[ShownTorrent],
    hidden_ids: &std::collections::HashSet<String>,
    corrections: &crate::corrections::AllCorrections,
) -> Vec<ShownTorrent> {
    current_data
        .iter()
        .filter(|shown| !hidden_ids.contains(&shown.info.id))
        .filter(|shown| {
            let hash = shown.info.hash.to_ascii_lowercase();
            !corrections.unreadable.contains(&hash)
                && !(corrections.has_any(&hash) && shown.shown_by_fallback())
        })
        .cloned()
        .collect()
}

/// The files of `torrents` a person corrected, each as its torrent's hash in lower case and its
/// path in the listing, which the tree names by their placement (rule 14 of the re-match design).
/// Each release's corrections are paired with its whole listing (`corrections::by_listed_path`), so
/// a correction made under another debrid service's paths finds its file, and two files of one name
/// and size each keep their own.
fn corrected_files(
    torrents: &[ShownTorrent],
    corrections: &crate::corrections::AllCorrections,
) -> std::collections::HashSet<(String, String)> {
    let mut corrected = std::collections::HashSet::new();
    for shown in torrents {
        let hash = shown.info.hash.to_ascii_lowercase();
        let Some(of_release) = corrections.by_hash.get(&hash) else {
            continue;
        };
        for path in crate::corrections::by_listed_path(of_release, &shown.info).into_keys() {
            corrected.insert((hash.clone(), path));
        }
    }
    corrected
}

// ── account mirror, dedup and the watchlist lifecycle ───────────────────────

/// Map the scraper's `MediaKind` to the VFS `MediaType` ([`MediaType::from`]).
pub(crate) fn media_type_of(kind: MediaKind) -> MediaType {
    MediaType::from(kind)
}

/// The quality of `file`, a video file of `info`, as a copy that has no scraped release to snapshot
/// (rule 4): a copy the scan places in a torrent added directly, a copy new to a torrent's record,
/// and a copy the backfill gives a quality or heals ([`backfill_owned_quality`]). It is
/// read from the file's name, with every axis the name leaves untagged filled from the TORRENT name
/// (an axis the file name tags wins). Every axis neither name tags is recorded as 0 — UNKNOWN, the
/// lowest at its resolution (see [`crate::release::is_unknown_quality`]), so a known cached
/// release may replace it. A file ABOVE the resolution ceiling keeps its real resolution
/// ([`QualitySummary::of_owned`]): recording it as `None` would make it read as unknown-lowest,
/// whereas it must stay under the corrective-downgrade rules (`ALLOW_RESOLUTION_DOWNGRADE`).
///
/// A summary is flagged `unverified` iff the file isn't MKV/MP4 — a container the probe can never
/// read (e.g. `.avi`), so the upgrade pass may replace it with an equal-quality checked copy. A
/// mirrored MKV/MP4 was never probed either, but is assumed fine: flagging every mirror copy would
/// churn the whole library through the upgrade pass.
///
/// [`QualitySummary::of_owned`]: crate::release::QualitySummary::of_owned
fn mirror_quality(
    info: &crate::rd_client::TorrentInfo,
    file: &crate::rd_client::TorrentFile,
    prefs: &crate::config::QualityPrefs,
) -> crate::release::QualitySummary {
    let name = file
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&file.path)
        .to_string();
    let mut r = crate::release::parse(&crate::release::RawCandidate {
        name: name.clone(),
        description: String::new(),
        info_hash: info.hash.clone(),
        file_idx: None,
        file_name: Some(name),
    });
    // Episode files are often untagged while the torrent name carries the quality ("Show (S02)
    // (1080p) (WebDL)" holding "S02E01.mkv"): fill every axis the file name leaves untagged from the
    // torrent name. An axis the file name tags always wins, and the container stays the file's.
    let torrent_name = if info.filename.is_empty() {
        &info.original_filename
    } else {
        &info.filename
    };
    if !torrent_name.is_empty() {
        use crate::release::{Codec, Source};
        let t = crate::release::parse(&crate::release::RawCandidate {
            name: torrent_name.clone(),
            description: String::new(),
            info_hash: info.hash.clone(),
            file_idx: None,
            file_name: None,
        });
        if r.resolution.is_none() {
            r.resolution = t.resolution;
        }
        if r.source == Source::Other && !matches!(t.source, Source::Cam | Source::Other) {
            r.source = t.source;
        }
        if r.codec == Codec::Other {
            r.codec = t.codec;
        }
        r.hdr |= t.hdr;
    }
    r.cached = true; // present in the provider listing == available
    let mut summary = crate::release::QualitySummary::of_owned(&r, prefs);
    // `r.container` is `Container::from_name` of the file name parsed above.
    summary.unverified = !r.container.is_verifiable();
    summary
}

/// The quality of the largest video file of `info` the VFS serves
/// ([`crate::vfs::emittable_video_files`]: selected, with a link where Real-Debrid pairs them), as
/// [`mirror_quality`] reads it: what [`backfill_owned_quality`] reads the quality of a record whose
/// files are unread from, as no file of it is placed yet. An unselected file (a Real-Debrid
/// multi-version torrent can list a bigger 2160p/REMUX file it never selected) is never shown, so
/// its quality must not stand for the copy. `None` when there is no such video file: a record
/// whose file names are unknown stays unknown-lowest, so a playable copy is never removed in its
/// favour.
fn largest_file_quality(
    info: &crate::rd_client::TorrentInfo,
    prefs: &crate::config::QualityPrefs,
) -> Option<crate::release::QualitySummary> {
    let file = crate::vfs::emittable_video_files(info)
        .into_iter()
        .max_by_key(|f| f.bytes)?;
    Some(mirror_quality(info, file, prefs))
}

/// Give each copy of a `Verified` torrent that counts and whose listing is in `infos` the quality
/// its file names show, where it has none or, for a torrent added directly, where it leaves an
/// axis untagged that the names now tag (ruling 24). A record whose files are read is read one
/// file at a time (rule 4): each file [`TorrentRecord::quality_files`] names for a title the
/// torrent holds, from its own name ([`mirror_quality`]); a file beside a film, or one placed on
/// nothing, is no copy and is left alone. A record whose files are unread is read from its
/// torrent's largest video file ([`largest_file_quality`]), and the reading goes to its unread
/// quality, which [`Store::place_unread`] gives to the title's copy once the scan places the files.
///
/// A copy with NO quality, whatever its torrent's origin, takes the reading: one version 9 recorded
/// before quality capture or as `None` for sitting above the ceiling, a fetched row the step to
/// version 10 carried with a null quality, or a record waiting for TMDB to place its files.
/// Without one it reads as unknown-lowest, and the upgrade engine would treat an over-ceiling copy
/// as unknown instead of keeping it under the corrective-downgrade rules.
///
/// A copy of a torrent added directly whose quality leaves an axis untagged (a resolution or source
/// tier of 0) that its file name now tags is healed: older builds read no resolution glued in by
/// underscores (`Movie_2019_2160p_UHD_BluRay`), so such a 2160p copy was recorded as
/// unknown-lowest, and the upgrade engine would have replaced it with a cached 1080p release and
/// deleted it with no `ALLOW_RESOLUTION_DOWNGRADE`. The new reading is written only when it tags an
/// axis the stored one left at 0 and untags none, and it keeps the stored `unverified` flag
/// (`observe` sets it on a copy whose tracks or audio it could not check), so a healed unchecked
/// copy is still replaced by a checked one. A copy DMM fetched, the replacement of one added
/// directly among them, keeps the quality of the release it fetched, and a `Pending` one gets its
/// quality from `observe`.
///
/// Each write is a compare-and-set on the one file ([`Store::set_copy_quality_if`]) or on the
/// unread quality ([`Store::set_unread_quality_if`]), so a quality `observe` or an upgrade wrote
/// meanwhile wins, and a record forgotten meanwhile is never written back. The other films of a
/// set keep theirs.
///
/// Run by the scan loop's account-mirror pass (so the dedup pass right after it sees the result)
/// and at the start of every upgrade tick (from the persisted listings). Returns how many
/// qualities it wrote.
pub(crate) async fn backfill_owned_quality(
    store: &Store,
    prefs: &crate::config::QualityPrefs,
    records: &[(String, TorrentRecord)],
    infos: &[&crate::rd_client::TorrentInfo],
) -> usize {
    // The first listing of each hash, as a torrent listed twice is one torrent.
    let mut listed: HashMap<String, &crate::rd_client::TorrentInfo> = HashMap::new();
    for info in infos {
        listed
            .entry(info.hash.to_ascii_lowercase())
            .or_insert(*info);
    }
    let mut filled = 0usize;
    for (hash, rec) in records {
        if rec.status != OwnedStatus::Verified || !rec.counts() {
            continue;
        }
        let Some(info) = listed.get(&hash.to_ascii_lowercase()) else {
            continue;
        };
        let heals = rec.origin == Origin::AddedDirectly;
        // Each quality to write, with the file it goes to (`None`: the unread quality) and the
        // quality the store must still hold.
        let mut writes = Vec::new();
        match &rec.files {
            Files::Unread { quality, .. } => {
                if may_backfill(quality.as_ref(), heals) {
                    if let Some(new) = largest_file_quality(info, prefs)
                        .and_then(|reading| backfilled_quality(quality.as_ref(), reading, heals))
                    {
                        writes.push((None, quality.clone(), new));
                    }
                }
            }
            Files::Read(files) => {
                let copies: std::collections::BTreeSet<usize> = rec
                    .titles
                    .iter()
                    .flat_map(|t| rec.quality_files(t.kind, t.tmdb_id))
                    .collect();
                for file in copies.into_iter().map(|i| &files[i]) {
                    if !may_backfill(file.quality.as_ref(), heals) {
                        continue;
                    }
                    let Some(listed_file) = info.files.iter().find(|f| f.path == file.path) else {
                        continue;
                    };
                    let reading = mirror_quality(info, listed_file, prefs);
                    if let Some(new) = backfilled_quality(file.quality.as_ref(), reading, heals) {
                        writes.push((Some(file.path.clone()), file.quality.clone(), new));
                    }
                }
            }
        }
        for (path, expected, new) in writes {
            let written = match path {
                Some(path) => {
                    store
                        .set_copy_quality_if(hash.clone(), path, expected, new)
                        .await
                }
                None => {
                    store
                        .set_unread_quality_if(hash.clone(), expected, new)
                        .await
                }
            };
            match written {
                Ok(true) => filled += 1,
                Ok(false) => {}
                Err(e) => warn!("quality backfill for {} failed: {}", hash, e),
            }
        }
    }
    if filled > 0 {
        info!(
            "quality: wrote {} quality reading(s) taken from file names",
            filled
        );
    }
    filled
}

/// Whether [`backfill_owned_quality`] reads a copy whose quality is `stored` at all: one with
/// none, whatever its torrent's origin, and, in a torrent added directly (`heals`), one whose
/// resolution or source tier is untagged. A quality that tags both axes is never read again.
fn may_backfill(stored: Option<&crate::release::QualitySummary>, heals: bool) -> bool {
    stored.is_none_or(|q| heals && (q.resolution == 0 || q.source_tier == 0))
}

/// What [`backfill_owned_quality`] writes over `stored` from a copy's `reading`, or `None` when
/// it writes nothing: the reading where there is no quality; in a torrent added directly
/// (`heals`), a reading that tags an axis the stored quality left at 0 and untags none, keeping
/// the stored `unverified` flag (`observe` sets it on a copy whose audio it could not check, and
/// the heal fixes the axes, never that flag).
fn backfilled_quality(
    stored: Option<&crate::release::QualitySummary>,
    reading: crate::release::QualitySummary,
    heals: bool,
) -> Option<crate::release::QualitySummary> {
    let Some(old) = stored else {
        return Some(reading);
    };
    let tags_more = (old.resolution == 0 && reading.resolution != 0)
        || (old.source_tier == 0 && reading.source_tier != 0);
    let loses_none = (old.resolution == 0 || reading.resolution != 0)
        && (old.source_tier == 0 || reading.source_tier != 0);
    (heals && tags_more && loses_none).then_some(crate::release::QualitySummary {
        unverified: reading.unverified || old.unverified,
        ..reading
    })
}

/// The hashes of the records whose torrent looks gone from the provider: a `Verified` record of a
/// torrent added directly (the account mirror's), whatever it holds (several titles, none, or
/// nothing that counts, rule 7), whose lowercased hash is absent from `present` (the current
/// provider listing). A torrent DMM fetched is left to the acquire/reconcile lifecycle. Returns
/// empty when `listing_empty` — a wholesale-empty listing is an untrustworthy reap signal (same
/// guard as `observe`). The reaper acts on a hash only once two trusted listings in a row lack it
/// ([`reap_absent_mirror_owned`]).
fn absent_mirror_records_to_reap(
    records: &[(String, TorrentRecord)],
    present: &std::collections::HashSet<String>,
    listing_empty: bool,
) -> Vec<String> {
    if listing_empty {
        return Vec::new();
    }
    records
        .iter()
        .filter(|(hash, rec)| {
            rec.status == OwnedStatus::Verified
                && rec.origin == Origin::AddedDirectly
                && !present.contains(&hash.to_ascii_lowercase())
        })
        .map(|(hash, _)| hash.clone())
        .collect()
}

/// [`absent_mirror_records_to_reap`] over the store's records, lowercased: what the daily
/// maintenance notes for the reaper to confirm on the next trusted listing.
async fn absent_mirror_hashes(
    store: &Store,
    present: &std::collections::HashSet<String>,
    listing_empty: bool,
) -> std::collections::HashSet<String> {
    absent_mirror_records_to_reap(&store.all_torrents().await, present, listing_empty)
        .into_iter()
        .map(|h| h.to_ascii_lowercase())
        .collect()
}

/// Reap the dangling account-mirror records identified by [`absent_mirror_records_to_reap`] that
/// the previous trusted listing lacked too (`confirmed`, lowercased): each record goes whole, once,
/// with the selection slots that name its torrent (as the blacklisted-phantom reaper in
/// `record_mirror_owned` does). Store-only — the torrent is already absent from the provider, so
/// there is nothing to delete and no stream to interrupt (no idle-gate needed). Requiring two
/// listings keeps one that misses a present torrent (a page shift from a delete made outside this
/// process) from reaping it. A wrongful reap is not free: `record_mirror_owned` re-mirrors the hash
/// next tick, but only as a bare record (quality from its file names, no TMDB languages, and an
/// empty IMDB id while TMDB fails), and its selection slots are lost. Returns the number of records
/// reaped.
async fn reap_absent_mirror_owned(
    store: &Store,
    present: &std::collections::HashSet<String>,
    listing_empty: bool,
    confirmed: &std::collections::HashSet<String>,
) -> usize {
    if confirmed.is_empty() {
        return 0;
    }
    let records = store.all_torrents().await;
    let to_reap: Vec<String> = absent_mirror_records_to_reap(&records, present, listing_empty)
        .into_iter()
        .filter(|h| confirmed.contains(&h.to_ascii_lowercase()))
        .collect();
    if to_reap.is_empty() {
        return 0;
    }
    let mut reaped = 0;
    for h in &to_reap {
        // Only count a record as reaped once it is ACTUALLY gone — log (don't swallow via `let _`) a
        // transient store error so a reported reap count can't overstate what happened.
        // `forget_torrent` drops the record and its slots in one transaction, so a failure leaves
        // both: the next daily prune tick notes the record again, and the trusted listing after
        // that confirms it.
        match store.forget_torrent(h.clone()).await {
            Ok(_) => reaped += 1,
            Err(e) => warn!(
                "reap: failed to remove absent-mirror owned record {} ({}); retried after the next daily prune tick",
                h, e
            ),
        }
    }
    reaped
}

/// Fill the empty IMDB id of every title a present, `Verified` record that counts holds (via TMDB
/// `external_ids`), each title of a set among them. The account mirror writes an empty id when
/// that lookup fails transiently, and never revisits a hash it already holds, and a title a re-read
/// file list brings into a record has none either; without this such a copy stays un-upgradeable
/// (the upgrade engine scrapes by IMDB id) and is never re-acquired once it lapses — for as long as
/// the torrent stays in the account. Run on the scan loop's daily prune tick. One lookup per title
/// per pass, and an id it finds goes to every record that holds the title with an empty one
/// ([`Store::set_title_imdb_id_if_empty`] — atomic, never overwrites); a definitive "no IMDB id"
/// or a 4xx such as an unknown TMDB id writes nothing. A TRANSIENT failure (a TMDB outage) ends the
/// pass, so an outage costs one retry budget a day rather than one per title; everything left is
/// retried on the next daily tick. `stop` is asked before each title's lookup and ends the pass
/// when it holds (a switch to another debrid account waits for the scan tick). A title that only a
/// `Pending` record (`observe`'s), an absent hash (nothing to upgrade or re-acquire from) or a
/// record that is only shown holds is not looked up. Returns how many ids it wrote, one per title
/// of each record it filled.
pub(crate) async fn backfill_missing_imdb_ids(
    store: &Store,
    tmdb: &TmdbClient,
    present: &std::collections::HashSet<String>,
    stop: impl Fn() -> bool,
) -> usize {
    // Each title to look up once, in the order of the records.
    let mut seen: std::collections::HashSet<(MediaType, u64)> = std::collections::HashSet::new();
    let titles: Vec<(MediaKind, u64)> = store
        .all_torrents()
        .await
        .into_iter()
        .filter(|(h, r)| {
            r.status == OwnedStatus::Verified
                && r.counts()
                && present.contains(&h.to_ascii_lowercase())
        })
        .flat_map(|(_, r)| r.titles)
        .filter(|t| t.imdb_id.is_empty() && seen.insert((media_type_of(t.kind), t.tmdb_id)))
        .map(|t| (t.kind, t.tmdb_id))
        .collect();
    let mut filled = 0usize;
    for (kind, tmdb_id) in titles {
        // Before each title's lookup: what is left waits for the next pass.
        if stop() {
            break;
        }
        let imdb = match tmdb.external_imdb_id(tmdb_id, media_type_of(kind)).await {
            Ok(answer) => answer,
            Err(e) if crate::tmdb_client::error_is_permanent(&e) => {
                debug!("imdb backfill: TMDB has no IMDB id for tmdb {tmdb_id} ({e})");
                None
            }
            Err(e) => {
                debug!(
                    "imdb backfill: TMDB lookup for tmdb {tmdb_id} failed ({e}); retrying on the next daily tick"
                );
                break;
            }
        };
        let Some(imdb) = imdb else {
            continue;
        };
        match store.set_title_imdb_id_if_empty(kind, tmdb_id, imdb).await {
            Ok(written) => filled += written,
            Err(e) => warn!("imdb backfill for tmdb {} failed: {}", tmdb_id, e),
        }
    }
    if filled > 0 {
        info!("mirror: filled {filled} missing IMDB id(s)");
    }
    filled
}

/// Record every present torrent of `current_data` that has no record and whose files the scan
/// placed, as a torrent **added directly** (the "account mirror", rule 7): `Verified`, holding every
/// title a file of it is placed on or beside, each copy with the quality of its own file (rule 4,
/// [`mirror_quality`]). A torrent of which no file could be placed is recorded the same way with no
/// title. This makes the reconciler aware of the user's pre-existing library so it never
/// re-acquires a title that is already present (the duplicate fix) and so a season pack's episodes
/// count as owned (kills `monitor_episodes` churn).
///
/// A torrent added directly is owned and upgradeable as a fetched one is: the daily quality-upgrade
/// and consolidation path replaces its copies, and the watchlist lifecycle keeps or removes it with
/// its titles. Three things set it apart (`keeping`): dedup and an upgrade never remove one that
/// holds a file DMM could not place (rule 31) or is a set DMM could not split (ruling 23, which the
/// list rule keeps too); an upgrade keeps one whose files are unread unless its listing shows a
/// single film (ruling 26); and a title it holds waits for the designated user (rule 26).
///
/// The IMDB id of each title is resolved from TMDB so the upgrade engine (IMDB-keyed) can actually
/// re-scrape it; a per-title cache avoids repeat lookups in a pass. A resolution failure is
/// non-fatal — the record is still
/// written, but with an empty `imdb_id` the title is then kept yet NOT upgrade/re-acquire-eligible
/// (both need an IMDB id) until the scan loop's daily [`backfill_missing_imdb_ids`] fills it; TMDB
/// lookup failures are rare/transient and playback still works via on-read repair, so this degrades
/// gracefully rather than failing the mirror.
///
/// Never overwrites a record that counts (`Store::put_torrent_if_absent`): a hash the engine
/// already owns (or a previously-recorded mirror hash) is left untouched, so an in-flight `Pending`
/// acquisition or a fetched record's origin and placements are never clobbered. Each copy of a
/// `Verified` torrent with NO quality gets one from its file names, whatever the torrent's origin,
/// and a copy added directly whose quality leaves a resolution or source tier untagged that the
/// names now tag has that quality healed, by compare-and-set and keeping its `unverified` flag
/// (both [`backfill_owned_quality`]).
/// A hash the engine has blacklisted (for any title) is recorded as only shown (rule 7): shown,
/// counting for nothing, with no IMDB lookup. A record only shown, whose files are read, starts to
/// count while its hash is not blacklisted (one whose blacklisting has lapsed, and one never
/// blacklisted, which the schema step carried or `Store::put_authoritative` wrote), and its titles
/// are looked up and reported as the mirror's new records are (step 6 of the scan). It never records, nor makes count, a hash with an
/// open staging intent (an upgrade candidate or an acquisition being added, or cut off mid-add,
/// before it was checked or recorded), nor records a release a move to another debrid account
/// still waits for (`account_move::waiting_hashes`): the move's run writes the record of one DMM
/// fetched as the old account held it (rule 45), and closes the item of one added directly, which a
/// later pass records. It does remove records: a phantom — a `Verified` record of
/// a torrent added directly that counts, whatever titles it holds, adopted no later than its
/// hash's newest non-"Dead" blacklist entry — is reaped together with its selection slots. Nor
/// does it record a torrent whose cached info lists no emittable video file (a lapsed TorBox
/// entry, or one first seen with `files: null`): nothing could be played from it, yet its record
/// would count its titles as owned and available. Such a record an earlier build wrote, which
/// version 10 holds with its files unread (`Verified`, added directly, no episodes and no
/// quality), is dropped, and the torrent is recorded once its files are back and placed; a record
/// whose files are read keeps its placements (rule 16). A torrent with no record whose files a
/// TMDB outage left unplaced shows nothing placed, and is recorded once they are placed.
/// The IMDB lookup stops for the rest of a pass at the first transient TMDB failure (a TMDB outage
/// would otherwise cost every new title a full retry budget, inline in the scan loop); the records
/// it skips get an empty id, filled by the daily [`backfill_missing_imdb_ids`].
///
/// Nor does it record, or make count, a hash DMM removed at or after `listing_at`,
/// the time the scan tick asked for the listing behind `current_data`, or at most
/// [`MIRROR_REMOVAL_LAG_SECS`] before it ([`removed_since`]): that listing may predate the delete,
/// or lag it.
///
/// It asks `stop` before each TMDB lookup. The scan tick passes whether a switch to another debrid
/// account waits for the run gate, since the first pass over an account that holds hundreds of
/// titles asks TMDB once for each, at least 100 ms apart. When `stop` says so, the pass records
/// nothing more and says it stopped ([`MirrorPass::stopped`]); what it recorded stays, and the next
/// pass records the rest.
///
/// Returns the titles this pass brought into the library ([`MirrorPass::new_titles`]), in the order
/// it first recorded each: every title of a torrent added directly it recorded, or made count, that
/// had no copy in the pass's snapshot (rule 26). A title held by several new torrents is reported
/// once, a title already owned is not reported, and neither is a title of a fetched torrent's
/// record that starts to count (rule 27).
pub(crate) async fn record_mirror_owned(
    store: &Store,
    tmdb: &TmdbClient,
    prefs: &crate::config::QualityPrefs,
    current_data: &[ShownTorrent],
    listing_at: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> MirrorPass {
    let mut stopped = false;
    let mut new_titles = Vec::new();
    let now = crate::now_unix_secs();
    // Resolve each title's IMDB id at most once per pass (many torrents can share a tmdb_id).
    let mut imdb_cache: HashMap<(MediaType, u64), String> = HashMap::new();
    // Set by the first transient TMDB failure of the pass: TMDB is not asked again this pass.
    let mut tmdb_unavailable = false;
    // Hashes with an open staging intent: an upgrade candidate or an acquisition being added, or
    // cut off mid-add (`upgrade::sweep_staging_intents` deletes those). Such a torrent is a
    // candidate nothing has checked yet, so it is never adopted. Read BEFORE the owned snapshot:
    // `record_staged` (and `acquire`, with its `Pending` record) writes the owned record before it
    // closes the intent, so a candidate is always in one snapshot or the other.
    let staging: std::collections::HashSet<String> = store
        .all_staging_intents()
        .await
        .into_iter()
        .map(|(h, _)| h)
        .collect();
    // Releases a move to another debrid account still waits for, which the scan tick after the
    // switch can list before the move's run does: that run writes the record of one DMM fetched as
    // the old account held it (rule 45), so the mirror never records it as added directly, and
    // closes the item of one added directly, which a later pass then records. When the move's state
    // cannot be read, no torrent without a record is recorded this pass.
    let moving: Option<std::collections::HashSet<String>> =
        match crate::account_move::waiting_hashes(store).await {
            Ok(hashes) => Some(hashes.into_iter().collect()),
            Err(e) => {
                warn!("mirror: the state of the account move could not be read ({e}); recording nothing new this pass");
                None
            }
        };
    // Snapshot the records in ONE read transaction up front, rather than a separate `get_torrent`
    // per present torrent (N sequential redb round-trips every scan tick — costly for a large
    // library). Each provider torrent has a unique hash, so this pass never writes a hash it would
    // also need to re-check, making the snapshot safe for the whole pass.
    let records = store.all_torrents().await;
    let recorded_by_hash: HashMap<&str, &TorrentRecord> = records
        .iter()
        .map(|(hash, rec)| (hash.as_str(), rec))
        .collect();
    let all_copies = crate::torrents::copies(&records);
    // The titles in the library when the pass began, and then also those it has reported, so a
    // title is reported at most once and never for another copy of something already owned.
    let mut known_titles: std::collections::HashSet<(MediaType, u64)> = all_copies
        .iter()
        .map(|(_, rec)| (media_type_of(rec.request.kind), rec.request.tmdb_id))
        .collect();
    // A user who adds a removed torrent back is recorded at most the listing's lag later. Every
    // removal (the reconcile job's `execute_remove`, a fetch's, dedup's and `observe`'s) writes the
    // mark in the transaction that forgets the record (`Store::mark_removed_and_forget`), and this
    // is read after the snapshot, so a removed hash whose record is missing from the snapshot is
    // already marked here.
    let removed_since_listing = removed_since(store, listing_at).await;
    // Hashes the engine has REJECTED (wrong title / bad audio / corrupt / dead). Never
    // re-adopt one as a mirror copy: a torrent that `observe`/upgrade-staging rejected (and
    // blacklisted) but couldn't immediately delete — or that a concurrent scan caught mid-staging —
    // must not come back as a `Verified` record added directly that counts, of a release the
    // engine rejected; it is recorded only shown (rule 7). Loaded once per tick; hash-scoped so it
    // catches a wrong-title re-identification too.
    let blacklisted: std::collections::HashSet<String> = store.all_blacklisted_hashes().await;
    // Consistency reaper for a narrow race: a scan adopting a torrent that upgrade staging then
    // rejects, deletes and blacklists (the blacklisting gates: WrongTitle / probe-Reject).
    // `scan_tick` already keeps out of the tick any hash whose intent was open
    // before its listing (`staging_before`) or still open at the staging sweep, so the race needs a
    // whole staging that opens its intent after the `staging_before` read and closes it (once the
    // delete succeeded, before the blacklist write) ahead of the sweep, and so of the intents
    // snapshot above, with the blacklist landing after this pass read it. It leaves a Verified
    // record added directly for a now-absent (or rejected) hash that nothing else cleans
    // (dedup/observe ignore absent/mirror records). Reap it (store-only — no provider handle here;
    // the next pass records a still-present blacklisted torrent as only shown, as the loop below
    // records one). The race adopts the record BEFORE staging blacklists the hash, so only a
    // `Verified` record added directly that counts, no newer than its hash's newest blacklist
    // entry, is a phantom, whatever titles it holds (several, or none). Left alone: a record DMM
    // fetched or a `Pending` one, whose lifecycle `observe` owns; a record that is only shown,
    // which is what this pass records for a blacklisted hash, and which a blacklisting in the
    // second it was recorded must not undo; a record staged or acquired for this title AFTER
    // another title blacklisted the hash (the engine filters candidates by the per-title blacklist
    // only). A "Dead" entry doesn't count either. `fail_and_reacquire` blacklists a hash only once
    // every delete of it has succeeded, so a record it keeps for a delete retry carries no entry,
    // and this reaper can't drop it (mirror records included).
    // A NON-blacklisting staging rejection (unverifiable Accept, probe Defer, not cached, a partial
    // or multi-season pack, ...) whose torrent a concurrent scan mirrored leaves an absent record
    // added directly behind. Until the daily `reap_absent_mirror_owned` drops it, its hash counts
    // as owned for its titles: it is not re-staged, and it sits in their upgrade baseline. Once it
    // is reaped, a later upgrade pass can stage the candidate again.
    let newest_rejection = if records
        .iter()
        .any(|(h, _)| blacklisted.contains(&h.to_ascii_lowercase()))
    {
        store.blacklist_newest_at_by_hash(&["Dead"]).await
    } else {
        HashMap::new()
    };
    let phantoms: Vec<&str> = records
        .iter()
        .filter(|(h, rec)| {
            rec.origin == Origin::AddedDirectly
                && rec.status == OwnedStatus::Verified
                && rec.counts()
                && newest_rejection
                    .get(&h.to_ascii_lowercase())
                    .is_some_and(|at| rec.added_at <= *at)
        })
        .map(|(h, _)| h.as_str())
        .collect();
    if !phantoms.is_empty() {
        let mut reaped = 0;
        for h in &phantoms {
            // Count only records ACTUALLY removed; log (don't swallow) a transient store error so the
            // reaped count can't overstate what happened (retried next tick). `forget_torrent` drops the
            // record and its slots in one transaction, so a failure leaves no slot serving the
            // blacklisted torrent with no record behind it.
            match store.forget_torrent(h.to_string()).await {
                Ok(_) => reaped += 1,
                Err(e) => warn!(
                    "mirror: failed to reap phantom owned record {} ({}); will retry",
                    h, e
                ),
            }
        }
        info!(
            "mirror: reaped {} blacklisted phantom owned record(s)",
            reaped
        );
    }
    // A mirror record of a torrent whose cached info lists no video file is dropped, store-only:
    // nothing can be played from it, yet its listed hash read as an owned, available copy, so the
    // reconciler never re-acquired a listed movie, and `acquire` answered every episode of a listed
    // show with it (`monitor_episodes` then stopped asking). Earlier builds adopted such a torrent
    // (a lapsed TorBox entry, or one first seen with `files: null`); the loop below no longer does,
    // and adopts it with its files placed and each copy's quality once its files are back. Only a
    // record that torrent alone explains: `Verified`, added directly, its files unread with no
    // episodes and no quality, as the step to version 10 carried such a record over. A record DMM
    // fetched, one with episodes or a quality, and one whose files are read are left alone: a list
    // that comes back empty changes no placement (rule 16), so a lapsed TorBox entry keeps its
    // record.
    let fileless: std::collections::HashSet<String> = current_data
        .iter()
        .filter(|shown| crate::vfs::emittable_video_files(&shown.info).is_empty())
        .map(|shown| shown.info.hash.to_ascii_lowercase())
        .collect();
    for (h, rec) in &records {
        let unread_and_empty = matches!(
            &rec.files,
            Files::Unread { episodes, quality: None } if episodes.is_empty()
        );
        if rec.status == OwnedStatus::Verified
            && rec.origin == Origin::AddedDirectly
            && unread_and_empty
            && fileless.contains(&h.to_ascii_lowercase())
        {
            match store.forget_torrent(h.clone()).await {
                Ok(_) => info!(
                    "mirror: dropped the record of {}: its torrent lists no video file",
                    h
                ),
                Err(e) => warn!(
                    "mirror: failed to drop the record of {}, whose torrent lists no video file ({}); will retry",
                    h, e
                ),
            }
        }
    }
    // Copies with NO quality (mirrored before quality capture existed, recorded `None` for being
    // above the ceiling, or carried by the step with none), and copies added directly with an axis
    // an older parser left untagged, get their quality read from their file names, so the dedup
    // pass that follows this one in the scan tick ranks them by what they really are.
    let infos: Vec<&crate::rd_client::TorrentInfo> =
        current_data.iter().map(|shown| &shown.info).collect();
    backfill_owned_quality(store, prefs, &records, &infos).await;
    let (mut recorded, mut recorded_shown_only, mut counting) = (0usize, 0usize, 0usize);
    'torrents: for shown in current_data {
        let info = &shown.info;
        let hash = info.hash.to_ascii_lowercase();
        if hash.is_empty() {
            continue;
        }
        // A record that counts, or one whose files are unread (the scan places those), is left
        // intact: never clobber an in-flight Pending acquisition or a fetched record. A record that
        // is only shown starts to count while its hash is not blacklisted (step 6).
        let only_shown = match recorded_by_hash.get(hash.as_str()) {
            None => None,
            Some(rec) if rec.shown_only && rec.files_read() => Some(*rec),
            Some(_) => continue,
        };
        if only_shown.is_some() && blacklisted.contains(&hash) {
            continue;
        }
        // Removed since this listing was fetched, or too shortly before it → not recorded from it
        // (see `removed_since_listing`). A listing fetched after the lag window records it if the
        // torrent is really there.
        if removed_since_listing.contains(&hash) {
            debug!(
                "mirror: {} ({}) was removed after this listing was fetched or within its lag; not recording it from it",
                hash, info.filename
            );
            continue;
        }
        // An upgrade candidate or an acquisition being added (or cut off mid-add) → never recorded
        // (see `staging`).
        if staging.contains(&hash) {
            continue;
        }
        // A release a move still waits for → left to the move (see `moving`).
        if only_shown.is_none() && moving.as_ref().is_none_or(|m| m.contains(&hash)) {
            continue;
        }
        // No video file to play (see `fileless` above) → not recorded until its files are back:
        // unowned, its titles are acquired as missing, while `acquire` and the upgrade engine still
        // never add a hash already in the account.
        if fileless.contains(&hash) {
            debug!(
                "mirror: {} ({}) lists no video file; not recording it until its files are back",
                hash, info.filename
            );
            continue;
        }
        // A torrent whose files a TMDB outage left unplaced shows nothing placed, and is recorded
        // once they are placed (rule 15).
        if only_shown.is_none() && shown.placed.files.is_empty() {
            continue;
        }
        // Engine-rejected → recorded only shown, so it counts for nothing (rule 7; see
        // `blacklisted` above).
        let shown_only = only_shown.is_none() && blacklisted.contains(&hash);
        let titles = match only_shown {
            Some(rec) => &rec.titles,
            None => &shown.placed.titles,
        };
        // Best-effort IMDB resolution (cached per title) so the upgrade engine can re-scrape each
        // title. Neither TMDB language is fetched here: the upgrade pass backfills both
        // (only-if-unset) from one TMDB `details` call on the title's next visit.
        let mut imdb_ids: HashMap<(MediaType, u64), String> = HashMap::new();
        if !shown_only {
            for title in titles.iter().filter(|t| t.imdb_id.is_empty()) {
                let key = (media_type_of(title.kind), title.tmdb_id);
                let cached = imdb_cache.get(&key).cloned();
                if cached.is_none() && !tmdb_unavailable && stop() {
                    stopped = true;
                    break 'torrents;
                }
                let imdb_id = match cached {
                    Some(cached) => cached,
                    None => {
                        mirror_imdb_id(tmdb, &mut imdb_cache, &mut tmdb_unavailable, key.clone())
                            .await
                    }
                };
                imdb_ids.insert(key, imdb_id);
            }
        }
        let (origin, written) = match only_shown {
            // Made to count as a new record is written: each copy with no quality takes its own
            // file's, and the record counts as added now, keeping when it was first written
            // (`TorrentRecord::written_again`). So this tick's dedup does not rank it
            // lowest, and leaves its titles alone for the idle window (`fresh_dedup_groups`).
            Some(rec) => (rec.origin, {
                let (info, prefs) = (info.clone(), prefs.clone());
                store
                    .update_torrent(hash.clone(), move |stored| {
                        if !stored.shown_only {
                            return false;
                        }
                        stored.shown_only = false;
                        stored.written_again(now);
                        fill_imdb_ids(&mut stored.titles, &imdb_ids);
                        give_new_copies_quality(&info, stored, &nothing_placed(), &prefs);
                        true
                    })
                    .await
            }),
            None => {
                let mut placed = shown.placed.clone();
                fill_imdb_ids(&mut placed.titles, &imdb_ids);
                let mut rec = TorrentRecord {
                    // Added directly: owned and upgradeable as a fetched torrent is, with what
                    // `keeping` gives a torrent added directly; the lifecycle keeps or removes it
                    // with its titles.
                    origin: Origin::AddedDirectly,
                    added_at: now,
                    first_written: None,
                    status: OwnedStatus::Verified,
                    fetched_for: None,
                    shown_only,
                    titles: placed.titles,
                    files: Files::Read(placed.files),
                    re_added: None,
                };
                give_new_copies_quality(info, &mut rec, &nothing_placed(), prefs);
                // Write ONLY if no record that counts exists, ATOMICALLY: the per-title TMDB lookup
                // above is an await point, so a concurrent `engine.acquire` (separate scheduler task)
                // could have written a fetched record for this hash since the snapshot was taken. A
                // check-then-blind write leaves a race window between the two transactions;
                // `put_torrent_if_absent` does the check-and-insert in one transaction, so the
                // mirror can never relabel a fetched copy as one added directly.
                (
                    Origin::AddedDirectly,
                    store.put_torrent_if_absent(hash.clone(), rec).await,
                )
            }
        };
        match written {
            Ok(true) => {
                match only_shown {
                    Some(_) => counting += 1,
                    None if shown_only => recorded_shown_only += 1,
                    None => recorded += 1,
                }
                if !shown_only && origin == Origin::AddedDirectly {
                    for title in titles {
                        let key = (media_type_of(title.kind), title.tmdb_id);
                        if known_titles.insert(key.clone()) {
                            new_titles.push(key);
                        }
                    }
                }
            }
            Ok(false) => {} // a record that counts exists for this hash — leave it intact
            Err(e) => warn!("mirror: failed to record {}: {}", hash, e),
        }
    }
    if recorded > 0 {
        info!("mirror: recorded {} torrent(s) added directly", recorded);
    }
    if recorded_shown_only > 0 {
        info!(
            "mirror: recorded {} blacklisted torrent(s) as only shown, counting for nothing",
            recorded_shown_only
        );
    }
    if counting > 0 {
        info!(
            "mirror: {} torrent(s) that were only shown now count, as their hashes are not blacklisted",
            counting
        );
    }
    MirrorPass {
        new_titles,
        stopped,
    }
}

/// The IMDB id of the title `key` for a record the account mirror writes or makes count, from
/// TMDB's external ids. A DEFINITIVE answer is kept in `cache` for the rest of the pass: an id, or
/// an empty id for a confirmed "no IMDB id" or a permanent 4xx. A TRANSIENT failure gives an empty
/// id that is not kept and sets `unavailable`, after which the pass asks TMDB nothing more (a
/// circuit breaker, as the placing and the IMDB backfill have): every remaining new title would
/// otherwise spend the whole TMDB retry budget during an outage. The daily
/// [`backfill_missing_imdb_ids`] fills an empty id.
async fn mirror_imdb_id(
    tmdb: &TmdbClient,
    cache: &mut HashMap<(MediaType, u64), String>,
    unavailable: &mut bool,
    key: (MediaType, u64),
) -> String {
    if *unavailable {
        return String::new();
    }
    let (media_type, tmdb_id) = key.clone();
    match tmdb.external_imdb_id(tmdb_id, media_type).await {
        Ok(found) => {
            let resolved = found.unwrap_or_default();
            cache.insert(key, resolved.clone());
            resolved
        }
        Err(e) if crate::tmdb_client::error_is_permanent(&e) => {
            debug!(
                "mirror: IMDB resolution for tmdb {} failed permanently ({}); recording none",
                tmdb_id, e
            );
            cache.insert(key, String::new());
            String::new()
        }
        Err(e) => {
            debug!(
                "mirror: IMDB resolution for tmdb {} failed transiently ({}); not asking TMDB again this pass",
                tmdb_id, e
            );
            *unavailable = true;
            String::new()
        }
    }
}

/// Give each of `titles` that has no IMDB id the one `ids` holds for it.
fn fill_imdb_ids(titles: &mut [HeldTitle], ids: &HashMap<(MediaType, u64), String>) {
    for title in titles.iter_mut().filter(|t| t.imdb_id.is_empty()) {
        if let Some(id) = ids.get(&(media_type_of(title.kind), title.tmdb_id)) {
            title.imdb_id = id.clone();
        }
    }
}

/// What a pass of the account mirror did ([`record_mirror_owned`]).
#[derive(Debug, Default)]
pub(crate) struct MirrorPass {
    /// Every title of every torrent added directly that the pass recorded, or made count, that was
    /// new to the library, each once, in the order the pass first recorded it.
    pub(crate) new_titles: Vec<(MediaType, u64)>,
    /// Whether the pass stopped before its end because `stop` said so.
    pub(crate) stopped: bool,
}

/// One reconcile decision, derived from the store and the provider listing. Executed by
/// `execute_acquire` / `execute_remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReconcileOp {
    Acquire {
        tmdb_id: u64,
        kind: MediaKind,
        season: Option<u32>,
        episode: Option<u32>,
        /// The IMDB id of an owned copy, else of the title record (preferred over asking TMDB's
        /// `external_ids` again).
        imdb_id: Option<String>,
        /// The oldest `added_at` among the listers who added the title in the UI.
        ui_added_at: Option<u64>,
    },
    /// Remove one torrent, whole (rule 22): it holds the titles `due`, whose delay after leaving
    /// their last list has run out, and no title that is kept ([`crate::keeping::list_rule_removals`]).
    /// The run removes it only while that still holds ([`still_due_for_removal`]).
    Remove {
        hash: String,
        due: Vec<crate::keeping::TitleKey>,
    },
}

/// The IMDB id to fetch a title with: the first non-empty `request.imdb_id` of its owned group,
/// else its `titles` record's. `None` leaves it to TMDB's `external_ids`
/// ([`build_acquire_request`]), which are incomplete for some titles (e.g. a TVDB-only show).
async fn stored_imdb_id(
    store: &Store,
    media_type: MediaType,
    tmdb_id: u64,
    owned_group: Option<&OwnedGroup>,
) -> Option<String> {
    if let Some(id) = owned_group.and_then(|g| g.imdb_id.clone()) {
        return Some(id);
    }
    store
        .get_title(media_type, tmdb_id)
        .await
        .and_then(|t| t.imdb_id)
        .filter(|s| !s.trim().is_empty())
}

/// Pick the IMDB id to scrape with: the stored one (`hint`, preferred) else TMDB's `external_ids`
/// (can be missing for TVDB-only titles). `None` ⇒ no IMDB id anywhere, so the title is
/// unacquirable via the IMDB-keyed scraper and is skipped (not an error).
fn choose_imdb(hint: Option<String>, tmdb_external: Option<String>) -> Option<String> {
    hint.filter(|s| !s.trim().is_empty())
        .or_else(|| tmdb_external.filter(|s| !s.trim().is_empty()))
}

/// Build the `AcquireRequest` for `tmdb_id`: resolve the IMDB id (preferring the stored
/// `imdb_hint` over TMDB's `external_ids`) and (title, year, original + spoken languages) from
/// TMDB. Returns `Ok(None)` when no IMDB id exists anywhere — the title can't be scraped
/// (Torrentio is IMDB-keyed) and is skipped quietly. Any TMDB failure → `Err` (the caller logs and
/// skips). Tested offline against a loopback TMDB (`monitor_episodes_tests`). A title's page builds
/// the request it checks what is available for with it too (`ui::pages::title::availability`).
pub(crate) async fn build_acquire_request(
    tmdb: &TmdbClient,
    tmdb_id: u64,
    kind: MediaKind,
    season: Option<u32>,
    episode: Option<u32>,
    imdb_hint: Option<String>,
) -> Result<Option<AcquireRequest>, AppError> {
    let media_type = media_type_of(kind);
    // Only hit TMDB's external_ids when no USABLE IMDB id is stored. Gate on non-emptiness (not
    // mere `Some`-ness) so a `Some("")`/whitespace hint doesn't suppress the TMDB fallback and then
    // get filtered to `None` by `choose_imdb` — which would silently skip a title TMDB could have
    // resolved. This matches `choose_imdb`'s own non-empty filter.
    let has_usable_hint = imdb_hint.as_deref().is_some_and(|s| !s.trim().is_empty());
    let tmdb_external = if has_usable_hint {
        None
    } else {
        tmdb.external_imdb_id(tmdb_id, media_type.clone()).await?
    };
    let Some(imdb_id) = choose_imdb(imdb_hint, tmdb_external) else {
        return Ok(None);
    };
    let details = tmdb.details(tmdb_id, media_type.clone()).await?;
    Ok(Some(AcquireRequest {
        imdb_id,
        tmdb_id,
        kind,
        season,
        episode,
        original_language: details.original_language,
        // Fetched (so `Some`, even when TMDB lists none): `AUDIO_LANGUAGE=original` accepts any of
        // these as well as the original language.
        spoken_languages: Some(details.spoken_languages),
        metadata: MediaMetadata {
            title: details.title,
            year: details.year,
            media_type,
            external_id: Some(format!("tmdb:{}", tmdb_id)),
        },
    }))
}

/// An aggregated view of every copy of one title: all (lowercased) hashes, the union of owned
/// `(season, episode)` pairs, and the `media_type` taken from the copies' requests. Built by
/// [`group_owned`].
pub(crate) struct OwnedGroup {
    /// Every torrent that holds the title (rule 5), whatever title it was fetched for and however
    /// it arrived, in hash order: a torrent of several titles is in each of their groups.
    pub hashes: Vec<String>,
    pub owned_episodes: Vec<(u32, u32)>,
    pub media_type: MediaType,
    /// Per record: what it supplies, so `monitor_episodes` can count an episode as covered only
    /// while a record that supplies it is present or still `Pending` (see `plan_episode_actions`).
    pub coverage: Vec<RecordCoverage>,
    /// The first non-empty `request.imdb_id` among the group's records, in hash order.
    pub imdb_id: Option<String>,
}

/// One owned record's share of an [`OwnedGroup`].
pub(crate) struct RecordCoverage {
    /// Lowercased hash.
    pub hash: String,
    /// Still `Pending`: `observe` owns it until it settles (and it may not be listed yet).
    pub pending: bool,
    /// The `(season, episode)` pairs it supplies (its `provides`, else its request's episode).
    pub episodes: Vec<(u32, u32)>,
}

/// Test only: every copy the store holds ([`Store::all_copies`]: one per title a counting record
/// holds), grouped by its title through [`group_owned`], with a read that fails read as none.
#[cfg(test)]
pub(crate) async fn group_owned_by_tmdb(
    store: &Store,
) -> std::collections::BTreeMap<(MediaType, u64), OwnedGroup> {
    group_owned(&store.all_copies().await)
}

/// Test only: every copy ([`Store::try_all_copies`]: one per title a counting record holds)
/// grouped by its title through [`group_owned`]; fails when the owned records cannot be read. The
/// episode monitor groups its copies so once it has left out what is turned away.
#[cfg(test)]
pub(crate) async fn try_group_owned_by_tmdb(
    store: &Store,
) -> Result<std::collections::BTreeMap<(MediaType, u64), OwnedGroup>, AppError> {
    Ok(group_owned(&store.try_all_copies().await?))
}

/// Copies already read, as `(hash, copy)`, grouped by title into an [`OwnedGroup`] each, so the
/// per-title aggregation lives in exactly one place. The reconcile plan groups the copies of its
/// one read of the records with it, the upgrade pass those of its own, and first-start setup those
/// of its snapshot (`Store::setup_snapshot`).
pub(crate) fn group_owned(
    records: &[(String, TitleCopy)],
) -> std::collections::BTreeMap<(MediaType, u64), OwnedGroup> {
    use std::collections::BTreeMap;
    let mut owned_by: BTreeMap<(MediaType, u64), OwnedGroup> = BTreeMap::new();
    for (hash, rec) in records {
        // Key by (media_type, tmdb_id): a movie and a show with the same numeric id are distinct
        // titles and must not be grouped together.
        let mt = media_type_of(rec.request.kind);
        let group = owned_by
            .entry((mt.clone(), rec.request.tmdb_id))
            .or_insert_with(|| OwnedGroup {
                hashes: Vec::new(),
                owned_episodes: Vec::new(),
                media_type: mt.clone(),
                coverage: Vec::new(),
                imdb_id: None,
            });
        let lc = hash.to_ascii_lowercase();
        if group.imdb_id.is_none() && !rec.request.imdb_id.trim().is_empty() {
            group.imdb_id = Some(rec.request.imdb_id.clone());
        }
        let episodes = supplied_episodes(rec);
        group.owned_episodes.extend(episodes.iter().copied());
        group.coverage.push(RecordCoverage {
            hash: lc.clone(),
            pending: rec.status == OwnedStatus::Pending,
            episodes,
        });
        group.hashes.push(lc);
    }
    for g in owned_by.values_mut() {
        g.owned_episodes.sort_unstable();
        g.owned_episodes.dedup();
    }
    owned_by
}

/// The episodes the copy `rec` supplies, as the episode monitor counts them: the recorded
/// `provides` (a pack supplies many episodes), or, when it holds none, the request's single
/// (season, episode), as for a record from before `provides` was stored or a copy whose files are
/// placed on no episode yet. Empty for a copy that names neither.
pub(crate) fn supplied_episodes(rec: &TitleCopy) -> Vec<(u32, u32)> {
    if rec.provides.is_empty() {
        match (rec.request.season, rec.request.episode) {
            (Some(s), Some(e)) => vec![(s, e)],
            _ => Vec::new(),
        }
    } else {
        rec.provides.clone()
    }
}

/// What one dedup pass removes: the lowercased hashes of whole torrents, each once (rule 22).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DedupPlan {
    pub remove: Vec<String>,
}

/// PURE duplicate planner (rules 22, 25 and 28 to 31): the whole torrents to remove, each because
/// it holds a duplicate and none of its copies is needed.
///
/// Copies are compared per film and per episode (rule 28), each at the rank of the file the torrent
/// serves it from ([`CopyTable`]): a film's copy, and for an episode the largest file placed on it.
/// Both are ranked as the selection repoint ranks the file it would serve, by
/// [`crate::selection::served_rank`]: the file's own quality (rule 4), capped by what the file's
/// name or folders tag. So a mixed-quality pack whose file for an episode is a 480p `.avi` never
/// makes a better copy of that episode redundant, and nor does a DVDRip film in a set that the
/// account mirror records at the set's 1080p BluRay. The
/// rank is resolution, then source tier, then checked before `unverified`: an untagged axis is 0,
/// so an unknown copy is the lowest at its resolution, yet a known resolution stays a floor, and a
/// `None` quality is below everything. One copy serves a film or an episode at least as well as
/// another when its rank is the same or better (score ignored) and it is no dub unless the other is
/// one too. A dub is a file tagged only with audio languages other than the title's
/// ([`crate::selection::copy_tags_wrong_audio`] under `prefs` with `AUDIO_LANGUAGE` resolved from any
/// record of the title that records its languages, [`crate::selection::title_audio_prefs`]), so a dub
/// never makes a right-language copy redundant; under the default `AUDIO_LANGUAGE=original` a title
/// with no recorded language has no dub, as for acquisition. `MAX_RESOLUTION` plays no part: a copy
/// above it is never ranked down for it, so dedup never trades resolution down (a corrective
/// downgrade is the upgrade engine's job, under `ALLOW_RESOLUTION_DOWNGRADE`).
///
/// A torrent serves its copies when its record counts, is settled (`Verified`), has its files read
/// (rule 25), and its torrent is in `present` and `files`. Only such a torrent is a candidate, so a
/// still-downloading, unchecked, absent or unread copy is never removed, nor ever displaces a
/// playable one. A candidate must also not be [`crate::keeping::protected`] (rule 31, and ruling
/// 23 of the plan for a set DMM could not split), read with its release's `corrections` so that a
/// file a person placed protects nothing (rule 19 of the re-match design), and must hold
/// a duplicate: a copy another serving torrent serves at least as well. Candidates are taken worst
/// first in the keep-priority: the rank of the recorded quality (not the served rank), then the
/// score, of the best title the torrent holds a copy of; then whether a `selection` slot serves it;
/// then how many copies it holds; then the larger hash goes first. The order decides only between
/// copies of equal served rank, so between two such copies the one a slot serves can go when its
/// recorded quality is lower. One is removed when it still holds a duplicate among the torrents not marked
/// yet, and no copy it holds is needed with the marked ones left out ([`CopyTable::needed`], as
/// [`needed_torrents`] judges it, rule 29). So whether a copy is needed is judged against the
/// torrents that remain: of two torrents that duplicate each other exactly one goes, and two that
/// each hold the only copy of a kept title both stay. A copy of a title not in `kept` is never
/// needed. A torrent that holds a kept title it has no copy of, such as a show whose files all sit
/// beside it with no episode read (rule 42), is always needed, whatever serves its other copies.
/// How a torrent arrived plays no other part: a copy added directly competes on quality like
/// one DMM fetched. `present` and `files` are keyed by lowercased hash, and the plan lists
/// lowercased hashes.
pub(crate) fn plan_dedup(
    records: &[(String, crate::torrents::TorrentRecord)],
    kept: &std::collections::HashSet<crate::keeping::TitleKey>,
    present: &std::collections::HashSet<String>,
    selection: &[(String, crate::store::SelectionEntry)],
    files: &HashMap<String, &crate::rd_client::TorrentInfo>,
    prefs: &crate::config::QualityPrefs,
    corrections: &crate::corrections::AllCorrections,
) -> DedupPlan {
    let servable: HashMap<String, &crate::rd_client::TorrentInfo> = files
        .iter()
        .filter(|(hash, _)| present.contains(hash.as_str()))
        .map(|(hash, info)| (hash.clone(), *info))
        .collect();
    let table = CopyTable::of(records, &servable, prefs);
    let served: std::collections::HashSet<String> = selection
        .iter()
        .map(|(_, entry)| entry.hash.to_ascii_lowercase())
        .collect();
    let mut marked = std::collections::HashSet::new();
    let mut candidates: Vec<usize> = (0..table.torrents.len())
        .filter(|&i| {
            let torrent = &table.torrents[i];
            torrent.serves
                && !crate::keeping::protected(torrent.rec, corrections.of(&torrent.hash))
                && table.holds_a_duplicate(i, &marked)
        })
        .collect();
    candidates.sort_by(|&a, &b| {
        table
            .priority(a, &served)
            .cmp(&table.priority(b, &served))
            .then_with(|| table.torrents[b].hash.cmp(&table.torrents[a].hash))
    });
    let mut remove = Vec::new();
    for i in candidates {
        if table.holds_a_duplicate(i, &marked) && !table.needed(i, kept, &marked) {
            let hash = table.torrents[i].hash.clone();
            marked.insert(hash.clone());
            remove.push(hash);
        }
    }
    DedupPlan { remove }
}

/// Rule 29: the torrents that hold a copy of a title in `kept` which no torrent outside `without`
/// serves at least as well, as [`plan_dedup`] compares copies. A torrent serves its copies when its
/// record counts, is settled (`Verified`) and has its files read, and its torrent is in `files`, the
/// torrents the caller can serve with their file lists, by lowercased hash. A torrent that cannot
/// serve, such as one no longer in the account, is left out of `files` or put in `without`. A
/// torrent in `without` is still judged, so a caller that removes several torrents passes them all
/// and asks of each whether it is needed. A counting record whose files are unread holds copies
/// nothing can be compared with (rule 25): it serves nothing, and it is needed while it holds a
/// kept title. So is a torrent that holds a kept title it has no copy of, such as a show whose files
/// all sit beside it with no episode read (rule 42). The hashes are lowercased.
pub(crate) fn needed_torrents(
    records: &[(String, crate::torrents::TorrentRecord)],
    kept: &std::collections::HashSet<crate::keeping::TitleKey>,
    without: &std::collections::HashSet<String>,
    files: &HashMap<String, &crate::rd_client::TorrentInfo>,
    prefs: &crate::config::QualityPrefs,
) -> std::collections::HashSet<String> {
    let without: std::collections::HashSet<String> =
        without.iter().map(|h| h.to_ascii_lowercase()).collect();
    let table = CopyTable::of(records, files, prefs);
    let mut needed: std::collections::HashSet<String> = (0..table.torrents.len())
        .filter(|&i| table.needed(i, kept, &without))
        .map(|i| table.torrents[i].hash.clone())
        .collect();
    needed.extend(
        table
            .unread
            .iter()
            .filter(|(_, rec)| rec.title_keys().iter().any(|t| kept.contains(t)))
            .map(|(hash, _)| hash.clone()),
    );
    needed
}

/// A film, or one episode of a show: what a copy is a copy of (rule 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CopyOf {
    Film(u64),
    Episode {
        show: u64,
        season: u32,
        episode: u32,
    },
}

impl CopyOf {
    /// The kind and TMDB id of the title the film or the episode belongs to.
    fn kind_and_id(self) -> (MediaKind, u64) {
        match self {
            CopyOf::Film(tmdb_id) => (MediaKind::Movie, tmdb_id),
            CopyOf::Episode { show, .. } => (MediaKind::Series, show),
        }
    }

    /// The title the film or the episode belongs to.
    fn title(self) -> crate::keeping::TitleKey {
        let (kind, tmdb_id) = self.kind_and_id();
        (media_type_of(kind), tmdb_id)
    }
}

/// A counting torrent whose files are read, as [`CopyTable`] holds it.
struct WeighedTorrent<'a> {
    /// Lowercased.
    hash: String,
    rec: &'a crate::torrents::TorrentRecord,
    /// It serves its copies: it is settled (`Verified`), and its torrent is among those the caller
    /// can serve.
    serves: bool,
    /// The films and episodes it holds a copy of.
    copies: Vec<CopyOf>,
    /// The titles it holds but has no copy of: a show whose files all sit beside it with no
    /// episode read, a copy of unknown coverage (rule 42). Nothing can be compared with what it
    /// supplies of such a title. This also takes in a film the torrent holds only beside (its
    /// copy dropped by a re-read, rule 16) and a title the record names with no file on or beside
    /// it, though rules 11 and 31 give a file beside a film no weight: such a torrent is kept while
    /// that title is kept, which is the safe direction.
    uncopied: Vec<crate::keeping::TitleKey>,
}

/// One torrent's copy of a film or an episode.
struct WeighedCopy {
    /// The torrent's index in [`CopyTable::torrents`].
    torrent: usize,
    /// The rank of the file the torrent serves the film or the episode from.
    rank: crate::release::QualityRank,
    /// That file is tagged only with audio languages other than the title's.
    dub: bool,
}

/// The copies of films and episodes in the counting torrents whose files are read, by film and
/// episode, and the counting torrents whose files are unread. Dedup ([`plan_dedup`]) and
/// [`needed_torrents`] judge them.
struct CopyTable<'a> {
    torrents: Vec<WeighedTorrent<'a>>,
    by_copy: HashMap<CopyOf, Vec<WeighedCopy>>,
    unread: Vec<(String, &'a crate::torrents::TorrentRecord)>,
}

impl<'a> CopyTable<'a> {
    /// The table of `records`, with `files` the torrents that can serve, by lowercased hash. Only a
    /// film or an episode two torrents hold is compared, so only those files are ranked and read
    /// for their language tags; a copy held once gets the lowest rank, which nothing reads.
    fn of(
        records: &'a [(String, crate::torrents::TorrentRecord)],
        files: &HashMap<String, &crate::rd_client::TorrentInfo>,
        prefs: &crate::config::QualityPrefs,
    ) -> CopyTable<'a> {
        use crate::release::quality_rank;
        use crate::selection::{copy_tags_wrong_audio, served_rank, title_audio_prefs};
        let mut torrents = Vec::new();
        let mut unread = Vec::new();
        let mut holders: HashMap<CopyOf, Vec<(usize, &'a crate::torrents::FileRecord)>> =
            HashMap::new();
        for (hash, rec) in records {
            if !rec.counts() {
                continue;
            }
            let hash = hash.to_ascii_lowercase();
            if !rec.files_read() {
                unread.push((hash, rec));
                continue;
            }
            let index = torrents.len();
            let copies: Vec<CopyOf> = copies_in(rec)
                .into_iter()
                .map(|(copy, file)| {
                    holders.entry(copy).or_default().push((index, file));
                    copy
                })
                .collect();
            let copied: std::collections::HashSet<crate::keeping::TitleKey> =
                copies.iter().map(|copy| copy.title()).collect();
            let uncopied = rec
                .title_keys()
                .into_iter()
                .filter(|title| !copied.contains(title))
                .collect();
            let serves = rec.status == OwnedStatus::Verified && files.contains_key(&hash);
            torrents.push(WeighedTorrent {
                hash,
                rec,
                serves,
                copies,
                uncopied,
            });
        }

        let compared = holders.values().any(|held| held.len() > 1);
        let views = if compared {
            crate::torrents::copies(records)
        } else {
            Vec::new()
        };
        let languages = crate::selection::title_language_requests(&views);
        let mut audio: HashMap<crate::keeping::TitleKey, crate::config::QualityPrefs> =
            HashMap::new();
        let mut by_copy = HashMap::new();
        for (copy, held) in holders {
            let (kind, tmdb_id) = copy.kind_and_id();
            let mut weighed = Vec::new();
            for &(torrent, file) in &held {
                if held.len() < 2 {
                    weighed.push(WeighedCopy {
                        torrent,
                        rank: quality_rank(None),
                        dub: false,
                    });
                    continue;
                }
                let audio = audio.entry(copy.title()).or_insert_with(|| {
                    match torrents[held[0].0].rec.copy_of(kind, tmdb_id) {
                        Some(view) => title_audio_prefs(
                            prefs,
                            &view.request,
                            languages.get(&(kind == MediaKind::Movie, tmdb_id)).copied(),
                        ),
                        None => prefs.clone(),
                    }
                });
                // Each copy at its own file's quality (rule 4), capped by what the file's name or
                // folders tag, as the selection repoint ranks the file it would serve: a film's
                // copy and an episode's file alike.
                let rank = served_rank(file.quality.as_ref(), &file.path);
                let dub = files
                    .get(&torrents[torrent].hash)
                    .is_some_and(|info| copy_tags_wrong_audio(info, &file.path, audio));
                weighed.push(WeighedCopy { torrent, rank, dub });
            }
            by_copy.insert(copy, weighed);
        }
        CopyTable {
            torrents,
            by_copy,
            unread,
        }
    }

    /// Whether a torrent other than `i` that serves, and that `remains` keeps, serves `copy` at
    /// least as well as `i` does: at the same or a better rank, and not as a dub unless `i` serves
    /// it as one too.
    fn served_as_well_elsewhere(
        &self,
        i: usize,
        copy: CopyOf,
        remains: impl Fn(&WeighedTorrent) -> bool,
    ) -> bool {
        let held = &self.by_copy[&copy];
        let Some(mine) = held.iter().find(|c| c.torrent == i) else {
            return false;
        };
        held.iter().any(|other| {
            let torrent = &self.torrents[other.torrent];
            other.torrent != i
                && torrent.serves
                && remains(torrent)
                && other.rank >= mine.rank
                && (!other.dub || mine.dub)
        })
    }

    /// Whether torrent `i` holds a duplicate: a copy that a serving torrent outside `marked` serves
    /// at least as well.
    fn holds_a_duplicate(&self, i: usize, marked: &std::collections::HashSet<String>) -> bool {
        self.torrents[i].copies.iter().any(|&copy| {
            self.served_as_well_elsewhere(i, copy, |t: &WeighedTorrent| !marked.contains(&t.hash))
        })
    }

    /// Rule 29: whether torrent `i` holds a copy of a title in `kept` that no serving torrent
    /// outside `without` serves at least as well, or holds a title in `kept` it has no copy of
    /// (rule 42: what it supplies of that title cannot be compared with any other copy).
    fn needed(
        &self,
        i: usize,
        kept: &std::collections::HashSet<crate::keeping::TitleKey>,
        without: &std::collections::HashSet<String>,
    ) -> bool {
        let torrent = &self.torrents[i];
        torrent.uncopied.iter().any(|title| kept.contains(title))
            || torrent.copies.iter().any(|&copy| {
                kept.contains(&copy.title())
                    && !self.served_as_well_elsewhere(i, copy, |t: &WeighedTorrent| {
                        !without.contains(&t.hash)
                    })
            })
    }

    /// Torrent `i`'s keep-priority, the highest kept first: the rank of the recorded quality, not
    /// the served rank, then the score, of the best copy of a title it holds
    /// ([`crate::torrents::TorrentRecord::quality_of`]); then whether a
    /// `selection` slot serves it (`served`); then how many copies it holds.
    fn priority(
        &self,
        i: usize,
        served: &std::collections::HashSet<String>,
    ) -> (crate::release::QualityRank, i64, bool, usize) {
        let torrent = &self.torrents[i];
        let mut titles = std::collections::HashSet::new();
        let (rank, score) = torrent
            .copies
            .iter()
            .filter(|copy| titles.insert(copy.title()))
            .map(|copy| {
                let (kind, tmdb_id) = copy.kind_and_id();
                let quality = torrent.rec.quality_of(kind, tmdb_id);
                (
                    crate::release::quality_rank(quality),
                    quality.map_or(i64::MIN, |q| q.score),
                )
            })
            .max()
            .unwrap_or((crate::release::quality_rank(None), i64::MIN));
        (
            rank,
            score,
            served.contains(&torrent.hash),
            torrent.copies.len(),
        )
    }
}

/// The films and episodes `rec` holds a copy of, each with the file it serves it from: a film's
/// copy (rule 11), and for an episode the largest file placed on it, the first of equal size.
fn copies_in(rec: &crate::torrents::TorrentRecord) -> Vec<(CopyOf, &crate::torrents::FileRecord)> {
    let mut out = Vec::new();
    let mut titles = std::collections::HashSet::new();
    for title in &rec.titles {
        if !titles.insert((media_type_of(title.kind), title.tmdb_id)) {
            continue;
        }
        match title.kind {
            MediaKind::Movie => out.extend(
                rec.film_copy(title.tmdb_id)
                    .map(|file| (CopyOf::Film(title.tmdb_id), file)),
            ),
            MediaKind::Series => {
                let largest = episode_copy_files(rec, title.tmdb_id);
                out.extend(largest.into_iter().map(|((season, episode), file)| {
                    let show = title.tmdb_id;
                    (
                        CopyOf::Episode {
                            show,
                            season,
                            episode,
                        },
                        file,
                    )
                }));
            }
        }
    }
    out
}

/// Each episode of the show `show` that `rec` places a file on, with the file it serves the
/// episode from: the largest placed on it, the first of equal size. Dedup ranks an episode's copy
/// by this file ([`copies_in`]), and so do the upgrade pass's show phases.
pub(crate) fn episode_copy_files(
    rec: &crate::torrents::TorrentRecord,
    show: u64,
) -> std::collections::BTreeMap<(u32, u32), &crate::torrents::FileRecord> {
    let mut largest: std::collections::BTreeMap<(u32, u32), &crate::torrents::FileRecord> =
        std::collections::BTreeMap::new();
    for (season, episode, file) in rec.episode_files(show) {
        let held = largest.entry((season, episode)).or_insert(file);
        if file.bytes > held.bytes {
            *held = file;
        }
    }
    largest
}

/// The titles a counting record added within `idle_secs` of `now` holds. Such a title may have an
/// upgrade swap in flight (the staged hash is recorded owned before the selection is repointed and
/// the copies it replaces pruned), so dedup removes no torrent that holds it: for an ordinary
/// upgrade the better new copy wins dedup anyway, but where dedup prefers the OLD copy it would
/// delete the just-staged one while the swap then prunes the old one, losing both — a corrective
/// downgrade (`ALLOW_RESOLUTION_DOWNGRADE`), an over-ceiling pack correction, and a consolidation
/// pack of equal quality rank but a lower score than the singles covering it. Time-bounded by
/// `UPGRADE_IDLE_SECS`; the swap itself re-checks the staged copy is still owned before it prunes.
/// Pure, for testability.
pub(crate) fn fresh_dedup_groups(
    records: &[(String, crate::torrents::TorrentRecord)],
    now: u64,
    idle_secs: u64,
) -> std::collections::HashSet<crate::keeping::TitleKey> {
    records
        .iter()
        .filter(|(_, r)| r.counts() && now.saturating_sub(r.added_at) < idle_secs)
        .flat_map(|(_, r)| r.title_keys())
        .collect()
}

/// The torrents the library can serve now, each with its file list, by lowercased hash: what
/// counts as serving a film or an episode (rule 29) for dedup ([`dedup_owned`]) and for the
/// upgrade's prune after a swap (`upgrade::prunable_after_swap`), through [`plan_dedup`] and
/// [`needed_torrents`]. A hash serves when `listing` lists a torrent of it that is `downloaded` and
/// that the instant repair does not hide (`hidden_ids`, `RepairManager::hidden_torrent_ids`:
/// `Broken`/`Failed`), and a file list of it in `infos` shows an emittable video file
/// ([`crate::vfs::emittable_video_files`]). A copy left only as a hidden or not-yet-downloaded
/// torrent, or whose file list shows no video (a lapsed TorBox entry) or is not at hand, serves
/// nothing, so it never makes a playable copy look replaceable. Of several file lists of one hash
/// that show a video (one per torrent id the hash was listed under), the one whose torrent id sorts
/// first is taken, whatever order `infos` comes in.
pub(crate) fn serving_torrents<'a>(
    listing: &[Torrent],
    hidden_ids: &std::collections::HashSet<String>,
    infos: impl IntoIterator<Item = &'a crate::rd_client::TorrentInfo>,
) -> HashMap<String, &'a crate::rd_client::TorrentInfo> {
    let playable: std::collections::HashSet<String> = listing
        .iter()
        .filter(|t| t.status == "downloaded" && !hidden_ids.contains(&t.id))
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();
    let mut serving: HashMap<String, &crate::rd_client::TorrentInfo> = HashMap::new();
    for info in infos {
        let hash = info.hash.to_ascii_lowercase();
        if playable.contains(&hash) && !crate::vfs::emittable_video_files(info).is_empty() {
            serving
                .entry(hash)
                .and_modify(|taken| {
                    if info.id < taken.id {
                        *taken = info;
                    }
                })
                .or_insert(info);
        }
    }
    serving
}

/// Run the duplicate-dedup pass over the torrent records and the provider listing, under `config`,
/// the scan tick's configuration. Computes a [`plan_dedup`] and either logs it (dry-run) or
/// executes removals. Destructive removal needs
/// `removing` (the scan tick passes `DEDUP_REMOVE_DUPLICATES`, which the settings record defaults
/// to `true`; `false` is a dry run that only logs the plan; and only once first-start setup is
/// finished) AND an idle library
/// (`upgrade.idle_secs`), so a removal never interrupts an active
/// stream — a redundant torrent being read is left until the next idle pass. Execution: delete each
/// redundant torrent from the provider, then mark its hash removed (ruling 9), drop its record and
/// clear any `selection` slot that pointed at it (the VFS re-derives the slot from the kept copy on
/// the next scan), in one write (`Store::mark_removed_and_forget`).
///
/// Takes the provider listing already fetched by the scan tick (rather than re-fetching it) so the
/// scan loop makes one `get_torrents` call per tick, not two; `current` (the tick's identified
/// torrents with their files) gives [`plan_dedup`] the torrent names and file paths its
/// audio-language test reads.
///
/// Which titles are kept comes from one read of the lists ([`Store::list_snapshot`]) and of the
/// records ([`Store::try_all_torrents`]), through [`crate::keeping::kept_titles`]. When either read
/// fails the pass plans nothing, since a title read as kept by no list could lose its only copy.
/// It plans nothing either when the corrections table cannot be read, since it then cannot tell
/// which copies the tree serves (below).
/// Before it deletes, it asks [`needed_torrents`] once more with every planned removal left out,
/// and keeps any torrent that still holds a needed copy.
///
/// Only copies the VFS can serve take part ([`plan_dedup`]'s `present`, [`serving_torrents`] over
/// `hidden_ids` and the files this tick identified, `current`). A copy left only as a hidden or
/// not-yet-downloaded torrent, or one the tick has no files for (its cached info lists no video
/// file, or its info lookup failed), is skipped like a `Pending` one — never ranked, removed or
/// counted as serving its film or episode — until a later tick can serve and judge it, so a
/// playable copy is never deleted in favour of one nobody can play. A copy of a release whose
/// corrections row does not decode is left out the same way, since the tree does not serve it
/// (ruling 10 of the re-match plan). The removal still deletes every listed torrent id of a
/// removed hash.
pub(crate) async fn dedup_owned(
    app: &AppState,
    config: &crate::config::Config,
    torrents: &[Torrent],
    hidden_ids: &std::collections::HashSet<String>,
    current: &[(crate::rd_client::TorrentInfo, MediaMetadata)],
    removing: bool,
) {
    // The copies the VFS can serve this tick, with their file lists.
    let mut serving = serving_torrents(torrents, hidden_ids, current.iter().map(|(info, _)| info));
    // Every listed id per hash: a hash can be listed under several torrent ids (the scan loop's
    // same-hash duplicates), and each must go, or the survivor is re-mirrored next tick.
    let mut id_by_hash: HashMap<String, Vec<String>> = HashMap::new();
    for t in torrents {
        id_by_hash
            .entry(t.hash.to_ascii_lowercase())
            .or_default()
            .push(t.id.clone());
    }
    // Ruling 27: dedup and an upgrade's prune never judge at the same time. The lock is held from
    // this read of the records to the last delete below, so the records read here already lack
    // what a prune deleted, and a prune reads them after these deletes. Only store reads and
    // writes and the provider's deletes happen under it; the tick took the run gate before.
    let _judging = app.redundant_removal.lock().await;
    // Read before the records: a correction written after this puts off the pass's deletes
    // (ruling 25, `Store::claim_for_removal`).
    let written = app.store.corrections_written();
    let records = match app.store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!(
                "dedup: the torrent records could not be read ({e}); nothing is planned this pass"
            );
            return;
        }
    };
    let lists = match app.store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            warn!("dedup: the lists could not be read ({e}); nothing is planned this pass");
            return;
        }
    };
    // Ruling 10: the tree serves no copy of a release whose corrections row does not decode, so
    // such a copy serves nothing here either. Without the corrections it cannot be told which
    // copies those are, so nothing is planned.
    let corrections = match app.store.try_all_corrections().await {
        Ok(corrections) => corrections,
        Err(e) => {
            warn!("dedup: the corrections could not be read ({e}); nothing is planned this pass");
            return;
        }
    };
    serving.retain(|hash, _| !corrections.unreadable.contains(hash));
    let present: std::collections::HashSet<String> = serving.keys().cloned().collect();
    let now = crate::now_unix_secs();
    let (listed, leaving) = crate::keeping::listed_and_leaving(&lists);
    let kept = crate::keeping::kept_titles(
        &records,
        &listed,
        &leaving,
        now,
        config.watchlist.removal_delay_secs,
    );
    let selection = app.store.all_selection().await;

    let mut plan = plan_dedup(
        &records,
        &kept,
        &present,
        &selection,
        &serving,
        &config.acquisition.prefs,
        &corrections,
    );
    // Don't remove a torrent that holds a title with a FRESHLY-staged copy. The upgrade engine
    // records a staged hash owned BEFORE it repoints the selection and prunes the copies it
    // replaces. For an ordinary upgrade the better new copy wins dedup, but a concurrent dedup tick
    // (separate task) that preferred the OLD copy would delete the just-staged one while the swap
    // then prunes the old one, losing BOTH (permanent for a pure-mirror title): a corrective
    // downgrade, an over-ceiling pack correction, or a consolidation pack of equal quality rank but
    // a lower score than the singles covering it ([`fresh_dedup_groups`]). Leaving every torrent
    // that holds such a title lets an in-flight swap finish; a genuine duplicate is reclaimed on a
    // later pass once the stage settles. Removing fewer torrents than planned is always safe: each
    // planned removal's copies are served by torrents the plan keeps.
    let fresh = fresh_dedup_groups(&records, now, config.upgrade.idle_secs);
    let titles_of: HashMap<String, Vec<crate::keeping::TitleKey>> = records
        .iter()
        .map(|(h, r)| (h.to_ascii_lowercase(), r.title_keys()))
        .collect();
    plan.remove.retain(|h| {
        !titles_of
            .get(h)
            .is_some_and(|titles| titles.iter().any(|t| fresh.contains(t)))
    });
    if plan.remove.is_empty() {
        return;
    }
    // The last check before anything is deleted from the account: with every torrent left in the
    // plan gone, none of them may hold a copy that is still needed (rule 29). The planner marks a
    // torrent only when the torrents it leaves serve its needed copies, so this drops nothing; it
    // keeps a fault in the order of the marking from deleting the only copy of a kept title. It
    // judges with the planner's own table, so it cannot catch a fault in how copies are compared.
    let planned: std::collections::HashSet<String> = plan.remove.iter().cloned().collect();
    let needed = needed_torrents(
        &records,
        &kept,
        &planned,
        &serving,
        &config.acquisition.prefs,
    );
    plan.remove.retain(|h| {
        let keep_it = needed.contains(h);
        if keep_it {
            warn!(
                "dedup: {} still holds a needed copy once the plan's other removals are gone; keeping it",
                h.get(..8).unwrap_or(h)
            );
        }
        !keep_it
    });
    if plan.remove.is_empty() {
        return;
    }
    info!(
        "dedup: {} redundant torrent(s) — {}",
        plan.remove.len(),
        if removing {
            // NOT "REMOVING": removal is still idle-gated below, so it may be deferred this tick. The
            // "dedup: removed N" line at the end reports what was actually deleted.
            "removal enabled (idle-gated)"
        } else if config.dedup_remove_duplicates {
            "DRY RUN until first-start setup is finished"
        } else {
            "DRY RUN (turn on Remove duplicates on the Settings page to remove)"
        }
    );
    let short = |h: &str| h.get(..8).unwrap_or(h).to_string();
    for h in &plan.remove {
        debug!(
            "dedup: remove {} (holds {:?})",
            short(h),
            titles_of.get(h).map(Vec::as_slice).unwrap_or_default()
        );
    }
    if !removing {
        return;
    }
    // Idle-gate the destructive removals (don't interrupt an active stream).
    let idle_window = Duration::from_secs(config.upgrade.idle_secs);
    if !app.read_activity.all_idle(idle_window).await {
        debug!("dedup: library not idle — deferring removals to a later pass");
        return;
    }
    let mut removed = 0usize;
    for h in &plan.remove {
        // The last check before the deletes: the record and the corrections row are still those
        // the plan judged, and no correction of the release is written while it is deleted
        // (`Store::claim_for_removal`). A person may have corrected it since the plan was made.
        let judged = crate::store::Judged::of(h, &records, &corrections, written);
        let _claim = match app.store.claim_for_removal(h, &judged).await {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                info!(
                    "dedup: {} changed since it was judged redundant; keeping it this pass",
                    short(h)
                );
                continue;
            }
            Err(e) => {
                warn!(
                    "dedup: {} could not be checked again before its delete ({e}); keeping it this pass",
                    short(h)
                );
                continue;
            }
        };
        // Delete every listed id; keep the record when any delete fails (retried next pass).
        let mut delete_failed = false;
        for id in id_by_hash.get(h).into_iter().flatten() {
            if let Err(e) = app.provider.delete_torrent(id).await {
                warn!(
                    "dedup: delete torrent {} for {} failed: {} — skipping",
                    id,
                    short(h),
                    e
                );
                delete_failed = true;
            }
        }
        if delete_failed {
            continue;
        }
        // The torrent is already gone from the provider: mark its hash removed, so a listing that
        // still shows it for a moment neither has it placed afresh nor adopted by the mirror
        // (ruling 9), and drop its record and every selection slot that still names it (the VFS
        // re-derives such a slot from the kept copy on the next scan), in one transaction. The
        // slots are matched in that transaction, so a slot a concurrent upgrade swap moved to
        // another copy after the snapshot above is kept. If it fails, the stale record would never
        // be reclaimed (plan_dedup only considers PRESENT hashes), so log it and DON'T count the
        // hash as removed — mirrors `execute_remove`'s discipline.
        if let Err(e) = app
            .store
            .mark_removed_and_forget(h.clone(), crate::now_unix_secs())
            .await
        {
            warn!(
                "dedup: dropping the record of {} failed after delete: {} — record left stale",
                short(h),
                e
            );
            continue;
        }
        removed += 1;
    }
    info!("dedup: removed {} redundant torrent(s)", removed);
}

/// Every user's stored watch state, keyed by `(user id, type, tmdb id)`.
type WatchByUser = HashMap<(String, MediaType, u64), crate::watch_state::TitleWatch>;

async fn watch_by_user(store: &Store) -> WatchByUser {
    store
        .all_watch()
        .await
        .into_iter()
        .map(|(user, mt, id, w)| ((user, mt, id), w))
        .collect()
}

/// The watch state `watch` holds for `entry`'s user and title.
fn watch_of<'a>(
    watch: &'a WatchByUser,
    entry: &crate::watchlist::ListEntry,
) -> Option<&'a crate::watch_state::TitleWatch> {
    watch.get(&(
        entry.user_id.clone(),
        entry.media_type.clone(),
        entry.tmdb_id,
    ))
}

/// Every title on a watchlist, with its listers sorted by user id. A lister's watched episodes are
/// that user's stored watch state of the title, filtered by the entry's `counts_from`; a user with
/// no watch state for it has watched nothing. Used by `plan_reconcile_ops`; `monitor_episodes`
/// builds the same from its own read ([`listers_by_title`]).
pub(crate) async fn group_listers_by_title(
    store: &Store,
) -> std::collections::BTreeMap<(MediaType, u64), Vec<Lister>> {
    let watch = watch_by_user(store).await;
    listers_by_title(&store.all_list_entries().await, &watch)
}

/// [`group_listers_by_title`] over list entries and watch state already read.
fn listers_by_title(
    entries: &[crate::watchlist::ListEntry],
    watch: &WatchByUser,
) -> std::collections::BTreeMap<(MediaType, u64), Vec<Lister>> {
    let mut by_title: std::collections::BTreeMap<(MediaType, u64), Vec<Lister>> =
        std::collections::BTreeMap::new();
    for e in entries {
        let watched_episodes = watch_of(watch, e)
            .map(|w| w.watched(e.counts_from))
            .unwrap_or_default();
        by_title
            .entry((e.media_type.clone(), e.tmdb_id))
            .or_default()
            .push(Lister {
                user_id: e.user_id.clone(),
                watched_episodes,
                keep_forever: e.keep_forever,
                ui_added_at: (e.origin == crate::watchlist::EntryOrigin::Ui).then_some(e.added_at),
            });
    }
    for listers in by_title.values_mut() {
        listers.sort_by(|a, b| a.user_id.cmp(&b.user_id));
    }
    by_title
}

/// The decision layer of the reconcile job: the fetches `wanted::reconcile_title` plans for every
/// listed title (present in `torrents` = available), then the list rule's removals, as
/// `ReconcileOp`s. NO TMDB, NO engine.
///
/// Movies are fetched and fetched again here; show episodes are `monitor_episodes`'. A title's
/// owned group holds every torrent that holds it, so a film held only inside another title's
/// torrent is in the library and is not fetched (rule 32). A copy turned away for its title counts
/// for no fetch, so a film it alone holds is fetched (rule 24 of the releases design); when the
/// turned-away releases cannot be read, no fetch is planned. Removal is per torrent, whole (rules 22
/// to 25): a torrent goes when it holds a title nobody lists whose leaving time
/// (`Store::all_leaving`) is `removal_delay_secs` old, and no title that is kept
/// ([`crate::keeping::list_rule_removals`]). A torrent in the account whose files are unread stays.
///
/// Fails when the torrent records cannot be read ([`Store::try_all_torrents`]): read as none,
/// every listed movie would look unowned and be fetched again.
pub(crate) async fn plan_reconcile_ops(
    store: &Store,
    torrents: &[Torrent],
    now: u64,
    removal_delay_secs: u64,
) -> Result<Vec<ReconcileOp>, AppError> {
    use crate::keeping::{kept_titles, list_rule_removals, titles_due, TitleKey};
    use crate::wanted::{reconcile_title, Action, Owned, TitleView};
    use std::collections::HashSet;

    let listers_by = group_listers_by_title(store).await;
    let records = store.try_all_torrents().await?;
    let owned_by = group_owned(&crate::torrents::copies(&records));
    let leaving: HashMap<TitleKey, u64> = store
        .all_leaving()
        .await
        .into_iter()
        .map(|(mt, id, since)| ((mt, id), since))
        .collect();
    // Presence in the provider listing = available; an absent owned hash is lapsed/lost.
    let present: HashSet<String> = torrents
        .iter()
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();
    // A wholesale-empty listing the scan loop hasn't accepted: every owned title counts as
    // available (no lapsed re-acquire), and no removal is planned — `execute_remove` can't delete a
    // torrent it can't see, and dropping the record would orphan the torrent.
    let listing_suspect = listing_is_suspect(store, torrents).await;
    if listing_suspect {
        warn!(
            "reconcile: the provider listing is empty but the library is not; treating it as suspect (no re-acquire of owned titles, no removal) this tick"
        );
    }

    // The copies a fetch counts: a copy turned away for its title is none (rule 24 of the releases
    // design), so a film held only by such a copy is fetched. When the turned-away releases cannot
    // be read, nothing is fetched this run (decision 11 of the releases plan); the removals below
    // do not read them.
    let fetchable_by = match store.try_turned_away().await {
        Ok(turned_away) => Some(group_owned(
            &turned_away.strip(crate::torrents::copies(&records)),
        )),
        Err(e) => {
            warn!("reconcile: the turned-away releases could not be read ({e}); no title is fetched this run");
            None
        }
    };

    let mut ops = Vec::new();
    // Every listed title is looked at for a fetch, or none when the read failed.
    if let Some(fetchable_by) = &fetchable_by {
        for (key, listers) in &listers_by {
            let (media_type, tmdb_id) = key.clone();
            let owned_group = owned_by.get(key);

            // available = ANY owned hash for this title that is not turned away for it is present in
            // the listing. Show episodes are the monitor's, so a show's view carries no aired episodes
            // and plans no fetch here.
            let view = TitleView {
                tmdb_id,
                media_type,
                listers: listers.clone(),
                owned: fetchable_by.get(key).map(|g| Owned {
                    available: listing_suspect || g.hashes.iter().any(|h| present.contains(h)),
                    owned_episodes: Vec::new(),
                    covered_episodes: Vec::new(),
                }),
                aired_episodes: Vec::new(),
            };
            for action in reconcile_title(&view) {
                match action {
                    Action::AcquireMovie { tmdb_id } => {
                        ops.push(ReconcileOp::Acquire {
                            tmdb_id,
                            kind: MediaKind::Movie,
                            season: None,
                            episode: None,
                            imdb_id: stored_imdb_id(store, MediaType::Movie, tmdb_id, owned_group)
                                .await,
                            ui_added_at: listers.iter().filter_map(|l| l.ui_added_at).min(),
                        });
                    }
                    Action::AcquireEpisode { .. } => {} // no aired episodes in this view
                }
            }
        }
    }
    if !listing_suspect {
        let listed: HashSet<TitleKey> = listers_by.keys().cloned().collect();
        let kept = kept_titles(&records, &listed, &leaving, now, removal_delay_secs);
        let due = titles_due(&listed, &leaving, now, removal_delay_secs);
        let corrections = corrections_for_the_list_rule(store).await;
        ops.extend(
            list_rule_removals(&records, &kept, &due, &present, &corrections)
                .into_iter()
                .map(|removal| ReconcileOp::Remove {
                    hash: removal.hash,
                    due: removal.due,
                }),
        );
    }
    Ok(ops)
}

/// The corrections the list rule reads to tell a file a person placed from one DMM could not place
/// (`keeping::is_unsplit_set`, rule 19 of the re-match design). When the table cannot be read,
/// none: every set DMM could not split then stays protected as before, which removes nothing
/// wrongly.
async fn corrections_for_the_list_rule(store: &Store) -> crate::corrections::AllCorrections {
    store.try_all_corrections().await.unwrap_or_else(|e| {
        warn!("reconcile: the corrections could not be read ({e}); a set DMM could not split stays whatever a person said of its files");
        crate::corrections::AllCorrections::default()
    })
}

/// Whether `torrents`, the provider listing, is a suspect wholesale-empty listing: empty while the
/// listing cache still holds entries ([`Store::has_infos`]). The scan loop keeps that cache through
/// a run of empty listings and drops it only once it accepts the account as empty
/// ([`empty_listing_is_suspect`]), so the reconciler and episode monitor follow its verdict: until
/// then an empty-but-OK listing (a provider glitch) must not read as "everything lapsed". The
/// records are not read: they stay once the account is accepted as empty.
pub(crate) async fn listing_is_suspect(store: &Store, torrents: &[Torrent]) -> bool {
    torrents.is_empty() && store.has_infos().await
}

/// Whether the torrent `hash` a reconcile run planned to remove is still due, read again just
/// before its deletes. The plan was made before the run's earlier removals: a user may have put a
/// title of the torrent back on a list meanwhile (which clears its leaving time), or another job
/// may have started one leaving again. It is due while every title in `due`, the titles the plan
/// found due, is still on no list with a leaving time whose delay has run out at `now`, and the
/// list rule, over the records and lists read now and the run's listing `present`, still names the
/// torrent ([`crate::keeping::list_rule_removals`]), so no title it holds is kept. The lists are
/// read through [`Store::list_snapshot`] and the records through [`Store::try_all_torrents`], each
/// of which fails on what it cannot read; a failed read counts as not due, and is logged at warn.
/// While it is due, what it was judged by comes back: its record and corrections row as read here,
/// which the removal checks again as it claims the release (`Store::claim_for_removal`).
async fn still_due_for_removal(
    store: &Store,
    hash: &str,
    due: &[crate::keeping::TitleKey],
    present: &std::collections::HashSet<String>,
    now: u64,
    removal_delay_secs: u64,
    written: u64,
) -> Option<crate::store::Judged> {
    use crate::keeping::{kept_titles, list_rule_removals, listed_and_leaving, titles_due};
    let lists = match store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            warn!(
                "reconcile: the lists could not be read again before removing {} ({}); not removing it this run",
                hash, e
            );
            return None;
        }
    };
    let records = match store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!(
                "reconcile: the torrent records could not be read again before removing {} ({}); not removing it this run",
                hash, e
            );
            return None;
        }
    };
    let (listed, leaving) = listed_and_leaving(&lists);
    let due_now = titles_due(&listed, &leaving, now, removal_delay_secs);
    if !due.iter().all(|title| due_now.contains(title)) {
        return None;
    }
    let kept = kept_titles(&records, &listed, &leaving, now, removal_delay_secs);
    let corrections = corrections_for_the_list_rule(store).await;
    list_rule_removals(&records, &kept, &due_now, present, &corrections)
        .iter()
        .any(|removal| removal.hash.eq_ignore_ascii_case(hash))
        .then(|| crate::store::Judged::of(hash, &records, &corrections, written))
}

/// Execute a `Remove`: delete the torrent `hash` from the provider, every listed torrent of it
/// (matched case-insensitively in `torrents` — a same-hash duplicate is deleted too, or the next
/// scan would record it again as a new torrent), and drop its record and the selection slots that
/// name it. A torrent no longer in the account has nothing to delete, and only its record goes.
/// Once the deletes have succeeded the hash is recorded as removed now in the transaction that
/// forgets its record (`Store::mark_removed_and_forget`), so the scan does not record it again from
/// a listing fetched before the delete or within its lag; a removal that is deferred or whose
/// delete fails records nothing, and one whose write fails keeps its record for the next run.
/// `due` names the titles the removal is for, in the log. Errors are logged, not fatal. NO TMDB —
/// unit-testable.
async fn execute_remove(
    provider: &Arc<dyn DebridProvider>,
    torrents: &[Torrent],
    store: &Store,
    read_activity: &Arc<crate::read_activity::ReadActivity>,
    idle_window: Duration,
    hash: &str,
    due: &[crate::keeping::TitleKey],
) {
    // Idle-gate the destructive removal so a lifecycle removal never interrupts an active stream
    // (consistent with dedup/upgrade) — important in a multi-user household, where a title one
    // member is still watching from the library must not be pulled from under them.
    // Library-wide: if anything is being read, defer. The record is left intact, so the next
    // reconcile tick re-derives and retries the removal once idle.
    if !read_activity.all_idle(idle_window).await {
        debug!(
            "reconcile: library not idle — deferring the removal of {} to a later tick",
            hash
        );
        return;
    }
    // NOTE: on a delete failure we keep the record so the next reconcile tick retries — leaving it
    // intact means the Remove op is re-derived and the torrent is retried instead of being silently
    // orphaned on the provider.
    let mut delete_failed = false;
    for t in torrents
        .iter()
        .filter(|t| t.hash.eq_ignore_ascii_case(hash))
    {
        if let Err(e) = provider.delete_torrent(&t.id).await {
            warn!(
                "reconcile: delete_torrent {} ({}) failed: {}; will retry next tick",
                t.id, hash, e
            );
            delete_failed = true;
        }
    }
    if delete_failed {
        return;
    }
    // The torrent is gone: mark the hash removed and drop its record and every selection slot that
    // still names the hash, in one transaction (a slot a concurrent upgrade swap moved to another
    // copy meanwhile is kept). The scan therefore always finds the record or the mark, and never
    // records the deleted torrent again from a listing fetched before now. On failure all of them
    // stay, for the next run's retry.
    if let Err(e) = store
        .mark_removed_and_forget(hash.to_string(), crate::now_unix_secs())
        .await
    {
        warn!(
            "reconcile: recording the removal of {} and dropping its record failed: {}; left for retry",
            hash, e
        );
        return;
    }
    info!(
        "reconcile: removed {}, which held {:?} on no list past the removal delay",
        hash, due
    );
}

/// How one fetch of [`execute_acquire`] ended.
enum Fetched {
    /// The request was built, so a search started, and the engine ended it so.
    Searched(crate::acquire::AcquireOutcome),
    /// The title has no IMDB id, neither stored nor at TMDB, so no search can start: the caller
    /// records the mark ([`crate::fetch_pacing::FetchPacer::settle_no_imdb_id`]).
    NoImdbId,
    /// TMDB could not be read, so the request was not built, no search started, and nothing is
    /// known of the title.
    NotBuilt,
}

impl Fetched {
    /// The engine's outcome, `None` when no search started.
    fn outcome(&self) -> Option<&crate::acquire::AcquireOutcome> {
        match self {
            Fetched::Searched(outcome) => Some(outcome),
            Fetched::NoImdbId | Fetched::NotBuilt => None,
        }
    }

    /// Settle the fetch of `slot` with `pacer`: a search's outcome as the pacer settles one, and a
    /// title with no IMDB id as a mark. A request TMDB could not answer for records nothing.
    async fn settle(&self, pacer: &mut crate::fetch_pacing::FetchPacer, store: &Store, slot: &str) {
        match self {
            Fetched::NoImdbId => pacer.settle_no_imdb_id(store, slot).await,
            _ => pacer.settle(store, slot, self.outcome()).await,
        }
    }
}

/// Execute an `Acquire`: build the request from TMDB (preferring the stored `imdb_hint`), then drive
/// the acquisition engine (SP3 optimistic-add). A title with no
/// IMDB id anywhere cannot be searched (Torrentio is IMDB-keyed): it gives [`Fetched::NoImdbId`],
/// which the caller records. Its request building is tested offline ([`build_acquire_request`]);
/// the engine drive itself is `acquire.rs`'s. The engine fetches under `config`, the configuration
/// of the caller's run.
#[allow(clippy::too_many_arguments)]
async fn execute_acquire(
    engine: &AcquisitionEngine,
    config: &crate::config::Config,
    tmdb: &TmdbClient,
    tmdb_id: u64,
    kind: MediaKind,
    season: Option<u32>,
    episode: Option<u32>,
    imdb_hint: Option<String>,
) -> Fetched {
    match build_acquire_request(tmdb, tmdb_id, kind, season, episode, imdb_hint).await {
        Ok(Some(req)) => {
            let outcome = engine.acquire_under(config, req).await;
            info!("reconcile: acquire tmdb {} -> {:?}", tmdb_id, outcome);
            Fetched::Searched(outcome)
        }
        Ok(None) => Fetched::NoImdbId,
        Err(e) => {
            warn!(
                "reconcile: build_acquire_request for tmdb {} failed: {}",
                tmdb_id, e
            );
            Fetched::NotBuilt
        }
    }
}

/// What one run of either watchlist job, `reconcile_wanted` or `monitor_episodes`, is given besides
/// the shared handles.
#[derive(Debug, Clone, Copy)]
pub struct WatchlistRun<'a> {
    /// The time of the run (unix secs).
    pub now: u64,
    /// The configuration the run took when it started, its one source of settings: the removal
    /// delay (`REMOVAL_DELAY_SECS`, how long a title stays after it left its last list), the fetch
    /// budget (`FETCH_BUDGET_PER_RUN`, how many searches the run may start), and everything every
    /// fetch it starts runs under (`AcquisitionEngine::acquire_under`).
    pub config: &'a crate::config::Config,
    /// The run gate the caller holds for the run: while a switch to another debrid account waits
    /// for it (`RunGate::switch_waiting`), the run stops at its next title.
    pub gate: &'a crate::account_move::RunGate,
}

/// The fetch-miss slot of one fetch: the episode's when it names one, else the movie's.
fn fetch_slot(tmdb_id: u64, season: Option<u32>, episode: Option<u32>) -> String {
    match (season, episode) {
        (Some(season), Some(episode)) => crate::store::episode_slot(tmdb_id, season, episode),
        _ => crate::store::movie_slot(tmdb_id),
    }
}

/// After a fetch that recorded a copy (`outcome` is `Acquired` or `Pending`), start the title
/// leaving at `now` if it is on no list. Its last entry may have left while the fetch was under way,
/// and a start-of-run clear may then have dropped the leaving time that started, which would leave
/// the copy unlisted with no leaving time. A title still listed, or one with an older leaving time,
/// is left as it is. A failed write is logged under `job` and the run goes on.
async fn start_leaving_if_unlisted_after_fetch(
    store: &Store,
    outcome: Option<&crate::acquire::AcquireOutcome>,
    media_type: MediaType,
    tmdb_id: u64,
    now: u64,
    job: &str,
) {
    use crate::acquire::AcquireOutcome;
    if !matches!(
        outcome,
        Some(AcquireOutcome::Acquired(_) | AcquireOutcome::Pending(_))
    ) {
        return;
    }
    if let Err(e) = store
        .set_leaving_if_unlisted(vec![(media_type.clone(), tmdb_id)], now)
        .await
    {
        warn!(
            "{}: starting the leaving time of {:?} {} after its fetch failed: {}",
            job, media_type, tmdb_id, e
        );
    }
}

/// The reconcile job: fetch the listed movies the library lacks or has lost, and remove each
/// torrent that holds a title nobody has listed for `REMOVAL_DELAY_SECS` (from `run.config`) and no
/// title that is kept ([`plan_reconcile_ops`]). Idempotent —
/// re-derives every decision from the store + provider listing each call. Until first-start setup
/// is finished it returns at once. A listing that cannot be fetched ends the run without action; a
/// removal waits for an idle library (`execute_remove`) and is retried on a later run.
///
/// The run first clears the leaving time and fetch misses of each title whose removal is complete
/// ([`Store::clear_leaving_where_unowned`]); when that fails, the run ends there. Once it finds setup
/// finished it turns the engine's fetching on ([`AcquisitionEngine::set_fetching_enabled`]), since
/// the scan tick may not have yet. Removals run before any fetch and are not paced, and after each
/// one the clear runs again, so a title whose removal completed loses its leaving time and fetch
/// misses before the next removal starts (a failure there is logged at warn and the run goes on).
/// Fetches go in [`crate::fetch_pacing::ui_first`] order, and a
/// [`crate::fetch_pacing::FetchPacer`] admits at most `FETCH_BUDGET_PER_RUN` of them, none whose
/// last search found nothing too recently. A fetch that records a copy of a title on no list starts
/// it leaving ([`start_leaving_if_unlisted_after_fetch`]).
pub async fn reconcile_wanted(
    engine: &AcquisitionEngine,
    provider: &Arc<dyn DebridProvider>,
    tmdb: &TmdbClient,
    store: &Store,
    read_activity: &Arc<crate::read_activity::ReadActivity>,
    idle_window: Duration,
    run: WatchlistRun<'_>,
) {
    if store.setup_finished_at().await.is_none() {
        debug!("reconcile: first-start setup is not finished; nothing is fetched or removed");
        return;
    }
    // Setup is finished, so the engine may fetch, even before a scan tick has seen it.
    engine.set_fetching_enabled(true);
    let torrents = match provider.get_torrents().await {
        Ok(t) => t,
        Err(e) => {
            warn!("reconcile_wanted: get_torrents failed ({}); skipping this tick to avoid acting on a stale/empty listing", e);
            return;
        }
    };
    // Finish off the completed removals. A run that cannot tell what is owned must not fetch or
    // remove anything.
    match store.clear_leaving_where_unowned().await {
        Ok(cleared) if !cleared.is_empty() => debug!(
            "reconcile: {} removed title(s) no longer leaving (no owned record left)",
            cleared.len()
        ),
        Ok(_) => {}
        Err(e) => {
            warn!(
                "reconcile: clearing the leaving times of removed titles failed ({}); skipping this run",
                e
            );
            return;
        }
    }
    let removal_delay_secs = run.config.watchlist.removal_delay_secs;
    // Read before the plan reads the records: a correction written after this puts off the run's
    // remaining removals (ruling 25, `Store::claim_for_removal`).
    let written = store.corrections_written();
    let ops = match plan_reconcile_ops(store, &torrents, run.now, removal_delay_secs).await {
        Ok(ops) => ops,
        Err(e) => {
            warn!(
                "reconcile: the owned records could not be read ({}); skipping this run",
                e
            );
            return;
        }
    };
    if !ops.is_empty() {
        let acquires = ops
            .iter()
            .filter(|o| matches!(o, ReconcileOp::Acquire { .. }))
            .count();
        let from_ui = ops
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    ReconcileOp::Acquire {
                        ui_added_at: Some(_),
                        ..
                    }
                )
            })
            .count();
        debug!(
            "reconcile: planned {} op(s) — {} acquire ({} added in the UI), {} remove (over {} provider torrents)",
            ops.len(),
            acquires,
            from_ui,
            ops.len() - acquires,
            torrents.len()
        );
    }
    let (removals, mut acquires): (Vec<ReconcileOp>, Vec<ReconcileOp>) = ops
        .into_iter()
        .partition(|o| matches!(o, ReconcileOp::Remove { .. }));
    let present: std::collections::HashSet<String> = torrents
        .iter()
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();
    for op in removals {
        if switch_waits(run.gate, "reconcile") {
            return;
        }
        let ReconcileOp::Remove { hash, due } = op else {
            continue;
        };
        // The plan is older than this run's earlier removals: a torrent one of whose titles went
        // back on a list since, or whose lists or records cannot be read now, is not removed.
        let Some(judged) = still_due_for_removal(
            store,
            &hash,
            &due,
            &present,
            run.now,
            removal_delay_secs,
            written,
        )
        .await
        else {
            debug!(
                "reconcile: {} is no longer due for removal; skipping it this run",
                hash
            );
            continue;
        };
        // Held across the deletes: a correction made since the check above leaves the torrent
        // for the next run, and none is written while it is deleted (`Store::claim_for_removal`).
        let _claim = match store.claim_for_removal(&hash, &judged).await {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                debug!(
                    "reconcile: {} changed since it was found due; skipping it this run",
                    hash.get(..8).unwrap_or(&hash)
                );
                continue;
            }
            Err(e) => {
                warn!(
                    "reconcile: {} could not be checked again before its removal ({e}); skipping it this run",
                    hash.get(..8).unwrap_or(&hash)
                );
                continue;
            }
        };
        debug!(
            "reconcile: {} holds {:?}, on no list past the removal delay, and no title that is kept; removing it",
            hash, due
        );
        execute_remove(
            provider,
            &torrents,
            store,
            read_activity,
            idle_window,
            &hash,
            &due,
        )
        .await;
        // When that removal completed, a title it held that no other torrent holds has no record
        // left: clear its leaving time and fetch misses now, before the next removal, so a copy the
        // user adds back while the run goes on is not removed with it on the next run.
        match store.clear_leaving_where_unowned().await {
            Ok(cleared) if !cleared.is_empty() => debug!(
                "reconcile: {} title(s) removed this run no longer leaving",
                cleared.len()
            ),
            Ok(_) => {}
            Err(e) => warn!(
                "reconcile: clearing the leaving times after the removal of {} failed ({}); the next run clears them",
                hash, e
            ),
        }
    }
    crate::fetch_pacing::ui_first(&mut acquires, |o| match o {
        ReconcileOp::Acquire { ui_added_at, .. } => *ui_added_at,
        ReconcileOp::Remove { .. } => None,
    });
    // A title whose release a move to another account still asks the new account for is not
    // fetched; one whose release was given up is, like any listed title the library lacks.
    let moving = match crate::account_move::waiting_titles(store).await {
        Ok(moving) => moving,
        Err(e) => {
            warn!("reconcile: the state of the account move could not be read ({e}); fetching nothing this run");
            return;
        }
    };
    acquires.retain(|o| {
        !matches!(o, ReconcileOp::Acquire { tmdb_id, kind, .. }
            if moving.contains(&(media_type_of(*kind), *tmdb_id)))
    });
    let fetch_budget = run.config.watchlist.fetch_budget_per_run;
    let mut pacer = crate::fetch_pacing::FetchPacer::load(store, fetch_budget, run.now).await;
    // Once an add finds the provider busy (TorBox at its active-download limit queues every add,
    // and its client deletes the queued entry), every later acquire would scrape, list, add and
    // delete for nothing: skip them until the next reconcile. A skipped fetch spends no budget.
    let mut busy = BusyProvider::default();
    let mut started = 0usize;
    for op in acquires {
        let ReconcileOp::Acquire {
            tmdb_id,
            kind,
            season,
            episode,
            imdb_id,
            ui_added_at: _,
        } = op
        else {
            continue;
        };
        if switch_waits(run.gate, "reconcile") {
            break;
        }
        if busy.skip() {
            continue;
        }
        let slot = fetch_slot(tmdb_id, season, episode);
        if !pacer.admit(&slot) {
            continue;
        }
        let fetched = execute_acquire(
            engine, run.config, tmdb, tmdb_id, kind, season, episode, imdb_id,
        )
        .await;
        // No outcome: the request could not be built, so no search started.
        let outcome = fetched.outcome();
        if outcome.is_some() {
            started += 1;
        }
        fetched.settle(&mut pacer, store, &slot).await;
        start_leaving_if_unlisted_after_fetch(
            store,
            outcome,
            media_type_of(kind),
            tmdb_id,
            run.now,
            "reconcile",
        )
        .await;
        busy.note(outcome);
    }
    busy.report("reconcile");
    debug!(
        "reconcile: {} fetch(es) started, {} deferred by the pacer",
        started,
        pacer.deferred()
    );
}

/// Whether a switch to another debrid account waits for the run gate `gate` (decision 2 of the
/// account move): the run of `job` then stops at its next title, and says so at info.
fn switch_waits(gate: &crate::account_move::RunGate, job: &str) -> bool {
    let waits = gate.switch_waiting();
    if waits {
        info!("{job}: a move to another debrid account is waiting; stopping this run here");
    }
    waits
}

/// Whether an acquire of this run found the provider busy ([`AcquireOutcome::ProviderBusy`]), and
/// how many acquires were skipped since: [`reconcile_wanted`] and [`monitor_episodes`] add nothing
/// more for the rest of their run once one has, since any other title's add would fare no better.
///
/// [`AcquireOutcome::ProviderBusy`]: crate::acquire::AcquireOutcome::ProviderBusy
#[derive(Debug, Default)]
struct BusyProvider {
    busy: bool,
    skipped: usize,
}

impl BusyProvider {
    /// Record an acquire's outcome.
    fn note(&mut self, outcome: Option<&crate::acquire::AcquireOutcome>) {
        if matches!(outcome, Some(crate::acquire::AcquireOutcome::ProviderBusy)) {
            self.busy = true;
        }
    }

    /// Whether the next acquire is to be skipped (counting it when it is).
    fn skip(&mut self) -> bool {
        if self.busy {
            self.skipped += 1;
        }
        self.busy
    }

    /// Log, once, how many acquires `job` skipped for a busy provider.
    fn report(&self, job: &str) {
        if self.skipped > 0 {
            warn!(
                "{}: the provider is busy (at its active-download limit, or throttling); skipped {} more acquire(s) this run, retrying next run",
                job, self.skipped
            );
        }
    }
}

// ── monitor_episodes (SP2) ───────────────────────────────────────────────────

/// Keep the episodes that have aired on/before `today` — an episode airing TODAY counts as aired
/// (the `<=` boundary) — dropping those with no air date (`None`) or a future date. Returns the
/// `(season, episode)` pairs in INPUT order. PURE — unit-tested for the chrono boundary.
pub(crate) fn aired_pairs(
    episodes: &[crate::tmdb_client::EpisodeAirDate],
    today: chrono::NaiveDate,
) -> Vec<(u32, u32)> {
    episodes
        .iter()
        .filter_map(|e| match e.air_date {
            Some(d) if d <= today => Some((e.season, e.episode)),
            _ => None,
        })
        .collect()
}

/// The aired-episode set for a show, plus whether it could be determined in FULL. `complete` is
/// `false` if season enumeration failed (→ `pairs` empty) or ANY season's air-date lookup failed
/// (→ `pairs` is missing that season), a season TMDB answers 404 for included. An incomplete set
/// is only good for fetching the episodes it DID confirm aired; it must not be read as the show's
/// whole run (whether a user has finished the show, and the upgrade engine's season consolidation,
/// check `complete`).
#[derive(Debug, Clone, Default)]
pub(crate) struct AiredEpisodes {
    pub pairs: Vec<(u32, u32)>,
    pub complete: bool,
    /// The seasons the show names that TMDB answered 404 for: not there, or not yet, or stale
    /// details. Each leaves `complete` false.
    pub absent_seasons: Vec<u32>,
    /// Every season was read but [`Self::absent_seasons`], which hold no aired episode for the
    /// episode monitor's plan alone: a show that names a season TMDB never serves still has its
    /// plan written. Nothing that removes a list entry or a copy reads it. `true` whenever
    /// `complete` is.
    pub complete_for_the_plan: bool,
}

/// All aired `(season, episode)` pairs for a show as of `today`: enumerate the show's
/// (non-Specials) seasons, fetch each season's episode air dates, and collect `aired_pairs`
/// across them. Best-effort I/O — a failure to enumerate seasons, or to fetch ONE season's air
/// dates, is logged and skipped rather than failing the whole show, but the returned `complete`
/// flag records whether any lookup failed so callers can refuse to act on a partial set. A season
/// TMDB answers 404 for is a failed lookup there too, and is also noted in `absent_seasons`, so the
/// plan alone can count it as holding no aired episode (`complete_for_the_plan`).
/// Tested offline against a loopback TMDB (`monitor_episodes_tests`).
pub(crate) async fn aired_episodes(
    tmdb: &TmdbClient,
    tmdb_id: u64,
    today: chrono::NaiveDate,
) -> AiredEpisodes {
    let seasons = match tmdb.show_season_numbers(tmdb_id).await {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "monitor_episodes: show_season_numbers({}) failed: {}; aired set unknown this tick",
                tmdb_id, e
            );
            return AiredEpisodes::default(); // pairs empty, complete=false
        }
    };
    let mut out = Vec::new();
    let mut absent_seasons = Vec::new();
    let mut failed = false;
    for season in seasons {
        match tmdb.season_air_dates(tmdb_id, season).await {
            Ok(eps) => out.extend(aired_pairs(&eps, today)),
            // A season the show names that TMDB does not have. It may be stale details or a 404
            // that clears later, so it does not tell that a user has finished the show; but for the
            // plan it holds no aired episode, or the show's plan would never be written again.
            Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                debug!(
                    "monitor_episodes: TMDB has no season {} of {}; the plan counts it as holding no aired episode",
                    season, tmdb_id
                );
                absent_seasons.push(season);
            }
            Err(e) => {
                failed = true;
                warn!(
                    "monitor_episodes: season_air_dates({}, {}) failed: {}; skipping season this tick",
                    tmdb_id, season, e
                );
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    AiredEpisodes {
        pairs: out,
        complete: !failed && absent_seasons.is_empty(),
        complete_for_the_plan: !failed,
        absent_seasons,
    }
}

/// The episodes `acquire` found already supplied by a present, settled show copy of unknown coverage
/// (a `Verified` record whose `provides` is empty: file names the episode parser can't decode). Such
/// a record covers nothing in [`group_owned`], so the episode monitor plans every aired
/// episode it holds, while `acquire` assumes it supplies any episode Torrentio lists it under and
/// answers `Acquired` with that same pack, adding nothing. Remembering those answers (lowercased
/// hash and the show's TMDB id → episodes) lets the next runs count the episodes as covered for
/// that show instead of spending a scrape and a provider listing on each one every run; a torrent
/// that holds two shows answers for each separately. In memory: a restart asks once again. An entry
/// goes once the torrent's copy of the show is no longer a present `Verified` copy with an empty
/// `provides` ([`Self::retain_valid`]).
#[derive(Debug, Default)]
pub struct AssumedCoverage {
    by_copy: std::sync::Mutex<EpisodesByCopy>,
}

/// Episodes, by the lowercased hash of a torrent and the TMDB id of a show it holds.
type EpisodesByCopy = HashMap<(String, u64), std::collections::BTreeSet<(u32, u32)>>;

/// Whether the torrent `hash` holds a `Verified` copy of the show `tmdb_id` whose episodes are
/// unknown (its `provides` is empty, rule 42 of the torrent-holds-files design).
async fn show_copy_of_unknown_coverage(store: &Store, hash: &str, tmdb_id: u64) -> bool {
    store
        .get_torrent(hash.to_string())
        .await
        .and_then(|rec| rec.copy_of(MediaKind::Series, tmdb_id))
        .is_some_and(|copy| copy.status == OwnedStatus::Verified && copy.provides.is_empty())
}

impl AssumedCoverage {
    fn lock(&self) -> std::sync::MutexGuard<'_, EpisodesByCopy> {
        self.by_copy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Remember that the torrent `hash` was found to supply `episode` of the show `tmdb_id`.
    fn note(&self, hash: &str, tmdb_id: u64, episode: (u32, u32)) {
        self.lock()
            .entry((hash.to_ascii_lowercase(), tmdb_id))
            .or_default()
            .insert(episode);
    }

    /// Drop every entry whose torrent is absent from `present` (unless the listing is `suspect`,
    /// which proves nothing), or whose copy of the show is gone, unsettled or now lists its
    /// episodes.
    async fn retain_valid(
        &self,
        store: &Store,
        present: &std::collections::HashSet<String>,
        suspect: bool,
    ) {
        let copies: Vec<(String, u64)> = self.lock().keys().cloned().collect();
        let mut stale = Vec::new();
        for (hash, tmdb_id) in copies {
            let valid = (suspect || present.contains(&hash))
                && show_copy_of_unknown_coverage(store, &hash, tmdb_id).await;
            if !valid {
                stale.push((hash, tmdb_id));
            }
        }
        let mut map = self.lock();
        for copy in stale {
            map.remove(&copy);
        }
    }

    /// Count the remembered episodes as supplied by their torrent in its show's group (`coverage`
    /// and `owned_episodes`).
    fn apply(&self, owned_by: &mut std::collections::BTreeMap<(MediaType, u64), OwnedGroup>) {
        let map = self.lock();
        if map.is_empty() {
            return;
        }
        for ((media_type, tmdb_id), g) in owned_by.iter_mut() {
            if *media_type != MediaType::Show {
                continue;
            }
            let mut added = false;
            for c in &mut g.coverage {
                if let Some(eps) = map.get(&(c.hash.clone(), *tmdb_id)) {
                    c.episodes.extend(eps.iter().copied());
                    c.episodes.sort_unstable();
                    c.episodes.dedup();
                    g.owned_episodes.extend(eps.iter().copied());
                    added = true;
                }
            }
            if added {
                g.owned_episodes.sort_unstable();
                g.owned_episodes.dedup();
            }
        }
    }
}

/// Assemble the episode monitor's per-show fetch list — PURE (no I/O), so the `TitleView` assembly
/// and `reconcile_title` are unit-testable without a live TMDB (which `monitor_episodes` otherwise
/// needs to fetch the aired set). `monitor_episodes` fetches the aired set, calls this, then
/// fetches the returned episodes. It plans fetches only.
///
/// Availability is per EPISODE: an episode counts as covered only while a record that supplies it
/// is present in the listing or still `Pending` (`observe` owns it until it settles, and it may not
/// be listed yet). An episode whose only copy has left the library is fetched again even while
/// other copies of the show are present — nothing else would bring it back (with no file left to
/// read, on-read repair never fires). `owned_episodes` always lists every owned episode (a kept
/// show restores a lapsed watched one from it), `covered_episodes` only the covered ones. When no
/// record of the show is present or pending, the show is lapsed as a whole (`available = false`,
/// nothing covered). `listing_suspect` (a wholesale-empty listing the scan loop hasn't accepted,
/// see [`listing_is_suspect`]) instead counts every owned episode as covered. An incomplete aired
/// set (a TMDB lookup failed) only ever fetches the episodes it holds.
fn plan_episode_actions(
    tmdb_id: u64,
    listers: &[Lister],
    owned_group: Option<&OwnedGroup>,
    present: &std::collections::HashSet<String>,
    aired: &AiredEpisodes,
    listing_suspect: bool,
) -> Vec<crate::wanted::Action> {
    use crate::wanted::{reconcile_title, Owned, TitleView};
    let owned = owned_group.map(|g| {
        let covering: Vec<&RecordCoverage> = g
            .coverage
            .iter()
            .filter(|c| c.pending || present.contains(&c.hash))
            .collect();
        let (available, covered_episodes) = if listing_suspect {
            (true, g.owned_episodes.clone())
        } else if covering.is_empty() {
            (false, Vec::new())
        } else {
            let mut eps: Vec<(u32, u32)> = covering
                .iter()
                .flat_map(|c| c.episodes.iter().copied())
                .collect();
            eps.sort_unstable();
            eps.dedup();
            (true, eps)
        };
        Owned {
            available,
            owned_episodes: g.owned_episodes.clone(),
            covered_episodes,
        }
    });
    let view = TitleView {
        tmdb_id,
        media_type: MediaType::Show,
        listers: listers.to_vec(),
        owned,
        aired_episodes: aired.pairs.clone(),
    };
    reconcile_title(&view)
}

/// Filter aired pairs to one season's episode numbers (sorted+deduped). PURE — used by the SP3
/// upgrade consolidation path to ask "what is the full aired set for THIS season?".
pub(crate) fn season_aired(aired: &[(u32, u32)], season: u32) -> Vec<u32> {
    let mut v: Vec<u32> = aired
        .iter()
        .filter(|(s, _)| *s == season)
        .map(|(_, e)| *e)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The entries among `entries`, one show's list entries, for which
/// [`crate::watchlist::show_finished`] holds with `status` and `aired`, leaving out entries kept
/// forever.
fn finished_entries<'a>(
    entries: &[&'a crate::watchlist::ListEntry],
    watch: &WatchByUser,
    status: Option<crate::tmdb_client::ShowStatus>,
    aired: &AiredEpisodes,
) -> Vec<&'a crate::watchlist::ListEntry> {
    entries
        .iter()
        .copied()
        .filter(|e| !e.keep_forever)
        .filter(|e| {
            crate::watchlist::show_finished(
                watch_of(watch, e),
                e.counts_from,
                status,
                &aired.pairs,
                aired.complete,
            )
        })
        .collect()
}

/// Take show `tmdb_id` off the list of each user in `entries` (its list entries) who has finished
/// it, and return those users. A user has finished it when [`crate::watchlist::show_finished`]
/// holds for their entry: the show has ended, `aired` is complete, and they have watched every
/// aired regular episode since the entry's `counts_from`. An entry kept forever stays. The status
/// comes from [`crate::titles::ensure_title`], asked only when some user would have finished the
/// show were it ended. Each entry leaves through a [`crate::watchlist::ListChange::RemoveFinished`]
/// at `now` naming the entry as `entries` holds it, so the store leaves one the user has changed
/// since (marked "keep forever", or removed and added again). The last entry leaving starts the
/// show's leaving time. A failed write takes nobody off.
async fn take_finished_listers_off(
    store: &Store,
    tmdb: &TmdbClient,
    tmdb_id: u64,
    entries: &[&crate::watchlist::ListEntry],
    watch: &WatchByUser,
    aired: &AiredEpisodes,
    now: u64,
) -> Vec<String> {
    use crate::tmdb_client::ShowStatus;
    if finished_entries(entries, watch, Some(ShowStatus::Ended), aired).is_empty() {
        return Vec::new();
    }
    let status = crate::titles::ensure_title(store, tmdb, MediaType::Show, tmdb_id, now)
        .await
        .and_then(|t| t.status);
    let finished = finished_entries(entries, watch, status, aired);
    if finished.is_empty() {
        return Vec::new();
    }
    let changes = finished
        .iter()
        .map(|e| crate::watchlist::ListChange::RemoveFinished {
            user_id: e.user_id.clone(),
            media_type: MediaType::Show,
            tmdb_id,
            added_at: e.added_at,
            counts_from: e.counts_from,
        })
        .collect();
    match store.apply_list_changes(changes, now).await {
        Ok(()) => finished.iter().map(|e| e.user_id.clone()).collect(),
        Err(e) => {
            warn!(
                "monitor_episodes: taking finished show tmdb {} off {} list(s) failed: {}; retrying next run",
                tmdb_id,
                finished.len(),
                e
            );
            Vec::new()
        }
    }
}

/// Store the episodes `actions` plans to fetch as show `tmdb_id`'s episode plan at `now`, or
/// remove its plan when they plan none. A failed write is logged and the run goes on.
async fn record_episode_plan(
    store: &Store,
    tmdb_id: u64,
    actions: &[crate::wanted::Action],
    now: u64,
) {
    let episodes: Vec<(u32, u32)> = actions
        .iter()
        .filter_map(|action| match action {
            crate::wanted::Action::AcquireEpisode {
                season, episode, ..
            } => Some((*season, *episode)),
            _ => None,
        })
        .collect();
    let written = if episodes.is_empty() {
        store.remove_episode_plan(tmdb_id).await
    } else {
        let plan = crate::store::EpisodePlan {
            episodes,
            planned_at: now,
        };
        store.put_episode_plan(tmdb_id, plan).await
    };
    if let Err(e) = written {
        warn!("monitor_episodes: the episode plan of tmdb {tmdb_id} could not be stored ({e})");
    }
}

/// The episode monitor: for each listed SHOW, compute the episodes aired as of now from TMDB air
/// dates, take the show off the list of each lister who has finished it
/// ([`take_finished_listers_off`]), and fetch every episode the pure reconcile core
/// (`wanted::reconcile_title`, through [`plan_episode_actions`]) asks for on behalf of the listers
/// left. A show with no lister left is not fetched. It changes lists and fetches, and never removes
/// library content: a show nobody lists is the reconcile job's to remove ([`reconcile_wanted`]).
///
/// AVAILABILITY is per episode (see [`plan_episode_actions`]): an episode is covered only while a
/// record that supplies it is present or still `Pending`, so an episode whose only copy left the
/// library is fetched again even while the rest of the show is present. `assumed` carries, from one
/// run to the next, the episodes `acquire` answered with a present pack of unknown coverage (see
/// [`AssumedCoverage`]); they count as covered by that pack. A listing that cannot be fetched ends
/// the run without action.
///
/// Shows go in [`crate::fetch_pacing::ui_first`] order of the earliest UI entry among their
/// listers, and each show's episodes in aired order. A [`crate::fetch_pacing::FetchPacer`] admits
/// at most `FETCH_BUDGET_PER_RUN` searches, none whose last search found nothing too recently, and
/// every fetch runs under `run.config`, the configuration the run took when it started. When a
/// show's fetch cannot be built (no IMDB id, or TMDB failed), the rest of its episodes wait for the
/// next run, since each would fail the same way. A fetch that records a copy of a show on no list
/// starts it leaving ([`start_leaving_if_unlisted_after_fetch`]). Until first-start setup is
/// finished it returns at once. Once it finds setup finished it turns the engine's fetching on
/// ([`AcquisitionEngine::set_fetching_enabled`]), since the scan tick may not have yet. A show whose
/// release a move to another debrid account still asks the new account for is not fetched
/// (`account_move::waiting_titles`; a state that cannot be read ends the run), and while a switch
/// to another account waits for `run.gate` the run stops at its next show.
///
/// Each run also records what it planned ([`record_episode_plan`], the `episode_plans` table):
/// once the lists are read, the plans of shows on no list go, and each show it plans with a
/// complete aired set gets the episodes [`plan_episode_actions`] planned, budget or not, or loses
/// its plan when there are none. That holds after an add found the provider busy too, since the
/// run still plans every later show. A show waiting for a move, a show with an incomplete aired
/// set and a show the run does not reach keep the plan they had, and a list that cannot be read
/// ends the run before any plan is removed or written.
pub async fn monitor_episodes(
    engine: &AcquisitionEngine,
    provider: &Arc<dyn DebridProvider>,
    tmdb: &TmdbClient,
    store: &Store,
    assumed: &AssumedCoverage,
    run: WatchlistRun<'_>,
) {
    use crate::wanted::Action;
    use std::collections::HashSet;
    let WatchlistRun { now, config, gate } = run;

    if store.setup_finished_at().await.is_none() {
        debug!("monitor_episodes: first-start setup is not finished; nothing is fetched");
        return;
    }
    // A show whose release a move to another account still asks the new account for is not
    // fetched (decision 7 of the account move).
    let moving = match crate::account_move::waiting_titles(store).await {
        Ok(moving) => moving,
        Err(e) => {
            warn!("monitor_episodes: the state of the account move could not be read ({e}); skipping this run");
            return;
        }
    };
    // Setup is finished, so the engine may fetch, even before a scan tick has seen it.
    engine.set_fetching_enabled(true);
    let today = chrono::Utc::now().date_naive();
    // NOTE: when the episode monitor and the reconcile job fire on overlapping ticks, each
    // independently fetches get_torrents() AND rebuilds the owned/lister groupings. They are
    // separate jobs at different cadences (not one shared tick), so a fix means either merging
    // them or a short-lived shared snapshot cache — deferred, since the overlap is intermittent and
    // the extra provider round-trip is absorbed by the rate limiter; correctness is unaffected (each
    // re-derives from a fresh listing).
    let torrents = match provider.get_torrents().await {
        Ok(t) => t,
        Err(e) => {
            warn!("monitor_episodes: get_torrents failed ({}); skipping this tick to avoid acting on a stale/empty listing", e);
            return;
        }
    };

    // One read of the lists and the watch state serves both the listers and the finish check. A
    // list that cannot be read ends the run: read as empty, it would remove every show's episode
    // plan.
    let entries = match store.try_all_list_entries().await {
        Ok(entries) => entries,
        Err(e) => {
            warn!("monitor_episodes: the lists could not be read ({e}); skipping this run");
            return;
        }
    };
    let watch = watch_by_user(store).await;
    let mut listers_by = listers_by_title(&entries, &watch);
    let mut entries_by_show: HashMap<u64, Vec<&crate::watchlist::ListEntry>> = HashMap::new();
    for e in entries.iter().filter(|e| e.media_type == MediaType::Show) {
        entries_by_show.entry(e.tmdb_id).or_default().push(e);
    }
    // A show on no list loses its episode plan (rule 9 of the fetch states design).
    if let Err(e) = store
        .keep_episode_plans(entries_by_show.keys().copied().collect())
        .await
    {
        warn!("monitor_episodes: the episode plans of shows on no list could not be removed ({e})");
    }

    // Same owned-grouping + availability logic as plan_reconcile_ops (shared helper). An unread
    // library taken for an empty one would make every aired episode look unowned.
    let copies = match store.try_all_copies().await {
        Ok(copies) => copies,
        Err(e) => {
            warn!(
                "monitor_episodes: the owned records could not be read ({}); skipping this run",
                e
            );
            return;
        }
    };
    // A copy supplies no episode its release is turned away for, so an episode only such a copy
    // supplies is fetched (rule 24 of the releases design). Unread, every episode of a pack turned
    // away for one could look held, so the run plans no fetch (decision 11 of the releases plan).
    let turned_away = match store.try_turned_away().await {
        Ok(turned_away) => turned_away,
        Err(e) => {
            warn!("monitor_episodes: the turned-away releases could not be read ({e}); skipping this run");
            return;
        }
    };
    let mut owned_by = group_owned(&turned_away.strip(copies));
    let present: HashSet<String> = torrents
        .iter()
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();
    let listing_suspect = listing_is_suspect(store, &torrents).await;
    if listing_suspect {
        warn!(
            "monitor_episodes: the provider listing is empty but the library is not; treating it as suspect (no re-acquire of owned episodes) this tick"
        );
    }
    assumed.retain_valid(store, &present, listing_suspect).await;
    assumed.apply(&mut owned_by);

    // The listed shows, with the earliest UI entry among each one's listers: those first.
    let mut shows: Vec<(u64, Option<u64>)> = listers_by
        .iter()
        .filter(|((mt, _), _)| *mt == MediaType::Show)
        .map(|((_, id), listers)| (*id, listers.iter().filter_map(|l| l.ui_added_at).min()))
        .collect();
    crate::fetch_pacing::ui_first(&mut shows, |(_, ui_added_at)| *ui_added_at);
    debug!(
        "monitor_episodes: {} listed show(s) to check (of {} listed titles)",
        shows.len(),
        listers_by.len()
    );
    let fetch_budget = config.watchlist.fetch_budget_per_run;
    let mut pacer = crate::fetch_pacing::FetchPacer::load(store, fetch_budget, now).await;
    // Once an add finds the provider busy, the run acquires no other episode, of this show or any
    // other (as in `reconcile_wanted`). A skipped fetch spends no budget.
    let mut busy = BusyProvider::default();
    let mut started = 0usize;
    let mut taken_off = 0usize;
    'shows: for (tmdb_id, _) in shows {
        if switch_waits(gate, "monitor_episodes") {
            break;
        }
        let Some(mut listers) = listers_by.remove(&(MediaType::Show, tmdb_id)) else {
            continue;
        };
        let owned_group = owned_by.get(&(MediaType::Show, tmdb_id));

        let aired = aired_episodes(tmdb, tmdb_id, today).await;
        let show_entries = entries_by_show
            .get(&tmdb_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let finished =
            take_finished_listers_off(store, tmdb, tmdb_id, show_entries, &watch, &aired, now)
                .await;
        if !finished.is_empty() {
            taken_off += finished.len();
            listers.retain(|l| !finished.contains(&l.user_id));
            debug!(
                "monitor_episodes: tmdb {} — finished by {} lister(s), taken off their lists; {} lister(s) left",
                tmdb_id,
                finished.len(),
                listers.len()
            );
            if listers.is_empty() {
                continue;
            }
        }
        if moving.contains(&(MediaType::Show, tmdb_id)) {
            debug!("monitor_episodes: tmdb {tmdb_id} waits for the account move; not fetching it");
            continue;
        }
        let actions = plan_episode_actions(
            tmdb_id,
            &listers,
            owned_group,
            &present,
            &aired,
            listing_suspect,
        );
        debug!(
            "monitor_episodes: tmdb {} — aired={} (complete={}, seasons TMDB has not={:?}), owned_eps={} → {} episode acquire(s)",
            tmdb_id,
            aired.pairs.len(),
            aired.complete,
            aired.absent_seasons,
            owned_group.map(|g| g.owned_episodes.len()).unwrap_or(0),
            actions.len()
        );
        // The pages name a show's missing episodes from its plan, and an incomplete aired set
        // would name too few. A season TMDB answers 404 for holds none here, and here alone.
        if aired.complete_for_the_plan {
            record_episode_plan(store, tmdb_id, &actions, now).await;
        }
        if actions.is_empty() {
            continue;
        }
        let imdb_hint = stored_imdb_id(store, MediaType::Show, tmdb_id, owned_group).await;
        for action in actions {
            // `plan_episode_actions` plans episode fetches only.
            let Action::AcquireEpisode {
                tmdb_id,
                season,
                episode,
            } = action
            else {
                continue;
            };
            // A show can miss many episodes, each a search, a listing and adds: a waiting switch
            // stops the run before the next one, with the fetches made so far settled.
            if switch_waits(gate, "monitor_episodes") {
                break 'shows;
            }
            if busy.skip() {
                continue;
            }
            let slot = crate::store::episode_slot(tmdb_id, season, episode);
            if !pacer.admit(&slot) {
                continue;
            }
            let fetched = execute_acquire(
                engine,
                config,
                tmdb,
                tmdb_id,
                MediaKind::Series,
                Some(season),
                Some(episode),
                imdb_hint.clone(),
            )
            .await;
            if fetched.outcome().is_some() {
                started += 1;
            }
            fetched.settle(&mut pacer, store, &slot).await;
            start_leaving_if_unlisted_after_fetch(
                store,
                fetched.outcome(),
                MediaType::Show,
                tmdb_id,
                now,
                "monitor_episodes",
            )
            .await;
            busy.note(fetched.outcome());
            match fetched.outcome() {
                // The request could not be built: no IMDB id anywhere, or TMDB failed. Both are the
                // show's, so its other episodes would fail the same way and only spend the budget;
                // with no IMDB id, the mark holds them all back until it is due
                // (`FetchPacer::admit`).
                None => {
                    debug!(
                        "monitor_episodes: tmdb {} could not be searched; its other episodes wait for the next run",
                        tmdb_id
                    );
                    break;
                }
                // `Acquired` names an owned copy that is present and assumed to supply the
                // episode. A settled copy of this show whose `provides` is empty covers nothing in
                // the grouping, so remember the answer instead of asking again next run.
                Some(crate::acquire::AcquireOutcome::Acquired(hash)) => {
                    if show_copy_of_unknown_coverage(store, hash, tmdb_id).await {
                        debug!(
                            "monitor_episodes: tmdb {} S{:02}E{:02} counted as supplied by {} (its episodes are unknown)",
                            tmdb_id, season, episode, hash
                        );
                        assumed.note(hash, tmdb_id, (season, episode));
                    }
                }
                Some(_) => {}
            }
        }
    }
    busy.report("monitor_episodes");
    debug!(
        "monitor_episodes: {} fetch(es) started, {} deferred by the pacer, {} entr{} taken off lists",
        started,
        pacer.deferred(),
        taken_off,
        if taken_off == 1 { "y" } else { "ies" }
    );
}

/// The acquisition engine and `AppState` the tests below build, with one set of defaults, so a new
/// engine argument or `AppState` field is added in one place.
#[cfg(test)]
pub(crate) mod test_support {
    use crate::acquire::{AcquisitionEngine, TitleValidator};
    use crate::app_state::AppState;
    use crate::provider::DebridProvider;
    use crate::store::Store;
    use crate::tmdb_client::TmdbClient;
    use std::sync::Arc;

    /// A debrid service at whose first delete an admin corrects the file of each of `hashes` to
    /// Spectre, through `Store::apply_correction`; `applied` records, by hash, whether each
    /// correction was written.
    pub(crate) struct CorrectedAtTheFirstDelete {
        pub(crate) inner: crate::provider::MockProvider,
        pub(crate) store: Store,
        pub(crate) hashes: Vec<&'static str>,
        pub(crate) applied: std::sync::Mutex<Vec<(String, bool)>>,
    }
    impl std::fmt::Debug for CorrectedAtTheFirstDelete {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("CorrectedAtTheFirstDelete")
                .finish_non_exhaustive()
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for CorrectedAtTheFirstDelete {
        fn name(&self) -> &'static str {
            "corrected-at-the-first-delete"
        }
        async fn get_torrents(&self) -> Result<Vec<crate::rd_client::Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(
            &self,
            id: &str,
        ) -> Result<crate::rd_client::TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, t: &str) -> Result<(), reqwest::Error> {
            let first = self.applied.lock().unwrap().is_empty();
            if first {
                for hash in &self.hashes {
                    let before = self.store.get_torrent(hash.to_string()).await.unwrap();
                    let after = crate::torrents::TorrentRecord {
                        titles: vec![crate::torrents::fixtures::film(206647, "Spectre", "2015")],
                        files: crate::torrents::Files::Read(vec![
                            crate::torrents::fixtures::film_file(
                                "Film.2010.1080p.mkv",
                                2_000_000_000,
                                206647,
                            ),
                        ]),
                        ..before.clone()
                    };
                    let write = crate::store::CorrectionWrite {
                        copies: vec![crate::correcting::CopyChange {
                            hash: hash.to_string(),
                            before,
                            after,
                            corrections: vec![crate::corrections::fixtures::correction(
                                "Film.2010.1080p.mkv",
                                2_000_000_000,
                                crate::torrents::Placement::Film { tmdb_id: 27205 },
                                crate::torrents::Placement::Film { tmdb_id: 206647 },
                            )],
                            corrections_before: vec![],
                            slots: vec![],
                        }],
                        lists: vec![],
                        plays: vec![],
                        now: 0,
                    };
                    let written = self.store.apply_correction(write).await.unwrap();
                    self.applied
                        .lock()
                        .unwrap()
                        .push((hash.to_string(), written));
                }
            }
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

    /// Mark first-start setup finished in `store`, so the jobs the setup gate holds back run.
    pub(crate) async fn finish_setup(store: &Store) {
        store.mark_setup_finished(1).await.unwrap();
    }

    /// Each listing of `identified` as a scan shows it once it is identified as its title: its
    /// files placed for that one title as version 9 read them (`schema_v10::placed_as_v9`), and
    /// shown under that title while none is placed.
    pub(crate) fn shown_as_identified(
        identified: Vec<(crate::rd_client::TorrentInfo, crate::vfs::MediaMetadata)>,
    ) -> Vec<crate::vfs::ShownTorrent> {
        identified
            .into_iter()
            .map(|(info, metadata)| crate::vfs::ShownTorrent {
                placed: crate::schema_v10::placed_as_v9(&info, &metadata),
                info,
                fallback: metadata,
            })
            .collect()
    }

    /// [`engine_before_setup`] over a `store` whose first-start setup is finished, as the jobs it
    /// drives expect outside the tests of the setup gate.
    pub(super) async fn test_engine(
        provider: Arc<dyn DebridProvider>,
        store: Store,
        scraper: Arc<dyn crate::scraper::Scraper>,
        validator: Option<Arc<dyn TitleValidator>>,
        tmdb: Arc<TmdbClient>,
    ) -> AcquisitionEngine {
        finish_setup(&store).await;
        engine_before_setup(provider, store, scraper, validator, tmdb)
    }

    /// An acquisition engine over `provider` and `store`: `scraper`, `validator` (by default the real
    /// title check against `tmdb`), an HTTP prober, and the [`test_config`] with removing duplicates
    /// off: the default acquisition prefs, 5 add attempts, a 30 min stall timeout and a 10 min dead
    /// timeout. It leaves `store`'s setup as it is.
    pub(super) fn engine_before_setup(
        provider: Arc<dyn DebridProvider>,
        store: Store,
        scraper: Arc<dyn crate::scraper::Scraper>,
        validator: Option<Arc<dyn TitleValidator>>,
        tmdb: Arc<TmdbClient>,
    ) -> AcquisitionEngine {
        engine_with(
            provider,
            store,
            scraper,
            validator,
            tmdb,
            test_config(false),
        )
    }

    /// [`engine_before_setup`], reading `config`.
    pub(super) fn engine_with(
        provider: Arc<dyn DebridProvider>,
        store: Store,
        scraper: Arc<dyn crate::scraper::Scraper>,
        validator: Option<Arc<dyn TitleValidator>>,
        tmdb: Arc<TmdbClient>,
        config: crate::config::ConfigHandle,
    ) -> AcquisitionEngine {
        AcquisitionEngine::new(
            provider,
            scraper,
            validator.unwrap_or_else(|| Arc::new(crate::acquire::TmdbTitleValidator { tmdb })),
            Arc::new(crate::acquire::HttpProber {
                http: reqwest::Client::new(),
            }),
            store,
            config,
        )
    }

    /// One snapshot of [`test_config`] with removing duplicates off, for a test that hands a run
    /// its configuration.
    pub(crate) fn default_config() -> Arc<crate::config::Config> {
        test_config(false).get()
    }

    /// [`default_config`] with `REMOVAL_DELAY_SECS` at `delay`.
    pub(crate) fn config_with_delay(delay: u64) -> crate::config::Config {
        let mut config = (*default_config()).clone();
        config.watchlist.removal_delay_secs = delay;
        config
    }

    /// [`default_config`] with `FETCH_BUDGET_PER_RUN` at `budget`.
    pub(crate) fn config_with_budget(budget: usize) -> crate::config::Config {
        let mut config = (*default_config()).clone();
        config.watchlist.fetch_budget_per_run = budget;
        config
    }

    /// The configuration of the test apps and engines: every setting at its default, with
    /// `DEDUP_REMOVE_DUPLICATES` set to `remove_dupes`.
    fn test_config(remove_dupes: bool) -> crate::config::ConfigHandle {
        let mut config = crate::config::Config::from_parts(
            None,
            Some("tb".into()),
            Some("k".into()),
            None,
            None,
            None,
        )
        .unwrap();
        config.dedup_remove_duplicates = remove_dupes;
        crate::config::ConfigHandle::new(config)
    }

    /// [`app_before_setup`] over a `store` whose first-start setup is finished.
    pub(crate) async fn test_app(
        store: Store,
        provider: Arc<dyn DebridProvider>,
        validator: Option<Arc<dyn TitleValidator>>,
        remove_dupes: bool,
    ) -> AppState {
        finish_setup(&store).await;
        app_before_setup(store, provider, validator, remove_dupes).await
    }

    /// An `AppState` over `provider` and `store` with offline stand-ins for TMDB and the scraper (no
    /// test built on it reaches a live service), an already-idle read tracker, `validator` checking
    /// titles for `observe` (by default the real check against the offline TMDB), and
    /// `DEDUP_REMOVE_DUPLICATES` set to `remove_dupes`. It leaves `store`'s setup as it is.
    pub(crate) async fn app_before_setup(
        store: Store,
        provider: Arc<dyn DebridProvider>,
        validator: Option<Arc<dyn TitleValidator>>,
        remove_dupes: bool,
    ) -> AppState {
        let config = test_config(remove_dupes);
        let connections = Arc::new(crate::connections::Connections::with_clients(
            &config.get(),
            Some(provider),
            Arc::new(TmdbClient::offline().await),
            Some(Arc::new(crate::scraper::MockScraper::default())),
            None,
        ));
        let provider: Arc<dyn DebridProvider> = connections.provider.clone();
        let scraper: Arc<dyn crate::scraper::Scraper> = connections.scraper.clone();
        let engine = Arc::new(engine_with(
            provider.clone(),
            store.clone(),
            scraper.clone(),
            validator,
            connections.tmdb.clone(),
            config.clone(),
        ));
        AppState {
            provider: provider.clone(),
            tmdb_client: connections.tmdb.clone(),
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
            scan_nudge: tokio::sync::watch::channel(0).0,
            run_gate: Arc::new(crate::account_move::RunGate::default()),
            jellyfin_gate: Arc::new(crate::account_move::RunGate::default()),
            redundant_removal: Arc::new(tokio::sync::Mutex::new(())),
            jellyfin_events: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            first_scan: Arc::new(crate::app_state::FirstScan::default()),
            env_moved: Arc::from([]),
        }
    }

    /// Put `tmdb_id` on `user`'s list, added at `added_at` by `origin`, with no keep-forever mark
    /// and no `counts_from`. Listing a title drops its leaving time.
    pub(crate) async fn list(
        store: &Store,
        user: &str,
        media_type: crate::vfs::MediaType,
        tmdb_id: u64,
        origin: crate::watchlist::EntryOrigin,
        added_at: u64,
    ) {
        store
            .apply_list_changes(
                vec![crate::watchlist::ListChange::Add(
                    crate::watchlist::ListEntry {
                        user_id: user.to_string(),
                        media_type,
                        tmdb_id,
                        added_at,
                        origin,
                        keep_forever: false,
                        counts_from: None,
                    },
                )],
                added_at,
            )
            .await
            .unwrap();
    }

    /// Record that `user` watched each of `episodes` of show `tmdb_id` to the end at `at`.
    pub(super) async fn watched(
        store: &Store,
        user: &str,
        tmdb_id: u64,
        episodes: &[(u32, u32)],
        at: u64,
    ) {
        let updates = episodes
            .iter()
            .map(|&(season, episode)| crate::watch_state::WatchUpdate {
                media_type: crate::vfs::MediaType::Show,
                tmdb_id,
                item: crate::watch_state::ItemWatch {
                    season,
                    episode,
                    played: true,
                    position_secs: 0,
                    last_played_at: Some(at),
                },
            })
            .collect();
        store.merge_watch(user.to_string(), updates).await.unwrap();
    }

    /// A cached title record whose IMDB id is `imdb`.
    pub(super) fn title_with_imdb(imdb: &str) -> crate::titles::TitleRecord {
        crate::titles::TitleRecord {
            title: "Some Title".into(),
            year: None,
            status: None,
            overview: String::new(),
            poster_path: None,
            imdb_id: Some(imdb.to_string()),
            episode_count: None,
            fetched_at: 0,
            ..Default::default()
        }
    }

    /// A scraper that, on its first search only, applies `changes` to the lists and then drops the
    /// leaving time of `clear_leaving`, as a user or another job might while a run is under way.
    /// Every search answers with `candidates`.
    pub(super) struct ListsChangeDuringSearch {
        pub store: Store,
        pub changes: std::sync::Mutex<Option<Vec<crate::watchlist::ListChange>>>,
        pub clear_leaving: Option<(crate::vfs::MediaType, u64)>,
        pub candidates: Vec<crate::release::RawCandidate>,
    }

    #[async_trait::async_trait]
    impl crate::scraper::Scraper for ListsChangeDuringSearch {
        async fn find(
            &self,
            _imdb_id: &str,
            _kind: crate::scraper::MediaKind,
            _season: Option<u32>,
            _episode: Option<u32>,
        ) -> Result<Vec<crate::release::RawCandidate>, crate::error::AppError> {
            let changes = self.changes.lock().unwrap().take();
            if let Some(changes) = changes {
                self.store.apply_list_changes(changes, 1).await.unwrap();
                if let Some((media_type, tmdb_id)) = &self.clear_leaving {
                    self.store
                        .clear_leaving(media_type.clone(), *tmdb_id)
                        .await
                        .unwrap();
                }
            }
            Ok(self.candidates.clone())
        }
    }

    /// A scraper that answers each search from `answers`, keyed by IMDB id, season and episode
    /// (nothing for any other search), and on its first search sets the configuration in `save` on
    /// its handle: an admin's save landing while a run searches.
    pub(super) struct SavesDuringSearch {
        pub answers: std::collections::HashMap<
            (String, Option<u32>, Option<u32>),
            Vec<crate::release::RawCandidate>,
        >,
        pub save: std::sync::Mutex<Option<(crate::config::ConfigHandle, crate::config::Config)>>,
    }

    #[async_trait::async_trait]
    impl crate::scraper::Scraper for SavesDuringSearch {
        async fn find(
            &self,
            imdb_id: &str,
            _kind: crate::scraper::MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<crate::release::RawCandidate>, crate::error::AppError> {
            if let Some((handle, config)) = self.save.lock().unwrap().take() {
                handle.set(config);
            }
            Ok(self
                .answers
                .get(&(imdb_id.to_string(), season, episode))
                .cloned()
                .unwrap_or_default())
        }
    }

    /// A cached x265 BluRay candidate `hash` named `name`, at `resolution` (such as `2160p`).
    pub(super) fn candidate_at(
        hash: &str,
        name: &str,
        resolution: &str,
    ) -> crate::release::RawCandidate {
        crate::release::RawCandidate {
            name: format!("Torrentio\n{resolution}"),
            description: format!("{name}.{resolution}.BluRay.x265\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("{name}.{resolution}.BluRay.x265.mkv")),
        }
    }

    /// A cached stream every scrape returns, whatever title or episode it is asked for (the mock
    /// scraper ignores the request).
    pub(super) fn any_title_candidate(hash: &str) -> crate::release::RawCandidate {
        crate::release::RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Some.Title.2020.1080p.BluRay.x265\nRD+".into(),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some("Some.Title.2020.1080p.BluRay.x265.mkv".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rd_client::Torrent;

    /// A pass of the account mirror that nothing stops ([`record_mirror_owned`]) over
    /// `current_data`, each listing shown as identified as its title
    /// ([`test_support::shown_as_identified`]): the titles it brought into the library, for this
    /// module's tests that never stop a pass.
    async fn mirror_pass_new_titles(
        store: &Store,
        tmdb: &TmdbClient,
        prefs: &crate::config::QualityPrefs,
        current_data: &[(crate::rd_client::TorrentInfo, MediaMetadata)],
        listing_at: u64,
    ) -> Vec<(MediaType, u64)> {
        let shown = super::test_support::shown_as_identified(current_data.to_vec());
        super::record_mirror_owned(store, tmdb, prefs, &shown, listing_at, &|| false)
            .await
            .new_titles
    }

    fn torrent(id: &str, hash: &str, status: &str) -> Torrent {
        Torrent {
            id: id.to_string(),
            hash: hash.to_string(),
            status: status.to_string(),
            filename: format!("{}.mkv", id),
            ..Default::default()
        }
    }

    #[test]
    fn dedup_keeps_first_downloaded_per_hash_and_flags_rest() {
        // The API returns newest-first, so the first downloaded entry per hash is kept and
        // any later same-hash downloaded entries are flagged for deletion.
        let torrents = vec![
            torrent("a", "H1", "downloaded"),
            torrent("b", "H1", "downloaded"), // duplicate of a
            torrent("c", "H2", "downloaded"),
            torrent("d", "H1", "downloaded"), // another duplicate of a
        ];
        let (kept, dups) = dedup_torrents_by_hash(&torrents);
        let kept_ids: Vec<&str> = kept.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(kept_ids, vec!["a", "c"]);
        assert_eq!(dups, vec!["b".to_string(), "d".to_string()]);
    }

    #[test]
    fn dedup_does_not_self_delete_a_same_id_duplicate() {
        // A paginated listing racing a concurrent add can return the SAME physical torrent twice
        // (same id AND hash) at a page boundary. That artefact must NOT be marked for deletion —
        // deleting it would delete the very torrent we kept (data loss). Only a DISTINCT id is a
        // genuine duplicate (repair leak / external re-add).
        let torrents = vec![
            torrent("a", "H1", "downloaded"),
            torrent("a", "H1", "downloaded"), // same id+hash → listing artefact, NOT a real dup
            torrent("b", "H1", "downloaded"), // distinct id → genuine duplicate of a
        ];
        let (kept, dups) = dedup_torrents_by_hash(&torrents);
        let kept_ids: Vec<&str> = kept.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(kept_ids, vec!["a"]);
        assert_eq!(
            dups,
            vec!["b".to_string()],
            "only the distinct-id duplicate is removed; the same-id artefact must never be"
        );

        // A genuine (distinct-id) duplicate that ALSO appears twice as a page-boundary artefact must
        // be marked for deletion exactly ONCE — not twice (which would spawn a redundant, error-
        // logging second delete on TorBox).
        let torrents = vec![
            torrent("a", "H1", "downloaded"),
            torrent("b", "H1", "downloaded"), // genuine duplicate of a
            torrent("b", "H1", "downloaded"), // same id again → listing artefact of the duplicate
        ];
        let (kept, dups) = dedup_torrents_by_hash(&torrents);
        let kept_ids: Vec<&str> = kept.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(kept_ids, vec!["a"]);
        assert_eq!(
            dups,
            vec!["b".to_string()],
            "the duplicate is removed exactly once"
        );
    }

    #[test]
    fn dedup_keeps_non_downloaded_and_hashless_torrents() {
        // A not-yet-downloaded torrent or a hashless one can't be matched as a duplicate,
        // so it is always kept even if its hash collides with a downloaded entry.
        let torrents = vec![
            torrent("a", "H1", "downloaded"),
            torrent("b", "H1", "downloading"), // same hash, but still downloading → keep
            torrent("c", "", "downloaded"),    // no hash → keep
        ];
        let (kept, dups) = dedup_torrents_by_hash(&torrents);
        let kept_ids: Vec<&str> = kept.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(kept_ids, vec!["a", "b", "c"]);
        assert!(dups.is_empty());
    }

    #[test]
    fn dedup_never_marks_an_empty_id_downloaded_torrent_for_deletion() {
        // A downloaded torrent with an EMPTY id can't be acted on: `delete_torrent("")` would target
        // nothing (or, worse, be rejected). Two empty-id downloaded entries sharing a hash must both
        // be KEPT and NEVER pushed into the removal set as `""` — like a hashless torrent, an
        // empty-id one is simply not a dedup candidate.
        let torrents = vec![
            torrent("", "H1", "downloaded"),
            torrent("", "H1", "downloaded"), // same hash, empty id → must NOT be flagged for deletion
        ];
        let (kept, dups) = dedup_torrents_by_hash(&torrents);
        assert_eq!(kept.len(), 2, "both empty-id torrents are kept");
        assert!(
            dups.is_empty(),
            "an empty id must never be emitted for deletion, got {dups:?}"
        );
    }

    #[test]
    fn stale_ids_returns_seen_keys_absent_from_current() {
        let mut seen: HashMap<String, u8> = HashMap::new();
        seen.insert("keep".to_string(), 1);
        seen.insert("gone".to_string(), 2);
        let current: std::collections::HashSet<&str> = ["keep", "new"].into_iter().collect();
        let mut stale = stale_ids(&seen, &current);
        stale.sort();
        assert_eq!(stale, vec!["gone".to_string()]);
    }

    #[tokio::test]
    async fn group_owned_uses_provides_for_episode_set() {
        use crate::scraper::MediaKind;
        use crate::store::{AcquireRequest, OwnedStatus, Store};
        use crate::torrents::TitleCopy;
        use crate::vfs::{MediaMetadata, MediaType};
        let store = Store::in_memory();
        // A single season-pack hash acquired via an S01E01 request, but `provides` records the WHOLE
        // season — the churn fix: the group's owned_episodes must reflect every provided episode.
        let req = AcquireRequest {
            imdb_id: "tt2".into(),
            tmdb_id: 1396,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: None,
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "S".into(),
                year: None,
                media_type: MediaType::Show,
                external_id: Some("tmdb:1396".into()),
            },
        };
        store
            .put_owned(
                "pack".into(),
                TitleCopy {
                    request: req,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![(1, 1), (1, 2), (1, 3)],
                    quality: None,
                },
            )
            .await
            .unwrap();

        let groups = group_owned_by_tmdb(&store).await;
        let g = groups.get(&(MediaType::Show, 1396)).unwrap();
        let mut eps = g.owned_episodes.clone();
        eps.sort_unstable();
        assert_eq!(
            eps,
            vec![(1, 1), (1, 2), (1, 3)],
            "owned_episodes is the union of provides, not the request's single (s,e)"
        );
    }

    #[test]
    fn mirror_quality_records_every_video_file_including_unknown_and_over_ceiling() {
        let prefs = crate::config::AcquisitionConfig::default().prefs; // 1080p ceiling
        let info = |path: &str| crate::rd_client::TorrentInfo {
            hash: "h".into(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: path.into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let res_tier = |q: &crate::release::QualitySummary| (q.resolution, q.source_tier);
        // The quality of the one file of a torrent holding `path`.
        let quality = |path: &str| {
            let info = info(path);
            mirror_quality(&info, &info.files[0], &prefs)
        };
        // Untagged filename → recorded, unknown on both axes (unknown = lowest quality, so any known
        // cached release may replace it).
        let untagged = quality("The Matrix (1999).mkv");
        assert_eq!(res_tier(&untagged), (0, 0));
        assert!(crate::release::is_unknown_quality(&untagged, 1080));
        // Resolution tagged but no source → recorded with the known axis, still unknown.
        let partial = quality("Movie.1080p.mkv");
        assert_eq!(res_tier(&partial), (1080, 0));
        assert!(crate::release::is_unknown_quality(&partial, 1080));
        // Both resolution and source tagged → known.
        let q = quality("Movie.2020.1080p.BluRay.x264.mkv");
        assert!(q.cached);
        assert_eq!(q.resolution, 1080);
        assert!(q.source_tier > 0);
        assert!(!crate::release::is_unknown_quality(&q, 1080));
        // ABOVE the ceiling → its real resolution is recorded (it used to be dropped to `None`, which
        // would now read as unknown-lowest): never unknown, so only a gated corrective downgrade can
        // replace it — whatever its source tier.
        let over = quality("Movie.2020.2160p.WEB-DL.x265.mkv");
        assert_eq!(res_tier(&over), (2160, 3_000));
        let over_untagged = quality("Some.Show.S04E08.2160p.WEBMux.HDR.HEVC.mkv");
        assert_eq!(over_untagged.resolution, 2160);
        assert!(!crate::release::is_unknown_quality(&over, 1080));
        assert!(!crate::release::is_unknown_quality(&over_untagged, 1080));
        // A mirrored MKV/MP4 was never probed but is assumed fine (flagging every mirror copy would
        // churn the whole library through the upgrade pass) → not flagged.
        assert!(!q.unverified, "a mirrored .mkv is not flagged unverified");
        let mp4 = quality("Movie.2020.1080p.BluRay.x264.mp4");
        assert!(!mp4.unverified, "a mirrored .mp4 is not flagged unverified");
        // A container the probe can never read (`.avi`) IS flagged, so the upgrade pass replaces it
        // with a checked copy.
        let avi = quality("Movie.2020.1080p.BluRay.x264.avi");
        assert!(avi.unverified, "a mirrored .avi must be flagged unverified");
        // No video file at all → None (nothing to serve, nothing to compare).
        let no_video = crate::rd_client::TorrentInfo {
            hash: "h".into(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: "readme.txt".into(),
                bytes: 1,
                selected: 1,
            }],
            ..Default::default()
        };
        assert!(largest_file_quality(&no_video, &prefs).is_none());
    }

    /// The quality the backfill reads comes from the file the VFS actually serves: an UNSELECTED
    /// file (a Real-Debrid multi-version torrent where only the 1080p file is selected) is never the
    /// largest file, however large, and a torrent whose only video file is unselected has no
    /// quality.
    #[test]
    fn largest_file_quality_ignores_unselected_files() {
        let prefs = crate::config::AcquisitionConfig::default().prefs; // 1080p ceiling
        let file = |id: u32, path: &str, bytes: u64, selected: u32| crate::rd_client::TorrentFile {
            id,
            path: path.into(),
            bytes,
            selected,
        };
        let info = crate::rd_client::TorrentInfo {
            hash: "h".into(),
            files: vec![
                file(0, "Movie.2010.1080p.WEB-DL.mkv", 4_000_000_000, 1),
                file(1, "Movie.2010.2160p.REMUX.mkv", 60_000_000_000, 0),
            ],
            ..Default::default()
        };
        let q = largest_file_quality(&info, &prefs).expect("the selected file is recorded");
        assert_eq!(
            q.resolution, 1080,
            "the served file, not the larger unselected one"
        );
        let only_unselected = crate::rd_client::TorrentInfo {
            hash: "h".into(),
            files: vec![file(0, "Movie.2010.2160p.REMUX.mkv", 60_000_000_000, 0)],
            ..Default::default()
        };
        assert!(largest_file_quality(&only_unselected, &prefs).is_none());
    }

    /// Episode files are often untagged while the TORRENT name carries the quality ("Show (S02)
    /// (1080p) (WebDL)" holding "S02E01.mkv"). `mirror_quality` fills every axis the file name
    /// leaves untagged from the torrent name, so such a copy isn't ranked unknown-lowest — and a
    /// "2160p" torrent with untagged files keeps its over-ceiling resolution, so only the gated
    /// corrective downgrade can replace it. An axis the FILE name tags always wins.
    #[test]
    fn mirror_quality_fills_untagged_axes_from_the_torrent_name() {
        let prefs = crate::config::AcquisitionConfig::default().prefs; // 1080p ceiling
        let info = |torrent: &str, path: &str| crate::rd_client::TorrentInfo {
            hash: "h".into(),
            filename: torrent.into(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: path.into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let res_tier = |q: &crate::release::QualitySummary| (q.resolution, q.source_tier);
        let web = crate::release::Source::Web.tier_score();
        let bluray = crate::release::Source::BluRay.tier_score();
        let hdtv = crate::release::Source::Hdtv.tier_score();
        // The quality of the one file, `path`, of a torrent named `torrent`.
        let quality = |torrent: &str, path: &str| {
            let info = info(torrent, path);
            mirror_quality(&info, &info.files[0], &prefs)
        };

        let both = quality(
            "Example Show (2019) S02 (1080p NF WEB-DL x265)",
            "Example Show (2019) - S02E01.mkv",
        );
        assert_eq!(
            res_tier(&both),
            (1080, web),
            "both axes from the torrent name"
        );
        assert!(!crate::release::is_unknown_quality(&both, 1080));

        let tier_only = quality(
            "Another Show Temporada 3 [BluRay 1080p]",
            "AS.S03E01.1080p.mkv",
        );
        assert_eq!(
            res_tier(&tier_only),
            (1080, bluray),
            "the tier comes from the torrent"
        );

        let file_wins = quality(
            "Show S01 1080p BluRay x264",
            "Show.S01E01.720p.HDTV.x264.mkv",
        );
        assert_eq!(
            res_tier(&file_wins),
            (720, hdtv),
            "axes the file name tags are never overridden"
        );

        let over = quality("The Show S04 2160p WEB", "The Show - S04E01.mkv");
        assert_eq!(
            over.resolution, 2160,
            "an over-ceiling torrent name is honoured"
        );
        assert!(!crate::release::is_unknown_quality(&over, 1080));

        let neither = quality("The Show", "The Show - S01E01.mkv");
        assert_eq!(
            res_tier(&neither),
            (0, 0),
            "nothing tagged anywhere → unknown"
        );
        assert!(
            !neither.unverified,
            "the container still comes from the file"
        );
    }

    /// A settled film `tmdb_id` added directly, whose one file `path` is the film's copy and holds
    /// `quality`.
    fn film_added_directly(
        tmdb_id: u64,
        path: &str,
        quality: Option<crate::release::QualitySummary>,
    ) -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        added_directly(
            vec![film(tmdb_id, "Film", "2019")],
            vec![crate::torrents::FileRecord {
                quality,
                ..film_file(path, 2_000_000_000, tmdb_id)
            }],
        )
    }

    /// Before the parser read a resolution glued in by underscores (`_2160p_`), a mirror copy of
    /// `Movie_2019_2160p_UHD_BluRay_x265.mkv` was recorded at resolution 0 (unknown, the lowest) with
    /// its source tier read, and nothing re-derived a recorded quality: the upgrade engine would then
    /// replace a 2160p film with any cached 1080p release and delete it, with no
    /// `ALLOW_RESOLUTION_DOWNGRADE`. The backfill re-derives such a mirror record's quality when the
    /// file names now tag an axis it left at 0. An engine record (it holds its scraped release's
    /// quality) and a record whose names still tag nothing new are left alone. A record added
    /// directly that `observe` flagged `unverified` (its audio could not be checked) keeps the
    /// flag through the heal, so the upgrade pass still replaces it.
    #[tokio::test]
    async fn backfill_owned_quality_heals_a_mirror_quality_left_untagged_by_an_older_parser() {
        let store = Store::in_memory();
        let legacy = qs(0, 6_000, 1);
        let name = "Movie_2019_2160p_UHD_BluRay_x265.mkv";
        let unchecked = crate::release::QualitySummary {
            unverified: true,
            ..legacy.clone()
        };
        let mirror = film_added_directly(603, name, Some(legacy.clone()));
        let engine = crate::torrents::fixtures::fetched(
            &mirror.titles[0],
            mirror.titles.clone(),
            mirror.placed().unwrap().files,
        );
        for (hash, rec) in [
            ("mir", mirror.clone()),
            ("unchecked", film_added_directly(603, name, Some(unchecked))),
            ("eng", engine),
            (
                "bare",
                film_added_directly(603, "Some_Film.mkv", Some(qs(0, 0, 1))),
            ),
        ] {
            store.put_torrent(hash.into(), rec).await.unwrap();
        }
        let info = |hash: &str, path: &str| crate::rd_client::TorrentInfo {
            hash: hash.into(),
            filename: path.into(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: path.into(),
                bytes: 30_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let infos = [
            info("mir", name),
            info("unchecked", name),
            info("eng", name),
            info("bare", "Some_Film.mkv"),
        ];
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let records = store.all_torrents().await;
        let infos: Vec<&crate::rd_client::TorrentInfo> = infos.iter().collect();
        assert_eq!(
            backfill_owned_quality(&store, &prefs, &records, &infos).await,
            2
        );
        let unchecked = store
            .get_owned("unchecked".into())
            .await
            .unwrap()
            .quality
            .unwrap();
        assert_eq!(unchecked.resolution, 2160, "healed");
        assert!(
            unchecked.unverified,
            "an unverified flag observe set survives the heal"
        );
        let healed = store
            .get_owned("mir".into())
            .await
            .unwrap()
            .quality
            .unwrap();
        assert_eq!(healed.resolution, 2160);
        assert!(!crate::release::is_unknown_quality(&healed, 1080));
        let cached_1080 = qs(1080, 6_000, 1);
        assert_ne!(
            crate::release::is_target_improvement(&healed, &cached_1080, &prefs),
            crate::release::Improvement::Upgrade,
            "a 1080p release no longer reads as an ungated upgrade of the 2160p copy"
        );
        assert_eq!(
            store.get_owned("eng".into()).await.unwrap().quality,
            Some(legacy)
        );
        assert_eq!(
            store.get_owned("bare".into()).await.unwrap().quality,
            Some(qs(0, 0, 1))
        );
    }

    /// Existing `quality: None` records (account-mirror copies recorded before their quality was
    /// derived, or recorded `None` for being above the ceiling) get their quality re-derived from
    /// their copy's own file — so an over-ceiling copy is recognised as such instead of reading as
    /// unknown-lowest. Only `Verified` records with no quality are filled (the heal of an untagged
    /// mirror quality has its own test).
    #[tokio::test]
    async fn backfill_owned_quality_re_derives_missing_qualities_from_file_names() {
        let store = Store::in_memory();
        let known = qs(720, 3_000, 5);
        let (uhd, web) = ("Movie.2160p.BluRay.REMUX.mkv", "Movie.1080p.WEB-DL.mkv");
        for (h, path, quality, status) in [
            ("uhd", uhd, None, OwnedStatus::Verified),
            ("web", web, None, OwnedStatus::Verified),
            ("kept", uhd, Some(known.clone()), OwnedStatus::Verified),
            ("pending", web, None, OwnedStatus::Pending),
            ("nofile", web, None, OwnedStatus::Verified),
        ] {
            let rec = TorrentRecord {
                status,
                ..film_added_directly(1, path, quality)
            };
            store.put_torrent(h.into(), rec).await.unwrap();
        }
        let info = |hash: &str, path: &str| crate::rd_client::TorrentInfo {
            hash: hash.to_ascii_uppercase(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: path.into(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let infos = [
            info("uhd", uhd),
            info("web", web),
            info("kept", uhd),
            info("pending", web),
            // "nofile" has no listing entry → nothing known about it → left None.
        ];
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let records = store.all_torrents().await;
        let infos: Vec<&crate::rd_client::TorrentInfo> = infos.iter().collect();
        let n = backfill_owned_quality(&store, &prefs, &records, &infos).await;
        assert_eq!(n, 2);
        let q = |h: &str| {
            let store = store.clone();
            let h = h.to_string();
            async move { store.get_owned(h).await.unwrap().quality }
        };
        let uhd = q("uhd").await.expect("derived");
        assert_eq!((uhd.resolution, uhd.source_tier), (2160, 8_000));
        let web = q("web").await.expect("derived");
        assert_eq!((web.resolution, web.source_tier), (1080, 3_000));
        assert_eq!(
            q("kept").await,
            Some(known),
            "a fully tagged recorded quality is never replaced"
        );
        assert_eq!(
            q("pending").await,
            None,
            "a Pending record gets its quality from observe"
        );
        assert_eq!(q("nofile").await, None);
    }

    /// A listing of the torrent `hash` named `name` that holds `files`, each a path with its size,
    /// every one selected.
    fn listing_with(
        hash: &str,
        name: &str,
        files: &[(&str, u64)],
    ) -> crate::rd_client::TorrentInfo {
        crate::rd_client::TorrentInfo {
            hash: hash.into(),
            filename: name.into(),
            files: files
                .iter()
                .zip(0..)
                .map(|(&(path, bytes), id)| crate::rd_client::TorrentFile {
                    id,
                    path: path.into(),
                    bytes,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// The torrent listed as `info` as the scan shows it once `record` holds its files placed.
    fn shown_as_recorded(
        info: crate::rd_client::TorrentInfo,
        record: &TorrentRecord,
    ) -> ShownTorrent {
        ShownTorrent {
            placed: record.placed().expect("its files are read"),
            fallback: crate::identification::fallback_metadata(&info),
            info,
        }
    }

    /// The quality `rec`, whose files are read, holds for its file `path`.
    fn file_quality_of(rec: &TorrentRecord, path: &str) -> Option<crate::release::QualitySummary> {
        let Files::Read(files) = &rec.files else {
            panic!("its files stay read");
        };
        files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("it holds {path}"))
            .quality
            .clone()
    }

    /// The quality the record of `hash` holds for its file `path`.
    async fn file_quality(
        store: &Store,
        hash: &str,
        path: &str,
    ) -> Option<crate::release::QualitySummary> {
        let rec = store.get_torrent(hash.into()).await.expect("recorded");
        file_quality_of(&rec, path)
    }

    /// Rule 4: the backfill reads each copy of a torrent added directly from its own file, one file
    /// at a time. In a hand-added set, a film with no quality takes the quality its own file name
    /// gives, not that of the set's largest file, and a film whose quality left an axis untagged
    /// that its own file name tags is healed. Another film's quality, and a file beside a film,
    /// which is no copy, are left as they are.
    #[tokio::test]
    async fn a_copys_quality_is_healed_without_touching_the_other_films() {
        use crate::torrents::fixtures::{added_directly, beside, film, film_file};
        use crate::torrents::FileRecord;
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let quantum = "Bond/Quantum.of.Solace.2008.720p.WEB-DL.mkv";
        let skyfall = "Bond/Skyfall_2012_2160p_UHD_BluRay_x265.mkv";
        let dr_no = "Bond/Dr.No.1962.1080p.BluRay.x264.mkv";
        let extras = "Bond/Skyfall.Extras.1080p.BluRay.mkv";
        // Skyfall's quality as an older parser read it, and Dr. No's as `observe` recorded it,
        // which its file name does not repeat.
        let untagged = qs(0, 8_000, 1);
        let recorded = qs(720, 3_000, 7);
        let record = added_directly(
            vec![
                film(10764, "Quantum of Solace", "2008"),
                film(37724, "Skyfall", "2012"),
                film(646, "Dr. No", "1962"),
            ],
            vec![
                film_file(quantum, 2_000_000_000, 10764),
                FileRecord {
                    quality: Some(untagged.clone()),
                    ..film_file(skyfall, 60_000_000_000, 37724)
                },
                FileRecord {
                    quality: Some(recorded.clone()),
                    ..film_file(dr_no, 8_000_000_000, 646)
                },
                beside(extras, 1_000_000_000, MediaKind::Movie, 37724),
            ],
        );
        store
            .put_torrent("hset".into(), record.clone())
            .await
            .unwrap();
        let info = listing_with(
            "HSET",
            "Bond Collection",
            &[
                (quantum, 2_000_000_000),
                (skyfall, 60_000_000_000),
                (dr_no, 8_000_000_000),
                (extras, 1_000_000_000),
            ],
        );
        let own = |i: usize| mirror_quality(&info, &info.files[i], &prefs);

        mirror_pass(
            &store,
            &shown_as_recorded(info.clone(), &record),
            crate::now_unix_secs(),
        )
        .await;

        let filled = file_quality(&store, "hset", quantum)
            .await
            .expect("filled from its own file");
        assert_eq!(filled, own(0));
        assert_eq!(filled.resolution, 720, "not the set's largest file");
        let healed = file_quality(&store, "hset", skyfall).await.expect("healed");
        assert_eq!(healed, own(1));
        assert_eq!(healed.resolution, 2160);
        assert_eq!(
            file_quality(&store, "hset", dr_no).await,
            Some(recorded),
            "a quality that tags both axes is never read again"
        );
        assert_eq!(
            file_quality(&store, "hset", extras).await,
            None,
            "a file beside a film is no copy"
        );
    }

    /// Rule 2 and ruling 24: a torrent DMM fetched, the replacement of a copy added directly among
    /// them, holds the quality of the release it fetched, so the backfill never heals one of its
    /// copies from its file name: one with an untagged axis keeps it. A copy of it with no quality
    /// at all takes its own file's reading, as any copy with none does.
    #[tokio::test]
    async fn a_fetched_torrents_copies_are_never_healed_from_names() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        use crate::torrents::FileRecord;
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let quantum = "Bond/Quantum.of.Solace.2008.720p.WEB-DL.mkv";
        let skyfall = "Bond/Skyfall_2012_2160p_UHD_BluRay_x265.mkv";
        let untagged = qs(0, 8_000, 1);
        let quantum_title = film(10764, "Quantum of Solace", "2008");
        let record = fetched(
            &quantum_title,
            vec![quantum_title.clone(), film(37724, "Skyfall", "2012")],
            vec![
                film_file(quantum, 2_000_000_000, 10764),
                FileRecord {
                    quality: Some(untagged.clone()),
                    ..film_file(skyfall, 60_000_000_000, 37724)
                },
            ],
        );
        store
            .put_torrent("hfetched".into(), record.clone())
            .await
            .unwrap();
        let info = listing_with(
            "hfetched",
            "Bond Collection",
            &[(quantum, 2_000_000_000), (skyfall, 60_000_000_000)],
        );
        let own = mirror_quality(&info, &info.files[0], &prefs);

        mirror_pass(
            &store,
            &shown_as_recorded(info, &record),
            crate::now_unix_secs(),
        )
        .await;

        assert_eq!(
            file_quality(&store, "hfetched", quantum).await,
            Some(own),
            "a copy with no quality takes its own file's reading"
        );
        assert_eq!(
            file_quality(&store, "hfetched", skyfall).await,
            Some(untagged)
        );
    }

    /// Ruling 24: the step to version 10 places a fetched row's files with the row's quality, so a
    /// row with a null quality gives a fetched copy whose files are read and hold none. The
    /// backfill gives it its file's reading, so the upgrade engine does not take it for a copy of
    /// unknown quality.
    #[tokio::test]
    async fn a_fetched_read_copy_with_no_quality_takes_its_files_reading() {
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let path = "Skyfall.2012.2160p.UHD.BluRay.x265/Skyfall.2012.2160p.UHD.BluRay.x265.mkv";
        let info = listing_with(
            "hrow",
            "Skyfall.2012.2160p.UHD.BluRay.x265",
            &[(path, 60_000_000_000)],
        );
        let request = AcquireRequest {
            imdb_id: "tt1074638".into(),
            tmdb_id: 37724,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("en".into()),
            spoken_languages: None,
            metadata: MediaMetadata {
                title: "Skyfall".into(),
                year: Some("2012".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:37724".into()),
            },
        };
        let row = serde_json::json!({
            "request": request,
            "provenance": {"entries": [{"Watchlist": {}}]},
            "added_at": 1,
            "status": "Verified",
            "provides": [],
            "quality": null,
        });
        let record = crate::schema_v10::convert_owned(&row, false, Some(&info)).expect("a record");
        assert_eq!(record.origin, Origin::Fetched);
        assert_eq!(file_quality_of(&record, path), None);
        store
            .put_torrent("hrow".into(), record.clone())
            .await
            .unwrap();

        mirror_pass(
            &store,
            &shown_as_recorded(info.clone(), &record),
            crate::now_unix_secs(),
        )
        .await;

        let filled = file_quality(&store, "hrow", path)
            .await
            .expect("its file's reading");
        assert_eq!(filled, mirror_quality(&info, &info.files[0], &prefs));
        assert_eq!(filled.resolution, 2160);
    }

    /// Ruling 24: a fetched record whose files are unread and that has no quality, as the step
    /// carries a version 9 row with no stored file list and a null quality, takes the reading of
    /// its torrent's largest video file. Its untagged quality is never healed: only a torrent added
    /// directly is.
    #[tokio::test]
    async fn a_fetched_unread_record_with_no_quality_is_filled_from_its_largest_file() {
        use crate::torrents::fixtures::{fetched, film};
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let skyfall = film(37724, "Skyfall", "2012");
        let unread = |quality: Option<crate::release::QualitySummary>| TorrentRecord {
            files: Files::Unread {
                episodes: Vec::new(),
                quality,
            },
            ..fetched(&skyfall, vec![skyfall.clone()], vec![])
        };
        let untagged = qs(0, 8_000, 1);
        store
            .put_torrent("hnone".into(), unread(None))
            .await
            .unwrap();
        store
            .put_torrent("huntagged".into(), unread(Some(untagged.clone())))
            .await
            .unwrap();
        let files = [
            ("Skyfall_2012_2160p_UHD_BluRay_x265.mkv", 60_000_000_000),
            ("Skyfall.Extras.720p.mkv", 1_000_000_000),
        ];
        let none_info = listing_with("hnone", "Skyfall", &files);
        let untagged_info = listing_with("huntagged", "Skyfall", &files);
        let tmdb = TmdbClient::offline().await;
        let shown = [&none_info, &untagged_info].map(|info| ShownTorrent {
            info: info.clone(),
            placed: nothing_placed(),
            fallback: crate::identification::fallback_metadata(info),
        });

        record_mirror_owned(
            &store,
            &tmdb,
            &prefs,
            &shown,
            crate::now_unix_secs(),
            &|| false,
        )
        .await;

        let unread_quality = |rec: TorrentRecord| match rec.files {
            Files::Unread { quality, .. } => quality,
            Files::Read(_) => panic!("its files stay unread"),
        };
        let filled = unread_quality(store.get_torrent("hnone".into()).await.unwrap())
            .expect("filled from the largest file");
        assert_eq!(
            filled,
            mirror_quality(&none_info, &none_info.files[0], &prefs)
        );
        assert_eq!(filled.resolution, 2160);
        assert_eq!(
            unread_quality(store.get_torrent("huntagged".into()).await.unwrap()),
            Some(untagged),
            "a fetched quality is never healed"
        );
    }

    /// Ruling 15 in the backfill: each file of a show's copy is read from its own name. In a show
    /// added directly, an episode's file with no quality takes its reading, one whose quality an
    /// older parser left untagged is healed, and one whose quality tags both axes is left alone,
    /// as is a special beside the show while files of it sit on episodes. In a show none of whose
    /// files is on an episode, here one DMM fetched, the files beside it are its copy, and each
    /// with no quality takes its own reading.
    #[tokio::test]
    async fn each_file_of_a_show_copy_is_read_from_its_own_name() {
        use crate::torrents::fixtures::{added_directly, beside, episode_file, fetched, show};
        use crate::torrents::FileRecord;
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let (e01, e02, e03, special) = (
            "BB/Breaking.Bad.S01E01.720p.WEB-DL.mkv",
            "BB/Breaking_Bad_S01E02_2160p_UHD_BluRay.mkv",
            "BB/Breaking.Bad.S01E03.1080p.BluRay.mkv",
            "BB/Breaking.Bad.Special.1080p.BluRay.mkv",
        );
        let recorded = qs(480, 3_000, 2);
        let pack = added_directly(
            vec![show(1396, "Breaking Bad", "2008")],
            vec![
                episode_file(e01, 2_000_000_000, 1396, &[(1, 1)]),
                FileRecord {
                    quality: Some(qs(0, 8_000, 1)),
                    ..episode_file(e02, 9_000_000_000, 1396, &[(1, 2)])
                },
                FileRecord {
                    quality: Some(recorded.clone()),
                    ..episode_file(e03, 3_000_000_000, 1396, &[(1, 3)])
                },
                beside(special, 1_000_000_000, MediaKind::Series, 1396),
            ],
        );
        let (planet, mountains) = (
            "PE2/Planet.Earth.II.Islands.1080p.BluRay.mkv",
            "PE2/Planet.Earth.II.Mountains.2160p.WEB-DL.mkv",
        );
        let planet_earth = show(68595, "Planet Earth II", "2016");
        let documentary = fetched(
            &planet_earth,
            vec![planet_earth.clone()],
            vec![
                beside(planet, 3_000_000_000, MediaKind::Series, 68595),
                beside(mountains, 2_000_000_000, MediaKind::Series, 68595),
            ],
        );
        store
            .put_torrent("hpack".into(), pack.clone())
            .await
            .unwrap();
        store
            .put_torrent("hdoc".into(), documentary.clone())
            .await
            .unwrap();
        let pack_info = listing_with(
            "hpack",
            "Breaking Bad S01",
            &[
                (e01, 2_000_000_000),
                (e02, 9_000_000_000),
                (e03, 3_000_000_000),
                (special, 1_000_000_000),
            ],
        );
        let doc_info = listing_with(
            "hdoc",
            "Planet Earth II",
            &[(planet, 3_000_000_000), (mountains, 2_000_000_000)],
        );
        let records = store.all_torrents().await;

        backfill_owned_quality(&store, &prefs, &records, &[&pack_info, &doc_info]).await;

        let own = |info: &crate::rd_client::TorrentInfo, i: usize| {
            Some(mirror_quality(info, &info.files[i], &prefs))
        };
        assert_eq!(file_quality(&store, "hpack", e01).await, own(&pack_info, 0));
        let healed = file_quality(&store, "hpack", e02).await.expect("healed");
        assert_eq!(Some(healed.clone()), own(&pack_info, 1));
        assert_eq!(healed.resolution, 2160);
        assert_eq!(file_quality(&store, "hpack", e03).await, Some(recorded));
        assert_eq!(
            file_quality(&store, "hpack", special).await,
            None,
            "a special beside a show that has episode files is no copy"
        );
        for (i, path) in [planet, mountains].into_iter().enumerate() {
            assert_eq!(file_quality(&store, "hdoc", path).await, own(&doc_info, i));
        }
    }

    /// The scan loop's account-mirror pass runs the backfill over the identified torrents, so an
    /// already-mirrored `quality: None` record gets its quality (and the dedup pass that follows in
    /// the same tick sees it).
    #[tokio::test]
    async fn record_mirror_owned_backfills_an_existing_mirror_record_without_quality() {
        use crate::scraper::MediaKind;
        let store = Store::in_memory();
        store
            .put_owned("mir".into(), dedup_rec(MediaKind::Movie, 603, vec![], None))
            .await
            .unwrap();
        let data = vec![(
            crate::rd_client::TorrentInfo {
                hash: "MIR".into(),
                files: vec![crate::rd_client::TorrentFile {
                    id: 0,
                    path: "The.Matrix.1999.2160p.UHD.BluRay.REMUX.mkv".into(),
                    bytes: 60_000_000_000,
                    selected: 1,
                }],
                ..Default::default()
            },
            MediaMetadata {
                title: "The Matrix".into(),
                year: Some("1999".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:603".into()),
            },
        )];
        let tmdb = TmdbClient::offline().await; // never called: the hash is already owned
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(&store, &tmdb, &prefs, &data, crate::now_unix_secs()).await;
        let q = store
            .get_owned("mir".into())
            .await
            .unwrap()
            .quality
            .expect("backfilled");
        assert_eq!(q.resolution, 2160);
        assert!(!crate::release::is_unknown_quality(&q, 1080));
    }

    /// The same for a mirror record whose files are read: its film's copy, which has no quality,
    /// gets its file's reading in the mirror pass.
    #[tokio::test]
    async fn record_mirror_owned_backfills_a_read_mirror_record_without_quality() {
        let store = Store::in_memory();
        let path = "The.Matrix.1999.2160p.UHD.BluRay.REMUX.mkv";
        let record = film_added_directly(603, path, None);
        store
            .put_torrent("mir".into(), record.clone())
            .await
            .unwrap();
        let info = listing_with("MIR", "", &[(path, 60_000_000_000)]);
        mirror_pass(
            &store,
            &shown_as_recorded(info, &record),
            crate::now_unix_secs(),
        )
        .await;
        let q = store
            .get_owned("mir".into())
            .await
            .unwrap()
            .quality
            .expect("backfilled");
        assert_eq!(q.resolution, 2160);
        assert!(!crate::release::is_unknown_quality(&q, 1080));
    }

    /// A listed torrent whose cached info lists no video file (a lapsed TorBox entry, or one first
    /// seen with `files: null`) is never mirrored: nothing can be played from it, yet its record
    /// counted its title as owned and available, so a listed movie was never re-acquired and every
    /// episode of a listed show was answered with it. Such a record an earlier build wrote, which
    /// the step to version 10 carried over with its files unread, is dropped; an engine record of a
    /// fileless torrent, a mirror record holding anything, and one whose files are read, which a
    /// list that comes back empty leaves as it is (rule 16), are left alone.
    #[tokio::test]
    async fn record_mirror_owned_never_records_a_torrent_with_no_video_file() {
        use crate::torrents::fixtures::{added_directly, fetched, film};
        let store = Store::in_memory();
        let unread =
            |rec: TorrentRecord, quality: Option<crate::release::QualitySummary>| TorrentRecord {
                files: Files::Unread {
                    episodes: Vec::new(),
                    quality,
                },
                ..rec
            };
        // An earlier build's mirror record of a fileless torrent.
        let old = added_directly(vec![film(604, "T", "2004")], vec![]);
        store
            .put_torrent("old".into(), unread(old, None))
            .await
            .unwrap();
        // An engine record, a mirror record with a quality, and a mirror record whose files are
        // read, of fileless torrents.
        let title = film(605, "T", "2005");
        let eng = fetched(&title, vec![title.clone()], vec![]);
        store
            .put_torrent("eng".into(), unread(eng, None))
            .await
            .unwrap();
        let known = added_directly(vec![film(606, "T", "2006")], vec![]);
        store
            .put_torrent("known".into(), unread(known, Some(qs(1080, 3_000, 10))))
            .await
            .unwrap();
        store
            .put_torrent("read".into(), film_added_directly(607, "T.mkv", None))
            .await
            .unwrap();
        let fileless = |hash: &str, tmdb: u64, media_type: MediaType| {
            (
                crate::rd_client::TorrentInfo {
                    id: format!("t{hash}"),
                    hash: hash.into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                MediaMetadata {
                    title: "T".into(),
                    year: None,
                    media_type,
                    external_id: Some(format!("tmdb:{tmdb}")),
                },
            )
        };
        let data = vec![
            fileless("film", 603, MediaType::Movie),
            fileless("pack", 1396, MediaType::Show),
            fileless("old", 604, MediaType::Movie),
            fileless("eng", 605, MediaType::Movie),
            fileless("known", 606, MediaType::Movie),
            fileless("read", 607, MediaType::Movie),
        ];
        let tmdb = TmdbClient::offline().await;
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(&store, &tmdb, &prefs, &data, crate::now_unix_secs()).await;
        for h in ["film", "pack", "old"] {
            assert!(
                store.get_owned(h.into()).await.is_none(),
                "{h} has no record"
            );
        }
        for h in ["eng", "known", "read"] {
            assert!(store.get_owned(h.into()).await.is_some(), "{h} is kept");
        }
        // So a listed film whose only copy in the listing is that torrent is acquired.
        super::test_support::list(
            &store,
            "alice",
            MediaType::Movie,
            603,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let listing = vec![Torrent {
            id: "tfilm".into(),
            hash: "film".into(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        let ops = plan_reconcile_ops(&store, &listing, 2, 604_800)
            .await
            .unwrap();
        assert!(
            ops.iter()
                .any(|o| matches!(o, ReconcileOp::Acquire { tmdb_id: 603, .. })),
            "the listed film is acquired"
        );
    }

    #[test]
    fn season_aired_filters_sorts_and_dedups() {
        // Pure helper feeding the consolidation/prune gate (`season_aired.iter().all(...)`): it must
        // return only the season's episodes, sorted and de-duplicated, and empty for an absent season.
        let aired = vec![(1, 3), (2, 1), (1, 1), (1, 3), (1, 2), (3, 5)];
        assert_eq!(
            season_aired(&aired, 1),
            vec![1, 2, 3],
            "season 1 episodes, sorted + deduped"
        );
        assert_eq!(season_aired(&aired, 2), vec![1]);
        assert!(
            season_aired(&aired, 9).is_empty(),
            "an absent season yields no episodes"
        );
        assert!(season_aired(&[], 1).is_empty(), "empty input yields empty");
    }

    /// The scan loop's per-tick TMDB circuit breaker (rule 15): once one placing finds TMDB
    /// unreachable, no later placing of the tick that would search asks it again (each attempt
    /// costs the whole retry budget); each comes back unplaced, to be placed again later. A fetched
    /// torrent's checked file needs no search (rule 13), so it is still placed.
    #[tokio::test]
    async fn placing_stops_asking_tmdb_once_it_is_down() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // Every TMDB request fails (an unrouted path is a 404, answered at once).
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let info = |id: &str, name: &str| crate::rd_client::TorrentInfo {
            id: id.into(),
            hash: format!("h{id}"),
            filename: name.into(),
            status: "downloaded".into(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: format!("{name}.mkv"),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let fourth = AcquireRequest {
            imdb_id: "tt0000004".into(),
            tmdb_id: 4,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: None,
            spoken_languages: None,
            metadata: MediaMetadata {
                title: "Fourth Film".into(),
                year: Some("2016".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:4".into()),
            },
        };
        let down = AtomicBool::new(false);
        let nothing = nothing_placed();

        let first = info("t1", "First.Film.2010.1080p");
        let placing =
            crate::placing::place_torrent(&first, None, &nothing, &[], &tmdb, &down).await;
        assert_eq!(placing, Placing::TmdbUnavailable);
        assert!(down.load(Ordering::Relaxed), "the breaker trips");
        let asked = server.requests().len();
        assert!(asked > 0, "the first torrent did ask TMDB");

        let second = info("t2", "Second.Film.2012.1080p");
        let placing =
            crate::placing::place_torrent(&second, None, &nothing, &[], &tmdb, &down).await;
        assert_eq!(
            placing,
            Placing::TmdbUnavailable,
            "unplaced, so it is placed again later"
        );

        let fetched = info("t4", "Fourth.Film.2016.1080p");
        let Placing::Done(placed) =
            crate::placing::place_torrent(&fetched, Some(&fourth), &nothing, &[], &tmdb, &down)
                .await
        else {
            panic!("a fetched torrent's checked file needs no TMDB");
        };
        assert_eq!(
            placed
                .files
                .iter()
                .map(|f| &f.placement)
                .collect::<Vec<_>>(),
            [&crate::torrents::Placement::Film { tmdb_id: 4 }]
        );

        assert_eq!(
            server.requests().len(),
            asked,
            "no TMDB request after the breaker tripped"
        );
    }

    /// While TMDB is down a new torrent is shown with nothing placed, under the title a TMDB
    /// no-match would give it (`identification::fallback_metadata`), so its folder isn't renamed
    /// once TMDB answers: a torrent named after its season folder is shown as the show its files
    /// name. A torrent with a record is shown under the record's title.
    #[tokio::test]
    async fn a_torrent_tmdb_could_not_be_asked_about_shows_its_no_match_title() {
        use std::sync::atomic::AtomicBool;
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let info = crate::rd_client::TorrentInfo {
            id: "t1".into(),
            hash: "h1".into(),
            filename: "Season 1".into(),
            status: "downloaded".into(),
            files: vec![
                crate::rd_client::TorrentFile {
                    id: 0,
                    path: "Season 1/Some.Show.S01E01.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                },
                crate::rd_client::TorrentFile {
                    id: 1,
                    path: "Season 1/Some.Show.S01E02.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                },
            ],
            ..Default::default()
        };
        let down = AtomicBool::new(true); // TMDB already found down this tick
        let placing =
            crate::placing::place_torrent(&info, None, &nothing_placed(), &[], &tmdb, &down).await;
        assert_eq!(placing, Placing::TmdbUnavailable);
        assert!(server.requests().is_empty(), "TMDB was not asked");
        let shown = fallback_of(&info, None);
        assert_eq!(shown, crate::identification::fallback_metadata(&info));
        assert_eq!(shown.title, "Some Show");

        let show = crate::torrents::fixtures::show(1396, "Breaking Bad", "2008");
        let recorded = crate::torrents::fixtures::added_directly(vec![show.clone()], vec![]);
        assert_eq!(fallback_of(&info, Some(&recorded)), show.metadata());
    }

    fn mirror_test_store() -> Store {
        Store::in_memory()
    }

    /// A present, identified movie torrent of `tmdb_id` for the account-mirror tests.
    fn mirror_movie(hash: &str, tmdb_id: u64) -> (crate::rd_client::TorrentInfo, MediaMetadata) {
        (
            crate::rd_client::TorrentInfo {
                hash: hash.into(),
                files: vec![crate::rd_client::TorrentFile {
                    id: 0,
                    path: "Film (1999).mkv".into(),
                    bytes: 100,
                    selected: 1,
                }],
                ..Default::default()
            },
            MediaMetadata {
                title: "Film".into(),
                year: Some("1999".into()),
                media_type: MediaType::Movie,
                external_id: Some(format!("tmdb:{tmdb_id}")),
            },
        )
    }

    /// A present, identified one-episode torrent of show `tmdb_id` for the account-mirror tests.
    fn mirror_show(hash: &str, tmdb_id: u64) -> (crate::rd_client::TorrentInfo, MediaMetadata) {
        let (mut info, mut meta) = mirror_movie(hash, tmdb_id);
        info.files[0].path = "Some.Show.S01E01.mkv".into();
        meta.media_type = MediaType::Show;
        (info, meta)
    }

    /// The mirror reports each title that one of its new records brought into the library, once
    /// however many new copies it has. A new copy of a title already owned is recorded but not
    /// reported, and a show is new even while a movie with its id is owned.
    #[tokio::test]
    async fn the_mirror_reports_a_title_once_however_many_new_copies_it_has() {
        let tmdb = TmdbClient::offline().await;
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let owned = [mirror_movie("old3", 3), mirror_movie("m2", 2)];
        assert_eq!(
            mirror_pass_new_titles(&store, &tmdb, &prefs, &owned, crate::now_unix_secs()).await,
            vec![(MediaType::Movie, 3), (MediaType::Movie, 2)]
        );

        let current = vec![
            mirror_movie("a1", 1),
            mirror_movie("b1", 1),
            mirror_show("s2", 2),
            mirror_movie("new3", 3),
            mirror_movie("old3", 3),
        ];
        let new =
            mirror_pass_new_titles(&store, &tmdb, &prefs, &current, crate::now_unix_secs()).await;

        assert_eq!(new, vec![(MediaType::Movie, 1), (MediaType::Show, 2)]);
        for hash in ["a1", "b1", "s2", "new3"] {
            assert!(store.get_owned(hash.into()).await.is_some(), "{hash}");
        }
    }

    /// The mirror does not adopt a hash removed at or after the time its listing was fetched: that
    /// listing may predate the delete. Nor does it adopt one from a listing fetched within the
    /// provider's listing lag after the removal (`upgrade::STAGING_LISTING_LAG_SECS`, 600 s), which
    /// may still show the deleted torrent. A listing fetched after that window adopts the hash.
    #[tokio::test]
    async fn the_mirror_does_not_adopt_a_hash_removed_since_its_listing_was_fetched() {
        let tmdb = TmdbClient::offline().await;
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        for (listing_at, adopted) in [
            (499, false),
            (500, false),
            (501, false),
            (530, false),
            (1_100, false),
            (1_101, true),
        ] {
            let store = mirror_test_store();
            store
                .mark_hashes_removed(vec!["AAA".into()], 500)
                .await
                .unwrap();
            let new = mirror_pass_new_titles(
                &store,
                &tmdb,
                &prefs,
                &[mirror_movie("aaa", 1)],
                listing_at,
            )
            .await;
            assert_eq!(
                store.get_owned("aaa".into()).await.is_some(),
                adopted,
                "{listing_at}"
            );
            assert_eq!(new.is_empty(), !adopted, "{listing_at}");
        }
    }

    /// Rule 30: the account mirror does not read the turned-away releases. A release turned away
    /// for everything that someone adds at the debrid service, with no record, is recorded as
    /// added directly.
    #[tokio::test]
    async fn the_mirror_takes_in_a_turned_away_release() {
        let tmdb = TmdbClient::offline().await;
        let store = mirror_test_store();
        store
            .turn_away(vec![crate::turned_away::fixtures::row(
                "aaa",
                crate::turned_away::Scope::Everything,
                vec![],
                1,
            )])
            .await
            .unwrap();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(
            &store,
            &tmdb,
            &prefs,
            &[mirror_movie("aaa", 1)],
            crate::now_unix_secs(),
        )
        .await;
        let rec = store.get_torrent("aaa".into()).await.expect("taken in");
        assert_eq!(rec.origin, crate::torrents::Origin::AddedDirectly);
    }

    /// A TRANSIENT TMDB failure (here a 503 on every attempt) stops the pass asking TMDB (one retry
    /// budget per pass, however many new titles a TMDB outage meets) without poisoning the
    /// per-title IMDB cache: the next pass asks again. Every record is written with an empty id for
    /// the backfill to fill later.
    #[tokio::test]
    async fn record_mirror_owned_does_not_cache_a_transient_imdb_failure() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![(
            "/movie/603/external_ids?api_key=k",
            // `Retry-After: 0` keeps the 10 retries instant.
            Reply::status(503).header("Retry-After", "0"),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let current = vec![
            mirror_movie("aaa", 603),
            mirror_movie("bbb", 603),
            mirror_movie("ccc", 604),
        ];

        mirror_pass_new_titles(&store, &tmdb, &prefs, &current, crate::now_unix_secs()).await;

        assert_eq!(
            server.hits("/movie/603/external_ids"),
            10,
            "one retry budget per pass: TMDB is not asked again once it failed transiently"
        );
        assert_eq!(server.hits("/movie/604/external_ids"), 0);
        for h in ["aaa", "bbb", "ccc"] {
            let rec = store.get_owned(h.into()).await.expect("recorded anyway");
            assert_eq!(rec.request.imdb_id, "");
        }

        // The failure was not cached: the next pass asks again (and fills a newly mirrored copy).
        let current = vec![mirror_movie("ddd", 603)];
        mirror_pass_new_titles(&store, &tmdb, &prefs, &current, crate::now_unix_secs()).await;
        assert_eq!(server.hits("/movie/603/external_ids"), 20);
    }

    /// A2-M1 of the final review: the mirror asks the tick's stop before each TMDB lookup. Once a
    /// switch to another account waits, it asks TMDB nothing more and records nothing more, and
    /// says it stopped; the next pass adopts the rest.
    #[tokio::test]
    async fn the_mirror_stops_before_its_next_lookup_once_a_switch_waits() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/movie/603/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000603"}"#),
            ),
            (
                "/movie/604/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000604"}"#),
            ),
            (
                "/movie/605/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000605"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let current = super::test_support::shown_as_identified(vec![
            mirror_movie("aaa", 603),
            mirror_movie("bbb", 604),
            mirror_movie("ccc", 605),
        ]);

        let waits = || server.hits("/movie/603/external_ids") > 0;
        let pass = super::record_mirror_owned(
            &store,
            &tmdb,
            &prefs,
            &current,
            crate::now_unix_secs(),
            &waits,
        )
        .await;

        assert!(pass.stopped);
        assert_eq!(pass.new_titles, [(MediaType::Movie, 603)]);
        assert_eq!(server.hits("/movie/604/external_ids"), 0);
        assert_eq!(server.hits("/movie/605/external_ids"), 0);
        assert!(store.get_owned("aaa".into()).await.is_some());
        assert!(store.get_owned("bbb".into()).await.is_none());

        let pass = super::record_mirror_owned(
            &store,
            &tmdb,
            &prefs,
            &current,
            crate::now_unix_secs(),
            &|| false,
        )
        .await;
        assert!(!pass.stopped);
        assert_eq!(
            pass.new_titles,
            [(MediaType::Movie, 604), (MediaType::Movie, 605)]
        );
    }

    /// A permanent TMDB answer (a 404 for one title) is no outage: the next title is still looked up.
    #[tokio::test]
    async fn a_permanent_imdb_lookup_failure_does_not_stop_the_mirror_asking_tmdb() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![(
            "/movie/606/external_ids?api_key=k",
            Reply::json(r#"{"imdb_id":"tt0000606"}"#),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let current = vec![mirror_movie("aaa", 605), mirror_movie("bbb", 606)];
        mirror_pass_new_titles(&store, &tmdb, &prefs, &current, crate::now_unix_secs()).await;
        assert_eq!(
            store.get_owned("aaa".into()).await.unwrap().request.imdb_id,
            ""
        );
        assert_eq!(
            store.get_owned("bbb".into()).await.unwrap().request.imdb_id,
            "tt0000606"
        );
    }

    /// A DEFINITIVE answer — an id, or a confirmed "no IMDB id" — is looked up once per title per
    /// pass and reused for every torrent of that title.
    #[tokio::test]
    async fn record_mirror_owned_reuses_a_definitive_imdb_answer() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/movie/603/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0133093"}"#),
            ),
            (
                "/movie/604/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":null}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let current = vec![
            mirror_movie("aaa", 603),
            mirror_movie("bbb", 603),
            mirror_movie("ccc", 604),
            mirror_movie("ddd", 604),
        ];

        mirror_pass_new_titles(&store, &tmdb, &prefs, &current, crate::now_unix_secs()).await;

        assert_eq!(server.hits("/movie/603/external_ids"), 1);
        assert_eq!(server.hits("/movie/604/external_ids"), 1);
        for (h, want) in [
            ("aaa", "tt0133093"),
            ("bbb", "tt0133093"),
            ("ccc", ""),
            ("ddd", ""),
        ] {
            assert_eq!(
                store.get_owned(h.into()).await.unwrap().request.imdb_id,
                want
            );
        }
    }

    /// A film `tmdb_id` added directly, its file read, whose IMDB id is `imdb` (empty: unknown).
    fn imdb_backfill_record(tmdb_id: u64, imdb: &str, status: OwnedStatus) -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        TorrentRecord {
            status,
            ..added_directly(
                vec![HeldTitle {
                    imdb_id: imdb.into(),
                    ..film(tmdb_id, "Film", "1999")
                }],
                vec![film_file("Film (1999).mkv", 100, tmdb_id)],
            )
        }
    }

    /// The daily backfill fills the empty IMDB id of a present `Verified` record (one lookup per
    /// title), leaves a recorded id alone, looks up no title that only an absent hash or a
    /// `Pending` record holds, skips a title TMDB definitively doesn't know (a 4xx) and carries on
    /// past it.
    #[tokio::test]
    async fn backfill_missing_imdb_ids_fills_present_verified_records() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/movie/603/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0133093"}"#),
            ),
            (
                "/movie/604/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000604"}"#),
            ),
            (
                "/movie/605/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000605"}"#),
            ),
        ])
        .await; // tmdb 700 has no route: a 404, i.e. permanent
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        for (h, tmdb_id, imdb, status) in [
            ("a404", 700, "", OwnedStatus::Verified),
            ("bmirror", 603, "", OwnedStatus::Verified),
            ("cmirror", 603, "", OwnedStatus::Verified),
            ("dabsent", 604, "", OwnedStatus::Verified),
            ("epending", 605, "", OwnedStatus::Pending),
            ("fknown", 603, "tt5", OwnedStatus::Verified),
        ] {
            store
                .put_torrent(h.into(), imdb_backfill_record(tmdb_id, imdb, status))
                .await
                .unwrap();
        }
        let present: std::collections::HashSet<String> =
            ["a404", "bmirror", "cmirror", "epending", "fknown"]
                .into_iter()
                .map(String::from)
                .collect();

        assert_eq!(
            backfill_missing_imdb_ids(&store, &tmdb, &present, || false).await,
            2
        );

        assert_eq!(
            server.hits("/movie/603/external_ids"),
            1,
            "one lookup per title"
        );
        assert_eq!(server.hits("/movie/604/external_ids"), 0);
        assert_eq!(server.hits("/movie/605/external_ids"), 0);
        let imdb = |h: &str| {
            let store = store.clone();
            let h = h.to_string();
            async move { store.get_owned(h).await.unwrap().request.imdb_id }
        };
        assert_eq!(imdb("bmirror").await, "tt0133093");
        assert_eq!(imdb("cmirror").await, "tt0133093");
        assert_eq!(imdb("a404").await, "", "TMDB doesn't know it");
        assert_eq!(
            imdb("dabsent").await,
            "",
            "absent: not this pass's business"
        );
        assert_eq!(imdb("epending").await, "", "observe owns a Pending record");
        assert_eq!(
            imdb("fknown").await,
            "tt5",
            "a recorded id is never overwritten"
        );
    }

    /// A TRANSIENT failure (an outage) stops the pass, so one outage costs one retry budget a day
    /// rather than one per record; everything is retried on the next daily tick.
    #[tokio::test]
    async fn backfill_missing_imdb_ids_stops_at_a_transient_failure() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/movie/800/external_ids?api_key=k",
                Reply::status(503).header("Retry-After", "0"),
            ),
            (
                "/movie/603/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0133093"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        store
            .put_torrent(
                "aoutage".into(),
                imdb_backfill_record(800, "", OwnedStatus::Verified),
            )
            .await
            .unwrap();
        store
            .put_torrent(
                "blater".into(),
                imdb_backfill_record(603, "", OwnedStatus::Verified),
            )
            .await
            .unwrap();
        let present: std::collections::HashSet<String> = ["aoutage", "blater"]
            .into_iter()
            .map(String::from)
            .collect();

        assert_eq!(
            backfill_missing_imdb_ids(&store, &tmdb, &present, || false).await,
            0
        );
        assert_eq!(
            server.hits("/movie/603/external_ids"),
            0,
            "the pass stopped"
        );
        assert_eq!(
            store
                .get_owned("blater".into())
                .await
                .unwrap()
                .request
                .imdb_id,
            ""
        );
    }

    /// Finding 6 of the account move's review: the backfill checks `stop` before each title's
    /// lookup, so a waiting switch ends it at its next title. Here `stop` holds once the first
    /// lookup has been asked: the second title is not looked up and keeps its empty id.
    #[tokio::test]
    async fn backfill_missing_imdb_ids_stops_at_its_next_title_when_told_to() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/movie/603/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0133093"}"#),
            ),
            (
                "/movie/604/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0234215"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        for (hash, tmdb_id) in [("afirst", 603), ("bsecond", 604)] {
            store
                .put_torrent(
                    hash.into(),
                    imdb_backfill_record(tmdb_id, "", OwnedStatus::Verified),
                )
                .await
                .unwrap();
        }
        let present: std::collections::HashSet<String> = ["afirst", "bsecond"]
            .into_iter()
            .map(String::from)
            .collect();

        let stop = || !server.requests().is_empty();
        assert_eq!(
            backfill_missing_imdb_ids(&store, &tmdb, &present, &stop).await,
            1
        );
        assert_eq!(server.requests().len(), 1, "one title looked up");
        assert_eq!(
            store
                .get_owned("bsecond".into())
                .await
                .unwrap()
                .request
                .imdb_id,
            ""
        );
    }

    /// The daily backfill fills the empty IMDB id of every title a set holds, not only its first,
    /// with one lookup per title: an id it finds goes to every torrent that holds the title. A
    /// title whose id is known is not looked up.
    #[tokio::test]
    async fn a_missing_imdb_id_is_filled_for_each_title_of_a_set() {
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let server = spawn(vec![
            (
                "/movie/37724/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt1074638"}"#),
            ),
            (
                "/movie/10764/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0830515"}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        let unknown = |tmdb_id: u64, title: &str, year: &str| HeldTitle {
            imdb_id: String::new(),
            ..film(tmdb_id, title, year)
        };
        let set = added_directly(
            vec![
                unknown(37724, "Skyfall", "2012"),
                unknown(10764, "Quantum of Solace", "2008"),
                film(646, "Dr. No", "1962"),
            ],
            vec![
                film_file("Bond/Skyfall.mkv", 9_000_000_000, 37724),
                film_file("Bond/Quantum.of.Solace.mkv", 7_000_000_000, 10764),
                film_file("Bond/Dr.No.mkv", 5_000_000_000, 646),
            ],
        );
        let single = added_directly(
            vec![unknown(10764, "Quantum of Solace", "2008")],
            vec![film_file("Quantum.of.Solace.mkv", 7_000_000_000, 10764)],
        );
        store.put_torrent("hset".into(), set).await.unwrap();
        store.put_torrent("hsingle".into(), single).await.unwrap();
        let present: std::collections::HashSet<String> =
            ["hset".to_string(), "hsingle".to_string()].into();

        assert_eq!(
            backfill_missing_imdb_ids(&store, &tmdb, &present, || false).await,
            3,
            "two titles of the set, and the single copy"
        );

        assert_eq!(server.hits("/movie/37724/external_ids"), 1);
        assert_eq!(server.hits("/movie/10764/external_ids"), 1);
        assert_eq!(server.hits("/movie/646/external_ids"), 0);
        let imdb_ids = |rec: TorrentRecord| -> Vec<(u64, String)> {
            rec.titles
                .into_iter()
                .map(|t| (t.tmdb_id, t.imdb_id))
                .collect()
        };
        assert_eq!(
            imdb_ids(store.get_torrent("hset".into()).await.unwrap()),
            [
                (37724, "tt1074638".to_string()),
                (10764, "tt0830515".to_string()),
                (646, "tt0000646".to_string()),
            ]
        );
        assert_eq!(
            imdb_ids(store.get_torrent("hsingle".into()).await.unwrap()),
            [(10764, "tt0830515".to_string())]
        );
    }

    /// An IMDB id the daily backfill finds goes to every record that holds the title with an empty
    /// one. A record whose torrent has left the listing, a `Pending` one and one that is only
    /// shown get it too, though none of them has the title looked up.
    #[tokio::test]
    async fn an_imdb_id_found_goes_to_every_record_that_holds_the_title() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![(
            "/movie/603/external_ids?api_key=k",
            Reply::json(r#"{"imdb_id":"tt0133093"}"#),
        )])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = mirror_test_store();
        let shown_only = TorrentRecord {
            shown_only: true,
            ..imdb_backfill_record(603, "", OwnedStatus::Verified)
        };
        for (hash, rec) in [
            (
                "alisted",
                imdb_backfill_record(603, "", OwnedStatus::Verified),
            ),
            (
                "babsent",
                imdb_backfill_record(603, "", OwnedStatus::Verified),
            ),
            (
                "cpending",
                imdb_backfill_record(603, "", OwnedStatus::Pending),
            ),
            ("dshown", shown_only),
        ] {
            store.put_torrent(hash.into(), rec).await.unwrap();
        }
        let present: std::collections::HashSet<String> = ["alisted", "cpending", "dshown"]
            .into_iter()
            .map(String::from)
            .collect();

        assert_eq!(
            backfill_missing_imdb_ids(&store, &tmdb, &present, || false).await,
            4
        );

        assert_eq!(server.hits("/movie/603/external_ids"), 1);
        for hash in ["alisted", "babsent", "cpending", "dshown"] {
            let rec = store.get_torrent(hash.into()).await.unwrap();
            assert_eq!(rec.titles[0].imdb_id, "tt0133093", "{hash}");
        }
    }

    #[tokio::test]
    async fn record_mirror_owned_adds_owned_records_and_preserves_engine() {
        use crate::scraper::MediaKind;
        use crate::store::{AcquireRequest, OwnedStatus, Store};
        use crate::torrents::TitleCopy;
        use crate::vfs::{MediaMetadata, MediaType};
        let store = Store::in_memory();
        // Offline TMDB (404) → external_imdb_id fails → empty imdb (record still written, just not
        // upgradeable until `backfill_missing_imdb_ids` fills it).
        let tmdb = TmdbClient::offline().await;

        // An engine-owned hash already tracked — the mirror pass must NOT clobber it.
        store
            .put_owned(
                "eng".into(),
                TitleCopy {
                    request: AcquireRequest {
                        imdb_id: "tt1".into(),
                        tmdb_id: 27205,
                        kind: MediaKind::Movie,
                        season: None,
                        episode: None,
                        original_language: None,
                        spoken_languages: Some(vec![]),
                        metadata: MediaMetadata {
                            title: "Inception".into(),
                            year: Some("2010".into()),
                            media_type: MediaType::Movie,
                            external_id: Some("tmdb:27205".into()),
                        },
                    },
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();

        let file = |id: u32, path: &str| crate::rd_client::TorrentFile {
            id,
            path: path.into(),
            bytes: 100,
            selected: 1,
        };
        let movie = (
            crate::rd_client::TorrentInfo {
                hash: "MOVIEHASH".into(),
                files: vec![file(0, "The Matrix (1999).mkv")],
                ..Default::default()
            },
            MediaMetadata {
                title: "The Matrix".into(),
                year: Some("1999".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:603".into()),
            },
        );
        let pack = (
            crate::rd_client::TorrentInfo {
                hash: "PACKHASH".into(),
                files: vec![
                    file(0, "Show - S01E01.mkv"),
                    file(1, "Show - S01E02.mkv"),
                    file(2, "Menu Art.mkv"), // no SxxExx → skipped from provides
                ],
                ..Default::default()
            },
            MediaMetadata {
                title: "Show".into(),
                year: None,
                media_type: MediaType::Show,
                external_id: Some("tmdb:1396".into()),
            },
        );
        // The engine hash re-appears in the listing (upper-cased) — must stay as the engine left it.
        let eng = (
            crate::rd_client::TorrentInfo {
                hash: "ENG".into(),
                ..Default::default()
            },
            MediaMetadata {
                title: "Inception".into(),
                year: Some("2010".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:27205".into()),
            },
        );

        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(
            &store,
            &tmdb,
            &prefs,
            &[movie, pack, eng],
            crate::now_unix_secs(),
        )
        .await;

        let m = store
            .get_owned("moviehash".into())
            .await
            .expect("movie recorded");
        // Added directly: owned and upgradeable.
        assert_eq!(m.origin, Origin::AddedDirectly);
        assert_eq!(m.status, OwnedStatus::Verified);
        assert_eq!(m.request.tmdb_id, 603);
        assert!(m.provides.is_empty(), "a movie provides no episodes");

        let p = store
            .get_owned("packhash".into())
            .await
            .expect("pack recorded");
        assert_eq!(p.origin, Origin::AddedDirectly);
        let mut eps = p.provides.clone();
        eps.sort_unstable();
        assert_eq!(
            eps,
            vec![(1, 1), (1, 2)],
            "pack provides = SE-parsed episode files (Menu Art skipped)"
        );

        // Engine record untouched (still Watchlist, never overwritten).
        let e = store.get_owned("eng".into()).await.expect("engine present");
        assert_eq!(e.origin, Origin::Fetched);
    }

    #[tokio::test]
    async fn record_mirror_owned_skips_blacklisted_hashes() {
        use crate::store::Store;
        use crate::vfs::{MediaMetadata, MediaType};
        let store = Store::in_memory();
        let tmdb = TmdbClient::offline().await;
        // The engine rejected + blacklisted this hash (under tmdb 27205) but couldn't immediately
        // delete it (or a concurrent scan caught it mid-staging). The mirror pass must NOT resurrect
        // it as a Verified empty-provenance record (which removal triggers can't reclaim).
        store
            .blacklist_add(
                crate::scraper::MediaKind::Movie,
                27205,
                "badhash".into(),
                "BadAudio",
                1,
            )
            .await
            .unwrap();
        let rejected = (
            crate::rd_client::TorrentInfo {
                hash: "BADHASH".into(),
                files: vec![crate::rd_client::TorrentFile {
                    id: 0,
                    path: "The Matrix (1999).mkv".into(),
                    bytes: 100,
                    selected: 1,
                }],
                ..Default::default()
            },
            // Re-identifies to a DIFFERENT tmdb (603) than it was blacklisted under (27205): the
            // hash-scoped blacklist must STILL catch it (the wrong-title re-identification case).
            MediaMetadata {
                title: "The Matrix".into(),
                year: Some("1999".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:603".into()),
            },
        );
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(&store, &tmdb, &prefs, &[rejected], crate::now_unix_secs()).await;
        assert!(
            store.get_owned("badhash".into()).await.is_none(),
            "a blacklisted (engine-rejected) hash must never be re-adopted as a mirror copy"
        );
    }

    #[tokio::test]
    async fn record_mirror_owned_reaps_blacklisted_phantom_mirror_records() {
        use crate::torrents::fixtures::{added_directly, fetched, unplaced};
        let store = Store::in_memory();
        let tmdb = TmdbClient::offline().await;
        let adopted_at_1 = |rec: TorrentRecord| TorrentRecord { added_at: 1, ..rec };
        // A phantom: a MIRROR record (added directly) whose hash is blacklisted (e.g. left by a
        // staging-reject race), here a set. Must be reaped, as must one that holds no title.
        store
            .put_torrent("phantom".into(), adopted_at_1(bond_set_added_directly()))
            .await
            .unwrap();
        store
            .put_torrent(
                "unplaced".into(),
                adopted_at_1(added_directly(
                    vec![],
                    vec![unplaced("Home.Video.mkv", 300)],
                )),
            )
            .await
            .unwrap();
        // A record that is only shown is what the mirror records for a blacklisted hash: kept,
        // even when it was recorded in the second of the blacklisting.
        let shown_only = TorrentRecord {
            shown_only: true,
            ..adopted_at_1(bond_set_added_directly())
        };
        store
            .put_torrent("shown".into(), shown_only.clone())
            .await
            .unwrap();
        for hash in ["phantom", "unplaced", "shown"] {
            store
                .blacklist_add(
                    crate::scraper::MediaKind::Movie,
                    999,
                    hash.into(),
                    "WrongTitle",
                    1,
                )
                .await
                .unwrap();
        }
        // An ENGINE record (fetched) that is also blacklisted must NOT be reaped — its lifecycle
        // belongs to `fail_and_reacquire` (which may keep it for a delete-retry).
        let set = bond_set_added_directly().placed().unwrap();
        let skyfall = set.titles[0].clone();
        store
            .put_torrent(
                "engine".into(),
                adopted_at_1(fetched(&skyfall, set.titles, set.files)),
            )
            .await
            .unwrap();
        store
            .blacklist_add(
                crate::scraper::MediaKind::Movie,
                37724,
                "engine".into(),
                "BadAudio",
                1,
            )
            .await
            .unwrap();

        let prefs = crate::config::AcquisitionConfig::default().prefs;
        // No present torrents — the reaper runs over the records regardless of current_data.
        mirror_pass_new_titles(&store, &tmdb, &prefs, &[], crate::now_unix_secs()).await;

        assert!(
            store.get_owned("phantom".into()).await.is_none(),
            "a blacklisted mirror phantom record (added directly) must be reaped"
        );
        for hash in ["phantom", "unplaced"] {
            assert_eq!(store.get_torrent(hash.into()).await, None, "{hash}");
        }
        assert!(
            store.get_owned("engine".into()).await.is_some(),
            "a blacklisted ENGINE record must be left for fail_and_reacquire to manage"
        );
        assert_eq!(store.get_torrent("shown".into()).await, Some(shown_only));
    }

    /// The phantom reaper only undoes the staging race it exists for (the mirror adopting a torrent
    /// that staging then blacklists): a record added directly written AFTER its hash was
    /// blacklisted elsewhere, a `Pending` one, and one whose hash has only a "Dead" entry (newer
    /// than the record) are all left alone. (A dead copy `observe` keeps for a delete retry has no
    /// entry at all: `a_dead_mirror_copy_kept_for_a_delete_retry_survives_the_mirror_pass`.)
    #[tokio::test]
    async fn record_mirror_owned_reaps_only_records_adopted_before_their_blacklisting() {
        let store = Store::in_memory();
        let tmdb = TmdbClient::offline().await;
        let adopted_at = |added_at: u64, tmdb_id: u64| TorrentRecord {
            added_at,
            ..film_added_directly(tmdb_id, "Movie.mkv", None)
        };
        // Staged for this title (added_at 100) long after another title blacklisted the hash (50).
        store
            .put_torrent("staged".into(), adopted_at(100, 603))
            .await
            .unwrap();
        store
            .blacklist_add(MediaKind::Movie, 999, "staged".into(), "WrongTitle", 50)
            .await
            .unwrap();
        // A Pending re-acquisition (observe settles it), its hash blacklisted after it was added.
        let pending = TorrentRecord {
            status: OwnedStatus::Pending,
            ..adopted_at(1, 604)
        };
        store.put_torrent("pending".into(), pending).await.unwrap();
        store
            .blacklist_add(MediaKind::Movie, 999, "pending".into(), "WrongTitle", 5)
            .await
            .unwrap();
        // The race itself: adopted (added_at 1), then blacklisted by staging (at 1). Reaped.
        store
            .put_torrent("phantom".into(), adopted_at(1, 605))
            .await
            .unwrap();
        store
            .blacklist_add(MediaKind::Movie, 605, "phantom".into(), "WrongTitle", 1)
            .await
            .unwrap();
        // A "Dead" entry newer than the record doesn't count: kept.
        store
            .put_torrent("dead".into(), adopted_at(1, 606))
            .await
            .unwrap();
        store
            .blacklist_add(MediaKind::Movie, 606, "dead".into(), "Dead", 5)
            .await
            .unwrap();

        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(&store, &tmdb, &prefs, &[], crate::now_unix_secs()).await;

        assert!(store.get_owned("staged".into()).await.is_some());
        assert!(store.get_owned("pending".into()).await.is_some());
        assert!(store.get_owned("dead".into()).await.is_some());
        assert!(store.get_owned("phantom".into()).await.is_none());
    }

    /// When the delete of a dead mirror movie fails, `observe` keeps its record (and doesn't
    /// blacklist the hash yet) so a later tick retries the delete. The mirror pass of the same tick
    /// must not reap that record.
    #[tokio::test]
    async fn a_dead_mirror_copy_kept_for_a_delete_retry_survives_the_mirror_pass() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        let tmdb = Arc::new(TmdbClient::offline().await);
        let rec = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt0133093".into(),
                ..reaper_rec(603, Origin::AddedDirectly).request
            },
            ..reaper_rec(603, Origin::AddedDirectly)
        };
        store.put_owned("hdead".into(), rec).await.unwrap();
        let listing = vec![Torrent {
            id: "tdead".into(),
            hash: "hdead".into(),
            status: "dead".into(),
            ..Default::default()
        }];
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing.clone(),
            fail_delete: true,
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider,
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        engine.observe(&listing).await;
        assert!(
            store.get_owned("hdead".into()).await.is_some(),
            "observe keeps the record when the delete fails"
        );
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(&store, &tmdb, &prefs, &[], crate::now_unix_secs()).await;
        assert!(
            store.get_owned("hdead".into()).await.is_some(),
            "the dead copy is left to observe's delete retry"
        );
    }

    /// A present torrent being staged or acquired (an upgrade candidate or an acquisition being added:
    /// an open staging intent) is a candidate nothing has checked yet: the mirror must not adopt it.
    #[tokio::test]
    async fn record_mirror_owned_skips_a_torrent_with_an_open_staging_intent() {
        let store = Store::in_memory();
        let tmdb = TmdbClient::offline().await;
        store
            .claim_staging_intent("hstaging".into(), 1)
            .await
            .unwrap();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        mirror_pass_new_titles(
            &store,
            &tmdb,
            &prefs,
            &[mirror_movie("HSTAGING", 603), mirror_movie("hother", 604)],
            crate::now_unix_secs(),
        )
        .await;
        assert!(store.get_owned("hstaging".into()).await.is_none());
        assert!(
            store.get_owned("hother".into()).await.is_some(),
            "a torrent with no intent is still mirrored"
        );
    }

    /// `record`, with Skyfall's one file read, as only shown, and the torrent `hash` as the scan
    /// shows it.
    fn only_shown_skyfall(
        hash: &str,
        record: crate::torrents::TorrentRecord,
    ) -> (crate::torrents::TorrentRecord, ShownTorrent) {
        let info = crate::rd_client::TorrentInfo {
            hash: hash.into(),
            files: vec![crate::rd_client::TorrentFile {
                id: 0,
                path: "Skyfall.2012.mkv".into(),
                bytes: 100,
                selected: 1,
            }],
            ..Default::default()
        };
        let record = crate::torrents::TorrentRecord {
            shown_only: true,
            files: crate::torrents::Files::Read(vec![crate::torrents::fixtures::film_file(
                "Skyfall.2012.mkv",
                100,
                37724,
            )]),
            ..record
        };
        let shown = ShownTorrent {
            placed: record.placed().unwrap(),
            fallback: crate::identification::fallback_metadata(&info),
            info,
        };
        (record, shown)
    }

    /// Skyfall, added directly and settled.
    fn skyfall_added_directly() -> crate::torrents::TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film};
        added_directly(vec![film(37724, "Skyfall", "2012")], vec![])
    }

    /// One pass of the account mirror over `shown`, its listing fetched at `listing_at`.
    async fn mirror_pass(store: &Store, shown: &ShownTorrent, listing_at: u64) -> MirrorPass {
        let tmdb = TmdbClient::offline().await;
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        super::record_mirror_owned(
            store,
            &tmdb,
            &prefs,
            std::slice::from_ref(shown),
            listing_at,
            &|| false,
        )
        .await
    }

    /// Ruling 16: a record that is only shown does not start to count while its hash has an open
    /// staging intent, so a torrent being staged or acquired over such a record is not taken up
    /// meanwhile. It counts once the intent is gone.
    #[tokio::test]
    async fn a_record_that_is_only_shown_does_not_count_while_its_hash_is_staged() {
        let store = mirror_test_store();
        let (record, shown) = only_shown_skyfall("hshown", skyfall_added_directly());
        store.put_torrent("hshown".into(), record).await.unwrap();
        store
            .claim_staging_intent("hshown".into(), 1)
            .await
            .unwrap();

        let pass = mirror_pass(&store, &shown, crate::now_unix_secs()).await;
        assert!(pass.new_titles.is_empty());
        assert!(store.get_torrent("hshown".into()).await.unwrap().shown_only);
        assert!(store.get_owned("hshown".into()).await.is_none());

        store.clear_staging_intent("hshown".into()).await.unwrap();
        let pass = mirror_pass(&store, &shown, crate::now_unix_secs()).await;
        assert_eq!(pass.new_titles, [(MediaType::Movie, 37724)]);
        assert!(!store.get_torrent("hshown".into()).await.unwrap().shown_only);
        assert!(store.get_owned("hshown".into()).await.is_some());
    }

    /// Ruling 16: a record that is only shown does not start to count while its hash has a removal
    /// mark within the listing's lag, which a listing fetched that soon may still show. A listing
    /// fetched after the lag makes it count.
    #[tokio::test]
    async fn a_record_that_is_only_shown_does_not_count_while_its_hash_was_just_removed() {
        let store = mirror_test_store();
        let (record, shown) = only_shown_skyfall("hshown", skyfall_added_directly());
        store.put_torrent("hshown".into(), record).await.unwrap();
        store
            .mark_hashes_removed(vec!["hshown".into()], 500)
            .await
            .unwrap();

        let pass = mirror_pass(&store, &shown, 500 + MIRROR_REMOVAL_LAG_SECS).await;
        assert!(pass.new_titles.is_empty());
        assert!(store.get_torrent("hshown".into()).await.unwrap().shown_only);

        let pass = mirror_pass(&store, &shown, 500 + MIRROR_REMOVAL_LAG_SECS + 1).await;
        assert_eq!(pass.new_titles, [(MediaType::Movie, 37724)]);
        assert!(!store.get_torrent("hshown".into()).await.unwrap().shown_only);
    }

    /// A fetched record that is only shown, as `put_authoritative` makes one for a hash with no
    /// record, starts to count as it is once its hash is not blacklisted, staged or just removed:
    /// still fetched and `Pending`, for `observe` to check. Its title goes on no list (rule 27).
    #[tokio::test]
    async fn a_fetched_record_that_is_only_shown_starts_to_count_as_it_is_and_lists_nothing() {
        use crate::torrents::fixtures::{fetched, film};
        let store = mirror_test_store();
        let skyfall = film(37724, "Skyfall", "2012");
        let pending = crate::torrents::TorrentRecord {
            status: OwnedStatus::Pending,
            ..fetched(&skyfall, vec![skyfall.clone()], vec![])
        };
        let (record, shown) = only_shown_skyfall("hfetched", pending);
        store.put_torrent("hfetched".into(), record).await.unwrap();

        let pass = mirror_pass(&store, &shown, crate::now_unix_secs()).await;
        assert!(pass.new_titles.is_empty(), "{:?}", pass.new_titles);
        let rec = store.get_torrent("hfetched".into()).await.unwrap();
        assert!(!rec.shown_only);
        assert_eq!(rec.origin, Origin::Fetched);
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(
            store.get_owned("hfetched".into()).await.unwrap().status,
            OwnedStatus::Pending
        );
    }

    /// A record that is only shown and starts to count is added now, for dedup's idle window, and
    /// keeps since when the release has been in the library (rule 25).
    #[tokio::test]
    async fn a_record_that_starts_to_count_keeps_since_when_it_is_in_the_library() {
        let store = mirror_test_store();
        let (record, shown) = only_shown_skyfall(
            "hshown",
            crate::torrents::TorrentRecord {
                added_at: 100,
                ..skyfall_added_directly()
            },
        );
        store.put_torrent("hshown".into(), record).await.unwrap();
        let before = crate::now_unix_secs();

        mirror_pass(&store, &shown, before).await;

        let rec = store.get_torrent("hshown".into()).await.unwrap();
        assert!(!rec.shown_only);
        assert!(rec.added_at >= before, "added now: {}", rec.added_at);
        assert_eq!(rec.in_library_since(), 100);
    }

    /// Minimal `Verified` movie `TitleCopy` with the given origin, for the reaper tests.
    fn reaper_rec(tmdb: u64, origin: Origin) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: tmdb,
                kind: crate::scraper::MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: "Movie".into(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: Some(format!("tmdb:{tmdb}")),
                },
            },
            origin,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        }
    }

    /// A settled film `tmdb` whose file is read, of `origin`, for the reaper tests.
    fn reaper_record(tmdb: u64, origin: Origin) -> TorrentRecord {
        let rec = film_added_directly(tmdb, "Movie.mkv", None);
        match origin {
            Origin::AddedDirectly => rec,
            Origin::Fetched => crate::torrents::fixtures::fetched(
                &rec.titles[0],
                rec.titles.clone(),
                rec.placed().unwrap().files,
            ),
        }
    }

    #[test]
    fn absent_mirror_records_to_reap_only_reaps_verified_empty_provenance_absent() {
        let mirror_absent = reaper_record(1, Origin::AddedDirectly);
        let mirror_present = reaper_record(2, Origin::AddedDirectly);
        let mut mirror_pending = reaper_record(3, Origin::AddedDirectly);
        // `observe` owns absent Pending records.
        mirror_pending.status = OwnedStatus::Pending;
        // Fetched: not a mirror record.
        let engine_absent = reaper_record(4, Origin::Fetched);
        // A record added directly of which nothing could be placed holds no title (rule 7).
        let nothing_absent = crate::torrents::fixtures::added_directly(
            vec![],
            vec![crate::torrents::fixtures::unplaced("Home.Video.mkv", 300)],
        );
        let records = vec![
            ("aaa".to_string(), mirror_absent),
            ("BBB".to_string(), mirror_present),
            ("ccc".to_string(), mirror_pending),
            ("ddd".to_string(), engine_absent),
            ("eee".to_string(), nothing_absent),
        ];
        let present: std::collections::HashSet<String> = ["bbb".to_string()].into_iter().collect();
        let reap = absent_mirror_records_to_reap(&records, &present, false);
        assert_eq!(
            reap,
            vec!["aaa".to_string(), "eee".to_string()],
            "only a Verified record added directly absent from the listing is reaped \
             (present mirror, Pending mirror, and engine records are all kept), whatever it holds"
        );
        // A wholesale-empty listing is untrustworthy: reap nothing.
        assert!(absent_mirror_records_to_reap(&records, &Default::default(), true).is_empty());
    }

    #[tokio::test]
    async fn reap_absent_mirror_owned_drops_dangling_records_and_cleans_selection() {
        use crate::store::{SelectionEntry, Store};
        let store = Store::in_memory();
        // An absent mirror record (added directly) with a selection entry → fully reaped.
        store
            .put_torrent("gone".into(), reaper_record(10, Origin::AddedDirectly))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::movie_slot(10),
                SelectionEntry {
                    hash: "gone".into(),
                    file_path: "Movie.mkv".into(),
                },
            )
            .await
            .unwrap();
        // A present mirror record and an absent ENGINE record must both be kept.
        store
            .put_torrent("here".into(), reaper_record(11, Origin::AddedDirectly))
            .await
            .unwrap();
        store
            .put_torrent("eng".into(), reaper_record(12, Origin::Fetched))
            .await
            .unwrap();

        let present: std::collections::HashSet<String> = ["here".to_string()].into_iter().collect();
        // Only a hash the previous trusted listing also lacked is reaped.
        let nothing_confirmed = std::collections::HashSet::new();
        assert_eq!(
            reap_absent_mirror_owned(&store, &present, false, &nothing_confirmed).await,
            0
        );
        assert!(store.get_owned("gone".into()).await.is_some());
        let confirmed = absent_mirror_hashes(&store, &present, false).await;
        assert_eq!(confirmed, ["gone".to_string()].into_iter().collect());
        let reaped = reap_absent_mirror_owned(&store, &present, false, &confirmed).await;
        assert_eq!(reaped, 1);
        assert!(store.get_owned("gone".into()).await.is_none());
        assert!(
            store
                .get_selection(crate::store::movie_slot(10))
                .await
                .is_none(),
            "the reaped record's selection entry must be cleaned up too"
        );
        assert!(store.get_owned("here".into()).await.is_some());
        assert!(store.get_owned("eng".into()).await.is_some());
    }

    /// Bond's two films as a set added directly, each film's file placed.
    fn bond_set_added_directly() -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        added_directly(
            vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
            ],
            vec![
                film_file("Bond/Skyfall.mkv", 9_000_000_000, 37724),
                film_file("Bond/Quantum.of.Solace.mkv", 7_000_000_000, 10764),
            ],
        )
    }

    /// The absent-record reaper forgets a hand-added set that has left the listing as one record,
    /// once, with the slot of each film it served; a set still listed, and one DMM fetched, stay.
    #[tokio::test]
    async fn an_absent_hand_added_set_is_reaped_whole() {
        use crate::store::SelectionEntry;
        let store = mirror_test_store();
        store
            .put_torrent("hgone".into(), bond_set_added_directly())
            .await
            .unwrap();
        for (tmdb_id, path) in [
            (37724, "Bond/Skyfall.mkv"),
            (10764, "Bond/Quantum.of.Solace.mkv"),
        ] {
            store
                .put_selection(
                    crate::store::movie_slot(tmdb_id),
                    SelectionEntry {
                        hash: "hgone".into(),
                        file_path: path.into(),
                    },
                )
                .await
                .unwrap();
        }
        store
            .put_torrent("hhere".into(), bond_set_added_directly())
            .await
            .unwrap();
        let set = bond_set_added_directly().placed().unwrap();
        let skyfall = set.titles[0].clone();
        let fetched = crate::torrents::fixtures::fetched(&skyfall, set.titles, set.files);
        store.put_torrent("hfetched".into(), fetched).await.unwrap();
        let present: std::collections::HashSet<String> = ["hhere".to_string()].into();

        let confirmed = absent_mirror_hashes(&store, &present, false).await;
        assert_eq!(confirmed, ["hgone".to_string()].into());
        assert_eq!(
            reap_absent_mirror_owned(&store, &present, false, &confirmed).await,
            1,
            "one torrent, one record"
        );

        assert_eq!(store.get_torrent("hgone".into()).await, None);
        for tmdb_id in [37724, 10764] {
            assert_eq!(
                store.get_selection(crate::store::movie_slot(tmdb_id)).await,
                None,
                "{tmdb_id}"
            );
        }
        assert!(store.get_torrent("hhere".into()).await.is_some());
        assert!(store.get_torrent("hfetched".into()).await.is_some());
    }

    /// A record that is only shown (rule 7) counts for nothing, yet it is a record of the torrent:
    /// the absent-record reaper forgets it once two trusted listings in a row lack its torrent. A
    /// listing that still shows the torrent, or a wholesale-empty one, notes nothing.
    #[tokio::test]
    async fn a_record_that_is_only_shown_goes_when_its_torrent_does() {
        let store = mirror_test_store();
        let shown_only = TorrentRecord {
            shown_only: true,
            ..bond_set_added_directly()
        };
        store
            .put_torrent("hshown".into(), shown_only)
            .await
            .unwrap();
        let listed: std::collections::HashSet<String> = ["hshown".to_string()].into();
        let gone = std::collections::HashSet::new();

        assert!(absent_mirror_hashes(&store, &listed, false)
            .await
            .is_empty());
        assert!(
            absent_mirror_hashes(&store, &gone, true).await.is_empty(),
            "a wholesale-empty listing notes nothing"
        );
        let confirmed = absent_mirror_hashes(&store, &gone, false).await;
        assert_eq!(confirmed, ["hshown".to_string()].into());
        assert_eq!(
            reap_absent_mirror_owned(&store, &gone, false, &confirmed).await,
            1
        );
        assert_eq!(store.get_torrent("hshown".into()).await, None);
    }

    // ── plan_dedup (pure) ─────────────────────────────────────────────────────

    fn dedup_rec(
        kind: crate::scraper::MediaKind,
        tmdb: u64,
        provides: Vec<(u32, u32)>,
        score: Option<i64>,
    ) -> TitleCopy {
        use crate::vfs::MediaMetadata;
        TitleCopy {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: tmdb,
                kind,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: "T".into(),
                    year: None,
                    media_type: media_type_of(kind),
                    external_id: Some(format!("tmdb:{tmdb}")),
                },
            },
            origin: Origin::AddedDirectly,
            added_at: 0,
            status: OwnedStatus::Verified,
            provides,
            // A KNOWN quality (1080p WEB) differing only in score, so these tests exercise the
            // score / selected / episode-count / hash axes; `None` is unknown (the lowest).
            quality: score.map(|s| qs(1080, 3_000, s)),
        }
    }

    const GB: u64 = 1_000_000_000;

    /// A settled torrent added directly that holds the one title `tmdb`, as [`qrec`] builds it,
    /// with a KNOWN quality (1080p WEB) differing only in score, so these tests exercise the
    /// score / selected / episode-count / hash axes; `None` is unknown (the lowest).
    fn dedup_torrent(
        kind: crate::scraper::MediaKind,
        tmdb: u64,
        provides: Vec<(u32, u32)>,
        score: Option<i64>,
    ) -> crate::torrents::TorrentRecord {
        qrec(
            kind,
            tmdb,
            provides,
            score.map(|s| qs(1080, 3_000, s)),
            Origin::AddedDirectly,
        )
    }

    fn hset(items: &[&str]) -> std::collections::HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// A cached quality snapshot with the given resolution / source tier / score.
    fn qs(resolution: u16, source_tier: i64, score: i64) -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier,
            resolution,
            score,
            unverified: false,
        }
    }

    /// `plan_dedup` with every title the records hold kept, a slot on each hash in `selected`, and
    /// the listing's torrent of every record ([`listing_of`]). It never consults `MAX_RESOLUTION`.
    fn plan(
        records: &[(String, crate::torrents::TorrentRecord)],
        present: &std::collections::HashSet<String>,
        selected: &std::collections::HashSet<String>,
    ) -> DedupPlan {
        let listing = listing_of(records);
        plan_dedup(
            records,
            &every_title(records),
            present,
            &slots_on(selected),
            &files_of(&listing),
            &default_prefs(),
            &Default::default(),
        )
    }

    /// Every title the records hold. With each of them kept, a copy that no other torrent serves at
    /// least as well is needed.
    fn every_title(
        records: &[(String, crate::torrents::TorrentRecord)],
    ) -> std::collections::HashSet<crate::keeping::TitleKey> {
        records.iter().flat_map(|(_, r)| r.title_keys()).collect()
    }

    /// A slot on each hash in `served`. Which copy is served only orders dedup's candidates, so
    /// the slots' keys and files play no part.
    fn slots_on(
        served: &std::collections::HashSet<String>,
    ) -> Vec<(String, crate::store::SelectionEntry)> {
        let mut hashes: Vec<&String> = served.iter().collect();
        hashes.sort();
        hashes
            .into_iter()
            .enumerate()
            .map(|(i, hash)| {
                (
                    format!("m|{i}"),
                    crate::store::SelectionEntry {
                        hash: hash.clone(),
                        file_path: String::new(),
                    },
                )
            })
            .collect()
    }

    /// The listing's torrent of each record, unnamed, with the record's read files.
    fn listing_of(
        records: &[(String, crate::torrents::TorrentRecord)],
    ) -> Vec<crate::rd_client::TorrentInfo> {
        records
            .iter()
            .map(|(hash, rec)| crate::rd_client::TorrentInfo {
                hash: hash.clone(),
                status: "downloaded".into(),
                files: rec
                    .placed()
                    .map(|p| p.files)
                    .unwrap_or_default()
                    .into_iter()
                    .enumerate()
                    .map(|(i, f)| crate::rd_client::TorrentFile {
                        id: i as u32,
                        path: f.path,
                        bytes: f.bytes,
                        selected: 1,
                    })
                    .collect(),
                ..Default::default()
            })
            .collect()
    }

    /// `listing` by lowercased hash, as `plan_dedup` takes it.
    fn files_of(
        listing: &[crate::rd_client::TorrentInfo],
    ) -> HashMap<String, &crate::rd_client::TorrentInfo> {
        listing
            .iter()
            .map(|info| (info.hash.to_ascii_lowercase(), info))
            .collect()
    }

    /// The default acquisition prefs (`AUDIO_LANGUAGE=original`, resolved per title).
    fn default_prefs() -> crate::config::QualityPrefs {
        crate::config::AcquisitionConfig::default().prefs
    }

    /// A settled torrent that holds the one title `tmdb`, arrived by `origin` (fetched for that
    /// title), its files read: a film's one file, or a file for each episode in `provides`, each
    /// with `quality` and named with nothing but its episode code. A show that supplies no episode
    /// holds one file beside it, a copy of unknown coverage (rule 42).
    fn qrec(
        kind: crate::scraper::MediaKind,
        tmdb: u64,
        provides: Vec<(u32, u32)>,
        quality: Option<crate::release::QualitySummary>,
        origin: Origin,
    ) -> crate::torrents::TorrentRecord {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, episode_file, fetched, film_file};
        use crate::torrents::{FileRecord, HeldTitle};
        let title = HeldTitle {
            kind,
            tmdb_id: tmdb,
            title: "T".into(),
            year: None,
            imdb_id: String::new(),
            original_language: None,
            spoken_languages: Some(vec![]),
        };
        let rated = |file: FileRecord| FileRecord {
            quality: quality.clone(),
            ..file
        };
        let files = match kind {
            MediaKind::Movie => vec![rated(film_file("T.mkv", GB, tmdb))],
            MediaKind::Series if provides.is_empty() => {
                vec![rated(beside("T/Special.mkv", GB, kind, tmdb))]
            }
            MediaKind::Series => provides
                .iter()
                .map(|&(s, e)| {
                    let path = format!("T.S{s:02}E{e:02}.mkv");
                    rated(episode_file(&path, GB, tmdb, &[(s, e)]))
                })
                .collect(),
        };
        let rec = match origin {
            Origin::Fetched => fetched(&title, vec![title.clone()], files),
            Origin::AddedDirectly => added_directly(vec![title], files),
        };
        crate::torrents::TorrentRecord { added_at: 0, ..rec }
    }

    /// Every episode of `season` from `first` to `last` inclusive.
    fn eps(season: u32, first: u32, last: u32) -> Vec<(u32, u32)> {
        (first..=last).map(|e| (season, e)).collect()
    }

    /// The hashes `plan` removes, sorted.
    fn removed(plan: &DedupPlan) -> Vec<String> {
        let mut rm = plan.remove.clone();
        rm.sort();
        rm
    }

    const SKYFALL: u64 = 37724;
    const QUANTUM: u64 = 10764;
    const SPECTRE: u64 = 206647;
    const BREAKING_BAD: u64 = 1396;

    fn movie(tmdb: u64) -> crate::keeping::TitleKey {
        (MediaType::Movie, tmdb)
    }

    /// The film `tmdb` as a torrent holds it.
    fn film_title(tmdb: u64) -> crate::torrents::HeldTitle {
        use crate::torrents::fixtures::film;
        match tmdb {
            SKYFALL => film(SKYFALL, "Skyfall", "2012"),
            QUANTUM => film(QUANTUM, "Quantum of Solace", "2008"),
            SPECTRE => film(SPECTRE, "Spectre", "2015"),
            other => film(other, "Film", "2000"),
        }
    }

    /// `file` with `quality`.
    fn with_quality(
        file: crate::torrents::FileRecord,
        quality: crate::release::QualitySummary,
    ) -> crate::torrents::FileRecord {
        crate::torrents::FileRecord {
            quality: Some(quality),
            ..file
        }
    }

    /// A settled torrent of the films in `copies`, each film's one file placed on it with its
    /// quality: added directly, or fetched for the first film. Of several films it is a set.
    fn films(
        origin: Origin,
        copies: &[(u64, crate::release::QualitySummary)],
    ) -> crate::torrents::TorrentRecord {
        use crate::torrents::fixtures::{added_directly, fetched, film_file};
        let titles: Vec<_> = copies.iter().map(|(id, _)| film_title(*id)).collect();
        let files = copies
            .iter()
            .zip(&titles)
            .map(|((id, quality), title)| {
                let path = format!("{}.mkv", title.title);
                with_quality(film_file(&path, 4 * GB, *id), quality.clone())
            })
            .collect();
        match origin {
            Origin::Fetched => fetched(&titles[0], titles.clone(), files),
            Origin::AddedDirectly => added_directly(titles, files),
        }
    }

    /// The records, each under its hash.
    fn recs(
        of: Vec<(&str, crate::torrents::TorrentRecord)>,
    ) -> Vec<(String, crate::torrents::TorrentRecord)> {
        of.into_iter().map(|(h, r)| (h.to_string(), r)).collect()
    }

    /// The hashes `plan_dedup` removes, sorted, with `kept` the titles kept, the torrents in
    /// `present` in the account, and a slot on each torrent in `served`.
    fn dedup_in(
        records: &[(String, crate::torrents::TorrentRecord)],
        kept: &[crate::keeping::TitleKey],
        present: &[&str],
        served: &[&str],
    ) -> Vec<String> {
        let listing = listing_of(records);
        removed(&plan_dedup(
            records,
            &kept.iter().cloned().collect(),
            &hset(present),
            &slots_on(&hset(served)),
            &files_of(&listing),
            &default_prefs(),
            &Default::default(),
        ))
    }

    /// [`dedup_in`] with every torrent of `records` in the account.
    fn dedup(
        records: &[(String, crate::torrents::TorrentRecord)],
        kept: &[crate::keeping::TitleKey],
        served: &[&str],
    ) -> Vec<String> {
        let all: Vec<&str> = records.iter().map(|(h, _)| h.as_str()).collect();
        dedup_in(records, kept, &all, served)
    }

    /// The torrents `needed_torrents` names, sorted, with `kept` the titles kept, judged against
    /// every torrent of `records` outside `without`.
    fn needed(
        records: &[(String, crate::torrents::TorrentRecord)],
        kept: &[crate::keeping::TitleKey],
        without: &[&str],
    ) -> Vec<String> {
        let listing = listing_of(records);
        let mut needed: Vec<String> = needed_torrents(
            records,
            &kept.iter().cloned().collect(),
            &hset(without),
            &files_of(&listing),
            &default_prefs(),
        )
        .into_iter()
        .collect();
        needed.sort();
        needed
    }

    /// Rules 28 and 30: a film's copy inside a set competes with a single-film copy like any other.
    /// The single goes when the set serves its film at least as well, by rank, even when the
    /// single has the higher score and is the copy served. The set holds the only copy of another
    /// kept film, so it stays.
    #[test]
    fn a_single_film_copy_goes_when_a_set_serves_its_film_at_least_as_well() {
        let kept = [movie(SKYFALL), movie(QUANTUM)];
        for (single, served) in [
            (qs(1080, 3_000, 9), &[][..]),
            (qs(1080, 6_000, 1), &[][..]),
            (qs(1080, 6_000, 9), &["sky"][..]),
        ] {
            let records = recs(vec![
                (
                    "bond",
                    films(
                        Origin::AddedDirectly,
                        &[(SKYFALL, qs(1080, 6_000, 5)), (QUANTUM, qs(1080, 6_000, 5))],
                    ),
                ),
                (
                    "sky",
                    films(Origin::AddedDirectly, &[(SKYFALL, single.clone())]),
                ),
            ]);
            assert_eq!(
                dedup(&records, &kept, served),
                vec!["sky"],
                "a single copy of {single:?}, served: {served:?}"
            );
        }
    }

    /// Rule 28: a better single copy of a film is never removed for a set's copy of it, even while
    /// the set's copy is the one served. The set stays while it holds the only copy of another kept
    /// film, and goes once that film is not kept; the single is then the copy left to serve the
    /// film, and the only one needed.
    #[test]
    fn a_better_single_copy_stays_and_is_served() {
        let records = recs(vec![
            (
                "bond",
                films(
                    Origin::AddedDirectly,
                    &[(SKYFALL, qs(720, 3_000, 9)), (QUANTUM, qs(1080, 6_000, 9))],
                ),
            ),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert!(dedup(&records, &[movie(SKYFALL), movie(QUANTUM)], &["bond"]).is_empty());
        assert_eq!(
            dedup(&records, &[movie(SKYFALL)], &["bond"]),
            vec!["bond"],
            "the set's copy of Skyfall is the worse one, and nothing else it holds is kept"
        );
        assert_eq!(needed(&records, &[movie(SKYFALL)], &[]), vec!["sky"]);
    }

    /// A set named as 1080p BluRay ("bond") whose copy of Skyfall is the file `skyfall`, beside
    /// its copy of Quantum of Solace, and a 1080p WEB single of Skyfall ("sky"). Each file has the
    /// quality the account mirror records for it ([`mirror_quality`]), which fills an axis the
    /// file's name leaves untagged from the torrent's name.
    fn a_set_named_as_bluray_beside_a_web_single(
        skyfall: &str,
    ) -> Vec<(String, crate::torrents::TorrentRecord)> {
        use crate::torrents::fixtures::{added_directly, film_file};
        let listed = |name: &str, paths: &[&str]| crate::rd_client::TorrentInfo {
            filename: name.into(),
            files: paths
                .iter()
                .enumerate()
                .map(|(i, path)| crate::rd_client::TorrentFile {
                    id: i as u32,
                    path: path.to_string(),
                    bytes: 4 * GB,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        };
        // The listed files, each placed on its film at the quality the mirror records.
        let placed = |info: &crate::rd_client::TorrentInfo, films: &[u64]| {
            info.files
                .iter()
                .zip(films)
                .map(|(file, &tmdb)| {
                    with_quality(
                        film_file(&file.path, file.bytes, tmdb),
                        mirror_quality(info, file, &default_prefs()),
                    )
                })
                .collect()
        };
        let set = listed(
            "Bond.Collection.1080p.BluRay.x264-GRP",
            &[skyfall, "Quantum.of.Solace.2008.mkv"],
        );
        let single = listed(
            "Skyfall.2012.1080p.WEB-DL.x264-GRP",
            &["Skyfall.2012.1080p.WEB-DL.x264-GRP.mkv"],
        );
        recs(vec![
            (
                "bond",
                added_directly(
                    vec![film_title(SKYFALL), film_title(QUANTUM)],
                    placed(&set, &[SKYFALL, QUANTUM]),
                ),
            ),
            (
                "sky",
                added_directly(vec![film_title(SKYFALL)], placed(&single, &[SKYFALL])),
            ),
        ])
    }

    /// Rules 4 and 28: a film's copy inside a set is ranked as the selection repoint serves it, at
    /// its file's quality capped by what the file's own name shows (`selection::served_rank`). A
    /// set named as 1080p BluRay holds a DVDRip of Skyfall, which the mirror records at the set's
    /// 1080p BluRay, since `release::parse` reads no resolution or source in the file's name. The
    /// repoint serves the 1080p WEB single over it, so the single stays and is needed. The set
    /// stays while it holds the only copy of Quantum of Solace, and goes once that film is not
    /// kept.
    #[test]
    fn dedup_ranks_a_film_inside_a_set_by_what_its_own_file_shows() {
        let records = a_set_named_as_bluray_beside_a_web_single("Skyfall.2012.DVDRip.XviD.avi");
        let recorded = records[0].1.film_copy(SKYFALL).unwrap().quality.as_ref();
        assert_eq!(
            recorded.map(|q| (q.resolution, q.source_tier)),
            Some((1080, 6_000)),
            "the mirror records the DVDRip at the set's 1080p BluRay"
        );
        let both = [movie(SKYFALL), movie(QUANTUM)];
        assert!(dedup(&records, &both, &[]).is_empty());
        assert_eq!(needed(&records, &both, &[]), vec!["bond", "sky"]);
        assert_eq!(dedup(&records, &[movie(SKYFALL)], &[]), vec!["bond"]);
        assert_eq!(needed(&records, &[movie(SKYFALL)], &[]), vec!["sky"]);
    }

    /// The same set, its copy of Skyfall a 1080p BluRay as its own name shows, serves the film
    /// better than the 1080p WEB single, so the single goes, whether or not the set's other film is
    /// kept.
    #[test]
    fn a_single_goes_when_a_sets_copy_is_better_by_what_its_own_file_shows() {
        let records =
            a_set_named_as_bluray_beside_a_web_single("Skyfall.2012.1080p.BluRay.x264.mkv");
        for kept in [&[movie(SKYFALL), movie(QUANTUM)][..], &[movie(SKYFALL)]] {
            assert_eq!(dedup(&records, kept, &[]), vec!["sky"], "kept: {kept:?}");
        }
    }

    /// Rule 30: a set goes once every kept film it holds is served at least as well by another
    /// torrent, and also once the films it alone holds are not kept.
    #[test]
    fn a_set_goes_once_no_kept_title_needs_any_of_its_copies() {
        let bond = || {
            films(
                Origin::AddedDirectly,
                &[(SKYFALL, qs(1080, 6_000, 9)), (QUANTUM, qs(1080, 6_000, 9))],
            )
        };
        let sky = || films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]);
        let qos = || films(Origin::AddedDirectly, &[(QUANTUM, qs(1080, 8_000, 1))]);
        assert_eq!(
            dedup(
                &recs(vec![("bond", bond()), ("sky", sky()), ("qos", qos())]),
                &[movie(SKYFALL), movie(QUANTUM)],
                &["bond"]
            ),
            vec!["bond"],
            "each of its films has a better single copy"
        );
        assert_eq!(
            dedup(
                &recs(vec![("bond", bond()), ("sky", sky())]),
                &[movie(SKYFALL)],
                &["bond"]
            ),
            vec!["bond"],
            "Quantum of Solace, which only the set holds, is not kept"
        );
    }

    /// Rule 29: a set that holds the only copy of a kept film stays, however much better another
    /// torrent serves its other films. A copy elsewhere counts only while it can serve: a worse
    /// one does not, and nor does a better one that is not in the account, not settled, or only
    /// shown. A worse single of that film goes in the set's favour.
    #[test]
    fn a_set_stays_while_one_kept_film_has_no_other_copy() {
        use crate::torrents::TorrentRecord;
        let bond = || {
            films(
                Origin::AddedDirectly,
                &[(SKYFALL, qs(1080, 6_000, 9)), (QUANTUM, qs(720, 3_000, 9))],
            )
        };
        let sky = || films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]);
        let qos = |quality| films(Origin::AddedDirectly, &[(QUANTUM, quality)]);
        let both = [movie(SKYFALL), movie(QUANTUM)];

        assert!(dedup(&recs(vec![("bond", bond()), ("sky", sky())]), &both, &[]).is_empty());
        assert_eq!(
            dedup(
                &recs(vec![
                    ("bond", bond()),
                    ("sky", sky()),
                    ("qos", qos(qs(480, 0, 1)))
                ]),
                &both,
                &[]
            ),
            vec!["qos"]
        );

        let better = || qos(qs(2160, 8_000, 1));
        let cases = [
            ("not in the account", better(), false),
            (
                "unsettled",
                TorrentRecord {
                    status: OwnedStatus::Pending,
                    ..better()
                },
                true,
            ),
            (
                "only shown",
                TorrentRecord {
                    shown_only: true,
                    ..better()
                },
                true,
            ),
        ];
        for (case, qos, in_account) in cases {
            let records = recs(vec![("bond", bond()), ("sky", sky()), ("qos", qos)]);
            let present: &[&str] = if in_account {
                &["bond", "sky", "qos"]
            } else {
                &["bond", "sky"]
            };
            assert!(
                dedup_in(&records, &both, present, &[]).is_empty(),
                "a better copy of Quantum of Solace {case}"
            );
        }
        assert_eq!(
            dedup(
                &recs(vec![("bond", bond()), ("sky", sky()), ("qos", better())]),
                &both,
                &[]
            ),
            vec!["bond"],
            "control: the better copy is in the account and settled"
        );
    }

    /// Review focus 3: two sets that share a film and each hold the only copy of another kept film
    /// both stay, and each is needed. Once one of those films is not kept, its set goes, and the
    /// other stays for the film only it holds.
    #[test]
    fn two_sets_that_each_hold_the_only_copy_of_a_kept_film_both_stay() {
        let q = || qs(1080, 6_000, 9);
        let bond1 = || films(Origin::AddedDirectly, &[(SKYFALL, q()), (QUANTUM, q())]);
        let bond2 = || films(Origin::AddedDirectly, &[(SKYFALL, q()), (SPECTRE, q())]);
        let all = [movie(SKYFALL), movie(QUANTUM), movie(SPECTRE)];

        let records = recs(vec![("bond1", bond1()), ("bond2", bond2())]);
        assert!(dedup(&records, &all, &[]).is_empty());
        assert_eq!(needed(&records, &all, &[]), vec!["bond1", "bond2"]);

        let with_a_better_single = recs(vec![
            ("bond1", bond1()),
            ("bond2", bond2()),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert!(
            dedup(&with_a_better_single, &all, &[]).is_empty(),
            "a better copy of the film they share changes nothing"
        );

        assert_eq!(
            dedup(&records, &[movie(SKYFALL), movie(SPECTRE)], &["bond1"]),
            vec!["bond1"],
            "Quantum of Solace is not kept, so the set that alone holds it goes, served or not"
        );
    }

    /// Review focus 3: of two sets that duplicate each other, exactly one goes, as of three, two
    /// go: whether a copy is needed is judged against the torrents that remain, never against one
    /// the pass has already marked. The one served stays, else the first by hash. Exactly one goes
    /// even when nothing they hold is kept: a torrent goes only while it still holds a duplicate
    /// among the torrents that remain, and once one of the two is marked the other holds none. A
    /// torrent in `without` is still judged.
    #[test]
    fn of_two_sets_that_duplicate_each_other_exactly_one_goes() {
        let set = || {
            films(
                Origin::AddedDirectly,
                &[(SKYFALL, qs(1080, 6_000, 9)), (QUANTUM, qs(1080, 6_000, 9))],
            )
        };
        let both = [movie(SKYFALL), movie(QUANTUM)];
        let two = recs(vec![("bond1", set()), ("bond2", set())]);
        assert_eq!(dedup(&two, &both, &[]), vec!["bond2"]);
        assert_eq!(dedup(&two, &both, &["bond2"]), vec!["bond1"]);
        assert_eq!(dedup(&two, &[], &[]), vec!["bond2"], "nothing is kept");

        let three = recs(vec![("bond1", set()), ("bond2", set()), ("bond3", set())]);
        assert_eq!(dedup(&three, &both, &["bond2"]), vec!["bond1", "bond3"]);

        assert!(
            needed(&two, &both, &[]).is_empty(),
            "each serves the other's copies as well"
        );
        assert_eq!(needed(&two, &both, &["bond2"]), vec!["bond1"]);
        assert_eq!(
            needed(&two, &both, &["bond1", "bond2"]),
            vec!["bond1", "bond2"],
            "with both left out, neither has another torrent to serve its copies"
        );
    }

    /// `needed_torrents` reads the hashes in `without` in any letter case, as the records' hashes
    /// are read.
    #[test]
    fn needed_torrents_reads_without_in_any_letter_case() {
        let set = || {
            films(
                Origin::AddedDirectly,
                &[(SKYFALL, qs(1080, 6_000, 9)), (QUANTUM, qs(1080, 6_000, 9))],
            )
        };
        let two = recs(vec![("bond1", set()), ("bond2", set())]);
        assert_eq!(
            needed(&two, &[movie(SKYFALL), movie(QUANTUM)], &["BOND2"]),
            vec!["bond1"]
        );
    }

    /// Rule 29: a copy of a title nobody keeps is never needed. A set DMM fetched for Skyfall holds
    /// the only copy of Quantum of Solace, which came along, and goes for a better single of
    /// Skyfall. A torrent that holds only such a title and no duplicate is not removed: it holds
    /// nothing another torrent serves.
    #[test]
    fn a_copy_of_a_title_nobody_keeps_is_never_needed() {
        let records = recs(vec![
            (
                "bond",
                films(
                    Origin::Fetched,
                    &[(SKYFALL, qs(1080, 6_000, 9)), (QUANTUM, qs(1080, 6_000, 9))],
                ),
            ),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        let skyfall = [movie(SKYFALL)];
        assert_eq!(needed(&records, &skyfall, &[]), vec!["sky"]);
        assert_eq!(dedup(&records, &skyfall, &[]), vec!["bond"]);

        let both = [movie(SKYFALL), movie(QUANTUM)];
        assert_eq!(needed(&records, &both, &[]), vec!["bond", "sky"]);
        assert!(dedup(&records, &both, &[]).is_empty());

        let alone = recs(vec![(
            "drno",
            films(Origin::AddedDirectly, &[(646, qs(1080, 6_000, 1))]),
        )]);
        assert!(needed(&alone, &[], &[]).is_empty());
        assert!(dedup(&alone, &[], &[]).is_empty());
    }

    /// A torrent DMM fetched for Skyfall that holds a 720p copy of it and a file beside Breaking
    /// Bad with no episode read ("mixed"), and a 2160p single of Skyfall ("sky").
    fn a_film_beside_a_show_with_no_episode_read() -> Vec<(String, crate::torrents::TorrentRecord)>
    {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{beside, fetched, film_file, show};
        let skyfall = film_title(SKYFALL);
        let mixed = fetched(
            &skyfall,
            vec![skyfall.clone(), show(BREAKING_BAD, "Breaking Bad", "2008")],
            vec![
                with_quality(
                    film_file("Skyfall.720p.mkv", 4 * GB, SKYFALL),
                    qs(720, 3_000, 1),
                ),
                beside(
                    "Breaking.Bad.Special.mkv",
                    GB,
                    MediaKind::Series,
                    BREAKING_BAD,
                ),
            ],
        );
        recs(vec![
            ("mixed", mixed),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ])
    }

    /// Rules 29 and 42: a torrent whose files beside a show give it no episode of the show still
    /// holds the show, as a copy of unknown coverage, and no other torrent can be said to serve
    /// that at least as well. So while the show is kept the torrent is needed: a fetched torrent
    /// that is a duplicate for a film and the only torrent holding a listed show stays. Once
    /// nobody keeps the show, it goes for the better copy of the film like any other.
    #[test]
    fn a_torrent_that_holds_a_kept_show_only_beside_it_stays() {
        let records = a_film_beside_a_show_with_no_episode_read();
        assert!(dedup(
            &records,
            &[movie(SKYFALL), (MediaType::Show, BREAKING_BAD)],
            &[]
        )
        .is_empty());
        assert_eq!(dedup(&records, &[movie(SKYFALL)], &[]), vec!["mixed"]);
    }

    /// The same through `needed_torrents`: a torrent is needed while it holds a kept title it has no
    /// copy of, whatever serves its other copies, and also when it is itself left out.
    #[test]
    fn needed_torrents_counts_a_kept_title_a_torrent_holds_no_copy_of() {
        let records = a_film_beside_a_show_with_no_episode_read();
        let both = [movie(SKYFALL), (MediaType::Show, BREAKING_BAD)];
        assert_eq!(needed(&records, &both, &[]), vec!["mixed", "sky"]);
        assert_eq!(needed(&records, &both, &["mixed"]), vec!["mixed", "sky"]);
        assert_eq!(needed(&records, &[movie(SKYFALL)], &[]), vec!["sky"]);
    }

    /// A torrent that holds a film only beside, its copy dropped by a re-read (rule 16), is kept
    /// while that film is kept, even though a single serves the film better and rules 11 and 31
    /// give a file beside a film no weight: the safe direction. Once nobody keeps the film it goes.
    #[test]
    fn a_film_held_only_beside_keeps_its_torrent_while_kept() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, film_file};
        let left = added_directly(
            vec![film_title(SKYFALL), film_title(QUANTUM)],
            vec![
                with_quality(
                    film_file("Skyfall.720p.mkv", 4 * GB, SKYFALL),
                    qs(720, 3_000, 1),
                ),
                beside(
                    "Quantum.of.Solace.Extras.mkv",
                    GB,
                    MediaKind::Movie,
                    QUANTUM,
                ),
            ],
        );
        let records = recs(vec![
            ("left", left),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
            (
                "qos",
                films(Origin::AddedDirectly, &[(QUANTUM, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert!(dedup(&records, &[movie(SKYFALL), movie(QUANTUM)], &[]).is_empty());
        assert_eq!(dedup(&records, &[movie(SKYFALL)], &[]), vec!["left"]);
    }

    /// A torrent whose record names a title with no file on or beside it is kept while that title
    /// is kept, the safe direction, and goes once nobody keeps it.
    #[test]
    fn a_title_named_with_no_file_keeps_its_torrent_while_kept() {
        use crate::torrents::fixtures::{added_directly, film_file};
        let named = added_directly(
            vec![film_title(SKYFALL), film_title(SPECTRE)],
            vec![with_quality(
                film_file("Skyfall.720p.mkv", 4 * GB, SKYFALL),
                qs(720, 3_000, 1),
            )],
        );
        let records = recs(vec![
            ("named", named),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert!(dedup(&records, &[movie(SKYFALL), movie(SPECTRE)], &[]).is_empty());
        assert_eq!(dedup(&records, &[movie(SKYFALL)], &[]), vec!["named"]);
    }

    /// Rule 7: a record that is only shown counts for nothing, so it is never a candidate, however
    /// much better another copy of its title is, and never needed.
    #[test]
    fn a_record_that_is_only_shown_is_never_a_candidate() {
        let shown = crate::torrents::TorrentRecord {
            shown_only: true,
            ..films(Origin::AddedDirectly, &[(SKYFALL, qs(720, 3_000, 1))])
        };
        let records = recs(vec![
            ("shown", shown),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert!(dedup(&records, &[movie(SKYFALL)], &[]).is_empty());
        assert_eq!(needed(&records, &[movie(SKYFALL)], &[]), vec!["sky"]);
    }

    /// A show copy covers an episode at the rank of the file it serves for it, capped by what the
    /// file's name tags: a pack whose files all carry its best file's quality (1080p BluRay) but
    /// whose S01E01 is a 480p DVDRip `.avi` never makes a 1080p WEB single of S01E01 redundant.
    /// The selection repoint that runs next ranks each file the same way, at its own quality capped
    /// by its name (`selection::served_rank`), so it would serve that single, and removing it would
    /// lose the better copy.
    #[test]
    fn plan_dedup_ranks_a_mixed_quality_pack_by_the_file_it_would_serve() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        // A file of the pack: its path, its size and the episodes it is placed on.
        type PackFile<'a> = (&'a str, u64, &'a [(u32, u32)]);
        let run = |pack_files: &[PackFile],
                   pack_q: crate::release::QualitySummary,
                   single_ep: (u32, u32),
                   single_file: &str| {
            let title = show(7, "Show", "2010");
            let pack = added_directly(
                vec![title.clone()],
                pack_files
                    .iter()
                    .map(|(path, bytes, episodes)| {
                        with_quality(episode_file(path, *bytes, 7, episodes), pack_q.clone())
                    })
                    .collect(),
            );
            let single = added_directly(
                vec![title],
                vec![with_quality(
                    episode_file(single_file, 3_000_000_000, 7, &[single_ep]),
                    qs(1080, 3_000, 1),
                )],
            );
            removed(&plan(
                &recs(vec![("pack", pack), ("single", single)]),
                &hset(&["pack", "single"]),
                &hset(&["single"]),
            ))
        };
        let bluray = qs(1080, 6_000, 9);
        assert!(
            run(
                &[
                    (
                        "Pack/Show.S05E10.1080p.BluRay.mkv",
                        9_000_000_000,
                        &[(5, 10)]
                    ),
                    (
                        "Pack/Show.S01E01.480p.DVDRip.XviD.avi",
                        700_000_000,
                        &[(1, 1)]
                    ),
                ],
                bluray.clone(),
                (1, 1),
                "Show.S01E01.1080p.WEB-DL.mkv",
            )
            .is_empty(),
            "the 1080p single is kept"
        );
        // Control: with a 1080p BluRay file for S01E01 the pack does cover it.
        assert_eq!(
            run(
                &[
                    (
                        "Pack/Show.S05E10.1080p.BluRay.mkv",
                        9_000_000_000,
                        &[(5, 10)]
                    ),
                    (
                        "Pack/Show.S01E01.1080p.BluRay.mkv",
                        4_000_000_000,
                        &[(1, 1)]
                    ),
                ],
                bluray,
                (1, 1),
                "Show.S01E01.1080p.WEB-DL.mkv",
            ),
            vec!["single".to_string()]
        );
        // A multi-episode file covers each of its episodes.
        assert_eq!(
            run(
                &[(
                    "Pack/Show.S01E01E02.1080p.WEB-DL.mkv",
                    6_000_000_000,
                    &[(1, 1), (1, 2)]
                )],
                qs(1080, 3_000, 5),
                (1, 2),
                "Show.S01E02.1080p.WEB-DL.mkv",
            ),
            vec!["single".to_string()]
        );
    }

    /// A torrent of Breaking Bad added directly, with one file on each episode in `episodes`, each
    /// `(season, episode, bytes, quality)`, named with nothing but its episode code.
    fn bb_files(
        episodes: &[(u32, u32, u64, crate::release::QualitySummary)],
    ) -> crate::torrents::TorrentRecord {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        added_directly(
            vec![show(BREAKING_BAD, "Breaking Bad", "2008")],
            episodes
                .iter()
                .map(|(s, e, bytes, quality)| {
                    let path = format!("BB/Breaking.Bad.S{s:02}E{e:02}.mkv");
                    with_quality(
                        episode_file(&path, *bytes, BREAKING_BAD, &[(*s, *e)]),
                        quality.clone(),
                    )
                })
                .collect(),
        )
    }

    /// Rule 4: an episode is ranked at the quality of the file placed on it, not at that of the
    /// show's largest file. A pack whose S01E02 file is 720p WEB beside a 1080p BluRay S01E01 does
    /// not make a 1080p WEB single of S01E02 redundant; with its S01E02 file 1080p BluRay too, it
    /// does.
    #[test]
    fn an_episode_is_ranked_at_the_quality_of_its_own_file() {
        let bb = [(MediaType::Show, BREAKING_BAD)];
        let single = || bb_files(&[(1, 2, 3 * GB, qs(1080, 3_000, 1))]);
        let pack = |e02| bb_files(&[(1, 1, 4 * GB, qs(1080, 6_000, 1)), (1, 2, 2 * GB, e02)]);
        let records = recs(vec![
            ("pack", pack(qs(720, 3_000, 1))),
            ("single", single()),
        ]);
        assert!(dedup(&records, &bb, &[]).is_empty());
        let records = recs(vec![
            ("pack", pack(qs(1080, 6_000, 1))),
            ("single", single()),
        ]);
        assert_eq!(dedup(&records, &bb, &[]), vec!["single"]);
    }

    /// Of two packs of the same episodes, each better on a different episode, neither goes: each
    /// holds the best copy of one episode.
    #[test]
    fn two_packs_each_better_on_different_episodes_both_stay() {
        let better = qs(1080, 6_000, 1);
        let worse = qs(720, 3_000, 1);
        let records = recs(vec![
            (
                "p1",
                bb_files(&[
                    (1, 1, 4 * GB, better.clone()),
                    (1, 2, 2 * GB, worse.clone()),
                ]),
            ),
            (
                "p2",
                bb_files(&[(1, 1, 2 * GB, worse), (1, 2, 4 * GB, better)]),
            ),
        ]);
        let bb = [(MediaType::Show, BREAKING_BAD)];
        assert!(dedup(&records, &bb, &[]).is_empty());
        assert_eq!(needed(&records, &bb, &[]), vec!["p1", "p2"]);
    }

    /// A settled torrent of the show `BREAKING_BAD`, arrived by `origin` (fetched for the show),
    /// with a file placed on each episode in `episodes` at `quality`, and the files in `extra`.
    fn bb_pack(
        origin: Origin,
        episodes: Vec<(u32, u32)>,
        quality: crate::release::QualitySummary,
        extra: Vec<crate::torrents::FileRecord>,
    ) -> crate::torrents::TorrentRecord {
        use crate::torrents::fixtures::{added_directly, episode_file, fetched, show};
        let bb = show(BREAKING_BAD, "Breaking Bad", "2008");
        let mut files: Vec<_> = episodes
            .iter()
            .map(|&(s, e)| {
                let path = format!("BB/Breaking.Bad.S{s:02}E{e:02}.mkv");
                with_quality(
                    episode_file(&path, GB, BREAKING_BAD, &[(s, e)]),
                    quality.clone(),
                )
            })
            .collect();
        files.extend(extra);
        match origin {
            Origin::Fetched => fetched(&bb, vec![bb.clone()], files),
            Origin::AddedDirectly => added_directly(vec![bb], files),
        }
    }

    /// Rule 31: a torrent added directly that holds a file DMM could not place is never removed by
    /// dedup, however much better another torrent serves every copy it holds: a film's torrent
    /// with a home video placed on nothing, and a show's pack with a special that maps to no
    /// episode. Without that file each goes.
    #[test]
    fn a_hand_added_torrent_with_a_file_dmm_could_not_place_is_never_removed() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, film_file, unplaced};
        let hand = |extra: Vec<crate::torrents::FileRecord>| {
            let mut files = vec![with_quality(
                film_file("Skyfall.720p.mkv", 4 * GB, SKYFALL),
                qs(720, 3_000, 1),
            )];
            files.extend(extra);
            added_directly(vec![film_title(SKYFALL)], files)
        };
        let sky = || films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]);
        let skyfall = [movie(SKYFALL)];
        let home_video = || vec![unplaced("Home.Video.mkv", GB)];
        assert!(dedup(
            &recs(vec![("hand", hand(home_video())), ("sky", sky())]),
            &skyfall,
            &[]
        )
        .is_empty());
        assert_eq!(
            dedup(
                &recs(vec![("hand", hand(vec![])), ("sky", sky())]),
                &skyfall,
                &[]
            ),
            vec!["hand"],
            "control: without the home video"
        );

        let bb = [(MediaType::Show, BREAKING_BAD)];
        let better = || {
            bb_pack(
                Origin::AddedDirectly,
                eps(1, 1, 2),
                qs(1080, 6_000, 1),
                vec![],
            )
        };
        let special = || {
            vec![beside(
                "BB/Special.mkv",
                GB,
                MediaKind::Series,
                BREAKING_BAD,
            )]
        };
        let pack = |extra| {
            bb_pack(
                Origin::AddedDirectly,
                eps(1, 1, 2),
                qs(720, 3_000, 1),
                extra,
            )
        };
        assert!(dedup(
            &recs(vec![("pack", pack(special())), ("better", better())]),
            &bb,
            &[]
        )
        .is_empty());
        assert_eq!(
            dedup(
                &recs(vec![("pack", pack(vec![])), ("better", better())]),
                &bb,
                &[]
            ),
            vec!["pack"],
            "control: without the special"
        );
    }

    /// Rule 31: a smaller file of a film beside the film's copy is not a file DMM could not place,
    /// so a hand-added torrent that holds the film twice goes for a better copy.
    #[test]
    fn one_that_holds_the_same_film_twice_can_be() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, film_file};
        let hand = added_directly(
            vec![film_title(SKYFALL)],
            vec![
                with_quality(
                    film_file("Skyfall.720p.mkv", 4 * GB, SKYFALL),
                    qs(720, 3_000, 1),
                ),
                with_quality(
                    beside(
                        "Skyfall.2012.Alternate.Cut.720p.mkv",
                        3 * GB,
                        MediaKind::Movie,
                        SKYFALL,
                    ),
                    qs(720, 3_000, 1),
                ),
            ],
        );
        assert!(!crate::keeping::protected(&hand, &[]));
        let records = recs(vec![
            ("hand", hand),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert_eq!(dedup(&records, &[movie(SKYFALL)], &[]), vec!["hand"]);
    }

    /// Ruling 23: a hand-added torrent DMM read as one film, with another video of feature length
    /// beside it, is a set DMM could not split, and dedup never removes it for a better copy of its
    /// film, whether or not the film is kept. With the other video one byte under the floor it is
    /// a film with an extra, and goes.
    #[test]
    fn dedup_keeps_an_unsplit_set_though_a_better_copy_of_its_film_exists() {
        use crate::acquire::FEATURE_MIN_BYTES;
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{added_directly, beside, film_file};
        let set = |other: u64| {
            added_directly(
                vec![film_title(SKYFALL)],
                vec![
                    with_quality(
                        film_file("Bond/Skyfall.720p.mkv", 4 * GB, SKYFALL),
                        qs(720, 3_000, 1),
                    ),
                    beside("Bond/Spectre.720p.mkv", other, MediaKind::Movie, SKYFALL),
                ],
            )
        };
        let sky = || films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]);
        for kept in [&[movie(SKYFALL)][..], &[][..]] {
            assert!(
                dedup(
                    &recs(vec![("set", set(FEATURE_MIN_BYTES)), ("sky", sky())]),
                    kept,
                    &[]
                )
                .is_empty(),
                "kept: {kept:?}"
            );
            assert_eq!(
                dedup(
                    &recs(vec![("set", set(FEATURE_MIN_BYTES - 1)), ("sky", sky())]),
                    kept,
                    &[]
                ),
                vec!["set"],
                "control, kept: {kept:?}"
            );
        }
    }

    /// Rule 19 of the re-match design: a hand-added copy of Skyfall whose 1.4 GB making-of a
    /// person set to "Not a film or an episode" is no set DMM could not split and holds no file DMM
    /// could not place, so dedup removes it for a better copy of Skyfall, as it would a plain copy.
    /// Without the correction it stays.
    #[test]
    fn dedup_removes_a_copy_whose_large_extra_a_person_set_to_nothing() {
        use crate::corrections::{fixtures::correction, AllCorrections};
        use crate::torrents::fixtures::{added_directly, film_file, unplaced};
        use crate::torrents::Placement;
        const MAKING_OF: &str = "Skyfall/Behind.The.Scenes.mkv";
        let corrected = added_directly(
            vec![film_title(SKYFALL)],
            vec![
                with_quality(
                    film_file("Skyfall/Skyfall.720p.mkv", 4 * GB, SKYFALL),
                    qs(720, 3_000, 1),
                ),
                unplaced(MAKING_OF, 1_400_000_000),
            ],
        );
        let records = recs(vec![
            ("corrected", corrected),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        let set_to_nothing = AllCorrections {
            by_hash: [(
                "corrected".to_string(),
                vec![correction(
                    MAKING_OF,
                    1_400_000_000,
                    Placement::Film { tmdb_id: SKYFALL },
                    Placement::Nothing { beside: None },
                )],
            )]
            .into(),
            ..AllCorrections::default()
        };
        let listing = listing_of(&records);
        let removed_with = |corrections: &AllCorrections| {
            removed(&plan_dedup(
                &records,
                &[movie(SKYFALL)].into_iter().collect(),
                &hset(&["corrected", "sky"]),
                &[],
                &files_of(&listing),
                &default_prefs(),
                corrections,
            ))
        };
        assert_eq!(removed_with(&set_to_nothing), vec!["corrected"]);
        assert!(
            removed_with(&AllCorrections::default()).is_empty(),
            "control: uncorrected, it is a set DMM could not split"
        );
    }

    /// Rule 31: a torrent DMM fetched has no such protection. A fetched pack with a special that
    /// maps to no episode goes for a better pack of its episodes, and a fetched film with a file
    /// placed on nothing goes for a better copy of the film.
    #[test]
    fn a_fetched_pack_with_an_unplaced_file_can_be() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{beside, fetched, film_file, unplaced};
        let special = vec![beside(
            "BB/Special.mkv",
            GB,
            MediaKind::Series,
            BREAKING_BAD,
        )];
        let pack = bb_pack(Origin::Fetched, eps(1, 1, 2), qs(720, 3_000, 1), special);
        assert!(!crate::keeping::protected(&pack, &[]));
        let records = recs(vec![
            ("pack", pack),
            (
                "better",
                bb_pack(
                    Origin::AddedDirectly,
                    eps(1, 1, 2),
                    qs(1080, 6_000, 1),
                    vec![],
                ),
            ),
        ]);
        assert_eq!(
            dedup(&records, &[(MediaType::Show, BREAKING_BAD)], &[]),
            vec!["pack"]
        );

        let skyfall = film_title(SKYFALL);
        let film = fetched(
            &skyfall,
            vec![skyfall.clone()],
            vec![
                with_quality(
                    film_file("Skyfall.720p.mkv", 4 * GB, SKYFALL),
                    qs(720, 3_000, 1),
                ),
                unplaced("Home.Video.mkv", GB),
            ],
        );
        let records = recs(vec![
            ("film", film),
            (
                "sky",
                films(Origin::AddedDirectly, &[(SKYFALL, qs(2160, 8_000, 1))]),
            ),
        ]);
        assert_eq!(dedup(&records, &[movie(SKYFALL)], &[]), vec!["film"]);
    }

    /// Rules 12, 30 and 31: a file whose name carries no episode code counts by where it is placed.
    /// Placed on its episode (an absolute-numbered single, `[Group] Show - 12 (720p).mkv`, mapped
    /// to S01E12), it is that episode's copy, and its torrent goes for a better copy of the episode
    /// however it arrived. Placed beside the show, it is no episode's copy: such a torrent holds no
    /// duplicate, and added directly it is protected as well.
    #[test]
    fn a_file_with_no_episode_code_counts_by_where_it_is_placed() {
        use crate::scraper::MediaKind;
        use crate::torrents::fixtures::{beside, episode_file};
        const NAME: &str = "[Group] Show - 12 (720p) [ABCD1234].mkv";
        let better = || {
            bb_pack(
                Origin::AddedDirectly,
                vec![(1, 12)],
                qs(1080, 6_000, 1),
                vec![],
            )
        };
        let bb = [(MediaType::Show, BREAKING_BAD)];
        for origin in [Origin::Fetched, Origin::AddedDirectly] {
            let on_its_episode = with_quality(
                episode_file(NAME, GB, BREAKING_BAD, &[(1, 12)]),
                qs(720, 3_000, 1),
            );
            let records = recs(vec![
                (
                    "single",
                    bb_pack(origin, vec![], qs(720, 3_000, 1), vec![on_its_episode]),
                ),
                ("better", better()),
            ]);
            assert_eq!(dedup(&records, &bb, &[]), vec!["single"], "{origin:?}");

            let beside_the_show = with_quality(
                beside(NAME, GB, MediaKind::Series, BREAKING_BAD),
                qs(720, 3_000, 1),
            );
            let records = recs(vec![
                (
                    "single",
                    bb_pack(origin, vec![], qs(720, 3_000, 1), vec![beside_the_show]),
                ),
                ("better", better()),
            ]);
            assert!(dedup(&records, &bb, &[]).is_empty(), "{origin:?}");
        }
    }

    /// The other way round: a copy whose code-less file is placed on S01E12 covers that episode at
    /// its file's quality, so a worse coded copy of it is redundant.
    #[test]
    fn plan_dedup_counts_an_engine_codeless_single_as_coverage() {
        use crate::torrents::fixtures::episode_file;
        let single = |origin, name: &str, quality| {
            let file = with_quality(episode_file(name, GB, BREAKING_BAD, &[(1, 12)]), quality);
            bb_pack(origin, vec![], qs(0, 0, 0), vec![file])
        };
        let records = recs(vec![
            (
                "a",
                single(
                    Origin::Fetched,
                    "[Group] Show - 12 (1080p) [ABCD1234].mkv",
                    qs(1080, 6_000, 1),
                ),
            ),
            (
                "b",
                single(
                    Origin::AddedDirectly,
                    "Show.S01E12.720p.WEB.mkv",
                    qs(720, 3_000, 1),
                ),
            ),
        ]);
        assert_eq!(
            removed(&plan(&records, &hset(&["a", "b"]), &hset(&[]))),
            vec!["b".to_string()]
        );
    }

    /// A copy whose torrent and file name carry `name`, as `plan_dedup` reads it from `files`.
    fn named_copy(hash: &str, torrent_name: &str, paths: &[&str]) -> crate::rd_client::TorrentInfo {
        crate::rd_client::TorrentInfo {
            hash: hash.into(),
            filename: torrent_name.into(),
            status: "downloaded".into(),
            files: paths
                .iter()
                .enumerate()
                .map(|(i, path)| crate::rd_client::TorrentFile {
                    id: i as u32,
                    path: (*path).into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Dedup applies the selection planner's audio-language test: a copy tagged only with audio
    /// languages other than the title's (`AUDIO_LANGUAGE` resolved for the title, as acquisition
    /// resolves it) never takes a film's keep slot from a right-language copy, so the right-language
    /// copy is not deleted in favour of a better-ranked dub (the VFS would then serve the dub, and
    /// nothing brings the original back). A dub that ranks no higher is removed in favour of it.
    /// Under the default `AUDIO_LANGUAGE=original`, a title with no recorded language is planned as
    /// before.
    #[test]
    fn plan_dedup_never_removes_a_right_language_movie_copy_for_a_dub() {
        use crate::torrents::fixtures::{added_directly, film_file};
        let record = |path: &str, quality, original_language: Option<&str>| {
            let title = crate::torrents::HeldTitle {
                original_language: original_language.map(str::to_string),
                spoken_languages: Some(vec![]),
                ..film_title(1)
            };
            added_directly(
                vec![title],
                vec![with_quality(film_file(path, 2 * GB, 1), quality)],
            )
        };
        let eng = named_copy(
            "eng",
            "Movie.2020.1080p.WEB-DL",
            &["Movie.2020.1080p.WEB-DL.mkv"],
        );
        let rus = named_copy(
            "rus",
            "Movie.2020.2160p.BluRay.RUS",
            &["Movie.2020.2160p.BluRay.RUS.mkv"],
        );
        let files: HashMap<String, &crate::rd_client::TorrentInfo> =
            [("eng".to_string(), &eng), ("rus".to_string(), &rus)]
                .into_iter()
                .collect();
        let plan = |dub_quality, original_language| {
            let records = recs(vec![
                (
                    "eng",
                    record(
                        "Movie.2020.1080p.WEB-DL.mkv",
                        qs(1080, 3_000, 1),
                        original_language,
                    ),
                ),
                (
                    "rus",
                    record("Movie.2020.2160p.BluRay.RUS.mkv", dub_quality, None),
                ),
            ]);
            removed(&plan_dedup(
                &records,
                &every_title(&records),
                &hset(&["eng", "rus"]),
                &[],
                &files,
                &default_prefs(),
                &Default::default(),
            ))
        };
        assert!(
            plan(qs(2160, 6_000, 9), Some("en")).is_empty(),
            "the English copy is kept beside the better-ranked Russian dub"
        );
        assert_eq!(
            plan(qs(720, 3_000, 9), Some("en")),
            vec!["rus".to_string()],
            "a dub ranked lower is removed in favour of the English copy"
        );
        assert_eq!(
            plan(qs(2160, 6_000, 9), None),
            vec!["eng".to_string()],
            "control: no recorded language, so no copy reads as wrong-language"
        );
    }

    /// The show half: a pack tagged only with another audio language never makes a right-language
    /// single redundant, however it ranks; the same pack with no language tag does.
    #[test]
    fn plan_dedup_never_lets_a_dub_pack_make_a_right_language_single_redundant() {
        use crate::torrents::fixtures::{added_directly, episode_file, fetched, show};
        let english = crate::torrents::HeldTitle {
            spoken_languages: Some(vec![]),
            ..show(7, "Show", "2010")
        };
        let untold = crate::torrents::HeldTitle {
            original_language: None,
            ..english.clone()
        };
        let single_record = fetched(
            &english,
            vec![english.clone()],
            vec![with_quality(
                episode_file("Show.S01E01.720p.WEB.mkv", 2 * GB, 7, &[(1, 1)]),
                qs(720, 3_000, 1),
            )],
        );
        let single = named_copy(
            "single",
            "Show.S01E01.720p.WEB",
            &["Show.S01E01.720p.WEB.mkv"],
        );
        let removed_beside = |pack_name: &str| {
            let paths = [
                format!("{pack_name}/Show.S01E01.1080p.BluRay.mkv"),
                format!("{pack_name}/Show.S01E02.1080p.BluRay.mkv"),
            ];
            let pack_record = added_directly(
                vec![untold.clone()],
                paths
                    .iter()
                    .zip([(1, 1), (1, 2)])
                    .map(|(path, ep)| {
                        with_quality(episode_file(path, 2 * GB, 7, &[ep]), qs(1080, 6_000, 9))
                    })
                    .collect(),
            );
            let pack = named_copy(
                "pack",
                pack_name,
                &paths.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            let files: HashMap<String, &crate::rd_client::TorrentInfo> =
                [("pack".to_string(), &pack), ("single".to_string(), &single)]
                    .into_iter()
                    .collect();
            let records = recs(vec![
                ("single", single_record.clone()),
                ("pack", pack_record),
            ]);
            removed(&plan_dedup(
                &records,
                &every_title(&records),
                &hset(&["pack", "single"]),
                &slots_on(&hset(&["single"])),
                &files,
                &default_prefs(),
                &Default::default(),
            ))
        };
        assert!(
            removed_beside("Show.S01.1080p.BluRay.RUS").is_empty(),
            "a Russian-only pack never makes the English single redundant"
        );
        assert_eq!(
            removed_beside("Show.S01.1080p.BluRay"),
            vec!["single".to_string()],
            "control: an untagged pack covers the single at a better rank"
        );
    }

    /// Of two equal dubs that both outrank the right-language copy, one goes: each serves the
    /// film as well as the other, dub for dub. The right-language copy stays beside the other.
    #[test]
    fn of_two_equal_dubs_beside_the_original_one_goes() {
        use crate::torrents::fixtures::{added_directly, film_file};
        let record = |path: &str, quality, original_language: Option<&str>| {
            let title = crate::torrents::HeldTitle {
                original_language: original_language.map(str::to_string),
                spoken_languages: Some(vec![]),
                ..film_title(1)
            };
            added_directly(
                vec![title],
                vec![with_quality(film_file(path, 2 * GB, 1), quality)],
            )
        };
        const RUS: &str = "Movie.2020.2160p.BluRay.RUS.mkv";
        let eng = named_copy(
            "eng",
            "Movie.2020.720p.WEB-DL",
            &["Movie.2020.720p.WEB-DL.mkv"],
        );
        let rus1 = named_copy("rus1", "Movie.2020.2160p.BluRay.RUS", &[RUS]);
        let rus2 = named_copy("rus2", "Movie.2020.2160p.BluRay.RUS", &[RUS]);
        let files: HashMap<String, &crate::rd_client::TorrentInfo> = [
            ("eng".to_string(), &eng),
            ("rus1".to_string(), &rus1),
            ("rus2".to_string(), &rus2),
        ]
        .into_iter()
        .collect();
        let records = recs(vec![
            (
                "eng",
                record("Movie.2020.720p.WEB-DL.mkv", qs(720, 3_000, 1), Some("en")),
            ),
            ("rus1", record(RUS, qs(2160, 6_000, 9), None)),
            ("rus2", record(RUS, qs(2160, 6_000, 9), None)),
        ]);
        let plan = plan_dedup(
            &records,
            &every_title(&records),
            &hset(&["eng", "rus1", "rus2"]),
            &[],
            &files,
            &default_prefs(),
            &Default::default(),
        );
        assert_eq!(removed(&plan), vec!["rus2"]);
    }

    #[test]
    fn plan_dedup_movie_keeps_highest_quality_removes_rest() {
        use crate::scraper::MediaKind;
        let owned = vec![
            (
                "a".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(100)),
            ),
            (
                "b".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], None),
            ),
            (
                "c".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(50)),
            ),
        ];
        let plan = plan(&owned, &hset(&["a", "b", "c"]), &hset(&[]));
        assert_eq!(
            removed(&plan),
            vec!["b", "c"],
            "the highest-score hash, a, is kept"
        );
    }

    #[test]
    fn plan_dedup_movie_prefers_currently_served_only_among_equal_quality() {
        use crate::scraper::MediaKind;
        // Quality outranks `selected`: a better copy (higher score at the same resolution + tier) is
        // kept over the served one…
        let owned = vec![
            (
                "served".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(10)),
            ),
            (
                "better".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(99)),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["served", "better"]), &hset(&["served"]));
        assert_eq!(removed(&plan_), vec!["served"], "quality first");
        // …while between EQUAL-quality copies the served one is kept (no needless playback churn),
        // even though the other sorts first by hash.
        let owned = vec![
            (
                "aother".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(10)),
            ),
            (
                "zserved".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(10)),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["aother", "zserved"]), &hset(&["zserved"]));
        assert_eq!(removed(&plan_), vec!["aother"]);
    }

    /// Rule 56 of the torrent-holds-files design: how a copy arrived plays no part in dedup. A film
    /// copy DMM fetched that ranks below the kept copy is removed with the other worse duplicate,
    /// which was added directly.
    #[test]
    fn dedup_removes_a_worse_duplicate_whatever_way_it_arrived() {
        use crate::scraper::MediaKind;
        let mut fetched = dedup_torrent(MediaKind::Movie, 1, vec![], Some(10));
        fetched.origin = Origin::Fetched;
        let owned = vec![
            ("fetched".to_string(), fetched),
            (
                "mir1".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(999)),
            ),
            (
                "mir2".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(1)),
            ),
        ];
        let plan = plan(
            &owned,
            &hset(&["fetched", "mir1", "mir2"]),
            &hset(&["mir1"]),
        );
        assert_eq!(removed(&plan), vec!["fetched", "mir2"]);
    }

    /// Rule 56, for a show: a pack DMM fetched that another pack covers in full is
    /// removed: behind a pack that sorts before it, and also when its score sorts it first, ahead
    /// of a pack of the same quality that holds one episode more.
    #[test]
    fn dedup_removes_a_covered_show_pack_whatever_way_it_arrived() {
        use crate::scraper::MediaKind;
        let fetched_pack = |score| {
            let mut pack = dedup_torrent(MediaKind::Series, 1, vec![(1, 1), (1, 2)], Some(score));
            pack.origin = Origin::Fetched;
            pack
        };
        let wide = |score| {
            dedup_torrent(
                MediaKind::Series,
                1,
                vec![(1, 1), (1, 2), (1, 3)],
                Some(score),
            )
        };
        for (fetched_score, wide_score, pass) in
            [(10, 999, "sorted after"), (999, 10, "sorted first")]
        {
            let owned = vec![
                ("fetched".to_string(), fetched_pack(fetched_score)),
                ("wide".to_string(), wide(wide_score)),
            ];
            let plan = plan(&owned, &hset(&["fetched", "wide"]), &hset(&[]));
            assert_eq!(removed(&plan), vec!["fetched"], "{pass}");
        }
    }

    #[test]
    fn plan_dedup_show_pack_supersedes_redundant_single() {
        use crate::scraper::MediaKind;
        let owned = vec![
            (
                "pack".to_string(),
                dedup_torrent(MediaKind::Series, 2, vec![(1, 1), (1, 2), (1, 3)], Some(10)),
            ),
            (
                "single".to_string(),
                dedup_torrent(MediaKind::Series, 2, vec![(1, 1)], Some(5)),
            ),
        ];
        let plan = plan(&owned, &hset(&["pack", "single"]), &hset(&[]));
        assert_eq!(
            removed(&plan),
            vec!["single"],
            "the single is fully covered by the pack → redundant"
        );
    }

    #[test]
    fn plan_dedup_show_reclaims_a_higher_priority_subset_covered_by_a_lower_priority_pack() {
        use crate::scraper::MediaKind;
        // Regression guard: a higher-SCORE single sorts BEFORE its lower-score covering pack. The
        // single (fully covered by the pack) must still go rather than stay as a permanent missed
        // dedup, and the pack, the only copy of E2, stays.
        let owned = vec![
            (
                "single".to_string(),
                dedup_torrent(MediaKind::Series, 7, vec![(1, 1)], Some(100)),
            ),
            (
                "pack".to_string(),
                dedup_torrent(MediaKind::Series, 7, vec![(1, 1), (1, 2)], Some(50)),
            ),
        ];
        let plan = plan(&owned, &hset(&["single", "pack"]), &hset(&[]));
        assert_eq!(
            removed(&plan),
            vec!["single"],
            "the higher-priority subset single is reclaimed (order-independent redundancy)"
        );
    }

    #[test]
    fn plan_dedup_show_keeps_a_mutually_covering_cycle_minus_the_redundant() {
        use crate::scraper::MediaKind;
        // A⊆B∪C, B⊆A∪C, C⊆A∪B — dedup must NOT strip all three (that would lose coverage); it
        // drops only the lowest-priority redundant one and keeps a covering set.
        let owned = vec![
            (
                "a".to_string(),
                dedup_torrent(MediaKind::Series, 8, vec![(1, 1), (1, 2)], Some(30)),
            ),
            (
                "b".to_string(),
                dedup_torrent(MediaKind::Series, 8, vec![(1, 2), (1, 3)], Some(20)),
            ),
            (
                "c".to_string(),
                dedup_torrent(MediaKind::Series, 8, vec![(1, 1), (1, 3)], Some(10)),
            ),
        ];
        let plan = plan(&owned, &hset(&["a", "b", "c"]), &hset(&[]));
        // Coverage of the KEPT set must remain {(1,1),(1,2),(1,3)} — never lose an episode.
        let kept: std::collections::HashSet<&str> = owned
            .iter()
            .map(|(h, _)| h.as_str())
            .filter(|h| !plan.remove.iter().any(|r| r == h))
            .collect();
        let mut covered = std::collections::HashSet::new();
        for (h, r) in &owned {
            if kept.contains(h.as_str()) {
                covered.extend(r.episodes_of(8));
            }
        }
        assert!(
            [(1, 1), (1, 2), (1, 3)].iter().all(|e| covered.contains(e)),
            "the kept set must still cover every episode, got kept {kept:?}"
        );
        assert_eq!(
            removed(&plan),
            vec!["c"],
            "only the lowest-priority one goes"
        );
    }

    /// Rules 30 and 31: complementary episode sets are NOT duplicates, so both packs stay. So does a
    /// pack whose files all sit beside the show with no episode read (rule 42), even when a better
    /// pack holds every episode: it holds no copy of an episode, so no duplicate, and when it was
    /// added directly its files are ones DMM could not place.
    #[test]
    fn plan_dedup_show_keeps_complementary_packs_and_one_with_no_episode_read() {
        use crate::scraper::MediaKind;
        let unknown = |origin| qrec(MediaKind::Series, 3, vec![], None, origin);
        let owned = vec![
            (
                "a".to_string(),
                dedup_torrent(MediaKind::Series, 3, vec![(1, 1), (1, 2)], Some(10)),
            ),
            (
                "b".to_string(),
                dedup_torrent(MediaKind::Series, 3, vec![(1, 3), (1, 4)], Some(10)),
            ),
            ("hand".to_string(), unknown(Origin::AddedDirectly)),
            ("fetched".to_string(), unknown(Origin::Fetched)),
        ];
        let all = hset(&["a", "b", "hand", "fetched"]);
        assert!(
            plan(&owned, &all, &hset(&[])).remove.is_empty(),
            "complementary packs + unknown-coverage packs yield no removals"
        );

        let mut with_a_full_pack = owned.clone();
        with_a_full_pack.push((
            "full".to_string(),
            qrec(
                MediaKind::Series,
                3,
                eps(1, 1, 4),
                Some(qs(1080, 8_000, 1)),
                Origin::AddedDirectly,
            ),
        ));
        assert_eq!(
            removed(&plan(
                &with_a_full_pack,
                &hset(&["a", "b", "hand", "fetched", "full"]),
                &hset(&[])
            )),
            vec!["a", "b"]
        );
    }

    #[test]
    fn fresh_dedup_groups_flags_recently_staged_titles_only() {
        use crate::scraper::MediaKind;
        // A title with a record added "now" is fresh (an upgrade stage may be in flight → skip dedup);
        // a title whose records are all older than the idle window is not.
        let mut staged = dedup_torrent(MediaKind::Movie, 100, vec![], Some(10));
        staged.added_at = 10_000; // "now"
        let mut old = dedup_torrent(MediaKind::Movie, 200, vec![], Some(10));
        old.added_at = 1; // long ago
                          // A set recorded "now": every title it holds is fresh.
        let set = crate::torrents::TorrentRecord {
            added_at: 10_000,
            ..films(
                Origin::AddedDirectly,
                &[(300, qs(1080, 6_000, 1)), (400, qs(1080, 6_000, 1))],
            )
        };
        let owned = vec![
            ("a".to_string(), staged),
            ("b".to_string(), old),
            ("c".to_string(), set),
        ];
        let fresh = fresh_dedup_groups(&owned, /*now*/ 10_100, /*idle_secs*/ 300);
        assert!(
            fresh.contains(&(MediaType::Movie, 100)),
            "a title staged within the idle window is fresh"
        );
        assert!(
            !fresh.contains(&(MediaType::Movie, 200)),
            "a title untouched for longer than the idle window is not fresh"
        );
        assert!(
            fresh.contains(&(MediaType::Movie, 300)) && fresh.contains(&(MediaType::Movie, 400))
        );
    }

    #[test]
    fn plan_dedup_keeps_the_better_copy_whether_mirror_or_engine() {
        use crate::scraper::MediaKind;
        // Pre-existing account-mirror copies (empty provenance) get NO dedup protection: the better
        // copy is kept whichever side it is on.
        let mirror = |q| qrec(MediaKind::Movie, 1, vec![], q, Origin::AddedDirectly);
        let engine = |q| qrec(MediaKind::Movie, 1, vec![], q, Origin::Fetched);
        let both = hset(&["mirror", "engine"]);
        // A pre-existing WEB copy loses to a better engine REMUX…
        let owned = vec![
            (
                "mirror".to_string(),
                mirror(Some(qs(1080, 3_000, 1_113_000))),
            ),
            (
                "engine".to_string(),
                engine(Some(qs(1080, 8_000, 1_118_000))),
            ),
        ];
        let plan_ = plan(&owned, &both, &hset(&["mirror"]));
        assert_eq!(removed(&plan_), vec!["mirror"]);
        // …and a pre-existing REMUX beats a worse engine WEB copy.
        let owned = vec![
            (
                "mirror".to_string(),
                mirror(Some(qs(1080, 8_000, 1_118_000))),
            ),
            (
                "engine".to_string(),
                engine(Some(qs(1080, 3_000, 1_113_000))),
            ),
        ];
        let plan_ = plan(&owned, &both, &hset(&["engine"]));
        assert_eq!(removed(&plan_), vec!["engine"]);
        // A pre-existing copy with NO recorded quality is unknown — below any known quality, even a
        // lower resolution.
        let owned = vec![
            ("mirror".to_string(), mirror(None)),
            (
                "engine".to_string(),
                engine(Some(qs(720, 3_000, 1_075_000))),
            ),
        ];
        let plan_ = plan(&owned, &both, &hset(&["mirror"]));
        assert_eq!(removed(&plan_), vec!["mirror"], "known before unknown");
    }

    #[test]
    fn plan_dedup_show_quality_outranks_currently_served() {
        use crate::scraper::MediaKind;
        // Two packs with IDENTICAL coverage: the higher-tier one is kept even though the other is
        // the one being served (removal is idle-gated and the slots re-derive from the kept pack).
        let pack = |q| qrec(MediaKind::Series, 2, eps(1, 1, 2), q, Origin::Fetched);
        let owned = vec![
            ("served".to_string(), pack(Some(qs(1080, 3_000, 1_113_000)))),
            ("better".to_string(), pack(Some(qs(1080, 6_000, 1_116_000)))),
        ];
        let plan_ = plan(&owned, &hset(&["served", "better"]), &hset(&["served"]));
        assert_eq!(removed(&plan_), vec!["served"]);
        // Equal quality (same rank AND score): the served pack is kept.
        let owned = vec![
            ("aother".to_string(), pack(Some(qs(1080, 6_000, 1_116_000)))),
            (
                "zserved".to_string(),
                pack(Some(qs(1080, 6_000, 1_116_000))),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["aother", "zserved"]), &hset(&["zserved"]));
        assert_eq!(removed(&plan_), vec!["aother"]);
    }

    #[test]
    fn plan_dedup_show_episode_count_tiebreak_keeps_larger_pack() {
        use crate::scraper::MediaKind;
        // The number of copies a torrent holds (for a pack, its episodes) is the keep-priority axis
        // BELOW quality rank, score and currently-served, and ABOVE the lexicographic hash
        // tie-break. Three packs equal on all of those: "aaa" (E1, E2), "bbb" (E2, E3) and "zzz"
        // (E1-E3). The lowest priority goes first. With the episode-count axis that is "bbb", then
        // "aaa", each covered by "zzz", which then holds the only copies left. Without it the hash
        // order takes "zzz" first, covered between the other two, and they then each hold an
        // episode no other pack left serves. The two outcomes differ, so this isolates the axis.
        let owned = vec![
            (
                "aaa".to_string(),
                dedup_torrent(MediaKind::Series, 7, vec![(1, 1), (1, 2)], Some(10)),
            ),
            (
                "bbb".to_string(),
                dedup_torrent(MediaKind::Series, 7, vec![(1, 2), (1, 3)], Some(10)),
            ),
            (
                "zzz".to_string(),
                dedup_torrent(MediaKind::Series, 7, vec![(1, 1), (1, 2), (1, 3)], Some(10)),
            ),
        ];
        let plan = plan(&owned, &hset(&["aaa", "bbb", "zzz"]), &hset(&[]));
        assert_eq!(
            removed(&plan),
            vec!["aaa".to_string(), "bbb".to_string()],
            "the pack with the most episodes is kept (episode-count tie-break beats the hash \
             order); the smaller packs, both covered by it at equal quality, are removed"
        );
    }

    #[test]
    fn plan_dedup_ignores_absent_hashes_and_singletons() {
        use crate::scraper::MediaKind;
        let owned = vec![
            (
                "a".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(10)),
            ),
            (
                "b".to_string(),
                dedup_torrent(MediaKind::Movie, 1, vec![], Some(5)),
            ),
        ];
        // Only `a` is present → no duplicate to act on (`b` is already gone from the provider).
        let plan = plan(&owned, &hset(&["a"]), &hset(&[]));
        assert!(plan.remove.is_empty());
    }

    /// Replay of the 2026-11-11 incident: five titles where the old planner's second sweep deleted a
    /// BETTER copy because a worse one covered its episodes (the per-title data — origin,
    /// `provides`, recorded quality, served slots — is the live library's at the time, but the
    /// titles, TMDB ids and 8-char hash prefixes are made up, in the same relative order). Under
    /// the quality-first keep-priority, removing a copy only where another serves every film or
    /// episode of it at the same or better quality, none of those removals happens.
    #[test]
    fn plan_dedup_incident_replay_keeps_every_better_copy() {
        use crate::scraper::MediaKind::Series;
        let fetched = || Origin::Fetched;
        let mirror = || Origin::AddedDirectly;
        let q = |res: u16, tier: i64, score: i64, unverified: bool| {
            Some(crate::release::QualitySummary {
                unverified,
                ..qs(res, tier, score)
            })
        };
        let show_b_pack: Vec<(u32, u32)> = (1..=4)
            .flat_map(|s| eps(s, 1, 10))
            .chain(eps(5, 1, 10))
            .chain(eps(6, 1, 13))
            .collect();
        let mut show_c_s1_web = eps(1, 1, 17);
        show_c_s1_web.extend(eps(1, 19, 22));
        let owned: Vec<(String, crate::torrents::TorrentRecord)> = vec![
            // Show A (tmdb 900500): English 1080p WEB singles E01–E03 + the Russian SD .avi pack E01–E04.
            (
                "0c000000",
                qrec(
                    Series,
                    900500,
                    eps(1, 1, 4),
                    q(0, 3_000, 1_003_002, true),
                    fetched(),
                ),
            ),
            (
                "c0000000",
                qrec(
                    Series,
                    900500,
                    vec![(1, 3)],
                    q(1080, 3_000, 1_118_222, false),
                    fetched(),
                ),
            ),
            (
                "30000000",
                qrec(
                    Series,
                    900500,
                    vec![(1, 2)],
                    q(1080, 3_000, 1_118_302, false),
                    fetched(),
                ),
            ),
            (
                "b4000000",
                qrec(
                    Series,
                    900500,
                    vec![(1, 1)],
                    q(1080, 3_000, 1_118_328, false),
                    fetched(),
                ),
            ),
            // A mirror copy of E01 that had already left the account (absent → ignored).
            (
                "6c000000",
                qrec(
                    Series,
                    900500,
                    vec![(1, 1)],
                    q(1080, 3_000, 1_113_000, false),
                    mirror(),
                ),
            ),
            // Show B (tmdb 900200): S06 1080p REMUX + the S01–S06 1080p BluRay pack.
            (
                "60000000",
                qrec(
                    Series,
                    900200,
                    show_b_pack,
                    q(1080, 6_000, 1_122_052, false),
                    fetched(),
                ),
            ),
            (
                "cc000000",
                qrec(
                    Series,
                    900200,
                    eps(6, 1, 13),
                    q(1080, 8_000, 1_123_016, false),
                    fetched(),
                ),
            ),
            // Show C (tmdb 900100): a WEB copy (resolution untagged) + an untagged .avi pack.
            ("78000000", {
                let mut all = eps(1, 1, 22);
                all.extend(eps(2, 1, 13));
                qrec(Series, 900100, all, q(0, 0, 1_000_022, true), fetched())
            }),
            (
                "e4000000",
                qrec(
                    Series,
                    900100,
                    show_c_s1_web,
                    q(0, 3_000, 1_005_022, false),
                    fetched(),
                ),
            ),
            // Show D (tmdb 900400): S03E01–07 1080p WEB + unknown-quality copies.
            (
                "54000000",
                qrec(Series, 900400, eps(2, 1, 5), None, mirror()),
            ),
            (
                "d8000000",
                qrec(
                    Series,
                    900400,
                    eps(1, 1, 5),
                    q(1080, 0, 1_115_200, false),
                    fetched(),
                ),
            ),
            (
                "84000000",
                qrec(
                    Series,
                    900400,
                    vec![(2, 7)],
                    q(1080, 3_000, 1_113_434, false),
                    fetched(),
                ),
            ),
            (
                "24000000",
                qrec(
                    Series,
                    900400,
                    vec![(2, 6)],
                    q(1080, 3_000, 1_113_220, false),
                    fetched(),
                ),
            ),
            (
                "18000000",
                qrec(
                    Series,
                    900400,
                    eps(3, 1, 8),
                    q(720, 0, 1_079_004, false),
                    fetched(),
                ),
            ),
            (
                "48000000",
                qrec(
                    Series,
                    900400,
                    eps(3, 1, 7),
                    q(1080, 3_000, 1_118_022, false),
                    fetched(),
                ),
            ),
            ("90000000", qrec(Series, 900400, vec![], None, mirror())), // absent
            // Show E (tmdb 900300): pre-existing S01 + S03 1080p REMUX + the S01–S03 BluRay pack.
            ("3c000000", {
                let all: Vec<(u32, u32)> = (1..=3).flat_map(|s| eps(s, 1, 10)).collect();
                qrec(
                    Series,
                    900300,
                    all,
                    q(1080, 6_000, 1_121_274, false),
                    fetched(),
                )
            }),
            (
                "a8000000",
                qrec(
                    Series,
                    900300,
                    eps(1, 1, 10),
                    q(1080, 8_000, 1_118_000, false),
                    mirror(),
                ),
            ),
            (
                "9c000000",
                qrec(
                    Series,
                    900300,
                    eps(3, 1, 10),
                    q(1080, 8_000, 1_118_000, false),
                    mirror(),
                ),
            ),
        ]
        .into_iter()
        .map(|(h, r)| (h.to_string(), r))
        .collect();
        let present: std::collections::HashSet<String> = owned
            .iter()
            .map(|(h, _)| h.clone())
            .filter(|h| h != "6c000000" && h != "90000000")
            .collect();
        // Every engine copy served at least one slot; the mirror copies served none.
        let selected: std::collections::HashSet<String> = owned
            .iter()
            .filter(|(_, r)| r.origin == Origin::Fetched)
            .map(|(h, _)| h.clone())
            .collect();
        let rm = removed(&plan(&owned, &present, &selected));
        // What the old planner deleted, per title.
        for (title, deleted) in [
            ("Show A", &["c0000000", "30000000", "b4000000"][..]),
            ("Show B", &["cc000000"][..]),
            ("Show C", &["e4000000"][..]),
            ("Show D", &["48000000"][..]),
            ("Show E", &["a8000000", "9c000000"][..]),
        ] {
            for h in deleted {
                assert!(
                    !rm.contains(&h.to_string()),
                    "{title}: {h} must be kept, plan removes {rm:?}"
                );
            }
        }
        assert!(
            rm.is_empty(),
            "nothing is redundant at same-or-better quality, got {rm:?}"
        );
    }

    /// A long-running show's library: a complete-series pack plus season packs inside it. A season
    /// pack at the SAME quality is a genuine duplicate (removed, mirror copies included); so is a
    /// worse one; a season pack of BETTER quality than the complete pack is kept, and so is an
    /// episode only one copy provides.
    #[test]
    fn plan_dedup_removes_equal_or_worse_season_packs_inside_a_complete_pack() {
        use crate::scraper::MediaKind::Series;
        let complete: Vec<(u32, u32)> = (1..=3).flat_map(|s| eps(s, 1, 10)).collect();
        let engine = || Origin::Fetched;
        let mirror = || Origin::AddedDirectly;
        let owned: Vec<(String, crate::torrents::TorrentRecord)> = vec![
            (
                "complete",
                qrec(
                    Series,
                    900610,
                    complete,
                    Some(qs(1080, 6_000, 1_200_000)),
                    engine(),
                ),
            ),
            (
                "s1pack",
                qrec(
                    Series,
                    900610,
                    eps(1, 1, 10),
                    Some(qs(1080, 6_000, 1_190_000)),
                    engine(),
                ),
            ),
            (
                "s2pack",
                qrec(
                    Series,
                    900610,
                    eps(2, 1, 10),
                    Some(qs(1080, 6_000, 1_250_000)),
                    mirror(),
                ),
            ),
            (
                "s3web",
                qrec(
                    Series,
                    900610,
                    eps(3, 1, 10),
                    Some(qs(1080, 3_000, 1_113_000)),
                    engine(),
                ),
            ),
            (
                "s2remux",
                qrec(
                    Series,
                    900610,
                    eps(2, 1, 10),
                    Some(qs(1080, 8_000, 1_118_000)),
                    engine(),
                ),
            ),
            (
                "s4single",
                qrec(Series, 900610, vec![(4, 1)], None, mirror()),
            ),
        ]
        .into_iter()
        .map(|(h, r)| (h.to_string(), r))
        .collect();
        let all: std::collections::HashSet<String> = owned.iter().map(|(h, _)| h.clone()).collect();
        // The season packs are the ones being served.
        let plan = plan(&owned, &all, &hset(&["s1pack", "s2pack", "s3web"]));
        assert_eq!(
            removed(&plan),
            vec!["s1pack", "s2pack", "s3web"],
            "complete, s2remux and s4single are kept"
        );
    }

    /// Dedup removes a copy only when EVERY one of its episodes is provided by another kept copy of
    /// the same-or-better quality (rank: known, resolution, tier — score ignored).
    #[test]
    fn plan_dedup_removes_a_copy_only_for_same_or_better_coverage() {
        use crate::scraper::MediaKind::Series;
        let p = || Origin::Fetched;
        let all = hset(&["single", "pack"]);
        // A higher-tier single covered only by a lower-tier pack is kept…
        let owned = vec![
            (
                "single".to_string(),
                qrec(Series, 9, vec![(1, 1)], Some(qs(1080, 8_000, 1)), p()),
            ),
            (
                "pack".to_string(),
                qrec(Series, 9, eps(1, 1, 2), Some(qs(1080, 6_000, 2)), p()),
            ),
        ];
        assert!(
            plan(&owned, &all, &hset(&[])).remove.is_empty(),
            "a worse cover never removes it"
        );
        // …and so is a known single covered only by an unknown-quality pack, whatever its score…
        let owned = vec![
            (
                "single".to_string(),
                qrec(Series, 9, vec![(1, 1)], Some(qs(720, 1_000, 1)), p()),
            ),
            (
                "pack".to_string(),
                qrec(Series, 9, eps(1, 1, 2), Some(qs(0, 8_000, 9_999_999)), p()),
            ),
        ];
        assert!(
            plan(&owned, &all, &hset(&[])).remove.is_empty(),
            "unknown is below any known quality"
        );
        // …while an equal-rank pack reclaims it even with a LOWER score (score is ignored).
        let owned = vec![
            (
                "single".to_string(),
                qrec(Series, 9, vec![(1, 1)], Some(qs(1080, 6_000, 9)), p()),
            ),
            (
                "pack".to_string(),
                qrec(Series, 9, eps(1, 1, 2), Some(qs(1080, 6_000, 1)), p()),
            ),
        ];
        let plan_ = plan(&owned, &all, &hset(&["single"]));
        assert_eq!(removed(&plan_), vec!["single"]);
        // Coverage split across two kept copies: each episode needs a same-or-better provider.
        // E1 is covered by an equal pack, E2 only by a worse one → the single is kept.
        let owned = vec![
            (
                "single".to_string(),
                qrec(Series, 9, eps(1, 1, 2), Some(qs(1080, 6_000, 9)), p()),
            ),
            (
                "eq".to_string(),
                qrec(
                    Series,
                    9,
                    vec![(1, 1), (1, 3)],
                    Some(qs(1080, 6_000, 1)),
                    p(),
                ),
            ),
            (
                "worse".to_string(),
                qrec(
                    Series,
                    9,
                    vec![(1, 2), (1, 4)],
                    Some(qs(1080, 3_000, 1)),
                    p(),
                ),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["single", "eq", "worse"]), &hset(&[]));
        assert!(plan_.remove.is_empty(), "E2's only other provider is worse");
    }

    /// Dedup never ranks by `MAX_RESOLUTION`: a copy above the ceiling is not ranked down for it (the
    /// corrective downgrade is the upgrade engine's job under `ALLOW_RESOLUTION_DOWNGRADE`), and one
    /// whose tier is untagged is not unknown-lowest either.
    #[test]
    fn plan_dedup_never_trades_an_over_ceiling_copy_down() {
        use crate::scraper::MediaKind::{Movie, Series};
        let p = || Origin::AddedDirectly;
        for over in [qs(2160, 3_000, 1_216_000), qs(2160, 0, 1_216_000)] {
            let owned = vec![
                (
                    "uhd".to_string(),
                    qrec(Movie, 5, vec![], Some(over.clone()), p()),
                ),
                (
                    "remux".to_string(),
                    qrec(Movie, 5, vec![], Some(qs(1080, 8_000, 1_118_000)), p()),
                ),
            ];
            let plan_ = plan(&owned, &hset(&["uhd", "remux"]), &hset(&["remux"]));
            assert_eq!(
                removed(&plan_),
                vec!["remux"],
                "{over:?} outranks a 1080p REMUX"
            );
            // A show pack above the ceiling, covered by within-ceiling REMUX packs, is kept too.
            let owned = vec![
                (
                    "uhd".to_string(),
                    qrec(Series, 6, eps(1, 1, 4), Some(over.clone()), p()),
                ),
                (
                    "r1".to_string(),
                    qrec(Series, 6, eps(1, 1, 2), Some(qs(1080, 8_000, 1)), p()),
                ),
                (
                    "r2".to_string(),
                    qrec(Series, 6, eps(1, 3, 4), Some(qs(1080, 8_000, 1)), p()),
                ),
            ];
            let plan_ = plan(&owned, &hset(&["uhd", "r1", "r2"]), &hset(&[]));
            assert!(
                !removed(&plan_).contains(&"uhd".to_string()),
                "{over:?} pack must not be removed in favour of 1080p packs"
            );
        }
    }

    /// Unknown quality (an untagged axis, or none recorded) is the lowest at a given resolution, but a
    /// KNOWN resolution stays a floor: dedup never removes a 1080p copy with an untagged source in
    /// favour of a 720p one. An untagged resolution is the lowest of all; a copy with no recorded
    /// quality is below everything.
    #[test]
    fn plan_dedup_orders_unknown_copies_below_known_ones() {
        use crate::scraper::MediaKind::Movie;
        let p = || Origin::AddedDirectly;
        let owned = vec![
            ("none".to_string(), qrec(Movie, 7, vec![], None, p())),
            (
                "res0".to_string(),
                qrec(Movie, 7, vec![], Some(qs(0, 8_000, 9_999_999)), p()),
            ),
            (
                "tier0".to_string(),
                qrec(Movie, 7, vec![], Some(qs(1080, 0, 9_999_999)), p()),
            ),
            (
                "known720".to_string(),
                qrec(Movie, 7, vec![], Some(qs(720, 6_000, 1)), p()),
            ),
        ];
        let all = hset(&["none", "res0", "tier0", "known720", "known1080"]);
        let plan_ = plan(&owned, &all, &hset(&["none", "res0", "known720"]));
        assert_eq!(
            removed(&plan_),
            vec!["known720", "none", "res0"],
            "a known resolution is a floor: 1080p with an untagged source beats a 720p BluRay"
        );
        let mut with_known_1080 = owned.clone();
        with_known_1080.push((
            "known1080".to_string(),
            qrec(Movie, 7, vec![], Some(qs(1080, 1_000, 1)), p()),
        ));
        let plan_ = plan(&with_known_1080, &all, &hset(&["tier0"]));
        assert_eq!(
            removed(&plan_),
            vec!["known720", "none", "res0", "tier0"],
            "at the same resolution a known source beats an untagged one, even served"
        );
        let low: Vec<_> = owned
            .iter()
            .filter(|(h, _)| h == "none" || h == "res0" || h == "known720")
            .cloned()
            .collect();
        let plan_ = plan(&low, &all, &hset(&["none", "res0"]));
        assert_eq!(
            removed(&plan_),
            vec!["none", "res0"],
            "an untagged resolution is the lowest, whatever its tier"
        );
        let only: Vec<_> = owned
            .iter()
            .filter(|(h, _)| h == "none" || h == "res0")
            .cloned()
            .collect();
        let plan_ = plan(&only, &all, &hset(&["none"]));
        assert_eq!(
            removed(&plan_),
            vec!["none"],
            "a recorded tier beats no quality at all"
        );
    }

    /// A show copy with a known resolution is never removed because a LOWER-resolution copy
    /// covers it, even when that copy's source is tagged and its own isn't.
    #[test]
    fn plan_dedup_never_removes_a_known_resolution_for_a_lower_one() {
        use crate::scraper::MediaKind::Series;
        let p = || Origin::AddedDirectly;
        let owned = vec![
            (
                "single1080".to_string(),
                qrec(Series, 8, vec![(1, 1)], Some(qs(1080, 0, 1)), p()),
            ),
            (
                "pack720".to_string(),
                qrec(Series, 8, eps(1, 1, 3), Some(qs(720, 3_000, 9)), p()),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["single1080", "pack720"]), &hset(&[]));
        assert!(
            plan_.remove.is_empty(),
            "the 1080p single stays (better resolution) and the pack stays (sole holder of E2, E3)"
        );
    }

    /// At the same resolution and tier a checked copy outranks one whose tracks could not be
    /// checked (`unverified`). Phase (a2) splits an episode off an unverified pack onto a verified
    /// single of the same quality; dedup must not then remove that single because the pack still
    /// covers it — that would undo the upgrade for good (with no selection entry left, a2 never
    /// revisits the episode).
    #[test]
    fn plan_dedup_keeps_a_checked_single_over_an_unchecked_pack_of_equal_quality() {
        use crate::scraper::MediaKind::Series;
        let p = || Origin::AddedDirectly;
        let mut unchecked = qs(1080, 3_000, 9);
        unchecked.unverified = true;
        let owned = vec![
            (
                "apack".to_string(),
                qrec(Series, 9, eps(1, 1, 3), Some(unchecked), p()),
            ),
            (
                "zsingle".to_string(),
                qrec(Series, 9, vec![(1, 1)], Some(qs(1080, 3_000, 9)), p()),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["apack", "zsingle"]), &hset(&["zsingle"]));
        assert!(
            plan_.remove.is_empty(),
            "the checked single is kept; the unchecked pack is the sole holder of E2, E3"
        );
        // A verified pack of the same quality still makes the single redundant.
        let mut checked = owned.clone();
        checked[0].1 = qrec(Series, 9, eps(1, 1, 3), Some(qs(1080, 3_000, 9)), p());
        let plan_ = plan(&checked, &hset(&["apack", "zsingle"]), &hset(&[]));
        assert_eq!(removed(&plan_), vec!["zsingle".to_string()]);
    }

    /// Only SETTLED (`Verified`) copies take part in dedup. A `Pending` acquisition — still
    /// downloading (its acquire-time quality says `cached: false`), or downloaded but not yet
    /// probed / title-checked — must never win a keep slot over, or count as coverage for, a
    /// Verified copy: if it later stalls, dies or fails a check, observe deletes it as well and the
    /// title is left with no playable copy (for good, if the deleted copy was the user's own).
    /// Nor is a Pending copy ever removed — observe owns it until it settles, and dedup judges it
    /// then.
    #[test]
    fn plan_dedup_ignores_unsettled_pending_copies() {
        use crate::release::QualitySummary;
        use crate::scraper::MediaKind::{Movie, Series};
        let p = || Origin::AddedDirectly;
        let pending = |rec: crate::torrents::TorrentRecord| crate::torrents::TorrentRecord {
            status: OwnedStatus::Pending,
            ..rec
        };
        let uncached_remux = QualitySummary {
            cached: false,
            ..qs(1080, 8_000, 5)
        };

        // Movie: a served, Verified cached 1080p WEB copy + a better but still-downloading REMUX.
        let owned = vec![
            (
                "verified".to_string(),
                qrec(Movie, 1, vec![], Some(qs(1080, 3_000, 10)), p()),
            ),
            (
                "pending".to_string(),
                pending(qrec(Movie, 1, vec![], Some(uncached_remux.clone()), p())),
            ),
        ];
        let plan_ = plan(
            &owned,
            &hset(&["verified", "pending"]),
            &hset(&["verified"]),
        );
        assert!(
            plan_.remove.is_empty(),
            "an unsettled copy never displaces a settled one: {plan_:?}"
        );

        // …and a Pending copy is never removed in favour of a better Verified one either; only the
        // genuinely redundant settled copy goes.
        let owned = vec![
            (
                "best".to_string(),
                qrec(Movie, 2, vec![], Some(qs(1080, 8_000, 10)), p()),
            ),
            (
                "worse".to_string(),
                qrec(Movie, 2, vec![], Some(qs(720, 3_000, 10)), p()),
            ),
            (
                "pending".to_string(),
                pending(qrec(Movie, 2, vec![], Some(qs(720, 1_000, 1)), p())),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["best", "worse", "pending"]), &hset(&[]));
        assert_eq!(removed(&plan_), vec!["worse"]);

        // Show: a Pending REMUX season pack neither covers the Verified WEB singles (not removed)…
        let owned = vec![
            (
                "e1".to_string(),
                qrec(Series, 3, vec![(1, 1)], Some(qs(1080, 3_000, 10)), p()),
            ),
            (
                "e2".to_string(),
                qrec(Series, 3, vec![(1, 2)], Some(qs(1080, 3_000, 10)), p()),
            ),
            (
                "pack".to_string(),
                pending(qrec(Series, 3, eps(1, 1, 2), Some(uncached_remux), p())),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["e1", "e2", "pack"]), &hset(&["e1", "e2"]));
        assert!(plan_.remove.is_empty(), "{plan_:?}");

        // …nor is a Pending single removed while a better Verified pack covers it.
        let owned = vec![
            (
                "pack".to_string(),
                qrec(Series, 4, eps(1, 1, 2), Some(qs(1080, 8_000, 10)), p()),
            ),
            (
                "e1".to_string(),
                pending(qrec(Series, 4, vec![(1, 1)], Some(qs(720, 3_000, 1)), p())),
            ),
        ];
        let plan_ = plan(&owned, &hset(&["pack", "e1"]), &hset(&["pack"]));
        assert!(plan_.remove.is_empty(), "{plan_:?}");
    }

    /// Rule 25: a torrent whose files DMM has not read is not judged. It is not removed, however
    /// much better another copy of its title is, and it serves nothing: a worse read copy of the
    /// title beside it stays. While it holds a kept title it is needed, since what it holds cannot
    /// be compared.
    #[test]
    fn a_torrent_with_unread_files_is_not_judged() {
        use crate::torrents::{Files, TorrentRecord};
        let unread = |quality: crate::release::QualitySummary| TorrentRecord {
            files: Files::Unread {
                episodes: Vec::new(),
                quality: Some(quality.clone()),
            },
            ..films(Origin::AddedDirectly, &[(SKYFALL, quality)])
        };
        let sky = |quality| films(Origin::AddedDirectly, &[(SKYFALL, quality)]);
        let skyfall = [movie(SKYFALL)];

        let records = recs(vec![
            ("unread", unread(qs(720, 3_000, 1))),
            ("sky", sky(qs(2160, 8_000, 1))),
        ]);
        assert!(dedup(&records, &skyfall, &[]).is_empty());
        assert_eq!(needed(&records, &skyfall, &[]), vec!["sky", "unread"]);

        let records = recs(vec![
            ("unread", unread(qs(2160, 8_000, 1))),
            ("sky", sky(qs(720, 3_000, 1))),
        ]);
        assert!(dedup(&records, &skyfall, &[]).is_empty());
        assert_eq!(needed(&records, &skyfall, &[]), vec!["sky", "unread"]);
        assert!(
            needed(&records, &[], &[]).is_empty(),
            "nothing it holds is kept"
        );
    }
}

#[cfg(test)]
mod reconcile_wanted_tests {
    use super::test_support::{list, title_with_imdb, watched};
    use super::*;
    use crate::provider::MockProvider;
    use crate::store::OwnedStatus;
    use crate::torrents::TitleCopy;
    use crate::watchlist::{EntryOrigin, ListChange, ListEntry};
    use std::sync::Arc;

    fn mem_store() -> Store {
        Store::in_memory()
    }

    fn owned_record(tmdb_id: u64, kind: MediaKind, origin: Origin) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id,
                kind,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: String::new(),
                    year: None,
                    media_type: media_type_of(kind),
                    external_id: None,
                },
            },
            origin,
            added_at: 0,
            status: OwnedStatus::Pending,
            provides: vec![],
            quality: None,
        }
    }

    fn mirror() -> Origin {
        Origin::AddedDirectly
    }

    fn torrent(id: &str, hash: &str) -> Torrent {
        Torrent {
            id: id.to_string(),
            hash: hash.to_string(),
            status: "downloaded".to_string(),
            ..Default::default()
        }
    }

    /// A lister who has watched `watched`, with no keep-forever mark, not added in the UI.
    fn lister(user: &str, watched: &[(u32, u32)]) -> Lister {
        Lister {
            user_id: user.to_string(),
            watched_episodes: watched.to_vec(),
            keep_forever: false,
            ui_added_at: None,
        }
    }

    /// Start the leaving clock of `title` at `since` (it must be on no list).
    async fn leaving(store: &Store, title: (MediaType, u64), since: u64) {
        assert_eq!(
            store
                .set_leaving_if_unlisted(vec![title], since)
                .await
                .unwrap(),
            1
        );
    }

    /// Stand in for a scan tick's reading of each `(torrent id, hash)`: persist its identification
    /// as a single film, and place the files of the hash's record, one file for each title it
    /// holds, so the list rule can judge the torrent while it is in the account (rule 25).
    async fn identify(store: &Store, torrents: &[(&str, &str)]) {
        read_files(store, torrents).await;
        let rows = torrents
            .iter()
            .map(|(id, hash)| {
                (
                    id.to_string(),
                    crate::rd_client::TorrentInfo {
                        id: id.to_string(),
                        hash: hash.to_string(),
                        files: vec![crate::rd_client::TorrentFile {
                            id: 0,
                            path: "Film.2001.1080p.mkv".into(),
                            bytes: 800_000_000,
                            selected: 1,
                        }],
                        ..Default::default()
                    },
                    MediaMetadata {
                        title: "Film".into(),
                        year: None,
                        media_type: MediaType::Movie,
                        external_id: None,
                    },
                )
            })
            .collect();
        store.put_matches(rows).await.unwrap();
    }

    /// Place the files of the record of each `(torrent id, hash)` as the scan would: one file for
    /// each title the record holds, a film's on the film, a show's on the episodes its record
    /// supplies (beside the show when it supplies none), each with the record's quality.
    async fn read_files(store: &Store, torrents: &[(&str, &str)]) {
        use crate::torrents::{FileRecord, Files, Placement, TitleRef};
        for (_, hash) in torrents {
            store
                .update_torrent(hash.to_string(), |rec| {
                    let Files::Unread { episodes, quality } = rec.files.clone() else {
                        return false;
                    };
                    let files = rec
                        .titles
                        .iter()
                        .map(|t| FileRecord {
                            path: format!("{}.mkv", t.tmdb_id),
                            bytes: 800_000_000,
                            placement: match t.kind {
                                MediaKind::Movie => Placement::Film { tmdb_id: t.tmdb_id },
                                MediaKind::Series if episodes.is_empty() => Placement::Nothing {
                                    beside: Some(TitleRef {
                                        kind: t.kind,
                                        tmdb_id: t.tmdb_id,
                                    }),
                                },
                                MediaKind::Series => Placement::Episodes {
                                    tmdb_id: t.tmdb_id,
                                    episodes: episodes.clone(),
                                },
                            },
                            quality: quality.clone(),
                        })
                        .collect();
                    rec.files = Files::Read(files);
                    true
                })
                .await
                .unwrap();
        }
    }

    /// A settled torrent DMM fetched for `for_title` that holds `titles`, one file of each placed
    /// on it.
    fn fetched_set(
        for_title: &crate::torrents::HeldTitle,
        titles: Vec<crate::torrents::HeldTitle>,
    ) -> crate::torrents::TorrentRecord {
        use crate::torrents::fixtures::{fetched, film_file};
        let files = titles
            .iter()
            .map(|t| film_file(&format!("{}.mkv", t.title), 8_000_000_000, t.tmdb_id))
            .collect();
        fetched(for_title, titles, files)
    }

    // ── group_listers_by_title ─────────────────────

    /// Each title's listers, sorted by user id: the entry's keep-forever mark, its UI time only
    /// when it was added in the UI, and the user's watched episodes from the entry's `counts_from`
    /// on. A movie and a show sharing an id are separate titles, and a user's watch state of one
    /// is not read for the other.
    #[tokio::test]
    async fn group_listers_by_title_reads_the_entries_and_each_users_watch_state() {
        let store = mem_store();
        store
            .apply_list_changes(
                vec![ListChange::Add(ListEntry {
                    user_id: "u2".into(),
                    media_type: MediaType::Show,
                    tmdb_id: 7,
                    added_at: 50,
                    origin: EntryOrigin::Ui,
                    keep_forever: false,
                    counts_from: Some(20),
                })],
                50,
            )
            .await
            .unwrap();
        list(&store, "u1", MediaType::Show, 7, EntryOrigin::Setup, 40).await;
        list(&store, "u1", MediaType::Movie, 7, EntryOrigin::Ui, 30).await;
        store
            .apply_list_changes(
                vec![ListChange::SetKeep {
                    user_id: "u1".into(),
                    media_type: MediaType::Show,
                    tmdb_id: 7,
                    keep: true,
                }],
                60,
            )
            .await
            .unwrap();
        watched(&store, "u1", 7, &[(1, 2), (1, 1)], 100).await;
        watched(&store, "u2", 7, &[(1, 1)], 10).await; // before u2's counts_from
        watched(&store, "u2", 7, &[(1, 2)], 30).await;

        let by = group_listers_by_title(&store).await;
        assert_eq!(by.len(), 2);
        assert_eq!(
            by[&(MediaType::Movie, 7)],
            vec![Lister {
                user_id: "u1".into(),
                watched_episodes: vec![],
                keep_forever: false,
                ui_added_at: Some(30),
            }]
        );
        assert_eq!(
            by[&(MediaType::Show, 7)],
            vec![
                Lister {
                    user_id: "u1".into(),
                    watched_episodes: vec![(1, 1), (1, 2)],
                    keep_forever: true,
                    ui_added_at: None,
                },
                Lister {
                    user_id: "u2".into(),
                    watched_episodes: vec![(1, 2)],
                    keep_forever: false,
                    ui_added_at: Some(50),
                },
            ]
        );
    }

    // ── plan_reconcile_ops (mem Store, no TMDB / engine) ──────────────────────

    #[tokio::test]
    async fn plan_listed_movie_missing_acquires_with_the_stored_imdb_id() {
        let store = mem_store();
        list(&store, "u1", MediaType::Movie, 27205, EntryOrigin::Ui, 50).await;
        store
            .put_title(MediaType::Movie, 27205, title_with_imdb("tt1375666"))
            .await
            .unwrap();
        assert_eq!(
            plan_reconcile_ops(&store, &[], 100, 604_800).await.unwrap(),
            vec![ReconcileOp::Acquire {
                tmdb_id: 27205,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                imdb_id: Some("tt1375666".into()),
                ui_added_at: Some(50)
            }]
        );
    }

    /// The first non-empty IMDB id of the owned group's records is used, whatever the title record
    /// holds; a title record's id is used only when no owned record has one.
    #[tokio::test]
    async fn plan_acquire_takes_the_imdb_id_of_an_owned_copy_first() {
        let store = mem_store();
        list(
            &store,
            "u1",
            MediaType::Movie,
            27205,
            EntryOrigin::Setup,
            10,
        )
        .await;
        for (hash, imdb) in [("aaa", ""), ("bbb", "tt0000002"), ("ccc", "tt0000003")] {
            let mut rec = owned_record(27205, MediaKind::Movie, mirror());
            rec.request.imdb_id = imdb.into();
            store.put_owned(hash.into(), rec).await.unwrap();
        }
        let imdb_of = |ops: Vec<ReconcileOp>| match ops.as_slice() {
            [ReconcileOp::Acquire {
                imdb_id,
                ui_added_at,
                ..
            }] => {
                assert_eq!(*ui_added_at, None, "a Setup entry is not a UI add");
                imdb_id.clone()
            }
            other => panic!("expected one Acquire, got {other:?}"),
        };
        // Every copy is absent from the listing: the movie has lapsed.
        assert_eq!(
            imdb_of(plan_reconcile_ops(&store, &[], 100, 604_800).await.unwrap()),
            Some("tt0000002".into()),
            "no title record"
        );
        let mut blank = title_with_imdb(" ");
        store
            .put_title(MediaType::Movie, 27205, blank.clone())
            .await
            .unwrap();
        assert_eq!(
            imdb_of(plan_reconcile_ops(&store, &[], 100, 604_800).await.unwrap()),
            Some("tt0000002".into()),
            "a blank title id is no id"
        );
        blank.imdb_id = Some("tt1375666".into());
        store
            .put_title(MediaType::Movie, 27205, blank)
            .await
            .unwrap();
        assert_eq!(
            imdb_of(plan_reconcile_ops(&store, &[], 100, 604_800).await.unwrap()),
            Some("tt0000002".into()),
            "an owned copy's id wins over the title record's"
        );
    }

    /// Where both an owned record and the title record hold an IMDB id and they differ, the owned
    /// record's is taken; the title record's fills in only when no owned record has one.
    #[tokio::test]
    async fn stored_imdb_id_prefers_an_owned_copy_to_the_title_record() {
        let store = mem_store();
        store
            .put_title(MediaType::Show, 60, title_with_imdb("tt0000099"))
            .await
            .unwrap();
        let mut rec = owned_record(60, MediaKind::Series, mirror());
        rec.request.imdb_id = "tt0000060".into();
        store.put_owned("pack".into(), rec.clone()).await.unwrap();
        let groups = group_owned_by_tmdb(&store).await;
        assert_eq!(
            stored_imdb_id(
                &store,
                MediaType::Show,
                60,
                groups.get(&(MediaType::Show, 60))
            )
            .await,
            Some("tt0000060".into())
        );
        assert_eq!(
            stored_imdb_id(&store, MediaType::Show, 60, None).await,
            Some("tt0000099".into()),
            "no owned copy: the title record's"
        );
        rec.request.imdb_id = String::new();
        store.put_owned("pack".into(), rec).await.unwrap();
        let groups = group_owned_by_tmdb(&store).await;
        assert_eq!(
            stored_imdb_id(
                &store,
                MediaType::Show,
                60,
                groups.get(&(MediaType::Show, 60))
            )
            .await,
            Some("tt0000099".into()),
            "an owned copy with no id: the title record's"
        );
    }

    #[tokio::test]
    async fn plan_lapsed_owned_listed_movie_reacquires() {
        let store = mem_store();
        list(&store, "alice", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        store
            .put_owned(
                "abc".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        // No torrents → the owned hash is absent → lapsed → re-acquire.
        assert_eq!(
            plan_reconcile_ops(&store, &[], 100, 604_800).await.unwrap(),
            vec![ReconcileOp::Acquire {
                tmdb_id: 27205,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                imdb_id: None,
                ui_added_at: Some(5),
            }]
        );
    }

    /// Rule 24: a listed film whose only copy is turned away counts as missing, though the copy is
    /// in the listing, and is fetched.
    #[tokio::test]
    async fn plan_fetches_a_listed_film_whose_only_copy_is_turned_away() {
        let store = mem_store();
        list(&store, "alice", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        store
            .put_owned(
                "abc".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .turn_away(vec![crate::turned_away::fixtures::row(
                "abc",
                crate::turned_away::Scope::Everything,
                vec![],
                1,
            )])
            .await
            .unwrap();
        let torrents = vec![torrent("t1", "abc")];
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Acquire {
                tmdb_id: 27205,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                imdb_id: None,
                ui_added_at: Some(5),
            }]
        );
    }

    /// Decision 11: when the turned-away releases cannot be read, the plan fetches nothing, says
    /// so at warn, and still plans the list rule's removals.
    #[tokio::test]
    async fn a_turned_away_read_that_fails_plans_no_fetch() {
        let store = mem_store();
        list(&store, "alice", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        store
            .put_owned(
                "gone".into(),
                owned_record(30, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 30), 0).await;
        identify(&store, &[("t30", "gone")]).await;
        store.make_json_table_unreadable("turned_away");
        let torrents = vec![torrent("t30", "gone")];
        let (ops, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            plan_reconcile_ops(&store, &torrents, 10_000_000, 604_800),
        )
        .await;
        assert_eq!(
            ops.unwrap(),
            vec![ReconcileOp::Remove {
                hash: "gone".into(),
                due: vec![(MediaType::Movie, 30)],
            }],
            "no fetch, the removal still"
        );
        assert!(
            logs.contains("WARN") && logs.contains("turned-away"),
            "{logs}"
        );
    }

    /// A listed movie the library holds is left alone, watched or not: watching a title does not
    /// take it off anyone's list here, and nothing on a list is removed.
    #[tokio::test]
    async fn plan_keeps_a_listed_movie_its_lister_has_watched() {
        let store = mem_store();
        list(&store, "alice", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        store
            .put_owned(
                "abc".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        let torrents = vec![torrent("t1", "ABC")];
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100, 0).await.unwrap(),
            vec![]
        );
        store
            .merge_watch(
                "alice".into(),
                vec![crate::watch_state::WatchUpdate {
                    media_type: MediaType::Movie,
                    tmdb_id: 27205,
                    item: crate::watch_state::ItemWatch {
                        season: 0,
                        episode: 0,
                        played: true,
                        position_secs: 0,
                        last_played_at: Some(90),
                    },
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 10_000_000, 0)
                .await
                .unwrap(),
            vec![]
        );
    }

    #[tokio::test]
    async fn plan_removes_every_copy_of_an_unlisted_title_after_the_delay() {
        let store = mem_store();
        store
            .put_owned(
                "eng".into(),
                owned_record(1, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .put_owned("mir".into(), owned_record(1, MediaKind::Movie, mirror()))
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 1), 100).await;
        identify(&store, &[("t1", "ENG"), ("t2", "mir")]).await;
        let torrents = vec![torrent("t1", "ENG"), torrent("t2", "mir")];
        assert!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_799, 604_800)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_800, 604_800)
                .await
                .unwrap(),
            vec![
                ReconcileOp::Remove {
                    hash: "eng".into(),
                    due: vec![(MediaType::Movie, 1)],
                },
                ReconcileOp::Remove {
                    hash: "mir".into(),
                    due: vec![(MediaType::Movie, 1)],
                },
            ]
        );
    }

    /// Rules 22 and 24: a film on no list past its delay is held by its own torrent and by a set
    /// DMM fetched for another film that is listed. Its own torrent goes; the set holds a kept
    /// title, so it stays, and the film with it.
    #[tokio::test]
    async fn a_single_copy_of_a_due_film_goes_while_the_set_that_also_holds_it_stays() {
        use crate::torrents::fixtures::film;
        let store = mem_store();
        let skyfall = film(37724, "Skyfall", "2012");
        let quantum = film(10764, "Quantum of Solace", "2008");
        store
            .put_torrent(
                "single".into(),
                fetched_set(&skyfall, vec![skyfall.clone()]),
            )
            .await
            .unwrap();
        store
            .put_torrent(
                "set".into(),
                fetched_set(&quantum, vec![quantum.clone(), skyfall]),
            )
            .await
            .unwrap();
        list(&store, "u1", MediaType::Movie, 10764, EntryOrigin::Ui, 5).await;
        leaving(&store, (MediaType::Movie, 37724), 100).await;
        let torrents = vec![torrent("t1", "single"), torrent("t2", "set")];
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_800, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Remove {
                hash: "single".into(),
                due: vec![(MediaType::Movie, 37724)],
            }]
        );
    }

    /// Rules 24 and 27: a set DMM fetched for one film holds two more that only came along, on no
    /// list and with no leaving time. They keep nothing, so the set goes with the film it was
    /// fetched for once that film's delay has run out.
    #[tokio::test]
    async fn a_set_fetched_for_one_film_goes_with_that_film_whatever_else_it_holds() {
        use crate::torrents::fixtures::film;
        let store = mem_store();
        let skyfall = film(37724, "Skyfall", "2012");
        let titles = vec![
            skyfall.clone(),
            film(10764, "Quantum of Solace", "2008"),
            film(206647, "Spectre", "2015"),
        ];
        store
            .put_torrent("set".into(), fetched_set(&skyfall, titles))
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 37724), 100).await;
        let torrents = vec![torrent("t1", "set")];
        assert!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_799, 604_800)
                .await
                .unwrap()
                .is_empty(),
            "inside the delay"
        );
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_800, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Remove {
                hash: "set".into(),
                due: vec![(MediaType::Movie, 37724)],
            }]
        );
    }

    /// Rule 19 of the re-match design: a hand-added copy of Skyfall whose 1.4 GB making-of a person
    /// set to "Not a film or an episode" goes once Skyfall's delay has run out, as a plain copy
    /// would, and is still due when the removal runs. Without the correction it is a set DMM could
    /// not split, and stays.
    #[tokio::test]
    async fn the_list_rule_removes_a_copy_whose_large_extra_a_person_set_to_nothing() {
        use crate::torrents::fixtures::{added_directly, film, film_file, unplaced};
        use crate::torrents::Placement;
        const MAKING_OF: &str = "Skyfall/Making.Of.mkv";
        for corrected in [true, false] {
            let store = mem_store();
            store
                .put_torrent(
                    "copy".into(),
                    added_directly(
                        vec![film(37724, "Skyfall", "2012")],
                        vec![
                            film_file("Skyfall/Skyfall.2012.mkv", 8_000_000_000, 37724),
                            unplaced(MAKING_OF, 1_400_000_000),
                        ],
                    ),
                )
                .await
                .unwrap();
            if corrected {
                store
                    .put_corrections(
                        "copy".into(),
                        vec![crate::corrections::fixtures::correction(
                            MAKING_OF,
                            1_400_000_000,
                            Placement::Film { tmdb_id: 37724 },
                            Placement::Nothing { beside: None },
                        )],
                    )
                    .await
                    .unwrap();
            }
            leaving(&store, (MediaType::Movie, 37724), 100).await;
            let torrents = vec![torrent("t1", "copy")];
            let now = 100 + 604_800;
            let planned = plan_reconcile_ops(&store, &torrents, now, 604_800)
                .await
                .unwrap();
            let present: std::collections::HashSet<String> = ["copy".to_string()].into();
            let due = [(MediaType::Movie, 37724)];
            let written = store.corrections_written();
            let still_due =
                still_due_for_removal(&store, "copy", &due, &present, now, 604_800, written)
                    .await
                    .is_some();
            if corrected {
                assert_eq!(
                    planned,
                    vec![ReconcileOp::Remove {
                        hash: "copy".into(),
                        due: vec![(MediaType::Movie, 37724)],
                    }]
                );
                assert!(still_due, "still due when the removal runs");
            } else {
                assert!(planned.is_empty(), "control: {planned:?}");
                assert!(!still_due, "control");
            }
        }
    }

    /// Rule 32: a listed film whose only copy sits in a set DMM fetched for another film is in the
    /// library, so it is not fetched.
    #[tokio::test]
    async fn a_film_held_inside_another_titles_torrent_is_not_fetched() {
        use crate::torrents::fixtures::film;
        let store = mem_store();
        let skyfall = film(37724, "Skyfall", "2012");
        store
            .put_torrent(
                "set".into(),
                fetched_set(
                    &skyfall,
                    vec![skyfall.clone(), film(10764, "Quantum of Solace", "2008")],
                ),
            )
            .await
            .unwrap();
        list(&store, "u1", MediaType::Movie, 10764, EntryOrigin::Ui, 5).await;
        assert_eq!(
            plan_reconcile_ops(&store, &[torrent("t1", "set")], 100, 604_800)
                .await
                .unwrap(),
            vec![]
        );
        assert!(
            matches!(
                plan_reconcile_ops(&store, &[], 100, 604_800)
                    .await
                    .unwrap()
                    .as_slice(),
                [ReconcileOp::Acquire { tmdb_id: 10764, .. }]
            ),
            "with the set gone from the account, the film is fetched again"
        );
    }

    /// Review focus 5: a torrent whose files DMM has not read yet holds its title meanwhile. The
    /// title is in the library, so it is not fetched again while it is listed, and the list rule
    /// leaves the torrent alone while it is in the account. Once the torrent is gone, the title's
    /// removal forgets the record.
    #[tokio::test]
    async fn a_title_whose_files_are_unread_is_in_the_library_and_is_not_fetched_again() {
        let store = mem_store();
        store
            .put_owned(
                "unread".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        assert!(!store
            .get_torrent("unread".into())
            .await
            .unwrap()
            .files_read());
        list(&store, "u1", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        let torrents = vec![torrent("t1", "unread")];
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100, 604_800)
                .await
                .unwrap(),
            vec![],
            "listed and in the library: nothing to fetch"
        );

        store
            .apply_list_changes(
                vec![ListChange::Remove {
                    user_id: "u1".into(),
                    media_type: MediaType::Movie,
                    tmdb_id: 27205,
                    reason: crate::watchlist::LeftReason::Removed,
                }],
                100,
            )
            .await
            .unwrap();
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Movie, 27205, 100)]
        );
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_800, 604_800)
                .await
                .unwrap(),
            vec![],
            "due, but in the account with its files unread"
        );
        assert_eq!(
            plan_reconcile_ops(&store, &[], 100 + 604_800, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Remove {
                hash: "unread".into(),
                due: vec![(MediaType::Movie, 27205)],
            }],
            "gone from the account: its record goes"
        );
    }

    /// The removal waits for a torrent's files to be read (above), and reading them is the scan
    /// tick's: a tick places the files of the engine's own listed copy from the request it was
    /// fetched for, with no TMDB search (rule 13), so once its title has been leaving past its
    /// delay the next plan removes the torrent. The live lifecycle test runs no scan tick and
    /// places the copy itself; this is the hand-off it stands in for.
    #[tokio::test]
    async fn a_scan_tick_places_a_fetched_copy_so_its_leaving_title_is_removed() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = mem_store();
        let mut record = owned_record(5, MediaKind::Movie, Origin::Fetched);
        record.status = OwnedStatus::Verified;
        store.put_owned("h5".into(), record).await.unwrap();
        let file = "Film.2001.1080p.BluRay.mkv";
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t5", "h5")],
            torrent_info_by_id: HashMap::from([(
                "t5".to_string(),
                crate::rd_client::TorrentInfo {
                    id: "t5".into(),
                    hash: "h5".into(),
                    filename: file.into(),
                    status: "downloaded".into(),
                    files: vec![crate::rd_client::TorrentFile {
                        id: 0,
                        path: file.into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        });
        let app = super::test_support::test_app(store.clone(), provider, None, false).await;
        leaving(&store, (MediaType::Movie, 5), 0).await;
        let listed = [torrent("t5", "h5")];
        assert_eq!(
            plan_reconcile_ops(&store, &listed, 10_000_000, 604_800)
                .await
                .unwrap(),
            vec![],
            "due, but its files are unread"
        );

        let mut state = ScanState::new(HashMap::new());
        assert!(matches!(
            scan_tick(&app, &mut state, &mut shutdown).await,
            TickEnd::Done(_)
        ));
        let placed = store.get_torrent("h5".into()).await.unwrap().placed();
        assert_eq!(
            placed.map(|p| p.files.into_iter().map(|f| f.placement).collect::<Vec<_>>()),
            Some(vec![crate::torrents::Placement::Film { tmdb_id: 5 }]),
            "the tick places the copy's file as the film it was fetched for"
        );
        assert_eq!(
            plan_reconcile_ops(&store, &listed, 10_000_000, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Remove {
                hash: "h5".into(),
                due: vec![(MediaType::Movie, 5)],
            }]
        );
    }

    #[tokio::test]
    async fn plan_keeps_a_listed_show_and_removes_an_unlisted_one() {
        let store = mem_store();
        store
            .put_owned(
                "kept".into(),
                owned_record(10, MediaKind::Series, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .put_owned("gone".into(), owned_record(11, MediaKind::Series, mirror()))
            .await
            .unwrap();
        // Both left every list at 0; show 10 went back on one at 1.
        leaving(&store, (MediaType::Show, 10), 0).await;
        leaving(&store, (MediaType::Show, 11), 0).await;
        list(&store, "u1", MediaType::Show, 10, EntryOrigin::Ui, 1).await;
        identify(&store, &[("t1", "kept"), ("t2", "gone")]).await;
        let torrents = vec![torrent("t1", "kept"), torrent("t2", "gone")];
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 10_000_000, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Remove {
                hash: "gone".into(),
                due: vec![(MediaType::Show, 11)],
            }],
            "the listed show is kept, and its episodes are the monitor's"
        );
    }

    /// A show on no list whose only copy is a season pack is removed once its delay has passed, as
    /// is any torrent that holds a due title and no kept one (rule 24).
    #[tokio::test]
    async fn plan_removes_an_unlisted_show_held_as_a_pack() {
        let store = mem_store();
        let mut pack = owned_record(12, MediaKind::Series, mirror());
        pack.provides = vec![(1, 1), (1, 2)];
        store.put_owned("pack".into(), pack).await.unwrap();
        read_files(&store, &[("tpack", "pack")]).await;
        leaving(&store, (MediaType::Show, 12), 100).await;
        let torrents = vec![torrent("tpack", "pack")];

        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 100 + 604_800, 604_800)
                .await
                .unwrap(),
            vec![ReconcileOp::Remove {
                hash: "pack".into(),
                due: vec![(MediaType::Show, 12)],
            }]
        );
    }

    /// When the owned records cannot be read, the plan fails instead of treating the library as
    /// empty: read as empty, the listed movie the library holds would look unowned and be fetched
    /// again beside its copy.
    #[tokio::test]
    async fn plan_fails_when_the_owned_records_cannot_be_read() {
        let store = mem_store();
        list(&store, "alice", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        store
            .put_owned(
                "abc".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store.make_setup_table_unreadable(crate::store::SetupTable::Owned);
        let plan = plan_reconcile_ops(&store, &[torrent("t1", "abc")], 10, 604_800).await;
        assert!(plan.is_err(), "{plan:?}");
    }

    /// A database with no list entries and no leaving times (no user has a list yet) plans nothing
    /// at all: no fetch, not even of a lapsed copy, and no removal.
    #[tokio::test]
    async fn plan_does_nothing_on_a_database_with_no_list_entries() {
        let store = mem_store();
        store
            .put_owned(
                "film".into(),
                owned_record(1, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .put_owned("lapsed".into(), owned_record(2, MediaKind::Movie, mirror()))
            .await
            .unwrap();
        store
            .put_owned("show".into(), owned_record(3, MediaKind::Series, mirror()))
            .await
            .unwrap();
        let torrents = vec![torrent("t1", "film"), torrent("t3", "show")];
        assert!(plan_reconcile_ops(&store, &torrents, u64::MAX / 2, 0)
            .await
            .unwrap()
            .is_empty());
    }

    /// A wholesale-empty listing while the listing cache still holds entries (the scan loop
    /// hasn't accepted the empty account) is suspect: an owned listed movie is NOT re-acquired as
    /// lapsed, and no removal is planned (`execute_remove` couldn't see the torrent to delete it and
    /// would orphan it). Once the cache is empty the empty listing is trusted again.
    #[tokio::test]
    async fn plan_on_a_suspect_empty_listing_neither_reacquires_nor_removes() {
        let store = mem_store();
        list(&store, "alice", MediaType::Movie, 27205, EntryOrigin::Ui, 5).await;
        store
            .put_owned(
                "abc".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        // An owned title nobody lists, long past its delay: a removal on a trusted listing.
        store
            .put_owned(
                "old".into(),
                owned_record(603, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 603), 0).await;
        store
            .put_matches(vec![(
                "t1".into(),
                crate::rd_client::TorrentInfo::default(),
                MediaMetadata {
                    title: "Inception".into(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: None,
                },
            )])
            .await
            .unwrap();
        assert_eq!(
            plan_reconcile_ops(&store, &[], 10_000_000, 604_800)
                .await
                .unwrap(),
            vec![],
            "a suspect empty listing plans neither a re-acquire nor a removal"
        );

        store.remove_infos(vec!["t1".into()]).await.unwrap();
        let ops = plan_reconcile_ops(&store, &[], 10_000_000, 604_800)
            .await
            .unwrap();
        assert!(
            ops.iter()
                .any(|o| matches!(o, ReconcileOp::Acquire { tmdb_id: 27205, .. })),
            "a trusted empty listing re-acquires the lapsed title: {ops:?}"
        );
        assert!(
            ops.iter()
                .any(|o| matches!(o, ReconcileOp::Remove { hash, .. } if hash == "old")),
            "and removes the unlisted one: {ops:?}"
        );
    }

    #[tokio::test]
    async fn plan_ignores_unrelated_torrent() {
        // A torrent whose hash is in neither a list nor the owned records never appears in ops.
        let store = mem_store();
        let torrents = vec![torrent("t1", "DEADBEEF")];
        let ops = plan_reconcile_ops(&store, &torrents, 100, 0).await.unwrap();
        assert_eq!(ops, vec![]);
    }

    #[test]
    fn choose_imdb_prefers_the_hint_then_tmdb_then_none() {
        // The stored hint wins when present.
        assert_eq!(
            choose_imdb(Some("tt_hint".into()), Some("tt_tmdb".into())),
            Some("tt_hint".into())
        );
        // Falls back to TMDB's external id when there is no hint.
        assert_eq!(
            choose_imdb(None, Some("tt_tmdb".into())),
            Some("tt_tmdb".into())
        );
        // A blank hint is ignored (falls through to TMDB).
        assert_eq!(
            choose_imdb(Some("  ".into()), Some("tt_tmdb".into())),
            Some("tt_tmdb".into())
        );
        // No id anywhere → None (caller skips the title quietly — it can't be scraped).
        assert_eq!(choose_imdb(None, None), None);
    }

    #[test]
    fn an_empty_listing_is_suspect_until_seen_three_times_in_a_row_over_ten_minutes() {
        let long = MIN_EMPTY_DURATION;
        assert!(empty_listing_is_suspect(true, 5, 1, long));
        assert!(empty_listing_is_suspect(true, 5, 2, long));
        assert!(
            !empty_listing_is_suspect(true, 5, 3, long),
            "the third consecutive empty listing, ten minutes on, is accepted"
        );
        // At the 10 s minimum scan interval three ticks take 20 s: still suspect until the
        // listing has been empty for the whole time floor, however many ticks that takes.
        for n in [3, 10, 59] {
            assert!(
                empty_listing_is_suspect(true, 5, n, Duration::from_secs(20 + u64::from(n))),
                "{n} empty listings within the time floor are still suspect"
            );
        }
        assert!(
            !empty_listing_is_suspect(true, 0, 1, Duration::ZERO),
            "nothing was known: an empty account is just empty"
        );
        assert!(!empty_listing_is_suspect(false, 5, 0, Duration::ZERO));
    }

    // ── plan_episode_actions (pure: TitleView assembly + reconcile) ───────────

    fn owned_group_show(hashes: &[&str], owned_eps: &[(u32, u32)]) -> OwnedGroup {
        let hv: Vec<String> = hashes.iter().map(|h| h.to_string()).collect();
        OwnedGroup {
            coverage: hv
                .iter()
                .map(|h| RecordCoverage {
                    hash: h.clone(),
                    pending: false,
                    episodes: owned_eps.to_vec(),
                })
                .collect(),
            hashes: hv,
            owned_episodes: owned_eps.to_vec(),
            media_type: MediaType::Show,
            imdb_id: None,
        }
    }

    fn present(hashes: &[&str]) -> std::collections::HashSet<String> {
        hashes.iter().map(|h| h.to_string()).collect()
    }

    fn complete(pairs: &[(u32, u32)]) -> AiredEpisodes {
        AiredEpisodes {
            pairs: pairs.to_vec(),
            complete: true,
            absent_seasons: Vec::new(),
            complete_for_the_plan: true,
        }
    }

    fn episodes(tmdb_id: u64, eps: &[(u32, u32)]) -> Vec<crate::wanted::Action> {
        eps.iter()
            .map(|&(season, episode)| crate::wanted::Action::AcquireEpisode {
                tmdb_id,
                season,
                episode,
            })
            .collect()
    }

    #[test]
    fn plan_episode_actions_acquires_unowned_aired_episode() {
        // A listed show owning S01E01 (present → available) with S01E01+S01E02 aired: only the
        // unowned S01E02 is acquired.
        let owned = owned_group_show(&["h1"], &[(1, 1)]);
        assert_eq!(
            plan_episode_actions(
                100,
                &[lister("alice", &[])],
                Some(&owned),
                &present(&["h1"]),
                &complete(&[(1, 1), (1, 2)]),
                false
            ),
            episodes(100, &[(1, 2)]),
            "only the unowned aired episode is acquired"
        );
    }

    /// An episode every lister has watched is not fetched; one any lister hasn't is.
    #[test]
    fn plan_episode_actions_skips_only_what_every_lister_has_watched() {
        assert_eq!(
            plan_episode_actions(
                100,
                &[lister("a", &[(1, 1), (1, 2)]), lister("b", &[(1, 1)])],
                None,
                &present(&[]),
                &complete(&[(1, 1), (1, 2), (1, 3)]),
                false
            ),
            episodes(100, &[(1, 2), (1, 3)])
        );
    }

    #[test]
    fn plan_episode_actions_never_fetches_specials() {
        assert_eq!(
            plan_episode_actions(
                100,
                &[lister("alice", &[])],
                None,
                &present(&[]),
                &complete(&[(0, 1), (0, 2), (1, 1)]),
                false
            ),
            episodes(100, &[(1, 1)])
        );
    }

    /// A TMDB failure for one season leaves the aired set incomplete: only the episodes it holds
    /// are fetched, never one of the season it could not see.
    #[test]
    fn plan_episode_actions_fetches_only_the_episodes_an_incomplete_aired_set_holds() {
        let partial = AiredEpisodes {
            pairs: vec![(1, 1), (1, 2)],
            complete: false,
            absent_seasons: Vec::new(),
            complete_for_the_plan: false,
        };
        assert_eq!(
            plan_episode_actions(
                100,
                &[lister("alice", &[])],
                None,
                &present(&[]),
                &partial,
                false
            ),
            episodes(100, &[(1, 1), (1, 2)])
        );
    }

    /// Owned show records for the per-episode coverage tests: a present `Verified` S01 pack plus
    /// one S02E01 record of the given status (absent from the listing).
    async fn show_with_absent_single(single_status: OwnedStatus) -> OwnedGroup {
        let store = mem_store();
        let rec = |provides: Vec<(u32, u32)>, status: OwnedStatus| TitleCopy {
            status,
            provides,
            ..owned_record(100, MediaKind::Series, Origin::Fetched)
        };
        store
            .put_owned(
                "pack".into(),
                rec(vec![(1, 1), (1, 2), (1, 3)], OwnedStatus::Verified),
            )
            .await
            .unwrap();
        store
            .put_owned("single".into(), rec(vec![(2, 1)], single_status))
            .await
            .unwrap();
        group_owned_by_tmdb(&store)
            .await
            .remove(&(MediaType::Show, 100))
            .unwrap()
    }

    /// An episode supplied only by a record whose torrent has left the library is not covered just
    /// because another copy of the show is present: nothing else would ever bring it back (no file
    /// is left to read, so on-read repair never fires). A `Pending` record still counts — `observe`
    /// owns it until it settles, and it may simply not be listed yet.
    #[tokio::test]
    async fn plan_episode_actions_reacquires_an_episode_whose_only_copy_left_the_account() {
        let listers = [lister("alice", &[])];
        let aired = complete(&[(1, 1), (1, 2), (1, 3), (2, 1)]);

        let lapsed = show_with_absent_single(OwnedStatus::Verified).await;
        assert_eq!(
            plan_episode_actions(
                100,
                &listers,
                Some(&lapsed),
                &present(&["pack"]),
                &aired,
                false
            ),
            episodes(100, &[(2, 1)]),
            "S02E01 is re-acquired; the present pack still covers S01"
        );

        let pending = show_with_absent_single(OwnedStatus::Pending).await;
        assert!(
            plan_episode_actions(
                100,
                &listers,
                Some(&pending),
                &present(&["pack"]),
                &aired,
                false
            )
            .is_empty(),
            "a Pending copy is observe's: not re-acquired"
        );
    }

    /// A show kept forever restores a lapsed episode even after everyone watched it. With one of its
    /// two packs gone from the library and the other present, the absent pack's watched episodes
    /// are fetched again and the present pack's are not.
    #[test]
    fn plan_episode_actions_restores_a_kept_shows_lapsed_watched_pack() {
        let mut kept = lister("alice", &[(1, 1), (1, 2), (2, 1), (2, 2)]);
        kept.keep_forever = true;
        let group = OwnedGroup {
            hashes: vec!["packa".to_string(), "packb".to_string()],
            owned_episodes: vec![(1, 1), (1, 2), (2, 1), (2, 2)],
            media_type: MediaType::Show,
            coverage: vec![
                RecordCoverage {
                    hash: "packa".to_string(),
                    pending: false,
                    episodes: vec![(1, 1), (1, 2)],
                },
                RecordCoverage {
                    hash: "packb".to_string(),
                    pending: false,
                    episodes: vec![(2, 1), (2, 2)],
                },
            ],
            imdb_id: None,
        };
        let aired = complete(&[(1, 1), (1, 2), (2, 1), (2, 2)]);
        assert_eq!(
            plan_episode_actions(
                100,
                std::slice::from_ref(&kept),
                Some(&group),
                &present(&["packa"]),
                &aired,
                false
            ),
            episodes(100, &[(2, 1), (2, 2)])
        );
        kept.keep_forever = false;
        assert!(
            plan_episode_actions(
                100,
                &[kept],
                Some(&group),
                &present(&["packa"]),
                &aired,
                false
            )
            .is_empty(),
            "without keep-forever a fully watched show fetches nothing"
        );
    }

    /// A wholesale-empty listing while owned records exist is suspect (the scan loop hasn't
    /// accepted it): every owned episode counts as covered, so a spurious empty-but-OK listing
    /// can't start a re-acquire storm. An episode nobody owns is still acquired.
    #[tokio::test]
    async fn plan_episode_actions_on_a_suspect_empty_listing_reacquires_nothing_owned() {
        let group = show_with_absent_single(OwnedStatus::Verified).await;
        assert_eq!(
            plan_episode_actions(
                100,
                &[lister("alice", &[])],
                Some(&group),
                &present(&[]),
                &complete(&[(1, 1), (1, 2), (1, 3), (2, 1), (2, 2)]),
                true
            ),
            episodes(100, &[(2, 2)]),
            "only the never-owned episode is acquired"
        );
    }

    /// A present mirror pack whose `provides` is empty covers nothing on its own. The episodes
    /// `acquire` was found to answer with it count as covered once remembered, so only the rest is
    /// planned; an entry for a copy that has left the listing, or whose record now lists its
    /// episodes, is dropped.
    #[tokio::test]
    async fn plan_episode_actions_counts_episodes_assumed_supplied_by_a_pack_of_unknown_coverage() {
        let store = mem_store();
        store
            .put_owned(
                "hpack".into(),
                TitleCopy {
                    status: OwnedStatus::Verified,
                    ..owned_record(100, MediaKind::Series, mirror())
                },
            )
            .await
            .unwrap();
        let listers = [lister("alice", &[])];
        let present = present(&["hpack"]);
        let aired = complete(&[(1, 1), (1, 2), (1, 3)]);
        let acquires = |owned_by: &std::collections::BTreeMap<(MediaType, u64), OwnedGroup>| {
            plan_episode_actions(
                100,
                &listers,
                owned_by.get(&(MediaType::Show, 100)),
                &present,
                &aired,
                false,
            )
        };
        assert_eq!(
            acquires(&group_owned_by_tmdb(&store).await).len(),
            3,
            "on its own the pack covers nothing"
        );

        let assumed = AssumedCoverage::default();
        assumed.note("HPACK", 100, (1, 1));
        assumed.note("hpack", 100, (1, 2));
        assumed.retain_valid(&store, &present, false).await;
        let mut owned_by = group_owned_by_tmdb(&store).await;
        assumed.apply(&mut owned_by);
        assert_eq!(acquires(&owned_by), episodes(100, &[(1, 3)]));

        // Gone from the listing: forgotten (a suspect empty listing proves nothing, though).
        let empty = std::collections::HashSet::new();
        assumed.retain_valid(&store, &empty, true).await;
        assert_eq!(assumed.lock().len(), 1, "kept on a suspect listing");
        assumed.retain_valid(&store, &empty, false).await;
        assert!(assumed.lock().is_empty());

        // Its episodes now known: the record speaks for itself.
        assumed.note("hpack", 100, (1, 1));
        store
            .set_provides_if_empty("hpack".into(), vec![(1, 1), (1, 2)])
            .await
            .unwrap();
        assumed.retain_valid(&store, &present, false).await;
        assert!(assumed.lock().is_empty());
    }

    /// A torrent that holds two shows, each of unknown coverage (rule 42). The episode `acquire`
    /// found it to supply for one show counts as covered for that show only, and the remembered
    /// answer is judged by the torrent's copy of that show.
    #[tokio::test]
    async fn an_episode_assumed_supplied_by_a_set_counts_for_its_own_show_only() {
        use crate::torrents::fixtures::{added_directly, beside, show};
        let store = mem_store();
        store
            .put_torrent(
                "hset".into(),
                added_directly(
                    vec![show(100, "One", "2001"), show(200, "Two", "2002")],
                    vec![
                        beside("One/Special.mkv", 900_000_000, MediaKind::Series, 100),
                        beside("Two/Special.mkv", 900_000_000, MediaKind::Series, 200),
                    ],
                ),
            )
            .await
            .unwrap();
        let listers = [lister("alice", &[])];
        let present = present(&["hset"]);
        let aired = complete(&[(1, 1), (1, 2)]);
        let assumed = AssumedCoverage::default();
        assumed.note("hset", 100, (1, 1));
        assumed.retain_valid(&store, &present, false).await;
        let mut owned_by = group_owned_by_tmdb(&store).await;
        assumed.apply(&mut owned_by);
        let acquires = |tmdb_id: u64| {
            plan_episode_actions(
                tmdb_id,
                &listers,
                owned_by.get(&(MediaType::Show, tmdb_id)),
                &present,
                &aired,
                false,
            )
        };
        assert_eq!(acquires(100), episodes(100, &[(1, 2)]));
        assert_eq!(acquires(200), episodes(200, &[(1, 1), (1, 2)]));
    }

    // ── execute_remove (mem Store + MockProvider) ─────────────────────────────

    #[tokio::test]
    async fn execute_remove_drops_owned_and_selection() {
        use crate::scraper::MediaKind;
        use crate::store::{movie_slot, OwnedStatus, SelectionEntry};
        use crate::torrents::TitleCopy;
        use crate::vfs::{MediaMetadata, MediaType};
        let store = mem_store();
        let req = AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: None,
            spoken_languages: Some(vec![]),
            metadata: MediaMetadata {
                title: "M".into(),
                year: None,
                media_type: MediaType::Movie,
                external_id: Some("tmdb:27205".into()),
            },
        };
        store
            .put_owned(
                "h1".into(),
                TitleCopy {
                    request: req,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "h1".into(),
                    file_path: "m.mkv".into(),
                },
            )
            .await
            .unwrap();

        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "tid".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        execute_remove(
            &provider,
            &torrents,
            &store,
            &idle,
            Duration::from_secs(300),
            "h1",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert!(store.get_owned("h1".into()).await.is_none());
        assert!(
            store.get_selection(movie_slot(27205)).await.is_none(),
            "removal must clear the selection slot"
        );
    }

    #[tokio::test]
    async fn execute_remove_defers_when_library_active() {
        // A removal must NOT fire while something is being streamed (multi-user stream protection):
        // the owned record + selection are left intact for a later (idle) tick.
        use crate::store::{movie_slot, SelectionEntry};
        let store = mem_store();
        store
            .put_owned(
                "h1".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "h1".into(),
                    file_path: "m.mkv".into(),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "tid".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let activity = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        activity.touch("h1").await; // an active read of the torrent being removed
        execute_remove(
            &provider,
            &torrents,
            &store,
            &activity,
            Duration::from_secs(300),
            "h1",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "an active library must NOT issue any provider delete"
        );
        assert!(
            store.get_owned("h1".into()).await.is_some(),
            "an active library must defer the removal (owned record kept for retry)"
        );
        assert!(
            store.get_selection(movie_slot(27205)).await.is_some(),
            "the selection slot must be kept while deferred"
        );
    }

    /// Start-up grace: a lifecycle removal right after the process starts (fresh tracker, no read
    /// history yet) defers for the first idle window, exactly like an active library.
    #[tokio::test]
    async fn execute_remove_defers_during_the_startup_grace() {
        let store = mem_store();
        store
            .put_owned(
                "h1".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "tid".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let fresh = Arc::new(crate::read_activity::ReadActivity::new());
        execute_remove(
            &provider,
            &torrents,
            &store,
            &fresh,
            Duration::from_secs(300),
            "h1",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "no delete during the grace"
        );
        assert!(
            store.get_owned("h1".into()).await.is_some(),
            "kept for a later tick"
        );
    }

    #[tokio::test]
    async fn execute_remove_deletes_torrent_and_owned_record() {
        let store = mem_store();
        store
            .put_owned(
                "h1".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = vec![torrent("t1", "H1")]; // hash case differs from stored "h1"
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        execute_remove(
            &provider,
            &torrents,
            &store,
            &idle,
            Duration::from_secs(300),
            "h1",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["t1".to_string()],
            "the torrent must be deleted"
        );
        assert!(
            store.get_owned("h1".to_string()).await.is_none(),
            "the owned record must be removed"
        );
    }

    /// Every listed torrent of a removed hash is deleted (a same-hash duplicate the idle-gated scan
    /// dedup hasn't deleted yet would otherwise survive and be re-mirrored as an empty-provenance
    /// copy the lifecycle never removes), and the hash's authoritative identification goes with its
    /// owned record, like on every other destructive path.
    #[tokio::test]
    async fn execute_remove_deletes_every_same_hash_torrent_and_the_authoritative_id() {
        let store = mem_store();
        store
            .put_owned(
                "h1".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .put_authoritative(
                "h1".into(),
                MediaMetadata {
                    title: "Inception".into(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: Some("tmdb:27205".into()),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = vec![
            torrent("t1", "H1"),
            torrent("t2", "h1"),
            torrent("t3", "other"),
        ];
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        execute_remove(
            &provider,
            &torrents,
            &store,
            &idle,
            Duration::from_secs(300),
            "h1",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["t1".to_string(), "t2".to_string()],
            "both copies of the hash are deleted, nothing else"
        );
        assert!(store.get_owned("h1".to_string()).await.is_none());
        assert!(
            store.authoritative_meta("h1".to_string()).await.is_none(),
            "the authoritative row is dropped with the owned record"
        );
    }

    #[tokio::test]
    async fn execute_remove_keeps_owned_record_when_delete_fails() {
        // On a delete_torrent failure, execute_remove must KEEP the owned record (and its selection)
        // so the next reconcile tick re-derives and retries the removal, rather than orphaning the
        // torrent on the provider.
        use crate::store::{movie_slot, SelectionEntry};
        let store = mem_store();
        store
            .put_owned(
                "h1".into(),
                owned_record(27205, MediaKind::Movie, Origin::Fetched),
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "h1".into(),
                    file_path: "m.mkv".into(),
                },
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_delete: true,
            ..Default::default()
        });
        let torrents = vec![torrent("t1", "h1")];
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        execute_remove(
            &provider,
            &torrents,
            &store,
            &idle,
            Duration::from_secs(300),
            "h1",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert!(
            store.get_owned("h1".to_string()).await.is_some(),
            "a failed delete must leave the owned record for the next tick to retry"
        );
        assert!(
            store.get_selection(movie_slot(27205)).await.is_some(),
            "a failed delete must leave the selection slot intact"
        );
    }

    // ── reconcile_wanted (mem Store + MockProvider) ───────────────────────────

    /// When `get_torrents` fails, `reconcile_wanted` must early-return without executing any ops:
    /// no `delete_torrent` call and no owned records removed. Without the guard, a failed fetch
    /// defaults to an empty listing.
    #[tokio::test]
    async fn reconcile_wanted_skips_tick_when_get_torrents_fails() {
        let store = mem_store();
        // A show nobody lists, long past its delay: removed on any trusted listing.
        store
            .put_owned(
                "aaa".into(),
                owned_record(1396, MediaKind::Series, Origin::Fetched),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Show, 1396), 0).await;

        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_get_torrents: true,
            deleted: deleted.clone(),
            ..Default::default()
        });

        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;

        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            WatchlistRun {
                now: 10_000_000,
                config: &super::test_support::config_with_delay(0),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;

        assert!(
            deleted.lock().unwrap().is_empty(),
            "delete_torrent must not be called when get_torrents fails"
        );
        assert!(
            store.get_owned("aaa".to_string()).await.is_some(),
            "owned record must survive a skipped tick"
        );
    }

    /// A show nobody lists is deleted from the provider, owned record and all, once its removal
    /// delay has passed, and not a second earlier.
    #[tokio::test]
    async fn reconcile_wanted_removes_an_unlisted_title_once_its_delay_has_passed() {
        let store = mem_store();
        store
            .put_owned(
                "aaa".into(),
                owned_record(1396, MediaKind::Series, mirror()),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Show, 1396), 1_000).await;
        identify(&store, &[("t1", "AAA")]).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t1", "AAA")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let config = super::test_support::default_config();
        let gate = crate::account_move::RunGate::default();
        let run = |now: u64| {
            reconcile_wanted(
                &engine,
                &provider,
                &tmdb,
                &store,
                &idle,
                Duration::from_secs(300),
                WatchlistRun {
                    now,
                    config: &config,
                    gate: &gate,
                },
            )
        };

        run(1_000 + 604_799).await;
        assert!(deleted.lock().unwrap().is_empty(), "inside the delay");
        assert!(store.get_owned("aaa".into()).await.is_some());

        run(1_000 + 604_800).await;
        assert_eq!(deleted.lock().unwrap().as_slice(), &["t1".to_string()]);
        assert!(store.get_owned("aaa".into()).await.is_none());
    }

    /// A correction of a torrent the list rule is deleting is refused as changed, so it is never
    /// written over a copy that is going: the removal checks the torrent again and holds it from
    /// that check to the end of its deletes.
    #[tokio::test]
    async fn a_correction_is_refused_while_the_list_rule_deletes_its_torrent() {
        let store = mem_store();
        store
            .put_owned(
                "aaa".into(),
                owned_record(1396, MediaKind::Series, mirror()),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Show, 1396), 1_000).await;
        identify(&store, &[("t1", "AAA")]).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let corrected = Arc::new(super::test_support::CorrectedAtTheFirstDelete {
            inner: MockProvider {
                torrents: vec![torrent("t1", "AAA")],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            hashes: vec!["aaa"],
            applied: std::sync::Mutex::new(Vec::new()),
        });
        let provider: Arc<dyn DebridProvider> = corrected.clone();
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let config = super::test_support::default_config();
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            WatchlistRun {
                now: 1_000 + 604_800,
                config: &config,
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;

        assert_eq!(deleted.lock().unwrap().as_slice(), &["t1".to_string()]);
        assert_eq!(
            corrected.applied.lock().unwrap().as_slice(),
            &[("aaa".to_string(), false)]
        );
        assert!(store.get_owned("aaa".into()).await.is_none());
        assert!(store.corrections_of("aaa".into()).await.unwrap().is_empty());
    }

    /// A provider over `inner` whose first `delete_torrent` applies `changes` to the lists before
    /// it deletes, as a user putting a title back while a run removes another would.
    struct ListsChangeOnDelete {
        inner: MockProvider,
        store: Store,
        changes: std::sync::Mutex<Option<Vec<ListChange>>>,
    }

    impl std::fmt::Debug for ListsChangeOnDelete {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ListsChangeOnDelete")
                .finish_non_exhaustive()
        }
    }

    #[async_trait::async_trait]
    impl DebridProvider for ListsChangeOnDelete {
        fn name(&self) -> &'static str {
            "lists-change-on-delete"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(
            &self,
            id: &str,
        ) -> Result<crate::rd_client::TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            let changes = self.changes.lock().unwrap().take();
            if let Some(changes) = changes {
                self.store.apply_list_changes(changes, 2_000).await.unwrap();
            }
            self.inner.delete_torrent(id).await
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

    /// Two movies nobody lists, both past their delay: one run plans both removals. While it
    /// deletes the first, a user puts the second back on a list. The run reads the lists again
    /// before the second's deletes, so the second is not deleted: its owned record stays, and the
    /// entry has cleared its leaving time.
    #[tokio::test]
    async fn a_title_put_back_on_a_list_during_the_run_is_not_removed() {
        let store = mem_store();
        for (hash, id) in [("aaa", 1), ("bbb", 2)] {
            store
                .put_owned(hash.into(), owned_record(id, MediaKind::Movie, mirror()))
                .await
                .unwrap();
            leaving(&store, (MediaType::Movie, id), 1_000).await;
        }
        identify(&store, &[("t1", "aaa"), ("t2", "bbb")]).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let put_back = ListChange::Add(ListEntry {
            user_id: "u1".into(),
            media_type: MediaType::Movie,
            tmdb_id: 2,
            added_at: 2_000,
            origin: EntryOrigin::Ui,
            keep_forever: false,
            counts_from: None,
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(ListsChangeOnDelete {
            inner: MockProvider {
                torrents: vec![torrent("t1", "aaa"), torrent("t2", "bbb")],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            changes: std::sync::Mutex::new(Some(vec![put_back])),
        });
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: 1_000 + 604_800,
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        assert_eq!(
            plan_reconcile_ops(
                &store,
                &provider.get_torrents().await.unwrap(),
                run.now,
                604_800
            )
            .await
            .unwrap()
            .iter()
            .filter(|o| matches!(o, ReconcileOp::Remove { .. }))
            .count(),
            2,
            "both are due when the run plans"
        );

        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;

        assert_eq!(deleted.lock().unwrap().as_slice(), &["t1".to_string()]);
        assert!(store.get_owned("aaa".into()).await.is_none());
        assert!(store.get_owned("bbb".into()).await.is_some());
        assert!(store.all_leaving().await.is_empty());
        assert_eq!(store.all_list_entries().await.len(), 1);
    }

    /// One run plans two removals: a film's own torrent, and a set fetched for another film that
    /// also holds a film which only came along. While the run deletes the first, a user lists the
    /// film that came along. The set now holds a kept title, so the run does not delete it, though
    /// the film it was fetched for is still due.
    #[tokio::test]
    async fn a_removal_is_called_off_when_a_title_of_the_torrent_went_back_on_a_list_meanwhile() {
        use crate::torrents::fixtures::film;
        let store = mem_store();
        let skyfall = film(37724, "Skyfall", "2012");
        let spectre = film(206647, "Spectre", "2015");
        store
            .put_torrent("aaa".into(), fetched_set(&skyfall, vec![skyfall.clone()]))
            .await
            .unwrap();
        store
            .put_torrent(
                "set".into(),
                fetched_set(
                    &spectre,
                    vec![spectre.clone(), film(10764, "Quantum of Solace", "2008")],
                ),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 37724), 1_000).await;
        leaving(&store, (MediaType::Movie, 206647), 1_000).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let listed_meanwhile = ListChange::Add(ListEntry {
            user_id: "u1".into(),
            media_type: MediaType::Movie,
            tmdb_id: 10764,
            added_at: 2_000,
            origin: EntryOrigin::Ui,
            keep_forever: false,
            counts_from: None,
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(ListsChangeOnDelete {
            inner: MockProvider {
                torrents: vec![torrent("t1", "aaa"), torrent("t2", "set")],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            changes: std::sync::Mutex::new(Some(vec![listed_meanwhile])),
        });
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: 1_000 + 604_800,
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        assert_eq!(
            plan_reconcile_ops(
                &store,
                &provider.get_torrents().await.unwrap(),
                run.now,
                604_800
            )
            .await
            .unwrap(),
            vec![
                ReconcileOp::Remove {
                    hash: "aaa".into(),
                    due: vec![(MediaType::Movie, 37724)],
                },
                ReconcileOp::Remove {
                    hash: "set".into(),
                    due: vec![(MediaType::Movie, 206647)],
                },
            ],
            "both are due when the run plans"
        );

        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;

        assert_eq!(deleted.lock().unwrap().as_slice(), &["t1".to_string()]);
        assert!(store.get_torrent("aaa".into()).await.is_none());
        assert!(store.get_torrent("set".into()).await.is_some());
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Movie, 206647, 1_000)],
            "Spectre is still leaving, and stays while the set is kept for Quantum of Solace"
        );
    }

    /// One run plans two removals. While it deletes the first, a user puts the second film back on
    /// a list and takes it off again, which starts its delay afresh. The run does not delete the
    /// second torrent: its film is no longer due.
    #[tokio::test]
    async fn a_title_put_back_and_taken_off_again_during_the_run_is_not_removed() {
        let store = mem_store();
        for (hash, id) in [("aaa", 1), ("bbb", 2)] {
            store
                .put_owned(hash.into(), owned_record(id, MediaKind::Movie, mirror()))
                .await
                .unwrap();
            leaving(&store, (MediaType::Movie, id), 1_000).await;
        }
        identify(&store, &[("t1", "aaa"), ("t2", "bbb")]).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let back_and_off = vec![
            ListChange::Add(ListEntry {
                user_id: "u1".into(),
                media_type: MediaType::Movie,
                tmdb_id: 2,
                added_at: 2_000,
                origin: EntryOrigin::Ui,
                keep_forever: false,
                counts_from: None,
            }),
            ListChange::Remove {
                user_id: "u1".into(),
                media_type: MediaType::Movie,
                tmdb_id: 2,
                reason: crate::watchlist::LeftReason::Removed,
            },
        ];
        let provider: Arc<dyn DebridProvider> = Arc::new(ListsChangeOnDelete {
            inner: MockProvider {
                torrents: vec![torrent("t1", "aaa"), torrent("t2", "bbb")],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            changes: std::sync::Mutex::new(Some(back_and_off)),
        });
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: 1_000 + 604_800,
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        assert_eq!(
            plan_reconcile_ops(
                &store,
                &provider.get_torrents().await.unwrap(),
                run.now,
                604_800
            )
            .await
            .unwrap()
            .len(),
            2,
            "both are due when the run plans"
        );

        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;

        assert_eq!(deleted.lock().unwrap().as_slice(), &["t1".to_string()]);
        assert!(store.get_owned("bbb".into()).await.is_some());
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Movie, 2, 2_000)],
            "film 2 is leaving again, from when it came off"
        );
    }

    /// A provider over `inner` whose first `delete_torrent` makes the torrent records unreadable
    /// before it deletes.
    struct RecordsUnreadableOnDelete {
        inner: MockProvider,
        store: Store,
        broken: std::sync::atomic::AtomicBool,
    }

    impl std::fmt::Debug for RecordsUnreadableOnDelete {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RecordsUnreadableOnDelete")
                .finish_non_exhaustive()
        }
    }

    #[async_trait::async_trait]
    impl DebridProvider for RecordsUnreadableOnDelete {
        fn name(&self) -> &'static str {
            "records-unreadable-on-delete"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(
            &self,
            id: &str,
        ) -> Result<crate::rd_client::TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            if !self.broken.swap(true, Ordering::SeqCst) {
                self.store
                    .make_setup_table_unreadable(crate::store::SetupTable::Owned);
            }
            self.inner.delete_torrent(id).await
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

    /// When the torrent records cannot be read again before a torrent's deletes, the torrent is
    /// skipped: a table that cannot be read after the run's first delete stops every later
    /// removal of the run.
    #[tokio::test]
    async fn a_failed_read_of_the_records_before_a_removal_removes_nothing() {
        let store = mem_store();
        for (hash, id) in [("aaa", 1), ("bbb", 2)] {
            store
                .put_owned(hash.into(), owned_record(id, MediaKind::Movie, mirror()))
                .await
                .unwrap();
            leaving(&store, (MediaType::Movie, id), 1_000).await;
        }
        identify(&store, &[("t1", "aaa"), ("t2", "bbb")]).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(RecordsUnreadableOnDelete {
            inner: MockProvider {
                torrents: vec![torrent("t1", "aaa"), torrent("t2", "bbb")],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            broken: std::sync::atomic::AtomicBool::new(false),
        });
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: 1_000 + 604_800,
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        assert_eq!(
            plan_reconcile_ops(
                &store,
                &provider.get_torrents().await.unwrap(),
                run.now,
                604_800
            )
            .await
            .unwrap()
            .len(),
            2,
            "both are due when the run plans"
        );

        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;

        assert_eq!(
            deleted.lock().unwrap().as_slice(),
            &["t1".to_string()],
            "the second torrent is not deleted"
        );
    }

    /// When the lists cannot be read again before a title's deletes, the title is skipped: a row
    /// in the watchlist table that does not decode (which the plan's own read skips) stops every
    /// removal of the run.
    #[tokio::test]
    async fn a_failed_read_of_the_lists_before_a_removal_removes_nothing() {
        let store = mem_store();
        store
            .put_owned("aaa".into(), owned_record(1, MediaKind::Movie, mirror()))
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 1), 1_000).await;
        identify(&store, &[("t1", "aaa")]).await;
        store.put_undecodable_list_row(crate::store::ListTable::Entries);
        let torrents = vec![torrent("t1", "aaa")];
        assert_eq!(
            plan_reconcile_ops(&store, &torrents, 1_000 + 604_800, 604_800)
                .await
                .unwrap()
                .len(),
            1,
            "the plan's read skips the bad row and plans the removal"
        );
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents,
            deleted: deleted.clone(),
            ..Default::default()
        });
        let tmdb = Arc::new(crate::tmdb_client::TmdbClient::offline().await);
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());

        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            WatchlistRun {
                now: 1_000 + 604_800,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;

        assert!(deleted.lock().unwrap().is_empty());
        assert!(store.get_owned("aaa".into()).await.is_some());
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Movie, 1, 1_000)]
        );
    }

    /// TorBox at its active-download limit queues every add (the client deletes the queued entry and
    /// reports the provider busy). Once one acquire meets that, the rest of the reconcile adds
    /// nothing, rather than scraping, listing, adding and deleting once per listed title, while its
    /// removals still run.
    #[tokio::test]
    async fn reconcile_wanted_stops_acquiring_once_the_provider_is_busy() {
        use crate::test_loopback::routes::{spawn, Reply};
        let details = r#"{"title":"Some Title","release_date":"2020-01-01","original_language":"en","spoken_languages":[]}"#;
        let server = spawn(vec![
            ("/movie/10?api_key=k", Reply::json(details)),
            ("/movie/11?api_key=k", Reply::json(details)),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = mem_store();
        for tmdb_id in [10, 11] {
            list(
                &store,
                "alice",
                MediaType::Movie,
                tmdb_id,
                EntryOrigin::Ui,
                5,
            )
            .await;
            store
                .put_title(
                    MediaType::Movie,
                    tmdb_id,
                    title_with_imdb(&format!("tt00000{tmdb_id}")),
                )
                .await
                .unwrap();
        }
        // An owned show nobody lists, past its delay: a removal.
        store
            .put_owned(
                "aaa".into(),
                owned_record(1396, MediaKind::Series, Origin::Fetched),
            )
            .await
            .unwrap();
        leaving(&store, (MediaType::Show, 1396), 0).await;
        identify(&store, &[("t1", "AAA")]).await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t1", "AAA")],
            add_magnet_busy: true,
            added: added.clone(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper {
                candidates: vec![super::test_support::any_title_candidate("hc")],
                ..Default::default()
            }),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            WatchlistRun {
                now: 100,
                config: &super::test_support::config_with_delay(0),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "one add met the busy provider; the other listed movie is not tried"
        );
        assert_eq!(
            deleted.lock().unwrap().as_slice(),
            &["t1".to_string()],
            "the removal still runs"
        );
    }

    /// The reconcile job over `provider`, with a TMDB that serves the details of each movie in
    /// `movie_ids` and a scraper that finds nothing for any of them.
    struct ReconcileRig {
        tmdb: Arc<TmdbClient>,
        provider: Arc<dyn DebridProvider>,
        scraper: Arc<crate::scraper::MockScraper>,
        engine: AcquisitionEngine,
        idle: Arc<crate::read_activity::ReadActivity>,
    }

    impl ReconcileRig {
        async fn new(store: &Store, provider: Arc<dyn DebridProvider>, movie_ids: &[u64]) -> Self {
            Self::with_routes(store, provider, movie_ids, Vec::new())
                .await
                .0
        }

        /// [`Self::new`], with TMDB also answering `routes`, and the TMDB stub, which counts what
        /// it was asked.
        async fn with_routes(
            store: &Store,
            provider: Arc<dyn DebridProvider>,
            movie_ids: &[u64],
            routes: Vec<(String, crate::test_loopback::routes::Reply)>,
        ) -> (Self, crate::test_loopback::routes::Server) {
            use crate::test_loopback::routes::{spawn, Reply};
            let details = r#"{"title":"Some Title","release_date":"2020-01-01","original_language":"en","spoken_languages":[]}"#;
            let mut targets: Vec<(String, Reply)> = movie_ids
                .iter()
                .map(|id| (format!("/movie/{id}?api_key=k"), Reply::json(details)))
                .collect();
            targets.extend(routes);
            let server = spawn(
                targets
                    .iter()
                    .map(|(t, reply)| (t.as_str(), reply.clone()))
                    .collect(),
            )
            .await;
            let tmdb =
                Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
            let scraper = Arc::new(crate::scraper::MockScraper::default());
            let engine = super::test_support::test_engine(
                provider.clone(),
                store.clone(),
                scraper.clone(),
                None,
                tmdb.clone(),
            )
            .await;
            let rig = Self {
                tmdb,
                provider,
                scraper,
                engine,
                idle: Arc::new(crate::read_activity::ReadActivity::without_startup_grace()),
            };
            (rig, server)
        }

        /// One reconcile run at `now` with a seven-day removal delay.
        async fn run(&self, store: &Store, now: u64, fetch_budget: usize) {
            reconcile_wanted(
                &self.engine,
                &self.provider,
                &self.tmdb,
                store,
                &self.idle,
                Duration::from_secs(300),
                WatchlistRun {
                    now,
                    config: &super::test_support::config_with_budget(fetch_budget),
                    gate: &crate::account_move::RunGate::default(),
                },
            )
            .await
        }
    }

    /// Put movie `tmdb_id` on u1's list (added at `added_at` by `origin`) with a title record
    /// whose IMDB id is `tt000000<tmdb_id>`.
    async fn list_movie(store: &Store, tmdb_id: u64, origin: EntryOrigin, added_at: u64) {
        list(store, "u1", MediaType::Movie, tmdb_id, origin, added_at).await;
        store
            .put_title(
                MediaType::Movie,
                tmdb_id,
                title_with_imdb(&format!("tt000000{tmdb_id}")),
            )
            .await
            .unwrap();
    }

    /// A run starts at most `fetch_budget` searches, the titles added in the UI first (oldest
    /// entry first), and records a miss for each search that found nothing.
    #[tokio::test]
    async fn reconcile_spends_at_most_its_budget_and_takes_ui_added_titles_first() {
        let store = mem_store();
        list_movie(&store, 1, EntryOrigin::Setup, 10).await;
        list_movie(&store, 2, EntryOrigin::Ui, 30).await;
        list_movie(&store, 3, EntryOrigin::Ui, 20).await;
        let rig = ReconcileRig::new(&store, Arc::new(MockProvider::default()), &[1, 2, 3]).await;

        rig.run(&store, 1000, 2).await;

        assert_eq!(
            rig.scraper.asked(),
            vec!["tt0000003".to_string(), "tt0000002".to_string()]
        );
        let mut missed: Vec<String> = store.all_fetch_misses().await.into_keys().collect();
        missed.sort();
        assert_eq!(
            missed,
            vec![crate::store::movie_slot(2), crate::store::movie_slot(3)],
            "movie 1 was not searched, so it has no miss"
        );
    }

    /// After a search finds nothing, the movie is not searched again until a day has passed.
    #[tokio::test]
    async fn a_search_that_finds_nothing_is_not_repeated_within_a_day() {
        let store = mem_store();
        list_movie(&store, 1, EntryOrigin::Ui, 10).await;
        let rig = ReconcileRig::new(&store, Arc::new(MockProvider::default()), &[1]).await;

        rig.run(&store, 1000, 60).await;
        rig.run(&store, 1000 + 86_399, 60).await;
        assert_eq!(rig.scraper.call_count(), 1);
        rig.run(&store, 1000 + 86_400, 60).await;
        assert_eq!(rig.scraper.call_count(), 2);
    }

    /// Finding 34 of the follow-up: a listed movie with no IMDB id anywhere cannot be searched.
    /// The run that learns it records a mark for the movie's slot, and the next run before the
    /// day is up spends none of its budget on the movie, so another listed movie gets the search.
    /// A run a day on asks TMDB again and marks it a second time, which waits a week. Once the
    /// movie has an id, the search that starts and finds nothing leaves an ordinary first miss.
    #[tokio::test]
    async fn a_movie_with_no_imdb_id_is_marked_and_waits_without_spending_the_budget() {
        use crate::fetch_pacing::FetchMiss;
        use crate::store::movie_slot;
        use crate::test_loopback::routes::Reply;
        let store = mem_store();
        // Movie 1, added in the UI, goes first; it has no IMDB id stored or at TMDB.
        list(&store, "u1", MediaType::Movie, 1, EntryOrigin::Ui, 5).await;
        list_movie(&store, 2, EntryOrigin::Setup, 10).await;
        let (rig, tmdb) = ReconcileRig::with_routes(
            &store,
            Arc::new(MockProvider::default()),
            &[1, 2],
            vec![(
                "/movie/1/external_ids?api_key=k".into(),
                Reply::json(r#"{"imdb_id":null}"#),
            )],
        )
        .await;
        let mark = |misses, last_at| FetchMiss {
            misses,
            last_at,
            no_imdb_id: true,
        };

        rig.run(&store, 1000, 1).await;
        assert_eq!(tmdb.hits("/movie/1/external_ids"), 1);
        assert_eq!(
            rig.scraper.call_count(),
            0,
            "the budget of one went on movie 1"
        );
        assert_eq!(
            store.all_fetch_misses().await.get(&movie_slot(1)),
            Some(&mark(1, 1000))
        );

        rig.run(&store, 1000 + 86_399, 1).await;
        assert_eq!(tmdb.hits("/movie/1/external_ids"), 1, "not due yet");
        assert_eq!(rig.scraper.asked(), vec!["tt0000002".to_string()]);

        rig.run(&store, 1000 + 86_400, 1).await;
        assert_eq!(tmdb.hits("/movie/1/external_ids"), 2, "due a day on");
        assert_eq!(
            store.all_fetch_misses().await.get(&movie_slot(1)),
            Some(&mark(2, 1000 + 86_400))
        );
        rig.run(&store, 1000 + 86_400 + 604_799, 60).await;
        assert_eq!(
            tmdb.hits("/movie/1/external_ids"),
            2,
            "a second mark waits a week"
        );

        // TMDB now gives the movie an id: the search starts, finds nothing, and leaves an
        // ordinary first miss in place of the mark.
        store
            .put_title(MediaType::Movie, 1, title_with_imdb("tt0000001"))
            .await
            .unwrap();
        let later = 1000 + 86_400 + 604_800;
        rig.run(&store, later, 60).await;
        assert!(rig.scraper.asked().contains(&"tt0000001".to_string()));
        assert_eq!(
            store.all_fetch_misses().await.get(&movie_slot(1)),
            Some(&FetchMiss {
                misses: 1,
                last_at: later,
                no_imdb_id: false
            })
        );
    }

    /// Finding 34 of the follow-up: a run that cannot read TMDB for a listed movie's IMDB id
    /// learns nothing of the movie, so it records nothing, and the next run tries it again.
    #[tokio::test]
    async fn a_movie_tmdb_cannot_answer_for_is_not_marked() {
        let store = mem_store();
        list(&store, "u1", MediaType::Movie, 1, EntryOrigin::Ui, 5).await;
        // TMDB answers 404 for the movie's external ids: the request fails.
        let (rig, tmdb) =
            ReconcileRig::with_routes(&store, Arc::new(MockProvider::default()), &[1], Vec::new())
                .await;

        rig.run(&store, 1000, 60).await;
        assert_eq!(tmdb.hits("/movie/1/external_ids"), 1);
        assert!(store.all_fetch_misses().await.is_empty());
        rig.run(&store, 1001, 60).await;
        assert_eq!(tmdb.hits("/movie/1/external_ids"), 2);
    }

    /// While another title's leaving row cannot be read, the reconcile job fetches nothing: its
    /// list rules read every leaving row, fail, and end the run before it reconciles. So the reap
    /// of a listed movie's dead copy must replace it itself, and it does, since it judges the movie
    /// by the movie's own leaving row.
    #[tokio::test]
    async fn a_listed_movie_reaped_while_a_leaving_row_is_unreadable_is_replaced_by_the_reap() {
        let store = mem_store();
        list_movie(&store, 1, EntryOrigin::Ui, 10).await;
        let mut dead = owned_record(1, MediaKind::Movie, Origin::Fetched);
        dead.request.imdb_id = "tt0000001".into();
        dead.status = OwnedStatus::Verified;
        store.put_owned("deadhash".into(), dead).await.unwrap();
        store.put_undecodable_list_row(crate::store::ListTable::Leaving);
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let scraper = Arc::new(crate::scraper::MockScraper::default());
        let mut app =
            super::test_support::app_before_setup(store.clone(), provider.clone(), None, false)
                .await;
        let tmdb = app.tmdb_client.clone();
        app.engine = Arc::new(
            super::test_support::test_engine(provider, store.clone(), scraper.clone(), None, tmdb)
                .await,
        );
        let (_shutdown, rx) = tokio::sync::watch::channel(false);
        let namer = crate::scheduler::TitleNamer::new(rx);

        // The real job, in this state, fetches nothing.
        crate::scheduler::reconcile_job(&app, &namer, 1000).await;
        assert_eq!(scraper.call_count(), 0, "the job ended at its list rules");

        // The reap replaces the copy.
        let listing = vec![Torrent {
            id: "d1".into(),
            hash: "deadhash".into(),
            status: "dead".into(),
            ..Default::default()
        }];
        app.engine.observe(&listing).await;

        assert!(store.get_owned("deadhash".into()).await.is_none());
        assert_eq!(scraper.asked(), vec!["tt0000001".to_string()]);
    }

    /// Rule 38: a settled set fetched for film 1 also held films 2 and 3, and the debrid service
    /// reports it dead. `observe` fetches film 1 again at once and wakes the reconcile job, whose
    /// run fetches film 2, which a user lists. Film 3, which nobody lists, is never searched for.
    #[tokio::test]
    async fn nothing_is_fetched_for_a_title_nobody_lists() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let store = mem_store();
        list_movie(&store, 1, EntryOrigin::Ui, 10).await;
        list_movie(&store, 2, EntryOrigin::Ui, 20).await;
        let (one, two, three) = (
            film(1, "One", "2001"),
            film(2, "Two", "2002"),
            film(3, "Three", "2003"),
        );
        store
            .put_torrent(
                "hset".into(),
                fetched(
                    &one,
                    vec![one.clone(), two, three],
                    vec![
                        film_file("One.2001.mkv", 2_000_000_000, 1),
                        film_file("Two.2002.mkv", 2_000_000_000, 2),
                        film_file("Three.2003.mkv", 2_000_000_000, 3),
                    ],
                ),
            )
            .await
            .unwrap();
        let listing = vec![Torrent {
            id: "tset".into(),
            hash: "hset".into(),
            status: "dead".into(),
            ..Default::default()
        }];
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing.clone(),
            ..Default::default()
        });
        let rig = ReconcileRig::new(&store, provider, &[1, 2, 3]).await;
        let nudged = rig.engine.reconcile_nudge().subscribe();

        rig.engine.observe(&listing).await;
        rig.run(&store, 1000, 60).await;

        let mut asked = rig.scraper.asked();
        asked.sort();
        asked.dedup();
        assert_eq!(
            asked,
            vec!["tt0000001".to_string(), "tt0000002".to_string()]
        );
        assert!(nudged.has_changed().unwrap(), "the reap woke the job");
    }

    /// Rule 38 for torrents added directly: three hand-added films are found dead, film 1 on a
    /// list, film 2 leaving and film 3 on no list. `observe` searches for none of them at once and
    /// wakes the reconcile job, whose run fetches film 1 alone.
    #[tokio::test]
    async fn a_dead_torrent_added_directly_is_fetched_again_only_for_a_listed_title() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let store = mem_store();
        list_movie(&store, 1, EntryOrigin::Ui, 10).await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 2)], 50)
            .await
            .unwrap();
        let mut listing = Vec::new();
        for (id, name, year) in [(1, "One", "2001"), (2, "Two", "2002"), (3, "Three", "2003")] {
            let hash = format!("h{id}");
            store
                .put_torrent(
                    hash.clone(),
                    added_directly(
                        vec![film(id, name, year)],
                        vec![film_file(&format!("{name}.{year}.mkv"), 2_000_000_000, id)],
                    ),
                )
                .await
                .unwrap();
            listing.push(Torrent {
                id: format!("t{id}"),
                hash,
                status: "dead".into(),
                ..Default::default()
            });
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing.clone(),
            ..Default::default()
        });
        let rig = ReconcileRig::new(&store, provider, &[1, 2, 3]).await;
        let nudged = rig.engine.reconcile_nudge().subscribe();

        rig.engine.observe(&listing).await;
        assert_eq!(
            rig.scraper.call_count(),
            0,
            "nothing is searched for at once"
        );
        assert!(nudged.has_changed().unwrap(), "the reap woke the job");
        rig.run(&store, 1000, 60).await;

        assert_eq!(rig.scraper.asked(), vec!["tt0000001".to_string()]);
    }

    /// A title that has a leaving time and no owned record left loses both its leaving time and
    /// its fetch misses at the start of the next run.
    #[tokio::test]
    async fn a_completed_removal_clears_the_leaving_time_and_the_fetch_misses() {
        let store = mem_store();
        leaving(&store, (MediaType::Movie, 1), 500).await;
        store
            .record_fetch_miss(crate::store::movie_slot(1), 400)
            .await
            .unwrap();
        let rig = ReconcileRig::new(&store, Arc::new(MockProvider::default()), &[]).await;

        rig.run(&store, 1000, 60).await;

        assert!(store.all_leaving().await.is_empty());
        assert!(store.all_fetch_misses().await.is_empty());
    }

    /// A removal that completes clears the title's leaving time and fetch misses in the same run,
    /// and records the removed hash. One deferred because the library is being read, or one whose
    /// delete fails, keeps the owned record, the leaving time and the misses, and records nothing.
    #[tokio::test]
    async fn a_completed_removal_clears_the_leaving_time_in_the_same_run() {
        for case in ["completed", "deferred", "failed"] {
            let store = mem_store();
            store
                .put_owned(
                    "aaa".into(),
                    owned_record(1396, MediaKind::Series, mirror()),
                )
                .await
                .unwrap();
            leaving(&store, (MediaType::Show, 1396), 1_000).await;
            let miss = crate::store::episode_slot(1396, 1, 1);
            store.record_fetch_miss(miss.clone(), 900).await.unwrap();
            identify(&store, &[("t1", "AAA")]).await;
            let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![torrent("t1", "AAA")],
                deleted: deleted.clone(),
                fail_delete: case == "failed",
                ..Default::default()
            });
            let rig = ReconcileRig::new(&store, provider, &[]).await;
            if case == "deferred" {
                rig.idle.touch("aaa").await;
            }

            rig.run(&store, 1_000 + 604_800, 60).await;

            if case == "completed" {
                assert_eq!(*deleted.lock().unwrap(), vec!["t1".to_string()]);
                assert!(store.get_owned("aaa".into()).await.is_none());
                assert!(store.all_leaving().await.is_empty());
                assert!(store.all_fetch_misses().await.is_empty());
                assert!(store.removed_hashes().await.contains_key("aaa"));
            } else {
                assert!(store.get_owned("aaa".into()).await.is_some(), "{case}");
                assert_eq!(
                    store.all_leaving().await,
                    vec![(MediaType::Show, 1396, 1_000)],
                    "{case}"
                );
                assert!(store.all_fetch_misses().await.contains_key(&miss), "{case}");
                assert!(store.removed_hashes().await.is_empty(), "{case}");
            }
        }
    }

    /// The start-of-run clear is one write transaction. When it fails, the run ends there: it
    /// neither fetches the listed movie nor removes the title whose delay has passed. On the same
    /// store with working writes, the run does both.
    #[tokio::test]
    async fn reconcile_wanted_ends_the_run_when_the_leaving_clear_fails() {
        for fail in [false, true] {
            let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
            list_movie(&store, 10, EntryOrigin::Ui, 5).await;
            store
                .put_owned(
                    "aaa".into(),
                    owned_record(1396, MediaKind::Series, mirror()),
                )
                .await
                .unwrap();
            leaving(&store, (MediaType::Show, 1396), 0).await;
            identify(&store, &[("t1", "AAA")]).await;
            // A completed removal, so the clear has something to write.
            leaving(&store, (MediaType::Movie, 1), 0).await;
            let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![torrent("t1", "AAA")],
                deleted: deleted.clone(),
                ..Default::default()
            });
            let rig = ReconcileRig::new(&store, provider, &[10]).await;
            if fail {
                let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
                switch.arm_after(0, per_commit);
            }

            rig.run(&store, 604_800, 60).await;

            let acted = (rig.scraper.call_count(), deleted.lock().unwrap().len());
            if fail {
                assert_eq!(acted, (0, 0), "nothing is fetched or removed");
            } else {
                assert_eq!(acted, (1, 1), "the movie is fetched and the show removed");
            }
        }
    }

    /// A user takes a movie's only entry off while its fetch is under way, and another run's
    /// start-of-run clear drops the leaving time that started. The fetch then records a copy, so
    /// the run starts the movie leaving again. A movie still listed gets no leaving time.
    #[tokio::test]
    async fn a_fetch_that_lands_after_the_last_entry_left_starts_the_title_leaving() {
        use crate::test_loopback::routes::{spawn, Reply};
        for removed_meanwhile in [true, false] {
            let store = mem_store();
            list_movie(&store, 10, EntryOrigin::Ui, 5).await;
            let changes = removed_meanwhile.then(|| {
                vec![ListChange::Remove {
                    user_id: "u1".into(),
                    media_type: MediaType::Movie,
                    tmdb_id: 10,
                    reason: crate::watchlist::LeftReason::Removed,
                }]
            });
            let scraper = Arc::new(super::test_support::ListsChangeDuringSearch {
                store: store.clone(),
                changes: std::sync::Mutex::new(changes),
                clear_leaving: Some((MediaType::Movie, 10)),
                candidates: vec![super::test_support::any_title_candidate("hc")],
            });
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                add_magnet: Some(crate::rd_client::AddMagnetResponse {
                    id: "tid_hc".into(),
                    uri: String::new(),
                }),
                ..Default::default()
            });
            let server = spawn(vec![(
                "/movie/10?api_key=k",
                Reply::json(r#"{"title":"Some Title","release_date":"2020-01-01","original_language":"en","spoken_languages":[]}"#),
            )])
            .await;
            let tmdb =
                Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
            let engine = super::test_support::test_engine(
                provider.clone(),
                store.clone(),
                scraper,
                None,
                tmdb.clone(),
            )
            .await;
            let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());

            reconcile_wanted(
                &engine,
                &provider,
                &tmdb,
                &store,
                &idle,
                Duration::from_secs(300),
                WatchlistRun {
                    now: 1000,
                    config: &super::test_support::default_config(),
                    gate: &crate::account_move::RunGate::default(),
                },
            )
            .await;

            assert!(
                store.get_owned("hc".into()).await.is_some(),
                "the fetch landed"
            );
            let expected = if removed_meanwhile {
                vec![(MediaType::Movie, 10, 1000)]
            } else {
                vec![]
            };
            assert_eq!(store.all_leaving().await, expected, "{removed_meanwhile}");
        }
    }

    /// Review focus 3: a reconcile run fetches every title under the configuration it took when it
    /// started. Two listed movies each have a 1080p and a 2160p release, and the ceiling is 1080p;
    /// a save that raises it to 2160p lands during the first search, and the second movie is still
    /// fetched under the 1080p ceiling.
    #[tokio::test]
    async fn a_reconcile_run_fetches_every_title_under_the_configuration_it_started_with() {
        use super::test_support::{candidate_at, SavesDuringSearch};
        use crate::test_loopback::routes::{spawn, Reply};
        let store = mem_store();
        super::test_support::finish_setup(&store).await;
        list_movie(&store, 10, EntryOrigin::Ui, 5).await;
        list_movie(&store, 20, EntryOrigin::Ui, 6).await;
        let details = r#"{"title":"Some Title","release_date":"2020-01-01","original_language":"en","spoken_languages":[]}"#;
        let server = spawn(vec![
            ("/movie/10?api_key=k", Reply::json(details)),
            ("/movie/20?api_key=k", Reply::json(details)),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let handle =
            crate::config::ConfigHandle::new((*super::test_support::default_config()).clone());
        let mut raised = (*handle.get()).clone();
        raised.acquisition.prefs.max_resolution = crate::config::MaxResolution::P2160;
        let answers = [10, 20]
            .into_iter()
            .map(|id| {
                let releases = ["1080p", "2160p"]
                    .map(|res| candidate_at(&format!("h{id}-{res}"), "Some.Title.2020", res));
                ((format!("tt000000{id}"), None, None), releases.to_vec())
            })
            .collect();
        let scraper = Arc::new(SavesDuringSearch {
            answers,
            save: std::sync::Mutex::new(Some((handle.clone(), raised))),
        });
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..Default::default()
        });
        let engine = super::test_support::engine_with(
            provider.clone(),
            store.clone(),
            scraper,
            None,
            tmdb.clone(),
            handle.clone(),
        );
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());

        let config = handle.get();
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            WatchlistRun {
                now: 1000,
                config: &config,
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;

        assert_eq!(
            handle.get().acquisition.prefs.max_resolution,
            crate::config::MaxResolution::P2160,
            "the save landed during the run"
        );
        let mut added = added.lock().unwrap().clone();
        added.sort();
        assert_eq!(
            added,
            vec!["h10-1080p".to_string(), "h20-1080p".to_string()]
        );
    }

    /// One reconcile run and one episode-monitor run at 10 000 000, with a seven-day delay.
    async fn reconcile_and_monitor(
        engine: &AcquisitionEngine,
        provider: &Arc<dyn DebridProvider>,
        tmdb: &TmdbClient,
        store: &Store,
    ) {
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: 10_000_000,
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        reconcile_wanted(
            engine,
            provider,
            tmdb,
            store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;
        let assumed = AssumedCoverage::default();
        monitor_episodes(
            engine,
            provider,
            tmdb,
            store,
            &assumed,
            WatchlistRun {
                now: run.now,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;
    }

    /// Until setup is finished, neither the reconcile job nor the episode monitor lists the
    /// provider, asks TMDB, searches or deletes: the listed movie and the listed show the library
    /// lacks are not fetched, and the unlisted movie long past its delay stays. Once setup is
    /// finished, the same runs fetch both and remove the movie.
    #[tokio::test]
    async fn before_setup_the_jobs_remove_and_fetch_nothing() {
        use crate::test_loopback::routes::{spawn, Reply};
        use std::sync::atomic::Ordering;
        let server = spawn(vec![
            (
                "/movie/10?api_key=k",
                Reply::json(r#"{"title":"Some Title","release_date":"2020-01-01","original_language":"en","spoken_languages":[]}"#),
            ),
            (
                "/tv/20?api_key=k",
                Reply::json(r#"{"name":"Some Show","seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/20/season/1?api_key=k",
                Reply::json(r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"}]}"#),
            ),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = mem_store();
        list_movie(&store, 10, EntryOrigin::Ui, 5).await;
        list(&store, "u1", MediaType::Show, 20, EntryOrigin::Ui, 5).await;
        store
            .put_title(MediaType::Show, 20, title_with_imdb("tt00000020"))
            .await
            .unwrap();
        store
            .put_owned("h30".into(), owned_record(30, MediaKind::Movie, mirror()))
            .await
            .unwrap();
        leaving(&store, (MediaType::Movie, 30), 0).await;
        identify(&store, &[("t30", "h30")]).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t30", "h30")],
            deleted: deleted.clone(),
            get_torrents_calls: listings.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(crate::scraper::MockScraper::default());
        let engine = super::test_support::engine_before_setup(
            provider.clone(),
            store.clone(),
            scraper.clone(),
            None,
            tmdb.clone(),
        );

        reconcile_and_monitor(&engine, &provider, &tmdb, &store).await;
        assert_eq!(scraper.call_count(), 0);
        assert!(deleted.lock().unwrap().is_empty());
        assert_eq!(
            listings.load(Ordering::SeqCst),
            0,
            "the provider is not listed"
        );
        assert!(server.requests().is_empty(), "{:?}", server.requests());
        assert!(store.get_owned("h30".into()).await.is_some());

        super::test_support::finish_setup(&store).await;
        reconcile_and_monitor(&engine, &provider, &tmdb, &store).await;
        assert_eq!(
            scraper.asked(),
            vec!["tt00000010".to_string(), "tt00000020".to_string()]
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t30".to_string()]);
        assert!(store.get_owned("h30".into()).await.is_none());
    }

    /// Before the first scan tick after setup, the engine's fetching is still off. The watchlist
    /// jobs turn it on themselves once they find setup finished: with it off, one reconcile run
    /// fetches the listed movie, and one episode-monitor run fetches the listed show's episode.
    /// Before setup, neither job turns it on.
    #[tokio::test]
    async fn the_watchlist_jobs_turn_fetching_on_once_setup_is_finished() {
        use crate::acquire::AcquireOutcome;
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/movie/10?api_key=k",
                Reply::json(r#"{"title":"Some Title","release_date":"2020-01-01","original_language":"en","spoken_languages":[]}"#),
            ),
            (
                "/tv/20?api_key=k",
                Reply::json(r#"{"name":"Some Show","seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/20/season/1?api_key=k",
                Reply::json(r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"}]}"#),
            ),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = mem_store();
        list_movie(&store, 10, EntryOrigin::Ui, 5).await;
        list(&store, "u1", MediaType::Show, 20, EntryOrigin::Ui, 5).await;
        store
            .put_title(MediaType::Show, 20, title_with_imdb("tt00000020"))
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let scraper = Arc::new(crate::scraper::MockScraper::default());
        let engine = super::test_support::engine_before_setup(
            provider.clone(),
            store.clone(),
            scraper.clone(),
            None,
            tmdb.clone(),
        );
        engine.set_fetching_enabled(false);

        reconcile_and_monitor(&engine, &provider, &tmdb, &store).await;
        let probe = owned_record(1, MediaKind::Movie, mirror()).request;
        assert_eq!(
            engine.acquire(probe).await,
            AcquireOutcome::TemporarilyUnavailable,
            "neither job turned fetching on before setup"
        );
        assert_eq!(scraper.call_count(), 0);

        super::test_support::finish_setup(&store).await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: 10_000_000,
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            &store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;
        assert_eq!(scraper.asked(), vec!["tt00000010".to_string()]);

        engine.set_fetching_enabled(false);
        let assumed = AssumedCoverage::default();
        monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &assumed,
            WatchlistRun {
                now: run.now,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;
        assert_eq!(
            scraper.asked(),
            vec!["tt00000010".to_string(), "tt00000020".to_string()]
        );
    }

    /// Once a hash's delete has succeeded, `execute_remove` marks it removed and forgets its record
    /// in one commit, so a mirror pass always finds the record or the mark and never half of the
    /// change. With no commit allowed, both stay as they were (the record kept, no mark) and the
    /// next run tries the title again. With one commit allowed, both are written.
    #[tokio::test]
    async fn execute_remove_marks_a_hash_removed_and_forgets_its_record_in_one_commit() {
        for (commits, written) in [(0, false), (1, true)] {
            let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
            store
                .put_owned("aaa".into(), owned_record(1, MediaKind::Movie, mirror()))
                .await
                .unwrap();
            let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
            let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                deleted: deleted.clone(),
                ..Default::default()
            });
            let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
            switch.arm_after(commits, per_commit);

            execute_remove(
                &provider,
                &[torrent("t1", "aaa")],
                &store,
                &idle,
                Duration::from_secs(300),
                "aaa",
                &[(MediaType::Movie, 1)],
            )
            .await;

            switch.disarm();
            let committed = switch.reopen();
            assert_eq!(
                *deleted.lock().unwrap(),
                vec!["t1".to_string()],
                "{commits}"
            );
            assert_eq!(
                committed.removed_hashes().await.contains_key("aaa"),
                written,
                "marked: {commits} commit(s)"
            );
            assert_eq!(
                committed.get_owned("aaa".into()).await.is_none(),
                written,
                "forgotten: {commits} commit(s)"
            );
        }
    }

    /// A provider that lists `inner`'s torrents and fails the delete of torrent `fail_id`, noting
    /// the leaving times the store holds at that moment.
    struct FailOneDelete {
        inner: MockProvider,
        store: Store,
        fail_id: String,
        leaving_then: std::sync::Mutex<Option<Vec<(MediaType, u64, u64)>>>,
    }
    impl std::fmt::Debug for FailOneDelete {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FailOneDelete")
                .field("fail_id", &self.fail_id)
                .finish_non_exhaustive()
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for FailOneDelete {
        fn name(&self) -> &'static str {
            "fail-one-delete"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(
            &self,
            id: &str,
        ) -> Result<crate::rd_client::TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            if id == self.fail_id {
                let leaving = self.store.all_leaving().await;
                *self.leaving_then.lock().unwrap() = Some(leaving);
                return Err(crate::provider::synthetic_bad_gateway(b"delete failed"));
            }
            self.inner.delete_torrent(id).await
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

    /// Movies 1 (A) and 2 (B) are both due for removal, and B's delete fails. A's leaving time is
    /// cleared as soon as A's removal completes, before the run moves on to B, so a copy of A the
    /// user adds back meanwhile is not deleted on the next run. B keeps its leaving time.
    #[tokio::test]
    async fn a_leaving_time_is_cleared_as_soon_as_its_removal_completes() {
        let store = mem_store();
        for (hash, id) in [("aaa", 1), ("bbb", 2)] {
            store
                .put_owned(hash.into(), owned_record(id, MediaKind::Movie, mirror()))
                .await
                .unwrap();
            leaving(&store, (MediaType::Movie, id), 1_000).await;
        }
        identify(&store, &[("ta", "aaa"), ("tb", "bbb")]).await;
        let provider = Arc::new(FailOneDelete {
            inner: MockProvider {
                torrents: vec![torrent("ta", "aaa"), torrent("tb", "bbb")],
                ..Default::default()
            },
            store: store.clone(),
            fail_id: "tb".into(),
            leaving_then: std::sync::Mutex::new(None),
        });
        let rig = ReconcileRig::new(&store, provider.clone(), &[]).await;

        rig.run(&store, 1_000 + 604_800, 60).await;

        assert_eq!(
            provider.leaving_then.lock().unwrap().clone(),
            Some(vec![(MediaType::Movie, 2, 1_000)]),
            "A's leaving time was gone when B's delete ran"
        );
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Movie, 2, 1_000)]
        );
        assert!(store.get_owned("aaa".into()).await.is_none());
        assert!(store.get_owned("bbb".into()).await.is_some());
    }

    /// A blank IMDB id in the title record is no id: with no owned copy, none is stored.
    #[tokio::test]
    async fn stored_imdb_id_ignores_a_blank_title_record_id() {
        let store = mem_store();
        store
            .put_title(MediaType::Movie, 5, title_with_imdb("  "))
            .await
            .unwrap();
        assert_eq!(
            stored_imdb_id(&store, MediaType::Movie, 5, None).await,
            None
        );
    }
}

#[cfg(test)]
mod monitor_episodes_tests {
    use super::*;
    use crate::tmdb_client::EpisodeAirDate;

    fn ep(season: u32, episode: u32, air: Option<(i32, u32, u32)>) -> EpisodeAirDate {
        EpisodeAirDate {
            season,
            episode,
            air_date: air.map(|(y, m, d)| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()),
        }
    }

    // ── aired_pairs (pure — the chrono boundary heart of monitor_episodes) ─────

    #[test]
    fn aired_pairs_includes_past_and_today_excludes_future_and_none() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 6, 8).unwrap();
        let eps = vec![
            ep(1, 1, Some((2026, 6, 7))), // yesterday → included
            ep(1, 2, Some((2026, 6, 9))), // tomorrow  → excluded
            ep(1, 3, Some((2026, 6, 8))), // today     → included (≤ boundary)
            ep(1, 4, None),               // no air date → excluded
        ];
        assert_eq!(aired_pairs(&eps, today), vec![(1, 1), (1, 3)]);
    }

    #[test]
    fn aired_pairs_preserves_input_order() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 6, 8).unwrap();
        let eps = vec![
            ep(2, 5, Some((2020, 1, 1))),
            ep(1, 1, Some((2019, 1, 1))),
            ep(1, 2, Some((2030, 1, 1))), // future → dropped
            ep(3, 1, Some((2021, 1, 1))),
        ];
        assert_eq!(aired_pairs(&eps, today), vec![(2, 5), (1, 1), (3, 1)]);
    }

    #[test]
    fn aired_pairs_empty_input_is_empty() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 6, 8).unwrap();
        assert_eq!(aired_pairs(&[], today), Vec::<(u32, u32)>::new());
    }

    // ── aired_episodes / build_acquire_request / monitor_episodes, against a loopback TMDB ──

    fn today() -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 6, 8).unwrap()
    }

    /// The aired set skips Specials, keeps only aired episodes, and is flagged incomplete when a
    /// season's lookup fails (that season's pairs are missing) or the show's does (empty). A
    /// season TMDB answers 404 for leaves the set incomplete too, since nobody may be taken off a
    /// list on it, but for the plan it holds no aired episode: otherwise a show that names a
    /// season TMDB never serves would never have its plan written again.
    #[tokio::test]
    async fn aired_episodes_flags_a_failed_lookup_as_incomplete() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/tv/7?api_key=k",
                Reply::json(r#"{"seasons":[{"season_number":0},{"season_number":1},{"season_number":2}]}"#),
            ),
            (
                "/tv/7/season/1?api_key=k",
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2099-01-01"}]}"#,
                ),
            ),
            // Season 2's lookup is refused with the key, a failure that may pass, answered at once.
            ("/tv/7/season/2?api_key=k", Reply::status(401)),
            // Show 10's season 2 is unrouted: a 404, answered at once.
            (
                "/tv/10?api_key=k",
                Reply::json(r#"{"seasons":[{"season_number":1},{"season_number":2}]}"#),
            ),
            (
                "/tv/10/season/1?api_key=k",
                Reply::json(r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"}]}"#),
            ),
            (
                "/tv/9?api_key=k",
                Reply::json(r#"{"seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/9/season/1?api_key=k",
                Reply::json(r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"}]}"#),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();

        let partial = aired_episodes(&tmdb, 7, today()).await;
        assert_eq!(partial.pairs, vec![(1, 1)]);
        assert!(!partial.complete, "season 2's lookup failed");
        assert_eq!(server.hits("/tv/7/season/0"), 0, "Specials are not fetched");

        let unknown = aired_episodes(&tmdb, 8, today()).await;
        assert!(unknown.pairs.is_empty());
        assert!(!unknown.complete, "the show's own lookup failed");

        let whole = aired_episodes(&tmdb, 9, today()).await;
        assert_eq!(whole.pairs, vec![(1, 1)]);
        assert!(whole.complete);

        let absent_season = aired_episodes(&tmdb, 10, today()).await;
        assert_eq!(absent_season.pairs, vec![(1, 1)]);
        assert!(
            !absent_season.complete,
            "a season TMDB answers 404 for is not read, for whoever finishes the show"
        );
        assert_eq!(absent_season.absent_seasons, vec![2]);
        assert!(
            absent_season.complete_for_the_plan,
            "for the plan, a season TMDB does not have holds nothing"
        );
        assert_eq!(server.hits("/tv/10/season/2"), 1);
        // Every other set is complete for the plan exactly when it is complete.
        assert!(!partial.complete_for_the_plan && partial.absent_seasons.is_empty());
        assert!(!unknown.complete_for_the_plan && unknown.absent_seasons.is_empty());
        assert!(whole.complete_for_the_plan && whole.absent_seasons.is_empty());
    }

    /// The stored IMDB id wins (TMDB's external ids aren't even asked), TMDB's fills in without one,
    /// no IMDB id anywhere is a quiet `Ok(None)`, and a TMDB failure is an `Err`.
    #[tokio::test]
    async fn build_acquire_request_prefers_the_stored_imdb_id() {
        use crate::test_loopback::routes::{spawn, Reply};
        let details = r#"{"title":"Ten","release_date":"2001-02-03","original_language":"en","spoken_languages":[{"iso_639_1":"en"},{"iso_639_1":"fr"}]}"#;
        let server = spawn(vec![
            ("/movie/10?api_key=k", Reply::json(details)),
            (
                "/movie/11/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000011"}"#),
            ),
            ("/movie/11?api_key=k", Reply::json(details)),
            (
                "/movie/12/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":null}"#),
            ),
            (
                "/movie/13/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":"tt0000013"}"#),
            ),
            // /movie/13 is unrouted: its details lookup fails.
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();

        let hinted = build_acquire_request(
            &tmdb,
            10,
            MediaKind::Movie,
            None,
            None,
            Some("tt0000010".into()),
        )
        .await
        .unwrap()
        .expect("acquirable");
        assert_eq!(hinted.imdb_id, "tt0000010");
        assert_eq!(server.hits("/movie/10/external_ids"), 0);
        assert_eq!(hinted.original_language.as_deref(), Some("en"));
        assert_eq!(
            hinted.spoken_languages,
            Some(vec!["en".to_string(), "fr".to_string()])
        );
        assert_eq!(hinted.metadata.title, "Ten");
        assert_eq!(hinted.metadata.year.as_deref(), Some("2001"));
        assert_eq!(hinted.metadata.external_id.as_deref(), Some("tmdb:10"));

        // A blank hint is no hint.
        let from_tmdb =
            build_acquire_request(&tmdb, 11, MediaKind::Movie, None, None, Some("  ".into()))
                .await
                .unwrap()
                .expect("acquirable");
        assert_eq!(from_tmdb.imdb_id, "tt0000011");

        assert!(
            build_acquire_request(&tmdb, 12, MediaKind::Movie, None, None, None)
                .await
                .unwrap()
                .is_none(),
            "no IMDB id anywhere: skipped quietly"
        );
        assert_eq!(server.hits("/movie/12"), 0, "no details fetched for it");

        assert!(
            build_acquire_request(&tmdb, 13, MediaKind::Movie, None, None, None)
                .await
                .is_err()
        );
    }

    fn show_record(
        tmdb_id: u64,
        imdb_id: &str,
        origin: Origin,
        provides: Vec<(u32, u32)>,
    ) -> TitleCopy {
        TitleCopy {
            request: crate::store::AcquireRequest {
                imdb_id: imdb_id.into(),
                tmdb_id,
                kind: MediaKind::Series,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: None,
                metadata: MediaMetadata {
                    title: "A Show".into(),
                    year: None,
                    media_type: MediaType::Show,
                    external_id: Some(format!("tmdb:{tmdb_id}")),
                },
            },
            origin,
            added_at: 1,
            status: crate::store::OwnedStatus::Verified,
            provides,
            quality: None,
        }
    }

    fn listed_torrent(id: &str, hash: &str) -> Torrent {
        Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// The monitor reads only listed shows and never deletes: a show nobody lists, long past its
    /// removal delay, is neither looked up on TMDB nor removed (removal is the reconcile job's), and
    /// a listed show it holds in full needs nothing.
    #[tokio::test]
    async fn monitor_episodes_only_fetches_for_listed_shows_and_removes_nothing() {
        use crate::provider::MockProvider;
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::torrents::Origin;
        let server = spawn(vec![
            (
                "/tv/51?api_key=k",
                Reply::json(r#"{"seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/51/season/1?api_key=k",
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"}]}"#,
                ),
            ),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = Store::in_memory();
        let mirror = || Origin::AddedDirectly;
        store
            .put_owned(
                "unlisted".into(),
                show_record(50, "", mirror(), vec![(1, 1)]),
            )
            .await
            .unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Show, 50)], 0)
            .await
            .unwrap();
        store
            .put_owned(
                "listed".into(),
                show_record(51, "", mirror(), vec![(1, 1), (1, 2)]),
            )
            .await
            .unwrap();
        super::test_support::list(
            &store,
            "alice",
            MediaType::Show,
            51,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                listed_torrent("t50", "unlisted"),
                listed_torrent("t51", "listed"),
            ],
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;

        monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &AssumedCoverage::default(),
            WatchlistRun {
                now: 100,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;

        assert_eq!(server.hits("/tv/50"), 0, "an unlisted show is not read");
        assert_eq!(server.hits("/tv/51"), 1, "the listed show is");
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
        assert!(store.get_owned("unlisted".into()).await.is_some());
        assert!(added.lock().unwrap().is_empty(), "nothing is missing");
    }

    use crate::store::episode_plan;

    /// The stored plan names every aired episode the listers want that no copy supplies, those the
    /// run's budget did not reach included.
    #[tokio::test]
    async fn the_monitor_stores_the_episodes_it_planned() {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 80, EntryOrigin::Ui, 1).await;
        store
            .put_owned(
                "held".into(),
                show_record(80, "tt0000080", Origin::AddedDirectly, vec![(1, 1)]),
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("t80", "held")],
            ..Default::default()
        });
        let routes = vec![
            (
                "/tv/80?api_key=k".to_string(),
                Reply::json(r#"{"name":"Eighty","seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/80/season/1?api_key=k".to_string(),
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"},{"episode_number":3,"air_date":"2020-01-15"}]}"#,
                ),
            ),
        ];
        let rig = MonitorRig::new(&store, provider, routes, vec![]).await;

        rig.run(&store, 100, 1).await;

        assert_eq!(rig.scraper.call_count(), 1, "the budget allows one search");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(80, episode_plan(&[(1, 2), (1, 3)], 100))])
        );
    }

    /// Show 80, listed, held by the pack `held` of (1, 1) to (1, 3), with the three episodes aired.
    async fn a_listed_show_held_by_a_pack(store: &Store) -> MonitorRig {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        super::test_support::list(store, "alice", MediaType::Show, 80, EntryOrigin::Ui, 1).await;
        store
            .put_owned(
                "held".into(),
                show_record(
                    80,
                    "tt0000080",
                    Origin::AddedDirectly,
                    vec![(1, 1), (1, 2), (1, 3)],
                ),
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("t80", "held")],
            ..Default::default()
        });
        let routes = vec![
            (
                "/tv/80?api_key=k".to_string(),
                Reply::json(r#"{"name":"Eighty","seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/80/season/1?api_key=k".to_string(),
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"},{"episode_number":3,"air_date":"2020-01-15"}]}"#,
                ),
            ),
        ];
        MonitorRig::new(store, provider, routes, vec![]).await
    }

    /// Rule 24: an episode only a turned-away pack supplies counts as missing, and is the only one
    /// of the pack's episodes the monitor plans.
    #[tokio::test]
    async fn the_monitor_plans_the_episode_a_pack_is_turned_away_for_and_nothing_else() {
        let store = Store::in_memory();
        let rig = a_listed_show_held_by_a_pack(&store).await;
        store
            .turn_away(vec![crate::turned_away::fixtures::row(
                "held",
                crate::turned_away::fixtures::episode(80, 1, 3),
                vec![],
                1,
            )])
            .await
            .unwrap();

        rig.run(&store, 100, 60).await;

        assert_eq!(rig.scraper.call_count(), 1, "one search");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(80, episode_plan(&[(1, 3)], 100))])
        );
    }

    /// Decision 11: when the turned-away releases cannot be read, the monitor plans no fetch and
    /// says so at warn.
    #[tokio::test]
    async fn the_monitor_plans_no_fetch_when_the_turned_away_releases_cannot_be_read() {
        let store = Store::in_memory();
        let rig = a_listed_show_held_by_a_pack(&store).await;
        store.forget_torrent("held".into()).await.unwrap();
        store.make_json_table_unreadable("turned_away");

        let ((), logs) =
            crate::test_log::capture_async(tracing::Level::WARN, rig.run(&store, 100, 60)).await;

        assert_eq!(rig.scraper.call_count(), 0, "no search");
        assert!(store.all_episode_plans().await.is_empty());
        assert!(
            logs.contains("WARN") && logs.contains("turned-away"),
            "{logs}"
        );
    }

    #[tokio::test]
    async fn a_show_with_nothing_to_fetch_loses_its_plan() {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 81, EntryOrigin::Ui, 1).await;
        store
            .put_owned(
                "held".into(),
                show_record(81, "tt0000081", Origin::AddedDirectly, vec![(1, 1), (1, 2)]),
            )
            .await
            .unwrap();
        store
            .put_episode_plan(81, episode_plan(&[(1, 2)], 1))
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("t81", "held")],
            ..Default::default()
        });
        let rig = MonitorRig::new(&store, provider, show_routes(81, &[1]), vec![]).await;

        rig.run(&store, 100, 60).await;

        assert_eq!(rig.scraper.call_count(), 0, "every aired episode is held");
        assert!(store.all_episode_plans().await.is_empty());
    }

    /// Show 83 is on no list: its plan goes, while listed show 82 gets its own.
    #[tokio::test]
    async fn a_show_on_no_list_loses_its_plan() {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 82, EntryOrigin::Ui, 1).await;
        store
            .put_owned(
                "held".into(),
                show_record(82, "tt0000082", Origin::AddedDirectly, vec![(1, 1)]),
            )
            .await
            .unwrap();
        store
            .put_episode_plan(83, episode_plan(&[(1, 1)], 1))
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("t82", "held")],
            ..Default::default()
        });
        let rig = MonitorRig::new(&store, provider, show_routes(82, &[1]), vec![]).await;

        rig.run(&store, 100, 60).await;

        assert_eq!(
            rig.server.hits("/tv/83"),
            0,
            "a show on no list is not read"
        );
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(82, episode_plan(&[(1, 2)], 100))])
        );
    }

    /// TMDB fails season 2's air dates, so the run cannot tell which episodes are missing: the
    /// show's plan stays as the last complete run left it (rule 9 of the fetch states design).
    #[tokio::test]
    async fn an_incomplete_aired_set_leaves_the_plan_as_it_was() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 7, EntryOrigin::Ui, 1).await;
        show_7_status(&store, None).await;
        store
            .put_episode_plan(7, episode_plan(&[(2, 5)], 1))
            .await
            .unwrap();
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            with_season_failing(show_routes(7, &[1, 2]), 7, 2),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(rig.server.hits("/tv/7/season/2"), 1, "the run reached it");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(7, episode_plan(&[(2, 5)], 1))])
        );
    }

    /// The show names a season 2 that TMDB answers 404 for: the season is not there, so it holds
    /// no aired episode, the aired set is complete, and the plan is written.
    #[tokio::test]
    async fn a_season_tmdb_does_not_have_leaves_the_plan_to_be_written() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 7, EntryOrigin::Ui, 1).await;
        show_7_status(&store, None).await;
        store
            .put_episode_plan(7, episode_plan(&[(2, 5)], 1))
            .await
            .unwrap();
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1, 2]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(rig.server.hits("/tv/7/season/2"), 1, "the run reached it");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(7, episode_plan(&[(1, 1), (1, 2)], NOW))])
        );
    }

    /// Shows 90 and 91 are listed in the UI, 90 first, and both have an IMDB id; show 91 has the
    /// stored plan `[(5, 5)]` from an earlier run.
    async fn two_listed_shows_the_second_with_a_plan(store: &Store) {
        for (tmdb_id, added_at) in [(90, 1), (91, 2)] {
            super::test_support::list(
                store,
                "alice",
                MediaType::Show,
                tmdb_id,
                EntryOrigin::Ui,
                added_at,
            )
            .await;
            store
                .put_title(
                    MediaType::Show,
                    tmdb_id,
                    super::test_support::title_with_imdb(&format!("tt00000{tmdb_id}")),
                )
                .await
                .unwrap();
        }
        store
            .put_episode_plan(91, episode_plan(&[(5, 5)], 1))
            .await
            .unwrap();
    }

    /// A switch to another account starts waiting while the first episode of show 90 is searched
    /// for, so the run stops before the next fetch: show 91, which it does not reach, keeps the
    /// plan it had, while show 90 gets the plan of this run (rule 9 of the fetch states design).
    #[tokio::test]
    async fn a_run_that_ends_early_leaves_the_other_shows_plans() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        two_listed_shows_the_second_with_a_plan(&store).await;
        let mut routes = show_routes(90, &[1]);
        routes.extend(show_routes(91, &[1]));
        let server = crate::test_loopback::routes::spawn(
            routes
                .iter()
                .map(|(t, r)| (t.as_str(), r.clone()))
                .collect(),
        )
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let scraper = Arc::new(HoldsFirstSearch {
            inner: crate::scraper::MockScraper::default(),
            entered: entered.clone(),
            release: release.clone(),
            searched: std::sync::atomic::AtomicBool::new(false),
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            scraper.clone(),
            None,
            tmdb.clone(),
        )
        .await;
        let config = super::test_support::default_config();
        let gate = Arc::new(crate::account_move::RunGate::default());
        let assumed = AssumedCoverage::default();
        let run = gate.run().await;
        let monitor = monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &assumed,
            WatchlistRun {
                now: 100,
                config: &config,
                gate: &gate,
            },
        );
        let mut waiting = None;
        let switching = async {
            entered.notified().await;
            let switch_gate = gate.clone();
            waiting = Some(tokio::spawn(async move {
                switch_gate.switch(Duration::from_secs(60)).await.is_some()
            }));
            while !gate.switch_waiting() {
                tokio::task::yield_now().await;
            }
            release.notify_one();
        };
        tokio::join!(monitor, switching);
        drop(run);
        assert!(waiting.expect("the switch was started").await.unwrap());

        assert_eq!(
            scraper.inner.asked().len(),
            1,
            "one episode is searched for"
        );
        assert_eq!(server.hits("/tv/91"), 0, "show 91 is not reached");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([
                (90, episode_plan(&[(1, 1), (1, 2)], 100)),
                (91, episode_plan(&[(5, 5)], 1)),
            ])
        );
    }

    /// The first show's add finds the provider busy. The run adds nothing more but still reaches
    /// show 91 and works out its plan, so the plan of this run takes the place of the one it had.
    #[tokio::test]
    async fn a_busy_provider_still_records_the_plans_of_the_shows_after_it() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        two_listed_shows_the_second_with_a_plan(&store).await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet_busy: true,
            added: added.clone(),
            ..Default::default()
        });
        let mut routes = show_routes(90, &[1]);
        routes.extend(show_routes(91, &[1]));
        let rig = MonitorRig::new(
            &store,
            provider,
            routes,
            vec![super::test_support::any_title_candidate("hc")],
        )
        .await;

        rig.run(&store, 100, 60).await;

        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "one add met the busy provider"
        );
        assert_eq!(rig.server.hits("/tv/91/season/1"), 1, "show 91 is reached");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([
                (90, episode_plan(&[(1, 1), (1, 2)], 100)),
                (91, episode_plan(&[(1, 1), (1, 2)], 100)),
            ])
        );
    }

    /// Show 92's release waits for a move to the new debrid account, so the run fetches nothing
    /// for it and leaves its plan as it was.
    #[tokio::test]
    async fn a_show_waiting_for_an_account_move_keeps_its_plan() {
        use crate::account_move::{save_state, MoveItem, MoveState};
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 92, EntryOrigin::Ui, 1).await;
        store
            .put_episode_plan(92, episode_plan(&[(5, 5)], 1))
            .await
            .unwrap();
        let waiting = MoveItem {
            hash: "h92".into(),
            request: show_record(92, "tt0000092", Origin::Fetched, vec![]).request,
            ..MoveItem::default()
        };
        save_state(
            &store,
            &MoveState {
                waiting: vec![waiting],
                ..MoveState::default()
            },
        )
        .await
        .unwrap();
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(92, &[1]),
            vec![],
        )
        .await;

        rig.run(&store, 100, 60).await;

        assert_eq!(rig.server.hits("/tv/92/season/1"), 1, "the run reached it");
        assert_eq!(rig.scraper.call_count(), 0, "nothing is fetched for it");
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(92, episode_plan(&[(5, 5)], 1))])
        );
    }

    /// The list entries cannot be read, so the run ends before it removes or writes any plan.
    #[tokio::test]
    async fn a_failed_read_of_the_lists_leaves_the_plans() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "alice", MediaType::Show, 7, EntryOrigin::Ui, 1).await;
        store
            .put_episode_plan(7, episode_plan(&[(1, 2)], 1))
            .await
            .unwrap();
        store.make_watchlist_table_unreadable();
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1]),
            vec![],
        )
        .await;

        rig.run(&store, 100, 60).await;

        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(7, episode_plan(&[(1, 2)], 1))])
        );
    }

    /// A listing that cannot be fetched ends the run before TMDB is asked about any show.
    #[tokio::test]
    async fn monitor_episodes_skips_the_run_when_the_listing_fails() {
        use crate::provider::MockProvider;
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = Store::in_memory();
        super::test_support::list(
            &store,
            "alice",
            MediaType::Show,
            52,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_get_torrents: true,
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &AssumedCoverage::default(),
            WatchlistRun {
                now: 100,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;
        assert!(server.requests().is_empty(), "{:?}", server.requests());
    }

    /// A listed show held only as a present account-mirror pack whose file names decode no episode
    /// (`provides` empty): the first run plans every aired episode, and `acquire` answers each with
    /// that pack (scraping and listing the provider for each, adding nothing). The next run
    /// remembers those answers and plans nothing, so it costs one listing, not one scrape and one
    /// listing per episode every hour. The pack's own record supplies the IMDB id.
    #[tokio::test]
    async fn monitor_episodes_does_not_re_plan_episodes_a_pack_of_unknown_coverage_was_found_to_supply(
    ) {
        use crate::provider::MockProvider;
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::torrents::Origin;
        use std::sync::atomic::Ordering;
        let server = spawn(vec![
            (
                "/tv/60?api_key=k",
                Reply::json(r#"{"name":"Sixty","seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/60/season/1?api_key=k",
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"},{"episode_number":3,"air_date":"2020-01-15"}]}"#,
                ),
            ),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = Store::in_memory();
        super::test_support::list(
            &store,
            "alice",
            MediaType::Show,
            60,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        store
            .put_owned(
                "hpack".into(),
                show_record(60, "tt0000060", Origin::AddedDirectly, vec![]),
            )
            .await
            .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("tpack", "hpack")],
            added: added.clone(),
            get_torrents_calls: listings.clone(),
            ..Default::default()
        });
        // Torrentio lists the pack under every episode of the season.
        let scraper: Arc<dyn crate::scraper::Scraper> = Arc::new(crate::scraper::MockScraper {
            candidates: vec![crate::release::RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "Sixty.S01.1080p.BluRay.x265\nRD+".into(),
                info_hash: "hpack".into(),
                file_idx: Some(0),
                file_name: Some("Sixty.1x01.1080p.BluRay.x265.mkv".into()),
            }],
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            scraper,
            None,
            tmdb.clone(),
        )
        .await;
        let assumed = AssumedCoverage::default();
        let config = super::test_support::default_config();
        let gate = crate::account_move::RunGate::default();
        let run = || {
            monitor_episodes(
                &engine,
                &provider,
                &tmdb,
                &store,
                &assumed,
                WatchlistRun {
                    now: 100,
                    config: &config,
                    gate: &gate,
                },
            )
        };

        run().await;
        let first = listings.load(Ordering::SeqCst);
        assert!(
            first > 1,
            "the first run asks acquire about each episode ({first} listings)"
        );
        run().await;
        assert_eq!(
            listings.load(Ordering::SeqCst) - first,
            1,
            "the second run lists the provider once and acquires nothing"
        );
        assert!(added.lock().unwrap().is_empty(), "nothing is ever added");
        assert!(
            store
                .get_owned("hpack".into())
                .await
                .unwrap()
                .provides
                .is_empty(),
            "the record itself is untouched"
        );
    }

    /// TorBox at its active-download limit queues every add (the client deletes the queued entry and
    /// reports the provider busy). Once one episode's acquire meets that, the rest of the run adds
    /// nothing, for this show's other missing episodes or any other show's. The IMDB ids come from
    /// the title records.
    #[tokio::test]
    async fn monitor_episodes_stops_acquiring_once_the_provider_is_busy() {
        use crate::provider::MockProvider;
        use crate::test_loopback::routes::{spawn, Reply};
        let season = r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"}]}"#;
        let show = r#"{"name":"Some Show","seasons":[{"season_number":1}]}"#;
        let server = spawn(vec![
            ("/tv/70?api_key=k", Reply::json(show)),
            ("/tv/70/season/1?api_key=k", Reply::json(season)),
            ("/tv/71?api_key=k", Reply::json(show)),
            ("/tv/71/season/1?api_key=k", Reply::json(season)),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = Store::in_memory();
        for tmdb_id in [70, 71] {
            super::test_support::list(
                &store,
                "alice",
                MediaType::Show,
                tmdb_id,
                crate::watchlist::EntryOrigin::Ui,
                1,
            )
            .await;
            store
                .put_title(
                    MediaType::Show,
                    tmdb_id,
                    super::test_support::title_with_imdb(&format!("tt00000{tmdb_id}")),
                )
                .await
                .unwrap();
        }
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet_busy: true,
            added: added.clone(),
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper {
                candidates: vec![super::test_support::any_title_candidate("hc")],
                ..Default::default()
            }),
            None,
            tmdb.clone(),
        )
        .await;
        monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &AssumedCoverage::default(),
            WatchlistRun {
                now: 100,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "one add met the busy provider; no other episode is tried"
        );
    }

    /// A scraper that answers as `inner`, its first search signalling `entered` as it starts and
    /// then waiting for `release`.
    struct HoldsFirstSearch {
        inner: crate::scraper::MockScraper,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        searched: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::scraper::Scraper for HoldsFirstSearch {
        async fn find(
            &self,
            imdb_id: &str,
            kind: MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<crate::release::RawCandidate>, crate::error::AppError> {
            if !self
                .searched
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.find(imdb_id, kind, season, episode).await
        }
    }

    /// Finding 6 of the account move's review: the episode monitor checks for a waiting switch
    /// before each episode's fetch, not only at each show. A switch that starts waiting while the
    /// first of a show's three missing episodes is searched for stops the run there: the other two
    /// are not searched.
    #[tokio::test]
    async fn monitor_episodes_stops_before_its_next_episode_when_a_move_is_waiting() {
        use crate::provider::MockProvider;
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/tv/72?api_key=k",
                Reply::json(r#"{"name":"Seventy-Two","seasons":[{"season_number":1}]}"#),
            ),
            (
                "/tv/72/season/1?api_key=k",
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"},{"episode_number":3,"air_date":"2020-01-15"}]}"#,
                ),
            ),
        ])
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let store = Store::in_memory();
        super::test_support::list(
            &store,
            "alice",
            MediaType::Show,
            72,
            crate::watchlist::EntryOrigin::Ui,
            1,
        )
        .await;
        store
            .put_title(
                MediaType::Show,
                72,
                super::test_support::title_with_imdb("tt0000072"),
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let scraper = Arc::new(HoldsFirstSearch {
            inner: crate::scraper::MockScraper::default(),
            entered: entered.clone(),
            release: release.clone(),
            searched: std::sync::atomic::AtomicBool::new(false),
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            scraper.clone(),
            None,
            tmdb.clone(),
        )
        .await;
        let config = super::test_support::default_config();
        let gate = Arc::new(crate::account_move::RunGate::default());
        let assumed = AssumedCoverage::default();
        let run = gate.run().await;
        let monitor = monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &assumed,
            WatchlistRun {
                now: 100,
                config: &config,
                gate: &gate,
            },
        );
        let mut waiting = None;
        let switching = async {
            entered.notified().await;
            let switch_gate = gate.clone();
            waiting = Some(tokio::spawn(async move {
                switch_gate.switch(Duration::from_secs(60)).await.is_some()
            }));
            while !gate.switch_waiting() {
                tokio::task::yield_now().await;
            }
            release.notify_one();
        };
        tokio::join!(monitor, switching);
        drop(run);
        let waiting = waiting.expect("the switch was started");
        assert!(waiting.await.unwrap(), "the switch takes the gate");
        assert_eq!(
            scraper.inner.asked().len(),
            1,
            "only the first episode is searched for"
        );
    }

    // ── monitor_episodes: pacing, and shows that finish ──────────────────────

    use crate::test_loopback::routes::{Reply, Server};
    use crate::tmdb_client::ShowStatus;
    use crate::watchlist::{EntryOrigin, LeftReason, ListChange};

    /// The time the finish tests run at.
    const NOW: u64 = 5000;

    /// The episode monitor over `provider`, with a loopback TMDB answering `routes` and a scraper
    /// returning `candidates` for every search.
    struct MonitorRig {
        server: Server,
        tmdb: Arc<TmdbClient>,
        provider: Arc<dyn DebridProvider>,
        scraper: Arc<crate::scraper::MockScraper>,
        engine: AcquisitionEngine,
    }

    impl MonitorRig {
        async fn new(
            store: &Store,
            provider: Arc<dyn DebridProvider>,
            routes: Vec<(String, Reply)>,
            candidates: Vec<crate::release::RawCandidate>,
        ) -> Self {
            let server = crate::test_loopback::routes::spawn(
                routes
                    .iter()
                    .map(|(t, r)| (t.as_str(), r.clone()))
                    .collect(),
            )
            .await;
            let tmdb =
                Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
            let scraper = Arc::new(crate::scraper::MockScraper {
                candidates,
                ..Default::default()
            });
            let engine = super::test_support::test_engine(
                provider.clone(),
                store.clone(),
                scraper.clone(),
                None,
                tmdb.clone(),
            )
            .await;
            Self {
                server,
                tmdb,
                provider,
                scraper,
                engine,
            }
        }

        async fn run(&self, store: &Store, now: u64, fetch_budget: usize) {
            monitor_episodes(
                &self.engine,
                &self.provider,
                &self.tmdb,
                store,
                &AssumedCoverage::default(),
                WatchlistRun {
                    now,
                    config: &super::test_support::config_with_budget(fetch_budget),
                    gate: &crate::account_move::RunGate::default(),
                },
            )
            .await
        }
    }

    /// Review focus 3: an episode monitor run fetches every episode under the configuration it
    /// took when it started. Show 7's two aired episodes each have a 1080p and a 2160p release,
    /// and the ceiling is 1080p; a save that raises it to 2160p lands during the first search, and
    /// the second episode is still fetched under the 1080p ceiling.
    #[tokio::test]
    async fn an_episode_run_fetches_under_the_configuration_it_started_with() {
        use super::test_support::{candidate_at, SavesDuringSearch};
        let store = Store::in_memory();
        super::test_support::finish_setup(&store).await;
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Ui, 10).await;
        show_7_status(&store, None).await;
        let routes = show_routes(7, &[1]);
        let server = crate::test_loopback::routes::spawn(
            routes
                .iter()
                .map(|(t, r)| (t.as_str(), r.clone()))
                .collect(),
        )
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let handle =
            crate::config::ConfigHandle::new((*super::test_support::default_config()).clone());
        let mut raised = (*handle.get()).clone();
        raised.acquisition.prefs.max_resolution = crate::config::MaxResolution::P2160;
        let answers = [1, 2]
            .into_iter()
            .map(|e| {
                let name = format!("Some.Show.S01E0{e}");
                let releases =
                    ["1080p", "2160p"].map(|res| candidate_at(&format!("e{e}-{res}"), &name, res));
                (
                    ("tt0000007".to_string(), Some(1), Some(e)),
                    releases.to_vec(),
                )
            })
            .collect();
        let scraper = Arc::new(SavesDuringSearch {
            answers,
            save: std::sync::Mutex::new(Some((handle.clone(), raised))),
        });
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(crate::provider::MockProvider {
            added: added.clone(),
            ..Default::default()
        });
        let engine = super::test_support::engine_with(
            provider.clone(),
            store.clone(),
            scraper,
            None,
            tmdb.clone(),
            handle.clone(),
        );

        let config = handle.get();
        monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            &store,
            &AssumedCoverage::default(),
            WatchlistRun {
                now: NOW,
                config: &config,
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;

        assert_eq!(
            handle.get().acquisition.prefs.max_resolution,
            crate::config::MaxResolution::P2160,
            "the save landed during the run"
        );
        let mut added = added.lock().unwrap().clone();
        added.sort();
        assert_eq!(added, vec!["e1-1080p".to_string(), "e2-1080p".to_string()]);
    }

    /// TMDB routes for show `tmdb_id`: it has `seasons`, and season 1 holds episodes 1 and 2,
    /// both aired in 2020. Any other season is unrouted, a 404, so it holds no aired episode.
    fn show_routes(tmdb_id: u64, seasons: &[u32]) -> Vec<(String, Reply)> {
        let seasons: Vec<String> = seasons
            .iter()
            .map(|s| format!(r#"{{"season_number":{s}}}"#))
            .collect();
        vec![
            (
                format!("/tv/{tmdb_id}?api_key=k"),
                Reply::json(&format!(
                    r#"{{"name":"Some Show","seasons":[{}]}}"#,
                    seasons.join(",")
                )),
            ),
            (
                format!("/tv/{tmdb_id}/season/1?api_key=k"),
                Reply::json(
                    r#"{"episodes":[{"episode_number":1,"air_date":"2020-01-01"},{"episode_number":2,"air_date":"2020-01-08"}]}"#,
                ),
            ),
        ]
    }

    /// [`show_routes`] with the lookup of `season` refused with the key, a failure that may pass,
    /// answered at once, so the aired set is incomplete.
    fn with_season_failing(
        mut routes: Vec<(String, Reply)>,
        tmdb_id: u64,
        season: u32,
    ) -> Vec<(String, Reply)> {
        routes.push((
            format!("/tv/{tmdb_id}/season/{season}?api_key=k"),
            Reply::status(401),
        ));
        routes
    }

    /// u1 and u2 list show 7 and have both watched its two aired episodes; u2's entry is kept
    /// forever.
    async fn both_finished_show_7(store: &Store) {
        for user in ["u1", "u2"] {
            super::test_support::list(store, user, MediaType::Show, 7, EntryOrigin::Setup, 10)
                .await;
            super::test_support::watched(store, user, 7, &[(1, 1), (1, 2)], 100).await;
        }
        store
            .apply_list_changes(
                vec![ListChange::SetKeep {
                    user_id: "u2".into(),
                    media_type: MediaType::Show,
                    tmdb_id: 7,
                    keep: true,
                }],
                20,
            )
            .await
            .unwrap();
    }

    /// Cache a title record of show 7, fetched at `NOW`, with `status`.
    async fn show_7_status(store: &Store, status: Option<ShowStatus>) {
        let mut title = super::test_support::title_with_imdb("tt0000007");
        title.status = status;
        title.fetched_at = NOW;
        store.put_title(MediaType::Show, 7, title).await.unwrap();
    }

    async fn listing_users(store: &Store) -> Vec<String> {
        store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| e.user_id)
            .collect()
    }

    #[tokio::test]
    async fn the_monitor_takes_a_finished_ended_show_off_the_list_but_not_a_kept_one() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        both_finished_show_7(&store).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        });
        let rig = MonitorRig::new(&store, provider, show_routes(7, &[1]), vec![]).await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(listing_users(&store).await, vec!["u2".to_string()]);
        let left = store.all_left().await;
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].user_id.as_str(), left[0].reason, left[0].left_at),
            ("u1", LeftReason::Finished, NOW)
        );
        assert!(store.all_leaving().await.is_empty(), "u2 still lists it");
        assert!(
            deleted.lock().unwrap().is_empty(),
            "the monitor only changes lists"
        );
        assert_eq!(rig.scraper.call_count(), 0, "everyone has watched it all");
    }

    #[tokio::test]
    async fn the_monitor_leaves_the_list_alone_when_the_aired_set_is_incomplete() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        both_finished_show_7(&store).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        // Season 2 is unrouted: TMDB fails it, so the aired set is incomplete.
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1, 2]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(rig.server.hits("/tv/7/season/2"), 1);
        assert_eq!(
            listing_users(&store).await,
            vec!["u1".to_string(), "u2".to_string()]
        );
        assert!(store.all_left().await.is_empty());
    }

    /// The same with season 2's lookup refused with the key, a failure that may pass.
    #[tokio::test]
    async fn the_monitor_leaves_the_list_alone_when_a_season_lookup_fails() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        both_finished_show_7(&store).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            with_season_failing(show_routes(7, &[1, 2]), 7, 2),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(rig.server.hits("/tv/7/season/2"), 1);
        assert_eq!(
            listing_users(&store).await,
            vec!["u1".to_string(), "u2".to_string()]
        );
        assert!(store.all_left().await.is_empty());
    }

    /// An ended show names a season 2 that TMDB answers 404 for. A user who has watched every
    /// episode of season 1, the one season TMDB serves, has not finished the show: the 404 may be
    /// stale data or one that clears later, and taking them off would remove the show's copies
    /// after the removal delay. So nobody comes off the list, and the show starts no leaving time.
    #[tokio::test]
    async fn a_season_tmdb_answers_404_for_takes_nobody_off_the_list() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Setup, 10).await;
        super::test_support::watched(&store, "u1", 7, &[(1, 1), (1, 2)], 100).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1, 2]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(rig.server.hits("/tv/7/season/2"), 1);
        assert_eq!(listing_users(&store).await, vec!["u1".to_string()]);
        assert!(store.all_left().await.is_empty());
        assert!(store.all_leaving().await.is_empty());
    }

    /// In the same case the plan is still written: the season TMDB answers 404 for holds no aired
    /// episode for the plan, which names the episode of season 1 that u3 has not watched, and u1
    /// stays on the list.
    #[tokio::test]
    async fn a_season_tmdb_answers_404_for_still_lets_the_plan_be_written() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Setup, 10).await;
        super::test_support::watched(&store, "u1", 7, &[(1, 1), (1, 2)], 100).await;
        super::test_support::list(&store, "u3", MediaType::Show, 7, EntryOrigin::Setup, 10).await;
        super::test_support::watched(&store, "u3", 7, &[(1, 1)], 100).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        store
            .put_episode_plan(7, episode_plan(&[(2, 5)], 1))
            .await
            .unwrap();
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1, 2]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(rig.server.hits("/tv/7/season/2"), 1);
        assert_eq!(
            store.all_episode_plans().await,
            HashMap::from([(7, episode_plan(&[(1, 2)], NOW))])
        );
        assert_eq!(
            listing_users(&store).await,
            vec!["u1".to_string(), "u3".to_string()]
        );
        assert!(store.all_left().await.is_empty());
    }

    /// With no title record and no answer from TMDB, and then with a record that carries no
    /// status, the show is not known to have ended, so no entry comes off.
    #[tokio::test]
    async fn the_monitor_leaves_the_list_alone_when_the_shows_status_is_unknown() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        both_finished_show_7(&store).await;
        // TMDB does not serve the show's card (`ensure_title` asks for it): no record at all.
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;
        assert!(
            rig.server
                .requests()
                .iter()
                .any(|r| r.contains("append_to_response=external_ids")),
            "the status was asked for: {:?}",
            rig.server.requests()
        );
        assert_eq!(listing_users(&store).await.len(), 2, "no record");

        show_7_status(&store, None).await;
        rig.run(&store, NOW + 1, 60).await;
        assert_eq!(
            listing_users(&store).await.len(),
            2,
            "a record with no status"
        );
        assert!(store.all_left().await.is_empty());
    }

    #[tokio::test]
    async fn the_monitor_leaves_a_show_that_has_not_ended_on_the_list() {
        use crate::provider::MockProvider;
        for status in [ShowStatus::Returning, ShowStatus::Other] {
            let store = Store::in_memory();
            both_finished_show_7(&store).await;
            show_7_status(&store, Some(status)).await;
            let rig = MonitorRig::new(
                &store,
                Arc::new(MockProvider::default()),
                show_routes(7, &[1]),
                vec![],
            )
            .await;

            rig.run(&store, NOW, 60).await;

            assert_eq!(listing_users(&store).await.len(), 2, "{status:?}");
            assert!(store.all_left().await.is_empty(), "{status:?}");
        }
    }

    /// An entry made because the user started watching has no `counts_from`; once the show has
    /// ended and its last lister has watched it all, the entry comes off and the show's leaving
    /// time starts at that moment. Nothing of it is fetched.
    #[tokio::test]
    async fn a_show_its_last_lister_finished_starts_leaving() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(
            &store,
            "u1",
            MediaType::Show,
            7,
            EntryOrigin::StartedWatching,
            10,
        )
        .await;
        super::test_support::watched(&store, "u1", 7, &[(1, 1), (1, 2)], 100).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert!(store.all_list_entries().await.is_empty());
        assert_eq!(store.all_leaving().await, vec![(MediaType::Show, 7, NOW)]);
        assert_eq!(store.all_left().await[0].reason, LeftReason::Finished);
        assert_eq!(rig.scraper.call_count(), 0);
    }

    /// After u1's finished entry comes off, what is fetched is worked out from the listers left.
    /// u2 keeps the show forever, so its lapsed copy is fetched again, and the new copy records
    /// u2 alone.
    #[tokio::test]
    async fn the_monitor_fetches_for_the_listers_left_after_taking_finished_ones_off() {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        both_finished_show_7(&store).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        // The library's copy of both episodes has left the provider listing.
        store
            .put_owned(
                "old".into(),
                show_record(7, "tt0000007", Origin::AddedDirectly, vec![(1, 1), (1, 2)]),
            )
            .await
            .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(crate::rd_client::AddMagnetResponse {
                id: "tid_hc".into(),
                uri: String::new(),
            }),
            added: added.clone(),
            ..Default::default()
        });
        let rig = MonitorRig::new(
            &store,
            provider,
            show_routes(7, &[1]),
            vec![super::test_support::any_title_candidate("hc")],
        )
        .await;

        rig.run(&store, NOW, 60).await;

        assert_eq!(listing_users(&store).await, vec!["u2".to_string()]);
        assert_eq!(
            added.lock().unwrap().as_slice(),
            &["hc".to_string()],
            "S01E01 adds the copy, which answers S01E02 while it is in flight"
        );
        assert_eq!(
            store.get_owned("hc".into()).await.unwrap().origin,
            Origin::Fetched
        );
        assert!(
            store.all_leaving().await.is_empty(),
            "the fetch lands for a show u2 still lists"
        );
    }

    /// A monitor run starts at most `fetch_budget` searches: shows a user added in the UI come
    /// first, and each show's episodes go in aired order. An episode whose search found nothing
    /// waits a day, so the next run searches only the episode left.
    #[tokio::test]
    async fn the_monitor_spends_at_most_its_budget_and_takes_ui_added_shows_first() {
        use crate::provider::MockProvider;
        use crate::store::episode_slot;
        let store = Store::in_memory();
        for (tmdb_id, origin, added_at) in [(80, EntryOrigin::Setup, 10), (81, EntryOrigin::Ui, 20)]
        {
            super::test_support::list(&store, "u1", MediaType::Show, tmdb_id, origin, added_at)
                .await;
            store
                .put_title(
                    MediaType::Show,
                    tmdb_id,
                    super::test_support::title_with_imdb(&format!("tt00000{tmdb_id}")),
                )
                .await
                .unwrap();
        }
        let mut routes = show_routes(80, &[1]);
        routes.extend(show_routes(81, &[1]));
        let rig = MonitorRig::new(&store, Arc::new(MockProvider::default()), routes, vec![]).await;
        let missed = || async {
            let mut slots: Vec<String> = store.all_fetch_misses().await.into_keys().collect();
            slots.sort();
            slots
        };

        rig.run(&store, NOW, 3).await;
        assert_eq!(
            rig.scraper.asked(),
            vec![
                "tt0000081".to_string(),
                "tt0000081".to_string(),
                "tt0000080".to_string()
            ]
        );
        assert_eq!(
            missed().await,
            vec![
                episode_slot(80, 1, 1),
                episode_slot(81, 1, 1),
                episode_slot(81, 1, 2)
            ]
        );

        rig.run(&store, NOW + 1, 60).await;
        assert_eq!(rig.scraper.call_count(), 4, "only S01E02 of show 80 is due");
        assert!(missed().await.contains(&episode_slot(80, 1, 2)));
    }

    /// While the leaving times cannot be read, whether one row of them or the whole table, the
    /// episode monitor still fetches a listed show's missing episodes: it reads the list entries on
    /// their own and never the leaving times, so a show's episode a reap could not replace comes
    /// back through it.
    #[tokio::test]
    async fn the_monitor_fetches_a_listed_shows_episodes_while_the_leaving_times_are_unreadable() {
        use crate::provider::MockProvider;
        for whole_table in [false, true] {
            let store = Store::in_memory();
            super::test_support::list(&store, "u1", MediaType::Show, 80, EntryOrigin::Setup, 10)
                .await;
            store
                .put_title(
                    MediaType::Show,
                    80,
                    super::test_support::title_with_imdb("tt0000080"),
                )
                .await
                .unwrap();
            if whole_table {
                store.make_leaving_table_unreadable();
            } else {
                store.put_undecodable_list_row(crate::store::ListTable::Leaving);
            }
            assert!(store.try_all_leaving().await.is_err());
            let rig = MonitorRig::new(
                &store,
                Arc::new(MockProvider::default()),
                show_routes(80, &[1]),
                vec![],
            )
            .await;

            rig.run(&store, NOW, 60).await;

            assert_eq!(
                rig.scraper.asked(),
                vec!["tt0000080".to_string(), "tt0000080".to_string()],
                "both aired episodes are searched for (whole table: {whole_table})"
            );
        }
    }

    /// A show with no IMDB id anywhere cannot be searched. It spends one search of the run's
    /// budget, not one per episode, so the shows after it still get theirs.
    #[tokio::test]
    async fn a_show_with_no_imdb_id_spends_one_search_of_the_budget() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        // Show 90 is taken first (added in the UI) and has no IMDB id stored or at TMDB.
        super::test_support::list(&store, "u1", MediaType::Show, 90, EntryOrigin::Ui, 5).await;
        super::test_support::list(&store, "u1", MediaType::Show, 91, EntryOrigin::Setup, 10).await;
        store
            .put_title(
                MediaType::Show,
                91,
                super::test_support::title_with_imdb("tt0000091"),
            )
            .await
            .unwrap();
        let mut routes = show_routes(90, &[1]);
        routes.extend(show_routes(91, &[1]));
        routes.push((
            "/tv/90/external_ids?api_key=k".into(),
            Reply::json(r#"{"imdb_id":null}"#),
        ));
        let rig = MonitorRig::new(&store, Arc::new(MockProvider::default()), routes, vec![]).await;

        rig.run(&store, NOW, 2).await;

        assert_eq!(rig.server.hits("/tv/90/external_ids"), 1);
        assert_eq!(rig.scraper.asked(), vec!["tt0000091".to_string()]);
    }

    /// Finding 34 of the follow-up: the episode monitor marks the episode it tried of a show with
    /// no IMDB id anywhere, and until that mark is due it tries no episode of the show and spends
    /// none of its budget on it, so the next run's one search goes to another show. A day on it
    /// asks TMDB again. A run that cannot read TMDB records nothing.
    #[tokio::test]
    async fn a_show_with_no_imdb_id_is_marked_and_its_episodes_wait_without_spending_the_budget() {
        use crate::fetch_pacing::FetchMiss;
        use crate::provider::MockProvider;
        use crate::store::episode_slot;
        let store = Store::in_memory();
        super::test_support::list(&store, "u1", MediaType::Show, 90, EntryOrigin::Ui, 5).await;
        super::test_support::list(&store, "u1", MediaType::Show, 91, EntryOrigin::Setup, 10).await;
        store
            .put_title(
                MediaType::Show,
                91,
                super::test_support::title_with_imdb("tt0000091"),
            )
            .await
            .unwrap();
        let mut routes = show_routes(90, &[1]);
        routes.extend(show_routes(91, &[1]));
        routes.push((
            "/tv/90/external_ids?api_key=k".into(),
            Reply::json(r#"{"imdb_id":null}"#),
        ));
        let rig = MonitorRig::new(&store, Arc::new(MockProvider::default()), routes, vec![]).await;

        rig.run(&store, NOW, 2).await;
        assert_eq!(
            store.all_fetch_misses().await.get(&episode_slot(90, 1, 1)),
            Some(&FetchMiss {
                misses: 1,
                last_at: NOW,
                no_imdb_id: true
            })
        );
        assert_eq!(rig.scraper.asked(), vec!["tt0000091".to_string()]);

        rig.run(&store, NOW + 1, 1).await;
        assert_eq!(rig.server.hits("/tv/90/external_ids"), 1, "show 90 waits");
        assert_eq!(
            rig.scraper.asked(),
            vec!["tt0000091".to_string(), "tt0000091".to_string()],
            "the one search went to show 91's second episode"
        );

        rig.run(&store, NOW + 86_400, 1).await;
        assert_eq!(rig.server.hits("/tv/90/external_ids"), 2, "due a day on");
    }

    /// A show TMDB cannot answer for is not marked: the run learnt nothing of its IMDB id.
    #[tokio::test]
    async fn a_show_tmdb_cannot_answer_for_is_not_marked() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "u1", MediaType::Show, 90, EntryOrigin::Ui, 5).await;
        // TMDB answers 404 for the show's external ids: the request fails.
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(90, &[1]),
            vec![],
        )
        .await;

        rig.run(&store, NOW, 60).await;
        assert_eq!(rig.server.hits("/tv/90/external_ids"), 1);
        assert!(store.all_fetch_misses().await.is_empty());
    }

    /// An entry made for a re-watch counts only the watch marks from its `counts_from` on: marks
    /// at 100 against `counts_from` 200 leave the entry on the list, and marks at 300 take it off.
    #[tokio::test]
    async fn the_monitor_counts_only_watch_marks_from_the_entrys_counts_from() {
        use crate::provider::MockProvider;
        for (watched_at, comes_off) in [(100, false), (300, true)] {
            let store = Store::in_memory();
            store
                .apply_list_changes(
                    vec![ListChange::Add(crate::watchlist::ListEntry {
                        user_id: "u1".into(),
                        media_type: MediaType::Show,
                        tmdb_id: 7,
                        added_at: 200,
                        origin: EntryOrigin::Setup,
                        keep_forever: false,
                        counts_from: Some(200),
                    })],
                    200,
                )
                .await
                .unwrap();
            super::test_support::watched(&store, "u1", 7, &[(1, 1), (1, 2)], watched_at).await;
            show_7_status(&store, Some(ShowStatus::Ended)).await;
            let rig = MonitorRig::new(
                &store,
                Arc::new(MockProvider::default()),
                show_routes(7, &[1]),
                vec![],
            )
            .await;

            rig.run(&store, NOW, 60).await;

            assert_eq!(
                store.all_list_entries().await.is_empty(),
                comes_off,
                "watched at {watched_at}"
            );
            assert_eq!(
                store.all_left().await.len(),
                usize::from(comes_off),
                "watched at {watched_at}"
            );
        }
    }

    /// When the owned records cannot be read, the monitor ends its run with a warning and fetches
    /// nothing: read as empty, every aired episode of a listed show would look unowned.
    #[tokio::test]
    async fn the_monitor_stops_when_the_owned_records_cannot_be_read() {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Ui, 10).await;
        store
            .put_title(
                MediaType::Show,
                7,
                super::test_support::title_with_imdb("tt0000007"),
            )
            .await
            .unwrap();
        store
            .put_owned(
                "pack".into(),
                show_record(7, "tt0000007", Origin::AddedDirectly, vec![(1, 1), (1, 2)]),
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("t1", "pack")],
            ..Default::default()
        });
        let rig = MonitorRig::new(&store, provider, show_routes(7, &[1]), vec![]).await;
        store.make_setup_table_unreadable(crate::store::SetupTable::Owned);

        let ((), logs) =
            crate::test_log::capture_async(tracing::Level::WARN, rig.run(&store, NOW, 60)).await;

        assert_eq!(rig.scraper.call_count(), 0, "nothing is fetched");
        assert!(logs.contains("owned records could not be read"), "{logs}");
    }

    /// A direct add of an ended show the designated user has watched to the end, made while the
    /// library holds no title record of it, counts watching from the add. The monitor run that
    /// then finds the show ended leaves the entry on the list, so the show does not start leaving.
    #[tokio::test]
    async fn a_direct_add_of_a_finished_show_with_no_title_record_stays_on_the_list() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::finish_setup(&store).await;
        store
            .put_user(crate::users::UserRecord {
                id: "admin1".into(),
                name: "admin1".into(),
                role: crate::users::Role::Admin,
                password_hash: None,
                jellyfin_user_id: None,
                jellyfin_username: None,
                created_at: 1,
                tracking_since: Some(1),
                credentials_version: 0,
            })
            .await
            .unwrap();
        super::test_support::watched(&store, "admin1", 7, &[(1, 1), (1, 2)], 100).await;
        assert!(store.get_title(MediaType::Show, 7).await.is_none());

        crate::watchlist::assign_direct_adds(&store, &[(MediaType::Show, 7)], 500)
            .await
            .unwrap();
        let counts_from: Vec<_> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.user_id, e.counts_from))
            .collect();
        assert_eq!(counts_from, vec![("admin1".to_string(), Some(500))]);

        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let rig = MonitorRig::new(
            &store,
            Arc::new(MockProvider::default()),
            show_routes(7, &[1]),
            vec![],
        )
        .await;
        rig.run(&store, NOW, 60).await;

        assert_eq!(listing_users(&store).await, vec!["admin1".to_string()]);
        assert!(store.all_left().await.is_empty());
        assert!(store.all_leaving().await.is_empty());
    }

    /// `u1`'s report of `episodes` of show 7: played to the end, or in progress, or cleared (neither
    /// played nor started, as a reading stores an episode Jellyfin reports not played), at `at`.
    async fn report_show_7(
        store: &Store,
        episodes: &[(u32, u32)],
        played: bool,
        position_secs: u64,
        at: Option<u64>,
    ) {
        let updates = episodes
            .iter()
            .map(|&(season, episode)| crate::watch_state::WatchUpdate {
                media_type: MediaType::Show,
                tmdb_id: 7,
                item: crate::watch_state::ItemWatch {
                    season,
                    episode,
                    played,
                    position_secs,
                    last_played_at: at,
                },
            })
            .collect();
        store.merge_watch("u1".into(), updates).await.unwrap();
    }

    /// The way a user keeps a finished show to watch it again: mark it unwatched in Jellyfin.
    /// Show 7 has ended and u1 watched both its episodes, so the monitor takes it off u1's list and
    /// it starts leaving. u1 marks every episode unplayed and starts episode 1 again; the list
    /// rules put the show back on u1's list as started, which cancels its removal. Once episode 1
    /// is played to the end the monitor leaves the entry, since episode 2 is not watched; once
    /// both are watched again it takes the entry off.
    #[tokio::test]
    async fn rewatching_a_finished_show_after_marking_it_unwatched_keeps_it_until_watched_again() {
        use crate::provider::MockProvider;
        use crate::torrents::Origin;
        let store = Store::in_memory();
        super::test_support::finish_setup(&store).await;
        store
            .put_user(crate::users::UserRecord {
                id: "u1".into(),
                name: "u1".into(),
                role: crate::users::Role::User,
                password_hash: None,
                jellyfin_user_id: Some("jf1".into()),
                jellyfin_username: Some("u1".into()),
                created_at: 1,
                tracking_since: Some(1),
                credentials_version: 0,
            })
            .await
            .unwrap();
        store
            .put_owned(
                "pack7".into(),
                show_record(7, "tt0000007", Origin::AddedDirectly, vec![(1, 1), (1, 2)]),
            )
            .await
            .unwrap();
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Setup, 10).await;
        super::test_support::watched(&store, "u1", 7, &[(1, 1), (1, 2)], 100).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed_torrent("t7", "pack7")],
            ..Default::default()
        });
        let rig = MonitorRig::new(&store, provider, show_routes(7, &[1]), vec![]).await;

        rig.run(&store, NOW, 60).await;
        assert!(store.all_list_entries().await.is_empty());
        assert_eq!(store.all_leaving().await, vec![(MediaType::Show, 7, NOW)]);

        // Marked unwatched in Jellyfin, then episode 1 started again.
        report_show_7(&store, &[(1, 1), (1, 2)], false, 0, None).await;
        assert!(store.all_watch().await.is_empty());
        report_show_7(&store, &[(1, 1)], false, 600, Some(NOW + 100)).await;
        crate::watchlist::maintain_lists(&store, NOW + 200)
            .await
            .unwrap();
        let entries = store.all_list_entries().await;
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.user_id.as_str(), e.origin))
                .collect::<Vec<_>>(),
            vec![("u1", EntryOrigin::StartedWatching)]
        );
        assert!(store.all_leaving().await.is_empty());

        // Episode 1 watched to the end: episode 2 is not, so the entry stays.
        report_show_7(&store, &[(1, 1)], true, 0, Some(NOW + 300)).await;
        rig.run(&store, NOW + 400, 60).await;
        assert_eq!(store.all_list_entries().await, entries);
        assert!(store.all_leaving().await.is_empty());

        // Both watched again: the entry comes off as finished.
        report_show_7(&store, &[(1, 2)], true, 0, Some(NOW + 500)).await;
        rig.run(&store, NOW + 600, 60).await;
        assert!(store.all_list_entries().await.is_empty());
        assert_eq!(
            store.all_leaving().await,
            vec![(MediaType::Show, 7, NOW + 600)]
        );
    }

    /// One monitor run at `now` with a budget of 60, searching through `scraper`.
    async fn monitor_with(
        store: &Store,
        provider: Arc<dyn DebridProvider>,
        routes: Vec<(String, Reply)>,
        scraper: Arc<dyn crate::scraper::Scraper>,
        now: u64,
    ) {
        let server = crate::test_loopback::routes::spawn(
            routes
                .iter()
                .map(|(t, r)| (t.as_str(), r.clone()))
                .collect(),
        )
        .await;
        let tmdb =
            Arc::new(TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap());
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            scraper,
            None,
            tmdb.clone(),
        )
        .await;
        monitor_episodes(
            &engine,
            &provider,
            &tmdb,
            store,
            &AssumedCoverage::default(),
            WatchlistRun {
                now,
                config: &super::test_support::default_config(),
                gate: &crate::account_move::RunGate::default(),
            },
        )
        .await;
    }

    /// The monitor decides who has finished a show from the lists as it read them when the run
    /// began. An entry the user marks "keep forever" later in the run stays on the list: here the
    /// mark lands during the search for show 81, before the monitor reaches show 7.
    #[tokio::test]
    async fn an_entry_kept_forever_during_the_run_is_not_taken_off() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        // Show 81 is taken first (added in the UI), and u1 has watched none of it.
        super::test_support::list(&store, "u1", MediaType::Show, 81, EntryOrigin::Ui, 5).await;
        store
            .put_title(
                MediaType::Show,
                81,
                super::test_support::title_with_imdb("tt0000081"),
            )
            .await
            .unwrap();
        // u1 has finished show 7.
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Setup, 10).await;
        super::test_support::watched(&store, "u1", 7, &[(1, 1), (1, 2)], 100).await;
        show_7_status(&store, Some(ShowStatus::Ended)).await;
        let scraper = Arc::new(super::test_support::ListsChangeDuringSearch {
            store: store.clone(),
            changes: std::sync::Mutex::new(Some(vec![ListChange::SetKeep {
                user_id: "u1".into(),
                media_type: MediaType::Show,
                tmdb_id: 7,
                keep: true,
            }])),
            clear_leaving: None,
            candidates: vec![],
        });
        let mut routes = show_routes(81, &[1]);
        routes.extend(show_routes(7, &[1]));

        monitor_with(
            &store,
            Arc::new(MockProvider::default()),
            routes,
            scraper,
            NOW,
        )
        .await;

        let kept: Vec<(u64, bool)> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.tmdb_id, e.keep_forever))
            .collect();
        assert!(kept.contains(&(7, true)), "{kept:?}");
        assert!(store.all_left().await.is_empty());
        assert!(store.all_leaving().await.is_empty());
    }

    /// A user takes a show's only entry off while one of its episodes is being fetched, and another
    /// run's start-of-run clear drops the leaving time that started. The fetch then records a copy,
    /// so the monitor starts the show leaving again.
    #[tokio::test]
    async fn an_episode_fetch_that_lands_after_the_last_entry_left_starts_the_show_leaving() {
        use crate::provider::MockProvider;
        let store = Store::in_memory();
        super::test_support::list(&store, "u1", MediaType::Show, 7, EntryOrigin::Setup, 10).await;
        show_7_status(&store, Some(ShowStatus::Returning)).await;
        let scraper = Arc::new(super::test_support::ListsChangeDuringSearch {
            store: store.clone(),
            changes: std::sync::Mutex::new(Some(vec![ListChange::Remove {
                user_id: "u1".into(),
                media_type: MediaType::Show,
                tmdb_id: 7,
                reason: LeftReason::Removed,
            }])),
            clear_leaving: Some((MediaType::Show, 7)),
            candidates: vec![super::test_support::any_title_candidate("hc")],
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet: Some(crate::rd_client::AddMagnetResponse {
                id: "tid_hc".into(),
                uri: String::new(),
            }),
            ..Default::default()
        });

        monitor_with(&store, provider, show_routes(7, &[1]), scraper, NOW).await;

        assert!(
            store.get_owned("hc".into()).await.is_some(),
            "the fetch landed"
        );
        assert_eq!(store.all_leaving().await, vec![(MediaType::Show, 7, NOW)]);
    }
}

// ── dedup_owned (async wrapper: idle-gate + removal + cleanup) ────────────────────────────────
#[cfg(test)]
mod dedup_owned_tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::provider::{DebridProvider, MockProvider};
    use crate::rd_client::Torrent;
    use crate::scraper::MediaKind;
    use crate::store::{movie_slot, AcquireRequest, OwnedStatus, SelectionEntry, Store};
    use crate::torrents::TitleCopy;
    use crate::vfs::{MediaMetadata, MediaType};
    use std::sync::Arc;

    fn mem_store() -> Store {
        Store::in_memory()
    }

    /// [`super::test_support::test_app`] with the real (offline) title check.
    async fn build_app(
        store: Store,
        provider: Arc<dyn DebridProvider>,
        remove_dupes: bool,
    ) -> AppState {
        super::test_support::test_app(store, provider, None, remove_dupes).await
    }

    fn movie_owned(tmdb: u64, score: i64) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                imdb_id: String::new(),
                tmdb_id: tmdb,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                original_language: None,
                spoken_languages: Some(vec![]),
                metadata: MediaMetadata {
                    title: "M".into(),
                    year: None,
                    media_type: MediaType::Movie,
                    external_id: Some(format!("tmdb:{tmdb}")),
                },
            },
            origin: Origin::AddedDirectly, // mirror (empty) — dedup operates on these
            added_at: 0,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 0,
                resolution: 1080,
                score,
                unverified: false,
            }),
        }
    }

    /// The record of a torrent that holds `owned`'s one film, its files read as the scan reads
    /// them: the one file [`servable`] lists, placed on the film with `owned`'s quality.
    fn read(owned: TitleCopy) -> crate::torrents::TorrentRecord {
        use crate::torrents::{FileRecord, Files, Placement, TorrentRecord};
        TorrentRecord {
            files: Files::Read(vec![FileRecord {
                path: "Film.2010.1080p.mkv".into(),
                bytes: 2_000_000_000,
                placement: Placement::Film {
                    tmdb_id: owned.request.tmdb_id,
                },
                quality: owned.quality.clone(),
            }]),
            ..TorrentRecord::single_title(&owned)
        }
    }

    fn torrent(id: &str, hash: &str) -> Torrent {
        Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// The tick's identified torrents for `torrents`: each with one video file, as the VFS can serve.
    fn servable(torrents: &[Torrent]) -> Vec<(crate::rd_client::TorrentInfo, MediaMetadata)> {
        torrents
            .iter()
            .map(|t| {
                let info = crate::rd_client::TorrentInfo {
                    id: t.id.clone(),
                    hash: t.hash.clone(),
                    filename: "Film.2010.1080p.mkv".into(),
                    status: "downloaded".into(),
                    files: vec![crate::rd_client::TorrentFile {
                        id: 0,
                        path: "Film.2010.1080p.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                };
                let meta = MediaMetadata {
                    title: "Film".into(),
                    year: Some("2010".into()),
                    media_type: MediaType::Movie,
                    external_id: Some("tmdb:27205".into()),
                };
                (info, meta)
            })
            .collect()
    }

    /// Only copies this tick identified with a video file take part, as only those are served: a
    /// better copy whose cached info lists no video file (first seen with `files: null`), or that the
    /// tick has no identification for (its info lookup failed), never wins the keep slot and gets
    /// the playable copy deleted. Nor is a copy the tick has no files for removed: the tick cannot
    /// serve it, so nothing shows it is a duplicate. The control (both identified with a video
    /// file) deletes the worse copy.
    #[tokio::test]
    async fn dedup_judges_only_copies_identified_this_tick_with_a_video_file() {
        for case in [
            "better_fileless",
            "better_unidentified",
            "worse_unidentified",
            "both",
        ] {
            let (store, deleted, torrents, provider) = fixture().await;
            let mut current = servable(&torrents);
            match case {
                "better_fileless" => current
                    .iter_mut()
                    .find(|(i, _)| i.hash == "better")
                    .unwrap()
                    .0
                    .files
                    .clear(),
                "better_unidentified" => current.retain(|(i, _)| i.hash != "better"),
                "worse_unidentified" => current.retain(|(i, _)| i.hash != "worse"),
                _ => {}
            }
            let app = build_app(store.clone(), provider, true).await;
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &std::collections::HashSet::new(),
                &current,
                app.config.get().dedup_remove_duplicates,
            )
            .await;
            if case == "both" {
                assert_eq!(*deleted.lock().unwrap(), vec!["t_worse".to_string()]);
            } else {
                assert!(
                    deleted.lock().unwrap().is_empty(),
                    "{case}: nothing deleted"
                );
                assert!(store.get_owned("worse".into()).await.is_some(), "{case}");
                assert!(store.get_owned("better".into()).await.is_some(), "{case}");
            }
        }
    }

    /// Ruling 10: a copy of a release whose corrections row does not decode is one the tree
    /// cannot serve, so dedup leaves it out. The better copy being of such a release does not
    /// make the served copy redundant, and dedup does not remove the unreadable copy either, even
    /// when it is the worse of the two and a better copy serves its film.
    #[tokio::test]
    async fn dedup_leaves_out_a_copy_whose_corrections_row_does_not_decode() {
        for unreadable in ["better", "worse"] {
            let (store, deleted, torrents, provider) = fixture().await;
            store.put_raw_row("corrections", unreadable, b"not a correction");
            let app = build_app(store.clone(), provider, true).await;
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &std::collections::HashSet::new(),
                &servable(&torrents),
                app.config.get().dedup_remove_duplicates,
            )
            .await;
            assert!(
                deleted.lock().unwrap().is_empty(),
                "{unreadable}: nothing deleted"
            );
            assert!(
                store.get_owned("worse".into()).await.is_some(),
                "{unreadable}"
            );
            assert!(
                store.get_owned("better".into()).await.is_some(),
                "{unreadable}"
            );
        }
    }

    /// A dedup pass that cannot read the corrections table plans nothing, as when it cannot read
    /// the records or the lists, and says so at warn.
    #[tokio::test]
    async fn dedup_plans_nothing_while_the_corrections_table_cannot_be_read() {
        let (store, deleted, torrents, provider) = fixture().await;
        store.make_corrections_table_unreadable();
        let app = build_app(store.clone(), provider, true).await;
        let ((), logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &std::collections::HashSet::new(),
                &servable(&torrents),
                app.config.get().dedup_remove_duplicates,
            ),
        )
        .await;
        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        assert!(store.get_owned("worse".into()).await.is_some());
        assert!(
            logs.contains("dedup: the corrections could not be read"),
            "{logs}"
        );
    }

    /// A correction that lands while dedup deletes: dedup plans to remove two worse copies of a
    /// film, and while it deletes the first an admin corrects both copies' files to Spectre. The
    /// copy being deleted is not corrected (the correction is refused as changed), and the other,
    /// now Spectre's only copy, is not deleted: dedup checks each copy again right before its
    /// delete and leaves one that changed since it judged it.
    #[tokio::test]
    async fn dedup_never_deletes_a_copy_corrected_after_it_was_judged() {
        let store = mem_store();
        for (hash, score) in [("best", 100), ("worse1", 50), ("worse2", 40)] {
            store
                .put_torrent(hash.into(), read(movie_owned(27205, score)))
                .await
                .unwrap();
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = Arc::new(super::test_support::CorrectedAtTheFirstDelete {
            inner: MockProvider {
                torrents: vec![
                    torrent("t_best", "best"),
                    torrent("t_worse1", "worse1"),
                    torrent("t_worse2", "worse2"),
                ],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            hashes: vec!["worse1", "worse2"],
            applied: std::sync::Mutex::new(Vec::new()),
        });
        let torrents = provider.get_torrents().await.unwrap();
        let app = build_app(store.clone(), provider.clone(), true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;

        let deleted = deleted.lock().unwrap().clone();
        assert_eq!(deleted.len(), 1, "{deleted:?}");
        let gone = deleted[0].trim_start_matches("t_");
        let applied = provider.applied.lock().unwrap().clone();
        for (hash, written) in &applied {
            assert_eq!(*written, hash != gone, "{hash}: {applied:?}");
        }
        let corrected = if gone == "worse1" { "worse2" } else { "worse1" };
        let stays = store.get_torrent(corrected.into()).await.expect("it stays");
        assert_eq!(
            stays.film_copy(206647).map(|f| f.bytes),
            Some(2_000_000_000)
        );
        assert!(store.get_torrent(gone.into()).await.is_none());
    }

    /// Ruling 25, the other order: dedup plans to remove two worse copies of a film because the
    /// best copy serves it, and while it deletes the first an admin corrects the best copy to
    /// Spectre. The second worse copy is unchanged, but a correction was written during the pass,
    /// so the rest of the pass's deletes wait for the next pass and the film keeps a copy.
    #[tokio::test]
    async fn dedup_deletes_nothing_more_once_a_correction_is_written_during_the_pass() {
        let store = mem_store();
        for (hash, score) in [("best", 100), ("worse1", 50), ("worse2", 40)] {
            store
                .put_torrent(hash.into(), read(movie_owned(27205, score)))
                .await
                .unwrap();
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = Arc::new(super::test_support::CorrectedAtTheFirstDelete {
            inner: MockProvider {
                torrents: vec![
                    torrent("t_best", "best"),
                    torrent("t_worse1", "worse1"),
                    torrent("t_worse2", "worse2"),
                ],
                deleted: deleted.clone(),
                ..Default::default()
            },
            store: store.clone(),
            hashes: vec!["best"],
            applied: std::sync::Mutex::new(Vec::new()),
        });
        let torrents = provider.get_torrents().await.unwrap();
        let app = build_app(store.clone(), provider.clone(), true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;

        assert_eq!(
            *provider.applied.lock().unwrap(),
            [("best".to_string(), true)]
        );
        let deleted = deleted.lock().unwrap().clone();
        assert_eq!(deleted.len(), 1, "{deleted:?}");
        let other = if deleted[0] == "t_worse1" {
            "worse2"
        } else {
            "worse1"
        };
        assert!(store.get_torrent(other.into()).await.is_some());
    }

    /// Two present copies of the same title; selection points at the kept (better) one so quality
    /// decides. Build the store + a MockProvider listing both, plus the deleted-id sink.
    async fn fixture() -> (
        Store,
        Arc<std::sync::Mutex<Vec<String>>>,
        Vec<Torrent>,
        Arc<dyn DebridProvider>,
    ) {
        let store = mem_store();
        store
            .put_torrent("better".into(), read(movie_owned(27205, 100)))
            .await
            .unwrap();
        store
            .put_torrent("worse".into(), read(movie_owned(27205, 50)))
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "better".into(),
                    file_path: "m.mkv".into(),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t_better", "better"), torrent("t_worse", "worse")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        (store, deleted, torrents, provider)
    }

    #[tokio::test]
    async fn removes_redundant_duplicate_when_idle_and_enabled() {
        let (store, deleted, torrents, provider) = fixture().await;
        let meta = MediaMetadata {
            title: "Inception".into(),
            year: None,
            media_type: MediaType::Movie,
            external_id: Some("tmdb:27205".into()),
        };
        store
            .put_authoritative("worse".into(), meta.clone())
            .await
            .unwrap();
        store
            .put_authoritative("better".into(), meta)
            .await
            .unwrap();
        let app = build_app(store.clone(), provider, true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["t_worse".to_string()],
            "the lower-quality duplicate's torrent is deleted"
        );
        assert!(store.get_owned("worse".into()).await.is_none());
        assert!(
            store.authoritative_meta("worse".into()).await.is_none(),
            "the removed copy's authoritative row goes with it"
        );
        assert!(store.authoritative_meta("better".into()).await.is_some());
        assert!(
            store.get_owned("better".into()).await.is_some(),
            "the kept copy survives"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "better",
            "the kept copy's selection is intact"
        );
    }

    /// A provider whose `delete_torrent` first repoints `slot` to `to`, as a concurrent upgrade swap
    /// can while a destructive pass is deleting the copy the slot served.
    struct RepointOnDelete {
        inner: MockProvider,
        store: Store,
        slot: String,
        to: SelectionEntry,
    }
    impl std::fmt::Debug for RepointOnDelete {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RepointOnDelete")
                .field("slot", &self.slot)
                .finish_non_exhaustive()
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for RepointOnDelete {
        fn name(&self) -> &'static str {
            "repoint-on-delete"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(
            &self,
            id: &str,
        ) -> Result<crate::rd_client::TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.store
                .put_selection(self.slot.clone(), self.to.clone())
                .await
                .unwrap();
            self.inner.delete_torrent(id).await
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

    /// The fixture with the movie slot on the copy being removed ("worse"), and a provider that
    /// repoints that slot to a freshly staged copy while the copy is deleted.
    async fn repoint_race_fixture() -> (Store, Vec<Torrent>, Arc<dyn DebridProvider>) {
        let (store, deleted, torrents, _) = fixture().await;
        let worse = SelectionEntry {
            hash: "worse".into(),
            file_path: "m.mkv".into(),
        };
        store.put_selection(movie_slot(27205), worse).await.unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(RepointOnDelete {
            inner: MockProvider {
                torrents: torrents.clone(),
                deleted,
                ..Default::default()
            },
            store: store.clone(),
            slot: movie_slot(27205),
            to: SelectionEntry {
                hash: "staged".into(),
                file_path: "new.mkv".into(),
            },
        });
        (store, torrents, provider)
    }

    /// Dedup reads the selection table before its provider deletes. A slot an upgrade swap moves
    /// off the removed copy in the meantime must survive the cleanup: deleting it by key would
    /// leave the episode or film unmanaged, and nothing re-creates a slot.
    #[tokio::test]
    async fn dedup_keeps_a_slot_repointed_while_it_deletes() {
        let (store, torrents, provider) = repoint_race_fixture().await;
        let app = build_app(store.clone(), provider, true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert!(store.get_owned("worse".into()).await.is_none(), "deduped");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "staged",
            "the slot the swap repointed is kept"
        );
    }

    /// The same race in a lifecycle removal (`execute_remove`).
    #[tokio::test]
    async fn execute_remove_keeps_a_slot_repointed_while_it_deletes() {
        let (store, torrents, provider) = repoint_race_fixture().await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        execute_remove(
            &provider,
            &torrents,
            &store,
            &idle,
            Duration::from_secs(300),
            "worse",
            &[(MediaType::Movie, 27205)],
        )
        .await;
        assert!(store.get_owned("worse".into()).await.is_none(), "removed");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "staged",
            "the slot the swap repointed is kept"
        );
    }

    /// A hash listed under two torrent ids (the scan loop's same-hash duplicate) has every id
    /// deleted, as `execute_remove` does: deleting just one would leave the other to be re-mirrored
    /// next tick as a fresh empty-provenance copy.
    #[tokio::test]
    async fn removes_every_torrent_of_a_removed_hash() {
        let (store, deleted, _, _) = fixture().await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                torrent("t_better", "better"),
                torrent("t_worse", "worse"),
                torrent("t_worse2", "WORSE"),
            ],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let app = build_app(store.clone(), provider, true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        let mut ids = deleted.lock().unwrap().clone();
        ids.sort();
        assert_eq!(ids, vec!["t_worse".to_string(), "t_worse2".to_string()]);
        assert!(store.get_owned("worse".into()).await.is_none());
        assert!(store.get_owned("better".into()).await.is_some());
    }

    /// Ruling 9: dedup writes the removal mark with the record's removal, so a listing that still
    /// shows the deleted torrent for a moment does not have it placed and recorded afresh. The
    /// kept copy gets no mark.
    #[tokio::test]
    async fn a_torrent_dedup_removes_is_marked_removed() {
        let (store, deleted, torrents, provider) = fixture().await;
        let app = build_app(store.clone(), provider, true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert_eq!(*deleted.lock().unwrap(), vec!["t_worse".to_string()]);
        let marked: Vec<String> = store.removed_hashes().await.into_keys().collect();
        assert_eq!(marked, vec!["worse".to_string()]);
    }

    /// A failed delete keeps the owned record, so a later pass retries it.
    #[tokio::test]
    async fn a_failed_delete_keeps_the_owned_record() {
        let (store, deleted, _, _) = fixture().await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                torrent("t_better", "better"),
                torrent("t_worse", "worse"),
                torrent("t_worse2", "worse"),
            ],
            deleted: deleted.clone(),
            fail_delete: true,
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let app = build_app(store.clone(), provider, true).await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert!(
            !deleted.lock().unwrap().is_empty(),
            "a delete was attempted"
        );
        assert!(
            store.get_owned("worse".into()).await.is_some(),
            "the record is kept for a retry"
        );
    }

    /// A copy the VFS can't serve never wins a keep slot: one whose only listed torrent is hidden by
    /// the instant repair (`Failed` after repeated failed repairs), or not downloaded, is left out of
    /// dedup like a `Pending` copy, so the worse but playable copy is kept. The control (the better
    /// copy servable) deletes the worse one.
    #[tokio::test]
    async fn never_removes_a_playable_copy_in_favour_of_one_the_vfs_cannot_serve() {
        for case in ["hidden", "downloading", "servable"] {
            let (store, deleted, mut torrents, provider) = fixture().await;
            let mut hidden = std::collections::HashSet::new();
            match case {
                "hidden" => {
                    hidden.insert("t_better".to_string());
                }
                "downloading" => {
                    torrents
                        .iter_mut()
                        .find(|t| t.id == "t_better")
                        .unwrap()
                        .status = "downloading".into();
                }
                _ => {}
            }
            let app = build_app(store.clone(), provider, true).await;
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &hidden,
                &servable(&torrents),
                app.config.get().dedup_remove_duplicates,
            )
            .await;
            if case == "servable" {
                assert_eq!(*deleted.lock().unwrap(), vec!["t_worse".to_string()]);
            } else {
                assert!(
                    deleted.lock().unwrap().is_empty(),
                    "{case}: nothing deleted"
                );
                assert!(store.get_owned("worse".into()).await.is_some(), "{case}");
                assert!(store.get_owned("better".into()).await.is_some(), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn defers_when_library_active() {
        let (store, deleted, torrents, provider) = fixture().await;
        let app = build_app(store.clone(), provider, true).await;
        // A read of an unrelated torrent: the dedup removal gate is library-wide.
        app.read_activity.touch("unrelated").await;
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "an active library must defer the destructive dedup removal"
        );
        assert!(
            store.get_owned("worse".into()).await.is_some(),
            "deferred → the owned record is kept for a later idle pass"
        );
    }

    /// Start-up grace: right after the process starts (a fresh tracker, nothing read yet) the
    /// library is NOT idle for the first idle window, so enabled dedup removals defer instead of
    /// firing on the first tick (the 2026-11-11 redeploy deleted 81 torrents 34 s after start-up).
    #[tokio::test]
    async fn defers_removals_during_the_startup_grace() {
        let (store, deleted, torrents, provider) = fixture().await;
        let mut app = build_app(store.clone(), provider, true).await;
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::new());
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "no dedup deletion within the first idle window after start-up"
        );
        assert!(store.get_owned("worse".into()).await.is_some());
    }

    #[tokio::test]
    async fn the_switch_off_logs_but_does_not_remove() {
        let (store, deleted, torrents, provider) = fixture().await;
        let app = build_app(store.clone(), provider, false).await; // DEDUP_REMOVE_DUPLICATES=false
        dedup_owned(
            &app,
            &app.config.get(),
            &torrents,
            &std::collections::HashSet::new(),
            &servable(&torrents),
            app.config.get().dedup_remove_duplicates,
        )
        .await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "with the switch off, a dry run must not delete anything"
        );
        assert!(store.get_owned("worse".into()).await.is_some());
    }

    /// A corrective downgrade in flight: the upgrade engine has recorded its staged 1080p copy and
    /// is about to prune the 2160p one. Quality-first dedup prefers the OLD copy, so without the
    /// fresh-title skip it would delete the just-staged one and the swap would then prune the old
    /// one — both copies lost. The control (the staged copy no longer fresh) is deduped as usual.
    #[tokio::test]
    async fn skips_a_title_with_a_freshly_staged_copy() {
        for fresh in [true, false] {
            let store = mem_store();
            let mut old = movie_owned(27205, 100);
            old.quality = Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 0,
                resolution: 2160,
                score: 100,
                unverified: false,
            });
            let mut new = movie_owned(27205, 50);
            if fresh {
                new.added_at = crate::now_unix_secs();
            }
            store.put_torrent("old".into(), read(old)).await.unwrap();
            store.put_torrent("new".into(), read(new)).await.unwrap();
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![torrent("t_old", "old"), torrent("t_new", "new")],
                deleted: deleted.clone(),
                ..Default::default()
            });
            let torrents = provider.get_torrents().await.unwrap();
            let app = build_app(store.clone(), provider, true).await;
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &std::collections::HashSet::new(),
                &servable(&torrents),
                app.config.get().dedup_remove_duplicates,
            )
            .await;
            if fresh {
                assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
                assert!(store.get_owned("new".into()).await.is_some());
            } else {
                assert_eq!(*deleted.lock().unwrap(), vec!["t_new".to_string()]);
                assert!(store.get_owned("new".into()).await.is_none());
            }
            assert!(store.get_owned("old".into()).await.is_some());
        }
    }

    /// The skip reads every title a planned torrent holds: a set worse than a single of each of its
    /// two films is left alone while a copy of its second film is freshly staged. The control (no
    /// fresh copy) removes the set.
    #[tokio::test]
    async fn skips_a_set_whose_second_title_has_a_freshly_staged_copy() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        use crate::torrents::{FileRecord, TorrentRecord};
        let copy = |tmdb: u64, resolution: u16| FileRecord {
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 0,
                resolution,
                score: 1,
                unverified: false,
            }),
            ..film_file(&format!("Film.{tmdb}.mkv"), 2_000_000_000, tmdb)
        };
        let one = || film(1, "One", "2001");
        let two = || film(2, "Two", "2002");
        for fresh in [true, false] {
            let store = mem_store();
            let records = [
                (
                    "set",
                    added_directly(vec![one(), two()], vec![copy(1, 720), copy(2, 720)]),
                    0,
                ),
                ("one", added_directly(vec![one()], vec![copy(1, 2160)]), 0),
                (
                    "two",
                    added_directly(vec![two()], vec![copy(2, 2160)]),
                    if fresh { crate::now_unix_secs() } else { 0 },
                ),
            ];
            for (hash, rec, added_at) in records {
                let rec = TorrentRecord { added_at, ..rec };
                store.put_torrent(hash.into(), rec).await.unwrap();
            }
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![
                    torrent("t_set", "set"),
                    torrent("t_one", "one"),
                    torrent("t_two", "two"),
                ],
                deleted: deleted.clone(),
                ..Default::default()
            });
            let torrents = provider.get_torrents().await.unwrap();
            let app = build_app(store.clone(), provider, true).await;
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &std::collections::HashSet::new(),
                &servable(&torrents),
                app.config.get().dedup_remove_duplicates,
            )
            .await;
            if fresh {
                assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
                assert!(store.get_torrent("set".into()).await.is_some());
            } else {
                assert_eq!(*deleted.lock().unwrap(), vec!["t_set".to_string()]);
            }
        }
    }

    /// Ruling 27, dedup's side: while an upgrade's prune holds the lock, dedup waits. The stand-in
    /// for the prune removes the set, whose copy of the second film made `two` a duplicate, and
    /// lets go. Dedup then reads the records afresh and keeps `two`, that film's only copy now.
    #[tokio::test]
    async fn dedup_waits_for_an_upgrades_prune_and_keeps_a_copy_whose_duplicate_it_pruned() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        use crate::torrents::FileRecord;
        let copy = |tmdb: u64| FileRecord {
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 0,
                resolution: 1080,
                score: 1,
                unverified: false,
            }),
            ..film_file(&format!("Film.{tmdb}.mkv"), 2_000_000_000, tmdb)
        };
        let one = film(1, "One", "2001");
        let two = film(2, "Two", "2002");
        let store = mem_store();
        let set = added_directly(vec![one, two.clone()], vec![copy(1), copy(2)]);
        store.put_torrent("set".into(), set).await.unwrap();
        let single = added_directly(vec![two], vec![copy(2)]);
        store.put_torrent("two".into(), single).await.unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t_set", "set"), torrent("t_two", "two")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let app = build_app(store.clone(), provider, true).await;
        let prune = app.redundant_removal.clone().lock_owned().await;
        let dedup = tokio::spawn({
            let app = app.clone();
            async move {
                dedup_owned(
                    &app,
                    &app.config.get(),
                    &torrents,
                    &std::collections::HashSet::new(),
                    &servable(&torrents),
                    true,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "dedup waits for the lock"
        );

        store
            .mark_removed_and_forget("set".into(), crate::now_unix_secs())
            .await
            .unwrap();
        drop(prune);
        dedup.await.unwrap();

        assert!(
            deleted.lock().unwrap().is_empty(),
            "two is the second film's only copy now"
        );
        assert!(store.get_torrent("two".into()).await.is_some());
    }

    /// Ruling 27, dedup's side, for a show: while a show swap's pack prune holds the lock, dedup
    /// waits. The stand-in for the prune removes the pack, whose E01 made `one` a duplicate, and
    /// lets go. Dedup then reads the records afresh and keeps `one`, E01's only copy now.
    #[tokio::test]
    async fn dedup_waits_for_a_pack_prune_and_keeps_a_single_whose_duplicate_it_pruned() {
        use crate::torrents::fixtures::{added_directly, episode_file, show};
        use crate::torrents::FileRecord;
        let file = |path: &str, episode: u32| FileRecord {
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 0,
                resolution: 1080,
                score: 1,
                unverified: false,
            }),
            ..episode_file(path, 2_000_000_000, 1399, &[(1, episode)])
        };
        let held = show(1399, "S", "2019");
        let store = mem_store();
        let pack = added_directly(
            vec![held.clone()],
            vec![file("Pack/S.S01E01.mkv", 1), file("Pack/S.S01E02.mkv", 2)],
        );
        store.put_torrent("pack".into(), pack).await.unwrap();
        let single = added_directly(vec![held], vec![file("S.S01E01.mkv", 1)]);
        store.put_torrent("one".into(), single).await.unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![torrent("t_pack", "pack"), torrent("t_one", "one")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let torrents = provider.get_torrents().await.unwrap();
        let app = build_app(store.clone(), provider, true).await;
        let prune = app.redundant_removal.clone().lock_owned().await;
        let dedup = tokio::spawn({
            let app = app.clone();
            async move {
                dedup_owned(
                    &app,
                    &app.config.get(),
                    &torrents,
                    &std::collections::HashSet::new(),
                    &servable(&torrents),
                    true,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "dedup waits for the lock"
        );

        store
            .mark_removed_and_forget("pack".into(), crate::now_unix_secs())
            .await
            .unwrap();
        drop(prune);
        dedup.await.unwrap();

        assert!(
            deleted.lock().unwrap().is_empty(),
            "one is E01's only copy now"
        );
        assert!(store.get_torrent("one".into()).await.is_some());
    }

    /// When the lists or the torrent records cannot be read, dedup plans nothing and deletes
    /// nothing, rather than plan on lists read as empty, under which a title kept only by a list is
    /// kept by nothing.
    #[tokio::test]
    async fn a_failed_read_of_the_lists_or_the_records_removes_nothing() {
        for unreadable in ["lists", "records"] {
            let (store, deleted, torrents, provider) = fixture().await;
            let app = build_app(store.clone(), provider, true).await;
            match unreadable {
                "lists" => store.put_undecodable_list_row(crate::store::ListTable::Entries),
                _ => store.make_setup_table_unreadable(crate::store::SetupTable::Owned),
            }
            dedup_owned(
                &app,
                &app.config.get(),
                &torrents,
                &std::collections::HashSet::new(),
                &servable(&torrents),
                app.config.get().dedup_remove_duplicates,
            )
            .await;
            assert!(deleted.lock().unwrap().is_empty(), "{unreadable}");
        }
    }
}

/// [`scan_tick`] driven tick by tick: the per-tick glue between the pure helpers it calls.
#[cfg(test)]
mod scan_tick_tests {
    use super::*;
    use crate::provider::MockProvider;
    use crate::rd_client::{TorrentFile, TorrentInfo};
    use crate::scraper::MediaKind;
    use crate::store::{AcquireRequest, OwnedStatus};
    use crate::torrents::{Origin, TitleCopy};
    use crate::vfs::{MediaMetadata, MediaType};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// A provider whose listings come from `listings` in turn (`Err` = a failed listing; once they
    /// run out, `inner`'s listing), delegating everything else to `inner`.
    #[derive(Debug)]
    struct ListingSeq {
        inner: MockProvider,
        listings: Mutex<VecDeque<Result<Vec<Torrent>, ()>>>,
    }
    #[async_trait::async_trait]
    impl DebridProvider for ListingSeq {
        fn name(&self) -> &'static str {
            "listing-seq"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            let next = self.listings.lock().unwrap().pop_front();
            match next {
                Some(Ok(listing)) => Ok(listing),
                Some(Err(())) => Err(crate::provider::synthetic_bad_gateway(b"listing failed")),
                None => self.inner.get_torrents().await,
            }
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// A provider that answers as `inner` and, the first time it is listed, sets the configuration
    /// in `save` on its handle: an admin's save landing while a scan tick lists the account.
    struct SavesDuringListing {
        inner: MockProvider,
        save: Mutex<Option<(crate::config::ConfigHandle, crate::config::Config)>>,
    }
    impl std::fmt::Debug for SavesDuringListing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("SavesDuringListing")
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for SavesDuringListing {
        fn name(&self) -> &'static str {
            "saves-during-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            if let Some((handle, config)) = self.save.lock().unwrap().take() {
                handle.set(config);
            }
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// Review focus 3: a scan tick's `observe` runs under the configuration the tick took when it
    /// started. A `Pending` copy added 300 s ago is absent from the listing; under the tick's
    /// 600 s dead timeout it waits. A save that lowers the timeout to 120 s lands while the tick
    /// lists the account, and that tick still does not reap the copy; the next tick does.
    #[tokio::test]
    async fn a_scan_tick_observes_under_the_configuration_it_started_with() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let pending = TitleCopy {
            added_at: crate::now_unix_secs() - 300,
            ..movie_record(1, OwnedStatus::Pending, 1080)
        };
        store.put_owned("hpend".into(), pending).await.unwrap();
        let provider = Arc::new(SavesDuringListing {
            // Another torrent keeps the listing from being empty, which `observe` never reaps on.
            inner: MockProvider {
                torrents: vec![listed("tother", "hother")],
                ..Default::default()
            },
            save: Mutex::new(None),
        });
        let app = super::test_support::test_app(store.clone(), provider.clone(), None, false).await;
        assert_eq!(app.config.get().acquisition.acquire_dead_timeout_secs, 600);
        let mut shorter = (*app.config.get()).clone();
        shorter.acquisition.acquire_dead_timeout_secs = 120;
        *provider.save.lock().unwrap() = Some((app.config.clone(), shorter));
        let mut state = ScanState::new(HashMap::new());

        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(
            app.config.get().acquisition.acquire_dead_timeout_secs,
            120,
            "the save landed during the tick"
        );
        assert!(
            store.get_owned("hpend".into()).await.is_some(),
            "the tick observed under the 600 s it started with"
        );

        scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(
            store.get_owned("hpend".into()).await.is_none(),
            "the next tick started with 120 s"
        );
    }

    /// A TMDB stand-in: `/movie/{id}/external_ids` answers `tt{id}`, holding its first answer until
    /// `release` (it signals `entered` once it has read that request); any other request gets a
    /// 404. Each connection is served in a task of its own. Returns its base URL and the request
    /// targets it read.
    async fn tmdb_holding_first_imdb_lookup(
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use crate::test_loopback::{read_request, write_reply, Reply};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let targets = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = targets.clone();
        let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (log, held) = (log.clone(), held.clone());
                let (entered, release) = (entered.clone(), release.clone());
                tokio::spawn(async move {
                    let req = read_request(&mut sock).await;
                    let target = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    log.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap_or("");
                    let id = path
                        .strip_prefix("/movie/")
                        .and_then(|rest| rest.strip_suffix("/external_ids"));
                    let reply = match id {
                        Some(id) => {
                            if !held.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                entered.notify_one();
                                release.notified().await;
                            }
                            Reply::json(200, format!(r#"{{"imdb_id":"tt{id}"}}"#))
                        }
                        None => Reply::json(404, "{}"),
                    };
                    write_reply(&mut sock, &reply).await;
                });
            }
        });
        (base, targets)
    }

    /// Finding 6 of the account move's review: the daily maintenance checks for a waiting switch
    /// before each title of the IMDB backfill and of the title refresh. A switch that starts waiting
    /// during the first lookup ends the tick there, and the maintenance a waiting switch cut short
    /// does not count as that day's run: it runs again at the next trusted listing, not a day later.
    #[tokio::test]
    async fn a_maintenance_a_waiting_move_cuts_short_runs_again_at_the_next_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        for (hash, tmdb_id) in [("hfirst", 603), ("hsecond", 604)] {
            let mut rec = movie_record(tmdb_id, OwnedStatus::Verified, 1080);
            rec.request.imdb_id = String::new();
            store.put_owned(hash.into(), rec).await.unwrap();
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("tfirst", "hfirst"), listed("tsecond", "hsecond")],
            ..Default::default()
        });
        let mut app =
            super::test_support::test_app(store.clone(), provider.clone(), None, false).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let (base, targets) =
            tmdb_holding_first_imdb_lookup(entered.clone(), release.clone()).await;
        app.tmdb_client = Arc::new(TmdbClient::with_base_url("k".into(), base).unwrap());
        let mut state = ScanState::new(HashMap::new());

        let run = app.run_gate.run().await;
        let mut waiting = None;
        let switching = async {
            entered.notified().await;
            let gate = app.run_gate.clone();
            waiting = Some(tokio::spawn(async move {
                gate.switch(Duration::from_secs(60)).await.is_some()
            }));
            while !app.run_gate.switch_waiting() {
                tokio::task::yield_now().await;
            }
            release.notify_one();
        };
        let (end, ()) = tokio::join!(scan_tick(&app, &mut state, &mut shutdown), switching);
        drop(run);
        let waiting = waiting.expect("the switch was started");
        assert!(waiting.await.unwrap(), "the switch takes the gate");
        assert!(matches!(end, TickEnd::Skipped), "the tick ended at the cut");
        let lookups = |targets: &Mutex<Vec<String>>| {
            targets
                .lock()
                .unwrap()
                .iter()
                .filter(|t| t.contains("/external_ids"))
                .count()
        };
        assert_eq!(lookups(&targets), 1, "the second title is not looked up");
        assert!(
            !targets
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.contains("append_to_response")),
            "no title is refreshed"
        );
        assert!(
            state.maintenance_due,
            "the cut-short maintenance is still due"
        );

        // The next tick runs it again, to its end.
        scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(!state.maintenance_due);
        assert_eq!(lookups(&targets), 2);
        assert_eq!(
            store
                .get_owned("hsecond".into())
                .await
                .unwrap()
                .request
                .imdb_id,
            "tt604"
        );
    }

    /// Every title check is a mismatch (the release is not the requested title).
    struct MismatchValidator;
    #[async_trait::async_trait]
    impl crate::acquire::TitleValidator for MismatchValidator {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> crate::acquire::TitleCheck {
            crate::acquire::TitleCheck::Mismatch
        }
    }

    // An `AppState` over `provider` and `store` with offline stand-ins for TMDB and the scraper, an
    // already-idle read tracker, and `validator` checking titles for `observe`.
    use super::test_support::test_app as app;

    fn listed(id: &str, hash: &str) -> Torrent {
        Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    fn info(id: &str, hash: &str, files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            id: id.into(),
            hash: hash.into(),
            filename: files
                .first()
                .map(|(p, _)| p.to_string())
                .unwrap_or_default(),
            status: "downloaded".into(),
            files: files
                .iter()
                .enumerate()
                .map(|(i, (path, bytes))| TorrentFile {
                    id: i as u32,
                    path: (*path).into(),
                    bytes: *bytes,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn movie_meta(tmdb: u64) -> MediaMetadata {
        MediaMetadata {
            title: format!("Film {tmdb}"),
            year: Some("2001".into()),
            media_type: MediaType::Movie,
            external_id: Some(format!("tmdb:{tmdb}")),
        }
    }

    fn movie_record(tmdb: u64, status: OwnedStatus, resolution: u16) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt0000001".into(),
                tmdb_id: tmdb,
                kind: MediaKind::Movie,
                season: None,
                episode: None,
                original_language: Some("en".into()),
                spoken_languages: Some(vec![]),
                metadata: movie_meta(tmdb),
            },
            origin: Origin::AddedDirectly,
            added_at: 0,
            status,
            provides: vec![],
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 6_000,
                resolution,
                score: 1,
                unverified: false,
            }),
        }
    }

    /// The record of a torrent added directly that holds the films `copies`, as the scan writes it
    /// once it has read the files: each `(film, resolution, path)` a file placed on that film, with
    /// `movie_record`'s quality at that resolution.
    fn read_films(copies: &[(u64, u16, &str)]) -> crate::torrents::TorrentRecord {
        use crate::torrents::{FileRecord, Files, HeldTitle, Placement, TorrentRecord};
        let views: Vec<TitleCopy> = copies
            .iter()
            .map(|&(tmdb, resolution, _)| movie_record(tmdb, OwnedStatus::Verified, resolution))
            .collect();
        TorrentRecord {
            titles: views
                .iter()
                .map(|v| HeldTitle::from_request(&v.request))
                .collect(),
            files: Files::Read(
                copies
                    .iter()
                    .zip(&views)
                    .map(|(&(tmdb, _, path), view)| FileRecord {
                        path: path.into(),
                        bytes: crate::acquire::FEATURE_MIN_BYTES,
                        placement: Placement::Film { tmdb_id: tmdb },
                        quality: view.quality.clone(),
                    })
                    .collect(),
            ),
            ..TorrentRecord::single_title(&views[0])
        }
    }

    fn ids(data: &[ShownTorrent]) -> Vec<String> {
        data.iter().map(|shown| shown.info.id.clone()).collect()
    }

    fn done(end: TickEnd) -> Vec<ShownTorrent> {
        match end {
            TickEnd::Done(data) => data,
            TickEnd::Skipped => panic!("tick skipped"),
            TickEnd::Shutdown => panic!("tick shut down"),
        }
    }

    /// The title a torrent the tick shows is shown under: the first title a file of it is placed on
    /// or beside, else its fallback.
    fn shown_as(shown: &ShownTorrent) -> MediaMetadata {
        shown
            .placed
            .titles
            .first()
            .map(crate::torrents::HeldTitle::metadata)
            .unwrap_or_else(|| shown.fallback.clone())
    }

    /// What an earlier process that showed `info` (torrent `id`) as identified as `metadata` left in
    /// `store`: the listing in the cache, and the torrent's record, added directly, with its files
    /// placed for that title as version 9 read them.
    async fn left_by_an_earlier_process(
        store: &Store,
        id: &str,
        info: TorrentInfo,
        metadata: &MediaMetadata,
    ) {
        let crate::torrents::Placed { titles, files } =
            crate::schema_v10::placed_as_v9(&info, metadata);
        let record = crate::torrents::TorrentRecord {
            origin: Origin::AddedDirectly,
            added_at: 1,
            first_written: None,
            status: OwnedStatus::Verified,
            fetched_for: None,
            shown_only: false,
            titles,
            files: crate::torrents::Files::Read(files),
            re_added: None,
        };
        store.put_torrent(info.hash.clone(), record).await.unwrap();
        store.put_infos(vec![(id.to_string(), info)]).await.unwrap();
    }

    /// A scan state that has shown each listing of `seen` (by torrent id) as identified as its
    /// title ([`test_support::shown_as_identified`]).
    fn state_knowing(seen: HashMap<String, (TorrentInfo, MediaMetadata)>) -> ScanState {
        ScanState::new(
            seen.into_iter()
                .map(|(id, (info, metadata))| {
                    let placed = crate::schema_v10::placed_as_v9(&info, &metadata);
                    (id, (info, placed))
                })
                .collect(),
        )
    }

    /// A restart pre-populates the VFS in the episode naming the previous process served, which the
    /// database records, and in original names when nothing is recorded (every version before
    /// `EPISODE_FILE_NAMES` served those). The scan that applies canonical names after an upgrade,
    /// or a changed setting, therefore diffs every renamed folder, and Jellyfin is told; the scan
    /// then records the new naming, so the restart after that reports nothing. Pre-populating in the
    /// configured naming left that scan nothing to report, and Jellyfin kept the old paths until its
    /// next library scan.
    #[tokio::test]
    async fn the_first_scan_after_a_naming_change_reports_the_renamed_files() {
        use crate::vfs::EpisodeNames;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let first = app(Store::in_memory(), provider, None, false).await;
        assert_eq!(
            first.config.get().episode_file_names,
            EpisodeNames::Canonical
        );
        let show = MediaMetadata {
            title: "Some Show".into(),
            year: Some("2020".into()),
            media_type: MediaType::Show,
            external_id: Some("tmdb:5".into()),
        };
        let data = super::test_support::shown_as_identified(vec![(
            info("t1", "h1", &[("P/Some.Show.S01E01.1080p.WEB.mkv", 1)]),
            show,
        )]);
        let served =
            |vfs: &DebridVfs| crate::vfs::test_support::season_file_names(vfs, "Season 01");
        async fn scan(state: &AppState, data: &[ShownTorrent]) -> Vec<crate::vfs::VfsChange> {
            update_vfs(
                &state.vfs,
                data,
                &state.repair_manager,
                None,
                &state.store,
                state.config.get().episode_file_names,
                &Default::default(),
            )
            .await
            .expect("the tree is built")
        }

        prepopulate_vfs(&first, &data).await;
        assert_eq!(
            served(&*first.vfs.read().await),
            ["Some.Show.S01E01.1080p.WEB.mkv"]
        );
        assert!(
            !scan(&first, &data).await.is_empty(),
            "the renamed season folder is reported"
        );
        assert_eq!(
            served(&*first.vfs.read().await),
            ["Some Show (2020) - S01E01.mkv"]
        );
        assert_eq!(
            first.store.served_episode_names().await,
            Some(EpisodeNames::Canonical)
        );

        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let restarted = app(first.store.clone(), provider, None, false).await;
        prepopulate_vfs(&restarted, &data).await;
        assert_eq!(
            served(&*restarted.vfs.read().await),
            ["Some Show (2020) - S01E01.mkv"]
        );
        assert!(scan(&restarted, &data).await.is_empty());
    }

    /// "Some Show" (TMDB 5), the show of the episode naming tests.
    fn some_show() -> MediaMetadata {
        MediaMetadata {
            title: "Some Show".into(),
            year: Some("2020".into()),
            media_type: MediaType::Show,
            external_id: Some("tmdb:5".into()),
        }
    }

    /// Torrent `t<n>` (hash `h<n>`): episode `n` of season 1 of [`some_show`], under its release
    /// name.
    fn show_episode(n: u32) -> TorrentInfo {
        let path = format!("P{n}/Some.Show.S01E{n:02}.1080p.WEB.mkv");
        info(&format!("t{n}"), &format!("h{n}"), &[(path.as_str(), 1)])
    }

    /// The file names of `episodes` of [`some_show`]'s season 1, as the tree serves them in `names`.
    fn season_01(names: crate::vfs::EpisodeNames, episodes: &[u32]) -> Vec<String> {
        episodes
            .iter()
            .map(|n| match names {
                crate::vfs::EpisodeNames::Canonical => format!("Some Show (2020) - S01E{n:02}.mkv"),
                crate::vfs::EpisodeNames::Original => format!("Some.Show.S01E{n:02}.1080p.WEB.mkv"),
            })
            .collect()
    }

    /// The episode file names `app`'s tree serves in season 1.
    async fn served_season_01(app: &AppState) -> Vec<String> {
        crate::vfs::test_support::season_file_names(&*app.vfs.read().await, "Season 01")
    }

    /// An admin's save of `EPISODE_FILE_NAMES` as `names`.
    fn save_episode_names(app: &AppState, names: crate::vfs::EpisodeNames) {
        let mut config = (*app.config.get()).clone();
        config.episode_file_names = names;
        app.config.set(config);
    }

    /// A scan state that has identified episode 1 (`t1`) of [`some_show`].
    fn knows_episode_1() -> ScanState {
        state_knowing(HashMap::from([(
            "t1".to_string(),
            (show_episode(1), some_show()),
        )]))
    }

    /// An admin's save of `UPGRADE_IDLE_SECS` as `secs`. The page's minimum is not enforced here, so
    /// `0` makes every read already old enough: the idle window passing, under the same tracker.
    fn save_idle_window(app: &AppState, secs: u64) {
        let mut config = (*app.config.get()).clone();
        config.upgrade.idle_secs = secs;
        app.config.set(config);
    }

    /// Rule 21 of the settings design: a change of episode file names waits while anything in the
    /// library is being read, since renaming a file pulls it out from under its player. The player
    /// here reads a film, which the change renames nothing of: the check is library-wide, as for
    /// dedup's removals. While it reads, every tick keeps the names the tree is served in and the
    /// database keeps recording them. The tick that identifies a new episode builds it under those
    /// names too. The wait is logged once, with the naming as the setting writes it.
    #[tokio::test]
    async fn a_changed_naming_waits_while_an_episode_is_being_read() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        // Episode 2 is an engine copy (identified with no TMDB request) that the third listing
        // brings.
        store
            .put_authoritative("h2".into(), some_show())
            .await
            .unwrap();
        let film = info("t3", "h3", &[("Film.2001.1080p.BluRay.mkv", 1)]);
        let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
            inner: MockProvider {
                torrents: vec![listed("t1", "h1"), listed("t2", "h2"), listed("t3", "h3")],
                torrent_info_by_id: HashMap::from([("t2".to_string(), show_episode(2))]),
                ..Default::default()
            },
            listings: Mutex::new(VecDeque::from([
                Ok(vec![listed("t1", "h1"), listed("t3", "h3")]),
                Ok(vec![listed("t1", "h1"), listed("t3", "h3")]),
            ])),
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = knows_episode_1();
        let placed = crate::schema_v10::placed_as_v9(&film, &movie_meta(3));
        state.seen_torrents.insert("t3".into(), (film, placed));
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));

        save_episode_names(&app, Original);
        let (_, logs) = crate::test_log::capture_async(tracing::Level::INFO, async {
            for episodes in [&[1][..], &[1, 2], &[1, 2]] {
                app.read_activity.touch("h3").await;
                done(scan_tick(&app, &mut state, &mut shutdown).await);
                assert_eq!(
                    served_season_01(&app).await,
                    season_01(Canonical, episodes),
                    "the tree keeps its names while the film is read"
                );
            }
        })
        .await;
        assert_eq!(store.served_episode_names().await, Some(Canonical));
        assert_eq!(
            logs.matches("is waiting for the library to be idle")
                .count(),
            1,
            "{logs}"
        );
        assert!(
            logs.contains("a change of episode file names to original is waiting"),
            "{logs}"
        );
        assert!(!logs.contains("has been applied"), "{logs}");
    }

    /// The first tick that finds the library idle applies the change: the tree serves the episode
    /// files under the new names, and the database records that naming, so a restart pre-populates
    /// in it. The change is logged as applied once. The library becomes idle by the window the
    /// tick's configuration holds: the same read that held the change back is old enough once
    /// `UPGRADE_IDLE_SECS` is saved as 0.
    #[tokio::test]
    async fn a_changed_naming_is_applied_by_the_first_tick_that_finds_the_library_idle() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1")],
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = knows_episode_1();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        save_episode_names(&app, Original);
        app.read_activity.touch("h1").await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            served_season_01(&app).await,
            season_01(Canonical, &[1]),
            "waiting while episode 1 is read"
        );

        // The player stops, and a whole idle window passes with nothing read.
        save_idle_window(&app, 0);
        let (_, logs) = crate::test_log::capture_async(tracing::Level::INFO, async {
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            assert_eq!(served_season_01(&app).await, season_01(Original, &[1]));
            done(scan_tick(&app, &mut state, &mut shutdown).await);
        })
        .await;
        assert_eq!(served_season_01(&app).await, season_01(Original, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Original));
        assert_eq!(logs.matches("has been applied").count(), 1, "{logs}");
        assert!(
            !logs.contains("is waiting for the library to be idle"),
            "{logs}"
        );
    }

    /// A restart pre-populates the tree in the naming the previous process served, which the
    /// database records, though the configuration now holds the other. For one idle window after
    /// the start the library counts as not idle (a player that was streaming before the restart
    /// gets that long to come back), so the first ticks keep those names. The first tick once the
    /// library is idle renames the files and records the new naming.
    #[tokio::test]
    async fn a_start_serves_the_naming_last_served_until_the_library_is_idle() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        left_by_an_earlier_process(&store, "t1", show_episode(1), &some_show()).await;
        store.record_served_episode_names(Original).await.unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1")],
            ..Default::default()
        });
        let mut app = app(store.clone(), provider, None, false).await;
        assert_eq!(app.config.get().episode_file_names, Canonical);
        // A freshly started process: its tracker has the start-up grace.
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::new());

        let mut state = start_scan_state(&app).await;
        assert_eq!(served_season_01(&app).await, season_01(Original, &[1]));
        for _ in 0..2 {
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            assert_eq!(
                served_season_01(&app).await,
                season_01(Original, &[1]),
                "the start-up grace keeps the names served"
            );
        }
        assert_eq!(store.served_episode_names().await, Some(Original));

        // The grace ends with nothing read.
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Canonical));
    }

    /// A tree that holds no file has nothing to rename, so it takes the configured naming at once:
    /// a fresh install, or a library that was emptied, must not serve one naming for its first idle
    /// window and then rename everything. Here the previous process served original names, and the
    /// one identification it left lists no video file, so the tree it pre-populates holds no file.
    /// The first tick identifies a new episode and builds it under canonical names, though the
    /// start-up grace keeps the library from counting as idle.
    #[tokio::test]
    async fn a_first_tick_over_an_empty_tree_builds_in_the_configured_naming_at_once() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_infos(vec![("t9".into(), info("t9", "h9", &[]))])
            .await
            .unwrap();
        store.record_served_episode_names(Original).await.unwrap();
        store
            .put_authoritative("h1".into(), some_show())
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1")],
            torrent_info_by_id: HashMap::from([("t1".to_string(), show_episode(1))]),
            ..Default::default()
        });
        let mut app = app(store.clone(), provider, None, false).await;
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::new());
        let mut state = start_scan_state(&app).await;
        assert_eq!(
            app.vfs.read().await.root,
            DebridVfs::new().root,
            "the pre-populated tree holds no file"
        );

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Canonical));
    }

    /// A change back to the names the tree is served in, made before the library was idle, leaves
    /// nothing waiting: nothing is renamed, then or once the library is idle. A later change waits
    /// again and is logged as a new one.
    #[tokio::test]
    async fn a_change_back_while_waiting_renames_nothing() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1")],
            ..Default::default()
        });
        let mut app = app(store.clone(), provider, None, false).await;
        let mut state = knows_episode_1();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        save_episode_names(&app, Original);
        app.read_activity.touch("h1").await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            served_season_01(&app).await,
            season_01(Canonical, &[1]),
            "waiting while episode 1 is read"
        );

        save_episode_names(&app, Canonical);
        app.read_activity.touch("h1").await;
        let (_, back) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert!(
            back.contains("the change that was waiting is dropped"),
            "{back}"
        );

        app.read_activity = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let (_, idle) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Canonical));
        for logs in [&back, &idle] {
            assert!(!logs.contains("has been applied"), "{logs}");
        }

        save_episode_names(&app, Original);
        app.read_activity.touch("h1").await;
        let (_, again) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(
            again
                .matches("is waiting for the library to be idle")
                .count(),
            1,
            "{again}"
        );
    }

    /// A provider that answers as `inner`, except that asked for the files of `hang_on` it sends
    /// shutdown and never answers: a shutdown that comes while a tick identifies a new torrent.
    struct ShutsDownDuringIdentification {
        inner: MockProvider,
        hang_on: &'static str,
        shutdown: tokio::sync::watch::Sender<bool>,
    }
    impl std::fmt::Debug for ShutsDownDuringIdentification {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ShutsDownDuringIdentification")
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for ShutsDownDuringIdentification {
        fn name(&self) -> &'static str {
            "shuts-down-during-identification"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            if id == self.hang_on {
                self.shutdown.send(true).unwrap();
                std::future::pending::<()>().await;
            }
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// Every VFS build of a tick uses the one naming the tick decided on, the build that saves the
    /// tree on a shutdown during identification included. Shut down while a change waits, the tree
    /// keeps the names served, and the database still records them for the next start.
    #[tokio::test]
    async fn a_shutdown_during_identification_saves_the_tree_in_the_naming_served() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        left_by_an_earlier_process(&store, "t1", show_episode(1), &some_show()).await;
        store.record_served_episode_names(Canonical).await.unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(ShutsDownDuringIdentification {
            inner: MockProvider {
                torrents: vec![listed("t1", "h1"), listed("t2", "h2")],
                ..Default::default()
            },
            hang_on: "t2",
            shutdown: tx,
        });
        let app = app(store.clone(), provider, None, false).await;
        save_episode_names(&app, Original);
        let mut state = start_scan_state(&app).await;
        app.read_activity.touch("h1").await;

        let end = tokio::time::timeout(
            Duration::from_secs(5),
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await
        .expect("the tick ends on shutdown");
        assert!(matches!(end, TickEnd::Shutdown));
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Canonical));
    }

    /// A provider that answers as `inner` and, the next time it is listed, records a read of a
    /// hash on a tracker (`read`): a player that starts while a scan tick lists the account, after
    /// the tick has started and before it builds the tree.
    struct ReadsDuringListing {
        inner: MockProvider,
        read: Mutex<Option<(Arc<crate::read_activity::ReadActivity>, &'static str)>>,
    }
    impl std::fmt::Debug for ReadsDuringListing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ReadsDuringListing")
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for ReadsDuringListing {
        fn name(&self) -> &'static str {
            "reads-during-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            let read = self.read.lock().unwrap().take();
            if let Some((activity, hash)) = read {
                activity.touch(hash).await;
            }
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// The tick checks for an idle library right before its first build, the one that would
    /// rename, not when it starts: the listing, `observe`, the sweeps and the identifications come
    /// in between. A player that starts while the tick lists the account keeps the names served
    /// for that tick.
    #[tokio::test]
    async fn a_read_that_begins_while_a_tick_lists_the_account_keeps_the_old_names() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider = Arc::new(ReadsDuringListing {
            inner: MockProvider {
                torrents: vec![listed("t1", "h1")],
                ..Default::default()
            },
            read: Mutex::new(None),
        });
        let app = app(store.clone(), provider.clone(), None, false).await;
        let mut state = knows_episode_1();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        save_episode_names(&app, Original);
        assert!(
            app.read_activity
                .all_idle(Duration::from_secs(app.config.get().upgrade.idle_secs))
                .await,
            "the library is idle when the next tick starts"
        );

        *provider.read.lock().unwrap() = Some((app.read_activity.clone(), "h1"));
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(
            provider.read.lock().unwrap().is_none(),
            "the read began while the tick listed the account"
        );
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Canonical));
    }

    /// A tick that ends before any build decides no naming and logs nothing about it: here its
    /// listing fails while a change waits and a player reads. The next tick, which builds, logs the
    /// wait once.
    #[tokio::test]
    async fn a_tick_that_ends_before_any_build_decides_no_naming() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
            inner: MockProvider {
                torrents: vec![listed("t1", "h1")],
                ..Default::default()
            },
            listings: Mutex::new(VecDeque::from([Ok(vec![listed("t1", "h1")]), Err(())])),
        });
        let app = app(Store::in_memory(), provider, None, false).await;
        let mut state = knows_episode_1();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        save_episode_names(&app, Original);
        app.read_activity.touch("h1").await;

        let (end, failed) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert!(matches!(end, TickEnd::Skipped));
        assert!(!failed.contains("episode file names"), "{failed}");

        let (end, built) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        done(end);
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(
            built
                .matches("is waiting for the library to be idle")
                .count(),
            1,
            "{built}"
        );
    }

    /// A provider that answers as `inner` and, when it is asked for the files of `on`, records a
    /// read of a hash on a tracker (`read`): a player that starts while a scan tick identifies.
    struct ReadsDuringIdentification {
        inner: MockProvider,
        on: &'static str,
        read: Mutex<Option<(Arc<crate::read_activity::ReadActivity>, &'static str)>>,
    }
    impl std::fmt::Debug for ReadsDuringIdentification {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ReadsDuringIdentification")
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for ReadsDuringIdentification {
        fn name(&self) -> &'static str {
            "reads-during-identification"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            if id == self.on {
                let read = self.read.lock().unwrap().take();
                if let Some((activity, hash)) = read {
                    activity.touch(hash).await;
                }
            }
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// Eleven new films, `t10` to `t20` (hashes `h10` to `h20`), each an engine copy whose
    /// identification is stored, so the tick identifies them with no TMDB request: the listing of
    /// `t1` and the films, and each film's files.
    async fn eleven_new_films(store: &Store) -> (Vec<Torrent>, HashMap<String, TorrentInfo>) {
        let mut listing = vec![listed("t1", "h1")];
        let mut files = HashMap::new();
        for n in 10..=20u64 {
            let (id, hash) = (format!("t{n}"), format!("h{n}"));
            store
                .put_authoritative(hash.clone(), movie_meta(n))
                .await
                .unwrap();
            listing.push(listed(&id, &hash));
            let file = format!("Film.{n}.2001.1080p.BluRay.mkv");
            files.insert(id.clone(), info(&id, &hash, &[(file.as_str(), 1)]));
        }
        (listing, files)
    }

    /// Carried from Task 5's review: a build that fails decides nothing, so the next build of the
    /// same tick checks for an idle library again. Here the tick's first build, after its first ten
    /// identifications, finds the library idle and would apply a change of episode file names, but
    /// fails; a player then starts reading episode 1, and the tick's last build keeps the names
    /// served.
    #[tokio::test]
    async fn a_build_that_fails_leaves_the_next_build_of_the_tick_to_check_for_an_idle_library() {
        use crate::vfs::EpisodeNames::{Canonical, Original};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (listing, files) = eleven_new_films(&store).await;
        let provider = Arc::new(ReadsDuringIdentification {
            inner: MockProvider {
                torrents: listing,
                torrent_info_by_id: files,
                ..Default::default()
            },
            on: "t20",
            read: Mutex::new(None),
        });
        let app = app(store.clone(), provider.clone(), None, false).await;
        let mut state = knows_episode_1();
        // The tree is served in canonical names, and the change waits for no one yet.
        let built = update_vfs(
            &app.vfs,
            &super::test_support::shown_as_identified(vec![(show_episode(1), some_show())]),
            &app.repair_manager,
            None,
            &store,
            Canonical,
            &Default::default(),
        )
        .await;
        assert!(built.is_some());
        state.served_names = Some(Canonical);
        save_episode_names(&app, Original);
        *provider.read.lock().unwrap() = Some((app.read_activity.clone(), "h1"));
        state.failing_builds = 1;

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(
            provider.read.lock().unwrap().is_none(),
            "the read began during the identifications"
        );
        assert_eq!(state.failing_builds, 0, "the first build failed");
        assert_eq!(served_season_01(&app).await, season_01(Canonical, &[1]));
        assert_eq!(store.served_episode_names().await, Some(Canonical));
    }

    /// A provider that answers as `inner` and, when it is asked for the files of `on`, notes how far
    /// the first read has got (`seen`).
    struct NotesProgress {
        inner: MockProvider,
        on: &'static str,
        scan: Mutex<Option<Arc<crate::app_state::FirstScan>>>,
        seen: Mutex<Option<(usize, usize, bool)>>,
    }
    impl std::fmt::Debug for NotesProgress {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("NotesProgress")
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for NotesProgress {
        fn name(&self) -> &'static str {
            "notes-progress"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            if id == self.on {
                let scan = self.scan.lock().unwrap().clone();
                if let Some(scan) = scan {
                    let (checked, total) = scan.progress();
                    *self.seen.lock().unwrap() = Some((checked, total, scan.is_done()));
                }
            }
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// Rule 25 and decision 4 of Task 10: the first tick that lists the account, tries to identify
    /// everything the listing holds and runs the account mirror finishes the first read. While it
    /// identifies, `checked` counts the torrents checked so far, the ones already identified first,
    /// against the listing's total; at the end every one counts, and the mirror has run.
    #[tokio::test]
    async fn the_first_read_is_done_once_a_tick_has_listed_identified_and_mirrored() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (listing, files) = eleven_new_films(&store).await;
        let provider = Arc::new(NotesProgress {
            inner: MockProvider {
                torrents: listing,
                torrent_info_by_id: files,
                ..Default::default()
            },
            on: "t12",
            scan: Mutex::new(None),
            seen: Mutex::new(None),
        });
        let app =
            super::test_support::app_before_setup(store.clone(), provider.clone(), None, false)
                .await;
        *provider.scan.lock().unwrap() = Some(app.first_scan.clone());
        let mut state = knows_episode_1();
        assert!(!app.first_scan.is_done());
        assert_eq!(app.first_scan.progress(), (0, 0));

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            *provider.seen.lock().unwrap(),
            Some((3, 12, false)),
            "episode 1 was identified before the tick, and t10 and t11 by it"
        );
        assert!(app.first_scan.is_done());
        assert_eq!(app.first_scan.progress(), (12, 12));
        assert!(!app.first_scan.has_failed());
        assert!(
            store.get_owned("h20".into()).await.is_some(),
            "the account mirror ran"
        );
    }

    /// An empty account finishes the first read on the first tick.
    #[tokio::test]
    async fn an_empty_account_finishes_the_first_read_on_the_first_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app =
            super::test_support::app_before_setup(Store::in_memory(), provider, None, false).await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(app.first_scan.is_done());
        assert_eq!(app.first_scan.progress(), (0, 0));
    }

    /// A listing that fails finishes nothing and marks the read failed, and the next listing that
    /// works clears the mark; a suspect wholesale-empty listing finishes nothing either.
    #[tokio::test]
    async fn a_failed_or_suspect_listing_does_not_finish_the_first_read() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
            inner: MockProvider {
                torrents: vec![listed("t1", "h1")],
                ..Default::default()
            },
            listings: Mutex::new(VecDeque::from([Err(()), Ok(Vec::new())])),
        });
        let app =
            super::test_support::app_before_setup(Store::in_memory(), provider, None, false).await;
        let mut state = knows_episode_1();

        let end = scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(matches!(end, TickEnd::Skipped));
        assert!(app.first_scan.has_failed());
        assert!(!app.first_scan.is_done());

        // Episode 1 is known, so an empty listing is suspect: it works, but finishes nothing.
        let end = scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(matches!(end, TickEnd::Skipped));
        assert!(!app.first_scan.has_failed(), "the listing worked");
        assert!(!app.first_scan.is_done());

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(app.first_scan.is_done());
        assert_eq!(app.first_scan.progress(), (1, 1));
    }

    /// The tick that applies a change of episode file names tells Jellyfin once, with the season
    /// folder whose files it renamed. The notification goes out from a task of its own after
    /// `jellyfin_client::NOTIFICATION_DELAY`, which the paused clock runs through. Every wait is
    /// bounded by the paused clock: the test waits for the request itself
    /// (`Loopback::requests_reach`), under a bound far longer than the client's own timeout, so a
    /// request in flight fails on that timeout first.
    #[tokio::test(start_paused = true)]
    async fn the_tick_that_applies_a_changed_naming_tells_jellyfin_once_with_the_renamed_folder() {
        use crate::vfs::EpisodeNames::Original;
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1")],
            ..Default::default()
        });
        let app = app(Store::in_memory(), provider, None, false).await;
        let mut state = knows_episode_1();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        save_episode_names(&app, Original);
        app.read_activity.touch("h1").await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let jellyfin =
            crate::test_loopback::serve(Vec::new(), Some(crate::test_loopback::Step::status(200)))
                .await;
        let client = crate::jellyfin_client::JellyfinClient::new(
            jellyfin.base.clone(),
            "key".into(),
            "/media".into(),
        )
        .unwrap();
        app.connections.jellyfin.set(Some(Arc::new(client)));
        save_idle_window(&app, 0);
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(served_season_01(&app).await, season_01(Original, &[1]));

        tokio::time::timeout(Duration::from_secs(600), jellyfin.requests_reach(1))
            .await
            .expect("Jellyfin was never told");
        // Long enough for any retry or a second notification: none comes.
        tokio::time::sleep(Duration::from_secs(120)).await;
        let sent = jellyfin.requests.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        let body: serde_json::Value =
            serde_json::from_str(sent[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"Updates": [{
                "Path": "/media/Shows/Some Show [tmdbid-5]/Season 01",
                "UpdateType": "Modified",
            }]})
        );
    }

    /// A wholesale-empty listing while torrents are known is trusted only once it has been seen
    /// three times in a row AND stayed empty for `MIN_EMPTY_DURATION`; until then the library is
    /// left as it was.
    #[tokio::test]
    async fn a_wholesale_empty_listing_is_trusted_only_after_three_in_a_row_and_ten_minutes() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let known = || {
            let i = info("t1", "h1", &[("Film.2001.mkv", 1)]);
            HashMap::from([("t1".to_string(), (i, movie_meta(1)))])
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app(Store::in_memory(), provider, None, false).await;

        // Three in a row within ten minutes: still suspect.
        let mut state = state_knowing(known());
        for _ in 0..3 {
            let end = scan_tick(&app, &mut state, &mut shutdown).await;
            assert!(matches!(end, TickEnd::Skipped));
            assert_eq!(
                state.seen_torrents.len(),
                1,
                "the library is left as it was"
            );
        }
        // Empty for ten minutes since the first of them: trusted.
        state.first_empty_at = tokio::time::Instant::now().checked_sub(MIN_EMPTY_DURATION);
        assert!(done(scan_tick(&app, &mut state, &mut shutdown).await).is_empty());
        assert!(
            state.seen_torrents.is_empty(),
            "the empty account is accepted"
        );

        // Ten minutes but only two in a row: still suspect; the third is trusted.
        let mut state = state_knowing(known());
        let end = scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(matches!(end, TickEnd::Skipped));
        state.first_empty_at = tokio::time::Instant::now().checked_sub(MIN_EMPTY_DURATION);
        let end = scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(matches!(end, TickEnd::Skipped));
        assert_eq!(state.seen_torrents.len(), 1);
        assert!(done(scan_tick(&app, &mut state, &mut shutdown).await).is_empty());
        assert!(state.seen_torrents.is_empty());
    }

    /// `listing_is_suspect` in each state the scan leaves an account in: a new account, whose empty
    /// listing is trusted at once; a known account, whose listings the scan holds, where an empty
    /// listing is suspect; and an account the scan has accepted as empty, whose listings it has
    /// dropped, where an empty listing is trusted again although the torrent's record stays.
    #[tokio::test]
    async fn an_empty_listing_is_suspect_only_while_the_scan_holds_the_account_s_listings() {
        use crate::torrents::fixtures::{fetched, film, film_file};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        assert!(!listing_is_suspect(&store, &[]).await, "a new account");

        let t1 = info("t1", "h1", &[("Film.2001.mkv", 1)]);
        store
            .put_infos(vec![("t1".into(), t1.clone())])
            .await
            .unwrap();
        let film_1 = film(1, "Film 1", "2001");
        store
            .put_torrent(
                "h1".into(),
                fetched(
                    &film_1,
                    vec![film_1.clone()],
                    vec![film_file("Film.2001.mkv", 1, 1)],
                ),
            )
            .await
            .unwrap();
        assert!(listing_is_suspect(&store, &[]).await, "a known account");
        assert!(!listing_is_suspect(&store, &[listed("t1", "h1")]).await);

        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app(store.clone(), provider, None, false).await;
        let mut state = state_knowing(HashMap::from([("t1".to_string(), (t1, movie_meta(1)))]));
        for _ in 0..3 {
            let end = scan_tick(&app, &mut state, &mut shutdown).await;
            assert!(matches!(end, TickEnd::Skipped));
            assert!(listing_is_suspect(&store, &[]).await, "the scan holds t1");
        }
        state.first_empty_at = tokio::time::Instant::now().checked_sub(MIN_EMPTY_DURATION);
        assert!(done(scan_tick(&app, &mut state, &mut shutdown).await).is_empty());
        assert!(
            store.get_torrent("h1".into()).await.is_some(),
            "the record stays"
        );
        assert!(
            !listing_is_suspect(&store, &[]).await,
            "an account accepted as empty"
        );
    }

    /// Rule 2: a scan tick notes its listing before `observe`, so an unfinished torrent with no
    /// seeders and a speed of 0 is stuck from that listing, and the time is stored for a restart.
    #[tokio::test]
    async fn a_scan_notes_an_unfinished_torrent_and_stores_its_time() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let stuck = Torrent {
            id: "tstuck".into(),
            hash: "HSTUCK".into(),
            status: "downloading".into(),
            progress: 40.0,
            seeders: Some(0),
            speed: Some(0),
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1"), stuck],
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = ScanState::new(HashMap::new());

        let before = crate::now_unix_secs();
        scan_tick(&app, &mut state, &mut shutdown).await;
        let after = crate::now_unix_secs();

        let unfinished = app.engine.unfinished();
        let since = unfinished
            .stuck_since("hstuck")
            .expect("stuck from this listing");
        assert!((before..=after).contains(&since), "{since}");
        assert!(!unfinished.is_unfinished("h1"), "a complete torrent");
        assert_eq!(
            store.all_stuck_since(),
            HashMap::from([(
                "hstuck".to_string(),
                crate::unfinished::StuckSince {
                    since,
                    progress: 40.0,
                    torrent_id: "tstuck".into(),
                }
            )])
        );
    }

    /// A suspect wholesale-empty listing is not noted: the stuck times stay, in the engine and in
    /// the database, while the scan holds the account's listings. Once the scan has accepted the
    /// account as empty, the next empty listing forgets them.
    #[tokio::test]
    async fn a_suspect_empty_listing_keeps_what_the_scan_remembered() {
        use crate::unfinished::StuckSince;
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let t1 = info("t1", "h1", &[("Film.2001.mkv", 1)]);
        store
            .put_infos(vec![("t1".into(), t1.clone())])
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = app(store.clone(), provider, None, false).await;
        let unfinished = app.engine.unfinished();
        let stuck = Torrent {
            id: "tstuck".into(),
            hash: "hstuck".into(),
            status: "downloading".into(),
            progress: 40.0,
            ..Default::default()
        };
        let changes = unfinished.note_listing(&[stuck], 1000);
        store.apply_stuck_changes(changes).await.unwrap();
        let remembered = HashMap::from([(
            "hstuck".to_string(),
            StuckSince {
                since: 1000,
                progress: 40.0,
                torrent_id: "tstuck".into(),
            },
        )]);

        let mut state = state_knowing(HashMap::from([("t1".to_string(), (t1, movie_meta(1)))]));
        for _ in 0..3 {
            let end = scan_tick(&app, &mut state, &mut shutdown).await;
            assert!(matches!(end, TickEnd::Skipped));
            assert_eq!(unfinished.stuck_since("hstuck"), Some(1000));
            assert_eq!(store.all_stuck_since(), remembered);
        }

        state.first_empty_at = tokio::time::Instant::now().checked_sub(MIN_EMPTY_DURATION);
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(!listing_is_suspect(&store, &[]).await, "accepted as empty");
        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(unfinished.stuck_since("hstuck"), None);
        assert!(store.all_stuck_since().is_empty());
    }

    /// A provider that answers as `inner` and, at each delete, records since when the engine's
    /// `Unfinished` (once set) holds `hdead` stuck.
    #[derive(Debug)]
    struct NotesStuckTimeAtDelete {
        inner: MockProvider,
        unfinished: Mutex<Option<Arc<crate::unfinished::Unfinished>>>,
        at_delete: Mutex<Vec<Option<u64>>>,
    }
    #[async_trait::async_trait]
    impl DebridProvider for NotesStuckTimeAtDelete {
        fn name(&self) -> &'static str {
            "notes-stuck-time-at-delete"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            let since = self
                .unfinished
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|u| u.stuck_since("hdead"));
            self.at_delete.lock().unwrap().push(since);
            self.inner.delete_torrent(id).await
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

    /// The tick notes its listing before `observe` runs: when `observe` deletes a dead copy, the
    /// engine already holds the copy's torrent as stuck from this tick's listing.
    #[tokio::test]
    async fn a_scan_notes_its_listing_before_observe_runs() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_owned("hdead".into(), movie_record(1, OwnedStatus::Verified, 1080))
            .await
            .unwrap();
        let dead = Torrent {
            id: "tdead".into(),
            hash: "hdead".into(),
            status: "dead".into(),
            ..Default::default()
        };
        let provider = Arc::new(NotesStuckTimeAtDelete {
            inner: MockProvider {
                torrents: vec![listed("t1", "h1"), dead],
                ..Default::default()
            },
            unfinished: Mutex::new(None),
            at_delete: Mutex::new(Vec::new()),
        });
        let as_provider: Arc<dyn DebridProvider> = provider.clone();
        let app = app(store.clone(), as_provider, None, false).await;
        *provider.unfinished.lock().unwrap() = Some(app.engine.unfinished().clone());
        let mut state = ScanState::new(HashMap::new());

        let before = crate::now_unix_secs();
        scan_tick(&app, &mut state, &mut shutdown).await;
        let after = crate::now_unix_secs();

        let at_delete = provider.at_delete.lock().unwrap().clone();
        assert_eq!(at_delete.len(), 1, "observe deleted the dead copy");
        let since = at_delete[0].expect("the listing was noted before observe deleted the copy");
        assert!((before..=after).contains(&since), "{since}");
    }

    /// A write of the stuck times that fails lets the tick go on to its end, and its changes are
    /// written again, ahead of the next tick's and in order, so the table ends as two successful
    /// writes would leave it: a run that ended stays removed, and a run that ended and started
    /// again holds its new start.
    #[tokio::test]
    async fn a_failed_write_of_the_stuck_times_lets_the_tick_go_on_and_is_made_at_the_next_tick() {
        use crate::unfinished::{StuckChange, StuckSince};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let at = |since, progress, id: &str| StuckSince {
            since,
            progress,
            torrent_id: id.into(),
        };
        let fallen_silent = |progress| Torrent {
            id: "ta".into(),
            hash: "ha".into(),
            status: "downloading".into(),
            progress,
            seeders: Some(0),
            speed: Some(0),
            ..Default::default()
        };
        let moving = Torrent {
            seeders: Some(2),
            speed: Some(900),
            ..fallen_silent(40.0)
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
            inner: MockProvider::default(),
            listings: Mutex::new(VecDeque::from([
                // "ha" moves and "hb" has left: both runs end.
                Ok(vec![listed("t1", "h1"), moving]),
                // "ha" is stuck again.
                Ok(vec![listed("t1", "h1"), fallen_silent(40.0)]),
            ])),
        });
        let app = app(store.clone(), provider, None, false).await;
        let unfinished = app.engine.unfinished();
        let stored = HashMap::from([
            ("ha".to_string(), at(1000, 40.0, "ta")),
            ("hb".to_string(), at(1000, 10.0, "tb")),
        ]);
        unfinished.restore(stored.clone());
        store
            .apply_stuck_changes(
                stored
                    .iter()
                    .map(|(h, s)| StuckChange::Put(h.clone(), s.clone()))
                    .collect(),
            )
            .await
            .unwrap();
        let mut state = ScanState::new(HashMap::new());

        store.fail_stuck_writes(1);
        let end = scan_tick(&app, &mut state, &mut shutdown).await;
        assert!(matches!(end, TickEnd::Done(_)), "the tick went on");
        assert!(app.first_scan.is_done(), "to its end");
        assert_eq!(store.all_stuck_since(), stored, "nothing was written");
        assert_eq!(unfinished.stuck_since("ha"), None);

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let since = unfinished.stuck_since("ha").expect("stuck again");
        assert!(since > 1000, "{since}");
        assert_eq!(
            store.all_stuck_since(),
            HashMap::from([("ha".to_string(), at(since, 40.0, "ta"))])
        );
    }

    /// TorBox can report a finished torrent with no files (a lapsed entry, a transient
    /// `files: null`), and the scan loop kept the file list it first saw for as long as the id
    /// stayed listed: the torrent never reached the VFS or the account mirror, even once its files
    /// were back. Such an identification is fetched again once it is due, and a fresh list with a
    /// video file replaces the cached one, the torrent being identified again from it. A file-less
    /// torrent is neither shown nor mirrored. While TMDB can't be asked, a refreshed torrent waits,
    /// still file-less, and is tried again `TMDB_RETRY_AFTER` later: keeping its torrent-name
    /// identification with the fresh files would keep that guess for good. A cached list that holds
    /// a file is never refreshed, so a fetch that lists none can't empty it.
    #[tokio::test]
    async fn a_cached_identification_with_no_files_is_refreshed_once_its_files_are_back() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let full = info("t1", "h1", &[("Film.2001.1080p.BluRay.mkv", 2_000_000_000)]);
        let kept = info("t2", "h2", &[("Other.2002.720p.WEB.mkv", 1_000_000_000)]);
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1"), listed("t2", "h2")],
            torrent_info_by_id: HashMap::from([
                ("t1".to_string(), full.clone()),
                ("t2".to_string(), info("t2", "h2", &[])),
            ]),
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        store
            .put_infos(vec![("t1".into(), info("t1", "h1", &[]))])
            .await
            .unwrap();
        let seen = HashMap::from([
            ("t1".to_string(), (info("t1", "h1", &[]), movie_meta(1))),
            ("t2".to_string(), (kept.clone(), movie_meta(2))),
        ]);
        let mut state = state_knowing(seen);

        let first = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(first[0].info.files.is_empty(), "not due yet");
        assert!(
            store.get_owned("h1".into()).await.is_none(),
            "no video file: not mirrored"
        );
        let due = state.info_refresh["t1"];
        assert!(
            due <= tokio::time::Instant::now() + FIRST_INFO_REFRESH_AFTER,
            "a newly noticed torrent is fetched again within minutes"
        );

        // Due while TMDB can't be asked (the offline TMDB fails every search): nothing changes, and
        // the torrent is tried again once TMDB may answer.
        *state.info_refresh.get_mut("t1").unwrap() = tokio::time::Instant::now();
        let before = tokio::time::Instant::now();
        let waiting = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(
            waiting[0].info.files.is_empty(),
            "still file-less this tick"
        );
        assert!(state.seen_torrents["t1"].0.files.is_empty());
        assert!(
            store.get_info("t1".into()).await.unwrap().files.is_empty(),
            "the cached entry is left as it was"
        );
        assert!(store.get_owned("h1".into()).await.is_none(), "not mirrored");
        assert!(
            state.info_refresh["t1"] >= before + TMDB_RETRY_AFTER,
            "tried again once TMDB may answer"
        );

        // Due again with an identification that needs no TMDB (an engine copy): the fresh list
        // replaces the cached one, and the torrent is mirrored with its quality.
        store
            .put_authoritative("h1".into(), movie_meta(1))
            .await
            .unwrap();
        *state.info_refresh.get_mut("t1").unwrap() = tokio::time::Instant::now();
        let second = done(scan_tick(&app, &mut state, &mut shutdown).await);
        let paths = |i: &TorrentInfo| i.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&second[0].info), paths(&full));
        assert_eq!(shown_as(&second[0]), movie_meta(1));
        assert_eq!(
            paths(&second[1].info),
            paths(&kept),
            "a cached list with files is kept"
        );
        assert_eq!(paths(&state.seen_torrents["t1"].0), paths(&full));
        assert_eq!(
            paths(&store.get_info("t1".into()).await.unwrap()),
            paths(&full),
            "persisted"
        );
        assert_eq!(
            store
                .get_owned("h1".into())
                .await
                .unwrap()
                .quality
                .map(|q| q.resolution),
            Some(1080)
        );
        assert!(
            !state.info_refresh.contains_key("t1"),
            "a refreshed torrent is no longer watched"
        );
    }

    /// One TMDB circuit breaker covers a tick's file-less refreshes and its identification batch: a
    /// refresh whose TMDB search fails stops the new torrents of the same tick from asking TMDB
    /// (each is shown under its fallback and retried later), so an outage costs one TMDB retry
    /// budget per tick, not two.
    #[tokio::test]
    async fn a_failed_refresh_trips_the_identification_breaker_of_the_same_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1"), listed("t3", "h3")],
            torrent_info_by_id: HashMap::from([
                (
                    "t1".to_string(),
                    info("t1", "h1", &[("Film.2001.1080p.BluRay.mkv", 2_000_000_000)]),
                ),
                (
                    "t3".to_string(),
                    info("t3", "h3", &[("Other.Thing.2002.1080p.mkv", 2_000_000_000)]),
                ),
            ]),
            ..Default::default()
        });
        let mut app = app(store.clone(), provider, None, false).await;
        // A TMDB that fails every request (404), recording each.
        let tmdb = crate::test_loopback::routes::spawn(Vec::new()).await;
        app.tmdb_client =
            Arc::new(TmdbClient::with_base_url("k".into(), tmdb.base_url.clone()).unwrap());
        let seen = HashMap::from([("t1".to_string(), (info("t1", "h1", &[]), movie_meta(1)))]);
        let mut state = state_knowing(seen);
        state
            .info_refresh
            .insert("t1".into(), tokio::time::Instant::now());

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let requests = tmdb.requests();
        assert!(
            requests.iter().any(|r| r.contains("query=Film")),
            "the refresh asked TMDB: {requests:?}"
        );
        assert!(
            !requests.iter().any(|r| r.contains("Other")),
            "the new torrent never asks TMDB once the refresh found it down: {requests:?}"
        );
        assert!(
            state.tmdb_retry.contains_key("t3"),
            "the new torrent is shown under its fallback and retried later"
        );
        assert!(state.seen_torrents["t1"].0.files.is_empty());
    }

    /// A torrent first identified with no files was identified by its torrent name alone, as a film
    /// (no episode codes to see). Once its files are back it is identified again from them, so a
    /// show pack moves to the series; an engine copy keeps its authoritative identification.
    #[tokio::test]
    async fn a_refreshed_torrent_is_identified_again_from_its_files() {
        use crate::test_loopback::routes::{spawn, Reply};
        let server = spawn(vec![
            (
                "/search/tv?api_key=k&query=Some+Show",
                Reply::json(
                    r#"{"results":[{"id":11,"title":"Some Show","release_date":"2019-04-06",
                        "popularity":30.0,"vote_count":900,"vote_average":8.5}]}"#,
                ),
            ),
            (
                "/search/movie?api_key=k&query=Some+Show",
                Reply::json(
                    r#"{"results":[{"id":22,"title":"Some Show","release_date":"2020-10-16",
                        "popularity":30.0,"vote_count":900,"vote_average":8.5}]}"#,
                ),
            ),
        ])
        .await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let pack = info(
            "t1",
            "h1",
            &[
                ("Some.Show.S01E01.1080p.mkv", 1_000_000_000),
                ("Some.Show.S01E02.1080p.mkv", 1_000_000_000),
            ],
        );
        let film = MediaMetadata {
            title: "Some Show".into(),
            year: Some("2020".into()),
            media_type: MediaType::Movie,
            external_id: Some("tmdb:22".into()),
        };
        for authoritative in [false, true] {
            let store = Store::in_memory();
            if authoritative {
                store
                    .put_authoritative("h1".into(), film.clone())
                    .await
                    .unwrap();
            }
            let provider = MockProvider {
                torrent_info_by_id: HashMap::from([("t1".to_string(), pack.clone())]),
                ..Default::default()
            };
            let mut state = ScanState::new(HashMap::new());
            state
                .info_refresh
                .insert("t1".into(), tokio::time::Instant::now());
            let mut data = vec![ShownTorrent {
                info: info("t1", "h1", &[]),
                placed: nothing_placed(),
                fallback: film.clone(),
            }];
            let prefs = crate::config::AcquisitionConfig::default().prefs;
            let down = std::sync::atomic::AtomicBool::new(false);
            let removed_lately = std::collections::HashSet::new();
            let placer = Placer {
                store: &store,
                tmdb: &tmdb,
                prefs: &prefs,
                tmdb_down: &down,
                removed_lately: &removed_lately,
                corrections: &Default::default(),
            };
            refresh_fileless_infos(
                &provider,
                &placer,
                &mut state,
                &mut data,
                vec![(0, "t1".into())],
            )
            .await;
            assert_eq!(data[0].info.files.len(), 2, "the fresh file list");
            let shown = shown_as(&data[0]);
            if authoritative {
                assert_eq!(shown, film, "an engine copy keeps its identification");
                assert_eq!(
                    store.get_torrent("h1".into()).await.unwrap().placed(),
                    Some(data[0].placed.clone()),
                    "its record holds the placements"
                );
            } else {
                assert_eq!(shown.media_type, MediaType::Show);
                assert_eq!(shown.external_id.as_deref(), Some("tmdb:11"));
                assert_eq!(
                    state.seen_torrents["t1"].1, data[0].placed,
                    "remembered for the account mirror to record"
                );
            }
            assert_eq!(
                store.get_info("t1".into()).await.unwrap().files.len(),
                2,
                "persisted"
            );
        }
    }

    /// Rule 15 under the tick's TMDB circuit breaker: once a placing of the tick has found TMDB
    /// unreachable, a torrent whose placing would search is neither placed nor recorded, and TMDB
    /// is not asked again. One whose placing needs no search is placed and recorded: a record whose
    /// every listed file is known, a fetched torrent whose checked file takes the fetched title
    /// (rule 13), and a set whose only new file is too small to be a film, placed on nothing
    /// without a search (ruling 17).
    #[tokio::test]
    async fn with_tmdb_down_only_a_placing_that_needs_no_search_is_placed() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        use crate::torrents::{FileRecord, Placement};
        // Every TMDB request fails (an unrouted path is a 404, answered at once).
        let server = crate::test_loopback::routes::spawn(Vec::new()).await;
        let tmdb = TmdbClient::with_base_url("k".into(), server.base_url.clone()).unwrap();
        let store = Store::in_memory();
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let down = std::sync::atomic::AtomicBool::new(true);
        let removed_lately = std::collections::HashSet::new();
        let placer = Placer {
            store: &store,
            tmdb: &tmdb,
            prefs: &prefs,
            tmdb_down: &down,
            removed_lately: &removed_lately,
            corrections: &Default::default(),
        };

        // Added directly, its files unread: placing them searches.
        store
            .put_owned("hneed".into(), movie_record(3, OwnedStatus::Verified, 1080))
            .await
            .unwrap();
        let need = info("tneed", "hneed", &[("Film.Three.2001.1080p.mkv", 2 * GB)]);
        // Fetched for film 4, its files unread: the checked file is the film's copy unasked.
        let mut fetched = movie_record(4, OwnedStatus::Pending, 1080);
        fetched.origin = Origin::Fetched;
        store.put_owned("hfetched".into(), fetched).await.unwrap();
        let fetched_info = info(
            "tfetched",
            "hfetched",
            &[("Film.Four.2001.1080p.mkv", 2 * GB)],
        );
        // A set whose two films are placed, listed with only those files, and again with a small
        // making-of too.
        let (skyfall, quantum, making_of) = (
            "Bond.Collection/Skyfall (2012).mkv",
            "Bond.Collection/Quantum of Solace (2008).mkv",
            "Bond.Collection/Making Of.mkv",
        );
        let set = added_directly(
            vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
            ],
            vec![
                film_file(skyfall, 9 * GB, 37724),
                film_file(quantum, 8 * GB, 10764),
            ],
        );
        store
            .put_torrent("hknown".into(), set.clone())
            .await
            .unwrap();
        store
            .put_torrent("hextra".into(), set.clone())
            .await
            .unwrap();
        let known_info = named(
            "tknown",
            "hknown",
            "Bond.Collection",
            &[(skyfall, 9 * GB), (quantum, 8 * GB)],
        );
        let extra_info = named(
            "textra",
            "hextra",
            "Bond.Collection",
            &[
                (skyfall, 9 * GB),
                (quantum, 8 * GB),
                (making_of, 300_000_000),
            ],
        );
        let record = |hash: &'static str| store.get_torrent(hash.into());

        let rec = record("hneed").await.unwrap();
        assert_eq!(
            place_listed(&placer, &need, Some(&rec), None).await,
            Err(Unplaced::TmdbUnavailable)
        );
        assert!(
            !record("hneed").await.unwrap().files_read(),
            "nothing is written for a torrent TMDB could not be asked about"
        );

        let rec = record("hfetched").await.unwrap();
        let placed = place_listed(&placer, &fetched_info, Some(&rec), None)
            .await
            .expect("a fetched torrent's checked file needs no search");
        assert_eq!(
            placed
                .files
                .iter()
                .map(|f| &f.placement)
                .collect::<Vec<_>>(),
            [&Placement::Film { tmdb_id: 4 }]
        );
        let recorded = record("hfetched").await.unwrap().placed().expect("read");
        assert_eq!(
            recorded
                .files
                .iter()
                .map(|f| (&f.path, &f.placement))
                .collect::<Vec<_>>(),
            placed
                .files
                .iter()
                .map(|f| (&f.path, &f.placement))
                .collect::<Vec<_>>(),
            "its record holds the placements"
        );

        let rec = record("hknown").await.unwrap();
        assert_eq!(
            place_listed(&placer, &known_info, Some(&rec), None)
                .await
                .ok(),
            set.placed(),
            "every listed file is known"
        );
        assert_eq!(record("hknown").await, Some(set.clone()));

        let rec = record("hextra").await.unwrap();
        let placed = place_listed(&placer, &extra_info, Some(&rec), None)
            .await
            .expect("a making-of too small to be a film is placed on nothing unasked");
        assert_eq!(
            placed.files.last(),
            Some(&FileRecord {
                path: making_of.into(),
                bytes: 300_000_000,
                placement: Placement::Nothing { beside: None },
                quality: None,
            })
        );
        assert_eq!(record("hextra").await.unwrap().placed(), Some(placed));

        assert!(server.requests().is_empty(), "TMDB was not asked");
    }

    /// The refresh schedule: a torrent first noticed is asked about after
    /// `FIRST_INFO_REFRESH_AFTER`; at most `MAX_INFO_REFRESHES_PER_TICK` due ones are fetched a tick
    /// (the rest wait, still due, for the next); and a fetch that fails or still lists no video file
    /// keeps the cached (empty) list, out of the VFS, and is asked again `INFO_REFRESH_AFTER` later.
    #[tokio::test]
    async fn the_fileless_refresh_is_capped_and_backs_off() {
        let store = Store::in_memory();
        let tmdb = TmdbClient::offline().await;
        let n = MAX_INFO_REFRESHES_PER_TICK + 2;
        let ids: Vec<String> = (0..n).map(|i| format!("t{i}")).collect();
        let provider = MockProvider {
            // Every lookup still lists no files, bar `t0`'s, which fails.
            torrent_info_by_id: ids[1..]
                .iter()
                .map(|id| (id.clone(), info(id, id, &[])))
                .collect(),
            fail_info_ids: std::collections::HashSet::from(["t0".to_string()]),
            ..Default::default()
        };
        let fileless = || ids.iter().cloned().enumerate().collect::<Vec<_>>();
        let mut data: Vec<_> = ids
            .iter()
            .map(|id| ShownTorrent {
                info: info(id, id, &[]),
                placed: nothing_placed(),
                fallback: movie_meta(1),
            })
            .collect();
        let mut state = ScanState::new(HashMap::new());
        let down = std::sync::atomic::AtomicBool::new(false);
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let removed_lately = std::collections::HashSet::new();
        let placer = Placer {
            store: &store,
            tmdb: &tmdb,
            prefs: &prefs,
            tmdb_down: &down,
            removed_lately: &removed_lately,
            corrections: &Default::default(),
        };
        // A fetched torrent is asked again an hour on; one not fetched keeps its due time.
        let backed_off = |state: &ScanState, since: tokio::time::Instant| {
            state
                .info_refresh
                .values()
                .filter(|&&due| due >= since + INFO_REFRESH_AFTER)
                .count()
        };

        // First noticed: none is fetched yet, each is due after the short first delay.
        let start = tokio::time::Instant::now();
        refresh_fileless_infos(&provider, &placer, &mut state, &mut data, fileless()).await;
        for id in &ids {
            let due = state.info_refresh[id];
            assert!(due >= start + FIRST_INFO_REFRESH_AFTER && due < start + INFO_REFRESH_AFTER);
        }

        // All due: the cap is fetched, the rest stay due for the next tick.
        let now = tokio::time::Instant::now();
        for due in state.info_refresh.values_mut() {
            *due = now;
        }
        refresh_fileless_infos(&provider, &placer, &mut state, &mut data, fileless()).await;
        assert_eq!(backed_off(&state, now), MAX_INFO_REFRESHES_PER_TICK);
        assert_eq!(
            state
                .info_refresh
                .values()
                .filter(|&&due| due == now)
                .count(),
            2,
            "the rest are still due"
        );
        assert!(
            data.iter().all(|shown| shown.info.files.is_empty()),
            "a failed or still-empty fetch keeps the cached list"
        );
        refresh_fileless_infos(&provider, &placer, &mut state, &mut data, fileless()).await;
        assert_eq!(
            backed_off(&state, now),
            n,
            "the next tick fetches the two left over"
        );
    }

    /// A torrent TMDB couldn't identify is retried in place: when its retry is due it keeps its
    /// position in the tick's data (where the VFS checkpoints show it under its fallback) and its
    /// new result replaces it there — never dropped, never listed twice.
    #[tokio::test]
    async fn a_due_tmdb_retry_is_replaced_in_place() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        // t0 and t2 are engine copies (authoritative, no TMDB needed); TMDB fails for t1.
        store
            .put_authoritative("h0".into(), movie_meta(10))
            .await
            .unwrap();
        store
            .put_authoritative("h2".into(), movie_meta(12))
            .await
            .unwrap();
        let infos = [
            info("t0", "h0", &[("Film.Zero.2001.mkv", 1)]),
            info("t1", "h1", &[("Unknown.Thing.2001.mkv", 1)]),
            info("t2", "h2", &[("Film.Two.2001.mkv", 1)]),
        ];
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t0", "h0"), listed("t1", "h1"), listed("t2", "h2")],
            torrent_info_by_id: infos.iter().map(|i| (i.id.clone(), i.clone())).collect(),
            ..Default::default()
        });
        let app = app(store, provider, None, false).await;
        let mut state = ScanState::new(HashMap::new());

        let first = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(ids(&first), vec!["t0", "t1", "t2"]);
        assert!(state.tmdb_retry.contains_key("t1"));
        let fallback = shown_as(&first[1]);
        assert_eq!(fallback.external_id, None);

        // Its retry is due (TMDB still down): replaced in place.
        state.tmdb_retry.get_mut("t1").unwrap().0 = tokio::time::Instant::now();
        let second = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(ids(&second), vec!["t0", "t1", "t2"]);
        assert_eq!(shown_as(&second[1]), fallback);
        assert!(state.tmdb_retry.contains_key("t1"), "retried again later");
    }

    /// Rule 30 through a tick: dedup reads the torrent records. A single copy of film 1 goes when a
    /// set serves film 1 better, and the set, the only copy of film 2, stays. When the single is
    /// the better copy nothing goes: the set is still needed for film 2.
    #[tokio::test]
    async fn a_scan_tick_removes_a_single_a_set_serves_better_and_keeps_the_set() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let feature = crate::acquire::FEATURE_MIN_BYTES;
        for single_is_better in [false, true] {
            let store = Store::in_memory();
            let single = if single_is_better {
                (1, 2160, "Film.One.2160p.mkv")
            } else {
                (1, 720, "Film.One.720p.mkv")
            };
            store
                .put_torrent("hsingle".into(), read_films(&[single]))
                .await
                .unwrap();
            let set = [
                (1, 1080, "Set/Film.One.1080p.mkv"),
                (2, 1080, "Set/Film.Two.1080p.mkv"),
            ];
            store
                .put_torrent("hset".into(), read_films(&set))
                .await
                .unwrap();
            let seen = HashMap::from([
                (
                    "tsingle".to_string(),
                    (
                        info("tsingle", "hsingle", &[(single.2, feature)]),
                        movie_meta(1),
                    ),
                ),
                (
                    "tset".to_string(),
                    (
                        info("tset", "hset", &[(set[0].2, feature), (set[1].2, feature)]),
                        movie_meta(1),
                    ),
                ),
            ]);
            let deleted = Arc::new(Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![listed("tsingle", "hsingle"), listed("tset", "hset")],
                deleted: deleted.clone(),
                ..Default::default()
            });
            let app = app(store.clone(), provider, None, true).await;
            let mut state = state_knowing(seen);
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            assert!(store.get_torrent("hset".into()).await.is_some());
            if single_is_better {
                assert!(deleted.lock().unwrap().is_empty(), "the set holds film 2");
                assert!(store.get_torrent("hsingle".into()).await.is_some());
            } else {
                assert_eq!(*deleted.lock().unwrap(), vec!["tsingle".to_string()]);
                assert!(store.get_torrent("hsingle".into()).await.is_none());
            }
        }
    }

    /// Staging intents a cut-off add left open are swept on the trusted listing, and the swept
    /// torrents are dropped from that tick's listing: never shown, and never adopted by the mirror
    /// (whose staging-intent skip no longer applies once the sweep closed the intent).
    #[tokio::test]
    async fn the_staging_sweep_drops_swept_torrents_from_the_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store.claim_staging_intent("hcut".into(), 50).await.unwrap();
        // Left by an earlier process.
        store.forget_local_staging_intents();
        let seen = HashMap::from([
            (
                "tcut".to_string(),
                (
                    info("tcut", "hcut", &[("Film.Cut.2001.mkv", 1)]),
                    movie_meta(7),
                ),
            ),
            (
                "tkeep".to_string(),
                (
                    info("tkeep", "hkeep", &[("Film.Keep.2001.mkv", 1)]),
                    movie_meta(8),
                ),
            ),
        ]);
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("tcut", "hcut"), listed("tkeep", "hkeep")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = state_knowing(seen);
        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(*deleted.lock().unwrap(), vec!["tcut".to_string()]);
        assert_eq!(ids(&data), vec!["tkeep"]);
        assert!(store.all_staging_intents().await.is_empty());
        assert!(
            store.get_owned("hcut".into()).await.is_none(),
            "not mirrored"
        );
        assert!(store.get_owned("hkeep".into()).await.is_some());
        assert!(!state.seen_torrents.contains_key("tcut"));
    }

    /// Rule 7: a torrent whose record is only shown is in the account and its hash is recorded, so
    /// an intent a cut-off add left open over that hash is closed and the torrent is not deleted.
    /// The tick shows it as its record holds it, and it still counts for nothing.
    #[tokio::test]
    async fn the_staging_sweep_keeps_a_torrent_whose_record_is_only_shown() {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let shown = TorrentRecord {
            shown_only: true,
            ..added_directly(
                vec![film(7, "Film 7", "2001")],
                vec![film_file("Film.Shown.2001.mkv", 1, 7)],
            )
        };
        store.put_torrent("hshown".into(), shown).await.unwrap();
        store
            .blacklist_add(
                MediaKind::Movie,
                7,
                "hshown".into(),
                "WrongTitle",
                crate::now_unix_secs(),
            )
            .await
            .unwrap();
        store
            .claim_staging_intent("hshown".into(), 50)
            .await
            .unwrap();
        // Left by an earlier process.
        store.forget_local_staging_intents();
        let seen = HashMap::from([(
            "tshown".to_string(),
            (
                info("tshown", "hshown", &[("Film.Shown.2001.mkv", 1)]),
                movie_meta(7),
            ),
        )]);
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("tshown", "hshown")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = state_knowing(seen);

        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        assert_eq!(ids(&data), vec!["tshown"]);
        assert!(store.all_staging_intents().await.is_empty());
        assert!(store.get_torrent("hshown".into()).await.unwrap().shown_only);
    }

    /// A candidate this process is still staging (its intent open, nothing recorded yet) is kept
    /// out of the tick: not shown, not identified from its file name, nothing cached. Once it is
    /// recorded (owned + authoritative, intent closed) the next tick shows it under its
    /// authoritative identification, not the file name's.
    #[tokio::test]
    async fn a_candidate_being_staged_is_kept_out_of_the_tick_until_it_is_recorded() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .claim_staging_intent("hstage".into(), crate::now_unix_secs())
            .await
            .unwrap();
        let infos = [
            info("tstage", "hstage", &[("Some.Other.Name.2001.mkv", 1)]),
            info("tkeep", "hkeep", &[("Film.Keep.2001.mkv", 1)]),
        ];
        store
            .put_authoritative("hkeep".into(), movie_meta(8))
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("tstage", "hstage"), listed("tkeep", "hkeep")],
            torrent_info_by_id: infos.iter().map(|i| (i.id.clone(), i.clone())).collect(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = ScanState::new(HashMap::new());

        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(ids(&data), vec!["tkeep"]);
        assert!(
            deleted.lock().unwrap().is_empty(),
            "a live staging is not swept"
        );
        assert!(!state.seen_torrents.contains_key("tstage"));
        assert!(!state.tmdb_retry.contains_key("tstage"));
        assert!(store.get_info("tstage".into()).await.is_none());
        assert!(
            store.get_owned("hstage".into()).await.is_none(),
            "not mirrored"
        );

        // Recorded: owned + authoritative, intent closed.
        store
            .put_owned(
                "hstage".into(),
                movie_record(27205, OwnedStatus::Verified, 1080),
            )
            .await
            .unwrap();
        store
            .put_authoritative("hstage".into(), movie_meta(27205))
            .await
            .unwrap();
        store.clear_staging_intent("hstage".into()).await.unwrap();
        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);
        let staged = data
            .iter()
            .find(|shown| shown.info.id == "tstage")
            .expect("shown once recorded");
        assert_eq!(shown_as(staged), movie_meta(27205));
    }

    /// A provider whose listing is `inner`'s, after which the upgrade job discards the candidate
    /// `hash` (deletes its torrent and closes its staging intent), as it can while `observe` runs.
    struct DiscardedAfterListing {
        inner: MockProvider,
        store: Store,
        hash: String,
    }
    impl std::fmt::Debug for DiscardedAfterListing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("DiscardedAfterListing")
                .field("hash", &self.hash)
                .finish_non_exhaustive()
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for DiscardedAfterListing {
        fn name(&self) -> &'static str {
            "discarded-after-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            let listing = self.inner.get_torrents().await;
            self.store
                .clear_staging_intent(self.hash.clone())
                .await
                .unwrap();
            listing
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// A candidate in the listing whose staging is abandoned (torrent deleted, intent closed) after
    /// the listing but before the staging sweep reads the intents is still kept out of the tick: not
    /// shown, not identified, not mirrored. Its intent was open when the tick started.
    #[tokio::test]
    async fn a_candidate_discarded_after_the_listing_is_kept_out_of_the_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .claim_staging_intent("hstage".into(), crate::now_unix_secs())
            .await
            .unwrap();
        let infos = [
            info("tstage", "hstage", &[("Some.Other.Name.2001.mkv", 1)]),
            info("tkeep", "hkeep", &[("Film.Keep.2001.mkv", 1)]),
        ];
        store
            .put_authoritative("hkeep".into(), movie_meta(8))
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(DiscardedAfterListing {
            inner: MockProvider {
                torrents: vec![listed("tstage", "hstage"), listed("tkeep", "hkeep")],
                torrent_info_by_id: infos.iter().map(|i| (i.id.clone(), i.clone())).collect(),
                ..Default::default()
            },
            store: store.clone(),
            hash: "hstage".into(),
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = ScanState::new(HashMap::new());

        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(store.all_staging_intents().await.is_empty(), "closed");
        assert_eq!(ids(&data), vec!["tkeep"]);
        assert!(!state.seen_torrents.contains_key("tstage"));
        assert!(!state.tmdb_retry.contains_key("tstage"));
        assert!(store.get_info("tstage".into()).await.is_none());
        assert!(store.get_owned("hstage".into()).await.is_none());
    }

    /// The repair replacements a tick takes are put back when its listing fails, so the next tick
    /// still reuses the repaired torrent's identification (without asking TMDB) instead of
    /// re-identifying the replacement from its file names.
    #[tokio::test]
    async fn a_failed_listing_keeps_the_repair_replacements_for_the_next_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let seen = HashMap::from([(
            "told".to_string(),
            (
                info("told", "hrep", &[("Film.Repaired.2001.mkv", 1)]),
                movie_meta(5),
            ),
        )]);
        let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
            inner: MockProvider {
                torrents: vec![listed("tnew", "hrep")],
                torrent_info_by_id: HashMap::from([(
                    "tnew".to_string(),
                    info("tnew", "hrep", &[("Film.Repaired.2001.mkv", 1)]),
                )]),
                ..Default::default()
            },
            listings: Mutex::new(VecDeque::from([Err(())])),
        });
        let app = app(store.clone(), provider, None, false).await;
        app.repair_manager
            .restore_repair_replacements(HashMap::from([("tnew".to_string(), "told".to_string())]))
            .await;
        let mut state = state_knowing(seen);
        assert!(matches!(
            scan_tick(&app, &mut state, &mut shutdown).await,
            TickEnd::Skipped
        ));
        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(ids(&data), vec!["tnew"]);
        assert_eq!(
            shown_as(&data[0]),
            movie_meta(5),
            "the old placements are reused"
        );
        assert!(store.get_info("tnew".into()).await.is_some());
        assert_eq!(
            store
                .get_owned("hrep".into())
                .await
                .map(|copy| copy.request.metadata),
            Some(movie_meta(5))
        );
        assert!(!state.tmdb_retry.contains_key("tnew"));
    }

    use crate::settings::Identity;
    use crate::test_loopback::{serve, serve_fn, Loopback, Reply, Step};

    /// Store a settings record holding `identity` in `app`'s database, and put a Jellyfin client
    /// for `jellyfin` in the app's holder when given.
    async fn with_identity(app: &AppState, identity: Identity, jellyfin: Option<&str>) {
        let record = crate::settings::Settings {
            identity,
            ..Default::default()
        };
        crate::settings::save(&app.store, &record).await.unwrap();
        if let Some(base) = jellyfin {
            app.connections
                .jellyfin
                .set(Some(Arc::new(jellyfin_client(base))));
        }
    }

    fn jellyfin_client(base: &str) -> crate::jellyfin_client::JellyfinClient {
        crate::jellyfin_client::JellyfinClient::new(base.into(), "jf-key".into(), "/media".into())
            .unwrap()
    }

    /// The identity the stored settings record holds.
    async fn stored_identity(store: &Store) -> Identity {
        crate::settings::load(store)
            .await
            .unwrap()
            .expect("a record")
            .identity
    }

    fn identity(account: Option<&str>, server: Option<&str>) -> Identity {
        Identity {
            debrid_account: account.map(str::to_string),
            jellyfin_server: server.map(str::to_string),
        }
    }

    /// What Jellyfin's `/System/Info` answers for the server `id`.
    fn system_info(id: &str) -> Reply {
        Reply::json(200, format!(r#"{{"ServerName":"home","Id":"{id}"}}"#))
    }

    /// A Jellyfin server whose `/System/Info` names the server `id`.
    async fn jellyfin_server(id: &'static str) -> Loopback {
        serve_fn(move |req| {
            if req.starts_with("GET /System/Info ") {
                system_info(id)
            } else {
                Reply::json(404, "{}")
            }
        })
        .await
    }

    fn requests(server: &Loopback) -> usize {
        server.connections.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A mock provider whose account read answers `id` (or fails, with none), with its counter.
    fn account_provider(id: Option<&str>) -> (MockProvider, Arc<std::sync::atomic::AtomicUsize>) {
        let mock = MockProvider {
            torrents: vec![listed("t1", "h1")],
            ..Default::default()
        };
        *mock.account_id.lock().unwrap() = id.map(str::to_string);
        let calls = mock.account_id_calls.clone();
        (mock, calls)
    }

    /// The first tick whose provider and Jellyfin answer records both ids in a record that lacks
    /// them. Each needs only its own connection: the tick still waits for a TMDB key, and still
    /// records them. No log line names either id.
    #[tokio::test]
    async fn the_first_tick_with_a_working_connection_records_the_account_and_the_server_when_the_record_has_none(
    ) {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (mock, calls) = account_provider(Some("acct-5531"));
        let app = app(store.clone(), Arc::new(mock), None, false).await;
        let server = jellyfin_server("5e2b0f6c9d8a4b3e8f7a6c5d4e3b2a19").await;
        with_identity(&app, Identity::default(), Some(&server.base)).await;
        app.tmdb_client.set_api_key(None);
        let mut state = ScanState::new(HashMap::new());

        let (end, logs) = crate::test_log::capture_async(
            tracing::Level::DEBUG,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert!(
            matches!(end, TickEnd::Skipped),
            "no TMDB key: nothing else ran"
        );
        assert_eq!(
            stored_identity(&store).await,
            identity(Some("acct-5531"), Some("5e2b0f6c9d8a4b3e8f7a6c5d4e3b2a19"))
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(requests(&server), 1);
        assert!(
            !logs.contains("acct-5531") && !logs.contains("5e2b0f6c9d8a4b3e8f7a6c5d4e3b2a19"),
            "{logs}"
        );
    }

    /// A provider that is down and a Jellyfin server that answers 503 leave both ids unset, and
    /// say so at debug only, since it repeats every tick. The next tick, with both back, records
    /// the account's. The server's is read again only [`SERVER_ID_RETRY_AFTER`] after the read
    /// that failed (A2-M4 of the final review), and then recorded.
    #[tokio::test]
    async fn a_provider_that_is_down_leaves_them_unset_and_tries_again_next_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (mock, calls) = account_provider(None);
        let account = mock.account_id.clone();
        let app = app(store.clone(), Arc::new(mock), None, false).await;
        let server = serve(
            vec![Step::status(503)],
            Some(Step::Reply(system_info("srv-back"))),
        )
        .await;
        with_identity(&app, Identity::default(), Some(&server.base)).await;
        let mut state = ScanState::new(HashMap::new());

        let (_, logs) = crate::test_log::capture_async(
            tracing::Level::DEBUG,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(stored_identity(&store).await, Identity::default());
        let lines: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("could not be read; the next scan tries again"))
            .collect();
        assert_eq!(lines.len(), 2, "{logs}");
        assert!(lines.iter().all(|l| l.contains("DEBUG")), "{logs}");

        *account.lock().unwrap() = Some("acct-back".into());
        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(
            stored_identity(&store).await,
            identity(Some("acct-back"), None)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(requests(&server), 1, "the server is not asked again yet");

        // Ten minutes on.
        let (_, again) = state
            .server_id_failed
            .as_mut()
            .expect("the failure is kept");
        assert!(*again >= tokio::time::Instant::now() + SERVER_ID_RETRY_AFTER / 2);
        *again = tokio::time::Instant::now();
        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(
            stored_identity(&store).await,
            identity(Some("acct-back"), Some("srv-back"))
        );
        assert_eq!(requests(&server), 2);
        assert!(state.server_id_failed.is_none());
    }

    /// A2-M4 of the final review: after a read of the Jellyfin server's id fails, the scan ticks do
    /// not read it again for [`SERVER_ID_RETRY_AFTER`], so a server that is down costs no tick its
    /// bound. A fresh scan state, as after a restart, tries at once, and so does a tick whose
    /// holder holds another client than the one whose read failed.
    #[tokio::test]
    async fn a_failed_read_of_the_server_id_waits_ten_minutes_unless_the_client_changes() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (mock, _) = account_provider(Some("acct-1"));
        let app = app(store.clone(), Arc::new(mock), None, false).await;
        let down = serve_fn(|_| Reply::json(503, "{}")).await;
        with_identity(&app, Identity::default(), Some(&down.base)).await;
        let mut state = ScanState::new(HashMap::new());

        scan_tick(&app, &mut state, &mut shutdown).await;
        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(requests(&down), 1, "asked once in two ticks");

        let mut restarted = ScanState::new(HashMap::new());
        scan_tick(&app, &mut restarted, &mut shutdown).await;
        assert_eq!(requests(&down), 2, "a fresh state tries at once");

        let other = jellyfin_server("srv-2").await;
        app.connections
            .jellyfin
            .set(Some(Arc::new(jellyfin_client(&other.base))));
        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(requests(&other), 1, "another client is asked at once");
        assert_eq!(
            stored_identity(&store).await.jellyfin_server.as_deref(),
            Some("srv-2")
        );
    }

    /// A tick whose record already holds both ids asks neither the provider nor Jellyfin for them.
    #[tokio::test]
    async fn a_tick_with_both_identities_stored_makes_no_account_or_server_request() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (mock, calls) = account_provider(Some("acct-other"));
        let app = app(store.clone(), Arc::new(mock), None, false).await;
        let server = jellyfin_server("srv-other").await;
        let both = identity(Some("acct-1"), Some("srv-1"));
        with_identity(&app, both.clone(), Some(&server.base)).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(requests(&server), 0);
        assert_eq!(stored_identity(&store).await, both);
    }

    /// What a [`DuringAccountRead`] does while its account read is under way.
    enum During {
        /// A save puts `next` in the provider holder.
        Replace(
            Arc<crate::connections::SwitchProvider>,
            Arc<dyn DebridProvider>,
        ),
        /// A save stores `account` as the record's account.
        StoreAccount(Store, &'static str),
        /// The read says it has started, then never ends.
        Hang(Arc<tokio::sync::Notify>),
    }

    /// A provider that answers as `inner`, except that its account read first lets `during`
    /// happen, once, and then answers `id`: a save landing while the tick reads the account.
    struct DuringAccountRead {
        inner: MockProvider,
        id: &'static str,
        during: Mutex<Option<During>>,
    }
    impl std::fmt::Debug for DuringAccountRead {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("DuringAccountRead")
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for DuringAccountRead {
        fn name(&self) -> &'static str {
            "during-account-read"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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
        async fn account_id(&self) -> Result<String, crate::error::AppError> {
            let during = self.during.lock().unwrap().take();
            match during {
                Some(During::Replace(holder, next)) => holder.set(Some(next)),
                Some(During::StoreAccount(store, account)) => {
                    let mut record = crate::settings::load(&store).await.unwrap().unwrap();
                    record.identity.debrid_account = Some(account.to_string());
                    crate::settings::save(&store, &record).await.unwrap();
                }
                Some(During::Hang(started)) => {
                    started.notify_one();
                    std::future::pending::<()>().await;
                }
                None => {}
            }
            Ok(self.id.to_string())
        }
    }

    /// An id read from a client that a save replaced before the write could belong to another
    /// account or server, so the tick records neither; the next tick reads the new clients and
    /// records theirs.
    #[tokio::test]
    async fn a_tick_whose_clients_are_replaced_between_the_read_and_the_write_records_nothing() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider = Arc::new(DuringAccountRead {
            inner: account_provider(None).0,
            id: "acct-old",
            during: Mutex::new(None),
        });
        let app = app(store.clone(), provider.clone(), None, false).await;
        let (next, _) = account_provider(Some("acct-new"));
        *provider.during.lock().unwrap() = Some(During::Replace(
            app.connections.provider.clone(),
            Arc::new(next),
        ));

        let new_server = jellyfin_server("srv-new").await;
        let next_jellyfin = Arc::new(jellyfin_client(&new_server.base));
        let holder = app.connections.jellyfin.clone();
        let swap = Mutex::new(Some(next_jellyfin));
        let old_server = serve_fn(move |req| {
            if let Some(next) = swap.lock().unwrap().take() {
                holder.set(Some(next));
            }
            if req.starts_with("GET /System/Info ") {
                system_info("srv-old")
            } else {
                Reply::json(404, "{}")
            }
        })
        .await;
        with_identity(&app, Identity::default(), Some(&old_server.base)).await;
        let mut state = ScanState::new(HashMap::new());

        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(stored_identity(&store).await, Identity::default());

        scan_tick(&app, &mut state, &mut shutdown).await;
        assert_eq!(
            stored_identity(&store).await,
            identity(Some("acct-new"), Some("srv-new"))
        );
    }

    /// Shutdown ends the identity step at once, and the tick with it, though a read is still
    /// waiting for its answer: the tick records nothing and ends `Shutdown`.
    #[tokio::test]
    async fn shutdown_ends_the_identity_step_at_once() {
        let (tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let started = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(DuringAccountRead {
            inner: account_provider(None).0,
            id: "acct-never",
            during: Mutex::new(Some(During::Hang(started.clone()))),
        });
        let app = app(store.clone(), provider, None, false).await;
        with_identity(&app, Identity::default(), None).await;
        let mut state = ScanState::new(HashMap::new());

        let tick = scan_tick(&app, &mut state, &mut shutdown);
        let stop = async {
            started.notified().await;
            tx.send(true).unwrap();
        };
        let (end, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(tick, stop) })
                .await
                .expect("the tick ends at once on shutdown, not after the read's bound");
        assert!(matches!(end, TickEnd::Shutdown));
        assert_eq!(stored_identity(&store).await, Identity::default());
    }

    /// A stored account is never written over: here a save stores one while the tick reads a
    /// different one, and the record keeps the save's.
    #[tokio::test]
    async fn a_stored_identity_is_not_overwritten_when_the_account_id_read_returns_a_different_value(
    ) {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider = Arc::new(DuringAccountRead {
            inner: account_provider(None).0,
            id: "acct-read",
            during: Mutex::new(Some(During::StoreAccount(store.clone(), "acct-saved"))),
        });
        let app = app(store.clone(), provider, None, false).await;
        with_identity(&app, Identity::default(), None).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            stored_identity(&store).await,
            identity(Some("acct-saved"), None)
        );
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            stored_identity(&store).await,
            identity(Some("acct-saved"), None)
        );
    }

    /// Rule 23: while no provider is set a scan tick does nothing. It asks the provider nothing
    /// (not even through the empty holder), settles no `Pending` copy, keeps the repair replacements
    /// and the VFS as they were and runs no daily maintenance, and only the first such tick says so.
    /// Once a provider is set the next tick runs as usual, and says that once.
    #[tokio::test]
    async fn a_scan_tick_with_no_provider_does_nothing_and_logs_once() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        // A Pending copy long past the dead timeout and absent from the listing: a tick that ran
        // would reap it.
        store
            .put_owned("hpend".into(), movie_record(9, OwnedStatus::Pending, 1080))
            .await
            .unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t1", "h1")],
            torrent_info: Some(info("t1", "h1", &[("Film.2001.1080p.mkv", 10)])),
            get_torrents_calls: calls.clone(),
            ..Default::default()
        });
        let app = app(store.clone(), provider, None, false).await;
        let client = app.connections.provider.get().unwrap();
        app.connections.provider.set(None);
        let replacements = HashMap::from([("tnew".to_string(), "told".to_string())]);
        app.repair_manager
            .restore_repair_replacements(replacements.clone())
            .await;
        let mut state = ScanState::new(HashMap::new());

        let (ends, logs) = crate::test_log::capture_async(tracing::Level::INFO, async {
            let first = scan_tick(&app, &mut state, &mut shutdown).await;
            let second = scan_tick(&app, &mut state, &mut shutdown).await;
            [first, second]
        })
        .await;
        assert!(
            ends.iter().all(|end| matches!(end, TickEnd::Skipped)),
            "both ticks are skipped"
        );
        assert_eq!(
            logs.matches("No debrid provider token is set").count(),
            1,
            "{logs}"
        );
        assert!(!logs.contains("Refreshing torrent list"), "{logs}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(app.connections.provider.refused_calls(), 0);
        assert_eq!(app.tmdb_client.refused_requests(), 0);
        assert_eq!(
            store.get_owned("hpend".into()).await.map(|r| r.status),
            Some(OwnedStatus::Pending)
        );
        assert!(state.last_prune_at.is_none(), "no daily maintenance ran");
        assert_eq!(
            app.repair_manager.take_repair_replacements().await,
            replacements
        );
        assert!(crate::vfs::diff_trees(
            &app.vfs.read().await.root,
            &crate::vfs::DebridVfs::new().root,
            ""
        )
        .is_empty());

        app.connections.provider.set(Some(client));
        let (end, logs) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(ids(&done(end)), vec!["t1"]);
        assert_eq!(logs.matches("run again").count(), 1, "{logs}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A release `observe` rejects on a tick after the one it was first shown in (a second
    /// WrongTitle strike) is dropped from the listing of the tick that deletes it, so the VFS stops
    /// showing it at once (a read of the deleted torrent would otherwise re-add it through instant
    /// repair, untracked).
    #[tokio::test]
    async fn a_release_observe_deletes_is_gone_from_that_ticks_data() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_owned("hbad".into(), {
                let mut r = movie_record(27205, OwnedStatus::Pending, 1080);
                r.added_at = crate::now_unix_secs();
                r
            })
            .await
            .unwrap();
        store
            .put_authoritative("hbad".into(), movie_meta(27205))
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("tbad", "hbad")],
            torrent_info: Some(info("tbad", "hbad", &[("Film.2001.1080p.mkv", 10)])),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app(
            store.clone(),
            provider,
            Some(Arc::new(MismatchValidator)),
            false,
        )
        .await;
        let mut state = ScanState::new(HashMap::new());

        // Strike 1: shown (no managed slot yet, so through the VFS fallback).
        let first = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(ids(&first), vec!["tbad"]);
        assert!(deleted.lock().unwrap().is_empty());
        // Strike 2: deleted, and gone from this very tick.
        let second = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(*deleted.lock().unwrap(), vec!["tbad".to_string()]);
        assert!(second.is_empty(), "{:?}", ids(&second));
        assert!(!state.seen_torrents.contains_key("tbad"));
    }

    /// The daily maintenance that needs a trusted listing (here the mirror-record reaper) stays due
    /// when the prune tick's listing fails, and runs on the next trusted one instead of a day later.
    #[tokio::test]
    async fn a_failed_listing_on_the_prune_tick_leaves_the_daily_maintenance_due() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        // An account-mirror record whose torrent has left the account: the reaper's to drop.
        store
            .put_owned("hgone".into(), movie_record(3, OwnedStatus::Verified, 1080))
            .await
            .unwrap();
        let seen = HashMap::from([(
            "there".to_string(),
            (
                info("there", "hthere", &[("Film.There.2001.mkv", 1)]),
                movie_meta(4),
            ),
        )]);
        let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
            inner: MockProvider {
                torrents: vec![listed("there", "hthere")],
                ..Default::default()
            },
            listings: Mutex::new(VecDeque::from([Err(())])),
        });
        let app = app(store.clone(), provider, None, false).await;
        let mut state = state_knowing(seen);
        assert!(matches!(
            scan_tick(&app, &mut state, &mut shutdown).await,
            TickEnd::Skipped
        ));
        assert!(state.maintenance_due);
        assert!(store.get_owned("hgone".into()).await.is_some());

        // Tick 1 is not a prune tick, but the maintenance is still due: the absent record is
        // remembered, and reaped once the next trusted listing still lacks it.
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(!state.maintenance_due);
        assert!(
            store.get_owned("hgone".into()).await.is_some(),
            "seen absent once"
        );
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(store.get_owned("hgone".into()).await.is_none(), "reaped");
    }

    /// The mirror reaper acts only on a hash missing from two trusted listings in a row: one that
    /// drops out of a single listing (a page shift from a delete made outside this process) and is
    /// back in the next keeps its record and its selection slot. One missing from both is reaped,
    /// slots included.
    #[tokio::test]
    async fn the_mirror_reaper_needs_a_second_listing_without_the_hash() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        for back in [true, false] {
            let store = Store::in_memory();
            store
                .put_owned("hblip".into(), movie_record(3, OwnedStatus::Verified, 1080))
                .await
                .unwrap();
            store
                .put_selection(
                    crate::store::movie_slot(3),
                    crate::store::SelectionEntry {
                        hash: "hblip".into(),
                        file_path: "Film.Blip.2001.mkv".into(),
                    },
                )
                .await
                .unwrap();
            let seen = HashMap::from([(
                "tother".to_string(),
                (
                    info("tother", "hother", &[("Film.Other.2001.mkv", 1)]),
                    movie_meta(4),
                ),
            )]);
            let without = vec![listed("tother", "hother")];
            let with = vec![listed("tother", "hother"), listed("tblip", "hblip")];
            let second = if back { with.clone() } else { without.clone() };
            let provider: Arc<dyn DebridProvider> = Arc::new(ListingSeq {
                inner: MockProvider {
                    torrents: with.clone(),
                    torrent_info_by_id: HashMap::from([(
                        "tblip".to_string(),
                        info("tblip", "hblip", &[("Film.Blip.2001.mkv", 1)]),
                    )]),
                    ..Default::default()
                },
                listings: Mutex::new(VecDeque::from([Ok(without), Ok(second)])),
            });
            let app = app(store.clone(), provider, None, false).await;
            let mut state = state_knowing(seen);
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            assert!(
                store.get_owned("hblip".into()).await.is_some(),
                "one listing is not enough"
            );
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            let slot = store.get_selection(crate::store::movie_slot(3)).await;
            if back {
                assert!(
                    store.get_owned("hblip".into()).await.is_some(),
                    "back: kept"
                );
                assert_eq!(slot.unwrap().hash, "hblip", "back: its slot survives");
            } else {
                assert!(
                    store.get_owned("hblip".into()).await.is_none(),
                    "gone: reaped"
                );
                assert!(slot.is_none(), "gone: its slot goes with it");
            }
            // A third listing (the reaper is not due again until the next prune tick) changes
            // nothing.
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            assert_eq!(store.get_owned("hblip".into()).await.is_some(), back);
        }
    }

    // ── the setup gate ───────────────────────────────────────────────────

    /// The work a tick does that the setup gate holds back, in `store`: a torrent the provider
    /// reports dead (`tdead`, an owned copy of film 5), a same-hash duplicate (`tdup2` lists
    /// `tdup1`'s hash again) and a copy dedup removes (`tworse`, film 1 at 720p beside the 2160p
    /// `tbest`). Returns the provider, the ids it deletes, and the scan state that identifies them.
    async fn held_back_work(
        store: &Store,
    ) -> (Arc<dyn DebridProvider>, Arc<Mutex<Vec<String>>>, ScanState) {
        let feature = crate::acquire::FEATURE_MIN_BYTES;
        store
            .put_owned("hdead".into(), movie_record(5, OwnedStatus::Verified, 1080))
            .await
            .unwrap();
        for (hash, resolution, path) in [
            ("hbest", 2160, "Film.One.2160p.mkv"),
            ("hworse", 720, "Film.One.720p.mkv"),
        ] {
            store
                .put_torrent(hash.into(), read_films(&[(1, resolution, path)]))
                .await
                .unwrap();
        }
        let seen = HashMap::from([
            (
                "tbest".to_string(),
                (
                    info("tbest", "hbest", &[("Film.One.2160p.mkv", feature)]),
                    movie_meta(1),
                ),
            ),
            (
                "tworse".to_string(),
                (
                    info("tworse", "hworse", &[("Film.One.720p.mkv", feature)]),
                    movie_meta(1),
                ),
            ),
            (
                "tdup1".to_string(),
                (
                    info("tdup1", "hdup", &[("Film.Two.mkv", feature)]),
                    movie_meta(2),
                ),
            ),
        ]);
        let dead = Torrent {
            status: "dead".into(),
            ..listed("tdead", "hdead")
        };
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                listed("tbest", "hbest"),
                listed("tworse", "hworse"),
                listed("tdup1", "hdup"),
                listed("tdup2", "hdup"),
                dead,
            ],
            deleted: deleted.clone(),
            ..Default::default()
        });
        (provider, deleted, state_knowing(seen))
    }

    /// The ids deleted so far, sorted, once the same-hash deletion the tick spawned has had its
    /// chance to run.
    async fn deleted_after_spawns(deleted: &Mutex<Vec<String>>) -> Vec<String> {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let mut ids = deleted.lock().unwrap().clone();
        ids.sort();
        ids
    }

    /// The daily maintenance deletes the title records nothing names, such as a search's stubs,
    /// and keeps the record of an owned title.
    #[tokio::test]
    async fn the_daily_maintenance_prunes_title_records_nothing_names() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let stub = |name: &str| crate::titles::TitleRecord {
            title: name.into(),
            year: None,
            status: None,
            overview: String::new(),
            poster_path: None,
            imdb_id: None,
            episode_count: None,
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        };
        store
            .put_title(MediaType::Movie, 1, stub("searched"))
            .await
            .unwrap();
        store
            .put_owned("h2".into(), movie_record(2, OwnedStatus::Verified, 1080))
            .await
            .unwrap();
        store
            .put_title(MediaType::Movie, 2, stub("owned"))
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = super::test_support::test_app(store.clone(), provider, None, false).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(store.get_title(MediaType::Movie, 1).await.is_none());
        assert!(store.get_title(MediaType::Movie, 2).await.is_some());
    }

    /// While setup is not finished, the scan loop says so at warn on its first tick (start-up) and
    /// on each daily prune tick, and not on the ticks between. Once setup is finished it does not.
    #[tokio::test(start_paused = true)]
    async fn the_scan_loop_warns_that_setup_is_pending_at_start_up_and_once_a_day() {
        const SAYS: &str = "First-start setup is not finished: nothing is fetched, upgraded or \
                            removed until an admin finishes it at /ui.";
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app = super::test_support::app_before_setup(store.clone(), provider, None, false).await;
        // The prune tick after the start-up one comes a day later on the (paused) clock.
        let mut state = ScanState::new(HashMap::new());
        let (_, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(logs.matches(SAYS).count(), 1, "start-up: {logs}");
        let (_, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert!(!logs.contains(SAYS), "the next tick: {logs}");
        tokio::time::advance(PRUNE_EVERY).await;
        let (_, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert_eq!(
            logs.matches(SAYS).count(),
            1,
            "the daily prune tick: {logs}"
        );

        super::test_support::finish_setup(&store).await;
        let mut state = ScanState::new(HashMap::new());
        let (_, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        assert!(!logs.contains("First-start setup"), "after setup: {logs}");
    }

    /// Before setup is finished, a tick with `DEDUP_REMOVE_DUPLICATES` on deletes neither the
    /// same-hash duplicate nor the copy dedup finds redundant. The tick after setup deletes both.
    #[tokio::test]
    async fn before_setup_the_scan_tick_deletes_no_duplicate_even_with_dedup_on() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (provider, deleted, mut state) = held_back_work(&store).await;
        let app = super::test_support::app_before_setup(store.clone(), provider, None, true).await;

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(deleted_after_spawns(&deleted).await, Vec::<String>::new());
        assert!(store.get_owned("hworse".into()).await.is_some());

        super::test_support::finish_setup(&store).await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let ids = deleted_after_spawns(&deleted).await;
        assert!(ids.contains(&"tdup2".to_string()), "{ids:?}");
        assert!(ids.contains(&"tworse".to_string()), "{ids:?}");
        assert!(store.get_owned("hworse".into()).await.is_none());
    }

    /// A tick reads `DEDUP_REMOVE_DUPLICATES` from the configuration as it is when the tick starts:
    /// with the switch off a tick deletes no redundant copy, and the tick after it is turned on
    /// deletes it, with no restart.
    #[tokio::test]
    async fn a_scan_tick_reads_the_dedup_switch_set_since_the_last_tick() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (provider, deleted, mut state) = held_back_work(&store).await;
        let app = super::test_support::test_app(store.clone(), provider, None, false).await;

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let ids = deleted_after_spawns(&deleted).await;
        assert!(!ids.contains(&"tworse".to_string()), "{ids:?}");
        assert!(store.get_owned("hworse".into()).await.is_some());

        let mut on = (*app.config.get()).clone();
        on.dedup_remove_duplicates = true;
        app.config.set(on);
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let ids = deleted_after_spawns(&deleted).await;
        assert!(ids.contains(&"tworse".to_string()), "{ids:?}");
        assert!(store.get_owned("hworse".into()).await.is_none());
    }

    /// Whether a tick says at warn that first-start setup is pending, which it says on each daily
    /// prune tick.
    async fn a_prune_tick(
        app: &AppState,
        state: &mut ScanState,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> bool {
        let (_, logs) =
            crate::test_log::capture_async(tracing::Level::WARN, scan_tick(app, state, shutdown))
                .await;
        logs.contains("First-start setup is not finished")
    }

    /// The scan loop's wait between ticks reads `SCAN_INTERVAL_SECS` when it starts, and a change
    /// while it waits gives the new interval from the change: a wait of an hour shortened to a
    /// minute ten minutes in ends a minute after the change, not before.
    #[tokio::test(start_paused = true)]
    async fn the_scan_loop_waits_a_changed_interval_from_the_change() {
        let mut config = crate::config::Config::from_parts(
            None,
            Some("tb".into()),
            Some("k".into()),
            Some("3600".into()),
            None,
            None,
        )
        .unwrap();
        let handle = crate::config::ConfigHandle::new(config.clone());
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let (_nudge, mut nudged) = tokio::sync::watch::channel(0u64);
        let mut changed = handle.changed();
        let waiting = {
            let handle = handle.clone();
            tokio::spawn(async move {
                sleep_until_next_scan(&handle, &mut changed, &mut nudged, &mut shutdown).await
            })
        };
        tokio::time::advance(Duration::from_secs(600)).await;
        config.scan_interval_secs = 60;
        handle.set(config);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "the minute counts from the change");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), waiting)
                .await
                .expect("the wait ended a minute after the change")
                .unwrap(),
            "it ended because the interval passed, not by shutdown"
        );
    }

    /// One wait between ticks, as the scan loop waits it (`sleep_until_next_scan`). With
    /// `change_to`, the scan interval becomes that many seconds an hour into the wait, which then
    /// waits the new interval out from the change.
    async fn wait_between_ticks(
        app: &AppState,
        changed: &mut tokio::sync::watch::Receiver<u64>,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
        change_to: Option<u64>,
    ) {
        let change = async {
            if let Some(secs) = change_to {
                tokio::time::advance(Duration::from_secs(3600)).await;
                let mut config = (*app.config.get()).clone();
                config.scan_interval_secs = secs;
                app.config.set(config);
            }
        };
        let mut nudged = app.scan_nudge.subscribe();
        let (woke, ()) = tokio::join!(
            sleep_until_next_scan(&app.config, changed, &mut nudged, shutdown),
            change
        );
        assert!(woke, "the wait ended by its interval");
    }

    /// Decision 6 of the account move: a nudge (`AppState::scan_nudge`) ends the wait between
    /// ticks at once, whatever the interval.
    #[tokio::test(start_paused = true)]
    async fn a_nudge_ends_the_wait_between_scan_ticks_at_once() {
        let app = super::test_support::test_app(
            Store::in_memory(),
            Arc::new(crate::provider::MockProvider::default()),
            None,
            false,
        )
        .await;
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let mut changed = app.config.changed();
        let mut nudged = app.scan_nudge.subscribe();
        let waiting = {
            let config = app.config.clone();
            tokio::spawn(async move {
                sleep_until_next_scan(&config, &mut changed, &mut nudged, &mut shutdown).await
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
        assert!(
            tokio::time::timeout(Duration::from_millis(1), waiting)
                .await
                .expect("the nudge ended the wait")
                .unwrap(),
            "it ended by the nudge, not by shutdown"
        );
    }

    /// The daily prune tick is the first tick a day or more after the last one, by the clock, so a
    /// change of the scan interval neither puts the next one off nor brings it forward. The ticks
    /// come as the scan loop runs them, and each change lands an hour into a wait. Raised from 6 h
    /// to 12 h in the wait after the 12 h tick, the next tick comes at 25 h, a day after the last
    /// prune, and prunes. Lowered from 12 h to 6 h in the wait after the 12 h tick, the next tick
    /// comes at 19 h and does not prune, and the one at 25 h does.
    #[tokio::test(start_paused = true)]
    async fn the_daily_maintenance_tick_follows_a_changed_scan_interval() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
        let app =
            super::test_support::app_before_setup(Store::in_memory(), provider, None, false).await;
        let scan_every = |secs: u64| {
            let mut config = (*app.config.get()).clone();
            config.scan_interval_secs = secs;
            app.config.set(config);
        };
        let mut changed = app.config.changed();

        scan_every(21_600);
        let mut state = ScanState::new(HashMap::new());
        for (hours, change_to, prunes) in [
            (0, None, true),
            (6, None, false),
            (12, None, false),
            (25, Some(43_200), true),
            (37, None, false),
        ] {
            if hours > 0 {
                wait_between_ticks(&app, &mut changed, &mut shutdown, change_to).await;
            }
            assert_eq!(
                a_prune_tick(&app, &mut state, &mut shutdown).await,
                prunes,
                "raised, {hours} h"
            );
        }

        scan_every(43_200);
        changed.mark_unchanged();
        let mut state = ScanState::new(HashMap::new());
        for (hours, change_to, prunes) in [
            (0, None, true),
            (12, None, false),
            (19, Some(21_600), false),
            (25, None, true),
        ] {
            if hours > 0 {
                wait_between_ticks(&app, &mut changed, &mut shutdown, change_to).await;
            }
            assert_eq!(
                a_prune_tick(&app, &mut state, &mut shutdown).await,
                prunes,
                "lowered, {hours} h"
            );
        }
    }

    /// Before setup is finished, `observe` leaves the dead torrent and its record in place, and the
    /// same-hash duplicate is not deleted. The tick after setup reaps the dead torrent and deletes
    /// the duplicate.
    #[tokio::test]
    async fn before_setup_the_scan_tick_reaps_no_dead_torrent_and_after_setup_it_does() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (provider, deleted, mut state) = held_back_work(&store).await;
        let app = super::test_support::app_before_setup(store.clone(), provider, None, false).await;

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(deleted_after_spawns(&deleted).await, Vec::<String>::new());
        assert!(store.get_owned("hdead".into()).await.is_some());

        super::test_support::finish_setup(&store).await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            deleted_after_spawns(&deleted).await,
            vec!["tdead".to_string(), "tdup2".to_string()]
        );
        assert!(store.get_owned("hdead".into()).await.is_none());
    }

    /// Before setup is finished the account mirror still records a new torrent and the VFS shows
    /// it, and no list changes. Once setup is finished, a title new to the library goes on the
    /// designated user's list (here the only admin).
    #[tokio::test]
    async fn before_setup_the_mirror_records_and_the_vfs_updates() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        for setup in [false, true] {
            let store = Store::in_memory();
            store
                .put_user(crate::users::UserRecord {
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
            let seen = HashMap::from([(
                "tnew".to_string(),
                (
                    info("tnew", "hnew", &[("Film.Nine.2001.mkv", 1)]),
                    movie_meta(9),
                ),
            )]);
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![listed("tnew", "hnew")],
                ..Default::default()
            });
            let app = if setup {
                super::test_support::test_app(store.clone(), provider, None, false).await
            } else {
                super::test_support::app_before_setup(store.clone(), provider, None, false).await
            };
            let mut state = state_knowing(seen);

            done(scan_tick(&app, &mut state, &mut shutdown).await);

            assert!(store.get_owned("hnew".into()).await.is_some(), "{setup}");
            let vfs = app.vfs.read().await;
            let movies = crate::vfs::test_support::dir(&vfs.root, "Movies");
            assert!(
                movies.keys().any(|k| k.contains("[tmdbid-9]")),
                "{setup}: {:?}",
                movies.keys().collect::<Vec<_>>()
            );
            let entries: Vec<_> = store
                .all_list_entries()
                .await
                .into_iter()
                .map(|e| (e.user_id, e.tmdb_id, e.origin))
                .collect();
            let expected = if setup {
                vec![(
                    "admin1".to_string(),
                    9,
                    crate::watchlist::EntryOrigin::DirectAdd,
                )]
            } else {
                vec![]
            };
            assert_eq!(entries, expected, "{setup}");
        }
    }

    const GB: u64 = 1_000_000_000;

    /// A title the loopback TMDB knows: the search (`movie` or `tv`) and the query that find it,
    /// its TMDB id, its title and its first release date.
    type Known = (&'static str, &'static str, u64, &'static str, &'static str);

    const SKYFALL: Known = ("movie", "Skyfall", 37724, "Skyfall", "2012-10-25");
    const QUANTUM: Known = (
        "movie",
        "Quantum of Solace",
        10764,
        "Quantum of Solace",
        "2008-10-30",
    );
    const CASINO_ROYALE: Known = (
        "movie",
        "Casino Royale",
        36557,
        "Casino Royale",
        "2006-11-14",
    );
    const INCEPTION: Known = ("movie", "Inception", 27205, "Inception", "2010-07-15");
    const SOME_SHOW: Known = ("tv", "Some Show", 11, "Some Show", "2019-04-06");

    /// TMDB on loopback, as the scan asks it. A search for the query of a title it knows finds that
    /// title and any other search finds nothing, but a search for a query in `failing` fails with a
    /// 404, as one does for a rejected key. The external ids of a title give `tt` and its TMDB id.
    struct LoopbackTmdb {
        server: Loopback,
        failing: Arc<Mutex<Vec<String>>>,
        client: Arc<TmdbClient>,
    }

    impl LoopbackTmdb {
        async fn knowing(known: &[Known]) -> LoopbackTmdb {
            let known = known.to_vec();
            let failing = Arc::new(Mutex::new(Vec::<String>::new()));
            let fails = failing.clone();
            let server = serve_fn(move |request| {
                let target = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default();
                let (path, params) = target.split_once('?').unwrap_or((target, ""));
                if let Some(kind) = path.strip_prefix("/search/") {
                    let query = form_urlencoded::parse(params.as_bytes())
                        .find(|(key, _)| key == "query")
                        .map(|(_, query)| query.into_owned())
                        .unwrap_or_default();
                    if fails.lock().unwrap().contains(&query) {
                        return Reply::json(404, r#"{"status_code":34}"#);
                    }
                    let results: Vec<String> = known
                        .iter()
                        .filter(|(k, q, ..)| *k == kind && *q == query)
                        .map(|(_, _, id, title, date)| {
                            format!(
                                r#"{{"id":{id},"title":"{title}","release_date":"{date}","popularity":30.0,"vote_count":900,"vote_average":8.0}}"#
                            )
                        })
                        .collect();
                    return Reply::json(200, format!(r#"{{"results":[{}]}}"#, results.join(",")));
                }
                let id = path
                    .strip_suffix("/external_ids")
                    .and_then(|p| p.rsplit('/').next())
                    .and_then(|id| id.parse::<u64>().ok());
                match id {
                    Some(id) => Reply::json(200, format!(r#"{{"imdb_id":"tt{id:07}"}}"#)),
                    None => Reply::json(404, "{}"),
                }
            })
            .await;
            let client =
                Arc::new(TmdbClient::with_base_url("k".into(), server.base.clone()).unwrap());
            LoopbackTmdb {
                server,
                failing,
                client,
            }
        }

        /// The query of each search it was sent, in the order they arrived.
        fn searches(&self) -> Vec<String> {
            self.server
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter_map(|request| {
                    let target = request.lines().next()?.split_whitespace().nth(1)?;
                    let (path, params) = target.split_once('?')?;
                    path.strip_prefix("/search/")?;
                    form_urlencoded::parse(params.as_bytes())
                        .find(|(key, _)| key == "query")
                        .map(|(_, query)| query.into_owned())
                })
                .collect()
        }

        fn forget_requests(&self) {
            self.server.requests.lock().unwrap().clear();
        }
    }

    /// A test app over `store` and `provider` that asks `tmdb`.
    async fn scanning(
        store: &Store,
        provider: impl DebridProvider + 'static,
        tmdb: &LoopbackTmdb,
    ) -> AppState {
        let mut app = app(store.clone(), Arc::new(provider), None, false).await;
        app.tmdb_client = tmdb.client.clone();
        app
    }

    /// Torrent `id` (hash `hash`) named `name`, holding `files`.
    fn named(id: &str, hash: &str, name: &str, files: &[(&str, u64)]) -> TorrentInfo {
        TorrentInfo {
            filename: name.into(),
            original_filename: name.into(),
            ..info(id, hash, files)
        }
    }

    /// Make `admin1` the only admin, the designated user who gets the titles added directly.
    async fn with_designated_user(store: &Store) {
        store
            .put_user(crate::users::UserRecord {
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
    }

    /// The titles on a list, sorted, each with its user and how it went on the list.
    async fn list_entries(store: &Store) -> Vec<(String, u64, crate::watchlist::EntryOrigin)> {
        let mut entries: Vec<_> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.user_id, e.tmdb_id, e.origin))
            .collect();
        entries.sort_by_key(|(user, id, _)| (user.clone(), *id));
        entries
    }

    /// Each file of `rec` with its placement, in the record's order; none while its files are
    /// unread.
    fn placements(
        rec: &crate::torrents::TorrentRecord,
    ) -> Vec<(String, crate::torrents::Placement)> {
        match &rec.files {
            crate::torrents::Files::Read(files) => files
                .iter()
                .map(|f| (f.path.clone(), f.placement.clone()))
                .collect(),
            crate::torrents::Files::Unread { .. } => Vec::new(),
        }
    }

    fn film_placement(tmdb_id: u64) -> crate::torrents::Placement {
        crate::torrents::Placement::Film { tmdb_id }
    }

    /// The names of the folders under `top` (`Movies` or `Shows`) of `app`'s tree.
    async fn folders(app: &AppState, top: &str) -> Vec<String> {
        crate::vfs::test_support::names_in(&*app.vfs.read().await, top)
    }

    const SKYFALL_FILE: &str = "Bond.Collection.1080p/Skyfall.2012.1080p.BluRay.x264.mkv";
    const QUANTUM_FILE: &str = "Bond.Collection.1080p/Quantum.of.Solace.2008.720p.WEB.x264.mkv";
    const CASINO_ROYALE_FILE: &str =
        "Bond.Collection.1080p/Casino.Royale.2006.2160p.BluRay.x265.mkv";

    /// A set of three films added at the debrid service directly (`tset`, hash `hset`).
    fn bond_set() -> TorrentInfo {
        named(
            "tset",
            "hset",
            "Bond.Collection.1080p",
            &[
                (SKYFALL_FILE, 9 * GB),
                (QUANTUM_FILE, 4 * GB),
                (CASINO_ROYALE_FILE, 20 * GB),
            ],
        )
    }

    /// The listing of `infos`, each `downloaded`, with each one's file list.
    fn listing_of(infos: &[TorrentInfo]) -> MockProvider {
        MockProvider {
            torrents: infos.iter().map(|i| listed(&i.id, &i.hash)).collect(),
            torrent_info_by_id: infos.iter().map(|i| (i.id.clone(), i.clone())).collect(),
            ..Default::default()
        }
    }

    /// Rules 9, 10 and 26: a torrent of three films added directly is placed file by file, one
    /// search per film, and recorded as holding the three. Each film has a folder of its own, and
    /// each goes on the designated user's list.
    #[tokio::test]
    async fn a_hand_added_set_gets_a_placement_per_film_and_each_title_goes_to_the_designated_user()
    {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        with_designated_user(&store).await;
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let app = scanning(&store, listing_of(&[bond_set()]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let rec = store.get_torrent("hset".into()).await.expect("recorded");
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert_eq!(rec.status, OwnedStatus::Verified);
        assert!(!rec.shown_only);
        let titles: Vec<(u64, &str, &str)> = rec
            .titles
            .iter()
            .map(|t| (t.tmdb_id, t.title.as_str(), t.imdb_id.as_str()))
            .collect();
        assert_eq!(
            titles,
            vec![
                (37724, "Skyfall", "tt0037724"),
                (10764, "Quantum of Solace", "tt0010764"),
                (36557, "Casino Royale", "tt0036557"),
            ]
        );
        assert_eq!(
            placements(&rec),
            vec![
                (SKYFALL_FILE.to_string(), film_placement(37724)),
                (QUANTUM_FILE.to_string(), film_placement(10764)),
                (CASINO_ROYALE_FILE.to_string(), film_placement(36557)),
            ]
        );
        let mut searched = tmdb.searches();
        searched.dedup();
        assert_eq!(searched, ["Skyfall", "Quantum of Solace", "Casino Royale"]);

        let movies = folders(&app, "Movies").await;
        for id in [37724, 10764, 36557] {
            assert!(
                movies
                    .iter()
                    .any(|f| f.ends_with(&format!("[tmdbid-{id}]"))),
                "{id}: {movies:?}"
            );
        }
        use crate::watchlist::EntryOrigin::DirectAdd;
        assert_eq!(
            list_entries(&store).await,
            vec![
                ("admin1".to_string(), 10764, DirectAdd),
                ("admin1".to_string(), 36557, DirectAdd),
                ("admin1".to_string(), 37724, DirectAdd),
            ]
        );
    }

    /// Rule 20: a torrent of one title added directly is recorded as the account mirror recorded
    /// it before the model changed: its copy has the request, the episodes and the quality of its
    /// largest file, which the mirror wrote then.
    #[tokio::test]
    async fn a_hand_added_torrent_of_one_title_is_recorded_as_before() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[INCEPTION, SOME_SHOW]).await;
        let film = named(
            "tfilm",
            "hfilm",
            "Inception.2010.1080p.BluRay.x264",
            &[
                (
                    "Inception.2010.1080p.BluRay.x264/Inception.2010.1080p.BluRay.x264.mkv",
                    9 * GB,
                ),
                (
                    "Inception.2010.1080p.BluRay.x264/Sample/inception.sample.mkv",
                    50_000_000,
                ),
            ],
        );
        let pack = named(
            "tpack",
            "hpack",
            "Some.Show.S01.1080p.WEB-DL.x265",
            &[
                ("Some.Show.S01.1080p.WEB-DL.x265/Some.Show.S01E02.mkv", GB),
                (
                    "Some.Show.S01.1080p.WEB-DL.x265/Some.Show.S01E01.mkv",
                    2 * GB,
                ),
                ("Some.Show.S01.1080p.WEB-DL.x265/Some.Show.S01E03.mkv", GB),
            ],
        );
        let app = scanning(&store, listing_of(&[film.clone(), pack.clone()]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let prefs = &app.config.get().acquisition.prefs;
        for (hash, info, kind, tmdb_id, title, year, provides) in [
            (
                "hfilm",
                &film,
                MediaKind::Movie,
                27205,
                "Inception",
                "2010",
                vec![],
            ),
            (
                "hpack",
                &pack,
                MediaKind::Series,
                11,
                "Some Show",
                "2019",
                vec![(1, 1), (1, 2), (1, 3)],
            ),
        ] {
            let copy = store.get_owned(hash.into()).await.expect(hash);
            let req = &copy.request;
            assert_eq!(
                (req.imdb_id.as_str(), req.tmdb_id, req.kind),
                (format!("tt{tmdb_id:07}").as_str(), tmdb_id, kind),
                "{hash}"
            );
            assert_eq!((req.season, req.episode), (None, None), "{hash}");
            assert_eq!(req.original_language, None, "{hash}");
            assert_eq!(req.spoken_languages, None, "{hash}");
            assert_eq!(req.metadata.title, title, "{hash}");
            assert_eq!(req.metadata.year.as_deref(), Some(year), "{hash}");
            assert_eq!(req.metadata.media_type, media_type_of(kind), "{hash}");
            assert_eq!(
                req.metadata.external_id,
                Some(format!("tmdb:{tmdb_id}")),
                "{hash}"
            );
            assert_eq!(copy.origin, Origin::AddedDirectly, "{hash}");
            assert_eq!(copy.status, OwnedStatus::Verified, "{hash}");
            let mut episodes = copy.provides.clone();
            episodes.sort_unstable();
            assert_eq!(episodes, provides, "{hash}");
            assert_eq!(copy.quality, largest_file_quality(info, prefs), "{hash}");
        }
    }

    /// Rule 4: the films of a set each have the quality of their own file, not that of the set's
    /// largest file.
    #[tokio::test]
    async fn the_films_of_a_set_each_get_the_quality_of_their_own_file() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let app = scanning(&store, listing_of(&[bond_set()]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let mut qualities: Vec<(u64, Option<(u16, i64)>)> = store
            .all_copies()
            .await
            .into_iter()
            .map(|(_, copy)| {
                (
                    copy.request.tmdb_id,
                    copy.quality.map(|q| (q.resolution, q.source_tier)),
                )
            })
            .collect();
        qualities.sort_unstable();
        use crate::release::Source;
        assert_eq!(
            qualities,
            vec![
                (10764, Some((720, Source::Web.tier_score()))),
                (36557, Some((2160, Source::BluRay.tier_score()))),
                (37724, Some((1080, Source::BluRay.tier_score()))),
            ]
        );
    }

    /// Rule 7: a torrent of which no file can be placed gets a record that holds no title, and the
    /// tree shows it under its own name. It is no title's copy.
    #[tokio::test]
    async fn a_torrent_of_which_nothing_can_be_placed_gets_a_record_with_no_title_and_is_shown() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        with_designated_user(&store).await;
        let tmdb = LoopbackTmdb::knowing(&[]).await;
        let home = named(
            "thome",
            "hhome",
            "Holiday.Videos",
            &[("Holiday.Videos/Day.One.mp4", 2 * GB)],
        );
        let app = scanning(&store, listing_of(std::slice::from_ref(&home)), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let rec = store.get_torrent("hhome".into()).await.expect("recorded");
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert!(rec.counts());
        assert!(rec.titles.is_empty());
        assert_eq!(
            placements(&rec),
            vec![(
                "Holiday.Videos/Day.One.mp4".to_string(),
                crate::torrents::Placement::Nothing { beside: None },
            )]
        );
        assert!(store.get_owned("hhome".into()).await.is_none());
        assert!(store.all_copies().await.is_empty());
        assert!(list_entries(&store).await.is_empty());
        let fallback = crate::identification::fallback_metadata(&home);
        let top = match fallback.media_type {
            MediaType::Movie => "Movies",
            MediaType::Show => "Shows",
        };
        let shown = folders(&app, top).await;
        assert!(
            shown.iter().any(|f| f.starts_with(&fallback.title)),
            "{fallback:?}: {shown:?}"
        );
    }

    /// Bad Audio was found on a release of Casino Royale, and somebody added the same torrent back
    /// at the debrid service. Skyfall's file is what it holds.
    async fn a_blacklisted_film_added_back(store: &Store) -> (LoopbackTmdb, AppState) {
        with_designated_user(store).await;
        store
            .blacklist_add(
                MediaKind::Movie,
                36557,
                "hback".into(),
                "BadAudio",
                crate::now_unix_secs(),
            )
            .await
            .unwrap();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL]).await;
        let back = named(
            "tback",
            "hback",
            "Skyfall.2012.1080p.BluRay.x264",
            &[(
                "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv",
                9 * GB,
            )],
        );
        let app = scanning(store, listing_of(&[back]), &tmdb).await;
        (tmdb, app)
    }

    /// Rule 7: a hash blacklisted for any title that was added back by hand is shown, and counts
    /// for nothing: its record is only shown, no title's copy, and puts nothing on a list.
    #[tokio::test]
    async fn a_blacklisted_hash_added_back_is_shown_and_counts_for_nothing() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (_tmdb, app) = a_blacklisted_film_added_back(&store).await;
        let mut state = ScanState::new(HashMap::new());

        for _ in 0..2 {
            done(scan_tick(&app, &mut state, &mut shutdown).await);
            let rec = store.get_torrent("hback".into()).await.expect("recorded");
            assert!(rec.shown_only);
            assert_eq!(
                placements(&rec),
                vec![(
                    "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv".to_string(),
                    film_placement(37724),
                )]
            );
            assert!(store.get_owned("hback".into()).await.is_none());
            assert!(store.all_copies().await.is_empty());
            assert!(list_entries(&store).await.is_empty());
            let movies = folders(&app, "Movies").await;
            assert!(
                movies.iter().any(|f| f.ends_with("[tmdbid-37724]")),
                "{movies:?}"
            );
        }
    }

    /// Rule 7, step 6 of the scan: once the hash's blacklisting has lapsed, the torrent counts,
    /// and the title it holds goes on the designated user's list, as the mirror's adoption did.
    #[tokio::test]
    async fn it_counts_once_its_blacklisting_has_lapsed() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let (_tmdb, app) = a_blacklisted_film_added_back(&store).await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(
            store
                .get_torrent("hback".into())
                .await
                .expect("recorded")
                .shown_only
        );

        store
            .prune_blacklist_before(crate::now_unix_secs() + 1)
            .await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let rec = store.get_torrent("hback".into()).await.expect("recorded");
        assert!(!rec.shown_only);
        let copy = store.get_owned("hback".into()).await.expect("a copy");
        assert_eq!(copy.request.tmdb_id, 37724);
        assert_eq!(copy.request.imdb_id, "tt0037724");
        assert_eq!(
            list_entries(&store).await,
            vec![(
                "admin1".to_string(),
                37724,
                crate::watchlist::EntryOrigin::DirectAdd
            )]
        );
    }

    /// A record that is only shown, as the step carries a torrent added back after DMM blacklisted
    /// it (no quality, and the time of the conversion), starts to count with each copy at the
    /// quality of its own file and added now, as the mirror records a torrent. So the dedup of the
    /// same tick does not rank it lowest and remove it for a worse copy DMM holds.
    #[tokio::test]
    async fn a_record_that_starts_to_count_is_not_removed_by_that_ticks_dedup() {
        use crate::torrents::fixtures::{added_directly, fetched, film, film_file};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        with_designated_user(&store).await;
        let skyfall = film(37724, "Skyfall", "2012");
        let hand_file = "Skyfall.2012.1080p.BluRay.x264/Skyfall.2012.1080p.BluRay.x264.mkv";
        let dmm_file = "Skyfall.2012.720p.WEB.x264/Skyfall.2012.720p.WEB.x264.mkv";
        let carried = crate::torrents::TorrentRecord {
            shown_only: true,
            added_at: 1_000,
            ..added_directly(
                vec![skyfall.clone()],
                vec![film_file(hand_file, 9 * GB, 37724)],
            )
        };
        store.put_torrent("hback".into(), carried).await.unwrap();
        let dmm_copy = crate::torrents::FileRecord {
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: crate::release::Source::Web.tier_score(),
                resolution: 720,
                score: 50,
                unverified: false,
            }),
            ..film_file(dmm_file, 4 * GB, 37724)
        };
        store
            .put_torrent(
                "hdmm".into(),
                fetched(&skyfall, vec![skyfall.clone()], vec![dmm_copy]),
            )
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let provider = MockProvider {
            deleted: deleted.clone(),
            ..listing_of(&[
                named(
                    "tback",
                    "hback",
                    "Skyfall.2012.1080p.BluRay.x264",
                    &[(hand_file, 9 * GB)],
                ),
                named(
                    "tdmm",
                    "hdmm",
                    "Skyfall.2012.720p.WEB.x264",
                    &[(dmm_file, 4 * GB)],
                ),
            ])
        };
        let app = app(store.clone(), Arc::new(provider), None, true).await;
        let mut state = ScanState::new(HashMap::new());
        let before = crate::now_unix_secs();

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(deleted.lock().unwrap().is_empty(), "{deleted:?}");
        let rec = store.get_torrent("hback".into()).await.expect("kept");
        assert!(!rec.shown_only);
        assert!(rec.added_at >= before, "{}", rec.added_at);
        assert_eq!(
            rec.quality_of(MediaKind::Movie, 37724)
                .map(|q| q.resolution),
            Some(1080)
        );
    }

    /// Rule 15 and review focus 2: TMDB fails half way through a set. Nothing is recorded, not
    /// even the film its search found, and the set is shown under the name taken from the
    /// torrent. Once TMDB answers again and the retry is due, the set is placed and recorded.
    #[tokio::test]
    async fn a_tmdb_outage_records_nothing_and_shows_the_torrent_from_memory() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        tmdb.failing
            .lock()
            .unwrap()
            .push("Quantum of Solace".into());
        let set = bond_set();
        let app = scanning(&store, listing_of(std::slice::from_ref(&set)), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(
            tmdb.searches().contains(&"Skyfall".to_string()),
            "{:?}",
            tmdb.searches()
        );
        assert!(
            store.get_torrent("hset".into()).await.is_none(),
            "nothing recorded"
        );
        assert!(state.tmdb_retry.contains_key("tset"), "tried again later");
        let fallback = crate::identification::fallback_metadata(&set);
        let top = match fallback.media_type {
            MediaType::Movie => "Movies",
            MediaType::Show => "Shows",
        };
        let shown = folders(&app, top).await;
        assert!(
            shown.iter().any(|f| f.starts_with(&fallback.title)),
            "{fallback:?}: {shown:?}"
        );
        assert!(
            !folders(&app, "Movies")
                .await
                .iter()
                .any(|f| f.contains("tmdbid")),
            "no film of the set is shown placed"
        );

        // TMDB answers again; the next tick before the retry is due asks it nothing.
        tmdb.failing.lock().unwrap().clear();
        tmdb.forget_requests();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(store.get_torrent("hset".into()).await.is_none());

        state.tmdb_retry.get_mut("tset").unwrap().0 = tokio::time::Instant::now();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let rec = store.get_torrent("hset".into()).await.expect("recorded");
        assert_eq!(
            rec.titles.iter().map(|t| t.tmdb_id).collect::<Vec<_>>(),
            vec![37724, 10764, 36557]
        );
        assert!(!state.tmdb_retry.contains_key("tset"));
    }

    /// The request of a film DMM fetched: Inception, with its IMDB id and languages.
    fn inception_request() -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt1375666".into(),
            tmdb_id: 27205,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("en".into()),
            spoken_languages: Some(vec!["en".into(), "ja".into()]),
            metadata: MediaMetadata {
                title: "Inception".into(),
                year: Some("2010".into()),
                media_type: MediaType::Movie,
                external_id: Some("tmdb:27205".into()),
            },
        }
    }

    fn fetched_quality() -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier: 6_000,
            resolution: 1080,
            score: 140,
            unverified: false,
        }
    }

    /// Rules 6 and 13: a torrent DMM fetched for Inception is placed when the scan first sees it
    /// complete. Its file is Inception's copy whatever its name says, with no search, and keeps
    /// the quality the fetch recorded. It stays `Pending` while `observe` has not settled it.
    #[tokio::test]
    async fn a_fetched_torrent_is_placed_when_first_seen_complete_and_stays_pending() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let req = inception_request();
        store
            .put_owned(
                "hfetch".into(),
                TitleCopy {
                    request: req.clone(),
                    origin: Origin::Fetched,
                    added_at: crate::now_unix_secs(),
                    status: OwnedStatus::Pending,
                    provides: vec![],
                    quality: Some(fetched_quality()),
                },
            )
            .await
            .unwrap();
        store
            .put_authoritative("hfetch".into(), req.metadata.clone())
            .await
            .unwrap();
        const FILE: &str = "Some.Other.Name.2010.1080p/Some.Other.Name.2010.1080p.mkv";
        let fetched = named(
            "tfetch",
            "hfetch",
            "Some.Other.Name.2010.1080p",
            &[(FILE, 9 * GB)],
        );
        let tmdb = LoopbackTmdb::knowing(&[]).await;
        let app = scanning(&store, listing_of(&[fetched]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        let rec = store.get_torrent("hfetch".into()).await.expect("recorded");
        assert_eq!(rec.status, OwnedStatus::Pending);
        assert_eq!(rec.origin, Origin::Fetched);
        assert_eq!(
            placements(&rec),
            vec![(FILE.to_string(), film_placement(27205))]
        );
        let copy = store.get_owned("hfetch".into()).await.expect("a copy");
        assert_eq!(copy.request.imdb_id, "tt1375666");
        assert_eq!(copy.request.spoken_languages, req.spoken_languages);
        assert_eq!(copy.quality, Some(fetched_quality()));
        let movies = folders(&app, "Movies").await;
        assert!(
            movies.iter().any(|f| f.ends_with("[tmdbid-27205]")),
            "{movies:?}"
        );
    }

    /// Rule 50: a record the schema step carried with its files unread is placed the first time the
    /// scan reads its files. The title it held keeps its IMDB id, its copies take the quality it
    /// held, and its episodes become the ones its files are placed on.
    #[tokio::test]
    async fn an_unread_record_is_placed_when_its_files_are_first_read() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_owned(
                "hpack".into(),
                TitleCopy {
                    request: AcquireRequest {
                        imdb_id: "tt9999911".into(),
                        tmdb_id: 11,
                        kind: MediaKind::Series,
                        season: None,
                        episode: None,
                        original_language: Some("en".into()),
                        spoken_languages: None,
                        metadata: MediaMetadata {
                            title: "Some Show".into(),
                            year: Some("2019".into()),
                            media_type: MediaType::Show,
                            external_id: Some("tmdb:11".into()),
                        },
                    },
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![(1, 1)],
                    quality: Some(fetched_quality()),
                },
            )
            .await
            .unwrap();
        let pack = named(
            "tpack",
            "hpack",
            "Some.Show.S01.720p",
            &[
                ("Some.Show.S01.720p/Some.Show.S01E01.720p.mkv", GB),
                ("Some.Show.S01.720p/Some.Show.S01E02.720p.mkv", GB),
                ("Some.Show.S01.720p/Some.Show.S01E03.720p.mkv", GB),
            ],
        );
        let tmdb = LoopbackTmdb::knowing(&[SOME_SHOW]).await;
        let app = scanning(&store, listing_of(&[pack]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let rec = store.get_torrent("hpack".into()).await.expect("recorded");
        assert!(rec.files_read());
        assert_eq!(rec.status, OwnedStatus::Verified);
        let copy = store.get_owned("hpack".into()).await.expect("a copy");
        assert_eq!(copy.request.imdb_id, "tt9999911");
        assert_eq!(copy.provides, vec![(1, 1), (1, 2), (1, 3)]);
        assert_eq!(copy.quality, Some(fetched_quality()));
        assert_eq!(
            crate::vfs::test_support::season_file_names(&*app.vfs.read().await, "Season 01").len(),
            3
        );
    }

    /// The file of a Skyfall release that a person said is Inception.
    const MISNAMED: &str = "Skyfall.2012.1080p/Skyfall.2012.1080p.mkv";

    /// A person's correction of the file at `path`, of `bytes`, which DMM showed as Skyfall, to
    /// Inception, which it stores with its IMDB id and languages.
    fn to_inception(path: &str, bytes: u64) -> crate::corrections::Correction {
        crate::corrections::Correction {
            title: Some(crate::torrents::HeldTitle::from_request(
                &inception_request(),
            )),
            ..crate::corrections::fixtures::correction(
                path,
                bytes,
                film_placement(37724),
                film_placement(27205),
            )
        }
    }

    /// Torrent `id` (hash `hash`), the Skyfall release whose one file is `MISNAMED`, of `bytes`.
    fn misnamed_release(id: &str, hash: &str, bytes: u64) -> TorrentInfo {
        named(id, hash, "Skyfall.2012.1080p", &[(MISNAMED, bytes)])
    }

    /// The record of the corrected release `misnamed_release` once a lapsed re-add has turned its
    /// files back to unread (`TorrentRecord::name_files_as_listed`): it holds Inception, as the
    /// correction wrote it, and no file.
    fn lapsed_corrected_record() -> TorrentRecord {
        TorrentRecord {
            titles: vec![crate::torrents::HeldTitle::from_request(
                &inception_request(),
            )],
            files: Files::Unread {
                episodes: Vec::new(),
                quality: None,
            },
            ..crate::torrents::fixtures::added_directly(Vec::new(), Vec::new())
        }
    }

    /// Rule 6 of the re-match design: a copy whose files went back to unread is placed by its
    /// correction, and its file's name is not read.
    #[tokio::test]
    async fn a_lapsed_copy_whose_files_went_unread_is_placed_by_its_correction() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_torrent("hlapsed".into(), lapsed_corrected_record())
            .await
            .unwrap();
        store
            .put_corrections("hlapsed".into(), vec![to_inception(MISNAMED, 9 * GB)])
            .await
            .unwrap();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let listing = listing_of(&[misnamed_release("tlapsed", "hlapsed", 9 * GB)]);
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        let rec = store.get_torrent("hlapsed".into()).await.expect("kept");
        assert_eq!(
            placements(&rec),
            vec![(MISNAMED.to_string(), film_placement(27205))]
        );
        assert_eq!(
            rec.titles,
            vec![crate::torrents::HeldTitle::from_request(
                &inception_request()
            )]
        );
    }

    /// Rule 6 of the re-match design: a torrent whose record is gone, as when DMM forgot it, and
    /// which a scan that remembers nothing of it reads afresh, is recorded by the account mirror
    /// as its correction says.
    #[tokio::test]
    async fn a_torrent_the_mirror_adopts_again_is_placed_by_its_correction() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_corrections("hagain".into(), vec![to_inception(MISNAMED, 9 * GB)])
            .await
            .unwrap();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let listing = listing_of(&[misnamed_release("tagain", "hagain", 9 * GB)]);
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        let rec = store
            .get_torrent("hagain".into())
            .await
            .expect("recorded by the mirror");
        assert_eq!(rec.origin, Origin::AddedDirectly);
        assert_eq!(
            placements(&rec),
            vec![(MISNAMED.to_string(), film_placement(27205))]
        );
        assert_eq!(
            rec.titles,
            vec![crate::torrents::HeldTitle::from_request(
                &inception_request()
            )]
        );
    }

    /// Rule 6 of the re-match design and decision 1: a tick that cannot read the corrections table
    /// places no torrent, so none is placed by its name, nothing is written for it, and it logs
    /// no placing. The listings it read are kept, so the next tick that can read the corrections
    /// places them without asking the debrid service again, and with no wait for a TMDB retry.
    #[tokio::test]
    async fn a_tick_that_cannot_read_the_corrections_places_nothing() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_torrent("hlapsed".into(), lapsed_corrected_record())
            .await
            .unwrap();
        store.make_corrections_table_unreadable();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let listing = listing_of(&[
            misnamed_release("tlapsed", "hlapsed", 9 * GB),
            misnamed_release("tnew", "hnew", 9 * GB),
        ]);
        let info_calls = listing.info_calls.clone();
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        let (end, logs) = crate::test_log::capture_async(
            tracing::Level::INFO,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        done(end);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(!logs.contains("Placing the files of"), "{logs}");
        assert!(!logs.contains("new torrents placed"), "{logs}");
        assert_eq!(info_calls.lock().unwrap().len(), 2, "one read per torrent");
        assert!(
            !store
                .get_torrent("hlapsed".into())
                .await
                .unwrap()
                .files_read(),
            "nothing is written for a record whose files are to be placed"
        );
        assert!(
            store.get_torrent("hnew".into()).await.is_none(),
            "the mirror records nothing for a torrent the tick did not place"
        );
        assert!(state.tmdb_retry.is_empty(), "{:?}", state.tmdb_retry.keys());

        store.make_corrections_table_readable();
        for hash in ["hlapsed", "hnew"] {
            store
                .put_corrections(hash.into(), vec![to_inception(MISNAMED, 9 * GB)])
                .await
                .unwrap();
        }
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert_eq!(
            info_calls.lock().unwrap().len(),
            2,
            "the second tick places the listings the first one read"
        );
        for hash in ["hlapsed", "hnew"] {
            let rec = store.get_torrent(hash.into()).await.expect(hash);
            assert_eq!(
                placements(&rec),
                vec![(MISNAMED.to_string(), film_placement(27205))],
                "{hash}"
            );
        }
    }

    /// Rule 14 of the re-match design: the scan builds the tree with the files the tick's
    /// corrections name, each found in its torrent's listing as rule 3 finds it, so a corrected
    /// episode is served under the name DMM writes though episode files keep their own names. A
    /// tick that cannot read the corrections leaves the tree as it was, and does not serve that
    /// file under its own name.
    #[tokio::test]
    async fn a_scan_serves_a_corrected_episode_under_the_name_dmm_writes() {
        use crate::torrents::Placement;
        const FILE: &str = "Some.Show.S01.720p/Some.Show.S01E05.720p.mkv";
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_torrent(
                "hshow".into(),
                crate::torrents::fixtures::added_directly(
                    vec![crate::torrents::fixtures::show(11, "Some Show", "2019")],
                    vec![crate::torrents::fixtures::episode_file(
                        FILE,
                        GB,
                        11,
                        &[(1, 6)],
                    )],
                ),
            )
            .await
            .unwrap();
        store.make_corrections_table_unreadable();
        let tmdb = LoopbackTmdb::knowing(&[SOME_SHOW]).await;
        let listing = listing_of(&[named("tshow", "hshow", "Some.Show.S01.720p", &[(FILE, GB)])]);
        let app = scanning(&store, listing, &tmdb).await;
        save_episode_names(&app, crate::vfs::EpisodeNames::Original);
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert_eq!(folders(&app, "Shows").await, Vec::<String>::new());

        store.make_corrections_table_readable();
        // Corrected under Real-Debrid's path, which holds no torrent folder.
        store
            .put_corrections(
                "hshow".into(),
                vec![crate::corrections::fixtures::correction(
                    "Some.Show.S01E05.720p.mkv",
                    GB,
                    Placement::Episodes {
                        tmdb_id: 11,
                        episodes: vec![(1, 5)],
                    },
                    Placement::Episodes {
                        tmdb_id: 11,
                        episodes: vec![(1, 6)],
                    },
                )],
            )
            .await
            .unwrap();
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert_eq!(
            served_season_01(&app).await,
            ["Some Show (2019) - S01E06.mkv"]
        );
    }

    /// The hash of a release whose corrections row does not decode.
    const BROKEN: &str = "hbroken0beef";

    /// The hashes of every file `app`'s tree serves, sorted, each once.
    async fn served_hashes(app: &AppState) -> Vec<String> {
        fn walk(node: &crate::vfs::VfsNode, out: &mut Vec<String>) {
            match node {
                crate::vfs::VfsNode::Directory { children } => {
                    children.values().for_each(|child| walk(child, out))
                }
                crate::vfs::VfsNode::MediaFile { locator, .. } => out.push(locator.hash.clone()),
                _ => {}
            }
        }
        let mut hashes = Vec::new();
        walk(&app.vfs.read().await.root, &mut hashes);
        hashes.sort();
        hashes.dedup();
        hashes
    }

    /// Ruling 9: a release whose corrections row does not decode has none of its files placed, and
    /// is read by its name by nothing, while the other new torrents of the tick are placed. Its
    /// listing is kept, so later ticks ask the debrid service nothing more for it than for a
    /// torrent already listed, and the first tick that reads its row places it from that listing.
    /// The release is logged at warn once, by the first eight characters of its hash, and not on
    /// every tick.
    #[tokio::test]
    async fn a_release_whose_corrections_row_does_not_decode_is_placed_once_it_reads_again() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_corrections("hnew".into(), vec![to_inception(MISNAMED, 9 * GB)])
            .await
            .unwrap();
        store.put_raw_row("corrections", BROKEN, b"not a correction");
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let listing = listing_of(&[
            misnamed_release("tbroken", BROKEN, 9 * GB),
            misnamed_release("tnew", "hnew", 9 * GB),
        ]);
        let info_calls = listing.info_calls.clone();
        let reads = |id: &str| {
            info_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| *c == id)
                .count()
        };
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        let mut warnings = String::new();
        for _ in 0..3 {
            let (end, logs) = crate::test_log::capture_async(
                tracing::Level::WARN,
                scan_tick(&app, &mut state, &mut shutdown),
            )
            .await;
            done(end);
            warnings.push_str(&logs);
        }

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        let placed = store.get_torrent("hnew".into()).await.expect("placed");
        assert_eq!(
            placements(&placed),
            vec![(MISNAMED.to_string(), film_placement(27205))]
        );
        assert!(store.get_torrent(BROKEN.into()).await.is_none());
        assert_eq!((reads("tbroken"), reads("tnew")), (1, 1), "each read once");
        assert_eq!(warnings.matches("hbroken0").count(), 1, "{warnings}");
        assert!(!warnings.contains("hbroken0b"), "{warnings}");

        store
            .put_corrections(BROKEN.into(), vec![to_inception(MISNAMED, 9 * GB)])
            .await
            .unwrap();
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert_eq!(reads("tbroken"), 1, "placed from the listing kept");
        let rec = store
            .get_torrent(BROKEN.into())
            .await
            .expect("placed once its row reads");
        assert_eq!(
            placements(&rec),
            vec![(MISNAMED.to_string(), film_placement(27205))]
        );
    }

    /// A release that waited on a TMDB retry when its corrections row stopped decoding goes through
    /// the placing batch once, when its retry is due, and then leaves the retries: later ticks keep
    /// it from its listing with nothing placed, as any release whose row does not decode, so they
    /// log no placing for it, and the first tick that reads its row places it.
    #[tokio::test]
    async fn a_release_on_a_tmdb_retry_whose_corrections_row_does_not_decode_leaves_the_retries() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store.put_raw_row("corrections", BROKEN, b"not a correction");
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let release = misnamed_release("tbroken", BROKEN, 9 * GB);
        let listing = listing_of(std::slice::from_ref(&release));
        let info_calls = listing.info_calls.clone();
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());
        state
            .tmdb_retry
            .insert("tbroken".into(), (tokio::time::Instant::now(), release));

        let mut logs = String::new();
        for _ in 0..3 {
            let (end, tick) = crate::test_log::capture_async(
                tracing::Level::INFO,
                scan_tick(&app, &mut state, &mut shutdown),
            )
            .await;
            done(end);
            logs.push_str(&tick);
        }

        assert_eq!(logs.matches("Placing the files of").count(), 1, "{logs}");
        assert!(!state.tmdb_retry.contains_key("tbroken"));
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(
            info_calls.lock().unwrap().is_empty(),
            "no listing asked for"
        );
        assert!(store.get_torrent(BROKEN.into()).await.is_none());

        store
            .put_corrections(BROKEN.into(), vec![to_inception(MISNAMED, 9 * GB)])
            .await
            .unwrap();
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        let rec = store
            .get_torrent(BROKEN.into())
            .await
            .expect("placed once its row reads");
        assert_eq!(
            placements(&rec),
            vec![(MISNAMED.to_string(), film_placement(27205))]
        );
    }

    /// Ruling 9: the tree serves no file of a release whose corrections row does not decode,
    /// whether a record places its files or the release has no record and would be shown by its
    /// fallback, and serves every other torrent. The start-up build leaves it out too.
    #[tokio::test]
    async fn a_release_whose_corrections_row_does_not_decode_is_not_served() {
        const OTHER: &str = "hbroken1beef";
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_torrent(
                BROKEN.into(),
                crate::torrents::fixtures::added_directly(
                    vec![crate::torrents::fixtures::film(37724, "Skyfall", "2012")],
                    vec![crate::torrents::fixtures::film_file(
                        MISNAMED,
                        9 * GB,
                        37724,
                    )],
                ),
            )
            .await
            .unwrap();
        for hash in [BROKEN, OTHER] {
            store.put_raw_row("corrections", hash, b"not a correction");
        }
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, SOME_SHOW]).await;
        let pack = named(
            "tpack",
            "hpack",
            "Some.Show.S01.720p",
            &[("Some.Show.S01.720p/Some.Show.S01E01.720p.mkv", GB)],
        );
        let listing = listing_of(&[
            misnamed_release("tbroken", BROKEN, 9 * GB),
            misnamed_release("tother", OTHER, 9 * GB),
            pack.clone(),
        ]);
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert_eq!(served_hashes(&app).await, ["hpack"]);
        assert_eq!(folders(&app, "Movies").await, Vec::<String>::new());

        let restarted = scanning(&store, MockProvider::default(), &tmdb).await;
        let state = start_scan_state(&restarted).await;
        assert!(state.served_names.is_some(), "the start-up build ran");
        assert_eq!(served_hashes(&restarted).await, ["hpack"]);
    }

    /// The tree's fallback, which shows a torrent none of whose files is placed under a folder
    /// named from the torrent and each file under its own name, does not show a release that has
    /// corrections: a person said what its files are, and its names may say otherwise. A release
    /// with no corrections is still shown by it.
    #[tokio::test]
    async fn the_fallback_does_not_show_a_release_that_has_corrections() {
        let store = Store::in_memory();
        let app = app(
            store.clone(),
            Arc::new(MockProvider::default()),
            None,
            false,
        )
        .await;
        let unplaced = |info: TorrentInfo| ShownTorrent {
            fallback: fallback_of(&info, None),
            info,
            placed: nothing_placed(),
        };
        let plain = named(
            "tplain",
            "hplain",
            "Inception.2010.1080p",
            &[("Inception.2010.1080p/Inception.2010.1080p.mkv", 9 * GB)],
        );
        let corrections = crate::corrections::AllCorrections {
            by_hash: HashMap::from([(
                WAITING.to_string(),
                vec![to_inception("Skyfall.2012.1080p.mkv", 9 * GB)],
            )]),
            unreadable: Default::default(),
        };

        update_vfs(
            &app.vfs,
            &[
                unplaced(misnamed_release("twaiting", WAITING, 9 * GB)),
                unplaced(plain),
            ],
            &app.repair_manager,
            None,
            &store,
            crate::vfs::EpisodeNames::Original,
            &corrections,
        )
        .await
        .expect("the tree is built");

        assert_eq!(served_hashes(&app).await, ["hplain"]);
    }

    /// Decision 1 for a read that fails as a whole: a tick that cannot read the corrections table
    /// leaves a populated tree as it was, though its listing holds new torrents, and says so at
    /// warn once in the tick, not at each of its tree updates.
    #[tokio::test]
    async fn a_corrections_read_that_fails_as_a_whole_keeps_a_populated_tree() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SOME_SHOW]).await;
        let episode = |e: u32| {
            let path = format!("Some.Show.S01.720p/Some.Show.S01E{e:02}.720p.mkv");
            named(
                &format!("t{e}"),
                &format!("h{e}"),
                "Some.Show.S01.720p",
                &[(path.as_str(), GB)],
            )
        };
        let infos: Vec<TorrentInfo> = (1..=12).map(episode).collect();
        let all: Vec<&TorrentInfo> = infos.iter().collect();
        let app = scanning(&store, relisted(&infos, &all[..1], &all), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let built = app.vfs.read().await.root.clone();
        assert_eq!(served_hashes(&app).await, ["h1"]);

        store.make_corrections_table_unreadable();
        let (end, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        done(end);

        assert_eq!(app.vfs.read().await.root, built, "the tree is as it was");
        assert_eq!(
            logs.matches("leaving the tree as it was").count(),
            1,
            "{logs}"
        );
    }

    /// The hash of a release whose correction waits for a file's size.
    const WAITING: &str = "a1b2c3d4e5f6";

    /// The correction of the `WAITING` release, made under Real-Debrid's path, which holds no
    /// torrent folder, so it finds `MISNAMED` by its name and size.
    async fn with_waiting_correction(store: &Store) {
        store
            .put_corrections(
                WAITING.into(),
                vec![to_inception("Skyfall.2012.1080p.mkv", 9 * GB)],
            )
            .await
            .unwrap();
    }

    /// Rule 3 of the re-match design: TorBox lists a file at 0 bytes until it knows its size, so a
    /// correction made under Real-Debrid's path cannot find it yet. Nothing of the release is
    /// placed or recorded while it waits. Its listing is kept and read again on the backoff of the
    /// file-less refresh, not on every tick, and the correction decides once the size is listed.
    #[tokio::test]
    async fn a_release_whose_correction_waits_for_a_size_is_placed_once_the_size_is_listed() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        with_waiting_correction(&store).await;
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let no_size_yet = listing_of(&[misnamed_release("tmoved", WAITING, 0)]);
        let info_calls = no_size_yet.info_calls.clone();
        let app = scanning(&store, no_size_yet, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        for _ in 0..3 {
            done(scan_tick(&app, &mut state, &mut shutdown).await);
        }

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(store.get_torrent(WAITING.into()).await.is_none());
        assert_eq!(
            *info_calls.lock().unwrap(),
            vec!["tmoved".to_string()],
            "read once, not on every tick"
        );
        assert!(state.info_refresh.contains_key("tmoved"));

        // The refresh falls due once the debrid service lists the size.
        let sized = MockProvider {
            info_calls: info_calls.clone(),
            ..listing_of(&[misnamed_release("tmoved", WAITING, 9 * GB)])
        };
        let app = scanning(&store, sized, &tmdb).await;
        *state.info_refresh.get_mut("tmoved").unwrap() = tokio::time::Instant::now();
        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert_eq!(info_calls.lock().unwrap().len(), 2);
        let rec = store.get_torrent(WAITING.into()).await.expect("recorded");
        assert_eq!(
            placements(&rec),
            vec![(MISNAMED.to_string(), film_placement(27205))]
        );
    }

    /// Rule 3 of the re-match design: a release whose correction waits for a file's size costs the
    /// debrid service no more reads than a release listed with no file. Each is read when first
    /// listed and then on the same backoff, and a refresh that still finds the size missing logs
    /// at warn, naming the release by the first eight characters of its hash.
    #[tokio::test]
    async fn a_release_waiting_for_its_sizes_costs_no_more_reads_than_one_listed_with_no_files() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        with_waiting_correction(&store).await;
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let listing = listing_of(&[
            misnamed_release("tmoved", WAITING, 0),
            named(
                "tbare",
                "hbare",
                "Bare.Release",
                &[("Bare.Release/readme.nfo", 1_000)],
            ),
        ]);
        let info_calls = listing.info_calls.clone();
        let reads = |id: &str| {
            info_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| *c == id)
                .count()
        };
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        for _ in 0..3 {
            done(scan_tick(&app, &mut state, &mut shutdown).await);
        }
        assert_eq!((reads("tmoved"), reads("tbare")), (1, 1));
        let mut waiting: Vec<&String> = state.info_refresh.keys().collect();
        waiting.sort();
        assert_eq!(waiting, ["tbare", "tmoved"]);

        // Both refreshes fall due, and neither finds what it waits for.
        for due in state.info_refresh.values_mut() {
            *due = tokio::time::Instant::now();
        }
        let before = tokio::time::Instant::now();
        let (end, logs) = crate::test_log::capture_async(
            tracing::Level::WARN,
            scan_tick(&app, &mut state, &mut shutdown),
        )
        .await;
        done(end);

        assert_eq!((reads("tmoved"), reads("tbare")), (2, 2));
        for id in ["tmoved", "tbare"] {
            assert!(
                state.info_refresh[id] >= before + INFO_REFRESH_AFTER,
                "{id} waits an hour"
            );
        }
        assert!(
            logs.contains("a1b2c3d4") && logs.contains("waiting for its sizes"),
            "{logs}"
        );
        assert!(!logs.contains("a1b2c3d4e5"), "{logs}");

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!((reads("tmoved"), reads("tbare")), (2, 2));
        assert!(store.get_torrent(WAITING.into()).await.is_none());
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
    }

    /// A repair replacement of a release whose correction waits for a file's size is read once:
    /// the listing the tick read for it is the one it waits with.
    #[tokio::test]
    async fn a_repair_replacement_waiting_for_its_sizes_is_read_once() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        with_waiting_correction(&store).await;
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, INCEPTION]).await;
        let listing = listing_of(&[misnamed_release("tnew", WAITING, 0)]);
        let info_calls = listing.info_calls.clone();
        let app = scanning(&store, listing, &tmdb).await;
        let mut state = ScanState::new(HashMap::from([(
            "told".to_string(),
            (misnamed_release("told", WAITING, 0), nothing_placed()),
        )]));
        app.repair_manager
            .restore_repair_replacements(HashMap::from([("tnew".to_string(), "told".to_string())]))
            .await;

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert_eq!(*info_calls.lock().unwrap(), vec!["tnew".to_string()]);
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(store.get_torrent(WAITING.into()).await.is_none());
    }

    /// Rule 50 for the selection planners, which read only records whose files are read: a tick
    /// places two copies of a show carried with their files unread before it plans the slots, so
    /// the episode both hold gets its slot on the better copy in that same tick.
    #[tokio::test]
    async fn a_tick_places_unread_records_before_the_selection_planners_read_them() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let pack = |resolution: u16| TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt9999911".into(),
                tmdb_id: 11,
                kind: MediaKind::Series,
                season: None,
                episode: None,
                original_language: Some("en".into()),
                spoken_languages: None,
                metadata: MediaMetadata {
                    title: "Some Show".into(),
                    year: Some("2019".into()),
                    media_type: MediaType::Show,
                    external_id: Some("tmdb:11".into()),
                },
            },
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1)],
            quality: Some(crate::release::QualitySummary {
                cached: true,
                source_tier: 6_000,
                resolution,
                score: 1,
                unverified: false,
            }),
        };
        store.put_owned("h720".into(), pack(720)).await.unwrap();
        store.put_owned("h1080".into(), pack(1080)).await.unwrap();
        let low = named(
            "t720",
            "h720",
            "Some.Show.S01.720p",
            &[
                ("Some.Show.S01.720p/Some.Show.S01E01.720p.mkv", GB),
                ("Some.Show.S01.720p/Some.Show.S01E02.720p.mkv", GB),
            ],
        );
        let high = named(
            "t1080",
            "h1080",
            "Some.Show.S01.1080p",
            &[
                ("Some.Show.S01.1080p/Some.Show.S01E01.1080p.mkv", 2 * GB),
                ("Some.Show.S01.1080p/Some.Show.S01E03.1080p.mkv", 2 * GB),
            ],
        );
        let tmdb = LoopbackTmdb::knowing(&[SOME_SHOW]).await;
        let app = scanning(&store, listing_of(&[low, high]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        for hash in ["h720", "h1080"] {
            assert!(store.get_torrent(hash.into()).await.unwrap().files_read());
        }
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(11, 1, 1))
                .await
                .map(|slot| (slot.hash, slot.file_path)),
            Some((
                "h1080".to_string(),
                "Some.Show.S01.1080p/Some.Show.S01E01.1080p.mkv".to_string()
            )),
            "the episode both copies hold is served from the better one"
        );
    }

    /// A start reads the placements back from the records: the tree a restart serves is the tree
    /// the scan built, and its first tick asks TMDB nothing.
    #[tokio::test]
    async fn a_restart_shows_the_same_tree_and_asks_tmdb_nothing() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE, SOME_SHOW]).await;
        let pack = named(
            "tpack",
            "hpack",
            "Some.Show.S01.720p",
            &[
                ("Some.Show.S01.720p/Some.Show.S01E01.720p.mkv", GB),
                ("Some.Show.S01.720p/Some.Show.S01E02.720p.mkv", GB),
            ],
        );
        let first = scanning(&store, listing_of(&[bond_set(), pack.clone()]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&first, &mut state, &mut shutdown).await);
        assert!(!tmdb.searches().is_empty());
        let built = first.vfs.read().await.root.clone();

        tmdb.forget_requests();
        let restarted = scanning(&store, listing_of(&[bond_set(), pack]), &tmdb).await;
        let mut state = start_scan_state(&restarted).await;
        assert_eq!(restarted.vfs.read().await.root, built, "pre-populated");
        done(scan_tick(&restarted, &mut state, &mut shutdown).await);
        assert_eq!(restarted.vfs.read().await.root, built);
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
    }

    /// A start that cannot read the corrections table builds no tree, as a scan tick builds none
    /// then, so it neither says it pre-populated the tree nor takes a naming as served.
    #[tokio::test]
    async fn a_start_that_cannot_read_the_corrections_leaves_the_tree_empty() {
        let store = Store::in_memory();
        let pack = named(
            "tpack",
            "hpack",
            "Some.Show.S01.720p",
            &[("Some.Show.S01.720p/Some.Show.S01E01.720p.mkv", GB)],
        );
        store.put_infos(vec![("tpack".into(), pack)]).await.unwrap();
        store.make_corrections_table_unreadable();
        let app = app(
            store.clone(),
            Arc::new(MockProvider::default()),
            None,
            false,
        )
        .await;

        let (state, logs) =
            crate::test_log::capture_async(tracing::Level::INFO, start_scan_state(&app)).await;

        assert_eq!(state.served_names, None);
        assert!(holds_no_file(&app.vfs.read().await.root));
        assert!(logs.contains("the corrections could not be read"), "{logs}");
        assert!(!logs.contains("Pre-populated VFS"), "{logs}");
    }

    /// A listing that is `first` until `after()` returns, then `then`, with each torrent's file
    /// list from `infos`.
    fn relisted(
        infos: &[TorrentInfo],
        first: &[&TorrentInfo],
        then: &[&TorrentInfo],
    ) -> ListingSeq {
        let listing =
            |infos: &[&TorrentInfo]| infos.iter().map(|i| listed(&i.id, &i.hash)).collect();
        ListingSeq {
            inner: MockProvider {
                torrents: listing(then),
                torrent_info_by_id: infos.iter().map(|i| (i.id.clone(), i.clone())).collect(),
                ..Default::default()
            },
            listings: Mutex::new(VecDeque::from([Ok(listing(first))])),
        }
    }

    /// The set as a repair re-added it, under the new id `tnew`, its files listed as `files`.
    fn repaired_set(files: &[(&str, u64)]) -> TorrentInfo {
        named("tnew", "hset", "Bond.Collection.1080p", files)
    }

    /// Review focus 1: a repair re-adds the set under a new id. The replacement is shown with the
    /// placements the record holds, and nothing is searched again.
    #[tokio::test]
    async fn a_repair_replacement_keeps_its_placements() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let set = bond_set();
        let replacement = repaired_set(&[
            (SKYFALL_FILE, 9 * GB),
            (QUANTUM_FILE, 4 * GB),
            (CASINO_ROYALE_FILE, 20 * GB),
        ]);
        let app = scanning(
            &store,
            relisted(
                &[set.clone(), replacement.clone()],
                &[&set],
                &[&replacement],
            ),
            &tmdb,
        )
        .await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let placed = store.get_torrent("hset".into()).await.expect("recorded");
        assert!(placed.files_read());
        let movies = folders(&app, "Movies").await;

        tmdb.forget_requests();
        app.repair_manager
            .restore_repair_replacements(HashMap::from([("tnew".to_string(), "tset".to_string())]))
            .await;
        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(ids(&data), vec!["tnew"]);
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert_eq!(store.get_torrent("hset".into()).await, Some(placed));
        assert_eq!(folders(&app, "Movies").await, movies);
    }

    /// Review focus 1: a repair re-adds the set while TorBox lists no file of it, as a lapsed entry
    /// does. The record keeps every placement. Once the files are listed again they are shown as
    /// before, and nothing is searched.
    #[tokio::test]
    async fn a_lapsed_file_list_keeps_the_placements() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let set = bond_set();
        let lapsed = repaired_set(&[]);
        let app = scanning(
            &store,
            relisted(&[set.clone(), lapsed.clone()], &[&set], &[&lapsed]),
            &tmdb,
        )
        .await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let placed = store.get_torrent("hset".into()).await.expect("recorded");
        assert!(placed.files_read());
        let movies = folders(&app, "Movies").await;

        tmdb.forget_requests();
        app.repair_manager
            .restore_repair_replacements(HashMap::from([("tnew".to_string(), "tset".to_string())]))
            .await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(store.get_torrent("hset".into()).await, Some(placed.clone()));

        // The files are listed again, and the refresh of a torrent listing no video is due.
        let back = repaired_set(&[
            (SKYFALL_FILE, 9 * GB),
            (QUANTUM_FILE, 4 * GB),
            (CASINO_ROYALE_FILE, 20 * GB),
        ]);
        let app = AppState {
            provider: Arc::new(listing_of(&[back])),
            ..app
        };
        state
            .info_refresh
            .insert("tnew".into(), tokio::time::Instant::now());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert_eq!(store.get_torrent("hset".into()).await, Some(placed));
        assert_eq!(folders(&app, "Movies").await, movies);
    }

    /// Review focus 1: a file the debrid service lists only after the torrent was placed is
    /// placed when the list is read again: here a repair re-adds the set with a film more. Only
    /// that film is searched; the files placed before keep their placements.
    #[tokio::test]
    async fn a_file_that_appears_later_is_placed_then() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let two = named(
            "tset",
            "hset",
            "Bond.Collection.1080p",
            &[(SKYFALL_FILE, 9 * GB), (QUANTUM_FILE, 4 * GB)],
        );
        let three = repaired_set(&[
            (SKYFALL_FILE, 9 * GB),
            (QUANTUM_FILE, 4 * GB),
            (CASINO_ROYALE_FILE, 20 * GB),
        ]);
        let app = scanning(
            &store,
            relisted(&[two.clone(), three.clone()], &[&two], &[&three]),
            &tmdb,
        )
        .await;
        let mut state = ScanState::new(HashMap::new());
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(
            placements(&store.get_torrent("hset".into()).await.expect("recorded")),
            vec![
                (SKYFALL_FILE.to_string(), film_placement(37724)),
                (QUANTUM_FILE.to_string(), film_placement(10764)),
            ]
        );

        tmdb.forget_requests();
        app.repair_manager
            .restore_repair_replacements(HashMap::from([("tnew".to_string(), "tset".to_string())]))
            .await;
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        let mut searched = tmdb.searches();
        searched.dedup();
        assert_eq!(searched, ["Casino Royale"]);
        let rec = store.get_torrent("hset".into()).await.expect("recorded");
        assert_eq!(
            placements(&rec),
            vec![
                (SKYFALL_FILE.to_string(), film_placement(37724)),
                (QUANTUM_FILE.to_string(), film_placement(10764)),
                (CASINO_ROYALE_FILE.to_string(), film_placement(36557)),
            ]
        );
        let movies = folders(&app, "Movies").await;
        assert!(
            movies.iter().any(|f| f.ends_with("[tmdbid-36557]")),
            "{movies:?}"
        );
    }

    /// Ruling 9: a torrent DMM removed that the listing still shows within its lag is not placed
    /// afresh: no search, no record, and nothing shown of it.
    #[tokio::test]
    async fn a_torrent_dmm_just_removed_is_not_placed_afresh() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .mark_hashes_removed(vec!["hset".into()], crate::now_unix_secs())
            .await
            .unwrap();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let app = scanning(&store, listing_of(&[bond_set()]), &tmdb).await;
        let mut state = ScanState::new(HashMap::new());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(store.get_torrent("hset".into()).await.is_none());
        assert!(folders(&app, "Movies").await.is_empty());
        assert!(folders(&app, "Shows").await.is_empty());
    }

    /// Ruling 9 on the refresh of a listing with no video: the set DMM just removed listed no file
    /// when the scan last read it, and lists its files again while the listing still shows it. Its
    /// files are not placed afresh: no search, no record, and nothing of it is shown.
    #[tokio::test]
    async fn a_torrent_dmm_just_removed_is_not_placed_afresh_when_its_files_come_back() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .mark_hashes_removed(vec!["hset".into()], crate::now_unix_secs())
            .await
            .unwrap();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let app = scanning(&store, listing_of(&[bond_set()]), &tmdb).await;
        let lapsed = named("tset", "hset", "Bond.Collection.1080p", &[]);
        let mut state = ScanState::new(HashMap::from([(
            "tset".to_string(),
            (lapsed, nothing_placed()),
        )]));
        state
            .info_refresh
            .insert("tset".into(), tokio::time::Instant::now());

        done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(store.get_torrent("hset".into()).await.is_none());
        assert!(folders(&app, "Movies").await.is_empty());
        assert!(folders(&app, "Shows").await.is_empty());
    }

    /// Ruling 9 on a repair replacement: a repair re-adds the set DMM just removed, and the new id
    /// lists a film more. Nothing is placed afresh: no search and no record, and the set is shown
    /// as the scan remembers it.
    #[tokio::test]
    async fn a_repair_replacement_of_a_torrent_dmm_just_removed_is_not_placed_afresh() {
        use crate::torrents::fixtures::{film, film_file};
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .mark_hashes_removed(vec!["hset".into()], crate::now_unix_secs())
            .await
            .unwrap();
        let tmdb = LoopbackTmdb::knowing(&[SKYFALL, QUANTUM, CASINO_ROYALE]).await;
        let three = repaired_set(&[
            (SKYFALL_FILE, 9 * GB),
            (QUANTUM_FILE, 4 * GB),
            (CASINO_ROYALE_FILE, 20 * GB),
        ]);
        let app = scanning(&store, listing_of(&[three]), &tmdb).await;
        let two = named(
            "tset",
            "hset",
            "Bond.Collection.1080p",
            &[(SKYFALL_FILE, 9 * GB), (QUANTUM_FILE, 4 * GB)],
        );
        let remembered = crate::torrents::Placed {
            titles: vec![
                film(37724, "Skyfall", "2012"),
                film(10764, "Quantum of Solace", "2008"),
            ],
            files: vec![
                film_file(SKYFALL_FILE, 9 * GB, 37724),
                film_file(QUANTUM_FILE, 4 * GB, 10764),
            ],
        };
        let mut state = ScanState::new(HashMap::from([("tset".to_string(), (two, remembered))]));
        app.repair_manager
            .restore_repair_replacements(HashMap::from([("tnew".to_string(), "tset".to_string())]))
            .await;

        let data = done(scan_tick(&app, &mut state, &mut shutdown).await);

        assert_eq!(ids(&data), vec!["tnew"]);
        assert!(tmdb.searches().is_empty(), "{:?}", tmdb.searches());
        assert!(store.get_torrent("hset".into()).await.is_none());
        let movies = folders(&app, "Movies").await;
        for (id, shown) in [(37724, true), (10764, true), (36557, false)] {
            assert_eq!(
                movies
                    .iter()
                    .any(|f| f.ends_with(&format!("[tmdbid-{id}]"))),
                shown,
                "{id}: {movies:?}"
            );
        }
    }

    /// A provider whose first listing runs `removal` before it returns `inner`'s listing, as the
    /// reconcile job can while a scan tick's listing is under way, so that listing predates the
    /// removal.
    struct RemovalDuringListing {
        inner: MockProvider,
        removal: tokio::sync::Mutex<
            Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
        >,
    }
    impl std::fmt::Debug for RemovalDuringListing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RemovalDuringListing")
                .finish_non_exhaustive()
        }
    }
    #[async_trait::async_trait]
    impl DebridProvider for RemovalDuringListing {
        fn name(&self) -> &'static str {
            "removal-during-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            let removal = self.removal.lock().await.take();
            if let Some(removal) = removal {
                removal.await;
            }
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(
            &self,
            magnet: &str,
        ) -> Result<crate::rd_client::AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, t: &str, f: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(t, f).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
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

    /// One reconcile run now, over a provider that lists `t7` and records its deletes in `deleted`.
    async fn reconcile_now(store: &Store, tmdb: Arc<TmdbClient>, deleted: Arc<Mutex<Vec<String>>>) {
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t7", "h7")],
            deleted,
            ..Default::default()
        });
        let engine = super::test_support::test_engine(
            provider.clone(),
            store.clone(),
            Arc::new(crate::scraper::MockScraper::default()),
            None,
            tmdb.clone(),
        )
        .await;
        let idle = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let run = WatchlistRun {
            now: crate::now_unix_secs(),
            config: &super::test_support::default_config(),
            gate: &crate::account_move::RunGate::default(),
        };
        reconcile_wanted(
            &engine,
            &provider,
            &tmdb,
            store,
            &idle,
            Duration::from_secs(300),
            run,
        )
        .await;
    }

    /// Film 7 is on no list and past its delay. The reconcile job removes it while a scan tick's
    /// listing is under way, so that tick works from a listing that still holds the deleted
    /// torrent: it records nothing for the film. The user then adds the same torrent back. The
    /// next tick, whose listing was fetched after the removal's lag window (the removal mark is
    /// moved back past it here, as time passing would), records it and puts the film on the
    /// designated user's list, and the next reconcile run keeps it.
    #[tokio::test]
    async fn a_title_added_back_after_its_removal_is_kept_and_its_ghost_is_not_recorded() {
        let (_tx, mut shutdown) = tokio::sync::watch::channel(false);
        let store = Store::in_memory();
        store
            .put_user(crate::users::UserRecord {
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
        store
            .put_owned("h7".into(), movie_record(7, OwnedStatus::Verified, 1080))
            .await
            .unwrap();
        // Its files are read: the list rule leaves a torrent in the account whose files are unread.
        store
            .update_torrent("h7".into(), |rec| {
                rec.files =
                    crate::torrents::Files::Read(vec![crate::torrents::fixtures::film_file(
                        "Film.Seven.2001.mkv",
                        1,
                        7,
                    )]);
                true
            })
            .await
            .unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 7)], 0)
            .await
            .unwrap();
        let film = info("t7", "h7", &[("Film.Seven.2001.mkv", 1)]);
        store
            .put_infos(vec![("t7".into(), film.clone())])
            .await
            .unwrap();
        let deleted = Arc::new(Mutex::new(Vec::new()));
        let tmdb = Arc::new(TmdbClient::offline().await);
        let removal = {
            let (store, tmdb, deleted) = (store.clone(), tmdb.clone(), deleted.clone());
            Box::pin(async move { reconcile_now(&store, tmdb, deleted).await })
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(RemovalDuringListing {
            inner: MockProvider {
                torrents: vec![listed("t7", "h7")],
                ..Default::default()
            },
            removal: tokio::sync::Mutex::new(Some(removal)),
        });
        let app = super::test_support::test_app(store.clone(), provider, None, false).await;
        let seen = HashMap::from([("t7".to_string(), (film, movie_meta(7)))]);
        let mut state = state_knowing(seen);

        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert_eq!(*deleted.lock().unwrap(), vec!["t7".to_string()], "removed");
        assert!(
            store.get_owned("h7".into()).await.is_none(),
            "the ghost is not recorded"
        );
        assert!(store.all_list_entries().await.is_empty());
        assert!(store.all_leaving().await.is_empty(), "cleared on removal");

        let removed_at = store.removed_hashes().await["h7"];
        store
            .mark_hashes_removed(
                vec!["h7".into()],
                removed_at.saturating_sub(MIRROR_REMOVAL_LAG_SECS + 1),
            )
            .await
            .unwrap();
        done(scan_tick(&app, &mut state, &mut shutdown).await);
        assert!(store.get_owned("h7".into()).await.is_some(), "added back");
        let entries: Vec<_> = store
            .all_list_entries()
            .await
            .into_iter()
            .map(|e| (e.user_id, e.tmdb_id, e.origin))
            .collect();
        assert_eq!(
            entries,
            vec![(
                "admin1".to_string(),
                7,
                crate::watchlist::EntryOrigin::DirectAdd
            )]
        );

        reconcile_now(&store, tmdb, deleted.clone()).await;
        assert_eq!(*deleted.lock().unwrap(), vec!["t7".to_string()], "kept");
        assert!(store.get_owned("h7".into()).await.is_some());
    }
}
