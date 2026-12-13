# `watch_state.rs`

The model of what a user has watched.
`ItemWatch` is the play state of one movie or episode: its season and episode (`MOVIE_ITEM`, `(0, 0)`, for a movie), whether it was played, the resume position in seconds and when it was last played.
`TitleWatch` holds the items of one title, sorted by season and episode, two fields for a move to another Jellyfin server (rules 39 to 44 of the settings design) and the cut-offs of plays a correction moved away (below), each read with its default when a row lacks it and left out of a row that has none, so a row from before them reads and is stored as it was.
`server` is the id of the server the state was last in step with, and `unwritten` the items whose stored state is still to be written to it.
`Debug` shows whether a server is set, never its id.
`WatchUpdate` is one change to a user's state for a title, and `Store::merge_watch` applies a batch of them (see `store.md`).
`apply` replaces the state of one item and removes an item that is neither played nor started, which is then no longer unwritten.
It also ends any cut-off for the item (below): a report from a sync reaches `apply` only once `jellyfin_sync::updates_for` has found it dated later than the cut-off, and `apply` of a report is the only thing that ends one (ruling 6).

A correction can move a play from one title or item to another (rules 25 and 26 of the re-match design), and `moved_away` holds a `MovedAway { season, episode, at }` for each item whose play left this title, sorted, with `at` the time of the correction.
`take_out(season, episode, at)` takes the item out and returns it: it is no longer unwritten here, and a cut-off at `at` is kept for it, replacing an earlier one.
With no such item stored it returns nothing and changes nothing.
`put_moved(item, unwritten)` puts an item a correction moved here in its place and marks it unwritten when told to.
A cut-off already kept for the item stays, since the mark Jellyfin holds for it is still the old one: in a swap of two items within one title, both keep the cut-offs the swap gave them (`a_moved_item_goes_in_order_and_keeps_its_cut_off`).
`moved_away_at(season, episode)` gives the cut-off's time, which `jellyfin_sync::updates_for` reads: a report of that item counts only when Jellyfin dates it later.
A state that holds a cut-off is kept though it has no item, and `holds_nothing` says when a state has neither an item nor a cut-off, so its row can be removed (`a_state_whose_last_item_left_still_holds_its_cut_off`).

`reckon_against(server)` reckons a state against a server (decision 3): with none recorded it records that one and marks nothing, another server's state has every item marked unwritten for this one (`note_unwritten`), and the same server, the ids compared as `jellyfin_client::same_id` compares them, changes nothing.
`take_report(item)` takes a report of an item from the server the state is reckoned against.
An item still unwritten takes `merged(stored, reported)` and stays unwritten, so a report that it is unplayed does not clear the mark (rule 41); any other item takes the report as `apply` does.
`merged` is rule 42: a report with no play and no position is no news, and otherwise a played mark on either side is kept, the position is the one of the side played later (the stored one when the times are equal, a dated time being later than none), and the time is the later one.
`settle(planned, written)` stores what was written and takes the item off `unwritten`, while the stored item is still the one the write was worked out from or is already the written one; otherwise it changes nothing and the next run works it out again.
A write is no report from the server, so settling keeps the item's cut-off (`settling_a_moved_item_keeps_its_cut_off`).
`watched` returns the items watched to the end, which means played with no resume position, and when `counts_from` is set only those last played at or after it.
`last_activity` returns the newest play time among items that are played or have a resume position.

`fetch_pacing.rs` is described in `fetch_pacing.md`.
`titles.rs` is described in `titles.md`.
