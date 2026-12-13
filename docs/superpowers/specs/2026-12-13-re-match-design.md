# Stage 2, part 2: correcting what a copy is

Written on 13 December 2026, on `v2` at `0d6f6d1`.
This is the second of the four parts of stage 2 (`2026-12-08-torrent-holds-files-design.md`, "The parts of stage 2").
Part 1 gave every torrent a record that says what each of its files is a copy of.
This part lets a person say that DMM got one of those wrong.

## Why

DMM reads what a file is from its name, and names mislead.
Each time that happened in the owner's library, the remedy was a new rule in `identification.rs`, a release and a redeploy: the `Bond.50` prefix, "2012" read as a year, the two shows called Sherwood, the three films called Dune.
Each rule was a guess at a general pattern made from one case.
A copy DMM fetched can be wrong as well, when the source lists a release under another title's IMDB id.

A person who presses play sees the mistake in a minute.
This part lets that person put it right from a page, at once and for good, with no change to the code.

## Goals

- A person can say that a film, a show, one episode or one file is another title, another episode or nothing, and the library shows it so at the next scan.
- A correction is remembered against the release, with no expiry, through every way a record is dropped or rebuilt.
- DMM never takes a release for the title a correction moved it away from.
- The lists, the fetches and the watch state follow the correction, so nobody is left listing a title for a copy that was never that title, or counted as having watched a title they did not see.
- An admin can reach every copy and every file, the ones DMM could not identify included.
- Anyone can correct a title on their own list once they have watched some of it.

## Not goals

- The list of releases behind a title, an admin's pick, a blacklisting by hand and "mark as bad". Those are part 3.
- A score or a threshold of confidence for an identification.
- Any change to how DMM reads a name. A correction teaches the name rules nothing and applies to one release.
- Correcting several copies in one act. Two copies of one wrong title are corrected one after the other.
- Writing watch state to Jellyfin in general, which is stage 3. This part writes only what a correction moved (rule 27).
- Names of episodes on the pages. An episode is picked by its season and number.
- An approval step for a member's correction.

## What must not happen

- A correction is lost, and the file goes back to what its name says, because the copy lapsed and was added again, an account move brought it over, or DMM forgot the record and adopted the torrent afresh.
- DMM fetches the same release again for the title it was corrected away from, a month or a year later.
- A corrected copy is deleted as a copy of the wrong title, by `observe` or by anything else.
- A title stays on a list only because of a copy that was never that title, and DMM fetches it for nobody.
- A person is counted as finished with a title they never saw, so that it comes off their list and is not fetched again.
- A correction takes a play that was a real play of the old title.
- A member reads a file name, a release name or a hash, or reaches the page of a copy.
- A member corrects a title they have not started, or one that is not on their list.
- Two people change one copy at once and the second overwrites the first without being told.

## What exists today

- A torrent's record (`TorrentRecord`, `src/torrents.rs`) holds how it arrived (`Origin::Fetched` or `AddedDirectly`), the title it was fetched for (`fetched_for`), the titles it holds (`HeldTitle`: name, year, IMDB id, languages) and its files, each with a `Placement`: `Film`, `Episodes` or `Nothing { beside }`.
- One routine places files, `placing::place_torrent`. It keeps every file that is already placed (rule 16 of part 1) and takes a title from outside only through the fetch request. Nothing can hand it a title a person named.
- Nothing marks a placement as made on purpose.
- A placement is lost today when `Store::name_files_as_listed` turns a record's files back to unread (a lapsed re-add, a torrent an account move brought over), when `Store::forget_torrent` drops the record and the mirror adopts the torrent again, and when a file's path leaves the listing.
- The library draws an "Unmatched" card for a record that holds no title. The card has no link. A file placed on nothing inside an identified copy appears on no page, and no page shows a file name.
- Every route under `/ui/title/` answers GET only. The list forms post to `/ui/list/…` and answer 303. A POST is protected by the `Host` allowlist, the check of `Origin` and `Sec-Fetch-Site`, and a `SameSite=Strict` cookie. Only the Settings page carries a fingerprint against a stale form.
- A title's page has three sections: "Who lists it", "What the library holds" and "What can be fetched". It lists no episodes.
- Watch state is kept per user and title, one item per film or episode, with a played mark, a position and the time of the last play (`watch_state::ItemWatch`). A stored item can be marked as still to be written to the Jellyfin server, and `jellyfin_move::write_outstanding` writes it with `mark_played` and `set_resume` at each full reading of Jellyfin; today only a change of server marks items so. A report from Jellyfin with no play and no position clears a stored item, unless the item is still to be written, in which case the stored item stands (`watch_state::merged`).
- A list entry records why it exists (`EntryOrigin`: `Ui`, `StartedWatching`, `Setup`, `DirectAdd`).
- With episode files served under their own names (`EpisodeNames::Original`), Jellyfin and `jellyfin_sync::titles_by_path` read the episode from the name, and a file with no episode code takes its season folder from its path.
- The blacklist is per title and hash, and every entry is pruned after 30 days.
- The TMDB client searches by name and year, gives a show's season numbers without season 0, and gives a season's episode numbers with air dates.

