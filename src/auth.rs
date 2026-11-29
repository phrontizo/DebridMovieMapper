//! Password hashing, session tokens, the sign-in throttle and sign-in itself.
//!
//! Nothing here logs or formats a password, a hash or a token.

use crate::error::AppError;
use crate::jellyfin_client::{same_id, JellyfinClient};
use crate::store::Store;
use crate::users::{SessionRecord, UserRecord};
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use rand::Rng;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;

/// How long a browser session lasts.
pub const SESSION_TTL_SECS: u64 = 30 * 86_400;
/// The shortest password a user may set, in characters.
pub const MIN_PASSWORD_CHARS: usize = 8;

/// Failures inside `FAILURE_WINDOW` that lock a key.
const MAX_FAILURES: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);
const LOCK_WAIT: Duration = Duration::from_secs(60);
/// The throttle never tracks more keys than this.
const MAX_TRACKED_NAMES: usize = 10_000;
/// The throttle keeps this many of a key's first characters.
const MAX_KEY_CHARS: usize = 100;

/// The hasher used to create new hashes.
///
/// Production uses the Argon2id defaults. A debug test build would take most of a second per hash
/// with those, and many tests create users, so tests use the cheapest valid parameters.
/// `verify_password` reads the parameters from the PHC string, so a hash made with either set verifies.
fn hasher() -> Argon2<'static> {
    #[cfg(test)]
    {
        let params = Params::new(
            Params::MIN_M_COST,
            Params::MIN_T_COST,
            Params::MIN_P_COST,
            None,
        )
        .expect("the minimum Argon2 parameters are valid");
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
    }
    #[cfg(not(test))]
    {
        production_hasher()
    }
}

/// The hasher a production build makes new hashes with: Argon2id, version 0x13, the crate's
/// default parameters (19 MiB of memory, 2 passes, 1 lane). A test checks the parameters a hash it
/// makes carries.
fn production_hasher() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
}

/// `bytes` random bytes as lowercase hex.
pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash a password with Argon2id and a random 16-byte salt; the result is a PHC string.
pub fn hash_password(password: &str) -> Result<String, AppError> {
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    hasher()
        .hash_password_with_salt(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|_| AppError::Task("password hashing failed".into()))
}

