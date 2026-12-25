//! SP3 upgrade engine. A slow periodic job (gated on `UPGRADE_INTERVAL_SECS`, default daily) that
//! re-scores owned titles and stages meaningfully-better CACHED releases — and full-season cached
//! packs — swapping the persisted `selection` and pruning the superseded torrent only while no
//! player is reading a copy the swap changes (proxy read-activity, [`being_read`]). Upgrades are
//! non-destructive: a failed stage never degrades the working release.

mod candidates;
mod checks;
mod consolidation;
mod copies;
mod episodes;
mod films;
mod language_backfill;
mod library;
mod memory;
mod packs;
mod pass;
mod picks;
mod staging;
mod swap;
#[cfg(test)]
mod test_support;

pub(crate) use candidates::{is_pack_stream, is_single_episode_stream};
pub(crate) use language_backfill::LanguageBackfill;
pub use pass::run_upgrade_once;
#[cfg(test)]
pub(crate) use pass::LeftAlone;
pub(crate) use pass::{left_alone_for_the_lists, RuledOutCopies};
pub(crate) use picks::{
    pick_in_the_account, stage_pick, swap_in_pick, PickNotSwapped, PickStaging, SEVERAL_SEASONS,
};
pub(crate) use staging::{sweep_staging_intents, STAGING_LISTING_LAG_SECS};

/// Why an upgrade/consolidation attempt made no change. The distinction matters for the round-robin
/// cursor: a `Deferred` title was NOT actually evaluated (a player was reading a copy it would
/// change, or the provider/scraper/TMDB was momentarily unavailable) and must be reconsidered next
/// tick — its cursor is left UNSTAMPED. A `NoChange` title WAS evaluated to completion (no
/// meaningful upgrade exists, or the chosen candidate didn't pan out) and its cursor is stamped so
/// the budget rotates onward. A `Busy` provider (TorBox queued a staging add at the account's
/// active-download limit, its client deleted the queued entry, or a 429 outlasted the client's
/// retries) is a deferral that ends the whole pass: any other candidate's add, of this title or
/// another, would fare no better. A switch to another debrid account waiting for the run gate ends
/// the pass the same way ([`move_waits`]).
#[derive(Debug)]
pub(crate) enum UpgradeSkip {
    Deferred(String),
    NoChange(String),
    Busy(String),
}
