# `picking.rs`

A pick: an admin's choice of a release for a film or an episode.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md`.
This module holds the stored types of a pick, which the store keeps in its `pick_requests` and `slot_picks` tables (`store.md`), and the pick job, which fetches, checks and swaps in a release an admin picked.

## A request

A `PickRequest` is the pick as the title page records it (rule 10).
It holds the `PickScope`, the release's hash in lower case, what the release holds (`release::Holds`), the hashes ranked above it in the list it was picked from, the admin's id and name, the time, its `PickState`, and `fetch_retakes`, the times the job fetched it again after its copy went (below).
`fetch_retakes` is `#[serde(default)]`, so a request stored before it existed reads with none (`a_request_stored_without_a_count_reads_with_none`).
`check_put_off_at`, also `#[serde(default)]`, is when the request was first put off (below).
`over_the_cap`, also `#[serde(default)]`, says the admin picked the release above the resolution cap ("Pick anyway", rule 19 of the numbering design, `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`); a request stored before it existed is a plain pick (`a_stored_pick_without_the_field_is_plain`).
A pick of a release of a ruled-out kind is stored as a plain pick, since whether a kind is ruled out is asked each time it matters.
A `PickScope` is the title (`torrents::TitleRef`) and, for a show, the episode searched.
`key` gives its key in `pick_requests`: `m|<id>` for a film, and `s|<id>|<season>|<episode>` for an episode.
There is one request per key.

`PickState` says how far the pick has got (rule 21).
`Waiting` is recorded and not yet added.
`Fetching { since }` is added and not yet ready at the debrid service.
`Checking` is ready and being checked.
`Passed { slot_files }` passed its checks and holds the slots it fills, each with its file's path, for the swap.
`Failed { reason, at }` failed, with the blacklist's reason.
`in_flight` is true for `Fetching`, `Checking` and `Passed`: while a request of a scope is in flight, `Store::put_pick_request` refuses another pick of that scope, and a waiting or failed request is replaced.

## A slot's mark

A `SlotPick` is the mark of a pick on one slot it filled (rule 16): the picked release's hash, the releases passed over for that slot, the admin's id, the time, and `over_the_cap` (`#[serde(default)]`), copied from the request.
A copy whose live mark has `over_the_cap` is a stopgap while it is above the cap (`upgrade::is_stopgap`).
The upgrade engine replaces it with a release within the cap of no ruled-out kind that the pick did not pass over (`upgrade.md`), and does the same with a picked copy whose file is of a kind that is ruled out now, which is no stopgap.
Dedup and the repoint keep either in its slot as any pick (rule 21 of the numbering design, `dedup_keeps_a_stopgap_in_its_slot`, `the_repoint_keeps_a_stopgap_in_its_slot`).
`slot_picks` keeps it under the slot's key.
It is live while the slot's `selection` row names its hash.
A mark without `over_the_cap` goes when DMM gives the slot another release.
One with it sleeps when that happens and the picked copy stays in the account: it holds nothing, and it is live again once the slot comes back to the copy (rule 20 as changed on 23 December 2026, ruling 158 of the points plan).
Either goes when its release's record goes, when another release is picked for the slot, or when a correction takes the release's own file off the film or episode.
What a move to another debrid account does to it is in `store.md`.

## Asking for a pick

`request(app, req)` records the pick and wakes the pick job (`AppState::pick_nudge`), and answers at once (rule 10).
It answers `InFlight`, with nothing written, while the scope's request is on its way (decision 7, `a_new_pick_while_one_is_fetched_is_refused`), and `SetupNotFinished` when it is recorded before first-start setup is finished: the job takes it up once setup is done (rule 34, `a_request_before_setup_waits`).
The title page's pick (`ui/pages/releases.rs`) calls `request`.

## Who a pick may be made for

`may_pick(key, lists, records)` says whether a pick may be made for a title (rules 20 and 32, ruling 25).
It may when someone lists the title, or when the library holds the title as its own and the title is not leaving, so that it waits for the designated user (`keeping::waiting_for_the_designated_user`).
Otherwise it answers why not: `Leaving`, `CameAlong` for a title that only came along inside a release DMM fetched for another, or `NobodyLists`.
A pick for any other title would be fetched for a title DMM is not keeping, and its copy would then put the title on the designated user's list.
The title page offers and accepts a pick only where `may_pick` allows one, and the job asks it again when it takes a request up (below).

## The pick job

