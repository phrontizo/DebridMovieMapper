# What My watchlist has not got yet: design

Status: the owner agreed to the approach on 12 December 2026 ("Perfect") and decided the same day how a stuck copy is told and what DMM does with it; the calls under "Calls made while writing this" are the builder's and wait for the owner's reading.

## Why

A card on My watchlist already says when its title has no copy to watch: a ribbon reads "Waiting", "Fetching", "Not found yet" or "Cannot be fetched", and the line under it says more.
The page groups its cards by how far the person has got, so those cards are scattered through a list of some 250 titles, with no count of them and no way to see only them.
A show is judged as a whole: one with any copy to watch reads as fine, even when an episode that has aired was not found.
The owner asked for "a way of seeing what is downloading, not available, etc" in the watchlist, so that what DMM is still working on can be seen without reading every card.

Looking at this showed a second fault.
A copy the debrid service stops getting is replaced only while DMM is still fetching it, and then after 30 minutes without progress, which is too soon: a seeder may be switched off overnight.
A copy DMM had accepted, which later goes back to unfinished, is never replaced, and its title reads "Fetching" for good.

## Goals

- My watchlist says how many of its titles are in each state that keeps a person from watching, and shows only those titles when asked.
- A show counts when an aired episode DMM wants is not in the library, and its card names the episode and its state.
- A copy the debrid service has stopped getting for 24 hours is replaced, whoever added it and whether or not DMM had accepted it before, and one that is still arriving, however slowly, is left alone.

## Not goals

- No progress figure on a card for a copy that is coming in.
- No filter on the Library page beyond those it has, and no page of every user's missing titles.
- No change to a title's four states or to their words.
- No change to `ACQUIRE_DEAD_TIMEOUT_SECS`, which gives up a torrent whose list of files never appears.

## What must not happen

- A page asks TMDB or the debrid service for anything in order to draw a state: a page reads the database and what the last scan saw of the account.
- A count and the list it leads to disagree.
- A card names an episode as missing that the library holds a copy of.
- A copy that is still arriving, at any speed, is replaced.
- An upgrade to this build makes DMM delete a copy after the 30 minutes a deployment's stored setting still says.
- The page says "download" or "torrent", or names a day on which DMM will not act (`DESIGN.md`).

## What exists today

- `ui::model::status_of` gives a listed title with no available copy one of four states: `CannotBeFetched` (no copy, and no IMDB id to search with), `NotFoundYet` (a search missed), `Waiting` (no copy, no search yet) and `Fetching` (a copy in the library, none available).
  A copy is available when its record is `Verified` and its torrent is among the stored torrent details (`Store::load_all_infos`).
- The stored details keep the row of a torrent that was complete once and is not any more, so its copy reads as available.
- `observe` gives up a `Pending` copy whose `progress` has not changed for `STALL_TIMEOUT_SECS`, 1800 by default (`AcquisitionEngine::is_stalled`): it deletes the torrent, blacklists it and fetches another release.
  It keeps the time in memory, by torrent id, so a restart starts it again.
  It does nothing of the kind for a `Verified` copy.
- `observe` treats a torrent the debrid service reports dead in the same way, `Verified` or not, with three exceptions: a `Verified` copy stays until first-start setup is finished, a copy whose title has no IMDB id stays, and no other release is fetched for a title that is leaving.
- The jobs count a torrent the debrid service lists as a present copy, complete or not, and fetch no other.
- Of a torrent that is not complete, DMM reads the service's state word and how much of it has arrived (`rd_client::Torrent::status` and `progress`).
  It does not read the seeders or the speed, which TorBox's listing gives for every torrent (`seeds`, `peers`, `download_speed`).
  On hydra two torrents were not complete on 12 December 2026: both in the state "incomplete", with no seeders and a speed of 0, and both with a `Verified` record.
- The settings record stores every setting's value, so a deployment that was set up before this build holds `stall_timeout_secs: 1800` whatever the default becomes.
- The fetch misses are stored by slot, a film's or one episode's (`fetch_pacing::FetchMiss`), and the page folds a show's into one fact, `missed`, which `status_of` reads only when the show has no available copy.
- The episode monitor (`tasks::monitor_episodes`) reads a show's aired episodes from TMDB at each run and plans a fetch for each one the listers want and no present or `Pending` copy supplies (`wanted::reconcile_title`).
  It stores nothing of that plan: an episode it left for a later run, because the run's budget was spent, is recorded nowhere.
- The Library page has filters, links that name the filter in the address (`ui::pages::library::Filter`). My watchlist has none.

## The rules

### A copy that stops arriving

1. A listing shows an unfinished torrent moving when more of it has arrived than at the listing before, or when it reports a speed above 0, whatever it says or does not say of seeders (the owner, 12 December 2026: a torrent "that is still downloading (even if slowly)" is never stuck).
   Any other listing of an unfinished torrent shows it stuck: a speed of 0, or no speed given, and nothing more arrived; seeders alone do not make it moving.
   A torrent whose listed status begins with "paused", in any letter case, is never stuck, since the user holds it on purpose; it still counts as unfinished, its run ends when it is paused and starts afresh when it is no longer paused.
   Only TorBox gives such a status; a torrent the service itself holds (queued, compressing or uploading on Real-Debrid) is judged by its progress and speed.
