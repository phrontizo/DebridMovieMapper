//! Adding a release to the account to be checked, and the sweep of staged torrents a run left
//! behind.

use super::checks::{
    check_staged, staging_corrections, worth_the_swap, StagedCandidate, StagedReject, StillImproves,
};
use super::memory::{lists_no_video, note_of_no_use, note_unanswered, unanswered_key, NoUse};
use super::pass::{lock, move_waits, UpgradePass, MOVE_WAITS};
use super::swap::StagedUpgrade;
use super::UpgradeSkip;
use crate::app_state::AppState;
use crate::now_unix_secs as now_secs;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::{movie_slot, OwnedStatus};
use crate::torrents::{FileRecord, Origin, Placement, TitleCopy, TorrentRecord};
use crate::vfs::MediaType;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Real-Debrid reports a freshly-added torrent as `waiting_files_selection` (its file list is
/// already populated) until `select_files` is called, and only flips a *cached* torrent to
/// `downloaded` a moment after the selection registers. So an upgrade stage must select FIRST, then
/// poll for the cached verdict — gating on `status == "downloaded"` before selection would reject
/// every candidate on RD (this is exactly how the `observe` path is ordered). Returns the latest
/// `TorrentInfo` seen so the caller can inspect `status`/`files` against the post-selection state,
/// and whether a lookup that failed can say anything of the release
/// ([`crate::provider::speaks_of_the_release`]).
async fn await_downloaded(
    provider: &dyn crate::provider::DebridProvider,
    id: &str,
) -> (Option<crate::rd_client::TorrentInfo>, bool) {
    const ATTEMPTS: u32 = 10;
    const SETTLE: Duration = Duration::from_secs(1);
    let mut last = None;
    let mut spoke_of_the_release = false;
    for i in 0..ATTEMPTS {
        if i > 0 {
            tokio::time::sleep(SETTLE).await;
        }
        match provider.get_torrent_info(id).await {
            Ok(info) => {
                let done = info.status == "downloaded";
                last = Some(info);
                if done {
                    break;
                }
            }
            Err(e) => spoke_of_the_release |= crate::provider::speaks_of_the_release(e.status()),
        }
    }
    (last, spoke_of_the_release)
}

/// The waits before each retry of a 404 on the lookup of a torrent staging has just added.
///
/// TorBox's `mylist?id=` sometimes answers 404 ("No torrents found for this user") for a torrent
/// that exists. On 2026-11-13 it did so 21 times in ten minutes: for torrents `createtorrent` had
/// just returned, for torrents already in the account listing, and between two successful polls of
/// the same torrent. The 15 that hit a staged torrent's first lookup each deferred an episode upgrade
/// to its show's next turn, while the four in `await_downloaded`, which polls again a second later,
/// did no harm. Five lookups in all, 15 s at most.
const STAGED_INFO_BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// `get_torrent_info` for a torrent staging has just added, retrying a 404 after each wait in
/// [`STAGED_INFO_BACKOFF`] ([`crate::provider::torrent_info_retrying_not_found`]). Any other error is
/// returned at once: the provider clients already retry transport errors, 429s and transient 5xx.
async fn staged_torrent_info(
    provider: &dyn crate::provider::DebridProvider,
    id: &str,
) -> Result<crate::rd_client::TorrentInfo, reqwest::Error> {
    crate::provider::torrent_info_retrying_not_found(provider, id, &STAGED_INFO_BACKOFF).await
}

/// Add the candidate, select its feature file and wait for it to resolve (it should be cached) via
/// [`stage_and_await_cached`], run the shared title and probe gates ([`check_staged`]), record it
/// Verified and `Fetched`, and return it for the film's slot. On any
/// failure the candidate is cleaned up and the current release is left untouched (non-destructive).
/// So it is when `still_improves` says no to the quality of its file now that the check has read it
/// ([`worth_the_swap`], rule 17 of the points design).
pub(super) async fn stage_and_verify(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    base_req: &crate::store::AcquireRequest,
    cand: &release::ReleaseInfo,
    still_improves: &StillImproves<'_>,
) -> Result<StagedUpgrade, UpgradeSkip> {
    let hash = cand.info_hash.clone();
    let corrections = staging_corrections(app, tmdb_id, &hash).await?;
    // A provider add/info failure is transient → Deferred (retry next tick, keep the cursor) rather
    // than NoChange (which would skip this title — with its real upgrade candidate — for a full wrap).
    // A candidate already in the account, one with no video file and one that isn't cached are
    // never staged (NoChange → the next candidate).
    let StagedTorrent {
        torrent_id,
        fresh,
        film_file,
    } = stage_for_the_pass(
        app,
        (MediaKind::Movie, tmdb_id),
        &hash,
        FileSelection::Film {
            corrections: &corrections,
            req: base_req,
        },
    )
    .await?;
    let Some(selected_path) = film_file else {
        // `Film` already turns a candidate with no video file down; kept for totality.
        discard_staged(app, &hash, &torrent_id).await;
        return Err(UpgradeSkip::NoChange("no video file".into()));
    };
    // Rule 33: an upgrade never stages a release of several films. Its whole file list holding more
    // than one feature-sized video shows one (rules 35 and 36), which `rank_changes` could not tell
    // from the search result. It is deleted again and remembered as a set, so no later pass adds it,
    // and it is not blacklisted: nothing is wrong with it, and a fetch for the film may still take
    // it once no single-film release is left. Run BEFORE the title check, which it saves. A release
    // a person corrected is never judged a set by the names of its files, as at the fetch (decision
    // 8 of the re-match plan): its corrections choose the file checked.
    if corrections.is_empty() && crate::acquire::count_feature_videos(&fresh) > 1 {
        discard_staged(app, &hash, &torrent_id).await;
        app.engine.note_set(&hash);
        return Err(UpgradeSkip::NoChange("holds several films".into()));
    }
    // A wrong title or a probe reject is blacklisted and the next candidate tried; no verdict (TMDB
    // unreachable, or a deferred probe) is not held against the release, and the title is retried
    // on a later tick.
    check_staged(
        app,
        StagedCandidate {
            hash: &hash,
            torrent_id: &torrent_id,
            fresh: &fresh,
            corrections: &corrections,
            numbering: None,
            searched: None,
        },
        &selected_path,
        MediaKind::Movie,
        tmdb_id,
        (None, None),
        base_req,
    )
    .await
    .map_err(StagedReject::into_skip)?;
    let title = (MediaType::Movie, tmdb_id);
    worth_the_swap(
        app,
        &title,
        cand,
        &torrent_id,
        &selected_path,
        base_req,
        still_improves,
    )
    .await?;
    let quality = QualitySummary::of(cand);
    // Record it Verified and `Fetched`; on a failed write the candidate is rolled back and the
    // title deferred ([`record_staged`]).
    record_staged(
        app,
        &hash,
        &torrent_id,
        TitleCopy {
            request: base_req.clone(),
            origin: Origin::Fetched,
            added_at: now_secs(),
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(quality.clone()),
        },
    )
    .await
    .map_err(UpgradeSkip::Deferred)?;
    let bytes = fresh.files.iter().find(|f| f.path == selected_path);
    let bytes = bytes.map_or(0, |f| f.bytes);
    let kind = MediaKind::Movie;
    let beside = Some(crate::torrents::TitleRef { kind, tmdb_id });
    let file = |path: &str, bytes, placement, quality| FileRecord {
        path: path.to_string(),
        bytes,
        placement,
        quality,
        numbering: crate::numbering::FileNumbering::AsNamed,
    };
    let film = Placement::Film { tmdb_id };
    let mut files = vec![file(&selected_path, bytes, film, Some(quality))];
    // Its other videos sit beside the film. Dedup judges no torrent that lists one its record does
    // not know.
    let others = crate::vfs::emittable_video_files(&fresh).into_iter();
    let others = others.filter(|f| f.path != selected_path);
    files.extend(others.map(|f| file(&f.path, f.bytes, Placement::Nothing { beside }, None)));
    Ok(StagedUpgrade {
        hash,
        torrent_id,
        slot_files: vec![(movie_slot(tmdb_id), selected_path)],
        info: fresh,
        files,
    })
}

/// Record a staged, verified candidate (`hash`, added as `torrent_id`) — the last step of every
/// staging site before its swap. `copy` names the title, and for a show the episodes, it was staged
/// for, and its quality. Its record is the torrent's (`TorrentRecord::single_title`), in one write:
/// DMM fetched it (rule 2), `fetched_for` names the title and episode of `copy`'s request (rule 6),
/// it is `Verified`, since the upgrade's own title check and probe passed it (so `observe`, which
/// settles only `Pending` records, leaves it alone), and its files are unread until the scan places
/// them. If the write fails, the candidate's torrent is deleted by the id the add returned and the
/// caller defers: pruning against a replacement with no record would strand it as a copy added
/// directly, and a staged torrent left in the account could never be staged again
/// ([`add_staging_candidate`] refuses a hash already there), so it is deleted for a later tick to
/// stage afresh.
pub(super) async fn record_staged(
    app: &AppState,
    hash: &str,
    torrent_id: &str,
    copy: TitleCopy,
) -> Result<(), String> {
    let record = TorrentRecord::single_title(&TitleCopy {
        origin: Origin::Fetched,
        ..copy
    });
    match app.store.put_torrent(hash.to_string(), record).await {
        Ok(()) => {
            // Recorded: the candidate is owned now, so its staging intent is done. A failed clear is
            // harmless — the sweep closes an intent whose hash is owned without deleting anything.
            let _ = app.store.clear_staging_intent(hash.to_string()).await;
            Ok(())
        }
        Err(e) => {
            discard_staged(app, hash, torrent_id).await;
            Err(format!(
                "staged record write failed ({e}); dropped the staged candidate"
            ))
        }
    }
}

/// Add `hash` to stage it as an upgrade candidate — unless its torrent is ALREADY in the provider
/// account, in which case it is never staged (`NoChange`). The ONE add path of every upgrade staging
/// site (movie [`stage_and_verify`]; per-episode, whole-pack and consolidation via
/// [`stage_and_await_cached`]), so the guard covers them all. Every site deletes the staged torrent
/// by the id the add returned ([`discard_staged`]) when it rejects the candidate (not cached, wrong
/// title, probe reject or unverifiable `Accept`, …) or rolls back; on TorBox an add of an infohash
/// already in the account returns the EXISTING torrent's id. The rankers already skip every hash
/// that has a record, so this guard is what covers a present torrent no record names (one the
/// account mirror hasn't recorded yet): without it that torrent would be deleted, or adopted as a
/// staged copy. Checked against a fresh listing
/// immediately before the add (one extra `get_torrents` per staged candidate); a listing failure is
/// `Deferred`, like an add failure — presence can't be ruled out, so nothing is added — and so is a
/// suspect empty listing ([`crate::tasks::listing_is_suspect`]: empty while the scan holds cached
/// listings, which TorBox can answer as a glitch, and against which every hash reads absent), while
/// an add the provider was too busy to start ([`crate::provider::is_provider_busy`]) is `Busy`,
/// which every staging site passes up so [`run_upgrade_once`] ends the pass. The add
/// claims a staging intent ([`crate::store::StagingIntent`],
/// [`crate::store::Store::claim_staging_intent`]), which [`record_staged`] or [`discard_staged`]
/// closes; one a cancelled job leaves open is resolved by [`sweep_staging_intents`]. A hash another
/// stager holds (the episode monitor's `acquire`, which runs as its own task), or one that has a
/// record since the candidates were ranked, is never staged (`NoChange`): the provider listing can
/// lag that stager's add by tens of seconds on TorBox, where staging it would return the same
/// torrent id, and a rejection (a pack the per-episode path never adopts) would delete it.
async fn add_staging_candidate(
    app: &AppState,
    hash: &str,
) -> Result<crate::rd_client::AddMagnetResponse, UpgradeSkip> {
    let listing = app
        .provider
        .get_torrents()
        .await
        .map_err(|e| UpgradeSkip::Deferred(format!("listing failed before staging: {e}")))?;
    // An empty listing while the scan holds cached listings is taken for a provider glitch (TorBox
    // can answer one): the pass started from a trusted listing that held this title's copies.
    // Every hash reads absent against it, so nothing is claimed or added.
    if crate::tasks::listing_is_suspect(&app.store, &listing).await {
        return Err(UpgradeSkip::Deferred(
            "provider listing empty while torrents are known; not staging".into(),
        ));
    }
    if listing.iter().any(|t| t.hash.eq_ignore_ascii_case(hash)) {
        debug!(
            "upgrade: candidate {} is already in the provider account; not staging it",
            short_hash(hash)
        );
        return Err(UpgradeSkip::NoChange(
            "candidate already in the provider account".into(),
        ));
    }
    // Claim the staging intent BEFORE the add: from the add until `record_staged` records the
    // candidate (or `discard_staged` deletes it) the account holds a torrent no owned record names,
    // and a job cancelled in between (shutdown, panic) must leave a trace — the account mirror
    // would otherwise adopt the unchecked release as a `Verified` copy. Nothing is added without it.
    let claimed = app
        .store
        .claim_staging_intent(hash.to_string(), now_secs())
        .await
        .map_err(|e| UpgradeSkip::Deferred(format!("staging intent write failed: {e}")))?;
    if !claimed {
        debug!(
            "upgrade: candidate {} is being staged or acquired elsewhere; not staging it",
            short_hash(hash)
        );
        return Err(UpgradeSkip::NoChange(
            "candidate being staged or acquired elsewhere".into(),
        ));
    }
    // Recorded since it was ranked (an acquisition that has just added it, which the listing may
    // not show yet), or with a record that is only shown: never stage it, since staging would
    // write over that record. The store doesn't lag the way the listing does.
    if app.store.get_torrent(hash.to_string()).await.is_some() {
        let _ = app.store.clear_staging_intent(hash.to_string()).await;
        debug!(
            "upgrade: candidate {} has a record since it was ranked; not staging it",
            short_hash(hash)
        );
        return Err(UpgradeSkip::NoChange("candidate already recorded".into()));
    }
    // A failed add closes the intent again: the provider reported nothing added, and a lingering
    // intent would have the sweep delete a torrent of this hash the user adds later. A busy
    // provider (TorBox queued the add at the account's active-download limit and its client deleted
    // the queued entry, or a 429 outlasted the client's retries) ends the pass: every later add
    // would be queued too.
    let added = match app
        .provider
        .add_magnet(&format!("magnet:?xt=urn:btih:{}", hash))
        .await
    {
        Ok(added) => added,
        Err(e) => {
            let _ = app.store.clear_staging_intent(hash.to_string()).await;
            if crate::provider::is_provider_busy(&e) {
                return Err(UpgradeSkip::Busy(format!(
                    "add of {} failed: {e}",
                    short_hash(hash)
                )));
            }
            // The account move takes a 402 for a refusal of the release too. Here it is taken for
            // one about the account (ruling 57 of the points plan).
            let about_the_account = e.status() == Some(reqwest::StatusCode::PAYMENT_REQUIRED);
            if !about_the_account && crate::provider::refused_for_the_release(e.status()) {
                debug!(
                    "upgrade: the debrid service refused the add of {} ({:?})",
                    short_hash(hash),
                    e.status()
                );
                return Err(UpgradeSkip::NoChange(ADD_REFUSED.into()));
            }
            // TorBox's `success: false` comes as a 502.
            if e.status().is_some_and(is_its_own_trouble) {
                debug!(
                    "upgrade: the add of {} failed at the debrid service ({:?})",
                    short_hash(hash),
                    e.status()
                );
                return Err(UpgradeSkip::Deferred(ADD_FAILED_THERE.into()));
            }
            if e.status() == Some(reqwest::StatusCode::FORBIDDEN) {
                debug!(
                    "upgrade: the debrid service refused the add of {} with a 403",
                    short_hash(hash)
                );
                return Err(UpgradeSkip::Deferred(ADD_FORBIDDEN.into()));
            }
            return Err(UpgradeSkip::Deferred(format!("add failed: {e}")));
        }
    };
    if let Err(e) = app
        .store
        .set_staging_torrent_id(hash.to_string(), added.id.clone())
        .await
    {
        // The sweep still finds the torrent by its hash in the listing.
        warn!(
            "upgrade: failed to record staged torrent id {} for {}: {}",
            added.id,
            short_hash(hash),
            e
        );
    }
    Ok(added)
}

/// Delete a staged candidate's torrent by the id its add returned and, once that succeeded, mark
/// its hash removed (ruling 9, `Store::mark_removed_and_forget`, as `acquire` marks a release it
/// deletes again) and then close its staging intent: the mark keeps a listing that still shows the
/// torrent for a moment from having the account mirror take it up as added directly. A failed
/// delete, or a failed mark, keeps the intent, so the account mirror still leaves the unchecked
/// torrent alone and [`sweep_staging_intents`] deletes it later.
pub(super) async fn discard_staged(app: &AppState, hash: &str, torrent_id: &str) {
    if let Err(e) = app.provider.delete_torrent(torrent_id).await {
        warn!(
            "upgrade: deleting staged candidate {} ({}) failed: {}; the staging sweep retries it",
            short_hash(hash),
            torrent_id,
            e
        );
        return;
    }
    match app
        .store
        .mark_removed_and_forget(hash.to_string(), now_secs())
        .await
    {
        Ok(_) => {
            let _ = app.store.clear_staging_intent(hash.to_string()).await;
        }
        Err(e) => warn!(
            "upgrade: the removal mark of discarded candidate {} failed: {e}; its staging intent stays for the sweep",
            short_hash(hash)
        ),
    }
}

/// How long a staging intent may stay open before a sweep treats it as abandoned by THIS process: no
/// live staging (add, lookups, cached poll, title check, probe) comes anywhere near it.
pub(crate) const STAGING_ABANDONED_AFTER_SECS: u64 = 3_600;

/// How long after it was opened an abandoned staging intent whose hash is NOT listed is kept open,
/// in case the add went through and the provider's listing just doesn't show it yet (TorBox's can
/// lag an add by tens of seconds). Short, so an intent never lingers long enough for a sweep to
/// delete a torrent of the hash the user adds later.
pub(crate) const STAGING_LISTING_LAG_SECS: u64 = 600;

/// Delete the torrents of abandoned staging intents ([`crate::store::StagingIntent`]) and close
/// them. The scan loop runs it on every trusted listing. An intent is abandoned when an earlier
/// process left it (this process holds no local note of it, [`crate::store::Store::local_staging_age`])
/// or when this process opened it at least [`STAGING_ABANDONED_AFTER_SECS`] ago by the monotonic
/// clock (a tick cancelled mid-staging). Ownership is decided in-process, never by comparing
/// wall-clock seconds, so a clock step (or an intent opened in the process's first second) never
/// sweeps a staging or acquisition still in flight. With no abandoned intent it is one store read.
///
/// An intent whose hash has a record only lost its clear (the hash was recorded), so it is just
/// closed. A record that is only shown is a record too: no stager adds a hash that has one (a fetch
/// adds under no record but a lapsed copy of its own title), so its torrent is one the account
/// already held (rule 7).
/// Otherwise every torrent `listing` holds with that hash is deleted, and the intent is closed once
/// that succeeded; a failed delete keeps it for the next sweep. When none is listed, the id the add
/// returned is deleted instead, and the intent is closed once that delete succeeded or the intent
/// is [`STAGING_LISTING_LAG_SECS`] old (`now` is the current unix time): until then an add cut off
/// before it returned its id (or whose delete failed) may still show up in a lagging listing, and
/// the open intent keeps the account mirror from adopting it meanwhile. (For an intent this process
/// opened, its monotonic age stands in for `now - started_at`.) Each hash whose torrent a delete
/// took gets a removal mark at `now` before its intent closes (ruling 9), as [`discard_staged`]
/// marks one, so a lagging listing never has the account mirror take the torrent up as added
/// directly; a mark that fails keeps the intent open. Not idle-gated: the torrent is a
/// candidate nothing ever checked, which no slot serves. Returns the lowercased hashes whose listed
/// torrents were deleted, so the caller can drop them from this tick's listing, and those whose
/// intents it left open (still being staged or acquired, or waiting out the listing lag).
pub(crate) async fn sweep_staging_intents(
    store: &crate::store::Store,
    provider: &dyn crate::provider::DebridProvider,
    listing: &[crate::rd_client::Torrent],
    now: u64,
) -> StagingSweep {
    let mut deleted = std::collections::HashSet::new();
    let mut open = std::collections::HashSet::new();
    for (hash, intent) in store.all_staging_intents().await {
        let age_secs = match store.local_staging_age(&hash) {
            // This process's own, and young enough to be live: leave it alone.
            Some(age) if age < Duration::from_secs(STAGING_ABANDONED_AFTER_SECS) => {
                open.insert(hash);
                continue;
            }
            Some(age) => age.as_secs(),
            // Left by an earlier process: abandoned now.
            None => now.saturating_sub(intent.started_at),
        };
        if store.get_torrent(hash.clone()).await.is_some() {
            let _ = store.clear_staging_intent(hash).await;
            continue;
        }
        let listed: Vec<&crate::rd_client::Torrent> = listing
            .iter()
            .filter(|t| t.hash.eq_ignore_ascii_case(&hash))
            .collect();
        let mut gone = true;
        let mut deleted_by_id = false;
        if listed.is_empty() {
            // Not listed: never added, already deleted, or added but not listed yet. Delete by the
            // id the add returned in case the listing missed it; without an id, or when that delete
            // fails, keep the intent open for the listing lag so the mirror keeps skipping the hash
            // and a later sweep deletes the torrent if it shows up.
            deleted_by_id = match &intent.torrent_id {
                Some(id) => provider.delete_torrent(id).await.is_ok(),
                None => false,
            };
            gone = deleted_by_id || age_secs >= STAGING_LISTING_LAG_SECS;
        } else {
            for t in &listed {
                if let Err(e) = provider.delete_torrent(&t.id).await {
                    warn!(
                        "upgrade: failed to delete abandoned staging candidate {} ({}): {}; retrying on a later sweep",
                        short_hash(&hash), t.id, e
                    );
                    gone = false;
                }
            }
        }
        if gone {
            if !listed.is_empty() {
                info!(
                    "upgrade: deleted abandoned staging candidate {} (staging was cut off before it was checked)",
                    short_hash(&hash)
                );
                deleted.insert(hash.clone());
            }
            // Ruling 9: a listing that still shows the deleted torrent for a moment must not have
            // the account mirror take it up. A failed mark keeps the intent open, which the mirror
            // also refuses, and the next sweep tries again.
            if !listed.is_empty() || deleted_by_id {
                if let Err(e) = store.mark_removed_and_forget(hash.clone(), now).await {
                    warn!(
                        "upgrade: the removal mark of abandoned staging candidate {} failed: {e}; its staging intent stays for the next sweep",
                        short_hash(&hash)
                    );
                    open.insert(hash);
                    continue;
                }
            }
            let _ = store.clear_staging_intent(hash).await;
        } else {
            open.insert(hash);
        }
    }
    StagingSweep { deleted, open }
}

/// What [`sweep_staging_intents`] did: the lowercased hashes whose listed torrents it deleted, and
/// those whose staging intents are still open after it (lowercased).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StagingSweep {
    pub(crate) deleted: std::collections::HashSet<String>,
    pub(crate) open: std::collections::HashSet<String>,
}