`run_once` is the pick job (decision 19).
The scheduler runs it every `WATCHLIST_SYNC_INTERVAL_SECS` and at once on `AppState::pick_nudge`, which `request` sends, `observe` sends once a pick's copy passed, and the reconcile job sends at the end of each run, however the run ended (`scheduler.md`).
It does nothing until first-start setup is finished, or while the debrid service or the TMDB key is missing (`Connections::ready_to_run`).
Each run reads the requests and the configuration once, and takes each request a step on under that configuration (`a_run_keeps_the_configuration_it_started_with`).

A failed request stays seven days, for the title page to say why, and the job then drops it (decision 18, `a_failed_pick_older_than_seven_days_is_dropped`).
A request found `Checking`, or `Fetching` with no record and no staging intent, was left by a process that stopped mid-pick: it waits again and is taken up in the same run (`a_pick_a_stopped_process_left_on_its_way_is_taken_up_again`).
If its release has been blacklisted for the title since, it fails with that entry's reason instead (`a_pick_left_on_its_way_whose_release_was_blacklisted_since_fails_with_that_reason`).
A `Fetching` request with no record waits while a staging intent is open on its hash.
Each time a `Fetching` request goes back to waiting this way, `Store::put_pick_back` counts it in `fetch_retakes`, and the third time it would go back it fails with `Gone` instead, so a copy that keeps going is fetched again at most twice (ruling 21, `a_pick_whose_copy_keeps_going_is_fetched_again_twice_then_fails`).
`put_pick_back` also clears `check_put_off_at`, since the copy fetched next is a new one, and its put-offs count afresh (ruling 29, `a_pick_fetched_again_starts_its_put_off_afresh`).

Every run takes each `Fetching` request on from its release's record, so no request is left to `observe` alone (ruling 16).
A copy still `Pending` waits for `observe`.
A settled copy of the title is taken on as a release the account holds is (below), whether `observe` passed it as a pick, settled it as a plain copy because it read the picks before the request was `Fetching`, or could not write the pass (`a_pick_observe_settled_as_a_plain_copy_is_swapped_in_on_the_next_run`, `a_pick_whose_pass_could_not_be_noted_is_swapped_in_on_the_next_run`).
A record that is no copy of the title fails the request with `NotACopy`.

A waiting request is first checked against `may_pick` again, from the lists and every record read whole (rule 32, ruling 29).
A title that started leaving since the pick, or that DMM no longer keeps, fails the request with `NotListed`, with nothing fetched (`a_pick_of_a_title_that_started_leaving_fails_when_it_is_taken_up`).
A read of the lists or the records that fails leaves the request waiting, so an unread library is not taken for an empty one (`a_pick_waits_while_the_records_cannot_be_read`).
Then the request is searched for again (decision 5), through the scraper's own limiter and outside `FETCH_BUDGET_PER_RUN`.
The search is built from a copy the library holds of the title, else from TMDB as a fetch builds it, for the episode searched.
A title TMDB gives no IMDB id cannot be searched, and fails with `NoImdbId` (`a_pick_of_a_title_with_no_imdb_id_says_its_details_are_incomplete`).
A release the search no longer has, or drops with a hard filter other than a ruled-out kind, fails with `NotOffered` (`a_release_the_search_no_longer_offers_fails_the_pick`, `a_plain_pick_never_takes_a_filtered_release`).
A kind an admin ruled out drops no pick, whether it was ruled out before the pick or since (`the_job_takes_a_picked_release_of_a_ruled_out_kind`), nor does one the file turns out to be of (planning decision 3 of the points plan, `a_pick_whose_file_turns_out_ruled_out_goes_through`).
A request made above the cap takes its release while the cap drops it too, alone or with a ruled-out kind (`Line::settings_alone`, `the_job_takes_a_release_the_cap_alone_drops`); one dropped for anything else as well fails with `NotOffered` (`the_job_refuses_one_now_dropped_for_something_else`).
If the cap no longer drops the release, the request is taken as a plain pick: `Store::take_pick_as_plain` clears its `over_the_cap`, so its marks are no stopgap's, and the job logs it (`a_pick_above_the_cap_the_cap_no_longer_drops_is_taken_as_a_plain_pick`).
A release whose search says it holds several seasons fails as well (`SeveralSeasons`, `a_release_the_search_says_holds_several_seasons_fails_the_pick`), and so does one turned away for what was searched (`TurnedAway`, `a_pick_turned_away_for_its_title_fails_with_nothing_added`), and one a correction moved away from it (`CorrectedAway`, `a_pick_corrected_away_from_its_title_fails_with_nothing_added`).
Then the title's blacklist entry for the hash, if any, is removed; another title's entry stays (rule 8, `a_pick_of_a_release_that_failed_a_check_clears_its_entry`).