## The rules

### What a correction is

1. A correction says of one file of one release what it is a copy of: a film, one or more episodes of a show, or nothing.
   It also records what DMM showed the file as before, who made it and when, and how the torrent had arrived and what it was fetched for at that moment.
2. DMM keeps corrections in a table of their own, apart from the torrents' records, keyed by the release's hash and the file.
   A correction has no expiry.
   It is removed only by a person (rule 13).
3. A correction names its file so that the same file is found again when another debrid service lists the release's files under different paths.
4. A correction stores the name, year, IMDB id and languages of the title it names, read from TMDB when it is made, so that placing the file again needs no TMDB search.
5. When TMDB cannot be read while a correction is being made, nothing is changed and the page says so.

### Placing

6. Wherever DMM places a file, a correction for that file decides, before any name is read and before the fetch request is applied.
   This holds for the first placing, for a record whose files were turned back to unread, and for a torrent the mirror adopts again.
7. A file of the same release that has no correction is placed as today.
8. Making a correction rewrites the torrent's record in the same act: the corrected files' placements, and the titles the record holds.
   The scan is woken, so the tree and Jellyfin follow at once.
9. A correction to a whole title moves every file of the copy that is shown as that title or beside it.
   For a film, the largest of them is the film's copy and the others stay beside it.
   For a show, each file keeps the season and episode read from its name, and a file with no episode code is placed as `schema_v10::show_placements` places one.
10. A correction to one file of a show names the season and the first episode, and a last episode when the file holds several.
    Season 0 can be named.
    DMM refuses a season or an episode that TMDB does not list for the show.
11. A file corrected to nothing is placed on nothing and shown beside no title, unless the copy holds a placed title, in which case it stays beside the largest one as rule 19 of part 1 has it.
    A copy whose every file is corrected to nothing stays in the debrid account, as anything DMM did not add and cannot place does, and keeps a card in the library (rule 34).
12. A film may be corrected to a show's episode and an episode to a film.
13. A correction can be removed.
    The file is then placed again as it was before the correction, the note against the release goes with it, and everything in "What follows for the lists" and "What follows for watch state" runs as for a correction in the other direction.
    When the correction had made a fetched torrent one added directly (rule 17), the removal puts back how it arrived and what it was fetched for.
    A second copy of the old title that DMM fetched in the meantime is left to dedup.
14. A file whose corrected episode differs from the one its name gives is served under the name DMM writes for an episode, and in the season folder of its placement, whatever `EPISODE_NAMES` says.
15. A selection slot that names the release for a film or an episode it no longer holds is cleared in the same act.

### The copy afterwards

16. A corrected copy is never rejected or deleted as a copy of the wrong title.
    When a corrected copy is checked again, after a lapse and a re-add or after an account move, the check of what a file is reads the correction and not the file's name.
    The rest of the check, the probe of its tracks included, runs as for any copy.
17. A torrent DMM fetched that no longer holds what it was fetched for, after a correction, becomes one that was added directly: its origin changes and its `fetched_for` is cleared.
    What it was fetched for is the film, or for a show the episode or episodes the fetch asked for.
    A fetched torrent that still holds what it was fetched for stays as it is.
18. A copy that DMM is still checking for the first time cannot be corrected.
    The page says that DMM is still checking it.
    Nor can a copy whose files DMM has not read yet, and the page says that.
19. A corrected copy takes part in dedup, upgrades, the list rule and an account move like any other copy of the title it is now.

### Fetching

20. A release is not taken for a title when a correction on that release moved a file away from that title: for a film, any request for the film; for a show corrected as a whole, any request for the show; for one episode, a request for that episode.
    A request for a season, as an upgrade makes for a pack, is a request for each of its episodes.
    The fetch and every upgrade staging site apply this where they apply the blacklist.
21. The correction does not use the blacklist and writes nothing to it.
22. When a correction leaves a listed title without a copy, DMM starts the reconcile and episode jobs at once, as a press of "Add" does.
    The title is fetched in that run under the usual pacing, in the order its list entry gives it.

### What follows for the lists

Call the title a file was shown as A and the title it is corrected to B.

23. An entry for A that exists only because of this copy is removed with no record of its leaving, so it is not listed among the titles that left a list: a `DirectAdd` entry when no torrent added directly still holds A, and a `StartedWatching` entry when rule 25 moved every play the user had of A.
    A title that goes off its last list this way starts its removal delay as any title does.
    An entry a person made (`Ui`, `Setup`) stays, and A is fetched again for it.
    When A came off a user's list because they had finished it, and the play that finished it moved, A goes back on that user's list as its entry was, for as long as DMM still keeps the record of its leaving.
