//! Background-job scheduler: cooperating jobs over a shared [`AppState`].
//!
//! - **Scan task** = `run_scan_loop`, supervised (restarted after a panic), running
//!   `tasks::scan_tick` every `SCAN_INTERVAL_SECS`; see `scan_tick` for its steps. The staging
//!   sweep (`upgrade::sweep_staging_intents`) runs on every trusted listing whatever the operator
//!   flags say, and can delete torrents. Once first-start setup is finished, so does the same-hash
//!   duplicate deletion (`tasks::dedup_torrents_by_hash`, idle-gated). `observe` deletes rejected
//!   acquisitions and, once setup is finished, dead torrents, and `dedup_owned` deletes redundant
//!   copies only with `DEDUP_REMOVE_DUPLICATES` and setup finished.
//! - **Reconcile task** = [`reconcile_job`]: reads the episode numberings that are due
//!   ([`Refresher`]), applies the list rules (`watchlist::maintain_lists`),
//!   then `reconcile_wanted` fetches listed movies and removes each torrent that holds a title
//!   nobody has listed for `REMOVAL_DELAY_SECS` and no title that is kept (`crate::keeping`), then
//!   a pass that fetches the listed titles' records that have
//!   no name is started on its own task ([`TitleNamer`]). Cadence: `WATCHLIST_SYNC_INTERVAL_SECS`,
//!   or at once on a nudge (`AppState::reconcile_nudge`, [`periodic_or_nudged`]).
//! - **Episode monitor task** = `monitor_episodes`: fetches the episodes of listed shows.
//!   Cadence: `EPISODE_CHECK_INTERVAL_SECS`, or at once on the same nudge.
//! - **Upgrade task** (SP3) = `run_upgrade_once` (daily quality-upgrade + full-season consolidation)
//!   on [`upgrade_schedule`]. Always spawned; it passes only while `config.upgrade.enabled()`
//!   (`UPGRADE_INTERVAL_SECS > 0`), and while the engine is off it waits for the configuration to
//!   change. Cadence: `UPGRADE_INTERVAL_SECS`; the first pass after the engine is on, at start-up
//!   or after a change, waits out what is left of the read-activity start-up grace
//!   ([`upgrade_first_run_delay`]), during which it could do nothing.
//!
//! - **Jellyfin watch sync task** = [`jellyfin_job`]: `jellyfin_sync::sync_and_maintain_lists`
//!   (`sync_all`, then the list rules) when `jellyfin_sync::full_read_due` says so, on
//!   [`jellyfin_schedule`]. Always spawned; it runs while the Jellyfin holder has a client, at once
//!   when a change sets one, and waits for a change while it has none. Cadence:
//!   `JELLYFIN_SYNC_INTERVAL_SECS`, the full read dropping to hourly while the Webhook plugin's
//!   events arrive (`AppState::jellyfin_events`).
//! - **Account move task** = `account_move::run_once`: asks the new account for the releases a move
//!   to another debrid account noted. Cadence: `account_move::RUN_EVERY`, or at once on
//!   `AppState::scan_nudge`, which a switch sends.
//!
//! The scan, reconcile, episode monitor, upgrade and account move runs each hold
//! `AppState::run_gate` for reading from start to end, so no switch to another debrid account
//! comes between a run's listing and what it writes or deletes (`account_move::RunGate`). The
//! reconcile run reads the episode numberings before its hold.
//!
//! Every task is always spawned: the upgrade task passes only while `UPGRADE_INTERVAL_SECS` is not
//! 0, and the Jellyfin task runs only while a Jellyfin client is set. The scan, reconcile, episode
//! monitor and upgrade runs do nothing while no provider or no TMDB key is set
//! (`connections::Connections::ready_to_run`). Each job reads the configuration
//! (`AppState::config`) once at the start of each run and keeps that snapshot to the run's end;
//! each reads its interval before each wait, and a configuration change wakes a waiting job, which
//! then waits out a changed interval from that moment ([`periodic`]). Until
//! first-start setup is finished, the list rules, the reconcile, the episode monitor and the
//! upgrade pass return at once, and the scan loop fetches nothing and removes nothing from the
//! library (see `tasks::scan_tick`) except in two places that finish work the engine had already
//! begun: `observe` settles acquisitions in flight and deletes a copy it rejects (without fetching
//! a replacement), and the staging sweep deletes torrents the engine added and never recorded.

use crate::app_state::AppState;
use crate::jellyfin_sync::{full_read_due, sync_and_maintain_lists};
use crate::renumber::Refresher;
use crate::tasks::{monitor_episodes, reconcile_wanted, run_scan_loop, WatchlistRun};
use crate::titles;
use crate::upgrade::run_upgrade_once;
use crate::vfs::MediaType;
use crate::watchlist::maintain_lists;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::info;

/// Run one tick of `job`, but cancel it promptly if shutdown fires MID-tick. Returns `false` when
/// shutdown fired (or its sender was dropped) during the tick.
///
/// A long tick (e.g. an upgrade budget staging many candidates, each polling the provider for
/// seconds) must not delay graceful shutdown past the container's stop grace (→ SIGKILL) — the
/// scan loop already bails mid-work, so the periodic jobs must too. The job is CANCELLED, not
/// drained: dropping its future stops it at the await point it is parked on. The jobs are
/// idempotent and all persistence is via ACID redb writes, so a later tick redoes the work. What a
/// cancelled tick can leave behind is a provider torrent it added but never recorded. Both add
/// paths open a staging intent before the add and close it once the hash is recorded: an upgrade
/// candidate cut off mid-staging, and an `acquire` cut off between its add and its `Pending`
/// record, keep theirs open, so the account mirror never adopts the unchecked release and the scan
/// loop's staging sweep deletes it (`upgrade::sweep_staging_intents`).
///
/// The job runs under `catch_unwind` so a panic in ONE tick is logged and the schedule continues,
/// rather than unwinding the schedule and silently disabling this subsystem for the process
/// lifetime (a `JoinError` would otherwise surface only at shutdown). `catch_unwind` (not
/// `tokio::spawn`) is used so the mid-tick cancellation is preserved — spawning would detach the
/// task on shutdown instead of dropping it. A caught panic leaves at worst what a cancellation
/// does (above): a staging intent the scan loop's sweep picks up once it is older than
/// `upgrade::STAGING_ABANDONED_AFTER_SECS`. The `job()` invocation itself is wrapped in the caught
/// async block (not evaluated eagerly as `catch_unwind(job())` would), so a panic while
/// *constructing* a tick's future is caught too, not just a panic while polling it.
async fn run_tick<F, Fut>(shutdown: &mut watch::Receiver<bool>, job: &mut F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use futures_util::FutureExt;
    tokio::select! {
        res = std::panic::AssertUnwindSafe(async { job().await }).catch_unwind() => {
            if res.is_err() {
                tracing::error!("periodic job panicked; tick aborted, schedule continues");
            }
            true
        }
        // shutdown signalled (Ok) or sender dropped (Err) — either way, stop.
        _ = shutdown.changed() => false,
    }
}

/// Run `job` immediately, then sleep `interval` after EACH tick completes (a fixed-DELAY cadence, so
/// the effective period is `tick_duration + interval`), until `shutdown` flips to true. Fixed-delay
/// (not fixed-rate) is deliberate: it can never overlap two ticks of the same job, and for the
/// daily/15-min cadences here the tick-duration drift is negligible. A tick is cancelled when
/// shutdown fires mid-tick, and a panicking tick is logged and the schedule continues
/// ([`run_tick`]).
///
/// `interval` is read before each wait, so a change made during a run applies to the wait that
/// follows it. `changed` (`ConfigHandle::changed`) wakes a wait in progress: when `interval` then
/// reads differently, the new interval is waited out in full from that moment, and the job does not
/// run early; when it reads the same, the wait goes on as it was ([`wait_out`]).
pub async fn periodic<F, Fut>(
    interval: impl Fn() -> Duration + Send,
    changed: watch::Receiver<u64>,
    shutdown: watch::Receiver<bool>,
    job: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    periodic_after(Duration::ZERO, interval, changed, shutdown, job).await
}

/// Like `periodic`, and also runs the job as soon as `nudge` is notified.
///
/// The job runs when `interval` has passed since the last run ended or when `nudge`'s value
/// changes, whichever comes first, and never overlaps itself. Each run covers every nudge sent
/// before it starts; a nudge sent while it runs makes the next run start as soon as it ends, and
/// any number of them make one run. The interval, a configuration change, shutdown and panics are
/// handled as in `periodic`. If the nudge sender is dropped, the schedule falls back to the
/// interval alone.
pub async fn periodic_or_nudged<F, Fut>(
    interval: impl Fn() -> Duration + Send,
    mut changed: watch::Receiver<u64>,
    mut nudge: watch::Receiver<u64>,
    mut shutdown: watch::Receiver<bool>,
    mut job: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    schedule(
        FirstRun::Now,
        &interval,
        &|| true,
        &mut changed,
        Some(&mut nudge),
        &mut shutdown,
        &mut job,
    )
    .await;
}

/// [`periodic`], but the first run waits `first_delay` (returning early, without running the job, if
/// `shutdown` fires meanwhile). A zero delay is exactly `periodic`.
pub async fn periodic_after<F, Fut>(
    first_delay: Duration,
    interval: impl Fn() -> Duration + Send,
    mut changed: watch::Receiver<u64>,
    mut shutdown: watch::Receiver<bool>,
    mut job: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let first = if first_delay.is_zero() {
        FirstRun::Now
    } else {
        FirstRun::At(deadline(tokio::time::Instant::now(), first_delay))
    };
    schedule(
        first,
        &interval,
        &|| true,
        &mut changed,
        None,
        &mut shutdown,
        &mut job,
    )
    .await;
}

/// When a [`schedule`]'s first run comes.
#[derive(Clone, Copy)]
enum FirstRun {
    /// At once.
    Now,
    /// At this instant, whatever the configuration does meanwhile.
    At(tokio::time::Instant),
    /// One interval from now, the interval read as for any wait, and not before this instant.
    AfterInterval { not_before: tokio::time::Instant },
}

/// `from` plus `wait`, or a time thirty years on when that overflows (as `tokio::time::sleep`
/// treats an interval too long to add).
fn deadline(from: tokio::time::Instant, wait: Duration) -> tokio::time::Instant {
    from.checked_add(wait)
        .unwrap_or_else(|| from + Duration::from_secs(86_400 * 365 * 30))
}

/// How a [`schedule`] ended.
enum Ended {
    /// Shutdown fired, or its sender was dropped.
    Shutdown,
    /// A configuration change made `on()` read false.
    TurnedOff,
}

/// What ended a [`wait_out`].
enum Waited {
    Elapsed,
    Nudged,
    TurnedOff,
    Shutdown,
}

/// The schedule of [`periodic_after`], [`periodic_or_nudged`] and [`upgrade_schedule`]: the first
/// run as `first` says, then run `job` and wait `interval` ([`wait_out`]) in turn, until shutdown,
/// or until `on()` reads false: at a configuration change, or as a run ends. A run in progress is
/// not cut off by that change: it ends with the configuration it started with, and no run follows
/// it.
async fn schedule<F, Fut>(
    first: FirstRun,
    interval: &impl Fn() -> Duration,
    on: &impl Fn() -> bool,
    changed: &mut watch::Receiver<u64>,
    mut nudge: Option<&mut watch::Receiver<u64>>,
    shutdown: &mut watch::Receiver<bool>,
    job: &mut F,
) -> Ended
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let first_wait = match first {
        FirstRun::Now => None,
        // An interval that reads zero whatever the configuration says: the wait ends at `at`.
        FirstRun::At(at) => {
            Some(wait_out(&|| Duration::ZERO, on, changed, None, shutdown, Some(at)).await)
        }
        FirstRun::AfterInterval { not_before } => {
            Some(wait_out(interval, on, changed, None, shutdown, Some(not_before)).await)
        }
    };
    match first_wait {
        None | Some(Waited::Elapsed | Waited::Nudged) => {}
        Some(Waited::TurnedOff) => return Ended::TurnedOff,
        Some(Waited::Shutdown) => return Ended::Shutdown,
    }
    loop {
        if *shutdown.borrow() {
            return Ended::Shutdown;
        }
        // This run covers every nudge so far; one that arrives while it runs is seen afterwards.
        if let Some(nudge) = nudge.as_deref_mut() {
            nudge.mark_unchanged();
        }
        if !run_tick(shutdown, job).await {
            return Ended::Shutdown;
        }
        // A change that turned it off during the run: no wait, and no run after it.
        if !on() {
            return Ended::TurnedOff;
        }
        match wait_out(interval, on, changed, nudge.as_deref_mut(), shutdown, None).await {
            Waited::Elapsed | Waited::Nudged => {}
            Waited::TurnedOff => return Ended::TurnedOff,
            Waited::Shutdown => return Ended::Shutdown,
        }
    }
}

/// Wait out `interval()`, read as the wait starts, and when `not_before` is given, until then at
/// least, unless `nudge` (when given) changes first, or shutdown fires. A configuration
/// change on `changed` wakes the wait: it ends when `on()` now reads false; when `interval()` now
/// reads differently, the new interval is waited out in full from that moment, still not before
/// `not_before`; otherwise the wait goes on to the deadline it had. A dropped `changed` or `nudge`
/// sender leaves the wait to the interval. A dropped shutdown sender ends the wait as shutdown
/// does, rather than letting the caller hot-spin re-running its job (a dropped sender resolves
/// `changed()` at once and forever while `borrow()` stays false).
async fn wait_out(
    interval: &impl Fn() -> Duration,
    on: &impl Fn() -> bool,
    changed: &mut watch::Receiver<u64>,
    mut nudge: Option<&mut watch::Receiver<u64>>,
    shutdown: &mut watch::Receiver<bool>,
    not_before: Option<tokio::time::Instant>,
) -> Waited {
    let until = |wait: Duration| {
        let at = deadline(tokio::time::Instant::now(), wait);
        not_before.map_or(at, |floor| at.max(floor))
    };
    let mut waiting = interval();
    let sleep = tokio::time::sleep_until(until(waiting));
    tokio::pin!(sleep);
    let mut changes_open = changed.has_changed().is_ok();
    let mut nudge_open = nudge.as_ref().is_some_and(|n| n.has_changed().is_ok());
    loop {
        tokio::select! {
            () = &mut sleep => return Waited::Elapsed,
            res = changed.changed(), if changes_open => {
                if res.is_err() {
                    changes_open = false;
                    continue;
                }
                if !on() {
                    return Waited::TurnedOff;
                }
                let now_reads = interval();
                if now_reads != waiting {
                    waiting = now_reads;
                    sleep.set(tokio::time::sleep_until(until(waiting)));
                }
            }
            res = async { nudge.as_deref_mut().expect("a nudge receiver").changed().await }, if nudge_open => {
                if res.is_ok() {
                    return Waited::Nudged;
                }
                // The sender is gone, so no nudge can come: wait out the interval.
                nudge_open = false;
            }
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    return Waited::Shutdown;
                }
            }
        }
    }
}

/// Wait out `interval()` as [`periodic`] waits between runs ([`wait_out`]): a change on `changed`
/// that makes the interval read differently waits the new one out from that moment, and a change
/// of `nudge` ends the wait at once. Returns `false` when shutdown fires (or its sender is dropped)
/// first. The scan loop waits between ticks with it, nudged by `AppState::scan_nudge`.
pub(crate) async fn wait_interval(
    interval: impl Fn() -> Duration,
    changed: &mut watch::Receiver<u64>,
    nudge: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    !matches!(
        wait_out(&interval, &|| true, changed, Some(nudge), shutdown, None).await,
        Waited::Shutdown
    )
}

