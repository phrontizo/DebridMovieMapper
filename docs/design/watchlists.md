# Watchlists and the web UI

Each user has a watchlist.
The lists decide what the library holds: a listed title is fetched, and a title on no list leaves after a delay.
The service keeps its own record of what each user has watched, so that a title can go on a list when the user starts it and come off when the user finishes it.
Users manage their lists in a web UI served under `/ui`.
This page describes the rules, where each is implemented and the tables that hold them.
The module pages under `docs/modules/` give the detail of each module.

## The model

A title is a media type and a TMDB id, written `(MediaType, u64)` in the code and `<m|s>|<tmdb id>` as a key (`store::title_key`).
A movie and a show can share a numeric id, so every key carries the type.

A watchlist entry (`watchlist::ListEntry`) belongs to one user and one title.
It records when it was added, how it got there, a "keep forever" mark and an optional `counts_from` time.
`EntryOrigin` names how it got there: `Ui`, `StartedWatching`, `Setup` or `DirectAdd`.
An entry an earlier build's setup carried over from a Trakt setup had the origin `Trakt`, which the step to schema v10 rewrote as `Setup`, so the pages say of it "added when DMM was set up".
The page for a title says "added here" for every `Ui` entry, because an admin can add to another user's list and the entry does not record who added it.
One press on a collection's page adds the films of the collection that the person neither lists nor has watched, all in one write or none, each with an entry as an add of its own would make (rules 5 to 9 of the collections design, `docs/superpowers/specs/2026-12-22-collections-design.md`; `docs/modules/ui.md`).

A person who signs in lands on their own list, My watchlist, and so does the admin who has just finished setup.
It puts their entries in four groups by how far they have got, what they pick up next first: "Continue watching", "Up to date", "Not started" and "Watched".
Inside a group the title played most recently comes first, under "Up to date" the show whose next episode airs soonest, and under "Not started" the title put on the list most recently (`docs/modules/ui.md`).
Each card of a title they list, on that page, in the library and in the search results, says their own progress first, and never anyone else's; on My watchlist a card whose line would only repeat its group's heading has none.
A show they are partway through then says where they stopped, such as "Last watched S01E06", and a running show they are up to date with or have not started says what airs next.
On My watchlist a card names only the others who list the title, such as "Also on Jo's list", since every title there is theirs.
A title another lister keeps and the viewer does not says whose keep it is, such as "Also on Jo's list, where it is kept forever", or "On your list and Jo's, kept forever by Jo" on the other pages.
A title's page says the viewer's progress under the title's kind when they list the title or have watched any of it, and gives each other lister's under "Who lists it".
When the viewer's watch state cannot be read, no page says anything of their progress, and My watchlist draws one list with no groups (`docs/modules/ui.md`).
When a title of the list cannot be watched yet, My watchlist draws filters under its heading: "All", "Fetching", "Waiting", "Not found yet" and "Cannot be fetched", each with how many titles it holds (rules 16 to 22 of the watchlist-fetch-states design).
A show counts under the state of each episode it is missing, so it can count under two, and a state no title is in has no filter unless the address names it.
A filter shows its titles as one list in the order of the whole page, without the groups' headings or the titles that left the list, and a change made under it comes back to it.
When titles left the list in the last 7 days, a filtered page ends with a line that counts them and links to the whole list, where "Put back" is, so a title removed under a filter can still be put back.

A listed title has a copy to watch when one of its copies is available: checked, among the cached listings, and not shown unfinished by the last listing the scan noted (rule 7 of `docs/superpowers/specs/2026-12-12-watchlist-fetch-states-design.md`).
A copy that is `Pending`, or whose torrent that listing showed unfinished, is on its way, so a title whose one settled copy went back to unfinished at the debrid service reads "Fetching" on every page (rule 8).
Once the debrid service has all of the copy again, it is one to watch again.
`observe` replaces the copy if it stays stuck for `STALL_TIMEOUT_SECS`, or at its next pass if the debrid service reports it dead (rule 5).
A copy `observe` leaves in place, because its title has no IMDB id or first-start setup is not finished, keeps its title at "Fetching" for as long as it stays.
A copy whose files the debrid service has lost is neither to watch nor on its way, so its title has the state it would have without the copy: "Waiting" for a listed title with no other.
The title's page says under the copy's line that the files are gone, and that DMM fetches another copy where `observe` would have one fetched.

A listed show with a copy to watch can still miss episodes, and its card says which (rules 10 to 15).
An episode no available copy supplies has a state when the episode monitor's last plan for the show names it (the `episode_plans` table), a copy of it is on its way, or a copy that holds it is lost and DMM would fetch it again.
It cannot be fetched when the plan names it and the show was marked for having no IMDB id, is not found yet when the plan names it and a search of it missed, is being fetched when a copy of it is on its way, and waits when the plan names it.
The card takes the ribbon of the first of those states that any of its episodes is in, in place of "Kept", and its line names the episodes of each state: "On your list, S02E05 not found yet, S02E06 and S02E07 waiting to be fetched. DMM keeps looking.", or "5 episodes waiting to be fetched" beyond three.
The reason an episode cannot be fetched closes the line as a sentence that names the show: "S02E01 cannot be fetched, S02E02 being fetched. The show's details are incomplete."
A title's page says the same line under the name.
The episodes a copy supplies are those the library's tree places its files on, and a show whose available copy's episodes DMM could not read names none, so a card never names as missing an episode the library holds.
A show with no copy to watch has the title's state, as before.
The pages read the plans from the database and ask TMDB nothing.

