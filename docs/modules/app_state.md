# `app_state.rs`

`AppState` — `Clone` bundle of shared handles (provider, tmdb, cinemeta, vfs, store, repair, config, connections, env, jellyfin, http, scraper, engine, read_activity, reconcile_nudge, pick_nudge, scan_nudge, run_gate, jellyfin_gate, redundant_removal, jellyfin_events, dedup_wait_said, first_scan, env_moved) carried by the scheduler's jobs.
`config` is a `config::ConfigHandle`: each job reads it once at the start of a run (`ConfigHandle::get`), and the web UI once per request (`ui.md`), so every clone of the `AppState` sees a change from its next read (`config.md`).
`connections` holds the four connections (`connections.md`), and `provider`, `tmdb_client`, `scraper` and `jellyfin_client` are its holders: `provider` is the `SwitchProvider` and `scraper` the `SwitchScraper`, under the types they always had, `tmdb_client` is its one TMDB client, and `jellyfin_client` is the `JellyfinHolder`, whose `get` gives the client at that moment.
`AppState::build` puts the `SwitchScraper` inside one `NumberedScraper` (`scraper.md`), which is both `AppState::scraper` and the engine's, so every search names an episode by TMDB's number (`every_search_of_the_app_is_translated`).
`cinemeta` is the one `CinemetaClient` (`cinemeta.md`), which `AppState::build` makes itself: it has no key and no address a setting could change.
`env` is the `EnvOnly` the state was built with, holding no password reset.
`reconcile_nudge` is the `watch::Sender<u64>` that runs the reconcile job and the episode monitor early; a nudge is `send_modify(|n| *n = n.wrapping_add(1))`.
`renumber::Refresher` sends one too, once it has tried to read a new show the monitor held back (`renumber.md`).
`AppState::build` takes it from the engine (`AcquisitionEngine::reconcile_nudge`, a clone that shares the channel), so a nudge `observe` sends when it removes a torrent reaches the jobs the scheduler runs (`a_nudge_the_engine_sends_wakes_the_reconcile_job`).
A test `AppState` built by hand makes a channel of its own, so a test that wants `observe`'s nudge subscribes to the engine's.
`pick_nudge` is one of the same kind that runs the pick job early (`picking.md`): a pick request sends it, `observe` once a pick's copy passed, and the reconcile job at the end of each run.
`AppState::build` takes it from the engine too (`AcquisitionEngine::pick_nudge`).
`scan_nudge` is one of the same kind that runs the scan loop's next tick and the account move's next run at once; a switch to another debrid account nudges it (`account_move.md`).
`run_gate` is the `account_move::RunGate` every run that reads the debrid account and then writes records or deletes holds for reading, and a switch to another account takes for writing.
`jellyfin_gate` is a second `RunGate`, for the Jellyfin server: every run that reads the server and then writes the store, or reads the store and then writes the server, holds it for reading, and a move to another server takes it for writing (`jellyfin_move.md`).
`redundant_removal` is a `tokio::sync::Mutex<()>` held while a pass judges which torrents other torrents make redundant and deletes them (ruling 27 of the torrent-holds-files plan): by dedup (`tasks::dedup_owned`) from its read of the records to its last delete, by an upgrade's swap (`upgrade::apply_upgrade`) from before its read re-check to the swap's last delete, and by consolidation (`upgrade::consolidate_show_seasons`) from before a season's post-stage read check to the last delete of its prune.
Each prune reads what it judges on inside it: the records (`upgrade::prunable_after_swap`), and for a show's pack also the pack's slots and the show's other copies (`upgrade::PackSwap::coverage`).
So no holder deletes a torrent another's judgement rests on, and each reads after the other's deletes.
Each takes it while it holds `run_gate` for reading, never before.
`dedup_wait_said` is the end of the day after a changed setting that dedup last wrote to the log, so it writes each one once (`tasks.md`).
`jellyfin_events` is an `Arc<AtomicU64>` holding the unix time of the last event from Jellyfin's Webhook plugin that `jellyfin_sync::apply_event` applied, or 0 for none.
A move to another Jellyfin server sets it back to 0, since those events were the old server's.
The webhook route sets it, and the Jellyfin job reads it to back its full read off to hourly (`scheduler.md`).
It is kept in memory, so a restart starts with none.
`first_scan` is an `Arc<FirstScan>`: how far the first read of the library has got, which setup's library step waits for (rule 25 of the settings design, `ui.md`).
It holds `done`, `checked` (the torrents of the listing tried so far, identified or not), `total` and `failed`, which the scan loop sets (`tasks.md`); `account_changed` starts it again with `FirstScan::restart`, and it is kept in memory, so a process that starts again reads the library again.
`env_moved` names the moved variables the environment sets (`settings::env_set`), read once by `build`, which setup's settings screen lists as no longer needed (rule 28); it holds no value.

