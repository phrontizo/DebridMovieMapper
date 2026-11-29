# Database

## Database is self-healing (but only for genuine corruption)

`Store::open` stamps a schema version and runs forward migrations.
The current schema is v9.
The v8 to v9 step only creates the tables the watchlists and the web UI need, so it needs no migration code: `users`, `sessions`, `ui_settings`, `watchlist`, `list_left`, `leaving`, `watch_state`, `titles`, `fetch_misses` and `removed_hashes`.
A v1 database opens under v9 the same way, and the setup gate keeps the service passive on it until setup is finished.

Authoritative tables hold what exists nowhere else:

- `owned_hashes`, `authoritative_ids` and `selection` hold provenance, identifications the engine chose and the copy each slot serves.
- `users` holds the accounts.
- `watchlist`, `list_left` and `leaving` hold who lists what, what left each list and when each unlisted title started leaving.
- `watch_state` holds what each user has watched, which Jellyfin stops reporting once a title leaves the library.
- `ui_settings` holds the setup draft, the designated user and the webhook secret, and the `meta` table holds the time setup finished.
- `trakt_tokens` and `wanted` hold what a Trakt setup stored.
  Only first-start setup reads them, and confirming setup empties them.

The rest can be rebuilt.
`sessions` only costs a re-login, `titles` is fetched again from TMDB, and `fetch_misses` only lets a search that found nothing run again.
`removed_hashes` keeps a day of removals so the account mirror does not adopt a deleted copy from an older listing.
`matches`, `blacklist`, `upgrade_checks` and `staging` are as `docs/architecture.md` describes.
A genuinely corrupt / damaged `metadata.db` (a bad-header `Io(InvalidData)`, a truncated file, redb's `Corrupted`/`RepairAborted`) is **moved aside** to `<db_path>.corrupt` (or `<db_path>.corrupt.<n>` when that name already exists, so an earlier backup is never clobbered) and recreated rather than crashing the service.
The old file is kept as `<db_path>.corrupt`, but the recreated DB starts without the users, lists, watch state, provenance, selections and blacklist, and with setup unfinished (only the `matches` cache and the `upgrade_checks` cursor regenerate), so this is not lossless.
A truncated file whose intact header records a longer layout makes redb panic inside `Database::create`; `try_open` catches the panic and treats it as corruption.
Authoritative tables added in later phases are migrated, never silently dropped (e.g. v7→v8 rewrites owned records in place to flag `quality.unverified` on those a `selection` entry serves from a non-MKV/MP4 file — engine-acquired copies; pre-existing account-mirror copies have no selection entry and are not flagged retroactively).
A **transient/incompatible** open failure — another instance holding the lock (`DatabaseAlreadyOpen`), a permission/disk I/O error, an intact database in an older `redb` on-disk format (`UpgradeRequired`, e.g. after a `redb` dependency bump), an intact database in a NEWER `redb` on-disk format (redb reports it as `Corrupted("Expected file format version <= N, found M")`, which `db_open_failure` classifies as transient), **or a schema written by a NEWER build of this app** (our stored schema version is ahead of the binary, e.g. after a rollback) — is classified separately (`db_open_failure` / the `try_open` version check) and **fails startup** instead of discarding a possibly-intact database (its authoritative tables, listed above, are not regenerable; the operator rolls the binary forward / backs up / migrates rather than losing them).
The newer-schema case is treated like `UpgradeRequired` — intact-but-unusable, never moved aside.
The test-only constructor `Store::from_database` (`#[cfg(test)]`, behind `Store::in_memory` and the `fail_writes` helpers) refuses it too.