## The rules

1. A title is kept while it is on at least one user's list.
2. A title goes on a user's list when the user adds it in the UI, or by itself when the user starts watching it.
3. A title comes off a user's list when the user removes it in the UI, or by itself when the user finishes it.
   A movie is finished once it is played to the end.
   A show is finished once it has ended and every aired regular episode is played.
   Specials are ignored.
4. "Keep forever" stops an entry coming off by itself.
   Removing it in the UI still works.
5. A title in the library that is on no list is leaving.
   Its removal is due `REMOVAL_DELAY_SECS` after it left its last list (a week by default), whoever added its copies and whatever anyone's progress on it.
   Going back on any list cancels the removal.
6. A torrent the service cannot identify has no title to list.
   It is left alone and shown as "Unmatched".
7. A torrent is removed only whole, and only when a title it holds is due by rule 5 and no title it holds is kept (rules 22 to 25 of the torrent-holds-files design, `keeping.rs`).
   A title is kept while it is on a list, while its delay is still running, or while it waits to go on the designated user's list.
   So a title nobody lists stays while a torrent that holds it is kept for another title, and a set fetched for one film goes with that film, whatever else it holds.
   A torrent in the account whose files DMM has not read yet is not removed; once it has left the account, its record goes with the title's removal.
   The pages call a torrent that holds more than one title "a set", and say why such a title stays in place of "Leaving" (rule 57): its card reads "In a set with Quantum of Solace, so it stays", or "In a set of 24 films, so it stays" when the set holds several kept titles (`keeping::stays_with`).
8. DMM never removes a set it could not split (ruling 23 of the torrent-holds-files plan, `keeping::is_unsplit_set`), by the list rule, by dedup or by an upgrade.
   `observe`'s reap still removes one the debrid service reports dead, or that has been stuck for `STALL_TIMEOUT_SECS`, as it removes any such torrent, since neither plays anything.
   Such a set is a torrent added directly that DMM reads as one film, with another video file of 700 MB or more, beside the film or beside nothing, that is a copy of nothing and whose name is not the film's own title and year.
   A file a person placed, set to nothing included, does not make a set: DMM did not fail to place it (rule 19 of the re-match design).
   DMM splits a torrent into its titles only when the file names tell them apart for certain (ruling 17), so a hand-added torrent of several films whose names carry no year is read this way, and so is one of an undated film and a smaller dated one: the largest file is the film's copy, and the other films sit beside it.
   Its film keeps its leaving time, so it does not go back on the designated user's list, and the film's card reads "In a set DMM could not split, so it stays" in place of "Leaving".
   Its page and My watchlist say: "It is on no list, but stays: its copy is in a set whose other films DMM could not tell apart, and DMM never removes such a set."
   A second cut named with the film's title and year, such as `Skyfall.2012.Alternate.Cut.mkv` beside Skyfall of 2012, does not make a set, and rule 31 lets its torrent go.
   The test errs on the side of keeping, and this is how wide it errs.
   A second video of 700 MB or more beside the film keeps a hand-added torrent for good when its name is undated, when it is dated with a title or a year that differs from TMDB's for the film, or when TMDB gives the film no date.
   A title differs from TMDB's when one side lacks an article (`Matrix.1999` beside The Matrix), writes a number in Roman numerals and the other in Arabic, or gives an original-language title; a year differs when TMDB dates a film by a premiere a year before the year its files carry.
   So a second cut or a second part of the same film named in any of those ways keeps its torrent, as another film would.
   When the set is deleted by hand at the debrid service, DMM keeps its record until the account mirror's reap forgets it, up to a day and one scan later (the first trusted listing on or after the daily maintenance notes it, and the next trusted listing reaps it), so that one listing that misses the set cannot lift the protection.
   In that interval the film reads "Leaving on" its old, past day and the watchlist offers "Put back", which would fetch it again; then the record goes, the leaving time is cleared, and the film leaves the library page.

Rule 5 starts only from a title's last entry leaving.
A title in the library that is on no list and has no leaving time is not leaving.
It waits for the designated user when a torrent added directly holds it, and also when a torrent DMM fetched holds it as the title it was fetched for (ruling 21 of the torrent-holds-files plan).
The next list maintenance gives a waiting title to the designated user (see "Titles added to the library directly"), and until then it is kept.
Only a title that is in the library through torrents DMM fetched for other titles waits for nobody: it goes on nobody's list and gets no leaving time (rule 27 of the torrent-holds-files design).
It can be played, and starting to watch it puts it on that user's list by rule 2, but it keeps no torrent.
A title with no leaving time is never due, so nothing removes a torrent for it.

A torrent DMM fetched for an episode can lose that episode when its show's episode numbers change and its file names give only episodes TMDB does not list (`docs/modules/renumber.md`).
It still holds the show, so it stays while the show is kept and goes with the show when the list rule removes it.

An entry that is removed, or that comes off because its user finished the title, writes a `list_left` row for its user and title, and the row keeps the entry as it was, so an `Add` of it puts the entry back unchanged.
A row written by an earlier build has no entry, and neither has the row of an entry whose stored value could not be read, which is logged at warn.
An entry can also be dropped (`ListChange::Drop`): it comes off with no `list_left` row, so the title is not among those that left the user's list, and a row the user already had for the title stays.
A title that goes off its last list this way starts its removal delay as any title does.
It is for a correction of what a copy is, which drops an entry that exists only because of that copy (rule 23 of `docs/superpowers/specs/2026-12-13-re-match-design.md`).

