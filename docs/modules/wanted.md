# `wanted.rs`

The pure core of what the watchlist jobs fetch: no store, no network, no clock and no async.
The caller passes one `TitleView` per title, and `reconcile_title` returns its `Action`s: `AcquireMovie` or `AcquireEpisode`.
A `TitleView` holds the title's listers, its owned group (`Owned`), its aired episodes and its leaving time.
A `Lister` is one user whose list holds the title: the user id, the episodes that user watched to the end from the entry's `counts_from` on, the entry's keep-forever mark, and the time it was added when it was added in the UI.
`reconcile_title` plans nothing for a title nobody lists, whatever its leaving time says.
Removal is the list rule's, which works torrent by torrent (`keeping.md`); `removal_due` says when a leaving time's delay has run out, `REMOVAL_DELAY_SECS` after it, and the list rule reads it.
A listed movie is fetched when the library has no copy of it or no copy is present.
A listed show gets every aired regular episode that no present or `Pending` copy covers, except one every lister has watched.
When any lister keeps the title forever, an episode the library owned is fetched even if every lister has watched it.
`Owned` carries `available`, `owned_episodes` (every episode the group owns) and `covered_episodes` (those a present or `Pending` copy supplies), and only covered episodes count as available.
The group holds every torrent that holds the title, whatever title it was fetched for, so a film held only inside another title's torrent is in the library and is not fetched (rule 32 of the torrent-holds-files design).
Specials (`SPECIALS_SEASON` = 0) are outside the regular run (`is_regular_episode`): they are never fetched, and `watchlist::show_finished` ignores them.