/// [`stage_and_await_cached`] for a release the pass stages for the title `kind` `tmdb_id`: one whose
/// add was refused, that is not ready, or that has no video or no file for the film is noted
/// ([`note_of_no_use`]). One a passing fault kept from being judged, one that lists no files among
/// them, is noted for the visit alone ([`UpgradePass::faulted`]) and counted for the title, as is
/// one whose add or first lookup failed at the debrid service: one that never gets past it would use
/// up an add of every pass ([`note_unanswered`], ruling 61 of the points plan).
pub(super) async fn stage_for_the_pass(
    app: &UpgradePass<'_>,
    (kind, tmdb_id): (MediaKind, u64),
    hash: &str,
    selection: FileSelection<'_>,
) -> Result<StagedTorrent, UpgradeSkip> {
    lock(&app.not_passed)
        .entry(unanswered_key(kind, tmdb_id, hash))
        .and_modify(|failed_before| *failed_before = true)
        .or_insert(false);
    let mut staged = stage_and_await_cached(app, hash, selection).await;
    if let Ok(StagedTorrent {
        torrent_id, fresh, ..
    }) = &staged
    {
        if fresh.files.is_empty() || lists_no_video(fresh) {
            let why = if fresh.files.is_empty() {
                NO_FILES_YET
            } else {
                LISTS_NO_VIDEO
            };
            discard_staged(app, hash, torrent_id).await;
            staged = Err(UpgradeSkip::NoChange(why.into()).into());
        }
    }
    let mut took_the_add = true;
    match &staged {
        Ok(_) => {}
        // Trouble of the debrid service's own is counted as a failed add is (finding G4 of the final
        // review). A 401, a 402, a 403, a 429 and no answer say nothing of the release.
        Err(NotStaged::LookupFailed(status)) => {
            let counts = |status: &reqwest::StatusCode| {
                *status == reqwest::StatusCode::NOT_FOUND || is_its_own_trouble(*status)
            };
            if status.as_ref().is_some_and(counts) {
                note_unanswered(app, kind, tmdb_id, hash);
            } else {
                app.was_not_at_fault(kind, tmdb_id, hash);
            }
        }
        Err(NotStaged::Skip(UpgradeSkip::Busy(_))) => {
            took_the_add = false;
            app.was_not_at_fault(kind, tmdb_id, hash);
        }
        Err(NotStaged::Skip(UpgradeSkip::NoChange(why) | UpgradeSkip::Deferred(why))) => {
            match why.as_str() {
                NOT_CACHED | NO_VIDEO_FILE | LISTS_NO_VIDEO => {
                    note_of_no_use(app, kind, tmdb_id, hash, NoUse::Title);
                }
                ADD_REFUSED => {
                    took_the_add = false;
                    note_of_no_use(app, kind, tmdb_id, hash, NoUse::Title);
                }
                NOT_KNOWN_CACHED | NOT_KNOWN_FOR_THE_LINE | NO_FILES_YET => {
                    app.note_fault(hash);
                    note_unanswered(app, kind, tmdb_id, hash);
                    if why == NOT_KNOWN_FOR_THE_LINE {
                        app.was_not_at_fault(kind, tmdb_id, hash);
                    }
                }
                ADD_FAILED_THERE => {
                    took_the_add = false;
                    note_unanswered(app, kind, tmdb_id, hash);
                }
                // Counted once the pass ends ([`note_what_failed`]).
                ADD_FORBIDDEN => {
                    took_the_add = false;
                    lock(&app.forbidden).insert(unanswered_key(kind, tmdb_id, hash));
                }
                _ => {
                    took_the_add = false;
                    app.was_not_at_fault(kind, tmdb_id, hash);
                }
            }
        }
    }
    if took_the_add {
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        app.took_an_add.store(true, relaxed);
    }
    staged.map_err(UpgradeSkip::from)
}