A correction changes the lists in the same transaction as the copy, and only once first-start setup is finished (`correcting.rs`).
Here a torrent holds a title when one of its files is placed on the film or on an episode; a file shown beside the title does not count.
For the title a file was shown as, an entry added directly is dropped once no torrent holds the title as its own, added directly or fetched for that title.
A torrent DMM fetched for the title, such as the replacement of a lapsed direct add, would keep the title waiting for the designated user by itself, so the entry stays while one holds it.
An entry made because its user started the title is dropped once every play that user had of it moved.
An entry a person made stays, and the reconcile job then fetches the title again at once when no copy holds it, or, for a show, when an episode the corrected torrent supplied is left without a copy.
An entry that came off because its user finished the title, by a play the correction moved, comes back as it was, an entry added directly only while a torrent holds the title as its own.
A row from an earlier build, which has no entry, puts back an entry made in the UI, except for the designated user when the corrected torrent had been added directly: rule 6 made that entry, and makes it again if the title is still held.
For the title the file is now, a user whose play moved there and who does not list it gets it as an entry made because they started it, unless it is a film the moved play finished, or the title left their list no earlier than that play.
The correction writes that entry itself, since rule 2 counts no play older than the user's `tracking_since`.
A title it leaves on no list waits for the designated user as any title in a torrent added directly does.

### Where each rule is implemented

| Rule | Code |
|---|---|
| The entry and the list rules as pure functions | `watchlist.rs` (`started_watching`, `movie_finished`, `show_finished`, `plan_list_changes`) |
| Applying list changes, keeping the leaving table right | `Store::apply_list_changes`, `Store::remove_user` |
| Started and finished movies, and the safety net | `watchlist::maintain_lists`, run by the reconcile job and after each Jellyfin sync |
| A finished show coming off a list | `tasks::monitor_episodes` (`take_finished_listers_off`) |
| What to fetch for a title | `wanted::reconcile_title`, `tasks::plan_reconcile_ops` |
| Which titles are kept and which torrents go | `keeping::kept_titles`, `keeping::list_rule_removals`, `tasks::plan_reconcile_ops` |
| The removal itself | `tasks::reconcile_wanted`, through the idle-gated `execute_remove` |
| Which titles go to the designated user | `keeping::waiting_for_the_designated_user`, read by `watchlist::maintain_lists` |
| Which titles the "Finished titles" screen offers | `watchlist::offered_as_finished`, used by `ui/pages/finished.rs` and `setup::finished_rows` |

### Starting to watch

"Started watching" applies only to a title the library holds.
A Jellyfin server can serve media that does not come from this service, and playing one of those puts nothing on a list.
It means the user's watch state holds a played mark or a resume position on one of the title's items that is newer than both the time the user's tracking began (`tracking_since`) and the time the title last left this user's list.
The second condition stops old progress putting a title back after the user removed it.
Watching more of it afterwards does put it back.
A user who finishes a title in one sitting without it on their list gets no entry.

### Re-watching

Which plays an entry counts depends on how it was made, and differs between films and shows.

An entry made at setup (origin `Setup`), by an add in the UI ("Put back" included) or by a direct add gets `counts_from` set to the moment it was made when `watchlist::counts_as_finished` judges its user to have finished the title already.
That is a played film, a show `show_probably_finished` judges done from its title record, or a show whose record cannot say (none, no status, or no episode count) of which the user has watched a regular episode.
An entry made by started watching (`StartedWatching`) never gets a `counts_from`.
A Jellyfin link sets none either: it takes off the entries the history shows finished (see "Users and sign-in").

For a show, watch marks older than `counts_from` are ignored, both for "finished" and for which episodes to fetch, and an entry with no `counts_from` counts every mark.
For a film, a started-watching entry counts every play, so a film its user goes on to finish comes off.
Any other film entry counts only a play at or after the later of its `added_at` and its `counts_from` (`watchlist::movie_entry_finished`), so a play made before the entry stays uncounted even when a reading stores it after the entry was made.
An entry made for a title its user had already finished therefore stays until they watch it again or remove it.

A started-watching entry for a show counts the marks made before it, and that decides a re-watch.
Starting an episode of a show the user has finished puts the show back on their list.
When that episode has been played to the end every episode is watched again, so the episode monitor takes the show off and it starts leaving.
To re-watch the whole show, the user marks it unwatched in Jellyfin first, or while the first episode is playing.
A report of an item as unplayed with no resume position removes it from the stored state (`watch_state::TitleWatch::apply`, fed by `jellyfin_sync::updates_for`), so the show then stays on the list until every episode has been watched again.
Marking a show unwatched does not by itself put it back on a list, because a cleared mark is no new activity for `watchlist::started_watching`.
If the show has already come off, starting an episode or "Put back" before its leaving date puts it back.
The service learns of the change from Jellyfin at once through the Webhook plugin, and otherwise at the next full read.
`tasks::monitor_episodes_tests::rewatching_a_finished_show_after_marking_it_unwatched_keeps_it_until_watched_again` runs this sequence end to end.

