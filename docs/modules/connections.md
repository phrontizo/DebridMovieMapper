# `connections.rs`

The service's four connections: the debrid provider, TMDB, Jellyfin and the release search.
Each sits in a holder whose client can be replaced while the service runs, and each holder may hold none (rules 18, 20 and 23 of the settings design).

## The holders

`SwitchProvider` implements `DebridProvider` by handing each call to the client it holds when the call starts, and `SwitchScraper` implements `Scraper` the same way.
`SwitchProvider::set` is public so a live test can wrap the holder's own client, for instance to record what it adds (`development.md`).
`JellyfinHolder` is `Clone`, its clones share one holder, and `get()` gives the Jellyfin client it holds now, if any.
Each keeps its client in a `std::sync::RwLock<Option<Arc<..>>>`: a call clones the `Arc` out and drops the guard before it awaits, so the lock is never held across an `.await`.
A call in flight therefore finishes on the client it started with, and the next call goes to the client set most recently (`a_call_in_flight_finishes_on_the_client_it_started_with`, `a_call_goes_to_the_client_set_most_recently`).
TMDB has no holder: one `TmdbClient` serves the life of the process, and `TmdbClient::set_api_key` replaces its key in place (`tmdb_client.md`).

With no client, every call fails at once without a request.
`get_torrents`, `get_torrent_info`, `add_magnet`, `select_files` and `delete_torrent` return a 503 `reqwest::Error` whose reason is "no debrid provider is set", `resolve_url` and `account_id` return `AppError::Config("no debrid provider is set")`, `invalidate` does nothing, and `name()` is `"none"`.
With a client, `account_id` goes to it like every other call (`the_switch_hands_the_account_read_to_its_client_and_with_none_says_so`).
A search with no release search fails with `AppError::Config("no release search is set")`.
No error names a token, and the holder's `Debug` prints only the name of the client it holds (`with_no_provider_every_call_fails_and_names_no_secret`).

The provider error is chosen so that no caller reads it as a torrent gone.
A 404 from a file-list lookup can mean a torrent is gone (`provider::torrent_info_retrying_not_found` retries it), a 429 means a busy provider (`provider::is_provider_busy`), and `AppError::Unavailable` from a resolve sends a WebDAV read to the instant repair.
With a provider set, other errors can add up too: `observe` reaps a `Pending` copy whose file-list lookups have failed for `ACQUIRE_DEAD_TIMEOUT_SECS`, deleting it through the provider.
With the holder empty no delete can go through, so each caller ends up trying again later:

- `observe` keeps every record whose delete fails, and a failed file-list lookup only starts that record's timer, so it forgets, blacklists and replaces nothing, and the same holds when the provider is cleared during a run (`observe_with_no_provider_set_forgets_and_deletes_nothing`, `observe_with_the_provider_cleared_mid_run_forgets_and_deletes_nothing`, in `acquire.rs`).
- `acquire` adds nothing: when its search does not fail first, it needs a listing before any add, and the listing fails.
- A WebDAV read fails and starts no repair (`a_read_with_no_provider_set_fails_without_starting_a_repair`, in `dav_fs.rs`).
  The library the database last held is still listed, since the scan loop pre-populates it from the stored identifications before any check, so a media server keeps its items; their files cannot be read until a provider is set.
  `is_no_provider` tells the empty holder's resolve error apart (an `AppError::Config` carrying "no debrid provider is set", which no real client's resolve returns: theirs give only `AppError::Http` and `AppError::Unavailable`), and the read logs it at debug, since the readiness warning has said it once; any other resolve error keeps its warning (`a_read_with_no_provider_set_writes_no_warning_and_another_failed_resolve_does`).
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
A stored value no client can be built from counts as not set, so it never stops the start (rule 23).
A provider token the client refuses (one holding a character no HTTP header can carry) or a release search that cannot be built leaves that holder empty, with one warning that names the connection and gives the client's reason, which holds neither the token nor an address (`a_stored_token_no_client_can_be_built_from_does_not_stop_the_start`, `a_stored_release_search_that_cannot_be_built_does_not_stop_the_start`, in `app_state.rs`).
A release search cannot be built from a proxy address that is not http(s), which the seed refuses but a stored record can hold, nor from an address that is not an http(s) address with a host (`scraper::check_search_address`, rule 13), which the seed does not check (`a_release_search_address_that_is_not_http_builds_no_release_search`).
A Jellyfin connection the client refuses leaves the holder empty, with the warning "Failed to create Jellyfin client" and the client's reason, which names neither the address nor the key (`jellyfin_client.md`).
Such a value is still recorded as what the holder was built from, so a save that leaves it alone keeps the holder empty, and one that changes it builds again.
Only the TMDB client's own construction can still fail, and no stored value can make it.