/// Which video files [`stage_and_await_cached`] selects on a staged candidate.
#[derive(Debug, Clone, Copy)]
pub(super) enum FileSelection<'a> {
    /// One file, the film's, chosen as the fetch chooses it (ruling 8): the file the release's
    /// `corrections` place on `req`'s film ([`crate::corrections::checked_file`]), else the file a
    /// fetch checks by its name among those no correction places ([`crate::acquire::named_target`]).
    /// A release with no correction takes its largest video. A candidate with no such file is
    /// turned down.
    Film {
        corrections: &'a [crate::corrections::Correction],
        req: &'a crate::store::AcquireRequest,
    },
    /// Every video file (an episode or a season pack).
    AllVideos,
    /// One file, the film's, chosen as a fetch chooses it whether or not a person corrected the
    /// release: the file its `corrections` place on `req`'s film, else the file named after the
    /// film ([`crate::acquire::named_target`]). A pick of a set takes the film's own file. A
    /// candidate with no such file is turned down.
    FilmAsFetched {
        corrections: &'a [crate::corrections::Correction],
        req: &'a crate::store::AcquireRequest,
    },
}

/// Why [`stage_and_await_cached`] turned down a candidate the debrid service does not hold ready.
pub(super) const NOT_CACHED: &str = "candidate not cached";

