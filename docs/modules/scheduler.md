# `scheduler.rs`

`periodic` primitive (+ `periodic_after`, the same with a delayed first run, and `periodic_or_nudged`, which also runs the job as soon as its `watch::Receiver<u64>` sees a new value) + `run` that spawns the cooperating periodic jobs over `AppState`.
Each schedule takes its interval as a function and calls it before each wait, so a value changed during a run is the interval of the wait that follows it (`periodic_reads_its_interval_before_each_wait`).
`periodic`, `periodic_or_nudged` and `periodic_after` also take a `ConfigHandle::changed` receiver, and `upgrade_schedule` takes the handle and subscribes itself; the change receiver wakes a wait in progress when the configuration changes (`wait_out`).
When the interval then reads differently, the job waits the new interval out in full from that moment, and does not run early; when it reads the same, the wait goes on as it was (`a_waiting_job_wakes_when_the_configuration_changes_and_waits_the_new_interval`).
The scan loop waits between ticks the same way (`wait_interval`, `tasks.md`), and a change of `AppState::scan_nudge` ends its wait at once.
`run` always spawns the scan loop, the reconcile job (`reconcile_job`, every `WATCHLIST_SYNC_INTERVAL_SECS`), the episode monitor (`episode_job`, which runs `tasks::monitor_episodes`, every `EPISODE_CHECK_INTERVAL_SECS`), the Jellyfin job (`jellyfin_task`, on `jellyfin_schedule`), the upgrade job (`upgrade_schedule`) and the account move's job, each reading its interval from `AppState::config` before each wait.
The account move's job runs `account_move::run_once` on `periodic_or_nudged` every `account_move::RUN_EVERY` (15 minutes), and at once when `AppState::scan_nudge` changes, as a switch to another debrid account makes it; a run with nothing waiting reads the store once and ends, and one with releases waiting does nothing while no provider or no TMDB key is set (`account_move.md`).
`reconcile_job` holds the run gate (`AppState::run_gate`) for reading from before the list rules to the end of `reconcile_wanted`, and `episode_job` around `monitor_episodes`, so no switch to another debrid account comes between a run's listing and its fetches and removals; each run is handed the gate in its `tasks::WatchlistRun`, and stops at its next title (the episode monitor also before its next episode's fetch) while a switch waits for it (`account_move.md`).
A run of `reconcile_job` or `episode_job`, like a scan tick and an upgrade pass, first asks `Connections::ready_to_run` and does nothing while no provider or no TMDB key is set (`connections.md`, `the_watchlist_jobs_and_the_upgrade_pass_do_nothing_while_no_provider_is_set`).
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
Each of their runs is given `FETCH_BUDGET_PER_RUN` and the time from `now_unix_secs`, and the reconcile job also gets `REMOVAL_DELAY_SECS` and `UPGRADE_IDLE_SECS`, all from the one snapshot of the configuration the run takes when it starts (`ConfigHandle::get`).
The run carries that snapshot to every fetch it starts (`WatchlistRun::config`, which both jobs are given), and the engine fetches under it (`AcquisitionEngine::acquire_under`, `tasks.md`).
A nudge that arrives while a job runs starts its next run as soon as the current one ends, and any number of such nudges make one run.
A tick of any of these schedules is cancelled when shutdown fires mid-tick, and a panicking tick is logged and the schedule goes on (`run_tick`).
The upgrade job runs `upgrade::run_upgrade_once` only while the configuration has the engine on (`UPGRADE_INTERVAL_SECS` not 0).
While the engine is off it logs "Upgrade engine disabled in the settings" and waits for the configuration to change, with no timer (`wait_until_on`).
The job fixes the end of the start-up grace once, as an instant, when it starts: now plus `upgrade_first_run_delay` (what is left of the read-activity start-up grace, `ReadActivity::startup_grace_remaining`, under the idle window the configuration holds then), and no later save moves it.
At process start, with the engine on, the first pass comes at that instant and no later (`the_first_pass_at_start_up_waits_the_rest_of_the_grace_and_no_longer`), and a save during that wait does not move it, even one that lowers `UPGRADE_IDLE_SECS` below the process's age (`a_save_during_the_start_up_wait_does_not_start_the_first_pass`).
A save never starts a pass: after a change that turns the engine on, the first pass comes one `UPGRADE_INTERVAL_SECS` after that change, or at the end of the grace if that is later.
A save during that wait that leaves the interval as it was moves nothing (`saves_that_leave_the_interval_alone_do_not_move_the_first_pass_after_a_turn_on`), and one that changes it counts the new interval from that save, still not before the end of the grace (`a_change_of_the_interval_after_a_turn_on_counts_from_the_change_and_not_before_the_grace_end`).
The passes then follow every `UPGRADE_INTERVAL_SECS`.
A change that turns the engine off ends the wait in progress, and no pass follows until a change turns it on again (`the_upgrade_job_starts_when_the_engine_is_turned_on_and_stops_when_it_is_turned_off`).
A pass in progress ends with the configuration it started with, and when the engine was turned off during it the schedule runs no further pass, since it looks at the engine as each pass ends (`a_turn_off_during_a_pass_is_followed_by_no_further_pass`).
The line the job logs each time the engine is on (`announce_upgrade_engine`) gives the cadence and when the first pass comes, and while first-start setup is not finished it says the engine waits until setup is finished and each pass does nothing until then.
`run` also creates the episode monitor's `tasks::AssumedCoverage` once and passes it to every `episode_job` run.
`run_scan_loop` takes the `AppState` directly.
The Jellyfin job runs `jellyfin_job` while the Jellyfin holder (`AppState::jellyfin_client`) has a client, and while it has none it logs "Jellyfin watch sync off: the settings hold no usable Jellyfin connection" and waits for the configuration to change, with no timer (`wait_until_on`).
A client is used as soon as one is there: at start-up, and at the first configuration change that finds one, the job runs at once and logs "Jellyfin watch sync enabled: every {secs}s", then wakes every `JELLYFIN_SYNC_INTERVAL_SECS`, read before each wait.
Each time it turns on, `jellyfin_task` forgets the time of the last full read, so that first run reads in full whatever webhook events have arrived, since the connection may name another server (`a_connection_set_again_gets_a_full_read_at_once_whatever_events_arrived`); a change from one connection to another starts nothing early.
`AppState::apply_settings` sets the configuration only once the new clients are in place, so the change that wakes the job finds the client it brought.
A change that finds the holder empty ends the wait in progress, and no run follows until one finds a client again; a run in progress ends on the client it took as it started (`the_jellyfin_job_runs_once_jellyfin_is_set_and_stops_when_it_is_cleared`).
`jellyfin_job` does nothing when the holder has no client.
`jellyfin_job` first asks `jellyfin_sync::full_read_due`, with the time of the job's last full read and `AppState::jellyfin_events`, so the full read drops to once an hour while events from Jellyfin's Webhook plugin arrive.
A full read is `jellyfin_sync::sync_and_maintain_lists` (the sync, then the list rules), holding `AppState::jellyfin_gate` for reading throughout, on the client the holder has once the job holds the gate, so no move to another server comes between the read and the list rules (`jellyfin_sync.md`).
The job keeps the time of its last full read in memory, so the first wake after a restart always reads.
It records that time only when no user's read failed and none was left for a move that waited, so neither holds the next read back for an hour.
It logs the outcome at debug, at warn when a user failed, or at info when users were left for a move, and a wake that skips the read at debug.
After a full read, with the gate let go, the job runs `jellyfin_sync::write_outstanding`, which writes the stored watch state still to be written to the server and takes the gate itself.
Every job is spawned whether or not first-start setup is finished.
Until it is, the list rules, the reconcile, the episode monitor and the upgrade pass return at once, and the scan loop holds back what it would fetch or remove (see `tasks.md`).
