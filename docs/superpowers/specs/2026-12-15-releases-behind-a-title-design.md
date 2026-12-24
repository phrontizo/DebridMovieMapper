# Stage 2, part 3: the releases behind a title

Written on 15 December 2026, on `v2` at `aa9a924`.
This is the third of the four parts of stage 2 (`2026-12-08-torrent-holds-files-design.md`, "The parts of stage 2").
Part 1 gave every torrent a record that says what each of its files is a copy of, and part 2 let a person correct what a file is.
This part lets an admin see what DMM could fetch for a title, choose among it, and turn away a release that plays badly.

## Why

DMM's checks pass copies that are still wrong for the person watching.
The owner has had a full season pack in Russian at 480p, and single episodes with the wrong audio.
DMM chose those releases by its score, and nothing on a page shows what else there was, or lets anyone choose something else and have the choice stick.

## Goals

- An admin can see, for a film or for one episode of a show, every release a search finds, best first, with the facts and the score that put each one where it is, and which one the library holds.
- An admin can pick a release, and DMM fetches it, checks it as it checks any fetch, and serves it once it passes.
- A pick sticks: DMM does not go back to a release the admin passed over, and still upgrades the pick when a better release appears later.
- An admin can mark a copy, or one episode file of a copy, as bad: DMM never uses that release again for what was marked, and fetches the best release left.
- An admin can tell DMM never to fetch a release, and can allow it again.
- A season pack that is bad for one episode keeps serving the others.

## Not goals

- Turning away a title. Only a release is turned away (the owner, 15 December 2026: "There no need for a whole title blacklist, only for releases").
- A stored list of releases. The list is searched when it is asked for (approach 1 below).
- Any change to the score or to how releases are ranked. This part shows the score; it does not tune it.
- Members choosing or turning away releases. A member's pages show no release names, as part 2 set.
- Reading a copy's audio tracks again, or keeping probe results. That is part 4's work on hand-added copies.
- Choosing a release for a title DMM is not keeping: one that is leaving, or one that only came along inside a set.
- A pick of a pack that holds more than one season. Every staging site refuses one today, and this part keeps that.
- The direct swap of a season pack for a better season pack, which stays future work (watchlists design, "Future work outside the five stages").

## What must not happen

- The next upgrade pass, dedup or the selection repoint undoes a pick and puts back the release the admin passed over.
- A release marked bad, or turned away, comes back for what it was turned away for: by a later fetch, an upgrade, the repoint, dedup's choice of the copy to keep, or an account move.
- Turning away a set for one of its titles makes the account mirror or an account move drop it for its other titles.
- Marking one episode of a pack bad deletes the pack while it is the only copy of other episodes that are kept.
- A copy marked bad is deleted before a replacement has passed its checks, and the title is left with nothing to play when nothing else passes.
- Opening a title's page searches for its releases. (The "What can be fetched" box of a title the library does not hold already asks Torrentio as the page loads, through `/availability`; that stays as it is.)
- A web request waits on a fetch, or holds `run_gate` for longer than one listing and its writes.
- A member sees a release's name, its hash, or a control of this part.
- The pages say "torrent", "cached" or "download".

## What exists today

