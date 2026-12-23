# Acquisition and upgrades

## Which copy is better

Points say which of two releases or two copies is better, everywhere DMM chooses: what it fetches, serves, replaces and removes (`docs/superpowers/specs/2026-12-21-points-design.md`, `docs/modules/points.md`).
A copy's points are the sum of those of its resolution, source, codec and picture.
With the starting points a higher resolution always wins, then a better source, and HEVC decides only between copies that are otherwise alike.
No resolution stands above another by itself, so an admin who gives 1080p more points than 2160p gets 1080p copies.

- A release or a file of a ruled-out kind is not fetched, and such a copy serves only when no other can. Any ready release of no such kind that passes its check replaces it, whatever its points.
- One copy replaces another when it has the step (20) more points. It needs only as many when the other's tracks were not checked or its resolution or source is not known.
- A search result is judged by its name until DMM has read its file, and by the file from then on. A release whose file is worth less than its name said is dropped after its check and not blacklisted.
- A copy whose file was not read for its picture yet costs no other copy, takes no slot, and is not replaced or removed for its points.
- For a day after the points change nothing moves and nothing is deleted.

The languages of a file, a file an admin keeps, a pick and a release turned away all come before the points.

## SP1 Acquisition Engine (historical)

**SP1 Acquisition Engine (historical — superseded by the SP3 optimistic-add model below; `acquire` no longer materialises/validates/probes synchronously, it adds the best candidate and defers the verdict to `observe`):** When a title is requested (by the watchlist jobs, `reconcile_wanted` and `monitor_episodes`, which replaced the temporary `--acquire` CLI), the engine originally ran: (1) **Scrape** — `TorrentioScraper` calls a Stremio-compatible addon (default: Torrentio, URL auto-templated from `<provider>=<token>`; override with `SCRAPER_ADDON_URL`).
(2) **Score/rank** — `release::parse` extracts resolution, codec, HDR, size, seeders, cached flag, and source tier; `release::rank` hard-filters the resolution ceiling (`MAX_RESOLUTION`), cam/telesync/screener sources, **and uncached zero-seeder (undownloadable) releases** (so the engine never burns acquire attempts on dead torrents or leaves "checking" magnets behind), and any release that states a kind an admin ruled out; it then sorts by whether the release is cached, whether its name gives only other languages than `AUDIO_LANGUAGE`, its points (below), whether its source is known, and last a sum for its container, its size and its seeders (`release::rank_key`).
(The default `AUDIO_LANGUAGE=original` is resolved per-title via `QualityPrefs::with_resolved_audio(original_language, spoken_languages)` **before** ranking — to `Lang(x)` when the title's TMDB original ∪ spoken languages (`config::original_audio_languages`: de-duplicated, original first) is one language, `AudioReq::AnyOf(..)` when several (never produced by parsing the env var), unchanged `Original` when none is known — exactly how `probe::verify` resolves `Original` — so a wrong-language release is down-ranked up front rather than ranking #1, getting optimistically added, and only then being rejected at probe time; a release in a spoken language (e.g. a `fi`-original film whose dialogue is mostly English) is not penalised.
Accepted trade-off: a dub in a secondary spoken language is accepted too.)
(3) **Materialise** — re-adds the torrent by hash, waits for the file list, and selects the target file; **a movie request whose materialised torrent has more than one feature-sized video is rejected as a multi-movie pack** (providers like TorBox auto-select all files).
(Post-SP3 only `repair.rs` calls `reacquire::materialise`; `acquire`/`observe` add optimistically.)
A candidate whose materialise *fails* (provider "already queued", or an add whose file list never resolves) has any leaked torrent for its hash deleted before the next candidate is tried, so a rejected/failed candidate never lingers as a dead "checking" torrent.
(4) **STRICT title validation** — `TmdbTitleValidator` runs `identify_name` on the selected file's name and verifies the result resolves to the requested TMDB id; mismatches are blacklisted and the next candidate is tried.
(5) **File-probe** — `HttpProber` fetches the first 4 MB of the CDN URL and uses the hand-rolled `probe::probe_tracks` (MKV/MP4) to extract audio/subtitle language codes; corrupt probes are blacklisted, wrong-language probes are blacklisted, unknown formats are accepted unless the release's own name tags only a wrong audio language (`AcquisitionEngine::named_wrong_audio`), in which case it is blacklisted as `BadAudio`.
(6) **Outcome** — `Acquired` (cached + verified), `Pending` (downloading or probe deferred), `NoAcceptableRelease`, or `TemporarilyUnavailable`.
`observe` monitors Pending torrents each scan tick: deferred probe retry (up to `MAX_VERIFY_ATTEMPTS`) and fail-and-reacquire; it gives up any copy stuck for `STALL_TIMEOUT_SECS`, settled or not (below).
The re-acquire is skipped for a title that is leaving (it has a leaving time: on no list, waiting for its removal), judged from that title's own leaving time; the rejected copy is deleted and blacklisted either way.
When that time cannot be read, a title some user lists is still replaced, since a listed title is never leaving, and a title nobody lists, or one whose lists cannot be read either, is not (`docs/modules/acquire.md`).
The title a fetched torrent's record was fetched for (`TorrentRecord::fetched_for`) overrides filename identification for engine-owned torrents; the `blacklist` table prevents re-adding rejected hashes.

