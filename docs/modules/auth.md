# `auth.rs`

Password hashing, session tokens, the sign-in throttle and sign-in itself.
Nothing in it logs or formats a password, a hash or a token.

`hash_password` makes an Argon2id PHC string with a random 16-byte salt and the crate's default parameters.
Test builds use the cheapest valid parameters instead, because debug builds make the defaults slow and many tests create users.
`verify_password` reads the parameters from the PHC string, so a hash made with either set verifies, and a malformed hash is a mismatch.
Salt and token bytes come from the `rand` crate.

`new_token` returns 32 random bytes as 64 hex characters.
`SESSION_TTL_SECS` is 30 days and `MIN_PASSWORD_CHARS` is 8.

`SignInThrottle` locks a name for 60 seconds after its fifth failure inside 15 minutes.
`check` returns the wait left, counted from the last failure.
Names are trimmed and lowercased, so `Sam` and ` sam ` share one count.
A name is keyed by its first 100 characters, because the sign-in form can carry a name of up to 64 KiB.
`record_success` clears a name.
The state is in memory only, behind a `std::sync::Mutex`.
Failures older than 15 minutes are dropped, and the map never holds more than 10,000 names; the ones whose last failure is oldest go first.

## Sign-in

`sign_in(store, jellyfin, throttle, name, password, now)` returns a `SignIn`: `Ok { user, token }`, `WrongCredentials`, `Throttled(wait)`, `JellyfinUnreachable` or `SessionNotStored`.
`SignIn` has no `Debug`, so a token cannot be printed by accident.

1. The throttle is checked before anything else for that name.
2. The name is matched against each user's `name`, and failing that against each user's `jellyfin_username`, without regard to case or surrounding spaces.
   Names are unique and so are Jellyfin links, so each step finds at most one user.
3. The password is checked against the user's local hash.
   An unknown name, or a user with no local hash, is checked against a fixed dummy hash made with the same parameters as a real one, and that result is thrown away, so the attempt costs the same.
4. A local hash that verifies signs in.
5. Otherwise, for a user with both `jellyfin_user_id` and `jellyfin_username` while Jellyfin is configured, `JellyfinClient::authenticate(jellyfin_username, password)` decides.
   It must sign in the linked account: the id Jellyfin answers with has to equal `jellyfin_user_id`, compared without regard to case or dashes (`jellyfin_client::same_id`), and any other id is `WrongCredentials`.
   A refusal is `WrongCredentials`, and an error is `JellyfinUnreachable`.
6. An empty password is `WrongCredentials` and never reaches Jellyfin, because Jellyfin signs a passwordless account in with one.

A success stores a session that expires `SESSION_TTL_SECS` after `now` and clears the name's failures.
`WrongCredentials` records a failure.
`JellyfinUnreachable` records nothing, and neither does `SessionNotStored`, which means the password was right but the store could not save the session.

Password checks run through `tokio::task::spawn_blocking`, at most four at a time (`VERIFY_SLOTS`), because each Argon2 check with the default parameters holds about 19 MiB and the sign-in form is open to anyone who can reach it.
The throttle is checked a second time once a check slot is free.
Attempts sent together all pass the first check before any of them has failed, so without the second one they would all be checked; with it, only the attempts already holding a slot when the name locks can get past the lock.