- DMM keeps no list of the releases it considered. `acquire::scrape_and_rank` searches Torrentio, filters and ranks, and drops the list at the end of the run. `release::parse` drops the release's name, so even `acquire` could not show what it ranked.
- Torrentio is searched once per film, or once per episode. An episode's search also returns the season packs that hold it. Every search goes through one shared limiter, at least a second apart, doubling on a 429.
- The score is `release::score` (`release.rs:742-804`): hard filters (a cam source, above `MAX_RESOLUTION`, not ready with no seeders), then a coarse part (ready, resolution, wrong audio language) and a fine part (source tier, codec, HDR, container, seeders, size). `release::rank` sorts by the coarse part, whether the source is tagged, then the score.
- The blacklist is keyed by title and hash, records a reason, and every entry is pruned after 30 days (`BLACKLIST_TTL_SECS`). The account mirror refuses a hash blacklisted for any title, and the account move gives up a release blacklisted for any title it holds (`account_move.rs:722-735`). `corrected_away_from` is read by `acquire` (`acquire.rs:984`) and the upgrade staging sites (`upgrade.rs:2113`), not by the account move.
- The `selection` table maps a film's slot or an episode's slot to a hash and a file. It records nothing about why. The repoint (`selection::repoint_to_better_copies`) moves a slot to any present copy of a higher `quality_rank`.
- Nothing protects a copy from being replaced. The `Manual` kind is gone (schema v10), and "Keep forever" keeps a title on a list, not a copy in place.
- The upgrade staging path takes only a release the debrid service has ready, and waits about ten seconds for it (`upgrade.rs:2500-2575`, `2692`). A release that is not ready is fetched only by `acquire`, which leaves a `Pending` record for `observe` to settle, and `acquire` does not fetch for a title the library already holds. `observe` never removes the copy a new one replaces.
- An upgrade adopts a release only when its probe returns `Pass` and `release::is_target_improvement` holds: a higher score, and a step up in resolution, or in source tier at the same resolution. Consolidation takes only a complete single-season pack that is no step down.
- A title's page has "Who lists it", "What the library holds" (one line per copy) and "What can be fetched", which appears only when nothing is held. The copy page (`/ui/copy/<16 hex>`) is admin-only and shows the release's name, its files and part 2's corrections.

## The rules

### The release list

1. The list is for an admin, on a title's page, behind a button, "Show the releases". Opening the page does not search for it.
2. For a film the button searches once. For a show the admin chooses a season and an episode first, and the button searches that episode once; the season packs that hold it come back with it. The episode chosen at first is the first one of the latest season the library holds, or the episode a "Mark as bad" came from.
3. The search goes through the shared limiter, as every other search does, and does not count against `FETCH_BUDGET_PER_RUN`. While it waits the button says "Searching…", as Search does.
4. The list shows every release the search found, in `release::rank`'s order. The ones the hard filters drop come at the end, greyed, each with the filter that dropped it, and cannot be picked.
5. Each line gives the release's name, its resolution, source, codec and HDR, its size, the audio languages its name tags, whether the debrid service has it ready, and its score. "How it scored" opens the score's parts, in the order `release::score` adds them.
6. For a show a line says what the release holds: "This episode", "Season 2, all 10 episodes", or "Seasons 1 to 4". A release of several seasons cannot be picked, and says so.
7. A line is marked when the library holds that release for what was searched ("In the library"), when it is the one DMM would fetch now ("DMM's choice"), when it was picked ("Picked"), when it is turned away ("Never fetched", with the date and the reason), when it failed one of DMM's checks within the last 30 days (the blacklist's reason and date), and when a correction moved one of its files away from the title ("Corrected to another title").
8. A release a correction moved away from the title cannot be picked. A release that failed a check can be: the pick deletes that title's automatic blacklist entry for it, and the pick is checked again as any fetch is.
9. The list is not stored. Leaving the page and coming back shows the button again.

### A pick

