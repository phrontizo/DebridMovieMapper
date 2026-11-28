# `users.rs`

The record types for web UI accounts and sessions.
`Role` is `Admin` or `User`.
`UserRecord` holds a 16-character hex id, the name, the role, an optional Argon2id password hash, the optional Jellyfin user id and name, `created_at` and `tracking_since` (when watch tracking began for the user).
Its `Debug` prints `password_hash` as `<redacted>` whether or not one is set.
`SessionRecord` holds the owning `user_id` and an `expires_at` time.
`Store` persists both (see `store.md`); this module has no logic of its own yet.
