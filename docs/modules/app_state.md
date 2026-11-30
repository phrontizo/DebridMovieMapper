# `app_state.rs`

`AppState` — `Clone` bundle of shared handles (provider, tmdb, vfs, store, repair, config, connections, env, jellyfin, http, scraper, engine, read_activity, reconcile_nudge, scan_nudge, run_gate, jellyfin_gate, jellyfin_events, first_scan, env_moved) carried by the scheduler's jobs.
`config` is a `config::ConfigHandle`: each job reads it once at the start of a run (`ConfigHandle::get`), and the web UI once per request (`ui.md`), so every clone of the `AppState` sees a change from its next read (`config.md`).
`connections` holds the four connections (`connections.md`), and `provider`, `tmdb_client`, `scraper` and `jellyfin_client` are its holders: `provider` is the `SwitchProvider` and `scraper` the `SwitchScraper`, under the types they always had, `tmdb_client` is its one TMDB client, and `jellyfin_client` is the `JellyfinHolder`, whose `get` gives the client at that moment.
`env` is the `EnvOnly` the state was built with, holding no password reset.
`reconcile_nudge` is the `watch::Sender<u64>` that runs the reconcile job and the episode monitor early; a nudge is `send_modify(|n| *n = n.wrapping_add(1))`.
`scan_nudge` is one of the same kind that runs the scan loop's next tick and the account move's next run at once; a switch to another debrid account nudges it (`account_move.md`).
`run_gate` is the `account_move::RunGate` every run that reads the debrid account and then writes records or deletes holds for reading, and a switch to another account takes for writing.
`jellyfin_gate` is a second `RunGate`, for the Jellyfin server: every run that reads the server and then writes the store, or reads the store and then writes the server, holds it for reading, and a move to another server takes it for writing (`jellyfin_move.md`).
`jellyfin_events` is an `Arc<AtomicU64>` holding the unix time of the last event from Jellyfin's Webhook plugin that `jellyfin_sync::apply_event` applied, or 0 for none.
A move to another Jellyfin server sets it back to 0, since those events were the old server's.
The webhook route sets it, and the Jellyfin job reads it to back its full read off to hourly (`scheduler.md`).
It is kept in memory, so a restart starts with none.
`first_scan` is an `Arc<FirstScan>`: how far the first read of the library has got, which setup's library step waits for (rule 25 of the settings design, `ui.md`).
It holds `done`, `identified`, `total` and `failed`, which the scan loop sets (`tasks.md`); `account_changed` starts it again with `FirstScan::restart`, and it is kept in memory, so a process that starts again reads the library again.
`env_moved` names the moved variables the environment sets (`settings::env_set`), read once by `build`, which setup's settings screen lists as no longer needed (rule 28); it holds no value.

`AppState::build(store, stored, env)` is what start-up builds once the settings record is loaded (`main.md`).
It drops any password reset `env` holds, builds the `Config` from the record (`Settings::to_config`), and the connections it holds (`Connections::new`), each holder empty where the record holds none.
It logs the scan interval, that Jellyfin notification is on when a Jellyfin client was built, and, when a release search was built and a proxy is set, that the search goes through the proxy, without its address.
With no Jellyfin client it logs nothing about Jellyfin: the Jellyfin job's line then says that the notifications and the watch sync are off and where they are set (`scheduler.md`).
It builds the CDN HTTP client, the title validator over the TMDB client, the prober, the configuration handle, the engine and the repair manager, the last two over the provider holder, so none of them changes type and each call they make goes to the client set at that moment.
A record with no provider token or no TMDB key builds as any other (rule 23): the jobs that need them do nothing until both are set (`connections.md`).
A stored connection no client can be built from counts as missing: its holder is left empty with a warning that names it and never its value, and the state builds (`a_stored_token_no_client_can_be_built_from_does_not_stop_the_start`, `a_stored_release_search_that_cannot_be_built_does_not_stop_the_start`).
`the_service_starts_with_an_empty_record` builds the state from the record an empty environment seeds, runs the scheduler, and checks that the WebDAV root lists empty `Movies/` and `Shows/`, that `/ui` leads to setup, and that the scan loop, the reconcile job and the episode monitor looked and asked neither the provider, TMDB nor the release search anything.
Only the TMDB or the CDN client failing to build, which no stored value can cause, is an error.
`dav_handler()` gives the WebDAV handler over the state: a `dav_fs::DebridFileSystem` over the provider holder, the VFS, the repair manager, the CDN client and the read tracker, which reads `CDN_FIRST_READ_MB` from the configuration at each open, with the 2 MB read buffer.
The repair manager is built with the state's run gate (`RepairManager::with_run_gate`), which an instant repair holds while it runs.