/// Whether `password` matches the PHC string. A malformed hash is a mismatch.
pub fn verify_password(password: &str, phc: &str) -> bool {
    match PasswordHash::new(phc) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// A session token: 32 random bytes as 64 hex characters.
pub fn new_token() -> String {
    random_hex(32)
}

/// Locks a key out for a minute after five failed sign-ins inside fifteen minutes.
///
/// A key is per user: [`sign_in`] passes the user's id, so both of a user's names share one, and
/// the typed name only when it matches nobody. State is per lowercased, trimmed key, cut to its
/// first 100 characters, and lives in memory only. Memory is bounded: a failure older than 15
/// minutes is dropped, and the map never holds more than 10,000 keys (the ones whose last failure
/// is oldest go first).
pub struct SignInThrottle {
    failures: Mutex<HashMap<String, Vec<Instant>>>,
}

impl Default for SignInThrottle {
    fn default() -> Self {
        Self::new()
    }
}

/// A key as the map holds it: trimmed, lowercased and cut to [`MAX_KEY_CHARS`] characters, so a
/// long name typed into the form cannot make an entry large.
fn throttle_key(key: &str) -> String {
    key.trim()
        .to_lowercase()
        .chars()
        .take(MAX_KEY_CHARS)
        .collect()
}

impl SignInThrottle {
    pub fn new() -> Self {
        Self {
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<Instant>>> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `Err(wait)` once `key` has 5 failures inside 15 minutes; the wait is 60 seconds from the
    /// last failure.
    pub fn check(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let map = self.lock();
        let Some(times) = map.get(&throttle_key(key)) else {
            return Ok(());
        };
        let recent: Vec<Instant> = times
            .iter()
            .copied()
            .filter(|t| now.saturating_duration_since(*t) < FAILURE_WINDOW)
            .collect();
        if recent.len() < MAX_FAILURES {
            return Ok(());
        }
        let last = recent.iter().max().copied().unwrap_or(now);
        let unlock = last + LOCK_WAIT;
        if unlock > now {
            Err(unlock - now)
        } else {
            Ok(())
        }
    }

    /// Count a failed sign-in under `key` at `now`.
    pub fn record_failure(&self, key: &str, now: Instant) {
        let mut map = self.lock();
        map.retain(|_, times| {
            times.retain(|t| now.saturating_duration_since(*t) < FAILURE_WINDOW);
            !times.is_empty()
        });
        let entry = map.entry(throttle_key(key)).or_default();
        entry.push(now);
        if entry.len() > MAX_FAILURES {
            entry.remove(0);
        }
        while map.len() > MAX_TRACKED_NAMES {
            let oldest = map
                .iter()
                .min_by_key(|(_, times)| times.iter().max().copied())
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => map.remove(&k),
                None => break,
            };
        }
    }

    /// Forget the failures counted under `key`.
    pub fn record_success(&self, key: &str) {
        self.lock().remove(&throttle_key(key));
    }

    #[cfg(test)]
    fn tracked_names(&self) -> usize {
        self.lock().len()
    }
}

/// What a sign-in attempt came to.
pub enum SignIn {
    /// The password is right, and `token` names the session just stored for `user`.
    Ok { user: UserRecord, token: String },
    /// An unknown name, a wrong password or a sign-in Jellyfin refused. The three read the same.
    WrongCredentials,
    /// The name is locked for this long.
    Throttled(Duration),
    /// Only Jellyfin could check the password, and it could not be reached.
    JellyfinUnreachable,
    /// The password is right, but the store could not save the session.
    SessionNotStored,
}

/// How many password checks run at once. Each Argon2 check holds about 19 MiB, and sign-in is open
/// to anyone who can reach the page.
const VERIFY_SLOTS: usize = 4;
static VERIFY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(VERIFY_SLOTS);

/// Hash a password off the async workers, inside one of the [`VERIFY_SLOTS`] the password checks
/// of sign-in use. First-start setup hashes before anyone has signed in, so its pages are open to
/// anyone who can reach them, and each hash holds as much memory as a check. The slot moves into
/// the blocking task, so a client that hangs up does not free it while the hash still runs.
pub(crate) async fn hash_password_limited(password: String) -> Result<String, AppError> {
    let slot = VERIFY.acquire().await.ok();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        hash_password(&password)
    })
    .await
    .map_err(|_| AppError::Task("password hashing did not finish".into()))?
}

/// Test helper: hold every password-check slot, so a sign-in waits between reading its user and
/// checking the password until the permit is dropped.
#[cfg(test)]
pub(crate) async fn hold_password_checks() -> tokio::sync::SemaphorePermit<'static> {
    VERIFY
        .acquire_many(VERIFY_SLOTS as u32)
        .await
        .expect("the semaphore is never closed")
}

/// The password behind [`dummy_hash`]. Its check runs only for its cost, and its result is never used.
const DUMMY_PASSWORD: &str = "no such user";

/// A hash made the way a real one is, so checking a password against it costs the same.
fn dummy_hash() -> &'static str {
    static HASH: LazyLock<String> = LazyLock::new(|| {
        hasher()
            .hash_password_with_salt(DUMMY_PASSWORD.as_bytes(), &[0x5a; 16])
            .map(|h| h.to_string())
            .unwrap_or_default()
    });
    &HASH
}