## SP3 — Optimistic-add + asynchronous reconcile (always-on robustness + daily quality)

`acquire` now **adds the best candidate optimistically** and records it `Pending`, with no synchronous 15s poll, title validation or probe; of the pack guard it keeps only a look at a film release's file list as the add returns it (below).
`observe` (every scan tick, no scraping) is the resolver: once files appear, the deferred gates run; on pass it marks `Verified`, records `provides` (which `(season, episode)` pairs the hash supplies) and a `quality` summary, and writes `selection` entries; on fail it blacklists the hash and re-scrapes for the next-best candidate.
Genuinely-dead torrents (provider error status, or no resolution after `ACQUIRE_DEAD_TIMEOUT_SECS`) are reaped and re-scraped.

**Stuck copies** (rules 1 to 6 of `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`): a torrent that is not complete is stuck while the listings show nothing more of it arriving and do not give a speed above 0, whatever they give of seeders, unless its status begins with "paused".
TorBox gives a speed for every torrent and Real-Debrid only in some states, so a torrent without one is judged by its progress alone.
A listing that shows less arrived than before, or the hash under another id, starts the run afresh.
It has been stuck since the first listing of its present unbroken run of stuck listings; a listing that shows it moving ends the run, and one that shows it complete, or does not show it, forgets it.
The scan notes each listing it trusts (`unfinished.rs`) and stores the start of each run, with how much had arrived, in the `stuck_since` table.
So the time survives a restart, unless more of the torrent arrived while DMM was not running, which starts it again.
A suspect empty listing is not noted, so a glitch of the debrid service starts no time again.
When a torrent DMM holds a record of has been stuck for `STALL_TIMEOUT_SECS` (24 hours by default), `observe` treats it as a dead one: it deletes it, blacklists it as `"Stalled"` and fetches another release, with the dead reap's three exceptions.
A settled copy stays until first-start setup is finished, a copy nothing of which could be searched for again stays, and nothing is fetched for a title that is leaving.
This holds for a `Pending` copy and a `Verified` one, for one DMM fetched and one added directly, and for a set DMM could not split.
A copy still arriving, however slowly, is never replaced, and a torrent DMM holds no record of is left alone however long it is stuck.
A torrent DMM fetched is fetched again at once for the title it was fetched for, while its record still holds that title, and a settled one added directly for none.
For the other titles the torrent held, and for the title it was fetched for once its record no longer holds it, the reap wakes the reconcile job and the episode monitor, which fetch only the listed ones (rule 38 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`).

**What the library holds already, and sets:** `acquire` fetches nothing for a title that a torrent the library holds already holds, whatever that torrent was fetched for, while it is in the account or still coming in (rule 32 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`).
A film is fetched from a release of several films (a set) only once no single-film release is left: none passes the ranking's limits, or each that does was rejected and blacklisted (rule 33).
A release is taken for a set when its search result names a file inside the torrent whose title differs from the torrent's (`release::search_result_shows_a_set`), or when its whole file list, as the add returns it, holds more than one video of 700 MB or more (rules 35 and 36).
One found after the add while a single-film release is untried is deleted again, remembered in memory as a set and not blacklisted on that path, and waits as the last resort; one none of whose files is named after the film is never fetched for it.
A fetched set selects the listed film's file alone (rule 34), so Real-Debrid holds that file only, while TorBox holds every file and the other films come along.
A candidate whose torrent is already in the account is never added, whatever its record holds (rule 37), and neither is one the library records for another title, gone or still coming in.
Nor is one whose record is only shown (rule 7) or holds no title, since such a record can outlive its torrent: the only record a fetch adds a hash under is a lapsed copy of the requested title.
The listing may have missed that torrent while the account still holds it, and TorBox answers an add of a hash it holds with that torrent.
So the fetch writes the lapsed record again as it was, with its origin, its titles and its files' placements, made `Pending` and marked as added back (`re_added`), and deletes the torrent neither as a set nor when that write fails.
`observe` never sets such a torrent aside as a set.
It checks a lapsed copy DMM fetched as before, and settles a lapsed copy added directly that was `Verified` without a check once it is complete, since it was taken in without one and the same hash is the same content.
So the staging sweep, which closes the intent of a hash with any record and deletes nothing, keeps a fetch's add that was cut off before its record was written only when it re-added a lapsed copy: that torrent stays under the lapsed copy's own record, which `observe` does not check again, and it holds the same files.
A torrent the sweep does delete gets a removal mark, as one `acquire` deletes does.
Nothing is added while the listing comes back empty and the scan still holds cached listings (`tasks::listing_is_suspect`, the rule the reconcile job, the episode monitor, the upgrade pass and the account move follow too); once the scan has accepted the account as empty, the copy of a listed title that left it is fetched again.
A release `acquire` deletes again gets a removal mark, so the account mirror does not take it for one added directly while the listing still shows it.
`observe` checks a fetched set as it checks any fetched copy, on the listed film's own file, and the film's slot names that file (rule 34).
A set whose file list came only after the add is judged by `observe` before anything is selected: while a single-film release is untried, it too is deleted again and set aside without a blacklisting, and it gets a removal mark as well.
A set the scan has placed before `observe` judges it is not judged so: placed without the film it was fetched for, it is rejected as `WrongTitle`, deleted and blacklisted (`docs/modules/acquire.md`).

