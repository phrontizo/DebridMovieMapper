//! The reading job (rules 1 to 8 of the design
//! `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`): it reads the sound and
//! subtitle tracks of the library's files that nobody has read, a few at a time, and stores them
//! (`Store::put_reading`). It adds, deletes and replaces nothing. What the tracks mean is
//! `languages.rs`.

use crate::acquire::{lang_req, TrackRead};
use crate::app_state::AppState;
use crate::config::AudioReq;
use crate::keeping::TitleKey;
use crate::languages::{files_to_read, files_to_see, judge, Reading, Readings, Standing, Why};
use crate::rd_client::TorrentInfo;
use crate::scraper::MediaKind;
use crate::store::AcquireRequest;
use crate::tasks::media_type_of;
use crate::tmdb_client::TitleDetails;
use crate::torrents::{Origin, TitleRef, TorrentRecord};
use crate::upgrade::LanguageBackfill;
use crate::vfs::{emittable_video_files, locator_for_selected, MediaType};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tracing::{debug, info, warn};

/// How often the scheduler runs [`run_once`].
pub const RUN_EVERY: Duration = Duration::from_secs(900);

/// How many files one run asks the debrid service for at most, whatever came of each.
pub const FILES_PER_RUN: usize = 30;

/// How many tries with no answer a file has before it waits [`WAIT_SECS`] between tries.
const TRIES_BEFORE_A_WAIT: u32 = 3;

/// How long a file waits for its next try after [`TRIES_BEFORE_A_WAIT`] of them.
const WAIT_SECS: u64 = 86_400;

/// How many files that already gave no answer [`TRIES_BEFORE_A_WAIT`] times one run asks for. Fewer
/// than [`SILENT_FILES_END_A_RUN`], so that such files alone never end a run, however many they are.
const RETRIES_PER_RUN: u32 = 2;

/// For how long after a busy answer a file that had more than [`TRIES_BEFORE_A_WAIT`] of them goes
/// behind every other. Then it has a try again, so one that was asked for while the service was
/// throttling is read soon after. Each further busy answer doubles it, up to [`WAIT_SECS`], so that
/// several files that are always busy do not end every run.
const BUSY_SECS: u64 = 3_600;

/// For how long a file has to give no answer before the job's log line counts it (ruling 72 of the
/// points plan).
const SILENT_SECS: u64 = 7 * 86_400;

/// How many files in a row with no answer end a run: the service, or the way to it, is out then.
const SILENT_FILES_END_A_RUN: u32 = 3;

/// How many reads in a row, each in a run of its own, must find nothing to parse in a file before
/// it is stored as one with no tracks. One failed request inside the probe can look the same.
const READS_OF_AN_UNPARSED_FILE: u32 = 3;

/// The files that were tried and not read, for their languages or for their picture alone, by
/// lowercased hash and path. Kept in memory, so a restart forgets them.
#[derive(Default)]
pub struct Tries(Mutex<HashMap<(String, String), Tried>>);

/// How a file's tries went.
#[derive(Clone, Copy, Default)]
struct Tried {
    /// How many gave no answer (rule 6).
    no_answer: u32,
    /// When the last of those was.
    at: u64,
    /// When the first of those was that no answer came after.
    since: Option<u64>,
    /// How many of the last reads in a row found nothing to parse. A try with no answer sets it
    /// back to 0.
    unparsed: u32,
    /// How many were answered with busy. A 429 can be about this file alone, and it ends the run,
    /// so the file goes behind those not asked yet.
    busy: u32,
    /// When the last of those was.
    busy_at: u64,
}

impl Tries {
    fn all(&self) -> MutexGuard<'_, HashMap<(String, String), Tried>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How the file's tries went.
    fn of(&self, hash: &str, path: &str) -> Tried {
        self.all()
            .get(&(hash.to_string(), path.to_string()))
            .copied()
            .unwrap_or_default()
    }

    /// How many tries of the file gave no answer, for the order and the waits. It is 0 for a file
    /// whose last read found nothing to parse, which did answer: those tries neither move it back
    /// nor make it wait. They count again after another try with no answer.
    fn count(&self, hash: &str, path: &str) -> u32 {
        let tried = self.of(hash, path);
        if tried.unparsed > 0 {
            0
        } else {
            tried.no_answer
        }
    }

    /// The file's place in the order, the lowest first: its tries with no answer ([`Self::count`])
    /// and its busy answers.
    fn place(&self, hash: &str, path: &str) -> u32 {
        self.count(hash, path)
            .saturating_add(self.of(hash, path).busy)
    }

    /// Whether the file has been busy so often, and so lately, that it goes behind every other
    /// ([`unread`]).
    fn is_too_busy(&self, hash: &str, path: &str, now: u64) -> bool {
        let tried = self.of(hash, path);
        let Some(further) = tried.busy.checked_sub(TRIES_BEFORE_A_WAIT + 1) else {
            return false;
        };
        let doubled = 2u64.saturating_pow(further);
        let waits = BUSY_SECS.saturating_mul(doubled).min(WAIT_SECS);
        now.saturating_sub(tried.busy_at) < waits
    }

    /// Whether the file is waiting out the day after its last try with no answer.
    fn waits(&self, hash: &str, path: &str, now: u64) -> bool {
        self.count(hash, path) >= TRIES_BEFORE_A_WAIT
            && now.saturating_sub(self.of(hash, path).at) < WAIT_SECS
    }

    /// Whether every try of the file has given no answer for a week.
    fn silent_for_a_week(&self, hash: &str, path: &str, now: u64) -> bool {
        let since = self.of(hash, path).since;
        since.is_some_and(|since| now >= since.saturating_add(SILENT_SECS))
    }

    /// Count a try at `now` that gave no answer.
    fn note(&self, hash: &str, path: &str, now: u64) {
        let mut all = self.all();
        let tried = all.entry((hash.to_string(), path.to_string())).or_default();
        *tried = Tried {
            no_answer: tried.no_answer.saturating_add(1),
            at: now,
            since: tried.since.or(Some(now)),
            unparsed: 0,
            ..*tried
        };
    }

    /// Count a read that found nothing to parse, and return how many did in a row.
    fn note_unparsed(&self, hash: &str, path: &str) -> u32 {
        let mut all = self.all();
        let tried = all.entry((hash.to_string(), path.to_string())).or_default();
        tried.since = None;
        tried.unparsed = tried.unparsed.saturating_add(1);
        tried.unparsed
    }

    /// Count a busy answer, which moves the file back in the order ([`Self::place`]) and does
    /// nothing else.
    fn note_busy(&self, hash: &str, path: &str, now: u64) {
        let mut all = self.all();
        let tried = all.entry((hash.to_string(), path.to_string())).or_default();
        tried.busy = tried.busy.saturating_add(1);
        tried.busy_at = now;
    }

    /// Forget the file, which was read.
    fn forget(&self, hash: &str, path: &str) {
        self.all().remove(&(hash.to_string(), path.to_string()));
    }
}

/// A file to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DueFile {
    /// The torrent's hash, in lower case.
    pub hash: String,
    pub path: String,
    pub bytes: u64,
    /// The title the file is placed on.
    pub kind: MediaKind,
    pub tmdb_id: u64,
    pub read_for: Group,
}

/// The files to read, in the order to read them (rules 1 to 3, 5 and 6): those of [`unread`] that
/// their torrent serves. `serving` is `tasks::serving_torrents`, which leaves out a torrent that is
/// hidden or not finished. A file its torrent does not list under the path in the record has no
/// address to read it by, so it is left out as well. Every key is a lowercased hash.
pub(crate) fn due_files(
    records: &[(String, TorrentRecord)],
    readings: &Readings,
    serving: &HashMap<String, &TorrentInfo>,
    leaving: &HashSet<TitleKey>,
    unreadable_corrections: &HashSet<String>,
    tries: &Tries,
    now: u64,
) -> Vec<DueFile> {
    unread(
        records,
        readings,
        leaving,
        unreadable_corrections,
        tries,
        now,
    )
    .into_iter()
    .filter_map(|(hash, path, title, read_for)| {
        let listed = emittable_video_files(serving.get(&hash)?)
            .into_iter()
            .find(|f| f.path == path)?;
        Some(DueFile {
            hash,
            path: listed.path.clone(),
            bytes: listed.bytes,
            kind: title.kind,
            tmdb_id: title.tmdb_id,
            read_for,
        })
    })
    .collect()
}

/// What the records alone say is to be read: the lowercased hash, the path and the title of each
/// file the job still has to read, and what for, unless its title is leaving, its release's
/// corrections cannot be read, or it waits for its next try.
///
/// The ones due for their languages come first (rule 16 of the points design), but for one that
/// gave [`TRIES_BEFORE_A_WAIT`] times no answer or a busy one: that one goes behind the ones due
/// for their picture, which it would otherwise keep unread by ending every run. Within each, a file
/// with fewer such tries comes first ([`Tries::place`]), then, of those due for their languages, the
/// ones of torrents added by hand, and then those of the torrent that came to the library last.
///
/// The ones due for their sound alone come after all these, also after one that waited out the day
/// after its last try, then the ones whose DD+ may be Atmos, and then the ones that may hide a
/// commentary or their picture. Only a file that was busy again and again goes among the last ones, by its tries, for an hour or more after the last
/// time ([`Tries::is_too_busy`]): it would end every run before it reached them.
fn unread<'a>(
    records: &'a [(String, TorrentRecord)],
    readings: &Readings,
    leaving: &HashSet<TitleKey>,
    unreadable_corrections: &HashSet<String>,
    tries: &Tries,
    now: u64,
) -> Vec<(String, &'a str, TitleRef, Group)> {
    let mut unread = Vec::new();
    for file in still_to_read(records, readings, leaving, unreadable_corrections) {
        let StillToRead {
            hash,
            record,
            path,
            title,
            read_for,
        } = file;
        if tries.waits(&hash, path, now) {
            continue;
        }
        let place = tries.place(&hash, path);
        let is_too_busy = tries.is_too_busy(&hash, path, now);
        let group = if is_too_busy {
            Group::NotWaitedFor
        } else if place >= TRIES_BEFORE_A_WAIT {
            read_for.max(Group::Picture)
        } else {
            read_for
        };
        let order = (
            group,
            place,
            is_too_busy,
            read_for,
            read_for == Group::Languages && record.origin == Origin::Fetched,
            Reverse(record.in_library_since()),
        );
        unread.push((order, (hash, path, title, read_for)));
    }
    unread.sort_by_key(|(order, _)| *order);
    unread.into_iter().map(|(_, file)| file).collect()
}

/// What a file is read for, in the order of [`unread`]. One that was tried in vain stands in a later
/// group than its own. The sound comes after the first two for any points: comparisons wait for
/// those whatever the points are, and for the sound only while its points can make a difference
/// (rules 19 and 40 of the points design), as for whether DD+ is Atmos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    /// The job reads it for them ([`files_to_read`]) and it has no reading.
    Languages,
    /// It has no reading of its picture, and is not due for its languages.
    Picture,
    /// It was read for its picture and not for its sound.
    Sound,
    /// It was read for its sound before DMM read whether DD+ is Atmos, and has a track of it
    /// ([`Reading::may_hide_atmos`]).
    Atmos,
    /// It was read for all these, before DMM read which sound track is a commentary and the picture of
    /// an HEVC stream, and may hide one of the two ([`files_to_see`]). No comparison waits for it.
    NotWaitedFor,
}

/// A file the job still has to read, by what the records alone say.
struct StillToRead<'a> {
    /// The torrent's hash, in lower case.
    hash: String,
    record: &'a TorrentRecord,
    path: &'a str,
    /// The title the file is placed on.
    title: TitleRef,
    read_for: Group,
}

/// The files of [`unread`] in no order, with those that wait for their next try.
fn still_to_read<'a>(
    records: &'a [(String, TorrentRecord)],
    readings: &Readings,
    leaving: &HashSet<TitleKey>,
    unreadable_corrections: &HashSet<String>,
) -> Vec<StillToRead<'a>> {
    let mut files = Vec::new();
    for (hash, record) in records {
        let hash = hash.to_ascii_lowercase();
        if unreadable_corrections.contains(&hash) {
            continue;
        }
        let read = readings.get(&hash);
        let for_languages = files_to_read(record, read);
        // A file with no reading is among these too, so they are all the files to read.
        for file in files_to_see(record, read) {
            let Some(title) = file.placement.title() else {
                continue;
            };
            if leaving.contains(&(media_type_of(title.kind), title.tmdb_id)) {
                continue;
            }
            let read_for = match reading_of(readings, &hash, &file.path) {
                None if for_languages.iter().any(|f| f.path == file.path) => Group::Languages,
                None => Group::Picture,
                Some(known) if known.video.is_none() => Group::Picture,
                Some(known) if !known.sound_read => Group::Sound,
                Some(known) if known.may_hide_atmos(&file.path) => Group::Atmos,
                Some(_) => Group::NotWaitedFor,
            };
            files.push(StillToRead {
                hash: hash.clone(),
                record,
                path: &file.path,
                title,
                read_for,
            });
        }
    }
    files
}