The rest of the step holds `AppState::run_gate` for reading, from its listing to its last write, and the search does not (`the_job_holds_the_run_gate_only_around_its_listing_and_writes`).

A release the account holds already is never added again.
A copy of the title still `Pending` becomes `Fetching` for `observe` to settle (`a_copy_in_the_account_still_being_checked_is_left_to_observe`).
A settled copy is served only on a probe `Pass` (rule 13, rulings 17 and 20).
A copy passes unprobed only when the pick's own check saw the `Pass`: `stage_pick`'s, or `observe`'s settling of the pick's copy, and both leave the request `Passed`, so that state is where the fact is kept.
Every other settled copy goes `Checking` and is checked where it is, by its title and its probe (`upgrade::pick_in_the_account`), whoever added it and whatever its record says.
A copy DMM fetched with its quality not marked unchecked is checked too, since a record written before that flag existed (11 November 2026) reads the same though its probe may have answered `Accept` (`a_fetched_copy_in_the_account_is_checked_where_it_is_whatever_its_record_says`).
Nothing is added, deleted or blacklisted for it, and anything but a `Pass` fails the pick (`an_unchecked_copy_in_the_account_is_checked_where_it_is_and_fails_a_bad_probe`, `an_unchecked_copy_in_the_account_that_passes_its_checks_is_swapped_in`).
A check that is put off (the probe or the title check deferred, the copy not ready, the service busy) leaves the request `Fetching`, so the next run takes it up from its copy without searching again (ruling 21, `a_check_in_the_account_that_is_put_off_is_taken_up_without_a_new_search`).
`Store::put_pick_off` writes that move and notes the time in `check_put_off_at` the first time only.
The `since` of `Fetching` cannot serve, since it is set when the release is added and each put-off resets it.
A request put off again a day or more after it was first put off fails with `ProbeUnfetchable`, as `observe`'s verify deadline bounds a fetched copy, with nothing deleted, so the scope is free for another pick (ruling 22, `a_check_put_off_for_a_day_fails_the_pick`).
The same bound covers a settled copy the account's listing does not hold: the request is put off as it is, still `Fetching`, and fails once the put-off is a day old (ruling 27, `a_settled_copy_missing_from_the_account_is_put_off_then_fails_after_a_day`).
The slots it fills come from the debrid service's file list, chosen as `stage_pick` chooses them, so a copy whose record has not read its files passes too.
A release the account lists with no record waits while a staging intent is open on it: a stopped process left it mid-staging, for the staging sweep to delete, or another job is staging it now (`a_pick_whose_release_is_being_staged_waits`).
With no intent, it fails with `NotACopy`, and so does a record that is no copy of the title.

A release the search says is ready goes `Checking` and is staged as the upgrade stages a candidate (`upgrade::stage_pick`).
One that passes is `Passed` and swapped in within the same run (`a_ready_pick_is_staged_checked_and_swapped_in_one_run`).
It is not held to being better than the copy it replaces: a 720p pick replaces a 1080p copy.
A wrong title or a probe reject fails with the blacklist's reason, and the blacklist entry is written; the staged copy is deleted and leaves no record (rule 15, `a_pick_that_fails_its_probe_is_blacklisted_and_says_why`).
A pack whose files span seasons fails with `SeveralSeasons`, one that lacks the episode searched with `EpisodeMissing`, and a film's release with no file for the film with `FilmMissing`; each is deleted again (`a_ready_pack_whose_files_span_seasons_fails_and_is_deleted`, `a_ready_release_that_lacks_the_episode_fails_and_is_deleted`, `a_ready_release_with_no_file_for_the_film_fails_saying_so`).
A release staging finds not ready is deleted again as staging deletes one, and fetched at once in the same run (decision 6, `a_ready_release_that_staging_finds_not_ready_is_fetched_as_pending`).
A staging check that is put off deletes the staged copy and puts the request back to waiting, and counts against the same day's bound, so a ready release is not added and deleted again for good (ruling 27, `a_ready_pick_whose_staging_check_keeps_being_put_off_fails_after_a_day`).
A release that is not ready is fetched as a fetch adds one: the request goes `Fetching` before the add, and the torrent is recorded `Pending` and fetched for the title (`AcquisitionEngine::add_release`, rule 12, `a_pick_the_job_finds_not_ready_is_left_pending`).
`observe` checks it as it checks any fetch, and fails it where `stage_pick` would (`acquire.md`): tracks it cannot read fail it with `Unverifiable` (ruling 18, `a_pending_pick_whose_tracks_cannot_be_read_fails_and_is_deleted_unblacklisted`), as does a `Pass` that checked no audio, under `AUDIO_LANGUAGE=original` for a title whose languages are unknown (`a_pending_pick_whose_probe_checked_no_audio_fails_as_at_staging`), and files that span seasons with `SeveralSeasons` (`a_pending_pack_whose_files_span_seasons_fails_at_observe_as_at_staging`).
Both ways the copy's quality is `QualitySummary::of`, so a release above the cap is recorded at its own resolution, and neither staging nor `observe` rejects it for its resolution (`a_picked_copy_above_the_cap_keeps_its_resolution`).
An add the debrid service refuses fails with `AddFailed` (`a_pick_the_debrid_service_will_not_add_fails`).
A busy service puts the request back to waiting and ends the run, so the next pick is not searched for (`a_busy_debrid_service_ends_the_run_with_the_pick_waiting`).
An add that could not be claimed or recorded waits for the next run.