`apply_settings(new)` saves `new` as the settings record and runs on it.
It builds the new `Config` from `new` and `env`, builds every client whose values changed (`Connections::build`), saves the record (`settings::save`), puts the new clients in place (`Connections::swap`) and sets the configuration, in that order, so a job the change wakes finds the new clients there.
If a client cannot be built or the record cannot be saved, it returns the error and nothing has changed: the clients, the configuration and the stored record are as they were, and no job is woken (rule 18; `apply_settings_that_fails_to_save_leaves_the_running_service_as_it_was`, `apply_settings_that_cannot_build_a_client_saves_nothing`).
A save that goes through replaces only the clients whose values changed, the new token reaching the release search too (`apply_settings_replaces_what_changed_saves_the_record_and_sets_the_configuration`).
Saves are taken one at a time: each holds `Connections::saves` from its build to its configuration set.
A request in flight finishes on the client it started with, and a job's run in progress keeps the configuration it started with.

`change_settings(change)` changes the record as it is stored when the save runs, for a caller that changes only part of it, as each form of the Settings page does (`ui.md`).
Under `Connections::saves` it loads the stored record afresh (`stored_settings`), hands it to `change`, and then does what `apply_settings` does; the two share that part (`put_settings`, which takes the guard of the lock its caller holds).
`put_settings` is two halves around the record's write: `build_settings` builds the configuration and the clients whose values changed and changes nothing, and `put_built` puts the clients in place and sets the configuration.
A switch to another debrid account shares them, with `Store::begin_account_move` as the write between (`account_move.md`).
A save of one group therefore keeps what another save stored before it, even one its caller never read, and keeps an identity `record_identity` wrote (`change_settings_keeps_what_another_save_stored_meanwhile`, `change_settings_keeps_the_identity_record_identity_wrote`).
`change` may refuse with a value of its own type, and then nothing is saved and `SettingsNotChanged::Refused` carries the refusal back.
A record that cannot be read, a database with none, a client that cannot be built and a write the store refuses are `SettingsNotChanged::Failed`.
Either way the record, the clients and the running configuration stay as they were, and no job is woken (`a_change_that_refuses_leaves_the_record_the_clients_and_the_configuration_as_they_were`).
`change` runs under the lock, so a question it asks of the record, such as whether a switch was off, is answered by the record it changes.
It is a plain function and cannot await a read of its own.

`record_identity(account, server)` fills in the identity the settings record lacks from what a scan tick read (`tasks.md`): each id comes with the client it was read from.
It takes `Connections::saves` only when the lock is free: while a save holds it, it records nothing and the next tick tries again, so a tick never waits on a save (`record_identity_records_nothing_while_a_save_holds_the_lock`).
Under the lock it loads the stored record afresh, so a save made since the tick's read keeps its changes, and fills in only a field that is unset.
It writes an id only while the holder still holds the client the id came from, compared with `Arc::ptr_eq`: a save that replaced the client since the read could have named another account or server, and the next tick reads the new client.
A stored id is never replaced here, whatever the read gave.
It saves the record when it filled anything, swaps no client and sets no configuration, so it wakes no job, and a database with no record gets none (`record_identity_fills_in_only_what_the_record_lacks`).
Its log line says what it recorded and never an id.

`account_changed()` is what a switch to another debrid account runs once the new clients are in place, a move and another account's token saved over an empty library alike (`account_move.md`).
It counts the change (`Connections::count_account_change`), so the scan loop's next tick starts from a fresh scan state, starts the first read of the library again (`a_change_of_account_starts_the_first_read_again`), and forgets what the engine and the repair manager keep by the old account's ids (`AcquisitionEngine::forget_account`, `RepairManager::forget_account`).