/// The upgrade job: `job` runs while the configuration has the engine on
/// (`UpgradeConfig::enabled`, `UPGRADE_INTERVAL_SECS` not 0), and the job waits for a change while
/// it is off, with no timer. A save never starts a pass. The end of the start-up grace is fixed once,
/// as the job starts: now plus `first_delay()` (what is left of the grace then), so no later save
/// moves it. At process start, with the engine on, the first pass comes at that instant, whatever
/// is saved meanwhile. After a change that turns the engine on, the first pass comes an interval
/// after that change, or at the grace end if that is later; a save that changes the interval counts
/// the new one from that save, and one that leaves it alone moves nothing. Each time, `announce` is
/// told how long the first pass is away, and the passes then follow every `UPGRADE_INTERVAL_SECS`,
/// read before each wait, as in [`periodic_after`]. A change that turns the engine off ends the wait
/// in progress, and no pass follows until one turns it on again; a pass in progress then ends with
/// the configuration it started with, and no pass follows it.
async fn upgrade_schedule<F, Fut, A, AFut>(
    config: crate::config::ConfigHandle,
    first_delay: impl Fn() -> Duration + Send,
    mut announce: A,
    mut shutdown: watch::Receiver<bool>,
    mut job: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
    A: FnMut(Duration) -> AFut,
    AFut: std::future::Future<Output = ()>,
{
    let mut changed = config.changed();
    let on = || config.get().upgrade.enabled();
    let interval = || Duration::from_secs(config.get().upgrade.interval_secs);
    let grace_end = deadline(tokio::time::Instant::now(), first_delay());
    let mut at_start = true;
    loop {
        if *shutdown.borrow() {
            return;
        }
        if !on() {
            at_start = false;
            info!("Upgrade engine disabled in the settings");
            if !wait_until_on(&on, &mut changed, &mut shutdown).await {
                return;
            }
        }
        // At start-up the end of the grace; after a change that turned the engine on, an interval
        // from that change, or the end of the grace if that is later.
        let now = tokio::time::Instant::now();
        let (first, first_at) = if std::mem::replace(&mut at_start, false) {
            (FirstRun::At(grace_end), grace_end)
        } else {
            let not_before = grace_end;
            (
                FirstRun::AfterInterval { not_before },
                deadline(now, interval()).max(not_before),
            )
        };
        announce(first_at.saturating_duration_since(now)).await;
        match schedule(
            first,
            &interval,
            &on,
            &mut changed,
            None,
            &mut shutdown,
            &mut job,
        )
        .await
        {
            Ended::Shutdown => return,
            Ended::TurnedOff => {}
        }
    }
}

/// Wait, with no timer, until a configuration change on `changed` finds `on()` true; at once when
/// it already is. `false` when shutdown fires first (or its sender is dropped), or the
/// configuration's sender is dropped, which the handle that keeps it never lets happen while a job
/// runs.
async fn wait_until_on(
    on: &impl Fn() -> bool,
    changed: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    while !on() {
        tokio::select! {
            res = changed.changed() => {
                if res.is_err() {
                    return false;
                }
            }
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    return false;
                }
            }
        }
    }
    true
}

/// What [`jellyfin_schedule`] logs each time it finds no Jellyfin client: at start-up, where it is
/// the one line that says Jellyfin is off, and after a change that clears it. It names the fields
/// and the two places that save them, setup's connections screen until setup is finished and the
/// Settings page after, since the environment is no longer read for them.
const JELLYFIN_OFF: &str = "Jellyfin off: no library notifications and no watch sync until a \
     Jellyfin address, Jellyfin API key and library folder in Jellyfin that can be used are saved \
     on setup's connections screen or the Settings page";

/// The Jellyfin job: `job` runs while `jellyfin` holds a client, and waits for a configuration
/// change while it holds none, with no timer. A client is used as soon as one is there: at
/// start-up, or at the first change that finds one (rule 20, and the configuration is set only once
/// the new clients are in place), `turned_on` is called and the first run comes at once, and the
/// runs then follow every `JELLYFIN_SYNC_INTERVAL_SECS`, read before each wait, as in
/// [`periodic`]. A change from one client to another starts nothing early. A change that finds
/// the holder empty ends the wait in progress, and no run follows until one finds a client again;
/// a run in progress ends on the client it started with, and no run follows it.
async fn jellyfin_schedule<F, Fut>(
    config: crate::config::ConfigHandle,
    jellyfin: crate::connections::JellyfinHolder,
    mut shutdown: watch::Receiver<bool>,
    mut turned_on: impl FnMut(),
    mut job: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut changed = config.changed();
    let on = || jellyfin.get().is_some();
    let interval = || Duration::from_secs(config.get().watchlist.jellyfin_sync_interval_secs);
    loop {
        if *shutdown.borrow() {
            return;
        }
        if !on() {
            info!("{JELLYFIN_OFF}");
            if !wait_until_on(&on, &mut changed, &mut shutdown).await {
                return;
            }
        }
        info!(
            "Jellyfin watch sync enabled: every {}s",
            interval().as_secs()
        );
        turned_on();
        match schedule(
            FirstRun::Now,
            &interval,
            &on,
            &mut changed,
            None,
            &mut shutdown,
            &mut job,
        )
        .await
        {
            Ended::Shutdown => return,
            Ended::TurnedOff => {}
        }
    }
}

/// The Jellyfin job as `run` spawns it: [`jellyfin_job`] on [`jellyfin_schedule`], over `app`'s
/// configuration and Jellyfin holder, with the time of the last full read kept between its runs.
/// That time is forgotten each time the schedule turns on, so a connection set while none was
/// gets a full read at once, whatever webhook events have arrived: it may name another server.
async fn jellyfin_task(app: AppState, shutdown: watch::Receiver<bool>) {
    // In memory only, so the first wake after a restart always reads.
    let last_full_read = Arc::new(AtomicU64::new(0));
    let forget = last_full_read.clone();
    let (config, holder) = (app.config.clone(), app.jellyfin_client.clone());
    jellyfin_schedule(
        config,
        holder,
        shutdown,
        move || forget.store(0, Ordering::SeqCst),
        move || {
            let app = app.clone();
            let last_full_read = last_full_read.clone();
            async move { jellyfin_job(&app, &last_full_read, crate::now_unix_secs()).await }
        },
    )
    .await;
}

/// How long the upgrade job waits before its first pass: what is left of the read-activity start-up
/// grace (`UPGRADE_IDLE_SECS` after process start, during which the library is never idle). A pass
/// inside the grace would defer every title — its swaps and prunes are idle-gated, and so is the
/// per-title loop — and the next pass only comes `UPGRADE_INTERVAL_SECS` later (fixed delay), so a
/// service restarted at least that often would never upgrade anything. Zero when there is no grace
/// left, so the first pass then runs immediately, as before the grace existed.
pub(crate) fn upgrade_first_run_delay(app: &AppState) -> Duration {
    app.read_activity
        .startup_grace_remaining(Duration::from_secs(app.config.get().upgrade.idle_secs))
}

/// One run of the reconcile job at `now`: the list rules ([`maintain_lists`]) first, so a title a
/// user has started or finished is on or off their list before `reconcile_wanted` decides what to
/// fetch and remove, then a naming pass over the listed titles is started on its own task, or the
/// one in progress takes the lists once more ([`TitleNamer::start`]), and the run ends without
/// waiting for it. When the list rules fail (an unreadable list or a failed write), the run ends
/// there and is logged at warn: an entry the rules could not write may be the one that would have
/// kept a title from removal. All three do nothing until first-start setup is finished, and the run
/// does nothing while no provider or no TMDB key is set (`Connections::ready_to_run`). Before all of
/// these, `refresher` reads the episode numberings that are due ([`Refresher::run`]); a Cinemeta or
/// a TMDB that gives no answer ends that read and not the run.
pub(crate) async fn reconcile_job(
    app: &AppState,
    refresher: &Refresher,
    namer: &TitleNamer,
    now: u64,
) {
    reconcile_run(app, refresher, namer, now).await;
    // The pick job takes up what this run left it, however the run ended (decision 19 of the
    // releases plan).
    app.pick_nudge.send_modify(|n| *n = n.wrapping_add(1));
}

/// One run of [`reconcile_job`], up to its nudge of the pick job.
async fn reconcile_run(app: &AppState, refresher: &Refresher, namer: &TitleNamer, now: u64) {
    if !app.connections.ready_to_run() {
        return;
    }
    // Before the run takes the gate: it lists and deletes nothing, and a switch to another account
    // is not to wait for Cinemeta.
    refresher.run(app, now).await;
    // The run's configuration: a change made while it runs applies from the next run.
    let config = app.config.get();
    // Held to the end of `reconcile_wanted`, so no switch to another account comes between its
    // listing and its fetches and removals.
    let run = app.run_gate.run().await;
    if let Err(e) = maintain_lists(&app.store, now).await {
        tracing::warn!("Watchlist maintenance failed ({e}); skipping this reconcile run");
        return;
    }
    // Under the gate, as it writes slots, and before the fetches, so they search by the numbers
    // the show's copies are placed by.
    refresher.place_again(app, now).await;
    reconcile_wanted(
        app.engine.as_ref(),
        &app.provider,
        &app.tmdb_client,
        &app.store,
        &app.read_activity,
        Duration::from_secs(config.upgrade.idle_secs),
        WatchlistRun {
            now,
            config: &config,
            gate: &app.run_gate,
            cinemeta: &app.cinemeta,
        },
    )
    .await;
    drop(run);
    namer.start(app, now);
}

/// The reconcile job's naming of listed titles: after each run whose list rules succeed it fetches
/// the record of every listed title whose record is missing or has no name
/// ([`titles::name_unnamed_titles`]), so a card names a title soon after it is listed. An earlier
/// build's setup wrote a title from a stored Trakt list a record with no name, and the scan loop's
/// daily pass may not come for a day. A record that has a name is left to that daily pass however
/// old it is.
///
/// A pass runs on its own task, so waiting on a slow or failing TMDB holds up neither the run that
/// started it nor the next one, and only one pass is in progress at a time. A run that finds one
/// still going starts none, but asks it to take the lists once more before it ends, so a title
/// listed meanwhile is named by that pass. The titles TMDB refused permanently, or answered without
/// a name, are remembered for as long as the process runs and left to the daily pass, so such a
/// title costs no request on every run. A pass stops when the scheduler's shutdown signal fires.
pub(crate) struct TitleNamer {
    state: Arc<std::sync::Mutex<NamerState>>,
    passed_over: Arc<std::sync::Mutex<HashSet<(MediaType, u64)>>>,
    shutdown: watch::Receiver<bool>,
    /// The task of the latest pass, for a test to wait on.
    last: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// What [`TitleNamer`] knows of its passes, under one lock, so a pass's decision to end and a
/// refused start cannot miss each other.
#[derive(Default)]
struct NamerState {
    /// Set while a pass runs.
    running: bool,
    /// The time of the latest start refused while a pass ran: the pass takes the lists once more,
    /// at that time, before it ends.
    again_at: Option<u64>,
}

fn lock_state(state: &std::sync::Mutex<NamerState>) -> std::sync::MutexGuard<'_, NamerState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clears [`NamerState`] when a pass is cut off, by the shutdown signal or a panic. A pass that
/// ends of itself disarms it, having cleared the state under the lock.
struct PassRunning {
    state: Arc<std::sync::Mutex<NamerState>>,
    armed: bool,
}

impl Drop for PassRunning {
    fn drop(&mut self) {
        if self.armed {
            *lock_state(&self.state) = NamerState::default();
        }
    }
}

impl TitleNamer {
    pub(crate) fn new(shutdown: watch::Receiver<bool>) -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(NamerState::default())),
            passed_over: Arc::new(std::sync::Mutex::new(HashSet::new())),
            shutdown,
            last: std::sync::Mutex::new(None),
        }
    }

    /// Start a naming pass at `now` on its own task, unless shutdown has fired. When a pass is
    /// still in progress, start none, and ask that one to take the lists once more, at `now`,
    /// before it ends. Returns at once.
    pub(crate) fn start(&self, app: &AppState, now: u64) {
        if *self.shutdown.borrow() {
            return;
        }
        {
            let mut state = lock_state(&self.state);
            if state.running {
                state.again_at = Some(now);
                tracing::debug!(
                    "reconcile: the last naming of listed titles is still running; it takes the lists once more before it ends"
                );
                return;
            }
            state.running = true;
        }
        let guard = PassRunning {
            state: self.state.clone(),
            armed: true,
        };
        let app = app.clone();
        let passed_over = self.passed_over.clone();
        let mut shutdown = self.shutdown.clone();
        let task = tokio::spawn(async move {
            let passes = async move {
                let mut guard = guard;
                let mut now = now;
                loop {
                    name_listed_titles(&app, &passed_over, now).await;
                    let mut state = lock_state(&guard.state);
                    match state.again_at.take() {
                        Some(at) => now = at,
                        None => {
                            state.running = false;
                            guard.armed = false;
                            return;
                        }
                    }
                }
            };
            // A dropped sender sends no shutdown: the pass then runs to its end.
            let stopped = async {
                while shutdown.changed().await.is_ok() {
                    if *shutdown.borrow() {
                        return;
                    }
                }
                std::future::pending::<()>().await
            };
            tokio::select! {
                () = passes => {}
                () = stopped => {}
            }
        });
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    /// Whether a pass is in progress.
    #[cfg(test)]
    fn is_running(&self) -> bool {
        lock_state(&self.state).running
    }

    /// Whether a refused start has asked the pass in progress to take the lists once more.
    #[cfg(test)]
    fn takes_the_lists_again(&self) -> bool {
        lock_state(&self.state).again_at.is_some()
    }

    /// Wait for the latest pass to end.
    #[cfg(test)]
    pub(crate) async fn finished(&self) {
        let task = self.last.lock().unwrap().take();
        if let Some(task) = task {
            task.await.unwrap();
        }
    }
}

/// One look of a naming pass over the lists: [`titles::name_unnamed_titles`] over the listed
/// titles that `passed_over` does not hold, adding to it the titles the look reports passed over.
/// Nothing is fetched until first-start setup is finished, or when the lists cannot be read.
async fn name_listed_titles(
    app: &AppState,
    passed_over: &std::sync::Mutex<HashSet<(MediaType, u64)>>,
    now: u64,
) {
    if app.store.setup_finished_at().await.is_none() {
        return;
    }
    let lists = match app.store.list_snapshot().await {
        Ok(lists) => lists,
        Err(e) => {
            tracing::debug!("reconcile: the lists could not be read ({e}); not naming titles");
            return;
        }
    };
    let listed: BTreeSet<(MediaType, u64)> = {
        let skip = passed_over.lock().unwrap_or_else(|e| e.into_inner());
        lists
            .entries
            .into_iter()
            .map(|e| (e.media_type, e.tmdb_id))
            .filter(|t| !skip.contains(t))
            .collect()
    };
    let listed: Vec<(MediaType, u64)> = listed.into_iter().collect();
    let naming = titles::name_unnamed_titles(&app.store, &app.tmdb_client, &listed, now).await;
    if naming.fetched > 0 {
        tracing::debug!(
            "reconcile: fetched the records of {} listed title(s)",
            naming.fetched
        );
    }
    passed_over
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .extend(naming.passed_over);
}

/// One run of the episode monitor: [`monitor_episodes`] under the configuration as the run starts,
/// with `assumed`, which outlives the runs. It does nothing while no provider or no TMDB key is set
/// (`Connections::ready_to_run`). `refresher` is the reconcile job's: it says which new shows still
/// wait for their episode numbers ([`Refresher::holds_back`]).
async fn episode_job(
    app: &AppState,
    assumed: &crate::tasks::AssumedCoverage,
    refresher: &Refresher,
) {
    if !app.connections.ready_to_run() {
        return;
    }
    let config = app.config.get();
    let _run = app.run_gate.run().await;
    monitor_episodes(
        app.engine.as_ref(),
        &app.provider,
        &app.tmdb_client,
        &app.store,
        assumed,
        refresher,
        WatchlistRun {
            now: crate::now_unix_secs(),
            config: &config,
            gate: &app.run_gate,
            cinemeta: &app.cinemeta,
        },
    )
    .await;
}