/// The user a typed name signs in as: the one whose name it is, or else the one whose Jellyfin
/// user name it is, without regard to case or surrounding spaces. Names are unique, and so are
/// Jellyfin links, so each step finds at most one.
pub(crate) fn find_user(mut users: Vec<UserRecord>, name: &str) -> Option<UserRecord> {
    let typed = name.trim().to_lowercase();
    if typed.is_empty() {
        return None;
    }
    let same = |s: &str| s.trim().to_lowercase() == typed;
    let at = users.iter().position(|u| same(&u.name)).or_else(|| {
        users
            .iter()
            .position(|u| u.jellyfin_username.as_deref().is_some_and(same))
    })?;
    Some(users.swap_remove(at))
}

/// What the check against the local hash found.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Local {
    Matched,
    /// A local hash was checked and did not match. The failure is already counted.
    Failed,
    /// The user has no local hash, or there is no user.
    NoHash,
}

/// Check `password` against `hash`. With no hash, the dummy hash is checked instead so the
/// attempt costs the same, and the answer is `NoHash`. The check runs off the async workers,
/// inside one of the [`VERIFY_SLOTS`], and the limit under `key` is looked at again once a slot is
/// free: attempts that arrive together all pass the first look before any of them has failed. A
/// hash that does not match counts a failure under `key` before the slot is given up, so an attempt
/// waiting for the slot sees it. The slot moves into the blocking task and back out with its
/// result, so a client that hangs up mid-check does not free it while the check still runs.
async fn check_local(
    throttle: &SignInThrottle,
    key: &str,
    password: &str,
    hash: Option<String>,
) -> Result<Local, Duration> {
    let slot = VERIFY.acquire().await.ok();
    throttle.check(key, Instant::now())?;
    let has_hash = hash.is_some();
    let password = password.to_string();
    // Held until the failure below is counted.
    let (matched, _slot) = tokio::task::spawn_blocking(move || {
        let matched = match hash.as_deref() {
            Some(hash) => verify_password(&password, hash),
            None => verify_password(&password, dummy_hash()),
        };
        (matched, slot)
    })
    .await
    .unwrap_or((false, None));
    Ok(match (has_hash, matched) {
        (true, true) => Local::Matched,
        (true, false) => {
            throttle.record_failure(key, Instant::now());
            Local::Failed
        }
        (false, _) => Local::NoHash,
    })
}

enum Verdict {
    Right(UserRecord),
    Wrong,
    Unreachable,
}

/// Ask Jellyfin whether `password` signs in `user`'s linked account. It must sign in that very
/// account: the id Jellyfin answers with has to be the linked one.
async fn jellyfin_verdict(jellyfin: &JellyfinClient, user: UserRecord, password: &str) -> Verdict {
    let (Some(linked_id), Some(username)) = (
        user.jellyfin_user_id.clone(),
        user.jellyfin_username.clone(),
    ) else {
        return Verdict::Wrong;
    };
    match jellyfin.authenticate(&username, password).await {
        Ok(Some(id)) if same_id(&id, &linked_id) => Verdict::Right(user),
        Ok(Some(_)) => {
            warn!(
                "Jellyfin signed in an account other than the one linked to {:?}; refusing the sign-in",
                user.name
            );
            Verdict::Wrong
        }
        Ok(None) => Verdict::Wrong,
        Err(e) => {
            warn!(
                "Jellyfin could not check the sign-in for {:?}: {e}",
                user.name
            );
            Verdict::Unreachable
        }
    }
}

