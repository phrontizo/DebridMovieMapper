# `keeping.rs`

What keeps a torrent in the library: rules 22 to 27 and 31 of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`, and ruling 23 of its plan.
Every function is pure, over the torrent records, the lists, the leaving times and the provider listing that the caller reads.
A title is a `TitleKey`, `(MediaType, TMDB id)`.

A counting torrent holds some titles as its own: every title of a torrent added directly, and of a torrent DMM fetched the title it was fetched for (ruling 21 of the torrent-holds-files plan).
For a fetched torrent that is the title `fetched_for` names when the record holds it, and otherwise, while its files are unread, its one title.
Whether DMM fetched it is read from `origin` alone.
`waiting_for_the_designated_user` gives every title that a counting torrent holds as its own, that is on no list and that has no leaving time (rule 26 and ruling 21).
`watchlist::maintain_lists` puts exactly these titles on the designated user's list, so a hand-added set of 24 films makes 24 entries, and a fetched title whose leaving time was never written goes to that user too.
A torrent the account mirror has not recorded counts for nothing here, including one it left for the next tick because its show's episode numbers changed after the tick placed it (ruling 24, `tasks.md`); its titles wait from the tick that records it.
Only a title that is in the library through torrents DMM fetched for other titles waits for nobody (rule 27).
It goes on nobody's list and gets no leaving time, can still be played, and a user who starts watching it gets it on their list by the list rules.
`only_came_along` says whether a title is such a title: a counting torrent holds it and none holds it as its own.
First-start setup gives such a title no row.
A title a counting torrent holds that is on no list and has no leaving time therefore either waits or only came along, never both.

`kept_titles` gives the titles that are kept at a given time (rule 23).
A title is kept while it is on a list, while its leaving time is less than `REMOVAL_DELAY_SECS` old (`wanted::removal_due`), and while it waits for the designated user.
`titles_due` gives the other side of the delay (rule 24): the titles on no list whose leaving time is at least `REMOVAL_DELAY_SECS` old.
`listed_and_leaving` turns one read of the lists (`Store::list_snapshot`) into the set of titles on a list and the map of leaving times that these functions take.

`list_rule_removals` names the torrents the list rule removes, each whole (rules 22, 24 and 25).
It names a counting record that holds a title whose delay has run out and no title that is kept.
A title nobody lists therefore stays while a torrent that holds it is kept for another title, and a set DMM fetched for one film goes with that film, whatever else it holds.
A torrent in the account whose files DMM has not read yet is left alone.
Once that torrent has left the account its record is named, with `in_account` false, and only the record goes.
Each `ListRemoval` carries the hash, whether the torrent is in the account, and the titles it holds whose delay has run out.
It never names a set DMM could not split (`is_unsplit_set`, below), whatever is due, and whether or not the listing shows it.
The account mirror forgets the record of a torrent added directly once two trusted listings in a row lack it (`tasks::reap_absent_mirror_owned`), so a single listing that misses the set cannot make the list rule forget it.
The set's film keeps its leaving time while the set's record holds it, since `Store::clear_leaving_where_unowned` clears only the leaving time of a title no counting record holds.
So the film stays due: it does not wait for the designated user and go back on that user's list, and a plain torrent that holds only that film and no kept title still goes.
When the set is deleted by hand at the debrid service, the scan drops its cached listing at once, so the pages no longer count it as in the account, but its record stays until the mirror's reap forgets it, up to a day and one scan later (the first trusted listing on or after the daily maintenance notes it, and the next trusted listing reaps it, `tasks::reap_absent_mirror_owned`).
In that interval the film reads "Leaving on" its old, past day, is under the Leaving filter, and the watchlist offers "Put back", which fetches it again.
Once the record is gone, the next reconcile clears the leaving time and the film leaves the library page.
This is the price of not trusting one listing: naming an absent set to the list rule, as rule 25 does for any other torrent, would let a listing that misses the set forget it.

`protected` says whether dedup and an upgrade's prune leave a torrent alone, of three kinds.
One is rule 31's: a torrent added directly that holds a file DMM could not place (`TorrentRecord::holds_unplaced_file`), a file placed on nothing or a show's file that maps to no episode.
An extra set beside a show whose episode the torrent holds in another file is no such file (`torrents.md`).
A smaller file of a film beside the film's copy does not protect it, a torrent DMM fetched is never protected by this kind, and the list rule still removes such a torrent unless it is also a set DMM could not split.
The second is a set DMM could not split, which the list rule never removes either.
A torrent can be both, such as one placing split into a film and a file of feature length that it searched for and found nothing: the list rule does not remove it.
The third is a torrent, however it arrived, that holds a file whose name gives only episodes TMDB does not list (`FileNumbering::NotInTmdb`, rule 12 of the episode numbering design), such as a file of Netflix's cut of Money Heist's first season, and places no episode of that file's show (ruling 21, `a_torrent_holding_only_files_tmdb_has_no_episode_for_is_protected`).
Such a file fills no slot, so a copy left with no episode of the show would otherwise have nothing to be weighed on.
Episodes of another show in the same torrent do not count.
A copy DMM fetched that also places episodes of the show, such as a complete Money Heist set holding Netflix's cut of Parts 1 and 2, is weighed by dedup, the prunes and pack correction on its placed episodes like any other (`a_torrent_placing_episodes_of_the_show_is_weighed_on_them`).
Ruling 21 covers copies DMM fetched only.
A copy added directly keeps rule 31: its Netflix-cut file sits beside the show with no episode, a file DMM could not place, so the copy is protected whatever episodes it also places.
The list rule is unchanged by it.
A copy DMM fetched that placing again left with no episode of its show (`renumber.md`) is kept by this kind until its show leaves, and then the list rule removes it with the show (decision 4, `a_copy_that_lost_its_episodes_leaves_with_its_show`).

`is_unsplit_set` says whether a record is a set DMM could not split (ruling 23 of the plan).
It is one when the torrent was added directly, its files are read, it holds one title, a file is placed on that title as a film, and another video file of at least `acquire::FEATURE_MIN_BYTES` (700 MB) is a copy of nothing, beside the film or beside no title, whose name does not show it to be the film itself.
A name shows that only when it reads as the film's own title and carries the film's year (`placing::names_the_film`, placing's own reading of a name, against the title and year the record holds for the film).
Ruling 17 splits a torrent only when its file names tell two titles apart, so a hand-added torrent of several films whose names carry no year is read as one film with the other films beside it, and so is one with an undated film and a smaller dated one (`Toy.Story.3.mkv` and `Toy.Story.2.1999.mkv`), since one dated name makes one key.
So a file with an undated name (`Extended Cut.mkv`), the film's title with another year (`Dune.1984.mkv` beside Dune of 2021), another title with the film's year, or a sequel's title (`Toy.Story.2.1995.mkv` beside Toy Story of 1995) makes a set; a second cut named `Skyfall.2012.Alternate.Cut.mkv` beside Skyfall of 2012 does not, and rule 31 lets its torrent go.
A film whose year the record does not know has no name that shows it, so every such file makes a set.
The test errs towards keeping: a dated name whose title or year differs from TMDB's for the film also makes a set, even for a second cut of the film (`docs/design/watchlists.md`, rule 8).
The other way round, a file of another film whose name reads as the film's own title and year, such as a namesake of the same year, or a same-year `Part 2` beside a film TMDB calls by the bare stem, shows the film; placing reads it as the same title too.
A torrent DMM fetched is never one, and nor is one whose files are unread or that holds two titles.
A file a person placed, set to nothing included, is never what DMM could not place: `protected` and `is_unsplit_set` take the release's corrections and leave such a file out (`placed_by_a_person`), so a making-of an admin said is nothing neither protects its torrent nor makes it a set.
`list_rule_removals` and `TorrentsByTitle::new` take every release's corrections (`AllCorrections`) for the same reason.
So the upgrade prune's carve-out for a torrent added directly whose files are unread (ruling 26, `upgrade::prunable_after_swap`) never meets an unsplit set, whose files are read by definition.
`observe`'s reap of a dead or stuck torrent asks neither kind, so it removes a set the debrid service reports dead, or that has been stuck for `STALL_TIMEOUT_SECS`, as it does any such torrent.
The test is a function of this module, and not a method of `TorrentRecord`, because placing already uses the record's types.

`holders` gives the hashes of the counting records that hold a title.

`kept_until` gives the titles `kept_titles` gives, each with when it stops being kept: never while the lists do not change, for a title on a list or waiting for the designated user, and at the end of its delay for one kept by its delay.
`TorrentsByTitle` indexes the counting torrents in the account by the titles they hold, once for a page, also a placed torrent DMM is still checking (`Pending`), since the tree serves all its titles (rule 6).
`stays_with` says why a title stays in the library at a given moment although nothing else keeps it (rules 24 and 57).
It looks among the torrents of the index that hold the title and a title kept at that moment, which the list rule does not remove then.
A torrent with a title kept while the lists do not change comes first, then the one whose kept titles are kept longest, then the first by hash, so the title it names is kept at least as long as any other that keeps this title.
It returns a `StaysWith`: `named` is that torrent's one kept title when it holds exactly one, `titles_in_set` how many titles the torrent holds, and `all_films` whether each of them is a film, so a page can say "a set of 24 films" or "a set of 3 titles" (ruling 10 of the plan).
It gives nothing for a title kept at that moment, and for one no such torrent holds.
`stays_in_an_unsplit_set` says whether a title stays at a given moment because a torrent of the index that holds it is a set DMM could not split (ruling 23), and is false for a title kept at that moment, as `stays_with` gives nothing for one.
The index marks each torrent that is such a set as it is built.
`holds_as_its_own` says whether a record holds a title as its own, so a title's page can tell a copy DMM fetched for that title from one that came with another (rule 58).

A record that is only shown (`TorrentRecord::shown_only`, rule 7) counts for nothing here.
It keeps no title, makes no title wait for the designated user, is not among a title's holders, and is never named for removal.

`tasks::plan_reconcile_ops` plans the reconcile job's removals with `kept_titles` and `list_rule_removals`, and `tasks::still_due_for_removal` asks them again just before each torrent's deletes.
`tasks::dedup_owned` gives dedup the titles `kept_titles` names, and `tasks::plan_dedup` leaves out a torrent `protected` names.
`watchlist::maintain_lists` reads `waiting_for_the_designated_user`, and `setup::gather` reads `only_came_along`.
The library's cards read `kept_until`, `TorrentsByTitle`, `stays_with` and `stays_in_an_unsplit_set` (`ui::model`): a title with a leaving time is asked about at the moment its own delay runs out, when the list rule would remove what holds it, and any other title now (`docs/modules/ui.md`).
A title's page reads `holders` and `holds_as_its_own` (`ui/pages/title.rs`).
