//! The checks of a staged release: its title, its tracks, and whether its files as read are still
//! worth the swap.

use super::copies::{held_copy, ReadFiles};
use super::memory::{
    note_answered, note_of_no_use, note_unanswered, remember_unreadable_pack, NoUse,
};
use super::pass::UpgradePass;
use super::staging::discard_staged;
use super::UpgradeSkip;
use crate::acquire::TitleCheck;
use crate::app_state::AppState;
use crate::now_unix_secs as now_secs;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::OwnedStatus;
use crate::torrents::{FileRecord, Files, Origin, Placement, TitleCopy, TorrentRecord};
use tracing::{debug, info, warn};

/// Why a release that passed its check is dropped before its swap (rule 17 of the points design).
pub(super) const LESS_THAN_ITS_NAME: &str = "its file is not worth what its name said";

/// The files of the staged torrent `info`, fetched for the show `tmdb_id`, as the scan will place
/// them: each on its episodes, read in one numbering for each name group, as the check reads them,
/// under the show's translation `numbering` for the episode `searched` it was fetched for
/// ([`crate::schema_v10::show_placements`], rule 12), every such file at the recorded release
/// `quality` (`Store::place_unread`). Every name group ([`crate::placing::name_groups`]) is read as
/// the show's here; the scan places each group but the show's own by a TMDB search for it, and
/// leaves out of the show a group TMDB does not match to it, so its record can then hold fewer of
/// these files. A file the release's `corrections` place is placed as its correction says, whatever
/// its name gives (rule 6 of the re-match design, ruling 8), as
/// [`crate::acquire::episode_files_as_corrected`] maps it, and takes no part in choosing the
/// numbering of the others.
pub(super) fn staged_show_files(
    info: &crate::rd_client::TorrentInfo,
    tmdb_id: u64,
    quality: &QualitySummary,
    corrections: &[crate::corrections::Correction],
    numbering: Option<&crate::numbering::Numbering>,
    searched: Option<crate::numbering::Ep>,
) -> Vec<FileRecord> {
    let corrected = crate::corrections::by_listed_path(corrections, info);
    let videos = crate::vfs::emittable_video_files(info);
    let uncorrected: Vec<&crate::rd_client::TorrentFile> = videos
        .iter()
        .copied()
        .filter(|f| !corrected.contains_key(&f.path))
        .collect();
    let mut by_name =
        crate::schema_v10::show_placements(info, &uncorrected, tmdb_id, numbering, searched)
            .into_iter();
    videos
        .iter()
        .map(|f| {
            let (placement, numbering) = match corrected.get(&f.path) {
                Some(c) => (c.to.clone(), c.numbering),
                None => by_name.next().unwrap_or((
                    Placement::Nothing { beside: None },
                    crate::numbering::FileNumbering::AsNamed,
                )),
            };
            FileRecord {
                path: f.path.clone(),
                bytes: f.bytes,
                quality: match placement {
                    Placement::Nothing { .. } => None,
                    _ => Some(quality.clone()),
                },
                placement,
                numbering,
            }
        })
        .collect()
}

/// Each episode of the show `title` that the staged torrent `info` supplies, at the quality
/// [`episode_quality`] will read it at once the scan has placed the torrent: its files as
/// [`staged_show_files`] places them, and the episode at the file a slot would be given
/// ([`crate::selection::episode_file`]), judged by what `read` holds of each under `prefs`.
pub(super) fn staged_episode_quality(
    info: &crate::rd_client::TorrentInfo,
    title: crate::torrents::HeldTitle,
    quality: &QualitySummary,
    corrections: &[crate::corrections::Correction],
    numbering: Option<&crate::numbering::Numbering>,
    searched: Option<crate::numbering::Ep>,
    (read, prefs): (&ReadFiles, &crate::config::QualityPrefs),
) -> std::collections::BTreeMap<(u32, u32), QualitySummary> {
    let tmdb_id = title.tmdb_id;
    let files = staged_show_files(info, tmdb_id, quality, corrections, numbering, searched);
    let wanted = crate::languages::Wanted::of_title(prefs, &title);
    let ([(hash, placed)], judged) =
        staged_as_judged(&info.hash, title, files, corrections, (read, prefs));
    crate::selection::episode_files(&judged, &hash, &placed, tmdb_id, None, prefs)
        .into_iter()
        .map(|(episode, serving)| {
            let path = &serving.file.path;
            let reading = read.get(path).and_then(Option::as_ref);
            let served = crate::languages::file_quality(quality, path, reading, &wanted);
            (episode, served)
        })
        .collect()
}