A kept title is a separate case.
"Stop keeping" on a title its user has finished lets the entry come off as finished: a movie at the next list maintenance and a show at the next episode check.
Beforehand the title is under "Watched" on My watchlist, where a kept card says "Kept forever", or, while the library has no copy of it ready, "It stays because it is kept forever." (`ui/pages/watchlist.rs`, `grouped`).
The group counts every play, while the list maintenance and the episode monitor count only the plays since `counts_from`, and for a film the user did not start, since it was added, so the card can be under "Watched" on an entry those rules would keep, such as one added again to watch again, and their rules decide.

### Finished titles

An entry made at setup for a title its user had already finished stays until they watch it again or remove it, by the rule above.
The "Finished titles" screen offers to take such titles off the lists: an admin has it as a page (`/ui/finished`), and setup shows it between the library step and the confirmation.
A title is offered when all of these hold (`watchlist::offered_as_finished`):

1. At least one user lists it.
2. No entry for it is kept forever.
3. Every entry for it was made at setup (`Setup`), and its user has finished the title by their whole watch history, whatever the entry's `counts_from` and `added_at`.
4. No user who does not list it is partway through it, that is, has started it and not finished it.

"Finished" here is the judgement a Jellyfin link makes (`users::finished_by_history`): a film the user has played, or a show that has ended with at least as many regular episodes watched as TMDB lists.
A show that is still running is never finished.
"Started" is what setup means by it when it sorts its users: the watch state holds any item for the title (`watchlist::has_started`).
Condition 3 names the origin because the list rules already take an entry off when its user finishes the title.
An entry of another origin that is still there is unfinished, or a deliberate re-add of a finished title, which an add in the UI marks with `counts_from`, and the screen never offers to remove one.

Every offered title is ticked.
On the page, taking the ticked titles off removes every entry for them as finished (`LeftReason::Finished`), so each starts leaving as any title on no list does, and "Put back" works until the removal delay is over.
The page applies the rule again to the lists as they are when the form is sent, and through `ListChange::RemoveFinished` it changes no entry that changed meanwhile, so a title someone kept forever or added again a moment earlier stays.
At setup the screen draws the table from the draft: the listers are the lists the library table chose, the row's "Keep forever" mark counts as the entries', and every lister counts as made at setup.
Sending it sets each ticked title's row to no list.

### Which episodes are fetched

A listed movie is fetched when the library has no present copy.
A listed show gets every aired regular episode that no present or `Pending` copy covers, except the episodes every listing user has watched.
The rule is the same however the entry was made.
Where any lister keeps the title forever, an episode the library owned is fetched even if every lister has watched it, so a kept title is restored when a copy lapses.
An entry with a `counts_from` ignores older watch marks, so a re-watch fetches the whole run.
The service knows an episode is watched only if a watch source reported it, so an episode that was never in the library counts as unwatched and is fetched.
Specials are never fetched.

A copy an admin marked as bad on its page, whole or for one episode file, leaves each film or episode the mark covers missing (rule 24 of the releases design).
The reconcile job fetches a replacement for a listed film, and the episode monitor for an episode of a listed show, on their next run and paced as below, with the marked release left out of the ranking.
The episode monitor fetches by the rule above, so a marked special gets no replacement, and neither does an episode every lister has watched unless one of them keeps the show forever; the copy's page says so.
The marked copy keeps serving until a replacement passes its checks (rule 25), and is removed only once no slot names it and no kept title or episode needs it (`docs/design/acquisition.md`), so a pack marked for one episode stays while it holds other episodes a list keeps.
A search for the replacement that finds nothing waits as any miss does, and the marked copy stays and keeps serving (rule 26).
The mark itself fetches nothing, and neither planner fetches for a title that is leaving or only came along inside a set, so such a title gets no replacement (rule 32); before setup is finished nothing is fetched at all (rule 34).

### Pacing the fetches

Setup, or a direct add of one season, can make thousands of episodes wanted at once.
Two limits keep the number of searches down (`fetch_pacing.rs`).

- Each run of the reconcile job and of the episode monitor starts at most `FETCH_BUDGET_PER_RUN` searches (default 60).
  Titles added in the UI go first, oldest entry first, and the rest follow.
  What does not fit waits for a later run.
- A search that finds no acceptable release (`NoAcceptableRelease`) is not repeated for a day, and after a second miss it is repeated weekly.
  The record is kept per movie and per episode and survives a restart.
  A search that could not run, and a busy provider, change nothing and are retried on the next run.
  An add in the UI, "Put back" included, clears the title's misses, and so does a completed removal (`Store::clear_leaving_where_unowned`).
  An entry made by started watching, a direct add or setup leaves them.
- A title with no IMDB id anywhere cannot be searched (below).
  The run that finds that out records a mark against the slot it tried, which waits as a miss does, a day and then a week, counting on from the title's other marks, and until it is due no slot of the title is tried, so the title spends none of the budget.
  Before any run has tried the title, the web UI says it cannot be fetched from its title record, when TMDB gave that with no IMDB id, and writes nothing; the run's first try records the mark (`docs/modules/ui.md`).
  A failure to reach TMDB records nothing.
  A later search of any slot of the title that starts ends every mark of the title, and an add in the UI clears them with the misses.
- While a move to another debrid account still asks the new account for a title's release, neither job fetches the title; once that release is given up the title is fetched as any listed title the library lacks (`docs/modules/account_move.md`).
  A move forgets every search that found nothing, since what one account cannot supply another may.