24. After the plays have moved, B follows the list rules as any title does.
    It goes on the list of each user who has now started it and not finished it.
    A user whose moved play finished B gets no entry for it.
    When B is then on no list, it waits for the designated user's list as any title added directly does (rule 26 of part 1).

### What follows for watch state

25. A user's play of A moves to B when all three hold: the corrected file was the library's only copy of that film or episode when the correction is made, the play is not older than the release's stay in the library, and the user has no play of B's item that is later.
    A play that does not meet them stays where it is, and so does a play with no date.
    An item moves with its played mark, position and time.
    For a show corrected as a whole, each episode's item moves to the same season and episode of B.
    The release's stay is counted from when its record was first written, and the record keeps that time through a lapsed re-add and an account move.
    A record DMM forgot and wrote again counts from the second writing, and so does one the mirror writes after an account move that found the torrent already in the new account.
26. After a play of A moved, a report from Jellyfin of A's item counts only when it is dated later than the correction.
    A report dated earlier, or with no date, is no news, so the mark Jellyfin still holds for A cannot bring the play back.
    The first report dated later ends this for that item.
27. Where the user is linked to a Jellyfin server that takes writes, DMM sets the server right as well.
    As part of the correction, before the tree changes and while Jellyfin still has A's item, DMM clears that item's played mark and position for the user, once.
    The moved play is marked as still to be written, and DMM's writing of such plays, which runs with each full reading of Jellyfin, writes it to B's item once Jellyfin has that.
    When Jellyfin cannot be reached or cannot take the writes, the mark for A stays on the server and rule 26 still holds.
    This is the one place where DMM undoes a watched mark, and it does so only on a person's correction.

### Who may correct, and from where

28. An admin may correct any file of any copy, from the copy's page (rule 31).
29. Any user may correct a title that is on their own list and that they have a stored play of: a film they have started, a show they have started an episode of, or one episode they have started.
    They do it from the title's page (rule 36).
30. A member's correction applies to the copy the library serves for the film or episode they started.
    For a show corrected as a whole it applies to each copy that serves an episode they have started, and moves every file of those copies that is shown as the show.
    A copy of the show they have seen nothing of is left alone.
    It has the same effect as an admin's.

### The copy's page

31. Each copy has a page, for admins only. A member who asks for it is refused as on the Users page.
    Its address names the copy without naming a title.
32. The page says the copy's name at the debrid service, how it arrived, how many files it has and their size, and lists every file the debrid service holds for it with its size and what DMM shows it as: a film, the episodes of a show, beside a title, or nothing.
    It is the only page that shows a file name or a release name.
    The pages call the thing "a copy" and its contents "files".
33. Each file has "Change".
    Each title the copy holds has one control that changes every file shown as it.
    A file or a title can be set to "Not a film or an episode".
    A corrected file says who corrected it, when, and what it was shown as before, with a control that removes the correction.
34. On a title's page, each line under "What the library holds" links to its copy's page for an admin.
    In the library, an "Unmatched" card links to its copy's page for an admin.
    A copy whose every file a person set to nothing keeps its card, with a neutral ribbon of its own in place of "Unmatched" that says a person set it aside, and the same link for an admin, so that the correction can still be reached and removed.

### Making a correction

35. "Change" asks for the right title with the search the Search page has, for a film or a show.
    For one file of a show it also asks for the season and episode, filled in from the file's name.
36. On the page of a title that rule 29 lets the viewer correct, a link under "What the library holds" asks whether this is not that title, naming it.
    For a show a second link leads to the episodes the viewer has started, where one is picked and its right season and episode are given.
    A member's steps show no file name.
    An admin is given the links to the copy's page (rule 34) and not these.
37. Before anything changes, one screen says in sentences what the correction will do: what the file or title becomes, which titles come off or go on whose list, whether DMM will fetch the old title again, and whose plays move.
    Its one filled button confirms.
38. The confirming form carries a fingerprint of the placements it was drawn from.
    When the copy has changed since, the correction is refused and the page says the copy changed while it was open.
39. A correction answers 303 to the page it was started from, with a notice that says what was done.
40. Every correction and every removal of one is logged at info, with the user, the two titles and the first eight characters of the hash.

### Wording and the browser suite

41. The pages follow `DESIGN.md`: DMM acts, "the library", "the debrid service", "film", never "torrent", never an IMDB id or a TMDB number.
    Each sentence this part adds to `DESIGN.md` is marked as added with this build and not yet read by the owner on the pages.