10. "Pick this release" on a line records a pick request and answers at once; the title's page then shows the pick and how far it has got. A request holds the release, what it was searched for (the film, the episode, or every episode of a pack the search was made from), the releases ranked above it in that list, the admin and the time.
11. A job works through pick requests, woken by the request as a UI add wakes the reconcile job, and on every reconcile run after. It holds `run_gate` for reading only while it lists the account and writes, as every run does.
12. A pick is fetched as any fetch is: the listing check that nothing is added twice, the staging intent, then the add. A release the debrid service has ready is checked at once, as the upgrade staging path does. One that is not ready is left as a `Pending` record that carries the pick, `observe` settles it under the stall timeout, and the job finishes the pick once the record is `Verified`.
13. A pick is checked as any fetch is (the title check and the probe), and is served only once its probe returns `Pass`. It is not held to `is_target_improvement`, to consolidation's completeness rule, or to the step-down rule: the admin chose it. A pack that is picked fills the slots of the episodes it holds, and the slots of episodes it lacks stay as they are.
14. Once a pick is served, the copies it replaced are removed under the same rules as an upgrade's prune: keeping rule 40, the idle library, `redundant_removal` and `claim_for_removal`.
15. A pick that fails its check is treated as a failed fetch, with the automatic blacklisting that brings, and the title's page says so with the reason. The copy the library held stays.
16. A pick is recorded against each slot it fills, with the releases passed over for that slot (rule 10).
17. The upgrade engine still upgrades a pick, judged against the pick's own score, but never to a release that was passed over for that slot. A release that is new, or that was ranked below the pick and is better now, can replace it.
18. Dedup and the selection repoint never move a slot away from a picked release while it holds the slot.
19. A pick above `MAX_RESOLUTION` stays while `ALLOW_RESOLUTION_DOWNGRADE` is off, and takes part in upgrades again when the limit is raised to cover it or downgrades are allowed (watchlists design, "Stages").
    Superseded on 23 December 2026 by rules 12 and 26 of the points design (`2026-12-21-points-design.md`).
20. A pick ends when it is replaced, by an upgrade or another pick, or when its copy is removed. A pick does not put the title on a list and does not keep it.
    Changed on 23 December 2026 for a pick made above the resolution limit: when DMM gives the slot to another release and the picked copy stays in the account, the pick only sleeps, and it holds the slot again once DMM gives the slot back.
    Until then its mark holds nothing.
    A mark used to be removed for good at that moment, and such a copy then played on as an ordinary one that rule 12 of the points design no longer replaced.
    A pick within the limit still ends when another release takes its slot, since rule 12 asks nothing more of it, and one that came back would cost better copies their place.
    A sleeping pick ends with its release, with another pick for the slot, or with a correction that takes the release's own file off the film or episode.
    Withdrawn on 24 December 2026: no pick sleeps. The resolution limit is gone (rule 26 of the points design), and a copy of a resolution on "Never" ranks last once its pick has ended, so it does not come back by its points.
    A move to another debrid account ends the picks whose slot names another release, and keeps the others for as long as it waits for their releases.
    After "Stop keeping it" or "Allow again" a release picked above the limit can be a pick again.
21. The title's page shows a pick on a line of "What the library holds", in the words a fetch already uses (the owner agreed on 15 December 2026): "Picked: waiting to be fetched" until the job adds the release, then "Picked: being fetched (42%)", with the percentage the debrid service gives at each scan and the title's card ribboned "Fetching" as for any fetch, then "Picked: being checked" while the title check and the probe run. Once it passes, the line is the copy's own, marked "Picked"; when it fails, the line says that the pick failed and why.

### Marking a copy bad, and turning a release away