`Connections::build(config)` builds every client whose values changed and changes no holder, and `Connections::swap` then puts them all in place in one step (rule 18).
A client that cannot be built is the error, and then nothing is to change (`apply_that_cannot_build_one_client_changes_none`); here a refused provider token, release search or Jellyfin connection is an error, so a save that would leave a connection unusable is refused.
No such error quotes an address or a key: the messages of `check_search_address` and `build_http_client` leave the address out, and the Jellyfin client's refusals name neither its address nor its key.
The provider client is rebuilt when the provider or its token changes.
The release search is rebuilt when its address, its proxy or its minimum interval changes, and its address holds the token when no `SCRAPER_ADDON_URL` is set, so a new token reaches it in the same save (`a_new_token_reaches_the_release_search_in_the_same_apply`).
With an address set, a new token leaves the release search in place.
The Jellyfin client is rebuilt when any of its three values changes, and the TMDB key is set in place on every swap.
A client whose values did not change is kept with its rate limiter, its caches and its pacing (`a_save_of_an_unrelated_setting_keeps_every_client`).

`build` and `swap` each take the record of what the clients were built from under a `std::sync::Mutex`, and neither awaits.
A save of the settings record writes the record between them (`AppState::put_settings`), and holds the saves lock, a `tokio` mutex, from its read of the record to its `ConfigHandle::set`, so two saves never interleave (`app_state.md`).
`lock_saves` takes that lock and gives a `SavesGuard`, an owned hold that a save moves into the task it finishes in, and `try_lock_saves` takes it only when it is free, for `AppState::record_identity`.
The functions that read the record to change it, build from it, write it or put what was built in place take a `SavesGuard`, so no other guard can be passed for one.
That is how the running service changes its connections; `Connections::apply`, the two halves under one hold of that record, is for tests only.
A switch to another debrid account or Jellyfin server takes the saves lock too, after its gate (`account_move.md`, `jellyfin_move.md`).
`count_account_change` counts a change of the account the provider token belongs to, raised at that switch, and `account_changes` reads the count, which the scan loop compares at the start of each tick (`tasks.md`).
`note_server_move` notes a move to another Jellyfin server (`jellyfin_move.md`), and `take_server_move` reads the note and clears it; the Jellyfin job takes it as it wakes and then forgets its last full read, which was the old server's (`scheduler.md`).
The jobs learn of a change from the configuration's next `ConfigHandle::set`, which a save makes once the new clients are in place (`AppState::put_built`).
The engine and `RepairManager` keep their in-memory state by torrent id when the provider's values change within one account, and forget it at a change of account (`AppState::account_changed`, `account_move.md`).

`ready()` is true while a provider client and a TMDB key are both set: what the library scan, the watchlist jobs and the upgrade pass need.
`ready_to_run()` is the check those jobs make at the start of each run, and each does nothing when it is false (rule 23): `tasks::scan_tick`, `scheduler::reconcile_job`, the episode monitor's `scheduler::episode_job` and `upgrade::run_upgrade_once`.
`Connections` keeps what the last check found missing, and each check that finds something else missing logs once, whichever job checks: at warn what is missing now ("No debrid provider token is set", "No TMDB key is set", or "No debrid provider token and no TMDB key are set"), or at info that both are set again (`the_change_to_not_ready_and_back_is_logged_once_each`, `a_change_of_what_is_missing_is_logged_once`).
The Jellyfin job needs neither, and runs while the Jellyfin holder has a client (`scheduler.md`).

## Connection tests

Rule 12 says a connection is tested before it is saved, and the Settings page runs these tests with no lock held (`ui.md`).
Each builds a client of its own for the values it is given, so it never waits on the rate limiter or the retry budget of the client the jobs use, and each answers within `TEST_BOUND`, 15 seconds, whatever the other side does.
A test still running then fails as unreachable.

