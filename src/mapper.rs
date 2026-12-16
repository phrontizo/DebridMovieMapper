/// Seconds since the Unix epoch (saturating to 0 if the system clock is before 1970 — never panics).
/// The single canonical "now" used across the acquisition, upgrade and watchlist timestamp logic.
pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub mod account_move;
pub mod acquire;
pub mod app_state;
pub mod auth;
pub mod config;
pub mod connections;
pub mod correcting;
pub mod corrections;
pub mod dav_fs;
pub mod error;
pub mod fetch_pacing;
pub mod identification;
pub mod jellyfin_client;
pub mod jellyfin_move;
pub mod jellyfin_sync;
pub mod keeping;
pub mod picking;
pub mod placing;
pub mod probe;
pub mod provider;
pub mod ratelimit;
pub mod rd_client;
pub mod reacquire;
pub mod read_activity;
pub mod release;
pub mod releases;
pub mod repair;
pub mod scheduler;
pub mod schema_v10;
pub mod scraper;
pub mod selection;
pub mod settings;
pub mod setup;
pub mod store;
pub mod tasks;
#[cfg(test)]
pub(crate) mod test_log;
#[cfg(test)]
pub(crate) mod test_loopback;
pub mod titles;
pub mod tmdb_client;
pub mod torbox_client;
pub mod torrents;
pub mod turned_away;
pub mod ui;
pub mod unfinished;
pub mod upgrade;
pub mod users;
pub mod vfs;
pub mod wanted;
pub mod watch_state;
pub mod watchlist;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_unix_secs_is_recent_and_non_decreasing() {
        let a = now_unix_secs();
        // Sanity floor: well after 2023-11 (1_700_000_000). Catches a zeroed/garbage clock and the
        // saturating-to-0 path firing in normal operation. Also proves it does not panic.
        assert!(a > 1_700_000_000, "epoch seconds look wrong: {a}");
        let b = now_unix_secs();
        assert!(b >= a, "monotonic within a call sequence: {a} then {b}");
    }
}
