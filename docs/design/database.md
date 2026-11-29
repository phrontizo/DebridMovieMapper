# Database

## Database is self-healing (but only for genuine corruption)

`Store::open` stamps a schema version and runs forward migrations.
The current schema is v9.
The v8 to v9 step only creates the tables the watchlists and the web UI need, so it needs no migration code: `users`, `sessions`, `ui_settings`, `watchlist`, `list_left`, `leaving`, `watch_state`, `titles`, `fetch_misses` and `removed_hashes`.
A 1.x database has no schema version and holds only `matches`.
It opens as version 0: the migration steps run, though the only tables they clear are ones it does not have, every table is created, its identifications are kept, and it is stamped v9 with setup unfinished (`open_keeps_data_from_unversioned_db`).
A database at schema v1 or later runs the migration steps from its own version up (`Store::run_migrations`) and keeps its data (`migrates_v1_db_to_current_preserving_matches`).
Opening an older database logs at info "Migrated the database from schema v{old} to v9", or for a 1.x one "The database had no schema version; it is now at schema v9".
Every earlier build that records a schema version refuses a database stamped with a newer one, so the stamp is one-way; 1.x reads no version and opens the file as before.
The setup gate keeps the service from fetching and removing on either until setup is finished.

Authoritative tables hold what exists nowhere else:

- `owned_hashes`, `authoritative_ids` and `selection` hold provenance, identifications the engine chose and the copy each slot serves.
- `users` holds the accounts.
- `watchlist`, `list_left` and `leaving` hold who lists what, what left each list and when each unlisted title started leaving.
- `watch_state` holds what each user has watched, which Jellyfin stops reporting once a title leaves the library.
- `ui_settings` holds the setup draft, the designated user and the webhook secret, and the `meta` table holds the time setup finished.
- `trakt_tokens` and `wanted` hold what a Trakt setup stored.
  Only first-start setup reads them, and confirming setup empties them.

The rest can be rebuilt.
`sessions` only costs a re-login, and `fetch_misses` only lets a search that found nothing run again.
`titles` is fetched again from TMDB, except an IMDB id setup imported from a Trakt row: a refresh keeps a stored IMDB id when TMDB returns none (`titles::fetch_record`), the daily prune keeps a record that holds one, and losing the table loses such an id.
`removed_hashes` keeps a day of removals so the account mirror does not adopt a deleted copy from an older listing.
`matches`, `blacklist`, `upgrade_checks` and `staging` are as `docs/architecture.md` describes.

A genuinely corrupt / damaged `metadata.db` (a bad-header `Io(InvalidData)`, a truncated file, redb's `Corrupted`/`RepairAborted`) is **moved aside** to `<db_path>.corrupt` (or `<db_path>.corrupt.<n>` when that name already exists, so an earlier backup is never clobbered) and recreated rather than crashing the service.
The old file is kept as `<db_path>.corrupt`, but the recreated DB starts without the users, lists, watch state, provenance, selections and blacklist, and with setup unfinished (only the `matches` cache and the `upgrade_checks` cursor regenerate), so this is not lossless.
A truncated file whose intact header records a longer layout makes redb panic inside `Database::create`; `try_open` catches the panic and treats it as corruption.
Authoritative tables added in later phases are migrated, never silently dropped (e.g. v7→v8 rewrites owned records in place to flag `quality.unverified` on those a `selection` entry serves from a non-MKV/MP4 file — engine-acquired copies; pre-existing account-mirror copies have no selection entry and are not flagged retroactively).
A **transient/incompatible** open failure — another instance holding the lock (`DatabaseAlreadyOpen`), a permission/disk I/O error, an intact database in an older `redb` on-disk format (`UpgradeRequired`, e.g. after a `redb` dependency bump), an intact database in a NEWER `redb` on-disk format (redb reports it as `Corrupted("Expected file format version <= N, found M")`, which `db_open_failure` classifies as transient), **or a schema written by a NEWER build of this app** (our stored schema version is ahead of the binary, e.g. after a rollback) — is classified separately (`db_open_failure` / the `try_open` version check) and **fails startup** instead of discarding a possibly-intact database (its authoritative tables, listed above, are not regenerable; the operator rolls the binary forward / backs up / migrates rather than losing them).
The newer-schema case is treated like `UpgradeRequired` — intact-but-unusable, never moved aside.
The test-only constructor `Store::from_database` (`#[cfg(test)]`, behind `Store::in_memory` and the `fail_writes` helpers) refuses it too.

## Stored types and the schema version

Every row is a JSON record of a type in `store.rs`, `watchlist.rs`, `users.rs`, `setup.rs`, `watch_state.rs` or `titles.rs`.
A new enum variant, or a new field without `#[serde(default)]`, in a stored type raises the schema version, as the comment above the stored types in `store.rs` says.
The two break different builds.
An earlier build cannot read a row that holds a variant it does not know, so a rollback past the change would leave rows it skips or fails on.
The build that adds a required field cannot read the rows written before it, so it needs a migration step that writes the field.
A watch-state row or a fetch-miss row this build cannot decode is written over with a warn naming its key (`Store::merge_watch`, `Store::record_fetch_miss`), and `commit_setup` does the same for a title or watch row, so one bad row cannot stop a user's sync, a slot's back-off or setup for good.