22. "Mark as bad" is on the copy page: one for the whole copy, and one for each episode file of a copy that holds episodes. It asks for a reason from a short list: "Wrong language", "Poor picture", "Poor sound", "Wrong version or cut", "Something else".
23. Marked for the whole copy, the release is turned away for everything it holds. Marked for one episode file, it is turned away for that episode only.
24. A slot that only a turned-away release fills counts as missing, so DMM fetches it as it fetches any missing film or episode: the reconcile job for a film, the episode monitor for an episode, paced as any fetch is, with the turned-away release left out of the ranking. A whole season pack marked bad is so refilled episode by episode, and the upgrade pass may later fold the new episodes into a better pack.
25. The copy marked bad keeps serving every slot until something else fills it, and its slots move one at a time as replacements pass. It is removed only once it fills no slot, under rule 14's rules; a pack bad for one episode stays while it holds other episodes that are kept.
26. When nothing passes, the copy marked bad stays and keeps serving, and the copy page says "Nothing else was found." The release stays turned away, so a later fetch does not take it.
27. "Never fetch this" on a line of the release list turns that release away for everything it holds, with the reason "Turned away". It fetches nothing by itself; a slot it alone fills is then missing, by rule 24.
28. A turned-away release is recorded in a table of its own: the hash, what it is turned away for (everything, or one title's episode), the reason, the admin, and the time. It does not expire.
29. It is read by `acquire`'s ranking, every upgrade staging site, the planner of missing films and episodes, the selection repoint, dedup's choice of the copy to keep, and `observe`'s check of a pack. Each reads it for the title or episode at hand: a release turned away for one episode is still a copy of the others.
30. The account mirror does not read it: a release someone adds to the debrid account by hand is taken in as before, since that is a deliberate act. The account move reads it per title and episode, as rule 29, and never gives up a copy that still fills a slot. The move's existing reading of the blacklist is left as it is.
31. The title's page lists the releases turned away for it, under the release list, each with "Allow again". Allowing one again deletes its row and fetches nothing.
32. A title that is leaving, or that only came along inside a set, offers no pick, and a "Mark as bad" on it turns the release away and fetches nothing, as `observe`'s reap fetches nothing for such a title.

### Who, and where

33. Every control of this part is for admins. A member's title page has no "Show the releases" and no turned-away list, and the copy page stays admin-only.
34. The setup gate holds as it holds for every fetch: until setup is finished, a pick request waits and "Mark as bad" fetches nothing, and the page says why.

### Wording

35. The pages say "ready" for what the debrid service has at once ("Ready now", "Not ready: 14 sources"), and never "cached" or "torrent", as DESIGN.md sets.
36. A release is "a release" on an admin's page, and what the library holds of it is "a copy", as part 2 set.

## Approaches

The ways considered for where the list comes from:

1. A live search when the admin asks. Always current, and costs one search per film or episode. Whether the debrid service has a release ready changes by the hour, and an admin opens the list to act on it now.
2. The last search DMM made, stored. Shown at once, but up to a day old, offering releases no longer ready, and missing for episodes the upgrade pass has not searched lately. Every release DMM sees would be stored.
3. Both: the stored list at once, refreshed live. The most work, and the list changes under the admin as fresh lines arrive.

The owner chose approach 1 on 15 December 2026.

## Constraints

- No schema version step. The new tables and the pick's record are new tables or fields with defaults, as part 2's were.
- The score, the ranking and the provider trait do not change. `ReleaseInfo` keeps the release's name, which Torrentio's answer already carries.
- No new Cargo dependency.
- The pages work without the script, as every page does.

## Calls made while writing this

These are mine, made where the conversation left a choice; the owner has not ruled on them.

- A show's list is searched per episode, not per season (rule 2). An episode's search returns the packs that hold it, so a pick of a pack costs one search. I said 20 seconds for a season in the conversation; this makes it a second or two.
- A pick remembers the releases it passed over (rules 16 and 17). Without that, the next upgrade pass would see DMM's own choice as better and swap back within a day.
- A pick is a request a job carries out (rules 10 to 12), so a release that takes hours to be ready needs no page left open.
- A pick skips the "is it better" checks but not the title check or the probe (rule 13).
- A pick can take a release that failed one of DMM's checks, and clears that automatic entry; it cannot take one a correction moved away (rule 8).
- The hard-filtered releases are shown, greyed, and a release of several seasons is shown and cannot be picked (rules 4 and 6).
- A copy marked bad is refilled by the ordinary fetches, paced, slot by slot, and stays until each slot has a replacement (rules 24 and 25), so a title is never left with nothing to play.
- "Mark as bad" asks for a reason (rule 22). The reason is shown and changes nothing else.
- A turned-away release does not stop the account mirror, and the account move never drops a copy that still fills a slot (rule 30).
- A pick of a release that is not ready is allowed (rule 12).

## Left to the builder

- The tables' names and keys, and where the pick's record sits: on the selection slot or on the torrent's record.
- How "How it scored" lays out the score's parts.
- The copy page's layout for an episode file's "Mark as bad".
- The exact sentences for a pick that failed and for a "Mark as bad" with nothing left, within DESIGN.md's rules.
