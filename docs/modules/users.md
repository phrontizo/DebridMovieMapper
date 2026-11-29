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
Linking sets `tracking_since` to the time of the link when it was unset, and a new user created with a link starts tracking at creation.
At least one admin must keep a local password.
Removing or demoting the last such admin fails with `LastAdmin`, and clearing the last such admin's password fails with `AdminNeedsLocalPassword`.
The same error stops the first admin being created with only a Jellyfin link; a later admin may have only a link while another admin keeps a password.
Ids are 16 lowercase hex characters from 8 random bytes.
One lock serialises the changes, so two admin requests cannot interleave a check and a write.
`remove_user` wraps `Store::remove_user` and returns the titles that started leaving.

`link_jellyfin_with_reading(store, jellyfin, id, link, now)` links an existing user to a Jellyfin account and takes their first watch reading as part of the link, holding the same lock.
Linking a user weeks after they were made brings in years of plays, and without this every entry for a title they had already finished would come off as finished at the next list maintenance.
It works in this order:

1. It finds the user and makes the checks `link_jellyfin` makes for a link.
   When one fails, Jellyfin is not asked and nothing is written.
2. A failed read of `JellyfinClient::user_items` for the chosen account returns `UserError::JellyfinUnreadable` and writes nothing.
3. `jellyfin_sync::updates_for` turns the items into updates against the user's stored state.
   An undated item is timed at `now - 1`, and any time at or after `now` is lowered to `now - 1`, since everything in the reading happened before the link.
4. Each of the user's entries with no `counts_from` is judged by `watchlist::counts_as_finished`, the rule first-start setup uses, against the state the user will have once the updates are applied and the show's title record in the store; TMDB is not asked.
   An entry whose title counts as finished gets a `ListChange::CountFrom` to `now`.
5. The writes come last: the `counts_from` changes, then the watch state, then the user record with the link, its `tracking_since` set as `link_jellyfin` sets it.

The list rules can run between any two of those writes, and in that order they never see a finished title without its `counts_from`.
A failed write returns `UserError::Store` and keeps the writes before it, none of which can take a title off a list.
It returns a `LinkReading` with the number of watch items it wrote and the number of entries it set to count from the link (`already_finished`).
A show the user is partway through keeps no `counts_from`, so its watched episodes are still not fetched again.