- `Connections::test_debrid(kind, token)` reads the account the token belongs to (`DebridProvider::account_id`) and returns its id.
- `Connections::test_tmdb(key)` sends a request that needs a valid key and changes nothing (`TmdbClient::check_key`, TMDB's `GET /authentication`).
  The TMDB client's retry loop can send it again after a 429 or a 5xx, up to ten times, inside the bound.
- `test_jellyfin(url, key, mount)` reads the users (`GET /Users`), then the server's id and version (`JellyfinClient::server_info`, `GET /System/Info`), and returns both; the Settings page refuses a move to a server older than 10.9 with them (`ui.md`).
  It sends GET requests only and never signs in.

Each test trims the token, key, address and folder it is given and tests what is left, which is the value a save stores, so a token pasted with a line break after it passes its test (`a_value_is_tested_trimmed_as_a_save_stores_it`).
A blank token, key or address is refused by every test without a request (`a_blank_token_key_or_address_is_refused_without_a_request`).
A failed test is a `ConnectionFailure` (`error.md`), whose type tells the page which of two things to say without quoting an error.
`Refused` is an answer from 400 to 499 other than 408 and 429, which turns the token, key or address down, or a value that is blank or that no request can be built from.
`Unreachable` is everything else: no answer within the bound, a request that could not be sent, a 408, a 429, a 5xx, or an answer that could not be read.
It holds nothing the service answered, so it carries no token, key, address or account detail.
The id a test returns is the record's identity for the caller to keep, and it is never logged or shown (`settings.md`).
The tests check the refusals and the unreachable cases of each, and that a provider or a Jellyfin server that takes the connection and never answers ends the test within the bound (`test_debrid_gives_the_account_and_tells_a_refused_token_from_an_unreachable_provider`, `a_test_of_a_provider_that_never_answers_ends_within_the_bound`, `test_tmdb_tells_a_refused_key_from_an_unreachable_tmdb`, `test_jellyfin_reads_the_users_and_the_server_id_with_gets_only`, `test_jellyfin_tells_an_unreachable_server_and_ends_within_the_bound`).

`Connections::library_in(store, kind, token)` is rule 14's pre-flight ruling for `settings::debrid_change`.
The page calls it only where `settings::listing_decides` says the listing decides: with no account id in the record to compare, and a record that names the new provider or none.
Otherwise the page asks `account_move::holds_copies` whether the library holds a copy, since `debrid_change` reads no more of the library than that.
A release a stored move still waits for counts as a copy in both rulings, since right after a switch every release waits and the library holds no copy (`account_move.md`).
`library_in` itself starts with `Store::has_torrents` and the waiting releases (`account_move::waiting_hashes`): with no owned record and no release waiting it is `LibraryIn::Empty` at once, with no request.
Otherwise it lists the new token's account with a client of its own, within `LIBRARY_IN_BOUND`, 60 seconds.
That bound is longer than the tests' because Real-Debrid lists 100 copies a page, its pages 250 ms apart, so an account of a few thousand copies can take longer than 15 seconds to list; a listing still running at 60 seconds reads as unreachable (`library_in_waits_for_a_slow_listing_up_to_its_own_bound`).
An empty listing is listed once more, inside the same bound, before it is believed, since a provider can answer a spurious empty listing and a new account is empty too (`an_empty_listing_over_a_library_with_copies_is_listed_once_more`).
`library_in_listing` then compares the listing with the owned records' hashes and the waiting releases', ignoring case (`Store::try_torrent_hashes`, `library_in_counts_the_releases_a_move_waits_for_as_copies`).
More than half of the owned records listed is `HeldByNewAccount`, and half or fewer is `NotHeldByNewAccount`; a record that does not decode counts as a copy the new account does not hold (`a_record_that_does_not_decode_is_a_copy_the_new_account_does_not_hold`).
All of them would call the same account another one whenever a single copy had lapsed from it, and any one of them would call another account the same whenever both happened to hold one popular release (`the_new_account_holds_the_library_when_it_lists_more_than_half_of_its_copies`).
A store read that fails is the store's error; a listing that fails is an `AppError::Connection` holding the same two kinds of failure (`library_in_lists_the_new_account_against_the_owned_records`).

`Connections::present_server_id` reads, once and within `TEST_BOUND`, the id of the server the Jellyfin holder's client reaches, and gives the client with it.
The page calls it before a Jellyfin save when the record holds a connection and no server id, so that `settings::jellyfin_change` can tell the same server from another (`settings.md`).
It answers `None` with no client, or when the server does not answer in time.

## For tests

For tests, `Connections::with_clients` builds connections over given clients, recorded as built from a given configuration, and the test apps build theirs with it.
A provider client, a TMDB key test and the release search a save builds are built through `Endpoints`, which sends them to the addresses the settings give and holds nothing outside the tests.
In a test, `Connections::send_to(debrid, tmdb)` points the first two at loopback servers instead: the tests of a token, of its account's listing and of a TMDB key, and the provider client a save puts in place, so that no test of the Settings page reaches a real provider or TMDB (`connections_sent_to_a_loopback_build_and_test_there`).
`Connections::send_search_to(search)` does the same for the release search: from then on, every release search client a save builds (`Endpoints::search`, called by `Replacement::new`) is built at that loopback server, with the proxy and the interval the save gives, also when the save cleared the address, which would otherwise make it Torrentio's own address with the token in it.
The browser suite's fixtures call both, so that no save a spec makes without typing an address gives a fixture a client that reaches an outside service; a save that types an address, Jellyfin's or the release search's proxy, reaches what was typed (`ui.md`).
`Connections::redirects` reads, in a test, where the two have sent what a save builds, so a test can check every address before it sends anything.
The field and the redirect exist only in tests: outside them `Endpoints::search` is `search_client`, which builds the client at the address the settings give (`without_a_redirect_the_release_search_is_the_one_its_inputs_give`, `a_redirected_release_search_keeps_its_proxy_and_its_interval`, `send_search_to_sends_every_release_search_a_save_builds_to_loopback`).
Neither the redirect nor its tests puts a release search address in a message, since one can hold the token.
`test_debrid_at`, `test_tmdb_at` and `library_in_at` run the same tests against one loopback server; `test_jellyfin` takes its base address already, so a test points it at a loopback server directly.
The holders' `refused_calls`, `TmdbClient::refused_requests` and `Connections::ready_checks` count, in tests only, the calls that found no client and the readiness checks, so a test can show that no job asked a connection anything.
