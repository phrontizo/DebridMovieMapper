//! SP3 upgrade engine. A slow periodic job (gated on `UPGRADE_INTERVAL_SECS`, default daily) that
//! re-scores owned titles and stages meaningfully-better CACHED releases — and full-season cached
//! packs — swapping the persisted `selection` and pruning the superseded torrent only while no
//! player is reading a copy the swap changes (proxy read-activity, [`being_read`]). Upgrades are
//! non-destructive: a failed stage never degrades the working release.

use crate::acquire::TitleCheck;
use crate::app_state::AppState;
use crate::now_unix_secs as now_secs;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::store::{movie_slot, OwnedStatus};
use crate::tmdb_client::TitleDetails;
use crate::torrents::{Files, Origin, TitleCopy, TorrentRecord};
use crate::vfs::MediaType;
use std::future::Future;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Why an upgrade/consolidation attempt made no change. The distinction matters for the round-robin
/// cursor: a `Deferred` title was NOT actually evaluated (a player was reading a copy it would
/// change, or the provider/scraper/TMDB was momentarily unavailable) and must be reconsidered next
/// tick — its cursor is left UNSTAMPED. A `NoChange` title WAS evaluated to completion (no
/// meaningful upgrade exists, or the chosen candidate didn't pan out) and its cursor is stamped so
/// the budget rotates onward. A `Busy` provider (TorBox queued a staging add at the account's
/// active-download limit, its client deleted the queued entry, or a 429 outlasted the client's
/// retries) is a deferral that ends the whole pass: any other candidate's add, of this title or
/// another, would fare no better. A switch to another debrid account waiting for the run gate ends
/// the pass the same way ([`move_waits`]).
#[derive(Debug)]
enum UpgradeSkip {
    Deferred(String),
    NoChange(String),
    Busy(String),
}

/// Why [`apply_upgrade`] made no swap. It adds nothing, so unlike [`UpgradeSkip`] it never finds
/// the provider busy.
#[derive(Debug)]
enum SwapSkip {
    /// A provider listing failed, a copy the swap changes started being read (both roll the staged
    /// copy back), a selection write failed (the staged copy stays owned, the old one in place), or
    /// the staged copy's record no longer stands (nothing pruned). Retried on a later tick.
    Deferred(String),
    /// None of the copies the swap replaces is in the account any more: the staged copy was rolled
    /// back and there is nothing left to upgrade.
    Gone(String),
}

impl From<SwapSkip> for UpgradeSkip {
    /// The movie path's reading: a deferred swap defers the title, and a swap whose replaced copies
    /// are gone is evaluated (its cursor stamped).
    fn from(skip: SwapSkip) -> Self {
        match skip {
            SwapSkip::Deferred(reason) => UpgradeSkip::Deferred(reason),
            SwapSkip::Gone(reason) => UpgradeSkip::NoChange(reason),
        }
    }
}

/// One title queued for an upgrade pass ([`run_upgrade_once_with`]): its owned hashes (`hashes`,
/// sorted), split into those `present` (in the pass's provider listing, or `Pending`) and those
/// `absent` from it, plus its representative owned record.
struct PassTitle {
    tmdb_id: u64,
    media_type: MediaType,
    hashes: Vec<String>,
    present: Vec<String>,
    absent: Vec<String>,
    rec: TitleCopy,
}

/// One upgrade pass: the shared state, and the configuration the pass read when it started. It
/// reads as the [`AppState`] it wraps (`Deref`), except that `config` is that snapshot, so every
/// step of the pass, and every helper it calls, sees one configuration from start to end.
///
/// `app.config` therefore means two things in this file: on an `UpgradePass` it is the pass's
/// snapshot (`Arc<Config>`), and on an `AppState` it is the handle (`ConfigHandle`). A helper that
/// takes an `&UpgradePass` cannot reach the handle by mistake: a field read such as
/// `app.config.upgrade` on the handle does not compile, and the handle's `get` is not called here.
struct UpgradePass<'a> {
    app: &'a AppState,
    config: std::sync::Arc<crate::config::Config>,
    /// The provider listing the pass takes before it visits a title, which a visit reads when it
    /// asks before staging whether dedup would undo the swap ([`kept_after_swap`]). Empty before
    /// then, as for a handler a test drives without a pass.
    listing: std::sync::OnceLock<Vec<crate::rd_client::Torrent>>,
}

impl<'a> UpgradePass<'a> {
    /// A pass over `app` under the configuration it holds now.
    fn new(app: &'a AppState) -> Self {
        Self {
            app,
            config: app.config.get(),
            listing: std::sync::OnceLock::new(),
        }
    }
}

impl std::ops::Deref for UpgradePass<'_> {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        self.app
    }
}

/// Run one upgrade tick over `app`: re-score a budgeted batch of owned titles. For MOVIES, stage any
/// cached meaningful upgrade and — unless a player is reading a copy the swap changes — swap
/// selection + prune the old torrent.
/// For SHOWS, four layered passes: per-singleton-episode upgrade/downgrade, upgrade of episodes
/// served from a within-ceiling multi-episode pack, over-ceiling season-pack correction, then
/// full-season consolidation of scattered per-episode torrents into a cached pack.
/// Each title (movie or show) is one budget unit. Titles holding a copy that needs attention (see
/// [`needs_attention`]) go first, then the rest, each least-recently-checked first; by default
/// (`UPGRADE_BUDGET_PER_TICK` unset) every title is visited, and a budget caps the pass as
/// [`upgrade_batch`] describes. Until first-start setup is finished the pass returns at once, and
/// so it does while no provider or no TMDB key is set (`Connections::ready_to_run`).
pub async fn run_upgrade_once(app: &AppState) {
    run_upgrade_once_with(
        app,
        |tmdb_id, media_type| app.tmdb_client.details(tmdb_id, media_type),
        |tmdb_id| async move {
            let today = chrono::Utc::now().date_naive();
            crate::tasks::aired_episodes(&app.tmdb_client, tmdb_id, today).await
        },
    )
    .await
}

/// [`run_upgrade_once`] with its two TMDB lookups injected, so tests drive them offline: the
/// `details` fetch (used only by the per-title language backfill, [`LanguageBackfill`]) and a
/// show's aired `(season, episode)` set and whether the lookup was complete (used only by
/// consolidation, [`try_consolidate_show`]).
async fn run_upgrade_once_with<F, Fut, A, AFut>(app: &AppState, fetch_details: F, fetch_aired: A)
where
    F: Fn(u64, MediaType) -> Fut,
    Fut: Future<Output = Result<TitleDetails, reqwest::Error>>,
    A: Fn(u64) -> AFut,
    AFut: Future<Output = crate::tasks::AiredEpisodes>,
{
    // The pass's configuration, read once: every step below reads it through `app.config`, so a
    // change made while the pass runs applies from the next pass.
    let pass = UpgradePass::new(app);
    let app = &pass;
    // The scheduler runs no pass while the engine is off; this covers a change that turned it off
    // between the scheduler's look and this pass's read.
    if !app.config.upgrade.enabled() {
        debug!("upgrade: the upgrade engine is off; skipping the pass");
        return;
    }
    // Every step needs the provider, and the language backfill and consolidation need TMDB.
    if !app.connections.ready_to_run() {
        return;
    }
    // A swap deletes the copies it replaces, so nothing is upgraded until an admin has finished
    // first-start setup.
    if app.store.setup_finished_at().await.is_none() {
        debug!("upgrade: first-start setup is not finished; skipping the pass");
        return;
    }
    // Held to the pass's end, so no switch to another debrid account comes between its listing and
    // its swaps and prunes; while one waits, the pass stops at its next title.
    let _run = app.run_gate.run().await;
    let budget = app.config.upgrade.budget_per_tick.map(|b| b as usize);
    let idle_window = Duration::from_secs(app.config.upgrade.idle_secs);

    // Re-derive the quality of copies that have NONE from their file names (the persisted
    // listings), whatever their origin and whether or not their files are read, BEFORE ranking
    // anything. A copy without a quality is unknown — the lowest — and is upgraded as such; but a
    // copy whose file name shows a resolution above the ceiling must never be mistaken for unknown
    // (it stays under the corrective-downgrade rules), so its quality has to be known first. The
    // same backfill heals a copy added directly whose recorded quality leaves a resolution or
    // source tier untagged that its file names now tag, so a 2160p copy an older parser recorded
    // at resolution 0 isn't replaced as unknown-lowest.
    // The scan loop's account-mirror pass does the same each scan; this covers an upgrade tick that
    // runs before it (e.g. at start-up). It writes nothing when nothing is missing or untagged.
    // Only a record whose torrent's file names are unknown, or list no video file, stays `None`
    // here (and is then unknown-lowest); the scan loop's mirror pass drops a record added directly
    // of the latter kind (files unread, no episodes, no quality) and records it again once its
    // files are back.
    {
        let records = app.store.all_torrents().await;
        let cached = app.store.load_all_infos().await;
        let infos: Vec<&crate::rd_client::TorrentInfo> = cached.values().collect();
        crate::tasks::backfill_owned_quality(
            &app.store,
            &app.config.acquisition.prefs,
            &records,
            &infos,
        )
        .await;
    }

    // Within the start-up grace every swap would defer (no read history yet), so don't scrape
    // anything. The scheduler waits the grace out before the first pass, so this is a guard.
    if !app
        .read_activity
        .startup_grace_remaining(idle_window)
        .is_zero()
    {
        debug!("upgrade: start-up grace still running; deferring the pass (cursors unchanged)");
        return;
    }
    // One provider listing for the pass: only owned copies still in the account count as a title's
    // copies. A record outlives its torrent (the user deleted it, or its cache lapsed) until the
    // mirror reaper or the lifecycle drops it, and upgrading such a title would add a release back
    // to an account the copy was removed from. Without a trustworthy listing (a failure, or a
    // suspect wholesale-empty one) nothing can be told apart, so the pass does nothing. It is taken
    // before the queue is built, so budget slots, the attention order and the visit count cover
    // only titles with a copy left. (Each swap checks presence again against its own listing, for a
    // copy deleted while the pass runs: see `apply_upgrade`.)
    let listing = match app.provider.get_torrents().await {
        Ok(listing) => listing,
        Err(e) => {
            warn!("upgrade: provider listing failed ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    if crate::tasks::listing_is_suspect(&app.store, &listing).await {
        warn!(
            "upgrade: provider listing is empty while torrents are known; skipping the pass (cursors unchanged)"
        );
        return;
    }
    let listing = app.listing.get_or_init(|| listing);
    let listed: std::collections::HashSet<String> = listing
        .iter()
        .map(|t| t.hash.to_ascii_lowercase())
        .collect();

    // Read after the quality backfill above, so a copy it just filled is judged on that quality.
    // The queue is worked out from this one read: each title's copies, its representative copy
    // and whether it only came along. An unread library is not an empty one, so a read that fails
    // ends the pass.
    let records = match app.store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!("upgrade: the torrent records could not be read ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    let by_hash: std::collections::HashMap<String, &TorrentRecord> = records
        .iter()
        .map(|(h, r)| (h.to_ascii_lowercase(), r))
        .collect();
    let ceiling = app.config.acquisition.prefs.max_resolution.height();
    // A title on no list is leaving, and is removed once its delay is over: nothing of the pass is
    // spent on it. Unread lists may hide such a title, or one that only came along, so the pass
    // then stages nothing.
    let (on_a_list, leaving) = match app.store.list_snapshot().await {
        Ok(lists) => crate::keeping::listed_and_leaving(&lists),
        Err(e) => {
            warn!(
                "upgrade: the lists could not be read ({e}); skipping the pass (cursors unchanged)"
            );
            return;
        }
    };
    // A title whose release a move to another account still asks the new account for is left out,
    // as the reconcile run and the episode monitor leave it out: upgrading the copies that arrived
    // would make the ones still to come redundant.
    let moving = match crate::account_move::waiting_titles(&app.store).await {
        Ok(moving) => moving,
        Err(e) => {
            warn!("upgrade: the state of the account move could not be read ({e}); skipping the pass (cursors unchanged)");
            return;
        }
    };
    // The copies the records give, grouped by title (one per title a torrent holds); titles needing
    // attention go first, then the least-recently-checked.
    let groups = crate::tasks::group_owned(&crate::torrents::copies(&records));
    let mut queue = Vec::with_capacity(groups.len());
    for ((mt, tmdb_id), g) in &groups {
        let key = (mt.clone(), *tmdb_id);
        // Left out before the queue, so a leaving title takes no budget slot, and its cursor is
        // left as it was, so it is visited soon once it is back on a list.
        if leaving.contains_key(&key) {
            debug!("upgrade: tmdb {tmdb_id} is on no list and leaving; not upgrading it");
            continue;
        }
        if moving.contains(&key) {
            debug!("upgrade: tmdb {tmdb_id} has a release that a move still waits for; not upgrading it");
            continue;
        }
        // Rule 27: a title in the library only because it came along inside torrents DMM fetched
        // for other titles gets nothing upgraded while nobody lists it. Left out like a leaving
        // title, so it is visited once a list holds it.
        if !on_a_list.contains(&key) && crate::keeping::only_came_along(&records, &key) {
            debug!("upgrade: tmdb {tmdb_id} only came along with other titles and nobody lists it; not upgrading it");
            continue;
        }
        let kind = MediaKind::from(mt);
        // Eligibility is gated on ONE representative record's status — the lexicographically-first
        // hash in the group (`g.hashes` is sorted) — NOT on every record in the group. This is a
        // coarse, order-dependent heuristic: for a show whose episodes are a mix of Pending and
        // Verified, whether the title is considered THIS tick depends on which hash happens to sort
        // first. That's acceptable because it self-corrects across ticks — the per-handler logic
        // re-reads each record's own state (the movie path baselines on every owned copy via
        // `best_owned_quality`; the consolidation path re-reads each episode record), and a season
        // whose representative isn't settled yet simply gets reconsidered on a later tick once it
        // lands Verified. The representative also seeds the movie path's request metadata, so it is
        // the torrent read as a copy of THIS title: a set's first title may be another film.
        let Some(hash) = g.hashes.first().cloned() else {
            continue;
        };
        let Some(rec) = by_hash.get(&hash).and_then(|r| r.copy_of(kind, *tmdb_id)) else {
            continue;
        };
        if rec.status != OwnedStatus::Verified {
            continue; // representative record not settled yet → reconsider next tick
        }
        // The title's copies are those in this pass's listing, plus a `Pending` one (an acquisition
        // `observe` owns, which a lagging listing may not show yet; the handlers wait for it to
        // settle). A title with none is stamped and left out of the queue, before any scrape or
        // TMDB call, so it takes no budget slot. For a title with some copies present and some
        // absent, the handlers baseline, swap and prune among the present ones only: an absent
        // record is left to the mirror reaper and the reconciler (which re-acquires a wanted title
        // whose copy lapsed), and its hash is never staged again (`rank_changes` and the
        // pack-candidate loops skip every owned hash).
        let (present, absent): (Vec<String>, Vec<String>) =
            g.hashes.iter().cloned().partition(|h| {
                let h = h.to_ascii_lowercase();
                listed.contains(&h)
                    || by_hash
                        .get(&h)
                        .is_some_and(|r| r.status == OwnedStatus::Pending)
            });
        if present.is_empty() {
            debug!(
                "upgrade: tmdb {} has no owned copy in the provider account; not upgrading it",
                tmdb_id
            );
            app.store
                .set_upgrade_checked(&g.media_type, *tmdb_id, now_secs())
                .await
                .ok();
            continue;
        }
        let last = app.store.get_upgrade_checked(&g.media_type, *tmdb_id).await;
        // Only a copy still in the account can be replaced, so only those make a title one that
        // needs attention: a gone copy of unknown quality must not take an attention slot. Each is
        // the title's own copy in its torrent ([`copy_in`]).
        let present_copies: Vec<TitleCopy> = present
            .iter()
            .filter_map(|h| copy_in(by_hash.get(&h.to_ascii_lowercase())?, kind, *tmdb_id))
            .collect();
        let attention = needs_attention(&present_copies, ceiling);
        let title = PassTitle {
            tmdb_id: *tmdb_id,
            media_type: g.media_type.clone(),
            hashes: g.hashes.clone(),
            present,
            absent,
            rec,
        };
        queue.push((last, attention, (attention, title)));
    }
    let queued = queue.len();
    let attention = queue.iter().filter(|(_, a, _)| *a).count();
    let batch = upgrade_batch(queue, budget);
    info!(
        "upgrade: visiting {} of {} title(s); {} of the {} holding a copy of unknown or unchecked quality go first",
        batch.len(),
        queued,
        batch.iter().filter(|(a, _)| *a).count(),
        attention
    );

    let mut backfill = LanguageBackfill::new(fetch_details);
    for (_, title) in batch {
        if app.run_gate.switch_waiting() {
            info!("upgrade: a move to another debrid account is waiting; ending the pass here");
            break;
        }
        let PassTitle {
            tmdb_id,
            media_type,
            hashes,
            present,
            absent,
            mut rec,
        } = title;
        // Skip a title a player is reading, BEFORE stamping the cursor (and before scraping): its
        // swap would only defer, and stamping `upgrade_checked` for it would push it to the back of
        // the queue. The pass carries on with the next title. Only this title's copies count, so a
        // stream of another title, or Jellyfin probing a file an earlier swap this pass added, holds
        // nothing else back. The handlers re-check the exact torrents each swap changes right
        // before it, for a read that starts mid-title.
        if being_read(app, &hashes, idle_window).await {
            debug!(
                "upgrade: tmdb {} has a copy being read; skipping it this pass (cursor unchanged)",
                tmdb_id
            );
            continue;
        }
        // Legacy/mirror records predate `spoken_languages`: fetch the title's TMDB languages once
        // (before dispatch) so this visit's staging probes already accept its spoken languages under
        // AUDIO_LANGUAGE=original. A transient TMDB failure defers the title instead of probing it
        // with the original-only rule.
        let backfilled = backfill
            .run(app, tmdb_id, &media_type, &hashes, &mut rec)
            .await;
        let outcome = match backfilled {
            Err(skip) => Err(skip),
            // Still no language to check a candidate's audio against (TMDB refused the backfill
            // for this id, or its write failed): under AUDIO_LANGUAGE=original every staging probe
            // would pass any audio, so nothing is staged. `NoChange` stamps the cursor (the title
            // isn't parked at the head of the queue), and the next visit backfills again.
            Ok(()) if audio_unchecked_in_group(app, &present, &rec).await => Err(
                UpgradeSkip::NoChange("title languages unknown; audio can't be checked".into()),
            ),
            Ok(()) => match media_type {
                MediaType::Movie => {
                    try_upgrade_movie(app, tmdb_id, &present, &rec, idle_window).await
                }
                MediaType::Show => {
                    try_upgrade_show(app, tmdb_id, &present, &absent, idle_window, &fetch_aired)
                        .await
                }
            },
        };
        match outcome {
            // Evaluated to completion (success or a genuine no-upgrade): advance the cursor.
            Ok(()) => {
                app.store
                    .set_upgrade_checked(&media_type, tmdb_id, now_secs())
                    .await
                    .ok();
            }
            Err(UpgradeSkip::NoChange(reason)) => {
                // "no meaningful upgrade" is the normal outcome for most titles, so this is a debug
                // detail, not a warning — keeps the default-level log clean.
                debug!("upgrade: tmdb {} skipped: {}", tmdb_id, reason);
                app.store
                    .set_upgrade_checked(&media_type, tmdb_id, now_secs())
                    .await
                    .ok();
            }
            // NOT evaluated (a copy it would change is being read / provider unavailable): leave the
            // cursor unstamped so this title is reconsidered next tick rather than skipped for a
            // full wrap.
            Err(UpgradeSkip::Deferred(reason)) => {
                debug!(
                    "upgrade: tmdb {} deferred: {} (cursor unchanged)",
                    tmdb_id, reason
                );
            }
            // The provider queued (and the client deleted) a staging add: every later title's add
            // would be queued too, so end the pass, this title's cursor unstamped like a deferral.
            // A waiting switch stops the pass the same way, at the site that saw it.
            Err(UpgradeSkip::Busy(_)) if move_waits(app) => {
                info!(
                    "upgrade: {MOVE_WAITS}; ending the pass at tmdb {tmdb_id} (cursor unchanged)"
                );
                break;
            }
            Err(UpgradeSkip::Busy(reason)) => {
                warn!(
                    "upgrade: the provider is busy ({}); ending the pass at tmdb {} (cursor unchanged)",
                    reason, tmdb_id
                );
                break;
            }
        }
    }
}

/// The torrents a player could be reading part of a title from: every owned copy of the title that
/// supplies one of `episodes` (`None`: the whole title, which is how a movie is always asked), every
/// copy whose episodes aren't known yet (no `provides`), and whatever the matching selection slots
/// point at. Repointing a slot hides the copy it served, and an episode with no slot shows every
/// copy, so these are the torrents a swap of those episodes takes a file away from. Lowercased and
/// de-duplicated.
async fn copies_serving(
    app: &AppState,
    kind: MediaKind,
    tmdb_id: u64,
    episodes: Option<&[(u32, u32)]>,
) -> Vec<String> {
    let mut out: Vec<String> = app
        .store
        .all_copies()
        .await
        .into_iter()
        .filter(|(_, r)| r.request.tmdb_id == tmdb_id && r.request.kind == kind)
        .filter(|(_, r)| {
            r.provides.is_empty()
                || episodes.is_none_or(|eps| r.provides.iter().any(|p| eps.contains(p)))
        })
        .map(|(h, _)| h.to_ascii_lowercase())
        .collect();
    match (kind, episodes) {
        (MediaKind::Movie, _) => {
            if let Some(e) = app.store.get_selection(movie_slot(tmdb_id)).await {
                out.push(e.hash.to_ascii_lowercase());
            }
        }
        (MediaKind::Series, Some(eps)) => {
            for (s, e) in eps {
                let slot = crate::store::episode_slot(tmdb_id, *s, *e);
                if let Some(entry) = app.store.get_selection(slot).await {
                    out.push(entry.hash.to_ascii_lowercase());
                }
            }
        }
        (MediaKind::Series, None) => {
            let prefix = format!("e|{tmdb_id}|");
            out.extend(
                app.store
                    .all_selection()
                    .await
                    .into_iter()
                    .filter(|(slot, _)| slot.starts_with(&prefix))
                    .map(|(_, e)| e.hash.to_ascii_lowercase()),
            );
        }
    }
    out.sort();
    out.dedup();
    out
}

/// [`copies_serving`] for the titles behind a set of selection slots: what repointing them takes a
/// file away from.
async fn copies_behind_slots(app: &AppState, slots: &[(String, String)]) -> Vec<String> {
    let mut titles: std::collections::BTreeMap<(bool, u64), Vec<(u32, u32)>> =
        std::collections::BTreeMap::new();
    for (slot, _) in slots {
        if let Some(key) = crate::selection::parse_slot(slot) {
            titles
                .entry((key.is_movie, key.tmdb))
                .or_default()
                .extend(key.episode);
        }
    }
    let mut out = Vec::new();
    for ((is_movie, tmdb_id), eps) in titles {
        let (kind, eps) = if is_movie {
            (MediaKind::Movie, None)
        } else {
            (MediaKind::Series, Some(eps.as_slice()))
        };
        out.extend(copies_serving(app, kind, tmdb_id, eps).await);
    }
    out.sort();
    out.dedup();
    out
}

/// Whether a player has read any of `hashes` within `idle_window`, or the start-up grace is still
/// running. Every swap and prune the upgrade engine makes waits on this for the torrents it deletes
/// or takes a file away from, so a read elsewhere in the library (another title's stream, or
/// Jellyfin probing a file this pass has just added, as on 2026-11-12) doesn't hold it back.
async fn being_read(app: &AppState, hashes: &[String], idle_window: Duration) -> bool {
    !app.read_activity.torrents_idle(hashes, idle_window).await
}

/// The copy of the film `tmdb_id` that `rec` holds (rule 5): its file placed as the film, or, while
/// its files are unread, the film when it is the torrent's one title. A torrent that holds the film
/// only beside another of its files, or holds several titles with its files unread, has no copy of
/// it that the pass can weigh or replace. `None` too for a record that does not count.
fn film_copy_of(rec: &TorrentRecord, tmdb_id: u64) -> Option<TitleCopy> {
    let holds_a_copy = match &rec.files {
        Files::Read(_) => rec.film_copy(tmdb_id).is_some(),
        Files::Unread { .. } => matches!(
            rec.titles.as_slice(),
            [only] if only.kind == MediaKind::Movie && only.tmdb_id == tmdb_id
        ),
    };
    if holds_a_copy {
        rec.copy_of(MediaKind::Movie, tmdb_id)
    } else {
        None
    }
}

/// The copy of the title `kind` `tmdb_id` in `rec` that the pass baselines, replaces and prunes: for
/// a film, its own file ([`film_copy_of`]); for a show, the torrent as a copy of it
/// ([`TorrentRecord::copy_of`]).
fn copy_in(rec: &TorrentRecord, kind: MediaKind, tmdb_id: u64) -> Option<TitleCopy> {
    match kind {
        MediaKind::Movie => film_copy_of(rec, tmdb_id),
        MediaKind::Series => rec.copy_of(kind, tmdb_id),
    }
}

/// [`copy_in`] of the torrent `hash`, as its record is now.
async fn title_copy(
    app: &AppState,
    hash: &str,
    kind: MediaKind,
    tmdb_id: u64,
) -> Option<TitleCopy> {
    copy_in(
        &app.store.get_torrent(hash.to_string()).await?,
        kind,
        tmdb_id,
    )
}

/// The torrent `hash` as a copy of the title `kind` `tmdb_id` it holds, as its record is now
/// ([`TorrentRecord::copy_of`]): the title's request, with the IMDB id and languages the record
/// keeps for that title, whether or not the torrent holds a copy of it.
async fn held_copy(app: &AppState, hash: &str, kind: MediaKind, tmdb_id: u64) -> Option<TitleCopy> {
    app.store
        .get_torrent(hash.to_string())
        .await?
        .copy_of(kind, tmdb_id)
}

/// The quality a copy is served at from the file `path`: its recorded quality (`record`) with the
/// resolution, the source tier and whether it counts as checked lowered to what the file's name, or
/// failing that its folders, tag. Its [`release::quality_rank`] is the file's
/// [`crate::selection::served_rank`], the rank dedup and the selection repoint give it. The score
/// stays the record's. `None` when nothing is recorded.
fn served_quality(record: Option<&QualitySummary>, path: &str) -> Option<QualitySummary> {
    let recorded = record?;
    let rank = crate::selection::served_rank(Some(recorded), path);
    Some(QualitySummary {
        resolution: rank.resolution,
        source_tier: rank.source_tier,
        unverified: !rank.checked,
        ..recorded.clone()
    })
}

/// The quality of the copy of `episode` of the show `tmdb_id` that `record` holds, as dedup judges
/// an episode (rule 4): the file dedup serves it from ([`crate::tasks::episode_copy_files`]) at the
/// quality that file is served at ([`served_quality`]). With no file placed on it (the record's
/// files are unread, or no record is at hand), the quality of the torrent's copy of the show,
/// `copy` ([`TorrentRecord::copy_of`]).
fn episode_quality(
    copy: &TitleCopy,
    record: Option<&TorrentRecord>,
    tmdb_id: u64,
    episode: (u32, u32),
) -> Option<QualitySummary> {
    match record.and_then(|r| crate::tasks::episode_copy_files(r, tmdb_id).remove(&episode)) {
        Some(file) => served_quality(file.quality.as_ref(), &file.path),
        None => copy.quality.clone(),
    }
}

/// Each episode of the show `title` that the staged torrent `info` supplies, at the quality
/// [`episode_quality`] will read it at once the scan has placed the torrent: the record the scan
/// writes for a torrent DMM fetched for the show places each file on its episodes
/// ([`crate::schema_v10::place_by_v9_reading`], rule 12), every such file at the recorded release
/// `quality` (`Store::place_unread`), and the episode is read at its file as
/// [`crate::tasks::episode_copy_files`] picks it, the largest placed on it. That is the scan's
/// record for a torrent whose file names make one name group ([`crate::placing::name_groups`]), as
/// a season pack's do. The scan places a torrent whose names make two by a TMDB search for the
/// other group, and leaves out of the show a group TMDB does not match to it. A file the release's
/// `corrections` place is placed as its correction says, whatever its name gives (rule 6 of the
/// re-match design, ruling 8), as [`crate::acquire::episode_files_as_corrected`] maps it.
fn staged_episode_quality(
    info: &crate::rd_client::TorrentInfo,
    title: crate::torrents::HeldTitle,
    quality: &QualitySummary,
    corrections: &[crate::corrections::Correction],
) -> std::collections::BTreeMap<(u32, u32), QualitySummary> {
    let tmdb_id = title.tmdb_id;
    let corrected = crate::corrections::by_listed_path(corrections, info);
    let files = crate::schema_v10::place_by_v9_reading(info, &title, Some(quality))
        .into_iter()
        .map(|file| match corrected.get(&file.path) {
            Some(c) => crate::torrents::FileRecord {
                quality: match &c.to {
                    crate::torrents::Placement::Nothing { .. } => None,
                    _ => Some(quality.clone()),
                },
                placement: c.to.clone(),
                ..file
            },
            None => file,
        })
        .collect();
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
    crate::tasks::episode_copy_files(&placed, tmdb_id)
        .into_iter()
        .map(|(episode, file)| {
            let served = served_quality(file.quality.as_ref(), &file.path)
                .unwrap_or_else(QualitySummary::unknown);
            (episode, served)
        })
        .collect()
}

/// The torrent `hash` as a copy of `episode` of the show `tmdb_id`, as its record is now: its copy
/// of the show ([`TorrentRecord::copy_of`]) at the quality of its file for that episode
/// ([`episode_quality`]). `None` when it holds no copy of the show.
async fn episode_copy(
    app: &AppState,
    hash: &str,
    tmdb_id: u64,
    episode: (u32, u32),
) -> Option<TitleCopy> {
    let record = app.store.get_torrent(hash.to_string()).await?;
    let mut copy = record.copy_of(MediaKind::Series, tmdb_id)?;
    copy.quality = episode_quality(&copy, Some(&record), tmdb_id, episode);
    Some(copy)
}

/// The torrent `hash` as the copy an episode slot of the show `tmdb_id` that names the file `path`
/// serves, as its record is now: its copy of the show ([`TorrentRecord::copy_of`]) at the quality
/// the selection repoint ranks that slot at ([`crate::selection::episode_slot_quality`],
/// [`served_quality`]). `None` when it holds no copy of the show.
async fn slot_copy(app: &AppState, hash: &str, tmdb_id: u64, path: &str) -> Option<TitleCopy> {
    let record = app.store.get_torrent(hash.to_string()).await?;
    let mut copy = record.copy_of(MediaKind::Series, tmdb_id)?;
    copy.quality = served_quality(
        crate::selection::episode_slot_quality(&record, tmdb_id, path),
        path,
    );
    Some(copy)
}

/// The copies of one show that some torrents hold ([`show_copies`]), each with the record it was
/// read from.
struct ShowCopies {
    /// `(hash, copy)`, in the order the torrents were asked for.
    owned: Vec<(String, TitleCopy)>,
    /// The record of each, by lowercased hash: it gives each episode its own file's quality
    /// ([`episode_quality`]).
    records: std::collections::HashMap<String, TorrentRecord>,
}

/// The copies of the show `tmdb_id` that the torrents `hashes` hold, read from their records as
/// they are now ([`TorrentRecord::copy_of`]), with each record. A copy's
/// `provides` is the episodes its torrent places a file on for this show, whatever else the torrent
/// holds: a torrent that also holds another show counts with this show's episodes only, and one
/// whose files all sit beside the show, with no episode read (rule 42), counts with none, so no
/// phase replaces or prunes it as a copy of the show. A torrent that holds no copy of the show is
/// left out.
async fn show_copies(app: &AppState, tmdb_id: u64, hashes: &[String]) -> ShowCopies {
    let mut owned = Vec::with_capacity(hashes.len());
    let mut records = std::collections::HashMap::with_capacity(hashes.len());
    for h in hashes {
        let Some(record) = app.store.get_torrent(h.clone()).await else {
            continue;
        };
        if let Some(copy) = record.copy_of(MediaKind::Series, tmdb_id) {
            owned.push((h.clone(), copy));
            records.insert(h.to_ascii_lowercase(), record);
        }
    }
    ShowCopies { owned, records }
}

/// Whether a title holds a settled (`Verified`) copy the upgrade pass should look at first: one with
/// no recorded quality, an unknown quality ([`release::is_unknown_quality`]: an untagged resolution
/// or source tier within the ceiling), or tracks that could not be checked (`unverified`). These are
/// the copies the pass replaces with any known, checked release, so waiting a full rotation of the
/// library for them leaves a bad copy in place for no reason. A `Pending` copy is `observe`'s.
fn needs_attention<'a>(records: impl IntoIterator<Item = &'a TitleCopy>, ceiling: u16) -> bool {
    records
        .into_iter()
        .filter(|r| r.status == OwnedStatus::Verified)
        .any(|r| match &r.quality {
            None => true,
            Some(q) => q.unverified || release::is_unknown_quality(q, ceiling),
        })
}

/// This pass's titles, in visiting order, from `queue` = `(last_checked, needs_attention, title)`.
/// Each group is ordered least-recently-checked first (ties keep the queue's order). With no budget,
/// or one covering the queue, every title is visited, attention titles first. A smaller budget gives
/// half of itself (rounded down) to the attention titles checked least recently and the rest to the
/// remaining titles checked least recently, attention or not — so attention titles that never find
/// a better copy can't crowd the others out of a capped pass.
fn upgrade_batch<T>(mut queue: Vec<(u64, bool, T)>, budget: Option<usize>) -> Vec<T> {
    queue.sort_by_key(|(last, ..)| *last); // stable
    let budget = budget.unwrap_or(usize::MAX);
    if budget >= queue.len() {
        let (first, rest): (Vec<_>, Vec<_>) = queue.into_iter().partition(|(_, a, _)| *a);
        return first.into_iter().chain(rest).map(|(.., t)| t).collect();
    }
    let reserved = budget / 2;
    let mut picked = Vec::with_capacity(budget);
    let mut rest = Vec::with_capacity(queue.len());
    for entry in queue {
        if entry.1 && picked.len() < reserved {
            picked.push(entry);
        } else {
            rest.push(entry);
        }
    }
    let fill = budget - picked.len();
    picked.extend(rest.into_iter().take(fill));
    picked.into_iter().map(|(.., t)| t).collect()
}

/// One-time backfill of a title's TMDB languages for owned records that predate
/// `AcquireRequest.spoken_languages` (or account-mirror records, which also lack an
/// `original_language`). Such a record carries `spoken_languages: None` ("never fetched"), so
/// `AUDIO_LANGUAGE=original` would still accept only the original language when this pass probes an
/// upgrade candidate for it — e.g. blacklisting every English release of a `fi`-original,
/// mostly-English film as BadAudio.
///
/// The decision is GROUP-wide, not representative-only: the show paths stage and probe with each
/// episode/pack record's OWN request, so the fetch fires when ANY record of the group is `None` (a
/// legacy episode whose group's representative was acquired after the field existed, or a mirror
/// record that joined later). One fetch then fills every record, so it is never repeated for that
/// group. Holds a per-tick memory of a transient TMDB failure so an outage costs one (slow, retrying)
/// fetch per tick rather than one per title.
struct LanguageBackfill<F> {
    fetch: F,
    /// Set once a transient TMDB failure is seen this tick: later titles that need a backfill are
    /// deferred without another fetch.
    tmdb_unavailable: bool,
}

impl<F, Fut> LanguageBackfill<F>
where
    F: Fn(u64, MediaType) -> Fut,
    Fut: Future<Output = Result<TitleDetails, reqwest::Error>>,
{
    fn new(fetch: F) -> Self {
        Self {
            fetch,
            tmdb_unavailable: false,
        }
    }

    /// Backfill the group's TMDB languages if any of its records has never had them fetched, before
    /// the title is dispatched. `Ok(())` = proceed (nothing to do, filled, or a permanent TMDB
    /// refusal such as an unknown id — see [`crate::tmdb_client::error_is_permanent`]).
    /// `Err(Deferred)` = a transient TMDB failure, a rejected key (401/403) included (now or
    /// earlier this tick): nothing is written and the title is NOT dispatched,
    /// so no staging probe runs with the original-only rule (which could blacklist correct
    /// spoken-language releases for the blacklist TTL); its cursor stays unstamped and it is
    /// retried next tick.
    async fn run(
        &mut self,
        app: &AppState,
        tmdb_id: u64,
        media_type: &MediaType,
        hashes: &[String],
        rec: &mut TitleCopy,
    ) -> Result<(), UpgradeSkip> {
        if !group_needs_language_backfill(app, hashes, rec).await {
            return Ok(());
        }
        if self.tmdb_unavailable {
            return Err(UpgradeSkip::Deferred(
                "TMDB language backfill pending (TMDB unavailable earlier this tick)".into(),
            ));
        }
        match (self.fetch)(tmdb_id, media_type.clone()).await {
            Ok(details) => {
                debug!(
                    "upgrade: tmdb {} backfilled languages (original {:?}, spoken {:?})",
                    tmdb_id, details.original_language, details.spoken_languages
                );
                persist_title_languages(
                    app,
                    hashes,
                    rec,
                    details.original_language,
                    details.spoken_languages,
                )
                .await;
                Ok(())
            }
            // A per-title refusal (an unknown id): waiting won't fix it, and deferring would park
            // the title at the head of the round-robin forever, so proceed with the recorded
            // languages (the pre-backfill rule). A rejected key is not permanent: it defers below.
            Err(e) if crate::tmdb_client::error_is_permanent(&e) => {
                debug!(
                    "upgrade: tmdb {} language backfill refused ({}); proceeding with the recorded languages",
                    tmdb_id, e
                );
                Ok(())
            }
            Err(e) => {
                self.tmdb_unavailable = true;
                Err(UpgradeSkip::Deferred(format!(
                    "TMDB language backfill failed ({e}); retrying next tick"
                )))
            }
        }
    }
}

/// Whether a staging probe for the in-hand representative `rec`, or for ANY torrent in `hashes` read
/// as a copy of `rec`'s title (the show paths probe with each record's own request), would check no
/// audio language ([`crate::acquire::AcquisitionEngine::audio_unchecked`]).
async fn audio_unchecked_in_group(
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
/// without blacklisting.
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
        verdict => verdict,
    }
}

/// A staged candidate as [`check_staged`] judges it: its infohash, the torrent id its add returned
/// and its `TorrentInfo` after the file selection, with the release's corrections
/// ([`staging_corrections`]).
struct StagedCandidate<'a> {
    hash: &'a str,
    torrent_id: &'a str,
    fresh: &'a crate::rd_client::TorrentInfo,
    corrections: &'a [crate::corrections::Correction],
}

/// The corrections of the release `hash`, read before a staging site adds it, so the files it
/// checks and the episodes it maps are chosen as the fetch chooses them (ruling 8): a file the
/// corrections place on the title is the one checked, and the episodes its files supply are those
/// [`crate::acquire::episode_files_as_corrected`] gives. A read that fails stages nothing and
/// defers.
async fn staging_corrections(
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
                hash.get(..8).unwrap_or(hash)
            );
            UpgradeSkip::Deferred("the corrections could not be read".into())
        })
}

/// Why [`check_staged`] turned a staged candidate down. The candidate has already been deleted
/// ([`discard_staged`]) and, where the verdict says something is wrong with it, blacklisted.
#[derive(Debug)]
enum StagedReject {
    /// A wrong title or a probe reject (both blacklisted), or tracks that couldn't be checked (an
    /// `Accept`, not blacklisted: nothing is known to be wrong with it). Try the next candidate.
    NextCandidate(String),
    /// The title check had no verdict (TMDB unreachable). Not blacklisted.
    TitleUnavailable,
    /// The probe deferred (a CDN fetch failed transiently). Not blacklisted.
    ProbeDeferred,
}

impl StagedReject {
    /// The movie and per-episode paths' reading: the next candidate on a rejected one, and a
    /// deferral when there was no verdict.
    fn into_skip(self) -> UpgradeSkip {
        match self {
            StagedReject::NextCandidate(reason) => UpgradeSkip::NoChange(reason),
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
async fn check_staged(
    app: &UpgradePass<'_>,
    staged: StagedCandidate<'_>,
    path: &str,
    kind: MediaKind,
    tmdb_id: u64,
    (season, episode): (Option<u32>, Option<u32>),
    probe_req: &crate::store::AcquireRequest,
) -> Result<(), StagedReject> {
    let StagedCandidate {
        hash,
        torrent_id,
        fresh,
        corrections,
    } = staged;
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
        TitleCheck::Match => {}
        TitleCheck::Mismatch => {
            discard_staged(app, hash, torrent_id).await;
            let _ = app
                .store
                .blacklist_add(kind, tmdb_id, hash.to_string(), "WrongTitle", now_secs())
                .await;
            return Err(StagedReject::NextCandidate("title mismatch".into()));
        }
        TitleCheck::Unavailable => {
            discard_staged(app, hash, torrent_id).await;
            return Err(StagedReject::TitleUnavailable);
        }
    }
    match staging_probe(app, fresh, hash, path, probe_req).await {
        crate::acquire::VerifyResult::Pass => Ok(()),
        crate::acquire::VerifyResult::Accept => {
            discard_staged(app, hash, torrent_id).await;
            Err(StagedReject::NextCandidate("unverifiable release".into()))
        }
        crate::acquire::VerifyResult::Reject(reason) => {
            discard_staged(app, hash, torrent_id).await;
            let _ = app
                .store
                .blacklist_add(kind, tmdb_id, hash.to_string(), reason, now_secs())
                .await;
            Err(StagedReject::NextCandidate(format!(
                "probe rejected: {reason}"
            )))
        }
        crate::acquire::VerifyResult::Defer => {
            discard_staged(app, hash, torrent_id).await;
            Err(StagedReject::ProbeDeferred)
        }
    }
}

/// True when the in-hand representative `rec`, or `rec`'s title as ANY record in `hashes` keeps it,
/// has never had its TMDB spoken languages fetched (`None`). A hash with no record (pruned
/// concurrently) is skipped.
async fn group_needs_language_backfill(app: &AppState, hashes: &[String], rec: &TitleCopy) -> bool {
    if rec.request.spoken_languages.is_none() {
        return true;
    }
    for h in hashes {
        if let Some(r) = held_copy(app, h, rec.request.kind, rec.request.tmdb_id).await {
            if r.request.spoken_languages.is_none() {
                return true;
            }
        }
    }
    false
}

/// Fill the fetched TMDB languages into every unset field of the in-hand representative `rec` and of
/// `rec`'s title in every record in `hashes`: `spoken_languages` where it is `None`, and
/// `original_language` where it is `None` (an account-mirror record), so the staging probe checks
/// `original ∪ spoken` like an engine-acquired title. Each record is updated with the store's
/// atomic `set_title_languages_if_unset` (one transaction, only those fields of that title change),
/// so a concurrent `observe` write to a Pending record of the group can't be clobbered by a stale
/// copy, and another title a set holds keeps its own languages. A hash with no record (pruned
/// concurrently) is skipped, never resurrected; an already-fetched list or a recorded original
/// language is kept. A failed write only delays that record (it keeps `None` and triggers another
/// fetch on a later visit).
async fn persist_title_languages(
    app: &AppState,
    hashes: &[String],
    rec: &mut TitleCopy,
    original_language: Option<String>,
    spoken: Vec<String>,
) {
    if rec.request.spoken_languages.is_none() {
        rec.request.spoken_languages = Some(spoken.clone());
    }
    if rec.request.original_language.is_none() {
        rec.request.original_language = original_language.clone();
    }
    for h in hashes {
        if let Err(e) = app
            .store
            .set_title_languages_if_unset(
                h.clone(),
                rec.request.kind,
                rec.request.tmdb_id,
                original_language.clone(),
                spoken.clone(),
            )
            .await
        {
            debug!(
                "upgrade: persisting TMDB languages for {} failed ({}); retrying next visit",
                h, e
            );
        }
    }
}

/// The best quality across the copies of the title `kind` `tmdb_id` in the torrents `owned_hashes`
/// (the upgrade baseline; the pass passes a title's copies still in the provider account), each the
/// title's own copy in its torrent ([`title_copy`]: for a film, its own file's quality, never
/// another title's a set holds), or `None` when no copy is left (all pruned concurrently; a
/// dangling hash is skipped, not fatal). Ranked by [`best_quality`].
async fn best_owned_quality(
    app: &UpgradePass<'_>,
    kind: MediaKind,
    tmdb_id: u64,
    owned_hashes: &[String],
) -> Option<QualitySummary> {
    let mut qualities = Vec::with_capacity(owned_hashes.len());
    for h in owned_hashes {
        // A record concurrently pruned between grouping and here is no longer part of the owned set
        // the swap would delete, so SKIP it rather than aborting the whole baseline (which would
        // leave the title un-upgradeable while a dangling hash lingers in the group).
        if let Some(rec) = title_copy(app, h, kind, tmdb_id).await {
            qualities.push(rec.quality);
        }
    }
    best_quality(&app.config.acquisition.prefs, qualities)
}

/// The best of the qualities of some copies (`None`: a copy with no recorded quality, which
/// baselines as [`QualitySummary::unknown`]), or `None` when there is no copy. Known quality beats
/// unknown ([`release::is_unknown_quality`]: no recorded quality, or an untagged resolution /
/// source tier — the LOWEST quality); among copies on the same side, the highest `effective_score`
/// wins. Used as the upgrade baseline so a swap that prunes every copy can only
/// proceed against the BEST one it would delete — never downgrading by comparing against a worse
/// duplicate — while a title owned only as unknown copies baselines as unknown, so any known cached
/// within-ceiling candidate at or above its resolution (adopted only on a probe `Pass`) improves on
/// it. A known resolution stays a floor: an unknown within-ceiling copy at a higher resolution than
/// the best known one is the baseline instead, so the swap never trades it down. Ranking by
/// `effective_score` (rather than raw `score`) is ceiling-aware: an over-ceiling copy (never unknown)
/// no longer masquerades as "best" and block its own corrective downgrade — e.g. owning only a 2160p
/// copy under a 1080p ceiling must baseline off its (heavily penalised) effective score so a
/// within-ceiling cached candidate can be recognised as an improvement.
fn best_quality(
    prefs: &crate::config::QualityPrefs,
    qualities: impl IntoIterator<Item = Option<QualitySummary>>,
) -> Option<QualitySummary> {
    let ceiling = prefs.max_resolution.height();
    let key = |q: &QualitySummary| {
        (
            !release::is_unknown_quality(q, ceiling),
            release::effective_score(q, prefs),
        )
    };
    let mut best: Option<QualitySummary> = None;
    // The highest-resolution unknown within-ceiling copy (see the floor below).
    let mut floor: Option<QualitySummary> = None;
    for q in qualities {
        let q = q.unwrap_or_else(QualitySummary::unknown);
        if release::is_unknown_quality(&q, ceiling)
            && floor
                .as_ref()
                .is_none_or(|f| (q.resolution, key(&q)) > (f.resolution, key(f)))
        {
            floor = Some(q.clone());
        }
        if best.as_ref().is_none_or(|b| key(&q) > key(b)) {
            best = Some(q);
        }
    }
    // A known resolution stays a floor: an unknown within-ceiling copy at a HIGHER resolution than
    // the best within-ceiling copy (known, or another unknown that out-scored it) becomes the
    // baseline, so an improvement on it (a known release at or above that resolution) also improves
    // every other copy the swap would prune and never trades its resolution down. An over-ceiling
    // best is left alone: it already baselines the gated corrective-downgrade path.
    if let (Some(b), Some(f)) = (&best, floor) {
        if b.resolution <= ceiling && f.resolution > b.resolution {
            best = Some(f);
        }
    }
    best
}

/// [`ceiling_floor`] of the copies of the title `kind` `tmdb_id` in the torrents `hashes`
/// ([`title_copy`]).
async fn within_ceiling_floor(
    app: &UpgradePass<'_>,
    kind: MediaKind,
    tmdb_id: u64,
    hashes: &[String],
) -> u16 {
    let mut qualities = Vec::with_capacity(hashes.len());
    for h in hashes {
        qualities.push(
            title_copy(app, h, kind, tmdb_id)
                .await
                .and_then(|r| r.quality),
        );
    }
    ceiling_floor(
        app.config.acquisition.prefs.max_resolution.height(),
        qualities,
    )
}

/// The highest resolution among `qualities` that sits within the `MAX_RESOLUTION` `ceiling`, known
/// quality or not (0 when none does or none is recorded): the floor a corrective downgrade must not
/// go below ([`drop_downgrades_below`]).
fn ceiling_floor(ceiling: u16, qualities: impl IntoIterator<Item = Option<QualitySummary>>) -> u16 {
    qualities
        .into_iter()
        .flatten()
        .map(|q| q.resolution)
        .filter(|&resolution| resolution <= ceiling)
        .max()
        .unwrap_or(0)
}

/// Drop the corrective-downgrade candidates below `floor` ([`within_ceiling_floor`]). A group that
/// owns an over-ceiling copy of known quality baselines on it, even when it also owns a
/// within-ceiling copy of unknown quality (e.g. a 1080p file with no source tag, which ranks below
/// any known copy), so every cached within-ceiling candidate reads as a `Downgrade` — a 720p one
/// too. Adopting that would trade the owned within-ceiling resolution down, and the movie swap would
/// prune the 1080p copy with the over-ceiling one. A known resolution stays a floor, so such a
/// candidate is never staged. `Upgrade`s are untouched.
fn drop_downgrades_below(
    ranked: &mut Vec<(release::ReleaseInfo, release::Improvement)>,
    floor: u16,
) {
    ranked.retain(|(c, imp)| {
        *imp != release::Improvement::Downgrade || c.resolution.unwrap_or(0) >= floor
    });
}

/// The torrents holding the copies of the film `tmdb_id` that a movie upgrade REPLACES, of
/// `owned_hashes`. When corrective downgrade is NOT enabled (`ALLOW_RESOLUTION_DOWNGRADE` unset), a
/// copy whose own file's resolution ([`title_copy`]) sits ABOVE the `MAX_RESOLUTION` ceiling is
/// EXCLUDED — removing an over-ceiling copy is a corrective downgrade, which the contract reserves
/// for the gated downgrade path. Without this, the movie path (whose baseline is widened to the
/// BEST copy — an over-ceiling copy being effective-score-penalised — and which replaces EVERY copy)
/// would delete an over-ceiling engine copy (acquired under a previously-higher ceiling, so it
/// still carries a known `quality`) as collateral of a within-ceiling upgrade, silently discarding
/// content. With the flag on, every copy is replaced. Whether a torrent that held a replaced copy
/// is pruned is rule 40's question ([`prunable_after_swap`]).
async fn supersede_hashes(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    owned_hashes: &[String],
) -> Vec<String> {
    if app.config.allow_resolution_downgrade {
        return owned_hashes.to_vec();
    }
    let ceiling = app.config.acquisition.prefs.max_resolution.height();
    let mut prunable = Vec::with_capacity(owned_hashes.len());
    for h in owned_hashes {
        let over_ceiling = title_copy(app, h, MediaKind::Movie, tmdb_id)
            .await
            .and_then(|r| r.quality)
            .is_some_and(|q| q.resolution > ceiling);
        if !over_ceiling {
            prunable.push(h.clone());
        }
    }
    prunable
}

/// Whether `slot`'s current selection points at a copy of this group (of the title `kind`
/// `tmdb_id`, [`title_copy`]; for an episode's slot, the copy at the quality of the file the slot
/// names as the selection repoint ranks it, [`slot_copy`]) that is ABOVE the
/// `MAX_RESOLUTION` ceiling while corrective downgrade is gated OFF (`ALLOW_RESOLUTION_DOWNGRADE`
/// unset). In that state `supersede_hashes` deliberately RETAINS the over-ceiling copy — but the
/// swap tail still repoints the slot unconditionally, so adopting a within-ceiling "upgrade" (rated
/// `Improvement::Upgrade` relative to a *separate* within-ceiling copy in the same group, not a
/// gated `Downgrade`) would silently move the SERVED resolution down. That is a corrective downgrade
/// the contract reserves for the gated path, so callers skip the swap when this returns `true`.
/// Always `false` when the flag is on (the gated downgrade path handles it) or when the slot has no
/// selection / points outside the group / at a within-ceiling copy.
async fn served_slot_is_retained_over_ceiling(
    app: &UpgradePass<'_>,
    slot: &str,
    kind: MediaKind,
    tmdb_id: u64,
    owned_hashes: &[String],
) -> bool {
    if app.config.allow_resolution_downgrade {
        return false;
    }
    let Some(sel) = app.store.get_selection(slot.to_string()).await else {
        return false;
    };
    if !owned_hashes
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&sel.hash))
    {
        return false;
    }
    let ceiling = app.config.acquisition.prefs.max_resolution.height();
    let episode_slot = crate::selection::parse_slot(slot).is_some_and(|key| key.episode.is_some());
    let served = if episode_slot && kind == MediaKind::Series {
        slot_copy(app, &sel.hash, tmdb_id, &sel.file_path).await
    } else {
        title_copy(app, &sel.hash, kind, tmdb_id).await
    };
    served
        .and_then(|r| r.quality)
        .is_some_and(|q| q.resolution > ceiling)
}

/// The IMDB id to scrape the title `kind` `tmdb_id` with: prefer ANY record in `owned_hashes` that
/// carries a non-empty IMDB id for that title (Torrentio is IMDB-keyed; [`held_copy`]) over only
/// the lexicographically-first representative — in a mixed group the representative can be an
/// empty-imdb account-mirror record, which would otherwise permanently exclude an
/// otherwise-upgradeable title. `None` only when NO record has an id for it.
async fn group_imdb_id(
    app: &AppState,
    kind: MediaKind,
    tmdb_id: u64,
    owned_hashes: &[String],
) -> Option<String> {
    for h in owned_hashes {
        if let Some(rec) = held_copy(app, h, kind, tmdb_id).await {
            if !rec.request.imdb_id.is_empty() {
                return Some(rec.request.imdb_id);
            }
        }
    }
    None
}

/// The owned record to use for a show group's scrape/stage metadata: prefer one with a non-empty
/// IMDB id (same reasoning as [`group_imdb_id`] — a mixed group's first record may be an empty-imdb
/// mirror), falling back to the first record so the no-imdb skip below still triggers cleanly.
fn scrape_sample(owned: &[(String, TitleCopy)]) -> Option<TitleCopy> {
    owned
        .iter()
        .find(|(_, r)| !r.request.imdb_id.is_empty())
        .or_else(|| owned.first())
        .map(|(_, r)| r.clone())
}

/// A staged, verified replacement ready to be swapped in. `slot_files` maps each selection slot to
/// the file_path within the staged torrent that should represent it (one entry for a movie, one per
/// episode for a pack).
struct StagedUpgrade {
    hash: String,
    torrent_id: String,
    slot_files: Vec<(String, String)>,
}

/// What a swap prunes once its slot(s) are repointed — settled by [`apply_upgrade`] against the
/// provider listing it fetches just before its final idle check, so a presence-dependent decision
/// (phase a2's pack prune, and which torrents serve a title for rule 40) is made on the same
/// snapshot the prune itself runs against.
enum PrunePlan {
    /// The torrents that held the copies a swap replaces: a film's ([`supersede_hashes`]), phase
    /// (a)'s singleton and an over-ceiling pack correction's pack. Each is pruned unless rule 40
    /// keeps it ([`prunable_after_swap`]).
    Replaced(ReplacedPrune),
    /// Phase (a2): the multi-episode pack, pruned only if [`pack_prunable_after_repoint`] holds when
    /// coverage counts only OTHER records whose torrent is PRESENT ([`PackPrune::resolve`], on the
    /// coverage [`PackSwap::coverage`] reads as the prune is judged), and rule 40 does not keep it
    /// ([`prunable_after_swap`], under the pass's `config`).
    Pack {
        pack: PackSwap,
        config: std::sync::Arc<crate::config::Config>,
    },
}

impl PrunePlan {
    /// Every hash this plan could prune, before the listing settles a pack prune: what the final
    /// read check must cover.
    fn candidates(&self) -> Vec<String> {
        match self {
            PrunePlan::Replaced(r) => r.replaced.clone(),
            PrunePlan::Pack { pack, .. } => vec![pack.hash.clone()],
        }
    }

    /// The hashes to prune, given the provider `listing` fetched for this swap. Called inside
    /// [`apply_upgrade`]'s hold of `AppState::redundant_removal`, so everything it judges on, the
    /// records and, for a pack, its slots and the show's other copies, is read under the lock.
    async fn resolve(&self, app: &AppState, listing: &[crate::rd_client::Torrent]) -> Vec<String> {
        match self {
            PrunePlan::Replaced(r) => {
                prunable_after_swap(
                    app,
                    &r.config,
                    &r.title,
                    &r.replaced,
                    listing,
                    Asked::AtTheSwap,
                )
                .await
            }
            PrunePlan::Pack { pack, config } => {
                let title = (MediaType::Show, pack.tmdb_id);
                let superseded = pack.coverage(app).await.resolve(listing);
                prunable_after_swap(app, config, &title, &superseded, listing, Asked::AtTheSwap)
                    .await
            }
        }
    }
}

/// What phase (a2) knows of a pack a swap may prune ([`PrunePlan::Pack`]). The coverage the
/// decision rests on, each of the pack's episode slots and the show's other copies, is read only
/// when the prune is judged ([`PackSwap::coverage`]), under the lock (ruling 27), so a copy dedup
/// removed while the swap waited for it never counts.
struct PackSwap {
    tmdb_id: u64,
    hash: String,
    provides: Vec<(u32, u32)>,
    repointed: (u32, u32),
    /// Hashes adopted earlier this tick ([`EpisodeTick::adopted`]).
    adopted: Vec<String>,
}

impl PackSwap {
    /// The pack-prune decision ([`PackPrune`]) on the slots and the show's copies as they are now:
    /// each of the pack's episodes with the hash its slot names, and the show's other `Verified`
    /// copies ([`other_owned_coverage`]).
    async fn coverage(&self, app: &AppState) -> PackPrune {
        let mut served_by = std::collections::HashMap::new();
        for &(s, e) in &self.provides {
            if let Some(sel) = app
                .store
                .get_selection(crate::store::episode_slot(self.tmdb_id, s, e))
                .await
            {
                served_by.insert((s, e), sel.hash);
            }
        }
        PackPrune {
            tmdb_id: self.tmdb_id,
            hash: self.hash.clone(),
            provides: self.provides.clone(),
            repointed: self.repointed,
            served_by,
            others: other_owned_coverage(app, self.tmdb_id, &self.hash).await,
            adopted: self.adopted.clone(),
        }
    }
}

/// The torrents that held the copies of one title a swap replaces ([`PrunePlan::Replaced`]).
struct ReplacedPrune {
    /// The title the swap upgrades.
    title: crate::keeping::TitleKey,
    replaced: Vec<String>,
    /// The pass's configuration: the quality prefs copies are compared under, and the removal
    /// delay that keeps a title that left its last list.
    config: std::sync::Arc<crate::config::Config>,
}

/// Rule 40 (ruling 26): of the torrents `replaced` that held the copies of the title `swapped` a
/// swap has just replaced, those to prune. Every swap of the pass decides here, a film's or a
/// show's. A torrent stays, and only the slot moves, while:
///
/// - it is needed (rule 29, [`crate::tasks::needed_torrents`], judged with every replaced torrent
///   left out): it holds a copy of a kept title that no torrent that remains serves as well, or a
///   kept title it has no copy of (such as a show whose files all sit beside it with no episode
///   read, rule 42), or a kept title while its files are unread. A set, or a pack that also holds
///   another show, therefore stays while another kept title needs it;
/// - it is protected ([`crate::keeping::protected`]: by rule 31, added directly with a file DMM
///   could not place, or by ruling 23, a set DMM could not split);
/// - or it was added directly and its files are unread, unless a cached file list of it shows a
///   single feature-length video ([`crate::acquire::count_feature_videos`]), since the scan has not
///   yet said what it holds (rule 50): a list that shows more than one (a set the schema step
///   carried as one film's record), no list cached, or none that can be read (the read of the
///   cache fails, [`crate::store::Store::try_all_infos`], or its row does not decode) keeps it.
///
/// The swapped title itself is left out of the kept titles, so only the other titles a torrent
/// holds can keep it. The swap has already judged the staged copy better than each copy it
/// replaces, under the resolution ceiling, which `needed_torrents` does not read (it ranks
/// resolution first, so a corrective downgrade would keep every copy it replaces); and the staged
/// copy's files are unread until the scan places them, so it serves nothing there yet.
///
/// A torrent serves only as dedup counts it ([`crate::tasks::serving_torrents`]): listed
/// `downloaded` in the swap's `listing`, not hidden by the instant repair, with a cached file list
/// that shows a video; with an empty `listing` none does, while the carve-out still reads the
/// cached lists. The records and the lists are read afresh, so a title listed while the pass
/// ran counts. When the records or the lists cannot be read, nothing is pruned. `asked` says
/// whether a swap asks, or a visit before it stages a candidate; only the log lines differ.
async fn prunable_after_swap(
    app: &AppState,
    config: &crate::config::Config,
    swapped: &crate::keeping::TitleKey,
    replaced: &[String],
    listing: &[crate::rd_client::Torrent],
    asked: Asked,
) -> Vec<String> {
    if replaced.is_empty() {
        return Vec::new();
    }
    let (media_type, tmdb_id) = swapped;
    let nothing_pruned = match asked {
        Asked::AtTheSwap => "pruning nothing",
        Asked::BeforeStaging => "every torrent a swap would replace counts as staying",
    };
    let records = match app.store.try_all_torrents().await {
        Ok(records) => records,
        Err(e) => {
            warn!("upgrade: {media_type:?} tmdb {tmdb_id} the torrent records could not be read ({e}); {nothing_pruned}");
            return Vec::new();
        }
    };
    let lists = match app.store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            warn!("upgrade: {media_type:?} tmdb {tmdb_id} the lists could not be read ({e}); {nothing_pruned}");
            return Vec::new();
        }
    };
    let (listed, leaving) = crate::keeping::listed_and_leaving(&lists);
    let mut kept = crate::keeping::kept_titles(
        &records,
        &listed,
        &leaving,
        now_secs(),
        config.watchlist.removal_delay_secs,
    );
    kept.remove(swapped);
    let hidden = app.repair_manager.hidden_torrent_ids().await;
    // The cached file lists. Where none of a torrent's can be read (the read fails, or its row does
    // not decode), what an unread torrent holds is unknown, and the carve-out below keeps it.
    let infos = match app.store.try_all_infos().await {
        Ok(infos) => infos,
        Err(e) => {
            let kept = match asked {
                Asked::AtTheSwap => "keeping every unread torrent added directly",
                Asked::BeforeStaging => "every unread torrent added directly counts as staying",
            };
            warn!("upgrade: {media_type:?} tmdb {tmdb_id} the cached file lists could not be read ({e}); {kept}");
            std::collections::HashMap::new()
        }
    };
    let serving = crate::tasks::serving_torrents(listing, &hidden, infos.values());
    let without: std::collections::HashSet<String> =
        replaced.iter().map(|h| h.to_ascii_lowercase()).collect();
    let needed = crate::tasks::needed_torrents(
        &records,
        &kept,
        &without,
        &serving,
        &config.acquisition.prefs,
    );
    // Per hash, the most feature-length videos any of its cached file lists shows.
    let mut features: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for info in infos.values() {
        let count = features.entry(info.hash.to_ascii_lowercase()).or_default();
        *count = (*count).max(crate::acquire::count_feature_videos(info));
    }
    let by_hash: std::collections::HashMap<String, &TorrentRecord> = records
        .iter()
        .map(|(h, rec)| (h.to_ascii_lowercase(), rec))
        .collect();
    replaced
        .iter()
        .filter(|h| {
            let lc = h.to_ascii_lowercase();
            let rec = by_hash.get(&lc);
            let why = if needed.contains(&lc) {
                Some("another title it holds needs it")
            } else if rec.is_some_and(|rec| crate::keeping::protected(rec)) {
                Some("added directly with a file DMM could not place, or a set DMM could not split")
            } else if rec.is_some_and(|rec| {
                rec.origin == Origin::AddedDirectly
                    && !rec.files_read()
                    && features.get(&lc) != Some(&1)
            }) {
                Some("added directly, its files unread, and no file list of it showing a single film")
            } else {
                None
            };
            match (why, asked) {
                (Some(why), Asked::AtTheSwap) => debug!(
                    "upgrade: {media_type:?} tmdb {tmdb_id} {h} kept: {why}; only the slot moves"
                ),
                (Some(why), Asked::BeforeStaging) => debug!(
                    "upgrade: {media_type:?} tmdb {tmdb_id} {h} would stay after a swap: {why}"
                ),
                (None, _) => {}
            }
            why.is_none()
        })
        .cloned()
        .collect()
}

/// Who asks [`prunable_after_swap`], which its log lines say: a swap, of the torrents it has just
/// replaced, or a visit before it stages a candidate, of those a swap would replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    AtTheSwap,
    BeforeStaging,
}

/// What a swap replaces the copies of, as dedup compares copies: the film's, or those of these
/// episodes of the show.
#[derive(Debug, Clone, Copy)]
enum Replacing<'a> {
    Film,
    Episodes(&'a [(u32, u32)]),
}

/// Ruling 29, asked before a candidate is staged: the copies dedup would weigh the new copy
/// against once a swap of the title `swapped` had replaced the torrents `replaced`. Of those,
/// the torrents rule 40 keeps ([`prunable_after_swap`], over the pass's listing,
/// [`UpgradePass::listing`]) keep their copies, and each film or episode of `replacing` gets the
/// highest rank dedup gives a kept copy of it: [`crate::selection::served_rank`] of the file
/// `tasks::CopyTable` takes, read from the torrent's record now. A record that does not count, is
/// not settled, or whose files are unread serves nothing in dedup, and gives no rank. Nothing is
/// deleted here, so no lock is taken: the swap asks rule 40 again under
/// `AppState::redundant_removal`.
async fn kept_after_swap(
    app: &UpgradePass<'_>,
    swapped: &crate::keeping::TitleKey,
    replaced: &[String],
    replacing: Replacing<'_>,
) -> KeptAfterSwap {
    let listing = app.listing.get().map(Vec::as_slice).unwrap_or_default();
    let pruned = prunable_after_swap(
        app,
        &app.config,
        swapped,
        replaced,
        listing,
        Asked::BeforeStaging,
    )
    .await;
    let tmdb_id = swapped.1;
    let copies: Vec<Option<(u32, u32)>> = match replacing {
        Replacing::Film => vec![None],
        Replacing::Episodes(episodes) => episodes.iter().copied().map(Some).collect(),
    };
    let mut ranks: Vec<Option<release::QualityRank>> = vec![None; copies.len()];
    for hash in replaced
        .iter()
        .filter(|h| !pruned.iter().any(|p| p.eq_ignore_ascii_case(h)))
    {
        let Some(rec) = app.store.get_torrent(hash.clone()).await else {
            continue;
        };
        if !rec.counts() || rec.status != OwnedStatus::Verified {
            continue;
        }
        let episode_files = crate::tasks::episode_copy_files(&rec, tmdb_id);
        for (copy, rank) in copies.iter().zip(ranks.iter_mut()) {
            let file = match copy {
                None => rec.film_copy(tmdb_id),
                Some(episode) => episode_files.get(episode).copied(),
            };
            if let Some(file) = file {
                let kept = crate::selection::served_rank(file.quality.as_ref(), &file.path);
                *rank = (*rank).max(Some(kept));
            }
        }
    }
    KeptAfterSwap { ranks }
}

/// What [`kept_after_swap`] found: for each film or episode the swap replaces, the highest rank of
/// a copy of it that stays after the swap, `None` when none does.
struct KeptAfterSwap {
    ranks: Vec<Option<release::QualityRank>>,
}

impl KeptAfterSwap {
    /// Whether `cand`, a release of the title `tmdb_id`, is worth staging. It is not when every
    /// film or episode the swap replaces keeps a copy at least as high as the rank dedup will give
    /// the new one (its release's quality, as staging records it, capped by the file the search
    /// result names): then none of the new copies is needed (rule 29), dedup removes them, and the
    /// next visit would stage the release again. That is logged at debug.
    fn worth_staging(
        &self,
        tmdb_id: u64,
        cand: &release::ReleaseInfo,
        prefs: &crate::config::QualityPrefs,
    ) -> bool {
        let quality = QualitySummary::of(cand, prefs);
        let rank = match &cand.file_name {
            Some(name) => crate::selection::served_rank(Some(&quality), name),
            None => release::quality_rank(Some(&quality)),
        };
        let undone = !self.ranks.is_empty()
            && self
                .ranks
                .iter()
                .all(|kept| kept.is_some_and(|kept| kept >= rank));
        if undone {
            debug!(
                "upgrade: tmdb {tmdb_id} {} not staged: a torrent the swap would replace stays (rule 40) with a copy dedup ranks at least as high, so dedup would remove the new one",
                cand.info_hash
            );
        }
        !undone
    }
}

/// The inputs of one phase-(a2) pack-prune decision ([`PrunePlan::Pack`]).
struct PackPrune {
    tmdb_id: u64,
    hash: String,
    provides: Vec<(u32, u32)>,
    repointed: (u32, u32),
    /// Each of the pack's episodes → the hash its selection slot points at, read as the prune is
    /// judged ([`PackSwap::coverage`]).
    served_by: std::collections::HashMap<(u32, u32), String>,
    /// `(hash, provides)` of the show's OTHER `Verified` owned records, read as the prune is
    /// judged ([`other_owned_coverage`]).
    others: Vec<(String, Vec<(u32, u32)>)>,
    /// Hashes adopted earlier this tick ([`EpisodeTick::adopted`]): present even while the provider
    /// listing lags their add.
    adopted: Vec<String>,
}

impl PackPrune {
    /// The pack, when it is prunable once coverage counts only PRESENT other records — in the
    /// provider `listing`, or adopted earlier this tick. A `Verified`-but-absent record (its torrent
    /// lapsed off the provider) still names its slot, but the VFS then falls back to whichever present
    /// torrent holds the episode — typically this pack — so counting it as coverage would delete the
    /// only present copy of that episode. For a show no user's list wants nothing would bring it
    /// back (no file left to read, so on-read repair has nothing to repair); for a wanted one,
    /// `monitor_episodes` (which counts coverage per episode) would re-acquire it needlessly.
    /// Whether it then goes is rule 40's question ([`PrunePlan::resolve`]).
    fn resolve(&self, listing: &[crate::rd_client::Torrent]) -> Vec<String> {
        let present: std::collections::HashSet<String> = listing
            .iter()
            .map(|t| t.hash.to_ascii_lowercase())
            .chain(self.adopted.iter().map(|h| h.to_ascii_lowercase()))
            .collect();
        let covered: Vec<(u32, u32)> = self
            .others
            .iter()
            .filter(|(h, _)| present.contains(&h.to_ascii_lowercase()))
            .flat_map(|(_, p)| p.iter().copied())
            .collect();
        let (s, e) = self.repointed;
        if pack_prunable_after_repoint(
            &self.hash,
            &self.provides,
            self.repointed,
            &self.served_by,
            &covered,
        ) {
            debug!(
                "upgrade: tmdb {} pack {} fully superseded by s{}e{}'s repoint; pruning it",
                self.tmdb_id, self.hash, s, e
            );
            vec![self.hash.clone()]
        } else {
            debug!(
                "upgrade: tmdb {} pack {} kept after s{}e{}'s repoint (still serves an episode, or is the only present holder of one)",
                self.tmdb_id, self.hash, s, e
            );
            Vec::new()
        }
    }
}

/// Shared swap/prune tail used by the movie, per-episode, and pack-correction callers. Fetches the
/// provider listing ONCE (before the final read check, so there is no network round-trip between
/// that check and the destructive prune), checks that a copy the swap replaces is still in the
/// account and that no copy the swap changes is being read, repoints every slot to the staged
/// release, then prunes what `prune` resolves to against that listing. Non-destructive rollback: a
/// mid-stage read of a changed copy (`Deferred`), or the replaced copies leaving the account
/// (`Gone`), fully deletes the staged torrent + drops its records and leaves the current
/// release intact. It adds nothing, so it never finds the provider busy ([`SwapSkip`]).
async fn apply_upgrade(
    app: &AppState,
    staged: StagedUpgrade,
    prune: PrunePlan,
    idle_window: Duration,
) -> Result<(), SwapSkip> {
    // Fetch the provider listing for the prune ONCE, and BEFORE the idle re-check below, so there is
    // NO network round-trip between the idle confirmation and the destructive prune — a read
    // starting in that window could otherwise have the old torrent deleted out from under it.
    // Distinguish a FETCH FAILURE from a genuinely-empty account: `unwrap_or_default()` would make a
    // failed `get_torrents` look empty, so `prune_owned_hash_in` (which treats "hash absent from the
    // listing" as "already gone → drop the record") would drop the old hashes' records while leaving
    // the still-present torrents orphaned → re-adopted as duplicates. On an `Err`, roll back the
    // staged candidate and defer.
    let listing = match app.provider.get_torrents().await {
        Ok(l) => l,
        Err(_) => {
            roll_back_recorded(app, &staged).await;
            return Err(SwapSkip::Deferred(
                "provider listing unavailable; deferring".into(),
            ));
        }
    };
    // The copies this swap replaces (what it prunes, and what its slots serve now) must still be in
    // the account. The pass decided which copies are present from its own listing, taken before it
    // reached this title, and staging takes many seconds more. A copy the user deleted meanwhile
    // reads as "already gone" to the prune, which would drop its record and keep the staged release:
    // a title (or episode) the user just removed would come back. When none of them is listed any
    // more, roll the staged candidate back and move on (`Gone`: nothing is left to upgrade).
    let mut replaced = prune.candidates();
    for (slot, _) in &staged.slot_files {
        if let Some(sel) = app.store.get_selection(slot.clone()).await {
            replaced.push(sel.hash);
        }
    }
    replaced.retain(|h| !h.eq_ignore_ascii_case(&staged.hash));
    if !replaced.is_empty() && !any_listed(&replaced, &listing) {
        roll_back_recorded(app, &staged).await;
        return Err(SwapSkip::Gone(format!(
            "the copy {} replaces left the provider account; rolled it back",
            staged.hash
        )));
    }
    // Ruling 27: a swap's prune and dedup never judge at the same time. The lock is held from here,
    // before the read re-check and before the prune reads what it judges on (the records in
    // `prunable_after_swap`, and for a pack its slots and the show's copies in
    // `PackSwap::coverage`), to the prune's last delete, so the prune judges with what dedup
    // deleted gone, and dedup reads the records after these deletes.
    // Taken here, after the listing, so that waiting for dedup comes before the read re-check,
    // which stays the last thing before the slot writes and the prune. Taken after the run gate
    // (held for the whole pass), and held across store reads and writes, in-memory checks and the
    // provider's deletes only.
    let _judging = app.redundant_removal.lock().await;
    // Re-check IMMEDIATELY before the destructive swap+prune. Staging above can take many seconds
    // (add + select + cached-poll + 4 MB probe), during which a player may have started reading a
    // copy this swap changes: one it prunes, or one a repointed slot stops showing. If so, fully
    // roll back the freshly-staged candidate (delete it + drop its records — non-destructive: the
    // current release is untouched) and retry later, so the swap never interrupts a stream. A read
    // of anything else doesn't count.
    let mut changed = copies_behind_slots(app, &staged.slot_files).await;
    changed.extend(prune.candidates().iter().map(|h| h.to_ascii_lowercase()));
    changed.retain(|h| !h.eq_ignore_ascii_case(&staged.hash));
    if being_read(app, &changed, idle_window).await {
        // Nothing retries a failed rollback delete ([`roll_back_recorded`]): the staged copy is
        // left owned with no slot. `selection::repoint_to_better_copies` may later move the slot
        // onto it (it is a better copy), which then leaves the old copy in place with no slot, for
        // an enabled `DEDUP_REMOVE_DUPLICATES` to remove.
        roll_back_recorded(app, &staged).await;
        return Err(SwapSkip::Deferred(
            "a copy this swap changes started being read during staging; deferring".into(),
        ));
    }
    // Repoint every slot. If ANY selection write fails, do NOT prune (pruning behind a stale
    // selection would leave a slot resolving to a hash we're about to delete) — defer the prune.
    // Unlike the two defers above this one does NOT roll back: the staged copy stays owned (some
    // slots may already point at it) and the old copy stays in place. Only
    // `selection::repoint_to_better_copies` (for the slots) or an enabled `DEDUP_REMOVE_DUPLICATES`
    // tidies the pair up afterwards.
    //
    // First make sure the staged copy's record still stands as `record_staged` wrote it
    // ([`staged_copy_stands`]): a concurrent removal of it (dedup, once the fresh-title skip has
    // passed) during the listing fetch and the read re-check above would otherwise have every slot
    // repointed at a hash nobody owns, which nothing repoints back. Defer with the slots untouched.
    // `prune_behind_staged` checks again for a change that lands between the slot writes and the
    // prune.
    if !staged_copy_stands(app, &staged.hash).await {
        return Err(SwapSkip::Deferred(format!(
            "the record of staged {} no longer stands as it was staged; not repointing or pruning",
            staged.hash
        )));
    }
    for (slot, file_path) in &staged.slot_files {
        if let Err(e) = app
            .store
            .put_selection(
                slot.clone(),
                crate::store::SelectionEntry {
                    hash: staged.hash.clone(),
                    file_path: file_path.clone(),
                },
            )
            .await
        {
            return Err(SwapSkip::Deferred(format!(
                "selection write failed; deferring prune: {e}"
            )));
        }
    }
    // What a swap prunes is a copy the pass's own listing showed, never one adopted this visit, so
    // the listing alone locates its torrents.
    let pruned = prune.resolve(app, &listing).await;
    if !prune_behind_staged(app, &staged.hash, &pruned, &listing, &[]).await {
        return Err(SwapSkip::Deferred(format!(
            "the record of staged {} no longer stands as it was staged; not pruning what it supersedes",
            staged.hash
        )));
    }
    Ok(())
}

/// Roll back a staged candidate that [`record_staged`] already recorded: delete its torrent by the
/// KNOWN id the add returned (not from a listing snapshot, which may not show the add yet) and,
/// only once that delete succeeded, forget it ([`forget_deleted_copy`]). On a failed delete the
/// records are KEPT, so the torrent stays tracked rather than being re-adopted by
/// `record_mirror_owned` as a DUPLICATE (the `execute_remove`/`prune_owned_hash_in`
/// keep-on-failure discipline).
async fn roll_back_recorded(app: &AppState, staged: &StagedUpgrade) {
    if app
        .provider
        .delete_torrent(&staged.torrent_id)
        .await
        .is_ok()
    {
        forget_deleted_copy(app, &staged.hash).await;
    }
}

/// Drop what the store holds for a copy whose torrent is gone, and mark its hash removed (ruling 9),
/// in one transaction (`Store::mark_removed_and_forget`): its record and any selection slot still
/// naming it go, so a write failure never leaves a slot behind for a forgotten record, and the mark
/// keeps a listing that still shows the torrent for a moment from having it placed afresh or taken
/// up by the account mirror as added directly. A slot naming a deleted torrent is stale anyway (the
/// VFS falls back past it).
async fn forget_deleted_copy(app: &AppState, hash: &str) {
    if let Err(e) = app
        .store
        .mark_removed_and_forget(hash.to_string(), now_secs())
        .await
    {
        warn!("upgrade: dropping the records of deleted {hash} failed: {e}");
    }
}

/// Whether the provider `listing` holds a torrent of any of `hashes`.
fn any_listed(hashes: &[String], listing: &[crate::rd_client::Torrent]) -> bool {
    listing
        .iter()
        .any(|t| hashes.iter().any(|h| h.eq_ignore_ascii_case(&t.hash)))
}

/// Prune the `superseded` copies (against the swap's `listing`) that the staged copy `staged_hash`
/// replaces, but only while that staged copy's record still stands ([`staged_copy_stands`]); never
/// the staged copy itself. A concurrent removal of it (dedup's fresh-title skip is bounded only by
/// `UPGRADE_IDLE_SECS`, which a slow swap can outlast) would otherwise leave the title with neither
/// copy. Returns `false`, with nothing pruned, when the staged record does not stand; the caller
/// then defers.
///
/// `adopted` holds `(hash, torrent id)` of copies adopted earlier in the same show visit
/// ([`ShowEpisodePass::adopted`]): one the listing doesn't show yet is deleted by that id
/// ([`prune_owned_hash_in`]).
async fn prune_behind_staged(
    app: &AppState,
    staged_hash: &str,
    superseded: &[String],
    listing: &[crate::rd_client::Torrent],
    adopted: &[(String, String)],
) -> bool {
    if !staged_copy_stands(app, staged_hash).await {
        return false;
    }
    for old in superseded {
        if !old.eq_ignore_ascii_case(staged_hash) {
            let added_id = adopted
                .iter()
                .find(|(h, _)| h.eq_ignore_ascii_case(old))
                .map(|(_, id)| id.as_str());
            prune_owned_hash_in(app, old, listing, added_id).await;
        }
    }
    true
}

/// Whether the record of the staged copy `hash` stands as [`record_staged`] wrote it, so that the
/// copies it replaces may be pruned: DMM fetched it, it is `Verified`, it counts, and it holds the
/// title its `fetched_for` names, the title it was staged for. A record removed meanwhile, one
/// that is `Pending` again or only shown, and one the scan placed without that title serve the
/// title no checked copy in place of the old one. A record the scan placed as a set that holds the
/// title still stands.
async fn staged_copy_stands(app: &AppState, hash: &str) -> bool {
    app.store
        .get_torrent(hash.to_string())
        .await
        .is_some_and(|rec| {
            rec.origin == Origin::Fetched
                && rec.status == OwnedStatus::Verified
                && rec.counts()
                && rec
                    .fetched_for
                    .is_some_and(|f| rec.holds(f.kind, f.tmdb_id))
        })
}

/// Whether a candidate's addon-reported file is a container the probe can never read (a known file
/// name that isn't MKV/MP4, e.g. `.avi`). Upgrade staging adopts only a probe `Pass`, so such a
/// candidate could only ever be staged and rejected — skip it before the add + cached-poll + probe.
/// A candidate with NO reported file name is kept: its container is unknown until staged.
fn known_unverifiable(r: &release::ReleaseInfo) -> bool {
    r.file_name.is_some() && !r.container.is_verifiable()
}

/// The prefs upgrade candidates are ORDERED by: the configured prefs with `AUDIO_LANGUAGE=original`
/// resolved against the title's TMDB original + spoken languages (`req`), exactly as acquisition
/// ranks them. On the raw prefs `score()` has no per-title language to penalise, so a release tagged
/// with the wrong language (`Rus`, 🇷🇺) would be staged before a correctly-tagged one — and, if its
/// audio tracks are untagged, pass the probe. Every stored `QualitySummary` stays on the raw prefs,
/// so a stored and a fresh score always compare like-for-like (no flip-flop); [`rank_changes`] uses
/// these prefs to order candidates and as a SECOND, strictly stronger improvement test (a penalty
/// only lowers the candidate's score). `score()`'s hard filters don't depend on audio, so these prefs
/// filter exactly what the raw ones do.
fn ordering_prefs(
    app: &UpgradePass<'_>,
    req: &crate::store::AcquireRequest,
) -> crate::config::QualityPrefs {
    app.config.acquisition.prefs.with_resolved_audio(
        req.original_language.as_deref(),
        req.spoken_languages.as_deref().unwrap_or_default(),
    )
}

/// The releases a person corrected away from the title `media` `tmdb_id`, by lowercased hash (rule
/// 20 of the re-match design), with every release whose corrections row does not decode. A read
/// that fails as a whole defers, so nothing is staged until the table can be read.
async fn corrected_away_from(
    app: &UpgradePass<'_>,
    media: MediaKind,
    tmdb_id: u64,
) -> Result<std::collections::HashMap<String, crate::corrections::Away>, UpgradeSkip> {
    app.store
        .corrected_away_from(media, tmdb_id)
        .await
        .map_err(|e| {
            warn!(
                "upgrade: tmdb {tmdb_id} — the corrections table could not be read ({e}); no title is searched for until it can be"
            );
            UpgradeSkip::Deferred("the corrections could not be read".into())
        })
}

/// Whether `away` refuses a pack of `season`: a season's request is a request for each of its
/// episodes, so a release moved away from any of them is refused (rule 20 of the re-match design).
fn refuses_season(away: &crate::corrections::Away, season: u32) -> bool {
    match away {
        crate::corrections::Away::Whole => true,
        crate::corrections::Away::Episodes(episodes) => episodes.iter().any(|(s, _)| *s == season),
    }
}

/// Rank all CACHED target-improvement candidates best-first, skipping owned and blacklisted
/// hashes, releases a person corrected away from the title or the episode `req` names (rule 20 of
/// the re-match design), for a film a release of several films (a set, rule 33: its search result
/// shows one, [`release::search_result_shows_a_set`], or its file list showed one,
/// `AcquisitionEngine::is_known_set`), candidates whose reported file is a known-unverifiable
/// container ([`known_unverifiable`]) and anything failing `score()`'s hard filters (ceiling / cam /
/// dead-seeder). Improvement is judged
/// on the raw prefs AND, again, with the candidate scored under the title's [`ordering_prefs`]
/// (`req`) — so a release acquisition would rank below the owned copy (a wrong-language penalty) is
/// never a candidate; against an unknown-quality (or uncached) owned copy, whose comparison ignores
/// scores, and for a corrective downgrade, whose ceiling penalty swamps the language one, a release
/// carrying that penalty ([`release::wrong_audio_language`]) is dropped outright. The improving
/// candidates are then ordered as acquisition ranks them under those prefs
/// ([`release::rank_key`]: resolution and the language penalty, then a tagged source before an
/// untagged one, then the score), so a wrong-language release is tried after a correctly-tagged one,
/// and an untagged-source release (recorded as unknown quality, so replaced again on the next pass)
/// after a tagged one at its resolution. The caller stages them in order until one is adopted (in-tick
/// fall-through), so a top candidate that fails a candidate-specific gate no longer ends the tick.
/// The list is direction-homogeneous (all `Upgrade` or all `Downgrade`) because
/// `is_target_improvement` only rates a lower-resolution candidate as improving when the owned copy
/// is over the ceiling.
async fn rank_changes(
    app: &UpgradePass<'_>,
    media: MediaKind,
    tmdb_id: u64,
    raws: &[release::RawCandidate],
    baseline: &QualitySummary,
    owned_hashes: &[String],
    req: &crate::store::AcquireRequest,
) -> Result<Vec<(release::ReleaseInfo, release::Improvement)>, UpgradeSkip> {
    let prefs = &app.config.acquisition.prefs;
    let order = ordering_prefs(app, req);
    // The improvement verdict ignores scores for an uncached or unknown-quality owned copy.
    let score_blind =
        !baseline.cached || release::is_unknown_quality(baseline, prefs.max_resolution.height());
    // Fetch the per-title blacklist ONCE and test membership in memory, rather than one awaited redb
    // read per candidate (Torrentio commonly returns dozens of streams per title) — mirrors `acquire`.
    let blacklist = app.store.blacklisted_hashes_for(media, tmdb_id).await;
    // Beside the blacklist, the releases a person corrected away from this title, or from the
    // episode `req` names (rule 20 of the re-match design).
    let corrected_away = corrected_away_from(app, media, tmdb_id).await?;
    let wanted: Vec<(u32, u32)> = match (req.season, req.episode) {
        (Some(s), Some(e)) => vec![(s, e)],
        _ => Vec::new(),
    };
    let mut scored: Vec<(release::RankKey, release::ReleaseInfo, release::Improvement)> =
        Vec::new();
    for raw in raws {
        let r = release::parse(raw);
        if owned_hashes
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&r.info_hash))
        {
            continue;
        }
        let hash = r.info_hash.to_ascii_lowercase();
        if blacklist.contains(&hash) {
            continue;
        }
        if corrected_away
            .get(&hash)
            .is_some_and(|away| away.refuses(&wanted))
        {
            continue;
        }
        // Rule 33: a film is never upgraded to a release of several films, whose search result
        // shows one (rule 35) or whose file list did when it was last added (`is_known_set`).
        if media == MediaKind::Movie
            && (release::search_result_shows_a_set(raw) || app.engine.is_known_set(&r.info_hash))
        {
            continue;
        }
        if known_unverifiable(&r) {
            continue;
        }
        if release::score(&r, prefs).is_none() {
            continue;
        }
        // Nor any other hash that has a record: one of this title's copies that has left the
        // account (the caller passes only the present ones as `owned_hashes`), which must not be
        // added back, or a torrent recorded under another title, or only shown, whose record
        // staging would overwrite.
        if app.store.get_torrent(r.info_hash.clone()).await.is_some() {
            continue;
        }
        let q = QualitySummary::of(&r, prefs);
        let imp = release::is_target_improvement(baseline, &q, prefs);
        if imp == release::Improvement::None {
            continue;
        }
        let order_score = release::score(&r, &order).unwrap_or(q.score);
        // It must ALSO still improve on the owned copy when scored the way acquisition ranks it
        // (the title's resolved audio): a release tagged only with other languages (`Rus`/🇷🇺 on an
        // English-original title) can be a raw-prefs category jump that acquisition, after its
        // wrong-language penalty, ranks BELOW the copy we own — and untagged audio tracks would let
        // it pass the probe. The penalty only ever LOWERS the candidate's score, so this is strictly
        // stronger than the raw test (the direction can't change): every swap still raises the raw
        // score that stored summaries carry, so there is still no flip-flop.
        let as_ranked = QualitySummary {
            score: order_score,
            ..q.clone()
        };
        if release::is_target_improvement(baseline, &as_ranked, prefs) == release::Improvement::None
        {
            continue;
        }
        // …but against an owned copy of UNKNOWN quality (or an uncached one) `is_target_improvement`
        // ignores scores — any known cached candidate improves it — so the test above can't see the
        // penalty. Nor can it for a corrective downgrade: the ceiling penalty on the over-ceiling
        // owned copy (`effective_score`) dwarfs the language penalty. Drop a wrong-language release
        // explicitly in both cases: it never replaces the user's copy, which may well be in the
        // right language.
        if (score_blind || imp == release::Improvement::Downgrade)
            && release::wrong_audio_language(&r, &order)
        {
            continue;
        }
        // Ordered as acquisition ranks (`release::rank_key`): within one resolution a tagged source
        // comes before an untagged one, whatever their scores. An untagged release is recorded at
        // source tier 0, unknown quality, which the next pass replaces with any tagged release at
        // its resolution, so adopting it first (as a corrective `Downgrade` may, where an untagged
        // HEVC encode out-scores a WEB one) would only download the title twice.
        let key = release::rank_key(&r, &order).unwrap_or((i64::MIN, false, order_score));
        scored.push((key, r, imp));
    }
    // Best first (stable for ties).
    scored.sort_by_key(|(key, ..)| std::cmp::Reverse(*key));
    // Dedup by info_hash: Torrentio can return the same infohash under multiple stream entries
    // (different source/title strings, sometimes scored differently). Without this, a duplicate
    // whose first entry fails and is blacklisted would still be tried again from its second entry —
    // re-adding, re-probing and re-blacklisting the SAME torrent (stage_and_verify does NOT re-check
    // the blacklist). Keep the best-scored entry (the first after the reverse-score sort).
    let mut seen = std::collections::HashSet::new();
    Ok(scored
        .into_iter()
        .filter(|(_, r, _)| seen.insert(r.info_hash.to_ascii_lowercase()))
        .map(|(_, r, imp)| (r, imp))
        .collect())
}

/// Gate a corrective downgrade on the opt-in flag. An `Upgrade` always proceeds. A `Downgrade` with
/// the flag OFF is logged (preview, including the current/old hash being downgraded) and rejected;
/// with the flag ON it proceeds.
fn downgrade_allowed_or_log(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    imp: release::Improvement,
    old_hash: &str,
    current: &QualitySummary,
    cand: &release::ReleaseInfo,
) -> bool {
    match imp {
        release::Improvement::Upgrade => true,
        release::Improvement::Downgrade if app.config.allow_resolution_downgrade => true,
        release::Improvement::Downgrade => {
            info!(
                "upgrade: tmdb {} would downgrade {}({}p) -> {}({}p) [turn on Replace copies above the highest resolution on the Settings page to enable]",
                tmdb_id,
                old_hash,
                current.resolution,
                cand.info_hash,
                cand.resolution.unwrap_or(0)
            );
            false
        }
        release::Improvement::None => false,
    }
}

/// Stage + (idle-gated) swap a single movie title. Returns Err(reason) on a non-fatal skip.
async fn try_upgrade_movie(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    owned_hashes: &[String],
    owned_rec: &TitleCopy,
    idle_window: Duration,
) -> Result<(), UpgradeSkip> {
    // The film's copies (rules 5 and 39): the torrents among `owned_hashes` (those still in the
    // provider account, which the pass passes) that hold a copy of it, each read as the film's own
    // file ([`film_copy_of`]), whatever else the torrent holds. A torrent that holds the film only
    // beside another of its files is no copy of it, so it is neither weighed nor replaced.
    let mut group_owned: Vec<(String, TitleCopy)> = Vec::new();
    for h in owned_hashes {
        if let Some(r) = title_copy(app, h, MediaKind::Movie, tmdb_id).await {
            group_owned.push((h.clone(), r));
        }
    }
    let film_copies: Vec<String> = group_owned.iter().map(|(h, _)| h.clone()).collect();
    // 1. Baseline = the BEST quality across the film's copies — NOT an arbitrary one.
    //    The swap below replaces every copy it supersedes (all of them, bar an over-ceiling copy
    //    while corrective downgrade is off — `supersede_hashes`), so if a title has multiple copies,
    //    comparing against only the representative (lexicographically-first) copy could "upgrade"
    //    past the worse copy yet DELETE a better one — e.g. own {WEB 1080p, REMUX 1080p}, baseline off
    //    WEB, adopt a BluRay 1080p, prune the REMUX → a downgrade + loss. Known quality beats unknown
    //    (`best_owned_quality`): an unknown-quality copy (no recorded quality, or an untagged axis) is
    //    the LOWEST quality, so it never sets the bar while a known copy exists, and a title owned only
    //    as unknown copies is upgraded by any known cached within-ceiling candidate that passes the
    //    probe. An over-ceiling copy is never unknown (the tick-start backfill re-derives a missing
    //    quality from its file name first): it is deliberately baselined via the ceiling-penalised
    //    `effective_score` (see the corrective-downgrade path). Checked BEFORE the scrape so a title
    //    with no copy left doesn't waste a scrape. (`owned_rec` is still used below for the
    //    request's imdb_id/metadata — only the quality BASELINE is widened here.)
    let Some(current) = best_owned_quality(app, MediaKind::Movie, tmdb_id, &film_copies).await
    else {
        return Err(UpgradeSkip::NoChange("no owned copy left".into()));
    };
    // A `Pending` copy is `observe`'s: it is still downloading or unchecked, and `observe` repoints
    // the film's slot to it once it settles. A swap now would prune it mid-download (an uncached
    // copy's quality makes any cached release read as an improvement). Reconsider the title once it
    // has settled.
    if group_owned
        .iter()
        .any(|(_, r)| r.status == OwnedStatus::Pending)
    {
        return Err(UpgradeSkip::Deferred(
            "a copy of the film is still Pending; deferring".into(),
        ));
    }
    // Corrective-downgrade guard: if the baseline is a WITHIN-ceiling copy (so any adopted candidate
    // is rated `Improvement::Upgrade`, bypassing the downgrade gate) yet the SERVED slot points at a
    // separate over-ceiling copy we are deliberately RETAINING (ALLOW_RESOLUTION_DOWNGRADE off), then
    // adopting that "upgrade" would repoint the served slot DOWN in resolution — a corrective
    // downgrade the contract reserves for the gated path. Skip (preview only). The `current` <=
    // ceiling condition is what distinguishes this from the genuine sole-over-ceiling-copy downgrade
    // case (baseline over-ceiling → candidates rated `Downgrade` → handled by `downgrade_allowed_or_log`).
    // Checked before the scrape so it costs no network call.
    let ceiling = app.config.acquisition.prefs.max_resolution.height();
    if current.resolution <= ceiling
        && served_slot_is_retained_over_ceiling(
            app,
            &movie_slot(tmdb_id),
            MediaKind::Movie,
            tmdb_id,
            &film_copies,
        )
        .await
    {
        debug!(
            "upgrade: tmdb {} served movie copy is over-ceiling and retained; not repointing (corrective downgrade gated off)",
            tmdb_id
        );
        return Err(UpgradeSkip::NoChange(
            "served copy is over-ceiling and retained (corrective downgrade gated off)".into(),
        ));
    }
    // Torrentio is IMDB-keyed: a record whose IMDB id never resolved (stored empty) can't be
    // scraped, so skip before the network call rather than issuing a fruitless empty-key request
    // every budgeted tick (mirrors `build_acquire_request`'s skip on the acquisition path). Resolve
    // the id from ANY owned copy in the group, not just the representative — a mixed group whose
    // representative is an empty-imdb mirror must still be upgradeable via an engine copy's id.
    let Some(imdb_id) = group_imdb_id(app, MediaKind::Movie, tmdb_id, owned_hashes).await else {
        return Err(UpgradeSkip::NoChange(
            "no imdb id in any owned copy; cannot scrape for upgrade".into(),
        ));
    };
    // Scrape/stage with the representative's metadata but the group-resolved IMDB id, so the staged
    // record carries a usable id even when the representative didn't.
    let req = crate::store::AcquireRequest {
        imdb_id: imdb_id.clone(),
        ..owned_rec.request.clone()
    };
    // 2. Scrape fresh candidates for this title, then rank the cached target-improvements not
    //    already owned/blacklisted (best-score-first). A scrape failure is transient → Deferred
    //    (retry next tick).
    let raws = app
        .scraper
        .find(&req.imdb_id, MediaKind::Movie, None, None)
        .await
        .map_err(|e| UpgradeSkip::Deferred(format!("scrape failed: {e}")))?;
    let mut ranked = rank_changes(
        app,
        MediaKind::Movie,
        tmdb_id,
        &raws,
        &current,
        owned_hashes,
        &req,
    )
    .await?;
    drop_downgrades_below(
        &mut ranked,
        within_ceiling_floor(app, MediaKind::Movie, tmdb_id, &film_copies).await,
    );
    if ranked.is_empty() {
        return Err(UpgradeSkip::NoChange("no meaningful upgrade".into()));
    }
    // The movie baseline spans every copy of the film in the account (the swap replaces the
    // superseded copies, `supersede_hashes`), so the first hash is a stable stand-in for the
    // downgrade preview log.
    let old_hash = film_copies.first().map(String::as_str).unwrap_or("");
    // Replace the superseded copies — but NOT an over-ceiling copy unless corrective downgrade is
    // enabled (`supersede_hashes`), so a within-ceiling upgrade never deletes an over-ceiling copy
    // as collateral. A torrent that held a replaced copy is pruned only when rule 40 lets it go
    // ([`prunable_after_swap`]); otherwise only the slot moves.
    let supersede = supersede_hashes(app, tmdb_id, &film_copies).await;
    // Ruling 29: no candidate is staged that dedup would remove again once rule 40 has kept a
    // torrent the swap replaces.
    let kept = kept_after_swap(
        app,
        &(MediaType::Movie, tmdb_id),
        &supersede,
        Replacing::Film,
    )
    .await;
    // The swap prunes the superseded copies and repoints the film's slot, so a read of any copy
    // holds it back (conservative: an over-ceiling copy `supersede_hashes` keeps counts too).
    let copies = copies_serving(app, MediaKind::Movie, tmdb_id, None).await;
    // Try ranked candidates best-first until one is adopted (in-tick fall-through), mirroring the
    // pack-correction/consolidation loops.
    for (cand, imp) in ranked {
        // Gated-off downgrade: the list is direction-homogeneous, so every remaining candidate is a
        // gated downgrade too — break (one preview log) rather than logging a preview per candidate.
        if !downgrade_allowed_or_log(app, tmdb_id, imp, old_hash, &current, &cand) {
            break;
        }
        if !kept.worth_staging(tmdb_id, &cand, &app.config.acquisition.prefs) {
            continue;
        }
        // Read re-check before staging each candidate (mirrors correct_over_ceiling_packs).
        if being_read(app, &copies, idle_window).await {
            return Err(UpgradeSkip::Deferred(
                "a copy of the film is being read; deferring upgrade".into(),
            ));
        }
        match stage_and_verify(app, tmdb_id, &req, &cand).await {
            Ok(staged) => {
                apply_upgrade(
                    app,
                    StagedUpgrade {
                        hash: staged.0.clone(),
                        torrent_id: staged.1,
                        slot_files: vec![(movie_slot(tmdb_id), staged.2)],
                    },
                    PrunePlan::Replaced(ReplacedPrune {
                        title: (MediaType::Movie, tmdb_id),
                        replaced: supersede.clone(),
                        config: app.config.clone(),
                    }),
                    idle_window,
                )
                .await?;
                info!("upgrade: tmdb {} swapped to {}", tmdb_id, staged.0);
                return Ok(());
            }
            // Candidate-specific reject (already blacklisted where warranted) → try the next best.
            Err(UpgradeSkip::NoChange(_)) => continue,
            // Transient provider/probe glitch → stop; retry the whole title next tick. A busy
            // provider ends the pass.
            Err(skip @ (UpgradeSkip::Deferred(_) | UpgradeSkip::Busy(_))) => return Err(skip),
        }
    }
    Err(UpgradeSkip::NoChange(
        "no acceptable upgrade candidate".into(),
    ))
}

/// Real-Debrid reports a freshly-added torrent as `waiting_files_selection` (its file list is
/// already populated) until `select_files` is called, and only flips a *cached* torrent to
/// `downloaded` a moment after the selection registers. So an upgrade stage must select FIRST, then
/// poll for the cached verdict — gating on `status == "downloaded"` before selection would reject
/// every candidate on RD (this is exactly how the `observe` path is ordered). Returns the latest
/// `TorrentInfo` seen so the caller can inspect `status`/`files` against the post-selection state.
async fn await_downloaded(
    provider: &dyn crate::provider::DebridProvider,
    id: &str,
) -> Option<crate::rd_client::TorrentInfo> {
    const ATTEMPTS: u32 = 10;
    const SETTLE: Duration = Duration::from_secs(1);
    let mut last = None;
    for i in 0..ATTEMPTS {
        if i > 0 {
            tokio::time::sleep(SETTLE).await;
        }
        if let Ok(info) = provider.get_torrent_info(id).await {
            let done = info.status == "downloaded";
            last = Some(info);
            if done {
                break;
            }
        }
    }
    last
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
/// Verified and `Fetched`, and return (hash, torrent_id, selected_file_path). On any
/// failure the candidate is cleaned up and the current release is left untouched (non-destructive).
async fn stage_and_verify(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    base_req: &crate::store::AcquireRequest,
    cand: &release::ReleaseInfo,
) -> Result<(String, String, String), UpgradeSkip> {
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
    } = stage_and_await_cached(
        app,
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
        },
        &selected_path,
        MediaKind::Movie,
        tmdb_id,
        (None, None),
        base_req,
    )
    .await
    .map_err(StagedReject::into_skip)?;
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
            quality: Some(QualitySummary::of(cand, &app.config.acquisition.prefs)),
        },
    )
    .await
    .map_err(UpgradeSkip::Deferred)?;
    Ok((hash, torrent_id, selected_path))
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
async fn record_staged(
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
/// site (movie [`stage_and_verify`]; per-episode, pack correction and consolidation via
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
            hash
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
            hash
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
            hash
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
                return Err(UpgradeSkip::Busy(format!("add of {hash} failed: {e}")));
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
            added.id, hash, e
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
async fn discard_staged(app: &AppState, hash: &str, torrent_id: &str) {
    if let Err(e) = app.provider.delete_torrent(torrent_id).await {
        warn!(
            "upgrade: deleting staged candidate {} ({}) failed: {}; the staging sweep retries it",
            hash, torrent_id, e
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
            "upgrade: the removal mark of discarded candidate {hash} failed: {e}; its staging intent stays for the sweep"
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
                        hash, t.id, e
                    );
                    gone = false;
                }
            }
        }
        if gone {
            if !listed.is_empty() {
                info!(
                    "upgrade: deleted abandoned staging candidate {} (staging was cut off before it was checked)",
                    hash
                );
                deleted.insert(hash.clone());
            }
            // Ruling 9: a listing that still shows the deleted torrent for a moment must not have
            // the account mirror take it up. A failed mark keeps the intent open, which the mirror
            // also refuses, and the next sweep tries again.
            if !listed.is_empty() || deleted_by_id {
                if let Err(e) = store.mark_removed_and_forget(hash.clone(), now).await {
                    warn!(
                        "upgrade: the removal mark of abandoned staging candidate {hash} failed: {e}; its staging intent stays for the next sweep"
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

/// Delete a torrent (owned-only), then mark its hash removed and drop its record and the slots
/// naming it ([`forget_deleted_copy`]), against an
/// already-fetched provider listing — so a caller pruning N hashes does ONE `get_torrents()` instead
/// of N (the movie swap and the consolidation prune both fetch the listing once and reuse it).
///
/// A hash the listing lacks reads as already gone, unless `added_id` names the torrent its add
/// returned: a copy adopted earlier in the same show visit, which a lagging listing (TorBox) may
/// not show yet. That torrent is deleted by the id, as [`roll_back_recorded`] does; dropping only
/// its records would leave it in the account for the account mirror to adopt as an untracked
/// duplicate.
async fn prune_owned_hash_in(
    app: &AppState,
    hash: &str,
    torrents: &[crate::rd_client::Torrent],
    added_id: Option<&str>,
) {
    // Delete the provider torrent(s) FIRST; only drop the store records when the provider side is
    // gone (deleted now, or already absent from the listing). On a transient delete failure, KEEP
    // the records, so the torrent stays tracked rather than being re-adopted by
    // `record_mirror_owned` as a duplicate of the just-superseded release (mirrors
    // `execute_remove`). Nothing retries the delete: the superseded copy stays owned with no slot
    // (the selection repoint never deletes and has nothing to move, since the slot is already on the
    // better copy). Only an enabled `DEDUP_REMOVE_DUPLICATES` removes it, or, for a movie, the next
    // adopted upgrade, which prunes every within-ceiling copy through `supersede_hashes`.
    let listed: Vec<&crate::rd_client::Torrent> = torrents
        .iter()
        .filter(|t| t.hash.eq_ignore_ascii_case(hash))
        .collect();
    let mut all_gone = true;
    if listed.is_empty() {
        if let Some(id) = added_id {
            all_gone = app.provider.delete_torrent(id).await.is_ok();
        }
    }
    for t in listed {
        if app.provider.delete_torrent(&t.id).await.is_err() {
            all_gone = false;
        }
    }
    if all_gone {
        forget_deleted_copy(app, hash).await;
    }
}

/// Inputs to the pure consolidation decision for ONE season.
#[derive(Debug, Clone)]
struct ConsolidationInput {
    /// Episodes of this season aired per TMDB (the "full season" target).
    aired_episodes: Vec<u32>,
    /// (episode, quality) for each owned episode of this season, from every record that supplies it
    /// — singletons and packs alike (see `season_owned_quality`).
    owned_episode_quality: Vec<(u32, QualitySummary)>,
    /// Whether the pack is cached. Production always passes `true` (staging only yields downloaded
    /// torrents); kept as a test seam for the uncached rejection.
    pack_cached: bool,
    /// Episodes the candidate pack supplies for this season.
    pack_episodes: Vec<u32>,
    /// Quality of the pack's release. Its files can tag less, so [`consolidate_show_seasons`] also
    /// judges each staged file at the quality it is served at.
    pack_quality: QualitySummary,
}

/// Pure: should we consolidate this season's scattered episodes into the candidate pack?
/// Requires: the pack is CACHED; it is a FULL-season pack (covers every aired episode); and it is
/// not a quality regression vs ANY episode we currently own (same-or-higher tier AND resolution).
fn consolidation_target(i: &ConsolidationInput) -> bool {
    if !i.pack_cached {
        return false;
    }
    // Full season: every aired episode must be in the pack.
    let covers_full_season = i.aired_episodes.iter().all(|e| i.pack_episodes.contains(e));
    if !covers_full_season || i.aired_episodes.is_empty() {
        return false;
    }
    // No regression vs any owned episode.
    pack_no_regression(&i.pack_quality, &i.owned_episode_quality)
}

/// Pure: consolidation's no-regression gate — `pack` is at least every owned episode's source tier
/// AND resolution. An UNKNOWN axis (0) is the lowest value on either side: an owned episode's unknown
/// axis never blocks a pack, and a pack's unknown axis is a regression against any known episode
/// axis. Depends only on the candidate's scraped quality, so consolidation also applies it before
/// staging (a candidate failing it would only be added, polled and deleted again).
fn pack_no_regression(
    pack: &QualitySummary,
    owned_episode_quality: &[(u32, QualitySummary)],
) -> bool {
    owned_episode_quality
        .iter()
        .all(|(_, q)| pack.source_tier >= q.source_tier && pack.resolution >= q.resolution)
}

/// Per-episode owned quality for one season of the show `tmdb_id`, gathered from EVERY owned copy
/// that supplies an episode of it — scattered singletons AND multi-episode/partial packs alike. The
/// consolidation prune below supersedes *any* in-season-covered copy (not just singletons), so the
/// no-regression gate must see all of them, expanded per-episode. Each episode is at the quality of
/// the file its copy serves it from ([`episode_quality`], with the copy's record in `records` by
/// lowercased hash), as dedup ranks it, so a pack's files need not share one quality. An episode
/// with no recorded quality counts as [`QualitySummary::unknown`] — both axes unknown, the lowest —
/// so it never blocks a pack (an over-ceiling copy is never unknown: its quality is re-derived from
/// its file name at tick start, and its known resolution then blocks every within-ceiling pack).
fn season_owned_quality(
    owned: &[(String, TitleCopy)],
    records: &std::collections::HashMap<String, TorrentRecord>,
    tmdb_id: u64,
    season: u32,
) -> Vec<(u32, QualitySummary)> {
    let mut out = Vec::new();
    for (hash, rec) in owned {
        let record = records.get(&hash.to_ascii_lowercase());
        for &(s, e) in rec.provides.iter().filter(|(s, _)| *s == season) {
            let q = episode_quality(rec, record, tmdb_id, (s, e))
                .unwrap_or_else(QualitySummary::unknown);
            out.push((e, q));
        }
    }
    out
}

/// Pure: is `season` worth consolidating? Only when ≥2 owned records supply episodes of it (genuine
/// scatter to merge). With a single owned record (e.g. a one-aired-episode season held as a
/// singleton), adopting an equal-quality single-episode "pack" is a lateral move, not a
/// consolidation — and because the no-regression gate is `>=` (not a strict gain), two equal cached
/// releases would swap A→B→A every daily tick (add + 4 MB probe + delete + selection churn →
/// spurious Jellyfin re-notify). Once episodes accumulate into ≥2 records the season consolidates; a
/// single record is left for the acquisition path to fill.
fn season_has_scatter(owned: &[(String, TitleCopy)], season: u32) -> bool {
    owned
        .iter()
        .filter(|(_, r)| r.provides.iter().any(|(s, _)| *s == season))
        .count()
        >= 2
}

/// Rank scraped consolidation / pack-correction candidates: keep only the CACHED, in-ceiling
/// (score-passing) packs not in `owned_hashes` (and not a known-unverifiable container —
/// [`known_unverifiable`]), best first under `prefs` (which callers pass as the title's
/// [`ordering_prefs`]) in acquisition's order, `release::rank_key`: resolution, then a tagged
/// source before an untagged one, then `score`. A pack carrying the wrong-language penalty under
/// those prefs ([`release::wrong_audio_language`]) is dropped: both callers judge a pack on tier and
/// resolution only (raw prefs), so it could replace correct-language copies, and untagged audio
/// tracks would let it pass the probe. So consolidation adopts the BEST pack, as acquisition would
/// rank it, instead of the first acceptable one in raw scraper order (which, once adopted, the
/// `already_pack` short-circuit would strand the season on). A single-episode
/// torrent ([`is_single_episode_stream`]) is dropped too: Torrentio lists every E1 single under the
/// season's episode-1 query, and staging one only to find it isn't a pack cost a full add + poll +
/// delete cycle per single on every visit. The async blacklist filter, and the skip of a hash owned
/// under another title, are applied by the caller (they can't be pure). Pure → unit-testable.
fn rank_cached_pack_candidates(
    raws: &[crate::release::RawCandidate],
    prefs: &crate::config::QualityPrefs,
    owned_hashes: &[String],
) -> Vec<release::ReleaseInfo> {
    let mut scored: Vec<(release::ReleaseInfo, release::RankKey)> = raws
        .iter()
        .filter(|c| !is_single_episode_stream(c))
        .map(release::parse)
        .filter(|r| r.cached)
        .filter(|r| !known_unverifiable(r))
        .filter(|r| !release::wrong_audio_language(r, prefs))
        .filter(|r| {
            !owned_hashes
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&r.info_hash))
        })
        .filter_map(|r| release::rank_key(&r, prefs).map(|k| (r, k)))
        .collect();
    // Best first, in acquisition's order (`release::rank`): resolution, then a tagged source before
    // an untagged one (an untagged pack is recorded with an unknown source, which phase (a2) would
    // then split into singles), then the score.
    scored.sort_by_key(|(_, k)| std::cmp::Reverse(*k));
    // Dedup by info_hash (same rationale as rank_changes): a duplicated pack whose first entry
    // fails would otherwise be re-added/re-probed/re-blacklisted from its second entry.
    let mut seen = std::collections::HashSet::new();
    scored
        .into_iter()
        .filter(|(r, _)| seen.insert(r.info_hash.to_ascii_lowercase()))
        .map(|(r, _)| r)
        .collect()
}

/// Whether a scraped stream is a SINGLE-episode torrent: its torrent name — the first line of the
/// stream description (Torrentio's title; a later line names the file inside a pack) — carries
/// exactly one episode code and no episode range, or no code but a trailing ` - NN` episode number
/// (the anime form `[Group] Show - 05 (1080p)`, which acquisition and phase (a) adopt as a single;
/// a batch `[Group] Show - 01-12` has no such number). A season pack's name carries none
/// (`Show.S01.1080p…`) or a range (`S01E01-E10`, `S01E01-10`, `S01E01-S01E10`, `S01E01~E10`), and
/// a stream without a recognisable code is kept: its content is unknown until staged.
fn is_single_episode_stream(c: &crate::release::RawCandidate) -> bool {
    let name = c.description.lines().next().unwrap_or_default();
    match crate::vfs::parse_se_all(name).len() {
        0 => crate::identification::trailing_episode_number(name).is_some(),
        1 => !EPISODE_RANGE_RE.is_match(name),
        _ => false,
    }
}

/// Whether a scraped stream's torrent name (the first description line, as for
/// [`is_single_episode_stream`]) plainly names a torrent of several episodes: an episode range
/// (`S01E01-10`), two or more episode codes (`S01E01E02`), or a season token with no episode code or
/// number at all (`Show.S01.1080p`, `Show Season 2 1080p`, `Show.S01-S03`). The per-episode phases
/// (a) and (a2) adopt only a true single ([`stage_episode_candidate`]) and drop such a stream before
/// ranking, so a season pack Torrentio lists under every episode query is never staged only to be
/// rejected. A name with an episode word (`Season 1 Episode 5`, `S01.Ep05`) or a trailing ` - NN`
/// number (the anime form `[Group] Show S2 - 05`) is kept, as is one with no code or season token
/// (`Show Complete Series`): those are singles, or their content is unknown until staged.
fn is_pack_stream(c: &crate::release::RawCandidate) -> bool {
    let name = c.description.lines().next().unwrap_or_default();
    if EPISODE_RANGE_RE.is_match(name) {
        return true;
    }
    let codes: std::collections::HashSet<(u32, u32)> =
        crate::vfs::parse_se_all(name).into_iter().collect();
    match codes.len() {
        0 => {
            crate::vfs::season_tokens(name).0.is_some()
                && !crate::vfs::EPISODE_WORD_RE.is_match(name)
                && crate::identification::trailing_episode_number(name).is_none()
        }
        1 => false,
        _ => true,
    }
}

/// An episode code followed directly by a range to a later episode that `vfs::parse_se_all` reads
/// as a single code: `S01E01-10` (a dash-only continuation counts only when it names the next
/// episode) and `S01E01~E10`. It also matches `S01E01-S01E10`, whose two endpoints `parse_se_all`
/// reads anyway, as it does for `S01E01 - S01E10`. The trailing `\b` keeps a resolution after a
/// single episode's code (`S01E05-720p`) from reading as one. Only the contiguous `SxxEyy` form is
/// needed here: `parse_se_all` leaves an `NxM` or separated `S01.E01` code that opens a range
/// (`1x01-10`, `S01.E01-10`) undecoded and gives both endpoints of an explicit second code
/// (`1x01-1x10`, `S01.E01-E10`), so neither reads as one code.
static EPISODE_RANGE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)s\d{1,2}e\d{1,3}[-~](?:s\d{1,2})?e?\d{1,3}\b").unwrap()
});

/// Consolidation candidates that staged and turned out unusable as a pack for a season
/// (multi-season, missing one of its aired episodes, or holding a file that reads below an owned
/// copy of its episode), as `(tmdb_id, season, lowercased hash)`. A torrent's files never change
/// and a season's aired set only grows, so such a candidate is skipped without staging for the rest
/// of the process's life (staging it again would only repeat the add + poll + delete on every
/// visit). The owned copies can get worse meanwhile (an episode `observe` reaps, or a user deletes,
/// fetched again at what is cached), and a pack dropped for a file below the old copy then waits
/// for a restart: a consolidation is put off, and no copy is lost. In memory only: kept out of the
/// acquisition blacklist, which would also keep the pack from being acquired for one of its
/// episodes. Scoped to one `AppState` (by its `engine`; a `Weak` keeps the address from being
/// reused), so separate states never share entries.
type NotSeasonPacks = Vec<(
    std::sync::Weak<crate::acquire::AcquisitionEngine>,
    std::collections::HashSet<(u64, u32, String)>,
)>;
static NOT_SEASON_PACKS: std::sync::Mutex<NotSeasonPacks> = std::sync::Mutex::new(Vec::new());

/// Run `f` on this `AppState`'s [`NOT_SEASON_PACKS`] entry, dropping the entries of states that are
/// gone.
fn with_not_season_packs<R>(
    app: &AppState,
    f: impl FnOnce(&mut std::collections::HashSet<(u64, u32, String)>) -> R,
) -> R {
    let mut memo = NOT_SEASON_PACKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    memo.retain(|(w, _)| w.strong_count() > 0);
    let me = std::sync::Arc::as_ptr(&app.engine);
    let i = match memo.iter().position(|(w, _)| std::ptr::eq(w.as_ptr(), me)) {
        Some(i) => i,
        None => {
            memo.push((
                std::sync::Arc::downgrade(&app.engine),
                std::collections::HashSet::new(),
            ));
            memo.len() - 1
        }
    };
    f(&mut memo[i].1)
}

/// Whether `hash` already staged as unusable for `season` ([`NOT_SEASON_PACKS`]).
fn known_not_a_season_pack(app: &AppState, tmdb_id: u64, season: u32, hash: &str) -> bool {
    with_not_season_packs(app, |m| {
        m.contains(&(tmdb_id, season, hash.to_ascii_lowercase()))
    })
}

/// Remember that `hash` is unusable as a pack for `season` ([`NOT_SEASON_PACKS`]).
fn remember_not_a_season_pack(app: &AppState, tmdb_id: u64, season: u32, hash: &str) {
    with_not_season_packs(app, |m| {
        m.insert((tmdb_id, season, hash.to_ascii_lowercase()));
    });
}

// ── per-episode upgrade/downgrade + over-ceiling pack correction ──────────────────────────────

/// Which video files [`stage_and_await_cached`] selects on a staged candidate.
#[derive(Debug, Clone, Copy)]
enum FileSelection<'a> {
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
}

/// A staged candidate's torrent once [`stage_and_await_cached`] has found it cached.
struct StagedTorrent {
    /// The id the add returned.
    torrent_id: String,
    /// The torrent's `TorrentInfo` after the file selection: every later gate runs against it.
    fresh: crate::rd_client::TorrentInfo,
    /// Under [`FileSelection::Film`], the path of the file it selected; `None` under `AllVideos`.
    film_file: Option<String>,
}

/// Why a site of the pass stops once a switch to another debrid account waits for the run gate.
const MOVE_WAITS: &str = "a move to another debrid account is waiting";

/// Whether a switch to another debrid account waits for the run gate (decision 2 of the account
/// move). Each site that loops over candidates, episodes, packs or seasons asks before its next one,
/// and then stops the pass as a busy provider does ([`UpgradeSkip::Busy`]), the title's cursor
/// unstamped: what it had in hand is settled and recorded, and the rest waits for the next pass.
fn move_waits(app: &AppState) -> bool {
    app.run_gate.switch_waiting()
}

/// Add `hash`, select its video files (`selection`), and poll for the cached verdict. The staging
/// head every upgrade staging site shares: the movie's [`stage_and_verify`],
/// [`stage_episode_candidate`], [`correct_over_ceiling_packs`] and consolidation, which differ only
/// in which files they select and what they do with the resolved `TorrentInfo` afterwards. The
/// files are selected FIRST: Real-Debrid reports a (cached) torrent as `downloaded` only after the
/// selection, so gating on it before selecting would reject every candidate on RD (the `observe`
/// ordering; the file list is populated before the selection). Only a `downloaded` torrent is
/// staged: an upgrade is never downloaded speculatively. A failed add or lookup is `Deferred`, a
/// busy provider `Busy` (and so is a waiting switch, [`move_waits`], with nothing added), and a
/// candidate already in the account ([`add_staging_candidate`]), one
/// with no film file under `Film` and one that isn't cached are `NoChange`. On any failure the
/// staged torrent is deleted so nothing leaks.
async fn stage_and_await_cached(
    app: &AppState,
    hash: &str,
    selection: FileSelection<'_>,
) -> Result<StagedTorrent, UpgradeSkip> {
    if move_waits(app) {
        return Err(UpgradeSkip::Busy(MOVE_WAITS.into()));
    }
    let added = add_staging_candidate(app, hash).await?;
    let info = match staged_torrent_info(app.provider.as_ref(), &added.id).await {
        Ok(i) => i,
        Err(e) => {
            discard_staged(app, hash, &added.id).await;
            return Err(UpgradeSkip::Deferred(format!("info failed: {e}")));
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
                    .or_else(|| crate::acquire::named_target(&info, req, corrections))
            };
            match film {
                Some(file) => (vec![file.id], Some(file.path.clone())),
                None => {
                    discard_staged(app, hash, &added.id).await;
                    return Err(UpgradeSkip::NoChange("no video file".into()));
                }
            }
        }
        FileSelection::AllVideos => (videos.map(|f| f.id).collect(), None),
    };
    // A select_files error is caught by the `downloaded` gate below, but it is logged so a real
    // provider failure isn't invisible.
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
            warn!(
                "upgrade: select_files for staged candidate {} failed: {}",
                hash, e
            );
        }
    }
    let fresh = await_downloaded(app.provider.as_ref(), &added.id)
        .await
        .unwrap_or(info);
    if fresh.status != "downloaded" {
        discard_staged(app, hash, &added.id).await;
        return Err(UpgradeSkip::NoChange("candidate not cached".into()));
    }
    Ok(StagedTorrent {
        torrent_id: added.id,
        fresh,
        film_file,
    })
}

/// Stage ONE per-episode candidate: add + select + poll cached (via [`stage_and_await_cached`]),
/// locate the target `(season, episode)` among the resolved files (rejecting a multi-season pack —
/// that belongs to consolidation, not the per-episode path — and a candidate that turns out to lack
/// the target episode), validate the title, and probe the same audio/subtitle gate as acquisition.
/// On success records the torrent as fetched for the episode ([`record_staged`]: `Verified`,
/// `Fetched`) and returns `(hash, torrent_id, file_path)`. On any failure the staged torrent is cleaned up and the
/// current release is left untouched (non-destructive). Episodes are read as acquisition reads them
/// ([`crate::acquire::episode_files_as_corrected`]: the release's corrections first, then
/// [`crate::vfs::show_episode_files`]), so a single-file release that names its episode by an
/// absolute number and no code (`[Group] Show - 05 (1080p).mkv`) is a single. A candidate that is
/// no single for ANY episode — its files carry more than one distinct episode, or none that maps to
/// one — is added to `not_singles` ([`EpisodeTick::not_singles`]): it is rejected here for every
/// target episode, so the caller skips it for the rest of the tick.
async fn stage_episode_candidate(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    base_req: &crate::store::AcquireRequest,
    cand: &release::ReleaseInfo,
    (season, episode): (u32, u32),
    not_singles: &mut std::collections::HashSet<String>,
) -> Result<(String, String, String), UpgradeSkip> {
    let hash = cand.info_hash.clone();
    let corrections = staging_corrections(app, tmdb_id, &hash).await?;
    let StagedTorrent {
        torrent_id, fresh, ..
    } = stage_and_await_cached(app, &hash, FileSelection::AllVideos).await?;
    let eps = crate::acquire::episode_files_as_corrected(&fresh, &corrections, tmdb_id);
    // Adopt a per-episode release ONLY when it is a TRUE singleton for the target (season, episode):
    // every parsed episode file must be exactly that episode. A multi-episode (or multi-season) pack
    // is left to the consolidation / pack-correction paths — adopting it here would record it with
    // provides=[(season, episode)] (truncated), hiding the pack's other episodes so `monitor_episodes`
    // re-acquires them as duplicate singletons and consolidation treats the pack as a singleton. That
    // is exactly the season-pack churn the `provides` mechanism exists to prevent. The per-episode
    // caller falls through to the next-best candidate on this NoChange (in-tick fall-through).
    if eps.iter().any(|(s, e, _)| *s != season || *e != episode) {
        // Two or more distinct episodes → rejected for ANY target episode, so remember it. (A
        // single-episode torrent for a DIFFERENT episode is not remembered: it is that episode's
        // valid singleton.)
        let distinct: std::collections::HashSet<(u32, u32)> =
            eps.iter().map(|(s, e, _)| (*s, *e)).collect();
        if distinct.len() > 1 {
            not_singles.insert(hash.to_ascii_lowercase());
        }
        discard_staged(app, &hash, &torrent_id).await;
        return Err(UpgradeSkip::NoChange(
            "multi-episode/season pack; not a per-episode candidate".into(),
        ));
    }
    let Some((_, _, path)) = eps.iter().find(|(s, e, _)| *s == season && *e == episode) else {
        // Reached only with no mapped episode at all (every mapped one would be the target, by the
        // check above): such a torrent lacks every target episode, so remember it too.
        not_singles.insert(hash.to_ascii_lowercase());
        discard_staged(app, &hash, &torrent_id).await;
        return Err(UpgradeSkip::NoChange(
            "candidate lacks the target episode".into(),
        ));
    };
    let file_path = path.clone();
    let probe_req = crate::store::AcquireRequest {
        season: Some(season),
        episode: Some(episode),
        ..base_req.clone()
    };
    // The title check runs on the whole path (a file with no episode code may take its season from
    // a directory) and the torrent name. A wrong title or a probe reject is blacklisted and the next
    // candidate tried; no verdict is not held against the release, and the caller moves on to the
    // next episode, which is retried on a later visit.
    check_staged(
        app,
        StagedCandidate {
            hash: &hash,
            torrent_id: &torrent_id,
            fresh: &fresh,
            corrections: &corrections,
        },
        &file_path,
        MediaKind::Series,
        tmdb_id,
        (Some(season), Some(episode)),
        &probe_req,
    )
    .await
    .map_err(StagedReject::into_skip)?;
    record_staged(
        app,
        &hash,
        &torrent_id,
        TitleCopy {
            request: base_req.clone(),
            origin: Origin::Fetched,
            added_at: now_secs(),
            status: OwnedStatus::Verified,
            provides: vec![(season, episode)],
            quality: Some(QualitySummary::of(cand, &app.config.acquisition.prefs)),
        },
    )
    .await
    .map_err(UpgradeSkip::Deferred)?;
    Ok((hash, torrent_id, file_path))
}

/// Pure: may the multi-episode pack `pack_hash` be PRUNED once the slot for `repointed` moves to a
/// newly-staged release? `served_by` maps each of the pack's episodes to the hash its selection slot
/// currently points at (an episode with no selection is absent); `other_provides` is the union of
/// `provides` across the group's OTHER owned records. True only when — treating `repointed` as no
/// longer served by the pack — the pack serves NO episode slot any more, AND every other episode it
/// provides is held by another owned record. Otherwise the pack is kept: it still serves an episode,
/// or deleting it would lose an episode nothing else holds. (`repointed` itself is exempt from the
/// coverage check: the staged replacement now holds it.)
fn pack_prunable_after_repoint(
    pack_hash: &str,
    pack_provides: &[(u32, u32)],
    repointed: (u32, u32),
    served_by: &std::collections::HashMap<(u32, u32), String>,
    other_provides: &[(u32, u32)],
) -> bool {
    let still_serves = pack_provides.iter().any(|ep| {
        *ep != repointed
            && served_by
                .get(ep)
                .is_some_and(|h| h.eq_ignore_ascii_case(pack_hash))
    });
    if still_serves {
        return false;
    }
    pack_provides
        .iter()
        .filter(|ep| **ep != repointed)
        .all(|ep| other_provides.contains(ep))
}

/// Pure: may phase (a2) move a slot served by a multi-episode pack to `cand`, where `served` is the
/// quality of the pack's file for that episode ([`episode_quality`])? On
/// top of `is_target_improvement` (which `rank_changes` already applied — a strict score gain with a
/// higher resolution, or a higher tier at the same resolution, or the unverified-copy rule), the
/// candidate must be no regression vs that file on EITHER axis: source tier AND resolution at least
/// the file's — the per-axis test [`consolidation_target`] applies. So (a2) never moves an episode
/// to a single below the pack's file for it on either axis (e.g. a 720p BluRay pack is not split
/// into 1080p WEB singles).
///
/// Why no show pass undoes another: each single (a2) adopts is at least the pack's file for its
/// episode on both axes and, bar the unverified rule, above it on one. They were adopted on a
/// probe `Pass`, so they are
/// verified, and phase (a) only ever moves a verified single UP a category (a higher resolution, or a
/// higher tier at the same resolution — `is_target_improvement` never rates a same-resolution tier
/// drop an upgrade, however it scores); so consolidation's no-regression gate, which judges each
/// staged episode at the file (a2) will read, at the same served quality
/// ([`staged_episode_quality`]), not only the release, never re-accepts the split pack against
/// them while it reads them as (a2) judged them. It reads a single at its release only while the
/// single's files are unread, so singles whose files tag less than their release can let a pack
/// split for files that tag less than its name back in, once per process start
/// ([`NOT_SEASON_PACKS`] remembers it from the first visit that judges it against singles still
/// unread). Singles EQUAL to the pack's files on both axes come only from the unverified rule,
/// and consolidation re-adopts a pack only on a probe `Pass`, recording it verified, so such a
/// pack is split and folded back at most once.
///
/// An UNKNOWN axis of the file (0: untagged, or no recorded quality at all —
/// [`QualitySummary::unknown`]) is the lowest value, so any known candidate passes it; a known axis
/// is still compared.
fn pack_split_no_regression(cand: &release::ReleaseInfo, served: &QualitySummary) -> bool {
    cand.source.tier_score() >= served.source_tier
        && cand.resolution.unwrap_or(0) >= served.resolution
}

/// The singles of `raws` that phase (a2) may move an episode to from a pack's file served at
/// `served`, best first: the cached improvements [`rank_changes`] ranks against that file, kept
/// only when at least the file on both source tier and resolution, as consolidation judges
/// ([`pack_split_no_regression`]), so a pack whose only "better" singles are lower-tier counts as
/// unimprovable; and not one found this tick to be no single (`not_singles`, see
/// [`EpisodeTick`]), which this phase can never adopt.
async fn pack_split_candidates(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    raws: &[release::RawCandidate],
    served: &QualitySummary,
    owned_hashes: &[String],
    req: &crate::store::AcquireRequest,
    not_singles: &std::collections::HashSet<String>,
) -> Result<Vec<(release::ReleaseInfo, release::Improvement)>, UpgradeSkip> {
    let mut ranked = rank_changes(
        app,
        MediaKind::Series,
        tmdb_id,
        raws,
        served,
        owned_hashes,
        req,
    )
    .await?;
    ranked.retain(|(cand, _)| {
        pack_split_no_regression(cand, served)
            && !not_singles.contains(&cand.info_hash.to_ascii_lowercase())
    });
    Ok(ranked)
}

/// `(hash, provides)` for each of the show's CURRENT owned records other than `pack_hash`, re-read
/// from the store (so a single staged — or a singleton or overlapping pack pruned — earlier this
/// tick is reflected, not the tick-start snapshot). Only `Verified` records count: a `Pending` record
/// carries its target episode in `provides` from add time but may still be reaped as dead, so a pack
/// must not be pruned on the strength of it. Filters by `MediaKind::Series` so a same-id movie never
/// counts. Presence on the provider is checked later, against the swap's listing
/// ([`PackPrune::resolve`]).
async fn other_owned_coverage(
    app: &AppState,
    tmdb_id: u64,
    pack_hash: &str,
) -> Vec<(String, Vec<(u32, u32)>)> {
    app.store
        .all_copies()
        .await
        .into_iter()
        .filter(|(h, rec)| {
            !h.eq_ignore_ascii_case(pack_hash)
                && rec.request.tmdb_id == tmdb_id
                && rec.request.kind == MediaKind::Series
                && rec.status == OwnedStatus::Verified
        })
        .map(|(h, rec)| (h, rec.provides))
        .collect()
}

/// Which owned copy a per-episode swap supersedes ([`upgrade_episode_slot`]), and so what it prunes.
/// Either way the torrent then goes only when rule 40 lets it ([`prunable_after_swap`]).
enum EpisodeSupersede<'a> {
    /// Phase (a): the episode's owned singleton — replaced outright once the slot is repointed.
    Singleton(&'a str),
    /// Phase (a2): the multi-episode pack currently serving the slot — replaced only when this
    /// repoint leaves it serving nothing and every other episode it provides is held by another
    /// PRESENT copy ([`pack_prunable_after_repoint`], [`PackPrune::resolve`]): the slots and the
    /// show's copies are read from the store as the prune is judged, under the lock
    /// ([`PackSwap::coverage`]), and checked against the swap's own provider listing.
    Pack {
        hash: &'a str,
        provides: &'a [(u32, u32)],
    },
}

impl EpisodeSupersede<'_> {
    /// The owned copy being upgraded away from (for the downgrade-preview log).
    fn current_hash(&self) -> &str {
        match self {
            EpisodeSupersede::Singleton(h) => h,
            EpisodeSupersede::Pack { hash, .. } => hash,
        }
    }

    /// What to prune once `repointed`'s slot moves to the staged release. `adopted` = the copies
    /// adopted earlier this tick ([`EpisodeTick::adopted`]): present even while the listing lags
    /// their add.
    fn prune_plan(
        &self,
        app: &UpgradePass<'_>,
        tmdb_id: u64,
        repointed: (u32, u32),
        adopted: &[(String, String)],
    ) -> PrunePlan {
        match self {
            EpisodeSupersede::Singleton(h) => PrunePlan::Replaced(ReplacedPrune {
                title: (MediaType::Show, tmdb_id),
                replaced: vec![h.to_string()],
                config: app.config.clone(),
            }),
            EpisodeSupersede::Pack { hash, provides } => PrunePlan::Pack {
                pack: PackSwap {
                    tmdb_id,
                    hash: hash.to_string(),
                    provides: provides.to_vec(),
                    repointed,
                    adopted: adopted.iter().map(|(h, _)| h.clone()).collect(),
                },
                config: app.config.clone(),
            },
        }
    }
}

/// Per-show-tick state shared by the per-episode phases (a) and (a2) ([`upgrade_episode_slot`]);
/// pack correction (b) adds its adoptions too.
#[derive(Default)]
struct EpisodeTick {
    /// `(hash, torrent id)` of each copy adopted (staged + swapped in) earlier this tick, the id
    /// being the one its add returned. Each was confirmed downloaded by its own `get_torrent_info`
    /// at staging, so it counts as PRESENT for a pack-prune decision even while the provider
    /// listing lags the add (TorBox), and — being owned now — it is never re-staged by a later
    /// episode's scrape (on TorBox a re-add returns the SAME torrent id, so a rejection cleanup
    /// would delete the adopted torrent). Consolidation gets them too
    /// ([`ShowEpisodePass::adopted`]): it may fold such a copy into a pack while the listing still
    /// lacks it, and then prunes it by that id.
    adopted: Vec<(String, String)>,
    /// Lowercased infohashes that staged this tick as a torrent that is no single for ANY episode:
    /// its files carry more than one distinct episode, or none that maps to one
    /// ([`crate::vfs::show_episode_files`]: a multi-file pack of absolutely numbered
    /// `Show - 05.mkv` files with no explicit season). A single-file absolute-numbered release is a
    /// single and is adopted. The per-episode path adopts only a TRUE singleton, so such a torrent
    /// is rejected for EVERY target episode: skip it for the rest of the tick instead of re-staging
    /// it (add + cached poll + delete) for each later episode — Torrentio commonly lists the same
    /// season pack under every episode query. (A pack whose torrent name says so never gets this
    /// far: [`is_pack_stream`].)
    not_singles: std::collections::HashSet<String>,
}

/// One episode slot to upgrade ([`upgrade_episode_slot`]): the stage request (season/episode set),
/// the baseline quality candidates were ranked against, and what a swap supersedes.
struct EpisodeTarget<'a> {
    req: &'a crate::store::AcquireRequest,
    season: u32,
    episode: u32,
    baseline: &'a QualitySummary,
    supersede: EpisodeSupersede<'a>,
}

/// Outcome of [`upgrade_episode_slot`].
enum EpisodeUpgrade {
    /// The slot was repointed to a newly-staged copy (recorded in [`EpisodeTick::adopted`]).
    Swapped,
    /// Nothing was adopted for this episode (candidates exhausted, a gated-off downgrade, a
    /// transient glitch on this episode, or the copy the swap replaces left the account) — move on
    /// to the next episode.
    Unchanged,
    /// A player is reading a copy the swap changes, or a post-stage `apply_upgrade` step deferred
    /// (a listing failure or a mid-stage read rolls the staged copy back; a failed selection write
    /// keeps it owned, possibly with some slots repointed, and leaves the old copy in place; a
    /// staged copy whose record no longer stands leaves every slot and copy as it was, nothing
    /// pruned): stop ALL further show work this tick and signal deferral.
    Deferred,
    /// The provider is busy ([`UpgradeSkip::Busy`]): stop all further show work and end the pass.
    Busy,
}

/// Try `ranked` (best-first) for ONE episode slot until one is adopted: gate a downgrade on the flag,
/// re-check idle before each stage, stage a true singleton ([`stage_episode_candidate`]), then
/// idle-gated swap + prune via [`apply_upgrade`]. Shared by the per-singleton phase (a) and the
/// pack-served phase (a2), which differ only in what the swap supersedes ([`EpisodeSupersede`]).
/// Candidates already found to be no single earlier this tick ([`EpisodeTick::not_singles`]) are
/// skipped without staging; an adoption is recorded in `tick.adopted`.
async fn upgrade_episode_slot(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    target: EpisodeTarget<'_>,
    ranked: Vec<(release::ReleaseInfo, release::Improvement)>,
    idle_window: Duration,
    tick: &mut EpisodeTick,
) -> EpisodeUpgrade {
    if ranked.is_empty() {
        return EpisodeUpgrade::Unchanged;
    }
    let EpisodeTarget {
        req,
        season,
        episode,
        baseline,
        supersede,
    } = target;
    let copies = copies_serving(app, MediaKind::Series, tmdb_id, Some(&[(season, episode)])).await;
    for (cand, imp) in ranked {
        let cand_hash = cand.info_hash.to_ascii_lowercase();
        // The `adopted` test is a second guard: an adopted copy is owned, so `rank_changes`, which
        // skips every owned hash, never ranks it. Re-staging it would be costly (on TorBox the
        // rejection cleanup would delete the adopted torrent, whose re-add returns its id).
        if tick.not_singles.contains(&cand_hash)
            || tick
                .adopted
                .iter()
                .any(|(h, _)| h.eq_ignore_ascii_case(&cand_hash))
        {
            debug!(
                "upgrade: tmdb {} s{}e{} skipping {} (found to be no single, or adopted, earlier this tick)",
                tmdb_id, season, episode, cand.info_hash
            );
            continue;
        }
        if !downgrade_allowed_or_log(app, tmdb_id, imp, supersede.current_hash(), baseline, &cand) {
            break; // direction-homogeneous list → all remaining are gated downgrades
        }
        if being_read(app, &copies, idle_window).await {
            debug!(
                "upgrade: tmdb {} s{}e{} is being read; deferring remaining show upgrade work",
                tmdb_id, season, episode
            );
            // Stop ALL further staging (remaining episodes + pack correction) this tick and
            // signal deferral so the caller leaves the cursor unstamped (unchanged behaviour).
            return EpisodeUpgrade::Deferred;
        }
        match stage_episode_candidate(
            app,
            tmdb_id,
            req,
            &cand,
            (season, episode),
            &mut tick.not_singles,
        )
        .await
        {
            Ok((new_hash, tid, path)) => {
                let prune = supersede.prune_plan(app, tmdb_id, (season, episode), &tick.adopted);
                match apply_upgrade(
                    app,
                    StagedUpgrade {
                        hash: new_hash.clone(),
                        torrent_id: tid.clone(),
                        slot_files: vec![(
                            crate::store::episode_slot(tmdb_id, season, episode),
                            path,
                        )],
                    },
                    prune,
                    idle_window,
                )
                .await
                {
                    Ok(()) => {
                        info!(
                            "upgrade: tmdb {} s{}e{} swapped to {}",
                            tmdb_id, season, episode, new_hash
                        );
                        tick.adopted.push((new_hash, tid));
                        return EpisodeUpgrade::Swapped; // → the next episode
                    }
                    // The copy the swap replaces left the account during the pass: the staged copy
                    // was rolled back and there is nothing left to upgrade → the next episode.
                    Err(SwapSkip::Gone(reason)) => {
                        debug!(
                            "upgrade: tmdb {} s{}e{} no change: {}",
                            tmdb_id, season, episode, reason
                        );
                        return EpisodeUpgrade::Unchanged;
                    }
                    // A post-stage defer: a listing failure or a mid-stage read rolled the staged
                    // copy back, a failed selection write kept it owned (possibly with some slots
                    // repointed; the old copy stays), or the staged copy's record no longer stood
                    // (nothing pruned). Each must propagate so the caller leaves the round-robin
                    // cursor unstamped and this work is reconsidered next tick — NOT swallowed as
                    // a false "swapped".
                    Err(SwapSkip::Deferred(_)) => return EpisodeUpgrade::Deferred,
                }
            }
            // Candidate-specific reject → try the next-best candidate for THIS episode.
            Err(UpgradeSkip::NoChange(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{}e{} no change: {}",
                    tmdb_id, season, episode, reason
                );
                continue;
            }
            // Transient glitch on this episode → give up this episode this tick (move to the
            // next episode), matching the prior per-episode fire-and-forget behaviour.
            Err(UpgradeSkip::Deferred(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{}e{} deferred: {}",
                    tmdb_id, season, episode, reason
                );
                return EpisodeUpgrade::Unchanged;
            }
            // The provider queued the add: the next episode's would be queued too.
            Err(UpgradeSkip::Busy(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{}e{} provider busy: {}",
                    tmdb_id, season, episode, reason
                );
                return EpisodeUpgrade::Busy;
            }
        }
    }
    EpisodeUpgrade::Unchanged
}

/// Replace an owned season pack that is now ABOVE the ceiling (e.g. acquired before the ceiling was
/// lowered, or mirrored from a pre-existing library) with a within-ceiling cached pack that covers
/// the SAME episodes, repointing the episode slots the old pack served (a slot serving another
/// copy keeps it) and pruning the old pack. Gated as a downgrade (`ALLOW_RESOLUTION_DOWNGRADE`).
/// Keeps the old pack when no conforming replacement exists — a sole over-ceiling copy is never
/// deleted with nothing to replace it — and never adopts a replacement carrying the title's
/// wrong-language penalty ([`rank_cached_pack_candidates`]). A pack rule 40 would keep
/// ([`prunable_after_swap`]) is not corrected at all.
///
/// `exclude_hashes` are never staged as a replacement: every hash the show owns NOW (not just in the
/// tick-start `owned` snapshot) — a single adopted earlier this tick is listed under the season's
/// episode-1 scrape like any stream, and on TorBox a re-add of an owned infohash returns the SAME
/// torrent id, so the coverage-miss cleanup below would delete the adopted torrent out from under its
/// record and selection. (The candidate loop also skips any hash owned under any title, which
/// covers these too; the exclusion drops them before they are scored.)
///
/// Each replacement adopted is appended to `adopted` as `(hash, torrent id)`
/// ([`ShowEpisodePass::adopted`]).
///
/// Returns [`PackCorrection::Deferred`] if it DEFERRED mid-tick — a player is reading the pack
/// ([`being_read`]), the replacement's title check had no verdict (TMDB unreachable) or its record
/// write failed, OR a post-stage `apply_upgrade` step failed (a provider-listing fetch, a
/// `put_selection` write, or the staged copy's record no longer standing, nothing pruned) — so the
/// caller can leave the round-robin cursor unstamped and reconsider next tick;
/// [`PackCorrection::Busy`] when a staging add found the provider busy; [`PackCorrection::Done`] on
/// normal completion (whether or not a correction was applied).
async fn correct_over_ceiling_packs(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    owned: &[(String, TitleCopy)],
    exclude_hashes: &[String],
    imdb_id: &str,
    idle_window: Duration,
    adopted: &mut Vec<(String, String)>,
) -> PackCorrection {
    let prefs = &app.config.acquisition.prefs;
    let ceiling = prefs.max_resolution.height();
    // Fetch the per-title blacklist ONCE and test membership in memory (mirrors `rank_changes`),
    // rather than one awaited redb read per ranked candidate.
    let blacklist = app
        .store
        .blacklisted_hashes_for(MediaKind::Series, tmdb_id)
        .await;
    let Ok(corrected_away) = corrected_away_from(app, MediaKind::Series, tmdb_id).await else {
        return PackCorrection::Deferred;
    };
    // Settled packs only: a `Pending` copy is `observe`'s.
    for (pack_hash, rec) in owned
        .iter()
        .filter(|(_, r)| r.provides.len() > 1 && r.status == OwnedStatus::Verified)
    {
        // One search per pack: a waiting switch stops the pass before the next one.
        if move_waits(app) {
            return PackCorrection::Busy;
        }
        let Some(pack_q) = rec.quality.clone() else {
            // No recorded quality (its file name is unknown even after the tick-start backfill) →
            // not known to be over the ceiling: unknown-lowest, handled by phase (a2), not here.
            continue;
        };
        if pack_q.resolution <= ceiling {
            continue; // within ceiling → not a correction target
        }
        let season = rec.provides[0].0;
        if rec.provides.iter().any(|(s, _)| *s != season) {
            continue; // single-season packs only
        }
        // Nor one the correction could not prune (rule 40 and ruling 26): added directly with a
        // file DMM could not place, needed by another kept title, or added directly with its files
        // still unread. Its slots would move and it would stay beside its replacement, which would
        // stage another replacement on every visit. Asked before anything is staged, with an empty
        // listing so that no torrent serves (`tasks::serving_torrents`): a pack that holds a copy
        // of another kept title is left as it is. The carve-out for unread files reads the cached
        // file lists whatever the listing, so it keeps here what the prune would keep.
        if prunable_after_swap(
            app,
            &app.config,
            &(MediaType::Show, tmdb_id),
            std::slice::from_ref(pack_hash),
            &[],
            Asked::BeforeStaging,
        )
        .await
        .is_empty()
        {
            debug!(
                "upgrade: tmdb {} over-ceiling pack {} kept as it is: a correction could not prune it",
                tmdb_id, pack_hash
            );
            continue;
        }
        // The exact episode set the OLD over-ceiling pack supplied: the replacement must cover all of
        // these, and only their slots are candidates for a repoint (see `slot_files` below).
        let need: Vec<u32> = rec.provides.iter().map(|(_, e)| *e).collect();
        let need_set: std::collections::HashSet<u32> = need.iter().copied().collect();
        let copies = copies_serving(app, MediaKind::Series, tmdb_id, Some(&rec.provides)).await;

        let Ok(raws) = app
            .scraper
            .find(imdb_id, MediaKind::Series, Some(season), Some(1))
            .await
        else {
            continue;
        };
        let order = ordering_prefs(app, &rec.request);
        for cand in rank_cached_pack_candidates(&raws, &order, exclude_hashes) {
            let hash = cand.info_hash.to_ascii_lowercase();
            if blacklist.contains(&hash) {
                continue;
            }
            // Nor a pack a person corrected away from an episode of this season.
            if corrected_away
                .get(&hash)
                .is_some_and(|away| refuses_season(away, season))
            {
                continue;
            }
            let cand_q = QualitySummary::of(&cand, prefs);
            let imp = release::is_target_improvement(&pack_q, &cand_q, prefs);
            if imp == release::Improvement::None {
                continue;
            }
            // Nor any other hash that has a record, of this show, another title or only shown:
            // staging would overwrite its record (as in `rank_changes`).
            if app
                .store
                .get_torrent(cand.info_hash.clone())
                .await
                .is_some()
            {
                continue;
            }
            if !downgrade_allowed_or_log(app, tmdb_id, imp, pack_hash, &pack_q, &cand) {
                break; // logged (dry-run); no candidate below would fare better — stop this pack
            }
            if being_read(app, &copies, idle_window).await {
                return PackCorrection::Deferred; // the pack is being read; leave the cursor unstamped, retry next tick
            }
            let Ok(corrections) = staging_corrections(app, tmdb_id, &cand.info_hash).await else {
                return PackCorrection::Deferred;
            };

            let StagedTorrent {
                torrent_id, fresh, ..
            } = match stage_and_await_cached(app, &cand.info_hash, FileSelection::AllVideos).await {
                Ok(v) => v,
                // The provider queued the add: every other pack's would be queued too.
                Err(UpgradeSkip::Busy(_)) => return PackCorrection::Busy,
                Err(_) => continue,
            };
            // Episodes as `observe` records them for the same torrent: the release's corrections
            // first, then the names, code-less pack files under an explicit season included
            // ([`crate::acquire::episode_files_as_corrected`]).
            let eps = crate::acquire::episode_files_as_corrected(&fresh, &corrections, tmdb_id);
            if eps.iter().any(|(s, _, _)| *s != season) {
                discard_staged(app, &cand.info_hash, &torrent_id).await;
                continue; // multi-season pack; not a clean single-season replacement
            }
            if !need.iter().all(|e| eps.iter().any(|(_, pe, _)| pe == e)) {
                discard_staged(app, &cand.info_hash, &torrent_id).await;
                continue; // must cover every episode the old pack provided
            }
            let Some((rs, re, rpath)) = eps.iter().find(|(s, _, _)| *s == season) else {
                discard_staged(app, &cand.info_hash, &torrent_id).await;
                continue;
            };
            let probe_req = crate::store::AcquireRequest {
                imdb_id: imdb_id.to_string(),
                season: Some(*rs),
                episode: Some(*re),
                ..rec.request.clone()
            };
            match check_staged(
                app,
                StagedCandidate {
                    hash: &cand.info_hash,
                    torrent_id: &torrent_id,
                    fresh: &fresh,
                    corrections: &corrections,
                },
                rpath,
                MediaKind::Series,
                tmdb_id,
                (Some(*rs), Some(*re)),
                &probe_req,
            )
            .await
            {
                Ok(()) => {}
                Err(StagedReject::NextCandidate(reason)) => {
                    debug!(
                        "upgrade: tmdb {} s{} pack candidate {} not adopted: {}",
                        tmdb_id, season, cand.info_hash, reason
                    );
                    continue;
                }
                // No verdict (TMDB unreachable): not blacklisted; defer the pack to a later tick.
                Err(StagedReject::TitleUnavailable) => return PackCorrection::Deferred,
                // A deferred probe (a CDN fetch that failed transiently) is not held against the
                // candidate. Like a failed add or an uncached pack, it moves on to the next
                // candidate pack, which is staged and probed afresh (the movie path defers the
                // title instead, and the per-episode path moves on to the next episode).
                Err(StagedReject::ProbeDeferred) => continue,
            }
            let base_req = crate::store::AcquireRequest {
                imdb_id: imdb_id.to_string(),
                ..rec.request.clone()
            };
            // `provides` is every episode the replacement holds (it is single-season, checked
            // above), extras included: `provides` never moves a slot, and leaving an extra out would
            // make `monitor_episodes` treat it as unowned and acquire a duplicate single.
            let mut provides: Vec<(u32, u32)> = eps.iter().map(|(s, e, _)| (*s, *e)).collect();
            provides.sort_unstable();
            provides.dedup();
            if record_staged(
                app,
                &cand.info_hash,
                &torrent_id,
                TitleCopy {
                    request: base_req,
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Verified,
                    provides,
                    quality: Some(cand_q.clone()),
                },
            )
            .await
            .is_err()
            {
                return PackCorrection::Deferred; // rolled back; reconsider the pack next tick
            }
            // Repoint only the old pack's episodes whose slot it serves (or that have none) — a slot
            // already serving another owned copy (e.g. a better single adopted by phase (a)) keeps
            // it; the old pack's prune doesn't touch that copy.
            let mut slot_files: Vec<(String, String)> = Vec::new();
            for (s, e, p) in eps.iter().filter(|(_, e, _)| need_set.contains(e)) {
                let slot = crate::store::episode_slot(tmdb_id, *s, *e);
                let served_elsewhere = app
                    .store
                    .get_selection(slot.clone())
                    .await
                    .is_some_and(|sel| !sel.hash.eq_ignore_ascii_case(pack_hash));
                if !served_elsewhere {
                    slot_files.push((slot, p.clone()));
                }
            }
            match apply_upgrade(
                app,
                StagedUpgrade {
                    hash: cand.info_hash.clone(),
                    torrent_id: torrent_id.clone(),
                    slot_files,
                },
                PrunePlan::Replaced(ReplacedPrune {
                    title: (MediaType::Show, tmdb_id),
                    replaced: vec![pack_hash.clone()],
                    config: app.config.clone(),
                }),
                idle_window,
            )
            .await
            {
                Ok(()) => {
                    info!(
                        "upgrade: tmdb {} s{} pack corrected to within-ceiling {}",
                        tmdb_id, season, cand.info_hash
                    );
                    adopted.push((cand.info_hash.clone(), torrent_id));
                    break; // one correction per pack per tick
                }
                // The old pack left the account during the pass: the replacement was rolled back
                // and there is nothing left to correct → the next pack.
                Err(SwapSkip::Gone(reason)) => {
                    debug!(
                        "upgrade: tmdb {} s{} pack {}: {}",
                        tmdb_id, season, pack_hash, reason
                    );
                    break;
                }
                // A post-stage defer: a listing failure or a mid-stage read rolled the staged pack
                // back, a failed selection write kept it owned (possibly with some slots repointed;
                // the old pack stays), or the staged pack's record no longer stood (nothing
                // pruned). Each must propagate so the caller leaves the round-robin cursor
                // unstamped and this pack is reconsidered next tick — NOT swallowed as a false
                // "pack corrected".
                Err(SwapSkip::Deferred(_)) => return PackCorrection::Deferred,
            }
        }
    }
    PackCorrection::Done // completed the pass without a mid-tick defer
}

/// How [`correct_over_ceiling_packs`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackCorrection {
    /// Completed, whether or not a pack was corrected.
    Done,
    /// Deferred mid-tick: the caller leaves the round-robin cursor unstamped.
    Deferred,
    /// The provider is busy ([`UpgradeSkip::Busy`]): end the pass.
    Busy,
}

/// The per-singleton-episode upgrade (a) + pack-served-episode upgrade (a2) +
/// over-ceiling-pack-correction (b) body of `try_upgrade_show`, WITHOUT the TMDB-driven
/// consolidation tail (c) — split out so it is unit-testable fully offline, mirroring the
/// `try_consolidate_show` / `consolidate_show_seasons` split below. A per-candidate `NoChange`
/// falls through to the next candidate, and a transient failure on one episode (a scrape, an add,
/// a deferred probe) moves on to the next episode; but a DEFERRAL — a player reading a copy one of
/// its swaps would change ([`being_read`], in the per-episode loops or in
/// `correct_over_ceiling_packs`), or a post-stage `apply_upgrade` step failing (a provider-listing
/// fetch, a `put_selection` write, or the staged copy's record no longer standing) — stops all
/// further show work this tick.
///
/// Returns [`ShowEpisodePass::deferred`] on such a deferral. The caller then signals `Deferred`
/// so the round-robin cursor is NOT stamped and the skipped work is reconsidered next tick (rather
/// than waiting a full cursor wrap). A staging add that finds the provider busy
/// ([`UpgradeSkip::Busy`]) stops the show work too and returns [`ShowEpisodePass::busy`]; the
/// caller then ends the pass without consolidating. Either way it also returns what the phases
/// adopted, for consolidation.
async fn upgrade_show_episodes_and_packs(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    idle_window: Duration,
) -> ShowEpisodePass {
    // The show's copies, from the records: only the files placed on its episodes count.
    let ShowCopies { owned, records } = show_copies(app, tmdb_id, group_hashes).await;
    // Torrentio is IMDB-keyed: without an id anywhere in the group there is nothing to scrape.
    // Consolidation performs the identical check independently, so it self-skips too. Not a
    // deferral — there is no work to reconsider.
    let Some(imdb_id) = group_imdb_id(app, MediaKind::Series, tmdb_id, group_hashes).await else {
        return ShowEpisodePass::default();
    };
    // What phases (a), (a2) and (b) adopted / found to be no single so far this tick.
    let mut tick = EpisodeTick::default();

    // (a) Per-singleton-episode upgrade/downgrade.
    let ceiling = app.config.acquisition.prefs.max_resolution.height();
    // Settled singletons only. A `Pending` record is `observe`'s: still downloading (its
    // acquire-time quality says `cached: false`, against which ANY cached release — of any
    // resolution — reads as an upgrade) or unchecked, and a Pending pack acquired for one episode
    // lists only that episode until it resolves. Swapping it would delete the download.
    for (hash, rec) in owned
        .iter()
        .filter(|(_, r)| r.provides.len() == 1 && r.status == OwnedStatus::Verified)
    {
        // One search per episode: a waiting switch stops the show work before the next one.
        if move_waits(app) {
            return ShowEpisodePass {
                busy: true,
                adopted: tick.adopted,
                ..Default::default()
            };
        }
        let (season, episode) = rec.provides[0];
        // The singleton at its file's quality for the episode (`episode_quality`). No recorded
        // quality → unknown, the lowest: any known cached candidate improves on it.
        let q = episode_quality(
            rec,
            records.get(&hash.to_ascii_lowercase()),
            tmdb_id,
            (season, episode),
        )
        .unwrap_or_else(QualitySummary::unknown);
        // Corrective-downgrade guard, mirroring the movie path's `served_slot_is_retained_over_ceiling`:
        // this per-episode upgrade baselines on the SINGLETON's own quality, not on what the episode
        // slot currently serves. If this singleton is within-ceiling (so any adopted candidate is
        // rated `Improvement::Upgrade`, bypassing the downgrade gate) yet the slot points at a
        // separate retained OVER-ceiling copy (e.g. a co-providing pack, ALLOW_RESOLUTION_DOWNGRADE
        // off), repointing the slot to the singleton's "upgrade" would move the SERVED resolution
        // DOWN — a corrective downgrade the contract reserves for the gated path. Skip this episode.
        // (Rare — it needs owning BOTH a within-ceiling singleton AND an over-ceiling pack for the
        // same episode with the slot on the pack — but no longer left unguarded.)
        if q.resolution <= ceiling
            && served_slot_is_retained_over_ceiling(
                app,
                &crate::store::episode_slot(tmdb_id, season, episode),
                MediaKind::Series,
                tmdb_id,
                group_hashes,
            )
            .await
        {
            debug!(
                "upgrade: tmdb {} s{}e{} served copy is over-ceiling and retained; not repointing (corrective downgrade gated off)",
                tmdb_id, season, episode
            );
            continue;
        }
        // The swap repoints the episode slot, so judge candidates against what the slot SERVES too:
        // when it points at another owned copy of this show (e.g. a better pack that also provides
        // the episode, or a copy adopted for it earlier this tick from a duplicate singleton), the
        // baseline is the better of the two (`best_quality`: known before unknown, then effective
        // score): the singleton at its file for the episode (`episode_copy`), and the other copy at
        // the file the slot names (`slot_copy`), each as dedup and the selection repoint rank it.
        // Otherwise a candidate that beats only this singleton — any known one, when the singleton
        // is unknown — would move the slot off a better copy.
        let served_other: Option<(String, String)> = app
            .store
            .get_selection(crate::store::episode_slot(tmdb_id, season, episode))
            .await
            .filter(|sel| !sel.hash.eq_ignore_ascii_case(hash))
            .and_then(|sel| {
                group_hashes
                    .iter()
                    .chain(tick.adopted.iter().map(|(h, _)| h))
                    .find(|h| h.eq_ignore_ascii_case(&sel.hash))
                    .map(|h| (h.clone(), sel.file_path))
            });
        let mut baseline = Vec::with_capacity(2);
        if let Some(copy) = episode_copy(app, hash, tmdb_id, (season, episode)).await {
            baseline.push(copy.quality);
        }
        if let Some((other, path)) = &served_other {
            if let Some(copy) = slot_copy(app, other, tmdb_id, path).await {
                baseline.push(copy.quality);
            }
        }
        let q = if served_other.is_some() {
            best_quality(&app.config.acquisition.prefs, baseline.iter().cloned()).unwrap_or(q)
        } else {
            q
        };
        let req = crate::store::AcquireRequest {
            imdb_id: imdb_id.clone(),
            season: Some(season),
            episode: Some(episode),
            ..rec.request.clone()
        };
        // COST NOTE: this issues ONE scraper call per owned singleton episode per tick (not bounded by
        // UPGRADE_BUDGET_PER_TICK, which counts titles). A heavily-scattered season held as N
        // never-consolidated singletons produces an N-scrape burst for one title; the shared rate
        // limiter absorbs it (it's paced, not an error), but it dominates that title's tick until
        // consolidation folds the singletons into a pack.
        let mut raws = match app
            .scraper
            .find(&imdb_id, MediaKind::Series, Some(season), Some(episode))
            .await
        {
            Ok(r) => r,
            Err(_) => continue, // transient; other episodes/packs/consolidation still run this tick
        };
        // A stream named as a season pack can never be adopted here (`is_pack_stream`).
        raws.retain(|c| !is_pack_stream(c));
        let Ok(mut ranked) = rank_changes(
            app,
            MediaKind::Series,
            tmdb_id,
            &raws,
            &q,
            group_hashes,
            &req,
        )
        .await
        else {
            return ShowEpisodePass {
                deferred: true,
                adopted: tick.adopted,
                ..Default::default()
            };
        };
        // An over-ceiling singleton baselines the slot even when the copy the slot serves is a
        // within-ceiling one of unknown quality: the slot must not move below that copy.
        drop_downgrades_below(&mut ranked, ceiling_floor(ceiling, baseline));
        // Ruling 29: no candidate is staged that dedup would remove again once rule 40 has kept
        // the singleton.
        if !ranked.is_empty() {
            let kept = kept_after_swap(
                app,
                &(MediaType::Show, tmdb_id),
                std::slice::from_ref(hash),
                Replacing::Episodes(&[(season, episode)]),
            )
            .await;
            ranked.retain(|(cand, _)| {
                kept.worth_staging(tmdb_id, cand, &app.config.acquisition.prefs)
            });
        }
        let target = EpisodeTarget {
            req: &req,
            season,
            episode,
            baseline: &q,
            supersede: EpisodeSupersede::Singleton(hash),
        };
        match upgrade_episode_slot(app, tmdb_id, target, ranked, idle_window, &mut tick).await {
            EpisodeUpgrade::Deferred => {
                return ShowEpisodePass {
                    deferred: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            }
            EpisodeUpgrade::Busy => {
                return ShowEpisodePass {
                    busy: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            }
            EpisodeUpgrade::Swapped | EpisodeUpgrade::Unchanged => {}
        }
    }

    // (a2) Episodes served from a WITHIN-ceiling multi-episode pack (e.g. an SD/foreign-dub pack
    // grabbed on an air date while the season's other episodes are better singletons). Each episode
    // whose selection slot points at the pack is re-scored against the quality of the pack's file
    // for that episode (`episode_quality`, as dedup ranks it) and, on a
    // better cached TRUE singleton at the same-or-better source tier AND resolution
    // ([`pack_split_no_regression`] — consolidation's no-regression test; with phase (a) never
    // dropping a single's tier at the same resolution, consolidation doesn't fold the split pack
    // back while it reads the singles as this phase judged them, bar the returns
    // `pack_split_no_regression` names), swapped exactly like phase (a). The pack itself is pruned
    // only on the repoint that leaves it serving no slot AND with every episode it provides held
    // by another owned record
    // that is PRESENT on the provider (`PackPrune::resolve`, decided inside
    // `apply_upgrade` against the swap's own listing), and only when rule 40 lets it go
    // (`prunable_after_swap`); otherwise it is kept. Over-ceiling packs are
    // phase (b)'s. A served episode whose file is above the ceiling is not searched: no single
    // within the ceiling passes `pack_split_no_regression` against it. Sample-first
    // cost bound: the other served episodes are taken worst file first, so when the sample, the
    // first of them, yields no improving candidate (or its scrape fails), the rest of that pack,
    // whose files all rank at least as high, is skipped this visit — one scrape per unimprovable
    // pack, not one per episode it serves — bar the episodes whose file one of the sample's own
    // results would improve, which are searched: files each better on a different axis rank in no
    // order that lets the sample stand for them. A stream whose torrent name says it is a
    // pack (a season token and no episode, a range, several codes: `is_pack_stream`) is dropped
    // before ranking, as in phase (a): this phase takes true singles only. One whose name doesn't
    // say so but which stages as no single is staged at most once per tick
    // (`EpisodeTick::not_singles`) and counts as no improving candidate from then on, so a pack
    // whose sample improves only on such packs is skipped the same way: one scrape and at most one
    // staging, never adopted.
    for (pack_hash, rec) in owned
        .iter()
        .filter(|(_, r)| r.provides.len() > 1 && r.status == OwnedStatus::Verified)
    {
        // No recorded quality → unknown on both axes, the lowest (see `pack_split_no_regression`).
        let pack_q = rec.quality.clone().unwrap_or_else(QualitySummary::unknown);
        if pack_q.resolution > ceiling {
            continue; // over-ceiling → pack correction (b)
        }
        let pack_record = records.get(&pack_hash.to_ascii_lowercase());
        // Read the pack's slots NOW (not at tick start): phase (a) above may already have moved one.
        // A swap below reads them again when it judges the pack's prune (`PackSwap::coverage`).
        let mut served_by: std::collections::HashMap<(u32, u32), String> =
            std::collections::HashMap::new();
        for &(s, e) in &rec.provides {
            if let Some(sel) = app
                .store
                .get_selection(crate::store::episode_slot(tmdb_id, s, e))
                .await
            {
                served_by.insert((s, e), sel.hash);
            }
        }
        // Each episode the pack serves, at the quality the pack's file for it is served at
        // (`episode_quality`, as dedup judges it): a pack's files need not share one quality, and
        // the pack's own is its largest file's as recorded. One whose file is above the ceiling is
        // not searched, since no single within the ceiling passes `pack_split_no_regression`
        // against it; the rest go worst file first (by that quality's rank, the file's
        // `selection::served_rank`, then episode order), so the sample stands for the episodes
        // after it.
        let mut served: Vec<((u32, u32), QualitySummary)> = Vec::new();
        for (&(season, episode), hash) in &served_by {
            if !hash.eq_ignore_ascii_case(pack_hash) {
                continue;
            }
            let q = episode_quality(rec, pack_record, tmdb_id, (season, episode))
                .unwrap_or_else(QualitySummary::unknown);
            if q.resolution > ceiling {
                debug!(
                    "upgrade: tmdb {} pack {} s{}e{} file is above the ceiling; no single may replace it here",
                    tmdb_id, pack_hash, season, episode
                );
                continue;
            }
            served.push(((season, episode), q));
        }
        served.sort_by_key(|(episode, q)| (release::quality_rank(Some(q)), *episode));
        // Set when the sample's results improve nothing of the sample: the other episodes whose
        // file one of those same results would improve, the only ones still searched this visit.
        let mut worth_searching: Option<std::collections::HashSet<(u32, u32)>> = None;
        for (i, ((season, episode), q)) in served.iter().cloned().enumerate() {
            if worth_searching
                .as_ref()
                .is_some_and(|worth| !worth.contains(&(season, episode)))
            {
                continue;
            }
            if move_waits(app) {
                return ShowEpisodePass {
                    busy: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            }
            let req = crate::store::AcquireRequest {
                imdb_id: imdb_id.clone(),
                season: Some(season),
                episode: Some(episode),
                ..rec.request.clone()
            };
            let raws = match app
                .scraper
                .find(&imdb_id, MediaKind::Series, Some(season), Some(episode))
                .await
            {
                Ok(mut raws) => {
                    // Nor here can a stream named as a season pack (`is_pack_stream`).
                    raws.retain(|c| !is_pack_stream(c));
                    raws
                }
                Err(_) => Vec::new(), // transient; treated as "nothing better" for this episode
            };
            let Ok(ranked) = pack_split_candidates(
                app,
                tmdb_id,
                &raws,
                &q,
                group_hashes,
                &req,
                &tick.not_singles,
            )
            .await
            else {
                return ShowEpisodePass {
                    deferred: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            };
            if ranked.is_empty() {
                if i == 0 {
                    // No one order makes the sample stand for files that are each better on a
                    // different axis, so the sample's own results are judged against every other
                    // file the pack serves before the pack is given up, with no further scrape.
                    // Each result is judged as a release of the other file's episode, so one a
                    // person corrected away from that episode promises nothing there.
                    let mut worth = std::collections::HashSet::new();
                    for (other, other_q) in &served[1..] {
                        let other_req = crate::store::AcquireRequest {
                            season: Some(other.0),
                            episode: Some(other.1),
                            ..req.clone()
                        };
                        let Ok(improving) = pack_split_candidates(
                            app,
                            tmdb_id,
                            &raws,
                            other_q,
                            group_hashes,
                            &other_req,
                            &tick.not_singles,
                        )
                        .await
                        else {
                            return ShowEpisodePass {
                                deferred: true,
                                adopted: tick.adopted,
                                ..Default::default()
                            };
                        };
                        if !improving.is_empty() {
                            worth.insert(*other);
                        }
                    }
                    if worth.is_empty() {
                        debug!(
                            "upgrade: tmdb {} pack {} s{}e{} (sample) has no improving candidate, nor one for another file of the pack; skipping the rest of the pack this visit",
                            tmdb_id, pack_hash, season, episode
                        );
                        break;
                    }
                    let mut promised: Vec<(u32, u32)> = worth.iter().copied().collect();
                    promised.sort_unstable();
                    debug!(
                        "upgrade: tmdb {} pack {} s{}e{} (sample) has no improving candidate; searching only the episodes its results would improve: {:?}",
                        tmdb_id, pack_hash, season, episode, promised
                    );
                    worth_searching = Some(worth);
                }
                continue;
            }
            // The sample's candidates, to tell after staging whether they all turned out to be no
            // single (a season pack Torrentio lists under every episode query).
            let sample: Vec<String> = if i == 0 {
                ranked
                    .iter()
                    .map(|(cand, _)| cand.info_hash.to_ascii_lowercase())
                    .collect()
            } else {
                Vec::new()
            };
            let target = EpisodeTarget {
                req: &req,
                season,
                episode,
                baseline: &q,
                supersede: EpisodeSupersede::Pack {
                    hash: pack_hash,
                    provides: &rec.provides,
                },
            };
            match upgrade_episode_slot(app, tmdb_id, target, ranked, idle_window, &mut tick).await {
                EpisodeUpgrade::Deferred => {
                    return ShowEpisodePass {
                        deferred: true,
                        adopted: tick.adopted,
                        ..Default::default()
                    };
                }
                EpisodeUpgrade::Busy => {
                    return ShowEpisodePass {
                        busy: true,
                        adopted: tick.adopted,
                        ..Default::default()
                    };
                }
                // The pack prune read the slots afresh; the next episode's will too.
                EpisodeUpgrade::Swapped => {}
                // Every improving candidate the sample had was no single: the same packs top the
                // other episodes' queries, so skip the rest of the pack as for an unimprovable one.
                EpisodeUpgrade::Unchanged
                    if !sample.is_empty()
                        && sample.iter().all(|h| tick.not_singles.contains(h)) =>
                {
                    debug!(
                        "upgrade: tmdb {} pack {} s{}e{} (sample) improves only on packs; skipping the rest of the pack this visit",
                        tmdb_id, pack_hash, season, episode
                    );
                    break;
                }
                EpisodeUpgrade::Unchanged => {}
            }
        }
    }

    // (b) Over-ceiling pack correction (flag-gated): replace a pack above the ceiling with a
    // within-ceiling cached full-season replacement that covers the SAME episodes; keeps the pack
    // when no conforming replacement exists (sole-copy safety). The per-episode loops above return
    // early on a mid-tick defer, so reaching here means they completed; propagate the pack pass's own
    // defer signal (equivalent to `episode_deferred || pack_deferred` with episode_deferred=false).
    // Its candidate exclusion is every hash the show owns NOW (re-read: singles adopted above, or a
    // record added concurrently), not just the tick-start snapshot. Its per-candidate owned-hash
    // skip already covers these; the exclusion drops them before they are scored.
    let mut exclude: Vec<String> = group_hashes.to_vec();
    exclude.extend(current_show_hashes(app, tmdb_id).await);
    let ended = correct_over_ceiling_packs(
        app,
        tmdb_id,
        &owned,
        &exclude,
        &imdb_id,
        idle_window,
        &mut tick.adopted,
    )
    .await;
    ShowEpisodePass {
        deferred: ended == PackCorrection::Deferred,
        busy: ended == PackCorrection::Busy,
        adopted: tick.adopted,
    }
}

/// What the per-episode and pack phases of one show visit did
/// ([`upgrade_show_episodes_and_packs`]).
#[derive(Default)]
struct ShowEpisodePass {
    /// A mid-tick deferral stopped the show work: the caller leaves the cursor unstamped.
    deferred: bool,
    /// A staging add found the provider busy ([`UpgradeSkip::Busy`]): the show work stopped, and
    /// the caller ends the pass (cursor unstamped) without consolidating.
    busy: bool,
    /// `(hash, torrent id)` of every copy adopted this visit: singles by phases (a) and (a2)
    /// ([`EpisodeTick::adopted`]), replacement packs by pack correction (b). Consolidation runs
    /// next in the same visit and may fold one of them into a season pack while the provider
    /// listing still lacks it (TorBox lags an add); it then counts the copy as present and prunes
    /// it by that id ([`prune_behind_staged`]).
    adopted: Vec<(String, String)>,
}

/// Show dispatch target for `run_upgrade_once`: per-episode upgrade/downgrade (singletons, then
/// episodes served from a within-ceiling pack) + over-ceiling pack correction
/// (`upgrade_show_episodes_and_packs`), then full-season consolidation (`try_consolidate_show`).
///
/// If the per-episode/pack phase deferred mid-tick, return `Deferred` REGARDLESS of consolidation's
/// own result, so `run_upgrade_once` leaves the round-robin cursor unstamped and the skipped
/// episodes/pack-correction are reconsidered next tick rather than waiting a full cursor wrap (a
/// `NoChange`/`Ok` from a scatter-free consolidation would otherwise stamp it). When the phase did
/// NOT defer, propagate consolidation's own `Result`. Consolidation is SKIPPED (its TMDB +
/// per-season scrapes would be wasted) when the phase deferred AND a copy of the show is still being
/// read — consolidation's own read check would discard the work anyway; a defer for another reason
/// (e.g. a transient listing failure) still lets consolidation run. When a staging add of the phase
/// found the provider busy ([`ShowEpisodePass::busy`]), it returns `Busy` before consolidating,
/// which ends the pass: consolidation's pack adds would be queued too.
async fn try_upgrade_show<A, AFut>(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    absent: &[String],
    idle_window: Duration,
    fetch_aired: &A,
) -> Result<(), UpgradeSkip>
where
    A: Fn(u64) -> AFut,
    AFut: Future<Output = crate::tasks::AiredEpisodes>,
{
    let ShowEpisodePass {
        deferred,
        busy,
        adopted,
    } = upgrade_show_episodes_and_packs(app, tmdb_id, group_hashes, idle_window).await;
    // A busy provider would queue consolidation's pack adds too: end the pass here.
    if busy {
        return Err(UpgradeSkip::Busy(
            "a staging add found the provider busy".into(),
        ));
    }
    // If the episode/pack phase deferred because a copy of the show is being read, consolidation's
    // own read check would most likely discard its swap/prune too — so skip its network calls
    // (aired-episode lookup + per-season scrapes) rather than issuing them to throw the result away.
    if deferred
        && being_read(
            app,
            &copies_serving(app, MediaKind::Series, tmdb_id, None).await,
            idle_window,
        )
        .await
    {
        return Err(UpgradeSkip::Deferred(
            "show per-episode/pack upgrade deferred mid-tick (a copy is being read); skipping consolidation"
                .into(),
        ));
    }
    // Re-derive the CURRENT group membership from the store before consolidation. The per-episode
    // phase above can stage a NEW hash and prune the OLD singleton within THIS tick, so the
    // tick-start `group_hashes` snapshot is stale: consolidating against it would miss a
    // just-upgraded episode (invisible to consolidation's no-regression gate → a lower-quality pack
    // silently regresses it, and the freshly-staged higher-quality copy is orphaned → later deleted
    // by dedup). Feeding consolidation the fresh set makes `season_owned_quality` see the upgraded
    // episode, so the no-regression gate correctly rejects a lower-quality pack. What the phase
    // adopted goes along, so a copy the provider listing doesn't show yet is pruned by its id.
    let fresh_hashes = current_show_hashes(app, tmdb_id).await;
    let consolidated = try_consolidate_show(
        app,
        tmdb_id,
        &fresh_hashes,
        absent,
        &adopted,
        idle_window,
        fetch_aired,
    )
    .await;
    if deferred {
        return Err(UpgradeSkip::Deferred(
            "show per-episode/pack upgrade deferred mid-tick".into(),
        ));
    }
    consolidated
}

/// Re-derive the CURRENT owned hashes for a show group `(Series, tmdb_id)` from the store, lowercased.
/// Used to refresh the consolidation view after the per-episode upgrade phase mutates the group's
/// membership within a tick (see [`try_upgrade_show`]). Filters by `MediaKind::Series` so a movie
/// sharing the numeric `tmdb_id` is never folded into the show's set.
async fn current_show_hashes(app: &AppState, tmdb_id: u64) -> Vec<String> {
    app.store
        .all_copies()
        .await
        .into_iter()
        .filter(|(_, rec)| rec.request.tmdb_id == tmdb_id && rec.request.kind == MediaKind::Series)
        .map(|(hash, _)| hash.to_ascii_lowercase())
        .collect()
}

/// Consolidate a show's scattered per-episode torrents into a full-season CACHED pack, season by
/// season. Non-destructive: a pack that fails any gate (not cached / above the resolution ceiling /
/// not a full season / a quality regression / wrong title) is deleted and the scattered episodes
/// keep their selection untouched. The idle gate drops the staged pack on defer (no dangling stage).
/// `fetch_aired` yields the show's aired `(season, episode)` set and whether the lookup was complete
/// (`tasks::aired_episodes` in production); it is called only when a season is held as scattered
/// singles. `absent` are the show's copies the pass's listing lacked: never consolidated, pruned or
/// counted, though, as part of `group_hashes`, never staged either. `adopted` are the copies the
/// visit's earlier phases adopted ([`ShowEpisodePass::adopted`]).
async fn try_consolidate_show<A, AFut>(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    absent: &[String],
    adopted: &[(String, String)],
    idle_window: Duration,
    fetch_aired: &A,
) -> Result<(), UpgradeSkip>
where
    A: Fn(u64) -> AFut,
    AFut: Future<Output = crate::tasks::AiredEpisodes>,
{
    // The show's copies that are in the account, from the records: only the files placed on its
    // episodes count.
    let present: Vec<String> = group_hashes
        .iter()
        .filter(|h| !absent.iter().any(|a| a.eq_ignore_ascii_case(h)))
        .cloned()
        .collect();
    let copies = show_copies(app, tmdb_id, &present).await;
    let owned = &copies.owned;
    // A representative request (for imdb id + metadata): prefer an owned record that actually has a
    // non-empty IMDB id (a mixed group's first record may be an empty-imdb mirror — see scrape_sample).
    let Some(sample) = scrape_sample(owned) else {
        return Err(UpgradeSkip::NoChange("no owned records".into()));
    };
    // Torrentio is IMDB-keyed: a show whose IMDB id never resolved in ANY owned copy can't be
    // scraped for a consolidation pack, so skip before the TMDB aired-episode lookup + per-season
    // scrapes rather than issuing fruitless empty-key requests each tick.
    if sample.request.imdb_id.is_empty() {
        return Err(UpgradeSkip::NoChange(
            "no imdb id; cannot scrape for consolidation".into(),
        ));
    }
    // Only a season with a single-episode record and at least two owned records supplying it, packs
    // included, can be consolidated (`season_has_scatter`, which `consolidate_show_seasons` checks
    // too), so a show held as packs alone — most of them — skips the aired-episode lookup (one TMDB
    // request per season) altogether.
    let scattered = owned
        .iter()
        .filter(|(_, r)| r.provides.len() == 1)
        .any(|(_, r)| season_has_scatter(owned, r.provides[0].0));
    if !scattered {
        return Ok(());
    }
    // Per-season completeness is enough here: a season only ever proceeds below when its
    // `season_aired` is non-empty, which means that season's air-date lookup succeeded — so
    // consolidation never prunes against a season whose aired set is unknown.
    let aired = fetch_aired(tmdb_id).await;
    // A complete lookup listing no aired regular episode (only specials, no air dates yet, only
    // future episodes, or a mismatched id) leaves nothing to consolidate into: the visit is done
    // (`NoChange` stamps the cursor). Only a failed lookup with nothing known defers, in
    // `consolidate_show_seasons`.
    if aired.complete && aired.pairs.is_empty() {
        return Err(UpgradeSkip::NoChange(
            "TMDB lists no aired regular episode".into(),
        ));
    }
    consolidate_show_seasons(
        app,
        tmdb_id,
        group_hashes,
        &copies,
        &aired.pairs,
        adopted,
        idle_window,
    )
    .await
}

/// The post-aired-lookup body of [`try_consolidate_show`]: given the show's copies already read,
/// with the record each was read from (`copies`, [`show_copies`]: the records give each owned
/// episode its own file's quality), and its aired-episode set, consolidate each
/// scattered season into a
/// full-season cached pack. Split out from `try_consolidate_show` (which resolves the aired set
/// through its injected lookup) so the staging → record → repoint → prune orchestration can be
/// driven with an aired set directly. `adopted` holds `(hash, torrent id)` of the copies the
/// visit's earlier phases adopted ([`ShowEpisodePass::adopted`]): each counts as present, and is
/// pruned by its id when the listing doesn't show it yet. A copy the new pack supersedes is pruned
/// only when rule 40 lets it go ([`prunable_after_swap`]); its slots move either way. From a
/// season's post-stage read check to the last delete of its prune it holds
/// `AppState::redundant_removal` (ruling 27), as [`apply_upgrade`] does for a swap.
async fn consolidate_show_seasons(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    copies: &ShowCopies,
    aired: &[(u32, u32)],
    adopted: &[(String, String)],
    idle_window: Duration,
) -> Result<(), UpgradeSkip> {
    let ShowCopies { owned, records } = copies;
    // A representative request (for imdb id + metadata): prefer an owned record that actually has a
    // non-empty IMDB id (a mixed group's first record may be an empty-imdb mirror — see scrape_sample).
    let Some(sample) = scrape_sample(owned) else {
        return Err(UpgradeSkip::NoChange("no owned records".into()));
    };

    // Seasons currently held as SCATTERED single-episode torrents (provides.len()==1).
    let mut seasons: Vec<u32> = owned
        .iter()
        .filter(|(_, r)| r.provides.len() == 1)
        .map(|(_, r)| r.provides[0].0)
        .collect();
    seasons.sort_unstable();
    seasons.dedup();

    // We have scattered episodes to consolidate but TMDB returned no aired episodes — almost
    // certainly a transient air-date lookup failure (`aired_episodes` swallows TMDB errors as empty).
    // Defer rather than stamp the cursor (which would skip this show for a full cursor wrap on a daily
    // job), mirroring the movie path's transient-failure handling.
    if !seasons.is_empty() && aired.is_empty() {
        return Err(UpgradeSkip::Deferred(
            "aired-episode lookup empty (likely transient TMDB failure)".into(),
        ));
    }

    // Fetch the per-title blacklist ONCE and test membership in memory (mirrors `rank_changes`),
    // rather than one awaited redb read per ranked candidate across every season.
    let blacklist = app
        .store
        .blacklisted_hashes_for(MediaKind::Series, tmdb_id)
        .await;
    let corrected_away = corrected_away_from(app, MediaKind::Series, tmdb_id).await?;
    for season in seasons {
        // One search per season: a waiting switch stops the pass before the next one. A season
        // consolidated already is recorded and stays.
        if move_waits(app) {
            return Err(UpgradeSkip::Busy(MOVE_WAITS.into()));
        }
        let season_aired = crate::tasks::season_aired(aired, season);
        if season_aired.is_empty() {
            continue;
        }
        // Already a full-season pack owned for this season? (any hash whose provides covers it)
        let already_pack = owned.iter().any(|(_, r)| {
            let eps: Vec<u32> = r
                .provides
                .iter()
                .filter(|(s, _)| *s == season)
                .map(|(_, e)| *e)
                .collect();
            season_aired.iter().all(|e| eps.contains(e)) && r.provides.len() > 1
        });
        if already_pack {
            continue;
        }

        // Consolidation only makes sense when there are ≥2 owned records to MERGE for this season.
        // With a single owned record (e.g. a one-aired-episode season held as a singleton), adopting
        // an equal-quality single-episode "pack" is a lateral move, not a consolidation — and because
        // the no-regression gate is `>=` (not a strict gain), two equal cached releases would swap
        // A→B→A every daily tick (add + 4 MB probe + delete + selection churn → spurious Jellyfin
        // re-notify). Require genuine scatter to merge. (Once episodes accumulate into ≥2 records the
        // season is consolidated; a single record is left for the acquisition path to fill.)
        if !season_has_scatter(owned, season) {
            continue;
        }
        // A `Pending` record supplying the season is `observe`'s (still downloading or unchecked):
        // leave the season alone until it settles rather than count it as scatter and prune it.
        if owned.iter().any(|(_, r)| {
            r.status == OwnedStatus::Pending && r.provides.iter().any(|(s, _)| *s == season)
        }) {
            continue;
        }

        // Per-episode owned quality across ALL records that supply an episode of this season (the
        // prune below supersedes any of them), each at its own file's; an unknown-quality
        // contributor is the lowest.
        let season_owned_q = season_owned_quality(owned, records, tmdb_id, season);
        // The copies consolidating this season repoints or prunes: those of its aired and owned
        // episodes.
        let mut season_eps: Vec<(u32, u32)> = season_aired.iter().map(|e| (season, *e)).collect();
        season_eps.extend(
            owned
                .iter()
                .flat_map(|(_, r)| r.provides.iter().copied())
                .filter(|(s, _)| *s == season),
        );
        let season_copies =
            copies_serving(app, MediaKind::Series, tmdb_id, Some(&season_eps)).await;

        // Scrape the season (episode 1 query returns season packs too).
        let raws = match app
            .scraper
            .find(
                &sample.request.imdb_id,
                MediaKind::Series,
                Some(season),
                Some(1),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // A scrape failure is transient → Deferred (don't stamp the cursor), matching the
                // movie path. Earlier seasons already consolidated this tick are durable; remaining
                // seasons are retried next tick (an already-consolidated season skips via already_pack).
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} scrape failed: {e}"
                )));
            }
        };
        // Try the CACHED, in-ceiling, not-owned candidate packs best first (the hard filters —
        // resolution ceiling, cam/telesync, dead seeders — are applied by `score()` inside the helper:
        // a pack above the ceiling would pass the no-regression check yet violate it, so it's excluded).
        let order = ordering_prefs(app, &sample.request);
        // Ruling 29, read for the season's first candidate that gets that far: the copies a
        // consolidation replaces, as far as they can be told before staging (each owned copy all of
        // whose episodes are aired ones of the season, which the pack must hold), and what dedup
        // would weigh the pack against once rule 40 has kept any of them.
        let mut kept: Option<KeptAfterSwap> = None;
        for r in rank_cached_pack_candidates(&raws, &order, group_hashes) {
            let hash = r.info_hash.to_ascii_lowercase();
            if blacklist.contains(&hash)
                || known_not_a_season_pack(app, tmdb_id, season, &r.info_hash)
                || corrected_away
                    .get(&hash)
                    .is_some_and(|away| refuses_season(away, season))
            {
                continue;
            }
            // `consolidation_target`'s no-regression half needs only the scraped quality: skip a
            // candidate below an owned episode's tier or resolution BEFORE staging it (e.g. the
            // lower-tier pack a season's singles were split from, or a single listed under the E1
            // query) instead of adding, polling and deleting it on every visit.
            let pack_quality = QualitySummary::of(&r, &app.config.acquisition.prefs);
            if !pack_no_regression(&pack_quality, &season_owned_q) {
                continue;
            }
            // Nor a hash recorded under another title, or only shown (`group_hashes` holds this
            // show's): staging would overwrite that record (as in `rank_changes`).
            if app.store.get_torrent(r.info_hash.clone()).await.is_some() {
                continue;
            }
            if kept.is_none() {
                let aired: Vec<(u32, u32)> = season_aired.iter().map(|e| (season, *e)).collect();
                let replaced: Vec<String> = owned
                    .iter()
                    .filter(|(_, rec)| {
                        !rec.provides.is_empty()
                            && rec
                                .provides
                                .iter()
                                .all(|(s, e)| *s == season && season_aired.contains(e))
                    })
                    .map(|(h, _)| h.clone())
                    .collect();
                let swapped = (MediaType::Show, tmdb_id);
                kept = Some(
                    kept_after_swap(app, &swapped, &replaced, Replacing::Episodes(&aired)).await,
                );
            }
            if kept
                .as_ref()
                .is_some_and(|kept| !kept.worth_staging(tmdb_id, &r, &app.config.acquisition.prefs))
            {
                continue;
            }

            // Pre-stage read check (mirrors the movie / per-episode / pack-correction paths): don't
            // add + select + probe (a 4 MB CDN fetch) a pack that the post-stage re-check would only
            // roll back because one of the season's copies is being read. This also short-circuits
            // the wasted staging when the per-episode phase already deferred this tick for the same
            // reason.
            if being_read(app, &season_copies, idle_window).await {
                return Err(UpgradeSkip::Deferred(
                    "a copy of the season is being read; skip consolidation staging".into(),
                ));
            }

            // Stage: add + select all videos + poll for the cached verdict (never adopt an uncached
            // pack: we never speculatively download a consolidation). A pack already in the provider
            // account is never staged (see `add_staging_candidate`); it, a failed add and an
            // uncached pack all move on to the next pack (the helper deletes what it added). A busy
            // provider would queue the next pack's add too, so it ends the pass.
            let corrections = staging_corrections(app, tmdb_id, &r.info_hash).await?;
            let StagedTorrent {
                torrent_id, fresh, ..
            } = match stage_and_await_cached(app, &r.info_hash, FileSelection::AllVideos).await {
                Ok(v) => v,
                Err(busy @ UpgradeSkip::Busy(_)) => return Err(busy),
                Err(_) => continue,
            };
            // (season, episode, path) of each selected video, as `observe` records them for the
            // same torrent: the release's corrections first, then the names, code-less pack files
            // under an explicit season included ([`crate::acquire::episode_files_as_corrected`]).
            let eps = crate::acquire::episode_files_as_corrected(&fresh, &corrections, tmdb_id);
            // Consolidation adopts a single-season pack only. A multi-season ("complete series") pack
            // would leave its other seasons recorded-as-owned but un-repointed/un-pruned — reject it
            // so provides/selection/prune stay consistent for the target season.
            if eps.iter().any(|(s, _, _)| *s != season) {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                remember_not_a_season_pack(app, tmdb_id, season, &r.info_hash);
                continue;
            }
            let pack_episodes: Vec<u32> = eps
                .iter()
                .filter(|(s, _, _)| *s == season)
                .map(|(_, e, _)| *e)
                .collect();

            let input = ConsolidationInput {
                aired_episodes: season_aired.clone(),
                owned_episode_quality: season_owned_q.clone(),
                pack_cached: true,
                pack_episodes: {
                    let mut v = pack_episodes.clone();
                    v.sort_unstable();
                    v.dedup();
                    v
                },
                pack_quality,
            };
            if !consolidation_target(&input) {
                // Non-destructive: drop the staged pack. A pack missing an aired episode stays
                // missing it (its files never change), so it is never staged again. (The
                // no-regression half was already checked before staging.)
                discard_staged(app, &r.info_hash, &torrent_id).await;
                if !season_aired.iter().all(|e| input.pack_episodes.contains(e)) {
                    remember_not_a_season_pack(app, tmdb_id, season, &r.info_hash);
                }
                continue;
            }
            // Each episode at two files, each at its served quality, against the owned copies of
            // that episode: a release can tag more than its files do, and an episode can be listed
            // twice. One is the file its slot will name, its first in `eps`, which the library
            // plays: nothing later moves a slot between two files of one torrent. The other is the
            // file phase (a2) and dedup will read once the pack is placed, the largest on it
            // ([`staged_episode_quality`]). A pack judged by its release alone, or by one of the
            // two, would play a worse file than the copy it replaces, or be adopted here and split
            // again by phase (a2), visit after visit. Its files never change, so a pack that fails
            // is remembered for the season.
            let title = crate::torrents::HeldTitle {
                kind: MediaKind::Series,
                tmdb_id,
                ..crate::torrents::HeldTitle::from_request(&sample.request)
            };
            let slot_files = eps
                .iter()
                .filter(|(s, _, _)| *s == season)
                .map(|(_, e, path)| {
                    let served = served_quality(Some(&input.pack_quality), path)
                        .unwrap_or_else(QualitySummary::unknown);
                    (*e, served)
                });
            let read_files =
                staged_episode_quality(&fresh, title, &input.pack_quality, &corrections)
                    .into_iter()
                    .filter(|((s, _), _)| *s == season)
                    .map(|((_, e), served)| (e, served));
            let file_regresses = slot_files.chain(read_files).any(|(e, served)| {
                let owned_episode: Vec<(u32, QualitySummary)> = season_owned_q
                    .iter()
                    .filter(|(owned, _)| *owned == e)
                    .cloned()
                    .collect();
                !pack_no_regression(&served, &owned_episode)
            });
            if file_regresses {
                debug!(
                    "consolidate: tmdb {} s{} pack {}: a file reads below an owned copy of its episode; not adopted",
                    tmdb_id, season, r.info_hash
                );
                discard_staged(app, &r.info_hash, &torrent_id).await;
                remember_not_a_season_pack(app, tmdb_id, season, &r.info_hash);
                continue;
            }
            // Validate the show identity on a representative episode file, then apply the SAME
            // probe gate as acquisition on that representative episode before adopting. A pack with
            // no file in the season can't pass `consolidation_target`, but the adopt path below must
            // never be reachable without both gates, so it is dropped here too.
            let Some((es, ee, path)) = eps.iter().find(|(s, _, _)| *s == season) else {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                continue;
            };
            // Per-episode request so the probe's language check uses the right original_language.
            let probe_req = crate::store::AcquireRequest {
                season: Some(*es),
                episode: Some(*ee),
                ..sample.request.clone()
            };
            match check_staged(
                app,
                StagedCandidate {
                    hash: &r.info_hash,
                    torrent_id: &torrent_id,
                    fresh: &fresh,
                    corrections: &corrections,
                },
                path,
                MediaKind::Series,
                tmdb_id,
                (Some(*es), Some(*ee)),
                &probe_req,
            )
            .await
            {
                Ok(()) => {}
                Err(StagedReject::NextCandidate(reason)) => {
                    debug!(
                        "consolidate: tmdb {} s{} pack {} not adopted: {}",
                        tmdb_id, season, r.info_hash, reason
                    );
                    continue;
                }
                // No verdict (TMDB unreachable): not blacklisted. Consolidation stops for the rest
                // of the show and is retried on a later tick.
                Err(StagedReject::TitleUnavailable) => {
                    return Err(UpgradeSkip::Deferred(format!(
                        "s{season} title check unavailable (TMDB unreachable)"
                    )));
                }
                // A deferred probe (a CDN fetch that failed transiently) is not held against the
                // pack. Like a failed add or an uncached pack, it moves on to the next candidate
                // pack, which is staged and probed afresh; the deferred one is tried again on a
                // later visit.
                Err(StagedReject::ProbeDeferred) => continue,
            }
            // Fetch the provider listing for the prune BEFORE the idle gate, so there is NO network
            // round-trip between the idle check and the destructive repoint+prune below — a stream
            // starting in that window could otherwise have its old episode torrent deleted out from
            // under it. One wasted listing on a deferred tick is negligible for a daily job.
            // Distinguish a FETCH FAILURE from an empty account: an `unwrap_or_default()` empty would
            // make `prune_owned_hash_in` drop the old episode records while orphaning their still-
            // present torrents (re-adopted as duplicates). On `Err`, drop the staged pack (nothing is
            // recorded yet) and defer — mirrors the idle-defer below.
            let listing = match app.provider.get_torrents().await {
                Ok(l) => l,
                Err(_) => {
                    discard_staged(app, &r.info_hash, &torrent_id).await;
                    return Err(UpgradeSkip::Deferred(format!(
                        "s{season} provider listing unavailable; dropped staged pack"
                    )));
                }
            };
            let pack_eps_for_season: std::collections::HashSet<u32> = eps
                .iter()
                .filter(|(s, _, _)| *s == season)
                .map(|(_, e, _)| *e)
                .collect();
            // Every owned hash this pack fully supersedes for the season (pruned below when rule 40
            // lets it go): every episode such a copy provides is in this season and in the new
            // pack, so no held episode is left on a slot that isn't repointed. A copy with no
            // `provides` (files beside the show with no episode read, rule 42) is never one.
            let superseded: Vec<&(String, TitleCopy)> = owned
                .iter()
                .filter(|(h, rec)| {
                    !h.eq_ignore_ascii_case(&r.info_hash)
                        && !rec.provides.is_empty()
                        && rec
                            .provides
                            .iter()
                            .all(|(s, e)| *s == season && pack_eps_for_season.contains(e))
                })
                .collect();
            // The copies this consolidation replaces (the records it prunes, and what the season's
            // slots serve now) must still be in the account: `owned` holds the copies the pass's
            // listing showed, taken before it reached this show. If the user deleted all of them
            // since, the prune would read them as already gone and the season would come back as a
            // pack (see `apply_upgrade`). Drop the staged pack and move on to the next season. A
            // copy adopted earlier this visit counts as present even before the listing shows its
            // add (as for phase (a2)'s pack prune, `PackPrune::resolve`).
            let mut replaced: Vec<String> = superseded.iter().map(|(h, _)| h.clone()).collect();
            for (s, e, _) in eps.iter().filter(|(s, _, _)| *s == season) {
                if let Some(sel) = app
                    .store
                    .get_selection(crate::store::episode_slot(tmdb_id, *s, *e))
                    .await
                {
                    replaced.push(sel.hash);
                }
            }
            replaced.retain(|h| !h.eq_ignore_ascii_case(&r.info_hash));
            let adopted_now = replaced
                .iter()
                .any(|h| adopted.iter().any(|(a, _)| a.eq_ignore_ascii_case(h)));
            if !replaced.is_empty() && !any_listed(&replaced, &listing) && !adopted_now {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                debug!(
                    "consolidate: tmdb {} s{} copies left the provider account; dropped staged pack {}",
                    tmdb_id, season, r.info_hash
                );
                break;
            }
            // Ruling 27: consolidation's prune and dedup never judge at the same time. Held from
            // here, before the post-stage read check, to the end of this season's prune:
            // `prunable_after_swap` reads the records under it, and dedup reads them after these
            // deletes. Taken after the run gate (held for the whole pass), so that a wait for dedup
            // comes before the post-stage read check, and held across store reads and writes,
            // in-memory checks and the provider's deletes only.
            let _judging = app.redundant_removal.lock().await;
            // Read check. If one of the season's copies is being read, drop the staged pack (no
            // dangling stage) and retry on a later tick; consolidation re-stages cheaply (the pack
            // is cached).
            if being_read(app, &season_copies, idle_window).await {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} copy being read; dropped staged pack"
                )));
            }
            // Record the pack owned+verified with full-season provides, `Fetched`, BEFORE
            // the repoint+prune: on a failed write the pack is rolled back ([`record_staged`]) and,
            // like any consolidation deferral, consolidation is deferred for the rest of the show,
            // so the scattered episodes are never pruned against an unrecorded pack, and the next
            // tick stages it afresh.
            let provides: Vec<(u32, u32)> = eps.iter().map(|(s, e, _)| (*s, *e)).collect();
            record_staged(
                app,
                &r.info_hash,
                &torrent_id,
                TitleCopy {
                    request: crate::store::AcquireRequest {
                        season: Some(season),
                        episode: Some(1),
                        ..sample.request.clone()
                    }, // episode: Some(1) is a sentinel — the authoritative full-season set is in `provides`.
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Verified,
                    provides: provides.clone(),
                    quality: Some(QualitySummary::of(&r, &app.config.acquisition.prefs)),
                },
            )
            .await
            .map_err(|e| UpgradeSkip::Deferred(format!("s{season} {e}")))?;
            // Repoint every episode slot of this season to the pack. If any repoint fails to
            // persist, DEFER the prune below: deleting a scattered episode whose slot still points at
            // the old (about-to-be-deleted) hash would break that episode's playback. Nothing is lost
            // — every episode is still served by its (un-pruned) scattered hash, and the pack is
            // already recorded owned. NOTE: once the pack owned-record has persisted, `already_pack`
            // short-circuits this season on subsequent ticks, so consolidation does NOT re-run the
            // failed repoint; recovery of the now-redundant scattered records is via the
            // duplicate-dedup pass. (A put_selection failure is a rare redb-write/disk error.)
            // Unlike `apply_upgrade`, no "pack still owned?" check is needed before the repoint:
            // `record_staged` wrote the pack's record just above with no network call in between.
            let mut repoint_ok = true;
            for (s, e, path) in &eps {
                if *s != season {
                    continue;
                }
                if app
                    .store
                    .put_selection(
                        crate::store::episode_slot(tmdb_id, *s, *e),
                        crate::store::SelectionEntry {
                            hash: r.info_hash.clone(),
                            file_path: path.clone(),
                        },
                    )
                    .await
                    .is_err()
                {
                    repoint_ok = false;
                }
            }
            if !repoint_ok {
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} selection repoint failed; deferring prune"
                )));
            }
            // Prune every owned hash this new pack fully supersedes for the season (`superseded`
            // above) — scattered single episodes AND any smaller/older pack (e.g. a prior
            // full-season pack that didn't cover a newly-aired episode), never the adopted pack —
            // that rule 40 lets go ([`prunable_after_swap`]): one another kept title needs, or one
            // added directly with a file DMM could not place, stays with its slots moved.
            // (The provider listing was fetched once at the top of this consolidation block,
            // before the idle gate — reused here for all prunes; a copy adopted earlier this visit
            // that it doesn't show yet is deleted by the id its add returned.) Nothing is pruned
            // once the pack's own record no longer stands ([`prune_behind_staged`]).
            let superseded: Vec<String> = superseded.iter().map(|(h, _)| h.clone()).collect();
            let pruned = prunable_after_swap(
                app,
                &app.config,
                &(MediaType::Show, tmdb_id),
                &superseded,
                &listing,
                Asked::AtTheSwap,
            )
            .await;
            if !prune_behind_staged(app, &r.info_hash, &pruned, &listing, adopted).await {
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} the record of pack {} no longer stands as it was staged; not pruning what it supersedes",
                    r.info_hash
                )));
            }
            info!(
                "consolidate: tmdb {} season {} -> pack {}",
                tmdb_id, season, r.info_hash
            );
            break; // one pack per season per tick
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::config::{AcquisitionConfig, Config};
    use crate::probe::{ProbeError, Track, TrackKind};
    use crate::provider::{DebridProvider, MockProvider};
    use crate::rd_client::{AddMagnetResponse, Torrent, TorrentFile, TorrentInfo};
    use crate::release::RawCandidate;
    use crate::repair::RepairManager;
    use crate::scraper::{MockScraper, Scraper};
    use crate::store::fail_writes::{fail_after_arm_store, syncs_per_commit};
    use crate::store::{AcquireRequest, SelectionEntry, Store};
    use crate::tmdb_client::TmdbClient;
    use crate::vfs::{DebridVfs, MediaMetadata, MediaType};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    /// A fresh store on which first-start setup is finished, as every upgrade pass outside the
    /// setup-gate test expects.
    async fn mem_store() -> Store {
        let store = Store::in_memory();
        crate::tasks::test_support::finish_setup(&store).await;
        store
    }

    /// A provider listing holding a `downloaded` torrent `t<hash>` for each of `hashes`: the upgrade
    /// pass counts only listed copies as a title's.
    fn listing_of(hashes: &[&str]) -> Vec<Torrent> {
        hashes
            .iter()
            .map(|h| Torrent {
                id: format!("t{h}"),
                hash: (*h).into(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .collect()
    }

    fn movie_meta() -> MediaMetadata {
        MediaMetadata {
            title: "M".into(),
            year: Some("2020".into()),
            media_type: MediaType::Movie,
            external_id: Some("tmdb:27205".into()),
        }
    }
    fn movie_req() -> AcquireRequest {
        AcquireRequest {
            imdb_id: "tt1".into(),
            tmdb_id: 27205,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: movie_meta(),
        }
    }
    /// Like `movie_req`, but parameterised over tmdb/imdb id — used by the fall-through tests, which
    /// exercise distinct titles (`movie_req()`'s fixed 27205/"tt1" is shared by many other tests).
    fn movie_req_for(tmdb_id: u64, imdb_id: &str) -> AcquireRequest {
        AcquireRequest {
            imdb_id: imdb_id.into(),
            tmdb_id,
            ..movie_req()
        }
    }
    /// A staged movie candidate as the provider reports it once added as torrent `tnew`: cached,
    /// one selected 30 GB video `path`.
    fn staged_movie_info(hash: &str, path: &str) -> TorrentInfo {
        TorrentInfo {
            id: "tnew".into(),
            hash: hash.into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: path.into(),
                bytes: 30_000_000_000,
                selected: 1,
            }],
            links: vec!["https://cdn/new".into()],
            ..Default::default()
        }
    }
    /// [`remux_candidate`] staged: torrent `tnew` holding `M.2020.1080p.REMUX.mkv`.
    fn remux_info() -> TorrentInfo {
        staged_movie_info("hnew", "M.2020.1080p.REMUX.mkv")
    }
    /// The owned movie copy `hold` as the provider lists it: torrent `told`.
    fn hold_torrent() -> Torrent {
        Torrent {
            id: "told".into(),
            hash: "hold".into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }
    /// A mock account listing `listing` whose add stages `info` (the add returns `info.id`) and
    /// whose CDN resolves to `https://cdn/new`. Callers set the call logs and failure knobs with
    /// struct update syntax.
    fn staging_mock(listing: Vec<Torrent>, info: TorrentInfo) -> MockProvider {
        MockProvider {
            torrents: listing,
            add_magnet: Some(AddMagnetResponse {
                id: info.id.clone(),
                uri: String::new(),
            }),
            torrent_info: Some(info),
            resolved_url: Some("https://cdn/new".into()),
            ..Default::default()
        }
    }
    /// A cached REMUX 1080p candidate (a meaningful upgrade over a cached WEB 1080p).
    fn remux_candidate() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "M.2020.1080p.BluRay.REMUX.x265\nRD+".into(),
            info_hash: "hnew".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.1080p.REMUX.mkv".into()),
        }
    }
    /// A cached WEB 1080p candidate — same tier and resolution as the owned "hold" record.
    /// Not a meaningful upgrade; used to verify the no-churn guard.
    fn web_1080_candidate() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "M.2020.1080p.WEB-DL.x265\nRD+".into(),
            info_hash: "hweb".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.1080p.WEB-DL.mkv".into()),
        }
    }

    /// Deterministic title validator for the upgrade flow tests — title validation has its own
    /// coverage in `acquire.rs`; here we want the upgrade staging/swap/prune logic under test,
    /// so we never hit the network-backed `TmdbTitleValidator`.
    struct PassValidator;
    #[async_trait]
    impl crate::acquire::TitleValidator for PassValidator {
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

    /// A title validator with a fixed verdict (e.g. `Unavailable`: TMDB unreachable).
    struct FixedValidator(TitleCheck);
    #[async_trait]
    impl crate::acquire::TitleValidator for FixedValidator {
        async fn validate(
            &self,
            _f: &str,
            _n: &str,
            _t: u64,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> TitleCheck {
            self.0
        }
    }

    /// A scraper that always errors — exercises the transient "scrape failed" → `Deferred` path
    /// (the title must NOT advance the round-robin cursor on a transient failure).
    struct FailScraper;
    #[async_trait]
    impl Scraper for FailScraper {
        async fn find(
            &self,
            _i: &str,
            _k: MediaKind,
            _s: Option<u32>,
            _e: Option<u32>,
        ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
            Err(crate::error::AppError::Config("scrape boom".into()))
        }
    }

    /// Test prober with a canned result (mirrors `acquire.rs`'s `CannedProber`). The upgrade probe
    /// gate fetches from a real CDN in production; in tests we feed it a fixed track set / error.
    struct CannedProber(Result<Vec<Track>, ProbeError>);
    #[async_trait]
    impl crate::acquire::Prober for CannedProber {
        async fn probe(&self, _url: &str) -> Result<Vec<Track>, ProbeError> {
            self.0.clone()
        }
    }

    /// A prober whose verdict is `VerifyResult::Pass` for any language requirement: one audio track
    /// with no language tag (inconclusive, never a positive violation) and no subtitle requirement.
    fn passing_prober() -> Arc<dyn crate::acquire::Prober> {
        Arc::new(CannedProber(Ok(vec![Track {
            kind: TrackKind::Audio,
            language: None,
        }])))
    }

    /// Default app: a PASSING prober (`VerifyResult::Pass`) so the staging probe gate is satisfied
    /// without reaching a real CDN. (Upgrade staging adopts only a `Pass` — an unverifiable `Accept`
    /// is rejected — so tests that exercise that rejection use `app_with_prober` with
    /// [`unverifiable_prober`].)
    fn app_with(
        scraper: Arc<dyn Scraper>,
        provider: Arc<dyn DebridProvider>,
        store: Store,
    ) -> AppState {
        app_with_prober(scraper, provider, store, passing_prober())
    }

    fn app_with_prober(
        scraper: Arc<dyn Scraper>,
        provider: Arc<dyn DebridProvider>,
        store: Store,
        prober: Arc<dyn crate::acquire::Prober>,
    ) -> AppState {
        app_with_validator(scraper, provider, store, prober, Arc::new(PassValidator))
    }

    /// A TMDB client whose requests go to a loopback server answering every request `404` at once
    /// (a client error, so nothing is retried or slept on), so an upgrade test that reaches TMDB stays
    /// offline and fails fast. A plain thread serves it, so the synchronous harness can build one
    /// (`TmdbClient::offline` needs a runtime).
    fn offline_tmdb() -> TmdbClient {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        TmdbClient::with_base_url("k".into(), format!("http://{addr}")).unwrap()
    }

    #[tokio::test]
    async fn the_upgrade_test_tmdb_client_answers_404_at_once() {
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            offline_tmdb().details(1, MediaType::Movie),
        )
        .await
        .expect("answers at once");
        let e = r.expect_err("a 404 is an error");
        assert_eq!(e.status(), Some(reqwest::StatusCode::NOT_FOUND));
    }

    fn app_with_validator(
        scraper: Arc<dyn Scraper>,
        provider: Arc<dyn DebridProvider>,
        store: Store,
        prober: Arc<dyn crate::acquire::Prober>,
        validator: Arc<dyn crate::acquire::TitleValidator>,
    ) -> AppState {
        let mut config =
            Config::from_parts(None, Some("tb".into()), Some("k".into()), None, None, None)
                .unwrap();
        config.acquisition = AcquisitionConfig::default();
        let connections = Arc::new(crate::connections::Connections::with_clients(
            &config,
            Some(provider),
            Arc::new(offline_tmdb()),
            Some(scraper),
            None,
        ));
        let provider: Arc<dyn DebridProvider> = connections.provider.clone();
        let scraper: Arc<dyn Scraper> = connections.scraper.clone();
        let config = crate::config::ConfigHandle::new(config);
        let engine = Arc::new(crate::acquire::AcquisitionEngine::new(
            provider.clone(),
            scraper.clone(),
            validator,
            prober,
            store.clone(),
            config.clone(),
        ));
        AppState {
            provider: provider.clone(),
            tmdb_client: connections.tmdb.clone(),
            vfs: Arc::new(RwLock::new(DebridVfs::new())),
            store,
            repair_manager: Arc::new(RepairManager::new(provider)),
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

    #[tokio::test]
    async fn current_show_hashes_reflects_store_and_excludes_same_id_movie() {
        // Consolidation must see the CURRENT show membership, not a stale
        // tick-start snapshot. The helper reflects live store state and excludes a movie sharing
        // the numeric tmdb id.
        let store = mem_store().await;
        let series_req = |tmdb: u64| AcquireRequest {
            imdb_id: "tt9".into(),
            tmdb_id: tmdb,
            kind: MediaKind::Series,
            season: Some(1),
            episode: Some(1),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            metadata: movie_meta(),
        };
        let rec = |req: AcquireRequest| TitleCopy {
            request: req,
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1)],
            quality: None,
        };
        store
            .put_owned("se1".into(), rec(series_req(100)))
            .await
            .unwrap();
        store
            .put_owned("se2".into(), rec(series_req(100)))
            .await
            .unwrap();
        // A MOVIE sharing tmdb 100 must NOT be folded into the show set.
        store
            .put_owned(
                "mov".into(),
                TitleCopy {
                    request: movie_req_for(100, "tt1"),
                    ..rec(series_req(100))
                },
            )
            .await
            .unwrap();
        // A different show id.
        store
            .put_owned("other".into(), rec(series_req(200)))
            .await
            .unwrap();

        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            store.clone(),
        );
        let mut got = current_show_hashes(&app, 100).await;
        got.sort();
        assert_eq!(got, vec!["se1".to_string(), "se2".to_string()]);

        // Reflects a mid-tick membership change: prune se1, stage a fresh higher-quality copy.
        store.remove_owned("se1".into()).await.unwrap();
        store
            .put_owned("se1new".into(), rec(series_req(100)))
            .await
            .unwrap();
        let mut got2 = current_show_hashes(&app, 100).await;
        got2.sort();
        assert_eq!(got2, vec!["se1new".to_string(), "se2".to_string()]);
    }

    #[tokio::test]
    async fn movie_upgrade_defers_without_blacklisting_when_tmdb_is_unreachable() {
        // The staged REMUX can't be title-checked (TMDB outage / rejected key): it must be deleted
        // like any rejected stage but NOT blacklisted, and the title deferred (cursor unchanged), so a
        // TMDB blip during the daily pass doesn't block a good upgrade for the blacklist TTL.
        let store = mem_store().await;
        let hold = TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(q1080_web_scored(10)),
        };
        store.put_owned("hold".into(), hold.clone()).await.unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            Arc::new(FixedValidator(TitleCheck::Unavailable)),
        );
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            &hold,
            Duration::from_secs(300),
        )
        .await;
        assert!(
            matches!(res, Err(UpgradeSkip::Deferred(_))),
            "an unavailable title check defers the title, got {res:?}"
        );
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await,
            "an unavailable title check must not blacklist the candidate"
        );
        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["tnew".to_string()],
            "the staged candidate is deleted; the owned copy is untouched"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
        assert!(store.get_owned("hnew".into()).await.is_none());
    }

    #[tokio::test]
    async fn idle_movie_with_cached_better_release_is_staged_swapped_and_old_pruned() {
        let store = mem_store().await;
        // Owned: cached WEB 1080p movie, Verified, with a movie selection pointing at it.
        put_movie_copy(&store, 27205, "tt1", "hold").await;

        // Scraper offers a cached REMUX (higher tier → meaningful upgrade).
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        // Provider: both torrents listed; the new one resolves cached/downloaded with a video file.
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with(scraper, provider, store.clone());

        // No copy of the film has been read ⇒ swap + prune proceed.
        run_upgrade_once(&app).await;

        let sel = store.get_selection(movie_slot(27205)).await.unwrap();
        assert_eq!(
            sel.hash, "hnew",
            "selection swapped to the upgraded release"
        );
        let new_rec = store
            .get_owned("hnew".into())
            .await
            .expect("new release recorded owned+verified");
        assert_eq!(
            new_rec.origin,
            Origin::Fetched,
            "the staged upgrade is recorded as fetched"
        );
        assert!(
            store.get_owned("hold".into()).await.is_none(),
            "old release pruned from owned"
        );
        assert!(
            deleted.lock().unwrap().contains(&"told".to_string()),
            "old torrent deleted from provider"
        );
    }

    /// A prober that never answers: a staging cut off mid-probe (shutdown, panic) is modelled by a
    /// `timeout` dropping `stage_and_verify` while it waits on this.
    struct HangingProber;
    #[async_trait]
    impl crate::acquire::Prober for HangingProber {
        async fn probe(&self, _url: &str) -> Result<Vec<Track>, ProbeError> {
            std::future::pending().await
        }
    }

    /// A provider that stages the cached REMUX candidate `hnew` as torrent `tnew`.
    fn hnew_staging_provider(
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
        fail_delete: bool,
    ) -> Arc<dyn DebridProvider> {
        Arc::new(MockProvider {
            deleted,
            fail_delete,
            ..staging_mock(vec![], remux_info())
        })
    }

    #[tokio::test]
    async fn a_staging_cut_off_mid_probe_leaves_its_intent_and_a_finished_one_none() {
        let cand = release::parse(&remux_candidate());
        // Cut off while the probe runs: the candidate is in the account, unchecked and unowned, and
        // its intent (with the id the add returned) says so.
        let store = mem_store().await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = app_with_prober(
            Arc::new(MockScraper::default()),
            hnew_staging_provider(deleted.clone(), false),
            store.clone(),
            Arc::new(HangingProber),
        );
        let staged = tokio::time::timeout(
            Duration::from_secs(2),
            stage_and_verify(&UpgradePass::new(&app), 27205, &movie_req(), &cand),
        )
        .await;
        assert!(
            staged.is_err(),
            "the probe never answers, so staging is cut off"
        );
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert_eq!(
            store.all_staging_intents().await,
            vec![(
                "hnew".to_string(),
                crate::store::StagingIntent {
                    torrent_id: Some("tnew".into()),
                    started_at: store.all_staging_intents().await[0].1.started_at,
                }
            )]
        );
        // A staging that runs to completion records the candidate and leaves no intent.
        let store = mem_store().await;
        let app = app_with(
            Arc::new(MockScraper::default()),
            hnew_staging_provider(deleted.clone(), false),
            store.clone(),
        );
        stage_and_verify(&UpgradePass::new(&app), 27205, &movie_req(), &cand)
            .await
            .unwrap();
        assert!(store.get_owned("hnew".into()).await.is_some());
        assert!(store.all_staging_intents().await.is_empty());
    }

    #[tokio::test]
    async fn a_rejected_staging_candidate_closes_its_intent_only_once_deleted() {
        let cand = release::parse(&remux_candidate());
        for fail_delete in [false, true] {
            let store = mem_store().await;
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            // An unverifiable `Accept` rejects the candidate: its torrent is deleted.
            let app = app_with_prober(
                Arc::new(MockScraper::default()),
                hnew_staging_provider(deleted.clone(), fail_delete),
                store.clone(),
                unverifiable_prober(),
            );
            let r = stage_and_verify(&UpgradePass::new(&app), 27205, &movie_req(), &cand).await;
            assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
            assert_eq!(*deleted.lock().unwrap(), vec!["tnew".to_string()]);
            let intents = store.all_staging_intents().await;
            if fail_delete {
                // The torrent is still there: the intent stays for the sweep to retry.
                assert_eq!(intents.len(), 1, "{intents:?}");
            } else {
                assert!(intents.is_empty(), "{intents:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_failed_staging_add_leaves_no_intent() {
        let store = mem_store().await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            fail_add_magnet_hashes: ["hnew".to_string()].into_iter().collect(),
            ..Default::default()
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let r = stage_and_verify(
            &UpgradePass::new(&app),
            27205,
            &movie_req(),
            &release::parse(&remux_candidate()),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::Deferred(_))), "{r:?}");
        assert!(store.all_staging_intents().await.is_empty());
    }

    #[tokio::test]
    async fn the_staging_sweep_deletes_abandoned_candidates_and_keeps_live_ones() {
        let store = mem_store().await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listing = vec![
            Torrent {
                id: "t-orphan".into(),
                hash: "HORPHAN".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "t-owned".into(),
                hash: "howned".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "t-live".into(),
                hash: "hlive".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ];
        let provider = MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        };
        // Abandoned (left by an earlier process) and unowned: its torrent goes.
        store
            .claim_staging_intent("horphan".into(), 100)
            .await
            .unwrap();
        // Abandoned but owned: the candidate was recorded and only the clear was lost.
        store
            .claim_staging_intent("howned".into(), 100)
            .await
            .unwrap();
        store
            .put_owned(
                "howned".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 100,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
        // Abandoned, not listed: deleted by the id its add returned (and closed, though younger than
        // the listing lag, since that delete succeeded).
        store
            .claim_staging_intent("hgone".into(), 100)
            .await
            .unwrap();
        store
            .set_staging_torrent_id("hgone".into(), "t-gone".into())
            .await
            .unwrap();
        // Everything so far was left by an earlier process.
        store.forget_local_staging_intents();
        // Opened by this process just now: may still be staging, so it is left alone.
        store
            .claim_staging_intent("hlive".into(), 5_000)
            .await
            .unwrap();

        let swept = sweep_staging_intents(&store, &provider, &listing, 200).await;

        assert_eq!(
            swept.deleted,
            std::collections::HashSet::from(["horphan".to_string()])
        );
        assert_eq!(
            swept.open,
            std::collections::HashSet::from(["hlive".to_string()])
        );
        let mut d = deleted.lock().unwrap().clone();
        d.sort();
        assert_eq!(d, vec!["t-gone".to_string(), "t-orphan".to_string()]);
        let left: Vec<String> = store
            .all_staging_intents()
            .await
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert_eq!(left, vec!["hlive".to_string()]);
        assert!(store.get_owned("howned".into()).await.is_some());

        // A delete that fails keeps the intent for the next sweep.
        let failing = MockProvider {
            fail_delete: true,
            ..Default::default()
        };
        store
            .claim_staging_intent("horphan".into(), 100)
            .await
            .unwrap();
        store.forget_local_staging_intents();
        let swept = sweep_staging_intents(&store, &failing, &listing, 200).await;
        assert!(swept.deleted.is_empty(), "{swept:?}");
        assert!(swept.open.contains("horphan"), "{swept:?}");
        assert!(store
            .all_staging_intents()
            .await
            .iter()
            .any(|(h, _)| h == "horphan"));
    }

    /// Ruling 9: each torrent the sweep deletes gets a removal mark, so a listing that still shows
    /// it for a moment does not have the account mirror take it up as added directly. A listed
    /// torrent and one deleted by the id its add returned are both marked. An intent closed with
    /// nothing deleted, and a delete that fails, write no mark.
    #[tokio::test]
    async fn the_staging_sweep_marks_each_torrent_it_deletes() {
        let now = 100 + STAGING_LISTING_LAG_SECS;
        let listing = vec![Torrent {
            id: "t-listed".into(),
            hash: "HLISTED".into(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        let store = mem_store().await;
        for hash in ["hlisted", "hbyid", "hnoid"] {
            store.claim_staging_intent(hash.into(), 100).await.unwrap();
        }
        store
            .set_staging_torrent_id("hbyid".into(), "t-byid".into())
            .await
            .unwrap();
        store.forget_local_staging_intents();

        sweep_staging_intents(&store, &MockProvider::default(), &listing, now).await;

        let marked = store.removed_hashes().await;
        assert_eq!(marked.get("hlisted"), Some(&now), "{marked:?}");
        assert_eq!(marked.get("hbyid"), Some(&now), "{marked:?}");
        assert!(!marked.contains_key("hnoid"), "{marked:?}");
        assert!(store.all_staging_intents().await.is_empty());

        let store = mem_store().await;
        store
            .claim_staging_intent("hlisted".into(), 100)
            .await
            .unwrap();
        store.forget_local_staging_intents();
        let failing = MockProvider {
            fail_delete: true,
            ..Default::default()
        };
        sweep_staging_intents(&store, &failing, &listing, now).await;
        assert!(store.removed_hashes().await.is_empty());
        assert_eq!(store.all_staging_intents().await.len(), 1);
    }

    /// Rule 7: a torrent whose record is only shown is in the account, and its hash is recorded,
    /// so an abandoned intent over that hash is closed and the torrent is not deleted.
    #[tokio::test]
    async fn the_staging_sweep_keeps_a_torrent_whose_record_is_only_shown() {
        let store = mem_store().await;
        let shown = only_shown_under_another_title(&store, "hshown").await;
        store
            .claim_staging_intent("hshown".into(), 100)
            .await
            .unwrap();
        store.forget_local_staging_intents();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        };
        let listing = vec![Torrent {
            id: "t-shown".into(),
            hash: "hshown".into(),
            status: "downloaded".into(),
            ..Default::default()
        }];

        let swept = sweep_staging_intents(&store, &provider, &listing, 200).await;

        assert_eq!(swept, StagingSweep::default());
        assert!(deleted.lock().unwrap().is_empty());
        assert!(store.all_staging_intents().await.is_empty());
        assert_eq!(store.get_torrent("hshown".into()).await, Some(shown));
    }

    /// An abandoned intent whose hash isn't listed stays open while the add may still show up in a
    /// lagging listing (no id to delete it by, or that delete failed), so the account mirror keeps
    /// skipping the hash; it is closed once it is older than the listing lag.
    #[tokio::test]
    async fn an_unlisted_staging_intent_waits_out_the_listing_lag() {
        let now = 10_000;
        let open = |store: Store| async move {
            store
                .all_staging_intents()
                .await
                .into_iter()
                .map(|(h, _)| h)
                .collect::<Vec<_>>()
        };
        let ok = MockProvider::default();
        let failing = MockProvider {
            fail_delete: true,
            ..Default::default()
        };

        // (1) Cut off before the add returned (no id), opened just now: kept.
        let store = mem_store().await;
        store
            .claim_staging_intent("hnoid".into(), now)
            .await
            .unwrap();
        store.forget_local_staging_intents();
        assert!(sweep_staging_intents(&store, &ok, &[], now)
            .await
            .deleted
            .is_empty());
        assert_eq!(open(store.clone()).await, vec!["hnoid".to_string()]);
        // … and closed once older than the listing lag.
        let later = now + STAGING_LISTING_LAG_SECS;
        sweep_staging_intents(&store, &ok, &[], later).await;
        assert!(open(store).await.is_empty());

        // (2) The delete by id fails, opened just now: kept.
        let store = mem_store().await;
        store
            .claim_staging_intent("hfail".into(), now)
            .await
            .unwrap();
        store
            .set_staging_torrent_id("hfail".into(), "t-fail".into())
            .await
            .unwrap();
        store.forget_local_staging_intents();
        sweep_staging_intents(&store, &failing, &[], now).await;
        assert_eq!(open(store.clone()).await, vec!["hfail".to_string()]);
        // The torrent then shows up in a later listing: deleted, and the intent closed.
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recovered = MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        };
        let listing = vec![Torrent {
            id: "t-fail".into(),
            hash: "hfail".into(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        let swept = sweep_staging_intents(&store, &recovered, &listing, now + 60).await;
        assert_eq!(
            swept.deleted,
            std::collections::HashSet::from(["hfail".to_string()])
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t-fail".to_string()]);
        assert!(open(store).await.is_empty());

        // (3) No id, older than the listing lag: closed.
        let store = mem_store().await;
        store
            .claim_staging_intent("hold".into(), 100)
            .await
            .unwrap();
        store.forget_local_staging_intents();
        sweep_staging_intents(&store, &ok, &[], now).await;
        assert!(open(store).await.is_empty());
    }

    /// The sweep decides whether an intent is this process's in-process, never from its wall-clock
    /// `started_at`: one this process opened is left alone however its timestamp compares with the
    /// clock (a clock stepped back past the start, or forward by hours), and is swept only once it
    /// has been open `STAGING_ABANDONED_AFTER_SECS` by the monotonic clock. One left by an earlier
    /// process (a restart, simulated by forgetting the local notes) is swept at once.
    #[tokio::test(start_paused = true)]
    async fn the_staging_sweep_never_takes_a_live_intent_of_this_process_by_its_timestamp() {
        let listing = vec![Torrent {
            id: "t-live".into(),
            hash: "hlive".into(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = MockProvider {
            deleted: deleted.clone(),
            ..Default::default()
        };
        for stamp in [0, u64::MAX / 2] {
            let store = mem_store().await;
            store
                .claim_staging_intent("hlive".into(), stamp)
                .await
                .unwrap();
            let swept = sweep_staging_intents(&store, &provider, &listing, 1_000_000).await;
            assert!(swept.deleted.is_empty(), "stamp {stamp}: {swept:?}");
            assert!(swept.open.contains("hlive"));
            assert!(deleted.lock().unwrap().is_empty(), "stamp {stamp}");
            assert_eq!(store.all_staging_intents().await.len(), 1);
        }

        // Still open an hour later (monotonic): abandoned, so its torrent goes.
        let store = mem_store().await;
        store.claim_staging_intent("hlive".into(), 0).await.unwrap();
        tokio::time::advance(Duration::from_secs(STAGING_ABANDONED_AFTER_SECS - 1)).await;
        assert!(sweep_staging_intents(&store, &provider, &listing, 0)
            .await
            .deleted
            .is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        let swept = sweep_staging_intents(&store, &provider, &listing, 0).await;
        assert_eq!(
            swept.deleted,
            std::collections::HashSet::from(["hlive".to_string()])
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t-live".to_string()]);
        assert!(store.all_staging_intents().await.is_empty());

        // Left by an earlier process: swept at once, whatever its timestamp.
        deleted.lock().unwrap().clear();
        let store = mem_store().await;
        store
            .claim_staging_intent("hlive".into(), u64::MAX / 2)
            .await
            .unwrap();
        store.forget_local_staging_intents();
        let swept = sweep_staging_intents(&store, &provider, &listing, 0).await;
        assert_eq!(
            swept.deleted,
            std::collections::HashSet::from(["hlive".to_string()])
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t-live".to_string()]);
    }

    /// Start-up grace: an upgrade tick run right after the process starts (a fresh tracker, nothing
    /// read yet) finds the library NOT idle for the first idle window, so nothing is staged, swapped
    /// or pruned and the round-robin cursor is left unstamped. (The scheduler therefore holds the
    /// first pass back until the grace is over — `scheduler::upgrade_first_run_delay`.)
    #[tokio::test]
    async fn upgrade_tick_defers_during_the_startup_grace() {
        let store = mem_store().await;
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
            .await
            .unwrap();
        let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::new());
        run_upgrade_once(&app).await;
        assert!(
            added.lock().unwrap().is_empty(),
            "nothing staged during the grace"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing pruned during the grace"
        );
        assert!(store.get_owned("hold".into()).await.is_some());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "deferred → cursor unstamped"
        );
    }

    #[tokio::test]
    async fn movie_upgrade_keeps_an_over_ceiling_copy_when_downgrade_flag_off() {
        // Mixed group at a 1080 ceiling: a within-ceiling WEB 1080p copy ("hold", the served copy)
        // and an over-ceiling 2160p engine copy ("h2160", acquired under a previously-higher
        // ceiling, so it carries a KNOWN quality). A cached REMUX 1080p upgrade is available.
        // best_owned_quality picks the within-ceiling copy as the baseline (the 2160p is
        // effective-score-penalised), so the REMUX is an Upgrade — and the prune-all would DELETE
        // the 2160p copy as collateral, a corrective downgrade the contract reserves for
        // ALLOW_RESOLUTION_DOWNGRADE. With the flag OFF, the 2160p copy must be KEPT.
        let store = mem_store().await;
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web_scored(10)),
                },
            )
            .await
            .unwrap();
        store
            .put_owned(
                "h2160".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(QualitySummary {
                        cached: true,
                        source_tier: 8_000,
                        resolution: 2160,
                        score: 1_008_000,
                        unverified: false,
                    }),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();

        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(
                vec![
                    hold_torrent(),
                    Torrent {
                        id: "t2160".into(),
                        hash: "h2160".into(),
                        status: "downloaded".into(),
                        ..Default::default()
                    },
                ],
                remux_info(),
            )
        });
        let app = app_with(scraper, provider, store.clone());
        assert!(!app.config.get().allow_resolution_downgrade);

        let rec = store.get_owned("hold".into()).await.unwrap();
        let r = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["h2160".to_string(), "hold".to_string()],
            &rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(r.is_ok(), "the within-ceiling upgrade proceeds");
        assert!(
            store.get_owned("hnew".into()).await.is_some(),
            "the REMUX upgrade is adopted"
        );
        assert!(
            store.get_owned("hold".into()).await.is_none(),
            "the superseded within-ceiling copy is pruned"
        );
        assert!(
            store.get_owned("h2160".into()).await.is_some(),
            "the over-ceiling copy must NOT be pruned without ALLOW_RESOLUTION_DOWNGRADE"
        );
        assert!(
            !deleted.lock().unwrap().contains(&"t2160".to_string()),
            "the over-ceiling torrent must not be deleted from the provider"
        );
    }

    #[tokio::test]
    async fn movie_upgrade_does_not_downgrade_a_served_over_ceiling_copy() {
        // Same mixed group as above, but the SERVED slot points at the over-ceiling 2160p copy
        // ("h2160") — the realistic state for an engine copy acquired under a previously-higher
        // ceiling. Adopting the within-ceiling REMUX would repoint the served slot from 2160p down
        // to 1080p, an un-opted corrective downgrade. With ALLOW_RESOLUTION_DOWNGRADE off the swap
        // must be skipped entirely (no new copy adopted, both copies kept, selection unchanged).
        let store = mem_store().await;
        for (hash, tier, res, score) in [
            ("hold", 3_000i64, 1080u16, 10i64),
            ("h2160", 8_000, 2160, 1_008_000),
        ] {
            store
                .put_owned(
                    hash.into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::Fetched,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(QualitySummary {
                            cached: true,
                            source_tier: tier,
                            resolution: res,
                            score,
                            unverified: false,
                        }),
                    },
                )
                .await
                .unwrap();
        }
        // The served slot is the OVER-CEILING copy this time.
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "h2160".into(),
                    file_path: "big.mkv".into(),
                },
            )
            .await
            .unwrap();

        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                hold_torrent(),
                Torrent {
                    id: "t2160".into(),
                    hash: "h2160".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            add_magnet: Some(AddMagnetResponse {
                id: "tnew".into(),
                uri: String::new(),
            }),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        assert!(!app.config.get().allow_resolution_downgrade);

        let rec = store.get_owned("hold".into()).await.unwrap();
        let r = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["h2160".to_string(), "hold".to_string()],
            &rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            matches!(r, Err(UpgradeSkip::NoChange(_))),
            "the swap is skipped (served copy is over-ceiling and retained), got {r:?}"
        );
        assert!(
            store.get_owned("hnew".into()).await.is_none(),
            "no within-ceiling copy is adopted"
        );
        assert!(store.get_owned("hold".into()).await.is_some());
        assert!(store.get_owned("h2160".into()).await.is_some());
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "h2160",
            "the served selection stays on the over-ceiling copy"
        );
        assert!(deleted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn movie_upgrade_uses_imdb_from_any_group_record_not_just_representative() {
        // Mixed group: the lexicographically-FIRST hash ("amirror") is an account-mirror record
        // with an EMPTY imdb id (its id never resolved); a later hash ("zengine") carries the real
        // id. The representative used to gate upgrade eligibility is the first hash, so the old code
        // skipped the whole title ("no imdb id") and it was PERMANENTLY un-upgradeable. The fix
        // resolves the scrape id from ANY owned copy, so the upgrade proceeds.
        let store = mem_store().await;
        let web_q = || Some(q1080_web_scored(10));
        store
            .put_owned(
                "amirror".into(),
                TitleCopy {
                    request: AcquireRequest {
                        imdb_id: "".into(), // mirror record: id never resolved
                        ..movie_req()
                    },
                    origin: Origin::AddedDirectly, // account mirror
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: web_q(),
                },
            )
            .await
            .unwrap();
        store
            .put_owned(
                "zengine".into(),
                TitleCopy {
                    request: movie_req(), // imdb_id "tt1"
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: web_q(),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "amirror".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();

        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(
                vec![
                    Torrent {
                        id: "tmir".into(),
                        hash: "amirror".into(),
                        status: "downloaded".into(),
                        ..Default::default()
                    },
                    Torrent {
                        id: "teng".into(),
                        hash: "zengine".into(),
                        status: "downloaded".into(),
                        ..Default::default()
                    },
                ],
                remux_info(),
            )
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        let sel = store.get_selection(movie_slot(27205)).await.unwrap();
        assert_eq!(
            sel.hash, "hnew",
            "upgrade proceeds using the imdb id from a non-representative owned copy"
        );
        assert!(
            store.get_owned("hnew".into()).await.is_some(),
            "staged release is recorded owned"
        );
        assert_eq!(
            store
                .get_owned("hnew".into())
                .await
                .unwrap()
                .request
                .imdb_id,
            "tt1",
            "staged record carries the group-resolved imdb id"
        );
    }

    #[test]
    fn scrape_sample_prefers_a_record_with_an_imdb_id() {
        let with_id = |hash: &str, imdb: &str| {
            (
                hash.to_string(),
                TitleCopy {
                    request: AcquireRequest {
                        imdb_id: imdb.into(),
                        ..movie_req()
                    },
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: None,
                },
            )
        };
        // First record has no id; a later one does → that later one is chosen.
        let owned = vec![with_id("a", ""), with_id("z", "tt7")];
        assert_eq!(scrape_sample(&owned).unwrap().request.imdb_id, "tt7");
        // None have an id → falls back to the first (so the no-imdb skip still fires cleanly).
        let owned = vec![with_id("a", ""), with_id("z", "")];
        assert_eq!(scrape_sample(&owned).unwrap().request.imdb_id, "");
        // Empty group → None.
        assert!(scrape_sample(&[]).is_none());
    }

    #[tokio::test]
    async fn movie_upgrade_rolls_back_staged_candidate_when_listing_unavailable() {
        // After staging the upgrade, if the provider listing for the prune is UNAVAILABLE, the engine
        // must ROLL BACK the freshly-staged candidate (delete it + drop its records) and DEFER — never
        // prune (which would treat the still-present old torrent as gone) and never leave an orphaned
        // present-but-untracked torrent (re-adopted as a duplicate). Cursor stays unstamped.
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            // The first get_torrents is the pass's own listing, the second the pre-add presence
            // check (`add_staging_candidate`); the third is the post-stage prune listing → fail it
            // there.
            fail_get_torrents_after: Some(2),
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with(scraper, provider, store.clone());
        run_upgrade_once(&app).await;

        assert!(
            store.get_owned("hnew".into()).await.is_none(),
            "the staged record must be rolled back when the listing is unavailable"
        );
        assert!(
            deleted.lock().unwrap().contains(&"tnew".to_string()),
            "the staged torrent must be deleted on rollback"
        );
        assert!(
            store.get_owned("hold".into()).await.is_some(),
            "the current release must be untouched"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "the selection must NOT be swapped (no prune happened)"
        );
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "a deferred title keeps its cursor unstamped"
        );
    }

    #[tokio::test]
    async fn movie_upgrade_keeps_old_record_when_prune_delete_fails() {
        // The swap succeeds (selection → new hash), but pruning the old torrent's delete FAILS. The
        // old owned record must be KEPT (not dropped) so the still-present torrent stays tracked:
        // a present-but-untracked old torrent would be re-adopted by record_mirror_owned as a
        // DUPLICATE. Nothing retries the delete.
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![hold_torrent()],
            add_magnet: Some(AddMagnetResponse {
                id: "tnew".into(),
                uri: String::new(),
            }),
            torrent_info: Some(remux_info()),
            resolved_url: Some("https://cdn/new".into()),
            deleted: deleted.clone(),
            fail_delete: true, // the prune's delete_torrent fails
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew",
            "the selection still swaps to the upgraded release"
        );
        assert!(
            deleted.lock().unwrap().contains(&"told".to_string()),
            "the prune must ATTEMPT to delete the old torrent"
        );
        assert!(
            store.get_owned("hold".into()).await.is_some(),
            "on a failed delete the old owned record is kept (no orphan re-adoption)"
        );
    }

    /// Provider that touches read-activity for the owned copy `hold` inside `get_torrent_info` —
    /// simulating a playback read of the copy a swap replaces that begins DURING staging (after
    /// `run_upgrade_once`'s per-title read check and the pre-stage check passed). Used to trip
    /// `apply_upgrade`'s final read re-check.
    #[derive(Debug)]
    struct TouchDuringStageProvider {
        ra: Arc<crate::read_activity::ReadActivity>,
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl DebridProvider for TouchDuringStageProvider {
        fn name(&self) -> &'static str {
            "touchstage"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            Ok(vec![hold_torrent()])
        }
        async fn get_torrent_info(&self, _id: &str) -> Result<TorrentInfo, reqwest::Error> {
            // A read of the copy the swap would delete begins mid-stage → the final read re-check must
            // trip and force a full rollback.
            self.ra.touch("hold").await;
            Ok(remux_info())
        }
        async fn add_magnet(&self, _m: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            Ok(AddMagnetResponse {
                id: "tnew".into(),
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
            Ok("https://cdn/new".into())
        }
        async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
    }

    #[tokio::test]
    async fn movie_upgrade_rolls_back_when_a_replaced_copy_is_read_during_staging() {
        // `apply_upgrade`'s final read re-check: no copy of the title is read when
        // `run_upgrade_once` reaches it or when staging starts, the candidate is fully staged, then
        // a read of the copy the swap replaces begins mid-stage. The engine must ROLL BACK the
        // staged candidate (delete + drop records) and DEFER — never prune the old torrent out from
        // under the new read. (Distinct from `active_movie_is_not_pruned`, where the copy is read
        // before the title is reached and nothing is ever staged.)
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let scraper: Arc<dyn Scraper> = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ra = Arc::new(crate::read_activity::ReadActivity::without_startup_grace());
        let provider: Arc<dyn DebridProvider> = Arc::new(TouchDuringStageProvider {
            ra: ra.clone(),
            deleted: deleted.clone(),
        });
        // The provider and the app SHARE `ra`: the mid-stage touch must be visible to
        // `apply_upgrade`'s read re-check.
        let mut app = app_with(scraper, provider, store.clone());
        app.read_activity = ra.clone();
        run_upgrade_once(&app).await;

        assert!(
            deleted.lock().unwrap().contains(&"tnew".to_string()),
            "the staged candidate must be deleted on the read-check rollback"
        );
        assert!(
            store.get_owned("hnew".into()).await.is_none(),
            "the staged record must be dropped on rollback"
        );
        assert!(
            store.get_owned("hold".into()).await.is_some(),
            "the current release must be untouched"
        );
        assert!(
            !deleted.lock().unwrap().contains(&"told".to_string()),
            "the old torrent must NOT be pruned (the read must not be interrupted)"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "the selection must NOT be swapped"
        );
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "a title deferred mid-stage keeps its cursor unstamped"
        );
    }

    /// A movie owned as `hold` (torrent `told`) with its slot on it, and a staged replacement `hnew`
    /// (torrent `tnew`) that is listed but owned only when `staged_owned`, i.e. as if dedup removed
    /// its record after `record_staged` wrote it.
    async fn swap_with_staged_record(
        staged_owned: bool,
    ) -> (Store, AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let store = mem_store().await;
        let rec = |q: i64| TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(QualitySummary {
                cached: true,
                source_tier: q,
                resolution: 1080,
                score: 10,
                unverified: false,
            }),
        };
        store.put_owned("hold".into(), rec(3_000)).await.unwrap();
        if staged_owned {
            store.put_owned("hnew".into(), rec(8_000)).await.unwrap();
        }
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listed = |id: &str, hash: &str| Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("told", "hold"), listed("tnew", "hnew")],
            deleted: deleted.clone(),
            ..Default::default()
        });
        let scraper: Arc<dyn Scraper> = Arc::new(MockScraper::default());
        let app = app_with(scraper, provider, store.clone());
        (store, app, deleted)
    }

    fn staged_movie_swap() -> StagedUpgrade {
        StagedUpgrade {
            hash: "hnew".into(),
            torrent_id: "tnew".into(),
            slot_files: vec![(movie_slot(27205), "new.mkv".into())],
        }
    }

    /// The prune of a swap that replaces film 27205's copy `hold`.
    fn replacing_hold(app: &AppState) -> PrunePlan {
        PrunePlan::Replaced(ReplacedPrune {
            title: (MediaType::Movie, 27205),
            replaced: vec!["hold".into()],
            config: app.config.get(),
        })
    }

    /// The swap never prunes behind a staged copy whose record is gone (a concurrent dedup removal
    /// that outlasted its fresh-title skip): the old copy is the title's only one left, so it is
    /// kept and the swap defers. The control shows the same swap prunes it while the staged copy is
    /// still owned.
    #[tokio::test]
    async fn apply_upgrade_keeps_the_old_copy_once_the_staged_one_is_gone() {
        let (store, app, deleted) = swap_with_staged_record(false).await;
        let r = apply_upgrade(
            &app,
            staged_movie_swap(),
            replacing_hold(&app),
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(r, Err(SwapSkip::Deferred(_))), "{r:?}");
        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing is deleted: {:?}",
            deleted.lock().unwrap()
        );
        assert!(
            store.get_owned("hold".into()).await.is_some(),
            "the old copy's record is kept"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "the slot is not repointed at a staged copy nobody owns"
        );

        let (store, app, deleted) = swap_with_staged_record(true).await;
        let r = apply_upgrade(
            &app,
            staged_movie_swap(),
            replacing_hold(&app),
            Duration::from_secs(300),
        )
        .await;
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
        assert!(store.get_owned("hold".into()).await.is_none());
    }

    /// [`prune_behind_staged`], which consolidation prunes the scattered singles through as well:
    /// with the staged pack's record gone nothing is pruned; with it owned every superseded copy is,
    /// and never the staged copy itself.
    #[tokio::test]
    async fn prune_behind_staged_prunes_only_while_the_staged_copy_is_owned() {
        let (store, app, deleted) = swap_with_staged_record(false).await;
        let listing = app.provider.get_torrents().await.unwrap();
        let superseded = vec!["hold".to_string(), "hnew".to_string()];
        assert!(!prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await);
        assert!(deleted.lock().unwrap().is_empty());
        assert!(store.get_owned("hold".into()).await.is_some());

        let (store, app, deleted) = swap_with_staged_record(true).await;
        assert!(prune_behind_staged(&app, "HNEW", &superseded, &listing, &[]).await);
        assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
        assert!(store.get_owned("hold".into()).await.is_none());
        assert!(store.get_owned("hnew".into()).await.is_some());
    }

    /// A swap prunes behind its staged copy only while the staged record stands as
    /// `record_staged` wrote it: fetched, `Verified`, counting, and holding the film it was staged
    /// for. Once it is `Pending` again, only shown, added directly, or placed by the scan without
    /// that film, nothing is pruned and the swap defers with the slot untouched. A record the scan
    /// placed as a set that holds the film still stands.
    #[tokio::test]
    async fn the_swap_prunes_nothing_behind_a_staged_record_that_no_longer_stands() {
        use crate::torrents::fixtures::{film, film_file};
        /// What happened to the staged record since `record_staged` wrote it.
        type Change = fn(TorrentRecord) -> TorrentRecord;
        let changes: [(&str, Change); 4] = [
            ("Pending again", |r| TorrentRecord {
                status: OwnedStatus::Pending,
                ..r
            }),
            ("only shown", |r| TorrentRecord {
                shown_only: true,
                ..r
            }),
            ("added directly", |r| TorrentRecord {
                origin: Origin::AddedDirectly,
                ..r
            }),
            ("placed without its film", |r| TorrentRecord {
                titles: vec![film(4242, "Other", "2001")],
                files: Files::Read(vec![film_file("Other.2001.mkv", 8_000_000_000, 4242)]),
                ..r
            }),
        ];
        for (case, change) in changes {
            let (store, app, deleted) = swap_with_staged_record(true).await;
            let staged = store.get_torrent("hnew".into()).await.unwrap();
            store
                .put_torrent("hnew".into(), change(staged))
                .await
                .unwrap();
            let listing = app.provider.get_torrents().await.unwrap();
            let superseded = vec!["hold".to_string()];
            assert!(
                !prune_behind_staged(&app, "hnew", &superseded, &listing, &[]).await,
                "{case}"
            );
            let r = apply_upgrade(
                &app,
                staged_movie_swap(),
                replacing_hold(&app),
                Duration::from_secs(300),
            )
            .await;
            assert!(matches!(r, Err(SwapSkip::Deferred(_))), "{case}: {r:?}");
            assert!(deleted.lock().unwrap().is_empty(), "{case}");
            assert!(store.get_torrent("hold".into()).await.is_some(), "{case}");
            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hold",
                "{case}"
            );
        }

        let (store, app, deleted) = swap_with_staged_record(true).await;
        let staged = store.get_torrent("hnew".into()).await.unwrap();
        let as_a_set = TorrentRecord {
            titles: vec![staged.titles[0].clone(), film(4242, "Other", "2001")],
            files: Files::Read(vec![
                film_file("Film.2160p.mkv", 30_000_000_000, 27205),
                film_file("Other.2001.mkv", 8_000_000_000, 4242),
            ]),
            ..staged
        };
        store.put_torrent("hnew".into(), as_a_set).await.unwrap();
        let listing = app.provider.get_torrents().await.unwrap();
        assert!(prune_behind_staged(&app, "hnew", &["hold".to_string()], &listing, &[]).await);
        assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
    }

    /// A superseded copy adopted earlier in the visit that the swap's listing lacks is deleted by
    /// the id its add returned, and its records are kept when that delete fails. An unlisted copy
    /// with no such id reads as already gone: only its records are dropped.
    #[tokio::test]
    async fn prune_behind_staged_deletes_an_unlisted_adopted_copy_by_its_add_id() {
        for fail_delete in [false, true] {
            let store = mem_store().await;
            for h in ["hpack", "hy1", "hgone"] {
                store
                    .put_owned(h.into(), ep_record(1, 1, q1080_web()))
                    .await
                    .unwrap();
            }
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                deleted: deleted.clone(),
                fail_delete,
                ..Default::default()
            });
            let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
            let superseded = vec!["hy1".to_string(), "hgone".to_string()];
            let adopted = vec![("HY1".to_string(), "tadd".to_string())];
            assert!(prune_behind_staged(&app, "hpack", &superseded, &[], &adopted).await);
            assert_eq!(*deleted.lock().unwrap(), vec!["tadd".to_string()]);
            assert_eq!(
                store.get_owned("hy1".into()).await.is_some(),
                fail_delete,
                "kept only while its torrent may still be in the account"
            );
            assert!(store.get_owned("hgone".into()).await.is_none());
            assert!(store.get_owned("hpack".into()).await.is_some());
        }
    }

    /// Once its torrent is deleted, a pruned copy and a rolled-back candidate are each forgotten in
    /// ONE commit (`Store::forget_torrent`): the torrent's record and any slot still naming the
    /// hash, so a write failure can't leave a slot for a record that is gone. Another copy's slot is untouched.
    #[tokio::test]
    async fn pruned_and_rolled_back_copies_are_forgotten_in_one_commit() {
        for rollback in [false, true] {
            let (store, switch) = crate::store::fail_writes::fail_after_arm_store();
            let per_commit = crate::store::fail_writes::syncs_per_commit(&store, &switch).await;
            for (h, e) in [("hgone", 1), ("hkeep", 2)] {
                store
                    .put_owned(h.into(), ep_record(1, e, q1080_web()))
                    .await
                    .unwrap();
                store
                    .put_authoritative(h.into(), show_meta())
                    .await
                    .unwrap();
                store
                    .put_selection(
                        crate::store::episode_slot(SHOW_TMDB, 1, e),
                        SelectionEntry {
                            hash: h.into(),
                            file_path: format!("{h}.mkv"),
                        },
                    )
                    .await
                    .unwrap();
            }
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider::default());
            let app = app_with(Arc::new(MockScraper::default()), provider, store);
            switch.arm_after(1, per_commit);
            if rollback {
                roll_back_recorded(
                    &app,
                    &StagedUpgrade {
                        hash: "hgone".into(),
                        torrent_id: "tgone".into(),
                        slot_files: vec![],
                    },
                )
                .await;
            } else {
                let listed = [Torrent {
                    id: "tgone".into(),
                    hash: "HGONE".into(),
                    ..Default::default()
                }];
                prune_owned_hash_in(&app, "hgone", &listed, None).await;
            }
            switch.disarm();
            let store = switch.reopen();
            assert!(store.get_owned("hgone".into()).await.is_none());
            assert!(store.authoritative_meta("hgone".into()).await.is_none());
            assert!(store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .is_none());
            assert!(store.get_owned("hkeep".into()).await.is_some());
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
                    .await
                    .map(|e| e.hash),
                Some("hkeep".to_string())
            );
        }
    }

    /// Simulates Real-Debrid's add→select→downloaded lifecycle: a freshly-added (even cached)
    /// torrent reports `waiting_files_selection` with its file list already populated, and flips to
    /// `downloaded` only AFTER `select_files` is called. The pre-fix ordering (gate on status
    /// before selecting) rejects every candidate against this provider; the fixed ordering adopts
    /// it. This is a regression guard for the upgrade engine being silently inert on RD.
    #[derive(Debug)]
    struct RdLifecycleProvider {
        selected: std::sync::atomic::AtomicBool,
        listing: Vec<Torrent>,
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl DebridProvider for RdLifecycleProvider {
        fn name(&self) -> &'static str {
            "rd-lifecycle"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            Ok(self.listing.clone())
        }
        async fn get_torrent_info(&self, _id: &str) -> Result<TorrentInfo, reqwest::Error> {
            let sel = self.selected.load(std::sync::atomic::Ordering::SeqCst);
            Ok(TorrentInfo {
                id: "tnew".into(),
                hash: "hnew".into(),
                status: if sel {
                    "downloaded".into()
                } else {
                    "waiting_files_selection".into()
                },
                files: vec![TorrentFile {
                    id: 0,
                    path: "M.2020.1080p.REMUX.mkv".into(),
                    bytes: 30_000_000_000,
                    selected: if sel { 1 } else { 0 },
                }],
                links: vec!["https://cdn/new".into()],
                ..Default::default()
            })
        }
        async fn add_magnet(&self, _m: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            Ok(AddMagnetResponse {
                id: "tnew".into(),
                uri: String::new(),
            })
        }
        async fn select_files(&self, _t: &str, _f: &str) -> Result<(), reqwest::Error> {
            self.selected
                .store(true, std::sync::atomic::Ordering::SeqCst);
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
            Ok("https://cdn/new".into())
        }
        async fn invalidate(&self, _l: &crate::provider::FileLocator) {}
    }

    #[tokio::test]
    async fn rd_lifecycle_movie_upgrade_selects_before_cached_gate() {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;

        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(RdLifecycleProvider {
            selected: std::sync::atomic::AtomicBool::new(false),
            listing: vec![hold_torrent()],
            deleted: deleted.clone(),
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        let sel = store.get_selection(movie_slot(27205)).await.unwrap();
        assert_eq!(
            sel.hash, "hnew",
            "upgrade must select files before gating on `downloaded`, so the cached REMUX is \
             adopted even though RD reports `waiting_files_selection` until selection"
        );
    }

    /// The upgrade engine never speculatively downloads a release: a staged movie candidate the
    /// provider still reports downloading after the cached poll is deleted by the id its add
    /// returned, never recorded, and the owned copy and its slot are kept.
    #[tokio::test(start_paused = true)]
    async fn a_movie_candidate_that_is_not_cached_is_discarded() {
        let store = mem_store().await;
        let hold = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let mut info = remux_info();
        info.status = "downloading".into();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            deleted: deleted.clone(),
            ..staging_mock(vec![hold], info)
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        run_upgrade_once(&app).await;
        assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
        assert_eq!(*deleted.lock().unwrap(), vec!["tnew".to_string()]);
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert!(store.authoritative_meta("hnew".into()).await.is_none());
        assert!(store.get_owned("hold".into()).await.is_some());
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
        assert!(store.all_staging_intents().await.is_empty());
    }

    #[tokio::test]
    async fn upgrade_blocked_when_probe_rejects() {
        let store = mem_store().await;
        // Owned: cached WEB 1080p movie, Verified, with a selection pointing at it.
        put_movie_copy(&store, 27205, "tt1", "hold").await;

        // Scraper offers a cached REMUX (a meaningful upgrade that passes scoring + title-validation).
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        // Prober returns a WRONG-language audio track. movie_req()'s original_language is "eng" and
        // AcquisitionConfig::default() uses AudioReq::Original, so an "ita"-only audio set is a
        // positive language violation → probe::verify FailAudio → VerifyResult::Reject("BadAudio").
        let prober: Arc<dyn crate::acquire::Prober> = Arc::new(CannedProber(Ok(vec![Track {
            kind: TrackKind::Audio,
            language: Some("ita".into()),
        }])));
        let app = app_with_prober(scraper, provider, store.clone(), prober);

        // No copy of the film read ⇒ staging runs; the probe gate must reject it.
        run_upgrade_once(&app).await;

        // No swap: selection unchanged, the rejected release is NOT owned, and the OLD torrent is
        // NOT pruned. The rejected hash IS blacklisted (so it is never re-tried).
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "selection must not swap on probe reject"
        );
        assert!(
            store.get_owned("hnew".into()).await.is_none(),
            "probe-rejected release must not be recorded owned"
        );
        assert!(
            !deleted.lock().unwrap().contains(&"told".to_string()),
            "old torrent must not be pruned when the upgrade is blocked"
        );
        assert!(
            store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await,
            "probe-rejected hash must be blacklisted"
        );
        assert!(
            deleted.lock().unwrap().contains(&"tnew".to_string()),
            "staged torrent must be cleaned up after probe reject"
        );
    }

    /// A prober whose tracks can't be read (`Unsupported` → `VerifyResult::Accept`): the release's
    /// languages are unchecked.
    fn unverifiable_prober() -> Arc<dyn crate::acquire::Prober> {
        Arc::new(CannedProber(Err(ProbeError::Unsupported)))
    }

    /// Movie swap fixture: owned `hold` (Verified, served, quality `owned_q`, torrent `told`) and a
    /// scraped `cand` that stages cached as torrent `tnew` with the single video `staged_file`.
    /// Returns the app, its store and the provider's deleted-torrent log.
    async fn movie_swap_fixture(
        owned_q: QualitySummary,
        cand: RawCandidate,
        staged_file: &str,
        prober: Arc<dyn crate::acquire::Prober>,
    ) -> (AppState, Store, Arc<std::sync::Mutex<Vec<String>>>) {
        let (app, store, deleted, _) =
            movie_swap_fixture_with(owned_q, cand, staged_file, prober, false).await;
        (app, store, deleted)
    }

    /// [`movie_swap_fixture`], also returning the provider's add log (infohashes). With
    /// `cand_in_account` the candidate's torrent is ALREADY in the provider account (listed as
    /// `tnew`, outside this title's group) and the add returns that EXISTING id, as TorBox's
    /// `createtorrent` does for a present infohash.
    async fn movie_swap_fixture_with(
        owned_q: QualitySummary,
        cand: RawCandidate,
        staged_file: &str,
        prober: Arc<dyn crate::acquire::Prober>,
        cand_in_account: bool,
    ) -> (
        AppState,
        Store,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let store = mem_store().await;
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(owned_q),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.avi".into(),
                },
            )
            .await
            .unwrap();
        let cand_hash = cand.info_hash.clone();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut torrents = vec![hold_torrent()];
        if cand_in_account {
            torrents.push(Torrent {
                id: "tnew".into(),
                hash: cand_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        // The add returns `tnew` either way: the EXISTING id when the candidate is listed.
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            added: added.clone(),
            ..staging_mock(torrents, staged_movie_info(&cand_hash, staged_file))
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let app = app_with_prober(scraper, provider, store.clone(), prober);
        (app, store, deleted, added)
    }

    #[tokio::test]
    async fn movie_upgrade_rejects_unverifiable_staged_candidate_without_blacklist() {
        // A strictly better cached REMUX whose tracks can't be checked (probe `Accept`) must NOT
        // replace the owned copy: an upgrade never swaps a checked copy for an unchecked one. The
        // staged torrent is dropped, but the hash is NOT blacklisted (nothing is known to be wrong
        // with it — a later probe improvement could still adopt it).
        let owned = q1080_web_scored(10);
        let (app, store, deleted) = movie_swap_fixture(
            owned,
            remux_candidate(),
            "M.2020.1080p.REMUX.mkv",
            unverifiable_prober(),
        )
        .await;
        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "an unverifiable candidate must not be swapped in"
        );
        assert!(
            store.get_owned("hnew".into()).await.is_none(),
            "an unverifiable candidate must not be recorded owned"
        );
        assert!(
            store.get_owned("hold".into()).await.is_some(),
            "the current copy is kept"
        );
        let d = deleted.lock().unwrap().clone();
        assert!(
            d.contains(&"tnew".to_string()),
            "the staged torrent must be deleted"
        );
        assert!(
            !d.contains(&"told".to_string()),
            "the current torrent must not be pruned"
        );
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await,
            "an unverifiable (not wrong) release must not be blacklisted"
        );
        assert_ne!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "evaluated to completion (NoChange) → the cursor advances"
        );
    }

    #[tokio::test]
    async fn movie_upgrade_replaces_unverified_copy_with_equal_score_verified() {
        // The owned copy's tracks were never checked (flagged `unverified`); a cached release of the
        // SAME quality (same tier/resolution/score — no category jump) whose tracks PASS the probe
        // replaces it, and the unchecked copy is pruned.
        let prefs = AcquisitionConfig::default().prefs;
        let mut owned = QualitySummary::of(&release::parse(&web_1080_candidate()), &prefs);
        owned.unverified = true;
        let (app, store, deleted) = movie_swap_fixture(
            owned,
            web_1080_candidate(),
            "M.2020.1080p.WEB-DL.mkv",
            Arc::new(CannedProber(Ok(vec![Track {
                kind: TrackKind::Audio,
                language: Some("eng".into()),
            }]))),
        )
        .await;
        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hweb",
            "the unverified copy is replaced by the checked equal-quality release"
        );
        let new_rec = store
            .get_owned("hweb".into())
            .await
            .expect("replacement recorded owned");
        assert!(
            !new_rec.quality.expect("quality recorded").unverified,
            "the adopted replacement passed the probe → not flagged"
        );
        assert!(
            store.get_owned("hold".into()).await.is_none(),
            "the unchecked copy is pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"told".to_string()));
    }

    #[tokio::test]
    async fn movie_upgrade_leaves_verified_copy_alone_for_equal_score_release() {
        // Control for the test above: the same equal-quality candidate is NOT an upgrade over a
        // CHECKED copy (the no-churn guard), so nothing is staged.
        let prefs = AcquisitionConfig::default().prefs;
        let owned = QualitySummary::of(&release::parse(&web_1080_candidate()), &prefs);
        assert!(!owned.unverified);
        let (app, store, deleted) = movie_swap_fixture(
            owned,
            web_1080_candidate(),
            "M.2020.1080p.WEB-DL.mkv",
            Arc::new(CannedProber(Ok(vec![]))),
        )
        .await;
        run_upgrade_once(&app).await;
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing staged or pruned"
        );
    }

    #[tokio::test]
    async fn movie_upgrade_accepts_spoken_language_audio_under_original() {
        // A `fi`-original film whose dialogue is mostly English: TMDB original_language `fi`, but
        // English is a listed spoken language. Under the default AUDIO_LANGUAGE=original an `eng`-audio upgrade candidate must
        // PASS the staging probe (and be adopted), not be blacklisted BadAudio.
        let store = mem_store().await;
        let fi_film = AcquireRequest {
            original_language: Some("fi".into()),
            spoken_languages: Some(vec!["en".into(), "fi".into(), "es".into()]),
            ..movie_req()
        };
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: fi_film,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web_scored(10)),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let prober: Arc<dyn crate::acquire::Prober> = Arc::new(CannedProber(Ok(vec![Track {
            kind: TrackKind::Audio,
            language: Some("eng".into()),
        }])));
        let app = app_with_prober(scraper, provider, store.clone(), prober);

        run_upgrade_once(&app).await;

        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await,
            "an English (spoken-language) release must not be blacklisted BadAudio"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew",
            "the spoken-language upgrade must be adopted"
        );
        // The staged record inherits the title's spoken languages.
        assert_eq!(
            store
                .get_owned("hnew".into())
                .await
                .unwrap()
                .request
                .spoken_languages,
            Some(vec!["en".into(), "fi".into(), "es".into()])
        );
    }

    /// A `reqwest::Error` carrying HTTP `status`, as TMDB's `fetch_with_retry` surfaces one.
    fn http_status_error(status: u16) -> reqwest::Error {
        reqwest::Response::from(
            hyper::Response::builder()
                .status(status)
                .body(hyper::body::Bytes::new())
                .unwrap(),
        )
        .error_for_status()
        .unwrap_err()
    }

    /// A canned TMDB `details` fetcher for the language backfill that counts its calls (so a test
    /// can pin "no fetch" / "one fetch per group" without ever reaching the network).
    fn canned_details<R>(
        calls: Arc<AtomicUsize>,
        result: R,
    ) -> impl Fn(u64, MediaType) -> std::future::Ready<Result<TitleDetails, reqwest::Error>>
    where
        R: Fn() -> Result<TitleDetails, reqwest::Error>,
    {
        move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(result())
        }
    }

    /// TMDB's view of a `fi`-original film whose dialogue is mostly English.
    fn fi_film_details() -> TitleDetails {
        TitleDetails {
            title: "Film".into(),
            year: Some("2026".into()),
            original_language: Some("fi".into()),
            spoken_languages: vec!["en".into(), "fi".into(), "es".into()],
        }
    }

    /// A show episode record whose TMDB languages were never fetched (`spoken_languages: None`).
    fn legacy_episode(season: u32, episode: u32) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                kind: MediaKind::Series,
                season: Some(season),
                episode: Some(episode),
                spoken_languages: None,
                ..movie_req()
            },
            origin: Origin::Fetched,
            added_at: 7,
            status: OwnedStatus::Verified,
            provides: vec![(season, episode)],
            quality: None,
        }
    }

    fn empty_app(store: Store) -> AppState {
        app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            store,
        )
    }

    #[tokio::test]
    async fn language_backfill_covers_the_whole_group_even_when_the_representative_is_fetched() {
        // The decision is group-wide, not representative-only: here the representative (`ha`, the
        // lexicographically-first hash) was acquired after the field existed (`Some`), but the
        // group's legacy episode `hb` and account-mirror record `hc` are `None`. The show paths probe
        // with each record's OWN request, so all of them must be backfilled — with ONE fetch. A mirror
        // record (no `original_language` either) also gains TMDB's original language, so its staging
        // probe checks `original ∪ spoken`, not the spoken list alone.
        let store = mem_store().await;
        let mut fresh = legacy_episode(1, 1);
        fresh.request.spoken_languages = Some(vec!["en".into()]);
        store.put_owned("ha".into(), fresh).await.unwrap();
        store
            .put_owned("hb".into(), legacy_episode(1, 2))
            .await
            .unwrap();
        let mut mirror = legacy_episode(1, 3);
        mirror.request.original_language = None;
        mirror.origin = Origin::AddedDirectly;
        store.put_owned("hc".into(), mirror).await.unwrap();
        let app = empty_app(store.clone());
        let mut rec = store.get_owned("ha".into()).await.unwrap();
        // A hash pruned concurrently (no record) is skipped, never resurrected.
        let hashes: Vec<String> = ["ha", "hb", "hc", "hgone"].map(String::from).to_vec();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backfill =
            LanguageBackfill::new(canned_details(calls.clone(), || Ok(fi_film_details())));

        let out = backfill
            .run(&app, 900001, &MediaType::Show, &hashes, &mut rec)
            .await;

        assert!(out.is_ok(), "{out:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one TMDB call per group");
        let want = Some(vec!["en".to_string(), "fi".to_string(), "es".to_string()]);
        let hb = store.get_owned("hb".into()).await.unwrap();
        assert_eq!(
            hb.request.spoken_languages, want,
            "legacy episode backfilled"
        );
        assert_eq!(
            hb.request.original_language.as_deref(),
            Some("eng"),
            "a recorded original language is kept"
        );
        assert_eq!(hb.request.episode, Some(2), "other fields intact");
        assert_eq!(hb.provides, vec![(1, 2)]);
        assert_eq!(hb.added_at, 7);
        let hc = store.get_owned("hc".into()).await.unwrap();
        assert_eq!(
            hc.request.spoken_languages, want,
            "mirror record backfilled"
        );
        assert_eq!(hc.request.original_language.as_deref(), Some("fi"));
        // The already-fetched representative keeps its own list, in hand and in the store.
        assert_eq!(rec.request.spoken_languages, Some(vec!["en".to_string()]));
        assert_eq!(
            store
                .get_owned("ha".into())
                .await
                .unwrap()
                .request
                .spoken_languages,
            Some(vec!["en".to_string()])
        );
        assert!(store.get_owned("hgone".into()).await.is_none());

        // Converged: every record is now `Some`, so the next visit fetches nothing.
        let out = backfill
            .run(&app, 900001, &MediaType::Show, &hashes, &mut rec)
            .await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "never re-fetched");
    }

    #[tokio::test]
    async fn language_backfill_fills_the_in_hand_representative() {
        // The movie path stages with the in-hand representative `rec`, so a fetch must update it too
        // (spoken list, and the original language when it was unknown).
        let store = mem_store().await;
        let mut legacy = legacy_episode(1, 1);
        legacy.request = AcquireRequest {
            original_language: None,
            spoken_languages: None,
            ..movie_req()
        };
        legacy.provides = vec![];
        store.put_owned("hold".into(), legacy).await.unwrap();
        let app = empty_app(store.clone());
        let mut rec = store.get_owned("hold".into()).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backfill =
            LanguageBackfill::new(canned_details(calls.clone(), || Ok(fi_film_details())));
        let out = backfill
            .run(&app, 27205, &MediaType::Movie, &["hold".into()], &mut rec)
            .await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(
            rec.request.spoken_languages,
            Some(vec!["en".to_string(), "fi".to_string(), "es".to_string()])
        );
        assert_eq!(rec.request.original_language.as_deref(), Some("fi"));
        let stored = store.get_owned("hold".into()).await.unwrap().request;
        assert_eq!(stored.spoken_languages, rec.request.spoken_languages);
        assert_eq!(stored.original_language, rec.request.original_language);
    }

    #[tokio::test]
    async fn language_backfill_skips_the_fetch_when_every_record_is_fetched() {
        // `Some(..)` (even empty) on every record means TMDB was already consulted: no fetch at all.
        let store = mem_store().await;
        let mut a = legacy_episode(1, 1);
        a.request.spoken_languages = Some(vec![]);
        let mut b = legacy_episode(1, 2);
        b.request.spoken_languages = Some(vec!["en".into()]);
        store.put_owned("ha".into(), a).await.unwrap();
        store.put_owned("hb".into(), b).await.unwrap();
        let app = empty_app(store.clone());
        let mut rec = store.get_owned("ha".into()).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backfill =
            LanguageBackfill::new(canned_details(calls.clone(), || Ok(fi_film_details())));
        let out = backfill
            .run(
                &app,
                900001,
                &MediaType::Show,
                &["ha".into(), "hb".into()],
                &mut rec,
            )
            .await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no TMDB fetch");
        assert_eq!(rec.request.spoken_languages, Some(vec![]));
    }

    #[tokio::test]
    async fn language_backfill_transient_failure_defers_without_writing() {
        // A transient TMDB failure must NOT let this visit probe with the original-only rule (that
        // would blacklist correct spoken-language candidates for the blacklist TTL): the title is
        // Deferred (cursor unchanged → retried next tick), nothing is written, and later titles
        // that also need a backfill are deferred this tick WITHOUT another (slow, retrying) fetch.
        // A title that needs no backfill is unaffected.
        let store = mem_store().await;
        store
            .put_owned("hb".into(), legacy_episode(1, 2))
            .await
            .unwrap();
        let mut done = legacy_episode(1, 1);
        done.request.spoken_languages = Some(vec![]);
        store.put_owned("hdone".into(), done).await.unwrap();
        let app = empty_app(store.clone());
        let mut rec = store.get_owned("hb".into()).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backfill = LanguageBackfill::new(canned_details(calls.clone(), || {
            Err(http_status_error(502))
        }));

        let out = backfill
            .run(&app, 900001, &MediaType::Show, &["hb".into()], &mut rec)
            .await;
        assert!(matches!(out, Err(UpgradeSkip::Deferred(_))), "{out:?}");
        assert_eq!(rec.request.spoken_languages, None);
        assert_eq!(
            store
                .get_owned("hb".into())
                .await
                .unwrap()
                .request
                .spoken_languages,
            None
        );
        // A second title needing a backfill this tick: deferred without fetching again.
        let out = backfill
            .run(&app, 999, &MediaType::Show, &["hb".into()], &mut rec)
            .await;
        assert!(matches!(out, Err(UpgradeSkip::Deferred(_))), "{out:?}");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "TMDB outage: one fetch per tick"
        );
        // A fully-fetched title still proceeds.
        let mut done = store.get_owned("hdone".into()).await.unwrap();
        let out = backfill
            .run(&app, 1000, &MediaType::Show, &["hdone".into()], &mut done)
            .await;
        assert!(out.is_ok(), "{out:?}");
    }

    #[tokio::test]
    async fn language_backfill_rejected_key_defers_like_an_outage() {
        // A rejected TMDB_API_KEY (401/403) fails every request until the key is fixed, so it is no
        // verdict about the title: defer it (cursor unchanged) and don't fetch again this tick.
        for status in [401, 403] {
            let store = mem_store().await;
            store
                .put_owned("hb".into(), legacy_episode(1, 2))
                .await
                .unwrap();
            let app = empty_app(store.clone());
            let mut rec = store.get_owned("hb".into()).await.unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let mut backfill = LanguageBackfill::new(canned_details(calls.clone(), move || {
                Err(http_status_error(status))
            }));
            for id in [900001, 999] {
                let out = backfill
                    .run(&app, id, &MediaType::Show, &["hb".into()], &mut rec)
                    .await;
                assert!(
                    matches!(out, Err(UpgradeSkip::Deferred(_))),
                    "{status}: {out:?}"
                );
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "{status}: one fetch per tick"
            );
            assert_eq!(rec.request.spoken_languages, None);
        }
    }

    #[tokio::test]
    async fn language_backfill_permanent_failure_proceeds_without_writing() {
        // A per-title 4xx refusal (an unknown id) won't fix itself by waiting: deferring would park
        // the title at the head of the round-robin forever, blocking all its upgrades. Proceed with the
        // recorded languages (the pre-backfill rule), write nothing, and keep TMDB usable for the
        // rest of the tick.
        let store = mem_store().await;
        store
            .put_owned("hb".into(), legacy_episode(1, 2))
            .await
            .unwrap();
        let app = empty_app(store.clone());
        let mut rec = store.get_owned("hb".into()).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backfill = LanguageBackfill::new(canned_details(calls.clone(), || {
            Err(http_status_error(404))
        }));
        for id in [900001, 999] {
            let out = backfill
                .run(&app, id, &MediaType::Show, &["hb".into()], &mut rec)
                .await;
            assert!(out.is_ok(), "{out:?}");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a 4xx doesn't mark TMDB down"
        );
        assert_eq!(rec.request.spoken_languages, None);
        assert_eq!(
            store
                .get_owned("hb".into())
                .await
                .unwrap()
                .request
                .spoken_languages,
            None
        );
    }

    /// A legacy `fi`-original movie (mostly English; spoken languages never fetched) owned as a
    /// cached 1080p WEB copy, plus a provider/scraper offering a cached `eng`-audio REMUX upgrade.
    async fn legacy_fi_film_app(store: &Store) -> AppState {
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: AcquireRequest {
                        original_language: Some("fi".into()),
                        spoken_languages: None,
                        ..movie_req()
                    },
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web_scored(10)),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let prober: Arc<dyn crate::acquire::Prober> = Arc::new(CannedProber(Ok(vec![Track {
            kind: TrackKind::Audio,
            language: Some("eng".into()),
        }])));
        app_with_prober(scraper, provider, store.clone(), prober)
    }

    #[tokio::test]
    async fn upgrade_tick_backfills_a_legacy_title_before_its_staging_probe() {
        // Wiring: `run_upgrade_once` must backfill a legacy title BEFORE dispatch. Without it, the
        // staging probe checks `fi` alone and blacklists the English upgrade as BadAudio.
        let store = mem_store().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let app = legacy_fi_film_app(&store).await;

        run_upgrade_once_with(
            &app,
            canned_details(calls.clone(), || Ok(fi_film_details())),
            |_| async { crate::tasks::AiredEpisodes::default() },
        )
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await,
            "the English upgrade must not be blacklisted BadAudio"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew",
            "the spoken-language upgrade must be adopted"
        );
        assert_eq!(
            store
                .get_owned("hnew".into())
                .await
                .unwrap()
                .request
                .spoken_languages,
            Some(vec!["en".into(), "fi".into(), "es".into()]),
            "the staged record inherits the backfilled languages"
        );
    }

    #[tokio::test]
    async fn upgrade_tick_defers_a_legacy_title_when_tmdb_is_unavailable() {
        // A transient TMDB failure during the backfill defers the title: nothing is staged or probed
        // (so nothing is blacklisted under the original-only rule) and its cursor stays unstamped.
        let store = mem_store().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let app = legacy_fi_film_app(&store).await;

        run_upgrade_once_with(
            &app,
            canned_details(calls.clone(), || Err(http_status_error(503))),
            |_| async { crate::tasks::AiredEpisodes::default() },
        )
        .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "nothing staged or swapped"
        );
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "deferred: cursor unchanged"
        );
    }

    /// The legacy `fi` film app with its owned copy turned into an account-mirror record: no
    /// languages recorded at all (`original_language` and `spoken_languages` both `None`).
    async fn mirror_film_without_languages_app(store: &Store) -> AppState {
        let app = legacy_fi_film_app(store).await;
        let mut hold = store.get_owned("hold".into()).await.unwrap();
        hold.request.original_language = None;
        hold.origin = Origin::AddedDirectly;
        store.put_owned("hold".into(), hold).await.unwrap();
        app
    }

    /// Under `AUDIO_LANGUAGE=original`, a title whose languages stay unknown (TMDB refused the
    /// backfill for this id) has nothing to check a candidate's audio against: the probe would pass
    /// any audio, and the swap would replace the user's copy with a release recorded as checked.
    /// The title is skipped (cursor stamped, so it isn't parked at the head of the queue), and once
    /// TMDB names its languages the same upgrade goes through.
    #[tokio::test]
    async fn upgrade_tick_skips_a_title_whose_audio_cannot_be_checked() {
        let store = mem_store().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let app = mirror_film_without_languages_app(&store).await;
        run_upgrade_once_with(
            &app,
            canned_details(calls.clone(), || Err(http_status_error(404))),
            |_| async { crate::tasks::AiredEpisodes::default() },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "nothing staged or swapped"
        );
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert!(store.get_owned("hold".into()).await.is_some());
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
            "evaluated: cursor stamped"
        );

        // Control: TMDB names the original language, and the upgrade is adopted.
        let store = mem_store().await;
        let app = mirror_film_without_languages_app(&store).await;
        run_upgrade_once_with(
            &app,
            canned_details(calls.clone(), || {
                Ok(TitleDetails {
                    original_language: Some("en".into()),
                    spoken_languages: vec!["en".into()],
                    ..fi_film_details()
                })
            }),
            |_| async { crate::tasks::AiredEpisodes::default() },
        )
        .await;
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
    }

    /// Defence in depth at the staging site itself: a probe `Pass` that checked no audio language
    /// (the request carries no language at all) is not adopted, like an unverifiable `Accept`.
    #[tokio::test]
    async fn staging_never_adopts_a_pass_that_checked_no_audio() {
        let store = mem_store().await;
        let app = mirror_film_without_languages_app(&store).await;
        let mut req = movie_req();
        req.original_language = None;
        req.spoken_languages = None;
        let r = stage_and_verify(
            &UpgradePass::new(&app),
            27205,
            &req,
            &release::parse(&remux_candidate()),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await,
            "nothing is known to be wrong with it"
        );

        // With a language to check, the same candidate is adopted.
        let store = mem_store().await;
        let app = mirror_film_without_languages_app(&store).await;
        let r = stage_and_verify(
            &UpgradePass::new(&app),
            27205,
            &movie_req(),
            &release::parse(&remux_candidate()),
        )
        .await;
        assert!(r.is_ok(), "{r:?}");
    }

    #[tokio::test]
    async fn active_movie_is_not_pruned() {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], staged_movie_info("hnew", "new.mkv"))
        });
        let app = app_with(scraper, provider, store.clone());
        // A player is reading the copy the swap would delete.
        app.read_activity.touch("hold").await;

        run_upgrade_once(&app).await;

        // Nothing pruned, nothing staged, selection unchanged — the upgrade was deferred.
        assert!(
            deleted.lock().unwrap().is_empty(),
            "a copy being read must not be pruned"
        );
        assert!(
            store.get_owned("hnew".into()).await.is_none(),
            "no stage while a copy of the title is read"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "selection unchanged"
        );
        // The round-robin cursor must NOT advance for a title skipped because one of its copies is
        // being read — otherwise it would be marked "checked" and skipped for a full cursor wrap.
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "an idle-deferred title must keep its cursor unstamped"
        );
    }

    /// One owned, selected, present 1080p WEB copy of a movie: the upgrade baseline the REMUX
    /// candidate beats. Returns the provider torrent listing it.
    async fn put_movie_copy(store: &Store, tmdb_id: u64, imdb_id: &str, hash: &str) -> Torrent {
        store
            .put_owned(
                hash.into(),
                TitleCopy {
                    request: movie_req_for(tmdb_id, imdb_id),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web_scored(10)),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(tmdb_id),
                SelectionEntry {
                    hash: hash.into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        Torrent {
            id: format!("t-{hash}"),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// A provider whose add stages the cached REMUX `hnew` (torrent `tnew`) over `listing`.
    fn remux_staging_provider(
        listing: Vec<Torrent>,
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Arc<dyn DebridProvider> {
        Arc::new(MockProvider {
            deleted,
            ..staging_mock(listing, staged_movie_info("hnew", "new.mkv"))
        })
    }

    /// 2026-11-12: a swap made Jellyfin probe the file it had just added, and that read held back
    /// the rest of the pass. A read of a torrent the swap doesn't delete or take a slot from must not
    /// defer it.
    #[tokio::test]
    async fn a_read_of_another_torrent_does_not_hold_back_a_movie_swap() {
        let store = mem_store().await;
        let old = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![old], deleted.clone());
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        app.read_activity.touch("hsomeotherfilm").await;

        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew",
            "the swap goes ahead"
        );
        assert!(deleted.lock().unwrap().contains(&"t-hold".to_string()));
        assert!(store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0);
    }

    // ── a title that is leaving is not upgraded ──────────────────────────

    /// Put movie `tmdb_id` on user a's list.
    async fn list_movie(store: &Store, tmdb_id: u64) {
        list_title(store, MediaType::Movie, tmdb_id).await
    }

    /// Put title `tmdb_id` of `media_type` on user a's list.
    async fn list_title(store: &Store, media_type: MediaType, tmdb_id: u64) {
        let entry = crate::watchlist::new_entry(
            "a",
            media_type,
            tmdb_id,
            crate::watchlist::EntryOrigin::Ui,
            1,
            false,
        );
        store
            .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], 1)
            .await
            .unwrap();
    }

    /// Two owned films the REMUX candidate would upgrade: 27205 (`hold`, checked at 1 000) and 500
    /// (`h500`, checked at 2 000), both in the listing. Returns the store, the app with a budget of
    /// `budget`, the scraper and the torrent ids the provider deletes.
    async fn two_upgradable_films(
        budget: Option<u32>,
    ) -> (
        Store,
        AppState,
        Arc<MockScraper>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let store = mem_store().await;
        let a = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let b = put_movie_copy(&store, 500, "tt500", "h500").await;
        store
            .set_upgrade_checked(&MediaType::Movie, 27205, 1_000)
            .await
            .unwrap();
        store
            .set_upgrade_checked(&MediaType::Movie, 500, 2_000)
            .await
            .unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![a, b], deleted.clone());
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper.clone(), provider, store.clone());
        let mut config = (*app.config.get()).clone();
        config.upgrade.budget_per_tick = budget;
        app.config.set(config);
        (store, app, scraper, deleted)
    }

    /// The pass visits no title that is leaving: no search, no staging, its copy, selection and
    /// cursor untouched. It takes no budget either: with a budget of one, the listed film is
    /// upgraded although the leaving one was checked longer ago.
    #[tokio::test]
    async fn a_leaving_title_is_not_visited_and_takes_no_budget() {
        let (store, app, scraper, deleted) = two_upgradable_films(Some(1)).await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
            .await
            .unwrap();
        list_movie(&store, 500).await;

        run_upgrade_once(&app).await;

        assert_eq!(scraper.asked(), vec!["tt500".to_string()]);
        // The listed film is upgraded as before.
        assert_eq!(
            store.get_selection(movie_slot(500)).await.unwrap().hash,
            "hnew"
        );
        assert!(store.get_owned("h500".into()).await.is_none());
        assert_eq!(*deleted.lock().unwrap(), vec!["t-h500".to_string()]);
        // The leaving one is left as it was.
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
        assert!(store.get_owned("hold".into()).await.is_some());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            1_000
        );
    }

    /// C-M3 of the final review: a title whose release a move to another account still asks the
    /// new account for is not visited, as the reconcile run and the episode monitor do not fetch
    /// it: no search, no staging, its copy, selection and cursor untouched, and it takes no budget.
    /// The other film is upgraded as before.
    #[tokio::test]
    async fn a_title_whose_release_waits_in_a_move_is_not_visited() {
        let (store, app, scraper, deleted) = two_upgradable_films(Some(1)).await;
        list_movie(&store, 27205).await;
        list_movie(&store, 500).await;
        let waiting = crate::account_move::MoveItem {
            hash: "hmoving".into(),
            request: store.get_owned("hold".into()).await.unwrap().request,
            ..Default::default()
        };
        crate::account_move::save_state(
            &store,
            &crate::account_move::MoveState {
                waiting: vec![waiting],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        run_upgrade_once(&app).await;

        assert_eq!(scraper.asked(), vec!["tt500".to_string()]);
        assert_eq!(
            store.get_selection(movie_slot(500)).await.unwrap().hash,
            "hnew"
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t-h500".to_string()]);
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
        assert!(store.get_owned("hold".into()).await.is_some());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            1_000
        );
    }

    /// Rule 56 of the torrent-holds-files design: how a copy arrived plays no part in the pass. A
    /// film whose only copy was added directly is searched and upgraded like any other, and the
    /// copy the swap replaces is deleted.
    #[tokio::test]
    async fn the_pass_visits_a_title_whose_copy_was_added_directly() {
        let store = mem_store().await;
        let old = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let mut rec = store.get_owned("hold".into()).await.unwrap();
        rec.origin = Origin::AddedDirectly;
        store.put_owned("hold".into(), rec).await.unwrap();
        cache_one_feature(&store, "t-hold", "hold").await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![old], deleted.clone());
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper.clone(), provider, store.clone());

        run_upgrade_once(&app).await;

        assert_eq!(scraper.asked(), vec!["tt1".to_string()]);
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t-hold".to_string()]);
        assert!(store.get_owned("hold".into()).await.is_none());
        assert!(store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0);
    }

    /// A scraper that answers as `inner`, its first search signalling `entered` as it starts and
    /// then waiting for `release`.
    struct HeldScraper {
        inner: MockScraper,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        searched: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl Scraper for HeldScraper {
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

    /// Decision 2 of the account move: the upgrade pass holds the run gate, and once a switch to
    /// another account waits for it, the pass ends at its next title, so the switch waits only for
    /// the title in hand. The other title is not searched, and its copy and cursor are as they were.
    #[tokio::test]
    async fn an_upgrade_pass_stops_at_its_next_title_when_a_move_is_waiting() {
        let (store, app, _, _) = two_upgradable_films(None).await;
        list_movie(&store, 27205).await;
        list_movie(&store, 500).await;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let scraper = Arc::new(HeldScraper {
            inner: MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            },
            entered: entered.clone(),
            release: release.clone(),
            searched: std::sync::atomic::AtomicBool::new(false),
        });
        app.connections.scraper.set(Some(scraper.clone()));
        let pass = {
            let app = app.clone();
            tokio::spawn(async move { run_upgrade_once(&app).await })
        };
        entered.notified().await;
        let switching = {
            let gate = app.run_gate.clone();
            tokio::spawn(async move { gate.switch(Duration::from_secs(60)).await.is_some() })
        };
        while !app.run_gate.switch_waiting() {
            tokio::task::yield_now().await;
        }
        assert!(!switching.is_finished(), "the switch waits for the pass");
        release.notify_one();
        pass.await.unwrap();
        assert!(
            switching.await.unwrap(),
            "the switch takes the gate once the pass ends"
        );

        assert_eq!(
            scraper.inner.asked(),
            vec!["tt1".to_string()],
            "the second title is not searched"
        );
        assert!(store.get_owned("h500".into()).await.is_some());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 500).await,
            2_000
        );
    }

    /// A title that goes back on a list is treated as any other: the next pass upgrades it.
    #[tokio::test]
    async fn a_title_back_on_a_list_is_upgraded_at_the_next_pass() {
        let (store, app, scraper, deleted) = two_upgradable_films(None).await;
        // Film 500 stays leaving throughout, so only 27205 can be visited once it is back on a list.
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 27205)], 100)
            .await
            .unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 500)], 100)
            .await
            .unwrap();
        run_upgrade_once(&app).await;
        assert_eq!(scraper.call_count(), 0);
        assert!(store.get_owned("hold".into()).await.is_some());

        list_movie(&store, 27205).await;
        assert!(store
            .all_leaving()
            .await
            .iter()
            .all(|(_, id, _)| *id != 27205));
        run_upgrade_once(&app).await;

        assert_eq!(scraper.asked(), vec!["tt1".to_string()]);
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["t-hold".to_string()]);
    }

    /// When the leaving table cannot be read, the pass stages nothing, since any title may be
    /// leaving; the cursors stay as they were.
    #[tokio::test]
    async fn with_the_leaving_table_unreadable_the_pass_stages_nothing() {
        let (store, app, scraper, deleted) = two_upgradable_films(None).await;
        list_movie(&store, 27205).await;
        list_movie(&store, 500).await;
        store.put_undecodable_list_row(crate::store::ListTable::Leaving);

        run_upgrade_once(&app).await;

        assert_eq!(scraper.call_count(), 0);
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert!(deleted.lock().unwrap().is_empty());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            1_000
        );
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 500).await,
            2_000
        );
    }

    /// Run the whole pass with canned TMDB answers, so a show's visit needs no TMDB.
    async fn run_pass_offline(app: &AppState) {
        run_upgrade_once_with(
            app,
            canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
            canned_aired(&[(1, 1)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
    }

    /// The selection of the show's S01E01.
    async fn show_episode_selection(store: &Store) -> String {
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap()
            .hash
    }

    /// A leaving show is not visited: no search, no staging, its episode copy, selection and
    /// cursor untouched. A listed one is upgraded as before.
    #[tokio::test]
    async fn a_leaving_show_is_not_visited_and_a_listed_one_is_upgraded() {
        let h = show_harness_singleton_720_ep().await;
        h.app
            .store
            .set_leaving_if_unlisted(vec![(MediaType::Show, SHOW_TMDB)], 100)
            .await
            .unwrap();
        run_pass_offline(&h.app).await;
        assert!(h.added.lock().unwrap().is_empty());
        assert_eq!(show_episode_selection(&h.app.store).await, h.old_720_hash);
        assert!(h
            .app
            .store
            .get_owned(h.old_720_hash.clone())
            .await
            .is_some());
        assert_eq!(
            h.app
                .store
                .get_upgrade_checked(&MediaType::Show, SHOW_TMDB)
                .await,
            0
        );

        let h = show_harness_singleton_720_ep().await;
        list_title(&h.app.store, MediaType::Show, SHOW_TMDB).await;
        run_pass_offline(&h.app).await;
        assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
        assert_eq!(show_episode_selection(&h.app.store).await, h.cand_1080_hash);
    }

    /// A film and a show sharing id [`SHOW_TMDB`], each with a copy in the listing: the film's
    /// `hold` ([`put_movie_copy`], IMDB id `tt1`) and the show's S01E01 `e720` (IMDB id `tt9`).
    /// The scraper offers nothing, so a visit is a search and no more.
    async fn film_and_show_sharing_an_id() -> (Store, AppState, Arc<MockScraper>) {
        let store = mem_store().await;
        let film = put_movie_copy(&store, SHOW_TMDB, "tt1", "hold").await;
        store
            .put_owned("e720".into(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: "e720".into(),
                    file_path: "old720.mkv".into(),
                },
            )
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper::default());
        let show = Torrent {
            id: "told720".into(),
            hash: "e720".into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![film, show],
            ..Default::default()
        });
        let app = app_with(scraper.clone(), provider, store.clone());
        (store, app, scraper)
    }

    /// A film and a show of the same id, one leaving and the other listed: only the listed one is
    /// visited, and the leaving one's cursor is left as it was.
    #[tokio::test]
    async fn a_film_and_a_show_sharing_an_id_are_judged_apart() {
        let (store, app, scraper) = film_and_show_sharing_an_id().await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, SHOW_TMDB)], 100)
            .await
            .unwrap();
        list_title(&store, MediaType::Show, SHOW_TMDB).await;
        run_pass_offline(&app).await;
        assert_eq!(scraper.asked(), vec!["tt9".to_string()], "the show only");
        assert_eq!(
            store
                .get_upgrade_checked(&MediaType::Movie, SHOW_TMDB)
                .await,
            0
        );

        let (store, app, scraper) = film_and_show_sharing_an_id().await;
        list_title(&store, MediaType::Movie, SHOW_TMDB).await;
        store
            .set_leaving_if_unlisted(vec![(MediaType::Show, SHOW_TMDB)], 100)
            .await
            .unwrap();
        run_pass_offline(&app).await;
        assert_eq!(scraper.asked(), vec!["tt1".to_string()], "the film only");
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
            0
        );
        assert_eq!(show_episode_selection(&store).await, "e720");
    }

    fn mirror() -> Origin {
        Origin::AddedDirectly
    }

    /// Re-record `hash`'s owned record as an account-mirror copy (added directly).
    async fn make_mirror(store: &Store, hash: &str) {
        let mut rec = store.get_owned(hash.into()).await.unwrap();
        rec.origin = mirror();
        store.put_owned(hash.into(), rec).await.unwrap();
    }

    /// The hashes of a title's owned records that DMM fetched, in hash order; account-mirror
    /// records (added directly) are left out.
    async fn engine_hashes(store: &Store, media_type: MediaType, tmdb_id: u64) -> Vec<String> {
        store
            .all_copies()
            .await
            .into_iter()
            .filter(|(_, r)| {
                r.request.tmdb_id == tmdb_id
                    && matches!(
                        (&r.request.kind, &media_type),
                        (MediaKind::Movie, MediaType::Movie) | (MediaKind::Series, MediaType::Show)
                    )
                    && r.origin == Origin::Fetched
            })
            .map(|(h, _)| h.to_ascii_lowercase())
            .collect()
    }

    /// The record of a torrent that holds the one film `rec` names, its one file `path` read and
    /// placed as the film's copy with `rec`'s quality.
    fn with_film_file_read(rec: &TitleCopy, path: &str) -> crate::torrents::TorrentRecord {
        crate::torrents::TorrentRecord {
            files: crate::torrents::Files::Read(vec![crate::torrents::FileRecord {
                path: path.into(),
                bytes: 30_000_000_000,
                placement: crate::torrents::Placement::Film {
                    tmdb_id: rec.request.tmdb_id,
                },
                quality: rec.quality.clone(),
            }]),
            ..crate::torrents::TorrentRecord::single_title(rec)
        }
    }

    /// The upgrade tick heals an account-mirror record whose recorded quality leaves an axis
    /// untagged that its file name now tags (`tasks::backfill_owned_quality`), even when no owned
    /// record lacks a quality: the heal must not wait for an unrelated `quality: None` record.
    #[tokio::test]
    async fn upgrade_tick_heals_an_untagged_mirror_quality_when_every_record_has_one() {
        let store = mem_store().await;
        let copy = put_movie_copy(&store, 27205, "tt1", "hmir").await;
        let mut rec = store.get_owned("hmir".into()).await.unwrap();
        rec.origin = mirror();
        rec.quality = Some(QualitySummary {
            source_tier: 0,
            ..q1080_web_scored(10)
        });
        store.put_owned("hmir".into(), rec).await.unwrap();
        store
            .put_matches(vec![(
                copy.id.clone(),
                TorrentInfo {
                    id: copy.id.clone(),
                    hash: "hmir".into(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: "M.2020.1080p.BluRay.x264.mkv".into(),
                        bytes: 30_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                },
                movie_meta(),
            )])
            .await
            .unwrap();
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider {
                torrents: vec![copy],
                ..Default::default()
            }),
            store.clone(),
        );
        run_upgrade_once_with(
            &app,
            |_, _| async { panic!("no language backfill: every record has its languages") },
            |_| async { panic!("no aired lookup for a film") },
        )
        .await;
        let healed = store
            .get_owned("hmir".into())
            .await
            .unwrap()
            .quality
            .unwrap();
        assert_ne!(
            healed.source_tier, 0,
            "the source tier is healed: {healed:?}"
        );
        assert_eq!(healed.resolution, 1080);
    }

    /// The same heal for a mirror copy whose files are read: the file's own quality is healed.
    #[tokio::test]
    async fn upgrade_tick_heals_an_untagged_quality_of_a_read_mirror_copy() {
        let store = mem_store().await;
        let copy = put_movie_copy(&store, 27205, "tt1", "hmir").await;
        let mut rec = store.get_owned("hmir".into()).await.unwrap();
        rec.origin = mirror();
        rec.quality = Some(QualitySummary {
            source_tier: 0,
            ..q1080_web_scored(10)
        });
        let path = "M.2020.1080p.BluRay.x264.mkv";
        store
            .put_torrent("hmir".into(), with_film_file_read(&rec, path))
            .await
            .unwrap();
        store
            .put_matches(vec![(
                copy.id.clone(),
                TorrentInfo {
                    id: copy.id.clone(),
                    hash: "hmir".into(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: path.into(),
                        bytes: 30_000_000_000,
                        selected: 1,
                    }],
                    ..Default::default()
                },
                movie_meta(),
            )])
            .await
            .unwrap();
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider {
                torrents: vec![copy],
                ..Default::default()
            }),
            store.clone(),
        );
        run_upgrade_once_with(
            &app,
            |_, _| async { panic!("no language backfill: every record has its languages") },
            |_| async { panic!("no aired lookup for a film") },
        )
        .await;
        let healed = store
            .get_owned("hmir".into())
            .await
            .unwrap()
            .quality
            .unwrap();
        assert_ne!(
            healed.source_tier, 0,
            "the source tier is healed: {healed:?}"
        );
        assert_eq!(healed.resolution, 1080);
    }

    /// Rule 2: a film owned both as a copy DMM fetched and as the user's own (mirror) copy: the swap
    /// prunes both, and the replacement DMM staged is recorded as fetched, whichever it replaced.
    #[tokio::test]
    async fn a_replacement_of_a_hand_added_copy_is_recorded_as_fetched() {
        let store = mem_store().await;
        let engine = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let mirror_copy = put_movie_copy(&store, 27205, "tt1", "hmirror").await;
        make_mirror(&store, "hmirror").await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![engine, mirror_copy], deleted.clone());
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
        let rec = store.get_owned("hnew".into()).await.unwrap();
        assert_eq!(rec.origin, Origin::Fetched);
        assert!(
            engine_hashes(&store, MediaType::Movie, 27205)
                .await
                .contains(&"hnew".to_string()),
            "so it reads as a copy the service fetched"
        );
    }

    /// A `Pending` copy is `observe`'s (still downloading, or unchecked): the film is left alone
    /// until it settles instead of having the download pruned by a swap.
    #[tokio::test]
    async fn a_movie_with_a_pending_copy_is_left_to_observe() {
        let store = mem_store().await;
        let settled = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let mut pending = store.get_owned("hold".into()).await.unwrap();
        pending.status = OwnedStatus::Pending;
        pending.quality.as_mut().unwrap().cached = false;
        store.put_owned("hpend".into(), pending).await.unwrap();
        let downloading = Torrent {
            id: "t-hpend".into(),
            hash: "hpend".into(),
            status: "downloading".into(),
            ..Default::default()
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![settled, downloading], deleted.clone());
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let rec = store.get_owned("hold".into()).await.unwrap();

        let r = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string(), "hpend".to_string()],
            &rec,
            Duration::from_secs(0),
        )
        .await;

        assert!(matches!(r, Err(UpgradeSkip::Deferred(_))));
        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert!(store.get_owned("hpend".into()).await.is_some());
    }

    // ── a film inside a set ─────────────────────────────────────────────

    /// The film the set tests upgrade (the REMUX candidate's film, IMDB id `tt0027205`), and the
    /// other film its set holds (`tt0027206`).
    const SET_FILM: u64 = 27205;
    const OTHER_FILM: u64 = 27206;

    /// A film as a torrent's record holds it, with its TMDB languages known, so no language
    /// backfill runs.
    fn held_film(tmdb_id: u64, title: &str) -> crate::torrents::HeldTitle {
        crate::torrents::HeldTitle {
            spoken_languages: Some(vec![]),
            ..crate::torrents::fixtures::film(tmdb_id, title, "2020")
        }
    }

    /// An 8 GB video file placed as the film `tmdb_id`, with `quality`.
    fn film_file_of(
        path: &str,
        tmdb_id: u64,
        quality: QualitySummary,
    ) -> crate::torrents::FileRecord {
        crate::torrents::FileRecord {
            quality: Some(quality),
            ..crate::torrents::fixtures::film_file(path, 8_000_000_000, tmdb_id)
        }
    }

    /// A checked 1080p REMUX copy's quality, which the REMUX candidate does not improve on.
    fn q1080_remux() -> QualitySummary {
        QualitySummary {
            cached: true,
            source_tier: 8_000,
            resolution: 1080,
            score: 100_000,
            unverified: false,
        }
    }

    /// The files of a set holding [`SET_FILM`] at `film` and [`OTHER_FILM`] at `other`.
    fn set_files(film: QualitySummary, other: QualitySummary) -> Vec<crate::torrents::FileRecord> {
        vec![
            film_file_of("Set/M.2020.mkv", SET_FILM, film),
            film_file_of("Set/N.2021.mkv", OTHER_FILM, other),
        ]
    }

    /// A pass over `records`, each listed as the downloaded torrent `t-<hash>`, whose search finds
    /// the cached REMUX `hnew` ([`remux_candidate`]). [`SET_FILM`]'s slot names its file in the
    /// last record that holds a copy of it. Returns the app, the scraper and the torrent ids the
    /// provider deletes.
    async fn pass_over(
        store: &Store,
        records: Vec<(&str, crate::torrents::TorrentRecord)>,
    ) -> (
        AppState,
        Arc<MockScraper>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let (app, deleted) = pass_over_with(store, records, scraper.clone()).await;
        (app, scraper, deleted)
    }

    /// [`pass_over`] with `scraper` in place of the one that finds the REMUX candidate.
    async fn pass_over_with(
        store: &Store,
        records: Vec<(&str, crate::torrents::TorrentRecord)>,
        scraper: Arc<dyn Scraper>,
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let mut listing = Vec::new();
        for (hash, rec) in records {
            if let Some(file) = rec.film_copy(SET_FILM) {
                store
                    .put_selection(
                        movie_slot(SET_FILM),
                        SelectionEntry {
                            hash: hash.into(),
                            file_path: file.path.clone(),
                        },
                    )
                    .await
                    .unwrap();
            }
            store.put_torrent(hash.into(), rec).await.unwrap();
            listing.push(Torrent {
                id: format!("t-{hash}"),
                hash: hash.into(),
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(listing, deleted.clone());
        (app_with(scraper, provider, store.clone()), deleted)
    }

    /// The hash [`SET_FILM`]'s slot names.
    async fn set_film_slot(store: &Store) -> String {
        store
            .get_selection(movie_slot(SET_FILM))
            .await
            .unwrap()
            .hash
    }

    /// Rule 39: a film whose copy sits in a set is upgraded like any other film. The better
    /// release is staged for it, recorded as fetched for it, and the film's slot moves there. Here
    /// the set was added directly, and its cached file list shows both films selected. Its other
    /// film waits for the designated user, so it is kept, and the set stays for it (rule 40).
    #[tokio::test]
    async fn a_film_whose_copy_sits_in_a_set_is_upgraded_like_any_other() {
        let store = mem_store().await;
        let feature = |id: u32, path: &str| TorrentFile {
            id,
            path: path.into(),
            bytes: 8_000_000_000,
            selected: 1,
        };
        store
            .put_infos(vec![(
                "t-hset".into(),
                TorrentInfo {
                    id: "t-hset".into(),
                    hash: "hset".into(),
                    status: "downloaded".into(),
                    files: vec![feature(0, "Set/M.2020.mkv"), feature(1, "Set/N.2021.mkv")],
                    ..Default::default()
                },
            )])
            .await
            .unwrap();
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
            set_files(q1080_web_scored(10), q1080_remux()),
        );
        let (app, scraper, deleted) = pass_over(&store, vec![("hset", set)]).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the film's slot moves");
        assert!(scraper.asked().contains(&"tt0027205".to_string()));
        let staged = store
            .get_torrent("hnew".into())
            .await
            .expect("the staged copy is recorded");
        assert_eq!(staged.origin, Origin::Fetched);
        assert_eq!(
            staged.fetched_for,
            Some(crate::torrents::FetchedFor {
                kind: MediaKind::Movie,
                tmdb_id: SET_FILM,
                season: None,
                episode: None,
            })
        );
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "the set stays for its other film"
        );
        assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
    }

    /// Rule 40: after a swap, a set that holds the only copy of another kept film stays as it was,
    /// and only the slot of the film it replaced moves. Here DMM fetched the set for the film, and
    /// the other film came along and is on a list.
    #[tokio::test]
    async fn after_a_swap_a_set_stays_while_another_kept_film_needs_it_and_only_the_slot_moves() {
        let store = mem_store().await;
        let film = held_film(SET_FILM, "M");
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), held_film(OTHER_FILM, "N")],
            set_files(q1080_web_scored(10), q1080_remux()),
        );
        let (app, _, deleted) = pass_over(&store, vec![("hset", set.clone())]).await;
        list_movie(&store, OTHER_FILM).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert_eq!(
            store.get_torrent("hset".into()).await,
            Some(set),
            "the set stays as it was"
        );
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// Rule 40: after a swap, a set goes when no kept title needs any of its copies: its other film
    /// came along and nobody lists it, or a list holds it and another torrent serves it as well.
    #[tokio::test]
    async fn after_a_swap_a_set_goes_when_no_kept_title_needs_any_of_its_copies() {
        for other_listed in [false, true] {
            let store = mem_store().await;
            let film = held_film(SET_FILM, "M");
            let other = held_film(OTHER_FILM, "N");
            let set = crate::torrents::fixtures::fetched(
                &film,
                vec![film.clone(), other.clone()],
                set_files(q1080_web_scored(10), q1080_remux()),
            );
            let mut records = vec![("hset", set)];
            if other_listed {
                list_movie(&store, OTHER_FILM).await;
                // A copy of the other film alone, as good as the set's, that the library serves.
                let path = "N.2021.1080p.BluRay.REMUX.mkv";
                store
                    .put_infos(vec![(
                        "t-hother".into(),
                        TorrentInfo {
                            id: "t-hother".into(),
                            hash: "hother".into(),
                            status: "downloaded".into(),
                            files: vec![TorrentFile {
                                id: 0,
                                path: path.into(),
                                bytes: 8_000_000_000,
                                selected: 1,
                            }],
                            ..Default::default()
                        },
                    )])
                    .await
                    .unwrap();
                records.push((
                    "hother",
                    crate::torrents::fixtures::added_directly(
                        vec![other],
                        vec![film_file_of(path, OTHER_FILM, q1080_remux())],
                    ),
                ));
            }
            let (app, _, deleted) = pass_over(&store, records).await;

            run_upgrade_once(&app).await;

            assert_eq!(
                set_film_slot(&store).await,
                "hnew",
                "listed: {other_listed}"
            );
            assert!(
                store.get_torrent("hset".into()).await.is_none(),
                "listed: {other_listed}"
            );
            assert!(
                deleted.lock().unwrap().contains(&"t-hset".to_string()),
                "listed: {other_listed}"
            );
            if other_listed {
                assert!(store.get_torrent("hother".into()).await.is_some());
            }
        }
    }

    /// Rule 31: a torrent added directly that holds a file DMM could not place stays when an
    /// upgrade replaces its film's copy, and only the film's slot moves.
    #[tokio::test]
    async fn a_hand_added_torrent_with_a_file_dmm_could_not_place_stays_after_its_film_is_replaced()
    {
        let store = mem_store().await;
        let torrent = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![
                film_file_of("M.2020.mkv", SET_FILM, q1080_web_scored(10)),
                crate::torrents::fixtures::unplaced("Bonus/Something Else.mkv", 900_000_000),
            ],
        );
        let (app, _, deleted) = pass_over(&store, vec![("hhand", torrent.clone())]).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert_eq!(store.get_torrent("hhand".into()).await, Some(torrent));
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// Ruling 23 with rule 40: a torrent added directly that DMM read as one film, with another
    /// film's file of feature length beside it under a name with no year, is a set DMM could not
    /// split. When an upgrade replaces its film's copy, it stays as it was, and only the film's slot
    /// moves.
    #[tokio::test]
    async fn after_a_swap_an_unsplit_set_stays_and_only_the_slot_moves() {
        let store = mem_store().await;
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![
                film_file_of("Set/M.mkv", SET_FILM, q1080_web_scored(10)),
                crate::torrents::fixtures::beside(
                    "Set/The.Other.Film.mkv",
                    6_000_000_000,
                    MediaKind::Movie,
                    SET_FILM,
                ),
            ],
        );
        let (app, _, deleted) = pass_over(&store, vec![("hunsplit", set.clone())]).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert_eq!(
            store.get_torrent("hunsplit".into()).await,
            Some(set),
            "the set stays as it was"
        );
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// The file list of the downloaded torrent `id` (hash `hash`) holding `paths`, each 8 GB and
    /// selected.
    fn listed_files(id: &str, hash: &str, paths: &[&str]) -> TorrentInfo {
        TorrentInfo {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            files: (0u32..)
                .zip(paths)
                .map(|(i, path)| TorrentFile {
                    id: i,
                    path: (*path).into(),
                    bytes: 8_000_000_000,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// A pass over `records`, each listed as the downloaded torrent `t<hash>` with its read files,
    /// whose search finds only `cand`, which stages as the torrent `tnew` holding `staged`.
    /// [`SET_FILM`]'s slot names its file in the first record that holds a copy of it. Returns the
    /// app, the file lists of the listed torrents and of the staged one, and the hashes added.
    async fn film_pass(
        store: &Store,
        records: Vec<(&str, TorrentRecord)>,
        cand: RawCandidate,
        staged: &str,
    ) -> (
        AppState,
        Vec<TorrentInfo>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let mut infos = Vec::new();
        for (hash, rec) in records {
            let paths: Vec<String> = match &rec.files {
                crate::torrents::Files::Read(files) => {
                    files.iter().map(|f| f.path.clone()).collect()
                }
                crate::torrents::Files::Unread { .. } => Vec::new(),
            };
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            infos.push(listed_files(&format!("t{hash}"), hash, &paths));
            if let Some(file) = rec.film_copy(SET_FILM) {
                if store.get_selection(movie_slot(SET_FILM)).await.is_none() {
                    store
                        .put_selection(
                            movie_slot(SET_FILM),
                            SelectionEntry {
                                hash: hash.into(),
                                file_path: file.path.clone(),
                            },
                        )
                        .await
                        .unwrap();
                }
            }
            store.put_torrent(hash.into(), rec).await.unwrap();
        }
        let listing = infos
            .iter()
            .map(|info| Torrent {
                id: info.id.clone(),
                hash: info.hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .collect();
        let provider = staging_mock(listing, staged_movie_info(&cand.info_hash, staged));
        let added = provider.added.clone();
        infos.push(listed_files("tnew", &cand.info_hash, &[staged]));
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        (
            app_with(scraper, Arc::new(provider), store.clone()),
            infos,
            added,
        )
    }

    /// The scan's tick after a pass once the idle window is over: the torrent `staged`, when its
    /// record's files are unread, has them placed as `files` (each copy with the quality its record
    /// holds, `Store::place_unread`) and counts as added long ago. Then dedup runs with removals on
    /// over the torrents of `infos`, each listed `downloaded`.
    async fn dedup_after_the_idle_window(
        app: &AppState,
        staged: &str,
        files: Vec<crate::torrents::FileRecord>,
        infos: &[TorrentInfo],
    ) {
        if let Some(rec) = app.store.get_torrent(staged.into()).await {
            let placed = crate::torrents::Placed {
                titles: rec.titles.clone(),
                files,
            };
            app.store.place_unread(staged.into(), placed).await.unwrap();
            app.store
                .update_torrent(staged.into(), |rec| {
                    rec.added_at = 1;
                    true
                })
                .await
                .unwrap();
        }
        let listing: Vec<Torrent> = infos
            .iter()
            .map(|info| Torrent {
                id: info.id.clone(),
                hash: info.hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .collect();
        let current: Vec<(TorrentInfo, MediaMetadata)> = infos
            .iter()
            .map(|info| (info.clone(), crate::identification::fallback_metadata(info)))
            .collect();
        crate::tasks::dedup_owned(
            app,
            &app.config.get(),
            &listing,
            &std::collections::HashSet::new(),
            &current,
            true,
        )
        .await;
    }

    /// Ruling 29 for the rule that replaces an unchecked copy: the film's only copy is an unchecked
    /// 1080p BluRay file in a torrent added directly that holds a file DMM could not place, which
    /// rule 40 keeps after any swap. A checked 1080p WEB release of the same score would replace it,
    /// but dedup ranks the BluRay copy that stays above it and would remove the new copy, so it is
    /// never staged. Over two visits, with dedup between them, nothing is added.
    #[tokio::test]
    async fn an_unchecked_copy_that_stays_is_not_replaced_by_a_copy_dedup_would_remove() {
        let store = mem_store().await;
        let prefs = AcquisitionConfig::default().prefs;
        let web = QualitySummary::of(&release::parse(&web_1080_candidate()), &prefs);
        let path = "M.2020.1080p.BluRay.mkv";
        let hand = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![
                film_file_of(
                    path,
                    SET_FILM,
                    QualitySummary {
                        source_tier: 6_000,
                        unverified: true,
                        ..web
                    },
                ),
                crate::torrents::fixtures::unplaced("Bonus/Something Else.mkv", 900_000_000),
            ],
        );
        let staged = "M.2020.1080p.WEB-DL.mkv";
        let (app, infos, added) =
            film_pass(&store, vec![("hhand", hand)], web_1080_candidate(), staged).await;

        for _ in 0..2 {
            run_upgrade_once(&app).await;
            let file = crate::torrents::fixtures::film_file(staged, 8_000_000_000, SET_FILM);
            dedup_after_the_idle_window(&app, "hweb", vec![file], &infos).await;
        }

        let added = added.lock().unwrap().clone();
        assert!(added.is_empty(), "staged: {added:?}");
        assert_eq!(set_film_slot(&store).await, "hhand");
    }

    /// Ruling 29 for a corrective downgrade: with `ALLOW_RESOLUTION_DOWNGRADE` on, the film's copy
    /// above the ceiling sits in a set whose other film is listed and held nowhere else, so rule 40
    /// keeps the set after any swap. Dedup ranks the set's 2160p file above a 1080p release and
    /// would remove the new copy, so it is never staged. Over two visits, with dedup between them,
    /// nothing is added.
    #[tokio::test]
    async fn a_corrective_downgrade_is_not_staged_over_a_set_another_kept_film_needs() {
        let store = mem_store().await;
        let film = held_film(SET_FILM, "M");
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), held_film(OTHER_FILM, "N")],
            set_files(q2160_remux(), q1080_remux()),
        );
        list_movie(&store, OTHER_FILM).await;
        let (app, infos, added) =
            film_pass(&store, vec![("hset", set)], remux_candidate(), "new.mkv").await;
        let mut config = (*app.config.get()).clone();
        config.allow_resolution_downgrade = true;
        app.config.set(config);

        for _ in 0..2 {
            run_upgrade_once(&app).await;
            let file = crate::torrents::fixtures::film_file("new.mkv", 8_000_000_000, SET_FILM);
            dedup_after_the_idle_window(&app, "hnew", vec![file], &infos).await;
        }

        let added = added.lock().unwrap().clone();
        assert!(added.is_empty(), "staged: {added:?}");
        assert_eq!(set_film_slot(&store).await, "hset");
    }

    /// Ruling 29 leaves an ordinary upgrade alone: a better release of a film whose copy sits in a
    /// set another kept film needs is staged, the film's slot moves, and the set stays. Dedup keeps
    /// both, since the new copy ranks above the set's, and the next visit stages nothing more.
    #[tokio::test]
    async fn an_upgrade_to_a_better_copy_is_staged_though_the_set_it_replaces_stays() {
        let store = mem_store().await;
        let film = held_film(SET_FILM, "M");
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), held_film(OTHER_FILM, "N")],
            set_files(q1080_web_scored(10), q1080_remux()),
        );
        list_movie(&store, OTHER_FILM).await;
        let (app, infos, added) = film_pass(
            &store,
            vec![("hset", set.clone())],
            remux_candidate(),
            "new.mkv",
        )
        .await;

        for _ in 0..2 {
            run_upgrade_once(&app).await;
            let file = crate::torrents::fixtures::film_file("new.mkv", 8_000_000_000, SET_FILM);
            dedup_after_the_idle_window(&app, "hnew", vec![file], &infos).await;
        }

        assert_eq!(*added.lock().unwrap(), ["hnew"]);
        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(store.get_torrent("hnew".into()).await.is_some());
        assert_eq!(store.get_torrent("hset".into()).await, Some(set));
    }

    /// Rule 31: a second file of the film, beside the film's copy, is no file DMM could not place,
    /// so a torrent added directly that holds the film twice is replaced and removed.
    #[tokio::test]
    async fn one_that_holds_the_film_twice_is_replaced_and_removed() {
        let store = mem_store().await;
        let torrent = crate::torrents::fixtures::added_directly(
            vec![held_film(SET_FILM, "M")],
            vec![
                film_file_of("M.2020.mkv", SET_FILM, q1080_web_scored(10)),
                crate::torrents::fixtures::beside(
                    "M.2020.Extended.Cut.mkv",
                    6_000_000_000,
                    MediaKind::Movie,
                    SET_FILM,
                ),
            ],
        );
        let (app, _, deleted) = pass_over(&store, vec![("htwice", torrent)]).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew");
        assert!(store.get_torrent("htwice".into()).await.is_none());
        assert!(deleted.lock().unwrap().contains(&"t-htwice".to_string()));
    }

    /// Rule 39: a film in a set is judged on its own file's quality, never on another film's. The
    /// set's first title is the other film. With the film's own file a 720p WEB one and the other
    /// film's a 1080p REMUX one, the REMUX candidate is staged for the film. With the film's own
    /// file above `MAX_RESOLUTION` and the other film's a 1080p WEB one, the film keeps its copy
    /// while `ALLOW_RESOLUTION_DOWNGRADE` is off, and nothing is deleted.
    #[tokio::test]
    async fn the_baseline_of_a_film_in_a_set_is_its_own_files_quality() {
        for (own, other, upgraded) in [
            (q720_web(), q1080_remux(), true),
            (q2160_remux(), q1080_web_scored(10), false),
        ] {
            let store = mem_store().await;
            let set = crate::torrents::fixtures::added_directly(
                vec![held_film(OTHER_FILM, "N"), held_film(SET_FILM, "M")],
                set_files(own, other),
            );
            let (app, _, deleted) = pass_over(&store, vec![("hset", set)]).await;

            run_upgrade_once(&app).await;

            if upgraded {
                assert_eq!(set_film_slot(&store).await, "hnew");
            } else {
                assert_eq!(
                    set_film_slot(&store).await,
                    "hset",
                    "the copy above the ceiling stays served"
                );
                assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
            }
            assert!(
                store.get_torrent("hset".into()).await.is_some(),
                "upgraded: {upgraded}"
            );
        }
    }

    /// Ruling 24 inside a set: the second film of a set added directly has no quality recorded on
    /// its file, whose name shows a resolution above `MAX_RESOLUTION`. The quality backfill at the
    /// start of the tick reads it from the file's name, so the film stays under the
    /// corrective-downgrade rules: with `ALLOW_RESOLUTION_DOWNGRADE` off it keeps its slot and
    /// nothing is staged or deleted.
    #[tokio::test]
    async fn a_set_s_second_film_with_no_quality_is_judged_on_what_the_backfill_reads() {
        let store = mem_store().await;
        let path = "Set/M.2020.2160p.UHD.BluRay.REMUX.mkv";
        let set = crate::torrents::fixtures::added_directly(
            vec![held_film(OTHER_FILM, "N"), held_film(SET_FILM, "M")],
            vec![
                film_file_of("Set/N.2021.mkv", OTHER_FILM, q1080_remux()),
                crate::torrents::fixtures::film_file(path, 8_000_000_000, SET_FILM),
            ],
        );
        cache_files(
            &store,
            "hset",
            vec![feature_file(0, "Set/N.2021.mkv"), feature_file(1, path)],
        )
        .await;
        let (app, scraper, deleted) = pass_over(&store, vec![("hset", set)]).await;

        run_upgrade_once(&app).await;

        assert!(scraper.asked().contains(&"tt0027205".to_string()));
        assert_eq!(
            set_film_slot(&store).await,
            "hset",
            "the copy above the ceiling stays served"
        );
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
        assert!(
            store.get_torrent("hnew".into()).await.is_none(),
            "nothing staged"
        );
        let record = store.get_torrent("hset".into()).await.unwrap();
        let quality = record
            .film_copy(SET_FILM)
            .and_then(|file| file.quality.clone())
            .expect("the backfill read the film's quality from its file name");
        assert_eq!(quality.resolution, 2160);
    }

    /// Rule 27: a film that is in the library only because it came along in a set DMM fetched for
    /// another film, and that nobody lists, is not visited: nothing is searched for it and its
    /// cursor stays as it was. Once a list holds it, it is upgraded like any other film.
    #[tokio::test]
    async fn a_film_that_only_came_along_is_not_upgraded_while_nobody_lists_it() {
        for listed in [false, true] {
            let store = mem_store().await;
            let other = held_film(OTHER_FILM, "N");
            let set = crate::torrents::fixtures::fetched(
                &other,
                vec![other.clone(), held_film(SET_FILM, "M")],
                set_files(q720_web(), q1080_remux()),
            );
            let (app, scraper, _) = pass_over(&store, vec![("hset", set)]).await;
            list_movie(&store, OTHER_FILM).await;
            if listed {
                list_movie(&store, SET_FILM).await;
            }

            run_upgrade_once(&app).await;

            if listed {
                assert!(scraper.asked().contains(&"tt0027205".to_string()));
                assert_eq!(set_film_slot(&store).await, "hnew");
            } else {
                assert_eq!(
                    scraper.asked(),
                    vec!["tt0027206".to_string()],
                    "only the film the set was fetched for is searched"
                );
                assert_eq!(
                    store.get_upgrade_checked(&MediaType::Movie, SET_FILM).await,
                    0
                );
                assert_eq!(set_film_slot(&store).await, "hset");
            }
        }
    }

    /// The TMDB languages a visit fetches for a film in a set go to that film's own title in the
    /// set's record. The set's first title, another film, keeps its own.
    #[tokio::test]
    async fn the_languages_of_a_film_in_a_set_go_to_its_own_title() {
        let store = mem_store().await;
        let other = crate::torrents::HeldTitle {
            spoken_languages: Some(vec!["en".into()]),
            ..held_film(OTHER_FILM, "N")
        };
        let film = crate::torrents::HeldTitle {
            spoken_languages: None,
            ..held_film(SET_FILM, "M")
        };
        let set = crate::torrents::fixtures::added_directly(
            vec![other, film],
            set_files(q1080_remux(), q1080_remux()),
        );
        let (app, _, _) = pass_over(&store, vec![("hset", set)]).await;
        let calls = Arc::new(AtomicUsize::new(0));

        run_upgrade_once_with(
            &app,
            canned_details(calls.clone(), || Ok(fi_film_details())),
            |_| async { panic!("no aired lookup for a film") },
        )
        .await;

        let rec = store.get_torrent("hset".into()).await.unwrap();
        let languages = |tmdb_id: u64| {
            rec.titles
                .iter()
                .find(|t| t.tmdb_id == tmdb_id)
                .unwrap()
                .spoken_languages
                .clone()
        };
        assert_eq!(
            languages(SET_FILM),
            Some(fi_film_details().spoken_languages)
        );
        assert_eq!(languages(OTHER_FILM), Some(vec!["en".to_string()]));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one fetch, for the film");
    }

    /// An 8 GB video file `path` of a cached file list.
    fn feature_file(id: u32, path: &str) -> TorrentFile {
        TorrentFile {
            id,
            path: path.into(),
            bytes: 8_000_000_000,
            selected: 1,
        }
    }

    /// The cached file list of the torrent `id`, whose hash is `hash`: one feature-length video, as
    /// the scan caches for a torrent of one film. An unread torrent added directly with such a list
    /// is pruned when its film's swap replaces it (ruling 26).
    async fn cache_one_feature(store: &Store, id: &str, hash: &str) {
        store
            .put_infos(vec![(
                id.into(),
                TorrentInfo {
                    id: id.into(),
                    hash: hash.into(),
                    status: "downloaded".into(),
                    files: vec![feature_file(0, "M.2020.mkv")],
                    ..Default::default()
                },
            )])
            .await
            .unwrap();
    }

    /// The cached file list of the torrent `t-<hash>`, holding `files`.
    async fn cache_files(store: &Store, hash: &str, files: Vec<TorrentFile>) {
        store
            .put_infos(vec![(
                format!("t-{hash}"),
                TorrentInfo {
                    id: format!("t-{hash}"),
                    hash: hash.into(),
                    status: "downloaded".into(),
                    files,
                    ..Default::default()
                },
            )])
            .await
            .unwrap();
    }

    /// The set `hset`, fetched for [`SET_FILM`], whose other film [`OTHER_FILM`] is on a list and
    /// has one more copy: `hother`, a torrent added directly that no swap replaces, holding a
    /// 1080p REMUX file as good as the set's, whose cached file list is `other_files`. Returns
    /// what [`pass_over`] returns.
    async fn set_beside_another_copy_of_its_kept_film(
        store: &Store,
        other_files: Vec<TorrentFile>,
    ) -> (
        AppState,
        Arc<MockScraper>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let film = held_film(SET_FILM, "M");
        let other = held_film(OTHER_FILM, "N");
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), other.clone()],
            set_files(q1080_web_scored(10), q1080_remux()),
        );
        let single = crate::torrents::fixtures::added_directly(
            vec![other],
            vec![film_file_of(
                "N.2021.1080p.BluRay.REMUX.mkv",
                OTHER_FILM,
                q1080_remux(),
            )],
        );
        list_movie(store, OTHER_FILM).await;
        cache_files(store, "hother", other_files).await;
        pass_over(store, vec![("hset", set), ("hother", single)]).await
    }

    /// Rule 40 with rule 29's "serves" read as dedup reads it (ruling 26): a set stays after its
    /// film's swap while the only other copy of a kept film it holds is in a torrent the instant
    /// repair hides, which nothing can play.
    #[tokio::test]
    async fn a_replaced_set_stays_while_the_other_copy_of_its_kept_film_is_hidden_by_a_repair() {
        let store = mem_store().await;
        let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
            &store,
            vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
        )
        .await;
        app.repair_manager
            .set_state_for_test("t-hother", crate::repair::RepairState::Broken)
            .await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "the set stays"
        );
        assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
    }

    /// The same for a lapsed entry: the other copy's torrent is listed, but its cached file list
    /// shows no video file.
    #[tokio::test]
    async fn a_replaced_set_stays_while_the_other_copy_of_its_kept_film_lists_no_video() {
        let store = mem_store().await;
        let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(&store, vec![]).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "the set stays"
        );
        assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
    }

    /// Ruling 9 (ruling 26): a copy the pass prunes after a swap gets a removal mark that the scan's
    /// reader finds, so a listing that still shows the torrent for a moment does not have the
    /// account mirror record it again. One whose delete fails keeps its record and gets no mark.
    #[tokio::test]
    async fn a_copy_the_pass_prunes_gets_a_removal_mark_and_one_it_cannot_delete_none() {
        for fail_delete in [false, true] {
            let store = mem_store().await;
            put_movie_copy(&store, 27205, "tt1", "hold").await;
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                fail_delete,
                ..staging_mock(vec![hold_torrent()], remux_info())
            });
            let scraper = Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            });
            let app = app_with(scraper, provider, store.clone());

            run_upgrade_once(&app).await;

            assert_eq!(set_film_slot(&store).await, "hnew", "{fail_delete}");
            let marked = crate::tasks::removed_since(&store, now_secs()).await;
            assert_eq!(marked.contains("hold"), !fail_delete, "{fail_delete}");
            assert_eq!(
                store.get_torrent("hold".into()).await.is_some(),
                fail_delete,
                "{fail_delete}"
            );
        }
    }

    /// Ruling 9 (ruling 26): a candidate the pass discards, here a set found after the add, gets a
    /// removal mark once its delete succeeded, and its staging intent closes after that. One whose
    /// delete fails gets no mark, and its intent stays open for the staging sweep.
    #[tokio::test]
    async fn a_candidate_the_pass_discards_gets_a_removal_mark_and_one_it_cannot_delete_none() {
        for fail_delete in [false, true] {
            let store = mem_store().await;
            put_movie_copy(&store, 27205, "tt1", "hold").await;
            let set = TorrentInfo {
                files: vec![
                    feature_file(0, "Set/M.2020.mkv"),
                    feature_file(1, "Set/N.2021.mkv"),
                ],
                ..remux_info()
            };
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                fail_delete,
                ..staging_mock(vec![hold_torrent()], set)
            });
            let scraper = Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            });
            let app = app_with(scraper, provider, store.clone());

            run_upgrade_once(&app).await;

            assert!(app.engine.is_known_set("hnew"), "{fail_delete}");
            let marked = crate::tasks::removed_since(&store, now_secs()).await;
            assert_eq!(marked.contains("hnew"), !fail_delete, "{fail_delete}");
            let open: Vec<String> = store
                .all_staging_intents()
                .await
                .into_iter()
                .map(|(hash, _)| hash)
                .collect();
            assert_eq!(
                open.contains(&"hnew".to_string()),
                fail_delete,
                "{fail_delete}"
            );
            assert!(
                store.get_torrent("hold".into()).await.is_some(),
                "{fail_delete}"
            );
        }
    }

    /// Ruling 9 (ruling 26): a staged copy the pass rolls back, here because the provider listing
    /// fails at the swap, gets a removal mark once its delete succeeded.
    #[tokio::test]
    async fn a_candidate_the_pass_rolls_back_gets_a_removal_mark() {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            // The pass's listing and the check before the add answer; the swap's listing fails.
            fail_get_torrents_after: Some(2),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        assert!(store.get_torrent("hnew".into()).await.is_none());
        assert!(crate::tasks::removed_since(&store, now_secs())
            .await
            .contains("hnew"));
        assert_eq!(set_film_slot(&store).await, "hold");
    }

    /// Ruling 26's carve-out (rule 50): a torrent added directly that the step carried as one film's
    /// record with its files unread, while its cached file list shows two feature-length videos,
    /// stays after its film's swap, and only the slot moves. Once the scan has read its files and
    /// nothing kept needs it, the film's next swap prunes it.
    #[tokio::test]
    async fn a_hand_added_set_with_unread_files_stays_after_its_films_swap_and_goes_once_read() {
        let store = mem_store().await;
        store
            .put_owned(
                "hset".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q720_web()),
                },
            )
            .await
            .unwrap();
        cache_files(
            &store,
            "hset",
            vec![
                feature_file(0, "Set/M.2020.mkv"),
                feature_file(1, "Set/N.2021.mkv"),
            ],
        )
        .await;
        let set_torrent = Torrent {
            id: "t-hset".into(),
            hash: "hset".into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![web_1080_candidate()],
                ..Default::default()
            }),
            Arc::new(MockProvider {
                deleted: deleted.clone(),
                ..staging_mock(
                    vec![set_torrent.clone()],
                    staged_movie_info("hweb", "M.2020.1080p.WEB-DL.mkv"),
                )
            }),
            store.clone(),
        );

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hweb", "the slot moves");
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "the set stays while its files are unread"
        );
        assert!(deleted.lock().unwrap().is_empty());

        // The scan reads its files: the film, and another film that left its last list long ago.
        store
            .put_torrent(
                "hset".into(),
                crate::torrents::fixtures::added_directly(
                    vec![held_film(SET_FILM, "M"), held_film(OTHER_FILM, "N")],
                    set_files(q720_web(), q1080_remux()),
                ),
            )
            .await
            .unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, OTHER_FILM)], 1)
            .await
            .unwrap();
        let staged = Torrent {
            id: "t-hweb".into(),
            hash: "hweb".into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            remux_staging_provider(vec![set_torrent, staged], deleted.clone()),
            store.clone(),
        );

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew");
        assert!(
            store.get_torrent("hset".into()).await.is_none(),
            "read, and needed by nothing kept: pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"t-hset".to_string()));
    }

    /// Rule 27 for a show: a show whose episodes came along in a set DMM fetched for a film, and that
    /// nobody lists, is not visited (no language lookup for it, its cursor as it was). Once a list
    /// holds it, it is.
    #[tokio::test]
    async fn a_show_that_only_came_along_is_not_upgraded_while_nobody_lists_it() {
        for listed in [false, true] {
            let store = mem_store().await;
            let film = held_film(SET_FILM, "M");
            let show = crate::torrents::HeldTitle {
                spoken_languages: None,
                ..crate::torrents::fixtures::show(SHOW_TMDB, "S", "2019")
            };
            let episode = crate::torrents::FileRecord {
                quality: Some(q1080_remux()),
                ..crate::torrents::fixtures::episode_file(
                    "Set/S.S01E01.mkv",
                    2_000_000_000,
                    SHOW_TMDB,
                    &[(1, 1)],
                )
            };
            let set = crate::torrents::fixtures::fetched(
                &film,
                vec![film.clone(), show],
                vec![
                    film_file_of("Set/M.2020.mkv", SET_FILM, q1080_remux()),
                    episode,
                ],
            );
            store.put_torrent("hset".into(), set).await.unwrap();
            if listed {
                list_title(&store, MediaType::Show, SHOW_TMDB).await;
            }
            let app = app_with(
                Arc::new(MockScraper::default()),
                Arc::new(MockProvider {
                    torrents: listing_of(&["hset"]),
                    ..Default::default()
                }),
                store.clone(),
            );
            let calls = Arc::new(AtomicUsize::new(0));

            run_upgrade_once_with(
                &app,
                canned_details(calls.clone(), || Ok(fi_film_details())),
                canned_aired(&[(1, 1)], Arc::new(AtomicUsize::new(0))),
            )
            .await;

            assert_eq!(
                calls.load(Ordering::SeqCst),
                usize::from(listed),
                "the show's languages are looked up only on a visit; listed: {listed}"
            );
            if !listed {
                assert_eq!(
                    store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
                    0
                );
            }
        }
    }

    /// What [`MidPassScraper`] changes in the store on its first search, while the pass runs.
    enum MidPass {
        /// Put the film on user a's list.
        List(u64),
        /// Leave a row in the lists that does not decode, so they cannot be read.
        BreakLists,
    }

    /// A scraper that answers with the REMUX candidate ([`remux_candidate`]) and, on its first
    /// search, makes one change to `store` ([`MidPass`]): a change that lands after the pass built
    /// its queue and before its first swap.
    struct MidPassScraper {
        inner: MockScraper,
        store: Store,
        change: MidPass,
        done: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Scraper for MidPassScraper {
        async fn find(
            &self,
            imdb_id: &str,
            kind: MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
            if !self.done.swap(true, Ordering::SeqCst) {
                match self.change {
                    MidPass::List(tmdb_id) => list_movie(&self.store, tmdb_id).await,
                    MidPass::BreakLists => self
                        .store
                        .put_undecodable_list_row(crate::store::ListTable::Entries),
                }
            }
            self.inner.find(imdb_id, kind, season, episode).await
        }
    }

    /// [`pass_over_with`] the set `hset`, fetched for [`SET_FILM`], whose other film only came
    /// along and is on no list, with a [`MidPassScraper`] that makes `change`. Returns the app and
    /// the torrent ids the provider deletes.
    async fn set_pass_with_a_change_midway(
        store: &Store,
        change: MidPass,
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let film = held_film(SET_FILM, "M");
        let set = crate::torrents::fixtures::fetched(
            &film,
            vec![film.clone(), held_film(OTHER_FILM, "N")],
            set_files(q1080_web_scored(10), q1080_remux()),
        );
        let scraper = Arc::new(MidPassScraper {
            inner: MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            },
            store: store.clone(),
            change,
            done: std::sync::atomic::AtomicBool::new(false),
        });
        pass_over_with(store, vec![("hset", set)], scraper).await
    }

    /// Rule 40 when the lists cannot be read at the swap: nothing is pruned, and the slot still
    /// moves. The set's other film only came along, so with the lists read the set would go.
    #[tokio::test]
    async fn a_failed_read_at_the_swap_prunes_nothing_and_the_slot_still_moves() {
        let store = mem_store().await;
        let (app, deleted) = set_pass_with_a_change_midway(&store, MidPass::BreakLists).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(store.get_torrent("hset".into()).await.is_some());
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// Rule 40 reads the lists afresh at the swap: a film put on a list while the pass runs keeps
    /// the set that holds its only copy, though it only came along when the pass built its queue.
    #[tokio::test]
    async fn a_film_listed_while_the_pass_runs_keeps_its_set() {
        let store = mem_store().await;
        let (app, deleted) = set_pass_with_a_change_midway(&store, MidPass::List(OTHER_FILM)).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(store.get_torrent("hset".into()).await.is_some());
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// Rule 40 with two replaced sets that each hold the film and a copy of another kept film that
    /// no other torrent holds: each is judged with both left out, so both stay, though each serves
    /// the other film as well as the other set does.
    #[tokio::test]
    async fn two_replaced_sets_holding_another_kept_film_both_stay() {
        let store = mem_store().await;
        let film = held_film(SET_FILM, "M");
        let set = || {
            crate::torrents::fixtures::fetched(
                &film,
                vec![film.clone(), held_film(OTHER_FILM, "N")],
                set_files(q1080_web_scored(10), q1080_remux()),
            )
        };
        for hash in ["hset", "hset2"] {
            cache_files(
                &store,
                hash,
                vec![
                    feature_file(0, "Set/M.2020.mkv"),
                    feature_file(1, "Set/N.2021.mkv"),
                ],
            )
            .await;
        }
        list_movie(&store, OTHER_FILM).await;
        let (app, _, deleted) = pass_over(&store, vec![("hset", set()), ("hset2", set())]).await;

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(store.get_torrent("hset".into()).await.is_some());
        assert!(store.get_torrent("hset2".into()).await.is_some());
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// Ruling 27: an upgrade's prune and dedup never judge at the same time. A stand-in for dedup
    /// holds the lock: the better copy is staged and recorded, and the swap waits. The stand-in
    /// removes `hother`, the other copy of the listed film the set holds, and lets go. The swap then
    /// moves the slot, reads the records afresh, finds that the set holds that film's only copy,
    /// and keeps it.
    #[tokio::test]
    async fn a_swaps_prune_waits_for_dedup_and_keeps_a_set_whose_other_copy_dedup_removed() {
        let store = mem_store().await;
        let (app, _, deleted) = set_beside_another_copy_of_its_kept_film(
            &store,
            vec![feature_file(0, "N.2021.1080p.BluRay.REMUX.mkv")],
        )
        .await;
        let dedup = app.redundant_removal.clone().lock_owned().await;
        let pass = tokio::spawn({
            let app = app.clone();
            async move { run_upgrade_once(&app).await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while store.get_torrent("hnew".into()).await.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the better copy is staged and recorded");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "the prune waits for the lock"
        );

        store
            .mark_removed_and_forget("hother".into(), now_secs())
            .await
            .unwrap();
        drop(dedup);
        pass.await.unwrap();

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(
            store.get_torrent("hset".into()).await.is_some(),
            "the set now holds the listed film's only copy"
        );
        assert!(!deleted.lock().unwrap().contains(&"t-hset".to_string()));
    }

    /// Ruling 26's carve-out when the cached file list cannot be read: a torrent added directly,
    /// carried with its files unread, whose cached file list's row does not decode, stays after its
    /// film's swap, since nothing tells what else it holds; only the slot moves.
    #[tokio::test]
    async fn a_hand_added_torrent_with_unread_files_stays_when_its_cached_file_list_cannot_be_read()
    {
        let store = mem_store().await;
        store
            .put_owned(
                "hset".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q720_web()),
                },
            )
            .await
            .unwrap();
        store.put_raw_row("torrent_infos", "t-hset", b"not a file list");
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            remux_staging_provider(
                vec![Torrent {
                    id: "t-hset".into(),
                    hash: "hset".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                }],
                deleted.clone(),
            ),
            store.clone(),
        );

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew", "the slot moves");
        assert!(store.get_torrent("hset".into()).await.is_some());
        assert!(deleted.lock().unwrap().is_empty(), "nothing is deleted");
    }

    /// Ruling 26's carve-out with no cached file list at all: a torrent added directly whose files
    /// are unread, and of which the cache holds no list, stays after its film's swap, since nothing
    /// says what it holds; only the slot moves. Once the scan has read its files and nothing kept
    /// needs it, the film's next swap prunes it.
    #[tokio::test]
    async fn a_hand_added_torrent_with_unread_files_and_no_cached_list_stays_and_goes_once_read() {
        let store = mem_store().await;
        store
            .put_owned(
                "hhand".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::AddedDirectly,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q720_web()),
                },
            )
            .await
            .unwrap();
        let hand = Torrent {
            id: "t-hhand".into(),
            hash: "hhand".into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![web_1080_candidate()],
                ..Default::default()
            }),
            Arc::new(MockProvider {
                deleted: deleted.clone(),
                ..staging_mock(
                    vec![hand.clone()],
                    staged_movie_info("hweb", "M.2020.1080p.WEB-DL.mkv"),
                )
            }),
            store.clone(),
        );

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hweb", "the slot moves");
        assert!(
            store.get_torrent("hhand".into()).await.is_some(),
            "nothing says what it holds while its files are unread"
        );
        assert!(deleted.lock().unwrap().is_empty());

        // The scan reads its files: the film alone.
        store
            .put_torrent(
                "hhand".into(),
                crate::torrents::fixtures::added_directly(
                    vec![held_film(SET_FILM, "M")],
                    vec![film_file_of("M.2020.mkv", SET_FILM, q720_web())],
                ),
            )
            .await
            .unwrap();
        let staged = Torrent {
            id: "t-hweb".into(),
            hash: "hweb".into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            remux_staging_provider(vec![hand, staged], deleted.clone()),
            store.clone(),
        );

        run_upgrade_once(&app).await;

        assert_eq!(set_film_slot(&store).await, "hnew");
        assert!(
            store.get_torrent("hhand".into()).await.is_none(),
            "read, and needed by nothing kept: pruned"
        );
        assert!(deleted.lock().unwrap().contains(&"t-hhand".to_string()));
    }

    /// A title whose copy is being read is skipped (cursor unchanged, so the next pass retries it),
    /// and the pass carries on with the other titles instead of stopping.
    #[tokio::test]
    async fn a_title_being_read_is_skipped_and_the_pass_moves_on() {
        let store = mem_store().await;
        let watched = put_movie_copy(&store, 27205, "tt1", "hwatched").await;
        let other = put_movie_copy(&store, 27206, "tt2", "hother").await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![watched, other], deleted.clone());
        let scraper = Arc::new(MockScraper {
            candidates: vec![remux_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        app.read_activity.touch("hwatched").await;

        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hwatched",
            "the film being watched keeps its copy"
        );
        assert!(!deleted.lock().unwrap().contains(&"t-hwatched".to_string()));
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "and is retried on the next pass"
        );
        assert_eq!(
            store.get_selection(movie_slot(27206)).await.unwrap().hash,
            "hnew",
            "the other film is still upgraded"
        );
        assert!(deleted.lock().unwrap().contains(&"t-hother".to_string()));
        assert!(store.get_upgrade_checked(&MediaType::Movie, 27206).await > 0);
    }

    #[tokio::test]
    async fn handler_defer_keeps_cursor_unstamped_when_no_copy_is_read() {
        // No copy of the title is read (`run_upgrade_once`'s per-title read check passes), but the
        // handler defers (here: a transient scrape failure). The cursor must stay unstamped so the
        // title is reconsidered next tick, not skipped for a full cursor wrap. (Before the
        // Deferred/NoChange split this stamped the cursor.)
        let store = mem_store().await;
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web_scored(10)),
                },
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![hold_torrent()],
            ..Default::default()
        });
        let app = app_with(Arc::new(FailScraper), provider, store.clone());
        // No reads ⇒ the per-title read check passes and the handler is actually invoked.
        run_upgrade_once(&app).await;
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "a handler-deferred (transient) title must keep its cursor unstamped"
        );
    }

    #[tokio::test]
    async fn no_meaningful_upgrade_stamps_the_cursor() {
        // A genuine "no upgrade exists" outcome (no copy read, scraper offers only a same-quality
        // release) IS evaluated to completion → the cursor advances so the budget rotates onward.
        let store = mem_store().await;
        store
            .put_owned(
                "hold".into(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q1080_web_scored(10)),
                },
            )
            .await
            .unwrap();
        let scraper = Arc::new(MockScraper {
            candidates: vec![web_1080_candidate()], // same tier+resolution → not a meaningful upgrade
            ..Default::default()
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![hold_torrent()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        run_upgrade_once(&app).await;
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
            "a fully-evaluated no-upgrade title must advance the cursor"
        );
        // And prove it advanced via the genuine no-upgrade path, NOT a staging failure: the candidate
        // ("hweb") must never have been staged/recorded, and the owned record is untouched.
        assert!(
            store.get_owned("hweb".into()).await.is_none(),
            "a same-quality candidate must NOT be staged"
        );
        assert_eq!(
            store.get_owned("hold".into()).await.unwrap().status,
            OwnedStatus::Verified,
            "the existing owned record must be untouched (no swap)"
        );
    }

    #[tokio::test]
    async fn round_robin_budget_processes_only_the_stalest_title() {
        // run_upgrade_once orders owned titles through `upgrade_batch`: titles needing attention
        // first, each group least-recently-checked first (`get_upgrade_checked`), capped at
        // `budget_per_tick`. Here no title needs attention: THREE owned movies with DISTINCT seeded
        // cursors and a budget of 1 ⇒ only the STALEST (smallest cursor) is evaluated this tick; the
        // other two keep their pre-seeded cursors untouched. Each title's scrape returns a
        // same-quality release (genuine no-upgrade), so the evaluated title advances its cursor
        // (→ now_secs(), far above the seeded epochs) without staging anything — isolating the
        // round-robin selection.
        let store = mem_store().await;
        let ids = [101u64, 202, 303];
        for &id in &ids {
            let mut req = movie_req();
            req.tmdb_id = id;
            req.metadata.external_id = Some(format!("tmdb:{id}"));
            store
                .put_owned(
                    format!("h{id}"),
                    TitleCopy {
                        request: req,
                        origin: Origin::Fetched,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(q1080_web_scored(10)),
                    },
                )
                .await
                .unwrap();
        }
        // Distinct seeded cursors: 303 is the STALEST (smallest), 101 the freshest.
        store
            .set_upgrade_checked(&MediaType::Movie, 101, 3_000)
            .await
            .unwrap();
        store
            .set_upgrade_checked(&MediaType::Movie, 202, 2_000)
            .await
            .unwrap();
        store
            .set_upgrade_checked(&MediaType::Movie, 303, 1_000)
            .await
            .unwrap();

        let scraper = Arc::new(MockScraper {
            candidates: vec![web_1080_candidate()], // same tier+resolution → no meaningful upgrade
            ..Default::default()
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                Torrent {
                    id: "t101".into(),
                    hash: "h101".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "t202".into(),
                    hash: "h202".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "t303".into(),
                    hash: "h303".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        // Budget of 1: only one (the stalest) title may be processed this tick.
        let mut config = (*app.config.get()).clone();
        config.upgrade.budget_per_tick = Some(1);
        app.config.set(config);

        run_upgrade_once(&app).await;

        // Only the stalest (303) was evaluated → its cursor advanced past ALL seeded epochs.
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 303).await > 3_000,
            "the stalest title must be processed (cursor advanced to now_secs)"
        );
        // The other two were over budget this tick → cursors untouched.
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 202).await,
            2_000,
            "the second-stalest title must be left for a later tick (over budget)"
        );
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 101).await,
            3_000,
            "the freshest title must be left for a later tick (over budget)"
        );
    }

    #[tokio::test]
    async fn a_title_holding_an_unknown_copy_is_visited_ahead_of_its_turn() {
        // Three owned movies; 303 holds a copy of unknown quality (untagged resolution) but was checked
        // MOST recently. With a budget of 2, half of it (1) goes to titles needing attention, so 303 is
        // visited this tick, and the other slot goes to the stalest remaining title (101). The scrape
        // finds nothing, so each visited title is evaluated to completion and its cursor advances.
        let store = mem_store().await;
        for (id, resolution) in [(101u64, 1080u16), (202, 1080), (303, 0)] {
            let mut req = movie_req();
            req.tmdb_id = id;
            req.metadata.external_id = Some(format!("tmdb:{id}"));
            store
                .put_owned(
                    format!("h{id}"),
                    TitleCopy {
                        request: req,
                        origin: Origin::Fetched,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(QualitySummary {
                            cached: true,
                            source_tier: 3_000,
                            resolution,
                            score: 10,
                            unverified: false,
                        }),
                    },
                )
                .await
                .unwrap();
        }
        for (id, last) in [(101u64, 1_000u64), (202, 2_000), (303, 3_000)] {
            store
                .set_upgrade_checked(&MediaType::Movie, id, last)
                .await
                .unwrap();
        }
        let scraper = Arc::new(MockScraper::default());
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&["h101", "h202", "h303"]),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let mut config = (*app.config.get()).clone();
        config.upgrade.budget_per_tick = Some(2);
        app.config.set(config);

        run_upgrade_once(&app).await;

        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 303).await > 3_000,
            "the title holding an unknown copy is visited despite its recent check"
        );
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 101).await > 3_000,
            "the rest of the budget still goes to the stalest title"
        );
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 202).await,
            2_000,
            "over budget this tick"
        );
    }

    #[tokio::test]
    async fn with_no_budget_every_title_is_visited() {
        let store = mem_store().await;
        for id in [101u64, 202, 303] {
            let mut req = movie_req();
            req.tmdb_id = id;
            req.metadata.external_id = Some(format!("tmdb:{id}"));
            store
                .put_owned(
                    format!("h{id}"),
                    TitleCopy {
                        request: req,
                        origin: Origin::Fetched,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(q1080_web()),
                    },
                )
                .await
                .unwrap();
            store
                .set_upgrade_checked(&MediaType::Movie, id, id)
                .await
                .unwrap();
        }
        let scraper = Arc::new(MockScraper::default());
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&["h101", "h202", "h303"]),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let mut config = (*app.config.get()).clone();
        config.upgrade.budget_per_tick = None;
        app.config.set(config);

        run_upgrade_once(&app).await;

        for id in [101u64, 202, 303] {
            assert!(
                store.get_upgrade_checked(&MediaType::Movie, id).await > 1_000,
                "tmdb {id} is visited: with no budget a pass covers the whole library"
            );
        }
    }

    #[test]
    fn upgrade_batch_puts_titles_needing_attention_first_and_never_starves_the_rest() {
        // (last_checked, needs_attention, title)
        let queue = || {
            vec![
                (5, true, "a1"),
                (1, false, "r1"),
                (7, true, "a3"),
                (2, false, "r2"),
                (6, true, "a2"),
                (3, false, "r3"),
            ]
        };
        // No budget: every title, attention first, each group least recently checked first.
        assert_eq!(
            upgrade_batch(queue(), None),
            vec!["a1", "a2", "a3", "r1", "r2", "r3"]
        );
        // A budget covering the queue behaves the same.
        assert_eq!(upgrade_batch(queue(), Some(6)).len(), 6);
        // A smaller budget: half (rounded down) for the attention titles, the rest to whichever
        // remaining titles were checked least recently.
        assert_eq!(
            upgrade_batch(queue(), Some(4)),
            vec!["a1", "a2", "r1", "r2"]
        );
        assert_eq!(
            upgrade_batch(queue(), Some(5)),
            vec!["a1", "a2", "r1", "r2", "r3"]
        );
        // A budget of 1 has no attention share: plain least-recently-checked rotation.
        assert_eq!(upgrade_batch(queue(), Some(1)), vec!["r1"]);
        // When every other title has had its turn, attention titles fill the remaining budget.
        let few = vec![
            (9, false, "r1"),
            (5, true, "a1"),
            (6, true, "a2"),
            (7, true, "a3"),
        ];
        assert_eq!(upgrade_batch(few, Some(3)), vec!["a1", "a2", "a3"]);
        // Equal cursors keep the queue's own order.
        let tied = vec![(0, false, "x"), (0, false, "y"), (0, true, "z")];
        assert_eq!(upgrade_batch(tied, None), vec!["z", "x", "y"]);
    }

    #[test]
    fn needs_attention_flags_settled_copies_of_unknown_or_unchecked_quality() {
        let rec = |status: OwnedStatus, quality: Option<QualitySummary>| TitleCopy {
            request: movie_req(),
            origin: Origin::AddedDirectly,
            added_at: 1,
            status,
            provides: vec![],
            quality,
        };
        let q = |resolution: u16, source_tier: i64, unverified: bool| QualitySummary {
            cached: true,
            source_tier,
            resolution,
            score: 10,
            unverified,
        };
        let good = rec(OwnedStatus::Verified, Some(q(1080, 3_000, false)));
        assert!(!needs_attention([&good], 1080));
        for odd in [
            rec(OwnedStatus::Verified, None),
            rec(OwnedStatus::Verified, Some(q(0, 3_000, false))),
            rec(OwnedStatus::Verified, Some(q(1080, 0, false))),
            rec(OwnedStatus::Verified, Some(q(1080, 3_000, true))),
        ] {
            assert!(needs_attention([&good, &odd], 1080), "{:?}", odd.quality);
        }
        // An over-ceiling copy is never unknown, whatever its source tier.
        let over = rec(OwnedStatus::Verified, Some(q(2160, 0, false)));
        assert!(!needs_attention([&over], 1080));
        // An unsettled (Pending) copy is left to `observe`.
        let pending = rec(OwnedStatus::Pending, None);
        assert!(!needs_attention([&pending], 1080));
    }

    /// A known resolution stays a floor in the baseline too: owning a 1080p copy with an untagged
    /// source and a 720p WEB copy, the baseline is the 1080p one, so a 720p candidate — which
    /// would "improve" the 720p WEB copy — is never adopted and the swap never prunes the 1080p
    /// copy (only the gated corrective downgrade ever trades resolution down).
    #[tokio::test]
    async fn best_owned_quality_keeps_an_unknown_copys_resolution_as_a_floor() {
        let store = mem_store().await;
        let rec = |resolution: u16, tier: i64, score: i64| TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(QualitySummary {
                cached: true,
                source_tier: tier,
                resolution,
                score,
                unverified: false,
            }),
        };
        store
            .put_owned("a720web".into(), rec(720, 3_000, 1_000_000))
            .await
            .unwrap();
        store
            .put_owned("b1080".into(), rec(1080, 0, 1))
            .await
            .unwrap();
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            store.clone(),
        );
        let best = best_owned_quality(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &["a720web".into(), "b1080".into()],
        )
        .await
        .expect("a baseline exists");
        assert_eq!((best.resolution, best.source_tier), (1080, 0));
        let prefs = &app.config.get().acquisition.prefs;
        let cand = |resolution: u16, tier: i64| QualitySummary {
            cached: true,
            source_tier: tier,
            resolution,
            score: 2_000_000,
            unverified: false,
        };
        assert_eq!(
            release::is_target_improvement(&best, &cand(720, 6_000), prefs),
            release::Improvement::None,
            "a 720p BluRay must not prune the 1080p copy"
        );
        assert_eq!(
            release::is_target_improvement(&best, &cand(1080, 3_000), prefs),
            release::Improvement::Upgrade,
            "a known 1080p release improves on both copies"
        );
        // Among unknown copies too: a higher-scoring copy with an untagged resolution doesn't make
        // the 1080p one prunable by a 720p release.
        store
            .put_owned("cremux".into(), rec(0, 8_000, 9_000_000))
            .await
            .unwrap();
        let best = best_owned_quality(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &["b1080".into(), "cremux".into()],
        )
        .await
        .expect("a baseline exists");
        assert_eq!(best.resolution, 1080);
    }

    #[tokio::test]
    async fn best_owned_quality_picks_best_copy_known_before_unknown() {
        let store = mem_store().await;
        let rec = |tier: i64, score: i64| TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(QualitySummary {
                cached: true,
                source_tier: tier,
                resolution: 1080,
                score,
                unverified: false,
            }),
        };
        // "aweb" sorts BEFORE "zremux" — the old code baselined off the first (worse) copy.
        store
            .put_owned("aweb".into(), rec(3_000, 1_003_000))
            .await
            .unwrap();
        store
            .put_owned("zremux".into(), rec(8_000, 1_008_000))
            .await
            .unwrap();
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            store.clone(),
        );
        let best = best_owned_quality(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &["aweb".into(), "zremux".into()],
        )
        .await
        .expect("both qualities known");
        assert_eq!(
            best.source_tier, 8_000,
            "baseline must be the BEST owned copy (REMUX), not the lexicographically-first (WEB)"
        );

        // An unknown-quality copy (no recorded quality) is the LOWEST quality: it never becomes the
        // baseline while a known copy exists…
        let mut unknown = rec(3_000, 1_003_000);
        unknown.quality = None;
        store
            .put_owned("bunknown".into(), unknown.clone())
            .await
            .unwrap();
        let mut partial = rec(0, 9_999_999); // source untagged → unknown, even with a higher score
        partial.quality.as_mut().unwrap().source_tier = 0;
        store.put_owned("cpartial".into(), partial).await.unwrap();
        let best = best_owned_quality(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &[
                "aweb".into(),
                "bunknown".into(),
                "cpartial".into(),
                "zremux".into(),
            ],
        )
        .await
        .expect("a baseline exists");
        assert_eq!(
            best.source_tier, 8_000,
            "known before unknown: REMUX is the baseline"
        );
        // …and a title owned ONLY as unknown copies baselines as unknown, so any known cached
        // within-ceiling candidate is an improvement.
        let best = best_owned_quality(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &["bunknown".into()],
        )
        .await
        .expect("unknown baseline");
        assert!(release::is_unknown_quality(&best, 1080));
        assert_eq!(
            release::is_target_improvement(
                &best,
                &QualitySummary {
                    cached: true,
                    source_tier: 3_000,
                    resolution: 720,
                    score: 1,
                    unverified: false,
                },
                &app.config.get().acquisition.prefs
            ),
            release::Improvement::Upgrade
        );
        // No owned record at all → no baseline.
        assert!(best_owned_quality(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &["gone".into()]
        )
        .await
        .is_none());
    }

    #[tokio::test]
    async fn no_meaningful_upgrade_is_a_noop() {
        let store = mem_store().await;
        // Owned: cached WEB 1080p movie, Verified, with a selection.
        put_movie_copy(&store, 27205, "tt1", "hold").await;

        // Scraper returns only a same-tier same-resolution WEB 1080p candidate — not an upgrade.
        let scraper = Arc::new(MockScraper {
            candidates: vec![web_1080_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&["hold"]),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing pruned on no-upgrade"
        );
        assert!(
            store.get_owned("hweb".into()).await.is_none(),
            "no new owned record for same-tier candidate"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "selection unchanged"
        );
    }

    #[tokio::test]
    async fn above_ceiling_cached_release_is_not_staged() {
        let store = mem_store().await;
        // Owned: cached WEB 1080p movie, Verified, with a selection.
        put_movie_copy(&store, 27205, "tt1", "hold").await;

        // Scraper returns a cached 2160p REMUX — above the P1080 ceiling in AcquisitionConfig::default().
        let cand_4k = RawCandidate {
            name: "Torrentio\n2160p".into(),
            description: "M.2020.2160p.BluRay.REMUX.x265\nRD+".into(),
            info_hash: "h4k".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.2160p.REMUX.mkv".into()),
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand_4k],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&["hold"]),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        run_upgrade_once(&app).await;

        // release::score returns None for 2160p when ceiling is P1080 → candidate is filtered out.
        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing staged/pruned when candidate is above ceiling"
        );
        assert!(
            store.get_owned("h4k".into()).await.is_none(),
            "no new owned record for above-ceiling candidate"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "selection unchanged"
        );
    }

    // ── corrective-downgrade tests ────────────────────────────────────────────

    /// Harness for the movie corrective-downgrade tests: a single owned copy ABOVE the P1080
    /// ceiling (2160p REMUX — as if acquired before the ceiling was lowered, or mirrored from a
    /// pre-existing library file), with the movie selection pointing at it, plus a cached
    /// within-ceiling 1080p REMUX candidate available from the scraper/provider.
    struct DowngradeHarness {
        app: AppState,
        tmdb: u64,
        owned_hashes: Vec<String>,
        rec: TitleCopy,
        owned_2160_hash: String,
        cand_1080_hash: String,
    }

    impl DowngradeHarness {
        /// Set `allow_resolution_downgrade` in the harness's configuration (`ConfigHandle::set`).
        fn set_allow_downgrade(&mut self, v: bool) {
            let mut cfg = (*self.app.config.get()).clone();
            cfg.allow_resolution_downgrade = v;
            self.app.config.set(cfg);
        }
    }

    async fn harness_with_owned_movie_2160_and_1080_candidate() -> DowngradeHarness {
        harness_with_owned_movie_2160_and(remux_candidate(), "M.2020.1080p.REMUX.mkv").await
    }

    /// [`harness_with_owned_movie_2160_and_1080_candidate`] with `cand` (resolving to `file`) as the
    /// within-ceiling replacement.
    async fn harness_with_owned_movie_2160_and(cand: RawCandidate, file: &str) -> DowngradeHarness {
        let store = mem_store().await;
        let owned_2160_hash = "h2160".to_string();
        store
            .put_owned(
                owned_2160_hash.clone(),
                TitleCopy {
                    request: movie_req(),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(QualitySummary {
                        cached: true,
                        source_tier: 8_000,
                        resolution: 2160,
                        score: 1_008_000,
                        unverified: false,
                    }),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: owned_2160_hash.clone(),
                    file_path: "old2160.mkv".into(),
                },
            )
            .await
            .unwrap();

        let cand_1080_hash = cand.info_hash.clone();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "told".into(),
                hash: owned_2160_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet: Some(AddMagnetResponse {
                id: "tnew".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tnew".into(),
                hash: cand_1080_hash.clone(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: file.into(),
                    bytes: 20_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/new".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/new".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let rec = store.get_owned(owned_2160_hash.clone()).await.unwrap();

        DowngradeHarness {
            app,
            tmdb: 27205,
            owned_hashes: vec![owned_2160_hash.clone()],
            rec,
            owned_2160_hash,
            cand_1080_hash,
        }
    }

    /// A scraper that answers as `inner` and, the first time it is asked, sets the configuration
    /// in `save`: an admin's save landing in the middle of an upgrade pass.
    struct SavesDuringThePass {
        inner: MockScraper,
        save: std::sync::Mutex<Option<(crate::config::ConfigHandle, Config)>>,
    }

    #[async_trait]
    impl Scraper for SavesDuringThePass {
        async fn find(
            &self,
            imdb_id: &str,
            kind: MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
            if let Some((handle, config)) = self.save.lock().unwrap().take() {
                handle.set(config);
            }
            self.inner.find(imdb_id, kind, season, episode).await
        }
    }

    /// Review focus 3: a pass keeps the configuration it started with to its end. The movie owned
    /// above the 1080p ceiling has a cached 1080p replacement, and corrective downgrades are off
    /// when the pass starts; a save that turns them on while the pass scrapes changes nothing in
    /// that pass. The next pass starts with the save, and corrects the copy.
    #[tokio::test]
    async fn an_upgrade_pass_keeps_one_configuration_from_start_to_end() {
        let h = harness_with_owned_movie_2160_and_1080_candidate().await;
        let scraper = Arc::new(SavesDuringThePass {
            inner: MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            },
            save: std::sync::Mutex::new(None),
        });
        let app = app_with(scraper.clone(), h.app.provider.clone(), h.app.store.clone());
        assert!(!app.config.get().allow_resolution_downgrade);
        let mut allowed = (*app.config.get()).clone();
        allowed.allow_resolution_downgrade = true;
        *scraper.save.lock().unwrap() = Some((app.config.clone(), allowed));
        let served = || async {
            app.store
                .get_selection(movie_slot(h.tmdb))
                .await
                .unwrap()
                .hash
        };

        run_upgrade_once(&app).await;
        assert!(
            app.config.get().allow_resolution_downgrade,
            "the save landed during the pass"
        );
        assert!(
            app.store
                .get_owned(h.owned_2160_hash.clone())
                .await
                .is_some(),
            "the pass kept the downgrades off it started with"
        );
        assert_eq!(served().await, h.owned_2160_hash);
        assert_eq!(scraper.inner.call_count(), 1);

        run_upgrade_once(&app).await;
        assert!(
            app.store
                .get_owned(h.owned_2160_hash.clone())
                .await
                .is_none(),
            "the next pass started with downgrades on"
        );
        assert_eq!(served().await, h.cand_1080_hash);
    }

    #[tokio::test]
    async fn movie_over_ceiling_downgrade_is_dry_run_by_default() {
        // Own a cached 2160p movie; ceiling = 1080; a cached 1080p candidate is scrape-available.
        // Flag OFF (default): no swap, no prune — the 2160p copy stays owned and its selection
        // unchanged.
        let h = harness_with_owned_movie_2160_and_1080_candidate().await;
        assert!(!h.app.config.get().allow_resolution_downgrade);
        let r = try_upgrade_movie(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.owned_hashes,
            &h.rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(matches!(r, Ok(()) | Err(UpgradeSkip::NoChange(_))));
        assert!(
            h.app
                .store
                .get_owned(h.owned_2160_hash.clone())
                .await
                .is_some(),
            "dry-run must not prune the over-ceiling copy"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(movie_slot(h.tmdb))
                .await
                .unwrap()
                .hash,
            h.owned_2160_hash
        );
    }

    #[tokio::test]
    async fn movie_over_ceiling_downgrade_swaps_when_flag_set() {
        let mut h = harness_with_owned_movie_2160_and_1080_candidate().await;
        h.set_allow_downgrade(true);
        let r = try_upgrade_movie(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.owned_hashes,
            &h.rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(r.is_ok());
        assert!(
            h.app
                .store
                .get_owned(h.owned_2160_hash.clone())
                .await
                .is_none(),
            "flag on: the over-ceiling copy is pruned"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(movie_slot(h.tmdb))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash
        );
    }

    /// A movie owned as an over-ceiling 2160p REMUX (known quality, so the baseline) and a 1080p copy
    /// with an untagged source (unknown), the ceiling at 1080p and corrective downgrade ON. The
    /// scraper offers only `cand`.
    async fn floor_fixture(
        cand: RawCandidate,
        file: &str,
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>, TitleCopy) {
        let store = mem_store().await;
        let rec = |q: QualitySummary| TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(q),
        };
        let a2160 = rec(QualitySummary {
            cached: true,
            source_tier: 8_000,
            resolution: 2160,
            score: 1_008_000,
            unverified: false,
        });
        store
            .put_owned("a2160".into(), a2160.clone())
            .await
            .unwrap();
        let b1080 = rec(QualitySummary {
            cached: true,
            source_tier: 0,
            resolution: 1080,
            score: 500_000,
            unverified: false,
        });
        store.put_owned("b1080".into(), b1080).await.unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listed = |id: &str, hash: &str| Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t2160", "a2160"), listed("t1080", "b1080")],
            add_magnet: Some(AddMagnetResponse {
                id: "tnew".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tnew".into(),
                hash: cand.info_hash.clone(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: file.into(),
                    bytes: 10_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/new".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/new".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![cand],
                ..Default::default()
            }),
            provider,
            store,
        );
        let mut cfg = (*app.config.get()).clone();
        cfg.allow_resolution_downgrade = true;
        app.config.set(cfg);
        (app, deleted, a2160)
    }

    #[tokio::test]
    async fn a_corrective_downgrade_never_goes_below_an_owned_within_ceiling_copy() {
        // Only a 720p release is cached: adopting it would replace the over-ceiling copy but also
        // prune the 1080p copy that already met the ceiling. Nothing happens instead.
        let cand = RawCandidate {
            name: "Torrentio\n720p".into(),
            description: "M.2020.720p.WEB-DL.x265\nRD+".into(),
            info_hash: "h720".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.720p.WEB-DL.mkv".into()),
        };
        let (app, deleted, rep) = floor_fixture(cand, "M.2020.720p.WEB-DL.mkv").await;
        let owned = vec!["a2160".to_string(), "b1080".to_string()];
        let r =
            try_upgrade_movie(&UpgradePass::new(&app), 27205, &owned, &rep, Duration::ZERO).await;
        assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
        assert!(deleted.lock().unwrap().is_empty(), "{:?}", deleted.lock());
        assert!(app.store.get_owned("h720".into()).await.is_none());
        for h in owned {
            assert!(app.store.get_owned(h).await.is_some());
        }
    }

    #[tokio::test]
    async fn a_corrective_downgrade_to_the_floor_replaces_both_copies() {
        // A known 1080p release is at the floor: it replaces the over-ceiling copy and the unknown
        // 1080p one.
        let cand = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "M.2020.1080p.BluRay.x265\nRD+".into(),
            info_hash: "hbr1080".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.1080p.BluRay.mkv".into()),
        };
        let (app, deleted, rep) = floor_fixture(cand, "M.2020.1080p.BluRay.mkv").await;
        let owned = vec!["a2160".to_string(), "b1080".to_string()];
        try_upgrade_movie(&UpgradePass::new(&app), 27205, &owned, &rep, Duration::ZERO)
            .await
            .unwrap();
        let mut d = deleted.lock().unwrap().clone();
        d.sort();
        assert_eq!(d, vec!["t1080".to_string(), "t2160".to_string()]);
        assert!(app.store.get_owned("hbr1080".into()).await.is_some());
        assert_eq!(
            app.store
                .get_selection(movie_slot(27205))
                .await
                .unwrap()
                .hash,
            "hbr1080"
        );
    }

    #[tokio::test]
    async fn movie_corrective_downgrade_never_adopts_a_wrong_language_release() {
        // The ceiling penalty on the over-ceiling owned copy dwarfs the wrong-language penalty, so the
        // as-ranked improvement test can't see it: a Russian-tagged (name + 🇷🇺) 1080p replacement
        // for an English-original 2160p copy must be dropped outright. Untagged audio tracks would
        // let it pass the probe. The same release tagged English is adopted (control).
        let rus = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "M.2020.1080p.BluRay.REMUX.x265.Rus\n🇷🇺\nRD+".into(),
            info_hash: "hrus".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.1080p.REMUX.Rus.mkv".into()),
        };
        let mut h = harness_with_owned_movie_2160_and(rus, "M.2020.1080p.REMUX.Rus.mkv").await;
        h.set_allow_downgrade(true);
        let r = try_upgrade_movie(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.owned_hashes,
            &h.rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
        assert!(h.app.store.get_owned("hrus".into()).await.is_none());
        assert_eq!(
            h.app
                .store
                .get_selection(movie_slot(h.tmdb))
                .await
                .unwrap()
                .hash,
            h.owned_2160_hash,
            "the English copy keeps its slot"
        );

        let eng = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "M.2020.1080p.BluRay.REMUX.x265.ENG\n🇬🇧\nRD+".into(),
            info_hash: "heng".into(),
            file_idx: Some(0),
            file_name: Some("M.2020.1080p.REMUX.ENG.mkv".into()),
        };
        let mut h = harness_with_owned_movie_2160_and(eng, "M.2020.1080p.REMUX.ENG.mkv").await;
        h.set_allow_downgrade(true);
        let r = try_upgrade_movie(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.owned_hashes,
            &h.rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(r.is_ok(), "control: {r:?}");
        assert_eq!(
            h.app
                .store
                .get_selection(movie_slot(h.tmdb))
                .await
                .unwrap()
                .hash,
            "heng"
        );
    }

    // ── in-tick candidate fall-through tests (movie path) ─────────────────────

    /// Rule 33: an upgrade never stages a release of several films. A candidate whose search result
    /// shows a set, or that an earlier file list showed to be one, is never added. One whose file
    /// list after the add holds several films is deleted again and remembered as a set. None of
    /// them is blacklisted, and the next candidate, a single film, is adopted in the same pass.
    #[tokio::test]
    async fn an_upgrade_never_stages_a_set_and_does_not_blacklist_it() {
        const TMDB: u64 = 550;
        let store = mem_store().await;
        let owned_hash = "own720".to_string();
        store
            .put_owned(
                owned_hash.clone(),
                TitleCopy {
                    request: movie_req_for(TMDB, "tt0137523"),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q720_web()),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(TMDB),
                SelectionEntry {
                    hash: owned_hash.clone(),
                    file_path: "old.720p.mkv".into(),
                },
            )
            .await
            .unwrap();

        // Four cached in-ceiling improvements over 720p, best first: two REMUX releases, a BluRay
        // one and a WEB one. The first names a file of another title than its torrent's.
        let shown = RawCandidate {
            name: "[RD+] Torrentio\n1080p".into(),
            description: "Film.Collection.1999-2009.1080p.BluRay.REMUX\nFight.Club.1999.1080p.BluRay.REMUX.mkv\n\u{1f464} 9 \u{1f4be} 30.00 GB \u{2699}\u{fe0f} X".into(),
            info_hash: "hshown".into(),
            file_idx: Some(3),
            file_name: Some("Fight.Club.1999.1080p.BluRay.REMUX.mkv".into()),
        };
        let known = RawCandidate {
            name: "Fight.Club.1999.1080p.BluRay.REMUX".into(),
            description: "REMUX\nRD+".into(),
            info_hash: "hknown".into(),
            file_idx: None,
            file_name: None,
        };
        let found = RawCandidate {
            name: "Fight.Club.1999.1080p.BluRay".into(),
            description: "BluRay\nRD+".into(),
            info_hash: "hfound".into(),
            file_idx: None,
            file_name: None,
        };
        let good = RawCandidate {
            name: "Fight.Club.1999.1080p.WEB".into(),
            description: "WEB\nRD+".into(),
            info_hash: "hgood".into(),
            file_idx: None,
            file_name: None,
        };
        assert!(release::search_result_shows_a_set(&shown));
        let scraper = Arc::new(MockScraper {
            candidates: vec![shown, known, found, good],
            ..Default::default()
        });

        let mut by_id = std::collections::HashMap::new();
        // "hfound" → two feature-sized videos: a set, found only after the add.
        by_id.insert(
            "hfound".to_string(),
            TorrentInfo {
                id: "hfound".into(),
                hash: "hfound".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "Fight.Club.1080p.mkv".into(),
                        bytes: 8_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "Other.Movie.1080p.mkv".into(),
                        bytes: 8_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/p0".into(), "https://cdn/p1".into()],
                ..Default::default()
            },
        );
        // "hgood" → single feature video ⇒ adopted.
        by_id.insert(
            "hgood".to_string(),
            TorrentInfo {
                id: "hgood".into(),
                hash: "hgood".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Fight.Club.1999.1080p.WEB.mkv".into(),
                    bytes: 6_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/g0".into()],
                ..Default::default()
            },
        );

        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "own720".into(),
                hash: owned_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            torrent_info_by_id: by_id,
            resolved_url: Some("https://cdn/g0".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        // An earlier file list showed this one to hold several films.
        app.engine.note_set("hknown");
        // app_with wires a passing prober (`VerifyResult::Pass`), so staging the good candidate
        // verifies.

        run_upgrade_once(&app).await;

        assert_eq!(
            *added.lock().unwrap(),
            vec!["hfound".to_string(), "hgood".to_string()],
            "a set the search result or an earlier file list showed is never added"
        );
        assert!(
            deleted.lock().unwrap().contains(&"hfound".to_string()),
            "the set found after the add is deleted again"
        );
        assert!(app.engine.is_known_set("hfound"), "and remembered as a set");
        for hash in ["hshown", "hknown", "hfound"] {
            assert!(
                !app.store
                    .is_blacklisted(MediaKind::Movie, TMDB, hash.into())
                    .await,
                "{hash} is not blacklisted"
            );
        }
        assert_eq!(
            app.store
                .get_selection(movie_slot(TMDB))
                .await
                .unwrap()
                .hash,
            "hgood",
            "selection repointed to the single-film candidate"
        );
        assert!(
            app.store.get_owned("own720".into()).await.is_none(),
            "old 720p copy pruned"
        );
    }

    /// Owns a 720p movie and wires a two-candidate scrape (top-scored `hpack` = 1080p REMUX, second
    /// `hgood` = 1080p WEB) with per-candidate `torrent_info_by_id`. Callers pass the resolved files
    /// for each and whether the top's info errors (transient).
    async fn movie_two_candidate_app(
        top_files: Vec<TorrentFile>,
        second_files: Vec<TorrentFile>,
        fail_top_info: bool,
    ) -> (AppState, String) {
        const TMDB: u64 = 550;
        let store = mem_store().await;
        let owned_hash = "own720".to_string();
        store
            .put_owned(
                owned_hash.clone(),
                TitleCopy {
                    request: movie_req_for(TMDB, "tt0137523"),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q720_web()),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(TMDB),
                SelectionEntry {
                    hash: owned_hash.clone(),
                    file_path: "old.720p.mkv".into(),
                },
            )
            .await
            .unwrap();

        let pack = RawCandidate {
            name: "Fight.Club.1999.1080p.BluRay.REMUX".into(),
            description: "REMUX\nRD+".into(),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        };
        let good = RawCandidate {
            name: "Fight.Club.1999.1080p.WEB".into(),
            description: "WEB\nRD+".into(),
            info_hash: "hgood".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![pack, good],
            ..Default::default()
        });

        let mut by_id = std::collections::HashMap::new();
        by_id.insert(
            "hpack".to_string(),
            TorrentInfo {
                id: "hpack".into(),
                hash: "hpack".into(),
                status: "downloaded".into(),
                files: top_files,
                links: vec!["https://cdn/p".into()],
                ..Default::default()
            },
        );
        by_id.insert(
            "hgood".to_string(),
            TorrentInfo {
                id: "hgood".into(),
                hash: "hgood".into(),
                status: "downloaded".into(),
                files: second_files,
                links: vec!["https://cdn/g".into()],
                ..Default::default()
            },
        );
        let mut fail_info_ids = std::collections::HashSet::new();
        if fail_top_info {
            fail_info_ids.insert("hpack".to_string());
        }

        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "own720".into(),
                hash: owned_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            torrent_info_by_id: by_id,
            fail_info_ids,
            resolved_url: Some("https://cdn/g".into()),
            deleted: Arc::new(std::sync::Mutex::new(Vec::new())),
            ..Default::default()
        });
        (app_with(scraper, provider, store), owned_hash)
    }

    fn feature(name: &str) -> TorrentFile {
        TorrentFile {
            id: 0,
            path: name.into(),
            bytes: 8_000_000_000,
            selected: 1,
        }
    }

    #[tokio::test]
    async fn movie_upgrade_exhausts_bad_candidates_and_keeps_current() {
        // BOTH candidates resolve to sets (several feature-sized videos) → both deleted again,
        // NoChange, nothing swapped.
        let (app, owned) = movie_two_candidate_app(
            vec![feature("A.1080p.mkv"), feature("B.1080p.mkv")],
            vec![feature("C.1080p.mkv"), feature("D.1080p.mkv")],
            false,
        )
        .await;
        let rec = app.store.get_owned(owned.clone()).await.unwrap();
        let r = try_upgrade_movie(
            &UpgradePass::new(&app),
            550,
            std::slice::from_ref(&owned),
            &rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            matches!(r, Err(UpgradeSkip::NoChange(_))),
            "all bad → NoChange: {r:?}"
        );
        assert_eq!(
            app.store.get_selection(movie_slot(550)).await.unwrap().hash,
            owned,
            "selection unchanged"
        );
        assert!(
            app.store.get_owned(owned.clone()).await.is_some(),
            "old copy kept"
        );
    }

    #[tokio::test]
    async fn movie_upgrade_transient_on_top_candidate_stops_without_trying_rest() {
        // Top candidate's get_torrent_info errors (transient) → stage_and_verify returns Deferred →
        // the loop STOPS (returns Deferred) and never stages the good second candidate.
        let (app, owned) = movie_two_candidate_app(
            vec![feature("Fight.Club.1080p.mkv")], // (unused: hpack info errors before file inspection)
            vec![feature("Fight.Club.1999.1080p.WEB.mkv")],
            true, // hpack info errors
        )
        .await;
        let rec = app.store.get_owned(owned.clone()).await.unwrap();
        let r = try_upgrade_movie(
            &UpgradePass::new(&app),
            550,
            std::slice::from_ref(&owned),
            &rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            matches!(r, Err(UpgradeSkip::Deferred(_))),
            "transient on top → Deferred: {r:?}"
        );
        assert_eq!(
            app.store.get_selection(movie_slot(550)).await.unwrap().hash,
            owned,
            "nothing adopted — the good candidate was never staged"
        );
    }

    #[tokio::test]
    async fn movie_over_ceiling_downgrade_dry_run_breaks_and_makes_no_change() {
        // Own a 2160p movie; ceiling 1080 (default prefs); ALLOW_RESOLUTION_DOWNGRADE off. Two
        // in-ceiling 1080p candidates → rank_changes rates both as Downgrade; the loop breaks on the
        // first (gated), logging one preview, and makes NO change / stages nothing.
        const TMDB: u64 = 603;
        let store = mem_store().await;
        let owned = "own2160".to_string();
        store
            .put_owned(
                owned.clone(),
                TitleCopy {
                    request: movie_req_for(TMDB, "tt0133093"),
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(q2160_remux()),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                movie_slot(TMDB),
                SelectionEntry {
                    hash: owned.clone(),
                    file_path: "old.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();
        let c1 = RawCandidate {
            name: "The.Matrix.1999.1080p.REMUX".into(),
            description: "REMUX\nRD+".into(),
            info_hash: "hc1".into(),
            file_idx: None,
            file_name: None,
        };
        let c2 = RawCandidate {
            name: "The.Matrix.1999.1080p.WEB".into(),
            description: "WEB\nRD+".into(),
            info_hash: "hc2".into(),
            file_idx: None,
            file_name: None,
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "own2160".into(),
                hash: owned.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            deleted: deleted.clone(),
            ..Default::default() // no torrent_info_by_id → staging never reached
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![c1, c2],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        assert!(
            !app.config.get().allow_resolution_downgrade,
            "flag must be off for this test"
        );
        let rec = app.store.get_owned(owned.clone()).await.unwrap();
        let r = try_upgrade_movie(
            &UpgradePass::new(&app),
            TMDB,
            std::slice::from_ref(&owned),
            &rec,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            matches!(r, Err(UpgradeSkip::NoChange(_))),
            "gated downgrade → NoChange: {r:?}"
        );
        assert_eq!(
            app.store
                .get_selection(movie_slot(TMDB))
                .await
                .unwrap()
                .hash,
            owned,
            "unchanged"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing staged (broke before staging)"
        );
    }

    // ── pure consolidation-decision tests ─────────────────────────────────────

    #[test]
    fn full_cached_season_pack_no_regression_consolidates() {
        // Owned scattered: E01 (WEB 1080p), E02 (WEB 1080p). Pack: cached BluRay 1080p covering E01-E03.
        let input = ConsolidationInput {
            aired_episodes: vec![1, 2, 3],
            owned_episode_quality: vec![(1, q1080_web_scored(1)), (2, q1080_web_scored(1))],
            pack_cached: true,
            pack_episodes: vec![1, 2, 3],
            pack_quality: crate::release::QualitySummary {
                cached: true,
                source_tier: 6_000,
                resolution: 1080,
                score: 5,
                unverified: false,
            },
        };
        assert!(
            consolidation_target(&input),
            "cached full-season pack, no regression → consolidate"
        );
    }

    #[test]
    fn partial_season_pack_is_rejected() {
        let input = ConsolidationInput {
            aired_episodes: vec![1, 2, 3],
            owned_episode_quality: vec![(1, q1080_web()), (2, q1080_web())],
            pack_cached: true,
            pack_episodes: vec![1, 2], // missing E03
            pack_quality: q1080_bluray(),
        };
        assert!(
            !consolidation_target(&input),
            "partial-season pack must not consolidate"
        );
    }

    #[test]
    fn quality_regression_pack_is_rejected() {
        let input = ConsolidationInput {
            aired_episodes: vec![1, 2, 3],
            owned_episode_quality: vec![(1, q2160_remux()), (2, q1080_web())], // E01 is 2160 REMUX
            pack_cached: true,
            pack_episodes: vec![1, 2, 3],
            pack_quality: q1080_bluray(), // worse than E01 → regression
        };
        assert!(
            !consolidation_target(&input),
            "a pack worse than any owned episode must not consolidate"
        );
    }

    #[test]
    fn uncached_pack_is_rejected() {
        let input = ConsolidationInput {
            aired_episodes: vec![1, 2, 3],
            owned_episode_quality: vec![(1, q1080_web())],
            pack_cached: false,
            pack_episodes: vec![1, 2, 3],
            pack_quality: q1080_bluray(),
        };
        assert!(!consolidation_target(&input));
    }

    #[test]
    fn empty_aired_set_is_rejected() {
        let input = ConsolidationInput {
            aired_episodes: vec![],
            owned_episode_quality: vec![],
            pack_cached: true,
            pack_episodes: vec![1, 2, 3],
            pack_quality: q1080_bluray(),
        };
        assert!(
            !consolidation_target(&input),
            "empty aired set must not consolidate"
        );
    }

    /// A provider call log (`add_magnet` infohashes / `delete_torrent` ids).
    type CallLog = Arc<std::sync::Mutex<Vec<String>>>;

    /// A movie app whose account lists the owned "hold" copy (`told`) and whose staging add resolves
    /// to the cached REMUX candidate (`hnew`/`tnew`). Returns the app plus the add / delete logs.
    fn unknown_movie_app(
        store: &Store,
        candidates: Vec<RawCandidate>,
    ) -> (AppState, CallLog, CallLog) {
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates,
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        (app, added, deleted)
    }

    /// An owned movie copy whose quality is UNKNOWN — no recorded quality (a mirror copy whose file
    /// name was never seen), or an untagged axis (even with a higher score than the candidate) — is
    /// the lowest quality: a known cached candidate that passes the probe replaces it, and the next
    /// visit changes nothing (convergence).
    #[tokio::test]
    async fn movie_with_unknown_quality_is_upgraded_and_converges() {
        for current in [
            None,
            Some(QualitySummary {
                cached: true,
                source_tier: 0, // untagged source
                resolution: 1080,
                score: 9_999_999,
                unverified: false,
            }),
        ] {
            let store = mem_store().await;
            store
                .put_owned(
                    "hold".into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::AddedDirectly, // pre-existing mirror copy
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: current.clone(),
                    },
                )
                .await
                .unwrap();
            store
                .put_selection(
                    movie_slot(27205),
                    SelectionEntry {
                        hash: "hold".into(),
                        file_path: "old.mkv".into(),
                    },
                )
                .await
                .unwrap();
            cache_one_feature(&store, "told", "hold").await;
            let (mut app, added, deleted) =
                unknown_movie_app(&store, vec![remux_candidate(), web_1080_candidate()]);

            run_upgrade_once(&app).await;

            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hnew",
                "{current:?}: swapped to the known REMUX"
            );
            let adopted = store.get_owned("hnew".into()).await.expect("adopted");
            let q = adopted.quality.expect("a known quality is recorded");
            assert!(!release::is_unknown_quality(&q, 1080));
            assert!(
                store.get_owned("hold".into()).await.is_none(),
                "unknown copy pruned"
            );
            assert!(deleted.lock().unwrap().contains(&"told".to_string()));
            assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);

            // Second visit: the adopted copy is known; the WEB release is no improvement on it and the
            // REMUX is owned → nothing is staged, nothing changes. The account now lists the adopted
            // copy (and not the pruned one).
            app.provider = Arc::new(MockProvider {
                torrents: listing_of(&["hnew"]),
                added: added.clone(),
                deleted: deleted.clone(),
                ..Default::default()
            });
            run_upgrade_once(&app).await;
            assert_eq!(
                *added.lock().unwrap(),
                vec!["hnew".to_string()],
                "{current:?}: converged — nothing staged on the second visit"
            );
            assert_eq!(
                store.get_selection(movie_slot(27205)).await.unwrap().hash,
                "hnew"
            );
            assert!(store.get_owned("hnew".into()).await.is_some());
        }
    }

    /// The hard constraint: a copy whose FILE NAME shows a resolution above `MAX_RESOLUTION` is never
    /// treated as unknown-lowest, even when its record carries no quality (account-mirror records
    /// above the ceiling used to be stored `quality: None`). The upgrade tick re-derives the quality
    /// from the persisted identification first, so the copy stays under the corrective-downgrade
    /// rules: kept with `ALLOW_RESOLUTION_DOWNGRADE` off, corrected with it on.
    #[tokio::test]
    async fn over_ceiling_movie_without_quality_stays_under_corrective_downgrade_rules() {
        for allow_downgrade in [false, true] {
            let store = mem_store().await;
            store
                .put_owned(
                    "hold".into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::AddedDirectly,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: None,
                    },
                )
                .await
                .unwrap();
            store
                .put_matches(vec![(
                    "told".into(),
                    TorrentInfo {
                        id: "told".into(),
                        hash: "HOLD".into(),
                        status: "downloaded".into(),
                        files: vec![TorrentFile {
                            id: 0,
                            path: "M (2020)/M.2020.2160p.UHD.BluRay.REMUX.mkv".into(),
                            bytes: 60_000_000_000,
                            selected: 1,
                        }],
                        ..Default::default()
                    },
                    movie_meta(),
                )])
                .await
                .unwrap();
            let (app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
            let mut cfg = (*app.config.get()).clone();
            cfg.allow_resolution_downgrade = allow_downgrade;
            app.config.set(cfg);

            run_upgrade_once(&app).await;

            if allow_downgrade {
                assert!(
                    store.get_owned("hnew".into()).await.is_some(),
                    "flag on: corrected to the within-ceiling REMUX"
                );
                assert!(store.get_owned("hold".into()).await.is_none());
            } else {
                assert!(added.lock().unwrap().is_empty(), "flag off: nothing staged");
                assert!(
                    deleted.lock().unwrap().is_empty(),
                    "flag off: nothing deleted"
                );
                let q = store
                    .get_owned("hold".into())
                    .await
                    .expect("the over-ceiling copy is kept")
                    .quality
                    .expect("its quality was re-derived from the file name");
                assert_eq!(q.resolution, 2160);
                assert!(!release::is_unknown_quality(&q, 1080));
            }
        }
    }

    /// The same hard constraint for a copy whose files are read and whose file has no quality: the
    /// tick reads the file's own quality first.
    #[tokio::test]
    async fn a_read_over_ceiling_movie_without_quality_stays_under_corrective_downgrade_rules() {
        let path = "M (2020)/M.2020.2160p.UHD.BluRay.REMUX.mkv";
        for allow_downgrade in [false, true] {
            let store = mem_store().await;
            let hold = TitleCopy {
                request: movie_req(),
                origin: Origin::AddedDirectly,
                added_at: 1,
                status: OwnedStatus::Verified,
                provides: vec![],
                quality: None,
            };
            store
                .put_torrent("hold".into(), with_film_file_read(&hold, path))
                .await
                .unwrap();
            store
                .put_matches(vec![(
                    "told".into(),
                    TorrentInfo {
                        id: "told".into(),
                        hash: "HOLD".into(),
                        status: "downloaded".into(),
                        files: vec![TorrentFile {
                            id: 0,
                            path: path.into(),
                            bytes: 60_000_000_000,
                            selected: 1,
                        }],
                        ..Default::default()
                    },
                    movie_meta(),
                )])
                .await
                .unwrap();
            let (app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
            let mut cfg = (*app.config.get()).clone();
            cfg.allow_resolution_downgrade = allow_downgrade;
            app.config.set(cfg);

            run_upgrade_once(&app).await;

            if allow_downgrade {
                assert!(
                    store.get_owned("hnew".into()).await.is_some(),
                    "flag on: corrected to the within-ceiling REMUX"
                );
                assert!(store.get_owned("hold".into()).await.is_none());
            } else {
                assert!(added.lock().unwrap().is_empty(), "flag off: nothing staged");
                assert!(
                    deleted.lock().unwrap().is_empty(),
                    "flag off: nothing deleted"
                );
                let q = store
                    .get_owned("hold".into())
                    .await
                    .expect("the over-ceiling copy is kept")
                    .quality
                    .expect("its quality was read from the file name");
                assert_eq!(q.resolution, 2160);
                assert!(!release::is_unknown_quality(&q, 1080));
            }
        }
    }

    #[test]
    fn season_owned_quality_includes_packs_and_ranks_unknown_lowest() {
        let rec = |provides: Vec<(u32, u32)>, quality: Option<QualitySummary>| TitleCopy {
            request: movie_req(),
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides,
            quality,
        };
        // An 8-episode REMUX pack (E1..E8) plus scattered WEB singletons E9, E10.
        let owned = vec![
            (
                "hp".to_string(),
                rec((1..=8).map(|e| (1u32, e)).collect(), Some(q2160_remux())),
            ),
            ("h9".to_string(), rec(vec![(1, 9)], Some(q1080_web()))),
            ("h10".to_string(), rec(vec![(1, 10)], Some(q1080_web()))),
        ];
        // No record at hand: each copy's own quality stands for its episodes.
        let no_records = std::collections::HashMap::new();
        let q = season_owned_quality(&owned, &no_records, SHOW_TMDB, 1);
        assert_eq!(
            q.len(),
            10,
            "every in-season episode (multi-episode pack + singletons) is represented"
        );
        assert!(
            q.iter()
                .any(|(e, sq)| *e == 1 && sq.source_tier == q2160_remux().source_tier),
            "the multi-episode REMUX pack's episodes must be included, not just singletons"
        );

        // A candidate WEB full-season pack would downgrade E1..E8 (REMUX) → must be rejected.
        let input = ConsolidationInput {
            aired_episodes: (1..=10).collect(),
            owned_episode_quality: q,
            pack_cached: true,
            pack_episodes: (1..=10).collect(),
            pack_quality: q1080_web(),
        };
        assert!(
            !consolidation_target(&input),
            "a WEB pack must not supersede a held higher-quality REMUX pack"
        );

        // A contributor with no recorded quality is UNKNOWN on both axes — the lowest — so it never
        // makes a known pack a regression…
        let mut owned2 = owned;
        owned2.retain(|(h, _)| h != "hp");
        owned2.push(("hx".to_string(), rec(vec![(1, 11)], None)));
        let q2 = season_owned_quality(&owned2, &no_records, SHOW_TMDB, 1);
        assert_eq!(
            q2.len(),
            3,
            "the unknown contributor is represented, not a skip"
        );
        let pack = |q: QualitySummary| ConsolidationInput {
            aired_episodes: vec![9, 10, 11],
            owned_episode_quality: q2.clone(),
            pack_cached: true,
            pack_episodes: vec![9, 10, 11],
            pack_quality: q,
        };
        assert!(
            consolidation_target(&pack(q1080_web())),
            "a known pack replaces it"
        );
        // …while an untagged pack axis is the lowest too: a pack with unknown resolution is a
        // regression against a known 1080p episode.
        let mut untagged_res = q1080_bluray();
        untagged_res.resolution = 0;
        assert!(!consolidation_target(&pack(untagged_res)));
    }

    /// Phase (a2)'s per-axis filter treats an unknown pack axis as the lowest: ANY known candidate
    /// passes it, while a known pack axis is still compared.
    #[test]
    fn pack_split_filter_accepts_any_known_candidate_over_an_unknown_pack_axis() {
        let cand = |desc: &str| {
            release::parse(&RawCandidate {
                name: "Torrentio".into(),
                description: format!("{desc}\nRD+"),
                info_hash: "h".into(),
                file_idx: Some(0),
                file_name: Some(format!("{desc}.mkv")),
            })
        };
        let hdtv_720 = cand("S.S01E01.720p.HDTV.x264");
        assert!(pack_split_no_regression(
            &hdtv_720,
            &QualitySummary::unknown()
        ));
        let mut untagged_res_bluray = q1080_bluray();
        untagged_res_bluray.resolution = 0;
        assert!(
            pack_split_no_regression(&cand("S.S01E01.720p.BluRay.x264"), &untagged_res_bluray),
            "the unknown resolution axis accepts any known resolution"
        );
        assert!(
            !pack_split_no_regression(&hdtv_720, &untagged_res_bluray),
            "the known tier axis is still compared"
        );
    }

    #[test]
    fn rank_cached_pack_candidates_orders_by_score_and_drops_uncached_and_owned() {
        use crate::config::AcquisitionConfig;
        let prefs = AcquisitionConfig::default().prefs;
        let uncached = RawCandidate {
            name: "Torrentio".into(),
            description: "Show.S01.1080p.BluRay.x265".into(), // no RD+/⚡ → uncached → dropped
            info_hash: "hunc".into(),
            file_idx: None,
            file_name: None,
        };
        let owned_pack = RawCandidate {
            name: "Torrentio".into(),
            description: "Show.S01.1080p.WEB-DL.x265\nRD+".into(),
            info_hash: "howned".into(), // already owned → dropped
            file_idx: None,
            file_name: None,
        };
        // remux_candidate (REMUX, hnew) outscores web_1080_candidate (WEB, hweb); both cached.
        let raws = vec![
            web_1080_candidate(),
            remux_candidate(),
            uncached,
            owned_pack,
        ];
        let ranked = rank_cached_pack_candidates(&raws, &prefs, &["howned".into()]);
        let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.clone()).collect();
        assert_eq!(
            hashes,
            vec!["hnew", "hweb"],
            "best-score (REMUX) first, WEB second; uncached + already-owned excluded"
        );
    }

    /// The pack rankers order as acquisition does (`release::rank_key`): at one resolution a pack
    /// with a source tag goes before an untagged one, whatever the untagged one's HEVC bonus. An
    /// untagged pack is recorded with an unknown source, which phase (a2) then splits into singles.
    #[test]
    fn rank_cached_pack_candidates_puts_a_tagged_pack_before_an_untagged_one() {
        use crate::config::AcquisitionConfig;
        let prefs = AcquisitionConfig::default().prefs;
        let pack = |description: &str, hash: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: description.into(),
            info_hash: hash.into(),
            file_idx: None,
            file_name: None,
        };
        let untagged = pack("Show.S01.1080p.HEVC.x265-GRP\nRD+", "huntagged");
        let web = pack("Show.S01.1080p.WEB.h264-GRP\nRD+", "hweb");
        let raw = |c: &RawCandidate| release::score(&release::parse(c), &prefs).unwrap();
        assert!(
            raw(&untagged) > raw(&web),
            "the untagged HEVC pack out-scores the WEB one on the raw score"
        );
        let ranked = rank_cached_pack_candidates(&[untagged, web], &prefs, &[]);
        let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        assert_eq!(hashes, vec!["hweb", "huntagged"]);
    }

    #[test]
    fn rank_cached_pack_candidates_dedups_repeated_info_hash() {
        use crate::config::AcquisitionConfig;
        let prefs = AcquisitionConfig::default().prefs;
        // The same infohash returned twice (Torrentio does this under differing source/title
        // strings) must appear ONCE in the ranked output — otherwise a failed+blacklisted first
        // entry would be re-added/re-probed/re-blacklisted from its duplicate.
        let dup = |desc: &str| RawCandidate {
            name: "Torrentio".into(),
            description: desc.into(),
            info_hash: "hdup".into(),
            file_idx: None,
            file_name: None,
        };
        let raws = vec![
            dup("Show.S01.1080p.WEB-DL.x265\nRD+"),
            dup("Show.S01.1080p.WEB.x265\n\u{26a1}"),
        ];
        let ranked = rank_cached_pack_candidates(&raws, &prefs, &[]);
        assert_eq!(
            ranked.len(),
            1,
            "a repeated infohash must be deduped to a single ranked entry"
        );
        assert_eq!(ranked[0].info_hash, "hdup");
    }

    /// A cached REMUX 1080p candidate with the given hash and (optional) addon-reported file name.
    fn remux_named(hash: &str, file_name: Option<&str>) -> RawCandidate {
        RawCandidate {
            info_hash: hash.into(),
            file_name: file_name.map(String::from),
            ..remux_candidate()
        }
    }

    /// A corrective downgrade of an over-ceiling copy accepts a within-ceiling release whose source
    /// is untagged, and the plain score ranks an untagged HEVC encode above a tagged WEB one (its
    /// HEVC bonus outweighs the WEB tier). Adopted, it would be recorded at an unknown source tier
    /// and replaced by the WEB release on the next pass (downloaded twice). So `rank_changes` orders
    /// as acquisition does (`release::rank_key`): a tagged source first at the same resolution.
    #[tokio::test]
    async fn rank_changes_puts_a_tagged_source_first_for_a_corrective_downgrade() {
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            mem_store().await,
        );
        let raw = |hash: &str, name: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("{name}\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("{name}.mkv")),
        };
        let raws = vec![
            raw("huntagged", "M.2020.1080p.HEVC.x265-GRP"),
            raw("hweb", "M.2020.1080p.WEB.h264-GRP"),
        ];
        let prefs = &app.config.get().acquisition.prefs;
        assert!(
            release::score(&release::parse(&raws[0]), prefs)
                > release::score(&release::parse(&raws[1]), prefs),
            "the plain score prefers the untagged encode"
        );
        let ranked = rank_changes(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &raws,
            &q2160_remux(),
            &[],
            &movie_req(),
        )
        .await
        .unwrap();
        let got: Vec<_> = ranked
            .iter()
            .map(|(r, imp)| (r.info_hash.as_str(), *imp))
            .collect();
        assert_eq!(
            got,
            vec![
                ("hweb", release::Improvement::Downgrade),
                ("huntagged", release::Improvement::Downgrade),
            ]
        );
        let acquisition: Vec<_> = release::rank(raws.iter().map(release::parse).collect(), prefs)
            .into_iter()
            .map(|r| r.info_hash)
            .collect();
        assert_eq!(
            acquisition,
            vec!["hweb", "huntagged"],
            "acquisition's order"
        );
    }

    #[tokio::test]
    async fn rank_changes_skips_known_unverifiable_containers() {
        // The upgrade pass only adopts a release whose tracks PASS the probe, and the probe can never
        // read an `.avi` — so a candidate whose addon-reported file name is a non-MKV/MP4 container
        // is dropped up front (no wasted add + cached-poll + probe). A candidate with NO file name
        // is kept: its container is unknown until staged, and the probe decides.
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            mem_store().await,
        );
        let baseline = q1080_web_scored(10);
        let raws = vec![
            remux_named("havi", Some("M.2020.1080p.REMUX.avi")),
            remux_named("hnone", None),
            remux_named("hmkv", Some("M.2020.1080p.REMUX.mkv")),
            remux_named("hmp4", Some("M.2020.1080p.REMUX.mp4")),
        ];
        let ranked = rank_changes(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &raws,
            &baseline,
            &[],
            &movie_req(),
        )
        .await
        .unwrap();
        let hashes: Vec<_> = ranked.iter().map(|(r, _)| r.info_hash.as_str()).collect();
        assert!(
            !hashes.contains(&"havi"),
            "a known-unverifiable (.avi) candidate must be skipped: {hashes:?}"
        );
        for kept in ["hnone", "hmkv", "hmp4"] {
            assert!(hashes.contains(&kept), "{kept} must be ranked: {hashes:?}");
        }
    }

    /// For an UNKNOWN-quality owned copy every known cached candidate is an improvement whatever its
    /// score, so the language-aware improvement test can't drop a release acquisition would
    /// penalise for the wrong audio language. It is dropped explicitly: a release tagged only with
    /// other languages (`Rus` + 🇷🇺 on an English-original title) never replaces the user's copy of
    /// unknown quality — untagged audio tracks would let it pass the probe. Correctly-tagged and
    /// untagged releases still qualify.
    #[tokio::test]
    async fn rank_changes_drops_wrong_language_candidates_for_an_unknown_current() {
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            mem_store().await,
        );
        let cand = |hash: &str, tag: &str, flag: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("M.2020.1080p.BluRay.x264.{tag}\n👤 50 💾 8 GB\n{flag}\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("M.2020.1080p.BluRay.x264.{tag}.mkv")),
        };
        let raws = vec![
            cand("hrus", "Rus", "🇷🇺"),
            cand("heng", "ENG", "🇬🇧"),
            cand("hplain", "GRP", ""),
        ];
        for baseline in [
            QualitySummary::unknown(),
            QualitySummary {
                cached: true,
                source_tier: 0,
                resolution: 1080,
                score: 9_999_999,
                unverified: false,
            },
        ] {
            let ranked = rank_changes(
                &UpgradePass::new(&app),
                MediaKind::Movie,
                27205,
                &raws,
                &baseline,
                &[],
                &movie_req(),
            )
            .await
            .unwrap();
            let mut hashes: Vec<_> = ranked.iter().map(|(r, _)| r.info_hash.as_str()).collect();
            hashes.sort_unstable();
            assert_eq!(
                hashes,
                vec!["heng", "hplain"],
                "{baseline:?}: the wrong-language release is not a candidate"
            );
        }
    }

    #[test]
    fn rank_cached_pack_candidates_skips_known_unverifiable_containers() {
        // Same rule for consolidation / pack-correction ranking: a pack whose reported file is a
        // non-MKV/MP4 container can never pass the staging probe, so it isn't staged.
        let prefs = AcquisitionConfig::default().prefs;
        let raws = vec![
            remux_named("havi", Some("S.S01E01.1080p.REMUX.avi")),
            remux_named("hnone", None),
            remux_named("hmkv", Some("S.S01E01.1080p.REMUX.mkv")),
        ];
        let ranked = rank_cached_pack_candidates(&raws, &prefs, &[]);
        let hashes: Vec<_> = ranked.iter().map(|r| r.info_hash.as_str()).collect();
        assert!(!hashes.contains(&"havi"), "{hashes:?}");
        assert!(
            hashes.contains(&"hnone") && hashes.contains(&"hmkv"),
            "{hashes:?}"
        );
    }

    #[test]
    fn season_has_scatter_requires_two_in_season_records() {
        let rec = |provides: Vec<(u32, u32)>| TitleCopy {
            request: movie_req(),
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides,
            quality: Some(q1080_web()),
        };
        // A single in-season record → no scatter to merge (consolidating it is a lateral A→B→A churn).
        let one = vec![("h1".to_string(), rec(vec![(1, 1)]))];
        assert!(
            !season_has_scatter(&one, 1),
            "one in-season record is not scatter — must not consolidate (avoids daily flip-flop)"
        );
        // Two scattered singletons of the same season → genuine scatter, consolidate.
        let two = vec![
            ("h1".to_string(), rec(vec![(1, 1)])),
            ("h2".to_string(), rec(vec![(1, 2)])),
        ];
        assert!(
            season_has_scatter(&two, 1),
            "two in-season records are scatter"
        );
        // Records of a DIFFERENT season don't count toward this season's scatter.
        let other = vec![
            ("h1".to_string(), rec(vec![(1, 1)])),
            ("h2".to_string(), rec(vec![(2, 1)])),
        ];
        assert!(
            !season_has_scatter(&other, 1),
            "a different season's record must not count toward this season's scatter"
        );
    }

    // ── show-consolidation orchestration tests ─────────────────────────────────
    //
    // These exercise `try_consolidate_show`'s destructive multi-step body (stage cached full-season
    // pack → record owned with full-season `provides` → repoint episode `selection` slots → prune the
    // superseded scattered episode torrents) and its recovery branches. They call the extracted
    // `consolidate_show_seasons` directly with an aired-episode set, so they stay fully
    // deterministic and offline. The `try_consolidate_show` / `try_upgrade_show` wrappers take the
    // aired lookup injected (`canned_aired`), and are driven offline the same way.

    const SHOW_TMDB: u64 = 1399;

    fn show_meta() -> MediaMetadata {
        MediaMetadata {
            title: "S".into(),
            year: Some("2019".into()),
            media_type: MediaType::Show,
            external_id: Some("tmdb:1399".into()),
        }
    }
    /// An owned per-episode record (a single `(season, episode)` in `provides`), Series kind.
    fn ep_record(season: u32, episode: u32, q: QualitySummary) -> TitleCopy {
        TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt9".into(),
                tmdb_id: SHOW_TMDB,
                kind: MediaKind::Series,
                season: Some(season),
                episode: Some(episode),
                original_language: Some("eng".into()),
                spoken_languages: Some(vec![]),
                metadata: show_meta(),
            },
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(season, episode)],
            quality: Some(q),
        }
    }
    /// A cached BluRay 1080p full-season pack candidate — no regression over the WEB 1080p singletons.
    fn season_pack_candidate() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        }
    }
    /// The provider's view of the staged pack: two SELECTED season-1 episode videos.
    fn pack_info() -> TorrentInfo {
        TorrentInfo {
            id: "tpack".into(),
            hash: "hpack".into(),
            status: "downloaded".into(),
            files: vec![
                TorrentFile {
                    id: 0,
                    path: "S.S01E01.1080p.BluRay.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                },
                TorrentFile {
                    id: 1,
                    path: "S.S01E02.1080p.BluRay.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                },
            ],
            links: vec!["https://cdn/p1".into(), "https://cdn/p2".into()],
            ..Default::default()
        }
    }
    /// The torrents the provider lists: the two scattered episodes. A candidate pack is NOT listed —
    /// it isn't in the account before staging, and upgrade staging never stages a hash that already
    /// is (`add_staging_candidate`).
    fn show_listing() -> Vec<Torrent> {
        vec![
            Torrent {
                id: "te1".into(),
                hash: "e1".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
            Torrent {
                id: "te2".into(),
                hash: "e2".into(),
                status: "downloaded".into(),
                ..Default::default()
            },
        ]
    }
    /// Seed two scattered WEB 1080p singletons (S01E01=e1, S01E02=e2) + their selection slots.
    async fn seed_two_scattered_episodes(store: &Store) {
        store
            .put_owned("e1".into(), ep_record(1, 1, q1080_web()))
            .await
            .unwrap();
        store
            .put_owned("e2".into(), ep_record(1, 2, q1080_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: "e1".into(),
                    file_path: "e1.mkv".into(),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 2),
                SelectionEntry {
                    hash: "e2".into(),
                    file_path: "e2.mkv".into(),
                },
            )
            .await
            .unwrap();
    }
    fn owned_two() -> Vec<(String, TitleCopy)> {
        vec![
            ("e1".to_string(), ep_record(1, 1, q1080_web())),
            ("e2".to_string(), ep_record(1, 2, q1080_web())),
        ]
    }
    fn group_two() -> Vec<String> {
        vec!["e1".to_string(), "e2".to_string()]
    }
    /// `owned`, with the record each of its torrents has in `app`'s store, as [`show_copies`]
    /// returns them: what a test hands [`consolidate_show_seasons`].
    async fn copies_of(app: &AppState, owned: &[(String, TitleCopy)]) -> ShowCopies {
        let mut records = std::collections::HashMap::new();
        for (hash, _) in owned {
            if let Some(record) = app.store.get_torrent(hash.clone()).await {
                records.insert(hash.to_ascii_lowercase(), record);
            }
        }
        ShowCopies {
            owned: owned.to_vec(),
            records,
        }
    }

    #[tokio::test]
    async fn idle_show_with_cached_full_season_pack_consolidates_repoints_and_prunes() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;

        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        // S01 aired E01-E02 (deterministic, injected — no TMDB call). No season copy is read.
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "a clean consolidation returns Ok");

        // The pack is recorded owned+verified with the FULL-season provides.
        let pack = store
            .get_owned("hpack".into())
            .await
            .expect("pack recorded owned+verified");
        assert_eq!(pack.status, OwnedStatus::Verified);
        assert_eq!(
            pack.provides,
            vec![(1, 1), (1, 2)],
            "pack provides the full season"
        );
        // Both episode selection slots are repointed to the pack.
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hpack",
            "E01 slot repointed to the pack"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
                .await
                .unwrap()
                .hash,
            "hpack",
            "E02 slot repointed to the pack"
        );
        // The superseded scattered episode torrents are pruned (provider + owned records).
        assert!(
            store.get_owned("e1".into()).await.is_none(),
            "e1 pruned from owned"
        );
        assert!(
            store.get_owned("e2".into()).await.is_none(),
            "e2 pruned from owned"
        );
        let d = deleted.lock().unwrap();
        assert!(
            d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
            "both scattered episode torrents deleted from the provider"
        );
        assert!(
            !d.contains(&"tpack".to_string()),
            "the adopted pack is NOT deleted"
        );
    }

    /// Ruling 29 for consolidation: each episode of the season is a single added directly that also
    /// holds a file DMM could not place, so rule 40 keeps every single after a consolidation, and a
    /// pack of the same rank would only duplicate them: dedup would remove it. So it is never
    /// staged. Over two visits, with dedup between them, nothing is added.
    #[tokio::test]
    async fn a_pack_of_equal_rank_is_not_staged_over_singles_that_stay() {
        use crate::torrents::fixtures::{added_directly, episode_file, unplaced};
        let store = mem_store().await;
        let prefs = AcquisitionConfig::default().prefs;
        let pack_q = QualitySummary::of(&release::parse(&season_pack_candidate()), &prefs);
        let show = crate::torrents::HeldTitle {
            spoken_languages: Some(vec![]),
            ..crate::torrents::fixtures::show(SHOW_TMDB, "S", "2019")
        };
        let mut infos = vec![pack_info()];
        for (hash, e) in [("e1", 1), ("e2", 2)] {
            let path = format!("E{e}/S.S01E0{e}.1080p.BluRay.mkv");
            let extra = format!("E{e}/Something Else.mkv");
            let single = added_directly(
                vec![show.clone()],
                vec![
                    crate::torrents::FileRecord {
                        quality: Some(pack_q.clone()),
                        ..episode_file(&path, 2_000_000_000, SHOW_TMDB, &[(1, e)])
                    },
                    unplaced(&extra, 900_000_000),
                ],
            );
            store.put_torrent(hash.into(), single).await.unwrap();
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: hash.into(),
                        file_path: path.clone(),
                    },
                )
                .await
                .unwrap();
            infos.push(listed_files(&format!("t{hash}"), hash, &[&path, &extra]));
        }
        let listing = show_listing();
        let provider = MockProvider {
            torrents: listing.clone(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            ..Default::default()
        };
        let added = provider.added.clone();
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, Arc::new(provider), store.clone());

        for _ in 0..2 {
            let mut owned = Vec::new();
            for hash in group_two() {
                let rec = store.get_torrent(hash.clone()).await.unwrap();
                owned.push((hash, rec.copy_of(MediaKind::Series, SHOW_TMDB).unwrap()));
            }
            let pass = UpgradePass::new(&app);
            pass.listing.set(listing.clone()).unwrap();
            let res = consolidate_show_seasons(
                &pass,
                SHOW_TMDB,
                &group_two(),
                &copies_of(&app, &owned).await,
                &[(1, 1), (1, 2)],
                &[],
                Duration::from_secs(300),
            )
            .await;
            assert!(res.is_ok(), "{res:?}");
            let files = vec![
                episode_file(
                    "S.S01E01.1080p.BluRay.mkv",
                    2_000_000_000,
                    SHOW_TMDB,
                    &[(1, 1)],
                ),
                episode_file(
                    "S.S01E02.1080p.BluRay.mkv",
                    2_000_000_000,
                    SHOW_TMDB,
                    &[(1, 2)],
                ),
            ];
            dedup_after_the_idle_window(&app, "hpack", files, &infos).await;
        }

        let added = added.lock().unwrap().clone();
        assert!(added.is_empty(), "staged: {added:?}");
    }

    #[tokio::test]
    async fn multi_season_complete_series_pack_is_rejected() {
        // A "complete series" pack (covers >1 season) must be rejected as a consolidation target — it
        // would leave its other seasons recorded-owned but un-repointed/un-pruned. The staged pack is
        // dropped and the scattered episodes keep their selection untouched.
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        // The staged pack ALSO contains a season-2 file → multi-season, not a single-season pack.
        let mut info = pack_info();
        info.files.push(TorrentFile {
            id: 2,
            path: "S.S02E01.1080p.BluRay.mkv".into(),
            bytes: 2_000_000_000,
            selected: 1,
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(info),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(
            res.is_ok(),
            "the season loop completes (nothing consolidated)"
        );

        assert!(
            store.get_owned("hpack".into()).await.is_none(),
            "a multi-season pack must NOT be adopted"
        );
        assert!(
            store.get_owned("e1".into()).await.is_some()
                && store.get_owned("e2".into()).await.is_some(),
            "scattered episodes untouched"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "e1",
            "selection unchanged"
        );
        let d = deleted.lock().unwrap();
        assert!(
            d.contains(&"tpack".to_string()),
            "the rejected multi-season pack is dropped (deleted)"
        );
        assert!(
            !d.contains(&"te1".to_string()) && !d.contains(&"te2".to_string()),
            "no episode torrent is pruned when the pack is rejected"
        );
    }

    #[tokio::test]
    async fn consolidation_falls_through_rejected_pack_to_the_next_candidate() {
        // Two ranked pack candidates: the top-scored one (1080p REMUX) resolves to a MULTI-SEASON
        // pack (rejected), the next (1080p BluRay) is a clean full-season pack. Consolidation must
        // fall through IN-TICK and adopt the second — the same in-tick fall-through the movie and
        // per-episode paths have; every other consolidate test seeds only ONE candidate.
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await; // e1=S01E01, e2=S01E02 (q1080_web)

        // Both are 1080p HEVC cached (so the HEVC bonus can't flip the ranking); REMUX outscores
        // BluRay on source tier, so `hbad` is tried first.
        let bad = RawCandidate {
            name: "S.2019.S01.1080p.BluRay.REMUX.x265".into(),
            description: "REMUX\nRD+".into(),
            info_hash: "hbad".into(),
            file_idx: None,
            file_name: None,
        };
        let good = RawCandidate {
            name: "S.2019.S01.1080p.BluRay.x265".into(),
            description: "BluRay\nRD+".into(),
            info_hash: "hgood".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![bad, good],
            ..Default::default()
        });

        let mut by_id = std::collections::HashMap::new();
        // hbad → multi-season (S01E01, S01E02, S02E01) ⇒ rejected + deleted, fall through.
        by_id.insert(
            "hbad".to_string(),
            TorrentInfo {
                id: "hbad".into(),
                hash: "hbad".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "S.S01E01.1080p.REMUX.mkv".into(),
                        bytes: 3_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "S.S01E02.1080p.REMUX.mkv".into(),
                        bytes: 3_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 2,
                        path: "S.S02E01.1080p.REMUX.mkv".into(),
                        bytes: 3_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec![
                    "https://cdn/b0".into(),
                    "https://cdn/b1".into(),
                    "https://cdn/b2".into(),
                ],
                ..Default::default()
            },
        );
        // hgood → clean single-season pack (S01E01, S01E02) ⇒ adopted.
        by_id.insert(
            "hgood".to_string(),
            TorrentInfo {
                id: "hgood".into(),
                hash: "hgood".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "S.S01E01.1080p.BluRay.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "S.S01E02.1080p.BluRay.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/g0".into(), "https://cdn/g1".into()],
                ..Default::default()
            },
        );

        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                Torrent {
                    id: "te1".into(),
                    hash: "e1".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "te2".into(),
                    hash: "e2".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            torrent_info_by_id: by_id,
            resolved_url: Some("https://cdn/g0".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "consolidation completes after falling through");

        // The SECOND candidate (hgood) is adopted with the full-season provides.
        let pack = store
            .get_owned("hgood".into())
            .await
            .expect("the second candidate must be adopted");
        assert_eq!(pack.provides, vec![(1, 1), (1, 2)]);
        assert!(
            store.get_owned("hbad".into()).await.is_none(),
            "the rejected multi-season pack must NOT be recorded owned"
        );
        // Both episode slots repoint to the adopted pack, and the scattered singletons are pruned.
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hgood"
        );
        assert!(store.get_owned("e1".into()).await.is_none());
        let d = deleted.lock().unwrap();
        assert!(
            d.contains(&"hbad".to_string()),
            "the rejected pack is deleted"
        );
        assert!(
            d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
            "scattered episode torrents pruned after adopting the second candidate"
        );
    }

    #[tokio::test]
    async fn show_consolidation_drops_staged_pack_when_listing_unavailable() {
        // The pack stages, but the provider listing (fetched for the prune) is UNAVAILABLE → the
        // staged pack is dropped and the operation deferred, leaving the per-episode content intact.
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            // The first get_torrents is the pre-add presence check (`add_staging_candidate`); the
            // second is the post-stage prune listing → fail it there.
            fail_get_torrents_after: Some(1),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(
            matches!(res, Err(UpgradeSkip::Deferred(_))),
            "a listing-fetch failure defers (cursor unstamped)"
        );

        assert!(
            store.get_owned("hpack".into()).await.is_none(),
            "the staged pack must not be recorded when the listing is unavailable"
        );
        assert!(
            deleted.lock().unwrap().contains(&"tpack".to_string()),
            "the staged pack must be dropped (deleted) on rollback"
        );
        assert!(
            store.get_owned("e1".into()).await.is_some()
                && store.get_owned("e2".into()).await.is_some(),
            "the existing per-episode content is intact"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "e1",
            "selection unchanged"
        );
    }

    /// A read of another title's torrent doesn't hold consolidation back.
    #[tokio::test]
    async fn show_consolidation_ignores_a_read_of_another_title() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        app.read_activity.touch("hsomeotherfilm").await;

        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "consolidation goes ahead: {res:?}");
        assert!(store.get_owned("hpack".into()).await.is_some());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hpack"
        );
    }

    #[tokio::test]
    async fn show_consolidation_skips_staging_when_a_season_copy_is_read() {
        // A copy of the season is being read BEFORE staging, so the pre-stage read check defers
        // immediately: the pack is never added/selected/probed (no wasted provider work + CDN probe
        // that the post-stage read check would only roll back), and per-episode content stays
        // intact. Mirrors the movie / per-episode / pack-correction paths, which all check the
        // copies they change before staging.
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        // A player is reading one of the scattered episodes the pack would replace.
        app.read_activity.touch("e2").await;

        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(
            matches!(res, Err(UpgradeSkip::Deferred(_))),
            "a read of a season copy defers consolidation"
        );

        assert!(
            store.get_owned("hpack".into()).await.is_none(),
            "no pack recorded while a season copy is read"
        );
        assert!(
            !deleted.lock().unwrap().contains(&"tpack".to_string()),
            "the pack is never staged (so never deleted) while a season copy is read pre-stage"
        );
        assert!(
            store.get_owned("e1".into()).await.is_some()
                && store.get_owned("e2".into()).await.is_some(),
            "per-episode content intact"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "e1",
            "selection unchanged"
        );
        assert!(
            !deleted.lock().unwrap().contains(&"te1".to_string()),
            "no episode torrent is pruned"
        );
    }

    #[tokio::test]
    async fn show_consolidation_repoint_failure_defers_prune() {
        // If a `put_selection` repoint fails partway, the prune MUST be deferred — a scattered episode
        // whose slot still points at the about-to-be-deleted hash must never be orphaned. Nothing may
        // be deleted on the provider: the pack's own records have committed, so the staged pack is
        // left for the duplicate-dedup pass. The store lets the staging intent's and the pack's record
        // commits through and fails from the first repoint on.
        let (store, switch) = fail_after_arm_store();
        seed_two_scattered_episodes(&store).await;
        let per_commit = syncs_per_commit(&store, &switch).await;

        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        // Arm AFTER seeding: the staging intent (opened, then given the torrent id) and the pack's
        // record (written, then the intent closed) commit; the selection repoint fails.
        switch.arm_after(4, per_commit);
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(
            matches!(res, Err(UpgradeSkip::Deferred(_))),
            "a failed repoint defers the prune"
        );

        // The prune was DEFERRED: no torrent may be deleted (neither the scattered episodes — the
        // whole point — nor the staged pack, which the repoint-fail branch intentionally leaves for
        // the duplicate-dedup pass to reclaim later).
        assert!(
            deleted.lock().unwrap().is_empty(),
            "nothing may be deleted when the selection repoint failed"
        );

        // Disarm and read through a fresh database, then confirm the per-episode content survives.
        switch.disarm();
        let store = switch.reopen();
        assert!(
            store.get_owned("hpack".into()).await.is_some(),
            "the pack's record committed: the failure was the repoint's"
        );
        assert!(
            store.get_owned("e1".into()).await.is_some()
                && store.get_owned("e2".into()).await.is_some(),
            "scattered episodes are NOT pruned"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "e1",
            "E01 slot still points at its scattered episode"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
                .await
                .unwrap()
                .hash,
            "e2",
            "E02 slot still points at its scattered episode"
        );
    }

    #[tokio::test]
    async fn show_consolidation_record_write_failure_drops_the_staged_pack() {
        // The pack's owned-record write fails: the staged pack is deleted (by the id the add
        // returned) so a later tick can stage it afresh — left in the account, it could never be
        // staged again — and the season is deferred with the scattered episodes untouched.
        let (store, switch) = fail_after_arm_store();
        seed_two_scattered_episodes(&store).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        // The staging intent commits (opened, then given the torrent id); the record write fails.
        let per_commit = syncs_per_commit(&store, &switch).await;
        switch.arm_after(2, per_commit);
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
        assert_eq!(*deleted.lock().unwrap(), vec!["tpack".to_string()]);
        switch.disarm();
        let store = switch.reopen();
        for (e, h) in [(1, "e1"), (2, "e2")] {
            assert!(store.get_owned(h.into()).await.is_some());
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h
            );
        }
    }

    #[tokio::test]
    async fn movie_upgrade_record_write_failure_drops_the_staged_copy() {
        // Same rule on the movie path: the staged REMUX is deleted when its record can't be written,
        // and the title is deferred with its current copy untouched.
        let (store, switch) = fail_after_arm_store();
        let hold = TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(q1080_web_scored(10)),
        };
        store.put_owned("hold".into(), hold.clone()).await.unwrap();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            deleted: deleted.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        // The staging intent commits (opened, then given the torrent id); the record write fails.
        let per_commit = syncs_per_commit(&store, &switch).await;
        switch.arm_after(2, per_commit);
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            &hold,
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
        assert_eq!(*deleted.lock().unwrap(), vec!["tnew".to_string()]);
        switch.disarm();
        let store = switch.reopen();
        assert!(store.get_owned("hold".into()).await.is_some());
    }

    #[tokio::test]
    async fn episode_upgrade_record_write_failure_never_swaps_or_prunes() {
        // The per-episode stage's record write fails: no swap and no prune follow — the staged
        // torrent is deleted, and the old singleton keeps its record and slot.
        let (store, switch) = fail_after_arm_store();
        let h = show_harness_singleton_720_ep_in(store.clone(), false).await;
        // The staging intent commits (opened, then given the torrent id); the record write fails.
        let per_commit = syncs_per_commit(&store, &switch).await;
        switch.arm_after(2, per_commit);
        let res = stage_episode_candidate(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &ep_record(1, 1, q720_web()).request,
            &release::parse(&ep_1080_web_candidate()),
            (1, 1),
            &mut std::collections::HashSet::new(),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
        assert_eq!(*h.deleted.lock().unwrap(), vec!["tep1080".to_string()]);
        switch.disarm();
        let store = switch.reopen();
        assert!(store.get_owned(h.old_720_hash.clone()).await.is_some());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_720_hash
        );
    }

    #[tokio::test]
    async fn pack_correction_record_write_failure_keeps_the_old_pack() {
        // The replacement pack's record write fails: nothing is repointed or pruned, the staged pack
        // is deleted, and the pass reports a deferral.
        let (store, switch) = fail_after_arm_store();
        let mut h =
            show_harness_pack_2160_in(store.clone(), false, "S.2019.S01.1080p.BluRay.x265\nRD+")
                .await;
        h.set_allow_downgrade(true);
        let owned = vec![(
            h.pack_hash.clone(),
            store.get_owned(h.pack_hash.clone()).await.unwrap(),
        )];
        // The staging intent commits (opened, then given the torrent id); the record write fails.
        let per_commit = syncs_per_commit(&store, &switch).await;
        switch.arm_after(2, per_commit);
        let deferred = correct_over_ceiling_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &owned,
            &h.group_hashes,
            "tt9",
            Duration::from_secs(0),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(
            deferred,
            PackCorrection::Deferred,
            "a failed record write defers the pack"
        );
        assert_eq!(*h.deleted.lock().unwrap(), vec!["tpack1080".to_string()]);
        switch.disarm();
        let store = switch.reopen();
        assert!(store.get_owned(h.pack_hash.clone()).await.is_some());
        for e in [1, 2] {
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h.pack_hash
            );
        }
    }

    #[tokio::test]
    async fn show_consolidation_skips_a_season_left_partially_repointed() {
        // Guards the recovery behaviour documented at the repoint-failure branch: after a PARTIAL
        // repoint (pack owned-record persisted, E01 repointed to the pack, E02's repoint failed so its
        // slot still points at the scattered singleton, and the deferred prune left both singletons
        // owned), the NEXT consolidation tick must NOT re-run — `already_pack` sees the persisted pack
        // covering the season and short-circuits it. So nothing is deleted (no re-consolidation churn),
        // both scattered singletons persist (recovery is the duplicate-dedup pass's job, not
        // consolidation's), and — critically — no selection slot resolves to a deleted/absent hash.
        let store = mem_store().await;
        // The residue a partial repoint leaves: two scattered singletons still owned + the pack owned.
        seed_two_scattered_episodes(&store).await;
        let pack = TitleCopy {
            provides: vec![(1, 1), (1, 2)],
            ..ep_record(1, 1, q1080_bluray())
        };
        store.put_owned("hpack".into(), pack.clone()).await.unwrap();
        // E01 was repointed to the pack; E02's repoint failed, so its slot still points at the singleton.
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: "hpack".into(),
                    file_path: "S.S01E01.1080p.BluRay.mkv".into(),
                },
            )
            .await
            .unwrap();

        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        // The current store state (both singletons + the pack) is what this tick observes.
        let owned = vec![
            ("e1".to_string(), ep_record(1, 1, q1080_web())),
            ("e2".to_string(), ep_record(1, 2, q1080_web())),
            ("hpack".to_string(), pack),
        ];
        let group = vec!["e1".to_string(), "e2".to_string(), "hpack".to_string()];
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group,
            &copies_of(&app, &owned).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(
            matches!(res, Ok(())),
            "a season already covered by a persisted pack is skipped (no re-consolidation)"
        );
        assert!(
            deleted.lock().unwrap().is_empty(),
            "the redundant scattered singletons are NOT deleted by consolidation (dedup's job)"
        );
        assert!(
            store.get_owned("e1".into()).await.is_some()
                && store.get_owned("e2".into()).await.is_some(),
            "both scattered singletons persist until the duplicate-dedup pass reclaims them"
        );
        // No slot may resolve to a deleted/absent hash: E01 → pack (present), E02 → e2 (present).
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hpack",
            "E01 stays repointed at the present pack"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
                .await
                .unwrap()
                .hash,
            "e2",
            "E02's failed-repoint slot still points at its present scattered singleton"
        );
    }

    fn q1080_web() -> crate::release::QualitySummary {
        q1080_web_scored(1)
    }
    /// A cached, checked 1080p WEB copy's quality with the given `score` (the movie tests' owned
    /// "hold" copy uses 10).
    fn q1080_web_scored(score: i64) -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 1080,
            score,
            unverified: false,
        }
    }
    fn q1080_bluray() -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier: 6_000,
            resolution: 1080,
            score: 2,
            unverified: false,
        }
    }
    fn q2160_remux() -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier: 8_000,
            resolution: 2160,
            score: 9,
            unverified: false,
        }
    }
    fn q720_web() -> crate::release::QualitySummary {
        crate::release::QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 720,
            score: 1,
            unverified: false,
        }
    }

    // ── per-episode upgrade/downgrade + over-ceiling pack correction tests ───────────────────
    //
    // These call `upgrade_show_episodes_and_packs` directly, to pin the episode/pack phases alone.
    // The whole show visit (`try_upgrade_show`: these phases, then consolidation, with the aired
    // lookup injected through `canned_aired`) is driven offline by the tests that use
    // `show_upgrade_visit` (e.g. `pack_served_split_and_consolidation_converge`) or call
    // `try_upgrade_show` themselves (e.g.
    // `consolidation_after_an_episode_swap_sees_the_upgraded_episode`).

    /// A cached 1080p WEB-DL single-episode candidate for S01E01 — a meaningful upgrade over a
    /// 720p WEB singleton (same source tier, higher resolution).
    fn ep_1080_web_candidate() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.S01E01.1080p.WEB-DL.x265\nRD+".into(),
            info_hash: "hep1080".into(),
            file_idx: Some(0),
            file_name: Some("S.S01E01.1080p.WEB-DL.mkv".into()),
        }
    }
    /// A cached 1080p REMUX single-episode candidate for S01E01 — the within-ceiling corrective
    /// replacement for an over-ceiling 2160p singleton.
    fn ep_1080_remux_candidate() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.S01E01.1080p.BluRay.REMUX.x265\nRD+".into(),
            info_hash: "hep1080d".into(),
            file_idx: Some(0),
            file_name: Some("S.S01E01.1080p.REMUX.mkv".into()),
        }
    }

    /// Harness for the per-episode / pack-correction tests: an owned singleton episode or
    /// full-season pack, a scraped candidate (or none), and `set_allow_downgrade` to flip the
    /// corrective-downgrade flag — mirrors `DowngradeHarness` above but for the
    /// per-episode/pack-correction path.
    /// Only the fields relevant to a given scenario are populated; the rest are left empty.
    struct ShowUpgradeHarness {
        app: AppState,
        tmdb: u64,
        group_hashes: Vec<String>,
        old_720_hash: String,
        cand_1080_hash: String,
        old_2160_hash: String,
        pack_hash: String,
        /// The provider's `delete_torrent` log (torrent ids).
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
        /// The provider's `add_magnet` log (infohashes): every candidate that was staged.
        added: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl ShowUpgradeHarness {
        fn set_allow_downgrade(&mut self, v: bool) {
            let mut cfg = (*self.app.config.get()).clone();
            cfg.allow_resolution_downgrade = v;
            self.app.config.set(cfg);
        }
    }

    /// Own S01E01 as a cached 720p WEB singleton; a cached 1080p WEB-DL S01E01 is scrape-available
    /// (a meaningful upgrade — same tier, higher resolution).
    async fn show_harness_singleton_720_ep() -> ShowUpgradeHarness {
        show_harness_singleton_720_ep_with(false).await
    }

    /// [`show_harness_singleton_720_ep`]; with `cand_in_account` the candidate's torrent is ALREADY in
    /// the provider account (listed as `tep1080`, outside the show's group — e.g. identified under
    /// another title, or an unidentified manual add) and the add returns that EXISTING id, as TorBox's
    /// `createtorrent` does for a present infohash.
    async fn show_harness_singleton_720_ep_with(cand_in_account: bool) -> ShowUpgradeHarness {
        show_harness_singleton_720_ep_in(mem_store().await, cand_in_account).await
    }

    /// [`show_harness_singleton_720_ep_with`] on `store`.
    async fn show_harness_singleton_720_ep_in(
        store: Store,
        cand_in_account: bool,
    ) -> ShowUpgradeHarness {
        let old_hash = "e720".to_string();
        store
            .put_owned(old_hash.clone(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: old_hash.clone(),
                    file_path: "old720.mkv".into(),
                },
            )
            .await
            .unwrap();

        let cand = ep_1080_web_candidate();
        let cand_hash = cand.info_hash.clone();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut torrents = vec![Torrent {
            id: "told720".into(),
            hash: old_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        if cand_in_account {
            torrents.push(Torrent {
                id: "tep1080".into(),
                hash: cand_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents,
            add_magnet: Some(AddMagnetResponse {
                id: "tep1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tep1080".into(),
                hash: cand_hash.clone(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "S.S01E01.1080p.WEB-DL.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/ep1080".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/ep1080".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        ShowUpgradeHarness {
            app,
            tmdb: SHOW_TMDB,
            group_hashes: vec![old_hash.clone()],
            old_720_hash: old_hash,
            cand_1080_hash: cand_hash,
            old_2160_hash: String::new(),
            pack_hash: String::new(),
            deleted,
            added,
        }
    }

    /// Own S01E01 as a cached 2160p REMUX singleton (above the P1080 default ceiling — as if
    /// acquired before the ceiling was lowered, or mirrored pre-existing); a cached within-ceiling
    /// 1080p REMUX S01E01 is scrape-available as the corrective replacement.
    async fn show_harness_singleton_2160_ep() -> ShowUpgradeHarness {
        let store = mem_store().await;
        let old_hash = "e2160".to_string();
        store
            .put_owned(old_hash.clone(), ep_record(1, 1, q2160_remux()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: old_hash.clone(),
                    file_path: "old2160.mkv".into(),
                },
            )
            .await
            .unwrap();

        let cand = ep_1080_remux_candidate();
        let cand_hash = cand.info_hash.clone();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "told2160".into(),
                hash: old_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet: Some(AddMagnetResponse {
                id: "tep1080d".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tep1080d".into(),
                hash: cand_hash.clone(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "S.S01E01.1080p.REMUX.mkv".into(),
                    bytes: 20_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/ep1080d".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/ep1080d".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        ShowUpgradeHarness {
            app,
            tmdb: SHOW_TMDB,
            group_hashes: vec![old_hash.clone()],
            old_720_hash: String::new(),
            cand_1080_hash: cand_hash,
            old_2160_hash: old_hash,
            pack_hash: String::new(),
            deleted,
            added,
        }
    }

    #[tokio::test]
    async fn an_episode_slot_never_moves_below_the_within_ceiling_copy_it_serves() {
        // S01E01 is owned as an over-ceiling 2160p singleton (the baseline: known quality) and from
        // a 1080p pack with an untagged source, which the slot serves. With corrective downgrade on
        // and only a 720p single cached, moving the slot would trade the served 1080p down.
        let store = mem_store().await;
        store
            .put_owned("e2160".into(), ep_record(1, 1, q2160_remux()))
            .await
            .unwrap();
        let unknown_tier_1080 = crate::release::QualitySummary {
            source_tier: 0,
            ..q1080_web()
        };
        store
            .put_owned(
                "p1080".into(),
                TitleCopy {
                    provides: vec![(1, 1), (1, 2)],
                    ..ep_record(1, 1, unknown_tier_1080)
                },
            )
            .await
            .unwrap();
        for e in [1, 2] {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: "p1080".into(),
                        file_path: format!("S.S01E0{e}.1080p.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listed = |id: &str, hash: &str| Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("t2160", "e2160"), listed("tp1080", "p1080")],
            add_magnet: Some(AddMagnetResponse {
                id: "tep720".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tep720".into(),
                hash: "hep720".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "S.S01E01.720p.WEB-DL.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/ep720".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/ep720".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![RawCandidate {
                    name: "Torrentio\n720p".into(),
                    description: "S.S01E01.720p.WEB-DL.x265\nRD+".into(),
                    info_hash: "hep720".into(),
                    file_idx: Some(0),
                    file_name: Some("S.S01E01.720p.WEB-DL.mkv".into()),
                }],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let mut cfg = (*app.config.get()).clone();
        cfg.allow_resolution_downgrade = true;
        app.config.set(cfg);

        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["e2160".to_string(), "p1080".to_string()],
            Duration::ZERO,
        )
        .await;

        assert!(added.lock().unwrap().is_empty(), "{:?}", added.lock());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "p1080"
        );
    }

    /// Own a cached 2160p full-season pack (S01E01-E02, above the P1080 default ceiling); the
    /// scraper offers only an OVER-ceiling 2160p pack candidate — no within-ceiling replacement
    /// exists, so `release::score`'s hard ceiling filter excludes it entirely.
    async fn show_harness_pack_2160_no_candidate() -> ShowUpgradeHarness {
        let store = mem_store().await;
        let pack_hash = "pack2160".to_string();
        let rec = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt9".into(),
                tmdb_id: SHOW_TMDB,
                kind: MediaKind::Series,
                season: Some(1),
                episode: Some(1),
                original_language: Some("eng".into()),
                spoken_languages: Some(vec![]),
                metadata: show_meta(),
            },
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1), (1, 2)],
            quality: Some(q2160_remux()),
        };
        store.put_owned(pack_hash.clone(), rec).await.unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: "S.S01E01.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 2),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: "S.S01E02.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();

        // Only an OVER-CEILING pack candidate is scrape-available — no within-ceiling replacement.
        let cand_4k = RawCandidate {
            name: "Torrentio\n2160p".into(),
            description: "S.2019.S01.2160p.BluRay.REMUX.x265\nRD+".into(),
            info_hash: "hpack4k".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand_4k],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "tpack2160".into(),
                hash: pack_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        ShowUpgradeHarness {
            app,
            tmdb: SHOW_TMDB,
            group_hashes: vec![pack_hash.clone()],
            old_720_hash: String::new(),
            cand_1080_hash: String::new(),
            old_2160_hash: String::new(),
            pack_hash,
            deleted,
            added,
        }
    }

    /// Own ONE cached 2160p full-season pack (S01E01+E02, above the P1080 ceiling); the scraper
    /// offers a cached WITHIN-ceiling 1080p full-season pack whose resolved files are S01E01+E02
    /// (same episodes as the owned pack). Provider reports the staged pack as `downloaded` with the
    /// two episode videos so staging succeeds. Models the destructive success path of pack
    /// correction — mirrors `idle_show_with_cached_full_season_pack_consolidates_repoints_and_prunes`'s
    /// provider mock. `cand_1080_hash` carries the new within-ceiling pack's hash.
    async fn show_harness_pack_2160_with_1080_candidate() -> ShowUpgradeHarness {
        show_harness_pack_2160_with_1080_candidate_with(false).await
    }

    /// [`show_harness_pack_2160_with_1080_candidate`]; with `cand_in_account` the replacement pack's
    /// torrent is ALREADY in the provider account (listed as `tpack1080`, outside the show's group)
    /// and the add returns that EXISTING id (TorBox's same-id re-add).
    async fn show_harness_pack_2160_with_1080_candidate_with(
        cand_in_account: bool,
    ) -> ShowUpgradeHarness {
        show_harness_pack_2160_with(cand_in_account, "S.2019.S01.1080p.BluRay.x265\nRD+").await
    }

    /// [`show_harness_pack_2160_with_1080_candidate_with`] with the replacement pack's stream
    /// `description` (its release name, flags and cached marker).
    async fn show_harness_pack_2160_with(
        cand_in_account: bool,
        description: &str,
    ) -> ShowUpgradeHarness {
        show_harness_pack_2160_in(mem_store().await, cand_in_account, description).await
    }

    /// [`show_harness_pack_2160_with`] on `store`.
    async fn show_harness_pack_2160_in(
        store: Store,
        cand_in_account: bool,
        description: &str,
    ) -> ShowUpgradeHarness {
        let pack_hash = "pack2160".to_string();
        let rec = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt9".into(),
                tmdb_id: SHOW_TMDB,
                kind: MediaKind::Series,
                season: Some(1),
                episode: Some(1),
                original_language: Some("eng".into()),
                spoken_languages: Some(vec![]),
                metadata: show_meta(),
            },
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1), (1, 2)],
            quality: Some(q2160_remux()),
        };
        store.put_owned(pack_hash.clone(), rec).await.unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: "S.S01E01.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 2),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: "S.S01E02.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();

        // A cached, within-ceiling 1080p FULL-SEASON pack covering the same episodes as the owned pack.
        let new_pack_hash = "hpack1080".to_string();
        let cand = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: description.into(),
            info_hash: new_pack_hash.clone(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut torrents = vec![Torrent {
            id: "tpack2160".into(),
            hash: pack_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        if cand_in_account {
            torrents.push(Torrent {
                id: "tpack1080".into(),
                hash: new_pack_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            });
        }
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents,
            add_magnet: Some(AddMagnetResponse {
                id: "tpack1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tpack1080".into(),
                hash: new_pack_hash.clone(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "S.S01E01.1080p.BluRay.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "S.S01E02.1080p.BluRay.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/np1".into(), "https://cdn/np2".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/np1".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        ShowUpgradeHarness {
            app,
            tmdb: SHOW_TMDB,
            group_hashes: vec![pack_hash.clone()],
            old_720_hash: String::new(),
            cand_1080_hash: new_pack_hash,
            old_2160_hash: String::new(),
            pack_hash,
            deleted,
            added,
        }
    }

    /// Matches every title and records the `(file_path, torrent_name)` of each check.
    #[derive(Default)]
    struct RecordingValidator {
        seen: std::sync::Mutex<Vec<(String, String)>>,
    }
    #[async_trait]
    impl crate::acquire::TitleValidator for RecordingValidator {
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

    /// A staged season-1 pack `hash` (torrent `id`, named `name`) whose two episode files carry no
    /// episode code: `name/Season 01/E01 - A.mkv` and `.../E02 - B.mkv`.
    fn codeless_season_pack_info(id: &str, hash: &str, name: &str) -> TorrentInfo {
        TorrentInfo {
            id: id.into(),
            hash: hash.into(),
            filename: name.into(),
            status: "downloaded".into(),
            files: ["E01 - A.mkv", "E02 - B.mkv"]
                .iter()
                .enumerate()
                .map(|(i, f)| TorrentFile {
                    id: i as u32,
                    path: format!("{name}/Season 01/{f}"),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: vec!["https://cdn/c1".into(), "https://cdn/c2".into()],
            ..Default::default()
        }
    }

    /// TorBox at its active-download limit queues every add (its client deletes the queued entry and
    /// reports the provider busy). The first staging add that meets it ends the pass: the next movie
    /// is not staged, and neither title's cursor is stamped, so both are reconsidered next pass.
    #[tokio::test]
    async fn a_busy_provider_ends_the_upgrade_pass() {
        let store = mem_store().await;
        let listing = vec![
            put_movie_copy(&store, 27205, "tt1", "hold").await,
            put_movie_copy(&store, 27206, "tt2", "hold2").await,
        ];
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            add_magnet_busy: true,
            added: added.clone(),
            ..staging_mock(listing, remux_info())
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        run_upgrade_once(&app).await;
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "one add met the busy provider"
        );
        for tmdb_id in [27205, 27206] {
            assert_eq!(
                store.get_upgrade_checked(&MediaType::Movie, tmdb_id).await,
                0,
                "tmdb {tmdb_id}'s cursor is unstamped"
            );
        }
    }

    /// The same for a show: once an episode's staging add finds the provider busy, no other
    /// episode is staged and consolidation adds no pack.
    #[tokio::test]
    async fn a_busy_provider_ends_a_show_visit() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let single = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01E01.1080p.BluRay.REMUX.x265\nRD+".into(),
            info_hash: "hsingle".into(),
            file_idx: Some(0),
            file_name: Some("S.2019.S01E01.1080p.BluRay.REMUX.x265.mkv".into()),
        };
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet_busy: true,
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![single, season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        run_upgrade_once_with(
            &app,
            |_, _| async { panic!("no language backfill: every record has its languages") },
            |_| async {
                crate::tasks::AiredEpisodes {
                    pairs: vec![(1, 1), (1, 2)],
                    complete: true,
                    absent_seasons: Vec::new(),
                    complete_for_the_plan: true,
                }
            },
        )
        .await;
        assert_eq!(*added.lock().unwrap(), vec!["hsingle".to_string()]);
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
            0
        );
    }

    /// The movie path title-checks the staged file by its whole path and the torrent name, as
    /// `observe` does, so a film whose file name names no title is identified by its folder.
    #[tokio::test]
    async fn movie_staging_title_checks_the_whole_path_and_the_torrent_name() {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let mut info = staged_movie_info("hnew", "M.2020.1080p.REMUX/x9f3a.mkv");
        info.filename = "M.2020.1080p.REMUX".into();
        let provider: Arc<dyn DebridProvider> = Arc::new(staging_mock(vec![hold_torrent()], info));
        let validator = Arc::new(RecordingValidator::default());
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            validator.clone(),
        );
        run_upgrade_once(&app).await;
        assert_eq!(
            *validator.seen.lock().unwrap(),
            vec![(
                "M.2020.1080p.REMUX/x9f3a.mkv".to_string(),
                "M.2020.1080p.REMUX".to_string()
            )]
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
    }

    /// Consolidation reads a staged pack's episodes as `observe` records them, so a pack whose
    /// files name their episodes with no code under an explicit season folder is adopted, with every
    /// episode in `provides` and each slot on its file; and it title-checks the file by its whole
    /// path and the torrent name.
    #[tokio::test]
    async fn consolidation_adopts_a_codeless_pack_under_an_explicit_season() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let name = "S.2019.S01.1080p.BluRay";
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(codeless_season_pack_info("tpack", "hpack", name)),
            resolved_url: Some("https://cdn/c1".into()),
            ..Default::default()
        });
        let validator = Arc::new(RecordingValidator::default());
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            validator.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        let pack = store
            .get_owned("hpack".into())
            .await
            .expect("the code-less pack is adopted");
        assert_eq!(pack.provides, vec![(1, 1), (1, 2)]);
        for (e, file) in [(1, "E01 - A.mkv"), (2, "E02 - B.mkv")] {
            let sel = store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                .await
                .unwrap();
            assert_eq!(sel.hash, "hpack");
            assert_eq!(sel.file_path, format!("{name}/Season 01/{file}"));
        }
        assert_eq!(
            *validator.seen.lock().unwrap(),
            vec![(format!("{name}/Season 01/E01 - A.mkv"), name.to_string())]
        );
    }

    /// Pack correction reads the replacement pack's episodes as `observe` records them (code-less
    /// files under an explicit season folder included) and title-checks the file by its whole path
    /// and the torrent name.
    #[tokio::test]
    async fn pack_correction_adopts_a_codeless_pack_checked_by_its_whole_path() {
        let h = show_harness_pack_2160_with_1080_candidate().await;
        let name = "S.2019.S01.1080p.BluRay";
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "tpack2160".into(),
                hash: h.pack_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet: Some(AddMagnetResponse {
                id: "tpack1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(codeless_season_pack_info(
                "tpack1080",
                &h.cand_1080_hash,
                name,
            )),
            resolved_url: Some("https://cdn/c1".into()),
            ..Default::default()
        });
        let validator = Arc::new(RecordingValidator::default());
        let app = app_with_validator(
            h.app.scraper.clone(),
            provider,
            h.app.store.clone(),
            passing_prober(),
            validator.clone(),
        );
        let mut cfg = (*app.config.get()).clone();
        cfg.allow_resolution_downgrade = true;
        app.config.set(cfg);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        let rec = app
            .store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .expect("the code-less replacement pack is adopted");
        assert_eq!(rec.provides, vec![(1, 1), (1, 2)]);
        for (e, file) in [(1, "E01 - A.mkv"), (2, "E02 - B.mkv")] {
            let sel = app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                .await
                .unwrap();
            assert_eq!(sel.hash, h.cand_1080_hash);
            assert_eq!(sel.file_path, format!("{name}/Season 01/{file}"));
        }
        assert_eq!(
            *validator.seen.lock().unwrap(),
            vec![(format!("{name}/Season 01/E01 - A.mkv"), name.to_string())]
        );
    }

    #[tokio::test]
    async fn pack_correction_keeps_better_slots_and_records_every_episode_of_the_replacement() {
        // The over-ceiling pack provides E1–E3, but E2's slot serves a within-ceiling REMUX single.
        // The replacement pack holds E1–E4. Only the slots the old pack served move (E1, E3); E2
        // keeps its better single; and the replacement's `provides` lists E4 too, so
        // `monitor_episodes` never acquires a duplicate of it.
        let store = mem_store().await;
        let pack = TitleCopy {
            provides: vec![(1, 1), (1, 2), (1, 3)],
            ..ep_record(1, 1, q2160_remux())
        };
        let q1080_remux = QualitySummary {
            source_tier: 8_000,
            ..q1080_web()
        };
        let single = ep_record(1, 2, q1080_remux);
        store
            .put_owned("pack2160".into(), pack.clone())
            .await
            .unwrap();
        store
            .put_owned("e2remux".into(), single.clone())
            .await
            .unwrap();
        for (e, h) in [(1, "pack2160"), (2, "e2remux"), (3, "pack2160")] {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: h.into(),
                        file_path: format!("{h}.e{e}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        let files = (1..=4u32)
            .map(|e| TorrentFile {
                id: e,
                path: format!("S.S01E{e:02}.1080p.BluRay.mkv"),
                bytes: 2_000_000_000,
                selected: 1,
            })
            .collect();
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                Torrent {
                    id: "tpack2160".into(),
                    hash: "pack2160".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "te2remux".into(),
                    hash: "e2remux".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            add_magnet: Some(AddMagnetResponse {
                id: "tpack1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tpack1080".into(),
                hash: "hpack1080".into(),
                status: "downloaded".into(),
                files,
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/np".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![RawCandidate {
                    name: "Torrentio\n1080p".into(),
                    description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
                    info_hash: "hpack1080".into(),
                    file_idx: None,
                    file_name: None,
                }],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let mut cfg = (*app.config.get()).clone();
        cfg.allow_resolution_downgrade = true;
        app.config.set(cfg);
        let owned = vec![
            ("pack2160".to_string(), pack),
            ("e2remux".to_string(), single),
        ];
        let group: Vec<String> = owned.iter().map(|(h, _)| h.clone()).collect();
        let deferred = correct_over_ceiling_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &owned,
            &group,
            "tt9",
            Duration::from_secs(0),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(deferred, PackCorrection::Done);
        let slot = |e: u32| {
            let store = store.clone();
            async move {
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                    .await
                    .unwrap()
                    .hash
            }
        };
        assert_eq!(slot(1).await, "hpack1080");
        assert_eq!(slot(2).await, "e2remux", "E2 keeps its better single");
        assert_eq!(slot(3).await, "hpack1080");
        assert_eq!(
            store.get_owned("hpack1080".into()).await.unwrap().provides,
            vec![(1, 1), (1, 2), (1, 3), (1, 4)]
        );
        assert!(
            store.get_owned("pack2160".into()).await.is_none(),
            "the over-ceiling pack is pruned"
        );
        assert!(store.get_owned("e2remux".into()).await.is_some());
        assert_eq!(*deleted.lock().unwrap(), vec!["tpack2160".to_string()]);
    }

    #[tokio::test]
    async fn pack_correction_never_adopts_a_wrong_language_pack() {
        // An English-original show's 2160p pack, downgrade allowed, and the only within-ceiling
        // cached pack is tagged Russian (name + 🇷🇺): the over-ceiling English pack is kept and
        // nothing is staged.
        let mut h =
            show_harness_pack_2160_with(false, "S.2019.S01.1080p.BluRay.x265.Rus\n🇷🇺\nRD+").await;
        h.set_allow_downgrade(true);
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(
            h.added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "the wrong-language pack is never staged"
        );
        assert!(h.deleted.lock().unwrap().is_empty());
        assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
    }

    /// Make a switch to another debrid account wait for `app`'s run gate, as one does while a run
    /// holds it. Dropping the guard lets the switch through, and the handle then answers `true`.
    async fn a_move_waits(
        app: &AppState,
    ) -> (
        crate::account_move::RunHold<'_>,
        tokio::task::JoinHandle<bool>,
    ) {
        let run = app.run_gate.run().await;
        let switching = {
            let gate = app.run_gate.clone();
            tokio::spawn(async move { gate.switch(Duration::from_secs(60)).await.is_some() })
        };
        while !app.run_gate.switch_waiting() {
            tokio::task::yield_now().await;
        }
        (run, switching)
    }

    /// Finding 6 of the account move's review: every upgrade staging site adds through
    /// `stage_and_await_cached`, which adds nothing once a switch waits and answers as a busy
    /// provider does, so the pass ends with the title's cursor unstamped. The site checks before
    /// each candidate's add, so the candidate before it has been settled and recorded.
    #[tokio::test]
    async fn a_staging_site_adds_nothing_once_a_move_is_waiting() {
        let h = show_harness_pack_2160_with_1080_candidate().await;
        let (run, switching) = a_move_waits(&h.app).await;
        let staged = stage_and_await_cached(&h.app, "hpack1080", FileSelection::AllVideos).await;
        assert!(
            matches!(staged, Err(UpgradeSkip::Busy(_))),
            "{:?}",
            staged.err()
        );
        assert!(h.added.lock().unwrap().is_empty(), "nothing is added");
        drop(run);
        assert!(switching.await.unwrap());
    }

    /// Finding 6 of the account move's review: a show visit searches once per episode it may
    /// upgrade, so it checks for a waiting switch before each episode's search, and stops the show
    /// work as a busy provider does.
    #[tokio::test]
    async fn a_show_visit_searches_no_further_episode_once_a_move_is_waiting() {
        let h = show_harness_singleton_720_ep().await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![ep_1080_web_candidate()],
            ..Default::default()
        });
        h.app.connections.scraper.set(Some(scraper.clone()));
        let (run, switching) = a_move_waits(&h.app).await;
        let pass = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(pass.busy, "the show work stops as for a busy provider");
        assert!(scraper.asked().is_empty(), "no episode is searched");
        assert!(h.added.lock().unwrap().is_empty());
        drop(run);
        assert!(switching.await.unwrap());
    }

    /// Finding 6 of the account move's review: the over-ceiling pack correction searches once per
    /// pack, so it checks for a waiting switch before each pack's search.
    #[tokio::test]
    async fn a_pack_correction_searches_no_further_pack_once_a_move_is_waiting() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        let scraper = Arc::new(MockScraper::default());
        h.app.connections.scraper.set(Some(scraper.clone()));
        let owned = vec![(
            h.pack_hash.clone(),
            h.app.store.get_owned(h.pack_hash.clone()).await.unwrap(),
        )];
        let (run, switching) = a_move_waits(&h.app).await;
        let ended = correct_over_ceiling_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &owned,
            &h.group_hashes,
            "tt9",
            Duration::from_secs(0),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(ended, PackCorrection::Busy);
        assert!(scraper.asked().is_empty(), "no pack is searched");
        drop(run);
        assert!(switching.await.unwrap());
    }

    /// Finding 6 of the account move's review: consolidation searches once per scattered season,
    /// so it checks for a waiting switch before each season's search.
    #[tokio::test]
    async fn consolidation_searches_no_further_season_once_a_move_is_waiting() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(scraper.clone(), provider, store.clone());
        let (run, switching) = a_move_waits(&app).await;
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Busy(_))), "{res:?}");
        assert!(scraper.asked().is_empty(), "no season is searched");
        assert!(added.lock().unwrap().is_empty());
        drop(run);
        assert!(switching.await.unwrap());
    }

    #[tokio::test]
    async fn consolidation_never_adopts_a_wrong_language_pack() {
        // English 1080p WEB singles; the only cached full-season pack is a 1080p BluRay tagged
        // Russian (name + 🇷🇺). It passes the tier/resolution gate and, with untagged audio, the
        // probe — but adopting it would delete the English singles, and (a2) would never split it
        // back (the singles are a lower tier). Nothing is staged.
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![RawCandidate {
                    name: "Torrentio\n1080p".into(),
                    description: "S.2019.S01.1080p.BluRay.x265.Rus\n🇷🇺\nRD+".into(),
                    info_hash: "hpack".into(),
                    file_idx: None,
                    file_name: None,
                }],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(added.lock().unwrap().clone(), Vec::<String>::new());
        assert!(deleted.lock().unwrap().is_empty());
        for (e, h) in [(1, "e1"), (2, "e2")] {
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h
            );
        }
    }

    #[tokio::test]
    async fn duplicate_singletons_never_move_a_slot_off_a_copy_adopted_this_tick() {
        // Two owned singletons for S01E01: `a1080` (1080p WEB) and `b720` (720p, holding the slot).
        // `a1080`'s visit adopts the best candidate B (1080p BluRay x265) and repoints the slot to
        // it. `b720`'s visit must then baseline on B — what the slot now serves — so C (1080p BluRay
        // x264: same rank as B, lower score), which beats only `b720`, is never staged and the slot
        // stays on B.
        let store = mem_store().await;
        store
            .put_owned("a1080".into(), ep_record(1, 1, q1080_web()))
            .await
            .unwrap();
        store
            .put_owned("b720".into(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: "b720".into(),
                    file_path: "b720.mkv".into(),
                },
            )
            .await
            .unwrap();
        let single = |hash: &str, tag: &str| {
            (
                RawCandidate {
                    name: "Torrentio\n1080p".into(),
                    description: format!("S.S01E01.1080p.BluRay.{tag}\nRD+"),
                    info_hash: hash.into(),
                    file_idx: Some(0),
                    file_name: Some(format!("S.S01E01.1080p.BluRay.{tag}.mkv")),
                },
                TorrentInfo {
                    id: hash.into(),
                    hash: hash.into(),
                    status: "downloaded".into(),
                    files: vec![TorrentFile {
                        id: 0,
                        path: format!("S.S01E01.1080p.BluRay.{tag}.mkv"),
                        bytes: 2_000_000_000,
                        selected: 1,
                    }],
                    links: vec!["https://cdn/e1".into()],
                    ..Default::default()
                },
            )
        };
        let (b, b_info) = single("hbx265", "x265");
        let (c, c_info) = single("hbx264", "x264");
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let qb = QualitySummary::of(&release::parse(&b), &prefs);
        let qc = QualitySummary::of(&release::parse(&c), &prefs);
        assert!(
            qb.score > qc.score
                && release::quality_rank(Some(&qb)) == release::quality_rank(Some(&qc)),
            "fixture: B and C share a rank, B scores higher"
        );
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                Torrent {
                    id: "ta1080".into(),
                    hash: "a1080".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "tb720".into(),
                    hash: "b720".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            torrent_info_by_id: [("hbx265".to_string(), b_info), ("hbx264".into(), c_info)]
                .into_iter()
                .collect(),
            resolved_url: Some("https://cdn/e1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![b, c],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["a1080".to_string(), "b720".to_string()],
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            added.lock().unwrap().clone(),
            vec!["hbx265".to_string()],
            "only B is staged; C never is"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hbx265",
            "the slot stays on the best copy"
        );
    }

    #[tokio::test]
    async fn singleton_episode_upgrades_to_better_cached_release() {
        // Own S1E1 as a cached 720p singleton; a cached 1080p S1E1 is scrape-available; ceiling 1080.
        let h = show_harness_singleton_720_ep().await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        let sel = h
            .app
            .store
            .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
            .await
            .unwrap();
        assert_eq!(
            sel.hash, h.cand_1080_hash,
            "episode slot repointed to the 1080p release"
        );
        assert!(
            h.app
                .store
                .get_owned(h.old_720_hash.clone())
                .await
                .is_none(),
            "old singleton pruned"
        );
    }

    #[tokio::test]
    async fn singleton_episode_downgrade_respects_flag() {
        // Own S1E1 cached 2160p singleton; ceiling 1080 (default); cached 1080p available.
        let mut h = show_harness_singleton_2160_ep().await;
        // Flag OFF: kept.
        assert!(!h.app.config.get().allow_resolution_downgrade);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            h.app
                .store
                .get_owned(h.old_2160_hash.clone())
                .await
                .is_some(),
            "dry-run keeps 2160p"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_2160_hash,
            "selection unchanged in dry-run"
        );
        // Flag ON: corrected.
        h.set_allow_downgrade(true);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            h.app
                .store
                .get_owned(h.old_2160_hash.clone())
                .await
                .is_none(),
            "flag on prunes 2160p"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash,
            "episode slot repointed to the within-ceiling replacement"
        );
    }

    #[tokio::test]
    async fn per_episode_upgrade_does_not_downgrade_a_served_over_ceiling_slot() {
        // The duplicate state the per-episode downgrade guard protects: own a WITHIN-ceiling 720p
        // singleton for S1E1 AND an OVER-ceiling 2160p pack that also provides S1E1, with the episode
        // slot pointing at the pack. A scraped 1080p upgrade of the singleton is rated
        // `Improvement::Upgrade` (vs the 720p baseline), so absent the guard the per-episode swap
        // would repoint the slot 2160p→1080p — a corrective downgrade with ALLOW_RESOLUTION_DOWNGRADE
        // OFF. The guard must keep the slot on the pack when the flag is off, and only allow the swap
        // when it is on.
        let store = mem_store().await;
        let single_hash = "e720".to_string();
        let pack_hash = "pack2160".to_string();
        store
            .put_owned(single_hash.clone(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        let pack_rec = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt9".into(),
                tmdb_id: SHOW_TMDB,
                kind: MediaKind::Series,
                season: Some(1),
                episode: Some(1),
                original_language: Some("eng".into()),
                spoken_languages: Some(vec![]),
                metadata: show_meta(),
            },
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1), (1, 2)],
            quality: Some(q2160_remux()),
        };
        store.put_owned(pack_hash.clone(), pack_rec).await.unwrap();
        // The episode slot serves the OVER-ceiling pack, not the singleton.
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: "S.S01E01.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 2),
                SelectionEntry {
                    hash: pack_hash.clone(),
                    file_path: "S.S01E02.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();

        let cand = ep_1080_web_candidate();
        let cand_hash = cand.info_hash.clone();
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                Torrent {
                    id: "told720".into(),
                    hash: single_hash.clone(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                Torrent {
                    id: "tpack2160".into(),
                    hash: pack_hash.clone(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
            ],
            add_magnet: Some(AddMagnetResponse {
                id: "tep1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tep1080".into(),
                hash: cand_hash.clone(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "S.S01E01.1080p.WEB-DL.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/ep1080".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/ep1080".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let group_hashes = vec![single_hash.clone(), pack_hash.clone()];

        // Flag OFF (default): the guard keeps the slot on the over-ceiling pack.
        assert!(!app.config.get().allow_resolution_downgrade);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            pack_hash,
            "flag off: the per-episode swap must NOT repoint the slot off the served over-ceiling pack"
        );

        // Flag ON: the guard steps aside and the per-episode upgrade proceeds.
        {
            let mut cfg = (*app.config.get()).clone();
            cfg.allow_resolution_downgrade = true;
            app.config.set(cfg);
        }
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            cand_hash,
            "flag on: the per-episode upgrade repoints the slot to the within-ceiling replacement"
        );
    }

    #[tokio::test]
    async fn over_ceiling_pack_with_no_conforming_candidate_is_kept() {
        // Own a cached 2160p full-season pack; ceiling 1080; scraper returns NO within-ceiling pack.
        let mut h = show_harness_pack_2160_no_candidate().await;
        h.set_allow_downgrade(true);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            h.app.store.get_owned(h.pack_hash.clone()).await.is_some(),
            "sole over-ceiling pack kept when no conforming replacement exists"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.pack_hash,
            "selection unchanged — nothing to repoint to"
        );
    }

    #[tokio::test]
    async fn over_ceiling_pack_corrected_to_within_ceiling_replacement() {
        // Own a cached 2160p full-season pack (S01E01+E02); ceiling 1080; flag ON; the scraper
        // offers a cached within-ceiling 1080p full-season pack covering the SAME episodes. The
        // over-ceiling pack must be replaced: both episode slots repointed to the new pack, the old
        // pack pruned. This is the destructive SUCCESS path — the most impactful new behaviour.
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;

        // Both episode slots repointed to the within-ceiling replacement.
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash,
            "E01 slot repointed to the within-ceiling pack"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 2))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash,
            "E02 slot repointed to the within-ceiling pack"
        );
        // Old over-ceiling pack pruned from owned.
        assert!(
            h.app.store.get_owned(h.pack_hash.clone()).await.is_none(),
            "old over-ceiling pack pruned"
        );
        // New within-ceiling pack recorded owned, covering the full owned episode set.
        let new_rec = h
            .app
            .store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .expect("within-ceiling replacement recorded owned");
        assert!(
            new_rec.provides.contains(&(1, 1)) && new_rec.provides.contains(&(1, 2)),
            "replacement provides the full owned episode set: {:?}",
            new_rec.provides
        );
    }

    /// Rebuild a harness's app around an UNVERIFIABLE prober (probe `Accept`), keeping its scraper,
    /// provider, store and downgrade flag.
    fn with_unverifiable_prober(app: &AppState) -> AppState {
        let rebuilt = app_with_prober(
            app.scraper.clone(),
            app.provider.clone(),
            app.store.clone(),
            unverifiable_prober(),
        );
        let mut cfg = (*rebuilt.config.get()).clone();
        cfg.allow_resolution_downgrade = app.config.get().allow_resolution_downgrade;
        rebuilt.config.set(cfg);
        rebuilt
    }

    /// Rebuild a harness's app around `scraper` and `provider`, keeping its store and downgrade
    /// flag (a passing prober).
    fn with_scraper_and_provider(
        app: &AppState,
        scraper: Arc<dyn Scraper>,
        provider: Arc<dyn DebridProvider>,
    ) -> AppState {
        let rebuilt = app_with(scraper, provider, app.store.clone());
        let mut cfg = (*rebuilt.config.get()).clone();
        cfg.allow_resolution_downgrade = app.config.get().allow_resolution_downgrade;
        rebuilt.config.set(cfg);
        rebuilt
    }

    /// The per-episode staging head ([`stage_and_await_cached`]) never adopts a release the provider
    /// still reports downloading: the candidate is deleted by its add id, never recorded, and the
    /// owned singleton and its slot are kept.
    #[tokio::test(start_paused = true)]
    async fn an_episode_candidate_that_is_not_cached_is_discarded() {
        let h = show_harness_singleton_720_ep().await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "told720".into(),
                hash: h.old_720_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet: Some(AddMagnetResponse {
                id: "tep1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tep1080".into(),
                hash: h.cand_1080_hash.clone(),
                status: "downloading".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "S.S01E01.1080p.WEB-DL.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/ep1080".into()),
            added: added.clone(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = with_scraper_and_provider(&h.app, h.app.scraper.clone(), provider);
        let pass = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(!pass.deferred && !pass.busy);
        assert_eq!(*added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
        assert_eq!(*deleted.lock().unwrap(), vec!["tep1080".to_string()]);
        assert!(app
            .store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .is_none());
        assert!(app
            .store
            .authoritative_meta(h.cand_1080_hash.clone())
            .await
            .is_none());
        assert!(app.store.get_owned(h.old_720_hash.clone()).await.is_some());
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_720_hash
        );
        assert!(app.store.all_staging_intents().await.is_empty());
    }

    /// A busy provider (TorBox queued the add) stops phase (a2) at its first staging add: the next
    /// pack-served episode is not staged, and the visit reports the provider busy.
    #[tokio::test]
    async fn a_busy_provider_stops_the_pack_served_phase() {
        let f = pack_fixture_with(
            &[(1, q1080_web()), (2, q1080_web())],
            &[1, 2, 3, 4],
            &[3, 4],
            q_sd_web_unverified(),
            vec![
                (3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL")),
                (4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL")),
            ],
            PackOpts {
                busy: true,
                ..Default::default()
            },
        )
        .await;
        let pass = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(pass.busy, "the visit reports the provider busy");
        assert_eq!(*f.added.lock().unwrap(), vec!["hy3".to_string()]);
        assert!(f.deleted.lock().unwrap().is_empty());
        assert_eq!(slot_hash(&f.store, 3).await, PACK);
        assert_eq!(slot_hash(&f.store, 4).await, PACK);
    }

    /// A second cached within-ceiling replacement pack for the over-ceiling S01 pack (WEB, below the
    /// harness's BluRay one).
    fn second_1080_pack_candidate() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.WEB-DL.x265\nRD+".into(),
            info_hash: "hpack1080b".into(),
            file_idx: None,
            file_name: None,
        }
    }

    /// A busy provider stops over-ceiling pack correction at its first staging add: the next
    /// replacement pack is not staged, and the visit reports the provider busy.
    #[tokio::test]
    async fn a_busy_provider_stops_pack_correction() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "tpack2160".into(),
                hash: h.pack_hash.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet_busy: true,
            added: added.clone(),
            deleted: h.deleted.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![
                show_harness_pack_candidate(&h),
                second_1080_pack_candidate(),
            ],
            ..Default::default()
        });
        let app = with_scraper_and_provider(&h.app, scraper, provider);
        let pass = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(pass.busy, "the visit reports the provider busy");
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "one add met the busy provider"
        );
        assert!(h.deleted.lock().unwrap().is_empty(), "the pack is kept");
        assert!(app.store.get_owned(h.pack_hash.clone()).await.is_some());
    }

    /// The harness's replacement-pack candidate ([`show_harness_pack_2160_with_1080_candidate`]).
    fn show_harness_pack_candidate(h: &ShowUpgradeHarness) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
            info_hash: h.cand_1080_hash.clone(),
            file_idx: None,
            file_name: None,
        }
    }

    /// A busy provider stops consolidation at its first pack's staging add: the next pack is not
    /// staged, and consolidation returns `Busy` so the pass ends.
    #[tokio::test]
    async fn a_busy_provider_stops_consolidation() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let mut second = season_pack_candidate();
        second.description = "S.2019.S01.1080p.WEB-DL.x265\nRD+".into();
        second.info_hash = "hpack2".into();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet_busy: true,
            added: added.clone(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate(), second],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Busy(_))), "{res:?}");
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "one add met the busy provider"
        );
        assert!(deleted.lock().unwrap().is_empty());
        assert!(store.get_owned("e1".into()).await.is_some());
        assert!(store.get_owned("e2".into()).await.is_some());
    }

    #[tokio::test]
    async fn episode_upgrade_rejects_unverifiable_staged_candidate() {
        // Per-episode staging adopts only a probe `Pass`: a better 1080p single whose tracks can't be
        // checked leaves the 720p episode in place, unblacklisted.
        let h = show_harness_singleton_720_ep().await;
        let app = with_unverifiable_prober(&h.app);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_720_hash,
            "episode slot must not move to an unverifiable release"
        );
        assert!(app.store.get_owned(h.old_720_hash.clone()).await.is_some());
        assert!(app
            .store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .is_none());
        assert!(
            !app.store
                .is_blacklisted(MediaKind::Series, h.tmdb, h.cand_1080_hash.clone())
                .await
        );
        let d = h.deleted.lock().unwrap().clone();
        assert!(
            d.contains(&"tep1080".to_string()),
            "the staged torrent must be deleted: {d:?}"
        );
        assert!(
            !d.contains(&"told720".to_string()),
            "the current torrent must not be pruned: {d:?}"
        );
    }

    #[tokio::test]
    async fn over_ceiling_pack_correction_rejects_unverifiable_replacement() {
        // Pack correction adopts only a probe `Pass`: the over-ceiling pack is kept (sole copy) when
        // the only conforming replacement's tracks can't be checked.
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        let app = with_unverifiable_prober(&h.app);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        for e in [1, 2] {
            assert_eq!(
                app.store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h.pack_hash,
                "E0{e} slot must stay on the over-ceiling pack"
            );
        }
        assert!(app.store.get_owned(h.pack_hash.clone()).await.is_some());
        assert!(app
            .store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .is_none());
        assert!(
            !app.store
                .is_blacklisted(MediaKind::Series, h.tmdb, h.cand_1080_hash.clone())
                .await
        );
        let d = h.deleted.lock().unwrap().clone();
        assert!(
            d.contains(&"tpack1080".to_string()),
            "the staged replacement must be deleted: {d:?}"
        );
        assert!(
            !d.contains(&"tpack2160".to_string()),
            "the over-ceiling pack must not be pruned: {d:?}"
        );
    }

    #[tokio::test]
    async fn consolidation_rejects_unverifiable_pack() {
        // Consolidation adopts only a probe `Pass`: a full-season pack whose tracks can't be checked
        // is dropped and the scattered (checked) episodes keep their selections.
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with_prober(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            unverifiable_prober(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "evaluated to completion: {res:?}");
        assert!(store.get_owned("hpack".into()).await.is_none());
        for (e, h) in [(1, "e1"), (2, "e2")] {
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h
            );
            assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
        }
        let d = deleted.lock().unwrap().clone();
        assert!(d.contains(&"tpack".to_string()), "staged pack dropped");
        assert!(!d.contains(&"te1".to_string()) && !d.contains(&"te2".to_string()));
        assert!(
            !store
                .is_blacklisted(MediaKind::Series, SHOW_TMDB, "hpack".into())
                .await
        );
    }

    /// Only a read of a copy the episode swap changes holds it back: a read elsewhere doesn't.
    #[tokio::test]
    async fn a_read_of_another_torrent_does_not_defer_an_episode_swap() {
        let h = show_harness_singleton_720_ep().await;
        h.app.read_activity.touch("hsomeotherfilm").await;

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(60),
        )
        .await
        .deferred;

        assert!(!deferred);
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash
        );
    }

    #[tokio::test]
    async fn a_read_of_the_episode_copy_defers_show_upgrade_leaving_state_unchanged() {
        // A singleton episode WITH a valid better cached candidate, but its copy is being read. The
        // per-episode read check must bail and SIGNAL deferral (`deferred`) so `try_upgrade_show`
        // returns `Deferred` and `run_upgrade_once` leaves the round-robin cursor unstamped —
        // nothing swapped/pruned. Asserted directly on the core `upgrade_show_episodes_and_packs`
        // (`deferred` + zero store mutations); the `try_upgrade_show` wrapper, whose
        // `if deferred { Err(Deferred) }` is straight-line logic over this flag, is covered offline
        // by the `canned_aired` tests (e.g. `a_show_being_read_skips_consolidation_and_defers`).
        let h = show_harness_singleton_720_ep().await;
        // A player is reading the episode copy the swap would replace (a 60s window then reports
        // it in use).
        h.app.read_activity.touch(&h.old_720_hash).await;

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(60),
        )
        .await
        .deferred;

        assert!(
            deferred,
            "a read of the episode copy must defer the per-episode phase (cursor left unstamped upstream)"
        );
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_720_hash,
            "selection unchanged while deferred"
        );
        assert!(
            h.app
                .store
                .get_owned(h.old_720_hash.clone())
                .await
                .is_some(),
            "old owned record still present (nothing pruned)"
        );
        assert!(
            h.app
                .store
                .get_owned(h.cand_1080_hash.clone())
                .await
                .is_none(),
            "candidate not staged/recorded while deferred"
        );
    }

    /// Symmetric to the movie path's `movie_with_unknown_quality_is_upgraded_and_converges`: an owned
    /// singleton episode of UNKNOWN quality — none recorded, or an untagged axis (even with a higher
    /// score than the candidate) — is the lowest quality, so a known cached candidate replaces it.
    #[tokio::test]
    async fn unknown_quality_singleton_episode_is_upgraded() {
        for current in [
            None,
            Some(QualitySummary {
                cached: true,
                source_tier: 0,
                resolution: 1080,
                score: 9_999_999,
                unverified: false,
            }),
        ] {
            let h = show_harness_singleton_720_ep().await;
            let rec = TitleCopy {
                quality: current.clone(),
                ..ep_record(1, 1, q720_web())
            };
            h.app
                .store
                .put_owned(h.old_720_hash.clone(), rec)
                .await
                .unwrap();
            let deferred = upgrade_show_episodes_and_packs(
                &UpgradePass::new(&h.app),
                h.tmdb,
                &h.group_hashes,
                Duration::from_secs(0),
            )
            .await
            .deferred;
            assert!(!deferred);
            assert_eq!(
                h.app
                    .store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                    .await
                    .unwrap()
                    .hash,
                h.cand_1080_hash,
                "{current:?}: slot repointed to the known release"
            );
            assert!(
                h.app
                    .store
                    .get_owned(h.old_720_hash.clone())
                    .await
                    .is_none(),
                "{current:?}: unknown singleton pruned"
            );
        }
    }

    /// Phase (a) repoints the episode slot to what it adopts, so it must judge candidates against
    /// what the slot SERVES, not only the singleton's own quality: a singleton (unknown, or a known
    /// but worse one) whose episode is served by a better owned pack must not move the slot from the
    /// pack to a candidate that beats the singleton but not the pack (here 1080p WEB over a 1080p
    /// BluRay pack — a tier drop, plus an extra torrent).
    #[tokio::test]
    async fn singleton_upgrade_never_repoints_a_slot_served_by_a_better_pack() {
        for single in [None, Some(q720_web())] {
            let mut h = show_harness_singleton_720_ep().await;
            h.app
                .store
                .put_owned(
                    h.old_720_hash.clone(),
                    TitleCopy {
                        quality: single.clone(),
                        ..ep_record(1, 1, q720_web())
                    },
                )
                .await
                .unwrap();
            let pack = "pk".to_string();
            h.app
                .store
                .put_owned(
                    pack.clone(),
                    TitleCopy {
                        provides: vec![(1, 1), (1, 2)],
                        ..ep_record(1, 1, q1080_bluray())
                    },
                )
                .await
                .unwrap();
            h.app
                .store
                .put_selection(
                    crate::store::episode_slot(h.tmdb, 1, 1),
                    SelectionEntry {
                        hash: pack.clone(),
                        file_path: "S.S01E01.1080p.BluRay.mkv".into(),
                    },
                )
                .await
                .unwrap();
            h.group_hashes = vec![h.old_720_hash.clone(), pack.clone()];
            let deferred = upgrade_show_episodes_and_packs(
                &UpgradePass::new(&h.app),
                h.tmdb,
                &h.group_hashes,
                Duration::from_secs(0),
            )
            .await
            .deferred;
            assert!(!deferred);
            assert_eq!(
                h.app
                    .store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                    .await
                    .unwrap()
                    .hash,
                pack,
                "{single:?}: the slot stays on the better pack"
            );
            assert!(
                h.added.lock().unwrap().is_empty(),
                "{single:?}: nothing staged — the candidate is no better than what is served"
            );

            // Control: a candidate that beats the pack too (1080p REMUX) is still adopted.
            let remux = ep_1080_remux_candidate();
            let app = app_with(
                Arc::new(MockScraper {
                    candidates: vec![remux.clone()],
                    ..Default::default()
                }),
                h.app.provider.clone(),
                h.app.store.clone(),
            );
            assert!(
                !upgrade_show_episodes_and_packs(
                    &UpgradePass::new(&app),
                    h.tmdb,
                    &h.group_hashes,
                    Duration::from_secs(0)
                )
                .await
                .deferred
            );
            assert_eq!(
                app.store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                    .await
                    .unwrap()
                    .hash,
                remux.info_hash,
                "{single:?}: a candidate better than the served pack is adopted"
            );
        }
    }

    /// A pack with NO recorded quality serving an episode is the lowest quality too: phase (a2)
    /// splits the served episode off to a known cached single.
    #[tokio::test]
    async fn pack_served_episode_of_an_unknown_quality_pack_is_upgraded() {
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "720p", "720p.HDTV"))],
            false,
        )
        .await;
        let pack = f.store.get_owned(PACK.into()).await.unwrap();
        f.store
            .put_owned(
                PACK.into(),
                TitleCopy {
                    quality: None,
                    ..pack
                },
            )
            .await
            .unwrap();
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(
            slot_hash(&f.store, 4).await,
            "hy4",
            "E4 repointed to the known single"
        );
    }

    /// Owns S1E1 as a cached 720p singleton; the scrape's top-scored candidate resolves to a pack
    /// whose files are S01E02 only (lacks the target episode E1 → `NoChange`), and the next-best is
    /// a clean S01E01 1080p release. The per-episode loop must fall through the wrong candidate and
    /// adopt the good one within the same tick.
    #[tokio::test]
    async fn episode_upgrade_falls_through_missing_episode_to_next_candidate() {
        let store = mem_store().await;
        let old = "eold720".to_string();
        store
            .put_owned(old.clone(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: old.clone(),
                    file_path: "old.S01E01.720p.mkv".into(),
                },
            )
            .await
            .unwrap();

        let wrong = RawCandidate {
            name: "Show.S01E02.1080p.REMUX".into(),
            description: "REMUX\nRD+".into(),
            info_hash: "hwrong".into(),
            file_idx: None,
            file_name: None,
        }; // higher score, wrong episode
        let good = RawCandidate {
            name: "Show.S01E01.1080p.WEB".into(),
            description: "WEB\nRD+".into(),
            info_hash: "hgood".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![wrong.clone(), good.clone()],
            ..Default::default()
        });

        let mut by_id = std::collections::HashMap::new();
        by_id.insert(
            "hwrong".to_string(),
            TorrentInfo {
                id: "hwrong".into(),
                hash: "hwrong".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Show.S01E02.1080p.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/w0".into()],
                ..Default::default()
            },
        );
        by_id.insert(
            "hgood".to_string(),
            TorrentInfo {
                id: "hgood".into(),
                hash: "hgood".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Show.S01E01.1080p.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/g0".into()],
                ..Default::default()
            },
        );

        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "eold720".into(),
                hash: old.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            torrent_info_by_id: by_id,
            resolved_url: Some("https://cdn/g0".into()),
            deleted: Arc::new(std::sync::Mutex::new(Vec::new())),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            std::slice::from_ref(&old),
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred, "adopting a candidate is not a deferral");
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hgood",
            "episode slot repointed to the correct-episode candidate"
        );
        assert!(
            app.store.get_owned("eold720".into()).await.is_none(),
            "old singleton pruned"
        );
    }

    #[tokio::test]
    async fn per_episode_upgrade_rejects_multi_episode_pack() {
        // A per-episode upgrade must NOT adopt a single-season MULTI-episode pack that merely
        // CONTAINS the target episode: it would be recorded with provides=[(season, episode)] —
        // truncating the pack's real episode set, hiding its other episodes (re-acquired as
        // duplicate singletons) and reintroducing the season-pack churn `provides` prevents. The
        // pack is left to the consolidation path; the per-episode slot must stay unchanged.
        let store = mem_store().await;
        let old = "eold720".to_string();
        store
            .put_owned(old.clone(), ep_record(1, 5, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 5),
                SelectionEntry {
                    hash: old.clone(),
                    file_path: "old.S01E05.720p.mkv".into(),
                },
            )
            .await
            .unwrap();

        // The ONLY candidate is a single-season 1080p pack that contains E05 AND E06 (higher score
        // than the owned 720p). Before the fix it was adopted with a truncated provides=[(1,5)].
        let pack = RawCandidate {
            name: "Show.S01.1080p.WEB".into(),
            description: "WEB\nRD+".into(),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![pack.clone()],
            ..Default::default()
        });

        let mut by_id = std::collections::HashMap::new();
        by_id.insert(
            "hpack".to_string(),
            TorrentInfo {
                id: "hpack".into(),
                hash: "hpack".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "Show.S01E05.1080p.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "Show.S01E06.1080p.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/p0".into(), "https://cdn/p1".into()],
                ..Default::default()
            },
        );

        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "eold720".into(),
                hash: old.clone(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            torrent_info_by_id: by_id,
            resolved_url: Some("https://cdn/p0".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            std::slice::from_ref(&old),
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred, "rejecting a pack is not a deferral");
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 5))
                .await
                .unwrap()
                .hash,
            old,
            "E05 slot must stay on the singleton; a multi-episode pack is not a per-episode candidate"
        );
        assert!(
            app.store.get_owned("hpack".into()).await.is_none(),
            "multi-episode pack must not be adopted (would truncate provides to [(1,5)])"
        );
        assert!(
            app.store.get_owned("eold720".into()).await.is_some(),
            "old singleton kept — nothing better was adopted"
        );
    }

    #[tokio::test]
    async fn per_episode_upgrade_propagates_apply_upgrade_defer() {
        // The per-episode loop once discarded apply_upgrade's result. If the prune listing is
        // unavailable (or a copy the swap changes starts being read) AFTER staging, apply_upgrade
        // rolls back and returns Deferred — the loop must PROPAGATE that (`deferred` → round-robin
        // cursor left unstamped, reconsidered next tick), not swallow it and log a false
        // "swapped". Force the deferral deterministically via a listing-fetch failure (fetched
        // only after staging).
        let store = mem_store().await;
        let old = "e1old720".to_string();
        store
            .put_owned(old.clone(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: old.clone(),
                    file_path: "old.S01E01.720p.mkv".into(),
                },
            )
            .await
            .unwrap();

        let cand = RawCandidate {
            name: "Show.S01E01.1080p.WEB".into(),
            description: "WEB\nRD+".into(),
            info_hash: "hnew1080".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            // Call 1 = the pre-add presence check; call 2 = the post-stage prune listing → fail it
            // there, so apply_upgrade defers.
            fail_get_torrents_after: Some(1),
            add_magnet: Some(AddMagnetResponse {
                id: "tnew1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tnew1080".into(),
                hash: "hnew1080".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "Show.S01E01.1080p.mkv".into(),
                    bytes: 2_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/n0".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/n0".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            std::slice::from_ref(&old),
            Duration::from_secs(0),
        )
        .await
        .deferred;

        assert!(
            deferred,
            "apply_upgrade Deferred on the per-episode path must propagate (cursor left unstamped)"
        );
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            old,
            "selection unchanged after apply_upgrade rollback"
        );
        assert!(
            app.store.get_owned("e1old720".into()).await.is_some(),
            "old singleton kept"
        );
        assert!(
            app.store.get_owned("hnew1080".into()).await.is_none(),
            "staged candidate not recorded (rolled back)"
        );
        assert!(
            deleted.lock().unwrap().contains(&"tnew1080".to_string()),
            "staged torrent dropped on rollback"
        );
    }

    #[tokio::test]
    async fn over_ceiling_pack_correction_propagates_apply_upgrade_defer() {
        // correct_over_ceiling_packs once discarded apply_upgrade's result the same way. On a
        // post-staging Deferred it must return true (propagate the defer, leave the cursor unstamped
        // and the over-ceiling pack intact for a retry) rather than log a false "pack corrected".
        let store = mem_store().await;
        let pack_hash = "pack2160".to_string();
        let rec = TitleCopy {
            request: AcquireRequest {
                imdb_id: "tt9".into(),
                tmdb_id: SHOW_TMDB,
                kind: MediaKind::Series,
                season: Some(1),
                episode: Some(1),
                original_language: Some("eng".into()),
                spoken_languages: Some(vec![]),
                metadata: show_meta(),
            },
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![(1, 1), (1, 2)],
            quality: Some(q2160_remux()),
        };
        store.put_owned(pack_hash.clone(), rec).await.unwrap();
        for (s, e, path) in [
            (1u32, 1u32, "S.S01E01.2160p.mkv"),
            (1, 2, "S.S01E02.2160p.mkv"),
        ] {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, s, e),
                    SelectionEntry {
                        hash: pack_hash.clone(),
                        file_path: path.into(),
                    },
                )
                .await
                .unwrap();
        }

        let cand = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
            info_hash: "hpack1080".into(),
            file_idx: None,
            file_name: None,
        };
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            // Call 1 = the pre-add presence check; call 2 = the post-stage prune listing → fail it
            // there, so apply_upgrade defers.
            fail_get_torrents_after: Some(1),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack1080".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tpack1080".into(),
                hash: "hpack1080".into(),
                status: "downloaded".into(),
                files: vec![
                    TorrentFile {
                        id: 0,
                        path: "S.S01E01.1080p.BluRay.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                    TorrentFile {
                        id: 1,
                        path: "S.S01E02.1080p.BluRay.mkv".into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    },
                ],
                links: vec!["https://cdn/np1".into(), "https://cdn/np2".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/np1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = {
            let a = app_with(scraper, provider, store.clone());
            let mut cfg = (*a.config.get()).clone();
            cfg.allow_resolution_downgrade = true; // permit the corrective downgrade
            a.config.set(cfg);
            a
        };

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            std::slice::from_ref(&pack_hash),
            Duration::from_secs(0),
        )
        .await
        .deferred;

        assert!(
            deferred,
            "apply_upgrade Deferred during pack correction must propagate (cursor left unstamped)"
        );
        assert!(
            app.store.get_owned(pack_hash.clone()).await.is_some(),
            "over-ceiling pack kept intact for retry (rollback)"
        );
        assert!(
            app.store.get_owned("hpack1080".into()).await.is_none(),
            "staged replacement not recorded (rolled back)"
        );
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            pack_hash,
            "E01 slot unchanged after rollback"
        );
    }

    // ── pack-served episode upgrade tests (phase a2) ──────────────────────────────────────────

    fn served(entries: &[(u32, &str)]) -> std::collections::HashMap<(u32, u32), String> {
        entries
            .iter()
            .map(|(e, h)| ((1, *e), h.to_string()))
            .collect()
    }
    const PACK_E1_E4: [(u32, u32); 4] = [(1, 1), (1, 2), (1, 3), (1, 4)];

    #[test]
    fn pack_prunable_when_last_served_episode_moves_and_rest_covered() {
        assert!(pack_prunable_after_repoint(
            "pack",
            &PACK_E1_E4,
            (1, 4),
            &served(&[(1, "s1"), (2, "s2"), (3, "s3"), (4, "pack")]),
            &PACK_E1_E4,
        ));
    }

    #[test]
    fn pack_kept_while_it_still_serves_another_episode() {
        assert!(!pack_prunable_after_repoint(
            "pack",
            &PACK_E1_E4,
            (1, 4),
            &served(&[(1, "s1"), (2, "s2"), (3, "pack"), (4, "pack")]),
            &PACK_E1_E4,
        ));
    }

    #[test]
    fn pack_kept_when_an_unserved_episode_is_not_covered_elsewhere() {
        assert!(!pack_prunable_after_repoint(
            "pack",
            &PACK_E1_E4,
            (1, 4),
            &served(&[(1, "s1"), (3, "s3"), (4, "pack")]),
            &[(1, 1), (1, 3), (1, 4)],
        ));
    }

    #[tokio::test]
    async fn pack_prune_counts_only_present_or_just_adopted_coverage() {
        let plan = |adopted: &[&str]| PackPrune {
            tmdb_id: SHOW_TMDB,
            hash: "pack".into(),
            provides: PACK_E1_E4.to_vec(),
            repointed: (1, 4),
            served_by: served(&[(1, "s1"), (2, "s2"), (3, "s3"), (4, "pack")]),
            others: (1..=3u32)
                .map(|e| (format!("s{e}"), vec![(1, e)]))
                .collect(),
            adopted: adopted.iter().map(|h| h.to_string()).collect(),
        };
        let listing = |hashes: &[&str]| -> Vec<Torrent> {
            hashes
                .iter()
                .map(|h| Torrent {
                    id: format!("t{h}"),
                    hash: h.to_string(),
                    ..Default::default()
                })
                .collect()
        };
        assert_eq!(
            plan(&[]).resolve(&listing(&["s1", "S2", "s3", "pack"])),
            vec!["pack".to_string()],
            "every covering copy present (hash match is case-insensitive) → prune"
        );
        assert!(
            plan(&[])
                .resolve(&listing(&["s1", "s3", "pack"]))
                .is_empty(),
            "s2 lapsed off the provider → the pack is the only present holder of E2 → keep"
        );
        assert_eq!(
            plan(&["S2"]).resolve(&listing(&["s1", "s3", "pack"])),
            vec!["pack".to_string()],
            "s2 adopted earlier this tick counts as present even before the listing shows it"
        );
        let app = app_with(
            Arc::new(MockScraper::default()),
            Arc::new(MockProvider::default()),
            Store::in_memory(),
        );
        assert_eq!(
            PrunePlan::Replaced(ReplacedPrune {
                title: (MediaType::Show, SHOW_TMDB),
                replaced: vec!["x".into()],
                config: app.config.get(),
            })
            .resolve(&app, &[])
            .await,
            vec!["x".to_string()],
            "a replaced torrent no record keeps is pruned, whatever the listing"
        );
    }

    /// Every `(season, episode)` an [`EpisodeScraper`] was asked for, in call order.
    type ScrapeLog = Arc<std::sync::Mutex<Vec<(Option<u32>, Option<u32>)>>>;

    /// A scraper scripted per requested episode that records every `(season, episode)` it is asked
    /// for, so a test can pin exactly which scrapes a phase issued (and how many).
    struct EpisodeScraper {
        by_episode: std::collections::HashMap<u32, Vec<RawCandidate>>,
        calls: ScrapeLog,
    }
    #[async_trait]
    impl Scraper for EpisodeScraper {
        async fn find(
            &self,
            _i: &str,
            _k: MediaKind,
            season: Option<u32>,
            episode: Option<u32>,
        ) -> Result<Vec<RawCandidate>, crate::error::AppError> {
            self.calls.lock().unwrap().push((season, episode));
            Ok(episode
                .and_then(|e| self.by_episode.get(&e).cloned())
                .unwrap_or_default())
        }
    }

    /// The SD pack's quality: an SD (`resolution: 0`) WEB release whose tracks could never be checked
    /// (a `.avi`), so `unverified`.
    fn q_sd_web_unverified() -> QualitySummary {
        QualitySummary {
            cached: true,
            source_tier: 3_000,
            resolution: 0,
            score: 1,
            unverified: true,
        }
    }

    /// A cached true-singleton S01E`episode` candidate tagged `tag` (e.g. `1080p.WEB-DL`).
    fn single_candidate(episode: u32, hash: &str, res_label: &str, tag: &str) -> RawCandidate {
        RawCandidate {
            name: format!("Torrentio\n{res_label}"),
            description: format!("S.S01E{episode:02}.{tag}.x265\nRD+"),
            info_hash: hash.into(),
            file_idx: Some(0),
            file_name: Some(format!("S.S01E{episode:02}.{tag}.mkv")),
        }
    }

    const PACK: &str = "ypack";

    struct PackFixture {
        app: AppState,
        store: Store,
        deleted: Arc<std::sync::Mutex<Vec<String>>>,
        /// Every infohash `add_magnet` was called with (i.e. every staged candidate), in order.
        added: Arc<std::sync::Mutex<Vec<String>>>,
        calls: ScrapeLog,
        group_hashes: Vec<String>,
    }

    /// The staged `TorrentInfo` for a single-file candidate: cached, one selected file named after
    /// the candidate's `file_name`, its torrent id == its infohash (the mock's per-candidate mode).
    fn single_file_info(cand: &RawCandidate) -> TorrentInfo {
        TorrentInfo {
            id: cand.info_hash.clone(),
            hash: cand.info_hash.clone(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: cand.file_name.clone().unwrap(),
                bytes: 2_000_000_000,
                selected: 1,
            }],
            links: vec![format!("https://cdn/{}", cand.info_hash)],
            ..Default::default()
        }
    }

    /// Extra knobs for [`pack_fixture_with`] beyond the common [`pack_fixture`] shape.
    #[derive(Default)]
    struct PackOpts {
        /// Make the post-stage prune listing fail (forcing `apply_upgrade` to defer).
        fail_listing: bool,
        /// Owned hashes left OUT of the provider listing: still owned + selected, but their torrent
        /// has lapsed off the provider (a `Verified`-but-absent record).
        absent: Vec<String>,
        /// Staged `TorrentInfo` overrides keyed by their id/infohash (e.g. a candidate that resolves
        /// to a multi-episode pack rather than the default single file).
        infos: Vec<TorrentInfo>,
        /// Serve the account listing through a [`LiveListingProvider`], so it reflects every add and
        /// delete (a pruned pack leaves the listing and can be re-staged, as on a real account).
        live_listing: bool,
        /// Every staging add finds the provider busy (TorBox queued it).
        busy: bool,
    }

    /// A provider whose `get_torrents` reflects `add_magnet` and `delete_torrent`, as a real account
    /// does: a staged candidate appears in the listing and a deleted torrent leaves it. (A plain
    /// [`MockProvider`] serves a static listing, so a pruned torrent stays "present" and the staging
    /// guard never lets it be re-staged.) Everything else — the add/delete logs, per-id
    /// `TorrentInfo`s, failure injection — is the wrapped mock's; `get_torrents` still calls the mock
    /// first so its listing-failure knobs keep working.
    #[derive(Debug)]
    struct LiveListingProvider {
        inner: MockProvider,
        listing: std::sync::Mutex<Vec<Torrent>>,
    }
    #[async_trait]
    impl DebridProvider for LiveListingProvider {
        fn name(&self) -> &'static str {
            "live-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await?;
            Ok(self.listing.lock().unwrap().clone())
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            let added = self.inner.add_magnet(magnet).await?;
            let hash = magnet.rsplit("urn:btih:").next().unwrap_or("").to_string();
            let mut listing = self.listing.lock().unwrap();
            if !listing.iter().any(|t| t.id == added.id) {
                listing.push(Torrent {
                    id: added.id.clone(),
                    hash,
                    status: "downloaded".into(),
                    ..Default::default()
                });
            }
            Ok(added)
        }
        async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(id, file_ids).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await?;
            self.listing.lock().unwrap().retain(|t| t.id != id);
            Ok(())
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.inner.invalidate(loc).await
        }
    }

    /// Seed a show group: singletons `s{e}` (Verified, quality per entry) for each of `singles`,
    /// each serving its own slot unless the pack serves it, plus the multi-episode pack [`PACK`]
    /// (`pack_q`) providing `pack_provides` and serving the slots in `pack_serves`. The scraper
    /// offers each `(episode, candidate)` in `offers` for that episode only; the provider lists every
    /// owned torrent (`t<hash>`, so a prune can delete it) and stages each offered candidate under its
    /// own infohash as a cached single-file torrent. `fail_listing` makes the post-stage prune
    /// listing fail (forcing `apply_upgrade` to defer).
    async fn pack_fixture(
        singles: &[(u32, QualitySummary)],
        pack_provides: &[u32],
        pack_serves: &[u32],
        pack_q: QualitySummary,
        offers: Vec<(u32, RawCandidate)>,
        fail_listing: bool,
    ) -> PackFixture {
        pack_fixture_with(
            singles,
            pack_provides,
            pack_serves,
            pack_q,
            offers,
            PackOpts {
                fail_listing,
                ..Default::default()
            },
        )
        .await
    }

    /// [`pack_fixture`] with the extra [`PackOpts`] knobs.
    async fn pack_fixture_with(
        singles: &[(u32, QualitySummary)],
        pack_provides: &[u32],
        pack_serves: &[u32],
        pack_q: QualitySummary,
        offers: Vec<(u32, RawCandidate)>,
        opts: PackOpts,
    ) -> PackFixture {
        let store = mem_store().await;
        let mut torrents = Vec::new();
        let mut group_hashes = Vec::new();
        for (e, q) in singles {
            let h = format!("s{e}");
            store
                .put_owned(h.clone(), ep_record(1, *e, q.clone()))
                .await
                .unwrap();
            if !pack_serves.contains(e) {
                store
                    .put_selection(
                        crate::store::episode_slot(SHOW_TMDB, 1, *e),
                        SelectionEntry {
                            hash: h.clone(),
                            file_path: format!("{h}.mkv"),
                        },
                    )
                    .await
                    .unwrap();
            }
            if !opts.absent.contains(&h) {
                torrents.push(Torrent {
                    id: format!("t{h}"),
                    hash: h.clone(),
                    status: "downloaded".into(),
                    ..Default::default()
                });
            }
            group_hashes.push(h);
        }
        let pack_rec = TitleCopy {
            provides: pack_provides.iter().map(|e| (1, *e)).collect(),
            ..ep_record(1, pack_provides[0], pack_q)
        };
        store.put_owned(PACK.into(), pack_rec).await.unwrap();
        for e in pack_serves {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, *e),
                    SelectionEntry {
                        hash: PACK.into(),
                        file_path: format!("Show.S01E01-E04/Show.s01e{e:02}.avi"),
                    },
                )
                .await
                .unwrap();
        }
        torrents.push(Torrent {
            id: format!("t{PACK}"),
            hash: PACK.into(),
            status: "downloaded".into(),
            ..Default::default()
        });
        group_hashes.push(PACK.into());

        let mut by_episode: std::collections::HashMap<u32, Vec<RawCandidate>> =
            std::collections::HashMap::new();
        let mut by_id = std::collections::HashMap::new();
        for (e, cand) in offers {
            by_id.insert(cand.info_hash.clone(), single_file_info(&cand));
            by_episode.entry(e).or_default().push(cand);
        }
        for info in opts.infos {
            by_id.insert(info.id.clone(), info);
        }
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let scraper = Arc::new(EpisodeScraper {
            by_episode,
            calls: calls.clone(),
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mock = MockProvider {
            torrents,
            torrent_info_by_id: by_id,
            resolved_url: Some("https://cdn/staged".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            // Call 1 = the staged candidate's pre-add presence check; later = the prune listing.
            fail_get_torrents_after: opts.fail_listing.then_some(1),
            add_magnet_busy: opts.busy,
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = if opts.live_listing {
            Arc::new(LiveListingProvider {
                listing: std::sync::Mutex::new(mock.torrents.clone()),
                inner: mock,
            })
        } else {
            Arc::new(mock)
        };
        let app = app_with(scraper, provider, store.clone());
        PackFixture {
            app,
            store,
            deleted,
            added,
            calls,
            group_hashes,
        }
    }

    async fn slot_hash(store: &Store, episode: u32) -> String {
        store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, episode))
            .await
            .unwrap()
            .hash
    }

    #[tokio::test]
    async fn pack_served_episode_is_upgraded_and_superseded_pack_pruned() {
        // The SD-pack shape: E1–E3 are 1080p WEB singletons serving their own slots; E4 is served by
        // an SD `.avi` pack (unverified) that also provides E1–E4. A cached 1080p single for E4 is
        // scrape-available → E4 is repointed to it and, since the pack then serves nothing and its
        // other episodes are all held by the singletons, the pack is pruned.
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred, "a completed swap is not a deferral");
        assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
        let new_rec = f
            .store
            .get_owned("hy4".into())
            .await
            .expect("staged single recorded owned");
        assert_eq!(new_rec.provides, vec![(1, 4)]);
        assert!(
            f.store.get_owned(PACK.into()).await.is_none(),
            "fully-superseded pack's owned record removed"
        );
        let d = f.deleted.lock().unwrap().clone();
        assert!(d.contains(&format!("t{PACK}")), "pack deleted: {d:?}");
        for e in 1..=3u32 {
            let h = format!("s{e}");
            assert_eq!(slot_hash(&f.store, e).await, h, "E{e} slot untouched");
            assert!(f.store.get_owned(h.clone()).await.is_some(), "{h} kept");
            assert!(!d.contains(&format!("t{h}")), "{h} not deleted");
        }
    }

    /// Persist the scan loop's identification of torrent `id` (`hash`) with these selected files,
    /// as the `matches` cache holds it for every identified torrent.
    async fn persist_show_files(store: &Store, id: &str, hash: &str, paths: &[&str]) {
        let files = paths
            .iter()
            .enumerate()
            .map(|(i, p)| TorrentFile {
                id: i as u32,
                path: p.to_string(),
                bytes: 1_000_000_000,
                selected: 1,
            })
            .collect();
        store
            .put_matches(vec![(
                id.into(),
                TorrentInfo {
                    id: id.into(),
                    hash: hash.into(),
                    status: "downloaded".into(),
                    files,
                    ..Default::default()
                },
                show_meta(),
            )])
            .await
            .unwrap();
    }

    /// Another show, which a torrent of [`SHOW_TMDB`] may also hold.
    const OTHER_SHOW: u64 = 1400;

    /// The show `tmdb_id` as a torrent's record holds it, with its IMDB id and TMDB languages known,
    /// so no language backfill runs.
    fn held_show_of(tmdb_id: u64, title: &str, imdb_id: &str) -> crate::torrents::HeldTitle {
        crate::torrents::HeldTitle {
            imdb_id: imdb_id.into(),
            original_language: Some("eng".into()),
            spoken_languages: Some(vec![]),
            ..crate::torrents::fixtures::show(tmdb_id, title, "2019")
        }
    }

    /// [`SHOW_TMDB`] as a torrent's record holds it.
    fn held_show() -> crate::torrents::HeldTitle {
        held_show_of(SHOW_TMDB, "S", "tt9")
    }

    /// [`OTHER_SHOW`] as a torrent's record holds it.
    fn held_other_show() -> crate::torrents::HeldTitle {
        held_show_of(OTHER_SHOW, "T", "tt10")
    }

    /// A 1 GB video file placed on episode `(season, episode)` of the show `tmdb_id`.
    fn on_episode(
        path: &str,
        tmdb_id: u64,
        (season, episode): (u32, u32),
        quality: Option<QualitySummary>,
    ) -> crate::torrents::FileRecord {
        crate::torrents::FileRecord {
            quality,
            ..crate::torrents::fixtures::episode_file(
                path,
                1_000_000_000,
                tmdb_id,
                &[(season, episode)],
            )
        }
    }

    /// A 500 MB video file of [`SHOW_TMDB`] that maps to no episode (a `Season 02/E01 - Title`
    /// file), shown beside the show: a file DMM could not place (rule 31).
    fn beside_the_show(path: &str) -> crate::torrents::FileRecord {
        crate::torrents::fixtures::beside(path, 500_000_000, MediaKind::Series, SHOW_TMDB)
    }

    /// A settled torrent of [`SHOW_TMDB`] alone, its files read: added directly, or fetched for
    /// the show.
    fn show_torrent(
        origin: Origin,
        files: Vec<crate::torrents::FileRecord>,
    ) -> crate::torrents::TorrentRecord {
        match origin {
            Origin::AddedDirectly => {
                crate::torrents::fixtures::added_directly(vec![held_show()], files)
            }
            Origin::Fetched => {
                crate::torrents::fixtures::fetched(&held_show(), vec![held_show()], files)
            }
        }
    }

    /// Write `rec` as the record of the torrent `hash` (listed as `id`), and the scan's cached
    /// identification of the same files.
    async fn put_read_torrent(
        store: &Store,
        id: &str,
        hash: &str,
        rec: &crate::torrents::TorrentRecord,
    ) {
        let paths: Vec<&str> = match &rec.files {
            crate::torrents::Files::Read(files) => files.iter().map(|f| f.path.as_str()).collect(),
            crate::torrents::Files::Unread { .. } => Vec::new(),
        };
        persist_show_files(store, id, hash, &paths).await;
        store.put_torrent(hash.into(), rec.clone()).await.unwrap();
    }

    /// [`pack_fixture`]'s phase-(a2) shape: 1080p WEB singles for E1–E3, the SD pack [`PACK`]
    /// serving E4, and a 1080p single offered for E4.
    async fn e4_pack_fixture() -> PackFixture {
        pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await
    }

    /// The SD pack's four `.avi` episode files, and with `unplaced` a `Season 02/E01 - Title` file
    /// beside the show.
    fn sd_pack_files(unplaced: bool) -> Vec<crate::torrents::FileRecord> {
        let mut files: Vec<crate::torrents::FileRecord> = (1..=4u32)
            .map(|e| {
                on_episode(
                    &format!("Show.S01E01-E04/Show.s01e{e:02}.avi"),
                    SHOW_TMDB,
                    (1, e),
                    Some(q_sd_web_unverified()),
                )
            })
            .collect();
        if unplaced {
            files.push(beside_the_show("Show.S01E01-E04/Season 02/E01 - Title.avi"));
        }
        files
    }

    /// Rule 31: a pack added directly that holds a file DMM could not place (a `Season 02/E01 -
    /// Title` file, shown beside the show) stays as it was once phase (a2) moves its last served
    /// slot, and only the slot moves. One whose files are all placed on episodes is pruned as
    /// before.
    #[tokio::test]
    async fn pack_holding_a_file_with_no_episode_code_is_kept_after_its_last_slot_moves() {
        for unplaced in [true, false] {
            let f = e4_pack_fixture().await;
            let pack = show_torrent(Origin::AddedDirectly, sd_pack_files(unplaced));
            put_read_torrent(&f.store, &format!("t{PACK}"), PACK, &pack).await;
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&f.app),
                SHOW_TMDB,
                &f.group_hashes,
                Duration::from_secs(0),
            )
            .await;
            assert_eq!(
                slot_hash(&f.store, 4).await,
                "hy4",
                "E4 repointed either way"
            );
            let deleted = f.deleted.lock().unwrap().contains(&format!("t{PACK}"));
            assert_eq!(
                f.store.get_torrent(PACK.into()).await,
                unplaced.then_some(pack),
                "unplaced={unplaced}: the pack is kept only while it holds a file DMM could not place"
            );
            assert_eq!(deleted, !unplaced, "unplaced={unplaced}: pack deleted?");
        }
    }

    /// Rule 31 protects only a torrent added directly: a pack DMM fetched that holds a file it
    /// could not place is pruned once phase (a2) moves its last served slot, like any other.
    #[tokio::test]
    async fn a_fetched_pack_holding_a_file_dmm_could_not_place_is_pruned_after_its_last_slot_moves()
    {
        let f = e4_pack_fixture().await;
        let pack = show_torrent(Origin::Fetched, sd_pack_files(true));
        put_read_torrent(&f.store, &format!("t{PACK}"), PACK, &pack).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&f.store, 4).await, "hy4");
        assert!(f.store.get_torrent(PACK.into()).await.is_none());
        assert!(f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
    }

    /// Rule 40: a pack that also holds the only copies of another show's episodes stays as it was
    /// once phase (a2) moves its last served slot, while that show is kept, and only the slot
    /// moves. With the other show only come along and listed by nobody, the pack goes.
    #[tokio::test]
    async fn a_pack_that_also_holds_another_kept_shows_episodes_stays_after_its_slots_move() {
        for other_listed in [true, false] {
            let f = e4_pack_fixture().await;
            let mut files = sd_pack_files(false);
            files.extend((1..=2u32).map(|e| {
                on_episode(
                    &format!("Show.S01E01-E04/Extra/T.S01E{e:02}.1080p.WEB.mkv"),
                    OTHER_SHOW,
                    (1, e),
                    Some(q1080_web()),
                )
            }));
            let pack = crate::torrents::fixtures::fetched(
                &held_show(),
                vec![held_show(), held_other_show()],
                files,
            );
            f.store
                .put_torrent(PACK.into(), pack.clone())
                .await
                .unwrap();
            if other_listed {
                list_title(&f.store, MediaType::Show, OTHER_SHOW).await;
            }
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&f.app),
                SHOW_TMDB,
                &f.group_hashes,
                Duration::from_secs(0),
            )
            .await;
            assert_eq!(
                slot_hash(&f.store, 4).await,
                "hy4",
                "other_listed={other_listed}: E4 moves"
            );
            assert_eq!(
                f.store.get_torrent(PACK.into()).await,
                other_listed.then_some(pack),
                "other_listed={other_listed}: the pack stays as it was only while the other show is kept"
            );
            assert_eq!(
                f.deleted.lock().unwrap().contains(&format!("t{PACK}")),
                !other_listed,
                "other_listed={other_listed}: pack deleted?"
            );
        }
    }

    /// Phase (a2) judges each episode a pack serves by the file it serves it from, as dedup does,
    /// not by the pack's largest file. Here the largest file has no quality and the E02 file is
    /// above the ceiling: E01 moves to a better single, while E02 keeps its slot on the pack with
    /// `ALLOW_RESOLUTION_DOWNGRADE` off, so nothing is staged for it and the pack stays.
    #[tokio::test]
    async fn phase_two_judges_each_episode_by_its_own_file_and_keeps_one_above_the_ceiling() {
        let f = pack_fixture(
            &[],
            &[1, 2],
            &[1, 2],
            q_sd_web_unverified(),
            vec![
                (1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL")),
                (2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL")),
            ],
            false,
        )
        .await;
        let pack = show_torrent(
            Origin::Fetched,
            vec![
                crate::torrents::FileRecord {
                    bytes: 3_000_000_000,
                    ..on_episode("Show.S01E01-E04/Show.s01e01.avi", SHOW_TMDB, (1, 1), None)
                },
                on_episode(
                    "Show.S01E01-E04/Show.s01e02.avi",
                    SHOW_TMDB,
                    (1, 2),
                    Some(q2160_remux()),
                ),
            ],
        );
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&f.store, 1).await, "hy1", "E01 moves");
        assert_eq!(
            slot_hash(&f.store, 2).await,
            PACK,
            "the file above the ceiling keeps its slot"
        );
        assert_eq!(*f.added.lock().unwrap(), vec!["hy1".to_string()]);
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
        assert!(!f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
    }

    /// Phase (a2) samples a pack by the worst file it serves: here E01 holds the pack's best file
    /// (1080p BluRay, as do E02 to E04) and E05 its worst (an SD `.avi`), and only E05 has a better
    /// single. E05 is searched first and moves there; E01 to E04 stay on the pack, which still
    /// serves them.
    #[tokio::test]
    async fn a_pack_whose_first_episode_is_its_best_file_is_still_improved_at_a_worse_one() {
        let f = pack_fixture(
            &[],
            &[1, 2, 3, 4, 5],
            &[1, 2, 3, 4, 5],
            q_sd_web_unverified(),
            vec![(5, single_candidate(5, "hy5", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        let mut files: Vec<crate::torrents::FileRecord> = (1..=4u32)
            .map(|e| {
                on_episode(
                    &format!("Show.S01E01-E04/Show.s01e{e:02}.avi"),
                    SHOW_TMDB,
                    (1, e),
                    Some(q1080_bluray()),
                )
            })
            .collect();
        files.push(on_episode(
            "Show.S01E01-E04/Show.s01e05.avi",
            SHOW_TMDB,
            (1, 5),
            Some(q_sd_web_unverified()),
        ));
        let pack = show_torrent(Origin::Fetched, files);
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            f.calls.lock().unwrap().first(),
            Some(&(Some(1), Some(5))),
            "the worst file is the sample"
        );
        assert_eq!(slot_hash(&f.store, 5).await, "hy5", "E05 moves");
        for e in 1..=4u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
        }
        assert_eq!(*f.added.lock().unwrap(), vec!["hy5".to_string()]);
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    }

    /// Phase (a2) does not search for an episode whose file is above the ceiling (no single within
    /// it may replace that file here), and that episode does not stop the rest of the pack from
    /// being scored.
    /// Here E01's file is 2160p and E02's larger file has no quality: E02 moves to a better single,
    /// and E01 keeps its slot on the pack with `ALLOW_RESOLUTION_DOWNGRADE` off.
    #[tokio::test]
    async fn a_pack_episode_above_the_ceiling_does_not_stop_the_rest_from_being_scored() {
        let f = pack_fixture(
            &[],
            &[1, 2],
            &[1, 2],
            q_sd_web_unverified(),
            vec![
                (1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL")),
                (2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL")),
            ],
            false,
        )
        .await;
        let pack = show_torrent(
            Origin::Fetched,
            vec![
                on_episode(
                    "Show.S01E01-E04/Show.s01e01.avi",
                    SHOW_TMDB,
                    (1, 1),
                    Some(q2160_remux()),
                ),
                crate::torrents::FileRecord {
                    bytes: 3_000_000_000,
                    ..on_episode("Show.S01E01-E04/Show.s01e02.avi", SHOW_TMDB, (1, 2), None)
                },
            ],
        );
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&f.store, 2).await, "hy2", "E02 moves");
        assert_eq!(
            slot_hash(&f.store, 1).await,
            PACK,
            "the file above the ceiling keeps its slot"
        );
        assert!(
            !f.calls.lock().unwrap().contains(&(Some(1), Some(1))),
            "E01 is not searched: {:?}",
            f.calls.lock().unwrap()
        );
        assert_eq!(*f.added.lock().unwrap(), vec!["hy2".to_string()]);
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    }

    /// A hand-added pack whose two files are each better on a different axis: E01 a 720p BluRay
    /// file, E02 a 1080p file with no source tag. Its slots serve both, and `offers` are the
    /// singles to be had. Phase (a2) has run once over it; returns the fixture and the pack's
    /// record.
    async fn mixed_files_pack_after_phase_two(
        offers: Vec<(u32, RawCandidate)>,
    ) -> (PackFixture, TorrentRecord) {
        pack_after_phase_two(mixed_files(), offers).await
    }

    /// The two files of [`mixed_files_pack_after_phase_two`]'s pack, E01's and E02's.
    fn mixed_files() -> Vec<(&'static str, QualitySummary)> {
        vec![
            (
                "P/S.S01E01.720p.BluRay.mkv",
                QualitySummary {
                    resolution: 720,
                    ..q1080_bluray()
                },
            ),
            (
                "P/S.S01E02.1080p.mkv",
                QualitySummary {
                    source_tier: 0,
                    ..q1080_web()
                },
            ),
        ]
    }

    /// A hand-added pack of `files` (path, quality), one per episode from E01 on, each placed on
    /// its episode at its quality, its slots serving every one of them; `offers` are the singles
    /// to be had. Phase (a2) has run once over it; returns the fixture and the pack's record.
    async fn pack_after_phase_two(
        files: Vec<(&str, QualitySummary)>,
        offers: Vec<(u32, RawCandidate)>,
    ) -> (PackFixture, TorrentRecord) {
        let episodes: Vec<u32> = (1u32..).take(files.len()).collect();
        let f = pack_fixture(
            &[],
            &episodes,
            &episodes,
            q_sd_web_unverified(),
            offers,
            false,
        )
        .await;
        let pack = show_torrent(
            Origin::AddedDirectly,
            (1u32..)
                .zip(files)
                .map(|(e, (path, q))| on_episode(path, SHOW_TMDB, (1, e), Some(q)))
                .collect(),
        );
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        (f, pack)
    }

    /// The sample's search stands for the rest of the pack by its results, not by its order alone.
    /// E01's 720p BluRay file is the sample, and with only 1080p WEB singles to be had nothing may
    /// replace it. Those same results would improve E02's 1080p file with no source tag, so E02 is
    /// searched as well and moves to its single, and E01 stays on the pack.
    #[tokio::test]
    async fn a_file_the_samples_results_would_improve_is_searched_though_the_sample_cannot_be() {
        let (f, pack) = mixed_files_pack_after_phase_two(vec![
            (1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL")),
            (2, single_candidate(2, "hw2", "1080p", "1080p.WEB-DL")),
        ])
        .await;
        assert_eq!(
            *f.calls.lock().unwrap(),
            vec![(Some(1), Some(1)), (Some(1), Some(2))],
            "the sample, then the file its results would improve"
        );
        assert_eq!(*f.added.lock().unwrap(), vec!["hw2".to_string()]);
        assert_eq!(slot_hash(&f.store, 2).await, "hw2", "E02 moves");
        assert_eq!(slot_hash(&f.store, 1).await, PACK, "E01 stays on the pack");
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    }

    /// The bound holds for a pack of mixed files too: when the sample's results improve none of
    /// the pack's files, the pack costs that one search. With only 720p WEB singles to be had,
    /// E01's 720p BluRay file is above them on the source tier and E02's 1080p file on resolution.
    #[tokio::test]
    async fn a_pack_of_mixed_files_that_the_samples_results_improve_nowhere_costs_one_search() {
        let (f, pack) = mixed_files_pack_after_phase_two(vec![
            (1, single_candidate(1, "hl1", "720p", "720p.WEB-DL")),
            (2, single_candidate(2, "hl2", "720p", "720p.WEB-DL")),
        ])
        .await;
        assert_eq!(
            *f.calls.lock().unwrap(),
            vec![(Some(1), Some(1))],
            "one search, of the sample"
        );
        assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
        for e in 1..=2u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
        }
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    }

    /// When the sample's results would improve some of the pack's other files, only those episodes
    /// are searched. A third file, E03 at 1080p BluRay, is above every 1080p WEB single on the
    /// source tier, so it is not searched, though a WEB single of E03 is to be had: the sample
    /// (E01), then E02.
    #[tokio::test]
    async fn only_the_files_the_samples_results_would_improve_are_searched() {
        let mut files = mixed_files();
        files.push(("P/S.S01E03.1080p.BluRay.mkv", q1080_bluray()));
        let (f, pack) = pack_after_phase_two(
            files,
            vec![
                (1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL")),
                (2, single_candidate(2, "hw2", "1080p", "1080p.WEB-DL")),
                (3, single_candidate(3, "hw3", "1080p", "1080p.WEB-DL")),
            ],
        )
        .await;
        assert_eq!(
            *f.calls.lock().unwrap(),
            vec![(Some(1), Some(1)), (Some(1), Some(2))],
            "the sample and E02; E03 is not searched"
        );
        assert_eq!(*f.added.lock().unwrap(), vec!["hw2".to_string()]);
        assert_eq!(slot_hash(&f.store, 2).await, "hw2", "E02 moves");
        for e in [1, 3] {
            assert_eq!(
                slot_hash(&f.store, e).await,
                PACK,
                "E{e:02} stays on the pack"
            );
        }
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    }

    /// Rule 20 in the split of a pack: the singles of [`mixed_files_pack_after_phase_two`]'s offer,
    /// whose files were each corrected away from E02, are not taken for E02. The sample's result
    /// is judged against E02's file as a release for E02, so it promises nothing there and E02 is
    /// not searched; nothing is staged and both episodes stay on the pack.
    #[tokio::test]
    async fn a_pack_split_does_not_take_a_release_for_an_episode_it_was_corrected_away_from() {
        let f = pack_fixture(
            &[],
            &[1, 2],
            &[1, 2],
            q_sd_web_unverified(),
            vec![
                (1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL")),
                (2, single_candidate(2, "hw2", "1080p", "1080p.WEB-DL")),
            ],
            false,
        )
        .await;
        for (hash, path) in [
            ("hw1", "S.S01E01.1080p.WEB-DL.mkv"),
            ("hw2", "S.S01E02.1080p.WEB-DL.mkv"),
        ] {
            let away_from_e02 = crate::corrections::fixtures::correction(
                path,
                1_000_000_000,
                crate::torrents::Placement::Episodes {
                    tmdb_id: SHOW_TMDB,
                    episodes: vec![(1, 2)],
                },
                crate::torrents::Placement::Nothing { beside: None },
            );
            f.store
                .put_corrections(hash.into(), vec![away_from_e02])
                .await
                .unwrap();
        }
        let pack = show_torrent(
            Origin::AddedDirectly,
            (1u32..)
                .zip(mixed_files())
                .map(|(e, (path, q))| on_episode(path, SHOW_TMDB, (1, e), Some(q)))
                .collect(),
        );
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            *f.calls.lock().unwrap(),
            vec![(Some(1), Some(1))],
            "one search, of the sample"
        );
        assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
        for e in 1..=2u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
        }
        assert_eq!(f.store.get_torrent(PACK.into()).await, Some(pack));
    }

    /// What [`consolidate_over_an_older_pack`] left: the store, the provider's deleted torrent ids
    /// and staged infohashes, and consolidation's outcome.
    struct OlderPackConsolidation {
        store: Store,
        deleted: Vec<String>,
        added: Vec<String>,
        res: Result<(), UpgradeSkip>,
    }

    /// Consolidate season 1 (E01–E03 aired) of a show held as the older pack `opack` (listed as
    /// `topack`, the slots of E01 and E02 on it) and the 1080p WEB single `e3` for E03, with a
    /// cached 1080p BluRay pack `hpack` of E01–E03 offered.
    async fn consolidate_over_an_older_pack(
        opack: &crate::torrents::TorrentRecord,
    ) -> OlderPackConsolidation {
        let store = mem_store().await;
        put_read_torrent(&store, "topack", "opack", opack).await;
        let e3 = ep_record(1, 3, q1080_web());
        store.put_owned("e3".into(), e3.clone()).await.unwrap();
        for (e, h) in [(1, "opack"), (2, "opack"), (3, "e3")] {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: h.into(),
                        file_path: format!("{h}.e{e}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        let mut info = pack_info();
        info.files.push(TorrentFile {
            id: 2,
            path: "S.S01E03.1080p.BluRay.mkv".into(),
            bytes: 2_000_000_000,
            selected: 1,
        });
        info.links.push("https://cdn/p3".into());
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let listed = |id: &str, hash: &str| Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![listed("topack", "opack"), listed("te3", "e3")],
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(info),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let owned = [
            (
                "opack".to_string(),
                opack.copy_of(MediaKind::Series, SHOW_TMDB).unwrap(),
            ),
            ("e3".to_string(), e3),
        ];
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["opack".to_string(), "e3".to_string()],
            &copies_of(&app, &owned).await,
            &[(1, 1), (1, 2), (1, 3)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        let deleted = deleted.lock().unwrap().clone();
        let added = added.lock().unwrap().clone();
        OlderPackConsolidation {
            store,
            deleted,
            added,
            res,
        }
    }

    /// The older pack's two 1080p WEB episode files, and with `unplaced` a `Season 02/E01 - Title`
    /// file beside the show.
    fn older_pack_files(unplaced: bool) -> Vec<crate::torrents::FileRecord> {
        let mut files = vec![
            on_episode(
                "Old/S.S01E01.1080p.WEB.mkv",
                SHOW_TMDB,
                (1, 1),
                Some(q1080_web()),
            ),
            on_episode(
                "Old/S.S01E02.1080p.WEB.mkv",
                SHOW_TMDB,
                (1, 2),
                Some(q1080_web()),
            ),
        ];
        if unplaced {
            files.push(beside_the_show("Old/Season 02/E01 - Title.mkv"));
        }
        files
    }

    /// The slots move to the new pack and the scattered single is pruned.
    async fn assert_consolidated(c: &OlderPackConsolidation, case: &str) {
        assert!(c.res.is_ok(), "{case}: {:?}", c.res);
        for e in 1..=3u32 {
            assert_eq!(
                slot_hash(&c.store, e).await,
                "hpack",
                "{case}: E{e} on the new pack"
            );
        }
        assert!(c.store.get_owned("e3".into()).await.is_none());
        assert!(
            c.deleted.contains(&"te3".to_string()),
            "{case}: the single is pruned: {:?}",
            c.deleted
        );
    }

    /// Rule 31: consolidation keeps, as it was, an older pack added directly that holds a file DMM
    /// could not place, whose episodes the new season pack covers; only its slots move. One whose
    /// files are all placed on episodes is pruned. The scattered single is pruned either way, and
    /// every slot moves to the new pack.
    #[tokio::test]
    async fn consolidation_keeps_a_superseded_pack_holding_a_file_with_no_episode_code() {
        for unplaced in [true, false] {
            let opack = show_torrent(Origin::AddedDirectly, older_pack_files(unplaced));
            let c = consolidate_over_an_older_pack(&opack).await;
            assert_consolidated(&c, &format!("unplaced={unplaced}")).await;
            assert_eq!(
                c.store.get_torrent("opack".into()).await,
                unplaced.then_some(opack),
                "unplaced={unplaced}: the older pack is kept only while it holds a file DMM could not place"
            );
            assert_eq!(
                c.deleted.contains(&"topack".to_string()),
                !unplaced,
                "{:?}",
                c.deleted
            );
        }
    }

    /// Rule 31 protects only a torrent added directly: consolidation prunes an older pack DMM
    /// fetched whose episodes the new season pack covers, though it holds a file DMM could not
    /// place.
    #[tokio::test]
    async fn consolidation_prunes_a_fetched_pack_holding_a_file_dmm_could_not_place() {
        let opack = show_torrent(Origin::Fetched, older_pack_files(true));
        let c = consolidate_over_an_older_pack(&opack).await;
        assert_consolidated(&c, "fetched").await;
        assert!(c.store.get_torrent("opack".into()).await.is_none());
        assert!(c.deleted.contains(&"topack".to_string()), "{:?}", c.deleted);
    }

    /// Consolidation judges each owned episode by the file it is served from, as dedup does, not
    /// by a pack's largest file. Here the older pack's largest file has no quality and its E02 file
    /// is above the ceiling, so no within-ceiling pack may supersede it: nothing is staged, nothing
    /// pruned and no slot moves.
    #[tokio::test]
    async fn consolidation_judges_each_episode_by_its_own_file_and_keeps_one_above_the_ceiling() {
        let opack = show_torrent(
            Origin::Fetched,
            vec![
                crate::torrents::FileRecord {
                    bytes: 3_000_000_000,
                    ..on_episode("Old/S.S01E01.mkv", SHOW_TMDB, (1, 1), None)
                },
                on_episode("Old/S.S01E02.mkv", SHOW_TMDB, (1, 2), Some(q2160_remux())),
            ],
        );
        let c = consolidate_over_an_older_pack(&opack).await;
        assert!(c.res.is_ok(), "{:?}", c.res);
        assert!(c.added.is_empty(), "nothing is staged: {:?}", c.added);
        assert!(c.deleted.is_empty(), "nothing is deleted: {:?}", c.deleted);
        assert_eq!(c.store.get_torrent("opack".into()).await, Some(opack));
        for (e, h) in [(1, "opack"), (2, "opack"), (3, "e3")] {
            assert_eq!(slot_hash(&c.store, e).await, h, "E{e} keeps its slot");
        }
    }

    /// Consolidation judges a staged season pack by its own files, as phase (a2) and dedup will
    /// read them once it is placed, and not by its release alone. Two 1080p BluRay singles: a pack
    /// released as 1080p BluRay whose files are named 1080p WEB-DL is below them on the source
    /// tier, so it is dropped, remembered and not adopted, and the singles keep their slots. The
    /// same release with its files named BluRay is adopted as before.
    #[tokio::test]
    async fn consolidation_adopts_a_pack_only_when_its_files_read_as_well_as_the_owned_episodes() {
        for named in ["WEB-DL", "BluRay"] {
            assert_consolidation_of_a_pack(
                named,
                (1..=2u32)
                    .map(|e| (format!("S.S01E{e:02}.1080p.{named}.mkv"), 2_000_000_000))
                    .collect(),
                named == "BluRay",
            )
            .await;
        }
    }

    /// Consolidation judges each episode at both the files that matter once the pack is placed:
    /// the one its slot will name, the first listed, and the one phase (a2) and dedup will read,
    /// the largest. A pack that lists each episode twice is adopted only when neither is below the
    /// owned 1080p BluRay single. A smaller WEB-DL file listed first would be what the episode
    /// plays; a larger WEB-DL file listed second would be what phase (a2) splits the pack for.
    #[tokio::test]
    async fn consolidation_judges_each_episode_at_the_file_its_slot_names_and_at_its_largest() {
        let twice = |first: &str, second: &str| -> Vec<(String, u64)> {
            let mut files = Vec::new();
            for (folder, tag, bytes) in [("A", first, 1_500_000_000), ("B", second, 2_000_000_000)]
            {
                for e in 1..=2u32 {
                    files.push((format!("P/{folder}/S.S01E{e:02}.1080p.{tag}.mkv"), bytes));
                }
            }
            files
        };
        assert_consolidation_of_a_pack(
            "worse file first, larger file as good",
            twice("WEB-DL", "BluRay"),
            false,
        )
        .await;
        assert_consolidation_of_a_pack(
            "good file first, larger file worse",
            twice("BluRay", "WEB-DL"),
            false,
        )
        .await;
        assert_consolidation_of_a_pack(
            "both files good",
            twice("BluRay.x265", "BluRay.x264"),
            true,
        )
        .await;
    }

    /// Consolidation of the cached season pack `hpack`, released 1080p BluRay and holding `files`
    /// (path, bytes), over two owned 1080p BluRay singles, `e1` and `e2`, which serve E01 and E02.
    /// `adopted` says whether the pack is adopted: then every slot moves to it and the singles are
    /// pruned. Otherwise the staged pack is deleted and remembered, and the singles keep their
    /// slots.
    async fn assert_consolidation_of_a_pack(case: &str, files: Vec<(String, u64)>, adopted: bool) {
        let store = mem_store().await;
        let owned: Vec<(String, TitleCopy)> = (1..=2u32)
            .map(|e| (format!("e{e}"), ep_record(1, e, q1080_bluray())))
            .collect();
        for (e, (hash, rec)) in (1u32..).zip(&owned) {
            store.put_owned(hash.clone(), rec.clone()).await.unwrap();
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: hash.clone(),
                        file_path: format!("{hash}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        let info = TorrentInfo {
            links: (1..=files.len())
                .map(|i| format!("https://cdn/p{i}"))
                .collect(),
            files: (0u32..)
                .zip(&files)
                .map(|(id, (path, bytes))| TorrentFile {
                    id,
                    path: path.clone(),
                    bytes: *bytes,
                    selected: 1,
                })
                .collect(),
            ..pack_info()
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(info),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{case}: {res:?}");
        for e in 1..=2u32 {
            let expected = if adopted {
                "hpack".to_string()
            } else {
                format!("e{e}")
            };
            assert_eq!(slot_hash(&store, e).await, expected, "{case}: E{e}");
        }
        assert_eq!(
            store.get_owned("hpack".into()).await.is_some(),
            adopted,
            "{case}: adopted?"
        );
        let d = deleted.lock().unwrap().clone();
        if adopted {
            assert!(
                d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
                "{case}: {d:?}"
            );
        } else {
            assert_eq!(
                d,
                vec!["tpack".to_string()],
                "{case}: the staged pack is dropped"
            );
        }
        assert_eq!(
            known_not_a_season_pack(&app, SHOW_TMDB, 1, "hpack"),
            !adopted,
            "{case}: remembered?"
        );
    }

    /// Phase (a2) and consolidation never undo each other. A pack DMM fetched, released as 1080p
    /// BluRay with files named 1080p WEB-DL, is read at its files: phase (a2) splits it into better
    /// 1080p BluRay singles and prunes it. The same visit's consolidation stages the same pack
    /// again, finds its files below the singles, drops it and remembers it, so the singles keep
    /// their slots. The next visit stages nothing.
    #[tokio::test]
    async fn a_pack_phase_two_split_is_not_folded_back_by_consolidation() {
        assert_a_split_pack_is_not_folded_back(
            (1..=2u32)
                .map(|e| (e, format!("P/S.S01E{e:02}.1080p.WEB-DL.mkv"), 2_000_000_000))
                .collect(),
        )
        .await;
    }

    /// Consolidation judges each episode at the file phase (a2) and dedup will read it from, the
    /// largest placed on it. This pack lists each episode twice: first a smaller file named BluRay,
    /// then a larger one named WEB-DL. Phase (a2) reads the WEB-DL files and splits the pack into
    /// BluRay singles; consolidation must read the same files, and so drops the pack again.
    #[tokio::test]
    async fn a_pack_holding_an_episode_twice_is_judged_at_the_file_phase_two_reads() {
        let mut files = Vec::new();
        for (folder, tag, bytes) in [
            ("BluRay", "BluRay", 1_500_000_000),
            ("WEB", "WEB-DL", 2_000_000_000),
        ] {
            for e in 1..=2u32 {
                files.push((e, format!("P/{folder}/S.S01E{e:02}.1080p.{tag}.mkv"), bytes));
            }
        }
        assert_a_split_pack_is_not_folded_back(files).await;
    }

    /// Two visits of the show pass (`try_upgrade_show`) over PACK, a pack DMM fetched for the show,
    /// released 1080p BluRay and holding `files` (episode, path, bytes), each placed on its episode
    /// at the release's quality, as the scan places it. 1080p BluRay singles of E01 and E02 are to
    /// be had, and the pack is a cached candidate under E01's query. The first visit's phase (a2)
    /// splits the pack and prunes it, and its consolidation stages it once more and drops it. The
    /// second visit stages and deletes nothing.
    async fn assert_a_split_pack_is_not_folded_back(files: Vec<(u32, String, u64)>) {
        let placed = show_torrent(
            Origin::Fetched,
            files
                .iter()
                .map(|(e, path, bytes)| crate::torrents::FileRecord {
                    bytes: *bytes,
                    ..on_episode(path, SHOW_TMDB, (1, *e), Some(q1080_bluray()))
                })
                .collect(),
        );
        let files: Vec<TorrentFile> = (0u32..)
            .zip(&files)
            .map(|(id, (_, path, bytes))| TorrentFile {
                id,
                path: path.clone(),
                bytes: *bytes,
                selected: 1,
            })
            .collect();
        let release = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.BluRay.x264\nRD+".into(),
            info_hash: PACK.into(),
            file_idx: None,
            file_name: Some(files[0].path.clone()),
        };
        let f = pack_fixture_with(
            &[],
            &[1, 2],
            &[1, 2],
            q1080_bluray(),
            vec![
                (1, single_candidate(1, "hb1", "1080p", "1080p.BluRay")),
                (2, single_candidate(2, "hb2", "1080p", "1080p.BluRay")),
                (1, release),
            ],
            PackOpts {
                live_listing: true,
                infos: vec![TorrentInfo {
                    id: PACK.into(),
                    hash: PACK.into(),
                    status: "downloaded".into(),
                    links: (1..=files.len())
                        .map(|i| format!("https://cdn/p{i}"))
                        .collect(),
                    files,
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await;
        f.store
            .put_torrent(PACK.into(), placed.clone())
            .await
            .unwrap();
        let aired = canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0)));

        let _ = try_upgrade_show(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            &[],
            Duration::ZERO,
            &aired,
        )
        .await;
        assert_eq!(
            *f.deleted.lock().unwrap(),
            vec![format!("t{PACK}"), PACK.to_string()],
            "visit 1 prunes the pack and drops it again when staged"
        );
        assert_eq!(
            *f.added.lock().unwrap(),
            vec!["hb1".to_string(), "hb2".to_string(), PACK.to_string()],
            "visit 1 stages the two singles, then the pack once more"
        );
        for (e, single) in [(1, "hb1"), (2, "hb2")] {
            assert_eq!(slot_hash(&f.store, e).await, single, "visit 1: E{e}");
        }
        assert!(f.store.get_torrent(PACK.into()).await.is_none());

        // A pack adopted again would be placed by the scan before the next visit.
        if f.store.get_torrent(PACK.into()).await.is_some() {
            f.store.put_torrent(PACK.into(), placed).await.unwrap();
        }
        let added = f.added.lock().unwrap().clone();
        let deleted = f.deleted.lock().unwrap().clone();
        let group = current_show_hashes(&f.app, SHOW_TMDB).await;
        let _ = try_upgrade_show(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &group,
            &[],
            Duration::ZERO,
            &aired,
        )
        .await;
        assert_eq!(*f.added.lock().unwrap(), added, "visit 2 stages nothing");
        assert_eq!(
            *f.deleted.lock().unwrap(),
            deleted,
            "visit 2 deletes nothing"
        );
        for (e, single) in [(1, "hb1"), (2, "hb2")] {
            assert_eq!(slot_hash(&f.store, e).await, single, "visit 2: E{e}");
        }
    }

    /// The 2160p pack of [`show_harness_pack_2160_with_1080_candidate`] as a record whose files
    /// are read: its two episode files, and with `unplaced` a `Season 02/E01 - Title` file beside
    /// the show.
    fn over_ceiling_pack(origin: Origin, unplaced: bool) -> crate::torrents::TorrentRecord {
        let mut files = vec![
            on_episode(
                "P/S.S01E01.2160p.mkv",
                SHOW_TMDB,
                (1, 1),
                Some(q2160_remux()),
            ),
            on_episode(
                "P/S.S01E02.2160p.mkv",
                SHOW_TMDB,
                (1, 2),
                Some(q2160_remux()),
            ),
        ];
        if unplaced {
            files.push(beside_the_show("P/Season 02/E01 - Title.2160p.mkv"));
        }
        show_torrent(origin, files)
    }

    /// Rules 31 and 40: pack correction replaces an over-ceiling pack and prunes it, which it may
    /// not do to a pack added directly that holds a file DMM could not place. Such a pack isn't
    /// corrected at all (nothing staged, so no pack is added on every visit while the old one is
    /// kept); one whose files are all placed on episodes is corrected as before.
    #[tokio::test]
    async fn over_ceiling_pack_holding_a_file_with_no_episode_code_is_not_corrected() {
        for unplaced in [true, false] {
            let mut h = show_harness_pack_2160_with_1080_candidate().await;
            h.set_allow_downgrade(true);
            let pack = over_ceiling_pack(Origin::AddedDirectly, unplaced);
            put_read_torrent(&h.app.store, "tpack2160", &h.pack_hash, &pack).await;
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&h.app),
                h.tmdb,
                &h.group_hashes,
                Duration::from_secs(0),
            )
            .await;
            let on_pack = h
                .app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash
                == h.pack_hash;
            assert_eq!(
                on_pack, unplaced,
                "unplaced={unplaced}: E01 still on the old pack?"
            );
            assert_eq!(
                h.app.store.get_torrent(h.pack_hash.clone()).await,
                unplaced.then_some(pack)
            );
            assert_eq!(
                h.added.lock().unwrap().is_empty(),
                unplaced,
                "unplaced={unplaced}: nothing is staged for a pack that isn't corrected"
            );
        }
    }

    /// Rule 31 protects only a torrent added directly: pack correction replaces and prunes an
    /// over-ceiling pack DMM fetched, though it holds a file DMM could not place.
    #[tokio::test]
    async fn an_over_ceiling_fetched_pack_holding_a_file_dmm_could_not_place_is_corrected() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        let pack = over_ceiling_pack(Origin::Fetched, true);
        put_read_torrent(&h.app.store, "tpack2160", &h.pack_hash, &pack).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        for e in 1..=2u32 {
            assert_eq!(
                h.app
                    .store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h.cand_1080_hash,
                "E{e} on the replacement"
            );
        }
        assert!(h.app.store.get_torrent(h.pack_hash.clone()).await.is_none());
        assert!(h.deleted.lock().unwrap().contains(&"tpack2160".to_string()));
    }

    /// A downloaded torrent `id` of `hash` in the provider listing.
    fn listed_torrent(id: &str, hash: &str) -> Torrent {
        Torrent {
            id: id.into(),
            hash: hash.into(),
            status: "downloaded".into(),
            ..Default::default()
        }
    }

    /// A show's copies are the files placed on its episodes, whatever else their torrent holds.
    /// Here a torrent DMM fetched for another show holds that show's season above the ceiling and
    /// one 1080p WEB episode of this show. Consolidation counts it as this show's copy of E01 at
    /// that file's quality, folds E01 and E02 into a 1080p BluRay pack, prunes E02's single, and
    /// leaves the torrent as it was for the other show (rule 40).
    #[tokio::test]
    async fn consolidation_counts_only_the_files_placed_on_this_show() {
        let store = mem_store().await;
        let mut files: Vec<crate::torrents::FileRecord> = (1..=3u32)
            .map(|e| crate::torrents::FileRecord {
                bytes: 4_000_000_000,
                ..on_episode(
                    &format!("Mixed/T.S01E{e:02}.2160p.REMUX.mkv"),
                    OTHER_SHOW,
                    (1, e),
                    Some(q2160_remux()),
                )
            })
            .collect();
        files.push(on_episode(
            "Mixed/S.S01E01.1080p.WEB.mkv",
            SHOW_TMDB,
            (1, 1),
            Some(q1080_web()),
        ));
        let mixed = crate::torrents::fixtures::fetched(
            &held_other_show(),
            vec![held_other_show(), held_show()],
            files,
        );
        store
            .put_torrent("hmixed".into(), mixed.clone())
            .await
            .unwrap();
        store
            .put_owned("e2".into(), ep_record(1, 2, q1080_web()))
            .await
            .unwrap();
        for (e, h, path) in [
            (1, "hmixed", "Mixed/S.S01E01.1080p.WEB.mkv"),
            (2, "e2", "e2.mkv"),
        ] {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: h.into(),
                        file_path: path.into(),
                    },
                )
                .await
                .unwrap();
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                listed_torrent("tmixed", "hmixed"),
                listed_torrent("te2", "e2"),
            ],
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let res = try_consolidate_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["hmixed".to_string(), "e2".to_string()],
            &[],
            &[],
            Duration::from_secs(300),
            &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        for e in 1..=2u32 {
            assert_eq!(slot_hash(&store, e).await, "hpack", "E{e} on the new pack");
        }
        let d = deleted.lock().unwrap().clone();
        assert!(store.get_owned("e2".into()).await.is_none());
        assert!(d.contains(&"te2".to_string()), "{d:?}");
        assert_eq!(
            store.get_torrent("hmixed".into()).await,
            Some(mixed),
            "the torrent stays as it was for the other show"
        );
        assert!(!d.contains(&"tmixed".to_string()), "{d:?}");
    }

    /// A torrent DMM fetched for [`OTHER_SHOW`] that holds that show's S01E01 and S01E02 at 2160p
    /// and a 2160p file beside [`SHOW_TMDB`], with no episode of it read.
    fn torrent_beside_the_show() -> crate::torrents::TorrentRecord {
        crate::torrents::fixtures::fetched(
            &held_other_show(),
            vec![held_other_show(), held_show()],
            vec![
                on_episode(
                    "R/T.S01E01.2160p.mkv",
                    OTHER_SHOW,
                    (1, 1),
                    Some(q2160_remux()),
                ),
                on_episode(
                    "R/T.S01E02.2160p.mkv",
                    OTHER_SHOW,
                    (1, 2),
                    Some(q2160_remux()),
                ),
                crate::torrents::FileRecord {
                    quality: Some(q2160_remux()),
                    ..beside_the_show("R/S.Special.2160p.mkv")
                },
            ],
        )
    }

    /// Rule 42: a torrent whose files sit beside a show, with no episode read from any of them,
    /// supplies that show at unknown coverage. No phase of the show's visit replaces or prunes it,
    /// and while the show is kept it stays when another title it holds is upgraded. Here DMM
    /// fetched it for another show, whose season it holds above the ceiling, with
    /// `ALLOW_RESOLUTION_DOWNGRADE` on. With the show on a list, the other show's pack correction
    /// leaves the torrent as it is; with the show only come along and listed by nobody, it corrects
    /// the other show and prunes the torrent. Consolidation of the show does not supersede it
    /// either, even when nothing else would keep it.
    #[tokio::test]
    async fn a_torrent_whose_files_sit_beside_the_show_is_never_upgraded_or_pruned() {
        for listed in [true, false] {
            let store = mem_store().await;
            let beside = torrent_beside_the_show();
            store
                .put_torrent("hbeside".into(), beside.clone())
                .await
                .unwrap();
            for e in 1..=2u32 {
                store
                    .put_selection(
                        crate::store::episode_slot(OTHER_SHOW, 1, e),
                        SelectionEntry {
                            hash: "hbeside".into(),
                            file_path: format!("R/T.S01E{e:02}.2160p.mkv"),
                        },
                    )
                    .await
                    .unwrap();
            }
            if listed {
                list_title(&store, MediaType::Show, SHOW_TMDB).await;
            }
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let added = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: vec![listed_torrent("tbeside", "hbeside")],
                add_magnet: Some(AddMagnetResponse {
                    id: "tpack1080".into(),
                    uri: String::new(),
                }),
                torrent_info: Some(TorrentInfo {
                    id: "tpack1080".into(),
                    hash: "hpack1080".into(),
                    status: "downloaded".into(),
                    files: (0..2u32)
                        .map(|i| TorrentFile {
                            id: i,
                            path: format!("T.S01E{:02}.1080p.BluRay.mkv", i + 1),
                            bytes: 2_000_000_000,
                            selected: 1,
                        })
                        .collect(),
                    links: vec!["https://cdn/np1".into(), "https://cdn/np2".into()],
                    ..Default::default()
                }),
                resolved_url: Some("https://cdn/np1".into()),
                deleted: deleted.clone(),
                added: added.clone(),
                ..Default::default()
            });
            let scraper = Arc::new(MockScraper {
                candidates: vec![RawCandidate {
                    name: "Torrentio\n1080p".into(),
                    description: "T.2019.S01.1080p.BluRay.x265\nRD+".into(),
                    info_hash: "hpack1080".into(),
                    file_idx: None,
                    file_name: None,
                }],
                ..Default::default()
            });
            let app = app_with(scraper, provider, store.clone());
            let mut cfg = (*app.config.get()).clone();
            cfg.allow_resolution_downgrade = true;
            app.config.set(cfg);

            // The show's own visit: the torrent supplies it at unknown coverage, so no phase
            // stages anything for it or prunes it.
            let r = try_upgrade_show(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &["hbeside".to_string()],
                &[],
                Duration::ZERO,
                &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
            )
            .await;
            assert!(r.is_ok(), "listed={listed}: {r:?}");
            assert!(
                added.lock().unwrap().is_empty(),
                "listed={listed}: nothing is staged for the show: {:?}",
                added.lock().unwrap()
            );
            assert!(deleted.lock().unwrap().is_empty(), "listed={listed}");
            assert_eq!(
                store.get_torrent("hbeside".into()).await.as_ref(),
                Some(&beside),
                "listed={listed}"
            );

            // The other show's visit, whose over-ceiling pack the torrent is.
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&app),
                OTHER_SHOW,
                &["hbeside".to_string()],
                Duration::ZERO,
            )
            .await;
            let e1 = store
                .get_selection(crate::store::episode_slot(OTHER_SHOW, 1, 1))
                .await
                .unwrap()
                .hash;
            if listed {
                assert!(
                    added.lock().unwrap().is_empty(),
                    "a torrent the kept show needs is not corrected"
                );
                assert_eq!(e1, "hbeside");
                assert_eq!(store.get_torrent("hbeside".into()).await, Some(beside));
                assert!(deleted.lock().unwrap().is_empty());
            } else {
                assert_eq!(e1, "hpack1080", "the other show is corrected");
                assert!(store.get_torrent("hbeside".into()).await.is_none());
                assert!(deleted.lock().unwrap().contains(&"tbeside".to_string()));
            }
        }

        // Consolidation: two scattered singles of the show sit beside the torrent, and the other
        // show it was fetched for has left every list and run out its delay, so no kept title
        // needs the torrent. The season is folded into a pack, the singles are pruned, and the
        // torrent stays as it was: it supplies no episode the pack supersedes.
        let store = mem_store().await;
        let beside = torrent_beside_the_show();
        store
            .put_torrent("hbeside".into(), beside.clone())
            .await
            .unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Show, OTHER_SHOW)], 100)
            .await
            .unwrap();
        seed_two_scattered_episodes(&store).await;
        let mut torrents = show_listing();
        torrents.push(listed_torrent("tbeside", "hbeside"));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents,
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let r = try_consolidate_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["hbeside".to_string(), "e1".to_string(), "e2".to_string()],
            &[],
            &[],
            Duration::from_secs(300),
            &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
        assert!(r.is_ok(), "{r:?}");
        for e in 1..=2u32 {
            assert_eq!(slot_hash(&store, e).await, "hpack", "E{e} on the new pack");
        }
        let d = deleted.lock().unwrap().clone();
        assert!(
            d.contains(&"te1".to_string()) && d.contains(&"te2".to_string()),
            "{d:?}"
        );
        assert!(!d.contains(&"tbeside".to_string()), "{d:?}");
        assert_eq!(store.get_torrent("hbeside".into()).await, Some(beside));
    }

    /// Each show phase judges an episode at the rank dedup and the selection repoint give the file
    /// it is served from (`selection::served_rank`): the file's recorded quality, lowered to what
    /// its name or folders tag. Phase (a2): a pack recorded at its release's 1080p REMUX holds an
    /// E02 named as a 480p DVDRip `.avi`, which is sampled first and moves to a 1080p WEB single.
    /// Consolidation: an older pack recorded at 1080p REMUX whose files are named BluRay is no
    /// better than a BluRay season pack, which supersedes it. Phase (a): the slot of E01 is on a
    /// pack file recorded at 2160p and named 1080p WEB-DL, so it is no copy above the ceiling, and
    /// a 1080p BluRay single takes the slot. The phases' reading of each episode is that rank.
    #[tokio::test]
    async fn each_show_phase_judges_an_episode_at_the_rank_dedup_gives_its_file() {
        let pack_files = vec![
            on_episode(
                "Show.S01E01-E04/S.S01E01.1080p.BluRay.REMUX.mkv",
                SHOW_TMDB,
                (1, 1),
                Some(q1080_remux()),
            ),
            on_episode(
                "Show.S01E01-E04/S.S01E02.480p.DVDRip.avi",
                SHOW_TMDB,
                (1, 2),
                Some(q1080_remux()),
            ),
        ];
        let pack = show_torrent(Origin::Fetched, pack_files.clone());

        // Phase (a2).
        let f = pack_fixture(
            &[],
            &[1, 2],
            &[1, 2],
            q_sd_web_unverified(),
            vec![(2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&f.store, 2).await, "hy2", "E02 moves");
        assert_eq!(slot_hash(&f.store, 1).await, PACK, "E01 stays on the pack");

        // Consolidation.
        let opack = show_torrent(
            Origin::Fetched,
            vec![
                on_episode(
                    "Old/S.S01E01.1080p.BluRay.mkv",
                    SHOW_TMDB,
                    (1, 1),
                    Some(q1080_remux()),
                ),
                on_episode(
                    "Old/S.S01E02.1080p.BluRay.mkv",
                    SHOW_TMDB,
                    (1, 2),
                    Some(q1080_remux()),
                ),
            ],
        );
        let c = consolidate_over_an_older_pack(&opack).await;
        assert_consolidated(&c, "an older pack named BluRay").await;
        assert!(c.deleted.contains(&"topack".to_string()), "{:?}", c.deleted);

        // Phase (a).
        let (app, _) = codeless_candidate_app(
            "hbr",
            "S.S01E01.1080p.BluRay.x265",
            &["S.S01E01.1080p.BluRay.mkv"],
        )
        .await;
        let slot_file = "P/S.S01E01.1080p.WEB-DL.mkv";
        app.store
            .put_torrent(
                "hp".into(),
                show_torrent(
                    Origin::Fetched,
                    vec![
                        on_episode(slot_file, SHOW_TMDB, (1, 1), Some(q2160_remux())),
                        on_episode(
                            "P/S.S01E02.1080p.WEB-DL.mkv",
                            SHOW_TMDB,
                            (1, 2),
                            Some(q2160_remux()),
                        ),
                    ],
                ),
            )
            .await
            .unwrap();
        app.store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: "hp".into(),
                    file_path: slot_file.into(),
                },
            )
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["e720".to_string(), "hp".to_string()],
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hbr",
            "E01's slot moves off the pack file"
        );

        // The reading itself.
        let copy = pack.copy_of(MediaKind::Series, SHOW_TMDB).unwrap();
        for (episode, file) in [(1u32, &pack_files[0]), (2, &pack_files[1])] {
            assert_eq!(
                release::quality_rank(
                    episode_quality(&copy, Some(&pack), SHOW_TMDB, (1, episode)).as_ref()
                ),
                crate::selection::served_rank(file.quality.as_ref(), &file.path),
                "E{episode} is read at its file's served rank"
            );
        }
    }

    /// Ruling 27 for phase (a2): the pack prune reads the coverage it rests on under the lock. A
    /// stand-in for dedup holds the lock: the better single for E04 is staged and recorded, and
    /// the swap waits. The stand-in removes `s1`, the pack's only other copy of E01, and lets go.
    /// The swap then moves E04's slot, reads the show's copies and slots afresh, finds that the
    /// pack holds E01's only copy, and keeps it.
    #[tokio::test]
    async fn a_pack_prune_waits_for_dedup_and_keeps_a_pack_whose_other_copy_dedup_removed() {
        let f = e4_pack_fixture().await;
        let dedup = f.app.redundant_removal.clone().lock_owned().await;
        let swap = tokio::spawn({
            let app = f.app.clone();
            let group = f.group_hashes.clone();
            async move {
                upgrade_show_episodes_and_packs(
                    &UpgradePass::new(&app),
                    SHOW_TMDB,
                    &group,
                    Duration::from_secs(0),
                )
                .await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.store.get_torrent("hy4".into()).await.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the better single is staged and recorded");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            slot_hash(&f.store, 4).await,
            PACK,
            "the swap waits for the lock"
        );

        f.store
            .mark_removed_and_forget("s1".into(), now_secs())
            .await
            .unwrap();
        drop(dedup);
        swap.await.unwrap();

        assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E04 moves");
        assert!(
            f.store.get_owned(PACK.into()).await.is_some(),
            "the pack now holds E01's only copy"
        );
        assert!(!f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
    }

    /// Ruling 27 for consolidation: its prune judges and deletes under the lock. A stand-in for
    /// dedup holds the lock: the season pack is staged, and consolidation waits before it records
    /// it. The stand-in removes `hother`, the other copy of the listed show's episode that `hmixed`
    /// holds beside this show's E01, and lets go. Consolidation then moves the slots, reads the
    /// records afresh, finds that `hmixed` holds that episode's only copy, and keeps it; E02's
    /// single goes.
    #[tokio::test]
    async fn consolidation_waits_for_dedup_and_keeps_a_torrent_whose_other_copy_dedup_removed() {
        let store = mem_store().await;
        let other_episode = |path: &str| on_episode(path, OTHER_SHOW, (1, 1), Some(q1080_web()));
        let mixed = crate::torrents::fixtures::fetched(
            &held_show(),
            vec![held_show(), held_other_show()],
            vec![
                on_episode(
                    "Mixed/S.S01E01.1080p.WEB.mkv",
                    SHOW_TMDB,
                    (1, 1),
                    Some(q1080_web()),
                ),
                other_episode("Mixed/T.S01E01.1080p.WEB.mkv"),
            ],
        );
        store
            .put_torrent("hmixed".into(), mixed.clone())
            .await
            .unwrap();
        store
            .put_torrent(
                "hother".into(),
                crate::torrents::fixtures::added_directly(
                    vec![held_other_show()],
                    vec![other_episode("T.S01E01.1080p.WEB.mkv")],
                ),
            )
            .await
            .unwrap();
        cache_files(
            &store,
            "hother",
            vec![TorrentFile {
                id: 0,
                path: "T.S01E01.1080p.WEB.mkv".into(),
                bytes: 1_000_000_000,
                selected: 1,
            }],
        )
        .await;
        list_title(&store, MediaType::Show, OTHER_SHOW).await;
        store
            .put_owned("e2".into(), ep_record(1, 2, q1080_web()))
            .await
            .unwrap();
        for (e, h, path) in [
            (1, "hmixed", "Mixed/S.S01E01.1080p.WEB.mkv"),
            (2, "e2", "e2.mkv"),
        ] {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: h.into(),
                        file_path: path.into(),
                    },
                )
                .await
                .unwrap();
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![
                listed_torrent("tmixed", "hmixed"),
                listed_torrent("te2", "e2"),
                listed_torrent("t-hother", "hother"),
            ],
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![season_pack_candidate()],
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let dedup = app.redundant_removal.clone().lock_owned().await;
        let consolidation = tokio::spawn({
            let app = app.clone();
            async move {
                let aired = canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0)));
                try_consolidate_show(
                    &UpgradePass::new(&app),
                    SHOW_TMDB,
                    &["hmixed".to_string(), "e2".to_string()],
                    &[],
                    &[],
                    Duration::from_secs(300),
                    &aired,
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while !added.lock().unwrap().contains(&"hpack".to_string()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the season pack is staged");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            deleted.lock().unwrap().is_empty(),
            "consolidation waits for the lock: {:?}",
            deleted.lock().unwrap()
        );
        assert_eq!(slot_hash(&store, 1).await, "hmixed");

        store
            .mark_removed_and_forget("hother".into(), now_secs())
            .await
            .unwrap();
        drop(dedup);
        let r = consolidation.await.unwrap();

        assert!(r.is_ok(), "{r:?}");
        for e in 1..=2u32 {
            assert_eq!(slot_hash(&store, e).await, "hpack", "E{e} on the new pack");
        }
        assert_eq!(
            store.get_torrent("hmixed".into()).await,
            Some(mixed),
            "hmixed now holds the listed show's only copy of its episode"
        );
        let d = deleted.lock().unwrap().clone();
        assert!(d.contains(&"te2".to_string()), "{d:?}");
        assert!(!d.contains(&"tmixed".to_string()), "{d:?}");
    }

    /// Every torrent a show phase deletes gets a removal mark (ruling 9), through the pass's delete
    /// helpers: here the singleton phase (a) replaces.
    #[tokio::test]
    async fn a_singleton_a_show_swap_prunes_gets_a_removal_mark() {
        let h = show_harness_singleton_720_ep().await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(h.deleted.lock().unwrap().contains(&"told720".to_string()));
        assert!(crate::tasks::removed_since(&h.app.store, now_secs())
            .await
            .contains(&h.old_720_hash));
    }

    /// Ruling 26's carve-out for a show: a pack added directly whose files are still unread is
    /// left alone by every show phase until the scan has read them, though its torrent is listed and
    /// its cached file list shows several episodes. Phase (a2) moves its last served slot and keeps
    /// it, consolidation folds its episodes into a new pack and keeps it, and pack correction leaves
    /// it as it is above the ceiling. Once its files are read, each phase judges it like any other
    /// pack, and prunes or corrects it.
    #[tokio::test]
    async fn an_unread_pack_added_directly_is_left_alone_until_its_files_are_read() {
        // A record added directly that holds `episodes` of the show at `quality`, its files unread.
        let unread = |episodes: Vec<(u32, u32)>, quality: QualitySummary| {
            crate::torrents::TorrentRecord::single_title(&TitleCopy {
                origin: Origin::AddedDirectly,
                provides: episodes.clone(),
                ..ep_record(episodes[0].0, episodes[0].1, quality)
            })
        };
        // A cached file list of `count` episode videos, each longer than a feature.
        let episode_videos = |count: u32| -> Vec<TorrentFile> {
            (1..=count)
                .map(|e| TorrentFile {
                    id: e - 1,
                    path: format!("Pack/S.S01E{e:02}.1080p.mkv"),
                    bytes: 1_500_000_000,
                    selected: 1,
                })
                .collect()
        };

        for read in [false, true] {
            // Phase (a2).
            let f = e4_pack_fixture().await;
            let pack = if read {
                show_torrent(Origin::AddedDirectly, sd_pack_files(false))
            } else {
                unread((1..=4).map(|e| (1, e)).collect(), q_sd_web_unverified())
            };
            f.store
                .put_torrent(PACK.into(), pack.clone())
                .await
                .unwrap();
            cache_files(&f.store, PACK, episode_videos(4)).await;
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&f.app),
                SHOW_TMDB,
                &f.group_hashes,
                Duration::from_secs(0),
            )
            .await;
            assert_eq!(
                slot_hash(&f.store, 4).await,
                "hy4",
                "read={read}: E04 moves"
            );
            assert_eq!(
                f.store.get_torrent(PACK.into()).await,
                (!read).then_some(pack),
                "read={read}: phase (a2) keeps the pack only while its files are unread"
            );

            // Consolidation.
            let opack = if read {
                show_torrent(Origin::AddedDirectly, older_pack_files(false))
            } else {
                unread(vec![(1, 1), (1, 2)], q1080_web())
            };
            let c = consolidate_over_an_older_pack(&opack).await;
            assert_consolidated(&c, &format!("read={read}")).await;
            assert_eq!(
                c.store.get_torrent("opack".into()).await,
                (!read).then_some(opack),
                "read={read}: consolidation keeps the older pack only while its files are unread"
            );

            // Pack correction.
            let mut h = show_harness_pack_2160_with_1080_candidate().await;
            h.set_allow_downgrade(true);
            let over = if read {
                over_ceiling_pack(Origin::AddedDirectly, false)
            } else {
                unread(vec![(1, 1), (1, 2)], q2160_remux())
            };
            h.app
                .store
                .put_torrent(h.pack_hash.clone(), over.clone())
                .await
                .unwrap();
            cache_files(&h.app.store, &h.pack_hash, episode_videos(2)).await;
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&h.app),
                h.tmdb,
                &h.group_hashes,
                Duration::from_secs(0),
            )
            .await;
            assert_eq!(
                h.added.lock().unwrap().is_empty(),
                !read,
                "read={read}: is a replacement staged?"
            );
            assert_eq!(
                h.app.store.get_torrent(h.pack_hash.clone()).await,
                (!read).then_some(over),
                "read={read}: pack correction leaves the pack as it is only while its files are unread"
            );
        }
    }

    /// The owned 720p S01E01 singleton `e720` (listed as `told720`, its slot on it) and an app whose
    /// scraper offers one cached candidate `cand_hash` whose staged torrent `tcand` holds `paths`.
    /// Returns the app and the provider's deleted ids.
    async fn codeless_candidate_app(
        cand_hash: &str,
        description: &str,
        paths: &[&str],
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let store = mem_store().await;
        store
            .put_owned("e720".into(), ep_record(1, 1, q720_web()))
            .await
            .unwrap();
        store
            .put_selection(
                crate::store::episode_slot(SHOW_TMDB, 1, 1),
                SelectionEntry {
                    hash: "e720".into(),
                    file_path: "old720.mkv".into(),
                },
            )
            .await
            .unwrap();
        let cand = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("{description}\nRD+"),
            info_hash: cand_hash.into(),
            file_idx: Some(0),
            file_name: Some(paths[0].into()),
        };
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "told720".into(),
                hash: "e720".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet: Some(AddMagnetResponse {
                id: "tcand".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "tcand".into(),
                hash: cand_hash.into(),
                status: "downloaded".into(),
                files: paths
                    .iter()
                    .enumerate()
                    .map(|(i, p)| TorrentFile {
                        id: i as u32,
                        path: (*p).into(),
                        bytes: 2_000_000_000,
                        selected: 1,
                    })
                    .collect(),
                links: (0..paths.len())
                    .map(|i| format!("https://cdn/c{i}"))
                    .collect(),
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/c0".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(MockScraper {
            candidates: vec![cand],
            ..Default::default()
        });
        (app_with(scraper, provider, store), deleted)
    }

    /// A cached single-file release that names its episode by an absolute number and no code
    /// (`[Group] S - 01 (1080p WEB-DL).mkv`, which acquisition accepts) is adopted by phase (a) like
    /// any single: the slot moves to its file, the worse singleton is pruned and the new record
    /// provides the episode. It used to be staged and deleted again on every pass.
    #[tokio::test]
    async fn singleton_episode_upgrades_to_a_codeless_absolute_numbered_single() {
        let path = "[Group] S - 01 (1080p WEB-DL) [ABCD1234].mkv";
        let (app, deleted) = codeless_candidate_app(
            "habs01",
            "[Group] S - 01 (1080p WEB-DL) [ABCD1234]",
            &[path],
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["e720".into()],
            Duration::from_secs(0),
        )
        .await;
        let sel = app
            .store
            .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
            .await
            .unwrap();
        assert_eq!(
            (sel.hash.as_str(), sel.file_path.as_str()),
            ("habs01", path)
        );
        assert_eq!(
            app.store.get_owned("habs01".into()).await.unwrap().provides,
            vec![(1, 1)]
        );
        assert!(app.store.get_owned("e720".into()).await.is_none());
        assert_eq!(*deleted.lock().unwrap(), vec!["told720".to_string()]);
    }

    /// A code-less single naming ANOTHER episode is that episode's valid single, so staging it for
    /// this one rejects it without remembering it as no single for the tick; a torrent whose files
    /// map to no episode at all (absolute numbers in a pack with no explicit season) is remembered.
    #[tokio::test]
    async fn codeless_candidate_for_another_episode_is_not_remembered_as_no_single() {
        for (paths, remembered) in [
            (vec!["[Group] S - 02 (1080p WEB-DL).mkv"], false),
            (
                vec![
                    "Pack/[Group] S - 01 (1080p WEB-DL).mkv",
                    "Pack/[Group] S - 02 (1080p WEB-DL).mkv",
                ],
                true,
            ),
        ] {
            let (app, deleted) =
                codeless_candidate_app("habs", "[Group] S - 02 (1080p WEB-DL)", &paths).await;
            let mut not_singles = std::collections::HashSet::new();
            let cand = RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "[Group] S - 02 (1080p WEB-DL)\nRD+".into(),
                info_hash: "habs".into(),
                file_idx: Some(0),
                file_name: None,
            };
            let res = stage_episode_candidate(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &ep_record(1, 1, q720_web()).request,
                &release::parse(&cand),
                (1, 1),
                &mut not_singles,
            )
            .await;
            assert!(
                matches!(res, Err(UpgradeSkip::NoChange(_))),
                "{paths:?}: {res:?}"
            );
            assert_eq!(not_singles.contains("habs"), remembered, "{paths:?}");
            assert_eq!(*deleted.lock().unwrap(), vec!["tcand".to_string()]);
        }
    }

    /// The 720p singleton of [`show_harness_singleton_720_ep`] as a record whose files are read: its
    /// episode file at `episode_path`, and with `unplaced` a `Season 02/E01 - Title` file beside
    /// the show.
    fn singleton_720(
        origin: Origin,
        episode_path: &str,
        unplaced: bool,
    ) -> crate::torrents::TorrentRecord {
        let mut files = vec![on_episode(
            episode_path,
            SHOW_TMDB,
            (1, 1),
            Some(q720_web()),
        )];
        if unplaced {
            files.push(beside_the_show(
                "S.S01E01.720p.WEB/Season 02/E01 - Title.mkv",
            ));
        }
        show_torrent(origin, files)
    }

    /// Rule 31: phase (a) prunes the singleton it upgrades, except one added directly that holds a
    /// file DMM could not place: the slot still moves to the better copy, and the old torrent is
    /// kept as it was. A single-file release naming its episode by an absolute number has that file
    /// placed on the episode (rule 12), so it is pruned like any other.
    #[tokio::test]
    async fn singleton_holding_a_file_with_no_episode_code_is_kept_after_its_upgrade() {
        for (episode_path, unplaced) in [
            ("S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv", true),
            ("S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv", false),
            ("[Group] S - 01 (720p WEB) [ABCD1234].mkv", false),
        ] {
            let h = show_harness_singleton_720_ep().await;
            let single = singleton_720(Origin::AddedDirectly, episode_path, unplaced);
            put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
            upgrade_show_episodes_and_packs(
                &UpgradePass::new(&h.app),
                h.tmdb,
                &h.group_hashes,
                Duration::from_secs(0),
            )
            .await;
            assert_eq!(
                h.app
                    .store
                    .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                    .await
                    .unwrap()
                    .hash,
                h.cand_1080_hash,
                "{episode_path}, unplaced={unplaced}: the slot moves to the better copy"
            );
            assert_eq!(
                h.app.store.get_torrent(h.old_720_hash.clone()).await,
                unplaced.then_some(single),
                "{episode_path}, unplaced={unplaced}"
            );
            assert_eq!(
                h.deleted.lock().unwrap().contains(&"told720".to_string()),
                !unplaced
            );
        }
    }

    /// Ruling 29 at phase (a): the episode's only copy is an unchecked 1080p BluRay file in a
    /// singleton added directly that holds a file DMM could not place, which rule 40 keeps after
    /// any swap. A checked 1080p WEB release of the same score would replace it, but dedup ranks the
    /// BluRay copy that stays above it and would remove the new copy, so it is never staged. Over
    /// two visits, with dedup between them, nothing is added.
    #[tokio::test]
    async fn an_unchecked_episode_that_stays_is_not_replaced_by_a_copy_dedup_would_remove() {
        let h = show_harness_singleton_720_ep().await;
        let prefs = AcquisitionConfig::default().prefs;
        let web = QualitySummary::of(&release::parse(&ep_1080_web_candidate()), &prefs);
        let episode_path = "S.S01E01.1080p.BluRay/S.S01E01.1080p.BluRay.mkv";
        let unplaced_path = "S.S01E01.1080p.BluRay/Season 02/E01 - Title.mkv";
        let single = show_torrent(
            Origin::AddedDirectly,
            vec![
                on_episode(
                    episode_path,
                    SHOW_TMDB,
                    (1, 1),
                    Some(QualitySummary {
                        source_tier: 6_000,
                        unverified: true,
                        ..web
                    }),
                ),
                beside_the_show(unplaced_path),
            ],
        );
        put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
        let listing = vec![Torrent {
            id: "told720".into(),
            hash: h.old_720_hash.clone(),
            status: "downloaded".into(),
            ..Default::default()
        }];
        let staged = "S.S01E01.1080p.WEB-DL.mkv";
        let infos = [
            listed_files("told720", &h.old_720_hash, &[episode_path, unplaced_path]),
            listed_files("tep1080", &h.cand_1080_hash, &[staged]),
        ];

        for _ in 0..2 {
            let pass = UpgradePass::new(&h.app);
            pass.listing.set(listing.clone()).unwrap();
            upgrade_show_episodes_and_packs(&pass, h.tmdb, &h.group_hashes, Duration::from_secs(0))
                .await;
            let file = crate::torrents::fixtures::episode_file(
                staged,
                2_000_000_000,
                SHOW_TMDB,
                &[(1, 1)],
            );
            dedup_after_the_idle_window(&h.app, &h.cand_1080_hash, vec![file], &infos).await;
        }

        let added = h.added.lock().unwrap().clone();
        assert!(added.is_empty(), "staged: {added:?}");
        assert_eq!(show_episode_selection(&h.app.store).await, h.old_720_hash);
    }

    /// Rule 31 protects only a torrent added directly: phase (a) prunes a singleton DMM fetched
    /// once it is upgraded, though it holds a file DMM could not place.
    #[tokio::test]
    async fn a_fetched_singleton_holding_a_file_dmm_could_not_place_is_pruned_after_its_upgrade() {
        let h = show_harness_singleton_720_ep().await;
        let single = singleton_720(
            Origin::Fetched,
            "S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv",
            true,
        );
        put_read_torrent(&h.app.store, "told720", &h.old_720_hash, &single).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash
        );
        assert!(h
            .app
            .store
            .get_torrent(h.old_720_hash.clone())
            .await
            .is_none());
        assert!(h.deleted.lock().unwrap().contains(&"told720".to_string()));
    }

    /// Phase (a) reads the copy an episode's slot serves by its file for that episode, as dedup
    /// does. Here the slot of E01 is on a pack's E01 file above the ceiling, while the pack's
    /// largest file has no quality: with `ALLOW_RESOLUTION_DOWNGRADE` off the slot stays, though a
    /// single better than the episode's own 720p singleton is offered, and nothing is staged.
    #[tokio::test]
    async fn a_singleton_upgrade_never_moves_a_slot_off_a_pack_file_above_the_ceiling() {
        let h = show_harness_singleton_720_ep().await;
        let pack = show_torrent(
            Origin::Fetched,
            vec![
                on_episode(
                    "P/S.S01E01.2160p.mkv",
                    SHOW_TMDB,
                    (1, 1),
                    Some(q2160_remux()),
                ),
                crate::torrents::FileRecord {
                    bytes: 3_000_000_000,
                    ..on_episode("P/S.S01E02.mkv", SHOW_TMDB, (1, 2), None)
                },
            ],
        );
        h.app
            .store
            .put_torrent("hp2160".into(), pack.clone())
            .await
            .unwrap();
        h.app
            .store
            .put_selection(
                crate::store::episode_slot(h.tmdb, 1, 1),
                SelectionEntry {
                    hash: "hp2160".into(),
                    file_path: "P/S.S01E01.2160p.mkv".into(),
                },
            )
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &[h.old_720_hash.clone(), "hp2160".to_string()],
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            "hp2160"
        );
        assert!(h.added.lock().unwrap().is_empty(), "{:?}", h.added.lock());
        assert_eq!(h.app.store.get_torrent("hp2160".into()).await, Some(pack));
    }

    #[tokio::test]
    async fn pack_served_episode_upgrade_keeps_pack_serving_other_episodes() {
        // The pack serves E3 AND E4; only E3 (the first served episode, so the sample) has a better
        // single. E3 is repointed, E4 is still evaluated (a later episode with nothing better is
        // skipped, not a reason to stop), and the pack is KEPT because it still serves E4.
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web())],
            &[1, 2, 3, 4],
            &[3, 4],
            q_sd_web_unverified(),
            vec![(3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(slot_hash(&f.store, 3).await, "hy3", "E3 repointed");
        assert_eq!(slot_hash(&f.store, 4).await, PACK, "E4 still on the pack");
        assert!(
            f.store.get_owned(PACK.into()).await.is_some(),
            "pack still serving E4 must be kept"
        );
        assert!(
            !f.deleted.lock().unwrap().contains(&format!("t{PACK}")),
            "pack torrent not deleted"
        );
        assert!(
            f.calls.lock().unwrap().contains(&(Some(1), Some(4))),
            "E4 still scraped after the sample found an upgrade"
        );
    }

    /// Someone is watching E4 from the pack. Moving E3 off the pack would neither prune it nor touch
    /// E4's slot, but the swap still changes what the pack's torrent shows, so it waits.
    #[tokio::test]
    async fn pack_served_episode_waits_while_the_pack_is_being_read() {
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web())],
            &[1, 2, 3, 4],
            &[3, 4],
            q_sd_web_unverified(),
            vec![(3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        f.app.read_activity.touch(PACK).await;
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(60),
        )
        .await
        .deferred;
        assert!(deferred, "the show is retried next pass");
        assert_eq!(slot_hash(&f.store, 3).await, PACK, "E3 stays on the pack");
        assert!(
            f.store.get_owned("hy3".into()).await.is_none(),
            "nothing staged"
        );
    }

    #[tokio::test]
    async fn pack_sample_first_skips_remaining_episodes_when_nothing_better() {
        // A 1080p WEB pack serving E1–E3. The sample (E1) has only a non-improving 720p release, so
        // the rest of the pack is skipped this visit — even though E2 has a better release, it is
        // never scraped: exactly one scrape for the pack.
        let f = pack_fixture(
            &[],
            &[1, 2, 3],
            &[1, 2, 3],
            q1080_web(),
            vec![
                (1, single_candidate(1, "hlow1", "720p", "720p.WEB-DL")),
                (
                    2,
                    single_candidate(2, "hbig2", "1080p", "1080p.BluRay.REMUX"),
                ),
            ],
            false,
        )
        .await;
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(
            f.calls.lock().unwrap().clone(),
            vec![(Some(1), Some(1))],
            "only the sample episode is scraped"
        );
        for e in 1..=3u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK);
        }
        assert!(
            f.deleted.lock().unwrap().is_empty(),
            "nothing staged/deleted"
        );
    }

    #[tokio::test]
    async fn over_ceiling_pack_is_left_to_pack_correction() {
        // A 2160p pack (above the default 1080 ceiling) serving E2 and E3: phase (a2) must not touch
        // it — the only scrape is pack correction's own season scrape (episode 1), never a
        // per-episode scrape for a served episode.
        let f = pack_fixture(
            &[],
            &[1, 2, 3],
            &[2, 3],
            q2160_remux(),
            vec![(2, single_candidate(2, "hy2", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            f.calls.lock().unwrap().clone(),
            vec![(Some(1), Some(1))],
            "only pack correction's season scrape is issued"
        );
        assert_eq!(slot_hash(&f.store, 2).await, PACK);
        assert!(f.store.get_owned(PACK.into()).await.is_some());
    }

    #[tokio::test]
    async fn pack_served_episode_swap_defer_keeps_pack() {
        // The SD-pack shape, but the post-stage prune listing fails: apply_upgrade rolls the staged
        // single back and defers BEFORE any prune — the pack (and its E4 slot) must be intact and
        // the deferral propagated (cursor left unstamped).
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
            true,
        )
        .await;
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(deferred, "a post-stage defer must propagate");
        assert_eq!(slot_hash(&f.store, 4).await, PACK, "E4 still on the pack");
        assert!(f.store.get_owned(PACK.into()).await.is_some(), "pack kept");
        assert!(
            f.store.get_owned("hy4".into()).await.is_none(),
            "staged single rolled back"
        );
        let d = f.deleted.lock().unwrap().clone();
        assert!(d.contains(&"hy4".to_string()), "staged torrent dropped");
        assert!(!d.contains(&format!("t{PACK}")), "pack not deleted");
    }

    #[tokio::test]
    async fn pack_kept_when_an_episode_is_held_only_by_a_pending_copy() {
        // The SD-pack shape, but E3's only other copy is still `Pending` (it may yet be reaped as
        // dead). E4 is upgraded, but the pack — the only settled holder of E3 — must be kept.
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        let mut s3 = f.store.get_owned("s3".into()).await.unwrap();
        s3.status = OwnedStatus::Pending;
        f.store.put_owned("s3".into(), s3).await.unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
        assert!(
            f.store.get_owned(PACK.into()).await.is_some(),
            "pack kept: E3 is otherwise held only by a Pending copy"
        );
        assert!(!f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
    }

    #[tokio::test]
    async fn pack_prune_counts_singles_upgraded_earlier_in_the_tick() {
        // E1's 720p singleton is upgraded (and pruned) by phase (a) this same tick, so E1 is now held
        // only by the NEW single — which the provider listing fetched by the E4 swap doesn't show
        // (the mock listing is static, like TorBox's lagging one right after an add). A single staged
        // earlier this tick still counts as a present holder, so the pack serving E4 is recognised as
        // fully covered once E4 moves, and pruned. (The store RE-READ itself is pinned by
        // `pack_prune_rereads_coverage_after_an_overlapping_pack_is_pruned`.)
        let f = pack_fixture(
            &[(1, q720_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![
                (1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL")),
                (4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL")),
            ],
            false,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            slot_hash(&f.store, 1).await,
            "hy1",
            "E1 upgraded by phase (a)"
        );
        assert!(
            f.store.get_owned("s1".into()).await.is_none(),
            "old E1 pruned"
        );
        assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
        assert!(
            f.store.get_owned(PACK.into()).await.is_none(),
            "pack pruned: every episode it provides is held elsewhere"
        );
    }

    #[tokio::test]
    async fn pack_kept_when_a_covering_copy_has_lapsed_off_the_provider() {
        // The SD-pack shape, but E2's singleton has lapsed off the provider: its owned record is still
        // `Verified` and E2's slot still names it, yet its torrent is gone from the listing — so the
        // VFS falls back to the pack for E2. E4 is still upgraded, but the pack (the only PRESENT
        // holder of E2) must be kept, not pruned on the strength of an absent record.
        let f = pack_fixture_with(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
            PackOpts {
                absent: vec!["s2".into()],
                ..Default::default()
            },
        )
        .await;
        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;
        assert!(!deferred);
        assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
        assert!(
            f.store.get_owned(PACK.into()).await.is_some(),
            "pack kept: it is the only present holder of E2"
        );
        let d = f.deleted.lock().unwrap().clone();
        assert!(!d.contains(&format!("t{PACK}")), "pack not deleted: {d:?}");
    }

    #[tokio::test]
    async fn pack_pruned_once_its_last_two_served_episodes_move_in_one_tick() {
        // The pack serves E3 AND E4 and both have a better single. E3 moves first (the pack still
        // serves E4 → kept); then E4 moves and the pack is pruned — E3 is now held by the single
        // staged moments earlier this tick, which counts as present even though the listing fetched
        // by the E4 swap doesn't show that just-added torrent (static mock listing).
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web())],
            &[1, 2, 3, 4],
            &[3, 4],
            q_sd_web_unverified(),
            vec![
                (3, single_candidate(3, "hy3", "1080p", "1080p.WEB-DL")),
                (4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL")),
            ],
            false,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&f.store, 3).await, "hy3", "E3 repointed");
        assert_eq!(slot_hash(&f.store, 4).await, "hy4", "E4 repointed");
        assert!(
            f.store.get_owned(PACK.into()).await.is_none(),
            "pack pruned once it serves nothing and every episode is held elsewhere"
        );
        assert!(f.deleted.lock().unwrap().contains(&format!("t{PACK}")));
    }

    #[tokio::test]
    async fn pack_prune_rereads_coverage_after_an_overlapping_pack_is_pruned() {
        // Two overlapping SD packs both provide E1–E4: P1 serves E1, P2 serves E2 (E3/E4 have no
        // managed selection). Better singles exist for E1 and E2. P1 goes first: once E1 moves, P1
        // serves nothing and P2 still holds E2–E4 → P1 is pruned. Then E2 moves off P2, and P2 must
        // be KEPT — it is now the only holder of E3/E4. A tick-start snapshot would still count the
        // already-pruned P1 as coverage and delete P2 too, losing E3/E4.
        let store = mem_store().await;
        for (h, e) in [("p1", 1u32), ("p2", 2)] {
            let rec = TitleCopy {
                provides: PACK_E1_E4.to_vec(),
                ..ep_record(1, 1, q_sd_web_unverified())
            };
            store.put_owned(h.into(), rec).await.unwrap();
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: h.into(),
                        file_path: format!("{h}/S.s01e{e:02}.avi"),
                    },
                )
                .await
                .unwrap();
        }
        let h1 = single_candidate(1, "h1", "1080p", "1080p.WEB-DL");
        let h2 = single_candidate(2, "h2", "1080p", "1080p.WEB-DL");
        let by_id: std::collections::HashMap<String, TorrentInfo> = [&h1, &h2]
            .iter()
            .map(|c| (c.info_hash.clone(), single_file_info(c)))
            .collect();
        let scraper = Arc::new(EpisodeScraper {
            by_episode: [(1, vec![h1]), (2, vec![h2])].into_iter().collect(),
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: ["p1", "p2"]
                .iter()
                .map(|h| Torrent {
                    id: format!("t{h}"),
                    hash: h.to_string(),
                    status: "downloaded".into(),
                    ..Default::default()
                })
                .collect(),
            torrent_info_by_id: by_id,
            resolved_url: Some("https://cdn/staged".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(scraper, provider, store.clone());
        let group = vec!["p1".to_string(), "p2".to_string()];
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(slot_hash(&store, 1).await, "h1", "E1 repointed");
        assert_eq!(slot_hash(&store, 2).await, "h2", "E2 repointed");
        let d = deleted.lock().unwrap().clone();
        assert!(store.get_owned("p1".into()).await.is_none(), "P1 pruned");
        assert!(d.contains(&"tp1".to_string()), "P1 deleted: {d:?}");
        assert!(
            store.get_owned("p2".into()).await.is_some(),
            "P2 kept: the only remaining holder of E3/E4"
        );
        assert!(!d.contains(&"tp2".to_string()), "P2 not deleted: {d:?}");
    }

    #[tokio::test]
    async fn multi_episode_candidate_is_staged_at_most_once_per_tick() {
        // An SD pack serves E1–E3; Torrentio lists the same BluRay season pack under every episode
        // query (an improving candidate each time). Staging it for E1 resolves to a multi-episode
        // pack, which the per-episode path can never adopt — so it must not be re-staged (add +
        // cached poll + delete) for E2 and E3 this tick. Its name doesn't say it is a pack (no
        // season token: `is_pack_stream`), so only staging finds out.
        let season_pack = |e: u32| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.Complete.1080p.BluRay.x265\nRD+".into(),
            info_hash: "hseason".into(),
            file_idx: Some(e as usize - 1),
            file_name: Some(format!("S.S01E{e:02}.1080p.BluRay.x265.mkv")),
        };
        let pack_info = TorrentInfo {
            id: "hseason".into(),
            hash: "hseason".into(),
            status: "downloaded".into(),
            files: (1..=3u32)
                .map(|e| TorrentFile {
                    id: e - 1,
                    path: format!("S.S01.1080p.BluRay/S.S01E{e:02}.1080p.BluRay.x265.mkv"),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: (1..=3u32).map(|e| format!("https://cdn/s{e}")).collect(),
            ..Default::default()
        };
        let f = pack_fixture_with(
            &[],
            &[1, 2, 3],
            &[1, 2, 3],
            q_sd_web_unverified(),
            (1..=3u32).map(|e| (e, season_pack(e))).collect(),
            PackOpts {
                infos: vec![pack_info],
                ..Default::default()
            },
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        let d = f.deleted.lock().unwrap().clone();
        assert_eq!(
            d.iter().filter(|h| *h == "hseason").count(),
            1,
            "the season pack is staged (and dropped) once, not once per served episode: {d:?}"
        );
        // The sample's only improving candidates were packs the per-episode path can never adopt,
        // so the rest of the pack is skipped, as for a sample with no improving candidate at all.
        assert_eq!(
            f.calls.lock().unwrap().clone(),
            vec![(Some(1), Some(1))],
            "only the sample episode is scraped"
        );
        for e in 1..=3u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} still on the pack");
        }
        assert!(f.store.get_owned(PACK.into()).await.is_some(), "pack kept");
    }

    /// The BluRay season pack `hseason` as Torrentio lists it under S01E`e`'s query, and its staged
    /// torrent: one selected file per episode in `files`. Its name doesn't say it is a pack (no
    /// season token: `is_pack_stream`), so the per-episode phases find out only by staging it.
    fn listed_season_pack(e: u32, files: &[String]) -> (RawCandidate, TorrentInfo) {
        let raw = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.Complete.1080p.BluRay.x265\nRD+".into(),
            info_hash: "hseason".into(),
            file_idx: Some(e as usize - 1),
            file_name: Some(format!("S.S01E{e:02}.1080p.BluRay.x265.mkv")),
        };
        let info = TorrentInfo {
            id: "hseason".into(),
            hash: "hseason".into(),
            status: "downloaded".into(),
            files: files
                .iter()
                .zip(0u32..)
                .map(|(path, id)| TorrentFile {
                    id,
                    path: path.clone(),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        };
        (raw, info)
    }

    /// A season pack whose torrent name says so (`S.S01.1080p…`, Torrentio's file line naming the
    /// episode inside it) is dropped by the per-episode phases before ranking: phase (a) stages
    /// nothing for the singleton, and the pack's sample ranks no candidate, so its other episodes
    /// aren't scraped either. Neither phase could adopt it.
    #[tokio::test]
    async fn a_season_pack_named_as_one_is_never_staged_by_the_per_episode_phases() {
        let pack = |e: u32| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!(
                "S.S01.1080p.BluRay.x265\nS.S01E{e:02}.1080p.BluRay.x265.mkv\nRD+"
            ),
            info_hash: "hseason".into(),
            file_idx: Some(e as usize - 1),
            file_name: Some(format!("S.S01E{e:02}.1080p.BluRay.x265.mkv")),
        };
        let f = pack_fixture_with(
            &[(1, q720_web())],
            &[2, 3],
            &[2, 3],
            q_sd_web_unverified(),
            (1..=3u32).map(|e| (e, pack(e))).collect(),
            PackOpts::default(),
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::ZERO,
        )
        .await;
        assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
        assert_eq!(
            f.calls.lock().unwrap().clone(),
            vec![(Some(1), Some(1)), (Some(1), Some(2))],
            "phase (a)'s scrape and the pack's sample only"
        );
        assert_eq!(slot_hash(&f.store, 1).await, "s1");
        for e in 2..=3u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} still on the pack");
        }
    }

    /// Phase (a) stages the season pack for a singleton and finds it is no single; a pack serving
    /// the season's other episodes, whose sample lists only that same pack, is then skipped
    /// without staging it again or scraping its remaining episodes.
    #[tokio::test]
    async fn a_pack_whose_sample_lists_only_a_known_pack_is_skipped_unstaged() {
        let files: Vec<String> = (1..=3u32)
            .map(|e| format!("S.S01.1080p.BluRay/S.S01E{e:02}.1080p.BluRay.x265.mkv"))
            .collect();
        let f = pack_fixture_with(
            &[(1, q720_web())],
            &[2, 3],
            &[2, 3],
            q_sd_web_unverified(),
            (1..=3u32)
                .map(|e| (e, listed_season_pack(e, &files).0))
                .collect(),
            PackOpts {
                infos: vec![listed_season_pack(1, &files).1],
                ..Default::default()
            },
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            f.added.lock().unwrap().clone(),
            vec!["hseason".to_string()],
            "staged once, by phase (a)"
        );
        assert_eq!(
            f.calls.lock().unwrap().clone(),
            vec![(Some(1), Some(1)), (Some(1), Some(2))],
            "phase (a)'s scrape and the pack's sample only"
        );
        assert_eq!(slot_hash(&f.store, 1).await, "s1");
        for e in 2..=3u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} still on the pack");
        }
    }

    /// A staged torrent none of whose files `parse_se_all` decodes (the episode code sits only in a
    /// directory here) can never be a single for any episode: it is staged once per tick, not once
    /// per episode whose scrape lists it.
    #[tokio::test]
    async fn a_candidate_with_no_decodable_episode_is_staged_once_per_tick() {
        let files: Vec<String> = (1..=3u32)
            .map(|e| format!("Season 01/E{e:02}.mkv"))
            .collect();
        let f = pack_fixture_with(
            &[(1, q720_web()), (2, q720_web()), (3, q720_web())],
            &[4, 5],
            &[4, 5],
            q1080_web(),
            (1..=3u32)
                .map(|e| (e, listed_season_pack(e, &files).0))
                .collect(),
            PackOpts {
                infos: vec![listed_season_pack(1, &files).1],
                ..Default::default()
            },
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::ZERO,
        )
        .await;
        assert_eq!(
            f.added.lock().unwrap().clone(),
            vec!["hseason".to_string()],
            "staged once, not once per singleton"
        );
        for e in 1..=3u32 {
            assert_eq!(
                slot_hash(&f.store, e).await,
                format!("s{e}"),
                "E{e} unchanged"
            );
        }
    }

    #[tokio::test]
    async fn pack_correction_never_stages_a_single_adopted_earlier_in_the_tick() {
        // E1 is a 720p singleton with a better 1080p single available; E2–E3 come from a 2160p pack
        // above the ceiling (corrective downgrade ON). Phase (a) adopts the E1 single. Pack
        // correction then scrapes episode 1 of the season, where that same single is listed: it must
        // be recognised as already owned and never re-staged — on TorBox a re-add of an owned
        // infohash returns the SAME torrent id (as the mock does), so the coverage-miss cleanup would
        // delete the freshly-adopted single out from under its record and selection.
        let f = pack_fixture(
            &[(1, q720_web())],
            &[2, 3],
            &[2, 3],
            q2160_remux(),
            vec![(1, single_candidate(1, "hy1", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        {
            let mut cfg = (*f.app.config.get()).clone();
            cfg.allow_resolution_downgrade = true;
            f.app.config.set(cfg);
        }
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            slot_hash(&f.store, 1).await,
            "hy1",
            "E1 upgraded by phase (a)"
        );
        assert!(f.store.get_owned("hy1".into()).await.is_some());
        let d = f.deleted.lock().unwrap().clone();
        assert!(
            !d.contains(&"hy1".to_string()),
            "the adopted single is never deleted: {d:?}"
        );
        assert_eq!(slot_hash(&f.store, 2).await, PACK);
        assert!(f.store.get_owned(PACK.into()).await.is_some());
    }

    /// A cached S01 BluRay x264 1080p season pack (hash [`PACK`]) as Torrentio lists it under episode
    /// `e`'s query (the stream points at that episode's file in the pack).
    fn bluray_x264_pack_raw(e: u32) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01.1080p.BluRay.x264-GRP\n👤 20 💾 4.4 GB\nRD+".into(),
            info_hash: PACK.into(),
            file_idx: Some(e as usize - 1),
            file_name: Some(format!("Show.S01E{e:02}.1080p.BluRay.x264-GRP.mkv")),
        }
    }

    /// A cached WEB-DL x265 1080p single for S01E`e` — it OUT-SCORES the BluRay x264 pack (the +5k
    /// HEVC bonus outweighs the 3k BluRay-over-WEB tier gap) at a LOWER source tier.
    fn web_x265_single_raw(e: u32) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("Show.S01E{e:02}.1080p.WEB-DL.x265-GRP\n👤 20 💾 1.1 GB\nRD+"),
            info_hash: format!("hweb{e}"),
            file_idx: Some(0),
            file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x265-GRP.mkv")),
        }
    }

    /// One show visit offline: the real [`try_upgrade_show`] on the CURRENT group, with the aired
    /// set injected in place of the TMDB lookup.
    async fn show_upgrade_visit(app: &AppState, aired: &[(u32, u32)]) {
        let hashes = current_show_hashes(app, SHOW_TMDB).await;
        let _ = try_upgrade_show(
            &UpgradePass::new(app),
            SHOW_TMDB,
            &hashes,
            &[],
            Duration::from_secs(0),
            &canned_aired(aired, Arc::new(AtomicUsize::new(0))),
        )
        .await;
    }

    /// An injected aired-episode lookup returning `aired` (a complete lookup) and counting its calls.
    fn canned_aired(
        aired: &[(u32, u32)],
        calls: Arc<AtomicUsize>,
    ) -> impl Fn(u64) -> std::future::Ready<crate::tasks::AiredEpisodes> {
        let aired = aired.to_vec();
        move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(crate::tasks::AiredEpisodes {
                pairs: aired.clone(),
                complete: true,
                absent_seasons: Vec::new(),
                complete_for_the_plan: true,
            })
        }
    }

    /// A show whose TMDB entry lists no aired regular episode (only specials, no air dates yet, or
    /// only future episodes) has nothing to consolidate into: the visit is evaluated (`NoChange`,
    /// cursor stamped), not deferred on every pass like a failed lookup.
    #[tokio::test]
    async fn a_show_with_no_aired_episode_is_evaluated_not_deferred() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            ..Default::default()
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let lookup = |complete: bool| {
            move |_: u64| {
                std::future::ready(crate::tasks::AiredEpisodes {
                    pairs: vec![],
                    complete,
                    absent_seasons: Vec::new(),
                    complete_for_the_plan: complete,
                })
            }
        };
        let r = try_consolidate_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &[],
            &[],
            Duration::ZERO,
            &lookup(true),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::NoChange(_))), "{r:?}");
        // A failed lookup (incomplete, nothing known) still defers.
        let r = try_consolidate_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &[],
            &[],
            Duration::ZERO,
            &lookup(false),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::Deferred(_))), "{r:?}");
        // The whole pass stamps the show's cursor.
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await,
            0
        );
        run_upgrade_once_with(
            &app,
            canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
            lookup(true),
        )
        .await;
        assert!(store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await > 0);
    }

    /// The observable show state: owned hashes (sorted) and each episode slot's hash.
    async fn show_state(store: &Store, episodes: u32) -> (Vec<String>, Vec<String>) {
        let mut owned: Vec<String> = store
            .all_copies()
            .await
            .into_iter()
            .filter(|(_, r)| r.request.tmdb_id == SHOW_TMDB)
            .map(|(h, _)| h)
            .collect();
        owned.sort();
        let mut slots = Vec::new();
        for e in 1..=episodes {
            slots.push(slot_hash(store, e).await);
        }
        (owned, slots)
    }

    #[tokio::test]
    async fn pack_served_split_and_consolidation_converge() {
        // A season held as a cached BluRay x264 1080p pack serving every slot, while cached WEB-DL
        // x265 1080p singles exist for every episode. The singles score HIGHER (HEVC) but sit at a
        // LOWER source tier, so consolidation — which judges "no regression" on tier + resolution —
        // would re-adopt the pack over them. Phase (a2) must therefore not split the pack into them:
        // otherwise every visit splits the season (N adds, pack pruned) and consolidation folds it
        // back (pack re-added, N singles pruned), forever. The listing reflects adds and deletes, so
        // a pruned pack really could be re-staged.
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let pack_q = QualitySummary::of(&release::parse(&bluray_x264_pack_raw(1)), &prefs);
        let single_q = QualitySummary::of(&release::parse(&web_x265_single_raw(1)), &prefs);
        assert!(
            single_q.score > pack_q.score && single_q.source_tier < pack_q.source_tier,
            "fixture: the single out-scores the pack at a lower tier ({single_q:?} vs {pack_q:?})"
        );
        assert_eq!(
            release::is_target_improvement(&pack_q, &single_q, &prefs),
            release::Improvement::None,
            "a same-resolution tier drop is not an upgrade, whatever the score"
        );
        let pack_info = TorrentInfo {
            id: PACK.into(),
            hash: PACK.into(),
            status: "downloaded".into(),
            files: (1..=3u32)
                .map(|e| TorrentFile {
                    id: e - 1,
                    path: format!(
                        "Show.S01.1080p.BluRay.x264-GRP/Show.S01E{e:02}.1080p.BluRay.x264-GRP.mkv"
                    ),
                    bytes: 1_500_000_000,
                    selected: 1,
                })
                .collect(),
            links: (1..=3u32).map(|e| format!("https://cdn/p{e}")).collect(),
            ..Default::default()
        };
        let f = pack_fixture_with(
            &[],
            &[1, 2, 3],
            &[1, 2, 3],
            pack_q,
            (1..=3u32)
                .flat_map(|e| [(e, web_x265_single_raw(e)), (e, bluray_x264_pack_raw(e))])
                .collect(),
            PackOpts {
                infos: vec![pack_info],
                live_listing: true,
                ..Default::default()
            },
        )
        .await;
        let aired = [(1, 1), (1, 2), (1, 3)];

        show_upgrade_visit(&f.app, &aired).await;
        let after_first = show_state(&f.store, 3).await;
        let (adds, deletes) = (
            f.added.lock().unwrap().len(),
            f.deleted.lock().unwrap().len(),
        );
        show_upgrade_visit(&f.app, &aired).await;
        assert_eq!(
            show_state(&f.store, 3).await,
            after_first,
            "a second visit changes no owned record or slot"
        );
        assert_eq!(
            f.added.lock().unwrap()[adds..].to_vec(),
            Vec::<String>::new(),
            "a second visit stages nothing"
        );
        assert_eq!(
            f.deleted.lock().unwrap()[deletes..].to_vec(),
            Vec::<String>::new(),
            "a second visit deletes nothing"
        );
        assert_eq!(
            after_first,
            (vec![PACK.to_string()], vec![PACK.to_string(); 3]),
            "the pack is never split into lower-tier singles"
        );
        assert_eq!(
            f.added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "no lower-tier single is ever staged for a pack-served slot"
        );
    }

    #[tokio::test]
    async fn unverified_pack_split_into_equal_singles_is_refolded_at_most_once() {
        // An UNVERIFIED MKV WEB-DL x265 1080p pack (its probed file's tracks couldn't be read) serving
        // every slot, with equal-tier/resolution, slightly higher-scoring singles available. The
        // unverified rule lets phase (a2) split it into the (checked) singles, and consolidation —
        // whose no-regression gate the equal pack passes — folds it back in the same visit (the
        // listing reflects adds and deletes, so the pruned pack can be re-staged). But consolidation
        // adopts only a probe `Pass` and records the pack VERIFIED, so (a2) can't split it again: the
        // later visits change nothing (no split/re-fold cycle).
        let pack_raw = |e: u32| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01.1080p.WEB-DL.x265-GRP\n👤 20 💾 4.4 GB\nRD+".into(),
            info_hash: PACK.into(),
            file_idx: Some(e as usize - 1),
            file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x265-GRP.mkv")),
        };
        let single_raw = |e: u32| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("Show.S01E{e:02}.1080p.WEB-DL.x265-OTHER\n👤 400 💾 1.1 GB\nRD+"),
            info_hash: format!("hweb{e}"),
            file_idx: Some(0),
            file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x265-OTHER.mkv")),
        };
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let pack_q = QualitySummary {
            unverified: true,
            ..QualitySummary::of(&release::parse(&pack_raw(1)), &prefs)
        };
        let single_q = QualitySummary::of(&release::parse(&single_raw(1)), &prefs);
        assert!(
            single_q.score >= pack_q.score
                && single_q.source_tier == pack_q.source_tier
                && single_q.resolution == pack_q.resolution,
            "fixture: equal tier/res, single scores >= pack ({single_q:?} vs {pack_q:?})"
        );
        let pack_info = TorrentInfo {
            id: PACK.into(),
            hash: PACK.into(),
            status: "downloaded".into(),
            files: (1..=3u32)
                .map(|e| TorrentFile {
                    id: e - 1,
                    path: format!("Show.S01/Show.S01E{e:02}.1080p.WEB-DL.x265-GRP.mkv"),
                    bytes: 1_500_000_000,
                    selected: 1,
                })
                .collect(),
            links: (1..=3u32).map(|e| format!("https://cdn/p{e}")).collect(),
            ..Default::default()
        };
        let f = pack_fixture_with(
            &[],
            &[1, 2, 3],
            &[1, 2, 3],
            pack_q,
            (1..=3u32)
                .flat_map(|e| [(e, single_raw(e)), (e, pack_raw(e))])
                .collect(),
            PackOpts {
                infos: vec![pack_info],
                live_listing: true,
                ..Default::default()
            },
        )
        .await;
        let aired = [(1, 1), (1, 2), (1, 3)];

        show_upgrade_visit(&f.app, &aired).await;
        let after_first = show_state(&f.store, 3).await;
        let singles: Vec<String> = (1..=3u32).map(|e| format!("hweb{e}")).collect();
        // Visit 1 split the pack (staging each single, pruning the pack) and then re-folded it
        // (re-staging the pack, pruning the singles).
        let mut expected_adds = singles.clone();
        expected_adds.push(PACK.to_string());
        assert_eq!(
            f.added.lock().unwrap().clone(),
            expected_adds,
            "visit 1 stages the singles, then re-stages the pack"
        );
        let mut expected_deletes = vec![format!("t{PACK}")];
        expected_deletes.extend(singles.iter().cloned());
        expected_deletes.sort();
        let mut deleted = f.deleted.lock().unwrap().clone();
        deleted.sort();
        assert_eq!(
            deleted, expected_deletes,
            "visit 1 prunes the pack, then the singles it was folded back over"
        );
        assert_eq!(
            after_first,
            (vec![PACK.to_string()], vec![PACK.to_string(); 3]),
            "the pack serves the season again after visit 1"
        );
        let (adds, deletes) = (
            f.added.lock().unwrap().len(),
            f.deleted.lock().unwrap().len(),
        );
        for visit in 2..=3 {
            show_upgrade_visit(&f.app, &aired).await;
            assert_eq!(
                show_state(&f.store, 3).await,
                after_first,
                "visit {visit} changes no owned record or slot"
            );
        }
        assert_eq!(
            f.added.lock().unwrap()[adds..].to_vec(),
            Vec::<String>::new(),
            "later visits stage nothing"
        );
        assert_eq!(
            f.deleted.lock().unwrap()[deletes..].to_vec(),
            Vec::<String>::new(),
            "later visits delete nothing"
        );
        // The re-folded pack is now a CHECKED copy, so the unverified rule can't split it again.
        let q = f
            .store
            .get_owned(PACK.into())
            .await
            .unwrap()
            .quality
            .unwrap();
        assert!(!q.unverified, "the re-folded pack is recorded verified");
    }

    /// A cached S01 WEB-DL x264 1080p season pack (hash [`PACK`]) as Torrentio lists it under episode
    /// `e`'s query — the same source tier as [`web_x265_single_raw`], below
    /// [`bluray_x264_single_raw`].
    fn web_x264_pack_raw(e: u32) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01.1080p.WEB-DL.x264-GRP\n👤 20 💾 12 GB\nRD+".into(),
            info_hash: PACK.into(),
            file_idx: Some(e as usize - 1),
            file_name: Some(format!("Show.S01E{e:02}.1080p.WEB-DL.x264-GRP.mkv")),
        }
    }

    /// A cached BluRay x264 1080p single for S01E`e`.
    fn bluray_x264_single_raw(e: u32) -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("Show.S01E{e:02}.1080p.BluRay.x264-BD\n👤 20 💾 2 GB\nRD+"),
            info_hash: format!("hbd{e}"),
            file_idx: Some(0),
            file_name: Some(format!("Show.S01E{e:02}.1080p.BluRay.x264-BD.mkv")),
        }
    }

    #[tokio::test]
    async fn pack_split_singles_upgrade_and_consolidation_converge() {
        // All three show passes must agree on "better", or one undoes another. A season served by a
        // WEB-DL x264 1080p pack; per episode, cached BluRay x264 1080p singles (a higher tier, so
        // (a2) splits the pack into them) and WEB-DL x265 1080p singles (they out-score the BluRay
        // singles on HEVC's bonus, at a LOWER tier). Were phase (a) to swap the BluRay singles for
        // the WEB x265 ones, consolidation (tier + resolution only) would fold those back into the
        // pruned WEB pack, which (a2) splits again on the next visit: a two-visit cycle of ~N+2
        // adds, deletes and probes per visit. The listing reflects adds and deletes, so the pruned
        // pack really can be re-staged.
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let q = |c: &RawCandidate| QualitySummary::of(&release::parse(c), &prefs);
        let (pack_q, bd_q, hv_q) = (
            q(&web_x264_pack_raw(1)),
            q(&bluray_x264_single_raw(1)),
            q(&web_x265_single_raw(1)),
        );
        assert_eq!(
            release::is_target_improvement(&pack_q, &bd_q, &prefs),
            release::Improvement::Upgrade,
            "fixture: the BluRay single is an upgrade over the WEB pack"
        );
        assert!(
            hv_q.score > bd_q.score && hv_q.source_tier < bd_q.source_tier,
            "fixture: the WEB x265 single out-scores the BluRay one at a lower tier"
        );
        let pack_info = TorrentInfo {
            id: PACK.into(),
            hash: PACK.into(),
            status: "downloaded".into(),
            files: (1..=3u32)
                .map(|e| TorrentFile {
                    id: e - 1,
                    path: format!(
                        "Show.S01.1080p.WEB-DL.x264-GRP/Show.S01E{e:02}.1080p.WEB-DL.x264-GRP.mkv"
                    ),
                    bytes: 4_000_000_000,
                    selected: 1,
                })
                .collect(),
            links: (1..=3u32).map(|e| format!("https://cdn/p{e}")).collect(),
            ..Default::default()
        };
        let f = pack_fixture_with(
            &[],
            &[1, 2, 3],
            &[1, 2, 3],
            pack_q,
            (1..=3u32)
                .flat_map(|e| {
                    [
                        (e, bluray_x264_single_raw(e)),
                        (e, web_x265_single_raw(e)),
                        (e, web_x264_pack_raw(e)),
                    ]
                })
                .collect(),
            PackOpts {
                infos: vec![pack_info],
                live_listing: true,
                ..Default::default()
            },
        )
        .await;
        let aired = [(1, 1), (1, 2), (1, 3)];

        show_upgrade_visit(&f.app, &aired).await;
        let bluray: Vec<String> = (1..=3u32).map(|e| format!("hbd{e}")).collect();
        assert_eq!(
            show_state(&f.store, 3).await,
            (bluray.clone(), bluray.clone()),
            "visit 1 moves every episode to its BluRay single and prunes the WEB pack"
        );
        assert_eq!(
            f.deleted.lock().unwrap().clone(),
            vec![format!("t{PACK}")],
            "visit 1 deletes only the superseded pack"
        );
        let (adds, deletes) = (
            f.added.lock().unwrap().len(),
            f.deleted.lock().unwrap().len(),
        );
        for visit in 2..=4 {
            show_upgrade_visit(&f.app, &aired).await;
            assert_eq!(
                show_state(&f.store, 3).await,
                (bluray.clone(), bluray.clone()),
                "visit {visit} changes no owned record or slot"
            );
        }
        assert_eq!(
            f.added.lock().unwrap()[adds..].to_vec(),
            Vec::<String>::new(),
            "later visits stage nothing (neither the lower-tier singles nor the pruned pack)"
        );
        assert_eq!(
            f.deleted.lock().unwrap()[deletes..].to_vec(),
            Vec::<String>::new(),
            "later visits delete nothing"
        );
    }

    #[tokio::test]
    async fn pack_served_episode_is_not_split_into_a_lower_tier_single_at_higher_resolution() {
        // A 720p BluRay pack serving every slot; 1080p WEB-DL singles are upgrades over it by
        // resolution. Phase (a2) still splits a pack only into singles at least as good on BOTH
        // axes (consolidation's per-axis test): nothing is staged, and the sample-first bound stops
        // the pack after its first served episode.
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let pack_raw = RawCandidate {
            name: "Torrentio\n720p".into(),
            description: "Show.S01.720p.BluRay.x264-GRP\nRD+".into(),
            info_hash: PACK.into(),
            file_idx: Some(0),
            file_name: Some("Show.S01E01.720p.BluRay.x264-GRP.mkv".into()),
        };
        let pack_q = QualitySummary::of(&release::parse(&pack_raw), &prefs);
        let single = |e: u32| single_candidate(e, &format!("hw{e}"), "1080p", "1080p.WEB-DL");
        assert_eq!(
            release::is_target_improvement(
                &pack_q,
                &QualitySummary::of(&release::parse(&single(1)), &prefs),
                &prefs
            ),
            release::Improvement::Upgrade,
            "fixture: the 1080p WEB single is an upgrade over the 720p BluRay pack"
        );
        let f = pack_fixture(
            &[],
            &[1, 2, 3],
            &[1, 2, 3],
            pack_q,
            (1..=3u32).map(|e| (e, single(e))).collect(),
            false,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            f.added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "no lower-tier single is staged for a pack-served slot"
        );
        for e in 1..=3u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
        }
        assert_eq!(
            f.calls.lock().unwrap().clone(),
            vec![(Some(1), Some(1))],
            "sample-first: one scrape for the unimprovable pack"
        );
    }

    /// A cached 1080p WEB-DL x265 single for S01E04 tagged Russian by name AND Torrentio flag — it
    /// out-scores [`eng_x264_e4_raw`] on raw prefs (HEVC), where `AUDIO_LANGUAGE=original` has no
    /// per-title language to penalise it with.
    fn rus_x265_e4_raw() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01E04.1080p.WEB-DL.x265.Rus\n👤 50 💾 2.1 GB\n🇷🇺\nRD+".into(),
            info_hash: "hrus4".into(),
            file_idx: Some(0),
            file_name: Some("Show.S01E04.1080p.WEB-DL.x265.Rus.mkv".into()),
        }
    }
    fn eng_x264_e4_raw() -> RawCandidate {
        RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "Show.S01E04.1080p.WEB-DL.x264.ENG\n👤 5 💾 1.1 GB\n🇬🇧\nRD+".into(),
            info_hash: "heng4".into(),
            file_idx: Some(0),
            file_name: Some("Show.S01E04.1080p.WEB-DL.x264.ENG.mkv".into()),
        }
    }

    #[tokio::test]
    async fn pack_served_episode_stages_the_original_language_release_first() {
        // An English-original show whose E4 is served by an SD pack. A Russian-tagged
        // single (name + 🇷🇺) and an English one both improve it; the Russian one scores higher on
        // the raw prefs (HEVC). Candidates are ORDERED with the title's resolved audio (as
        // acquisition ranks), so the English release is staged first — and, passing the probe, is
        // the one adopted; the Russian release is never staged.
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let raw = |c: &RawCandidate| QualitySummary::of(&release::parse(c), &prefs).score;
        assert!(
            raw(&rus_x265_e4_raw()) > raw(&eng_x264_e4_raw()),
            "fixture: the Russian release out-scores the English one on raw prefs"
        );
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, rus_x265_e4_raw()), (4, eng_x264_e4_raw())],
            false,
        )
        .await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            f.added.lock().unwrap().clone(),
            vec!["heng4".to_string()],
            "the English release is staged first (and the Russian one never)"
        );
        assert_eq!(slot_hash(&f.store, 4).await, "heng4", "E4 moved to English");
        let stored = f.store.get_owned("heng4".into()).await.unwrap();
        assert_eq!(
            stored.quality.unwrap().score,
            raw(&eng_x264_e4_raw()),
            "the stored score stays on the raw prefs (consistent with every other stored score)"
        );
    }

    #[tokio::test]
    async fn consolidation_stages_the_original_language_pack_first() {
        // The pack ranker orders by the title's resolved audio too: of two cached BluRay 1080p
        // full-season packs that both pass the no-regression gate, the English one is staged before
        // a Russian-tagged one that scores higher on the raw prefs (HEVC).
        let rus = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.BluRay.x265.Rus\n🇷🇺\nRD+".into(),
            info_hash: "hrus".into(),
            file_idx: None,
            file_name: None,
        };
        let eng = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.2019.S01.1080p.BluRay.x264.ENG\n🇬🇧\nRD+".into(),
            info_hash: "heng".into(),
            file_idx: None,
            file_name: None,
        };
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let raw = |c: &RawCandidate| QualitySummary::of(&release::parse(c), &prefs).score;
        assert!(
            raw(&rus) > raw(&eng),
            "fixture: raw order puts Russian first"
        );
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let pack = |h: &str| TorrentInfo {
            id: h.into(),
            hash: h.into(),
            ..pack_info()
        };
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            torrent_info_by_id: [
                ("hrus".to_string(), pack("hrus")),
                ("heng".into(), pack("heng")),
            ]
            .into_iter()
            .collect(),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![rus, eng],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert_eq!(
            added.lock().unwrap().clone(),
            vec!["heng".to_string()],
            "the English pack is staged first (and adopted)"
        );
        assert!(store.get_owned("heng".into()).await.is_some());
    }

    #[tokio::test]
    async fn movie_upgrade_never_adopts_a_release_acquisition_ranks_below_the_owned_copy() {
        // An English-original movie held as a 1080p WEB-DL tagged ENG. A cached 1080p BluRay tagged
        // Russian (name + 🇷🇺) is a category jump on the RAW prefs (a higher tier, a higher score),
        // but under the title's resolved audio — how acquisition ranks — its wrong-language penalty
        // puts it BELOW the owned copy. Its untagged audio tracks would pass the probe, so it must
        // never be staged. The same release tagged English is adopted (control).
        let prefs = crate::config::AcquisitionConfig::default().prefs;
        let owned_q = QualitySummary::of(
            &release::parse(&RawCandidate {
                name: "Torrentio\n1080p".into(),
                description: "M.2020.1080p.WEB-DL.x264.ENG\n👤 50 💾 4 GB\n🇬🇧\nRD+".into(),
                info_hash: "hold".into(),
                file_idx: Some(0),
                file_name: Some("M.2020.1080p.WEB-DL.x264.ENG.mkv".into()),
            }),
            &prefs,
        );
        let cand = |tag: &str, flag: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: format!("M.2020.1080p.BluRay.x264.{tag}\n👤 50 💾 8 GB\n{flag}\nRD+"),
            info_hash: "hnew".into(),
            file_idx: Some(0),
            file_name: Some(format!("M.2020.1080p.BluRay.x264.{tag}.mkv")),
        };
        let rus = cand("Rus", "🇷🇺");
        assert_eq!(
            release::is_target_improvement(
                &owned_q,
                &QualitySummary::of(&release::parse(&rus), &prefs),
                &prefs
            ),
            release::Improvement::Upgrade,
            "fixture: a category jump on the raw prefs"
        );
        let resolved = prefs.with_resolved_audio(movie_req().original_language.as_deref(), &[]);
        assert!(
            release::score(&release::parse(&rus), &resolved).unwrap() < owned_q.score,
            "fixture: acquisition ranks the Russian release below the owned copy"
        );

        let (app, store, deleted, added) = movie_swap_fixture_with(
            owned_q.clone(),
            rus,
            "M.2020.1080p.BluRay.x264.Rus.mkv",
            passing_prober(),
            false,
        )
        .await;
        run_upgrade_once(&app).await;
        assert_eq!(
            added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "the wrong-language release is never staged"
        );
        assert!(deleted.lock().unwrap().is_empty(), "nothing pruned");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );

        let (app, store, _, _) = movie_swap_fixture_with(
            owned_q,
            cand("ENG", "🇬🇧"),
            "M.2020.1080p.BluRay.x264.ENG.mkv",
            passing_prober(),
            false,
        )
        .await;
        run_upgrade_once(&app).await;
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew",
            "control: the English-tagged BluRay is adopted"
        );
    }

    // ── a candidate already in the provider account is never staged ───────────────────────────
    //
    // Every staging site deletes the staged torrent BY THE ID THE ADD RETURNED when it rejects the
    // candidate (here: tracks unverifiable) or rolls back. On TorBox an add of an infohash already in
    // the account returns the EXISTING torrent's id. The rankers skip every hash that has a record,
    // so what reaches staging present in the account is a torrent no record names (one the account
    // mirror hasn't recorded yet), which would be deleted. Each fixture lists the candidate in the
    // account, unowned, and has the mock's add return that existing id.

    #[tokio::test]
    async fn movie_upgrade_never_stages_a_candidate_already_in_the_account() {
        let owned = q1080_web_scored(10);
        let (app, store, deleted, added) = movie_swap_fixture_with(
            owned,
            remux_candidate(),
            "M.2020.1080p.REMUX.mkv",
            unverifiable_prober(),
            true,
        )
        .await;
        run_upgrade_once(&app).await;
        assert_eq!(
            added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "never staged"
        );
        let d = deleted.lock().unwrap().clone();
        assert!(
            !d.contains(&"tnew".to_string()),
            "the existing torrent is never deleted: {d:?}"
        );
        assert!(!d.contains(&"told".to_string()), "current copy kept: {d:?}");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
        assert!(store.get_owned("hnew".into()).await.is_none());
    }

    /// The episode monitor runs as its own task and may acquire a candidate (here the season pack
    /// the per-episode path would stage and then delete) after the upgrade pass ranked it. The store
    /// shows it before a lagging TorBox listing does, so staging never adds it: on TorBox the add
    /// would return the acquired torrent's id. Nor is a hash another stager holds staged.
    #[tokio::test]
    async fn staging_never_adds_a_candidate_owned_since_ranking_or_held_elsewhere() {
        for owned in [true, false] {
            let h = show_harness_singleton_720_ep().await;
            if owned {
                h.app
                    .store
                    .put_owned(h.cand_1080_hash.clone(), ep_record(1, 2, q1080_web()))
                    .await
                    .unwrap();
            } else {
                assert!(h
                    .app
                    .store
                    .claim_staging_intent(h.cand_1080_hash.clone(), 1)
                    .await
                    .unwrap());
            }
            let res = add_staging_candidate(&h.app, &h.cand_1080_hash).await;
            assert!(
                matches!(res, Err(UpgradeSkip::NoChange(_))),
                "owned={owned}: {res:?}"
            );
            assert!(h.added.lock().unwrap().is_empty(), "owned={owned}: no add");
            assert!(
                h.deleted.lock().unwrap().is_empty(),
                "owned={owned}: no delete"
            );
            assert_eq!(
                h.app.store.all_staging_intents().await.len(),
                usize::from(!owned),
                "owned={owned}: only the other stager's intent is left"
            );
        }
    }

    /// Nor is a candidate staged whose hash has a record that is only shown (rule 7): it is a
    /// torrent of the account, and staging would write over its record.
    #[tokio::test]
    async fn staging_never_adds_a_candidate_whose_record_is_only_shown() {
        let h = show_harness_singleton_720_ep().await;
        let shown = only_shown_under_another_title(&h.app.store, &h.cand_1080_hash).await;
        let res = add_staging_candidate(&h.app, &h.cand_1080_hash).await;
        assert!(matches!(res, Err(UpgradeSkip::NoChange(_))), "{res:?}");
        assert!(h.added.lock().unwrap().is_empty(), "no add");
        assert!(h.deleted.lock().unwrap().is_empty(), "no delete");
        assert!(h.app.store.all_staging_intents().await.is_empty());
        assert_eq!(
            h.app.store.get_torrent(h.cand_1080_hash.clone()).await,
            Some(shown)
        );
    }

    /// TorBox can answer an empty-but-OK listing as a glitch. Against such a listing the presence
    /// check passes for a torrent already in the account, whose add returns the EXISTING id, and any
    /// rejection would then delete the user's torrent. While listings are cached (so the account
    /// is known not to be empty) an empty listing before a staging add defers, with nothing
    /// claimed, added or deleted. With nothing cached an empty listing is a genuinely empty account,
    /// and staging goes ahead.
    #[tokio::test]
    async fn staging_defers_on_a_suspect_empty_listing() {
        for cached in [true, false] {
            let store = mem_store().await;
            if cached {
                store
                    .put_matches(vec![(
                        "tother".into(),
                        TorrentInfo {
                            id: "tother".into(),
                            hash: "hother".into(),
                            status: "downloaded".into(),
                            ..Default::default()
                        },
                        movie_meta(),
                    )])
                    .await
                    .unwrap();
            }
            let added = Arc::new(std::sync::Mutex::new(Vec::new()));
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                added: added.clone(),
                deleted: deleted.clone(),
                ..staging_mock(vec![], remux_info())
            });
            let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
            let res = add_staging_candidate(&app, "hnew").await;
            if cached {
                assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
                assert!(added.lock().unwrap().is_empty(), "nothing added");
                assert!(store.all_staging_intents().await.is_empty(), "no intent");
            } else {
                assert!(res.is_ok(), "an empty account is no glitch: {res:?}");
                assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
            }
            assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        }
    }

    /// A provider whose first `good` listings are the wrapped mock's and every later one is empty
    /// (an empty-but-OK listing, as TorBox can answer one as a glitch).
    #[derive(Debug)]
    struct EmptyingListingProvider {
        inner: MockProvider,
        good: usize,
    }
    #[async_trait]
    impl DebridProvider for EmptyingListingProvider {
        fn name(&self) -> &'static str {
            "emptying-listing"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            let call = self.inner.get_torrents_calls.load(Ordering::SeqCst);
            let listing = self.inner.get_torrents().await?;
            Ok(if call < self.good { listing } else { vec![] })
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(id, file_ids).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.inner.invalidate(loc).await
        }
    }

    /// The pass-level form of the test above: the pass's own listing is trusted, but the listing
    /// taken before the staging add comes back empty while the candidate's torrent is in the account
    /// (unowned) and its add would return that existing id. The candidate is never added, the
    /// user's torrent never deleted, and the title's cursor is left unstamped.
    #[tokio::test]
    async fn a_suspect_listing_before_staging_never_deletes_a_present_torrent() {
        let store = mem_store().await;
        let hold = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let present = Torrent {
            id: "tnew".into(),
            hash: "hnew".into(),
            status: "downloaded".into(),
            ..Default::default()
        };
        store
            .put_matches(vec![(
                "t-hold".into(),
                TorrentInfo {
                    id: "t-hold".into(),
                    hash: "hold".into(),
                    status: "downloaded".into(),
                    ..Default::default()
                },
                movie_meta(),
            )])
            .await
            .unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(EmptyingListingProvider {
            inner: MockProvider {
                added: added.clone(),
                deleted: deleted.clone(),
                ..staging_mock(vec![hold, present], remux_info())
            },
            good: 1,
        });
        let app = app_with_prober(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            unverifiable_prober(),
        );
        run_upgrade_once(&app).await;
        assert!(added.lock().unwrap().is_empty(), "never staged");
        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        assert!(store.all_staging_intents().await.is_empty());
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await,
            0,
            "the cursor is unstamped"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
    }

    #[tokio::test]
    async fn episode_upgrade_never_stages_a_candidate_already_in_the_account() {
        let h = show_harness_singleton_720_ep_with(true).await;
        let app = with_unverifiable_prober(&h.app);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            h.added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "never staged"
        );
        let d = h.deleted.lock().unwrap().clone();
        assert!(
            !d.contains(&"tep1080".to_string()),
            "the existing torrent is never deleted: {d:?}"
        );
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_720_hash
        );
    }

    #[tokio::test]
    async fn pack_correction_never_stages_a_candidate_already_in_the_account() {
        let mut h = show_harness_pack_2160_with_1080_candidate_with(true).await;
        h.set_allow_downgrade(true);
        let app = with_unverifiable_prober(&h.app);
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert_eq!(
            h.added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "never staged"
        );
        let d = h.deleted.lock().unwrap().clone();
        assert!(
            !d.contains(&"tpack1080".to_string()),
            "the existing torrent is never deleted: {d:?}"
        );
        assert!(!d.contains(&"tpack2160".to_string()), "pack kept: {d:?}");
        assert!(app.store.get_owned(h.pack_hash.clone()).await.is_some());
    }

    #[tokio::test]
    async fn consolidation_never_stages_a_pack_already_in_the_account() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let mut torrents = show_listing();
        torrents.push(Torrent {
            id: "tpack".into(),
            hash: "hpack".into(),
            status: "downloaded".into(),
            ..Default::default()
        });
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents,
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            deleted: deleted.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with_prober(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            unverifiable_prober(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            added.lock().unwrap().clone(),
            Vec::<String>::new(),
            "never staged"
        );
        let d = deleted.lock().unwrap().clone();
        assert!(
            !d.contains(&"tpack".to_string()),
            "the existing torrent is never deleted: {d:?}"
        );
        for h in ["e1", "e2"] {
            assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
        }
    }

    // ── a staged torrent's first lookup can 404 (TorBox, 2026-11-13) ──────────────────────────

    /// Answers `get_torrent_info` with a 404 for the first `misses` lookups of each torrent, as
    /// TorBox sometimes does right after `createtorrent` ("No torrents found for this user"), then
    /// delegates to `inner`. `lookups` counts every call.
    #[derive(Debug)]
    struct NotListedYet {
        inner: Arc<dyn DebridProvider>,
        misses: usize,
        seen: std::sync::Mutex<std::collections::HashMap<String, usize>>,
        lookups: AtomicUsize,
    }
    impl NotListedYet {
        fn wrap(inner: Arc<dyn DebridProvider>, misses: usize) -> Arc<Self> {
            Arc::new(Self {
                inner,
                misses,
                seen: Default::default(),
                lookups: AtomicUsize::new(0),
            })
        }
    }
    #[async_trait]
    impl DebridProvider for NotListedYet {
        fn name(&self) -> &'static str {
            "not-listed-yet"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            self.inner.get_torrents().await
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            let n = {
                let mut seen = self.seen.lock().unwrap();
                let n = seen.entry(id.to_string()).or_default();
                *n += 1;
                *n
            };
            if n <= self.misses {
                return Err(http_status_error(404));
            }
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(id, file_ids).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.inner.invalidate(loc).await
        }
    }

    fn listed_info() -> Arc<dyn DebridProvider> {
        Arc::new(MockProvider {
            torrent_info: Some(TorrentInfo {
                id: "t1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    /// The staged lookup's schedule ([`STAGED_INFO_BACKOFF`]): five lookups, 15 s at most. What is
    /// retried (a 404 only) is `provider::torrent_info_retrying_not_found`'s, tested there.
    #[tokio::test(start_paused = true)]
    async fn a_staged_lookup_gives_up_after_the_last_backoff() {
        let p = NotListedYet::wrap(listed_info(), usize::MAX);
        let start = tokio::time::Instant::now();

        let err = staged_torrent_info(p.as_ref(), "t1").await.unwrap_err();

        assert_eq!(err.status(), Some(reqwest::StatusCode::NOT_FOUND));
        assert_eq!(p.lookups.load(Ordering::SeqCst), 5);
        assert_eq!(start.elapsed(), Duration::from_secs(1 + 2 + 4 + 8));
    }

    #[tokio::test(start_paused = true)]
    async fn a_movie_swap_survives_a_404_on_the_staged_lookup() {
        let store = mem_store().await;
        let old = put_movie_copy(&store, 27205, "tt1", "hold").await;
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = remux_staging_provider(vec![old], deleted.clone());
        let mut app = app_with(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        app.provider = NotListedYet::wrap(app.provider.clone(), 2);

        run_upgrade_once(&app).await;

        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
        assert!(!deleted.lock().unwrap().contains(&"tnew".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn an_episode_swap_survives_a_404_on_the_staged_lookup() {
        let h = show_harness_singleton_720_ep().await;
        let mut app = h.app.clone();
        app.provider = NotListedYet::wrap(app.provider.clone(), 2);

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(60),
        )
        .await
        .deferred;

        assert!(!deferred);
        assert_eq!(
            app.store
                .get_selection(crate::store::episode_slot(h.tmdb, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash
        );
    }

    #[tokio::test(start_paused = true)]
    async fn consolidation_survives_a_404_on_the_staged_lookup() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            ..Default::default()
        });
        let mut app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        app.provider = NotListedYet::wrap(app.provider.clone(), 2);

        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;

        assert!(res.is_ok(), "{res:?}");
        assert!(store.get_owned("hpack".into()).await.is_some());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hpack"
        );
    }

    // ── origin, Pending, single-episode streams, the show dispatch ──────────

    /// Rule 2: a show the user already held part of (a mirror singleton, its files read, so ruling
    /// 26's carve-out for unread files does not keep it) with the rest acquired for a watchlist:
    /// upgrading the mirror episode records the replacement DMM staged as fetched.
    #[tokio::test]
    async fn upgrading_a_mirror_episode_in_a_mixed_show_records_it_as_fetched() {
        let store = mem_store().await;
        let h = show_harness_singleton_720_ep_in(store.clone(), false).await;
        store
            .put_torrent(
                "e720".into(),
                singleton_720(
                    Origin::AddedDirectly,
                    "S.S01E01.720p.WEB/S.S01E01.720p.WEB.mkv",
                    false,
                ),
            )
            .await
            .unwrap();
        store
            .put_owned("e2".into(), ep_record(1, 2, q1080_web()))
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &["e2".to_string(), "e720".to_string()],
            Duration::from_secs(0),
        )
        .await;
        let new = store
            .get_owned(h.cand_1080_hash.clone())
            .await
            .expect("the 1080p E01 is adopted");
        assert_eq!(new.origin, Origin::Fetched);
        assert!(
            store.get_owned("e720".into()).await.is_none(),
            "mirror copy pruned"
        );
        let engine = engine_hashes(&store, MediaType::Show, SHOW_TMDB).await;
        let mut expected = vec![h.cand_1080_hash.clone(), "e2".to_string()];
        expected.sort();
        assert_eq!(
            engine, expected,
            "the replacement and the watchlist episode are both fetched"
        );
    }

    /// Rule 2: over-ceiling pack correction in a show whose other season was acquired for a
    /// watchlist: the replacement of the user's own (mirror) pack, its files read, so ruling 26's
    /// carve-out for unread files does not keep it, is recorded as fetched, like the replacement of
    /// a watchlist pack.
    #[tokio::test]
    async fn correcting_a_mirror_pack_records_the_replacement_as_fetched() {
        for mirror_pack in [true, false] {
            let store = mem_store().await;
            let mut h = show_harness_pack_2160_in(
                store.clone(),
                false,
                "S.2019.S01.1080p.BluRay.x265\nRD+",
            )
            .await;
            h.set_allow_downgrade(true);
            if mirror_pack {
                store
                    .put_torrent(
                        h.pack_hash.clone(),
                        over_ceiling_pack(Origin::AddedDirectly, false),
                    )
                    .await
                    .unwrap();
            }
            store
                .put_owned("s2e1".into(), ep_record(2, 1, q1080_web()))
                .await
                .unwrap();
            let owned = vec![(
                h.pack_hash.clone(),
                store.get_owned(h.pack_hash.clone()).await.unwrap(),
            )];
            let group = vec![h.pack_hash.clone(), "s2e1".to_string()];
            let deferred = correct_over_ceiling_packs(
                &UpgradePass::new(&h.app),
                h.tmdb,
                &owned,
                &group,
                "tt9",
                Duration::ZERO,
                &mut Vec::new(),
            )
            .await;
            assert_eq!(deferred, PackCorrection::Done);
            assert!(
                store.get_owned(h.pack_hash.clone()).await.is_none(),
                "old pack pruned"
            );
            let new = store
                .get_owned("hpack1080".into())
                .await
                .expect("the 1080p pack is adopted");
            let engine = engine_hashes(&store, MediaType::Show, SHOW_TMDB).await;
            assert_eq!(new.origin, Origin::Fetched, "mirror pack: {mirror_pack}");
            assert_eq!(
                engine,
                vec!["hpack1080".to_string(), "s2e1".to_string()],
                "mirror pack: {mirror_pack}"
            );
        }
    }

    /// Rule 2: phase (a2) splitting an episode off the user's own (mirror) pack: the adopted single
    /// is recorded as fetched, and the watchlist singles stay fetched.
    #[tokio::test]
    async fn splitting_an_episode_off_a_mirror_pack_records_the_single_as_fetched() {
        let f = pack_fixture(
            &[(1, q1080_web()), (2, q1080_web()), (3, q1080_web())],
            &[1, 2, 3, 4],
            &[4],
            q_sd_web_unverified(),
            vec![(4, single_candidate(4, "hy4", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        make_mirror(&f.store, PACK).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::ZERO,
        )
        .await;
        let single = f.store.get_owned("hy4".into()).await.expect("adopted");
        assert_eq!(single.origin, Origin::Fetched);
        let engine = engine_hashes(&f.store, MediaType::Show, SHOW_TMDB).await;
        assert!(engine.contains(&"hy4".to_string()), "{:?}", engine);
        for e in 1..=3u32 {
            assert!(engine.contains(&format!("s{e}")), "{:?}", engine);
        }
    }

    /// Rule 2: consolidating a season held partly as the user's own singles (mirror) and partly as
    /// engine singles: the pack is recorded as fetched, as is an all-engine season's pack.
    #[tokio::test]
    async fn consolidating_mirror_singles_records_the_pack_as_fetched() {
        for e1_mirror in [true, false] {
            let store = mem_store().await;
            seed_two_scattered_episodes(&store).await;
            if e1_mirror {
                make_mirror(&store, "e1").await;
            }
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: show_listing(),
                add_magnet: Some(AddMagnetResponse {
                    id: "tpack".into(),
                    uri: String::new(),
                }),
                torrent_info: Some(pack_info()),
                resolved_url: Some("https://cdn/p1".into()),
                ..Default::default()
            });
            let app = app_with(
                Arc::new(MockScraper {
                    candidates: vec![season_pack_candidate()],
                    ..Default::default()
                }),
                provider,
                store.clone(),
            );
            let mut owned = Vec::new();
            for h in group_two() {
                owned.push((h.clone(), store.get_owned(h).await.unwrap()));
            }
            consolidate_show_seasons(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &group_two(),
                &copies_of(&app, &owned).await,
                &[(1, 1), (1, 2)],
                &[],
                Duration::from_secs(0),
            )
            .await
            .unwrap();
            let pack = store.get_owned("hpack".into()).await.expect("adopted");
            assert_eq!(pack.origin, Origin::Fetched, "e1 mirror: {e1_mirror}");
        }
    }

    /// A `Pending` singleton is `observe`'s: its uncached acquire-time quality makes ANY cached
    /// release read as an upgrade (here a 720p one for a 1080p download), and the swap would delete
    /// the download. It is left alone.
    #[tokio::test]
    async fn a_pending_singleton_is_never_replaced() {
        let store = mem_store().await;
        store
            .put_owned("a1".into(), ep_record(1, 1, q1080_web()))
            .await
            .unwrap();
        let mut pending = ep_record(1, 2, q1080_web());
        pending.status = OwnedStatus::Pending;
        pending.quality.as_mut().unwrap().cached = false;
        store.put_owned("p2".into(), pending).await.unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "ta1".into(),
                hash: "a1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            add_magnet: Some(AddMagnetResponse {
                id: "t720".into(),
                uri: String::new(),
            }),
            torrent_info: Some(TorrentInfo {
                id: "t720".into(),
                hash: "h720".into(),
                status: "downloaded".into(),
                files: vec![TorrentFile {
                    id: 0,
                    path: "S.S01E02.720p.WEB-DL.mkv".into(),
                    bytes: 1_000_000_000,
                    selected: 1,
                }],
                links: vec!["https://cdn/720".into()],
                ..Default::default()
            }),
            resolved_url: Some("https://cdn/720".into()),
            added: added.clone(),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![RawCandidate {
                    name: "Torrentio\n720p".into(),
                    description: "S.S01E02.720p.WEB-DL.x264\nRD+".into(),
                    info_hash: "h720".into(),
                    file_idx: Some(0),
                    file_name: Some("S.S01E02.720p.WEB-DL.mkv".into()),
                }],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["a1".to_string(), "p2".to_string()],
            Duration::from_secs(0),
        )
        .await;
        assert!(added.lock().unwrap().is_empty(), "nothing staged");
        assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
        assert!(store.get_owned("p2".into()).await.is_some());
    }

    /// A season with a `Pending` record is left to `observe` until it settles: it is neither
    /// counted as scatter nor pruned by a consolidation.
    #[tokio::test]
    async fn a_season_with_a_pending_record_is_not_consolidated() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let mut e2 = store.get_owned("e2".into()).await.unwrap();
        e2.status = OwnedStatus::Pending;
        store.put_owned("e2".into(), e2).await.unwrap();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            torrent_info: Some(pack_info()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let mut owned = Vec::new();
        for h in group_two() {
            owned.push((h.clone(), store.get_owned(h).await.unwrap()));
        }
        let r = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(0),
        )
        .await;
        assert!(r.is_ok());
        assert!(added.lock().unwrap().is_empty(), "no pack staged");
        assert!(store.get_owned("e2".into()).await.is_some());
    }

    /// The season's episode-1 query lists every E1 single besides the packs: a single is never
    /// staged as a consolidation pack (it could only be added, polled and deleted again).
    #[tokio::test]
    async fn consolidation_never_stages_a_single_episode_stream() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let single = RawCandidate {
            name: "Torrentio\n1080p".into(),
            // Higher-scoring than the pack, so it would be tried first.
            description: "S.S01E01.1080p.BluRay.REMUX.x265\nRD+".into(),
            info_hash: "hsingle".into(),
            file_idx: Some(0),
            file_name: Some("S.S01E01.1080p.BluRay.REMUX.mkv".into()),
        };
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            torrent_info_by_id: [("hpack".to_string(), pack_info())].into_iter().collect(),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![single, season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(0),
        )
        .await
        .unwrap();
        assert_eq!(added.lock().unwrap().clone(), vec!["hpack".to_string()]);
        assert!(
            store.get_owned("hpack".into()).await.is_some(),
            "the pack is adopted"
        );
    }

    #[test]
    fn single_episode_streams_are_told_apart_from_packs() {
        let stream = |description: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: description.into(),
            info_hash: "h".into(),
            file_idx: None,
            file_name: None,
        };
        assert!(is_single_episode_stream(&stream(
            "Show.S01E01.1080p.WEB\nRD+"
        )));
        // A pack's name has no episode code (its file line does) or a range.
        assert!(!is_single_episode_stream(&stream(
            "Show.S01.1080p.WEB\nShow.S01E01.1080p.WEB.mkv\nRD+"
        )));
        assert!(!is_single_episode_stream(&stream(
            "Show.S01E01-E10.1080p\nRD+"
        )));
        assert!(!is_single_episode_stream(&stream(
            "Show Complete Series\nRD+"
        )));
        // The other range forms of a season pack's name.
        for pack in [
            "Show.S01E01-10.1080p.WEB-DL\nRD+",
            "Show.S01E01-S01E10.1080p\nRD+",
            "Show S01E01-08 of 08\nRD+",
            "Show.S01E01~E10.1080p\nRD+",
            // The `NxM` and separated `S01.E01` ranges: `parse_se_all` leaves a range to another
            // episode undecoded, or gives both endpoints of an explicit second code, so none of
            // them reads as a single without `EPISODE_RANGE_RE` knowing these forms.
            "Show 1x01-10 1080p\nRD+",
            "Show 1x01~10 1080p\nRD+",
            "Show 1x01-1x10 1080p\nRD+",
            "Show.S01.E01-10.1080p\nRD+",
            "Show.S01.E01-E10.1080p\nRD+",
            "Show.S01.E01-S01.E10.1080p\nRD+",
            // A separated second code of the same season gives both endpoints too.
            "Show S01E01 - S01E10 1080p\nRD+",
            "Show.S01E01.S01E10.1080p\nRD+",
        ] {
            assert!(!is_single_episode_stream(&stream(pack)), "{pack}");
        }
        // A resolution or a dot after a single episode's code is not a range.
        for single in [
            "Show.S01E05-720p.WEB\nRD+",
            "Show.S01E05.1080p.WEB\nRD+",
            "Show.S01E05 - 1080p\nRD+",
            "Show.1x05.720p.HDTV\nRD+",
            "Show - 1x05 - Title 720p\nRD+",
            "Show.S01.E05.1080p.WEB\nRD+",
            // An absolute-numbered single (no code, a trailing ` - NN` number), which acquisition
            // and phase (a) adopt as a single.
            "[Group] Show - 05 (1080p) [ABCD1234]\nRD+",
            "[Group] Show S2 - 05 (1080p)\nRD+",
        ] {
            assert!(is_single_episode_stream(&stream(single)), "{single}");
        }
        // A batch of absolute numbers is a pack.
        for pack in [
            "[Group] Show - 01-12 [Batch] (1080p)\nRD+",
            "[Group] Show (01-12) (1080p)\nRD+",
        ] {
            assert!(!is_single_episode_stream(&stream(pack)), "{pack}");
        }
    }

    #[test]
    fn pack_streams_are_told_apart_by_their_torrent_name() {
        let stream = |description: &str| RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: description.into(),
            info_hash: "h".into(),
            file_idx: None,
            file_name: None,
        };
        for pack in [
            // A season token and no episode: Torrentio's file line names the episode inside.
            "Show.S01.1080p.BluRay.x265\nShow.S01E05.1080p.BluRay.x265.mkv\nRD+",
            "Show Season 2 1080p WEB\nRD+",
            "Show.S01-S03.1080p\nRD+",
            // A range, or more than one episode code.
            "Show.S01E01-E10.1080p\nRD+",
            "Show.S01E01-10.1080p\nRD+",
            "Show 1x01-10 1080p\nRD+",
            "Show.S01E01E02.1080p\nRD+",
            "Show S01E01 - S01E10 1080p\nRD+",
        ] {
            assert!(is_pack_stream(&stream(pack)), "{pack}");
        }
        for not_a_pack in [
            "Show.S01E05.1080p.WEB\nRD+",
            "Show.S01.E05.1080p.WEB\nRD+",
            "Show - 1x05 - Title 720p\nRD+",
            // An episode word or a trailing episode number beside the season token.
            "Show Season 1 Episode 5 1080p\nRD+",
            "Show.S01.Ep05.1080p\nRD+",
            "[Group] Show S2 - 05 [1080p]\nRD+",
            // No code and no season token: unknown until staged.
            "Show Complete Series 1080p\nRD+",
            "Show.2019.Complete.1080p.BluRay.x265\nRD+",
            // A resolution after a single episode's code is not a range.
            "Show.S01E05-720p.WEB\nRD+",
        ] {
            assert!(!is_pack_stream(&stream(not_a_pack)), "{not_a_pack}");
        }
    }

    /// A pack that staged and turned out to miss an aired episode is skipped without staging on
    /// later visits: its files never change, and the season's aired set only grows.
    #[tokio::test]
    async fn a_partial_pack_is_staged_at_most_once() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            // E01 + E02 only, while E03 has aired.
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        for _ in 0..2 {
            consolidate_show_seasons(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &group_two(),
                &copies_of(&app, &owned_two()).await,
                &[(1, 1), (1, 2), (1, 3)],
                &[],
                Duration::from_secs(0),
            )
            .await
            .unwrap();
        }
        assert_eq!(added.lock().unwrap().clone(), vec!["hpack".to_string()]);
        assert!(
            store.get_owned("hpack".into()).await.is_none(),
            "never adopted"
        );
    }

    /// Consolidation with scattered seasons but an empty aired set (a failed TMDB lookup) defers
    /// and stages nothing.
    #[tokio::test]
    async fn consolidation_with_an_empty_aired_set_defers() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            torrent_info: Some(pack_info()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let r = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[],
            &[],
            Duration::from_secs(0),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::Deferred(_))));
        assert!(added.lock().unwrap().is_empty());
    }

    /// A show visited through the real pass: its singleton is upgraded, the cursor is stamped, and
    /// a show no longer holding scattered singles never asks for its aired set.
    #[tokio::test]
    async fn a_show_is_visited_through_the_upgrade_pass() {
        let h = show_harness_singleton_720_ep().await;
        let calls = Arc::new(AtomicUsize::new(0));
        run_upgrade_once_with(
            &h.app,
            canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
            canned_aired(&[(1, 1)], calls.clone()),
        )
        .await;
        assert_eq!(
            h.app
                .store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            h.cand_1080_hash
        );
        assert!(
            h.app
                .store
                .get_upgrade_checked(&MediaType::Show, SHOW_TMDB)
                .await
                > 0,
            "evaluated: the cursor advances"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no scatter: no aired lookup"
        );
    }

    /// Three scattered 1080p singles, E01 upgraded to BluRay by phase (a) in the same visit.
    /// Consolidation must judge the season on the CURRENT group (the upgraded single included), so
    /// the WEB pack, below the new BluRay E01, is never adopted (it would regress E01 and orphan
    /// its copy).
    #[tokio::test]
    async fn consolidation_after_an_episode_swap_sees_the_upgraded_episode() {
        let store = mem_store().await;
        let mut q720 = q720_web();
        q720.score = 0;
        store
            .put_owned("e1".into(), ep_record(1, 1, q720))
            .await
            .unwrap();
        store
            .put_owned("e2".into(), ep_record(1, 2, q1080_web()))
            .await
            .unwrap();
        store
            .put_owned("e3".into(), ep_record(1, 3, q1080_web()))
            .await
            .unwrap();
        let bluray_single = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.S01E01.1080p.BluRay.x264\nRD+".into(),
            info_hash: "hbd1".into(),
            file_idx: Some(0),
            file_name: Some("S.S01E01.1080p.BluRay.x264.mkv".into()),
        };
        let web_pack = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.S01.1080p.WEB-DL.x264\nRD+".into(),
            info_hash: "hwebpack".into(),
            file_idx: None,
            file_name: None,
        };
        let web_pack_info = TorrentInfo {
            id: "hwebpack".into(),
            hash: "hwebpack".into(),
            status: "downloaded".into(),
            files: (1..=3)
                .map(|e| TorrentFile {
                    id: e,
                    path: format!("S.S01E0{e}.1080p.WEB-DL.mkv"),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        };
        let bluray_info = TorrentInfo {
            id: "hbd1".into(),
            hash: "hbd1".into(),
            status: "downloaded".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "S.S01E01.1080p.BluRay.x264.mkv".into(),
                bytes: 4_000_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: ["e1", "e2", "e3"]
                .iter()
                .map(|h| Torrent {
                    id: format!("t{h}"),
                    hash: h.to_string(),
                    status: "downloaded".into(),
                    ..Default::default()
                })
                .collect(),
            torrent_info_by_id: [
                ("hbd1".to_string(), bluray_info),
                ("hwebpack".to_string(), web_pack_info),
            ]
            .into_iter()
            .collect(),
            resolved_url: Some("https://cdn/x".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![bluray_single, web_pack],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let r = try_upgrade_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["e1".to_string(), "e2".to_string(), "e3".to_string()],
            &[],
            Duration::from_secs(0),
            &canned_aired(&[(1, 1), (1, 2), (1, 3)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
        assert!(r.is_ok(), "the visit completes");
        assert!(
            store.get_owned("hbd1".into()).await.is_some(),
            "E01 upgraded"
        );
        assert!(
            !added.lock().unwrap().contains(&"hwebpack".to_string()),
            "the lower-tier pack is never staged"
        );
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            "hbd1"
        );
    }

    /// Two 720p WEB singles `e1`/`e2` (serving their slots, listed as `te1`/`te2`), a better 1080p
    /// WEB single for E01 (`hy1`) and, when `upgrade_e2`, for E02 (`hy2`), plus a cached 1080p WEB
    /// season pack `hpack` listed under the E01 query. Without `upgrade_e2`, E02 is already 1080p
    /// WEB. The provider's listing is STATIC, as a lagging TorBox listing is right after an add: a
    /// single adopted this visit is never listed. Each staged candidate's torrent id is its
    /// infohash. Returns the app, the store and the delete log.
    async fn fold_after_adoption_app(
        upgrade_e2: bool,
    ) -> (AppState, Store, Arc<std::sync::Mutex<Vec<String>>>) {
        let store = mem_store().await;
        let mut q720 = q720_web();
        q720.score = 0;
        let e2_q = if upgrade_e2 {
            q720.clone()
        } else {
            q1080_web()
        };
        store
            .put_owned("e1".into(), ep_record(1, 1, q720))
            .await
            .unwrap();
        store
            .put_owned("e2".into(), ep_record(1, 2, e2_q))
            .await
            .unwrap();
        for e in 1..=2u32 {
            store
                .put_selection(
                    crate::store::episode_slot(SHOW_TMDB, 1, e),
                    SelectionEntry {
                        hash: format!("e{e}"),
                        file_path: format!("e{e}.mkv"),
                    },
                )
                .await
                .unwrap();
        }
        let hy1 = single_candidate(1, "hy1", "1080p", "1080p.WEB-DL");
        let hy2 = single_candidate(2, "hy2", "1080p", "1080p.WEB-DL");
        let pack = RawCandidate {
            name: "Torrentio\n1080p".into(),
            description: "S.S01.1080p.WEB-DL.x265\nRD+".into(),
            info_hash: "hpack".into(),
            file_idx: None,
            file_name: None,
        };
        let pack_info = TorrentInfo {
            id: "hpack".into(),
            hash: "hpack".into(),
            status: "downloaded".into(),
            files: (1..=2u32)
                .map(|e| TorrentFile {
                    id: e - 1,
                    path: format!("S.S01E{e:02}.1080p.WEB-DL.x265.mkv"),
                    bytes: 2_000_000_000,
                    selected: 1,
                })
                .collect(),
            ..Default::default()
        };
        let mut by_episode = std::collections::HashMap::new();
        // The single first: equal scores keep the scraper's order, so phase (a) adopts it without
        // staging the pack.
        by_episode.insert(1, vec![hy1.clone(), pack]);
        if upgrade_e2 {
            by_episode.insert(2, vec![hy2.clone()]);
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&["e1", "e2"]),
            torrent_info_by_id: [
                ("hy1".to_string(), single_file_info(&hy1)),
                ("hy2".to_string(), single_file_info(&hy2)),
                ("hpack".to_string(), pack_info),
            ]
            .into_iter()
            .collect(),
            resolved_url: Some("https://cdn/x".into()),
            deleted: deleted.clone(),
            ..Default::default()
        });
        let scraper = Arc::new(EpisodeScraper {
            by_episode,
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        (app_with(scraper, provider, store.clone()), store, deleted)
    }

    /// Phase (a) adopts a better E01 single, then consolidation folds it into a season pack in the
    /// same visit while the provider listing does not show the single yet (TorBox lags an add). The
    /// prune must delete the single by the torrent id its add returned before dropping its records:
    /// dropping only the records would leave its torrent in the account for the account mirror to
    /// adopt as an untracked duplicate.
    #[tokio::test]
    async fn consolidation_deletes_a_single_adopted_this_visit_that_the_listing_lacks() {
        let (app, store, deleted) = fold_after_adoption_app(false).await;
        let r = try_upgrade_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["e1".to_string(), "e2".to_string()],
            &[],
            Duration::ZERO,
            &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
        assert!(r.is_ok(), "{r:?}");
        for e in 1..=2u32 {
            assert_eq!(
                slot_hash(&store, e).await,
                "hpack",
                "E{e} folded into the pack"
            );
        }
        assert!(store.get_owned("hpack".into()).await.is_some());
        assert!(store.get_owned("hy1".into()).await.is_none(), "hy1 pruned");
        let d = deleted.lock().unwrap().clone();
        assert!(
            d.contains(&"hy1".to_string()),
            "the unlisted single's torrent is deleted by its add's id: {d:?}"
        );
        assert!(d.contains(&"te2".to_string()), "e2 pruned: {d:?}");
        assert!(!d.contains(&"hpack".to_string()), "the pack is kept: {d:?}");
    }

    /// Both singles are adopted this visit and neither is listed yet: they are still in the
    /// account (each was confirmed downloaded when staged), so consolidation folds them into the
    /// pack and deletes both by their add's ids, instead of reading them as copies the user
    /// removed.
    #[tokio::test]
    async fn consolidation_folds_singles_adopted_this_visit_before_the_listing_shows_them() {
        let (app, store, deleted) = fold_after_adoption_app(true).await;
        let r = try_upgrade_show(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &["e1".to_string(), "e2".to_string()],
            &[],
            Duration::ZERO,
            &canned_aired(&[(1, 1), (1, 2)], Arc::new(AtomicUsize::new(0))),
        )
        .await;
        assert!(r.is_ok(), "{r:?}");
        for e in 1..=2u32 {
            assert_eq!(
                slot_hash(&store, e).await,
                "hpack",
                "E{e} folded into the pack"
            );
        }
        let d = deleted.lock().unwrap().clone();
        for h in ["hy1", "hy2"] {
            assert!(store.get_owned(h.into()).await.is_none(), "{h} pruned");
            assert!(
                d.contains(&h.to_string()),
                "{h} deleted by its add's id: {d:?}"
            );
        }
    }

    /// The episode phase deferred because a copy of the show is being read: consolidation is
    /// skipped outright (no aired lookup, no scrape) and the visit defers.
    #[tokio::test]
    async fn a_show_being_read_skips_consolidation_and_defers() {
        let h = show_harness_singleton_720_ep().await;
        h.app
            .store
            .put_owned("e2".into(), ep_record(1, 2, q1080_web()))
            .await
            .unwrap();
        h.app.read_activity.touch("e720").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let r = try_upgrade_show(
            &UpgradePass::new(&h.app),
            SHOW_TMDB,
            &["e2".to_string(), "e720".to_string()],
            &[],
            Duration::from_secs(300),
            &canned_aired(&[(1, 1), (1, 2)], calls.clone()),
        )
        .await;
        assert!(matches!(r, Err(UpgradeSkip::Deferred(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "consolidation skipped");
        assert!(h.added.lock().unwrap().is_empty(), "nothing staged");
    }

    // ── presence: only owned copies still in the account are upgraded ──────────────────────

    /// A cached WEB 1080p movie copy `hold` whose torrent the provider account no longer lists (the
    /// user deleted it): its record stays until the mirror reaper or the lifecycle drops it, but
    /// the upgrade pass must not add a better release back for it. Nothing is staged or deleted,
    /// and the title counts as visited. The control (the copy listed) upgrades as before.
    #[tokio::test]
    async fn the_upgrade_pass_leaves_a_title_whose_copies_left_the_account() {
        for listed in [false, true] {
            let store = mem_store().await;
            store
                .put_owned(
                    "hold".into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::AddedDirectly,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(q1080_web()),
                    },
                )
                .await
                .unwrap();
            store
                .put_selection(
                    movie_slot(27205),
                    SelectionEntry {
                        hash: "hold".into(),
                        file_path: "old.mkv".into(),
                    },
                )
                .await
                .unwrap();
            let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
            if !listed {
                app.provider = Arc::new(MockProvider {
                    torrents: listing_of(&["hother"]),
                    added: added.clone(),
                    deleted: deleted.clone(),
                    ..Default::default()
                });
            }
            run_upgrade_once(&app).await;
            if listed {
                assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
                assert_eq!(
                    store.get_selection(movie_slot(27205)).await.unwrap().hash,
                    "hnew"
                );
            } else {
                assert!(added.lock().unwrap().is_empty(), "nothing staged");
                assert!(deleted.lock().unwrap().is_empty(), "nothing deleted");
                assert!(store.get_owned("hold".into()).await.is_some());
                assert!(store.get_owned("hnew".into()).await.is_none());
                assert_eq!(
                    store.get_selection(movie_slot(27205)).await.unwrap().hash,
                    "hold"
                );
                assert!(
                    store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
                    "visited: cursor stamped"
                );
            }
        }
    }

    /// A title with one copy present and one gone from the account: the pass baselines and prunes
    /// among the present copy only, and never stages the gone copy's hash again, even when it is
    /// the best release on offer. Its record is left for the reaper and the reconciler.
    #[tokio::test]
    async fn the_upgrade_pass_never_adds_back_a_copy_that_left_the_account() {
        let store = mem_store().await;
        // `hgone` (a REMUX) was deleted from the account; `hold` (WEB) is still there.
        for (hash, q) in [
            ("hold", q1080_web()),
            (
                "hgone",
                QualitySummary {
                    source_tier: 8_000,
                    ..q1080_web()
                },
            ),
        ] {
            store
                .put_owned(
                    hash.into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::AddedDirectly,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(q),
                    },
                )
                .await
                .unwrap();
        }
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        let gone_remux = RawCandidate {
            info_hash: "hgone".into(),
            ..remux_candidate()
        };
        let (app, added, deleted) = unknown_movie_app(&store, vec![gone_remux]);
        run_upgrade_once(&app).await;
        assert!(
            added.lock().unwrap().is_empty(),
            "the gone copy is not added back: {:?}",
            added.lock().unwrap()
        );
        assert!(deleted.lock().unwrap().is_empty());
        assert!(
            store.get_owned("hgone".into()).await.is_some(),
            "left to the reaper"
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );

        // A better release that was never owned upgrades the present copy and prunes only it.
        let store = mem_store().await;
        for (hash, q) in [("hold", q1080_web()), ("hgone", q1080_web())] {
            store
                .put_owned(
                    hash.into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::AddedDirectly,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(q),
                    },
                )
                .await
                .unwrap();
        }
        cache_one_feature(&store, "told", "hold").await;
        let (app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        run_upgrade_once(&app).await;
        assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
        assert_eq!(*deleted.lock().unwrap(), vec!["told".to_string()]);
        assert!(store.get_owned("hold".into()).await.is_none());
        assert!(
            store.get_owned("hgone".into()).await.is_some(),
            "an absent record is left to the reaper and the reconciler"
        );
    }

    /// A show singleton whose torrent left the account is not upgraded (the episode's copy is gone;
    /// the reconciler re-acquires it if someone still wants it).
    #[tokio::test]
    async fn the_upgrade_pass_leaves_a_show_episode_whose_copy_left_the_account() {
        for listed in [false, true] {
            let mut h = show_harness_singleton_720_ep().await;
            if !listed {
                h.app.provider = Arc::new(MockProvider {
                    torrents: listing_of(&["hother"]),
                    added: h.added.clone(),
                    deleted: h.deleted.clone(),
                    ..Default::default()
                });
            }
            run_upgrade_once_with(
                &h.app,
                canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
                |_| async { crate::tasks::AiredEpisodes::default() },
            )
            .await;
            let slot = h
                .app
                .store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap();
            if listed {
                assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
                assert_eq!(slot.hash, h.cand_1080_hash);
            } else {
                assert!(h.added.lock().unwrap().is_empty(), "nothing staged");
                assert!(h.deleted.lock().unwrap().is_empty(), "nothing deleted");
                assert_eq!(slot.hash, h.old_720_hash);
            }
        }
    }

    /// A wholesale-empty listing while listings are cached can't tell a present copy from a
    /// gone one: the pass does nothing and leaves every cursor as it was. So does a failed listing.
    #[tokio::test]
    async fn the_upgrade_pass_does_nothing_on_a_suspect_or_failed_listing() {
        for fail in [false, true] {
            let store = mem_store().await;
            store
                .put_owned(
                    "hold".into(),
                    TitleCopy {
                        request: movie_req(),
                        origin: Origin::AddedDirectly,
                        added_at: 1,
                        status: OwnedStatus::Verified,
                        provides: vec![],
                        quality: Some(q1080_web()),
                    },
                )
                .await
                .unwrap();
            store
                .put_matches(vec![(
                    "told".into(),
                    TorrentInfo {
                        id: "told".into(),
                        hash: "hold".into(),
                        ..Default::default()
                    },
                    movie_meta(),
                )])
                .await
                .unwrap();
            let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
            app.provider = Arc::new(MockProvider {
                fail_get_torrents: fail,
                added: added.clone(),
                deleted: deleted.clone(),
                ..Default::default()
            });
            run_upgrade_once(&app).await;
            assert!(
                added.lock().unwrap().is_empty(),
                "fail={fail}: nothing staged"
            );
            assert!(deleted.lock().unwrap().is_empty());
            assert_eq!(
                store.get_upgrade_checked(&MediaType::Movie, 27205).await,
                0,
                "fail={fail}: cursor unchanged"
            );
        }
    }

    // ── presence re-checked against the swap's own listing ──────────────────────────────────

    /// The user deletes the torrents of `gone` while the upgrade pass runs: the first listing still
    /// holds them (the pass's own, or for a handler called directly the staging guard's), every
    /// later one (the swap's) doesn't. Everything else is `inner`'s.
    #[derive(Debug)]
    struct DeletedDuringPass {
        inner: Arc<dyn DebridProvider>,
        gone: Vec<String>,
        listings: AtomicUsize,
    }
    impl DeletedDuringPass {
        fn wrap(inner: Arc<dyn DebridProvider>, gone: &[&str]) -> Arc<dyn DebridProvider> {
            Arc::new(Self {
                inner,
                gone: gone.iter().map(|h| h.to_string()).collect(),
                listings: AtomicUsize::new(0),
            })
        }
    }
    #[async_trait]
    impl DebridProvider for DeletedDuringPass {
        fn name(&self) -> &'static str {
            "deleted-during-pass"
        }
        async fn get_torrents(&self) -> Result<Vec<Torrent>, reqwest::Error> {
            let mut listing = self.inner.get_torrents().await?;
            if self.listings.fetch_add(1, Ordering::SeqCst) > 0 {
                listing.retain(|t| !self.gone.iter().any(|g| g.eq_ignore_ascii_case(&t.hash)));
            }
            Ok(listing)
        }
        async fn get_torrent_info(&self, id: &str) -> Result<TorrentInfo, reqwest::Error> {
            self.inner.get_torrent_info(id).await
        }
        async fn add_magnet(&self, magnet: &str) -> Result<AddMagnetResponse, reqwest::Error> {
            self.inner.add_magnet(magnet).await
        }
        async fn select_files(&self, id: &str, file_ids: &str) -> Result<(), reqwest::Error> {
            self.inner.select_files(id, file_ids).await
        }
        async fn delete_torrent(&self, id: &str) -> Result<(), reqwest::Error> {
            self.inner.delete_torrent(id).await
        }
        async fn resolve_url(
            &self,
            loc: &crate::provider::FileLocator,
        ) -> Result<String, crate::error::AppError> {
            self.inner.resolve_url(loc).await
        }
        async fn invalidate(&self, loc: &crate::provider::FileLocator) {
            self.inner.invalidate(loc).await
        }
    }

    /// A film whose only copy the user deletes after the pass's listing, before the pass reaches
    /// it: the staged better release is rolled back (deleted, no record, no authoritative id), the
    /// slot and the gone copy's record are left as they were, and the title counts as visited.
    #[tokio::test]
    async fn a_movie_copy_deleted_during_the_pass_is_not_upgraded_back() {
        let store = mem_store().await;
        put_movie_copy(&store, 27205, "tt1", "hold").await;
        let (mut app, added, deleted) = unknown_movie_app(&store, vec![remux_candidate()]);
        app.provider = DeletedDuringPass::wrap(app.provider.clone(), &["hold"]);

        run_upgrade_once(&app).await;

        assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
        assert_eq!(
            *deleted.lock().unwrap(),
            vec!["tnew".to_string()],
            "the staged release is rolled back"
        );
        assert!(store.get_owned("hnew".into()).await.is_none());
        assert!(store.authoritative_meta("hnew".into()).await.is_none());
        assert!(store.all_staging_intents().await.is_empty());
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold",
            "the slot is left as it was"
        );
        assert!(
            store.get_owned("hold".into()).await.is_some(),
            "left to the reaper and the reconciler"
        );
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 27205).await > 0,
            "evaluated: cursor stamped"
        );
    }

    /// The show-episode form of the above: the singleton's swap is rolled back and the show is
    /// still counted as visited (the rollback is not a deferral).
    #[tokio::test]
    async fn a_show_episode_deleted_during_the_pass_is_not_upgraded_back() {
        let mut h = show_harness_singleton_720_ep().await;
        h.app.provider = DeletedDuringPass::wrap(h.app.provider.clone(), &["e720"]);

        run_upgrade_once_with(
            &h.app,
            canned_details(Arc::new(AtomicUsize::new(0)), || Ok(fi_film_details())),
            |_| async { crate::tasks::AiredEpisodes::default() },
        )
        .await;

        let store = &h.app.store;
        assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
        assert_eq!(*h.deleted.lock().unwrap(), vec!["tep1080".to_string()]);
        assert!(store.get_owned(h.cand_1080_hash.clone()).await.is_none());
        assert!(store
            .authoritative_meta(h.cand_1080_hash.clone())
            .await
            .is_none());
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 1))
                .await
                .unwrap()
                .hash,
            h.old_720_hash
        );
        assert!(store.get_owned(h.old_720_hash.clone()).await.is_some());
        assert!(
            store.get_upgrade_checked(&MediaType::Show, SHOW_TMDB).await > 0,
            "evaluated: cursor stamped"
        );
    }

    /// Pack correction whose over-ceiling pack leaves the account while its replacement stages:
    /// the replacement is rolled back and the pass moves on (no deferral).
    #[tokio::test]
    async fn pack_correction_moves_on_when_the_pack_left_the_account_during_staging() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        h.app.provider = DeletedDuringPass::wrap(h.app.provider.clone(), &["pack2160"]);

        let deferred = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await
        .deferred;

        assert!(!deferred, "a copy that left the account is not a deferral");
        let store = &h.app.store;
        assert_eq!(*h.added.lock().unwrap(), vec![h.cand_1080_hash.clone()]);
        assert_eq!(*h.deleted.lock().unwrap(), vec!["tpack1080".to_string()]);
        assert!(store.get_owned(h.cand_1080_hash.clone()).await.is_none());
        assert!(store.get_owned(h.pack_hash.clone()).await.is_some());
        for e in [1, 2] {
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                    .await
                    .unwrap()
                    .hash,
                h.pack_hash,
                "E{e} slot untouched"
            );
        }
    }

    /// Consolidation whose scattered singles all leave the account while the pack stages: the pack
    /// is dropped before anything is recorded, and the singles' records and slots are untouched.
    /// With one of them still listed the season is consolidated as before.
    #[tokio::test]
    async fn consolidation_leaves_a_season_whose_copies_left_the_account_during_staging() {
        for gone in [&["e1", "e2"][..], &["e1"][..]] {
            let store = mem_store().await;
            seed_two_scattered_episodes(&store).await;
            let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
                torrents: show_listing(),
                add_magnet: Some(AddMagnetResponse {
                    id: "tpack".into(),
                    uri: String::new(),
                }),
                torrent_info: Some(pack_info()),
                resolved_url: Some("https://cdn/p1".into()),
                deleted: deleted.clone(),
                ..Default::default()
            });
            let app = app_with(
                Arc::new(MockScraper {
                    candidates: vec![season_pack_candidate()],
                    ..Default::default()
                }),
                DeletedDuringPass::wrap(provider, gone),
                store.clone(),
            );
            let res = consolidate_show_seasons(
                &UpgradePass::new(&app),
                SHOW_TMDB,
                &group_two(),
                &copies_of(&app, &owned_two()).await,
                &[(1, 1), (1, 2)],
                &[],
                Duration::from_secs(300),
            )
            .await;
            assert!(res.is_ok(), "{gone:?}: {res:?}");
            let slot = |e| store.get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e));
            if gone.len() == 2 {
                assert_eq!(*deleted.lock().unwrap(), vec!["tpack".to_string()]);
                assert!(store.get_owned("hpack".into()).await.is_none());
                assert!(store.all_staging_intents().await.is_empty());
                for (e, h) in [(1, "e1"), (2, "e2")] {
                    assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
                    assert_eq!(slot(e).await.unwrap().hash, h);
                }
            } else {
                assert!(store.get_owned("hpack".into()).await.is_some());
                assert_eq!(slot(1).await.unwrap().hash, "hpack");
                assert_eq!(slot(2).await.unwrap().hash, "hpack");
                assert_eq!(*deleted.lock().unwrap(), vec!["te2".to_string()]);
            }
        }
    }

    // ── pack candidates owned under another title ─────────────────────────────────────────────

    /// An owned record of another title (the same infohash recorded twice, e.g. a misidentified
    /// pack) whose torrent has left the account.
    async fn own_under_another_title(store: &Store, hash: &str) -> TitleCopy {
        let rec = TitleCopy {
            request: movie_req_for(4242, "tt4242"),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(q1080_web()),
        };
        store.put_owned(hash.into(), rec.clone()).await.unwrap();
        rec
    }

    /// A record of another title that is only shown (rule 7), as the step to version 10 carries a
    /// stored identification no owned record named, whose torrent has left the account.
    async fn only_shown_under_another_title(store: &Store, hash: &str) -> TorrentRecord {
        use crate::torrents::fixtures::{added_directly, film, film_file};
        let rec = TorrentRecord {
            shown_only: true,
            ..added_directly(
                vec![film(4242, "Other", "2001")],
                vec![film_file("Other.2001.mkv", 8_000_000_000, 4242)],
            )
        };
        store.put_torrent(hash.into(), rec.clone()).await.unwrap();
        rec
    }

    #[tokio::test]
    async fn rank_changes_skips_a_candidate_owned_under_another_title() {
        let store = mem_store().await;
        own_under_another_title(&store, "hnew").await;
        let (app, ..) = unknown_movie_app(&store, vec![]);
        let ranked = rank_changes(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &[remux_candidate()],
            &q1080_web(),
            &["hold".to_string()],
            &movie_req(),
        )
        .await
        .unwrap();
        assert!(ranked.is_empty(), "{ranked:?}");
    }

    #[tokio::test]
    async fn rank_changes_skips_a_candidate_whose_record_is_only_shown() {
        let store = mem_store().await;
        only_shown_under_another_title(&store, "hnew").await;
        let (app, ..) = unknown_movie_app(&store, vec![]);
        let ranked = rank_changes(
            &UpgradePass::new(&app),
            MediaKind::Movie,
            27205,
            &[remux_candidate()],
            &q1080_web(),
            &["hold".to_string()],
            &movie_req(),
        )
        .await
        .unwrap();
        assert!(ranked.is_empty(), "{ranked:?}");
    }

    #[tokio::test]
    async fn pack_correction_never_stages_a_pack_owned_under_another_title() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        let other = own_under_another_title(&h.app.store, &h.cand_1080_hash).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(h.added.lock().unwrap().is_empty(), "never staged");
        let rec = h.app.store.get_owned(h.cand_1080_hash.clone()).await;
        assert_eq!(rec.map(|r| r.request.tmdb_id), Some(other.request.tmdb_id));
        assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
    }

    #[tokio::test]
    async fn pack_correction_never_stages_a_pack_whose_record_is_only_shown() {
        let h = show_harness_pack_2160_with_1080_candidate().await;
        let shown = only_shown_under_another_title(&h.app.store, &h.cand_1080_hash).await;
        // The pack-correction loop itself skips the candidate: no provider listing is read for an
        // add, as `add_staging_candidate` would read one before its own check.
        let listings = Arc::new(AtomicUsize::new(0));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(&[h.pack_hash.as_str()]),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack1080".into(),
                uri: String::new(),
            }),
            get_torrents_calls: listings.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![RawCandidate {
                    name: "Torrentio\n1080p".into(),
                    description: "S.2019.S01.1080p.BluRay.x265\nRD+".into(),
                    info_hash: h.cand_1080_hash.clone(),
                    file_idx: None,
                    file_name: None,
                }],
                ..Default::default()
            }),
            provider,
            h.app.store.clone(),
        );
        let mut cfg = (*app.config.get()).clone();
        cfg.allow_resolution_downgrade = true;
        app.config.set(cfg);
        let owned = crate::torrents::copies(&app.store.all_torrents().await);
        let ended = correct_over_ceiling_packs(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &owned,
            std::slice::from_ref(&h.pack_hash),
            "tt9",
            Duration::from_secs(0),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(ended, PackCorrection::Done);
        assert_eq!(listings.load(Ordering::SeqCst), 0, "skipped before staging");
        assert!(added.lock().unwrap().is_empty(), "never staged");
        assert_eq!(
            app.store.get_torrent(h.cand_1080_hash.clone()).await,
            Some(shown)
        );
        assert!(app.store.get_torrent(h.pack_hash.clone()).await.is_some());
    }

    #[tokio::test]
    async fn consolidation_never_stages_a_pack_owned_under_another_title() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let other = own_under_another_title(&store, "hpack").await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(added.lock().unwrap().is_empty(), "never staged");
        let rec = store.get_owned("hpack".into()).await;
        assert_eq!(rec.map(|r| r.request.tmdb_id), Some(other.request.tmdb_id));
        for h in ["e1", "e2"] {
            assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
        }
    }

    #[tokio::test]
    async fn consolidation_never_stages_a_pack_whose_record_is_only_shown() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let shown = only_shown_under_another_title(&store, "hpack").await;
        // The consolidation loop itself skips the candidate: no provider listing is read for an
        // add, as `add_staging_candidate` would read one before its own check.
        let listings = Arc::new(AtomicUsize::new(0));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            get_torrents_calls: listings.clone(),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(listings.load(Ordering::SeqCst), 0, "skipped before staging");
        assert!(added.lock().unwrap().is_empty(), "never staged");
        assert_eq!(store.get_torrent("hpack".into()).await, Some(shown));
        for h in ["e1", "e2"] {
            assert!(store.get_torrent(h.into()).await.is_some(), "{h} kept");
        }
    }

    // ── corrections ───────────────────────────────────────────────────────────────────────────

    /// The film 27205's copy `hold`, served from `old.mkv`, as a cached WEB 1080p release.
    async fn hold_the_film(store: &Store) -> TitleCopy {
        let hold = TitleCopy {
            request: movie_req(),
            origin: Origin::Fetched,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: Some(q1080_web_scored(10)),
        };
        store.put_owned("hold".into(), hold.clone()).await.unwrap();
        store
            .put_selection(
                movie_slot(27205),
                SelectionEntry {
                    hash: "hold".into(),
                    file_path: "old.mkv".into(),
                },
            )
            .await
            .unwrap();
        hold
    }

    /// A correction of [`remux_candidate`]'s file from `was` to `to`.
    fn remux_corrected(
        was: crate::torrents::Placement,
        to: crate::torrents::Placement,
    ) -> crate::corrections::Correction {
        crate::corrections::fixtures::correction("M.2020.1080p.REMUX.mkv", 30_000_000_000, was, to)
    }

    /// The upgrade of the film 27205 held as `hold`, with [`remux_candidate`] on offer and staged
    /// as [`remux_info`] under a title check that answers `check`. Returns the outcome and every
    /// release added.
    async fn film_upgrade_with_the_remux_on_offer(
        store: &Store,
        hold: &TitleCopy,
        check: TitleCheck,
    ) -> (Result<(), UpgradeSkip>, Vec<String>) {
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            Arc::new(FixedValidator(check)),
        );
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            hold,
            Duration::from_secs(0),
        )
        .await;
        let added = added.lock().unwrap().clone();
        (res, added)
    }

    /// Rule 20: a better release a file of which was corrected away from the film is not staged
    /// for it.
    #[tokio::test]
    async fn a_better_release_corrected_away_from_the_film_is_not_staged_for_it() {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store
            .put_corrections(
                "hnew".into(),
                vec![remux_corrected(
                    crate::torrents::Placement::Film { tmdb_id: 27205 },
                    crate::torrents::Placement::Film { tmdb_id: 4242 },
                )],
            )
            .await
            .unwrap();
        let (res, added) =
            film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
        assert!(matches!(res, Err(UpgradeSkip::NoChange(_))), "{res:?}");
        assert!(added.is_empty(), "never staged: {added:?}");
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hold"
        );
    }

    /// Decision 7: when the corrections table cannot be read, the film's upgrade is put off to a
    /// later tick and nothing is staged.
    #[tokio::test]
    async fn a_correction_read_that_fails_defers_the_film_s_upgrade() {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store.make_corrections_table_unreadable();
        let (res, added) =
            film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Match).await;
        assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
        assert!(added.is_empty(), "never staged: {added:?}");
    }

    /// Ruling 9: a better release whose corrections row does not decode is not staged for the
    /// film, as a release corrected away from it is not, and the next better release is staged
    /// and adopted.
    #[tokio::test]
    async fn a_release_whose_corrections_row_does_not_decode_is_not_staged() {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store.put_raw_row("corrections", "hbad", b"not a correction");
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![
                    RawCandidate {
                        info_hash: "hbad".into(),
                        ..remux_candidate()
                    },
                    remux_candidate(),
                ],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            Arc::new(FixedValidator(TitleCheck::Match)),
        );
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            &hold,
            Duration::from_secs(0),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
    }

    /// Rule 16 and decision 8: a staged release whose corrections place its file on the film
    /// passes the title check without reading the file's name, and is adopted, not blacklisted.
    #[tokio::test]
    async fn a_staged_release_corrected_to_the_film_passes_the_title_check() {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store
            .put_corrections(
                "hnew".into(),
                vec![remux_corrected(
                    crate::torrents::Placement::Film { tmdb_id: 4242 },
                    crate::torrents::Placement::Film { tmdb_id: 27205 },
                )],
            )
            .await
            .unwrap();
        let (res, added) =
            film_upgrade_with_the_remux_on_offer(&store, &hold, TitleCheck::Mismatch).await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(added, vec!["hnew".to_string()]);
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await
        );
        assert_eq!(
            store.get_selection(movie_slot(27205)).await.unwrap().hash,
            "hnew"
        );
    }

    /// Ruling 8 and decision 8: a staged release of two feature-length films, the smaller of which
    /// a correction places on the film, is not set aside as a set by its files' names, as the
    /// fetch does not set it aside. The file checked is the corrected one and not the largest, so
    /// it passes a title check that refuses every name, and the film's slot names it.
    #[tokio::test]
    async fn a_staged_film_is_checked_on_the_file_its_correction_places_on_it() {
        const OTHER: &str = "Other.Film.2019.2160p.mkv";
        const REMUX: &str = "M.2020.1080p.REMUX.mkv";
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store
            .put_corrections(
                "hnew".into(),
                vec![remux_corrected(
                    crate::torrents::Placement::Film { tmdb_id: 4242 },
                    crate::torrents::Placement::Film { tmdb_id: 27205 },
                )],
            )
            .await
            .unwrap();
        let mut info = remux_info();
        info.files.insert(
            0,
            TorrentFile {
                id: 1,
                path: OTHER.into(),
                bytes: 40_000_000_000,
                selected: 1,
            },
        );
        info.links.insert(0, "https://cdn/other".into());
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..staging_mock(vec![hold_torrent()], info)
        });
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            Arc::new(FixedValidator(TitleCheck::Mismatch)),
        );
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            &hold,
            Duration::from_secs(0),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(*added.lock().unwrap(), vec!["hnew".to_string()]);
        assert!(!app.engine.is_known_set("hnew"), "not noted as a set");
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await
        );
        assert_eq!(
            store
                .get_selection(movie_slot(27205))
                .await
                .map(|s| (s.hash, s.file_path)),
            Some(("hnew".to_string(), REMUX.to_string()))
        );
    }

    /// Ruling 8: a staged release of two feature-length films, with a correction on an unrelated
    /// file and none on the film, is checked on the file a fetch would check, the one named for
    /// the film, though it is the smaller feature. The release is adopted and not blacklisted.
    #[tokio::test]
    async fn a_corrected_film_release_is_checked_on_the_file_named_for_the_film() {
        /// Matches the film's own file alone.
        struct MatchesTheFilm;
        #[async_trait]
        impl crate::acquire::TitleValidator for MatchesTheFilm {
            async fn validate(
                &self,
                file_path: &str,
                _n: &str,
                _t: u64,
                _k: MediaKind,
                _s: Option<u32>,
                _e: Option<u32>,
            ) -> TitleCheck {
                if file_path.starts_with("M.2020") {
                    TitleCheck::Match
                } else {
                    TitleCheck::Mismatch
                }
            }
        }
        const OTHER: &str = "Other.Film.2019.2160p.mkv";
        const REMUX: &str = "M.2020.1080p.REMUX.mkv";
        const SAMPLE: &str = "Sample.mkv";
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store
            .put_corrections(
                "hnew".into(),
                vec![crate::corrections::fixtures::correction(
                    SAMPLE,
                    100_000_000,
                    crate::torrents::Placement::Nothing { beside: None },
                    crate::torrents::Placement::Film { tmdb_id: 4242 },
                )],
            )
            .await
            .unwrap();
        let mut info = remux_info();
        info.files.insert(
            0,
            TorrentFile {
                id: 1,
                path: OTHER.into(),
                bytes: 40_000_000_000,
                selected: 1,
            },
        );
        info.files.push(TorrentFile {
            id: 2,
            path: SAMPLE.into(),
            bytes: 100_000_000,
            selected: 1,
        });
        info.links = vec![
            "https://cdn/other".into(),
            "https://cdn/new".into(),
            "https://cdn/sample".into(),
        ];
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..staging_mock(vec![hold_torrent()], info)
        });
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![remux_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            Arc::new(MatchesTheFilm),
        );
        let res = try_upgrade_movie(
            &UpgradePass::new(&app),
            27205,
            &["hold".to_string()],
            &hold,
            Duration::from_secs(0),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(
            !store
                .is_blacklisted(MediaKind::Movie, 27205, "hnew".into())
                .await
        );
        assert_eq!(
            store
                .get_selection(movie_slot(27205))
                .await
                .map(|s| (s.hash, s.file_path)),
            Some(("hnew".to_string(), REMUX.to_string()))
        );
    }

    /// Ruling 8 in consolidation's regression check: a staged pack whose file named S01E02 is
    /// tagged 480p and a person said is nothing, beside a 1080p file they said is S01E02, reads
    /// S01E02 at the 1080p file, as the scan will place it, and is not refused as a regression
    /// against the owned 1080p copy. Ruling 2 does not refuse it: S01E02 is placed on the pack
    /// again.
    #[tokio::test]
    async fn consolidation_judges_a_staged_pack_s_files_as_its_corrections_place_them() {
        const LOW: &str = "S.S01E02.480p.mkv";
        const ALT: &str = "S.Alt.1080p.BluRay.mkv";
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let e02 = crate::torrents::Placement::Episodes {
            tmdb_id: SHOW_TMDB,
            episodes: vec![(1, 2)],
        };
        let nothing = crate::torrents::Placement::Nothing { beside: None };
        store
            .put_corrections(
                "hpack".into(),
                vec![
                    crate::corrections::fixtures::correction(
                        LOW,
                        1_000_000_000,
                        e02.clone(),
                        nothing.clone(),
                    ),
                    crate::corrections::fixtures::correction(ALT, 2_000_000_000, nothing, e02),
                ],
            )
            .await
            .unwrap();
        let mut info = pack_info();
        info.files[1] = TorrentFile {
            id: 1,
            path: LOW.into(),
            bytes: 1_000_000_000,
            selected: 1,
        };
        info.files.push(TorrentFile {
            id: 2,
            path: ALT.into(),
            bytes: 2_000_000_000,
            selected: 1,
        });
        info.links.push("https://cdn/p3".into());
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(info),
            resolved_url: Some("https://cdn/p1".into()),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            store
                .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, 2))
                .await
                .map(|s| (s.hash, s.file_path)),
            Some(("hpack".to_string(), ALT.to_string()))
        );
    }

    /// A correction of `hash`'s file from S01E02 of [`SHOW_TMDB`] to nothing, as rule 20 reads it:
    /// moved away from that episode.
    async fn correct_away_from_s01e02(store: &Store, hash: &str) {
        store
            .put_corrections(
                hash.into(),
                vec![crate::corrections::fixtures::correction(
                    "S.S01E02.mkv",
                    1_000_000_000,
                    crate::torrents::Placement::Episodes {
                        tmdb_id: SHOW_TMDB,
                        episodes: vec![(1, 2)],
                    },
                    crate::torrents::Placement::Nothing { beside: None },
                )],
            )
            .await
            .unwrap();
    }

    /// Rule 20: a request for a season is a request for each of its episodes, so consolidation
    /// stages no season pack one of whose episodes was corrected away from the show.
    #[tokio::test]
    async fn consolidation_never_stages_a_pack_corrected_away_from_an_episode_of_the_season() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        correct_away_from_s01e02(&store, "hpack").await;
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(added.lock().unwrap().is_empty(), "never staged");
        for h in ["e1", "e2"] {
            assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
        }
    }

    /// Rule 20 in the correction of a pack above the ceiling: no replacement pack is staged for a
    /// season one of whose episodes it was corrected away from.
    #[tokio::test]
    async fn pack_correction_never_stages_a_pack_corrected_away_from_an_episode_of_the_season() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        correct_away_from_s01e02(&h.app.store, &h.cand_1080_hash).await;
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &h.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(h.added.lock().unwrap().is_empty(), "never staged");
        assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
    }

    /// Ruling 8: consolidation stages a season pack whose S01E01 and S01E02 files a person
    /// swapped, which rule 20 does not refuse (ruling 2). Its episodes are mapped as the
    /// corrections say, so the title check reads the correction of the file it checks and asks
    /// nothing of the names, and each slot names the file the person said is that episode.
    #[tokio::test]
    async fn consolidation_maps_a_staged_pack_s_episodes_as_its_corrections_do() {
        const E01_FILE: &str = "S.S01E01.1080p.BluRay.mkv";
        const E02_FILE: &str = "S.S01E02.1080p.BluRay.mkv";
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        let episodes = |e: u32| crate::torrents::Placement::Episodes {
            tmdb_id: SHOW_TMDB,
            episodes: vec![(1, e)],
        };
        store
            .put_corrections(
                "hpack".into(),
                vec![
                    crate::corrections::fixtures::correction(
                        E01_FILE,
                        2_000_000_000,
                        episodes(1),
                        episodes(2),
                    ),
                    crate::corrections::fixtures::correction(
                        E02_FILE,
                        2_000_000_000,
                        episodes(2),
                        episodes(1),
                    ),
                ],
            )
            .await
            .unwrap();
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            ..Default::default()
        });
        let app = app_with_validator(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
            passing_prober(),
            Arc::new(FixedValidator(TitleCheck::Mismatch)),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(
            !store
                .is_blacklisted(MediaKind::Series, SHOW_TMDB, "hpack".into())
                .await,
            "the title check read the correction"
        );
        for (e, file) in [(1, E02_FILE), (2, E01_FILE)] {
            assert_eq!(
                store
                    .get_selection(crate::store::episode_slot(SHOW_TMDB, 1, e))
                    .await
                    .map(|s| (s.hash, s.file_path)),
                Some(("hpack".to_string(), file.to_string())),
                "S01E{e:02}'s slot names the file corrected to it"
            );
        }
    }

    /// Decision 7 at consolidation: when the corrections table cannot be read, nothing is staged
    /// and the show is put off to a later tick.
    #[tokio::test]
    async fn consolidation_defers_when_the_corrections_cannot_be_read() {
        let store = mem_store().await;
        seed_two_scattered_episodes(&store).await;
        store.make_corrections_table_unreadable();
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: show_listing(),
            add_magnet: Some(AddMagnetResponse {
                id: "tpack".into(),
                uri: String::new(),
            }),
            torrent_info: Some(pack_info()),
            resolved_url: Some("https://cdn/p1".into()),
            added: added.clone(),
            ..Default::default()
        });
        let app = app_with(
            Arc::new(MockScraper {
                candidates: vec![season_pack_candidate()],
                ..Default::default()
            }),
            provider,
            store.clone(),
        );
        let res = consolidate_show_seasons(
            &UpgradePass::new(&app),
            SHOW_TMDB,
            &group_two(),
            &copies_of(&app, &owned_two()).await,
            &[(1, 1), (1, 2)],
            &[],
            Duration::from_secs(300),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
        assert!(added.lock().unwrap().is_empty(), "never staged");
        for h in ["e1", "e2"] {
            assert!(store.get_owned(h.into()).await.is_some(), "{h} kept");
        }
    }

    /// Decision 7 in the correction of a pack above the ceiling: when the corrections table
    /// cannot be read, nothing is staged and the pack is put off to a later tick.
    #[tokio::test]
    async fn pack_correction_defers_when_the_corrections_cannot_be_read() {
        let mut h = show_harness_pack_2160_with_1080_candidate().await;
        h.set_allow_downgrade(true);
        h.app.store.make_corrections_table_unreadable();
        let owned = vec![(
            h.pack_hash.clone(),
            h.app.store.get_owned(h.pack_hash.clone()).await.unwrap(),
        )];
        let ended = correct_over_ceiling_packs(
            &UpgradePass::new(&h.app),
            h.tmdb,
            &owned,
            &h.group_hashes,
            "tt9",
            Duration::from_secs(0),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(ended, PackCorrection::Deferred);
        assert!(h.added.lock().unwrap().is_empty(), "never staged");
        assert!(h.app.store.get_owned(h.pack_hash.clone()).await.is_some());
    }

    /// Decision 7 at a staging site: when the staged release's own corrections cannot be read,
    /// it is not added and the film is put off to a later tick.
    #[tokio::test]
    async fn staging_defers_when_the_release_s_corrections_cannot_be_read() {
        let store = mem_store().await;
        let hold = hold_the_film(&store).await;
        store.put_raw_row("corrections", "hnew", b"not a correction");
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            added: added.clone(),
            ..staging_mock(vec![hold_torrent()], remux_info())
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let res = stage_and_verify(
            &UpgradePass::new(&app),
            27205,
            &hold.request,
            &release::parse(&remux_candidate()),
        )
        .await;
        assert!(matches!(res, Err(UpgradeSkip::Deferred(_))), "{res:?}");
        assert!(added.lock().unwrap().is_empty(), "never staged");
    }

    /// Rule 20 in phase (1): a single corrected away from the episode its singleton holds is not
    /// staged for it, though the episode is searched and the single would improve on it.
    #[tokio::test]
    async fn an_episode_s_upgrade_does_not_take_a_single_corrected_away_from_it() {
        let f = pack_fixture(
            &[(1, q_sd_web_unverified())],
            &[2, 3],
            &[2, 3],
            q1080_web(),
            vec![(1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        f.store
            .put_corrections(
                "hw1".into(),
                vec![crate::corrections::fixtures::correction(
                    "S.S01E01.1080p.WEB-DL.mkv",
                    1_000_000_000,
                    crate::torrents::Placement::Episodes {
                        tmdb_id: SHOW_TMDB,
                        episodes: vec![(1, 1)],
                    },
                    crate::torrents::Placement::Nothing { beside: None },
                )],
            )
            .await
            .unwrap();
        upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(
            f.calls.lock().unwrap().contains(&(Some(1), Some(1))),
            "E01 was searched"
        );
        assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
        assert_eq!(slot_hash(&f.store, 1).await, "s1");
    }

    /// Decision 7 in phase (1): when the corrections table cannot be read, nothing is staged and
    /// the show visit is put off to a later tick.
    #[tokio::test]
    async fn an_episode_s_upgrade_defers_when_the_corrections_cannot_be_read() {
        let f = pack_fixture(
            &[(1, q_sd_web_unverified())],
            &[2, 3],
            &[2, 3],
            q1080_web(),
            vec![(1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL"))],
            false,
        )
        .await;
        f.store.make_corrections_table_unreadable();
        let pass = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(pass.deferred, "the visit defers");
        assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
        assert_eq!(slot_hash(&f.store, 1).await, "s1");
    }

    /// Decision 7 in phase (2): when the corrections table cannot be read, no single is staged
    /// from a pack and the show visit is put off to a later tick.
    #[tokio::test]
    async fn a_pack_split_defers_when_the_corrections_cannot_be_read() {
        let f = pack_fixture(
            &[],
            &[1, 2],
            &[1, 2],
            q_sd_web_unverified(),
            vec![
                (1, single_candidate(1, "hw1", "1080p", "1080p.WEB-DL")),
                (2, single_candidate(2, "hw2", "1080p", "1080p.WEB-DL")),
            ],
            false,
        )
        .await;
        let pack = show_torrent(
            Origin::AddedDirectly,
            (1u32..)
                .zip(mixed_files())
                .map(|(e, (path, q))| on_episode(path, SHOW_TMDB, (1, e), Some(q)))
                .collect(),
        );
        f.store
            .put_torrent(PACK.into(), pack.clone())
            .await
            .unwrap();
        f.store.make_corrections_table_unreadable();
        let pass = upgrade_show_episodes_and_packs(
            &UpgradePass::new(&f.app),
            SHOW_TMDB,
            &f.group_hashes,
            Duration::from_secs(0),
        )
        .await;
        assert!(pass.deferred, "the visit defers");
        assert!(f.added.lock().unwrap().is_empty(), "nothing is staged");
        for e in 1..=2u32 {
            assert_eq!(slot_hash(&f.store, e).await, PACK, "E{e} stays on the pack");
        }
    }

    // ── the queue counts only copies still in the account ────────────────────────────────────

    /// Own a movie copy `h<tmdb_id><suffix>` of `tmdb_id` at `quality`.
    async fn put_film(store: &Store, tmdb_id: u64, suffix: &str, quality: QualitySummary) {
        let mut req = movie_req_for(tmdb_id, &format!("tt{tmdb_id}"));
        req.metadata.external_id = Some(format!("tmdb:{tmdb_id}"));
        store
            .put_owned(
                format!("h{tmdb_id}{suffix}"),
                TitleCopy {
                    request: req,
                    origin: Origin::Fetched,
                    added_at: 1,
                    status: OwnedStatus::Verified,
                    provides: vec![],
                    quality: Some(quality),
                },
            )
            .await
            .unwrap();
    }

    /// An app over `store` whose account lists `listed`, scraping nothing, with `budget`.
    /// Until first-start setup is finished the pass does nothing at all: not even the provider
    /// listing is fetched. Once it is finished, the same app's pass lists the provider.
    #[tokio::test]
    async fn the_upgrade_pass_does_nothing_before_setup_is_finished() {
        let store = Store::in_memory();
        let listings = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            get_torrents_calls: listings.clone(),
            ..Default::default()
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());

        run_upgrade_once(&app).await;
        assert_eq!(listings.load(Ordering::SeqCst), 0);

        crate::tasks::test_support::finish_setup(&store).await;
        run_upgrade_once(&app).await;
        assert_eq!(listings.load(Ordering::SeqCst), 1);
    }

    fn budget_app(store: &Store, listed: &[&str], budget: u32) -> AppState {
        let provider: Arc<dyn DebridProvider> = Arc::new(MockProvider {
            torrents: listing_of(listed),
            ..Default::default()
        });
        let app = app_with(Arc::new(MockScraper::default()), provider, store.clone());
        let mut config = (*app.config.get()).clone();
        config.upgrade.budget_per_tick = Some(budget);
        app.config.set(config);
        app
    }

    /// A title whose copies have all left the account is stamped and takes no budget slot: with a
    /// budget of 1, the present title is visited even though the absent one was checked longer ago
    /// (and holds a copy of unknown quality).
    #[tokio::test]
    async fn a_title_with_no_copy_left_takes_no_budget_slot() {
        let store = mem_store().await;
        let unknown = QualitySummary {
            resolution: 0,
            ..q1080_web()
        };
        put_film(&store, 101, "", unknown).await;
        put_film(&store, 202, "", q1080_web()).await;
        for (id, last) in [(101u64, 1_000u64), (202, 2_000)] {
            store
                .set_upgrade_checked(&MediaType::Movie, id, last)
                .await
                .unwrap();
        }
        let app = budget_app(&store, &["h202"], 1);

        run_upgrade_once(&app).await;

        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 202).await > 2_000,
            "the present title is visited"
        );
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 101).await > 1_000,
            "the absent title is stamped"
        );
    }

    /// A copy that has left the account doesn't make its title one needing attention: with a
    /// budget of 2 (one slot for attention titles), the slot goes to the title whose PRESENT copy
    /// is of unknown quality, not to a title whose only unknown copy is gone.
    #[tokio::test]
    async fn an_absent_copy_does_not_lift_a_title_into_the_attention_share() {
        let store = mem_store().await;
        let unknown = QualitySummary {
            resolution: 0,
            ..q1080_web()
        };
        put_film(&store, 101, "", q1080_web()).await;
        put_film(&store, 101, "b", unknown.clone()).await; // absent
        put_film(&store, 202, "", unknown).await;
        put_film(&store, 303, "", q1080_web()).await;
        for (id, last) in [(101u64, 1_000u64), (202, 2_000), (303, 500)] {
            store
                .set_upgrade_checked(&MediaType::Movie, id, last)
                .await
                .unwrap();
        }
        let app = budget_app(&store, &["h101", "h202", "h303"], 2);

        run_upgrade_once(&app).await;

        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 202).await > 2_000,
            "the title holding a present unknown copy takes the attention slot"
        );
        assert!(
            store.get_upgrade_checked(&MediaType::Movie, 303).await > 500,
            "the rest of the budget goes to the stalest title"
        );
        assert_eq!(
            store.get_upgrade_checked(&MediaType::Movie, 101).await,
            1_000,
            "over budget this pass"
        );
    }
}