**Corrections** (rules 16, 20 and 21 of `docs/superpowers/specs/2026-12-13-re-match-design.md`): a release is never taken for a title that a correction moved one of its files away from, though no record of the release is left.
For a film that is any request for the film, for a show corrected as a whole any request for the show, and for one episode a request for that episode; a season pack is a request for each episode of its season.
A correction that only moved the title to another file of the same release refuses nothing.
`acquire` and every upgrade staging site read this from `Store::corrected_away_from` where they read the blacklist, and write nothing to the blacklist for it.
A release whose corrections row does not decode is refused for every title, as one corrected away from the whole title is, and no check rejects, deletes or blacklists a copy of it by its names: `observe` leaves such a copy as it is, though a dead or stuck one is still reaped.
When the corrections table cannot be read at all, the search is not made, so no title is fetched or upgraded until it can be.

**Turned-away releases** (rules 24, 25, 29 and 30 of the releases design): a release an admin turned away for a title, or for an episode, is never fetched or staged for it, and is still taken for the titles and episodes it was not turned away for.
`acquire`, every upgrade staging site, `observe`'s slot writes and the account move read the table (`Store::try_turned_away`) once per call, pass or run; a pack correction or consolidation refuses a pack turned away for any episode of its season.
A copy turned away for its slot counts as missing: the reconcile job and the episode monitor fetch a replacement, `acquire` does not answer `Acquired` with it, and the upgrade engine takes no bar from it.
Until the replacement passes, the copy may still serve the slot: `observe` writes a copy it passes into the slot of a film or an episode it is turned away for when the slot is empty or already names it, and never over another copy (ruling 9).
A copy turned away for a slot ranks below every copy that is not, whatever their quality.
So `observe` writes a replacement it passes over an episode slot such a copy holds, the selection repoint moves a slot off it to any other copy and never onto it, and dedup counts it as serving its film or episode worse than any other copy.
Dedup removes it only once no slot names it and no kept title or episode needs it, so a pack turned away for one episode stays while it holds the only copy of another (rule 25).
The upgrade engine's per-episode phases take no bar from a copy turned away for the episode, and leave an episode served only by such a copy to the episode monitor.
When an upgrade swap judges what to prune, and when it asks before staging what dedup would weigh the new copy against, a turned-away copy covers nothing, as in dedup.
A row that does not decode refuses its hash for everything.
A read that fails as a whole fetches and stages nothing: `acquire` answers `TemporarilyUnavailable`, the upgrade pass defers the title, the planners plan no fetch, `observe` leaves its copies waiting and the move handles nothing that run.
The selection repoint and dedup move and remove nothing that tick.
A copy whose release has corrections is checked by them: a file they place on the title being checked is the one checked, its title check answers that it matches without reading its name, and its probe runs as for any copy.
When no file is placed on that title, the check by name passes over every file a correction places elsewhere.
A corrected file that is listed but not selected is selected first, and the copy waits a tick; it is never judged by a name meanwhile.
So a corrected copy that comes back for a check, after a lapse and a re-add or after an account move, is not deleted as the wrong title, and a corrected film's release is never set aside as a set by the names of its files.
The upgrade engine chooses files the same way (ruling 8): the film it stages is checked on the file the corrections place on it, else on the file a fetch checks by its name, and a staged pack's episodes come from the corrections before the names, at the per-episode phases, pack correction and consolidation, so its slots name the files as corrected.
Consolidation's check that no file of the pack plays below an owned copy reads the files as corrected too, and a staged film release with any correction is not set aside as a set by its files' names, as at the fetch.