The budget counts searches started.
A title whose request cannot be built still spends one unit on a run that tries it: once a day and then once a week for a title with no IMDB id, and on every run while TMDB cannot be reached.

### IMDB ids

The scraper is keyed by IMDB id.
The id comes from an owned copy of the title when one has it, else from the title's cached record, else from TMDB's external ids.
An earlier build's setup carried the IMDB id stored with each Trakt row over to the title's record, and a refresh keeps it, so a title that depends on it stays fetchable.

### Removal

Removal deletes a torrent whole, fetched or added directly, through `execute_remove`, once it holds a title whose removal is due and no title that is kept (rule 7), and never a set DMM could not split (rule 8).
It is idle-gated (`ReadActivity::all_idle`), so a removal never interrupts a stream, and a deferred removal is retried on a later run.
A suspect provider listing plans no removal.
The list rules read the lists through `Store::list_snapshot`, which fails on any table or row it cannot read, so an unreadable list never makes a title look unlisted.
When that read or a write of the rules fails, the reconcile job logs it and ends the run before it removes anything, and a failed clearing of leaving times does the same (`docs/modules/scheduler.md`, `docs/modules/tasks.md`).
A read of the torrent records that fails also ends the run, with a warn, as it does the episode monitor's and the list rules' (`Store::try_all_torrents`).
Just before a torrent's deletes the run reads the lists and the records again (`tasks::still_due_for_removal`), and skips a torrent one of whose titles went back on a list since it planned, or one whose lists or records cannot be read.
Once a torrent's deletes have succeeded, one write records its hash in `removed_hashes` and forgets its record (`Store::mark_removed_and_forget`); when that write fails, both stay and the torrent is tried again.
The account mirror refuses a removed hash in a listing fetched before the removal or up to 10 minutes after it (`listing_at <= removed_at + MIRROR_REMOVAL_LAG_SECS`), since the provider's listing can lag a delete.
A copy the user adds back is therefore adopted at most that much later, goes on the designated user's list and is not removed again.

While a title is leaving nothing new is fetched for it: the upgrade pass leaves it out, and when `observe` reaps a dead, stuck or rejected copy of it no replacement is searched for (`docs/modules/upgrade.md`, `docs/modules/acquire.md`).
The upgrade pass also fetches nothing while the leaving times cannot be read.
The reap reads only its own title's leaving time, and when that cannot be read it still replaces the copy of a title some user lists; it fetches nothing for a title nobody lists, or when the lists cannot be read either.
While a leaving time cannot be read the reconcile job fetches nothing, since its list rules fail first, but the episode monitor, which plans without consulting the leaving times, still fetches a listed show's missing episodes.

A copy version 9 recorded with `Manual` provenance became one added directly at the step to schema v10, and has no protection of its own.

### Titles added to the library directly

A torrent added to the debrid account outside the UI appears through the account mirror.
When that brings a title into the library that was not there before, and the title is on no list and has no leaving time, it goes on the designated user's list with origin `DirectAdd` (`watchlist::assign_direct_adds`).
Every title such a torrent holds goes there, so a torrent of 24 films added directly makes 24 entries (rule 26 of `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`).
The designated user is the user named by the `ui_settings` key `direct_add_user` (the constant `watchlist::DIRECT_ADD_USER`), or the admin created first when the key is absent or names a user who no longer exists.
An admin changes it on the users page.
A direct add of another copy of a title already in the library changes no list.
A torrent of a show whose episode numbers came into force after the scan tick placed it is not recorded by that tick, so its titles go on the list one tick later, when the next tick records it by the new numbers (ruling 24 of the episode numbering plan, `docs/modules/tasks.md`).
A direct add whose user's watch state cannot be read skips that title with a warn, and the safety net in `maintain_lists` adds it on a later run.
The safety net gives the designated user every title that is on no list, has no leaving time, and is held by a torrent added directly or by a torrent DMM fetched for that title (`keeping::waiting_for_the_designated_user`), so a hand-added set of 24 films makes 24 entries.
It gives nothing for a title that only came along inside torrents DMM fetched for other titles.

## Watch state

The service keeps watch state per user and title (`watch_state.rs`).
For a movie it holds a played mark, a resume position and a last-played time, and for a show the same three per episode.
An item with a resume position counts as in progress whether or not it is also marked played.
The store has no source-specific fields, apart from what a change of Jellyfin server needs: the server a state was last in step with, and the items still to be written to it (below).
It also keeps the cut-off of each play a correction moved to another title (below).

The store is the service's own record.
Jellyfin stops reporting an item when its title leaves the library, and the service keeps what it knew.
Only a report about an item Jellyfin still holds changes the stored state, and that includes a user marking it unplayed.
A reading that repeats what is stored writes nothing (`Store::merge_watch`).
Without Jellyfin the service learns of no new plays.
The watch state it holds then is what an earlier build's setup imported from a Trakt setup and what it read from Jellyfin while Jellyfin was configured, which the store keeps when Jellyfin goes.
Nothing goes on a list by being watched, and only that stored history can finish a title.
Lists still change through the UI, a direct add and the safety net.

### Reading Jellyfin

Watch state is read only when `JELLYFIN_URL`, `JELLYFIN_API_KEY` and `JELLYFIN_RCLONE_MOUNT_PATH` are all set, since the client is built only then, and only for users linked to a Jellyfin account (`jellyfin_sync.rs`).