/// One wake of the Jellyfin job at `now`, on the Jellyfin client the holder has as it starts, and
/// none when it has none. It asks [`full_read_due`] first, with `last_full_read`
/// (the job's own memory of its last full read, 0 for none) and `AppState::jellyfin_events`, so the
/// full read drops to hourly while the Webhook plugin's events arrive. A wake that finds the
/// service moved to another Jellyfin server since the last one (`Connections::take_server_move`)
/// forgets its last full read before it asks, since that read was the old server's. A full read is
/// [`sync_and_maintain_lists`]: each user's reading, the writes made from it of the stored watch
/// state still to be written to the server (rules 39 to 43), then the list rules, all under one
/// hold of `AppState::jellyfin_gate` for reading, on the client the holder has once the job holds
/// the gate. It is remembered only when no user's read failed, none was left for a waiting move,
/// and nothing was written. A run that wrote forgets the last full read, whatever else happened in
/// it, so the next wake reads in full whatever events arrived, since each write comes back from
/// the Webhook plugin as an event.
pub(crate) async fn jellyfin_job(app: &AppState, last_full_read: &AtomicU64, now: u64) {
    if app.jellyfin_client.get().is_none() {
        return;
    }
    if app.connections.take_server_move() {
        // That read was the old server's.
        last_full_read.store(0, Ordering::SeqCst);
    }
    let since = |at: u64| (at != 0).then_some(at);
    let last_read = since(last_full_read.load(Ordering::SeqCst));
    let last_event = since(app.jellyfin_events.load(Ordering::SeqCst));
    if !full_read_due(last_read, last_event, now) {
        tracing::debug!("Jellyfin watch sync skipped: webhook events are arriving");
        return;
    }
    let outcome = {
        let held = app.jellyfin_gate.run().await;
        let Some(jellyfin) = app.jellyfin_client.get() else {
            return;
        };
        sync_and_maintain_lists(&app.store, &jellyfin, &held, now).await
    };
    if outcome.written > 0 {
        // The writes come back as events, which would back the next read off to hourly.
        last_full_read.store(0, Ordering::SeqCst);
    }
    if outcome.failed > 0 {
        tracing::warn!(
            "Jellyfin watch sync: {} users synced, {} failed",
            outcome.synced,
            outcome.failed
        );
    } else if outcome.skipped > 0 {
        info!(
            "Jellyfin watch sync: {} users synced, {} left for the move to another server",
            outcome.synced, outcome.skipped
        );
    } else if outcome.written > 0 {
        tracing::debug!(
            "Jellyfin watch sync: {} users synced, {} items written; the next wake reads in full",
            outcome.synced,
            outcome.written
        );
    } else {
        last_full_read.store(now, Ordering::SeqCst);
        tracing::debug!("Jellyfin watch sync: {} users synced", outcome.synced);
    }
}

/// Backoff before restarting a panicked scan loop — long enough to avoid a tight respawn storm on a
/// deterministic panic, short enough that the library refreshes again promptly.
const SCAN_RESTART_BACKOFF: Duration = Duration::from_secs(5);

/// Run the future produced by `make` on its own task; if it panics, log and re-run it after
/// `backoff` (respecting `shutdown`). A clean return (`Ok(())`) or a non-panic `JoinError`
/// (cancellation) ends supervision. Generic over the loop factory so it can be unit-tested without
/// the real scan loop.
async fn supervise<F, Fut>(mut shutdown: watch::Receiver<bool>, backoff: Duration, mut make: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        if *shutdown.borrow() {
            return;
        }
        match tokio::spawn(make()).await {
            Ok(()) => return,
            Err(e) if e.is_panic() => {
                if *shutdown.borrow() {
                    return;
                }
                tracing::error!(
                    "Supervised task panicked ({:?}); restarting in {}s",
                    e,
                    backoff.as_secs()
                );
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    // shutdown signalled or sender dropped — stop supervising either way.
                    _ = shutdown.changed() => return,
                }
            }
            Err(e) => {
                tracing::error!("Supervised task ended abnormally (not a panic): {:?}", e);
                return;
            }
        }
    }
}

/// Log that the upgrade engine is on, every `secs` with the first pass after `first`, and, while
/// first-start setup is not finished, that it waits for setup: until then every pass does nothing.
async fn announce_upgrade_engine(app: &AppState, secs: u64, first: Duration) {
    if app.store.setup_finished_at().await.is_some() {
        info!(
            "Upgrade engine enabled: re-scoring owned titles every {}s (first pass in {}s)",
            secs,
            first.as_secs()
        );
    } else {
        info!(
            "Upgrade engine enabled: re-scoring owned titles every {}s, but it waits until first-start setup is finished (until then each pass, the first in {}s, does nothing)",
            secs,
            first.as_secs()
        );
    }
}

/// The pick job (`picking::run_once`, decision 19 of the releases plan): every
/// `WATCHLIST_SYNC_INTERVAL_SECS`, and at once on `AppState::pick_nudge`, which a pick, `observe`
/// once a pick's copy passed, and the end of each reconcile run send. Until `shutdown` fires.
async fn pick_task(app: AppState, shutdown: watch::Receiver<bool>) {
    let config = app.config.clone();
    let changed = app.config.changed();
    let nudge = app.pick_nudge.subscribe();
    periodic_or_nudged(
        move || Duration::from_secs(config.get().watchlist.sync_interval_secs),
        changed,
        nudge,
        shutdown,
        move || {
            let app = app.clone();
            async move { crate::picking::run_once(&app).await }
        },
    )
    .await;
}

/// Spawn all background jobs over `app`, returning when all have stopped (after shutdown).
pub async fn run(app: AppState, shutdown: watch::Receiver<bool>) {
    let mut handles = Vec::new();

    // Scan task (run_scan_loop → scan_tick every SCAN_INTERVAL_SECS, own internal cadence; see
    // `tasks::scan_tick` for its steps).
    // Supervised so a panic in a single tick can't silently freeze the most important subsystem
    // (the VFS refresh, `observe` and the rest of `scan_tick`) for the process lifetime: it is
    // restarted after a short backoff, mirroring the per-tick `catch_unwind`
    // resilience the `periodic` jobs already have. (The scan loop maintains cross-tick state and its
    // own shutdown-aware awaits, so it isn't built on `periodic`; supervision gives the same guarantee
    // without restructuring the loop body.)
    let scan_app = app.clone();
    let scan_shutdown = shutdown.clone();
    handles.push(tokio::spawn(async move {
        supervise(scan_shutdown.clone(), SCAN_RESTART_BACKOFF, move || {
            run_scan_loop(scan_app.clone(), scan_shutdown.clone())
        })
        .await;
    }));

    // The reconcile job and the episode monitor run whatever is configured: what they fetch and
    // remove is decided by the watchlists in the store. Each job reads its interval from the
    // configuration before each wait, and wakes when it changes (`periodic`).
    let at_start = app.config.get();
    info!(
        "Watchlist jobs: reconcile every {}s, episode check every {}s",
        at_start.watchlist.sync_interval_secs, at_start.watchlist.episode_check_interval_secs
    );
    // Both jobs listen for the same nudge, each on its own receiver, so neither consumes the
    // other's wake-up.
    let reconcile_app = app.clone();
    let namer = Arc::new(TitleNamer::new(shutdown.clone()));
    // The episode monitor asks it which new shows it has not tried to read yet. Both jobs must
    // share this one: the reconcile job's passes note in it which shows they tried, so a monitor
    // with one of its own would hold a new show back until the process ends.
    let refresher = Arc::new(Refresher::default());
    let monitor_refresher = refresher.clone();
    let config = app.config.clone();
    handles.push(tokio::spawn(periodic_or_nudged(
        move || Duration::from_secs(config.get().watchlist.sync_interval_secs),
        app.config.changed(),
        app.reconcile_nudge.subscribe(),
        shutdown.clone(),
        move || {
            let app = reconcile_app.clone();
            let namer = namer.clone();
            let refresher = refresher.clone();
            async move { reconcile_job(&app, &refresher, &namer, crate::now_unix_secs()).await }
        },
    )));

    // Episode monitor. `assumed` outlives its ticks: the episodes a present pack of unknown
    // coverage was found to supply, so they aren't scraped again every tick.
    let monitor_app = app.clone();
    let assumed = std::sync::Arc::new(crate::tasks::AssumedCoverage::default());
    let config = app.config.clone();
    handles.push(tokio::spawn(periodic_or_nudged(
        move || Duration::from_secs(config.get().watchlist.episode_check_interval_secs),
        app.config.changed(),
        app.reconcile_nudge.subscribe(),
        shutdown.clone(),
        move || {
            let app = monitor_app.clone();
            let assumed = assumed.clone();
            let refresher = monitor_refresher.clone();
            async move { episode_job(&app, &assumed, &refresher).await }
        },
    )));

    handles.push(tokio::spawn(pick_task(app.clone(), shutdown.clone())));

    // The Jellyfin job runs whether Jellyfin is set or not, and reads only while it is.
    handles.push(tokio::spawn(jellyfin_task(app.clone(), shutdown.clone())));

    // The account move: asks the new account for the releases a move noted, a few each run, every
    // `RUN_EVERY` and at once after a switch, which nudges the scan. A run with nothing waiting
    // reads the store once and ends.
    let move_app = app.clone();
    handles.push(tokio::spawn(periodic_or_nudged(
        || crate::account_move::RUN_EVERY,
        app.config.changed(),
        app.scan_nudge.subscribe(),
        shutdown.clone(),
        move || {
            let app = move_app.clone();
            async move {
                crate::account_move::run_once(&app).await;
            }
        },
    )));

    // The upgrade job runs whether the engine is on or not, and passes only while it is on.
    let delay_app = app.clone();
    let announce_app = app.clone();
    let upgrade_app = app.clone();
    handles.push(tokio::spawn(upgrade_schedule(
        app.config.clone(),
        move || upgrade_first_run_delay(&delay_app),
        move |first| {
            let app = announce_app.clone();
            async move {
                let secs = app.config.get().upgrade.interval_secs;
                announce_upgrade_engine(&app, secs, first).await;
            }
        },
        shutdown.clone(),
        move || {
            let app = upgrade_app.clone();
            async move {
                run_upgrade_once(&app).await;
            }
        },
    )));

    for h in handles {
        if let Err(e) = h.await {
            tracing::error!("Background task ended abnormally: {:?}", e);
        }
    }
}