**Picks** (rules 17 to 20 of the releases design): a pick's mark on a slot is live while the slot names the picked hash (`Store::try_live_slot_picks`).
The selection repoint never moves a slot a live mark holds, and dedup counts the marked copy as serving its film or episode better than any other, so it never removes it and removes a better copy that only duplicates it.
A mark on a copy since turned away for its slot holds nothing, nor does one on a file with the wrong sound, and a file an admin keeps takes the slot from a pick ("Copies with the wrong languages" below).
A copy of a pick still open, requested and not failed, is left alone: the repoint gives it no slot and keeps a slot it serves, and dedup neither removes it nor lets it make another copy redundant, until the pick job swaps it in.
The upgrade engine defers a title with such a copy, as it defers a film with a `Pending` copy.
The upgrade engine still upgrades a pick, judged against the picked copy's own quality, and never moves a slot to a release the admin passed over for it while the mark is live: the film path, the per-episode phases, pack correction and consolidation all leave such a release out.
A release that is new, or that was ranked below the pick and is better now, replaces it, and the swap's write to the slot ends the pick.
A pick made above `MAX_RESOLUTION` ends only with its copy: where that stays in the account, for another episode or because its delete failed, the mark sleeps and holds nothing until the slot comes back to the copy (rule 20 as changed on 23 December 2026).
When the slot went with the release that had it, the repoint makes it again on the picked copy where the library plays that one (`docs/modules/selection.md`).
It is not staged when a copy above the pick stays beside it and dedup would rank that copy at least as high once the pick ended, since the new copy would then be removed and the film would end on a copy nobody picked.
Consolidation takes a pack over a season with a picked episode only when the pack beats each pick.
A pick made while the pass runs holds its slot: before a swap writes a slot, it reads the marks afresh and defers when the slot holds one the pass did not read or one that passes over the staged release.
The same fresh read defers the swap when the staged release was turned away for the slot while the pass ran.
`acquire`'s reap of a lapsed copy keeps a copy an open pick request names, since the pick job bounds that pick; a copy only a live mark names is reaped, and its mark goes with it.
The pick job's swap writes no slot onto a torrent the account's listing does not hold, and a pick whose copy stays missing for a day fails.
A pick above `MAX_RESOLUTION` because the limit was lowered later is judged by its points like any other.
A pick an admin made above the cap with "Pick anyway" is the exception (rules 17 to 21 of the numbering design, `docs/superpowers/specs/2026-12-16-episode-numbering-design.md`, and rule 12 of the points design).
The release list lets an admin pick a release that only the resolution cap or a ruled-out kind drops; a camera recording, a release neither ready nor shared and one of several seasons stay unpickable.
The pick job takes it only while the search drops it for nothing else, and records its copy at its own resolution.
The marks of one above the cap say so, and the copy is a stopgap: the upgrade engine replaces it with the best ready release within the cap that passes its probe and that the pick did not pass over, whatever its points, and prunes it.
The pick passed over every release the list ranked, so only a release found later can replace it.
A picked copy of a ruled-out kind is replaced the same way for as long as the kind is ruled out, though it is not called a stopgap (rules 12 and 32 of the points design).
Dedup and the repoint keep a stopgap in its slot as any pick, and another copy above the cap counts by its points.
An upgrade swap's prune compares copies as dedup does, so it keeps a torrent that holds another title's live pick while that title is kept.
When the marks or the pick requests cannot be read, the repoint and dedup move and remove nothing that tick, the upgrade pass defers the title, and a swap prunes nothing.
An upgrade swap's prune reads the open picks again under `redundant_removal`, so a pick opened while the pass ran keeps its copy.
`observe` and the repoint write a slot only while no live pick of another release holds it, in the write's own transaction.

**The pick job** (`picking::run_once`, rules 10 to 16 and decisions 3 to 7 and 18 to 23 of the releases design) fetches, checks and swaps in a release an admin picked.
It runs every `WATCHLIST_SYNC_INTERVAL_SECS` and at once when a pick is made, when `observe` passes a pick's copy, and after each reconcile run.
It searches what was picked for again first, and fails a pick the search no longer offers.
A release that is ready is staged and checked as the upgrade stages a candidate, the title check and then the probe, without asking whether it is better than the copy it replaces.
One that is not ready is fetched as any fetch is, recorded `Pending` for `observe` to check; `observe` writes no slot for it, but notes on the request the slots it fills.
A pick is served only on a probe `Pass`: `observe` fails a pick's copy whose tracks it cannot read, and deletes it without blacklisting it, as staging does.
A release the account holds already is never added again, and its copy is checked where it is before it is swapped in, whoever added it and whatever its record says; only the pick's own check, at staging or in `observe`, lets a copy pass unprobed.
Every run takes a request being fetched on from its copy's record, so no request waits on `observe` for good, and a check put off leaves the request for the next run to take up from its copy without searching again, until a day after it was first put off, when the pick fails as `ProbeUnfetchable`.
A request whose copy keeps going is fetched again at most twice, and then fails.
The swap writes the slots and their marks in one transaction, under `redundant_removal`, and prunes what the pick replaced as an upgrade swap does: a film's other copies, or the copies behind the episodes a pack fills, through rule 40.
A read in progress puts the swap off with nothing rolled back.
A pick that fails says why on its request for seven days, with its release blacklisted when a check failed, and nothing is fetched in its place.

