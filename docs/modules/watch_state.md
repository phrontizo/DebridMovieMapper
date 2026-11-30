# `watch_state.rs`

The model of what a user has watched.
`ItemWatch` is the play state of one movie or episode: its season and episode (`MOVIE_ITEM`, `(0, 0)`, for a movie), whether it was played, the resume position in seconds and when it was last played.
`TitleWatch` holds the items of one title, sorted by season and episode, and two fields for a move to another Jellyfin server (rules 39 to 44 of the settings design), each read with its default when a row lacks it and left out of a row that has neither, so a row from before them reads and is stored as it was.
`server` is the id of the server the state was last in step with, and `unwritten` the items whose stored state is still to be written to it.
`Debug` shows whether a server is set, never its id.
`WatchUpdate` is one change to a user's state for a title, and `Store::merge_watch` applies a batch of them (see `store.md`).
`apply` replaces the state of one item and removes an item that is neither played nor started, which is then no longer unwritten.

`reckon_against(server)` reckons a state against a server (decision 3): with none recorded it records that one and marks nothing, another server's state has every item marked unwritten for this one (`note_unwritten`), and the same server, the ids compared as `jellyfin_client::same_id` compares them, changes nothing.
`take_report(item)` takes a report of an item from the server the state is reckoned against.
An item still unwritten takes `merged(stored, reported)` and stays unwritten, so a report that it is unplayed does not clear the mark (rule 41); any other item takes the report as `apply` does.
`merged` is rule 42: a report with no play and no position is no news, and otherwise a played mark on either side is kept, the position is the one of the side played later (the stored one when the times are equal, a dated time being later than none), and the time is the later one.
`settle(planned, written)` stores what was written and takes the item off `unwritten`, while the stored item is still the one the write was worked out from or is already the written one; otherwise it changes nothing and the next run works it out again.
`watched` returns the items watched to the end, which means played with no resume position, and when `counts_from` is set only those last played at or after it.
`last_activity` returns the newest play time among items that are played or have a resume position.

`fetch_pacing.rs` is described in `fetch_pacing.md`.
`titles.rs` is described in `titles.md`.