/// The staged torrent `hash` of the show `title` as its record will be with `files`, some of them
/// placed by its `corrections`, and what each of them counts as under `prefs` by what `read` holds.
/// The files are those the debrid service lists, and nobody keeps one of a release that is not in
/// the account yet, so nothing more is known that says which is a clip
/// ([`crate::selection::is_a_clip`]).
fn staged_as_judged(
    hash: &str,
    title: crate::torrents::HeldTitle,
    files: Vec<FileRecord>,
    corrections: &[crate::corrections::Correction],
    (read, prefs): (&ReadFiles, &crate::config::QualityPrefs),
) -> ([(String, TorrentRecord); 1], crate::languages::Judged) {
    let placed = TorrentRecord {
        origin: Origin::Fetched,
        added_at: 0,
        first_written: None,
        status: OwnedStatus::Verified,
        fetched_for: None,
        shown_only: false,
        files: Files::Read(files),
        titles: vec![title],
        re_added: None,
    };
    let hash = hash.to_ascii_lowercase();
    let readings = [(hash.clone(), read.clone())].into();
    let corrections = crate::corrections::AllCorrections {
        by_hash: [(hash.clone(), corrections.to_vec())].into(),
        ..Default::default()
    };
    let records = [(hash, placed)];
    let judged = crate::languages::Judged::of(&records, &readings, &Default::default(), prefs)
        .with_corrections(&records, &corrections);
    (records, judged)
}

/// Whether a staging probe for the in-hand representative `rec`, or for ANY torrent in `hashes` read
/// as a copy of `rec`'s title (the show paths probe with each record's own request), would check no
/// audio language ([`crate::acquire::AcquisitionEngine::audio_unchecked`]).
pub(super) async fn audio_unchecked_in_group(
    app: &UpgradePass<'_>,
    hashes: &[String],
    rec: &TitleCopy,
) -> bool {
    if app
        .engine
        .audio_unchecked(&app.config.acquisition.prefs, &rec.request)
    {
        return true;
    }
    for h in hashes {
        if let Some(r) = held_copy(app, h, rec.request.kind, rec.request.tmdb_id).await {
            if app
                .engine
                .audio_unchecked(&app.config.acquisition.prefs, &r.request)
            {
                return true;
            }
        }
    }
    false
}

/// The probe every upgrade staging site adopts on: [`crate::acquire::AcquisitionEngine::probe_file`],
/// except that a `Pass` which checked no audio language
/// ([`crate::acquire::AcquisitionEngine::audio_unchecked`]: no language known for the title under
/// `AUDIO_LANGUAGE=original`) counts as `Accept`. Nothing checked its audio, so the upgrade must not
/// adopt it as a checked copy and prune the one it replaces; like any `Accept` it is discarded
/// without blacklisting. A read that failed for the account or the line leaves the release out of
/// those that failed ([`UpgradePass::was_not_at_fault`]).
async fn staging_probe(
    app: &UpgradePass<'_>,
    info: &crate::rd_client::TorrentInfo,
    hash: &str,
    file_path: &str,
    req: &crate::store::AcquireRequest,
) -> crate::acquire::VerifyResult {
    match app
        .engine
        .probe_file(&app.config.acquisition.prefs, info, hash, file_path, req)
        .await
    {
        crate::acquire::VerifyResult::Pass
            if app
                .engine
                .audio_unchecked(&app.config.acquisition.prefs, req) =>
        {
            crate::acquire::VerifyResult::Accept
        }
        verdict @ crate::acquire::VerifyResult::Defer {
            of_the_release: false,
        } => {
            app.was_not_at_fault(req.kind, req.tmdb_id, hash);
            verdict
        }
        verdict => verdict,
    }
}