/// The same when that cannot be told: no lookup after the add was answered, or its files could not
/// be selected, or the last lookup says it is still being looked up. It is treated as one that is
/// not ready, but it says nothing of the release ([`UpgradePass::faulted`]).
pub(super) const NOT_KNOWN_CACHED: &str = "candidate not known to be cached";

/// The same when the selection or every lookup after it failed for the account or the line alone
/// ([`crate::provider::speaks_of_the_release`]), so the release does not count as one that failed
/// ([`FAILED`]).
pub(super) const NOT_KNOWN_FOR_THE_LINE: &str =
    "candidate not known to be cached: the debrid service gave no answer about it";

/// Why a candidate that lists no files at all is turned down. The debrid service can answer so for
/// a moment after an add, so it says nothing of the release either ([`UpgradePass::faulted`]).
const NO_FILES_YET: &str = "candidate lists no files yet";

/// Why [`add_staging_candidate`] turned down a candidate whose add the debrid service refused for
/// the release itself (ruling 57 of the points plan).
const ADD_REFUSED: &str = "the debrid service refused the release";

/// Why [`add_staging_candidate`] defers a candidate whose add the debrid service answered with
/// trouble of its own. One it answers so every time is passed over in the end (ruling 61 of the
/// points plan, [`note_unanswered`]).
const ADD_FAILED_THERE: &str = "the add failed at the debrid service";