/// What was read from the file `path` of the release `hash`, in lower case, when that decodes.
fn reading_of<'a>(readings: &'a Readings, hash: &str, path: &str) -> Option<&'a Reading> {
    readings.get(hash)?.get(path)?.as_ref()
}

/// Read up to [`FILES_PER_RUN`] of the library's files that nobody has read, one after another, and
/// store their tracks and their video. Returns how many were read.
///
/// It holds `AppState::run_gate` for reading and ends at the next file while a switch to another
/// debrid account waits. It does nothing before setup is finished, while no provider or no TMDB key
/// is set, when the records, the lists or the corrections cannot be read, or on a suspect empty
/// listing. It lists the account only when the records say a file is to be read. A file that gives
/// no answer is asked for once a run and noted in `tries`, and of those that gave none three times
/// before a run asks for [`RETRIES_PER_RUN`]. Three with no answer in a row end the run, and so does
/// a service or a CDN that throttles, which only moves the file it was asked for behind those not
/// asked yet. A file that cannot be parsed is stored with no tracks once three runs in a
/// row found that. The files are read by the probe and not through WebDAV, so they never count as
/// playback (`AppState::read_activity`), and the run waits for no idle library: it deletes nothing.
pub async fn run_once(app: &AppState, tries: &Tries) -> usize {
    run_once_with(app, tries, |tmdb_id, media_type| {
        app.tmdb_client.details(tmdb_id, media_type)
    })
    .await
}

/// [`run_once`] with `fetch_details` as TMDB.
async fn run_once_with<F, Fut>(app: &AppState, tries: &Tries, fetch_details: F) -> usize
where
    F: Fn(u64, MediaType) -> Fut,
    Fut: Future<Output = Result<TitleDetails, reqwest::Error>>,
{
    let _run = app.run_gate.run().await;
    if app.store.setup_finished_at().await.is_none() || !app.connections.ready_to_run() {
        return 0;
    }
    let config = app.config.get();
    let prefs = &config.acquisition.prefs;
    let records = match app.store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!("languages: the records could not be read ({e}); trying again at the next run");
            return 0;
        }
    };
    let leaving: HashSet<TitleKey> = match app.store.list_snapshot().await {
        Ok(lists) => crate::keeping::listed_and_leaving(&lists)
            .1
            .into_keys()
            .collect(),
        Err(e) => {
            warn!("languages: the lists could not be read ({e}); trying again at the next run");
            return 0;
        }
    };
    let unreadable = match app.store.try_all_corrections().await {
        Ok(corrections) => corrections.unreadable,
        Err(e) => {
            warn!(
                "languages: the corrections could not be read ({e}); trying again at the next run"
            );
            return 0;
        }
    };
    let readings = match app.store.try_all_readings().await {
        Ok(readings) => readings,
        Err(e) => {
            warn!("languages: the readings could not be read ({e}); trying again at the next run");
            return 0;
        }
    };
    let now = crate::now_unix_secs();
    if unread(&records, &readings, &leaving, &unreadable, tries, now).is_empty() {
        return 0;
    }
    let listing = match app.provider.get_torrents().await {
        Ok(listing) => listing,
        Err(e) => {
            warn!("languages: the account could not be listed ({e}); trying again at the next run");
            return 0;
        }
    };
    if crate::tasks::listing_is_suspect(&app.store, &listing).await {
        warn!("languages: the account's listing is empty while the library is not; trying again at the next run");
        return 0;
    }
    let infos = match app.store.try_all_infos().await {
        Ok(infos) => infos,
        Err(e) => {
            warn!(
                "languages: the file lists could not be read ({e}); trying again at the next run"
            );
            return 0;
        }
    };
    let hidden = app.repair_manager.hidden_torrent_ids().await;
    // A cached file list whose torrent id is no longer listed, or is hidden, would only give an
    // address that no longer resolves.
    let ids: HashSet<&str> = listing
        .iter()
        .filter(|t| !hidden.contains(&t.id))
        .map(|t| t.id.as_str())
        .collect();
    let serving = crate::tasks::serving_torrents(
        &listing,
        &hidden,
        infos.values().filter(|i| ids.contains(i.id.as_str())),
    );
    let due = due_files(
        &records,
        &readings,
        &serving,
        &leaving,
        &unreadable,
        tries,
        now,
    );

    let mut titles = TitleLanguages {
        app,
        records: records
            .iter()
            .map(|(hash, record)| (hash.to_ascii_lowercase(), record))
            .collect(),
        backfill: LanguageBackfill::new(fetch_details),
        fetched: HashMap::new(),
    };
    let move_waits = || {
        let waits = app.run_gate.switch_waiting();
        if waits {
            debug!("languages: a switch to another debrid account waits; the run ends here");
        }
        waits
    };
    // How many of the files were read for all that DMM read of a file before it read whether DD+ is
    // Atmos, which sound track is a commentary and what an HEVC stream says of its picture.
    let mut to_read_again = (due.iter())
        .filter(|file| file.read_for >= Group::Atmos)
        .count();
    let mut still_due = due.len() - to_read_again;
    let (mut asked, mut read) = (0, 0);
    let (mut wrong_sound, mut no_subtitles, mut no_picture) = (0, 0, 0);
    let mut silent_in_a_row = 0;
    // How many files that gave no answer often enough to wait a day it asked for again.
    let mut retried = 0;
    // Set once a file tried in this run has given no answer for a week.
    let mut long_silent = false;
    let note_try = |file: &DueFile| {
        tries.note(&file.hash, &file.path, now);
        tries.silent_for_a_week(&file.hash, &file.path, now)
    };
    for file in &due {
        if asked == FILES_PER_RUN || move_waits() {
            break;
        }
        let Some(locator) = serving
            .get(&file.hash)
            .and_then(|info| locator_for_selected(info, &file.hash, &file.path))
        else {
            continue;
        };
        // Only the title's own sound needs the title's languages, and only a file with no reading,
        // which is judged by them from now on. One due for its picture alone is read without them
        // when TMDB refuses its title (ruling 42 of the points plan).
        let known = reading_of(&readings, &file.hash, &file.path);
        let request = if prefs.audio == AudioReq::Original && known.is_none() {
            match titles.request(file).await {
                Err(NoLanguages::Refused) if file.read_for != Group::Languages => {
                    titles.recorded(file).ok_or(NoLanguages::NotNow)
                }
                answer => answer,
            }
        } else {
            titles.recorded(file).ok_or(NoLanguages::NotNow)
        };
        let request = match request {
            Ok(request) => request,
            Err(NoLanguages::NotNow) => continue,
            Err(NoLanguages::Refused) => {
                long_silent |= note_try(file);
                continue;
            }
        };
        // TMDB may have taken longer over the title than a switch waits.
        if move_waits() {
            break;
        }
        if tries.count(&file.hash, &file.path) >= TRIES_BEFORE_A_WAIT {
            if retried == RETRIES_PER_RUN {
                continue;
            }
            retried += 1;
        }
        asked += 1;
        let mut answer = app.engine.read_tracks(&locator, file.bytes).await;
        if answer == TrackRead::Unparsed
            && tries.note_unparsed(&file.hash, &file.path) >= READS_OF_AN_UNPARSED_FILE
        {
            answer = app.engine.store_unparsed(&locator, file.bytes).await;
            // The file keeps the languages it had.
            if let (TrackRead::Read(probed), Some(known)) = (&mut answer, known) {
                probed.tracks.clone_from(&known.tracks);
            }
        }
        match answer {
            TrackRead::Read(probed) => {
                tries.forget(&file.hash, &file.path);
                silent_in_a_row = 0;
                read += 1;
                match file.read_for {
                    Group::Atmos | Group::NotWaitedFor => to_read_again -= 1,
                    _ => still_due -= 1,
                }
                no_picture += usize::from(probed.video.picture.is_none());
                let unknown = app.engine.audio_unchecked(prefs, &request);
                match judge(&probed.tracks, &lang_req(prefs, &request), unknown) {
                    Standing::WrongSound => wrong_sound += 1,
                    Standing::Unchecked(Why::Subtitles) => no_subtitles += 1,
                    _ => {}
                }
            }
            TrackRead::Unparsed => silent_in_a_row = 0,
            TrackRead::NoAnswer => {
                // Noted for the files that end the run too: else the same three would come first in
                // every run, and three files that never answer would keep all others unread.
                long_silent |= note_try(file);
                silent_in_a_row += 1;
                if silent_in_a_row == SILENT_FILES_END_A_RUN {
                    debug!("languages: {silent_in_a_row} files in a row gave no answer; the run ends here");
                    break;
                }
            }
            TrackRead::Busy => {
                tries.note_busy(&file.hash, &file.path, now);
                debug!("languages: the debrid service is busy; the run ends here");
                break;
            }
        }
    }
    // A file that never answers keeps the comparisons of its film or episode waiting (ruling 72 of
    // the points plan), so the log counts them all, those that wait for their next try too. For a
    // file that is due for its sound alone they wait only while the points of the sound can make a
    // difference (rule 40 of the points design), for whether DD+ is Atmos while those two differ, and
    // for a commentary or the picture of an HEVC stream they never do.
    let is_waited_for = |file: &StillToRead| match file.read_for {
        Group::Languages | Group::Picture => true,
        Group::Sound => prefs.points.sound_matters(),
        Group::Atmos => prefs.points.atmos_matters(),
        Group::NotWaitedFor => false,
    };
    let silent = || {
        still_to_read(&records, &readings, &leaving, &unreadable)
            .iter()
            .filter(|file| is_waited_for(file) && serving.contains_key(&file.hash))
            .filter(|file| tries.silent_for_a_week(&file.hash, file.path, now))
            .count()
    };
    let silent = if read > 0 || long_silent { silent() } else { 0 };
    if read > 0 {
        let silent = match silent {
            0 => String::new(),
            silent => format!("; {silent} gave no answer for a week"),
        };
        let again = match to_read_again {
            0 => String::new(),
            files => format!(" and {files} to read again for Atmos, HDR or a commentary"),
        };
        info!(
            "languages: read {} file(s): {} with the wrong sound, {} without the wanted subtitles, {} that state no picture; {still_due} still due{again}{silent}",
            read,
            wrong_sound,
            no_subtitles,
            no_picture,
        );
    } else if silent > 0 {
        info!("languages: {silent} file(s) gave no answer for a week");
    }
    read
}

/// Why a title's files are not read in a run: under the title's own sound, a file with no reading is
/// read only once the languages to judge it by are known (rule 12).
#[derive(Clone, Copy)]
enum NoLanguages {
    /// TMDB could not be reached.
    NotNow,
    /// TMDB refuses the title, as it does an id it does not know. It counts as a try of each file
    /// due for its languages, so after a few runs the title is asked about once a day and not at
    /// every run. A file due for its picture alone is read all the same.
    Refused,
}

/// The languages of the titles whose files a run reads. TMDB is asked at most once for a title, and
/// for none after an outage.
struct TitleLanguages<'a, F> {
    app: &'a AppState,
    /// The run's records, by lowercased hash.
    records: HashMap<String, &'a TorrentRecord>,
    backfill: LanguageBackfill<F>,
    /// What TMDB gave for each title asked about.
    fetched: HashMap<TitleKey, Result<AcquireRequest, NoLanguages>>,
}