/// A staged candidate as [`check_staged`] judges it: its infohash, the torrent id its add returned
/// and its `TorrentInfo` after the file selection, with the release's corrections
/// ([`staging_corrections`]).
#[derive(Clone, Copy)]
pub(super) struct StagedCandidate<'a> {
    pub(super) hash: &'a str,
    pub(super) torrent_id: &'a str,
    pub(super) fresh: &'a crate::rd_client::TorrentInfo,
    pub(super) corrections: &'a [crate::corrections::Correction],
    /// The show's translation, which the site read once and read the release's episodes in, and
    /// the TMDB episode the release was searched for: the title check looks for the number the
    /// release's numbering gives the episode checked ([`crate::acquire::number_as_named`]). `None`
    /// for a film and for a show numbered alike.
    pub(super) numbering: Option<&'a crate::numbering::Numbering>,
    pub(super) searched: Option<crate::numbering::Ep>,
}

/// The corrections of the release `hash`, read before a staging site adds it, so the files it
/// checks and the episodes it maps are chosen as the fetch chooses them (ruling 8): a file the
/// corrections place on the title is the one checked, and the episodes its files supply are those
/// [`crate::acquire::episode_files_as_corrected`] gives. A read that fails stages nothing and
/// defers.
pub(super) async fn staging_corrections(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    hash: &str,
) -> Result<Vec<crate::corrections::Correction>, UpgradeSkip> {
    app.store
        .corrections_of(hash.to_string())
        .await
        .map_err(|e| {
            warn!(
                "upgrade: tmdb {tmdb_id} — the corrections of {} could not be read ({e}); not staging it",
                short_hash(hash)
            );
            UpgradeSkip::Deferred("the corrections could not be read".into())
        })
}

/// Why [`check_staged`] turned a staged candidate down. The candidate has already been deleted
/// ([`discard_staged`]) and, where the verdict says something is wrong with it, blacklisted.
#[derive(Debug)]
pub(super) enum StagedReject {
    /// A wrong title or a probe reject (both blacklisted), or tracks that couldn't be checked (an
    /// `Accept`, not blacklisted: nothing is known to be wrong with it). Try the next candidate.
    /// `why` says what happened; `reason` is the blacklist's reason, or `Unverifiable` for tracks
    /// that could not be checked, which a pick that fails is noted with ([`stage_pick`]).
    NextCandidate { why: String, reason: &'static str },
    /// The title check had no verdict (TMDB unreachable). Not blacklisted.
    TitleUnavailable,
    /// The probe deferred (a CDN fetch failed transiently). Not blacklisted.
    ProbeDeferred,
}

impl StagedReject {
    /// The movie and per-episode paths' reading: the next candidate on a rejected one, and a
    /// deferral when there was no verdict.
    pub(super) fn into_skip(self) -> UpgradeSkip {
        match self {
            StagedReject::NextCandidate { why, .. } => UpgradeSkip::NoChange(why),
            StagedReject::TitleUnavailable => {
                UpgradeSkip::Deferred("title check unavailable (TMDB unreachable)".into())
            }
            StagedReject::ProbeDeferred => UpgradeSkip::Deferred("probe deferred".into()),
        }
    }
}

/// The two gates every upgrade staging site runs on a staged, cached candidate before adopting it.
/// First the title check of `path`, on the whole path and the torrent name as `observe` checks
/// it, so a file whose name names no title is identified by its folder or torrent. Then the staging
/// probe of that file under `probe_req` ([`staging_probe`]), the same audio/subtitle gate as
/// acquisition. Unlike acquisition, an upgrade adopts only a `Pass`: an `Accept` (the tracks
/// couldn't be checked) is dropped, so an upgrade never swaps a checked copy for an unchecked one.
/// A rejected candidate is deleted, and a wrong title (`WrongTitle`) or a probe reject (its reason)
/// is blacklisted under `(kind, tmdb_id)`. Each site maps the [`StagedReject`] to its own next step.
pub(super) async fn check_staged(
    app: &UpgradePass<'_>,
    staged: StagedCandidate<'_>,
    path: &str,
    kind: MediaKind,
    tmdb_id: u64,
    episode: (Option<u32>, Option<u32>),
    probe_req: &crate::store::AcquireRequest,
) -> Result<(), StagedReject> {
    let Err(fail) = check_file(app, &staged, path, kind, tmdb_id, episode, probe_req).await else {
        note_answered(app, kind, tmdb_id, staged.hash);
        return Ok(());
    };
    // One accepted only because no language is known for the title is not noted: the languages may
    // come.
    let prefs = &app.config.acquisition.prefs;
    if fail == FileFail::Unverifiable && !app.engine.audio_unchecked(prefs, probe_req) {
        note_of_no_use(app, kind, tmdb_id, staged.hash, NoUse::Title);
    }
    Err(turn_down(app, &staged, kind, tmdb_id, fail).await)
}

/// Delete the staged candidate `staged` that a check turned down for `fail`, blacklisting it under
/// `(kind, tmdb_id)` for a wrong title or a probe reject, and say what the staging site does next.
/// A check that gave no answer is counted for the title ([`note_unanswered`]), and one that gave one
/// ends the count ([`note_answered`]).
async fn turn_down(
    app: &UpgradePass<'_>,
    staged: &StagedCandidate<'_>,
    kind: MediaKind,
    tmdb_id: u64,
    fail: FileFail,
) -> StagedReject {
    let StagedCandidate {
        hash, torrent_id, ..
    } = *staged;
    discard_staged(app, hash, torrent_id).await;
    if !matches!(fail, FileFail::ProbeDeferred | FileFail::TitleUnavailable) {
        note_answered(app, kind, tmdb_id, hash);
    }
    let blacklist = |reason: &'static str| async move {
        let _ = app
            .store
            .blacklist_add(kind, tmdb_id, hash.to_string(), reason, now_secs())
            .await;
    };
    match fail {
        FileFail::WrongTitle => {
            blacklist("WrongTitle").await;
            StagedReject::NextCandidate {
                why: "title mismatch".into(),
                reason: "WrongTitle",
            }
        }
        FileFail::TitleUnavailable => {
            app.was_not_at_fault(kind, tmdb_id, hash);
            StagedReject::TitleUnavailable
        }
        FileFail::Unverifiable => StagedReject::NextCandidate {
            why: "unverifiable release".into(),
            reason: crate::picking::UNVERIFIABLE,
        },
        FileFail::ProbeRejected(reason) => {
            blacklist(reason).await;
            StagedReject::NextCandidate {
                why: format!("probe rejected: {reason}"),
                reason,
            }
        }
        FileFail::ProbeDeferred => {
            note_unanswered(app, kind, tmdb_id, hash);
            StagedReject::ProbeDeferred
        }
    }
}