/// Sign in with a name and a password.
///
/// The name is the user's name or Jellyfin user name, whatever its case. The attempt limit is
/// kept per user, so both of a user's names share it, and a name that matches nobody has its own.
/// It is checked right after the user is looked up, before any password check. A local hash that
/// verifies signs in. Otherwise, for a user linked to Jellyfin while Jellyfin is configured,
/// Jellyfin decides. An empty password never reaches Jellyfin, because Jellyfin signs a
/// passwordless account in with one. An unknown name still costs one password check, against a
/// fixed hash made the way a real one is. A success stores a session that lasts
/// [`SESSION_TTL_SECS`] from `now` and carries the `credentials_version` of the user record the
/// password was checked against, so a session stored after a reset that the check did not see is
/// no session (`UiService::session_user`).
///
/// Each failed attempt counts once. A local hash that does not match counts at once, whatever
/// Jellyfin then answers, so an unreachable Jellyfin cannot leave the local password open to
/// guessing. Otherwise a wrong password counts when the attempt ends. A success clears the count,
/// and an unreachable Jellyfin adds nothing of its own.
pub async fn sign_in(
    store: &Store,
    jellyfin: Option<&JellyfinClient>,
    throttle: &SignInThrottle,
    name: &str,
    password: &str,
    now: u64,
) -> SignIn {
    let user = find_user(store.all_users().await, name);
    let key = user
        .as_ref()
        .map_or_else(|| name.to_string(), |u| u.id.clone());
    if let Err(wait) = throttle.check(&key, Instant::now()) {
        return SignIn::Throttled(wait);
    }
    let hash = user.as_ref().and_then(|u| u.password_hash.clone());
    let local = match check_local(throttle, &key, password, hash).await {
        Ok(local) => local,
        Err(wait) => return SignIn::Throttled(wait),
    };
    let verdict = match (user, jellyfin) {
        (None, _) => Verdict::Wrong,
        (Some(user), _) if local == Local::Matched => Verdict::Right(user),
        (Some(_), _) if password.is_empty() => Verdict::Wrong,
        (Some(user), Some(jellyfin)) => jellyfin_verdict(jellyfin, user, password).await,
        (Some(_), None) => Verdict::Wrong,
    };
    match verdict {
        Verdict::Right(user) => {
            let token = new_token();
            // The version of the record the password was checked against: a reset since then
            // makes this session no session.
            let session = SessionRecord {
                user_id: user.id.clone(),
                expires_at: now.saturating_add(SESSION_TTL_SECS),
                credentials_version: user.credentials_version,
            };
            if let Err(e) = store.put_session(token.clone(), session).await {
                warn!("Could not store the session for {:?}: {e}", user.name);
                return SignIn::SessionNotStored;
            }
            throttle.record_success(&key);
            SignIn::Ok { user, token }
        }
        Verdict::Wrong => {
            if local != Local::Failed {
                throttle.record_failure(&key, Instant::now());
            }
            SignIn::WrongCredentials
        }
        // A local hash that failed stays counted: the password may have been a guess at it.
        Verdict::Unreachable => SignIn::JellyfinUnreachable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_hash_verifies_only_its_own_password_and_is_salted() {
        let a = hash_password("correct horse").unwrap();
        let b = hash_password("correct horse").unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("$argon2id$"));
        assert!(verify_password("correct horse", &a));
        assert!(!verify_password("wrong", &a));
        assert!(!verify_password("correct horse", "not-a-hash"));
    }

    /// The parameters a production build hashes with, read back from a hash the production hasher
    /// made: Argon2id version 19, 19456 KiB of memory, 2 passes and 1 lane.
    #[test]
    fn the_production_hasher_makes_argon2id_hashes_with_the_recommended_parameters() {
        let phc = production_hasher()
            .hash_password_with_salt("correct horse".as_bytes(), b"somesaltsomesalt")
            .unwrap()
            .to_string();
        let parsed = PasswordHash::new(&phc).unwrap();
        assert_eq!(parsed.algorithm.as_str(), "argon2id", "{phc}");
        assert_eq!(parsed.version, Some(0x13), "{phc}");
        let param = |name: &str| parsed.params.get_decimal(name);
        assert_eq!(
            (param("m"), param("t"), param("p")),
            (Some(19_456), Some(2), Some(1)),
            "{phc}"
        );
        assert!(verify_password("correct horse", &phc));
    }

    #[test]
    fn a_hash_made_with_the_production_parameters_verifies_too() {
        let phc = argon2::Argon2::default()
            .hash_password_with_salt("correct horse".as_bytes(), b"somesaltsomesalt")
            .unwrap()
            .to_string();
        assert!(verify_password("correct horse", &phc));
        assert!(!verify_password("wrong", &phc));
    }

    #[test]
    fn tokens_are_64_hex_characters_and_differ() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn five_failures_lock_a_name_for_a_minute_whatever_its_case() {
        let t = SignInThrottle::new();
        let t0 = Instant::now();
        for _ in 0..5 {
            t.record_failure("Sam", t0);
        }
        assert!(t.check("sam", t0).is_err());
        assert!(t.check(" SAM ", t0).is_err());
        assert!(t.check("sam", t0 + Duration::from_secs(61)).is_ok());
        assert!(t.check("jo", t0).is_ok());
    }

    #[test]
    fn four_failures_do_not_lock_and_a_success_clears_them() {
        let t = SignInThrottle::new();
        let t0 = Instant::now();
        for _ in 0..4 {
            t.record_failure("sam", t0);
        }
        assert!(t.check("sam", t0).is_ok());
        t.record_failure("sam", t0);
        assert!(t.check("sam", t0).is_err());
        t.record_success("sam");
        assert!(t.check("sam", t0).is_ok());
    }

    #[test]
    fn the_wait_runs_from_the_last_failure() {
        let t = SignInThrottle::new();
        let t0 = Instant::now();
        for i in 0..5 {
            t.record_failure("sam", t0 + Duration::from_secs(i * 10));
        }
        let wait = t.check("sam", t0 + Duration::from_secs(50)).unwrap_err();
        assert_eq!(wait, Duration::from_secs(50));
    }

    #[test]
    fn failures_older_than_fifteen_minutes_are_forgotten() {
        let t = SignInThrottle::new();
        let t0 = Instant::now();
        for _ in 0..5 {
            t.record_failure("sam", t0);
        }
        let later = t0 + Duration::from_secs(16 * 60);
        assert!(t.check("sam", later).is_ok());
        t.record_failure("jo", later);
        assert_eq!(t.tracked_names(), 1, "the stale entry is dropped");
    }

    // ── sign_in ─────────────────────────────────────────────────────────────

    use crate::jellyfin_client::JellyfinClient;
    use crate::store::Store;
    use crate::test_loopback::{serve_fn, Loopback, Reply};
    use crate::users::{add_user, NewUser, Role, SessionRecord, UserRecord};

    async fn user(
        store: &Store,
        name: &str,
        role: Role,
        password: Option<&str>,
        jellyfin: Option<(&str, &str)>,
    ) -> UserRecord {
        add_user(
            store,
            NewUser {
                name: name.into(),
                role,
                password: password.map(String::from),
                jellyfin: jellyfin.map(|(id, n)| (id.to_string(), n.to_string())),
            },
            1,
        )
        .await
        .unwrap()
    }

    /// A fake Jellyfin sign-in. "jo" with "right" signs in as `0A1B-2C3D` (Jellyfin's id with
    /// dashes and capitals), "kim" with "right" signs in as some other account, and anything
    /// else is refused with a 401.
    async fn jellyfin() -> Loopback {
        serve_fn(|req| {
            let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
            let creds: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            let signed_in = |id: &str| {
                Reply::json(
                    200,
                    format!(r#"{{"User":{{"Name":"x","ServerId":"srv","Id":"{id}"}}}}"#),
                )
            };
            match (creds["Username"].as_str(), creds["Pw"].as_str()) {
                (Some("jo"), Some("right")) => signed_in("0A1B-2C3D"),
                (Some("kim"), Some("right")) => signed_in("ffffffff"),
                _ => Reply::json(401, "{}"),
            }
        })
        .await
    }

    fn client(base: &str) -> JellyfinClient {
        JellyfinClient::new(base.to_string(), "test-key".into(), "/media".into()).unwrap()
    }

    fn is_ok(outcome: &SignIn) -> bool {
        matches!(outcome, SignIn::Ok { .. })
    }

    #[tokio::test]
    async fn a_name_matches_the_user_name_or_the_jellyfin_name_whatever_its_case() {
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        let sam = user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        let alex = user(
            &store,
            "Alex",
            Role::User,
            Some("password2"),
            Some(("jf-alex", "AlexJ")),
        )
        .await;
        for (name, password, want) in [
            ("Sam", "password1", &sam),
            (" sAM ", "password1", &sam),
            ("alexj", "password2", &alex),
            ("ALEX", "password2", &alex),
        ] {
            match sign_in(&store, None, &t, name, password, 1000).await {
                SignIn::Ok { user, .. } => assert_eq!(user.id, want.id, "{name}"),
                _ => panic!("{name} must sign in"),
            }
        }
        assert!(matches!(
            sign_in(&store, None, &t, "Sam", "password2", 1000).await,
            SignIn::WrongCredentials
        ));
    }

    #[tokio::test]
    async fn a_success_stores_a_session_for_thirty_days() {
        let store = Store::in_memory();
        let sam = user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        let SignIn::Ok { user, token } = sign_in(
            &store,
            None,
            &SignInThrottle::new(),
            "Sam",
            "password1",
            1000,
        )
        .await
        else {
            panic!("Sam must sign in");
        };
        assert_eq!(user.id, sam.id);
        assert_eq!(token.len(), 64);
        assert_eq!(
            store.get_session(token).await,
            Some(SessionRecord {
                user_id: sam.id,
                expires_at: 1000 + SESSION_TTL_SECS,
                credentials_version: 0,
            })
        );
    }

    #[tokio::test]
    async fn a_linked_user_signs_in_only_as_the_linked_jellyfin_account() {
        let server = jellyfin().await;
        let jf = client(&server.base);
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        let jo = user(&store, "Jo", Role::User, None, Some(("0a1b2c3d", "jo"))).await;
        user(&store, "Kim", Role::User, None, Some(("kim-id", "kim"))).await;
        // Jellyfin's id matches the link without regard to case or dashes.
        match sign_in(&store, Some(&jf), &t, "Jo", "right", 1000).await {
            SignIn::Ok { user, .. } => assert_eq!(user.id, jo.id),
            _ => panic!("Jo must sign in through Jellyfin"),
        }
        // Jellyfin accepts Kim's password but signs in an account other than the linked one.
        assert!(matches!(
            sign_in(&store, Some(&jf), &t, "Kim", "right", 1000).await,
            SignIn::WrongCredentials
        ));
        // A refusal from Jellyfin is a wrong password, and counts towards the lock.
        for _ in 0..5 {
            assert!(matches!(
                sign_in(&store, Some(&jf), &t, "Jo", "wrong", 1000).await,
                SignIn::WrongCredentials
            ));
        }
        assert!(matches!(
            sign_in(&store, Some(&jf), &t, "Jo", "right", 1000).await,
            SignIn::Throttled(_)
        ));
        // Without a Jellyfin client a link signs nobody in.
        assert!(matches!(
            sign_in(&store, None, &SignInThrottle::new(), "Jo", "right", 1000).await,
            SignIn::WrongCredentials
        ));
    }

    #[tokio::test]
    async fn a_local_password_that_verifies_never_asks_jellyfin() {
        let server = jellyfin().await;
        let jf = client(&server.base);
        let store = Store::in_memory();
        user(
            &store,
            "Sam",
            Role::Admin,
            Some("password1"),
            Some(("jf-sam", "sam")),
        )
        .await;
        let outcome = sign_in(
            &store,
            Some(&jf),
            &SignInThrottle::new(),
            "Sam",
            "password1",
            1000,
        )
        .await;
        assert!(is_ok(&outcome));
        assert!(server.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_password_is_refused_without_asking_jellyfin() {
        // A Jellyfin account can have no password, and Jellyfin then signs it in with an empty
        // one. The UI never does.
        let server = serve_fn(|_| {
            Reply::json(
                200,
                r#"{"User":{"Name":"jo","ServerId":"srv","Id":"jf-jo"}}"#,
            )
        })
        .await;
        let jf = client(&server.base);
        let store = Store::in_memory();
        user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        user(&store, "Jo", Role::User, None, Some(("jf-jo", "jo"))).await;
        assert!(matches!(
            sign_in(&store, Some(&jf), &SignInThrottle::new(), "Jo", "", 1000).await,
            SignIn::WrongCredentials
        ));
        assert!(server.requests.lock().unwrap().is_empty());
        assert!(is_ok(
            &sign_in(&store, Some(&jf), &SignInThrottle::new(), "Jo", "x", 1000).await
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreachable_jellyfin_counts_no_failure() {
        // Jo has no local password, so only Jellyfin could have checked it.
        let jf = client("http://127.0.0.1:9");
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        let jo = user(&store, "Jo", Role::User, None, Some(("jf-jo", "jo"))).await;
        for _ in 0..6 {
            assert!(matches!(
                sign_in(&store, Some(&jf), &t, "Jo", "whatever1", 1000).await,
                SignIn::JellyfinUnreachable
            ));
        }
        assert!(t.check(&jo.id, Instant::now()).is_ok());
        assert!(t.check("jo", Instant::now()).is_ok());
    }

    // Fix round 1, finding 1
    #[tokio::test(start_paused = true)]
    async fn a_failed_local_password_counts_while_jellyfin_is_unreachable() {
        // Sam has a local password and a link. A wrong local password goes on to Jellyfin, which
        // is down, so without the count the local password could be guessed without limit.
        let jf = client("http://127.0.0.1:9");
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        user(
            &store,
            "Sam",
            Role::Admin,
            Some("password1"),
            Some(("jf-sam", "sam")),
        )
        .await;
        for _ in 0..5 {
            // The password typed may have been the Jellyfin one, so that is still the answer.
            assert!(matches!(
                sign_in(&store, Some(&jf), &t, "Sam", "wrongpass1", 1000).await,
                SignIn::JellyfinUnreachable
            ));
        }
        assert!(matches!(
            sign_in(&store, Some(&jf), &t, "Sam", "wrongpass1", 1000).await,
            SignIn::Throttled(_)
        ));
    }

    #[tokio::test]
    async fn a_user_with_both_credentials_counts_one_failure_per_attempt() {
        let server = jellyfin().await;
        let jf = client(&server.base);
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        user(
            &store,
            "Jo",
            Role::User,
            Some("password1"),
            Some(("0a1b2c3d", "jo")),
        )
        .await;
        // Neither password: the local check and Jellyfin both refuse, and each attempt counts once.
        for _ in 0..4 {
            assert!(matches!(
                sign_in(&store, Some(&jf), &t, "Jo", "wrong", 1000).await,
                SignIn::WrongCredentials
            ));
        }
        // The Jellyfin password: its local check counts a fifth failure, and Jellyfin's success
        // clears them all.
        assert!(is_ok(
            &sign_in(&store, Some(&jf), &t, "Jo", "right", 1000).await
        ));
        for _ in 0..5 {
            assert!(matches!(
                sign_in(&store, Some(&jf), &t, "Jo", "wrong", 1000).await,
                SignIn::WrongCredentials
            ));
        }
        assert!(matches!(
            sign_in(&store, Some(&jf), &t, "Jo", "right", 1000).await,
            SignIn::Throttled(_)
        ));
    }

    // Fix round 1, finding 2
    #[tokio::test]
    async fn the_limit_is_per_user_whichever_of_their_names_is_typed() {
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        user(
            &store,
            "Alex",
            Role::Admin,
            Some("password1"),
            Some(("jf-alex", "alexj")),
        )
        .await;
        for name in ["Alex", "Alex", "Alex", "alexj", "alexj"] {
            assert!(matches!(
                sign_in(&store, None, &t, name, "wrongpass1", 1000).await,
                SignIn::WrongCredentials
            ));
        }
        for name in ["Alex", "ALEXJ"] {
            assert!(
                matches!(
                    sign_in(&store, None, &t, name, "password1", 1000).await,
                    SignIn::Throttled(_)
                ),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_name_is_wrong_credentials_and_counts_towards_the_lock() {
        let store = Store::in_memory();
        let t = SignInThrottle::new();
        user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        for _ in 0..5 {
            assert!(matches!(
                sign_in(&store, None, &t, "Nobody", "password1", 1000).await,
                SignIn::WrongCredentials
            ));
        }
        assert!(matches!(
            sign_in(&store, None, &t, "nobody", "password1", 1000).await,
            SignIn::Throttled(_)
        ));
        // The dummy hash's password signs nobody in either.
        assert!(matches!(
            sign_in(&store, None, &t, "Sam", DUMMY_PASSWORD, 1000).await,
            SignIn::WrongCredentials
        ));
    }

    #[test]
    fn the_dummy_hash_costs_what_a_real_one_does() {
        let params = |phc: &str| {
            let parsed = PasswordHash::new(phc).unwrap();
            (parsed.algorithm.to_string(), parsed.params.to_string())
        };
        let real = hash_password("correct horse").unwrap();
        assert_eq!(params(dummy_hash()), params(&real));
        assert!(verify_password(DUMMY_PASSWORD, dummy_hash()));
        assert!(!verify_password("correct horse", dummy_hash()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_attempts_cannot_get_past_the_lock() {
        // Every attempt passes the first throttle check at once, before any has failed. The
        // check repeated inside the verification slot is what stops the rest. A failure is
        // recorded before its slot is given up, so even on several threads only the attempts
        // already holding the other slots when the name locks get checked: at most five plus
        // three.
        let store = Store::in_memory();
        let t = std::sync::Arc::new(SignInThrottle::new());
        user(&store, "Sam", Role::Admin, Some("password1"), None).await;
        let attempts: Vec<_> = (0..30)
            .map(|_| {
                let (store, t) = (store.clone(), t.clone());
                tokio::spawn(
                    async move { sign_in(&store, None, &t, "Sam", "wrongpass1", 1000).await },
                )
            })
            .collect();
        let mut checked = 0;
        for attempt in attempts {
            match attempt.await.unwrap() {
                SignIn::WrongCredentials => checked += 1,
                SignIn::Throttled(_) => {}
                _ => panic!("no other outcome"),
            }
        }
        assert!(
            (MAX_FAILURES..MAX_FAILURES + VERIFY_SLOTS).contains(&checked),
            "{checked} passwords were checked"
        );
    }

    #[test]
    fn a_long_name_is_tracked_by_its_first_hundred_characters() {
        // A sign-in form can carry a 64 KiB name. Keying the map by the whole name would let
        // 10,000 of them hold over 600 MB.
        let t = SignInThrottle::new();
        let t0 = Instant::now();
        let long = "x".repeat(64 * 1024);
        for _ in 0..5 {
            t.record_failure(&long, t0);
        }
        assert!(t.check(&"X".repeat(MAX_KEY_CHARS), t0).is_err());
        assert!(t.check(&"x".repeat(MAX_KEY_CHARS - 1), t0).is_ok());
        assert_eq!(throttle_key(&long).len(), MAX_KEY_CHARS);
    }

    #[test]
    fn the_map_never_holds_more_than_ten_thousand_names() {
        let t = SignInThrottle::new();
        let t0 = Instant::now();
        for i in 0..10_050u64 {
            t.record_failure(&format!("user{i}"), t0 + Duration::from_millis(i));
        }
        assert_eq!(t.tracked_names(), 10_000);
        let end = t0 + Duration::from_secs(1);
        // The oldest names were the ones dropped.
        for _ in 0..5 {
            t.record_failure("user0", end);
        }
        assert!(t.check("user0", end).is_err());
        assert_eq!(t.tracked_names(), 10_000);
    }
}
