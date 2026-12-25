# Account mirror

## Account mirror = owned

The scan tick places the files of every complete torrent of the listing (`placing::place_torrent`, rule 9 of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`).
The scan loop's `record_mirror_owned` then records each present torrent that has no record and whose files the tick placed as a **`Verified` torrent added directly** (`Origin::AddedDirectly`).
The record holds every title a file of the torrent is placed on or beside (rule 5), so a hand-added set of three films is one record that holds the three, and a torrent of which no file could be placed is recorded with no title (rule 7).
A show's episodes are the ones its files are placed on.
Each copy has the quality of its own file (rule 4, `mirror_quality` → `QualitySummary::of`), read from the file's name with any axis it leaves untagged filled from the torrent name, and `cached: true` since the torrent is present, so the copy is comparable on the dedup, upgrade and consolidation paths.
A show none of whose files is placed on an episode takes the quality of the largest file placed beside it.
An axis neither name tags is recorded as 0 (**unknown, the lowest quality** at its resolution, so a known cached release of at least as many points that passes the probe may replace it once its file was read), and a file **of a resolution on "Never" keeps its real resolution**, so it counts as one of a ruled-out kind.
The mirror records nothing for a hash with an open staging intent (an upgrade candidate or an acquisition being added, or cut off mid-add), or for a hash the reconcile job, a fetch, dedup or `observe` removed after the listing was fetched or at most 10 minutes before it (`listing_at <= removed_at + MIRROR_REMOVAL_LAG_SECS`, since the provider's listing can lag a delete).
The scan does not place such a removed torrent afresh either: it is shown only while the scan remembers its placements.
Nor does the mirror record a torrent whose cached info lists no emittable video file (a lapsed TorBox entry, one listed with `files: null`, an archive-only torrent), which it records once the files are back and placed, or a torrent whose placing a TMDB outage cut short, which it records once the files are placed.
The same holds for a torrent the tick did not place because it could not read the corrections, or because a correction waits for the size of a file of its name (`docs/modules/tasks.md`).
A correction can change a record's origin (rule 17 of `docs/superpowers/specs/2026-12-13-re-match-design.md`, ruling 14 of its plan, `docs/modules/correcting.md`).
A copy DMM fetched that a correction leaves without what it was fetched for becomes added directly, and the corrections row keeps that DMM had fetched it.
A later correction or an undo that leaves the copy holding its stored `fetched_for` again makes it fetched again.
This holds for a record the mirror adopted, as added directly, after DMM forgot the release, since the row outlives the record: the next correction of any of its files can turn it back into a fetched copy.
A hash the engine has blacklisted for ANY title (hash-wide, `all_blacklisted_hashes`) is recorded as only shown (`shown_only`, rule 7): the tree shows it, and it counts for nothing, so no rule fetches less because of it and none removes it.
Once its blacklisting has lapsed the mirror makes it count, and its titles go on a list as a new record's do.
It then counts as added at that moment, and each copy with no quality takes its own file's, as a new record's does, so the dedup of the same scan tick does not rank it lowest or judge its titles inside the idle window.
A record that is only shown never starts to count while its hash has an open staging intent, so a torrent being staged or acquired is not taken up meanwhile, nor while its hash has a removal mark within the listing's lag.
No stager adds a hash that has such a record: the upgrade pass and an account move stage no hash that has any record, and a fetch adds a hash under no record but a lapsed copy of the title it fetches.
So the staging sweep can take a hash with any record as recorded, and close an abandoned intent over it without deleting anything: no add cut off before its record can hide behind a record that is only shown, and the torrent it keeps is one the account already held.
One that DMM fetched starts to count as it is, still `Pending` for `observe` to check, and its titles go on no list (rule 27).
A record added directly that is only shown is forgotten, store-only, once its torrent has left the listing, as any record added directly is (the daily absent-record reaper, `docs/modules/tasks.md`).
An existing `Verified` mirror record that counts is reaped as a phantom, store-only, with its selection slots, whatever titles it holds, only when it is no newer than its hash's newest non-"Dead" blacklist entry: see `docs/modules/tasks.md`.
Older mirror records stored `None` for the first two cases.
`backfill_owned_quality` reads such a copy's quality again from its file names on every scan and every upgrade tick: a copy still at `None`, or one whose untagged resolution or source tier its file name now tags (`Store::set_copy_qualities_if`, a compare-and-set on each file).
A record whose files are read is read file by file, each copy from its own file, so the other films of a set keep their qualities; one whose files are unread is read from its torrent's largest video file (`Store::set_unread_quality_if`).
It fills a copy with no quality whatever its torrent's origin, and heals only a copy added directly: a copy DMM fetched keeps the quality of its release.
A quality of either that holds no codec and no picture takes those its names state, one that holds no format of sound and no channels takes those, and nothing else of it changes.
An older record of a torrent that lists no video file, which the step to schema v10 carried over with its files unread and with no episodes and no quality, is dropped by the mirror pass instead.
A record whose files are read keeps its placements when its list comes back with no video file (rule 16).
A recorded quality is flagged `unverified` iff its file isn't `.mkv`/`.mp4` (a mirrored MKV/MP4 has not been probed either, but is assumed fine until the reading job has read its tracks, `docs/modules/language_check.md`; flagging it would churn the whole library) — set when the mirror record (or a backfilled quality) is created, so it covers mirror copies recorded from schema v8 on; a pre-existing mirror copy that already had a quality is **not** flagged retroactively (it has no `selection` entry for the v8 migration to find, and `record_mirror_owned` only fills a missing quality or heals an axis it left untagged, never otherwise rewrites one).
Each title's IMDB id is resolved from TMDB `external_ids`, cached per title and best-effort; an id lost to a transient failure is filled by the daily `backfill_missing_imdb_ids`.
That backfill looks each title up once and writes the id to every record that holds the title, so each film of a set gets its own.
This makes the reconciler/episode-monitor aware of the user's **pre-existing library**, so a title on a user's list that is already present is **not re-acquired as a duplicate**, and a pre-existing season pack reports its episodes as owned (no per-episode `monitor_episodes` churn).
A record added directly is owned like an engine-acquired title, apart from the protections below and the waiting for the designated user, and it is eligible for the daily quality-upgrade and consolidation path (the replacement of an upgraded mirror copy is recorded as fetched).
It is idempotent and non-destructive — an engine-owned or already-mirrored hash is never clobbered.
It trusts the placing: a file placed on the wrong title is recorded as a copy of that title, with its TMDB and IMDB ids, so the upgrade engine replaces and prunes it as that title (the film pass never looks at what a copy holds) and dedup groups it with real copies, and nothing places a placed file again (rule 16).
README warns operators to check a new deployment's library with `UPGRADE_INTERVAL_SECS=0` first.
A real guard needs a stored identification confidence or a per-title override; re-running `validate_title` on the owned file name would only repeat the wrong match.
`observe`'s reap of a dead or stuck torrent leaves in place only a torrent nothing of which could be searched for again, for want of an **IMDB id** (can't re-scrape → leave for on-read repair): for a mirror copy, one none of whose titles has one.
It fetches nothing at once for a settled mirror copy it reaps, since that was fetched for no title; it wakes the reconcile job and the episode monitor, which fetch the titles the copy held that are on a list (rule 38).
Every title a torrent the mirror records brings into the library goes on one user's list (rule 26), so a hand-added set of 24 films makes 24 entries.
`watchlist::assign_direct_adds` gives each to the designated user, chosen on the users page and by default the first admin, with origin `DirectAdd`, unless the title is already on a list or is leaving.
Another copy of a title already in the library changes no list.
A title of a fetched torrent's record goes on no list this way (rule 27).
Until first-start setup is finished it assigns nothing.

The watchlist lifecycle removes a torrent the user added like any torrent DMM fetched.
Once a title it holds has been on no list for `REMOVAL_DELAY_SECS`, the reconcile job removes the torrent whole, provided no title it holds is kept: on a list, still in its delay, or waiting for the designated user (`keeping::list_rule_removals`, `tasks::plan_reconcile_ops`, through the idle-gated `execute_remove`).
A title on any list is never removed by the lifecycle, however much of it anyone has watched, and neither is a torrent that holds one.
Every title a hand-added torrent holds goes on the designated user's list, so a hand-added set of films stays while any of its films is listed.
A torrent in the account whose files DMM has not read yet is not removed.
Nor is a set DMM could not split (ruling 23 of the torrent-holds-files plan, `keeping::is_unsplit_set`): a torrent added directly that DMM reads as one film, with another video file of 700 MB or more, beside the film or beside nothing, that is a copy of nothing and whose name is not the film's own title and year.
DMM splits a torrent only when its file names tell its titles apart, so a hand-added torrent of several films whose names carry no year, or of an undated film and a smaller dated one, is read this way, and DMM never removes it, by the list rule, by dedup or by an upgrade; only `observe`'s reap removes one the debrid service reports dead, or that has been stuck for `STALL_TIMEOUT_SECS`, as it does any such torrent.
A hand-added torrent keeps this protection when it holds, beside its film, a feature-length video (700 MB or more) whose name is not TMDB's title with TMDB's year for the film, since DMM cannot tell such a file from another film; a second cut named with that title and year does not (`docs/design/watchlists.md`, rule 8, gives how wide this errs).
An account move asks the new account only for a torrent that holds a title on a list or one waiting for the designated user, so a set that keeps only a film past its delay stays behind in the old account.
A copy version 9 recorded with `Manual` provenance became one added directly at the step to schema v10, so it is removed with its title as well, and dedup, the upgrade engine and setup treat it like any other copy.
`docs/design/watchlists.md` has the rules.
A mirror copy can also be removed by the duplicate-dedup pass, where it competes on quality like any engine copy unless its torrent holds a file DMM could not place (rule 31 of the torrent-holds-files design) or is a set DMM could not split, and where a file read with the wrong sound makes it redundant only once that reading is a day old (ruling AJ of the unread-files plan), by the upgrade engine superseding it with a better release, and by `observe`'s reap of a dead or stuck torrent (`fail_and_reacquire`, not idle-gated since the torrent can't be streamed; nothing is fetched at once for a mirror copy, and the jobs the reap wakes fetch its listed titles).
A dead torrent is one Real-Debrid reports in an error state, and a stuck one is a torrent, on either service, that has not finished and of which nothing has arrived for `STALL_TIMEOUT_SECS`, 24 hours by default (`docs/design/acquisition.md`).

## A move to another debrid account

A move forgets every torrent's record, mirror and engine alike, with its selection slots, together with the cached listings, the open staging intents and the removal marks, in one transaction (`Store::begin_account_move`, `docs/modules/account_move.md`); nothing in the old account is deleted.
The scans of the new account then mirror what it already holds that the move does not wait for, as copies added to the library directly, with `Origin::AddedDirectly` (rule 34).
A torrent the move asks the new account for is recorded `Pending` with the record it had: how it arrived, its titles, and its files with their placements and qualities (rule 45 of the torrent-holds-files design).
So is one DMM fetched that the new account already holds, as after a move back to the old account, with no add, and the mirror records nothing the move still waits for, so a set DMM fetched comes back as DMM's and the films that only came along in it go on no list.
One added directly that the new account already holds gets no record from the move: the move counts it as brought over, and the mirror takes it up as added directly and unchecked, as before the move, since a failed check would delete the user's own copy.
So a torrent added directly that the move adds to the new account is still recorded as added directly once `observe` settles it, and a set comes over once, whatever it holds (rule 43).
Its files are named as the new account lists them, matched by path, else by name and size, since Real-Debrid and TorBox list one torrent's files under different paths (ruling 25).
The languages read from its files (`file_languages`) and the files an admin keeps (`kept_files`) are kept by the move and named the same way (`Store::name_languages_as_listed`).
The mirror does so for a torrent it takes up, before it writes the record (`the_mirror_names_the_kept_files_of_a_torrent_it_records_as_listed`).
It leaves one whose kept files cannot be named for a later pass, since it records a torrent only once (`the_mirror_leaves_a_torrent_whose_kept_files_cannot_be_named_for_the_next_pass`).
A torrent that holds a title waiting for the designated user, on no list and with no leaving time when the move started, is asked for too, and that title starts no leaving time, so the list maintenance gives it to the designated user as it would have before the move (`docs/modules/account_move.md`).
`observe` checks a torrent added directly by the largest copy of the first title it holds that is on a list (decision 5), which a mirror copy never was, and a release it rejects is deleted in the new account and given up.
One whose files are read and that has no such copy, such as a season pack whose files name no episode, is brought over unchecked: once the new account holds all of it, `observe` marks it `Verified` with the quality of its copy unchecked.
While it is `Pending`, dedup never removes it (`tasks::plan_dedup` judges only `Verified` copies), and the absent-record reaper never forgets it (`tasks::absent_mirror_records_to_reap` reaps only `Verified` records), however long the new account's listing lags the add.
The mirror does not read the releases an admin turned away, and takes such a torrent in as any other.
The move reads them per title and episode, and gives up a release turned away for every slot it would fill only when another checked copy that the new account lists fills each of those slots (rule 30 of the releases design, `docs/modules/account_move.md`).
