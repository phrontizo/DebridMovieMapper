# `auth.rs`

Password hashing, session tokens, the sign-in throttle and sign-in itself.
Nothing in it logs or formats a password, a hash or a token.

`hash_password` makes an Argon2id PHC string with a random 16-byte salt and the crate's default parameters, which `production_hasher` holds: version 19, 19456 KiB of memory, 2 passes and 1 lane.
Test builds use the cheapest valid parameters instead, because debug builds make the defaults slow and many tests create users.
A test makes a hash with `production_hasher` and reads those four parameters back from its PHC string.
`verify_password` reads the parameters from the PHC string, so a hash made with either set verifies, and a malformed hash is a mismatch.
Salt and token bytes come from the `rand` crate.

`new_token` returns 32 random bytes as 64 hex characters.
`SESSION_TTL_SECS` is 30 days and `MIN_PASSWORD_CHARS` is 8.

`SignInThrottle` locks a key for 60 seconds after its fifth failure inside 15 minutes.
A key is per user: sign-in passes the user's id, and the typed name only when it matches nobody (below).
`check` returns the wait left, counted from the last failure.
Keys are trimmed and lowercased, so `Sam` and ` sam ` typed for nobody share one count.
A key is cut to its first 100 characters, because the sign-in form can carry a name of up to 64 KiB.
`record_success` clears a key.
The state is in memory only, behind a `std::sync::Mutex`.
Failures older than 15 minutes are dropped, and the map never holds more than 10,000 keys; the ones whose last failure is oldest go first.

## Sign-in

`sign_in(store, jellyfin, throttle, name, password, now)` returns a `SignIn`: `Ok { user, token }`, `WrongCredentials`, `Throttled(wait)`, `JellyfinUnreachable` or `SessionNotStored`.
`SignIn` has no `Debug`, so a token cannot be printed by accident.

1. The name is matched against each user's `name`, and failing that against each user's `jellyfin_username`, without regard to case or surrounding spaces (`find_user`, which the start-up password reset shares, `users.md`).
   Names are unique and so are Jellyfin links, so each step finds at most one user.
2. The attempt limit is checked next, before any password check.
   It is kept under the matched user's id, so a user's name and Jellyfin user name share one count of five; a name that matches nobody is counted under the name as typed.
3. The password is checked against the user's local hash.
   An unknown name, or a user with no local hash, is checked against a fixed dummy hash made with the same parameters as a real one, and that result is thrown away, so the attempt costs the same.
4. A local hash that verifies signs in.
5. Otherwise, for a user with both `jellyfin_user_id` and `jellyfin_username` while Jellyfin is configured, `JellyfinClient::authenticate(jellyfin_username, password)` decides.
   It must sign in the linked account: the id Jellyfin answers with has to equal `jellyfin_user_id`, compared without regard to case or dashes (`jellyfin_client::same_id`), and any other id is `WrongCredentials`.
   A refusal is `WrongCredentials`, and an error is `JellyfinUnreachable`.
6. An empty password is `WrongCredentials` and never reaches Jellyfin, because Jellyfin signs a passwordless account in with one.

Each failed attempt counts once.
A local hash that was checked and did not match counts a failure at once, whatever Jellyfin then answers.
For a user with both credentials, an unreachable Jellyfin still gives `JellyfinUnreachable`, because the password typed may have been the Jellyfin one, but the failure stays counted, so the local password cannot be guessed without limit during an outage.
Any other `WrongCredentials` counts its failure when the attempt ends.
A success stores a session that expires `SESSION_TTL_SECS` after `now` and clears the user's count, a failure its own local check counted included.
The session carries the `credentials_version` of the user record the password was checked against, so a session a sign-in stores after a password reset it did not see is no session (`ui.md`).
An unreachable Jellyfin adds nothing of its own, so for a user with no local hash it records nothing.
`SessionNotStored`, which means the password was right but the store could not save the session, records nothing either.

Password checks run through `tokio::task::spawn_blocking`, at most four at a time (`VERIFY_SLOTS`), because each Argon2 check with the default parameters holds about 19 MiB and the sign-in form is open to anyone who can reach it.
The limit is checked a second time once a check slot is free, because attempts sent together all pass the first check before any of them has failed.
A local hash that does not match counts its failure before its slot is given up.
So for a local password, a burst of attempts gets at most eight passwords checked: the five that lock the user and the three already holding the other slots.
`hash_password_limited` hashes through `spawn_blocking` inside the same slots, for first-start setup, whose pages are open to anyone who can reach them until setup is finished.
At both call sites the slot moves into the blocking task, so a client that hangs up mid-check or mid-hash does not free it while the work still runs; a sign-in check hands its slot back with the result and keeps it until the failure is counted.
A Jellyfin check runs outside the slots, and its failure counts only when Jellyfin answers.
Attempts sent together against a user with no local hash can therefore all reach Jellyfin before the first refusal counts.