A `Passed` request is swapped in under the run gate (`upgrade::swap_in_pick`).
Each slot gets a `SlotPick` with the request's `passed_over`, admin, time and `over_the_cap`.
In the transaction that writes the slots, an admin's decision to keep a file of another copy placed on one of them ends for that slot alone (`Store::swap_in_pick_slots`, rule 37 of the unread-files design), so the repoint does not give the slot back to the kept file; the decision stands for the file's other episodes (`picking_another_release_ends_it_for_that_episode_only`).
A swap that writes no slot ends no decision (ruling AE).
This holds whether or not the kept copy is in the account (ruling AH): a decision of a copy with no record ends by the slots it stored when it was made, so the copy does not take the slot back when it returns.
A decision that does not decode is passed over (ruling AG).
Decisions that cannot be read put the swap off.
Once the swap is in, the request is removed.
A swap that is put off (a read in progress, a slot that changed) leaves it `Passed` for the next run with nothing rolled back (decision 21, `a_read_in_progress_defers_the_swap_with_nothing_rolled_back`).
The swap first checks that the account's listing holds the pick's torrent, so no slot is written onto a torrent that left the account and nothing is pruned behind one (ruling 27).
A pick whose torrent the listing does not hold is put off, still `Passed`, against the day's bound above (`a_passed_pick_whose_copy_left_the_account_swaps_and_prunes_nothing`).
A pick staged in the same run is exempt, since the debrid service can list an add late.
A pick whose copy no longer stands fails with `Gone` (`a_passed_pick_whose_copy_is_gone_fails`), and one turned away since it passed for every slot it fills fails with `TurnedAway`, so its scope is free for another pick (`a_passed_pick_turned_away_since_fails`).
A pick puts nothing on a list (rule 20, `a_pick_does_not_put_the_title_on_a_list`).

## Why a pick failed

`failure_words(reason)` gives the title page's words for a failed pick's reason (decision 23), under the wording rules of `DESIGN.md`: none says "download", "torrent" or "cached" (`the_failure_words_name_no_download_torrent_or_cache`).
`WrongTitle` is "it is another title", `BadAudio` "its sound is not in the language set", `EpisodeMissing` "it lacks the episode" and `FilmMissing` "it lacks the film".
`Dead`, `Stalled`, `NeverResolved`, `InfoUnfetchable`, `SelectStuck` and `AddFailed` are "the debrid service could not fetch it".
`Unverifiable` is "DMM could not check its sound".
`ProbeUnfetchable` is "DMM could not check it", since it covers a check put off for a day as well as a file the probe could not fetch.
The job's own reasons are worded too: `NotOffered` is "the search no longer offers this release", `SeveralSeasons` "it holds several seasons", `TurnedAway` "it is turned away for this title", `CorrectedAway` "a correction moved it to another title", `NotListed` "nobody lists the title" and `NoImdbId` "the title's details are incomplete", as the pages word a title with no IMDB id elsewhere.
Any other reason is "something went wrong", among them `NotACopy`, and `Gone`, which a pick's copy that `observe` removed for no check's reason fails with.