- A full read of each linked user's played and in-progress movies and episodes runs at start-up and every `JELLYFIN_SYNC_INTERVAL_SECS` (default 300).
  When a Jellyfin connection is set while none was, a full read runs at once, whatever webhook events have arrived, since the connection may name another server; a change from one connection to another starts nothing early.
- Jellyfin's Webhook plugin is optional.
  An event makes the service read that user's item at once, and while events are being applied the periodic read drops to once an hour.
  An event that fails does not count as applied.
- An event for a playback progress save is acknowledged and skipped.
  The stop event and the finishing save are applied.
- The first event for a user with no stored watch state makes the service read that user's whole Jellyfin history, as their first reading, so that history never counts as a title just started.
- The webhook URL carries a secret the service generates at setup, and the users page shows the URL to an admin.
- A read that fails keeps the previous state, and no list changes on the strength of it.
- A reading is never stored for a Jellyfin account its user is no longer linked to.

An item is mapped to a title by its path under `JELLYFIN_RCLONE_MOUNT_PATH`, using the `[tmdbid-N]` folder and `vfs::parse_se_all` for the episode.
When the path does not resolve, the item's own TMDB id with its season and episode is used.
Watch marks on such an item are recorded, but they put a title on a list only if the library holds it.

### Writing to a new Jellyfin server

The service writes to Jellyfin only after a change of server, or a link on the users page to a server other than the one a user's state was read from, which rules 37 to 44 of the settings design describe and the owner decided on 29 November 2026, and for a play a correction moved (below); writing to players in general stays stage 3.
A new server reports every item it holds as unplayed for its accounts, and before this an unplayed report cleared the stored mark.
The writes need Jellyfin 10.9 or later, so a move to an older server is refused, when the form is sent and again when the move is confirmed.

- Each user's stored state records the server it was last in step with (`jellyfin_sync.rs`, `watch_state.rs`).
  A state stored before that was kept counts as in step with the server the settings record names, and the first sync records it, so a deployment that never changes server writes nothing to Jellyfin.
- A confirmed move to another server links each user again by their Jellyfin user name and notes every stored mark as still to be written there.
  So does a link on the users page to a server other than the one the user's state was read from.
- In each full read, once a linked user's reading is stored, the service writes that user's unwritten marks to the server from the same reading: a played mark with its date and a resume position with its date, for every item the server holds, at most 100 items a run.
  An item the server does not hold yet is written once the server reports it.
- Until an item is written, an unplayed report from the server does not clear the stored mark.
  Once it is written, an unplayed report means the user marked it unplayed there, as before.
- A played mark is never undone on either side, except by a correction (below), and of two resume positions the later one wins on both sides.
- A write that fails is tried again at the next sync, and nothing is cleared on a failure.
  A write the server refuses for its item skips that item, three such refusals in a row end the writing for the run with a warning that the writes need Jellyfin 10.9 or later, and any other failure ends it at once.
- Each write comes back as an event when the Webhook plugin is set up, so after a run that wrote, whatever else happened in it, the next sync reads in full whatever events arrived, and the writing keeps the sync's interval.
  After a move to another server, the next sync reads the new server in full, whatever events it has sent since the move.

### A play a correction moves

When a person corrects what a file is, a user's play of the title the file was shown as can move to the title it is (rules 25 to 27 of the re-match design).
`Store::move_plays` moves the plays of one correction in one transaction.
Each item leaves the old title's row and arrives at the new title's season and episode with its played mark, position and time.
A move whose item is no longer stored is skipped.

- The old row keeps a cut-off for the item at the time of the correction, and is kept for it though it has no item left.
- A report from Jellyfin of the old item then counts only when Jellyfin dates it later than the correction.
  The mark Jellyfin still holds for the old item is dated earlier or has no date, so it cannot bring the play back.
  The first report dated later ends the cut-off.
  A play that arrives at the item by a move, as in a swap of two episodes, does not end it, and neither does writing that play to Jellyfin.
- For a user linked to Jellyfin the moved item arrives still to be written to the server, so the new item's unplayed report does not clear it, and a full read writes it there once Jellyfin has the new item.
- `JellyfinClient::clear_played` is the one request that undoes a watched mark on Jellyfin, and only a correction sends it, once, to clear the old item's played mark and position.
  When it fails, the cut-off still keeps the old mark from counting.

A play moves only when the corrected file was the only copy of the film or episode, counting every record whatever its status, when the play has a date no older than the release's stay in the library, and when the user has no later play of the item it goes to.
Of two of one user's plays that would go to one item, the later moves.
The correction writes the moves under the user changes' lock, which a reading of Jellyfin holds from its reading of the store to its write, so a reading under way cannot store the old play again.
Under the lock it draws the moves and the list changes again, and refuses when they differ from the plan, so a play stored since the plan is never overwritten.
It clears the old marks after the write, within ten seconds for all of its Jellyfin calls, and before it wakes the scan, while Jellyfin still has the old item (`docs/modules/correcting.md`).
While a cut-off stands, an undated report of the old item is skipped, so an unmark made in Jellyfin before the next dated report is not heard.

## Users and sign-in

Every user is a service user with a name and a role, admin or user.
A local password and a link to a Jellyfin account are optional attachments, and a user can have both (`users.rs`, `auth.rs`).