/// Why [`add_staging_candidate`] defers a candidate whose add was answered with a 403, which can be
/// about the release or about the account. The other adds of the pass tell the two apart
/// ([`note_what_failed`], ruling 98 of the points plan).
const ADD_FORBIDDEN: &str = "the debrid service refused the add with a 403";

/// Why [`stage_and_await_cached`] staged nothing.
#[derive(Debug)]
pub(super) enum NotStaged {
    /// The first lookup after the add failed with this status, a 404 through every retry, or got no
    /// answer. The candidate is deferred.
    LookupFailed(Option<reqwest::StatusCode>),
    Skip(UpgradeSkip),
}

impl From<UpgradeSkip> for NotStaged {
    fn from(skip: UpgradeSkip) -> Self {
        NotStaged::Skip(skip)
    }
}

impl From<NotStaged> for UpgradeSkip {
    fn from(not_staged: NotStaged) -> Self {
        match not_staged {
            NotStaged::Skip(skip) => skip,
            NotStaged::LookupFailed(Some(status)) => UpgradeSkip::Deferred(format!(
                "the lookup after the add was answered with {status}"
            )),
            NotStaged::LookupFailed(None) => {
                UpgradeSkip::Deferred("the lookup after the add got no answer".into())
            }
        }
    }
}

