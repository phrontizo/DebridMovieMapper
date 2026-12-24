# `config.rs`

`Config` is the running configuration, and this module holds the parsers every setting is read with.
`Config` is built at start-up by `settings::Settings::to_config` from the settings record and from `EnvOnly`, the values that stay in the environment (`settings.md`).
`AppState::build` then puts it behind a `ConfigHandle`, which every part of the service holds a clone of: `AppState::config`, the acquisition engine and the WebDAV file system.
`ConfigHandle::get` returns the configuration as it is now, as an `Arc<Config>` snapshot that does not change when the configuration does.
`ConfigHandle::set` replaces it for every clone and then wakes each receiver that `ConfigHandle::changed` gave out (`set_is_seen_by_the_next_get_and_wakes_changed`).
A job takes one snapshot at the start of each run and keeps it to the run's end, and a job waiting for its next run listens on `changed` to read its interval again (`scheduler.md`).
Each save of the settings record calls `set` once the record is written and the new clients are in place (`AppState::put_built`, `app_state.md`).
Nothing here reads a moved setting from the environment any more: the record's seed reads those through the parsers here, by name.
`EnvOnly::from_env` reads `DB_PATH` (blank gives `metadata.db`), `PORT` (`resolve_port`), `UI_ALLOWED_HOSTS` (`parse_allowed_hosts`) and the password reset (`parse_password_reset`), and `main` reads it before it opens the store, since `DB_PATH` names the database.
`EnvOnly::from_parts` is the same on values already read.
`Config::provider` is the provider with its token and `Config::tmdb_api_key` the TMDB key, each `None` while the record holds none.
`Config::jellyfin` is a `JellyfinConfig` (`url`, `api_key`, `mount_path`) while the record holds all three Jellyfin values, and `connections::Connections` builds the client from it (`connections.md`).
`Config`'s `Debug` prints the provider token, the TMDB key and, through `JellyfinConfig`'s, the Jellyfin key as `<redacted>` (`debug_redacts_secrets`).
`Config::from_parts` builds a `Config` for the tests: it needs a token and a TMDB key, reads `db_path` and `port` as `EnvOnly` does, and leaves every other setting at its parser's default, with the removal of duplicates off and no Jellyfin.
`WatchlistConfig` (always present as `Config::watchlist`) holds the three intervals, the removal delay and the fetch budget, parsed through `parse_num`, and `UI_ALLOWED_HOSTS`, parsed through `parse_allowed_hosts`, which lowercases each name, drops a port or a trailing dot, and warns under `UI_ALLOWED_HOSTS` about an entry that is not a bare host name.
`AcquisitionConfig::from_parts`, `WatchlistConfig::from_parts` and `UpgradeConfig::from_parts` take each value in the form its environment variable takes; the seed builds through them, and so does `to_config`, so a stored value is read as the variable's value would be.
`QualityPrefs::points` holds the points of each kind and the step (`points.md`): `from_parts` gives those `PREFER_HEVC` and `PREFER_HDR` stand for, and `to_config` puts the record's in their place.
They decide every comparison, so the two switches act only through them.
The single-value parsers the seed and `to_config` use beside them are `parse_scan_interval`, `parse_cdn_first_read_mb` (the record keeps megabytes) and `parse_cdn_first_read_bytes`, `parse_episode_file_names`, `AcquisitionConfig::parse_dead_timeout` and `AcquisitionConfig::parse_scraper_min_interval`.
`RETIRED_SETTINGS` lists the six settings of the removed Trakt integration, `REMOVE_FINISHED_SHOWS` and `ALLOW_RESOLUTION_DOWNGRADE`, and `retired_settings_in_use` reports those set to a non-blank value through a lookup closure, so the compose test never sees their names read from the environment.
`warn_retired_settings` warns once with "Ignoring retired settings that are still set: {names}.", and `main` calls it at start-up.
`REMOVE_FINISHED_SHOWS` was a safety switch whose default only previewed the removal of finished shows, so when it is among them the warning adds "A finished title now comes off its user's list and leaves the library after REMOVAL_DELAY_SECS; mark it Keep forever in the web UI to keep it."
Numeric knobs go through `parse_num` (trim, blank = default, warn + default on a parse error, clamp the whole result), except `PORT` (`resolve_port`: 0 or invalid → 8080 with a warning), `UPGRADE_BUDGET_PER_TICK` (`parse_upgrade_budget`: invalid → no cap) and `UPGRADE_INTERVAL_SECS` (`parse_upgrade_interval`: `0`/`off`/`false`/`no` → disabled, any other non-number → daily with a warning that the engine is on).
Booleans go through the single parser `AcquisitionConfig::parse_bool(value, name, default)` (`true`/`1`/`yes`/`on`, `false`/`0`/`no`/`off`, case-insensitive).
An unrecognised non-blank value is `warn!`ed (`Invalid <NAME> value ..., falling back to <default>`), like the numeric knobs; absent or blank stays silent.
`AudioReq::parse` / `SubReq::parse` check each value with `parse_lang_code` (`probe::is_known_language_code`; see `AUDIO_LANGUAGE`).

