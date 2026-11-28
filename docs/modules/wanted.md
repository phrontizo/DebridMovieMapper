# `wanted.rs`

The pure reconcile core of the watchlist lifecycle: no store, no network, no clock and no async.
The caller passes one `TitleView` per title and the time, and `reconcile_title` returns its `Action`s: `AcquireMovie`, `AcquireEpisode` or `Remove`.
A `TitleView` holds the title's listers, its owned group (`Owned`), its aired episodes, its leaving time and whether it is exempt from removal.
A `Lister` is one user whose list holds the title: the user id, the episodes that user watched to the end from the entry's `counts_from` on, the entry's keep-forever mark, and the time it was added when it was added in the UI.
A title nobody lists is removed once it is owned, not exempt, and `removal_due`, that is `REMOVAL_DELAY_SECS` after its leaving time.
A title with no leaving time is never removed, and neither is a title with a lister, whatever its leaving time says.
`Remove` names one representative hash; the caller removes every copy of the title, whoever added it.
A listed movie is fetched when the library has no copy of it or no copy is present.
A listed show gets every aired regular episode that no present or `Pending` copy covers, except one every lister has watched.
When any lister keeps the title forever, an episode the library owned is fetched even if every lister has watched it.
`Owned` carries `owned_episodes` (every episode the group owns) and `covered_episodes` (those a present or `Pending` copy supplies), and only covered episodes count as available.
Specials (`SPECIALS_SEASON` = 0) are outside the regular run (`is_regular_episode`): they are never fetched, and `watchlist::show_finished` ignores them.
