# `scheduler.rs`

`periodic` primitive (+ `periodic_after`, the same with a delayed first run, and `periodic_or_nudged`, which also runs the job as soon as its `watch::Receiver<u64>` sees a new value) + `run` that spawns the cooperating periodic jobs over `AppState`.
`run` always spawns the scan loop, the reconcile job (`tasks::reconcile_wanted`, every `WATCHLIST_SYNC_INTERVAL_SECS`) and the episode monitor (`tasks::monitor_episodes`, every `EPISODE_CHECK_INTERVAL_SECS`).
Both watchlist jobs run on `periodic_or_nudged`, each with its own receiver of `AppState::reconcile_nudge`, so one nudge runs both.
Each of their runs is given `FETCH_BUDGET_PER_RUN` and the time from `now_unix_secs`, and the reconcile job also gets `REMOVAL_DELAY_SECS`.
A nudge that arrives while a job runs starts its next run as soon as the current one ends, and any number of such nudges make one run.
A tick of any of these schedules is cancelled when shutdown fires mid-tick, and a panicking tick is logged and the schedule goes on (`run_tick`).
The upgrade job's first pass waits `upgrade_first_run_delay` (what is left of the read-activity start-up grace — `ReadActivity::startup_grace_remaining`).
`run` also creates the episode monitor's `tasks::AssumedCoverage` once and passes it to every `monitor_episodes` tick.
`run_scan_loop` takes the `AppState` directly.
When a Jellyfin client is configured, `run` also spawns the Jellyfin watch sync, which calls `jellyfin_sync::sync_all` every `JELLYFIN_SYNC_INTERVAL_SECS`.
It logs the outcome at debug, or at warn when a user failed.