/// Why [`check_file`] turned a file down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileFail {
    /// The title check found another title.
    WrongTitle,
    /// The title check had no verdict (TMDB unreachable).
    TitleUnavailable,
    /// The probe could not read the tracks (an `Accept`).
    Unverifiable,
    /// The probe rejected the file, for this blacklist reason.
    ProbeRejected(&'static str),
    /// The probe deferred (a CDN fetch failed transiently).
    ProbeDeferred,
}

/// The two checks of [`check_staged`] on the file `path` of the release `staged`, with nothing
/// deleted or blacklisted: the title check of `path` on the whole path and the torrent name, then
/// the staging probe of that file under `probe_req` ([`staging_probe`]). Only a `Pass` passes.
pub(super) async fn check_file(
    app: &UpgradePass<'_>,
    staged: &StagedCandidate<'_>,
    path: &str,
    kind: MediaKind,
    tmdb_id: u64,
    episode: (Option<u32>, Option<u32>),
    probe_req: &crate::store::AcquireRequest,
) -> Result<(), FileFail> {
    check_title(app, staged, path, kind, tmdb_id, episode, probe_req).await?;
    let StagedCandidate { hash, fresh, .. } = *staged;
    probe_verdict(staging_probe(app, fresh, hash, path, probe_req).await)
}

/// Whether a file of a staged release, at its quality as read, is still worth the swap.
pub(super) type StillImproves<'a> = dyn Fn(&QualitySummary) -> bool + Sync + 'a;