/// Whether the debrid service answered with trouble of its own, a 408 among it (ruling 62 of the
/// points plan).
fn is_its_own_trouble(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT
}

/// Why [`stage_and_await_cached`] turned down a candidate that is not ready and whose files hold no
/// video. A pick takes it for one that is not ready.
pub(super) const LISTS_NO_VIDEO: &str = "candidate lists no video";

/// Why [`stage_and_await_cached`] turned down a candidate with no file for the film.
pub(super) const NO_VIDEO_FILE: &str = "no video file";

/// A staged candidate's torrent once [`stage_and_await_cached`] has found it cached.
pub(super) struct StagedTorrent {
    /// The id the add returned.
    pub(super) torrent_id: String,
    /// The torrent's `TorrentInfo` after the file selection: every later gate runs against it.
    pub(super) fresh: crate::rd_client::TorrentInfo,
    /// Under [`FileSelection::Film`], the path of the file it selected; `None` under `AllVideos`.
    film_file: Option<String>,
}

/// Add `hash`, select its video files (`selection`), and poll for the cached verdict. The staging
/// head every upgrade staging site shares: the movie's [`stage_and_verify`],
/// [`stage_episode_candidate`], [`replace_pack`] and consolidation, which differ only
/// in which files they select and what they do with the resolved `TorrentInfo` afterwards. The
/// files are selected FIRST: Real-Debrid reports a (cached) torrent as `downloaded` only after the
/// selection, so gating on it before selecting would reject every candidate on RD (the `observe`
/// ordering; the file list is populated before the selection). Only a `downloaded` torrent is
/// staged: an upgrade is never downloaded speculatively. A failed add or lookup is `Deferred`, a
/// busy provider `Busy` (and so is a waiting switch, [`move_waits`], with nothing added), and a
/// candidate already in the account ([`add_staging_candidate`]), one
/// with no film file under `Film` and one that isn't cached are `NoChange`. On any failure the
/// staged torrent is deleted so nothing leaks.
pub(super) async fn stage_and_await_cached(
    app: &AppState,
    hash: &str,
    selection: FileSelection<'_>,
) -> Result<StagedTorrent, NotStaged> {
    if move_waits(app) {
        return Err(UpgradeSkip::Busy(MOVE_WAITS.into()).into());
    }
    let added = add_staging_candidate(app, hash).await?;
    let info = match staged_torrent_info(app.provider.as_ref(), &added.id).await {
        Ok(i) => i,
        Err(e) => {
            discard_staged(app, hash, &added.id).await;
            debug!(
                "upgrade: the lookup of {} after its add failed: {e}",
                short_hash(hash)
            );
            return Err(NotStaged::LookupFailed(e.status()));
        }
    };
    let videos = info
        .files
        .iter()
        .filter(|f| crate::vfs::is_video_file(&f.path));
    let (ids, film_file): (Vec<u32>, Option<String>) = match selection {
        FileSelection::Film { corrections, req } => {
            // An uncorrected release keeps its largest video: one of several features is then
            // set aside as a set (rule 33) after the selection. A corrected release, which is not
            // judged a set, takes the file the fetch takes ([`crate::acquire::named_target`]).
            let film = if corrections.is_empty() {
                videos.max_by_key(|f| f.bytes)
            } else {
                crate::corrections::checked_file(corrections, &info, req)
                    .or_else(|| crate::acquire::named_target(&info, req, corrections, None))
            };
            match film {
                Some(file) => (vec![file.id], Some(file.path.clone())),
                None if info.files.is_empty() => {
                    discard_staged(app, hash, &added.id).await;
                    return Err(UpgradeSkip::NoChange(NO_FILES_YET.into()).into());
                }
                None => {
                    discard_staged(app, hash, &added.id).await;
                    // A corrected release of several films with no file for this one is
                    // remembered as a set, as an uncorrected one is (rule 33), so no later pass
                    // adds it again.
                    if !corrections.is_empty() && crate::acquire::count_feature_videos(&info) > 1 {
                        app.engine.note_set(hash);
                    }
                    return Err(UpgradeSkip::NoChange(NO_VIDEO_FILE.into()).into());
                }
            }
        }
        FileSelection::FilmAsFetched { corrections, req } => {
            match crate::corrections::checked_file(corrections, &info, req)
                .or_else(|| crate::acquire::named_target(&info, req, corrections, None))
            {
                Some(file) => (vec![file.id], Some(file.path.clone())),
                None => {
                    discard_staged(app, hash, &added.id).await;
                    return Err(UpgradeSkip::NoChange(NO_VIDEO_FILE.into()).into());
                }
            }
        }
        FileSelection::AllVideos => (videos.map(|f| f.id).collect(), None),
    };
    // A select_files error is caught by the `downloaded` gate below, but it is logged so a real
    // provider failure isn't invisible.
    let mut selected = true;
    let mut only_the_line_failed = false;
    if !ids.is_empty() {
        if let Err(e) = app
            .provider
            .select_files(
                &added.id,
                &ids.iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .await
        {
            selected = false;
            only_the_line_failed = !crate::provider::speaks_of_the_release(e.status());
            warn!(
                "upgrade: select_files for staged candidate {} failed: {}",
                short_hash(hash),
                e
            );
        }
    }
    let (polled, spoke_of_the_release) = await_downloaded(app.provider.as_ref(), &added.id).await;
    if polled.is_none() && selected {
        only_the_line_failed = !spoke_of_the_release;
    }
    let looked_up = |info: &crate::rd_client::TorrentInfo| {
        !matches!(
            info.status.as_str(),
            "waiting_files_selection" | "magnet_conversion"
        )
    };
    let turned_down = match &polled {
        Some(info) if selected && looked_up(info) => NOT_CACHED,
        _ if only_the_line_failed => NOT_KNOWN_FOR_THE_LINE,
        _ => NOT_KNOWN_CACHED,
    };
    let fresh = polled.unwrap_or(info);
    if fresh.status != "downloaded" {
        discard_staged(app, hash, &added.id).await;
        let turned_down = if lists_no_video(&fresh) {
            LISTS_NO_VIDEO
        } else {
            turned_down
        };
        return Err(UpgradeSkip::NoChange(turned_down.into()).into());
    }
    Ok(StagedTorrent {
        torrent_id: added.id,
        fresh,
        film_file,
    })
}

#[cfg(test)]
mod tests;