`AppState::build(store, stored, env)` is what start-up builds once the settings record is loaded (`main.md`).
It drops any password reset `env` holds, builds the `Config` from the record (`Settings::to_config`), and the connections it holds (`Connections::new`), each holder empty where the record holds none.
It logs the scan interval, that Jellyfin notification is on when a Jellyfin client was built, and, when a release search was built and a proxy is set, that the search goes through the proxy, without its address.
With no Jellyfin client it logs nothing about Jellyfin: the Jellyfin job's line then says that the notifications and the watch sync are off and where they are set (`scheduler.md`).
It builds the CDN HTTP client, the title validator over the TMDB client, the prober, the configuration handle, the engine and the repair manager, the last two over the provider holder, so none of them changes type and each call they make goes to the client set at that moment.
It hands the engine's `Unfinished` the times the `stuck_since` table holds (`Store::all_stuck_since`), so a restart does not start a stuck torrent's time again (`a_start_restores_the_stored_stuck_times`).
A record with no provider token or no TMDB key builds as any other (rule 23): the jobs that need them do nothing until both are set (`connections.md`).
A stored connection no client can be built from counts as missing: its holder is left empty with a warning that names it and never its value, and the state builds (`a_stored_token_no_client_can_be_built_from_does_not_stop_the_start`, `a_stored_release_search_that_cannot_be_built_does_not_stop_the_start`).
`the_service_starts_with_an_empty_record` builds the state from the record an empty environment seeds, runs the scheduler, and checks that the WebDAV root lists empty `Movies/` and `Shows/`, that `/ui` leads to setup, and that the scan loop, the reconcile job and the episode monitor looked and asked neither the provider, TMDB nor the release search anything.
Only the TMDB, the Cinemeta or the CDN client failing to build, which no stored value can cause, is an error.
`dav_handler()` gives the WebDAV handler over the state: a `dav_fs::DebridFileSystem` over the provider holder, the VFS, the repair manager, the CDN client and the read tracker, which reads `CDN_FIRST_READ_MB` from the configuration at each open, with the 2 MB read buffer.
The repair manager is built with the state's run gate (`RepairManager::with_run_gate`), which an instant repair holds while it runs.

`change_settings(change)` is how each form of the Settings page and of setup's connections and settings screens saves the settings record (`ui.md`).
Two other kinds of write save it, each in a task of its own that holds the saves lock from its read of the record to the end of its write: a switch to another debrid account or Jellyfin server (below), and `record_identity` (below).
It changes the record as it is stored when the save runs, so a caller changes only the part it means to.
It takes the saves lock (`Connections::lock_saves`), whose hold is owned, then hands the hold to a task of its own (`account_move::in_own_task`).
In that task it loads the stored record afresh (`stored_settings`), hands it to `change`, and saves the result (`put_settings`).
`put_settings` builds the new `Config` from the record and `env` and every client whose values changed (`build_settings`, which changes nothing), writes the record (`settings::save`), then puts the new clients in place (`Connections::swap`) and sets the configuration (`put_built`), in that order, so a job the change wakes finds the new clients there.
When the new record names another sound or subtitle language than the running configuration (`languages::same_languages`, so `en` and `eng` are one), it is written with the time of the change (`settings::save_changed`), which `Store::languages_changed_at` reads back (`changing_a_language_notes_when`, `a_language_change_the_store_refuses_notes_no_time`).
When its points, a "Never" or the step differ from the running ones, the time goes under a key of its own, which `Store::points_changed_at` reads (`a_saved_point_a_never_and_the_step_each_note_when`), and a save that changes both notes both (`a_language_and_a_point_changed_together_note_both`).
A switch to another debrid account or Jellyfin server uses the same parts in a task of its own, with its own store transaction as the write between (`account_move.md`, `jellyfin_move.md`).
Each of these parts takes a `connections::SavesGuard` as proof that the saves lock is held, and no other guard can be passed for one.