/// Rule 17 of the points design, asked of the release `cand`, staged as `torrent_id` for the film or
/// an episode of `title`, once its file at `path` has passed its check, which stored what it read:
/// whether the file is still worth the swap (`still_improves`), as the names of `cand` were. One
/// that is not is deleted and not blacklisted, and the next candidate is tried. What its file is is
/// noted for the title, and every later search for it ranks the release by that, also where the
/// result names no file or another one (ruling 44 of the points plan).
///
/// A reading that is not there or cannot be read back says nothing of the file, so the release is
/// deleted and the title waits (ruling 35 of the points plan): the next candidate can be a lesser
/// one, and once it is swapped in, this one may never replace it.
pub(super) async fn worth_the_swap(
    app: &UpgradePass<'_>,
    title: &crate::keeping::TitleKey,
    cand: &release::ReleaseInfo,
    torrent_id: &str,
    path: &str,
    req: &crate::store::AcquireRequest,
    still_improves: &StillImproves<'_>,
) -> Result<(), UpgradeSkip> {
    let hash = &cand.info_hash;
    let (kind, tmdb_id) = (MediaKind::from(&title.0), title.1);
    let (read, _) = app.store.try_languages_of(hash).await.unwrap_or_default();
    let wanted = crate::languages::Wanted::of(&app.config.acquisition.prefs, req);
    let release = QualitySummary::of(cand);
    let Some(file) = quality_as_read(&read, path, &release, &wanted) else {
        discard_staged(app, hash, torrent_id).await;
        app.was_not_at_fault(kind, tmdb_id, hash);
        return Err(UpgradeSkip::Deferred(
            "what was read of a staged release is not stored; dropped it".into(),
        ));
    };
    if still_improves(&file) {
        app.passed(kind, tmdb_id, hash);
        return Ok(());
    }
    info!(
        "upgrade: {} is dropped after its check: {LESS_THAN_ITS_NAME} ({:?})",
        short_hash(hash),
        file.kinds()
    );
    discard_staged(app, hash, torrent_id).await;
    let found = crate::languages::FoundFile {
        release,
        path: path.to_string(),
        reading: read.get(path).cloned().flatten(),
    };
    app.engine.note_found_to_be(title, hash, found);
    Err(UpgradeSkip::NoChange(LESS_THAN_ITS_NAME.into()))
}

/// The quality of the file at `path` of a release of quality `release`, by what `read` holds of it
/// and the sound track that counts under `wanted`, or `None` when that holds no reading that is
/// enough to judge it by ([`crate::languages::Reading::judges_a_staged_file`]).
pub(super) fn quality_as_read(
    read: &ReadFiles,
    path: &str,
    release: &QualitySummary,
    wanted: &crate::languages::Wanted<'_>,
) -> Option<QualitySummary> {
    let reading = read.get(path)?.as_ref();
    let reading = reading.filter(|r| r.judges_a_staged_file(path, wanted.points()))?;
    let file = crate::languages::file_quality(release, path, Some(reading), wanted);
    Some(file)
}

/// What the store holds of the files of the releases `found` that DMM read before, by hash. Read
/// anew for each search, since a release an earlier search of the visit staged can be found again,
/// and of the releases it found alone, since the whole table takes a while to decode.
pub(super) async fn readings_of_found(
    app: &AppState,
    found: &[release::RawCandidate],
) -> Result<crate::languages::Readings, crate::error::AppError> {
    let hashes = found.iter().map(|raw| raw.info_hash.to_ascii_lowercase());
    app.store.try_readings_of(hashes.collect()).await
}

/// [`check_file`]'s verdict on a file from its probe's.
fn probe_verdict(verdict: crate::acquire::VerifyResult) -> Result<(), FileFail> {
    match verdict {
        crate::acquire::VerifyResult::Pass => Ok(()),
        crate::acquire::VerifyResult::Accept => Err(FileFail::Unverifiable),
        crate::acquire::VerifyResult::Reject(reason) => Err(FileFail::ProbeRejected(reason)),
        crate::acquire::VerifyResult::Defer { .. } => Err(FileFail::ProbeDeferred),
    }
}

