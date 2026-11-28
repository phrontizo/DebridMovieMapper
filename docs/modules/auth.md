# `auth.rs`

Password hashing, session tokens and the sign-in throttle.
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
`record_success` clears a name.
The state is in memory only, behind a `std::sync::Mutex`.
Failures older than 15 minutes are dropped, and the map never holds more than 10,000 names; the ones whose last failure is oldest go first.