impl<F, Fut> TitleLanguages<'_, F>
where
    F: Fn(u64, MediaType) -> Fut,
    Fut: Future<Output = Result<TitleDetails, reqwest::Error>>,
{
    /// The request for the title of `file`, with the languages its record has.
    fn recorded(&self, file: &DueFile) -> Option<AcquireRequest> {
        self.records
            .get(&file.hash)?
            .request_for(file.kind, file.tmdb_id)
    }

    /// The request for the title of `file` with the title's languages, fetched from TMDB and
    /// stored in every record that holds the title when the file's own record has never had them.
    async fn request(&mut self, file: &DueFile) -> Result<AcquireRequest, NoLanguages> {
        let copy = self
            .records
            .get(&file.hash)
            .and_then(|r| r.copy_of(file.kind, file.tmdb_id));
        let Some(mut copy) = copy else {
            return Err(NoLanguages::NotNow);
        };
        if copy.request.spoken_languages.is_some() {
            return Ok(copy.request);
        }
        let media_type = media_type_of(file.kind);
        let key = (media_type.clone(), file.tmdb_id);
        if let Some(fetched) = self.fetched.get(&key) {
            return fetched.clone();
        }
        let holders: Vec<String> = self
            .records
            .iter()
            .filter(|(_, r)| r.holds(file.kind, file.tmdb_id))
            .map(|(hash, _)| hash.clone())
            .collect();
        let asked = self
            .backfill
            .run(self.app, file.tmdb_id, &media_type, &holders, &mut copy)
            .await;
        let fetched = match asked {
            Err(_) => Err(NoLanguages::NotNow),
            Ok(()) if copy.request.spoken_languages.is_none() => Err(NoLanguages::Refused),
            Ok(()) => Ok(copy.request),
        };
        self.fetched.insert(key, fetched.clone());
        fetched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_move::RunGate;
    use crate::acquire::{AcquisitionEngine, Prober, TmdbTitleValidator};
    use crate::config::SubReq;
    use crate::languages::fixtures::{mkv, reading};
    use crate::languages::{Judged, Keeps};
    use crate::points::{Codec, Picture, Sound};
    use crate::probe::{ProbeError, Probed, Track, Video};
    use crate::provider::{synthetic_status_error, MockProvider};
    use crate::rd_client::{Torrent, TorrentFile};
    use crate::store::{ListTable, OwnedStatus, Store};
    use crate::tasks::test_support::{app_before_setup, finish_setup};
    use crate::test_log::capture_async;
    use crate::torrents::fixtures::{
        added_directly, beside, episode_file, fetched, film, film_file, show, unplaced,
    };
    use crate::torrents::{Files, HeldTitle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const NOW: u64 = 1_900_000_000;
    const DAY: u64 = 86_400;
    const MB: u64 = 1_000_000;

    /// `title` with its languages fetched: English.
    fn in_english(title: HeldTitle) -> HeldTitle {
        HeldTitle {
            spoken_languages: Some(vec!["en".into()]),
            ..title
        }
    }

    fn a_film(tmdb_id: u64) -> HeldTitle {
        in_english(film(tmdb_id, "Film", "2001"))
    }

    fn a_show() -> HeldTitle {
        in_english(show(7, "Show", "2001"))
    }

    /// The path of the film `tmdb_id`'s file.
    fn path_of(tmdb_id: u64) -> String {
        format!("Film.{tmdb_id}.mkv")
    }

    /// A torrent added by hand that holds the one film `tmdb_id`.
    fn by_hand(tmdb_id: u64) -> TorrentRecord {
        added_directly(
            vec![a_film(tmdb_id)],
            vec![film_file(&path_of(tmdb_id), 900 * MB, tmdb_id)],
        )
    }

    /// The torrent `hash` of `rec` as the debrid service gives it: its id is `t-<hash>`, and each
    /// file has the address `cdn:<path>`.
    fn info_of(hash: &str, rec: &TorrentRecord) -> TorrentInfo {
        let Files::Read(files) = &rec.files else {
            panic!("files read");
        };
        TorrentInfo {
            id: format!("t-{hash}"),
            hash: hash.into(),
            status: "downloaded".into(),
            files: (1u32..)
                .zip(files)
                .map(|(id, f)| TorrentFile {
                    id,
                    path: f.path.clone(),
                    bytes: f.bytes,
                    selected: 1,
                })
                .collect(),
            links: files.iter().map(|f| format!("cdn:{}", f.path)).collect(),
            ..Default::default()
        }
    }

    /// What [`due_files`] is asked with.
    #[derive(Default)]
    struct Given {
        records: Vec<(&'static str, TorrentRecord)>,
        readings: Readings,
        /// The hashes that serve nothing.
        hidden: Vec<&'static str>,
        leaving: HashSet<TitleKey>,
        unreadable_corrections: HashSet<String>,
        tries: Tries,
        now: u64,
    }

    impl Given {
        fn of(records: Vec<(&'static str, TorrentRecord)>) -> Given {
            Given {
                records,
                now: NOW,
                ..Given::default()
            }
        }

        /// Store a reading of the file `path` of `hash`.
        fn read(&mut self, hash: &str, path: &str) {
            self.readings
                .entry(hash.into())
                .or_default()
                .insert(path.into(), Some(reading(&["eng"], &["eng"])));
        }

        fn due_files(&self) -> Vec<DueFile> {
            let infos: Vec<TorrentInfo> = self
                .records
                .iter()
                .filter(|(hash, rec)| rec.files_read() && !self.hidden.contains(hash))
                .map(|(hash, rec)| info_of(hash, rec))
                .collect();
            let serving = infos.iter().map(|i| (i.hash.clone(), i)).collect();
            let records: Vec<(String, TorrentRecord)> = self
                .records
                .iter()
                .map(|(hash, rec)| (hash.to_string(), rec.clone()))
                .collect();
            due_files(
                &records,
                &self.readings,
                &serving,
                &self.leaving,
                &self.unreadable_corrections,
                &self.tries,
                self.now,
            )
        }

        /// The paths of the files due, in the order to read them.
        fn due(&self) -> Vec<String> {
            self.due_files().into_iter().map(|f| f.path).collect()
        }
    }

    /// A torrent DMM fetched that holds the one film `tmdb_id`.
    fn fetched_single(tmdb_id: u64) -> TorrentRecord {
        let file = film_file(&path_of(tmdb_id), 900 * MB, tmdb_id);
        fetched(&a_film(tmdb_id), vec![a_film(tmdb_id)], vec![file])
    }

    /// The single is due for its picture alone (rule 16 of the points design), so it comes last
    /// although it is the newer one.
    #[test]
    fn a_mirrored_mkv_is_due_and_a_fetched_single_comes_after_it() {
        let single = TorrentRecord {
            added_at: by_hand(1).added_at + 1,
            ..fetched_single(2)
        };
        let given = Given::of(vec![("aa", by_hand(1)), ("bb", single)]);
        let file = |hash: &str, tmdb_id, read_for| DueFile {
            hash: hash.into(),
            path: path_of(tmdb_id),
            bytes: 900 * MB,
            kind: MediaKind::Movie,
            tmdb_id,
            read_for,
        };
        let due = [
            file("aa", 1, Group::Languages),
            file("bb", 2, Group::Picture),
        ];
        assert_eq!(given.due_files(), due);
    }

    /// Rule 16 of the points design. The files due for their picture alone come newest first,
    /// whoever added them. A file due for its languages stays before them until it was tried three
    /// times (ruling 16 of the points plan), so one bad file does not keep the pictures unread.
    #[test]
    fn files_never_read_come_before_those_read_without_their_picture() {
        let at = |rec: TorrentRecord, added_at: u64| TorrentRecord { added_at, ..rec };
        let title = a_show();
        let pack = fetched(
            &title,
            vec![title.clone()],
            vec![
                episode_file("S01E01.mkv", MB, 7, &[(1, 1)]),
                episode_file("S01E02.mkv", MB, 7, &[(1, 2)]),
            ],
        );
        let mut given = Given::of(vec![
            ("aa", at(by_hand(1), 800)),
            ("bb", at(fetched_single(2), 900)),
            ("cc", at(by_hand(3), 700)),
            ("dd", at(by_hand(4), 10)),
            ("ee", at(pack, 20)),
        ]);
        for (hash, path) in [("aa", "Film.1.mkv"), ("cc", "Film.3.mkv")] {
            given.read(hash, path);
            let rows = given.readings.get_mut(hash).unwrap();
            rows.get_mut(path).unwrap().as_mut().unwrap().video = None;
        }
        let pictures = ["Film.2.mkv", "Film.1.mkv", "Film.3.mkv"];
        let due = [&["Film.4.mkv", "S01E01.mkv", "S01E02.mkv"][..], &pictures].concat();
        assert_eq!(given.due(), due);

        let untried = &["S01E01.mkv", "S01E02.mkv"][..];
        let before_the_pictures = [untried, &["Film.4.mkv"], &pictures].concat();
        let behind_them = [untried, &pictures, &["Film.4.mkv"]].concat();
        for due in [&before_the_pictures, &before_the_pictures, &behind_them] {
            given.tries.note_busy("dd", "Film.4.mkv", NOW);
            assert_eq!(given.due(), *due);
        }

        // Tries with no answer count the same, and after the day's wait too.
        given.tries.forget("dd", "Film.4.mkv");
        given.tries.note("dd", "Film.4.mkv", NOW);
        given.tries.note("dd", "Film.4.mkv", NOW);
        assert_eq!(given.due(), before_the_pictures);
        given.tries.note("dd", "Film.4.mkv", NOW);
        assert_eq!(given.due(), [untried, &pictures].concat());
        given.now = NOW + DAY;
        assert_eq!(given.due(), behind_them);
        given.now = NOW;

        // A file read with its picture is read no more.
        given.read("aa", "Film.1.mkv");
        assert!(!given.due().contains(&path_of(1)));
    }

    /// Rule 39 of the points design. A file 99f926c read for its picture is read once more, after
    /// those due for their picture: a comparison waits for those whatever the points are. One of
    /// them that was tried three times goes behind, so it does not keep the sound unread.
    #[test]
    fn files_due_for_their_sound_alone_come_after_those_due_for_their_picture() {
        let at = |rec: TorrentRecord, added_at: u64| TorrentRecord { added_at, ..rec };
        let mut given = Given::of(vec![
            ("aa", at(by_hand(1), 900)),
            ("bb", at(by_hand(2), 10)),
            ("cc", at(by_hand(3), 800)),
            ("dd", at(by_hand(4), 20)),
        ]);
        for (hash, id) in [("aa", 1), ("bb", 2), ("cc", 3)] {
            let path = path_of(id);
            given.read(hash, &path);
            let rows = given.readings.get_mut(hash).unwrap();
            let reading = rows.get_mut(&path).unwrap().as_mut().unwrap();
            reading.sound_read = false;
            if id == 2 {
                reading.video = None;
            }
        }
        let [aa, bb, cc, dd] = [1, 2, 3, 4].map(path_of);
        let in_order = [dd.clone(), bb.clone(), aa.clone(), cc.clone()];
        assert_eq!(given.due(), in_order);
        let due = given.due_files();
        let of_each: Vec<Group> = due.iter().map(|f| f.read_for).collect();
        use Group::{Languages, Picture, Sound};
        assert_eq!(of_each, [Languages, Picture, Sound, Sound]);

        for _ in 0..3 {
            assert_eq!(given.due(), in_order);
            given.tries.note_busy("bb", &bb, NOW);
        }
        assert_eq!(given.due(), in_order);
        given.tries.note_busy("bb", &bb, NOW);
        assert_eq!(given.due(), [&dd, &aa, &cc, &bb].map(String::as_str));

        given.read("aa", &aa);
        assert_eq!(given.due(), [&dd, &cc, &bb].map(String::as_str));
    }

    /// A file due for its languages or its picture that never answers is tried once a day, before
    /// the files due for their sound alone, however often it was tried: else its title would wait
    /// for days longer than before the sound was read. One that is busy again and again goes behind
    /// them for an hour, since it ends every run.
    #[test]
    fn a_file_that_waited_out_its_day_comes_before_those_due_for_their_sound_alone() {
        let mut given = Given::of(vec![
            ("aa", by_hand(1)),
            ("bb", by_hand(2)),
            ("cc", by_hand(3)),
        ]);
        for (hash, id) in [("aa", 1), ("bb", 2)] {
            given.read(hash, &path_of(id));
            let rows = given.readings.get_mut(hash).unwrap();
            let reading = rows.get_mut(&path_of(id)).unwrap().as_mut().unwrap();
            reading.sound_read = false;
            if id == 2 {
                reading.video = None;
            }
        }
        let [sound, picture, languages] = [1, 2, 3].map(path_of);
        for day in 0..6 {
            given.now = NOW + day * DAY;
            for (hash, path) in [("bb", &picture), ("cc", &languages)] {
                given.tries.note(hash, path, given.now);
            }
        }
        assert_eq!(given.due(), [sound.as_str()], "they wait their day");
        given.now += DAY;
        let in_order = [&languages, &picture, &sound].map(String::as_str);
        let mut due = given.due();
        due[..2].sort_by_key(|path| *path == picture);
        assert_eq!(due, in_order);

        for busy in 1..=4 {
            given.tries.note_busy("cc", &languages, given.now);
            let due = given.due();
            assert_eq!(due[2] == languages, busy == 4, "busy {busy} times: {due:?}");
        }

        // It gets a try before the sound an hour after its last busy answer, and each further one
        // doubles the time, up to a day. So it does not wait for the whole backlog, and several
        // files that are always busy do not end every run.
        for hours in [1, 2, 4, 8, 16, 24, 24] {
            given.now += hours * 3_600 - 1;
            assert_eq!(given.due()[2], languages, "{hours} hours");
            given.now += 1;
            assert_eq!(given.due()[2], sound, "{hours} hours");
            given.tries.note_busy("cc", &languages, given.now);
        }
    }

    /// Store in `given` what was read of `path` of `hash` by a build that did not read which of its
    /// two sound tracks is a commentary.
    fn read_before_commentaries(given: &mut Given, hash: &str, path: &str) {
        let before = Reading {
            commentary_read: false,
            ..reading(&["eng", "eng"], &["eng"])
        };
        let rows = given.readings.entry(hash.into()).or_default();
        rows.insert(path.into(), Some(before));
    }

    /// The files that are read again for a commentary come after every other, the newest torrent
    /// first, since no comparison waits for them, and also after one that has waited out its day. A
    /// file that is busy again and again goes behind them for an hour or more, as it would end every
    /// run before it reached them.
    #[test]
    fn files_that_may_hide_a_commentary_come_after_every_other() {
        let at = |rec: TorrentRecord, added_at: u64| TorrentRecord { added_at, ..rec };
        let mut given = Given::of(vec![
            ("aa", at(by_hand(1), 900)),
            ("bb", at(by_hand(2), 800)),
            ("cc", at(by_hand(3), 30)),
            ("dd", at(by_hand(4), 20)),
            ("ee", at(by_hand(5), 10)),
        ]);
        let [older, newer, sound, picture, languages] = [2, 1, 3, 4, 5].map(path_of);
        read_before_commentaries(&mut given, "aa", &newer);
        read_before_commentaries(&mut given, "bb", &older);
        for (hash, path) in [("cc", &sound), ("dd", &picture)] {
            given.read(hash, path);
            let rows = given.readings.get_mut(hash).unwrap();
            let read = rows.get_mut(path).unwrap().as_mut().unwrap();
            read.sound_read = false;
            if path == &picture {
                read.video = None;
            }
        }
        let others = [&languages, &picture, &sound].map(String::as_str);
        let again = [&newer, &older].map(String::as_str);
        assert_eq!(given.due(), [&others[..], &again].concat());
        let due = given.due_files();
        let of_each: Vec<Group> = due.iter().map(|f| f.read_for).collect();
        use Group::{Languages, NotWaitedFor, Picture, Sound};
        let groups = [Languages, Picture, Sound, NotWaitedFor, NotWaitedFor];
        assert_eq!(of_each, groups);

        // Tried in vain on six days, the others come first all the same.
        for day in 0..6 {
            given.now = NOW + day * DAY;
            for (hash, path) in [("cc", &sound), ("dd", &picture), ("ee", &languages)] {
                given.tries.note(hash, path, given.now);
            }
        }
        assert_eq!(given.due(), again, "they wait their day");
        given.now += DAY;
        assert_eq!(given.due()[3..], again);

        // Each of these waits a day after three tries too.
        for _ in 0..3 {
            given.tries.note("aa", &newer, given.now);
        }
        assert_eq!(given.due()[3..], [older.as_str()]);
        given.now += DAY;
        assert_eq!(given.due()[3..], [&older, &newer].map(String::as_str));

        for busy in 1..=4 {
            given.tries.note_busy("cc", &sound, given.now);
            let last = given.due().pop().unwrap();
            assert_eq!(last == sound, busy == 4, "busy {busy} times");
        }
        given.now += 3_600;
        assert_eq!(given.due()[3..], [&older, &newer].map(String::as_str));
    }

    /// Store in `app` what [`read_before_commentaries`] does, for the film `id` of [`films`].
    fn put_reading_before_commentaries(app: &AppState, id: u64, sound: &[&str]) {
        let before = Reading {
            commentary_read: false,
            ..reading(sound, &["eng"])
        };
        let row = serde_json::to_vec(&before).unwrap();
        let key = format!("h{id:03}|{}", path_of(id));
        app.store.put_raw_row("file_languages", &key, &row);
    }

    /// A file read before DMM read commentaries is read once more, when it has two sound tracks. A
    /// dub that passed by its English commentary then has the wrong sound, and an admin has the day
    /// after that read to keep it. The line of the run counts such files apart from those due.
    #[tokio::test]
    async fn a_file_that_may_hide_a_commentary_is_read_once_more() {
        let mut reader = Reader::default();
        let dub = mkv(&["rus", "eng commentary"], &["eng"]);
        reader.tracks.insert(path_of(1), dub.clone());
        reader.tracks.insert(path_of(2), mkv(&["eng"; 2], &["eng"]));
        let reader = Arc::new(reader);
        let (app, _) = app_with(films(1..=35), unchanged, reader.clone()).await;
        put_reading_before_commentaries(&app, 1, &["rus", "eng"]);
        put_reading_before_commentaries(&app, 2, &["eng", "eng"]);
        put_reading_before_commentaries(&app, 3, &["eng"]);
        let standing = || async {
            let records = app.store.all_torrents().await;
            let readings = app.store.try_all_readings().await.unwrap();
            let prefs = &app.config.get().acquisition.prefs;
            let judged = Judged::of(&records, &readings, &Default::default(), prefs);
            let judged = judged.settled_at(crate::now_unix_secs());
            let file = judged.standing("h001", "Film.1.mkv", &crate::store::movie_slot(1));
            (file, judged.newly_wrong("h001", "Film.1.mkv"))
        };
        assert_eq!(standing().await, (Standing::Passed { stated: true }, false));

        let tries = Tries::default();
        let run = || capture_async(tracing::Level::INFO, run_once(&app, &tries));
        let (read, logs) = run().await;
        assert_eq!(read, 30);
        assert!(
            logs.contains("; 2 still due and 2 to read again for Atmos, HDR or a commentary\n"),
            "{logs}"
        );
        let (read, logs) = run().await;
        assert_eq!(read, 4);
        assert!(logs.contains("4 file(s): 1 with the wrong sound"), "{logs}");
        assert!(logs.ends_with("; 0 still due\n"), "{logs}");
        assert_eq!(run().await, (0, String::new()));
        assert_eq!(reader.read()[32..], ["Film.1.mkv", "Film.2.mkv"]);
        assert_eq!(standing().await, (Standing::WrongSound, true));
        let readings = app.store.all_readings().await;
        assert_eq!(readings["h001"]["Film.1.mkv"].tracks, dub);
        assert_eq!(readings["h002"]["Film.2.mkv"].at, 1, "nothing new");
    }

    /// A file whose DD+ was read before DMM read whether it is Atmos is read once more: after the
    /// files due for their sound and before those that may hide a commentary. That one read answers
    /// both, the time its languages became known stays, and the line of the run counts it apart.
    #[tokio::test]
    async fn a_file_whose_dd_plus_may_be_atmos_is_read_once_more() {
        use crate::points::Sound::{DdPlus, DdPlusAtmos};
        let of = |format, languages: &[&str]| {
            let mut tracks = mkv(languages, &["eng"]);
            tracks.iter_mut().for_each(|track| {
                if track.is_sound() {
                    track.format = Some(format);
                }
            });
            tracks
        };
        let mut reader = Reader::default();
        reader
            .tracks
            .insert(path_of(2), of(DdPlusAtmos, &["eng"; 2]));
        let reader = Arc::new(reader);
        let (app, _) = app_with(films(1..=5), unchanged, reader.clone()).await;
        put_reading_before_commentaries(&app, 1, &["eng", "eng"]);
        for (id, sound_read, languages) in [(2, true, &["eng"; 2][..]), (3, false, &["eng"])] {
            let before = Reading {
                tracks: of(DdPlus, languages),
                sound_read,
                commentary_read: false,
                streams_read: false,
                ..reading(&[], &[])
            };
            let row = serde_json::to_vec(&before).unwrap();
            let key = format!("h{id:03}|{}", path_of(id));
            app.store.put_raw_row("file_languages", &key, &row);
        }
        let mut given = Given::of(vec![]);
        given.records = ["h001", "h002", "h003", "h004", "h005"]
            .into_iter()
            .zip(1..)
            .map(|(hash, id)| (hash, by_hand(id)))
            .collect();
        given.readings = app.store.try_all_readings().await.unwrap();
        let of_each: Vec<Group> = given.due_files().iter().map(|f| f.read_for).collect();
        use Group::{Atmos, Languages, NotWaitedFor, Sound};
        assert_eq!(of_each, [Languages, Languages, Sound, Atmos, NotWaitedFor]);

        let tries = Tries::default();
        let run = || capture_async(tracing::Level::INFO, run_once(&app, &tries));
        let (read, logs) = run().await;
        assert_eq!(read, 5);
        assert!(logs.ends_with("; 0 still due\n"), "{logs}");
        assert_eq!(reader.read()[2..], [path_of(3), path_of(2), path_of(1)]);
        let after = app.store.all_readings().await["h002"][&path_of(2)].clone();
        assert_eq!((after.at, after.streams_read), (1, true));
        assert_eq!(after.tracks, of(DdPlusAtmos, &["eng"; 2]));
        assert_eq!(run().await, (0, String::new()));
    }

    /// A read for a commentary that fails leaves the file as it was read before: one with no answer
    /// is asked for again as any other, three times and then once a day, and one that finds nothing
    /// to parse in three runs ends it. No comparison waits, so the line about files that have given
    /// no answer for a week leaves such a file out.
    #[tokio::test]
    async fn a_read_for_a_commentary_that_fails_keeps_the_reading() {
        for (failed, reads) in [(ProbeError::Transient, 4), (ProbeError::Corrupt, 3)] {
            let reader = Arc::new(Reader::default());
            reader.fail("Film.1.mkv", Some(failed));
            let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
            put_reading_before_commentaries(&app, 1, &["rus", "eng"]);
            let before = app.store.all_readings().await["h001"]["Film.1.mkv"].clone();
            let tries = Tries::default();
            let mut said = String::new();
            for _ in 0..5 {
                said += &capture_async(tracing::Level::INFO, run_once(&app, &tries))
                    .await
                    .1;
            }
            assert_eq!(reader.read().len(), 3, "{failed:?}");
            for tried in tries.all().values_mut() {
                tried.at -= 8 * DAY;
                tried.since = tried.since.map(|since| since - 8 * DAY);
            }
            for _ in 0..3 {
                said += &capture_async(tracing::Level::INFO, run_once(&app, &tries))
                    .await
                    .1;
            }
            assert_eq!(reader.read().len(), reads, "{failed:?}");
            assert!(!said.contains("gave no answer"), "{failed:?}: {said}");
            let after = app.store.all_readings().await["h001"]["Film.1.mkv"].clone();
            assert_eq!((after.at, &after.tracks), (before.at, &before.tracks));
            assert_eq!(after.commentary_read, failed == ProbeError::Corrupt);
        }
    }

    /// Of the files that waited out their day after three tries with no answer a run asks for two,
    /// so that they never end a run, however many they are: the files due for their sound alone
    /// come after them. Files not tried so often end a run as before.
    #[tokio::test]
    async fn a_run_asks_for_two_files_that_never_answer() {
        let reader = Arc::new(Reader::default());
        for id in 1..=5 {
            reader.fail(&path_of(id), Some(ProbeError::Transient));
        }
        let (app, _) = app_with(films(1..=7), unchanged, reader.clone()).await;
        for id in 6..=7 {
            let before = Reading {
                sound_read: false,
                ..reading(&["eng"], &["eng"])
            };
            let row = serde_json::to_vec(&before).unwrap();
            let key = format!("h{id:03}|{}", path_of(id));
            app.store.put_raw_row("file_languages", &key, &row);
        }
        let tries = Tries::default();
        for id in 1..=5 {
            for _ in 0..3 {
                tries.note(&format!("h{id:03}"), &path_of(id), 1);
            }
        }
        assert_eq!(run_once(&app, &tries).await, 2);
        let two_and_the_sound = ["Film.1.mkv", "Film.2.mkv", "Film.6.mkv", "Film.7.mkv"];
        assert_eq!(reader.read(), two_and_the_sound);
        // The two wait their day, and the next run asks for two others.
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(reader.read()[4..], ["Film.3.mkv", "Film.4.mkv"]);
    }

    /// A film that came along in the torrent of another counts as a file of a pack.
    #[test]
    fn every_file_of_a_fetched_pack_but_the_one_checked_is_due() {
        let title = a_show();
        let pack = fetched(
            &title,
            vec![title.clone(), a_film(1)],
            vec![
                episode_file("S01E01.mkv", MB, 7, &[(1, 1)]),
                episode_file("S01E02.mp4", MB, 7, &[(1, 2)]),
                episode_file("S01E03E04.mkv", MB, 7, &[(1, 3), (1, 4)]),
                film_file("Film.1.mkv", MB, 1),
            ],
        );
        let mut given = Given::of(vec![("aa", pack)]);
        given.read("aa", "S01E01.mkv");
        assert_eq!(given.due(), ["S01E02.mp4", "S01E03E04.mkv", "Film.1.mkv"]);
        assert_eq!(given.due_files()[0].kind, MediaKind::Series);
        assert_eq!(given.due_files()[0].tmdb_id, 7);
    }

    #[test]
    fn an_avi_a_file_placed_on_nothing_and_a_pending_copy_are_not_due() {
        let files = vec![
            film_file("Film.1.avi", 900 * MB, 1),
            beside("Extra.mkv", 9 * MB, MediaKind::Movie, 1),
            unplaced("Home.Video.mkv", 9 * MB),
        ];
        let unsettled = |change: fn(&mut TorrentRecord)| {
            let mut rec = by_hand(1);
            change(&mut rec);
            rec
        };
        let given = Given::of(vec![
            ("aa", added_directly(vec![a_film(1)], files)),
            ("bb", unsettled(|r| r.status = OwnedStatus::Pending)),
            ("cc", unsettled(|r| r.shown_only = true)),
            (
                "dd",
                unsettled(|r| {
                    r.files = Files::Unread {
                        episodes: vec![],
                        quality: None,
                    }
                }),
            ),
        ]);
        assert_eq!(given.due(), Vec::<String>::new());
    }

    /// Only the leaving title's file of a set is passed over.
    #[test]
    fn a_leaving_title_a_hidden_copy_and_unreadable_corrections_are_passed_over() {
        let set = added_directly(
            vec![a_film(1), a_film(2)],
            vec![
                film_file("Film.1.mkv", MB, 1),
                film_file("Film.2.mkv", MB, 2),
            ],
        );
        let mut given = Given::of(vec![
            ("aa", set),
            ("bb", by_hand(3)),
            ("cc", by_hand(4)),
            ("dd", by_hand(5)),
        ]);
        given.leaving = HashSet::from([(MediaType::Movie, 1)]);
        given.hidden = vec!["bb"];
        given.unreadable_corrections = HashSet::from(["cc".to_string()]);
        assert_eq!(given.due(), ["Film.2.mkv", "Film.5.mkv"]);
    }

    /// A torrent an account move wrote again is as new as when it first came to the library.
    #[test]
    fn hand_added_files_come_first_then_the_newest_torrent() {
        let at = |rec: TorrentRecord, added_at: u64| TorrentRecord { added_at, ..rec };
        let pack = |name: &str| {
            let title = a_show();
            fetched(
                &title,
                vec![title.clone()],
                vec![
                    episode_file(&format!("{name}.S01E01.mkv"), MB, 7, &[(1, 1)]),
                    episode_file(&format!("{name}.S01E02.mkv"), MB, 7, &[(1, 2)]),
                ],
            )
        };
        let moved = TorrentRecord {
            first_written: Some(50),
            ..at(pack("Moved"), 900)
        };
        let given = Given::of(vec![
            ("aa", at(pack("Old"), 100)),
            ("bb", moved),
            ("cc", at(pack("New"), 200)),
            ("dd", at(by_hand(1), 10)),
            ("ee", at(by_hand(2), 20)),
        ]);
        assert_eq!(
            given.due(),
            [
                "Film.2.mkv",
                "Film.1.mkv",
                "New.S01E01.mkv",
                "New.S01E02.mkv",
                "Old.S01E01.mkv",
                "Old.S01E02.mkv",
                "Moved.S01E01.mkv",
                "Moved.S01E02.mkv",
            ]
        );
    }

    #[test]
    fn a_file_that_gave_no_answer_comes_after_those_not_tried_and_after_three_tries_waits_a_day() {
        let title = a_show();
        let pack = fetched(
            &title,
            vec![title.clone()],
            vec![
                episode_file("S01E01.mkv", MB, 7, &[(1, 1)]),
                episode_file("S01E02.mkv", MB, 7, &[(1, 2)]),
            ],
        );
        let mut given = Given::of(vec![("aa", by_hand(1)), ("bb", pack)]);
        given.tries.note("aa", "Film.1.mkv", NOW);
        assert_eq!(given.due(), ["S01E01.mkv", "S01E02.mkv", "Film.1.mkv"]);

        given.tries.note("aa", "Film.1.mkv", NOW);
        given.tries.note("bb", "S01E01.mkv", NOW);
        assert_eq!(given.due(), ["S01E02.mkv", "S01E01.mkv", "Film.1.mkv"]);

        given.tries.note("aa", "Film.1.mkv", NOW);
        assert_eq!(given.due(), ["S01E02.mkv", "S01E01.mkv"]);
        given.now = NOW + DAY - 1;
        assert_eq!(given.due(), ["S01E02.mkv", "S01E01.mkv"]);
        given.now = NOW + DAY;
        assert_eq!(given.due(), ["S01E02.mkv", "S01E01.mkv", "Film.1.mkv"]);

        // Each later try waits a day too.
        given.tries.note("aa", "Film.1.mkv", NOW + DAY);
        assert_eq!(given.due(), ["S01E02.mkv", "S01E01.mkv"]);
    }

    /// A file whose last read found nothing to parse did answer, so it is read again in the next
    /// run: it keeps its place and waits for nothing, whatever its earlier tries were. Those count
    /// again once a read gives no answer.
    #[test]
    fn a_file_whose_last_read_found_nothing_to_parse_keeps_its_place() {
        let given = Given::of(vec![("aa", by_hand(1)), ("bb", by_hand(2))]);
        let tries = &given.tries;
        assert_eq!(tries.note_unparsed("aa", "Film.1.mkv"), 1);
        assert_eq!(given.due(), ["Film.1.mkv", "Film.2.mkv"]);

        for _ in 0..3 {
            tries.note("aa", "Film.1.mkv", NOW);
        }
        assert_eq!(given.due(), ["Film.2.mkv"]);
        assert_eq!(tries.note_unparsed("aa", "Film.1.mkv"), 1);
        assert_eq!(tries.note_unparsed("aa", "Film.1.mkv"), 2);
        assert_eq!(given.due(), ["Film.1.mkv", "Film.2.mkv"]);

        tries.note("aa", "Film.1.mkv", NOW);
        assert_eq!(given.due(), ["Film.2.mkv"]);
        assert_eq!(tries.note_unparsed("aa", "Film.1.mkv"), 1);
    }

    /// Ruling Q. Any number of busy answers puts a file behind those not asked yet, and it waits no
    /// day for them. They are none of the three tries before a wait, and neither count towards nor
    /// break the three reads that found nothing to parse. The file's reading clears them.
    #[test]
    fn a_busy_answer_moves_a_file_back_and_counts_for_nothing_else() {
        let given = Given::of(vec![("aa", by_hand(1)), ("bb", by_hand(2))]);
        let tries = &given.tries;
        for _ in 0..4 {
            tries.note_busy("aa", "Film.1.mkv", NOW);
            assert_eq!(given.due(), ["Film.2.mkv", "Film.1.mkv"]);
        }

        assert_eq!(tries.note_unparsed("aa", "Film.1.mkv"), 1);
        tries.note_busy("aa", "Film.1.mkv", NOW);
        assert_eq!(given.due(), ["Film.2.mkv", "Film.1.mkv"]);
        assert_eq!(tries.note_unparsed("aa", "Film.1.mkv"), 2);

        for _ in 0..2 {
            tries.note("aa", "Film.1.mkv", NOW);
        }
        tries.note_busy("aa", "Film.1.mkv", NOW);
        assert_eq!(given.due(), ["Film.2.mkv", "Film.1.mkv"]);
        tries.note("aa", "Film.1.mkv", NOW);
        assert_eq!(given.due(), ["Film.2.mkv"]);

        tries.forget("aa", "Film.1.mkv");
        assert_eq!(given.due(), ["Film.1.mkv", "Film.2.mkv"]);
    }

    /// Rule 2.
    #[test]
    fn a_file_a_correction_places_becomes_due() {
        let title = a_film(1);
        let mut release = fetched(
            &title,
            vec![title.clone()],
            vec![
                film_file("Film.1.mkv", 900 * MB, 1),
                unplaced("Film.2.mkv", 900 * MB),
            ],
        );
        let mut given = Given::of(vec![("aa", release.clone())]);
        given.read("aa", "Film.1.mkv");
        assert_eq!(given.due(), Vec::<String>::new());

        release.titles.push(a_film(2));
        let Files::Read(files) = &mut release.files else {
            panic!("files read");
        };
        files[1] = film_file("Film.2.mkv", 900 * MB, 2);
        given.records = vec![("aa", release)];
        assert_eq!(given.due(), ["Film.2.mkv"]);
    }

    /// A file the listing gives no address for costs no request: one it does not list under the
    /// path the record has, or does not select.
    #[test]
    fn a_file_the_listing_does_not_serve_is_not_due() {
        let rec = by_hand(1);
        let records = vec![("aa".to_string(), rec.clone())];
        let due = |info: &TorrentInfo| {
            due_files(
                &records,
                &Readings::new(),
                &HashMap::from([("aa".to_string(), info)]),
                &HashSet::new(),
                &HashSet::new(),
                &Tries::default(),
                NOW,
            )
            .len()
        };
        let listed = info_of("aa", &rec);
        assert_eq!(due(&listed), 1);
        let mut elsewhere = listed.clone();
        elsewhere.files[0].path = "Folder/Film.1.mkv".into();
        assert_eq!(due(&elsewhere), 0);
        let mut unselected = listed;
        unselected.files[0].selected = 0;
        assert_eq!(due(&unselected), 0);
    }

    /// A prober that gives the tracks and the video set for an address, and for any other English
    /// sound and subtitles and nothing of the picture.
    #[derive(Default)]
    struct Reader {
        tracks: HashMap<String, Vec<Track>>,
        videos: HashMap<String, Video>,
        /// The paths whose probe fails, and how.
        fails: Mutex<HashMap<String, ProbeError>>,
        /// The paths probed, in order.
        read: Mutex<Vec<String>>,
        running: AtomicUsize,
        /// The most probes that ran at once.
        most_at_once: AtomicUsize,
        /// Each probe has a switch to another account wait for this gate before it answers.
        moving: Mutex<Option<Arc<RunGate>>>,
    }

    impl Reader {
        fn read(&self) -> Vec<String> {
            self.read.lock().unwrap().clone()
        }

        /// From now on each probe of `path` fails with `failed`, or none does.
        fn fail(&self, path: &str, failed: Option<ProbeError>) {
            let mut fails = self.fails.lock().unwrap();
            match failed {
                Some(failed) => fails.insert(path.into(), failed),
                None => fails.remove(path),
            };
        }
    }

    /// Have a switch to another account wait for `gate`, which a run holds.
    async fn have_a_switch_wait(gate: Arc<RunGate>) {
        let switched = gate.clone();
        tokio::spawn(async move { switched.switch(Duration::from_secs(60)).await.is_some() });
        while !gate.switch_waiting() {
            tokio::task::yield_now().await;
        }
    }

    #[async_trait::async_trait]
    impl Prober for Reader {
        async fn probe(&self, url: &str) -> Result<Probed, ProbeError> {
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_at_once.fetch_max(running, Ordering::SeqCst);
            let path = url.trim_start_matches("cdn:").to_string();
            self.read.lock().unwrap().push(path.clone());
            let moving = self.moving.lock().unwrap().clone();
            if let Some(gate) = moving {
                have_a_switch_wait(gate).await;
            }
            tokio::task::yield_now().await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            if let Some(&failed) = self.fails.lock().unwrap().get(&path) {
                return Err(failed);
            }
            Ok(Probed {
                tracks: self
                    .tracks
                    .get(&path)
                    .cloned()
                    .unwrap_or_else(|| mkv(&["eng"], &["eng"])),
                video: self.videos.get(&path).copied().unwrap_or_default(),
            })
        }
    }

    /// An app before setup whose library holds `records`, each listed by the debrid service as
    /// [`info_of`] gives it unless `change` says otherwise, and whose files `reader` reads. The
    /// sound wanted is the title's own, and the subtitles English.
    async fn app_before(
        records: Vec<(String, TorrentRecord)>,
        change: impl FnOnce(&mut MockProvider),
        reader: Arc<Reader>,
    ) -> (AppState, Arc<MockProvider>) {
        let store = Store::in_memory();
        let infos: Vec<TorrentInfo> = records.iter().map(|(h, r)| info_of(h, r)).collect();
        let mut provider = MockProvider {
            torrents: infos
                .iter()
                .map(|i| Torrent {
                    id: i.id.clone(),
                    hash: i.hash.clone(),
                    status: "downloaded".into(),
                    ..Default::default()
                })
                .collect(),
            resolve_by_link: true,
            ..Default::default()
        };
        change(&mut provider);
        let provider = Arc::new(provider);
        for (hash, rec) in records {
            store.put_torrent(hash, rec).await.unwrap();
        }
        store
            .put_infos(infos.into_iter().map(|i| (i.id.clone(), i)).collect())
            .await
            .unwrap();
        let mut app = app_before_setup(store, provider.clone(), None, false).await;
        app.engine = engine_over(&app, reader);
        want(&app, AudioReq::Original);
        (app, provider)
    }

    /// An engine over what `app` holds, whose files `reader` reads.
    fn engine_over(app: &AppState, reader: Arc<Reader>) -> Arc<AcquisitionEngine> {
        Arc::new(AcquisitionEngine::new(
            app.provider.clone(),
            app.scraper.clone(),
            Arc::new(TmdbTitleValidator {
                tmdb: app.tmdb_client.clone(),
            }),
            reader,
            app.store.clone(),
            app.config.clone(),
        ))
    }

    /// Have `app` want the sound `audio` and English subtitles.
    fn want(app: &AppState, audio: AudioReq) {
        let mut config = (*app.config.get()).clone();
        config.acquisition.prefs.audio = audio;
        config.acquisition.prefs.subtitle = SubReq::Lang("en".into());
        app.config.set(config);
    }

    /// [`app_before`] with setup finished.
    async fn app_with(
        records: Vec<(String, TorrentRecord)>,
        change: impl FnOnce(&mut MockProvider),
        reader: Arc<Reader>,
    ) -> (AppState, Arc<MockProvider>) {
        let (app, provider) = app_before(records, change, reader).await;
        finish_setup(&app.store).await;
        (app, provider)
    }

    /// The films `ids`, each in a torrent added by hand whose hash is `h<id>`, three digits long.
    fn films(ids: std::ops::RangeInclusive<u64>) -> Vec<(String, TorrentRecord)> {
        ids.map(|id| (format!("h{id:03}"), by_hand(id))).collect()
    }

    fn unchanged(_: &mut MockProvider) {}

    /// How many files have a reading.
    async fn stored(app: &AppState) -> usize {
        app.store
            .all_readings()
            .await
            .values()
            .map(HashMap::len)
            .sum()
    }

    #[tokio::test]
    async fn a_run_reads_thirty_files_one_after_another() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(films(1..=40), unchanged, reader.clone()).await;
        let tries = Tries::default();

        assert_eq!(run_once(&app, &tries).await, 30);
        assert_eq!(stored(&app).await, 30);
        assert_eq!(reader.read().len(), 30);
        assert_eq!(reader.most_at_once.load(Ordering::SeqCst), 1);
        let film = &app.store.all_readings().await["h001"]["Film.1.mkv"];
        assert_eq!(film.bytes, 900 * MB);
        assert_eq!(film.tracks, mkv(&["eng"], &["eng"]));

        assert_eq!(run_once(&app, &tries).await, 10);
        assert_eq!(stored(&app).await, 40);
        assert_eq!(provider.resolve_calls.lock().unwrap().len(), 40);
    }

    /// Ruling P. The three count as tries, so the next run starts with others: three files that
    /// never answer do not keep the rest of the library from being read.
    #[tokio::test]
    async fn three_files_in_a_row_with_no_answer_end_the_run() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(
            films(1..=8),
            |p| p.resolve_status = (1..=3).map(|id| (format!("t-h{id:03}"), 401)).collect(),
            reader.clone(),
        )
        .await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(
            *provider.resolve_calls.lock().unwrap(),
            ["t-h001", "t-h002", "t-h003"]
        );
        for id in 1..=3 {
            assert_eq!(tries.count(&format!("h{id:03}"), &path_of(id)), 1);
        }

        assert_eq!(run_once(&app, &tries).await, 5);
        assert_eq!(provider.resolve_calls.lock().unwrap().len(), 11);

        // The same for reads that are cut short.
        let reader = Arc::new(Reader::default());
        for id in 1..=8 {
            reader.fail(&path_of(id), Some(ProbeError::Transient));
        }
        let (app, _) = app_with(films(1..=8), unchanged, reader.clone()).await;
        assert_eq!(run_once(&app, &Tries::default()).await, 0);
        assert_eq!(reader.read(), ["Film.1.mkv", "Film.2.mkv", "Film.3.mkv"]);
    }

    /// A file that is read, or whose answer is that it cannot be parsed, shows that the service
    /// answers, so the count of files in a row starts again. Each file asked for is one of the
    /// run's thirty, whatever came of it.
    #[tokio::test]
    async fn an_answer_between_failures_lets_the_run_go_on_to_its_thirtieth_file() {
        let reader = Arc::new(Reader::default());
        for id in 1..=45 {
            match id % 6 {
                0 => {}
                3 => reader.fail(&path_of(id), Some(ProbeError::Unsupported)),
                _ => reader.fail(&path_of(id), Some(ProbeError::Transient)),
            }
        }
        let (app, provider) = app_with(films(1..=45), unchanged, reader.clone()).await;
        assert_eq!(run_once(&app, &Tries::default()).await, 5);
        assert_eq!(reader.read().len(), 30);
        assert_eq!(provider.resolve_calls.lock().unwrap().len(), 30);
    }

    /// A read that fails notes a try and the run goes on. Players share the cached address, so it
    /// is dropped only when the CDN refused it.
    #[tokio::test]
    async fn a_failed_read_is_a_try_and_only_a_refused_address_is_dropped() {
        for (failed, dropped) in [(ProbeError::Transient, 0), (ProbeError::Refused, 1)] {
            let reader = Arc::new(Reader::default());
            reader.fail("Film.1.mkv", Some(failed));
            let (app, provider) = app_with(films(1..=2), unchanged, reader.clone()).await;
            let tries = Tries::default();
            assert_eq!(run_once(&app, &tries).await, 1, "{failed:?}");
            assert_eq!(reader.read(), ["Film.1.mkv", "Film.2.mkv"], "{failed:?}");
            assert_eq!(tries.count("h001", "Film.1.mkv"), 1, "{failed:?}");
            assert!(!app.store.all_readings().await.contains_key("h001"));
            assert_eq!(
                provider.invalidate_calls.load(Ordering::SeqCst),
                dropped,
                "{failed:?}"
            );
        }
    }

    /// Ruling P: the CDN is the one players read from.
    #[tokio::test]
    async fn a_busy_cdn_ends_the_run() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::Busy));
        let (app, provider) = app_with(films(1..=3), unchanged, reader.clone()).await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(reader.read(), ["Film.1.mkv"]);
        assert_eq!(tries.count("h001", "Film.1.mkv"), 0);
        assert_eq!(provider.invalidate_calls.load(Ordering::SeqCst), 0);
    }

    /// Ruling Q: a 429 can be about one file, such as a limit on an address somebody is playing. It
    /// ends the run, and the next run asks for the others first, whether the CDN or the debrid
    /// service gave it.
    #[tokio::test]
    async fn a_file_that_is_always_busy_does_not_keep_the_others_unread() {
        for by_the_cdn in [true, false] {
            let reader = Arc::new(Reader::default());
            if by_the_cdn {
                reader.fail("Film.1.mkv", Some(ProbeError::Busy));
            }
            let throttle = |p: &mut MockProvider| {
                if !by_the_cdn {
                    p.resolve_status = HashMap::from([("t-h001".into(), 429)]);
                }
            };
            let (app, provider) = app_with(films(1..=3), throttle, reader.clone()).await;
            let tries = Tries::default();
            assert_eq!(run_once(&app, &tries).await, 0, "by the CDN: {by_the_cdn}");
            assert_eq!(run_once(&app, &tries).await, 2, "by the CDN: {by_the_cdn}");
            assert_eq!(
                *provider.resolve_calls.lock().unwrap(),
                ["t-h001", "t-h002", "t-h003", "t-h001"],
                "by the CDN: {by_the_cdn}"
            );
        }
    }

    /// Ruling O: one failed request can make a good file look like one with no tracks, so that is
    /// stored only when three runs in a row found it. The file keeps its place in the order
    /// meanwhile, and is read once in each of the three.
    #[tokio::test]
    async fn a_file_that_cannot_be_parsed_is_stored_with_no_tracks_after_three_runs() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::TracksNotFound));
        let (app, _) = app_with(films(1..=61), unchanged, reader.clone()).await;
        let tries = Tries::default();
        for run in 1..=2 {
            assert_eq!(run_once(&app, &tries).await, 29, "run {run}");
            assert_eq!(reader.read()[30 * (run - 1)], "Film.1.mkv");
            assert!(!app.store.all_readings().await.contains_key("h001"));
        }
        assert_eq!(run_once(&app, &tries).await, 3);
        let film = &app.store.all_readings().await["h001"]["Film.1.mkv"];
        assert_eq!((film.bytes, film.tracks.len()), (900 * MB, 0));
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(reader.read().len(), 63);
    }

    /// Rule 11 and ruling T: a reading that does not decode is read again, also of the one copy of a
    /// torrent DMM fetched, and the new one replaces it. That copy is due for its languages then, so
    /// it comes before one the job reads for its picture alone, the newer one here.
    #[tokio::test]
    async fn a_reading_that_does_not_decode_is_read_again_once() {
        let newer = TorrentRecord {
            added_at: fetched_single(1).added_at + 1,
            ..fetched_single(2)
        };
        let records = vec![
            ("h001".to_string(), fetched_single(1)),
            ("h002".into(), newer),
        ];
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(records, unchanged, reader.clone()).await;
        app.store
            .put_raw_row("file_languages", "h001|Film.1.mkv", b"not a reading");
        let tries = Tries::default();

        assert_eq!(run_once(&app, &tries).await, 2);
        let film = &app.store.all_readings().await["h001"]["Film.1.mkv"];
        assert_eq!(film.tracks, mkv(&["eng"], &["eng"]));
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(reader.read(), ["Film.1.mkv", "Film.2.mkv"]);
    }

    /// Ruling 16 of the points plan: a file due for its languages whose answer is always busy ends
    /// three runs, and the files due for their picture are read in the next. It ends the runs after
    /// that only once they are read.
    #[tokio::test]
    async fn a_file_that_is_always_busy_does_not_keep_the_pictures_unread() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::Busy));
        let (app, _) = app_with(films(1..=3), unchanged, reader.clone()).await;
        put_reading_from_before(&app, 2);
        put_reading_from_before(&app, 3);
        let tries = Tries::default();
        for run in 1..=3 {
            assert_eq!(run_once(&app, &tries).await, 0, "run {run}");
        }
        assert_eq!(reader.read(), ["Film.1.mkv"; 3]);
        assert_eq!(run_once(&app, &tries).await, 2);
        assert_eq!(reader.read()[3..5], ["Film.2.mkv", "Film.3.mkv"]);
    }

    /// A file that has a reading is due for its picture alone, so it is read while TMDB is down and
    /// when TMDB refuses its title. The single copy of a fetched torrent that has none is judged for
    /// its languages from then on, so it waits while TMDB is down, and is read without them only
    /// when TMDB refuses the title: else a single of a title TMDB does not know would wait for ever
    /// and hold back every comparison with it (ruling 42 of the points plan). A file due for its
    /// languages waits for them.
    #[tokio::test]
    async fn a_file_due_for_its_picture_alone_does_not_wait_for_its_title_s_languages() {
        let unfetched = |mut rec: TorrentRecord| {
            for title in &mut rec.titles {
                title.spoken_languages = None;
            }
            rec
        };
        for (status, files, titles) in [
            (503, vec!["Film.1.mkv"], vec![2]),
            (404, vec!["Film.1.mkv", "Film.3.mkv"], vec![2, 3]),
        ] {
            let library = vec![
                ("h001".to_string(), unfetched(by_hand(1))),
                ("h002".to_string(), unfetched(by_hand(2))),
                ("h003".to_string(), unfetched(fetched_single(3))),
            ];
            let reader = Arc::new(Reader::default());
            let (app, _) = app_with(library, unchanged, reader.clone()).await;
            put_reading_from_before(&app, 1);
            let asked = Mutex::new(HashSet::new());
            let failing = |tmdb_id: u64, _: MediaType| {
                asked.lock().unwrap().insert(tmdb_id);
                let status = reqwest::StatusCode::from_u16(status).unwrap();
                std::future::ready(Err(synthetic_status_error(status, b"no languages")))
            };
            let read = run_once_with(&app, &Tries::default(), failing).await;
            assert_eq!(read, files.len(), "{status}");
            assert_eq!(reader.read(), files, "{status}");
            let asked = asked.into_inner().unwrap();
            assert_eq!(asked, titles.into_iter().collect(), "{status}");
        }
    }

    /// Ruling 42 of the points plan: a fetched single in English of a Finnish film whose spoken
    /// languages were never fetched is judged by those once it is read, so it stays a checked copy.
    #[tokio::test]
    async fn a_fetched_single_stays_checked_once_it_is_read() {
        let mut single = fetched_single(1);
        single.titles[0].original_language = Some("fi".into());
        single.titles[0].spoken_languages = None;
        let library = vec![("h001".to_string(), single)];
        let (app, _) = app_with(library, unchanged, Arc::new(Reader::default())).await;
        let standing = async || {
            let store = &app.store;
            let records = store.all_torrents().await;
            let readings = store.all_readings().await;
            let readings = readings
                .into_iter()
                .map(|(hash, files)| {
                    let files = files.into_iter().map(|(path, r)| (path, Some(r)));
                    (hash, files.collect())
                })
                .collect();
            let prefs = &app.config.get().acquisition.prefs;
            let judged = Judged::of(&records, &readings, &Keeps::new(), prefs);
            judged.standing("h001", "Film.1.mkv", &crate::store::movie_slot(1))
        };
        assert_eq!(standing().await, Standing::Passed { stated: true });
        let known = |_, _| {
            std::future::ready(Ok(TitleDetails {
                title: "Film".into(),
                year: None,
                original_language: Some("fi".into()),
                spoken_languages: vec!["en".into()],
            }))
        };
        assert_eq!(run_once_with(&app, &Tries::default(), known).await, 1);
        assert_eq!(standing().await, Standing::Passed { stated: true });
    }

    /// Rule 16 of the points design and decision 1 of its plan: the one copy of a torrent DMM
    /// fetched is read too, and its languages and its video are stored.
    #[tokio::test]
    async fn a_fetched_single_is_read_for_its_picture() {
        let video = Video {
            codec: Some(Codec::Hevc),
            picture: Some(Picture::Hdr10),
            width: 3840,
            height: 1600,
            ..Default::default()
        };
        let mut reader = Reader::default();
        reader.videos.insert(path_of(1), video);
        let reader = Arc::new(reader);
        let records = vec![("h001".to_string(), fetched_single(1))];
        let (app, _) = app_with(records, unchanged, reader.clone()).await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 1);
        let film = &app.store.all_readings().await["h001"]["Film.1.mkv"];
        assert_eq!(film.video, Some(video));
        assert_eq!(film.tracks, mkv(&["eng"], &["eng"]));
        assert_eq!(run_once(&app, &tries).await, 0);
    }

    /// The file is judged by its name then. Both a file whose languages are known and one nobody has
    /// read are asked for once.
    #[tokio::test]
    async fn a_file_that_states_no_picture_is_read_once() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(films(1..=2), unchanged, reader.clone()).await;
        put_reading_from_before(&app, 1);
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 2);
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(reader.read(), ["Film.2.mkv", "Film.1.mkv"]);
        assert_eq!(provider.resolve_calls.lock().unwrap().len(), 2);
        let readings = app.store.all_readings().await;
        for id in 1..=2 {
            let film = &readings[&format!("h{id:03}")][&path_of(id)];
            assert_eq!(film.video, Some(Video::default()), "{id}");
        }
    }

    /// Rule 39 of the points design: whatever a file lacks, one read brings its picture and its
    /// sound, and a file 99f926c read for its picture is read once more. The languages stay known
    /// since the first read.
    #[tokio::test]
    async fn one_read_settles_the_picture_and_the_sound() {
        let mut tracks = mkv(&["rus"], &[]);
        tracks[0].format = Some(Sound::DdPlus);
        tracks[0].channels = Some(6);
        let mut reader = Reader::default();
        for id in 1..=3 {
            reader.tracks.insert(path_of(id), tracks.clone());
        }
        let reader = Arc::new(reader);
        let (app, _) = app_with(films(1..=3), unchanged, reader.clone()).await;
        put_reading_from_before(&app, 1);
        let row = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"rus","assumed":false}],"searched_at":null,"video":{"codec":null,"picture":null,"width":0,"height":0}}"#;
        let key = format!("h002|{}", path_of(2));
        app.store
            .put_raw_row("file_languages", &key, row.as_bytes());
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 3);
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(reader.read(), ["Film.3.mkv", "Film.1.mkv", "Film.2.mkv"]);
        let readings = app.store.all_readings().await;
        for id in 1..=3 {
            let film = &readings[&format!("h{id:03}")][&path_of(id)];
            assert_eq!(film.tracks, tracks, "{id}");
            assert_eq!(film.video, Some(Video::default()), "{id}");
            assert!(film.sound_read, "{id}");
            assert_eq!(film.at == 5, id < 3, "{id}");
        }
    }

    /// A file 99f926c read whose tracks can no longer be parsed keeps them, says nothing of its
    /// sound, and is not read for ever.
    #[tokio::test]
    async fn a_file_that_no_longer_parses_is_not_read_for_its_sound_for_ever() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::TracksNotFound));
        let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
        let before = Reading {
            sound_read: false,
            ..crate::languages::fixtures::reading(&["eng"], &["eng"])
        };
        let key = format!("h001|{}", path_of(1));
        app.store.put_raw_row(
            "file_languages",
            &key,
            &serde_json::to_vec(&before).unwrap(),
        );
        let tries = Tries::default();
        for _ in 1..=5 {
            run_once(&app, &tries).await;
        }
        assert_eq!(reader.read().len(), 3);
        let stored = app.store.all_readings().await["h001"]["Film.1.mkv"].clone();
        assert!(stored.last_read_at.is_some(), "it was read again");
        let after = Reading {
            sound_read: true,
            last_read_at: stored.last_read_at,
            ..before
        };
        assert_eq!(stored, after);
    }

    /// Store a reading in Russian, as the build before the picture was read wrote it, of the film
    /// `id` of [`films`].
    fn put_reading_from_before(app: &AppState, id: u64) {
        let row = r#"{"at":5,"bytes":9,"tracks":[{"kind":"Audio","language":"rus"}]}"#;
        let key = format!("h{id:03}|{}", path_of(id));
        app.store
            .put_raw_row("file_languages", &key, row.as_bytes());
    }

    /// The one copy of a torrent DMM fetched passed the check of its fetch. A read for its picture
    /// that finds nothing to parse in three runs costs it nothing, and it is not read again.
    #[tokio::test]
    async fn a_fetched_single_that_no_longer_parses_still_counts_as_its_fetch_left_it() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::TracksNotFound));
        let records = vec![("h001".to_string(), fetched_single(1))];
        let (app, _) = app_with(records.clone(), unchanged, reader.clone()).await;
        let standing = async || {
            let readings = app.store.try_all_readings().await.unwrap();
            let prefs = &app.config.get().acquisition.prefs;
            Judged::of(&records, &readings, &Default::default(), prefs).standing(
                "h001",
                "Film.1.mkv",
                &crate::store::movie_slot(1),
            )
        };
        let tries = Tries::default();
        for run in 1..=5 {
            run_once(&app, &tries).await;
            assert_eq!(
                standing().await,
                Standing::Passed { stated: true },
                "run {run}"
            );
        }
        assert_eq!(stored(&app).await, 1);
        assert_eq!(reader.read().len(), 3);
    }

    /// Rule 16 of the points design: the languages stored for a file stay valid when the read for
    /// its picture finds nothing to parse. That is stored after three runs, as for any file.
    #[tokio::test]
    async fn a_file_that_no_longer_parses_keeps_its_languages() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::TracksNotFound));
        let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
        put_reading_from_before(&app, 1);
        let tries = Tries::default();
        for (run, read, video) in [
            (1, 0, None),
            (2, 0, None),
            (3, 1, Some(Video::default())),
            (4, 0, Some(Video::default())),
        ] {
            let (did, logs) = capture_async(tracing::Level::INFO, run_once(&app, &tries)).await;
            assert_eq!(did, read, "run {run}");
            // The line counts the languages the file keeps, not the tracks nobody could read.
            let counted = "read 1 file(s): 1 with the wrong sound, 0 without the wanted subtitles, 1 that state no picture; 0 still due";
            assert_eq!(logs.contains(counted), read == 1, "run {run}: {logs}");
            let film = &app.store.all_readings().await["h001"]["Film.1.mkv"];
            assert_eq!(film.tracks, mkv(&["rus"], &[]), "run {run}");
            assert_eq!(film.video, video, "run {run}");
        }
        assert_eq!(reader.read().len(), 3);
    }

    /// While the readings table cannot be read it is not known what is unread, so nothing is.
    #[tokio::test]
    async fn a_run_reads_nothing_while_the_readings_cannot_be_read() {
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(films(1..=2), unchanged, reader.clone()).await;
        app.store.make_json_table_unreadable("file_languages");
        assert_eq!(run_once(&app, &Tries::default()).await, 0);
        assert!(reader.read().is_empty());
    }

    #[tokio::test]
    async fn a_file_that_failed_to_parse_once_is_read_when_it_parses() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::Unsupported));
        let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(stored(&app).await, 0);
        reader.fail("Film.1.mkv", None);
        assert_eq!(run_once(&app, &tries).await, 1);
        let film = &app.store.all_readings().await["h001"]["Film.1.mkv"];
        assert_eq!(film.tracks, mkv(&["eng"], &["eng"]));
    }

    /// A read with no answer is none of the three, and the count starts again after it.
    #[tokio::test]
    async fn a_read_with_no_answer_starts_the_count_of_unparsed_reads_again() {
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
        let tries = Tries::default();
        for failed in [
            ProbeError::TracksNotFound,
            ProbeError::Corrupt,
            ProbeError::Transient,
            ProbeError::Transient,
            ProbeError::Unsupported,
            ProbeError::TracksNotFound,
        ] {
            reader.fail("Film.1.mkv", Some(failed));
            assert_eq!(run_once(&app, &tries).await, 0, "{failed:?}");
            assert_eq!(stored(&app).await, 0, "{failed:?}");
        }
        assert_eq!(run_once(&app, &tries).await, 1);
        assert_eq!(stored(&app).await, 1);
    }

    /// The write that fails is the third run's.
    #[tokio::test]
    async fn an_unparsed_file_that_cannot_be_stored_is_a_try_with_no_answer() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::TracksNotFound));
        let (mut app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
        let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
        let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
        for (hash, rec) in app.store.try_all_torrents().await.unwrap() {
            store.put_torrent(hash, rec).await.unwrap();
        }
        let infos = app.store.try_all_infos().await.unwrap();
        store.put_infos(infos.into_iter().collect()).await.unwrap();
        finish_setup(&store).await;
        app.store = store;
        app.engine = engine_over(&app, reader);
        let tries = Tries::default();
        for _ in 0..2 {
            assert_eq!(run_once(&app, &tries).await, 0);
            assert_eq!(tries.count("h001", "Film.1.mkv"), 0);
        }
        switch.arm_after(0, per_commit);
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(tries.count("h001", "Film.1.mkv"), 1);
    }

    #[tokio::test]
    async fn a_busy_service_ends_the_run() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(
            films(1..=4),
            |p| p.resolve_status = HashMap::from([("t-h002".into(), 429)]),
            reader.clone(),
        )
        .await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 1);
        assert_eq!(
            *provider.resolve_calls.lock().unwrap(),
            ["t-h001", "t-h002"]
        );
        assert_eq!(
            tries.count("h002", "Film.2.mkv"),
            0,
            "a busy answer is no try with no answer"
        );
    }

    #[tokio::test]
    async fn a_run_waits_for_setup_and_a_suspect_listing() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_before(films(1..=1), unchanged, reader.clone()).await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(provider.get_torrents_calls.load(Ordering::SeqCst), 0);
        finish_setup(&app.store).await;
        assert_eq!(run_once(&app, &tries).await, 1);

        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(films(1..=1), |p| p.torrents = vec![], reader.clone()).await;
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(provider.get_torrents_calls.load(Ordering::SeqCst), 1);
        assert!(reader.read().is_empty());
    }

    /// A leaving title cannot be told from another then.
    #[tokio::test]
    async fn a_run_reads_nothing_while_the_lists_cannot_be_read() {
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
        app.store.put_undecodable_list_row(ListTable::Leaving);
        assert_eq!(run_once(&app, &Tries::default()).await, 0);
        assert!(reader.read().is_empty());
    }

    #[tokio::test]
    async fn a_waiting_move_ends_the_run_at_the_next_file() {
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(films(1..=3), unchanged, reader.clone()).await;
        *reader.moving.lock().unwrap() = Some(app.run_gate.clone());
        assert_eq!(run_once(&app, &Tries::default()).await, 1);
        assert_eq!(reader.read(), ["Film.1.mkv"]);
        assert_eq!(stored(&app).await, 1, "the file in hand is still stored");
    }

    /// TMDB can take longer over a title than a switch waits, so the run looks again before it asks
    /// the debrid service for the file.
    #[tokio::test]
    async fn a_move_that_comes_while_tmdb_is_asked_ends_the_run_before_the_file() {
        let mut rec = by_hand(1);
        rec.titles = vec![film(1, "Film", "2001")];
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(vec![("h001".into(), rec)], unchanged, reader.clone()).await;
        let details = |_, _| {
            let gate = app.run_gate.clone();
            async move {
                have_a_switch_wait(gate).await;
                Ok(TitleDetails {
                    title: "Film".into(),
                    year: None,
                    original_language: Some("en".into()),
                    spoken_languages: vec!["en".into()],
                })
            }
        };
        let tries = Tries::default();
        assert_eq!(run_once_with(&app, &tries, details).await, 0);
        assert!(provider.resolve_calls.lock().unwrap().is_empty());
        assert_eq!(tries.count("h001", "Film.1.mkv"), 0);
    }

    /// Ruling I and rule 12: under the title's own sound, a title whose languages were never fetched
    /// waits for them, even when its original language is recorded. TMDB is asked once a run for
    /// each title. An outage is no try of its files; a refusal is one, so a title TMDB does not
    /// know is not asked about at every run for good.
    #[tokio::test]
    async fn a_title_whose_languages_tmdb_cannot_give_waits() {
        let unfetched = || {
            let mut rec = by_hand(1);
            rec.titles = vec![film(1, "Film", "2001")];
            rec
        };
        let library = || {
            vec![
                ("h001".to_string(), unfetched()),
                ("h001b".to_string(), unfetched()),
                ("h002".to_string(), by_hand(2)),
            ]
        };
        let asked = AtomicUsize::new(0);
        let failing = |status: u16| {
            let asked = &asked;
            move |tmdb_id: u64, media_type: MediaType| {
                assert_eq!((tmdb_id, media_type), (1, MediaType::Movie));
                asked.fetch_add(1, Ordering::SeqCst);
                let status = reqwest::StatusCode::from_u16(status).unwrap();
                std::future::ready(Err(synthetic_status_error(status, b"no languages")))
            }
        };
        for (status, tries_noted) in [(503, 0), (404, 1)] {
            let reader = Arc::new(Reader::default());
            let (app, _) = app_with(library(), unchanged, reader.clone()).await;
            let tries = Tries::default();
            asked.store(0, Ordering::SeqCst);
            assert_eq!(run_once_with(&app, &tries, failing(status)).await, 1);
            assert_eq!(reader.read(), ["Film.2.mkv"], "{status}");
            assert_eq!(asked.load(Ordering::SeqCst), 1, "{status}");
            for hash in ["h001", "h001b"] {
                assert_eq!(tries.count(hash, "Film.1.mkv"), tries_noted, "{status}");
            }

            // With the languages: both files are read, and both records keep the languages.
            let known = |_, _| {
                std::future::ready(Ok(TitleDetails {
                    title: "Film".into(),
                    year: None,
                    original_language: Some("en".into()),
                    spoken_languages: vec!["en".into(), "fr".into()],
                }))
            };
            assert_eq!(run_once_with(&app, &tries, known).await, 2, "{status}");
            for hash in ["h001", "h001b"] {
                let rec = app.store.get_torrent(hash.into()).await.unwrap();
                assert_eq!(
                    rec.titles[0].spoken_languages,
                    Some(vec!["en".to_string(), "fr".to_string()])
                );
            }
        }

        // A sound language of the admin's own needs none of the title's.
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(library(), unchanged, reader.clone()).await;
        want(&app, AudioReq::Lang("en".into()));
        assert_eq!(
            run_once_with(&app, &Tries::default(), failing(503)).await,
            3
        );
    }

    /// The upgrade engine, dedup and the removals wait for files that are played, not for these.
    #[tokio::test]
    async fn a_read_does_not_count_as_playback() {
        let (app, _) = app_with(films(1..=1), unchanged, Arc::new(Reader::default())).await;
        assert_eq!(run_once(&app, &Tries::default()).await, 1);
        assert!(app.read_activity.all_idle(Duration::from_secs(3600)).await);
    }

    #[tokio::test]
    async fn nothing_due_asks_the_provider_nothing() {
        let (app, provider) = app_with(films(1..=2), unchanged, Arc::new(Reader::default())).await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 2);
        assert_eq!(provider.get_torrents_calls.load(Ordering::SeqCst), 1);
        assert_eq!(run_once(&app, &tries).await, 0);
        assert_eq!(provider.get_torrents_calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.resolve_calls.lock().unwrap().len(), 2);
    }

    /// The torrent left the account, or was listed again under another id, after the run listed it.
    #[tokio::test]
    async fn a_torrent_that_left_or_changed_its_id_does_not_stop_the_run() {
        let reader = Arc::new(Reader::default());
        let (app, _) = app_with(
            films(1..=2),
            |p| {
                p.resolve_by_link = false;
                p.unavailable_torrent_ids = HashSet::from(["t-h001".to_string()]);
                p.resolved_url = Some("cdn:Film.2.mkv".into());
            },
            reader.clone(),
        )
        .await;
        let tries = Tries::default();
        assert_eq!(run_once(&app, &tries).await, 1);
        assert_eq!(reader.read(), ["Film.2.mkv"]);
        let readings = app.store.all_readings().await;
        assert!(!readings.contains_key("h001"));
        assert!(readings.contains_key("h002"));
        assert_eq!(tries.count("h001", "Film.1.mkv"), 1);
        assert_eq!(tries.count("h002", "Film.2.mkv"), 0);
    }

    /// The cached file list of a torrent whose id is no longer listed would only give a dead
    /// address.
    #[tokio::test]
    async fn a_run_asks_for_no_hidden_copy_and_by_no_old_id() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(
            films(1..=3),
            |p| p.torrents[1].id = "t-new".into(),
            reader.clone(),
        )
        .await;
        app.repair_manager
            .set_state_for_test("t-h001", crate::repair::RepairState::Broken)
            .await;
        assert_eq!(run_once(&app, &Tries::default()).await, 1);
        assert_eq!(*provider.resolve_calls.lock().unwrap(), ["t-h003"]);
    }

    #[tokio::test]
    async fn the_run_says_what_it_read() {
        let path = |e: u32| format!("S01E{e:03}.mkv");
        let pack = added_directly(
            vec![a_show()],
            (1..=352)
                .map(|e| episode_file(&path(e), MB, 7, &[(1, e)]))
                .collect(),
        );
        let mut reader = Reader::default();
        for e in 1..=4 {
            reader.tracks.insert(path(e), mkv(&["rus"], &["eng"]));
        }
        for e in 5..=6 {
            reader.tracks.insert(path(e), mkv(&["eng"], &["rus"]));
        }
        // Unchecked for its tracks, which the line does not count.
        reader.tracks.insert(path(7), vec![]);
        // All but two of the thirty leave out their picture, one of the two its codec.
        for (e, codec) in [(8, Some(Codec::H264)), (9, None)] {
            let video = Video {
                codec,
                picture: Some(Picture::Sdr),
                ..Video::default()
            };
            reader.videos.insert(path(e), video);
        }
        let (app, _) = app_with(vec![("aa".into(), pack)], unchanged, Arc::new(reader)).await;
        let (read, logs) =
            capture_async(tracing::Level::INFO, run_once(&app, &Tries::default())).await;
        assert_eq!(read, 30);
        assert!(
            logs.contains(
                "read 30 file(s): 4 with the wrong sound, 2 without the wanted subtitles, 28 that state no picture; 322 still due"
            ),
            "{logs}"
        );
        assert_eq!(logs.lines().count(), 1, "{logs}");

        let (app, _) = app_with(
            films(1..=1),
            |p| p.resolve_by_link = false,
            Arc::new(Reader::default()),
        )
        .await;
        let (read, logs) =
            capture_async(tracing::Level::INFO, run_once(&app, &Tries::default())).await;
        assert_eq!((read, logs.as_str()), (0, ""));
    }

    /// Ruling 72 of the points plan: a file that gives no answer for a week is named in the line of
    /// each run that reads something, and gets a line of its own once a day, when it is tried again
    /// and nothing else is read. A read that found nothing to parse is an answer, so it starts the
    /// week again.
    #[tokio::test]
    async fn the_run_says_how_many_files_gave_no_answer_for_a_week() {
        let reader = Arc::new(Reader::default());
        reader.fail("Film.1.mkv", Some(ProbeError::Transient));
        reader.fail("Film.2.mkv", Some(ProbeError::Unsupported));
        let (app, _) = app_with(films(1..=2), unchanged, reader.clone()).await;
        let tries = Tries::default();
        let days_pass = |days: u64| {
            for tried in tries.all().values_mut() {
                tried.at = tried.at.saturating_sub(days * DAY);
                tried.since = tried.since.map(|since| since - days * DAY);
            }
        };
        let run = || capture_async(tracing::Level::INFO, run_once(&app, &tries));
        assert_eq!(run().await, (0, String::new()));
        days_pass(6);
        assert_eq!(run().await, (0, String::new()), "six days");
        days_pass(1);
        reader.fail("Film.2.mkv", None);
        let (read, logs) = run().await;
        assert_eq!(read, 1);
        let told = "1 still due; 1 gave no answer for a week";
        assert!(logs.contains(told), "{logs}");
        assert_eq!(run().await, (0, String::new()), "it waits its day");
        days_pass(1);
        let (read, logs) = run().await;
        assert_eq!(read, 0);
        let told = "1 file(s) gave no answer for a week";
        assert!(logs.contains(told), "{logs}");
        assert_eq!(logs.lines().count(), 1, "{logs}");
        days_pass(1);
        reader.fail("Film.1.mkv", Some(ProbeError::Unsupported));
        assert_eq!(run().await, (0, String::new()), "it answered");
        reader.fail("Film.1.mkv", Some(ProbeError::Transient));
        assert_eq!(run().await, (0, String::new()), "the week starts again");
    }

    /// The line counts the files a comparison waits for, and one waits for a file that is due for
    /// its sound alone only while the points of the sound can make a difference (rule 40 of the
    /// points design).
    #[tokio::test]
    async fn the_run_counts_a_silent_file_due_for_its_sound_alone_only_while_that_counts() {
        for counts in [false, true] {
            let reader = Arc::new(Reader::default());
            reader.fail("Film.1.mkv", Some(ProbeError::Transient));
            let (app, _) = app_with(films(1..=1), unchanged, reader.clone()).await;
            let mut config = (*app.config.get()).clone();
            config.acquisition.prefs.points.dts.never = counts;
            app.config.set(config);
            let before = Reading {
                sound_read: false,
                ..reading(&["eng"], &["eng"])
            };
            let row = serde_json::to_vec(&before).unwrap();
            let key = format!("h001|{}", path_of(1));
            app.store.put_raw_row("file_languages", &key, &row);
            let tries = Tries::default();
            let run = || capture_async(tracing::Level::INFO, run_once(&app, &tries));
            assert_eq!(run().await, (0, String::new()));
            for tried in tries.all().values_mut() {
                tried.at -= 8 * DAY;
                tried.since = tried.since.map(|since| since - 8 * DAY);
            }
            let (read, said) = run().await;
            let line = "languages: 1 file(s) gave no answer for a week";
            assert_eq!((read, said.contains(line)), (0, counts), "{said}");
            assert_eq!(said.is_empty(), !counts, "{said}");
            assert_eq!(reader.read().len(), 2);
        }
    }

    #[tokio::test]
    async fn the_scheduler_runs_the_job() {
        let (app, _) = app_with(films(1..=1), unchanged, Arc::new(Reader::default())).await;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let jobs = tokio::spawn(crate::scheduler::run(app.clone(), shutdown));
        let read = tokio::time::timeout(Duration::from_secs(20), async {
            while stored(&app).await == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        stop.send(true).unwrap();
        jobs.await.unwrap();
        read.expect("the job read the file");
    }

    /// Ruling M: a correction, a switch and a renumbering wake the scan, and the job keeps to its
    /// quarter of an hour through all of them.
    #[tokio::test]
    async fn a_nudge_of_the_scan_does_not_run_the_job() {
        let reader = Arc::new(Reader::default());
        let (app, provider) = app_with(films(1..=40), unchanged, reader.clone()).await;
        let until = |what: &'static str, done: Box<dyn Fn() -> bool>| async move {
            tokio::time::timeout(Duration::from_secs(20), async {
                while !done() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect(what);
        };
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let jobs = tokio::spawn(crate::scheduler::run(app.clone(), shutdown));
        let read = reader.clone();
        until("the first run", Box::new(move || read.read().len() == 30)).await;
        let listings = provider.get_torrents_calls.clone();
        let before = listings.load(Ordering::SeqCst);
        app.scan_nudge.send_modify(|n| *n = n.wrapping_add(1));
        until(
            "the scan the nudge woke",
            Box::new(move || listings.load(Ordering::SeqCst) > before),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.send(true).unwrap();
        jobs.await.unwrap();
        assert_eq!(reader.read().len(), 30);
    }
}