/// The title check of [`check_file`]: of `path` on the whole path and the torrent name, or none
/// for a file the release's corrections place on the title and episode checked.
async fn check_title(
    app: &UpgradePass<'_>,
    staged: &StagedCandidate<'_>,
    path: &str,
    kind: MediaKind,
    tmdb_id: u64,
    (season, episode): (Option<u32>, Option<u32>),
    probe_req: &crate::store::AcquireRequest,
) -> Result<(), FileFail> {
    let StagedCandidate {
        fresh,
        corrections,
        numbering,
        searched,
        ..
    } = *staged;
    // A file the release's corrections place on the title and episode checked passes the title
    // check without its name being read (rule 16 of the re-match design).
    let checked = crate::store::AcquireRequest {
        kind,
        tmdb_id,
        season,
        episode,
        ..probe_req.clone()
    };
    let corrected = crate::corrections::checked_file(corrections, fresh, &checked)
        .is_some_and(|f| f.path == path);
    let check = if corrected {
        TitleCheck::Match
    } else {
        let (season, episode) = crate::acquire::number_as_named(
            fresh,
            corrections,
            path,
            (season, episode),
            numbering,
            searched,
        );
        app.engine
            .validate_title(
                path,
                crate::acquire::torrent_name_of(fresh),
                tmdb_id,
                kind,
                season,
                episode,
            )
            .await
    };
    match check {
        TitleCheck::Match => Ok(()),
        TitleCheck::Mismatch => Err(FileFail::WrongTitle),
        TitleCheck::Unavailable => Err(FileFail::TitleUnavailable),
    }
}

/// Rule 28 of the unread-files design and ruling Z of its plan: the checks of a staged pack before
/// its swap, each file with an episode of the show `tmdb_id` it holds ([`pack_files_to_read`]),
/// and `base` the show's request. The first file the swap puts in a slot has the title check of
/// [`check_staged`], and every file the staging probe ([`staging_probe`]) under `base` for its
/// episode, judged by the reading stored of the file when the visit read one
/// ([`UpgradePass::readings_of`]), so that a file read on an earlier visit is not read again. A
/// file the probe reads has its reading stored, so none the scan places is left due a read.
///
/// The pack passes when every file the swap puts in a slot passes. At the first that does not, it
/// is deleted. It is blacklisted for a file with the wrong title, the wrong sound or no wanted
/// subtitles, and not for a file whose tracks cannot be parsed ([`StagedReject::NextCandidate`]
/// either way); such a pack is remembered for the season instead ([`UNREADABLE_PACKS`], ruling AA).
/// A file in no slot that does not pass costs the pack nothing. A read of any file that gives no
/// answer defers the pack.
pub(super) async fn check_staged_pack(
    app: &UpgradePass<'_>,
    staged: StagedCandidate<'_>,
    files: &PackFiles,
    tmdb_id: u64,
    base: &crate::store::AcquireRequest,
) -> Result<(), StagedReject> {
    let readings = app.readings_of(tmdb_id).await;
    let stored = readings
        .iter()
        .find(|(hash, _)| hash.eq_ignore_ascii_case(staged.hash))
        .map(|(_, files)| files);
    let in_slots = files.in_slots.iter().map(|file| (file, true));
    let others = files.others.iter().map(|file| (file, false));
    let mut read = std::collections::HashSet::new();
    for (i, (((season, episode), path), in_slot)) in in_slots.chain(others).enumerate() {
        if !read.insert(path.as_str()) {
            continue;
        }
        let req = crate::store::AcquireRequest {
            season: Some(*season),
            episode: Some(*episode),
            ..base.clone()
        };
        let checked_title = if i == 0 {
            let episode = (Some(*season), Some(*episode));
            check_title(
                app,
                &staged,
                path,
                MediaKind::Series,
                tmdb_id,
                episode,
                &req,
            )
            .await
        } else {
            Ok(())
        };
        let verdict = match checked_title {
            Err(fail) => Err(fail),
            // One read before DMM read the picture is read again, since the swap needs its kinds,
            // and so is one from before the sound was read while that can make a difference, and one
            // that may hide a commentary, by which a dub would pass.
            Ok(()) => match stored
                .and_then(|files| files.get(path)?.as_ref())
                .filter(|reading| {
                    reading.judges_a_staged_file(path, &app.config.acquisition.prefs.points)
                }) {
                Some(reading) => probe_verdict(stored_verdict(app, &reading.tracks, &req)),
                None => {
                    let fresh = staged.fresh;
                    probe_verdict(staging_probe(app, fresh, staged.hash, path, &req).await)
                }
            },
        };
        let fail = match verdict {
            Ok(()) => continue,
            // Tracks that cannot be parsed say nothing wrong of the pack.
            Err(FileFail::ProbeRejected("Corrupt")) => FileFail::Unverifiable,
            Err(fail) => fail,
        };
        if !in_slot && fail != FileFail::ProbeDeferred {
            debug!(
                "upgrade: tmdb {tmdb_id} pack {}: its file for s{season}e{episode}, in no slot, did not pass ({fail:?}); that costs the pack nothing",
                short_hash(staged.hash)
            );
            continue;
        }
        debug!(
            "upgrade: tmdb {tmdb_id} pack {}: its file for s{season}e{episode} did not pass ({fail:?})",
            short_hash(staged.hash)
        );
        // A pack whose tracks cannot be parsed would be staged and deleted again on every visit.
        // One that is accepted only because no language is known for the show is not remembered:
        // the languages may come.
        let prefs = &app.config.acquisition.prefs;
        if fail == FileFail::Unverifiable && !app.engine.audio_unchecked(prefs, &req) {
            remember_unreadable_pack(app, tmdb_id, *season, staged.hash);
        }
        return Err(turn_down(app, &staged, MediaKind::Series, tmdb_id, fail).await);
    }
    note_answered(app, MediaKind::Series, tmdb_id, staged.hash);
    Ok(())
}