The task goes on to its end when its caller is dropped, as when the browser or a proxy drops the request, so a save is made in whole or not at all (rule 18).
Once the lock is taken the record is written, and the clients and the configuration follow it (`a_caller_dropped_while_the_record_commits_leaves_the_save_whole`, and on the Settings page `a_group_save_dropped_during_its_commit_leaves_the_page_and_the_service_the_same`).
A caller dropped while it waits for the lock saves nothing.
The lock is held from the read of the record to the configuration set, so a save sent while another one's write commits waits for it and is handed the record that one stored, also when that one's caller has gone (`a_save_sent_while_another_commits_waits_for_it_and_both_are_applied_in_order`).
A save of one group therefore keeps what another save stored before it, even one its caller never read, and keeps an identity `record_identity` wrote (`change_settings_keeps_what_another_save_stored_meanwhile`, `change_settings_keeps_the_identity_record_identity_wrote`).
Since the task outlives its caller, `change` and its refusal own what they hold (`Send + 'static`), so a page reads what it needs from its form before it saves.
`change` may refuse with a value of its own type, and then nothing is saved and `SettingsNotChanged::Refused` carries the refusal back.
A record that cannot be read, a database with none, a client that cannot be built, a write the store refuses and a task that panicked are `SettingsNotChanged::Failed`.
Either way the record, the clients and the running configuration stay as they were, and no job is woken (`a_change_that_refuses_leaves_the_record_the_clients_and_the_configuration_as_they_were`, `a_save_the_store_refuses_leaves_the_running_service_as_it_was`, `a_save_that_cannot_build_a_client_saves_nothing`).
A save that goes through replaces only the clients whose values changed, the new token reaching the release search too (`a_save_replaces_what_changed_saves_the_record_and_sets_the_configuration`).
`change` runs under the lock, so a question it asks of the record, such as whether a switch was off, is answered by the record it changes.
It is a plain function and cannot await a read of its own.
A request in flight finishes on the client it started with, and a job's run in progress keeps the configuration it started with.

`record_identity(account, server)` fills in the identity the settings record lacks from what a scan tick read (`tasks.md`), or what the Settings page's Jellyfin save or setup read of the present server (`ui.md`): each id comes with the client it was read from.
It takes the saves lock only when it is free (`Connections::try_lock_saves`): while a save holds it, it records nothing and the next tick tries again, so a tick never waits on a save (`record_identity_records_nothing_while_a_save_holds_the_lock`).
It hands the hold to a task of its own (`account_move::in_own_task`), as `change_settings` does, which goes on to its end when its caller is dropped: a request the browser drops while the identity's write commits leaves the identity written, and a save sent meanwhile waits for the write and is handed the record with the identity in (`a_caller_dropped_while_the_identity_commits_leaves_it_whole_and_a_save_waits_for_it`).
In that task it loads the stored record afresh, so a save made since the read keeps its changes, and fills in only a field that is unset.
It writes an id only while the holder still holds the client the id came from, compared with `Arc::ptr_eq`: a save that replaced the client since the read could have named another account or server, and the next tick reads the new client.
A stored id is never replaced here, whatever the read gave.
It saves the record when it filled anything, swaps no client and sets no configuration, so it wakes no job, and a database with no record gets none (`record_identity_fills_in_only_what_the_record_lacks`).
Its log line says what it recorded and never an id.

`account_changed()` is what a switch to another debrid account runs once the new clients are in place, a move and another account's token saved over an empty library alike (`account_move.md`).
It counts the change (`Connections::count_account_change`), so the scan loop's next tick starts from a fresh scan state, starts the first read of the library again (`a_change_of_account_starts_the_first_read_again`), and forgets what the engine and the repair manager keep by the old account's ids (`AcquisitionEngine::forget_account`, `RepairManager::forget_account`).
The engine's part drops its stuck times and the changes a failed write left to write again (`a_change_of_account_forgets_the_stuck_times`); the `stuck_since` table is emptied by the switch's own transaction (`Store::begin_account_move`, `account_move::tests::a_switch_leaves_no_stuck_time`).
