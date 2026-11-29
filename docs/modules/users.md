# `users.rs`

The record types for web UI accounts and sessions.
`Role` is `Admin` or `User`.
`UserRecord` holds a 16-character hex id, the name, the role, an optional Argon2id password hash, the optional Jellyfin user id and name, `created_at` and `tracking_since` (when watch tracking began for the user).
Its `Debug` prints `password_hash` as `<redacted>` whether or not one is set.
`SessionRecord` holds the owning `user_id` and an `expires_at` time.
`Store` persists both (see `store.md`).

The functions `add_user`, `remove_user`, `set_password`, `set_role`, `link_jellyfin` and `link_jellyfin_with_reading` check the rules before they write.
They return a `UserError`; its `Store` variant carries only the store error's text.
A name is 1 to 40 characters after trimming and is unique without regard to case; the stored name keeps the case the admin typed.
A user needs a password (at least 8 characters) or a Jellyfin link, and a Jellyfin account links to one user, by its id and by its user name.
One user's name is never another user's Jellyfin user name, and a link's user name is never another user's name: sign-in looks a typed name up as a name first and as a Jellyfin user name second, so either would let one user take over the name another signs in with.
A user's own name may be their own Jellyfin user name.
`validate_new(existing, new)` holds these rules as a pure check of a `NewUser` against the users that exist, each given as its name and its link (Jellyfin id, user name), and returns the first `UserError` in `add_user`'s order: the name, a password or a link, the password length, then the name taken, the two name rules (`NameTaken`), and the link taken (`JellyfinAccountTaken`).
`add_user` calls it and then checks `AdminNeedsLocalPassword` itself, since that needs more than the names and links.
`link_jellyfin` calls it for the user as they would be with the new link, so the two name rules and the link rule hold when a link is added later; `link_jellyfin_with_reading` makes the same check.
First-start setup checks each user it adds to its draft with it (`setup.md`).
`link_jellyfin` sets `tracking_since` to the time of the link when it was unset, `link_jellyfin_with_reading` sets it to the time of every link it makes, and a new user created with a link starts tracking at creation.
At least one admin must keep a local password.
Removing or demoting the last such admin fails with `LastAdmin`, and clearing the last such admin's password fails with `AdminNeedsLocalPassword`.
The same error stops the first admin being created with only a Jellyfin link; a later admin may have only a link while another admin keeps a password.
Ids are 16 lowercase hex characters from 8 random bytes.
One lock serialises the changes, so two admin requests cannot interleave a check and a write.
`user_changes_guard()` returns that lock's guard to code elsewhere that must not interleave with a user change.
A list add in the UI holds it while it reads the user's watch state and writes the entry (`ui.md`), so the add cannot fall between a link's reading and the `counts_from` changes the link writes from that reading.
`remove_user` wraps `Store::remove_user` and returns its `RemovalPreview`: the titles in the library that started leaving, and the listed ones the library does not hold, which are no longer fetched.

`link_jellyfin_with_reading(store, jellyfin, id, link, now)` links a user to a Jellyfin account and takes that account's reading of their watch state as part of the link, holding the same lock.
Nothing the reading brings takes an entry off the user's list, whatever the entry counts from.
Linking a user weeks after they were made brings in years of plays, and without this every entry for a title they had already finished would come off as finished at the next list maintenance.
It works in this order:

1. It finds the user and makes the checks `link_jellyfin` makes for a link.
   When one fails, Jellyfin is not asked and nothing is written.
2. A failed read of `JellyfinClient::user_items` for the chosen account returns `UserError::JellyfinUnreadable` and writes nothing.
3. `jellyfin_sync::updates_for` turns the items into updates against the user's stored state of the titles they cover (`jellyfin_sync::stored_state_of`, which the sync uses too).
   An undated item is timed at `now - 1`, and any time at or after `now` is lowered to `now - 1`, since everything in the reading happened before the link.
4. Every entry of the user is judged against the state the user will have once the updates are applied.
   An entry with no `counts_from` is judged by `watchlist::counts_as_finished`, the rule first-start setup uses, with the show's title record in the store; TMDB is not asked.
   For a title the reading does not cover, the stored state is read with `Store::try_get_watch`, and when it cannot be read the link returns `UserError::Store` and writes nothing.
   An entry that counts from a time `c` is compared on `watched(Some(c))` for its title, in the stored state and in the state after the reading.
   Either kind moves to count from `now` with a `ListChange::CountFrom`, the first when its title counts as finished and the second when the reading adds anything to what it counts.
5. The writes come last: the `counts_from` changes, then the watch state, then the user record with the link and `tracking_since = now`.

The list rules can run between any two of those writes, and in that order they never see a play from the reading that an entry counts.
A `CountFrom` names the `counts_from` it was decided on, so the store skips it when the entry changed in the meantime.
The new `tracking_since` means nothing in the reading counts as the user starting a title, which also holds when a link replaces another.
A failed write returns `UserError::Store` and keeps the writes before it.
Trying again is safe: the retry judges every entry against what the store then holds, so an entry an earlier try moved to its own `now` moves again to the retry's `now` when the new reading's undated plays fall after it.
It returns a `LinkReading` with the number of watch items it wrote and the number of entries it set to count from the link (`already_finished`).
A show the user is partway through keeps no `counts_from`, so its watched episodes are still not fetched again.
A play dated after an entry's `counts_from` and before the link moves the entry to the link, although the re-watching rule would count it: it reached the service as history, and keeping the title is the safe reading; the user can remove it by hand.
