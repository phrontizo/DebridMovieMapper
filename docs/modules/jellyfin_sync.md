# `jellyfin_sync.rs`

Copies each linked user's Jellyfin watch state into the store.
The list rules (`watchlist::maintain_lists`) and the watchlist jobs read the stored state.
`WEBHOOK_SECRET` (`webhook_secret`) is the `ui_settings` key of the secret the Jellyfin webhook URL carries; first-start setup generates it (`setup.md`), and nothing logs it.
First-start setup also folds `updates_for` over each linked user's items to read their watch state without storing it, and `users::link_jellyfin_with_reading` folds it over a user's items to take their first reading with a link.

`titles_of_item` maps a Jellyfin item to the titles and `(season, episode)` items it stands for.
It first tries the item's path.
The path must lie under the mount path as a whole path prefix, so `/media` covers `/media/Movies/...` and not `/mediafiles/Movies/...`, and a trailing slash on the mount does not matter.
The first folder below the mount is `Movies` (for a movie) or `Shows` (for an episode), and the next folder name must end in exactly ` [tmdbid-N]`, the form `vfs.rs` writes for an identified title.
A name with text after the bracket, a non-digit in the id or no title before the suffix does not match.
A show's file name goes through `vfs::parse_se_all`, so a double episode yields two items.
When the path gives no mapping, the item falls back to Jellyfin's TMDB id (a movie's own, a series' for an episode) with its season and episode.
An item with neither is left out.

`updates_for` builds one `WatchUpdate` per title item.
When several Jellyfin items map to the same title item, it folds them into one report first, so the result does not depend on the order Jellyfin lists them in.
A played or started report beats an unplayed one, then the later `last_played_at` wins (a dated report beats an undated one), then a report with a resume position beats one without.
The rules below apply to the folded report.
An item that is neither played nor started is left out when the store holds no state for it, because applying it would change nothing.
When the store does hold state for it, the update is kept, which is how marking an item unplayed in Jellyfin clears it.
An item with no `last_played_at` that is played or has a resume position keeps the stored time when its played mark and position are unchanged, and takes the time of the pass otherwise.

`sync_user` reads the user's items first, then the stored state of the titles they map to (`stored_state_of`, which `users::link_jellyfin_with_reading` uses too), then calls `Store::merge_watch` once.
If the read fails it returns the error and writes nothing.
On a user's first reading, when the store holds no watch state for them at all (`Store::has_watch_state`), an undated item is timed one second before their `tracking_since`, or before the sync when that is unset.
Everything a first reading reports happened before tracking began, and an undated item timed at the sync would count as the user having just started the title, putting it on their list.
When `has_watch_state` cannot read the table, the sync fails and writes nothing.
Linking an existing user takes their first reading with the link instead (`users::link_jellyfin_with_reading`, `users.md`), and adding a user with a link in the UI calls `sync_user` once straight away (`ui.md`).
A title Jellyfin no longer reports keeps its stored state.

`sync_all` takes the store and the client, and syncs every user with a `jellyfin_user_id`.
A user whose read fails counts as failed and none of their state changes.
It returns a `SyncOutcome` of `synced` and `failed` counts.
Log lines name a user by id and give counts, never a title, a path or an item name.

`sync_and_maintain_lists` is the body of the Jellyfin job: `sync_all`, then `watchlist::maintain_lists` over the stored state.
A user whose read failed keeps their previous state, so no list changes on the strength of a failed read.
A failed list write is logged at warn, and the sync's outcome is returned all the same.
Before first-start setup is finished the sync still stores watch state, and `maintain_lists` changes nothing.
