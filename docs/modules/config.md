# `config.rs`

`Config` — all startup env parsing/validation (`from_env`/`from_parts`); shaped for a future DB-override layer.
Also parses `WatchlistConfig` (always present as `Config::watchlist`): the three intervals, the removal delay and the fetch budget through `parse_num`, and `UI_ALLOWED_HOSTS` through `parse_allowed_hosts`, which lowercases each name, drops a port or a trailing dot, and warns under `UI_ALLOWED_HOSTS` about an entry that is not a bare host name.
`RETIRED_SETTINGS` lists the six settings of the removed Trakt integration and `REMOVE_FINISHED_SHOWS`, and `retired_settings_in_use` reports those set to a non-blank value through a lookup closure, so the compose test never sees their names read from the environment.
`warn_retired_settings` warns once with "Ignoring retired settings that are still set: {names}.", and `main` calls it at start-up.
`REMOVE_FINISHED_SHOWS` was a safety switch whose default only previewed the removal of finished shows, so when it is among them the warning adds "A finished title now comes off its user's list and leaves the library after REMOVAL_DELAY_SECS; mark it Keep forever in the web UI to keep it."
Numeric knobs go through `parse_num` (trim, blank = default, warn + default on a parse error, clamp the whole result), except `PORT` (`resolve_port`: 0 or invalid → 8080 with a warning), `UPGRADE_BUDGET_PER_TICK` (`parse_upgrade_budget`: invalid → no cap) and `UPGRADE_INTERVAL_SECS` (`parse_upgrade_interval`: `0`/`off`/`false`/`no` → disabled, any other non-number → daily with a warning that the engine is on).
Booleans go through the single parser `AcquisitionConfig::parse_bool(value, name, default)` (`true`/`1`/`yes`/`on`, `false`/`0`/`no`/`off`, case-insensitive).
An unrecognised non-blank value is `warn!`ed (`Invalid <NAME> value ..., falling back to <default>`), like the numeric knobs; absent or blank stays silent.
`AudioReq::parse` / `SubReq::parse` check each value with `parse_lang_code` (`probe::is_known_language_code`; see `AUDIO_LANGUAGE`).
`RESET_PASSWORD_USER` (an admin's name) and `RESET_PASSWORD` (their new password) are read together by `parse_password_reset` into `Config::password_reset`, a way back from a lost admin password that `main` applies at start-up (`main.md`, `users.md`).
Both must be set and non-blank; the name is trimmed and the password kept as it is.
With one and not the other it warns "RESET_PASSWORD_USER is set but RESET_PASSWORD is not set, so no password is reset" (or the reverse) and gives none.
`PasswordReset`'s `Debug` prints the password as `<redacted>`, so `Config`'s `Debug` never shows it, and nothing logs `RESET_PASSWORD`.
The value of `RESET_PASSWORD_USER` is not logged as given either: when no user has that name the warning leaves it out, and the other warnings give the stored name of the user it matched (`users.md`).
An operator who swaps the two settings therefore does not write the password to the log.
`PasswordReset`'s `Debug` does print `user` as given, so with the settings swapped a debug print of `Config` would show the password; no code prints one.
The compose test also checks that it finds both names read, and compose.yml passes them through with a comment that they are for recovery and are to be removed afterwards.
`load_dotenv` (moved here from `main.rs` with its `dotenv_failure` helper) loads `.env` and returns a token-free `Err` when the file exists but can't be loaded; `main` exits on it and `tests/common`'s `load_env` panics on it.
The source-guard test `compose_passes_every_setting_through_to_the_container` fails when a variable the service reads (`env::var("X")`/`flag("X")` in config.rs, main.rs or jellyfin_client.rs) isn't passed through compose.yml as `X=${X:...}`.
`DB_PATH`, `JELLYFIN_URL` and `JELLYFIN_RCLONE_MOUNT_PATH` need only be listed (they are fixed there), and `PORT` must not be listed, since it sets only the published host port
