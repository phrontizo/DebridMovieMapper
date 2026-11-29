# `scheduler.rs`

`periodic` primitive (+ `periodic_after`, the same with a delayed first run, and `periodic_or_nudged`, which also runs the job as soon as its `watch::Receiver<u64>` sees a new value) + `run` that spawns the cooperating periodic jobs over `AppState`.
`run` always spawns the scan loop, the reconcile job (`reconcile_job`, every `WATCHLIST_SYNC_INTERVAL_SECS`) and the episode monitor (`tasks::monitor_episodes`, every `EPISODE_CHECK_INTERVAL_SECS`).
A run of `reconcile_job` applies the list rules (`watchlist::maintain_lists`) and then calls `tasks::reconcile_wanted` with the same time, so a title a user has started or finished is on or off their list before the reconcile decides what to fetch and remove.
When the list rules fail, because a list cannot be read or a write fails, the run is logged at warn and ends there, since an entry the rules could not write may be one that would have kept a title from removal.
The rules read the leaving times as well (`Store::list_snapshot`), so while one of them cannot be read the run ends there and fetches nothing; `observe` replaces a listed title's dead copy itself then (`docs/modules/acquire.md`).
Last, the run starts a naming pass (`TitleNamer::start`) and ends without waiting for it.
The pass fetches the record of each listed title whose record is missing or has no name (`titles::name_unnamed_titles`), so a title setup imported from a Trakt list, whose record has no name, is named on the cards soon after it is listed instead of at the scan loop's next daily pass.
A record with a name costs one store read and no request however old it is, since the daily pass refreshes ageing records.
The pass runs on its own task, so its wait on a slow or failing TMDB holds up neither the run that started it nor the next one, nor a nudge; a run's own fetches still ask TMDB as they go.
Only one pass runs at a time.
A run that finds one still going starts none, and has that pass take the lists once more, at the run's time, before it ends, so a title listed meanwhile is named by that pass, even when the add that listed it is what woke the run.
Several such runs during one look fold into one more look, as `periodic_or_nudged` folds wake-ups together, and the pass's decision to end and a run's request share one lock, so no request is lost.
A permanent failure (a 4xx other than 401, 403 and 429) skips that title, and the first transient failure ends the look in progress; the pass then ends unless a run has asked for another look.
The titles TMDB refused permanently, or answered without a name, are remembered for as long as the process runs and left to the daily pass, so they cost no request on every run.
A pass waits for first-start setup, does nothing when the lists cannot be read, and stops when the scheduler's shutdown signal fires; after it fires no pass starts.
Both watchlist jobs run on `periodic_or_nudged`, each with its own receiver of `AppState::reconcile_nudge`, so one nudge runs both.
Each of their runs is given `FETCH_BUDGET_PER_RUN` and the time from `now_unix_secs`, and the reconcile job also gets `REMOVAL_DELAY_SECS`.
A nudge that arrives while a job runs starts its next run as soon as the current one ends, and any number of such nudges make one run.
A tick of any of these schedules is cancelled when shutdown fires mid-tick, and a panicking tick is logged and the schedule goes on (`run_tick`).
The upgrade job's first pass waits `upgrade_first_run_delay` (what is left of the read-activity start-up grace — `ReadActivity::startup_grace_remaining`).
Its start-up line (`announce_upgrade_engine`) gives the cadence and the first pass, and while first-start setup is not finished it says the engine waits until setup is finished and each pass does nothing until then.
`run` also creates the episode monitor's `tasks::AssumedCoverage` once and passes it to every `monitor_episodes` tick.
`run_scan_loop` takes the `AppState` directly.
When a Jellyfin client is configured, `run` also spawns the Jellyfin watch sync, which wakes every `JELLYFIN_SYNC_INTERVAL_SECS` and runs `jellyfin_job`.
`jellyfin_job` first asks `jellyfin_sync::full_read_due`, with the time of the job's last full read and `AppState::jellyfin_events`, so the full read drops to once an hour while events from Jellyfin's Webhook plugin arrive.
A full read is `jellyfin_sync::sync_and_maintain_lists` (the sync, then the list rules).
The job keeps the time of its last full read in memory, so the first wake after a restart always reads.
It records that time only when no user's read failed, so a failed read is tried again on the next wake and not an hour later.
It logs the outcome at debug, or at warn when a user failed, and a wake that skips the read at debug.
Every job is spawned whether or not first-start setup is finished.
Until it is, the list rules, the reconcile, the episode monitor and the upgrade pass return at once, and the scan loop holds back what it would fetch or remove (see `tasks.md`).
