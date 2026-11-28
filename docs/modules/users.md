# `users.rs`

The record types for web UI accounts and sessions.
`Role` is `Admin` or `User`.
`UserRecord` holds a 16-character hex id, the name, the role, an optional Argon2id password hash, the optional Jellyfin user id and name, `created_at` and `tracking_since` (when watch tracking began for the user).
Its `Debug` prints `password_hash` as `<redacted>` whether or not one is set.
`SessionRecord` holds the owning `user_id` and an `expires_at` time.
`Store` persists both (see `store.md`).

The functions `add_user`, `remove_user`, `set_password`, `set_role` and `link_jellyfin` check the rules before they write.
They return a `UserError`; its `Store` variant carries only the store error's text.
A name is 1 to 40 characters after trimming and is unique without regard to case; the stored name keeps the case the admin typed.
A user needs a password (at least 8 characters) or a Jellyfin link, and a Jellyfin account links to one user.
Linking sets `tracking_since` to the time of the link when it was unset, and a new user created with a link starts tracking at creation.
At least one admin must keep a local password.
Removing or demoting the last such admin fails with `LastAdmin`, and clearing the last such admin's password fails with `AdminNeedsLocalPassword`.
The same error stops the first admin being created with only a Jellyfin link; a later admin may have only a link while another admin keeps a password.
Ids are 16 lowercase hex characters from 8 random bytes.
One lock serialises the changes, so two admin requests cannot interleave a check and a write.
`remove_user` wraps `Store::remove_user` and returns the titles that started leaving.