42. The household scenario gains what the new pages need: a copy with a correction, a title its viewer may correct, and the copy's page of the unmatched item.
    The copy's page, the search step and the confirming screen are survey stops, their controls are in the click-through record, and each new form is on one of the two lists of `busy.spec.js`.

## Approaches

Three ways to store a correction were weighed.

1. A table of corrections apart from the records, consulted by the placing routine and by the searches. This is the one chosen.
   It is the only one that outlives the record: the record is dropped when a copy leaves the library, and the owner's own case is a wrong release offered again after both titles have left every list.
2. A mark on the torrent's record, as part 1's design foresaw ("the record gains a mark for that then").
   It is less to build, and it dies with the record, so DMM would take the same release for the same title again.
3. A new rule for the name reading, made from each correction and applied to other releases.
   This is the guessing the part exists to end, and one wrong correction would misfile releases nobody has looked at.

The owner chose that a copy DMM fetched and a person corrected is kept and treated as added directly (rule 17), over letting it leave after the removal delay and over allowing no correction of a fetched copy.

## Constraints

- No schema version step: the corrections are a new table, and a field added to a stored value has a default.
- The provider trait, the scraper and the ranking do not change.
- Test-driven, with the lint and test gates before every commit, the browser suite last.
- No new Cargo dependency.
- The docs change in the same commits as the code: `docs/modules/placing.md`, `torrents.md`, `acquire.md`, `upgrade.md`, `watchlist.md`, `ui.md`, `docs/design/identification.md`, `docs/design/watchlists.md`, the README and `CLAUDE.md`'s cross-module rules.
- Built on its own branch from `v2` by Opus subagents, at high effort for work that needs judgement and at low effort for mechanical work. hydra gets the build on the owner's word.

## Calls made while writing this

The owner decided: a corrected fetched copy is kept as one added directly; a correction is remembered for good; plays move with the copy; anyone may correct a title on their list that they have started; DMM writes both changes of rule 27 to Jellyfin.
The owner approved the design on 13 December 2026.
The rest of this list is the writer's, and the owner agreed to it with the design.

- Plays move only when the corrected file was the only copy, the play is not older than the release's stay in the library, and no later play of B exists (rule 25). The owner agreed to "the only copy at the time of the play"; DMM does not keep which copies existed when, so the test is made when the correction is made, with the release's first writing as the guard. The record gains that time, kept through a re-add and a move.
- DMM sets Jellyfin right as well (rule 27), with one new write that clears a played mark, made once while the old item still exists. Without it Jellyfin would show the old title as watched when it comes back. Rule 26 alone keeps DMM's lists right. The owner was asked and said yes to both writes.
- A report from Jellyfin with no date is no news for an item whose play moved, until a dated one arrives (rule 26). A mark made later in Jellyfin that carries no date is missed.
- A play that finished the title moves too, and the new title then follows the list rules: the user who finished it gets no entry, and it goes on the designated user's list when nobody else lists it (rule 24). The old title goes back on the list of a user it had come off as finished (rule 23).
- A title's page lists no episodes, so a member reaches an episode's correction through a second link and a screen of the episodes they have started (rule 36), not through a link under each episode as the owner was told.
- A copy still being checked for the first time cannot be corrected (rule 18). One checked again later is checked against its correction and still probed (rule 16).
- "What it was fetched for" is the episode for a show, so a copy fetched for one episode and corrected to another becomes one added directly (rule 17).
- A correction can be removed, and the removal runs the same consequences backwards and puts back how the torrent arrived (rule 13).
- A copy set to nothing in every file keeps a card with a ribbon of its own, so it can still be reached, and it stays in the debrid account (rules 11 and 34).
- A film can become an episode and an episode a film (rule 12).
- An entry for the old title is removed with no record of its leaving, so it is not listed among the titles that left a list (rule 23).
- Made while the plan was written, after the owner's approval, and put to the owner with the plan: a play with no date stays; a request for a season counts as a request for each of its episodes (rule 20); a copy whose files are unread cannot be corrected (rule 18); an admin sees the links to the copy's page and not a member's links (rule 36); and the release's stay starts again on the one path of an account move that writes no record (rule 25).
- A member's correction of a show applies to the copies that serve what they have started (rule 30).
- The old title is fetched again under the usual pacing, with no place ahead of the queue (rule 22).

## Left to the builder

- How a correction names its file so that rule 3 holds, and the test that proves it across the two providers' listings.
- The shape of the corrections table and of the entry point that places files on a named title; `placing::place_identified` and the two `schema_v10::*_placements` functions are the pieces to reuse.
- The address of a copy's page and the form of a card's id for an unmatched card.
- Where the search's types are lifted to so that two pages share them.
- How the fingerprint of rule 38 is computed.
- The Jellyfin call that clears a played mark, and how rule 26's cut-off is stored.
- The words of every new sentence, within `DESIGN.md`.
- The order of the tasks.