2. Each scan reads the seeders and the speed from the listing it fetches.
   A torrent has been stuck since the first listing of its present unbroken run of listings that show it stuck.
   A listing that shows it moving ends the run, and a torrent the listing shows complete, or no longer shows, is forgotten.
   A listing that shows less of it arrived than the run's start ends the run and starts a new one: a torrent cannot lose what has arrived, so a lower figure is another add.
3. When the run started is stored, with how much of the torrent had arrived and the torrent's id at the debrid service, so that a restart does not start the time again; a torrent of which more has arrived while DMM was not running starts it again.
   A listing that shows the hash under another id ends the run and starts a new one, since the same hash removed and added again is another torrent.
   A time stored before the id was stored takes the id of the first listing that shows its hash, and keeps its time.
4. `STALL_TIMEOUT_SECS` is how long a torrent may be stuck, and its default becomes 86 400, 24 hours (the owner, 12 December 2026: it is the same setting, and a seeder may be switched off overnight).
   Its floor is 3600: the owner's first bound was that a copy "needs to be stuck for an hour to count".
   The first start of this build raises every stored value below 86 400 to 86 400, once, and logs the old value and the new one at warn: the setting now times copies that were ready to watch and copies added directly, so a value chosen when it timed only DMM's own fetches no longer means what it did.
   A stored value of 86 400 or more stays, and so does any value set on the Settings page after the raise.
5. When a torrent DMM holds a record of has been stuck for that long, `observe` treats it as it treats a torrent the debrid service reports dead: it deletes it, blacklists it and fetches another release, with the same three exceptions.
   This holds for a `Pending` copy and a `Verified` one, for a torrent DMM fetched and one added directly (the owner, 12 December 2026), and for a set DMM could not split.
   It takes the place of the check of a `Pending` copy's progress.
6. A torrent DMM holds no record of is left alone, however long it is stuck.

### Which copies count

7. A copy is available when its record is `Verified`, its torrent is among the stored details, and the last listing did not show the torrent as not complete.
8. A copy is on its way when its torrent is not complete, or when its record is `Pending`.
   A copy whose torrent has left the account is neither, and counts for nothing: a title whose only copies have left reads as a title with no copy, and its page does not list them as held.
   A title with a copy on its way and none available is "Fetching", as today, until rule 5 replaces the copy.

### Episodes

9. At each run the episode monitor records, for each listed show it reaches, the episodes it planned to fetch at that run: the aired episodes the listers want that no copy supplies.
   The record replaces the show's earlier one, an empty plan removes it, and a show that is on no list any more loses its record.
   A run that ends early leaves the shows it did not reach as they were, and a run that could not read all of a show's aired episodes from TMDB leaves that show's record as it was.
   For this record alone, a season TMDB answers 404 for holds no aired episode and does not count as unread (after the review of the whole branch: otherwise a show naming such a season would keep its old record for good).
   Everything else still counts it as unread, so it never makes a user count as having finished the show.
10. For a listed show with an available copy, an episode has a state when no available copy supplies it and either the show's record names it or a copy of it is on its way.
    Its state is the first of these that fits:
    "Cannot be fetched" when the record names it and a slot of the show carries the mark of a title with no IMDB id, which holds back the whole show;
    "Not found yet" when the record names it and its slot holds a miss;
    "Fetching" when a copy of it is on its way;
    "Waiting" when the record names it.
    An episode none of these fits has no state.
11. A show with an available copy whose episodes DMM could not read from its files' names is given no episode's state: the library may hold the very episodes the record names.
12. A show with no available copy has the title's state, as today.
13. A show with episodes in a state shows one ribbon, the first of "Cannot be fetched", "Not found yet", "Fetching" and "Waiting" that any of its episodes is in.
    It takes the place of "Kept", as a title's state does today.
