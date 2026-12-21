# `main.rs`

Initializes shared state, spawns the scheduler (`scheduler::run`, which runs the scan loop + the reconcile/episode/upgrade jobs), starts the WebDAV server on `PORT` (default 8080), listening on every interface (`0.0.0.0`; there is no bind-address setting).
Before anything else, `--healthcheck` included, it loads `.env` through dotenvy.
If a `.env` exists but can't be loaded (a line dotenvy can't parse, such as an unquoted value containing a space, or a read error), it prints a `Configuration error` to stderr and exits 1 (`config::load_dotenv`, whose `dotenv_failure` builds the message). dotenvy stops at the first bad line, so every later setting would otherwise silently take its default.
The message never repeats the line, which may hold a token.
A missing `.env` is fine.
Once the logger is up, `main` warns once, naming the retired settings that are still set to a non-blank value (`config::warn_retired_settings`), and carries on.
It then reads the values that stay in the environment (`config::EnvOnly::from_env`) and opens the store at `DB_PATH`.
It takes the password reset (from `RESET_PASSWORD_USER` and `RESET_PASSWORD`) out of them at once with `EnvOnly::take_password_reset`, so the `EnvOnly` it keeps holds none, and `Config` has no field for one: the password is never in the `AppState`.
`settings::load_or_seed` gives the settings record, writing one from the environment when the database has none (`settings.md`).
`settings::warn_env_differing` then warns once, naming each moved variable the environment sets to a value the record does not hold.
`AppState::build` then builds the `Config`, the connections, the engine and the rest of the shared state from the record and the kept `EnvOnly` (`app_state.md`).
A record with no provider token or no TMDB key starts too: its holders are empty, the web UI and the library as the database last held it are served (with no provider, none of its files can be read), and the jobs that need what is missing do nothing until it is set (rule 23, `connections.md`).
A stored connection no client can be built from counts as missing too, with a warning that names it and never its value.
An environment the seed refuses (both provider tokens set, or a proxy address that is not http(s)) prints a `Configuration error` to stderr and exits 1, as would the TMDB or CDN client failing to build, which no stored value can cause.
A settings record that cannot be read, or a seed that cannot be written, prints its own sentence instead (`start_up_error_text`), which says which of the two happened and what the operator can do, and exits 1.
`exit_on_start_up_error` drops the store before it exits, since `process::exit` runs no destructors and a database left open would need a repair at the next open.
The configuration is behind a `config::ConfigHandle`, which the acquisition engine, the `AppState` and the WebDAV file system (`DebridFileSystem::with_config`) share, and each reads it through the handle.
The listen port is read from it once, when the listener binds.
Once the state is built, and before the UI or the scheduler starts, it applies the password reset with `users::reset_password_from_settings`, which logs its outcome at warn and never stops start-up (`users.md`).
Then, while no save of setup's connections screen can be in flight, it finishes in the setup draft a change of connection a stop cut short (`setup::finish_interrupted_change`, `setup.md`), which never stops start-up either.
The WebDAV handler is `AppState::dav_handler`.
The accept loop is `serve(listener, max_connections, max_rejecters, handler, shutdown)`.
It holds the connection semaphore, the 503 rejecter (capped by `MAX_REJECTERS`) and the keepalive setup.
`main` builds one `ui::UiService` over the `AppState`, and `route` sends `/ui` and anything under `/ui/` (`ui::is_ui_path`, so not `/uix`) to it, and everything else, `/trakt` paths included, to WebDAV.
The one exception is a path that contains `/jellyfin/webhook/`, in any case, without being a UI path, such as `//ui/api/jellyfin/webhook/<secret>` or a re-cased `/UI/...`.
It may carry the Jellyfin webhook's secret, and WebDAV's library logs each request's path, so `route` answers it 404 itself and logs nothing (`route_answers_a_webhook_path_outside_the_ui_404_and_never_hands_it_to_webdav`).
`route` takes the UI as an `Option`, and production always passes one.
Without one, `route` answers a UI path 404 itself, which is how `route_sends_ui_paths_to_the_ui_and_the_rest_to_webdav` shows that `/ui` and `/ui/signin` never reach WebDAV while `/`, `/Movies/x.mkv` and `/uix` do.
Loopback unit tests cover both, including the healthcheck contract: with the pool full the server answers 503 and reads healthy, and a dropped connection reads unhealthy.
Connections are bounded by a `MAX_CONNECTIONS` (256) semaphore, and `http1::Builder` sets a `header_read_timeout` (60s) so an idle/dead keep-alive connection can't pin its permit indefinitely (a dead peer would otherwise leak permits until the pool exhausts and the service silently rejects all new connections).
The `header_read_timeout` only bounds the HEADER phase, so a peer that dies uncleanly while its connection is **idle** (between range requests, or on a half-open keep-alive slot; no FIN/RST) is reclaimed by **TCP keepalive** (`set_tcp_keepalive`: 60s idle + 3×10s probes ≈ 90s) applied to every accepted socket — otherwise it would pin its permit until the OS retransmission timeout (minutes).
(A peer that dies *while* body bytes are being written is reclaimed by the retransmission timer instead — Linux only probes a socket with no unacknowledged data in flight — but the proxy sits idle between its many small range requests, so keepalive covers the dominant case.)
Active streams are unaffected (a live peer answers the probes).
`--healthcheck` mode issues a real `OPTIONS /` HTTP request (not a bare TCP connect) and requires an HTTP status line within 5s, so a dead or hung accept/handler path reports UNHEALTHY.
A saturated connection pool answers 503 and so reads HEALTHY by design (busy, not wedged; an orchestrator acting on health, such as Swarm, Kubernetes or an autoheal sidecar, would otherwise restart it and kill every stream); only when the 503-rejecter pool is also exhausted (the connection is dropped) does it read unhealthy.
Plain Docker/Compose never restart an unhealthy container (`restart:` policies act only on exit): with the shipped compose.yml the health status only gates `depends_on: service_healthy` at start-up, so a wedged server stays wedged until someone intervenes.
`header_read_timeout` plus TCP keepalive are what bound permit leaks.
Benign connection errors (client disconnects, our own header-read timeout) are classified by `is_benign_connection_error` (io-kind source check, then the `dbg_is_ignorable_disconnect` Debug-string fallback) and dropped silently; `real_header_read_timeout_is_classified_ignorable` drives a real hyper timeout through that same function.
It resolves `PORT` via the shared `config::resolve_port` (the logic `EnvOnly` uses for the server) so the probe can never target the wrong port.
On shutdown the wait for the scheduler is bounded by an 8s `tokio::time::timeout`, so a scan loop parked in a slow provider call or rate-limiter backpressure can't push graceful shutdown past `docker stop`'s ~10s grace into a SIGKILL.
The periodic reconcile/episode/upgrade jobs are not drained: `scheduler::periodic_or_nudged` and `scheduler::upgrade_schedule` cancel them at the await point they are parked on as soon as shutdown is signalled.
An upgrade candidate cut off mid-staging keeps its staging intent open, so the account mirror never adopts it and the scan loop's staging sweep deletes it (`upgrade::sweep_staging_intents`).
