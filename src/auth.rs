//! Password hashing, session tokens and the sign-in throttle.
//!
//! Nothing here logs or formats a password, a hash or a token.

use crate::error::AppError;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use rand::Rng;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a browser session lasts.
pub const SESSION_TTL_SECS: u64 = 30 * 86_400;
/// The shortest password a user may set, in characters.
pub const MIN_PASSWORD_CHARS: usize = 8;

/// Failures inside `FAILURE_WINDOW` that lock a name.
const MAX_FAILURES: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);
const LOCK_WAIT: Duration = Duration::from_secs(60);
/// The throttle never tracks more names than this.
const MAX_TRACKED_NAMES: usize = 10_000;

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
        Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
    }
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

/// Locks a name out for a minute after five failed sign-ins inside fifteen minutes.
///
/// State is per lowercased, trimmed name and lives in memory only.
/// Memory is bounded: a failure older than 15 minutes is dropped, and the map never holds more than
/// 10,000 names (the ones whose last failure is oldest go first).
pub struct SignInThrottle {
    failures: Mutex<HashMap<String, Vec<Instant>>>,
}

impl Default for SignInThrottle {
    fn default() -> Self {
        Self::new()
    }
}

fn throttle_key(name: &str) -> String {
    name.trim().to_lowercase()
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

    /// `Err(wait)` once a name has 5 failures inside 15 minutes; the wait is 60 seconds from the last failure.
    pub fn check(&self, name: &str, now: Instant) -> Result<(), Duration> {
        let map = self.lock();
        let Some(times) = map.get(&throttle_key(name)) else {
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

    pub fn record_failure(&self, name: &str, now: Instant) {
        let mut map = self.lock();
        map.retain(|_, times| {
            times.retain(|t| now.saturating_duration_since(*t) < FAILURE_WINDOW);
            !times.is_empty()
        });
        let entry = map.entry(throttle_key(name)).or_default();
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

    pub fn record_success(&self, name: &str) {
        self.lock().remove(&throttle_key(name));
    }

    #[cfg(test)]
    fn tracked_names(&self) -> usize {
        self.lock().len()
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
