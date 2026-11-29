# `connections.rs`

The service's four connections: the debrid provider, TMDB, Jellyfin and the release search.
Each sits in a holder whose client can be replaced while the service runs, and each holder may hold none (rules 18, 20 and 23 of the settings design).

## The holders

`SwitchProvider` implements `DebridProvider` by handing each call to the client it holds when the call starts, and `SwitchScraper` implements `Scraper` the same way.
`JellyfinHolder` is `Clone`, its clones share one holder, and `get()` gives the Jellyfin client it holds now, if any.
Each keeps its client in a `std::sync::RwLock<Option<Arc<..>>>`: a call clones the `Arc` out and drops the guard before it awaits, so the lock is never held across an `.await`.
A call in flight therefore finishes on the client it started with, and the next call goes to the client set most recently (`a_call_in_flight_finishes_on_the_client_it_started_with`, `a_call_goes_to_the_client_set_most_recently`).
TMDB has no holder: one `TmdbClient` serves the life of the process, and `TmdbClient::set_api_key` replaces its key in place (`tmdb_client.md`).

With no client, every call fails at once without a request.
`get_torrents`, `get_torrent_info`, `add_magnet`, `select_files` and `delete_torrent` return a 503 `reqwest::Error` whose reason is "no debrid provider is set", `resolve_url` returns `AppError::Config("no debrid provider is set")`, `invalidate` does nothing, and `name()` is `"none"`.
A search with no release search fails with `AppError::Config("no release search is set")`.
No error names a token, and the holder's `Debug` prints only the name of the client it holds (`with_no_provider_every_call_fails_and_names_no_secret`).

The provider error is chosen so that no caller reads it as a torrent gone.
A 404 from a file-list lookup can mean a torrent is gone (`provider::torrent_info_retrying_not_found` retries it), a 429 means a busy provider (`provider::is_provider_busy`), and `AppError::Unavailable` from a resolve sends a WebDAV read to the instant repair; every caller treats any other error as a failure to try again later.
So with the holder empty:

- `observe` keeps every record whose delete fails, and a failed file-list lookup only starts that record's timer, so it forgets, blacklists and replaces nothing, and the same holds when the provider is cleared during a run (`observe_with_no_provider_set_forgets_and_deletes_nothing`, `observe_with_the_provider_cleared_mid_run_forgets_and_deletes_nothing`, in `acquire.rs`).
- `acquire` adds nothing: when its search does not fail first, it needs a listing before any add, and the listing fails.
- A WebDAV read fails and starts no repair (`a_read_with_no_provider_set_fails_without_starting_a_repair`, in `dav_fs.rs`).
- A repair that a CDN error started on an address resolved before the provider was cleared fails its first lookup, which leaves the torrent visible with its attempts reset (`repair.md`).
- The upgrade pass, the reconcile run and the episode monitor end at their failed listing, though they do not get that far while the service is not ready (below).

## `Connections`

`Connections` holds the four holders as public fields (`provider`, `tmdb`, `jellyfin`, `scraper`) and records what each client was built from.
`Connections::new(config)` builds each client the configuration holds and leaves a holder empty where it holds none.
The provider client is a `RealDebridClient` or a `TorBoxClient` for `Config::provider`.
The release search is built when `scraper::search_base_url` gives an address: the `SCRAPER_ADDON_URL` override, else Torrentio with the provider's token, else none.
It gets its own HTTP client (`scraper::build_http_client`, with the proxy) and its minimum interval.
The TMDB client gets the key, or none.
The Jellyfin client comes from `JellyfinClient::from_config`.
A provider client or a release search that cannot be built, such as one with a proxy address that is not http(s), is the error, and start-up stops on it as it always has.
A Jellyfin connection the client refuses leaves the holder empty, with the warning "Failed to create Jellyfin client", so a stored value that no longer works does not stop the start.

`Connections::apply(config)` builds every client whose values changed, and puts them in place only once all of them are built.
A client that cannot be built is the error, and then no holder has changed (`apply_that_cannot_build_one_client_changes_none`); here a Jellyfin connection the client refuses is an error too.
Neither error quotes a proxy address or a key: `build_http_client`'s messages leave the address out, and the Jellyfin client's refusals name the URL but not the key.
The provider client is rebuilt when the provider or its token changes.
The release search is rebuilt when its address, its proxy or its minimum interval changes, and its address holds the token when no `SCRAPER_ADDON_URL` is set, so a new token reaches it in the same apply (`a_new_token_reaches_the_release_search_in_the_same_apply`).
With an address set, a new token leaves the release search in place.
The Jellyfin client is rebuilt when any of its three values changes, and the TMDB key is set in place on every apply.
A client whose values did not change is kept with its rate limiter, its caches and its pacing (`a_save_of_an_unrelated_setting_keeps_every_client`).

`apply` holds the record of what the clients were built from under a `std::sync::Mutex` across its build and swap, which never await.
Its two halves are also `pub(crate)` as `build`, which builds the clients and changes no holder, and `swap`, which puts them in place.
`AppState::apply_settings` saves the settings record between them and holds `Connections::saves`, a `tokio` mutex, from the build to its `ConfigHandle::set`, so two saves never interleave (`app_state.md`).
Nothing in the running service calls `apply` itself; it changes its connections through `apply_settings`.
The jobs learn of a change from the configuration's next `ConfigHandle::set`, which `apply_settings` makes once the new clients are in place.
The engine and `RepairManager` keep their in-memory state by torrent id when the provider changes.

`ready()` is true while a provider client and a TMDB key are both set: what the library scan, the watchlist jobs and the upgrade pass need.
`ready_to_run()` is the check those jobs make at the start of each run, and each does nothing when it is false (rule 23): `tasks::scan_tick`, `scheduler::reconcile_job`, the episode monitor's `scheduler::episode_job` and `upgrade::run_upgrade_once`.
The first check that finds the service not ready warns once, naming what is missing ("No debrid provider token is set", "No TMDB key is set", or "No debrid provider token and no TMDB key are set"), and the first that finds it ready again says so once at info, whichever job checks (`the_change_to_not_ready_and_back_is_logged_once_each`).
The Jellyfin job needs neither, and runs while the Jellyfin holder has a client (`scheduler.md`).

For tests, `Connections::with_clients` builds connections over given clients, recorded as built from a given configuration, and the test apps build theirs with it.
The holders' `refused_calls`, `TmdbClient::refused_requests` and `Connections::ready_checks` count, in tests only, the calls that found no client and the readiness checks, so a test can show that no job asked a connection anything.
