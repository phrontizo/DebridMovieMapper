# `keeping.rs`

What keeps a torrent in the library: rules 22 to 27 and 31 of the design `docs/superpowers/specs/2026-12-08-torrent-holds-files-design.md`.
Every function is pure, over the torrent records, the lists, the leaving times and the provider listing that the caller reads.
A title is a `TitleKey`, `(MediaType, TMDB id)`.

A counting torrent holds some titles as its own: every title of a torrent added directly, and of a torrent DMM fetched the title it was fetched for (ruling 21 of the torrent-holds-files plan).
For a fetched torrent that is the title `fetched_for` names when the record holds it, and otherwise, while its files are unread, its one title.
Whether DMM fetched it is read from `origin` alone.
`waiting_for_the_designated_user` gives every title that a counting torrent holds as its own, that is on no list and that has no leaving time (rule 26 and ruling 21).
`watchlist::maintain_lists` puts exactly these titles on the designated user's list, so a hand-added set of 24 films makes 24 entries, and a fetched title whose leaving time was never written goes to that user too.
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

`protected` says whether dedup leaves a torrent alone (rule 31).
A torrent is protected when it was added directly and holds a file DMM could not place (`TorrentRecord::holds_unplaced_file`): a file placed on nothing, or a show's file that maps to no episode.
A smaller file of a film beside the film's copy does not protect it, a torrent DMM fetched is never protected, and the list rule still removes a protected torrent.

`holders` gives the hashes of the counting records that hold a title.

`kept_until` gives the titles `kept_titles` gives, each with when it stops being kept: never while the lists do not change, for a title on a list or waiting for the designated user, and at the end of its delay for one kept by its delay.
`TorrentsByTitle` indexes the counting torrents in the account by the titles they hold, once for a page, also a placed torrent DMM is still checking (`Pending`), since the tree serves all its titles (rule 6).
`stays_with` says why a title stays in the library at a given moment although nothing else keeps it (rules 24 and 57).
It looks among the torrents of the index that hold the title and a title kept at that moment, which the list rule does not remove then.
A torrent with a title kept while the lists do not change comes first, then the one whose kept titles are kept longest, then the first by hash, so the title it names is kept at least as long as any other that keeps this title.
It returns a `StaysWith`: `named` is that torrent's one kept title when it holds exactly one, `titles_in_set` how many titles the torrent holds, and `all_films` whether each of them is a film, so a page can say "a set of 24 films" or "a set of 3 titles" (ruling 10 of the plan).
It gives nothing for a title kept at that moment, and for one no such torrent holds.
`holds_as_its_own` says whether a record holds a title as its own, so a title's page can tell a copy DMM fetched for that title from one that came with another (rule 58).

A record that is only shown (`TorrentRecord::shown_only`, rule 7) counts for nothing here.
It keeps no title, makes no title wait for the designated user, is not among a title's holders, and is never named for removal.

`tasks::plan_reconcile_ops` plans the reconcile job's removals with `kept_titles` and `list_rule_removals`, and `tasks::still_due_for_removal` asks them again just before each torrent's deletes.
`tasks::dedup_owned` gives dedup the titles `kept_titles` names, and `tasks::plan_dedup` leaves out a torrent `protected` names.
`watchlist::maintain_lists` reads `waiting_for_the_designated_user`, and `setup::gather` reads `only_came_along`.
The library's cards read `kept_until`, `TorrentsByTitle` and `stays_with` (`ui::model`): a title with a leaving time is asked about at the moment its own delay runs out, when the list rule would remove what holds it, and any other title now (`docs/modules/ui.md`).
A title's page reads `holders` and `holds_as_its_own` (`ui/pages/title.rs`).