/// Helper used exclusively by tests — builds a minimal `AppState` without touching the process
/// environment.
#[cfg(test)]
fn make_test_app() -> crate::app_state::AppState {
    use crate::app_state::AppState;
    use crate::config::Config;
    use crate::provider::{DebridProvider, MockProvider, ProviderKind};
    use crate::repair::RepairManager;
    use crate::store::Store;
    use crate::tmdb_client::TmdbClient;
    use crate::vfs::DebridVfs;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    let store = Store::in_memory();
    let config = Config::from_parts(
        None,
        Some("tb".to_string()),
        Some("k".to_string()),
        None,
        None,
        None,
    )
    .unwrap();
    // Every client is aimed at a refused loopback port (the discard port 9), so a future test that
    // runs a job through this AppState fails fast and offline instead of reaching TMDB/Torrentio.
    const OFFLINE: &str = "http://127.0.0.1:9";
    let tmdb =
        || Arc::new(TmdbClient::with_base_url("k".to_string(), OFFLINE.to_string()).unwrap());
    let connections = Arc::new(crate::connections::Connections::with_clients(
        &config,
        Some(Arc::new(MockProvider::default())),
        tmdb(),
        Some(Arc::new(crate::scraper::TorrentioScraper::new(
            Some(OFFLINE.to_string()),
            ProviderKind::TorBox,
            "tok",
            reqwest::Client::new(),
        ))),
        None,
    ));
    let config = crate::config::ConfigHandle::new(config);
    let provider: Arc<dyn DebridProvider> = connections.provider.clone();
    let scraper: Arc<dyn crate::scraper::Scraper> = connections.scraper.clone();
    let validator: Arc<dyn crate::acquire::TitleValidator> =
        Arc::new(crate::acquire::TmdbTitleValidator {
            tmdb: connections.tmdb.clone(),
        });
    let prober: Arc<dyn crate::acquire::Prober> = Arc::new(crate::acquire::HttpProber {
        http: reqwest::Client::new(),
    });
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
        cinemeta: Arc::new(crate::cinemeta::CinemetaClient::with_base_urls(
            OFFLINE, OFFLINE,
        )),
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
        pick_nudge: tokio::sync::watch::channel(0).0,
        scan_nudge: tokio::sync::watch::channel(0).0,
        run_gate: Arc::new(crate::account_move::RunGate::default()),
        jellyfin_gate: Arc::new(crate::account_move::RunGate::default()),
        redundant_removal: Arc::new(tokio::sync::Mutex::new(())),
        jellyfin_events: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        first_scan: Arc::new(crate::app_state::FirstScan::default()),
        env_moved: Arc::from([]),
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    /// The upgrade job's first pass waits out the read-activity start-up grace: during it the
    /// library is never idle, so a pass at start-up would defer every title and — on the daily
    /// fixed-delay cadence — the next pass would only come one `UPGRADE_INTERVAL_SECS` later (a
    /// service restarted at least daily would never upgrade anything). With no grace (or once it is
    /// over) the first pass runs immediately, as before.
    #[test]
    fn upgrade_first_run_waits_out_the_startup_grace() {
        let mut app = make_test_app();
        assert_eq!(
            upgrade_first_run_delay(&app),
            Duration::ZERO,
            "no start-up grace → the first pass runs immediately"
        );
        app.read_activity = std::sync::Arc::new(crate::read_activity::ReadActivity::new());
        let idle = Duration::from_secs(app.config.get().upgrade.idle_secs);
        let delay = upgrade_first_run_delay(&app);
        assert!(
            delay <= idle && delay > idle - Duration::from_secs(5),
            "the first pass waits the rest of the grace (~{idle:?}), got {delay:?}"
        );
        assert!(delay < Duration::from_secs(app.config.get().upgrade.interval_secs));
    }

    /// `upgrade_gate_follows_config`: default `Config` has the upgrade job enabled (daily);
    /// swapping in an `UpgradeConfig` with `interval_secs = 0` disables it.
    #[test]
    fn upgrade_gate_follows_config() {
        let app = make_test_app();
        // default config has upgrade enabled (daily)
        assert!(app.config.get().upgrade.enabled());
        // a config with interval 0 disables it
        let mut cfg = (*app.config.get()).clone();
        cfg.upgrade = crate::config::UpgradeConfig::from_parts(Some("0".into()), None, None);
        app.config.set(cfg);
        assert!(!app.config.get().upgrade.enabled());
    }

    /// Source-level guard: confirms the temporary `--acquire` CLI trigger has been removed.
    /// This test will fail if anyone accidentally reintroduces the flag.
    #[test]
    fn acquire_cli_is_removed() {
        let main_src = include_str!("main.rs");
        assert!(
            !main_src.contains("--acquire"),
            "The --acquire CLI trigger must not appear in main.rs; \
             remove the temporary SP1 block if this assertion fails"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    /// The upgrade engine's start-up line says the engine waits for first-start setup while setup
    /// is not finished, and does not once it is.
    #[tokio::test]
    async fn the_upgrade_engine_start_line_says_it_waits_for_setup() {
        let app = make_test_app();
        let first = Duration::from_secs(30);
        let ((), before) = crate::test_log::capture_async(
            tracing::Level::INFO,
            announce_upgrade_engine(&app, 86_400, first),
        )
        .await;
        assert!(before.contains("Upgrade engine enabled"), "{before}");
        assert!(
            before.contains("waits until first-start setup is finished"),
            "{before}"
        );
        crate::tasks::test_support::finish_setup(&app.store).await;
        let ((), after) = crate::test_log::capture_async(
            tracing::Level::INFO,
            announce_upgrade_engine(&app, 86_400, first),
        )
        .await;
        assert!(after.contains("Upgrade engine enabled"), "{after}");
        assert!(!after.contains("first-start setup"), "{after}");
    }

    /// An interval of `secs` that never changes.
    fn every(secs: u64) -> impl Fn() -> Duration + Send {
        move || Duration::from_secs(secs)
    }

    /// A configuration-change receiver that never wakes (its sender is gone).
    fn no_changes() -> watch::Receiver<u64> {
        watch::channel(0).1
    }

    /// A value set during a run is the interval of the wait that follows it: `periodic` reads its
    /// interval before each wait, not once when it starts. The first run sets 600 s and the second
    /// 30 s, and no configuration change is signalled.
    #[tokio::test(start_paused = true)]
    async fn periodic_reads_its_interval_before_each_wait() {
        let secs = Arc::new(AtomicU64::new(60));
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let interval = {
            let secs = secs.clone();
            move || Duration::from_secs(secs.load(Ordering::SeqCst))
        };
        let (s, r) = (secs.clone(), runs.clone());
        let handle = tokio::spawn(periodic(interval, no_changes(), rx, move || {
            let (s, r) = (s.clone(), r.clone());
            async move {
                match r.fetch_add(1, Ordering::SeqCst) {
                    0 => s.store(600, Ordering::SeqCst),
                    1 => s.store(30, Ordering::SeqCst),
                    _ => {}
                }
            }
        }));
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the first run is at once");
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "the wait after the first run is the 600 s it set, not the 60 s there was at the start"
        );
        tokio::time::advance(Duration::from_secs(540)).await;
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_secs(30)).await;
        settle().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            3,
            "the wait after the second run is the 30 s it set"
        );
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// A job waiting for its next run wakes when the configuration changes. When its interval now
    /// reads differently it waits the new one out from that moment, and does not run early; a
    /// change that leaves its interval as it was leaves the wait as it was. Both `periodic` and
    /// `periodic_or_nudged` wait this way.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_job_wakes_when_the_configuration_changes_and_waits_the_new_interval() {
        let config = make_test_app().config;
        let change = |f: &dyn Fn(&mut crate::config::Config)| {
            let mut c = (*config.get()).clone();
            f(&mut c);
            config.set(c);
        };
        for nudged in [false, true] {
            change(&|c| c.watchlist.sync_interval_secs = 3600);
            let runs = Arc::new(AtomicUsize::new(0));
            let (tx, rx) = watch::channel(false);
            let (_nudge_tx, nudge_rx) = watch::channel(0u64);
            let interval = {
                let config = config.clone();
                move || Duration::from_secs(config.get().watchlist.sync_interval_secs)
            };
            let handle = if nudged {
                tokio::spawn(periodic_or_nudged(
                    interval,
                    config.changed(),
                    nudge_rx,
                    rx,
                    counting_job(&runs),
                ))
            } else {
                tokio::spawn(periodic(
                    interval,
                    config.changed(),
                    rx,
                    counting_job(&runs),
                ))
            };
            settle().await;
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{nudged}: the first run");

            tokio::time::advance(Duration::from_secs(600)).await;
            settle().await;
            change(&|c| c.watchlist.sync_interval_secs = 900);
            settle().await;
            assert_eq!(
                runs.load(Ordering::SeqCst),
                1,
                "{nudged}: a change does not run the job early"
            );
            tokio::time::advance(Duration::from_secs(899)).await;
            settle().await;
            assert_eq!(
                runs.load(Ordering::SeqCst),
                1,
                "{nudged}: the new interval counts from the change, not from the last run"
            );
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            assert_eq!(runs.load(Ordering::SeqCst), 2, "{nudged}");

            tokio::time::advance(Duration::from_secs(600)).await;
            settle().await;
            change(&|c| c.watchlist.removal_delay_secs = 1);
            settle().await;
            tokio::time::advance(Duration::from_secs(300)).await;
            settle().await;
            assert_eq!(
                runs.load(Ordering::SeqCst),
                3,
                "{nudged}: a change that leaves the interval as it was leaves the wait as it was"
            );
            tx.send(true).unwrap();
            handle.await.unwrap();
        }
    }

    /// The upgrade job is spawned whether or not the engine is on. While it is off no pass runs,
    /// however long it waits. A save never starts a pass: once a change turns the engine on, the
    /// first pass comes one interval after that change (no start-up grace is left), then one per
    /// interval; turning it off stops the passes, and turning it on again waits an interval again,
    /// all with no restart.
    #[tokio::test(start_paused = true)]
    async fn the_upgrade_job_starts_when_the_engine_is_turned_on_and_stops_when_it_is_turned_off() {
        let app = make_test_app();
        let upgrade_interval = |secs: &str| {
            let mut c = (*app.config.get()).clone();
            c.upgrade = crate::config::UpgradeConfig::from_parts(Some(secs.into()), None, None);
            app.config.set(c);
        };
        upgrade_interval("0");
        let passes = Arc::new(AtomicUsize::new(0));
        let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(upgrade_schedule(
            app.config.clone(),
            || Duration::ZERO,
            {
                let announced = announced.clone();
                move |first: Duration| {
                    announced.lock().unwrap().push(first);
                    std::future::ready(())
                }
            },
            rx,
            counting_job(&passes),
        ));
        settle().await;
        tokio::time::advance(Duration::from_secs(3 * 86_400)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 0, "no pass while it is off");
        assert!(announced.lock().unwrap().is_empty());

        upgrade_interval("3600");
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            0,
            "turned on: no pass at once"
        );
        assert_eq!(*announced.lock().unwrap(), vec![Duration::from_secs(3600)]);
        tokio::time::advance(Duration::from_secs(3599)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 0, "not before an interval");
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            1,
            "the first pass, an interval after the change"
        );
        tokio::time::advance(Duration::from_secs(3600)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 2, "then one per interval");

        upgrade_interval("off");
        tokio::time::advance(Duration::from_secs(10 * 3600)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 2, "turned off: no pass");

        upgrade_interval("3600");
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            2,
            "turned on again: no pass at once"
        );
        tokio::time::advance(Duration::from_secs(3600)).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            3,
            "turned on again: a pass an interval after the change"
        );
        assert_eq!(announced.lock().unwrap().len(), 2);
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("shutdown ends the job")
            .unwrap();
    }

    /// At process start with the engine on, the first pass waits what is left of the start-up
    /// grace (`first_delay`) and no longer, and the passes then follow every interval.
    #[tokio::test(start_paused = true)]
    async fn the_first_pass_at_start_up_waits_the_rest_of_the_grace_and_no_longer() {
        let app = make_test_app();
        let mut c = (*app.config.get()).clone();
        c.upgrade = crate::config::UpgradeConfig::from_parts(Some("3600".into()), None, None);
        app.config.set(c);
        let passes = Arc::new(AtomicUsize::new(0));
        let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(upgrade_schedule(
            app.config.clone(),
            || Duration::from_secs(300),
            {
                let announced = announced.clone();
                move |first: Duration| {
                    announced.lock().unwrap().push(first);
                    std::future::ready(())
                }
            },
            rx,
            counting_job(&passes),
        ));
        settle().await;
        assert_eq!(*announced.lock().unwrap(), vec![Duration::from_secs(300)]);
        tokio::time::advance(Duration::from_secs(299)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 0, "inside the grace");
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            1,
            "the first pass, as the grace ends"
        );
        tokio::time::advance(Duration::from_secs(3600)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 2, "then one per interval");
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// A save during the start-up wait does not start the first pass. The idle window is 300 s,
    /// so the first pass waits the rest of the start-up grace; a save 100 s in lowers the window
    /// below the process's age, so the grace now reads as over, and the first pass still comes when
    /// the grace the job started with ends, not at the save.
    #[tokio::test(start_paused = true)]
    async fn a_save_during_the_start_up_wait_does_not_start_the_first_pass() {
        let mut app = make_test_app();
        app.read_activity = Arc::new(crate::read_activity::ReadActivity::new());
        let mut c = (*app.config.get()).clone();
        c.upgrade =
            crate::config::UpgradeConfig::from_parts(Some("3600".into()), None, Some("300".into()));
        app.config.set(c);
        let passes = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let delay_app = app.clone();
        let handle = tokio::spawn(upgrade_schedule(
            app.config.clone(),
            move || upgrade_first_run_delay(&delay_app),
            |_first: Duration| std::future::ready(()),
            rx,
            counting_job(&passes),
        ));
        settle().await;
        tokio::time::advance(Duration::from_secs(100)).await;
        let mut c = (*app.config.get()).clone();
        c.upgrade.idle_secs = 0;
        app.config.set(c);
        assert_eq!(
            upgrade_first_run_delay(&app),
            Duration::ZERO,
            "the grace reads as over"
        );
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 0, "no pass at the save");
        tokio::time::advance(Duration::from_secs(199)).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            0,
            "inside the grace it started with"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            1,
            "the first pass, when that grace ends"
        );
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// After a change turns the engine on, the first pass comes an interval after that change or
    /// when the start-up grace ends, whichever is later, and saves that leave the interval alone do
    /// not move it. The grace has 3,000 s left when the job starts and the interval is 600 s; the
    /// engine is turned on at 100 s, so the first pass is due at 3,000 s. One unrelated save lands at
    /// 500 s, while the grace has longer left than the interval, and one at 2,600 s, when it has
    /// less.
    #[tokio::test(start_paused = true)]
    async fn saves_that_leave_the_interval_alone_do_not_move_the_first_pass_after_a_turn_on() {
        let app = make_test_app();
        let change = |f: &dyn Fn(&mut crate::config::Config)| {
            let mut c = (*app.config.get()).clone();
            f(&mut c);
            app.config.set(c);
        };
        change(&|c| {
            c.upgrade = crate::config::UpgradeConfig::from_parts(Some("0".into()), None, None)
        });
        let started = tokio::time::Instant::now();
        // What is left of a 3,000 s start-up grace, on the paused clock.
        let first_delay = move || Duration::from_secs(3000).saturating_sub(started.elapsed());
        let passes = Arc::new(AtomicUsize::new(0));
        let announced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(upgrade_schedule(
            app.config.clone(),
            first_delay,
            {
                let announced = announced.clone();
                move |first: Duration| {
                    announced.lock().unwrap().push(first);
                    std::future::ready(())
                }
            },
            rx,
            counting_job(&passes),
        ));
        settle().await;
        tokio::time::advance(Duration::from_secs(100)).await;
        change(&|c| {
            c.upgrade = crate::config::UpgradeConfig::from_parts(Some("600".into()), None, None)
        });
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            0,
            "turned on: no pass at once"
        );
        assert_eq!(*announced.lock().unwrap(), vec![Duration::from_secs(2900)]);

        for (to, delay) in [(500, 1), (2600, 2)] {
            let now = started.elapsed().as_secs();
            tokio::time::advance(Duration::from_secs(to - now)).await;
            change(&|c| c.watchlist.removal_delay_secs = delay);
            settle().await;
            assert_eq!(
                passes.load(Ordering::SeqCst),
                0,
                "an unrelated save at {to} s"
            );
        }
        tokio::time::advance(Duration::from_secs(399)).await;
        settle().await;
        assert_eq!(passes.load(Ordering::SeqCst), 0, "at 2,999 s");
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            1,
            "the first pass at 3,000 s, as the grace ends"
        );
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// A change that turns the engine off while a pass runs is followed by no further pass, not
    /// even one that would do nothing: the schedule looks at the engine as the pass ends, before it
    /// waits. Repeated, since the wait would otherwise race a ready change against a zero interval.
    #[tokio::test(start_paused = true)]
    async fn a_turn_off_during_a_pass_is_followed_by_no_further_pass() {
        for round in 0..32 {
            let app = make_test_app();
            let mut c = (*app.config.get()).clone();
            c.upgrade = crate::config::UpgradeConfig::from_parts(Some("3600".into()), None, None);
            app.config.set(c);
            let passes = Arc::new(AtomicUsize::new(0));
            let (tx, rx) = watch::channel(false);
            let job = {
                let (passes, config) = (passes.clone(), app.config.clone());
                move || {
                    let (passes, config) = (passes.clone(), config.clone());
                    async move {
                        passes.fetch_add(1, Ordering::SeqCst);
                        let mut off = (*config.get()).clone();
                        off.upgrade =
                            crate::config::UpgradeConfig::from_parts(Some("0".into()), None, None);
                        config.set(off);
                    }
                }
            };
            let handle = tokio::spawn(upgrade_schedule(
                app.config.clone(),
                || Duration::ZERO,
                |_first: Duration| std::future::ready(()),
                rx,
                job,
            ));
            settle().await;
            tokio::time::advance(Duration::from_secs(10 * 3600)).await;
            settle().await;
            assert_eq!(passes.load(Ordering::SeqCst), 1, "round {round}");
            tx.send(true).unwrap();
            handle.await.unwrap();
        }
    }

    /// After a change turns the engine on, a save that changes the interval makes the first pass
    /// come one new interval after that save, and still not before the end of the start-up grace,
    /// which the job fixed as it started. The grace has 3,000 s left when the job starts, and the
    /// engine is turned on at 100 s with a 600 s interval, so the first pass is due at 3,000 s. A
    /// save at 500 s sets 1,200 s, which would end at 1,700 s, inside the grace: the pass comes at
    /// 3,000 s. A save at 2,600 s sets 900 s, which ends at 3,500 s, after the grace: the pass
    /// comes then, and not at 3,000 s.
    #[tokio::test(start_paused = true)]
    async fn a_change_of_the_interval_after_a_turn_on_counts_from_the_change_and_not_before_the_grace_end(
    ) {
        for (save_at, new_secs, due) in [(500u64, "1200", 3000u64), (2600, "900", 3500)] {
            let app = make_test_app();
            let set_interval = |secs: &str| {
                let mut c = (*app.config.get()).clone();
                c.upgrade = crate::config::UpgradeConfig::from_parts(Some(secs.into()), None, None);
                app.config.set(c);
            };
            set_interval("0");
            let started = tokio::time::Instant::now();
            // What is left of a 3,000 s start-up grace, on the paused clock.
            let first_delay = move || Duration::from_secs(3000).saturating_sub(started.elapsed());
            let passes = Arc::new(AtomicUsize::new(0));
            let (tx, rx) = watch::channel(false);
            let handle = tokio::spawn(upgrade_schedule(
                app.config.clone(),
                first_delay,
                |_first: Duration| std::future::ready(()),
                rx,
                counting_job(&passes),
            ));
            settle().await;
            tokio::time::advance(Duration::from_secs(100)).await;
            set_interval("600");
            settle().await;
            tokio::time::advance(Duration::from_secs(save_at - 100)).await;
            set_interval(new_secs);
            settle().await;
            assert_eq!(
                passes.load(Ordering::SeqCst),
                0,
                "the save at {save_at} s starts no pass"
            );
            tokio::time::advance(Duration::from_secs(due - 1 - save_at)).await;
            settle().await;
            assert_eq!(passes.load(Ordering::SeqCst), 0, "at {} s", due - 1);
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            assert_eq!(
                passes.load(Ordering::SeqCst),
                1,
                "the first pass at {due} s"
            );
            tx.send(true).unwrap();
            handle.await.unwrap();
        }
    }

    /// The Jellyfin job is spawned whether or not Jellyfin is set. While the holder is empty no run
    /// comes, however long it waits. A client set while the service runs is used at once: the
    /// change that finds it (the configuration is set once the client is in place, as a save of
    /// the settings record does, `AppState::put_built`) starts a run, then one follows per
    /// interval. Clearing the
    /// client stops the runs, and setting it again runs at once again, all with no restart.
    #[tokio::test(start_paused = true)]
    async fn the_jellyfin_job_runs_once_jellyfin_is_set_and_stops_when_it_is_cleared() {
        let app = make_test_app();
        let mut c = (*app.config.get()).clone();
        c.watchlist.jellyfin_sync_interval_secs = 3600;
        app.config.set(c);
        let saved = || app.config.set((*app.config.get()).clone());
        let client = || {
            Arc::new(
                crate::jellyfin_client::JellyfinClient::new(
                    "http://127.0.0.1:9".into(),
                    "test-key".into(),
                    "/media".into(),
                )
                .unwrap(),
            )
        };
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(jellyfin_schedule(
            app.config.clone(),
            app.jellyfin_client.clone(),
            rx,
            || {},
            counting_job(&runs),
        ));
        settle().await;
        tokio::time::advance(Duration::from_secs(3 * 86_400)).await;
        saved();
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 0, "no run while none is set");

        app.jellyfin_client.set(Some(client()));
        saved();
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "set: a run at once");
        saved();
        settle().await;
        tokio::time::advance(Duration::from_secs(3599)).await;
        settle().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "a save that leaves it set starts no run"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2, "then one per interval");

        app.jellyfin_client.set(None);
        saved();
        tokio::time::advance(Duration::from_secs(10 * 3600)).await;
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2, "cleared: no run");

        app.jellyfin_client.set(Some(client()));
        saved();
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 3, "set again: a run at once");
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("shutdown ends the job")
            .unwrap();
    }

    /// Decision 4 of Task 11, and finding 4 of its review: a start with no Jellyfin connection,
    /// from `AppState::build` to the Jellyfin job's first wait, logs one line about Jellyfin. It
    /// says that the library notifications and the watch sync are both off and where a connection
    /// is set, setup's connections screen before setup is finished and the Settings page after,
    /// and names no environment variable.
    #[tokio::test]
    async fn with_no_jellyfin_client_one_line_says_what_is_off_and_where_it_is_set() {
        let (_tx, rx) = watch::channel(false);
        let (_, logs) = crate::test_log::capture_async(tracing::Level::INFO, async {
            let app = AppState::build(
                crate::store::Store::in_memory(),
                &crate::settings::Settings::default(),
                crate::config::EnvOnly::from_parts(None, None, None, None, None),
            )
            .expect("the service starts with an empty record");
            assert!(app.jellyfin_client.get().is_none());
            let schedule = jellyfin_schedule(
                app.config.clone(),
                app.jellyfin_client.clone(),
                rx,
                || {},
                || async {},
            );
            let _ = tokio::time::timeout(Duration::from_millis(200), schedule).await;
        })
        .await;
        let off: Vec<&str> = logs.lines().filter(|l| l.contains("Jellyfin")).collect();
        assert_eq!(off.len(), 1, "{logs}");
        for words in [
            "no library notifications",
            "no watch sync",
            "setup's connections screen",
            "Settings page",
        ] {
            assert!(off[0].contains(words), "{words}: {}", off[0]);
        }
        assert!(!logs.contains("JELLYFIN_"), "{logs}");
    }

    /// Decision 19 of the releases plan: the pick job runs at once on a `pick_nudge`, though its
    /// interval is an hour, and each reconcile run ends by sending one.
    #[tokio::test]
    async fn a_pick_nudge_runs_the_pick_job_at_once_and_each_reconcile_run_sends_one() {
        let store = crate::store::Store::in_memory();
        let app = crate::tasks::test_support::test_app(
            store.clone(),
            Arc::new(crate::provider::MockProvider::default()),
            None,
            false,
        )
        .await;
        let mut config = (*app.config.get()).clone();
        config.watchlist.sync_interval_secs = 3600;
        app.config.set(config);

        let mut woken = app.pick_nudge.subscribe();
        woken.borrow_and_update();
        let (_tx, namer) = namer();
        reconcile_job(&app, &Refresher::default(), &namer, crate::now_unix_secs()).await;
        namer.finished().await;
        assert!(
            woken.has_changed().unwrap(),
            "the reconcile run nudged the pick job"
        );

        // A failed pick past its seven days, which a run of the job drops.
        let stale = || crate::picking::PickRequest {
            scope: crate::picking::PickScope {
                title: crate::torrents::TitleRef {
                    kind: crate::scraper::MediaKind::Movie,
                    tmdb_id: 7,
                },
                episode: None,
            },
            hash: "hstale".into(),
            holds: crate::release::Holds::Film,
            passed_over: vec![],
            by: "u1".into(),
            by_name: "Admin".into(),
            at: 1,
            state: crate::picking::PickState::Failed {
                reason: "BadAudio".into(),
                at: 1,
            },
            fetch_retakes: 0,
            check_put_off_at: None,
            over_the_cap: false,
        };
        let gone = || async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !store.try_pick_requests().await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .is_ok()
        };
        store.put_pick_request(stale()).await.unwrap();
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(pick_task(app.clone(), stopped));
        assert!(gone().await, "the first run is at once");
        store.put_pick_request(stale()).await.unwrap();
        app.pick_nudge.send_modify(|n| *n = n.wrapping_add(1));
        assert!(gone().await, "a nudge runs it again within the hour");
        stop.send(true).unwrap();
        task.await.unwrap();
    }

    /// Decision 19 of the releases plan: a reconcile run that ends early, here for want of a
    /// provider, still nudges the pick job at its end.
    #[tokio::test]
    async fn a_reconcile_run_that_ends_early_still_nudges_the_pick_job() {
        let store = crate::store::Store::in_memory();
        let app = crate::tasks::test_support::test_app(
            store,
            Arc::new(crate::provider::MockProvider::default()),
            None,
            false,
        )
        .await;
        app.connections.provider.set(None);
        let mut woken = app.pick_nudge.subscribe();
        woken.borrow_and_update();
        let (_tx, namer) = namer();

        reconcile_job(&app, &Refresher::default(), &namer, crate::now_unix_secs()).await;

        assert!(
            woken.has_changed().unwrap(),
            "the run nudged the pick job though it ended early"
        );
    }

    /// Rule 23: while no provider is set, a run of the reconcile job, of the episode monitor and
    /// of the upgrade pass asks the provider, the release search and TMDB nothing, even with setup
    /// finished and a listed film the library lacks. Once one is set, each lists the account.
    #[tokio::test]
    async fn the_watchlist_jobs_and_the_upgrade_pass_do_nothing_while_no_provider_is_set() {
        let store = crate::store::Store::in_memory();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn crate::provider::DebridProvider> =
            Arc::new(crate::provider::MockProvider {
                get_torrents_calls: calls.clone(),
                ..Default::default()
            });
        let app = crate::tasks::test_support::test_app(store.clone(), provider, None, false).await;
        crate::tasks::test_support::list(
            &store,
            "u1",
            MediaType::Movie,
            603,
            crate::watchlist::EntryOrigin::Ui,
            crate::now_unix_secs(),
        )
        .await;
        let client = app.connections.provider.get().unwrap();
        app.connections.provider.set(None);
        let (_tx, namer) = namer();
        let assumed = crate::tasks::AssumedCoverage::default();

        reconcile_job(&app, &Refresher::default(), &namer, crate::now_unix_secs()).await;
        namer.finished().await;
        episode_job(&app, &assumed, &Refresher::default()).await;
        run_upgrade_once(&app).await;
        assert_eq!(app.connections.ready_checks(), 3);
        assert_eq!(app.connections.provider.refused_calls(), 0);
        assert_eq!(app.connections.scraper.refused_calls(), 0);
        assert_eq!(app.tmdb_client.refused_requests(), 0);

        app.connections.provider.set(Some(client));
        reconcile_job(&app, &Refresher::default(), &namer, crate::now_unix_secs()).await;
        let after_reconcile = calls.load(Ordering::SeqCst);
        assert!(after_reconcile > 0, "the reconcile job lists the account");
        episode_job(&app, &assumed, &Refresher::default()).await;
        let after_episodes = calls.load(Ordering::SeqCst);
        assert!(
            after_episodes > after_reconcile,
            "so does the episode monitor"
        );
        run_upgrade_once(&app).await;
        assert!(
            calls.load(Ordering::SeqCst) > after_episodes,
            "so does the upgrade pass"
        );
    }

    /// `periodic` runs the job immediately, then once per interval, until shutdown.
    /// Paused-clock: each manual `advance(interval)` fires exactly one timer → one tick, so the
    /// counter reaches `1 (immediate) + 3 (ticks) = 4`. Asserted as a tolerant `4..=5` range to
    /// absorb any paused-clock scheduling slack.
    #[tokio::test(start_paused = true)]
    async fn periodic_runs_immediately_then_on_cadence() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);

        let c = counter.clone();
        let handle = tokio::spawn(periodic(every(60), no_changes(), rx, move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        }));

        // Let the immediate run happen.
        tokio::task::yield_now().await;

        // Advance through three intervals, one at a time, yielding after each so the task is
        // polled and re-arms its next sleep before the following advance.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::task::yield_now().await;
        }

        // Signal shutdown and advance past one more interval so the task observes it and exits.
        tx.send(true).unwrap();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;

        let _ = handle.await;

        let n = counter.load(Ordering::SeqCst);
        assert!(
            (4..=5).contains(&n),
            "expected ~4 runs (initial + 3 ticks), got {}",
            n
        );
    }

    /// A panicking tick must NOT kill the schedule: `periodic` runs each tick under
    /// `catch_unwind` (unlike a plain `job().await`, which would unwind `periodic` and silently
    /// disable the subsystem for the process lifetime). The job PANICS on its first invocation,
    /// then increments `after_panic` on every later tick — so `after_panic` advancing past the
    /// panicking first tick is direct proof the schedule continued.
    #[tokio::test(start_paused = true)]
    async fn periodic_continues_after_a_panicking_tick() {
        let calls = Arc::new(AtomicUsize::new(0));
        let after_panic = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);

        let calls_c = calls.clone();
        let after_c = after_panic.clone();
        let handle = tokio::spawn(periodic(every(60), no_changes(), rx, move || {
            let calls_c = calls_c.clone();
            let after_c = after_c.clone();
            async move {
                let n = calls_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    panic!("simulated panic on the first tick");
                }
                after_c.fetch_add(1, Ordering::SeqCst);
            }
        }));

        // Immediate run → panics (caught by `catch_unwind`); the schedule must survive it.
        tokio::task::yield_now().await;

        // Advance through three intervals, one at a time, yielding so the task re-arms each sleep.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(60)).await;
            tokio::task::yield_now().await;
        }

        // Signal shutdown and advance once more so the task observes it and exits.
        tx.send(true).unwrap();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        let _ = handle.await;

        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "the job must be invoked again after the panicking first tick (got {})",
            calls.load(Ordering::SeqCst)
        );
        assert!(
            after_panic.load(Ordering::SeqCst) >= 1,
            "ticks after the panic must run — the counter must advance past the panic (got {})",
            after_panic.load(Ordering::SeqCst)
        );
    }

    /// `periodic` returns promptly when shutdown is signalled, without waiting the full interval.
    /// The job runs exactly once (the immediate run) before shutdown is observed.
    #[tokio::test]
    async fn periodic_stops_on_shutdown() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);

        let c = counter.clone();
        let handle = tokio::spawn(periodic(every(3600), no_changes(), rx, move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
            }
        }));

        // Let the immediate run happen and the task park on the long sleep.
        tokio::task::yield_now().await;

        // Signal shutdown; the task must return without waiting out the (long) interval.
        tx.send(true).unwrap();

        // The test completing (the handle resolving) is the core assertion.
        handle.await.unwrap();

        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "job runs exactly once (the immediate run) before shutdown"
        );
    }

    /// `supervise` restarts a panicking loop until it returns cleanly (the panic-resilience the
    /// scan task relies on). The factory panics on its first two runs, then returns `Ok(())`.
    #[tokio::test(start_paused = true)]
    async fn supervise_restarts_after_panic_until_clean_return() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (_tx, rx) = watch::channel(false);
        let r = runs.clone();
        supervise(rx, Duration::from_millis(1), move || {
            let r = r.clone();
            async move {
                let n = r.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    panic!("simulated scan-tick panic");
                }
                // third run returns cleanly → supervisor stops
            }
        })
        .await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            3,
            "loop should run 3 times: two panics then a clean return"
        );
    }

    /// `supervise` never starts the loop when shutdown is already signalled.
    #[tokio::test(start_paused = true)]
    async fn supervise_does_not_start_after_shutdown() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let r = runs.clone();
        tx.send(true).unwrap();
        supervise(rx, Duration::from_secs(3600), move || {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                panic!("always panics");
            }
        })
        .await;
        // With shutdown already set, the loop guard returns before running at all.
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// A shutdown that arrives while `supervise` waits out the restart backoff after a panic ends
    /// supervision at once: no restart, and no waiting out the (long) backoff.
    #[tokio::test(start_paused = true)]
    async fn supervise_stops_when_shutdown_arrives_during_backoff() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let r = runs.clone();
        let handle = tokio::spawn(supervise(rx, Duration::from_secs(3600), move || {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                panic!("always panics");
            }
        }));
        settle().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        settle().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "one panicked run, then parked in the backoff"
        );
        tx.send(true).unwrap();
        // The paused clock auto-advances to the earliest timer, so a supervisor still sleeping out
        // its 3600s backoff would let this 1s timeout fire first.
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("shutdown during the backoff must end supervision without waiting it out")
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no restart after shutdown");
    }

    /// A loop that panics after shutdown was signalled mid-run is not restarted.
    #[tokio::test(start_paused = true)]
    async fn supervise_does_not_restart_a_loop_that_panics_after_shutdown() {
        let runs = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (tx, rx) = watch::channel(false);
        let (r, rel) = (runs.clone(), release.clone());
        let handle = tokio::spawn(supervise(rx, Duration::from_secs(3600), move || {
            let (r, rel) = (r.clone(), rel.clone());
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                rel.notified().await;
                panic!("panics on its way out");
            }
        }));
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the loop is running");
        tx.send(true).unwrap();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("a panic after shutdown must end supervision")
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no restart after shutdown");
    }

    /// Yield a few times so a task woken by a paused-clock `advance` gets polled to its next await.
    async fn settle() {
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
    }

    /// `periodic_after` runs nothing during `first_delay`, runs the job right when it ends (not one
    /// `interval` later), then continues on the fixed-delay cadence.
    #[tokio::test(start_paused = true)]
    async fn periodic_after_runs_when_the_first_delay_ends_then_on_cadence() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let c = counter.clone();
        let handle = tokio::spawn(periodic_after(
            Duration::from_secs(300),
            every(86_400),
            no_changes(),
            rx,
            move || {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));
        settle().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "nothing during the delay"
        );
        tokio::time::advance(Duration::from_secs(299)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 0, "still inside the delay");
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "the first run comes as the delay ends"
        );
        tokio::time::advance(Duration::from_secs(86_399)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 2, "then once per interval");
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// A shutdown during `periodic_after`'s first delay returns promptly without running the job.
    #[tokio::test(start_paused = true)]
    async fn periodic_after_stops_on_shutdown_during_the_first_delay() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let c = counter.clone();
        let handle = tokio::spawn(periodic_after(
            Duration::from_secs(3600),
            every(60),
            no_changes(),
            rx,
            move || {
                let c = c.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));
        settle().await;
        tx.send(true).unwrap();
        handle.await.unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    /// A job counting its runs, for the `periodic_or_nudged` tests.
    fn counting_job(
        counter: &Arc<AtomicUsize>,
    ) -> impl FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let c = counter.clone();
        move || {
            let c = c.clone();
            Box::pin(async move {
                c.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    fn nudge(tx: &watch::Sender<u64>) {
        tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Without a nudge, `periodic_or_nudged` is `periodic`: a run at once, then one per interval.
    #[tokio::test(start_paused = true)]
    async fn periodic_or_nudged_runs_on_the_interval() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (nudge_tx, nudge_rx) = watch::channel(0u64);
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(periodic_or_nudged(
            every(60),
            no_changes(),
            nudge_rx,
            rx,
            counting_job(&counter),
        ));
        settle().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "the first run is at once"
        );
        tokio::time::advance(Duration::from_secs(59)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 2, "then once per interval");
        tx.send(true).unwrap();
        handle.await.unwrap();
        drop(nudge_tx);
    }

    /// A nudge runs the job at once, long before the interval is up.
    #[tokio::test(start_paused = true)]
    async fn periodic_or_nudged_runs_at_once_on_a_nudge() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (nudge_tx, nudge_rx) = watch::channel(0u64);
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(periodic_or_nudged(
            every(3600),
            no_changes(),
            nudge_rx,
            rx,
            counting_job(&counter),
        ));
        settle().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        nudge(&nudge_tx);
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 2, "the nudge ran the job");
        tokio::time::advance(Duration::from_secs(3599)).await;
        settle().await;
        assert_eq!(
            counter.load(Ordering::SeqCst),
            2,
            "the interval counts again from the nudged run"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// Nudges sent while the job is running are not lost: the next run starts as soon as this one
    /// ends, and however many came, they make exactly one more run.
    #[tokio::test(start_paused = true)]
    async fn a_nudge_during_a_run_makes_exactly_one_more_run() {
        let runs = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (nudge_tx, nudge_rx) = watch::channel(0u64);
        let (tx, rx) = watch::channel(false);
        let (r, rel) = (runs.clone(), release.clone());
        let handle = tokio::spawn(periodic_or_nudged(
            every(3600),
            no_changes(),
            nudge_rx,
            rx,
            move || {
                let (r, rel) = (r.clone(), rel.clone());
                async move {
                    if r.fetch_add(1, Ordering::SeqCst) == 0 {
                        rel.notified().await; // the first run waits to be let go
                    }
                }
            },
        ));
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the first run is under way");
        nudge(&nudge_tx);
        nudge(&nudge_tx);
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "a run is never overlapped");
        release.notify_one();
        settle().await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            2,
            "the nudges made one run as soon as the first ended"
        );
        tokio::time::advance(Duration::from_secs(3599)).await;
        settle().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2, "and no other");
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    /// The nudge channel closing leaves the interval (no hot loop), shutdown stops the schedule
    /// while it waits, and a panicking run doesn't end it.
    #[tokio::test(start_paused = true)]
    async fn periodic_or_nudged_survives_a_closed_nudge_and_a_panic_and_stops_on_shutdown() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (nudge_tx, nudge_rx) = watch::channel(0u64);
        let (tx, rx) = watch::channel(false);
        let c = calls.clone();
        let handle = tokio::spawn(periodic_or_nudged(
            every(60),
            no_changes(),
            nudge_rx,
            rx,
            move || {
                let c = c.clone();
                async move {
                    if c.fetch_add(1, Ordering::SeqCst) == 0 {
                        panic!("simulated panic on the first run");
                    }
                }
            },
        ));
        settle().await;
        drop(nudge_tx);
        settle().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a closed nudge channel runs nothing"
        );
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the schedule outlived the panic"
        );
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("shutdown while waiting ends the schedule at once")
            .unwrap();
    }

    /// An app whose store has setup finished and holds movie 10, owned as `h1` (listed as `t1` and
    /// identified), on no list and leaving since 0, so a reconcile run at 10 000 000 removes it.
    /// User u1 is tracked since 1, and has started the movie when `started`. Returns the app, its
    /// store and the torrent ids the provider deletes.
    async fn leaving_movie_app(
        started: bool,
    ) -> (
        crate::app_state::AppState,
        crate::store::Store,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use crate::provider::MockProvider;
        use crate::rd_client::{Torrent, TorrentFile, TorrentInfo};
        use crate::scraper::MediaKind;
        use crate::store::{AcquireRequest, OwnedStatus};
        use crate::torrents::{Origin, TitleCopy};
        use crate::vfs::{MediaMetadata, MediaType};
        use crate::watch_state::{ItemWatch, WatchUpdate};
        let mut app = make_test_app();
        let store = app.store.clone();
        crate::tasks::test_support::finish_setup(&store).await;
        let meta = MediaMetadata {
            title: "Film".into(),
            year: None,
            media_type: MediaType::Movie,
            external_id: Some("tmdb:10".into()),
        };
        let request = AcquireRequest {
            imdb_id: "tt0000010".into(),
            tmdb_id: 10,
            kind: MediaKind::Movie,
            season: None,
            episode: None,
            original_language: None,
            spoken_languages: None,
            metadata: meta.clone(),
        };
        let copy = TitleCopy {
            request,
            origin: Origin::AddedDirectly,
            added_at: 1,
            status: OwnedStatus::Verified,
            provides: vec![],
            quality: None,
        };
        // Its files are read: the list rule leaves a torrent in the account whose files are unread.
        let read = crate::torrents::TorrentRecord {
            files: crate::torrents::Files::Read(vec![crate::torrents::fixtures::film_file(
                "Film.mkv",
                800_000_000,
                10,
            )]),
            ..crate::torrents::TorrentRecord::single_title(&copy)
        };
        store.put_torrent("h1".into(), read).await.unwrap();
        store
            .set_leaving_if_unlisted(vec![(MediaType::Movie, 10)], 0)
            .await
            .unwrap();
        let info = TorrentInfo {
            id: "t1".into(),
            hash: "h1".into(),
            files: vec![TorrentFile {
                id: 0,
                path: "Film.mkv".into(),
                bytes: 800_000_000,
                selected: 1,
            }],
            ..Default::default()
        };
        store
            .put_matches(vec![("t1".into(), info, meta)])
            .await
            .unwrap();
        // A record with a name, so the naming pass asks the offline TMDB nothing; a named record of
        // any age serves.
        store
            .put_title(
                MediaType::Movie,
                10,
                crate::titles::TitleRecord {
                    title: "Film".into(),
                    fetched_at: 10_000_000,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .put_user(crate::users::UserRecord {
                id: "u1".into(),
                name: "u1".into(),
                role: crate::users::Role::User,
                password_hash: None,
                jellyfin_user_id: Some("jf1".into()),
                jellyfin_username: None,
                created_at: 1,
                tracking_since: Some(1),
                credentials_version: 0,
            })
            .await
            .unwrap();
        if started {
            let update = WatchUpdate {
                media_type: MediaType::Movie,
                tmdb_id: 10,
                item: ItemWatch {
                    season: 0,
                    episode: 0,
                    played: false,
                    position_secs: 600,
                    last_played_at: Some(100),
                },
            };
            store.merge_watch("u1".into(), vec![update]).await.unwrap();
        }
        let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
        app.provider = Arc::new(MockProvider {
            torrents: vec![Torrent {
                id: "t1".into(),
                hash: "h1".into(),
                status: "downloaded".into(),
                ..Default::default()
            }],
            deleted: deleted.clone(),
            ..Default::default()
        });
        (app, store, deleted)
    }

    /// The reconcile job applies the list rules before it reconciles. A leaving movie whose
    /// removal delay has passed stays when a user has started watching it, because the run puts it
    /// on their list first. With nobody watching it, the same run removes it.
    #[tokio::test]
    async fn the_reconcile_job_applies_the_list_rules_before_it_removes() {
        use crate::watchlist::EntryOrigin;
        for started in [true, false] {
            let (app, store, deleted) = leaving_movie_app(started).await;

            run_and_name(&app, 10_000_000).await;

            let entries: Vec<_> = store
                .all_list_entries()
                .await
                .into_iter()
                .map(|e| (e.user_id, e.tmdb_id, e.origin))
                .collect();
            if started {
                assert!(deleted.lock().unwrap().is_empty());
                assert!(store.get_owned("h1".into()).await.is_some());
                assert_eq!(
                    entries,
                    vec![("u1".to_string(), 10, EntryOrigin::StartedWatching)]
                );
            } else {
                assert_eq!(*deleted.lock().unwrap(), vec!["t1".to_string()]);
                assert!(entries.is_empty());
            }
        }
    }

    /// When the list rules fail (here a list row that does not decode), the reconcile job ends the
    /// run: the leaving movie past its delay is not removed. The started movie whose entry the
    /// failed run did not write would otherwise have been removed too.
    #[tokio::test]
    async fn the_reconcile_job_ends_when_the_list_rules_fail() {
        for started in [false, true] {
            let (app, store, deleted) = leaving_movie_app(started).await;
            store.put_undecodable_list_row(crate::store::ListTable::Entries);

            run_and_name(&app, 10_000_000).await;

            assert!(deleted.lock().unwrap().is_empty(), "{started}");
            assert!(store.get_owned("h1".into()).await.is_some(), "{started}");
        }
    }

    // ── the episode numberings ────────────────────────────────────────────

    /// `app` with show 9 on a list, under the IMDb id `tt0000009`, and a Cinemeta that answers for it
    /// with `reply`.
    async fn with_a_listed_show(
        app: &mut AppState,
        reply: crate::test_loopback::routes::Reply,
    ) -> crate::test_loopback::routes::Server {
        use crate::vfs::MediaType;
        let target = "/meta/series/tt0000009.json";
        let cinemeta = crate::test_loopback::routes::spawn(vec![(target, reply)]).await;
        let base = &cinemeta.base_url;
        app.cinemeta = Arc::new(crate::cinemeta::CinemetaClient::with_base_urls(base, base));
        let ui = crate::watchlist::EntryOrigin::Ui;
        crate::tasks::test_support::list(&app.store, "u1", MediaType::Show, 9, ui, 1).await;
        let record = crate::titles::TitleRecord {
            title: "Nine".into(),
            imdb_id: Some("tt0000009".into()),
            ..Default::default()
        };
        app.store
            .put_title(MediaType::Show, 9, record)
            .await
            .unwrap();
        cinemeta
    }

    /// The numberings are read before the run takes the run gate, so a switch to another debrid
    /// account never waits for Cinemeta: here a switch holds the gate, and the read is made.
    #[tokio::test]
    async fn a_reconcile_run_refreshes_the_numberings_first() {
        use crate::test_loopback::routes::{spawn, Reply};
        let (mut app, store, deleted) = leaving_movie_app(false).await;
        let video = |s, e, id| serde_json::json!({"season": s, "episode": e, "moviedb_id": id});
        let record = serde_json::json!({"meta": {"videos": [video(1, 1, 101), video(2, 1, 102)]}});
        let _cinemeta = with_a_listed_show(&mut app, Reply::json(&record.to_string())).await;
        let tmdb = spawn(vec![
            (
                "/tv/9?api_key=k",
                Reply::json(r#"{"seasons": [{"season_number": 1, "episode_count": 2}]}"#),
            ),
            (
                "/tv/9/season/1?api_key=k",
                Reply::json(
                    r#"{"episodes": [{"id": 101, "episode_number": 1}, {"id": 102, "episode_number": 2}]}"#,
                ),
            ),
        ])
        .await;
        app.tmdb_client = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.base_url.clone())
                .unwrap(),
        );

        let switch = app.run_gate.switch(Duration::from_secs(5)).await.unwrap();
        let running = app.clone();
        let run = tokio::spawn(async move { run_and_name(&running, 10_000_000).await });
        let refreshed = async {
            loop {
                let rows = store.numbering_rows().await.unwrap();
                if rows
                    .iter()
                    .any(|(show, row)| *show == 9 && row.read.is_some())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), refreshed)
            .await
            .expect("the numbering was read while the gate was held");
        assert!(!run.is_finished(), "the rest of the run waits for the gate");
        assert!(
            store.numberings().of(9).is_none(),
            "it comes into force under the gate"
        );
        assert!(deleted.lock().unwrap().is_empty());
        drop(switch);
        run.await.unwrap();
        assert!(store.numberings().of(9).is_some(), "the run placed show 9");
        assert_eq!(*deleted.lock().unwrap(), vec!["t1".to_string()]);
    }

    #[tokio::test]
    async fn a_cinemeta_outage_does_not_stop_the_reconcile_run() {
        let (mut app, _store, deleted) = leaving_movie_app(false).await;
        let down = crate::test_loopback::routes::Reply::status(403);
        let cinemeta = with_a_listed_show(&mut app, down).await;
        run_and_name(&app, 10_000_000).await;
        assert_eq!(cinemeta.requests().len(), 1);
        assert_eq!(*deleted.lock().unwrap(), vec!["t1".to_string()]);
    }

    /// An app as start-up builds it, whose searches find nothing and are recorded, with the show 9
    /// ([`with_a_listed_show`]) and the film 10 listed and neither held. TMDB has the show, and a
    /// show 8, as one season of two aired episodes, and Cinemeta answers `reply` for show 9.
    async fn app_with_a_new_show(
        reply: crate::test_loopback::routes::Reply,
    ) -> (
        AppState,
        Arc<crate::scraper::MockScraper>,
        [crate::test_loopback::routes::Server; 2],
    ) {
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::vfs::MediaType;
        let mut settings = crate::settings::Settings::default();
        settings.debrid.provider = Some("torbox".into());
        settings.debrid.token = Some("t".into());
        settings.tmdb.api_key = Some("k".into());
        let env = crate::config::EnvOnly::from_parts(None, None, None, None, None);
        let store = crate::store::Store::in_memory();
        crate::tasks::test_support::finish_setup(&store).await;
        let mut app = AppState::build(store, &settings, env).unwrap();
        let scraper = Arc::new(crate::scraper::MockScraper::default());
        app.connections.scraper.set(Some(scraper.clone()));
        let provider = Arc::new(crate::provider::MockProvider::default());
        app.connections.provider.set(Some(provider));
        let show =
            Reply::json(r#"{"name":"A show","seasons":[{"season_number":1,"episode_count":2}]}"#);
        let season = Reply::json(
            r#"{"episodes":[{"id":101,"episode_number":1,"air_date":"2020-01-01"},{"id":102,"episode_number":2,"air_date":"2020-01-08"}]}"#,
        );
        let film = Reply::json(r#"{"title":"Ten","release_date":"2001-02-03"}"#);
        let tmdb = spawn(vec![
            ("/tv/8?api_key=k", show.clone()),
            ("/tv/8/season/1?api_key=k", season.clone()),
            ("/tv/9?api_key=k", show),
            ("/tv/9/season/1?api_key=k", season),
            ("/movie/10?api_key=k", film),
        ])
        .await;
        app.tmdb_client = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.base_url.clone())
                .unwrap(),
        );
        let cinemeta = with_a_listed_show(&mut app, reply).await;
        let ui = crate::watchlist::EntryOrigin::Ui;
        crate::tasks::test_support::list(&app.store, "u1", MediaType::Movie, 10, ui, 1).await;
        let film = crate::titles::TitleRecord {
            title: "Ten".into(),
            imdb_id: Some("tt0000010".into()),
            ..Default::default()
        };
        app.store
            .put_title(MediaType::Movie, 10, film)
            .await
            .unwrap();
        (app, scraper, [tmdb, cinemeta])
    }

    /// One reconcile run and its naming pass, with `refresher`, and whether it woke the watchlist
    /// jobs.
    async fn reconcile_with(app: &AppState, refresher: &Refresher) -> bool {
        let woken = app.reconcile_nudge.subscribe();
        let (_tx, namer) = namer();
        reconcile_job(app, refresher, &namer, crate::now_unix_secs()).await;
        namer.finished().await;
        woken.has_changed().unwrap()
    }

    /// Neither watchlist job searches for a new show before its numbers were read: the reconcile
    /// run fetches films alone, and the episode monitor holds the show back. The read wakes the
    /// monitor, which then asks by the search's numbers. Here the search has TMDB's S01E02 as its
    /// S02E01.
    #[tokio::test]
    async fn a_new_show_is_searched_for_once_its_numbers_are_read() {
        use crate::test_loopback::routes::Reply;
        let video = |s, e, id| serde_json::json!({"season": s, "episode": e, "moviedb_id": id});
        let record = serde_json::json!({"meta": {"videos": [video(1, 1, 101), video(2, 1, 102)]}});
        let (app, scraper, _servers) = app_with_a_new_show(Reply::json(&record.to_string())).await;
        let refresher = Refresher::default();
        let assumed = crate::tasks::AssumedCoverage::default();

        episode_job(&app, &assumed, &refresher).await;
        assert!(scraper.finds().is_empty(), "{:?}", scraper.finds());
        assert!(
            reconcile_with(&app, &refresher).await,
            "the jobs were woken"
        );
        assert_eq!(scraper.finds(), [("tt0000010".into(), None, None)]);
        assert!(!reconcile_with(&app, &refresher).await, "once");

        episode_job(&app, &assumed, &refresher).await;
        let of_the_show = |s, e| ("tt0000009".to_string(), Some(s), Some(e));
        assert_eq!(scraper.finds()[1..], [of_the_show(1, 1), of_the_show(2, 1)]);
    }

    /// Ruling 20: a show whose IMDB id neither its record nor TMDB gives, and Cinemeta's catalogue
    /// names, is stored by the episode monitor's fetch, which then leaves it and wakes the jobs.
    /// The reconcile run reads its numbers under the id, and the monitor asks by the search's
    /// numbers: here the search has TMDB's S01E02 as its S02E01.
    #[tokio::test]
    async fn a_show_whose_id_is_found_is_searched_for_by_the_searchs_number_after_its_first_read() {
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::vfs::MediaType;
        let video = |s, e, id| serde_json::json!({"season": s, "episode": e, "moviedb_id": id});
        let videos = serde_json::json!([video(1, 1, 101), video(2, 1, 102)]);
        let (mut app, scraper, _servers) = app_with_a_new_show(Reply::status(404)).await;
        let (cinemeta, cinemeta_server) = crate::tasks::test_support::cinemeta_naming(
            crate::scraper::MediaKind::Series,
            "Nine",
            "tt0000009",
            9,
            videos,
        )
        .await;
        app.cinemeta = Arc::new(cinemeta);
        let nine = crate::titles::TitleRecord {
            title: "Nine".into(),
            ..Default::default()
        };
        app.store.put_title(MediaType::Show, 9, nine).await.unwrap();
        let show =
            Reply::json(r#"{"name":"Nine","seasons":[{"season_number":1,"episode_count":2}]}"#);
        let season = Reply::json(
            r#"{"episodes":[{"id":101,"episode_number":1,"air_date":"2020-01-01"},{"id":102,"episode_number":2,"air_date":"2020-01-08"}]}"#,
        );
        let tmdb = spawn(vec![
            ("/tv/9?api_key=k", show),
            ("/tv/9/season/1?api_key=k", season),
            (
                "/tv/9/external_ids?api_key=k",
                Reply::json(r#"{"imdb_id":null}"#),
            ),
            (
                "/movie/10?api_key=k",
                Reply::json(r#"{"title":"Ten","release_date":"2001-02-03"}"#),
            ),
        ])
        .await;
        app.tmdb_client = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.base_url.clone())
                .unwrap(),
        );
        let refresher = Refresher::default();
        let assumed = crate::tasks::AssumedCoverage::default();
        let woken = app.reconcile_nudge.subscribe();

        episode_job(&app, &assumed, &refresher).await;
        assert!(scraper.finds().is_empty(), "{:?}", scraper.finds());
        assert!(woken.has_changed().unwrap(), "the jobs were woken");
        let record = app.store.get_title(MediaType::Show, 9).await.unwrap();
        assert_eq!(record.imdb_id.as_deref(), Some("tt0000009"));

        assert!(
            reconcile_with(&app, &refresher).await,
            "the read woke the jobs"
        );
        assert_eq!(scraper.finds(), [("tt0000010".into(), None, None)]);
        assert!(app.store.numberings().of(9).is_some(), "read and in force");

        episode_job(&app, &assumed, &refresher).await;
        let of_the_show = |s, e| ("tt0000009".to_string(), Some(s), Some(e));
        assert_eq!(scraper.finds()[1..], [of_the_show(1, 1), of_the_show(2, 1)]);
        assert_eq!(
            cinemeta_server.hits("/catalog/series/top/search=Nine.json"),
            1
        );
    }

    /// A show's new numbers are not searched by until they are in force, so the episode monitor
    /// leaves a show whose read is not yet in force, even when it runs between the read and the
    /// placing. The read wakes no job; the placing that brings the numbers into force wakes the
    /// watchlist jobs, and the monitor then asks by the search's numbers.
    #[tokio::test]
    async fn a_show_read_is_not_searched_for_until_its_numbers_are_in_force() {
        use crate::test_loopback::routes::Reply;
        let video = |s, e, id| serde_json::json!({"season": s, "episode": e, "moviedb_id": id});
        let record = serde_json::json!({"meta": {"videos": [video(1, 1, 101), video(2, 1, 102)]}});
        let (app, scraper, _servers) = app_with_a_new_show(Reply::json(&record.to_string())).await;
        let refresher = Refresher::default();
        let assumed = crate::tasks::AssumedCoverage::default();
        let now = crate::now_unix_secs();

        episode_job(&app, &assumed, &refresher).await;
        assert!(scraper.finds().is_empty(), "{:?}", scraper.finds());
        let woken = app.reconcile_nudge.subscribe();
        assert_eq!(refresher.run(&app, now).await, 1);
        assert!(app.store.numberings().of(9).is_none());
        assert!(!woken.has_changed().unwrap(), "the read wakes no job");

        episode_job(&app, &assumed, &refresher).await;
        assert!(scraper.finds().is_empty(), "{:?}", scraper.finds());

        assert_eq!(refresher.place_again(&app, now).await, 1);
        assert!(woken.has_changed().unwrap(), "the placing wakes the jobs");
        episode_job(&app, &assumed, &refresher).await;
        let of_the_show = |s, e| ("tt0000009".to_string(), Some(s), Some(e));
        assert_eq!(scraper.finds(), [of_the_show(1, 1), of_the_show(2, 1)]);
    }

    /// While Cinemeta is down a show is held back for one try, and one listed while the next pass
    /// is put off for none. Both are fetched by TMDB's numbers.
    #[tokio::test]
    async fn a_cinemeta_outage_holds_a_new_show_back_for_one_try() {
        use crate::vfs::MediaType;
        let down = crate::test_loopback::routes::Reply::status(403);
        let (app, scraper, [_tmdb, cinemeta]) = app_with_a_new_show(down).await;
        let refresher = Refresher::default();
        let assumed = crate::tasks::AssumedCoverage::default();

        episode_job(&app, &assumed, &refresher).await;
        assert!(scraper.finds().is_empty(), "{:?}", scraper.finds());
        assert!(
            reconcile_with(&app, &refresher).await,
            "the jobs were woken"
        );
        episode_job(&app, &assumed, &refresher).await;
        let of = |id: &str, s, e| (id.to_string(), Some(s), Some(e));
        assert_eq!(
            scraper.finds()[1..],
            [of("tt0000009", 1, 1), of("tt0000009", 1, 2)]
        );

        let ui = crate::watchlist::EntryOrigin::Ui;
        crate::tasks::test_support::list(&app.store, "u1", MediaType::Show, 8, ui, 2).await;
        let title = crate::titles::TitleRecord {
            title: "Eight".into(),
            imdb_id: Some("tt0000008".into()),
            ..Default::default()
        };
        app.store
            .put_title(MediaType::Show, 8, title)
            .await
            .unwrap();
        reconcile_with(&app, &refresher).await;
        assert_eq!(cinemeta.requests().len(), 1, "the pass was put off");
        episode_job(&app, &assumed, &refresher).await;
        assert_eq!(
            scraper.finds()[3..],
            [of("tt0000008", 1, 1), of("tt0000008", 1, 2)]
        );
    }

    // ── listed titles get their records ───────────────────────────────────

    /// The TMDB request for movie `id`'s record (`TmdbClient::title_card`).
    fn card_target(id: u64) -> String {
        format!("/movie/{id}?api_key=k&append_to_response=external_ids%2Cvideos")
    }

    /// The TMDB request a fetch of movie `id` makes (`TmdbClient::details`).
    fn details_target(id: u64) -> String {
        format!("/movie/{id}?api_key=k")
    }

    /// An app over `tmdb`, whose first-start setup was confirmed with the admin alone, and whose
    /// admin lists movie 77, which the library does not hold, with a record holding its IMDB id
    /// (`tt0000077`) and no name, as an earlier build's setup left a title from a stored Trakt
    /// list. Returns the app and the admin.
    async fn app_listing_an_unnamed_title(tmdb: &str) -> (AppState, crate::users::UserRecord) {
        use crate::setup::test_support::{admin, draft, ADMIN};
        use crate::vfs::MediaType;
        let store = crate::store::Store::in_memory();
        let provider: Arc<dyn crate::provider::DebridProvider> =
            Arc::new(crate::provider::MockProvider::default());
        let mut app =
            crate::tasks::test_support::app_before_setup(store.clone(), provider, None, false)
                .await;
        app.tmdb_client = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.to_string()).unwrap(),
        );
        let now = crate::now_unix_secs();
        let confirmed =
            crate::setup::confirm(&store, &draft(vec![admin()]), &Default::default(), now)
                .await
                .unwrap();
        assert!(confirmed);
        let entry = crate::watchlist::new_entry(
            ADMIN,
            MediaType::Movie,
            77,
            crate::watchlist::EntryOrigin::Setup,
            now,
            false,
        );
        store
            .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], now)
            .await
            .unwrap();
        let unnamed = crate::titles::TitleRecord {
            imdb_id: Some("tt0000077".into()),
            fetched_at: 0,
            ..Default::default()
        };
        store
            .put_title(MediaType::Movie, 77, unnamed)
            .await
            .unwrap();
        let admin = store.get_user(ADMIN.into()).await.unwrap();
        (app, admin)
    }

    /// The library page as `user` sees it.
    async fn library_page(app: &AppState, user: &crate::users::UserRecord) -> String {
        use crate::ui::test_support::{body_text, get, session, signed};
        let ui = crate::ui::UiService::new(app.clone());
        let token = session(&app.store, user).await;
        body_text(ui.handle(signed(get("/ui/library"), &token)).await).await
    }

    const SEVENTY_SEVEN: &str = r#"{"title":"Seventy-Seven","release_date":"2001-02-03","original_language":"en","spoken_languages":[]}"#;

    /// A namer whose shutdown sender the test keeps, so its passes are not stopped.
    fn namer() -> (watch::Sender<bool>, TitleNamer) {
        let (tx, rx) = watch::channel(false);
        (tx, TitleNamer::new(rx))
    }

    /// One reconcile run at `now`, then its naming pass to its end.
    async fn run_and_name(app: &AppState, now: u64) {
        let (_tx, namer) = namer();
        reconcile_job(app, &Refresher::default(), &namer, now).await;
        namer.finished().await;
    }

    /// A listed title the library does not hold, whose record has no name, gets its record at the
    /// next run of the reconcile job, and its card on the library page shows its name instead of
    /// "Title not known yet".
    #[tokio::test]
    async fn a_listed_title_whose_record_has_no_name_gets_it_at_the_next_reconcile_run() {
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::vfs::MediaType;
        let tmdb = spawn(vec![
            (card_target(77).as_str(), Reply::json(SEVENTY_SEVEN)),
            (details_target(77).as_str(), Reply::json(SEVENTY_SEVEN)),
        ])
        .await;
        let (app, admin) = app_listing_an_unnamed_title(&tmdb.base_url).await;
        let before = library_page(&app, &admin).await;
        assert!(before.contains("Title not known yet"), "{before}");

        run_and_name(&app, crate::now_unix_secs()).await;

        let rec = app.store.get_title(MediaType::Movie, 77).await.unwrap();
        assert_eq!(
            (rec.title.as_str(), rec.imdb_id.as_deref()),
            ("Seventy-Seven", Some("tt0000077"))
        );
        let after = library_page(&app, &admin).await;
        assert!(after.contains("Seventy-Seven"), "{after}");
        assert!(!after.contains("Title not known yet"), "{after}");
    }

    /// A run asks TMDB for a listed title's record only when the record has no name, and nothing at
    /// all before first-start setup is finished. Show 9 is listed; a reconcile run fetches no show,
    /// so the naming pass is the only thing that could ask.
    #[tokio::test]
    async fn a_run_with_every_listed_titles_record_fresh_asks_tmdb_nothing() {
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::titles::TitleRecord;
        use crate::vfs::MediaType;
        let card_9 = "/tv/9?api_key=k&append_to_response=external_ids%2Cvideos";
        let tmdb = spawn(vec![(card_9, Reply::json(r#"{"name":"Nine"}"#))]).await;
        let store = crate::store::Store::in_memory();
        let provider: Arc<dyn crate::provider::DebridProvider> =
            Arc::new(crate::provider::MockProvider::default());
        let mut app =
            crate::tasks::test_support::app_before_setup(store.clone(), provider, None, false)
                .await;
        app.tmdb_client = Arc::new(
            crate::tmdb_client::TmdbClient::with_base_url("k".into(), tmdb.base_url.clone())
                .unwrap(),
        );
        let now = crate::now_unix_secs();
        let record = |title: &str, fetched_at: u64| TitleRecord {
            title: title.into(),
            fetched_at,
            ..Default::default()
        };
        let entry = crate::watchlist::new_entry(
            "u1",
            MediaType::Show,
            9,
            crate::watchlist::EntryOrigin::Setup,
            10,
            false,
        );
        store
            .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], 10)
            .await
            .unwrap();

        // Before setup is finished, even a record with no name is left alone.
        store
            .put_title(MediaType::Show, 9, record("", 0))
            .await
            .unwrap();
        run_and_name(&app, now).await;
        assert!(tmdb.requests().is_empty(), "{:?}", tmdb.requests());

        // A fresh record with a name costs no request.
        crate::tasks::test_support::finish_setup(&store).await;
        store
            .put_title(MediaType::Show, 9, record("Nine", now - 60))
            .await
            .unwrap();
        run_and_name(&app, now).await;
        assert!(tmdb.requests().is_empty(), "{:?}", tmdb.requests());

        // One with no name is fetched, once.
        store
            .put_title(MediaType::Show, 9, record("", now - 60))
            .await
            .unwrap();
        run_and_name(&app, now).await;
        assert_eq!(tmdb.hits("/tv/9"), 1, "{:?}", tmdb.requests());
        assert_eq!(
            store
                .get_title(MediaType::Show, 9)
                .await
                .unwrap()
                .fetched_at,
            now
        );
    }

    /// Put movie `id` on the admin's list, with a fresh named record holding `tt00000<id>`, so a
    /// run starts a fetch for it and has no record to name.
    async fn list_named_movie(store: &crate::store::Store, id: u64) {
        use crate::vfs::MediaType;
        let entry = crate::watchlist::new_entry(
            crate::setup::test_support::ADMIN,
            MediaType::Movie,
            id,
            crate::watchlist::EntryOrigin::Ui,
            10,
            false,
        );
        store
            .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], 10)
            .await
            .unwrap();
        let rec = crate::titles::TitleRecord {
            title: format!("Movie {id}"),
            imdb_id: Some(format!("tt00000{id}")),
            fetched_at: crate::now_unix_secs(),
            ..Default::default()
        };
        store.put_title(MediaType::Movie, id, rec).await.unwrap();
    }

    /// A TMDB that answers every request with [`SEVENTY_SEVEN`], and holds a record request (one
    /// with `append_to_response`) until `release` is notified. Returns its base URL and every
    /// request target it has seen, in arrival order.
    async fn tmdb_holding_records(
        release: Arc<tokio::sync::Notify>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (release, log) = (release.clone(), log.clone());
                tokio::spawn(async move {
                    let req = crate::test_loopback::read_request(&mut sock).await;
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    log.lock().unwrap().push(target.clone());
                    if target.contains("append_to_response") {
                        release.notified().await;
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SEVENTY_SEVEN}",
                        SEVENTY_SEVEN.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, seen)
    }

    /// How many record requests (`TmdbClient::title_card`) are among `targets`.
    fn record_requests(targets: &[String]) -> usize {
        targets
            .iter()
            .filter(|t| t.contains("append_to_response"))
            .count()
    }

    /// A listed title whose record has a name, though it is a week old, costs the reconcile job no
    /// request: an ageing record is the daily pass's, and that pass still refreshes it.
    #[tokio::test]
    async fn a_run_leaves_a_named_record_a_week_old_to_the_daily_pass() {
        use crate::test_loopback::routes::{spawn, Reply};
        use crate::vfs::MediaType;
        let card_9 = "/tv/9?api_key=k&append_to_response=external_ids%2Cvideos";
        let tmdb = spawn(vec![(card_9, Reply::json(r#"{"name":"Nine"}"#))]).await;
        let (app, _admin) = app_listing_an_unnamed_title(&tmdb.base_url).await;
        let now = crate::now_unix_secs();
        let entry = crate::watchlist::new_entry(
            "u1",
            MediaType::Show,
            9,
            crate::watchlist::EntryOrigin::Setup,
            10,
            false,
        );
        app.store
            .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], 10)
            .await
            .unwrap();
        let week_old = crate::titles::TitleRecord {
            title: "Nine".into(),
            fetched_at: now - crate::titles::TITLE_MAX_AGE_SECS - 60,
            ..Default::default()
        };
        app.store
            .put_title(MediaType::Show, 9, week_old)
            .await
            .unwrap();

        run_and_name(&app, now).await;

        assert_eq!(tmdb.hits("/tv/9"), 0, "{:?}", tmdb.requests());
        // The daily pass's refresh, over the same title, still fetches it.
        let show = [(MediaType::Show, 9)];
        crate::titles::refresh_titles(&app.store, &app.tmdb_client, &show, now, || false).await;
        assert_eq!(tmdb.hits("/tv/9"), 1, "{:?}", tmdb.requests());
    }

    /// A title TMDB does not serve (a 404) is asked for once, and not again on the next run: the
    /// daily pass is left to try it.
    #[tokio::test]
    async fn a_title_tmdb_does_not_serve_is_asked_for_once_not_on_every_run() {
        use crate::test_loopback::routes::{spawn, Reply};
        // Movie 77's details are served for its fetch; its record request gets the router's 404.
        let tmdb = spawn(vec![(
            details_target(77).as_str(),
            Reply::json(SEVENTY_SEVEN),
        )])
        .await;
        let (app, _admin) = app_listing_an_unnamed_title(&tmdb.base_url).await;
        let now = crate::now_unix_secs();
        let (_tx, namer) = namer();

        reconcile_job(&app, &Refresher::default(), &namer, now).await;
        namer.finished().await;
        reconcile_job(&app, &Refresher::default(), &namer, now + 60).await;
        namer.finished().await;

        assert_eq!(
            record_requests(&tmdb.requests()),
            1,
            "{:?}",
            tmdb.requests()
        );
    }

    /// While TMDB holds a record request, a run's fetches are started and the job is ready for its
    /// next run at once; a wake-up during the wait starts a second run, which starts no second
    /// naming pass. Once TMDB answers, the title is named on the cards.
    #[tokio::test]
    async fn a_run_fetches_and_returns_while_tmdb_holds_a_record_request() {
        let release = Arc::new(tokio::sync::Notify::new());
        let (base, seen) = tmdb_holding_records(release.clone()).await;
        let (app, admin) = app_listing_an_unnamed_title(&base).await;
        list_named_movie(&app.store, 88).await;
        let (_tx, namer) = namer();
        let now = crate::now_unix_secs();
        let refresher = Refresher::default();
        let one_run = |at: u64| {
            let run = reconcile_job(&app, &refresher, &namer, at);
            tokio::time::timeout(Duration::from_secs(5), run)
        };

        assert!(
            one_run(now).await.is_ok(),
            "the run returned while TMDB held the record request"
        );
        let misses = app.store.all_fetch_misses().await;
        for id in [77, 88] {
            assert!(
                misses.contains_key(&crate::store::movie_slot(id)),
                "the fetch of movie {id} was started"
            );
        }
        // The naming pass is waiting on TMDB for movie 77's record.
        tokio::time::timeout(Duration::from_secs(5), async {
            while record_requests(&seen.lock().unwrap()) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the naming pass asked for movie 77's record");

        // A film listed while the pass waits, and the wake-up that follows: the run goes through,
        // starts the new film's fetch, and starts no second pass.
        list_named_movie(&app.store, 99).await;
        assert!(one_run(now + 60).await.is_ok());
        assert!(
            app.store
                .all_fetch_misses()
                .await
                .contains_key(&crate::store::movie_slot(99)),
            "the wake-up run started the fetch of movie 99 while the pass waited"
        );
        // The run's start was refused, so no second pass runs: the first one is still going, and
        // the refusal asked it to take the lists once more.
        assert!(namer.is_running());
        assert!(namer.takes_the_lists_again());
        assert_eq!(record_requests(&seen.lock().unwrap()), 1);
        let held = library_page(&app, &admin).await;
        assert!(held.contains("Title not known yet"), "{held}");

        // TMDB answers: the pass ends, and the card has the name.
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), namer.finished())
            .await
            .expect("the naming pass ended once TMDB answered");
        let after = library_page(&app, &admin).await;
        assert!(after.contains("Seventy-Seven"), "{after}");
        assert!(!after.contains("Title not known yet"), "{after}");
    }

    /// A title listed while a naming pass waits on TMDB is named by that pass before it ends, with
    /// no run after the one its listing woke: the run that found the pass going asked it to take
    /// the lists once more.
    #[tokio::test]
    async fn a_title_listed_while_a_naming_pass_is_held_is_named_without_another_run() {
        use crate::vfs::MediaType;
        let release = Arc::new(tokio::sync::Notify::new());
        let (base, seen) = tmdb_holding_records(release.clone()).await;
        let (app, _admin) = app_listing_an_unnamed_title(&base).await;
        let (_tx, namer) = namer();
        let now = crate::now_unix_secs();
        let record_requests_reach = |n: usize| {
            let seen = seen.clone();
            tokio::time::timeout(Duration::from_secs(5), async move {
                while record_requests(&seen.lock().unwrap()) < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };

        reconcile_job(&app, &Refresher::default(), &namer, now).await;
        record_requests_reach(1)
            .await
            .expect("the naming pass asked for movie 77's record");

        // Movie 66 is listed with a record that has no name, and its wake-up runs while the pass
        // still waits.
        let entry = crate::watchlist::new_entry(
            crate::setup::test_support::ADMIN,
            MediaType::Movie,
            66,
            crate::watchlist::EntryOrigin::Ui,
            now,
            false,
        );
        app.store
            .apply_list_changes(vec![crate::watchlist::ListChange::Add(entry)], now)
            .await
            .unwrap();
        let unnamed = crate::titles::TitleRecord {
            imdb_id: Some("tt0000066".into()),
            fetched_at: now,
            ..Default::default()
        };
        app.store
            .put_title(MediaType::Movie, 66, unnamed)
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            reconcile_job(&app, &Refresher::default(), &namer, now + 60),
        )
        .await
        .expect("the wake-up run returned");

        // TMDB answers 77's request; the same pass then asks for 66's, and TMDB answers that too.
        release.notify_one();
        record_requests_reach(2)
            .await
            .expect("the pass took the lists once more and asked for movie 66's record");
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), namer.finished())
            .await
            .expect("the naming pass ended");

        assert_eq!(
            app.store
                .get_title(MediaType::Movie, 66)
                .await
                .unwrap()
                .title,
            "Seventy-Seven"
        );
        assert_eq!(
            app.store
                .get_title(MediaType::Movie, 77)
                .await
                .unwrap()
                .title,
            "Seventy-Seven"
        );
    }

    /// A naming pass stops when the scheduler's shutdown signal fires, though TMDB still holds its
    /// request, and no pass starts after that.
    #[tokio::test]
    async fn a_naming_pass_stops_at_shutdown() {
        let release = Arc::new(tokio::sync::Notify::new());
        let (base, seen) = tmdb_holding_records(release).await;
        let (app, _admin) = app_listing_an_unnamed_title(&base).await;
        let (tx, namer) = namer();

        reconcile_job(&app, &Refresher::default(), &namer, crate::now_unix_secs()).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while record_requests(&seen.lock().unwrap()) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the naming pass asked for movie 77's record");
        tx.send(true).unwrap();

        tokio::time::timeout(Duration::from_secs(5), namer.finished())
            .await
            .expect("the pass stopped at shutdown");
        assert!(!namer.is_running());
        // After shutdown no pass is started.
        namer.start(&app, crate::now_unix_secs());
        assert!(!namer.is_running());
    }

    /// An app whose Jellyfin client points at `server`, with one user linked to `jf1`.
    async fn jellyfin_app(server: &crate::test_loopback::Loopback) -> AppState {
        let app = make_test_app();
        app.jellyfin_client.set(Some(Arc::new(
            crate::jellyfin_client::JellyfinClient::new(
                server.base.clone(),
                "test-key".into(),
                "/media".into(),
            )
            .unwrap(),
        )));
        app.store
            .put_user(crate::users::UserRecord {
                id: "u1".into(),
                name: "Jo".into(),
                role: crate::users::Role::User,
                password_hash: None,
                jellyfin_user_id: Some("jf1".into()),
                jellyfin_username: Some("jo".into()),
                created_at: 1,
                tracking_since: Some(1),
                credentials_version: 0,
            })
            .await
            .unwrap();
        app
    }

    /// How many times `server` has been asked for jf1's items: once per full read.
    fn full_reads(server: &crate::test_loopback::Loopback) -> usize {
        server
            .heads()
            .iter()
            .filter(|h| h.contains("userId=jf1"))
            .count()
    }

    // Task 22 notes, ruling 7
    #[tokio::test]
    async fn the_jellyfin_job_reads_on_every_wake_and_hourly_while_events_arrive() {
        use crate::test_loopback::{serve_fn, Reply};
        let server = serve_fn(|_| Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#)).await;
        let app = jellyfin_app(&server).await;
        // The time of the last full read is the job's own; a restart starts with none.
        let last_full_read = AtomicU64::new(0);

        jellyfin_job(&app, &last_full_read, 10_000).await;
        assert_eq!(full_reads(&server), 1, "the first wake reads");
        assert_eq!(last_full_read.load(Ordering::SeqCst), 10_000);
        jellyfin_job(&app, &last_full_read, 10_300).await;
        assert_eq!(full_reads(&server), 2, "with no events, every wake reads");

        app.jellyfin_events.store(10_500, Ordering::SeqCst);
        jellyfin_job(&app, &last_full_read, 10_600).await;
        assert_eq!(
            full_reads(&server),
            2,
            "an event 100 s ago, a full read 300 s ago"
        );
        assert_eq!(last_full_read.load(Ordering::SeqCst), 10_300);
        jellyfin_job(&app, &last_full_read, 13_900).await;
        assert_eq!(full_reads(&server), 3, "the full read is an hour old");
        jellyfin_job(&app, &last_full_read, 14_100).await;
        assert_eq!(
            full_reads(&server),
            4,
            "the last event is over an hour old, so every wake reads again"
        );
    }

    /// Whether `server` has been asked for `n` full reads within five seconds.
    async fn full_reads_reach(server: &crate::test_loopback::Loopback, n: usize) -> bool {
        tokio::time::timeout(Duration::from_secs(5), async {
            while full_reads(server) < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A Jellyfin connection set while the service runs, after it was cleared, gets a full read at
    /// once, even while webhook events are arriving and the last full read is under an hour old:
    /// the server it names may be another one.
    #[tokio::test]
    async fn a_connection_set_again_gets_a_full_read_at_once_whatever_events_arrived() {
        use crate::test_loopback::{serve_fn, Reply};
        let server = serve_fn(|_| Reply::json(200, r#"{"Items":[],"TotalRecordCount":0}"#)).await;
        let app = jellyfin_app(&server).await;
        let mut c = (*app.config.get()).clone();
        c.watchlist.jellyfin_sync_interval_secs = 3600;
        app.config.set(c);
        let saved = || app.config.set((*app.config.get()).clone());
        let (tx, rx) = watch::channel(false);
        let job = tokio::spawn(jellyfin_task(app.clone(), rx));
        assert!(full_reads_reach(&server, 1).await, "the first run reads");
        // A run holds the client it took until it ends. Clear the holder only once the first run
        // has ended: one still in flight through the clear and the set below would never let the
        // schedule see the holder empty.
        let client = app.jellyfin_client.get();
        let held = client.as_ref().expect("a Jellyfin client");
        tokio::time::timeout(Duration::from_secs(5), async {
            // This test's handle and the holder's.
            while Arc::strong_count(held) > 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first run ends");

        app.jellyfin_events
            .store(crate::now_unix_secs(), Ordering::SeqCst);
        app.jellyfin_client.set(None);
        saved();
        tokio::time::sleep(Duration::from_millis(200)).await;
        app.jellyfin_client.set(client);
        saved();
        assert!(
            full_reads_reach(&server, 2).await,
            "set again: a full read at once, whatever events arrived"
        );
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .expect("shutdown ends the job")
            .unwrap();
    }

    // Task 22 notes, ruling 7
    #[tokio::test]
    async fn a_full_read_that_fails_is_not_counted_as_one() {
        use crate::test_loopback::{serve_fn, Reply};
        let server = serve_fn(|_| Reply::json(404, "{}")).await;
        let app = jellyfin_app(&server).await;
        let last_full_read = AtomicU64::new(0);
        app.jellyfin_events.store(9_900, Ordering::SeqCst);

        jellyfin_job(&app, &last_full_read, 10_000).await;
        assert_eq!(last_full_read.load(Ordering::SeqCst), 0);
        jellyfin_job(&app, &last_full_read, 10_300).await;
        assert_eq!(
            full_reads(&server),
            2,
            "a failed read does not hold the next one back for an hour"
        );
    }

    /// A shutdown signalled MID-tick cancels the in-flight job promptly, rather than waiting for a
    /// long-running tick to finish (which would defeat graceful shutdown under a container stop grace).
    #[tokio::test(start_paused = true)]
    async fn periodic_cancels_in_flight_job_on_shutdown() {
        use std::sync::atomic::AtomicBool;
        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let (tx, rx) = watch::channel(false);

        let s = started.clone();
        let f = finished.clone();
        let handle = tokio::spawn(periodic(every(60), no_changes(), rx, move || {
            let s = s.clone();
            let f = f.clone();
            async move {
                s.store(true, Ordering::SeqCst);
                // A long-running tick. If shutdown didn't cancel it, the task would block here.
                tokio::time::sleep(Duration::from_secs(3600)).await;
                f.store(true, Ordering::SeqCst);
            }
        }));

        // Let the job start and park on its long sleep.
        tokio::task::yield_now().await;
        assert!(
            started.load(Ordering::SeqCst),
            "the job should have started"
        );

        // Signal shutdown mid-job; the task must return WITHOUT the 1h tick completing.
        tx.send(true).unwrap();
        handle.await.unwrap();

        assert!(
            !finished.load(Ordering::SeqCst),
            "an in-flight job must be cancelled on shutdown, not run to completion"
        );
    }
}