/// The files of a staged pack [`check_staged_pack`] reads before its swap
/// ([`pack_files_to_read`]), each with an episode of the show it holds.
#[derive(Debug)]
pub(super) struct PackFiles {
    /// The files the swap puts in a slot, each with the episode of its slot: each must pass.
    pub(super) in_slots: Vec<((u32, u32), String)>,
    /// Every other file the scan will place on an episode, with the first such episode: read so
    /// that none is left due a read, and one that does not pass costs the pack nothing.
    others: Vec<((u32, u32), String)>,
}

/// The files of a staged pack [`check_staged_pack`] reads before its swap: `slot_files`, each with
/// the episode whose slot it takes, then each other file the scan will place on an episode of the
/// show `tmdb_id` (`placed`, [`staged_show_files`]), with the first episode it is placed on, but
/// those placed only on episodes in `left_out`. Dedup and phase (a2) weigh those files too, and one
/// left unread would keep every copy it could replace (ruling V of the unread-files plan). With
/// no slot file, `first`, the pack's first file, stands for the pack in a slot.
pub(super) fn pack_files_to_read(
    slot_files: &[((u32, u32), String)],
    placed: &[FileRecord],
    tmdb_id: u64,
    left_out: &std::collections::HashSet<(u32, u32)>,
    first: ((u32, u32), &str),
) -> PackFiles {
    let mut in_slots = slot_files.to_vec();
    if in_slots.is_empty() {
        in_slots.push((first.0, first.1.to_string()));
    }
    let mut others: Vec<((u32, u32), String)> = Vec::new();
    for file in placed {
        let Placement::Episodes {
            tmdb_id: show,
            episodes,
        } = &file.placement
        else {
            continue;
        };
        let Some(&episode) = episodes.iter().find(|ep| !left_out.contains(ep)) else {
            continue;
        };
        let listed = |files: &[((u32, u32), String)]| files.iter().any(|(_, p)| *p == file.path);
        if *show == tmdb_id && !listed(&in_slots) && !listed(&others) {
            others.push((episode, file.path.clone()));
        }
    }
    PackFiles { in_slots, others }
}

/// What the staging probe makes of a file of the release `req` names from its `tracks` as stored:
/// the verdict of a read of the file now ([`staging_probe`]).
fn stored_verdict(
    app: &UpgradePass<'_>,
    tracks: &[crate::probe::Track],
    req: &crate::store::AcquireRequest,
) -> crate::acquire::VerifyResult {
    let prefs = &app.config.acquisition.prefs;
    match crate::acquire::verdict_on(tracks, &crate::acquire::lang_req(prefs, req)) {
        crate::acquire::VerifyResult::Pass if app.engine.audio_unchecked(prefs, req) => {
            crate::acquire::VerifyResult::Accept
        }
        verdict => verdict,
    }
}

#[cfg(test)]
mod tests;
