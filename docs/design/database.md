# Database

## Database is self-healing (but only for genuine corruption)

`Store::open` stamps a schema version and runs forward migrations.
The current schema is v10.
The v8 to v9 step only creates the tables the watchlists and the web UI need, so it needs no migration code: `users`, `sessions`, `ui_settings`, `watchlist`, `list_left`, `leaving`, `watch_state`, `titles`, `fetch_misses` and `removed_hashes`.
The v9 to v10 step makes the torrent the stored record (rules 46 to 55 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`), as "The step from version 9 to version 10" below describes.
A 1.x database has no schema version and holds only `matches`.
It opens as version 0: the migration steps run, though the only tables they clear are ones it does not have, every table is created, the v9 to v10 step carries its identifications, and it is stamped v10 with setup unfinished (`open_keeps_data_from_unversioned_db`).
It gets no saved copy.
A database at schema v1 or later runs the migration steps from its own version up (`Store::run_migrations`), then the v9 to v10 step.
Its owned records become torrents' records, its identifications are carried and its selections are kept (`migrates_v1_db_to_current_preserving_matches`), but the steps empty three tables: `upgrade_checks` (the upgrade cursor) below v6, `blacklist` below v7, and, at v3 and v4, `wanted`, whose rows (the stored Trakt lists, with their watched state and IMDB ids) use a key later builds cannot read.
Opening an older database logs at info "Migrated the database from schema v{old} to v10", or for a 1.x one "The database had no schema version; it is now at schema v10".
The stamp is one-way.
A build from `cb14e0d` (schema v7) on, the last Trakt build at v8 and every v9 build included, refuses to start on a database stamped with a newer schema and leaves the file in place.
Such a build can open the copy the v9 to v10 step saved.
An earlier versioned build, from `533531f` (schema v1) to just before `cb14e0d`, takes such a file for a corrupt one: its `Store::open` moves it to `<db_path>.corrupt` and starts an empty database, since its refusal was only in `Store::from_database`.
1.x reads no version and opens the file as before.
On either kind of database, until setup is finished, the setup gate keeps the service from fetching anything and from removing anything except in two cases that finish work the engine had already begun.
`observe` settles acquisitions that were in flight, deleting a copy it rejects (a dead or stuck one included) without replacing it, and the staging sweep deletes torrents the engine added and never recorded.
A database from a Trakt build can hold both; a 1.x one holds neither.

Authoritative tables hold what exists nowhere else:

- `torrents` and `selection` hold how each torrent arrived, the titles it holds, what each of its files is a copy of and the copy each slot serves.
- `corrections` holds what a person said a release's files are, by the release's hash.
  A row outlives the torrent's record, and only a person removes one.
  It was added without a schema bump: `ensure_schema` creates it on every open, and an older build never opens it.
  A row that does not decode fails its own release: nothing places, serves or fetches that release until the row is repaired, and every other release is read as usual.
- `turned_away` holds the releases an admin turned away, for everything or for one episode, by the release's hash.
  `pick_requests` holds the picks of releases, one per film or episode searched, and `slot_picks` holds the mark of a pick on each slot it filled.
  None of the three expires, and a move to another debrid account keeps them.
  They were added without a schema bump, as `corrections` was.
  A `turned_away` row that does not decode refuses its release for everything.
- `kept_files` holds the files an admin keeps whatever their languages are, by the release's hash and the file's path.
  A row outlives the torrent's record, and a move to another debrid account keeps it.
  It was added without a schema bump, as `corrections` was.
  A row that does not decode still keeps its file.
- `users` holds the accounts.
- `watchlist`, `list_left` and `leaving` hold who lists what, what left each list and when each unlisted title started leaving.
- `watch_state` holds what each user has watched, which Jellyfin stops reporting once a title leaves the library.
- `ui_settings` holds the settings record, the setup draft, the designated user, the webhook secret, the times a language setting and the points last changed (`languages_changed_at`, `points_changed_at`), two copies of the record's points (`points_kept`, which survives a build that does not know them, and `points_kept_with_the_sound`, which survives one that does not know those of the sound), and the `stall_timeout_raised` row, which records the stall timeout's one raise (`docs/modules/settings.md`), and the `meta` table holds the time setup finished.
  The settings record holds every setting but the six that stay in the environment, so losing it loses them (`docs/modules/settings.md`).
  It is stored as text, not encrypted (rule 29 of the settings design), so `metadata.db` and every copy or backup of it carry the provider token, the TMDB key, the Jellyfin key, the release search address, which can hold the provider token, and the proxy address, which can hold a user name and a password.
  The copy the v9 to v10 step saves carries them too.

The rest can be rebuilt.
`sessions` only costs a re-login, and `fetch_misses` only lets a search that found nothing run again.
`episode_plans` holds what the episode monitor last planned to fetch for each listed show, and its next run writes it again.
`numbering` holds each show's translation between the search's episode numbers and TMDB's, and the reconcile job reads a show with no row again.
It was added without a schema bump too.
`file_languages` holds the sound and subtitle languages read from each file, with the picture and the format and channels of the sound, also added without a schema bump; a file with no row, or whose row does not decode, counts as unread.
`titles` is fetched again from TMDB, except an IMDB id an earlier build's setup imported from a Trakt row: a refresh keeps a stored IMDB id when TMDB returns none (`titles::fetch_record`), the daily prune keeps a record that holds one, and losing the table loses such an id.
`removed_hashes` keeps a day of removals so the account mirror does not adopt a deleted copy from an older listing.
`stuck_since` keeps since when each unfinished torrent has been stuck, so a restart does not start the time again; losing it starts every stuck torrent's time again from the next listing.
It was added without a schema bump, like `staging`: `ensure_schema` creates it on every open, and an older build never opens it.
`torrent_infos`, `blacklist`, `upgrade_checks` and `staging` are as `docs/architecture.md` describes.

A genuinely corrupt / damaged `metadata.db` (a bad-header `Io(InvalidData)`, a truncated file, redb's `Corrupted`/`RepairAborted`) is **moved aside** to `<db_path>.corrupt` (or `<db_path>.corrupt.<n>` when that name already exists, so an earlier backup is never clobbered) and recreated rather than crashing the service.
The old file is kept as `<db_path>.corrupt`, but the recreated DB starts without the users, lists, watch state, the torrents' records, corrections, turned-away releases, picks, kept files, readings, selections and blacklist, and with setup unfinished (only the `torrent_infos` cache and the `upgrade_checks` cursor regenerate), so this is not lossless.
Its settings record is seeded from the environment again at that start, and the file moved aside can still hold the old record, with the tokens, keys and addresses listed above.
A truncated file whose intact header records a longer layout makes redb panic inside `Database::create`; `try_open` catches the panic and treats it as corruption.
Authoritative tables added in later phases are migrated, never silently dropped (e.g. v7→v8 rewrites owned records in place to flag `quality.unverified` on those a `selection` entry serves from a non-MKV/MP4 file — engine-acquired copies; pre-existing account-mirror copies have no selection entry and are not flagged retroactively).
A **transient/incompatible** open failure — another instance holding the lock (`DatabaseAlreadyOpen`), a permission/disk I/O error, an intact database in an older `redb` on-disk format (`UpgradeRequired`, e.g. after a `redb` dependency bump), an intact database in a NEWER `redb` on-disk format (redb reports it as `Corrupted("Expected file format version <= N, found M")`, which `db_open_failure` classifies as transient), **or a schema written by a NEWER build of this app** (our stored schema version is ahead of the binary, e.g. after a rollback) — is classified separately (`db_open_failure` / the `try_open` version check) and **fails startup** instead of discarding a possibly-intact database (its authoritative tables, listed above, are not regenerable; the operator rolls the binary forward / backs up / migrates rather than losing them).
The newer-schema case is treated like `UpgradeRequired` — intact-but-unusable, never moved aside.
A failure of the v9 to v10 step also fails startup, whatever redb calls the error, even `Corrupted` (ruling 20): the step's error is kept apart from every other (`SchemaError::Step`), so the file is never moved aside for it and no empty database is made (`an_error_inside_the_step_is_never_taken_for_a_damaged_file`).
Once the database is open, a settings record that cannot be read (a read error, or a row that does not decode as settings) also fails startup and is left as it is, since seeding a new record from the environment would replace the settings it holds (`settings::load_or_seed`).
A `numbering` table that cannot be read fails startup in the same way, while a row of it that does not decode is logged and its show read again.
A database with no settings record gets one from the environment at that start.
The test-only constructor `Store::from_database` (`#[cfg(test)]`, behind `Store::in_memory` and the `fail_writes` helpers) refuses it too.

## The step from version 9 to version 10

The step runs inside the write transaction that stamps version 10 (`Store::convert_v9`), so it converts everything or nothing.
After a crash at any point the file opens as version 9 and the step runs again from the start (`a_step_cut_short_leaves_a_version_9_file`).
A failure inside the step, a row or table it cannot read included, fails start-up and leaves the file at the version it held (ruling 20, `a_table_the_step_cannot_read_fails_the_start_and_keeps_the_file`).
The error says the database could not be converted, that it is left as it was, and that the saved copy is beside it, and it names no path, since `DB_PATH` can hold what its owner would not share.
For a file at version 1 to 7 it says instead that the file keeps its version with what the older migration steps changed, since those commit before the step and a later start makes the same changes again (`a_failed_step_says_whether_the_older_steps_changed_the_file`).
It names the copy with `.v<N>` added as the one from before those steps, and says that a copy with a number after it was saved after them: from the second failed start on, the file the older steps changed differs from that copy and is saved as `.v<N>.1`, the highest number (`a_second_failed_start_points_at_the_copy_from_before_the_older_steps`).
The step's summary ("the v10 step recorded ... owned torrent(s)") is logged only once the stamp has committed (`a_step_that_fails_once_it_has_run_leaves_the_old_tables`).

Before the step writes anything, `Store::open` closes a file at version 1 to 9, copies it beside itself as `<db_path>.v<N>`, where N is the version the file held, and opens it again (rule 47).
On the owner's database that is `metadata.db.v9`.
Each copy is written as `<name>.tmp`, synced and then renamed.
A copy an earlier attempt saved is kept as it is (`a_copy_from_an_earlier_attempt_is_kept`).
When the file's rows differ from the newest copy's, the file is saved too, under the next number: `<db_path>.v<N>.1`, then `.2`, so the copy with the highest number is the newest (ruling 19, `a_file_that_changed_since_the_copy_is_saved_beside_it`, `a_second_changed_file_is_saved_as_the_next_copy`).
That covers a start that failed, a return to the version 9 build for a while, and then this build again.
The comparison reads the tables and rows of both files, each opened read-only, and not their bytes.
redb rewrites a file's header whenever it opens and closes it, so a file only opened since its copy was saved differs byte for byte, and a byte comparison would save one more copy at every start that failed, which a restart loop would repeat until the disk is full.
A file whose rows are the newest copy's is not saved again, and a copy that cannot be read as a database counts as different.
That includes a copy cut short, on which redb panics as it opens it, and one with damaged pages, on which it panics while the tables are read; the panic is caught, a warn names the copy by its suffix and says the file is saved again beside it, and the copy is only read (`a_saved_copy_cut_short_counts_as_different`, `a_saved_copy_that_panics_while_read_counts_as_different`).
A panic while the file itself is read is not caught there, since it is not a copy's fault.
When a copy cannot be made, a name in the way included, start-up fails and the file is left as it was (`when_the_copy_cannot_be_made_the_start_fails_and_the_file_is_untouched`).
The error names what stopped the copy: the copy it could not write, which is the next numbered one when earlier copies are there (`a_numbered_copy_that_cannot_be_written_is_named_in_the_error`), the name taken by something that is not a file, which can be any copy's name, or the range of names when every one is taken.
Nothing deletes a copy, and the README says when they can go.
A new database gets no copy (`a_new_database_starts_at_version_10_with_no_copy`), and neither does one opened through the test-only `Store::from_database` or in memory, which still get the step.

The step reads each row in its version 9 shape, through the functions of `schema_v10.rs` (`migrates_a_v9_file_to_torrent_records`):

- Each cached listing of `matches` goes to `torrent_infos` under its torrent id, without its identification.
- Each `owned_hashes` row becomes the `TorrentRecord` of its torrent in `torrents` (rule 48).
  It is recorded as fetched when its provenance holds a `Watchlist` or an `InProgress` entry or its hash has an `authoritative_ids` row, and as added directly otherwise, a `Manual` row included.
- Its files are placed from the cached listing of its hash as version 9 showed them, so the tree is the same after the step (rule 49).
  When two cached listings share the hash, the one that lists a video file that can be shown is used (`when_two_cached_listings_share_a_hash_the_one_that_lists_a_video_is_used`).
- A record whose torrent has no cached listing, or lists no video file, and a film's record whose torrent holds several films, keep the title and episodes the row named with their files unread, and the scan places them later (rule 50).
- A stored identification with no owned record is carried as the record of a torrent that is only shown, or of one that holds no title when it was unmatched, so the torrent stays in the tree.
- An identification the account mirror would refuse is left out, while its listing still goes to `torrent_infos` (ruling 16): one whose torrent lists no video file, one whose hash has an open staging intent, and one whose hash the reconcile job removed within the listing's lag (`upgrade::STAGING_LISTING_LAG_SECS`) of the step, a removal mark counted as `tasks::record_mirror_owned` counts one against the time of its listing.
  The scan and the staging sweep then deal with such a torrent as they do today, so a cancelled job's torrent is still found unrecorded and deleted, a torrent DMM has just removed is not put back on a list, and one whose files come back is recorded as a fresh direct add.
- A film's `selection` slot that names a file other than the film's copy in its torrent is rewritten to name the copy (rule 51).
- A list entry whose origin is `Trakt` becomes one from `Setup`, and the `Trakt` origin goes (rule 53).
- The `MoviePack` rows of `blacklist` are deleted (rule 54).
- A stored account move gives each waiting release an `origin` in place of its `provenance` (rule 55).
  A stored move the step cannot convert is left as it is, with a warn that says how version 10 reads it (`a_stored_move_the_step_cannot_convert_is_logged_with_how_it_reads`).
  If it still decodes as a move, version 10 ignores the unknown `provenance` key and every waiting release takes the default origin, so it reads as added directly; if it does not, it reads as no move.
- `owned_hashes`, `authoritative_ids`, `matches`, `trakt_tokens` and `wanted` are deleted (rules 52 and 53).

A row that does not decode is left out, as version 9 could not read it either, and is logged at warn by its key alone (`a_row_that_does_not_decode_is_left_out_and_the_rest_is_converted`).
A `selection` row that does not decode is left as it is and logged the same way.

## Stored types and the schema version

The rule below covers the rows stored as JSON records: the torrent's record of `torrents.rs`, those of the record types in `store.rs`, `watchlist.rs`, `users.rs`, `watch_state.rs` and `titles.rs`, the setup draft (`setup.rs`, under a `ui_settings` key), the settings record (`settings.rs`, under another), the state of an account move (`account_move.rs`, under a third), the `torrent_infos` rows, each a `TorrentInfo` (`rd_client.rs`), the `stuck_since` rows, each an `unfinished::StuckSince`, the `corrections` rows, each a list of `corrections::Correction`, the `turned_away` rows, each a `turned_away::TurnedAwayRow`, the `pick_requests` and `slot_picks` rows, each a `picking::PickRequest` or a `picking::SlotPick`, the `file_languages` and `kept_files` rows, each a `languages::Reading` or a `languages::Keep`, and the `numbering` rows, each a `numbering::NumberingRow`.
Every field of the settings record has a default and it holds no enum, so a new setting is a new field and needs no version step.
`leaving`, `removed_hashes`, `upgrade_checks` and `meta` hold integers, and the other `ui_settings` values are plain strings, so it does not reach them.
A new enum variant, or a new field without `#[serde(default)]`, in a stored type raises the schema version, as the comment above the stored types in `store.rs` says.
The two break different builds.
An earlier build cannot read a row that holds a variant it does not know, so a rollback past the change would leave rows it skips or fails on.
The build that adds a required field cannot read the rows written before it, so it needs a migration step that writes the field.
A watch-state row or a fetch-miss row this build cannot decode is written over with a warn naming its key (`Store::merge_watch`, `Store::record_fetch_miss`, `Store::record_no_imdb_id`), and `commit_setup` does the same for a title or watch row, so one bad row cannot stop a user's sync, a slot's back-off or setup for good.
