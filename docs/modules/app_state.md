# `app_state.rs`

`AppState` — `Clone` bundle of shared handles (provider, tmdb, vfs, store, repair, config, jellyfin, http, scraper, engine, trakt_client, read_activity, reconcile_nudge) carried by the scheduler's jobs.
`reconcile_nudge` is the `watch::Sender<u64>` that runs the reconcile job and the episode monitor early; a nudge is `send_modify(|n| *n = n.wrapping_add(1))`.
`trakt_client` serves only the `/trakt` enrolment page; no job uses it.
