# `picking.rs`

A pick: an admin's choice of a release for a film or an episode.
The rule numbers are those of the design `docs/superpowers/specs/2026-12-15-releases-behind-a-title-design.md`.
This module holds the stored types of a pick; the store keeps them in its `pick_requests` and `slot_picks` tables (`store.md`).

## A request

A `PickRequest` is the pick as the title page records it (rule 10).
It holds the `PickScope`, the release's hash in lower case, what the release holds (`release::Holds`), the hashes ranked above it in the list it was picked from, the admin's id and name, the time, and its `PickState`.
A `PickScope` is the title (`torrents::TitleRef`) and, for a show, the episode searched.
`key` gives its key in `pick_requests`: `m|<id>` for a film, and `s|<id>|<season>|<episode>` for an episode.
There is one request per key.

`PickState` says how far the pick has got (rule 21).
`Waiting` is recorded and not yet added.
`Fetching { since }` is added and not yet ready at the debrid service.
`Checking` is ready and being checked.
`Passed { slot_files }` passed its checks and holds the slots it fills, each with its file's path, for the swap.
`Failed { reason, at }` failed, with the blacklist's reason.
`in_flight` is true for `Fetching`, `Checking` and `Passed`: while a request of a scope is in flight, `Store::put_pick_request` refuses another pick of that scope, and a waiting or failed request is replaced.

## A slot's mark

A `SlotPick` is the mark of a pick on one slot it filled (rule 16): the picked release's hash, the releases passed over for that slot, the admin's id and the time.
`slot_picks` keeps it under the slot's key.
It is live while the slot's `selection` row names its hash, and the store removes it with any write that puts another hash in the slot or removes the slot, so a pick ends when it is replaced or its copy goes (rule 20).