Each limit, and each list of the words a parser takes, is a constant here, which both the parsers and the Settings page's form functions read (`settings.md`), so the page refuses exactly what a parser would clamp or replace.
The page builds its refusals, the sentences of its two language fields and the sentence of what each episode naming does from these constants too; a few log messages, and the upgrade interval's label on the page, still name a word as an example.
Each numeric setting's default and bounds are a `Limits` constant named after its variable (`SCAN_INTERVAL_SECS`, `REMOVAL_DELAY_SECS`, `CDN_FIRST_READ_MB` and the others), which `parse_num` takes.
`STALL_TIMEOUT_SECS` defaults to 86 400, 24 hours, with a floor of 3600, so a copy is stuck for an hour at least before it counts; `parse_num` raises a lower value in the environment to the floor, and the Settings form refuses one.
Its default was 1800 before the build of 12 December 2026, when it timed only a `Pending` copy, and `settings::load_or_seed` raises a stored value below the new default to it once (`settings.md`).
`UPGRADE_INTERVAL_SECS` holds the interval's default and its 600 s floor beside `UPGRADE_OFF_WORDS`, which are the off-words of `BOOL_WORDS` but `0`, and `UPGRADE_BUDGET_PER_TICK` is the range a set budget is clamped to.
`MAX_RESOLUTION` sets the points a new database starts with and nothing else (rule 26 of the points design): `MaxResolution::parse` reads it, a blank or a word nobody knows being 1080p, and `Points::seeded` puts every resolution above it on "Never".
`QualityPrefs` holds the two languages and the points, and no highest resolution.
The words are `MAX_RESOLUTION_WORDS` (in the order of the variants, the first of each being the word the record stores, which `MaxResolution::word` gives), `EPISODE_FILE_NAMES_WORDS` (read by `episode_names_word`), `BOOL_WORDS` (read by `bool_word`, which `parse_bool` calls), `AUDIO_ORIGINAL` and `SUBTITLE_NONE_WORDS`, with `AUDIO_ORIGINAL_MEANS` and `SUBTITLE_NONE_MEANS` saying what the keywords do.
`lang_code` holds the rules a language code is read by, and logs nothing: it answers a `LangCode` (known, `no` or `na`, or an unknown 3-letter code) or a `NotALanguage` (no code, or `und`/`mul`).
`parse_lang_code` warns by its answer, and the form functions refuse by it.
`LangCode::advice` is the warning's advice for `no`, `na` and an unknown 3-letter code, which follows "NAME 'value' is" in the warning and which the Settings page shows beside the field, so the advice is written once.
It speaks of no warning, since an admin reading the page may have seen none: `no` gets "Norwegian, so a release with no Norwegian track is rejected. Use 'original' for the title's languages, or 'nor' to mean Norwegian".
`RESET_PASSWORD_USER` (an admin's name) and `RESET_PASSWORD` (their new password) are read together by `parse_password_reset` into `EnvOnly::password_reset`, a way back from a lost admin password that `main` applies at start-up (`main.md`, `users.md`).
`EnvOnly::take_password_reset` returns the reset and the other values without it, and `main` passes on only that `EnvOnly`, which `AppState::build` keeps as `AppState::env` after taking any reset out of it again, so nothing that outlives start-up holds the password (`taking_the_password_reset_leaves_none_behind`).
`Config` has no field for the reset.
Both must be set and non-blank; the name is trimmed and the password kept as it is.
With one and not the other it warns "RESET_PASSWORD_USER is set but RESET_PASSWORD is not set, so no password is reset" (or the reverse) and gives none.
`PasswordReset`'s `Debug` prints the password as `<redacted>`, so `EnvOnly`'s `Debug` does not show it, and nothing logs `RESET_PASSWORD`.
The value of `RESET_PASSWORD_USER` is not logged as given either: when no user has that name the warning leaves it out, and the other warnings give the stored name of the user it matched (`users.md`).
An operator who swaps the two settings therefore does not write the password to the log.
`PasswordReset`'s `Debug` does print `user` as given, so with the settings swapped a debug print of `EnvOnly` would show the password; no code prints one.
The compose test also checks that it finds both names read, and compose.yml passes them through with a comment that they are for recovery and are to be removed afterwards.
`load_dotenv` (moved here from `main.rs` with its `dotenv_failure` helper) loads `.env` and returns a token-free `Err` when the file exists but can't be loaded; `main` exits on it and `tests/common`'s `load_env` panics on it.
The source-guard test `compose_passes_every_setting_through_to_the_container` fails when a variable the service reads (`env::var("X")`/`flag("X")` in config.rs, main.rs or jellyfin_client.rs, or the seed's `lookup("X")` in settings.rs) isn't passed through compose.yml as `X=${X:...}`.
It also fails when the scan does not find every name in `settings::MOVED` read, so a moved setting the seed stopped reading by name, or read across a line break the scan cannot see, is caught.
It scans settings.rs only up to its test module, so a `lookup` written in a test cannot stand in for the seed's read.
`DB_PATH`, `JELLYFIN_URL` and `JELLYFIN_RCLONE_MOUNT_PATH` need only be listed (they are fixed there), and `PORT` must not be listed, since it sets only the published host port