- Sign-in is one form with a name and a password (`auth::sign_in`).
  A local password that matches signs the user in; otherwise a linked user's password is checked against Jellyfin, also when the user has a local password.
  Failed sign-ins are counted per user, whichever of their names is typed, and five within 15 minutes lock that user out for a minute from the last one.
  Anyone who can reach the page can cause that lock.
- A user's name may not equal another user's Jellyfin user name.
- One Jellyfin account links to at most one user.
- Linking a user reads that account's history as part of the link (`users::link_jellyfin_with_reading`).
  The link is refused when Jellyfin cannot be read, and Jellyfin is read before the lock on user changes is taken.
  The history counts as the truth: each entry of the user with no `counts_from` that is not kept forever, whose title the history shows finished, comes off at the link as finished, and its title starts leaving when nobody else lists it.
  A movie counts as finished when it was played, whenever that was, and a show when `show_probably_finished` judges it done from its stored title record; a show it cannot judge is left to the episode monitor.
  An entry with a `counts_from` was made on purpose for a title already finished, such as one kept at setup or added again in the UI, and is left to the normal rules, which count only the plays since then.
  The users page then says how many entries came off and how many of their titles are in the library and now on no list, with the date their removal delay ends; a title that stays because a torrent holding it is kept for another title, or because its torrent's files are unread, is counted there although the reconcile job keeps it.
  Choosing the account a user already has only stores Jellyfin's current user name for it, with no reading.
- At least one admin must have a local password, so a Jellyfin outage cannot lock everyone out.
  The last such admin cannot be removed or demoted, nor have their password cleared.
- `RESET_PASSWORD_USER` and `RESET_PASSWORD` set an admin's password at every start while both are set, and end that admin's sessions each time (`users::reset_password_from_settings`).
- Removing a user removes their entries.
  Titles then on no list start leaving, and the page that confirms the removal says how many of them the library holds and how many more are not in the library yet and will no longer be fetched.
- Changing or clearing a password ends that user's other sessions, and so does removing a Jellyfin link or moving it to another account.
  Each session carries the user's credentials version from the record its sign-in checked, so a session a sign-in opened while the change was being made ends too.
  The user who makes the change to their own credentials stays signed in.
- Passwords are stored as Argon2id hashes.
  A session is a random token in an `HttpOnly`, `SameSite=Strict` cookie, held server-side with an expiry of 30 days.

| Action | User | Admin |
|---|---|---|
| Browse the library, open a title, search | yes | yes |
| Add to, remove from and keep forever on their own list | yes | yes |
| Put back a leaving title, which adds it to their own list | yes | yes |
| See who lists a title and how far each of them has got | yes | yes |
| Change another user's list, from that title's page | no | yes |
| Users page, linking, the designated user, the webhook URL | no | yes |
| Finished titles page: take titles everyone has finished off the lists | no | yes |
| First-start setup | n/a | yes |

Every UI route carries three guards: the `Host` allowlist (`UI_ALLOWED_HOSTS` adds names to it), the same-origin check on POST, and the refusal to be framed.
Passwords travel over plain HTTP on the local network, as the Jellyfin API key and the WebDAV traffic do.
A TLS proxy in front is the way to reach the service from outside, and it forwards only `/ui/`: the WebDAV tree at `/` shares the port and has no credentials.

## First-start setup

The database records whether setup is finished (`Store::setup_finished_at`).
Until it is, every UI route but the static files and the Jellyfin webhook (which answers 404 until then) leads to setup, and anyone who can reach the page can run it.
When the service cannot read whether setup is finished, every UI route but the static files answers 500 ("Library unavailable") rather than leading to setup.
Only `setup::confirm` finishes it.

Until setup is finished the service removes nothing from the library and starts no new fetch.
The gate covers the watchlist removals, the upgrade pass, dedup removals, the same-hash duplicate deletion, the reap of a dead or stuck settled copy in `observe` and every new acquisition.
Two things still delete, because they only finish work the engine had already begun: `observe` settles acquisitions that were in flight (a copy it rejects is not replaced), and the staging sweep deletes torrents the engine added and never recorded.
The scan, identification, the account mirror, the selection pass, the VFS, WebDAV and repair on read run as normal.
While setup waits, the scan loop warns at start-up and once a day that it is not finished.
A 1.x install that is upgraded and left alone holds nothing in flight, so it loses nothing, though some of what it serves changes.
`EPISODE_FILE_NAMES` did not exist in 1.x and defaults to `canonical`, so the first scan that finds the library idle renames every episode file and the media server sees new files (`Store::served_episode_names`, `tasks::prepopulate_vfs`, `tasks::tick_episode_names`); `EPISODE_FILE_NAMES=original` set before the upgrade keeps the old names.
1.x also deleted a second entry for the same torrent at once, and this version keeps it until setup is finished.
`docs/architecture.md` lists the jobs the gate stops.

The steps are (rule 24 of the settings design):

1. The admin: a name and a password, and optionally a Jellyfin link.
2. The connections: the provider and its token with the release search, the TMDB key, and Jellyfin, which is optional.
   Each is saved as the Settings page saves it, and a value the environment set is filled in already.
   The token, the TMDB key and Jellyfin are tested before they are saved; the release search address and its proxy are checked for their form only.
   Going on with nothing typed tests the stored token and key once, and going on needs a provider and a TMDB key the service can use.
   The screen says that anyone who can reach it can enter these until setup is finished (rule 26).
   With no user stored there is no confirmation: a token for another account, or another Jellyfin server, is saved at once.
   Another account starts the first read of the library again and drops the choices made for the old library; another Jellyfin server, or a clear, takes every link to a Jellyfin account away.
   The users step then says how each is linked again: a user is removed and added back with their Jellyfin account, and the admin is sent again from the admin step, reached through Back.
