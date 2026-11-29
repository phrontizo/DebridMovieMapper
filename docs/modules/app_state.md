# `app_state.rs`

`AppState` — `Clone` bundle of shared handles (provider, tmdb, vfs, store, repair, config, jellyfin, http, scraper, engine, read_activity, reconcile_nudge, jellyfin_events) carried by the scheduler's jobs.
`config` is a `config::ConfigHandle`: each job reads it once at the start of a run (`ConfigHandle::get`), and the web UI on each request, so every clone of the `AppState` sees a change from its next read (`config.md`).
`reconcile_nudge` is the `watch::Sender<u64>` that runs the reconcile job and the episode monitor early; a nudge is `send_modify(|n| *n = n.wrapping_add(1))`.
`jellyfin_events` is an `Arc<AtomicU64>` holding the unix time of the last event from Jellyfin's Webhook plugin that `jellyfin_sync::apply_event` applied, or 0 for none.
The webhook route sets it, and the Jellyfin job reads it to back its full read off to hourly (`scheduler.md`).
It is kept in memory, so a restart starts with none.