**Selection inversion:** "which release represents this title/episode" is a persisted `selection` table (slot → `{hash, file_path}`) that `vfs::build` consults on every scan; a slot with no managed selection keeps the pre-SP3 behaviour (for a movie, the streamable torrent that holds the most bytes of it, where a torrent of several titles counts with the film's file and a torrent of one title with its whole size; every distinct file name of an unmanaged show episode, which under canonical episode names is one file per episode).

**`provides` kills season-pack churn:** the union of `provides` across a show's owned hashes is the owned-episode set — a season pack reports all its episodes as owned so `monitor_episodes` never re-acquires them.
**Daily upgrade engine** (`upgrade.rs`, on by default, disable with `UPGRADE_INTERVAL_SECS=0`): re-scores every eligible owned title each pass, a title that is leaving excluded (see `docs/modules/upgrade.md`; copies with the wrong sound first, then those of a ruled-out kind, then those of unknown or unchecked quality; `UPGRADE_BUDGET_PER_TICK` caps it) and stages a meaningfully-better CACHED release (`points::improvement`: one worth the step more points — or, for an owned copy flagged `unverified` (its tracks couldn't be checked) or of **unknown quality** (an untagged resolution or source), one of at least as many — or any, for an owned copy of a ruled-out kind; an unknown candidate never improves a copy that is not ruled out, though an untagged-source one may still take the place of a stopgap); a release tagged only with other languages than the title's is never adopted; staging adopts only a probe `Pass`, so an upgrade never swaps a checked copy for an unchecked one; idle-gated swap (`UPGRADE_IDLE_SECS`) + prune of the superseded torrent ensure an active stream is never interrupted.
The staged replacement is recorded as fetched (`Origin::Fetched`), whether it replaces a fetched copy or one added directly.
A film whose copy sits in a set is upgraded like any other film, judged on its own file (rule 39), and an upgrade never stages a set (rule 33): a candidate whose search result or an earlier file list shows one is skipped, and one found after the add is deleted again, remembered as a set and not blacklisted.
After a swap, a torrent that held a replaced copy goes only when no other kept title needs any of its copies and neither rule 31 nor ruling 23 (a set DMM could not split) protects it; otherwise only the slot moves (rule 40).
A copy serves a title there only as dedup counts it, and every torrent the upgrade pass deletes gets a removal mark, as one `acquire` deletes does.
Nor does the film pass, the single-episode phase or consolidation stage a release that dedup would remove again: when a torrent the swap would replace stays under rule 40 with a copy dedup ranks at least as high as the release, the release is not staged (ruling 29).
That covers a release for a stopgap that sits in a set another kept title needs, and a pack that ranks no higher than singles that all stay.
Once a release for a film, a single episode or a pack is staged and its languages are known, the swap asks the same of dedup's own planner, drops a release dedup would delete, remembers it for a week, or until DMM restarts or the points change, and tries the next one.
A title that only came along in torrents DMM fetched for other titles is not upgraded while nobody lists it (rule 27).
A pass holds the run gate from before its listing to its end, and ends at its next title while a switch to another debrid account waits for it (`docs/modules/account_move.md`).

**A move to another debrid account** asks the new account once for each torrent the library held that holds a title on a list or one waiting for the designated user, through the path `acquire` adds its candidate by (`AcquisitionEngine::add_release`: the listing read first, the staging intent claimed, the torrent's record written `Pending` as the old account held it).
Its files are named as the new account lists them (ruling 25).
`observe` checks a torrent DMM fetched as any fetched copy, and one added directly by the largest copy of the first title it holds that is on a list; one whose files are read and that has no such copy is brought over unchecked, one whose files are unread is checked as a fetch is, a pack by its first episode, and one it rejects is given up for good (`docs/modules/account_move.md`).
It never sets a torrent the move brought over aside as a set, whether DMM fetched it or not.

**Shows now get the same quality-upgrade treatment as movies, at per-episode granularity:** every owned singleton episode is independently re-scored and swapped, run BEFORE that season's pack/consolidation handling so a freshly-upgraded episode can still be folded into a pack later the same tick.
**Episodes served from a multi-episode pack**, but not as a stopgap, are then re-scored against the quality of the pack's file for that episode and moved to a cached true singleton worth the step more (consolidation gathers an episode only for a loss of less than the step, so it does not fold the split pack back while it reads the singles as this phase judged them, bar one re-fold of an unverified pack split into equal-quality singles and the return after a restart below) the same way; the pack is pruned only once it serves no slot, every episode it provides is held by another `Verified` owned record that is still present on the provider, and rule 40 lets it go (otherwise kept), with a sample-first bound (the served episode with the worst file is searched first; when it has no improving candidate, its own results are ranked against the pack's other files, and only the episodes one of them would improve are searched too).
A pack the sample's results improve nowhere costs exactly one scrape a visit, including when that scrape fails, as does one whose sample's only improving candidates turn out to be season packs; one whose sample's results promise an improvement costs one scrape more for each episode they promise it to.
Each file of a ruled-out kind is searched for whatever the sample's results promise, and so is every file of the pack on a pass where a release of the show that failed before has its turn.
When those results hold a pack in which every episode gains the step or replaces a file of a ruled-out kind, that pack replaces the old one whole (rule 24 of the points design).
The old pack stays in the account while it holds a better file, or one still to be read, of an episode played from another copy (ruling 76 of the points plan).
An episode with no slot that only a pack DMM fetched holds is re-scored like the others (ruling 77).
In a pack added by hand such an episode is replaced only for its languages or a ruled-out kind.

**Copies above the highest resolution:** `MAX_RESOLUTION` limits what is fetched, and a copy already owned above it counts by its points like any other (rule 26 of the points design).
Lowering it therefore replaces nothing by itself: a 2160p copy stays until a release within the limit has 20 points more, or until an admin sets 2160p to "Never".
A pick made above the limit is the one exception (above); a season pack that holds one is replaced whole, by a pack that covers the same episodes (`replace_stopgap_packs`).
Such a copy stays while no cached release can take its place.

**Full-season consolidation (layered after the per-episode passes):** the same engine finds a CACHED full-season pack covering all aired episodes, in which no episode loses the step, and consolidates scattered per-episode torrents into it, idle-gated.
It leaves an episode on a better copy that stays in the account, and stages no pack that would then gather fewer than two copies.
It judges the pack by its release and, once staged, each episode at two files: the one its slot will name, which the library plays, and the one the per-episode passes will read, at the quality they read it at.
So it neither plays a worse file than the copy it replaces nor adopts a pack they would split again, while it reads the season's singles as they judged them.
Where the singles' files tag less than their release, a pack split for files that tag less than its name can come back once after a restart and be split again (`docs/modules/upgrade.md`).
A show's copies are the files placed on its episodes, whatever else their torrent holds, and each episode is judged at the quality of its own file, as dedup judges it.
A torrent whose files all sit beside a show, with no episode read (rule 42), is never replaced as that show's copy.
A show swap deletes a torrent only as rule 40 allows: while another kept title needs it, or while it was added directly and holds a file DMM could not place (rule 31), the slot moves and the torrent stays.
Pack correction, which replaces a pack held as a stopgap, leaves such a pack as it is.
Neither pack correction nor consolidation looks for a pack of a season the search has as two or more of its own, since none holds the whole season (`docs/modules/upgrade.md`).

## Episode numbers

The search numbers episodes as IMDb does, and for some shows TMDB numbers them otherwise: TMDB's season 3 of Money Heist is the search's season 5.
DMM names an episode by TMDB's number throughout, and every search is translated in one place (`scraper::NumberedScraper`) by what `renumber.rs` keeps stored.
The first search for a new show could bring the wrong episodes, so the episode monitor fetches the show only once its numbers were read or a read was tried and failed (`docs/modules/renumber.md`).
Until then the show spends none of the fetch budget, and its next search is not pushed back.

A translation read is not used at once.
The reconcile job first places the show's copies again by it, then brings it into force for the searches and the placing alike (`renumber::Refresher::place_again`).
It waits while a copy of the show is being checked, while a pick of it is open, and, when a copy would move, while a torrent of the show is being read; a read of another title holds nothing back.
A show that has waited a day says so once in the log.
Meanwhile the episode monitor fetches nothing of the show, and no scan tick's placing, account mirror write or account move writes a record by a translation that is no longer in force.
Placing again deletes nothing and moves no correction, play, turned-away row or mark of a search that found nothing.
It clears each slot whose file no longer sits on that episode, and the episode monitor and the repoint fill it as any empty slot.
A copy whose files name only episodes TMDB does not list, such as a single of Netflix's Part 2 of Money Heist, is left with no episode: it supplies none, so the episodes are fetched, and dedup and the upgrade's prunes keep it until its show leaves.

## Dedup

Each scan tick removes the torrents that only duplicate others (`tasks::dedup_owned`; `docs/modules/tasks.md` has the detail).
The rule numbers below are those of the torrent-holds-files design.
A torrent is removed only whole (rule 22), and only when it holds a duplicate and none of its copies is needed (rule 30).
Copies are compared per film and per episode by their points, which is served and whether a copy is a dub (rule 28), once both files were read for their picture, each at the rank of the file placed on that film or episode, so a film's copy inside a set competes with a single-film copy like any other.
A copy is needed when its title is kept and no copy in another torrent that stays serves that film or episode at least as well (rule 29, `tasks::needed_torrents`).
A torrent that holds a kept show only through files beside it, with no episode read, supplies the show at unknown coverage (rule 42), so it is needed while the show is kept.
So a single-film copy goes when a set serves its film at least as well, and the set goes once no kept title needs any of its copies.
Whether a copy is needed is judged against the torrents that remain: of two torrents that duplicate each other exactly one goes, and two sets that each hold the only copy of a kept film both stay.
A torrent added directly that holds a file DMM could not place is never removed by dedup, though the list rule still removes it unless it is also a set DMM could not split (rule 31, `keeping::protected`).
Nor is a torrent whose files DMM has not read (rule 25).
A copy of a release whose corrections row does not decode is left out of dedup altogether, as a copy repair hides is: the tree does not serve it, so it makes no other copy redundant and is not removed (ruling 10 of the re-match plan).
The selection repoint does not move a slot onto such a copy either.
A pick or a turned-away release changes how dedup compares copies (rules 18 and 25 of the releases design, under "Turned-away releases" and "Picks" above).
So do the languages read from the two files (next section).
A set DMM could not split is protected too, and the list rule never removes it either (ruling 23 of the plan, `docs/design/watchlists.md`): a torrent added directly that DMM reads as one film, with another video of 700 MB or more beside the film or beside nothing whose name is not the film's own title and year.
Dedup removes nothing before first-start setup is finished, on a suspect listing, while the library is being read, or while `DEDUP_REMOVE_DUPLICATES` is off.

## Copies with the wrong languages

A check of a fetch and the reading job store the sound and subtitle tracks of each file, and `languages.rs` judges them against the current settings each time (`docs/modules/languages.md`).
The rules are those of `docs/superpowers/specs/2026-12-21-checking-unread-files-design.md`.

A copy with the wrong sound ranks below every other copy of its film or episode that is not turned away, whatever its resolution.
It serves only while nothing else can, and the selection repoint moves its slot to any other copy, or gives a film with no slot one on another copy.
A pick does not hold a slot for such a file (rule 22).
It still counts as owned, so neither the reconcile job nor the episode monitor fetches the title as missing (`a_film_owned_only_with_the_wrong_sound_is_not_fetched_as_missing`, `a_show_owned_only_with_the_wrong_sound_is_not_fetched_as_missing`).

Which copy serves and which copy may be deleted are two questions.
A slot goes by the points of the resolution from a checked copy to an unchecked one, but an unchecked copy lets neither dedup nor a swap delete a checked one.
Only a copy that passed lets them delete one with the wrong sound, and a file nobody has read yet lets them delete nothing.
A copy added by hand that was read with the wrong sound is deleted only a day after its read, so an admin can keep a dub somebody added on purpose; its slot moves at once.
An AVI, whose tracks cannot be read, competes by its name, but lets a checked copy be deleted only where a slot would leave that copy for it.
A fetched MKV or MP4 in which the check found no tracks is unchecked.
After a swap, a copy other than the new one lets the old copy go only when it also serves at least as well, as dedup compares them.
While the stored readings cannot be read no slot moves, no upgrade is staged and nothing is deleted as a duplicate; a single reading that does not decode makes its file unread until the reading job has read it again.
An admin's decision to keep a file puts it in its slot before any other copy, and its torrent is not removed as a duplicate or after a swap (rule 34).
An admin makes the decision on the copy's page, and `languages::keep` writes it, then gives the file its slots, only for a `Verified` copy the debrid service lists.
A kept copy that has left the account holds nothing: the upgrade pass looks only at the copies in the listing, so another copy of the film is served and upgraded, and the kept copy takes the film back through the repoint when it returns (`a_kept_copy_that_left_the_account_holds_nothing_until_it_returns`).
A kept copy still goes with its title once nobody lists it (`a_kept_copy_leaves_with_its_title`).
The decision ends when an admin stops keeping the file, when the copy or the file's episode is marked as bad, and, for one slot alone, when a pick is swapped into that slot (rule 37).

The daily upgrade pass replaces a film or a single episode whose file has the wrong sound with the best ready release within the cap that passes its check (rules 20 to 30, `docs/modules/upgrade.md`).
Such a file sets no bar, so with no other copy of the title a lower resolution replaces it too.
An unchecked file follows the rule for an unverified copy, and one that lacks the wanted subtitles, or passes only by an assumed language, keeps a source of as many points as well.
A pack whose every copy has the wrong sound is replaced by one pack when one is ready, and otherwise its wrong files go one episode at a time, as do those of any other pack (rule 26).
A pack of several seasons, and one a swap could not delete, go one episode at a time from the start.
While a pack is still being read, with a file due a read and its newest reading under a day old, none of its files is replaced for its sound.
Before a swap takes a pack, by pack correction, rule 26 or consolidation, every file of it the scan will place on an episode is read, and each file the swap puts in a slot must pass (rule 28).
A file in no slot that fails costs the pack nothing.
A file in a slot with the wrong sound or without the wanted subtitles deletes and blacklists the pack.
One whose tracks cannot be parsed deletes it, and the pack is not staged for that season again until a restart.
A read with no answer puts that pack off, and the rest of the visit goes on.
Consolidation takes no bar from a file with the wrong sound, leaves an episode with a kept file and every copy of it as they are, and searches for no pack of a season whose every aired episode is kept, or one of whose files still has to be read for its picture.
An episode is not searched for when the selection repoint would move its slot to, or make it on, a file without the wrong sound, a file that carries it after another episode included; otherwise it is, though another copy holds it.
One pass adopts at most 20 releases, whatever for, a pack or a gathered season counting as one, and stages at most 60, whether it adopts them or not.
At most 20 of the 60 are releases that failed for the title within the last 30 days, so titles whose releases always fail do not hold back the others.
Those releases take turns for the 20 places, the one that has waited longest first.
A 401, a 402, a 429 or a lost connection after the add makes no release one that failed.
A search for a wrong-sound file, for one of a ruled-out kind, or for one read and found unchecked, that finds nothing is made again after a week.
A release whose check gives no answer on three passes is passed over for the title for a week, and the releases below it are tried.
So is one whose add, or the first lookup after it, the debrid service fails with a 408 or a 5xx on three passes, one it cannot find after the add, and one it goes on looking up without listing its files.
One the debrid service refuses to add, that turned out not to be ready, whose tracks cannot be read, or that has no file for the film or the episode wanted, is passed over for a week for what it was staged for, or the same ones would use up the 60 adds of every pass.

For a day after a language setting changed, no slot moves for it, dedup plans nothing, the upgrade pass stages nothing and a swap prunes nothing, so a mistaken setting can be put back (rule 14).
The same holds for a day after an admin's points, a "Never" or the step changed (rule 27 of `docs/superpowers/specs/2026-12-21-points-design.md`).

## Fetch budget and back-off

The reconcile job and the episode monitor start the searches that feed `acquire`, and `fetch_pacing.rs` limits them (`docs/design/watchlists.md` gives the reasons).
Each run starts at most `FETCH_BUDGET_PER_RUN` searches (default 60), one per movie or episode, and what does not fit waits for a later run.
Titles a user added in the UI go first, oldest entry first.
A search that ends in `NoAcceptableRelease` is recorded against its movie or episode and is not repeated for a day.
After a second miss it is repeated weekly.
`Acquired` and `Pending` clear the record, and so do an add in the UI ("Put back" included) and a completed removal of the title; an entry made by started watching, a direct add or setup does not.
A search that could not finish (`TemporarilyUnavailable`, `ProviderBusy`) records nothing and is tried on the next run.
Once an add finds the provider busy, the run adds nothing more.
A title with no IMDB id anywhere cannot be searched, since Torrentio is IMDB-keyed.
When neither a copy, the title record nor TMDB gives one, the run searches Cinemeta's catalogue by the title's name and takes the id of the first of three records that names the title's TMDB id (`titles::find_imdb_id`, rule 14 of the episode numbering design).
An id the run found, at TMDB or at Cinemeta, is stored in the title record and the title's torrent records before anything searches by it, and the title's marks go.
A film is then fetched in the same run.
A show is fetched only once the numbering refresher has tried to read its numbers under the stored id (ruling 20): until then the monitor gives back the search's unit, records nothing and wakes the reconcile job, whose refresher reads it.
When a run learns that the title has no id for certain (`build_acquire_request` gives `Ok(None)` and Cinemeta names none), the reconcile job for a movie and the episode monitor for the episode it tried record a mark against that slot (`FetchMiss::no_imdb_id`), which is paced as a miss: TMDB and Cinemeta are asked again a day later, then weekly.
The id is the title's, so a mark counts on from the title's other marks, whichever episodes hold them, and a show whose marked episode left what is wanted still waits a week after its second mark.
Until a mark is due, no slot of its title is admitted, so the title spends none of the budget; for a show, the monitor's other episodes wait with the one it tried.
A failure of TMDB or of Cinemeta (`Err`) records nothing, and the next run tries the title again.
A later search of any slot of the title that starts ends every mark of the title, on whichever of its slots, and keeps its misses: then `Acquired` and `Pending` clear the slot's record, `NoAcceptableRelease` records a miss for the slot, and `TemporarilyUnavailable` or `ProviderBusy` leave the slot as the mark's end left it.
The web UI reads the marks: a listed title with no copy in the library and a mark is "Cannot be fetched" (`docs/modules/ui.md`).
Before any run has tried a listed title the library holds no copy of, the web UI reads its title record instead: one TMDB gave with no IMDB id, of which no copy, present or gone, gives one, is "Cannot be fetched" too, and no page writes a mark, so only the runs pace a title (`titles::says_no_imdb_id`, `docs/modules/ui.md`).
The page does not ask Cinemeta, so such a title reads "Cannot be fetched" until a run has tried it, even when the run then finds its id there.
The budget counts searches started: a title the pacer refuses spends nothing, and one whose request cannot be built still spends one unit on the run that finds it out.
Only these two jobs use the pacer.
`observe`'s re-scrape of a rejected or dead copy and the upgrade engine's searches are not limited by it.

Until first-start setup is finished both jobs return before they search at all, because `Store::setup_finished_at` is unset.
The scan tick also turns the engine's fetching off meanwhile (`AcquisitionEngine::set_fetching_enabled`), so `observe` fetches no replacement for a copy it rejects.

## `--acquire` CLI removed

The temporary SP1 verification CLI was deleted in SP2; a title on a user's watchlist is what triggers a fetch now, through the reconcile job and the episode monitor.
A `scheduler.rs` source-guard test (`acquire_cli_is_removed`) fails if the flag is reintroduced into `main.rs`.
