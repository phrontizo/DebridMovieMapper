# `scheduler.rs`

`periodic` primitive (+ `periodic_after`, the same with a delayed first run, and `periodic_or_nudged`, which also runs the job as soon as its `watch::Receiver<u64>` sees a new value) + `run` that spawns the cooperating periodic jobs over `AppState`.
`run` always spawns the scan loop, the reconcile job (`reconcile_job`, every `WATCHLIST_SYNC_INTERVAL_SECS`) and the episode monitor (`tasks::monitor_episodes`, every `EPISODE_CHECK_INTERVAL_SECS`).
A run of `reconcile_job` applies the list rules (`watchlist::maintain_lists`) and then calls `tasks::reconcile_wanted` with the same time, so a title a user has started or finished is on or off their list before the reconcile decides what to fetch and remove.
When the list rules fail, because a list cannot be read or a write fails, the run is logged at warn and ends there, since an entry the rules could not write may be one that would have kept a title from removal.
Last, the run refreshes the title records of the listed titles (`refresh_listed_titles`, through `titles::refresh_titles`), so a title setup imported from a Trakt list, whose record has no name, is named on the cards by the next run instead of at the scan loop's next daily pass.
A record that is up to date costs one store read and no request.
The refresh comes after the fetches and removals, so a slow or failing TMDB delays none of them; its first transient failure ends the refresh, and the names arrive on a later run.
It also waits for first-start setup, and does nothing when the lists cannot be read.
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