14. Its card's line names the episodes of each state, in that order: up to three by their codes ("S02E05 and S02E06 not found yet"), and by their number beyond that ("5 episodes waiting to be fetched").
    The words of each state are those a title's state has today, and "DMM keeps looking." follows "not found yet" as it does for a show today.
    The reason an episode cannot be fetched is not in its group: it closes the line as a sentence that names the show, as "DMM keeps looking." does, so that it is not read as said of the group after it: "S02E01 cannot be fetched, S02E02 being fetched. The show's details are incomplete." (the controller's decision in the review of Task 7).
    A line never has both closing sentences, since a show's mark makes every episode its record names "Cannot be fetched" (rule 10).
15. The ribbon and the line are the card's, so the Library page and the search's results show them too, and a title's page says the same in a sentence.

### The filters

16. Under its heading, and under a notice when there is one, My watchlist draws a row of filters: "All", then "Fetching", "Waiting", "Not found yet" and "Cannot be fetched".
    Each says how many titles of the list it holds: "Fetching 2".
17. A state's filter is drawn when the list has a title in it, or when it is the one chosen.
    The row is not drawn when no title of the list is in any state and none is chosen.
18. A show is counted under each state one of its episodes is in, so the counts of the states can add up to more than the titles they cover.
19. A filter is a link, and the page's address names the chosen one, as on the Library page, so it works without script and can be kept as a bookmark.
    A change made to the list under a filter comes back to the same filter.
20. Under a filter the page draws the matching cards as one list with no group heading, in the order they have on the whole page, and leaves out "Left your list in the last 7 days". When that section would hold a title on the whole list, the filtered page ends with a line that counts them and links to the whole list, "1 title left your list in the last 7 days. Show the whole list." or "2 titles left …", so a title removed under a filter can still be put back (added after the review of Task 8, by the controller's decision).
   Under a filter that holds no title, the count joins the filter's own sentence in one paragraph with one link: "Nothing on your list is waiting to be fetched. 1 title left your list in the last 7 days. Show the whole list."
21. A chosen filter with no title says so in a sentence and links to the whole list: "Nothing on your list is being fetched.", "Nothing on your list is waiting to be fetched.", "DMM has found everything on your list that it searched for." and "Nothing on your list has incomplete details."
22. When the person's progress cannot be read, the filters still work: the page already draws one list then.

## Approaches

Where the states are gathered:

- Filters with counts on My watchlist (chosen).
  The page still opens on what the person picks up next, as `DESIGN.md` asks, and the Library page has the same control.
- A group "Not in the library yet" above "Continue watching".
  It needs no press, but it puts what cannot be watched first on a page that is for what can.
- A page of its own for every user's missing titles.
  That serves an admin; the owner asked about the watchlist.

How a page learns which episodes are missing:

- The episode monitor records its plan (chosen).
  The plan is exactly what DMM wants and has not got, and a page reads it without asking another service.
- The page works it out from TMDB's air dates.
  It would ask TMDB once per show per page, which is slow and can fail.
- The page reads the fetch misses alone.
  It needs no new record, but it cannot show an episode that waits, and a miss outlives the wish for its episode.

What is done about a stuck copy:

- DMM replaces it after 24 hours, under the setting that already times a fetch (chosen by the owner).
  One rule covers every copy, and no page needs a state for it: the title reads "Fetching" until the copy is replaced, and then whatever its new copy or its search gives.
- The pages show a fifth state, "Stuck", and DMM does nothing.
  This was the first design; it shows the fault and leaves it to the person.

## Constraints

- The pages' words follow `DESIGN.md`: DMM acts, "the library", "the debrid service", "film", no "download", no "torrent".
- A filter is a pill, the shape `DESIGN.md` keeps for filters, and the row fits a window 320 pixels wide.
- The record of the episodes is the monitor's to write and can be rebuilt by one run, so it is not one of the authoritative tables.
  Neither is the time a torrent was first seen stuck: losing it starts its time again.
- The browser suite draws every new line and filter, and `docs/clickthrough.md` is generated from it.

## Calls made while writing this

- A torrent that gives no speed is stuck when nothing more of it arrives (rule 1).
  Real-Debrid gives seeders only in some states (downloading, magnet conversion) and speed only in others (downloading, compressing, uploading), and today's check, which reads progress alone, must go on covering a listing without them.
- A stuck copy is deleted whatever the lists say, as a dead one is, and another release is fetched only where a dead copy's would be (rule 5).
  The owner agreed to the replacement "once its title is on a list"; a stuck copy of a title on no list can be watched by nobody, and one rule for both is simpler than two.
- Every stored value below 86 400 is raised once (rule 4), so that the owner's deployment, and any other set up before this build, gets the 24 hours without a visit to the Settings page.
  A deployment whose admin chose a shorter time on purpose is raised too, is told so in the log, and can set it back.
- No page shows that a copy is stuck: by the time the 24 hours are over, DMM has replaced it.
- The two records are kept in the database, each in a table of its own, so that a restart empties neither.
- One ribbon per card on every page (rule 13), also under a filter whose state is not the ribbon's: the line names each state.
- A show whose available copy gives no episode codes shows no episode's state (rule 11).
- An episode's ribbon takes the place of "Kept" (rule 13).
- The order of the filters: what DMM is at work on first, then what waits, then the two a person may act on.
- The episode codes are written as the library writes them, "S02E05".

## Left to the builder

- The name of the address's parameter and its values, and the sentence of each empty filter.
- The tables' names and the shape of their rows, and whether the schema's version changes.
- How the one raise of rule 4 is remembered.
- How the line of rule 14 joins whose list the title is on, which My watchlist's cards say after the state.
- The new words of the Settings page for the stall timeout, and the changes to `DESIGN.md` that the filters need, marked for the owner to read.