3. The other users, each with a password, a Jellyfin link or both.
4. The titles already in the library, each with what is known about it, a suggested list and a "keep forever" tick.
   The step needs the library read once (rule 25): until a scan tick has listed the account, tried to identify everything it holds and run the account mirror, the step says how far the read has got and cannot be passed.
5. The finished titles (see "Finished titles" under the rules): the titles of step 4 that every user the table puts them with has finished, and nobody else is partway through, each ticked to go on no list.
   It is shown only when it has a title to offer, and the confirmation cannot be reached before it is sent.
   What a user has watched comes from Jellyfin alone, so without a Jellyfin link nobody has finished anything and the screen is not shown.
6. The settings: the quality, library, upgrade and clean-up, and advanced values, in one form with one save.
   Going on stands for the tick that says the admin has read what the upgrade engine and the removal of duplicates delete (rule 27), and the screen says so of each of the two that is on, and nothing when neither is.
   The screen ends with the moved environment variables that are set, by name, and says they are no longer needed (rule 28).
   Until the confirmation the setup gate holds back the upgrade pass, dedup's removals and every fetch, whatever these switches say.
   The selection repoint is not behind the gate; it deletes nothing.
7. The confirmation: how many titles go on a list, how many leave and on what date, and how many episodes of the listed shows the service will start fetching; every title setup lists is in the library, so no film is fetched.
   The users, their lists and their watch state are written only when this step is confirmed, in one transaction (`Store::commit_setup`).
   Steps 2 and 6 write the settings record as their screens are sent, and a token for another account forgets the old account's records then.

An earlier build had a step between the users and the library that carried over the lists a Trakt setup stored.
Setup has no such step now and reads nothing a Trakt setup stored (rules 53 and 60 of the torrent-holds-files design); a draft saved at that step resumes at the library step.

Until the connections are accepted every step after the admin's shows the connections screen, and the confirmation cannot be reached before the settings are accepted either.
A token for another account saved during setup changes which account the library is, and deletes nothing in either account.

The suggestion for a title in the library (`setup::suggest`) takes the first row that applies:

| What is known | Suggested list |
|---|---|
| Some user started it and has not finished | those users' |
| Nobody has started it | the admin's |
| Everyone who started it has finished it | those users' |

A finished title thus goes on the lists of the people who finished it, which need not include the admin's.
Every user who lists it has then finished it, so the finished titles screen offers it, unless it is kept forever.
A suggestion is never no list.

For a title in the library the table decides who lists it, and setup lists no title the library does not hold.
If the admin changes nothing, every title goes on the lists suggested for it, and the titles the finished titles screen then offers leave, because that screen shows them ticked.
A title leaves only when the admin sets its row to no list, in the table or by leaving it ticked on the finished titles screen, which never offers a row marked "Keep forever".
A title on no list at confirmation starts its delay at that moment.

A finished title the admin keeps counts only plays made after setup.
For a finished show of which the library holds only some episodes, the service therefore fetches the rest, and the confirmation counts them.

Setup refuses to show the library step or to confirm while Jellyfin cannot be read for a linked user, or while the library cannot be read from the database.
The confirmation is bound to the summary it was drawn from, and asks the admin to look again when the choices changed in the meantime.
It holds the Jellyfin gate from its reading of what the linked users have watched to its write, so a change to another Jellyfin server waits for it, and it writes nothing when the users were linked on another server than the one in use.
The `trakt_tokens` and `wanted` tables a Trakt setup filled are gone: the step to schema v10 deletes them.

## Tables

`store.rs` holds the tables (schema v10, see `docs/design/database.md`).

| Table | Holds |
|---|---|
| `users` | `UserRecord`s by user id |
| `sessions` | `SessionRecord`s by token |
| `ui_settings` | the setup draft, the designated user, the webhook secret, the times a language setting and the points last changed, the kept copy of the points and the `stall_timeout_raised` row |
| `watchlist` | `ListEntry`s, keyed by user, media type and TMDB id |
| `list_left` | a `LeftRecord` for each entry that left, with the entry as it was, keyed the same way; a dropped entry writes none |
| `leaving` | the time a title's last entry left, while nobody lists it |
| `watch_state` | a `TitleWatch` per user and title, keyed the same way |
| `titles` | the cached `TitleRecord` of a title, from TMDB, with a stored IMDB id kept when TMDB has none, such as one an earlier build's setup imported |
| `fetch_misses` | a `FetchMiss` per movie or episode slot |
| `episode_plans` | an `EpisodePlan` per listed show, by TMDB id: the episodes the episode monitor last planned to fetch for it; its next run writes them again |
| `removed_hashes` | the time the reconcile job, a fetch, dedup, `observe` or the upgrade pass removed each hash, for a day |
| `torrents` | the `TorrentRecord` of each torrent in the library, by hash: how it arrived and the titles its files are copies of, which say what the library holds |

A title has a `leaving` row only while no user lists it; a title nobody lists that never had an entry, such as one in the library before setup, has none, and is never removed.
The `users`, `watchlist`, `list_left`, `leaving` and `watch_state` tables exist nowhere else.
