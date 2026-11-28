//! The record type for slots the library failed to fetch.

/// How often fetching one slot has failed, and when it last did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FetchMiss {
    pub misses: u32,
    pub last_at: u64,
}
