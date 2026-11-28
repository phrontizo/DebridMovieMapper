//! Record types for per-user watchlist entries, the record of entries that left, and the changes
//! the store applies to them.

use crate::vfs::MediaType;

/// How an entry got onto a user's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryOrigin {
    Ui,
    StartedWatching,
    Trakt,
    Setup,
    DirectAdd,
}

/// One title on one user's list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListEntry {
    pub user_id: String,
    pub media_type: MediaType,
    pub tmdb_id: u64,
    /// When the entry was added (unix secs).
    pub added_at: u64,
    pub origin: EntryOrigin,
    /// The user asked to keep the title; finishing it does not remove it.
    pub keep_forever: bool,
    /// The time from which watching counts towards finishing the title, if one was set.
    pub counts_from: Option<u64>,
}

/// Why an entry left a user's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LeftReason {
    Removed,
    Finished,
}

/// The record that a user's entry left, kept so the title is not added to their list again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LeftRecord {
    pub user_id: String,
    pub media_type: MediaType,
    pub tmdb_id: u64,
    pub left_at: u64,
    pub reason: LeftReason,
}

/// One change to the lists, applied with `Store::apply_list_changes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListChange {
    Add(ListEntry),
    Remove {
        user_id: String,
        media_type: MediaType,
        tmdb_id: u64,
        reason: LeftReason,
    },
    SetKeep {
        user_id: String,
        media_type: MediaType,
        tmdb_id: u64,
        keep: bool,
    },
}
