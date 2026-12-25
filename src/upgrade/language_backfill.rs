//! The one-time fetch of a title's TMDB languages for the records that have none.

use super::copies::held_copy;
use super::UpgradeSkip;
use crate::app_state::AppState;
use crate::short_hash;
use crate::tmdb_client::TitleDetails;
use crate::torrents::TitleCopy;
use crate::vfs::MediaType;
use std::future::Future;
use tracing::debug;

/// One-time backfill of a title's TMDB languages for owned records that predate
/// `AcquireRequest.spoken_languages` (or account-mirror records, which also lack an
/// `original_language`). Such a record carries `spoken_languages: None` ("never fetched"), so
/// `AUDIO_LANGUAGE=original` would still accept only the original language when this pass probes an
/// upgrade candidate for it — e.g. blacklisting every English release of a `fi`-original,
/// mostly-English film as BadAudio.
///
/// The decision is GROUP-wide, not representative-only: the show paths stage and probe with each
/// episode/pack record's OWN request, so the fetch fires when ANY record of the group is `None` (a
/// legacy episode whose group's representative was acquired after the field existed, or a mirror
/// record that joined later). One fetch then fills every record, so it is never repeated for that
/// group. Holds a per-tick memory of a transient TMDB failure so an outage costs one (slow, retrying)
/// fetch per tick rather than one per title. The reading job (`language_check`) fetches the
/// languages of the titles it is about to judge with one of its own.
pub(crate) struct LanguageBackfill<F> {
    fetch: F,
    /// Set once a transient TMDB failure is seen this tick: later titles that need a backfill are
    /// deferred without another fetch.
    tmdb_unavailable: bool,
}

impl<F, Fut> LanguageBackfill<F>
where
    F: Fn(u64, MediaType) -> Fut,
    Fut: Future<Output = Result<TitleDetails, reqwest::Error>>,
{
    pub(crate) fn new(fetch: F) -> Self {
        Self {
            fetch,
            tmdb_unavailable: false,
        }
    }

    /// Backfill the group's TMDB languages if any of its records has never had them fetched, before
    /// the title is dispatched. `Ok(())` = proceed (nothing to do, filled, or a permanent TMDB
    /// refusal such as an unknown id — see [`crate::tmdb_client::error_is_permanent`]).
    /// `Err(Deferred)` = a transient TMDB failure, a rejected key (401/403) included (now or
    /// earlier this tick): nothing is written and the title is NOT dispatched,
    /// so no staging probe runs with the original-only rule (which could blacklist correct
    /// spoken-language releases for the blacklist TTL); its cursor stays unstamped and it is
    /// retried next tick.
    pub(crate) async fn run(
        &mut self,
        app: &AppState,
        tmdb_id: u64,
        media_type: &MediaType,
        hashes: &[String],
        rec: &mut TitleCopy,
    ) -> Result<(), UpgradeSkip> {
        if !group_needs_language_backfill(app, hashes, rec).await {
            return Ok(());
        }
        if self.tmdb_unavailable {
            return Err(UpgradeSkip::Deferred(
                "TMDB language backfill pending (TMDB unavailable earlier this tick)".into(),
            ));
        }
        match (self.fetch)(tmdb_id, media_type.clone()).await {
            Ok(details) => {
                debug!(
                    "languages: tmdb {} backfilled (original {:?}, spoken {:?})",
                    tmdb_id, details.original_language, details.spoken_languages
                );
                persist_title_languages(
                    app,
                    hashes,
                    rec,
                    details.original_language,
                    details.spoken_languages,
                )
                .await;
                Ok(())
            }
            // A per-title refusal (an unknown id): waiting won't fix it, and deferring would park
            // the title at the head of the round-robin forever, so proceed with the recorded
            // languages (the pre-backfill rule). A rejected key is not permanent: it defers below.
            Err(e) if crate::tmdb_client::error_is_permanent(&e) => {
                debug!(
                    "languages: tmdb {} backfill refused ({}); its recorded languages stay as they are",
                    tmdb_id, e
                );
                Ok(())
            }
            Err(e) => {
                self.tmdb_unavailable = true;
                Err(UpgradeSkip::Deferred(format!(
                    "TMDB language backfill failed ({e}); retrying next tick"
                )))
            }
        }
    }
}

/// True when the in-hand representative `rec`, or `rec`'s title as ANY record in `hashes` keeps it,
/// has never had its TMDB spoken languages fetched (`None`). A hash with no record (pruned
/// concurrently) is skipped.
async fn group_needs_language_backfill(app: &AppState, hashes: &[String], rec: &TitleCopy) -> bool {
    if rec.request.spoken_languages.is_none() {
        return true;
    }
    for h in hashes {
        if let Some(r) = held_copy(app, h, rec.request.kind, rec.request.tmdb_id).await {
            if r.request.spoken_languages.is_none() {
                return true;
            }
        }
    }
    false
}

/// Fill the fetched TMDB languages into every unset field of the in-hand representative `rec` and of
/// `rec`'s title in every record in `hashes`: `spoken_languages` where it is `None`, and
/// `original_language` where it is `None` (an account-mirror record), so the staging probe checks
/// `original ∪ spoken` like an engine-acquired title. Each record is updated with the store's
/// atomic `set_title_languages_if_unset` (one transaction, only those fields of that title change),
/// so a concurrent `observe` write to a Pending record of the group can't be clobbered by a stale
/// copy, and another title a set holds keeps its own languages. A hash with no record (pruned
/// concurrently) is skipped, never resurrected; an already-fetched list or a recorded original
/// language is kept. A failed write only delays that record (it keeps `None` and triggers another
/// fetch on a later visit).
async fn persist_title_languages(
    app: &AppState,
    hashes: &[String],
    rec: &mut TitleCopy,
    original_language: Option<String>,
    spoken: Vec<String>,
) {
    if rec.request.spoken_languages.is_none() {
        rec.request.spoken_languages = Some(spoken.clone());
    }
    if rec.request.original_language.is_none() {
        rec.request.original_language = original_language.clone();
    }
    for h in hashes {
        if let Err(e) = app
            .store
            .set_title_languages_if_unset(
                h.clone(),
                rec.request.kind,
                rec.request.tmdb_id,
                original_language.clone(),
                spoken.clone(),
            )
            .await
        {
            debug!(
                "languages: persisting TMDB languages for {} failed ({}); retrying next visit",
                short_hash(h),
                e
            );
        }
    }
}

#[cfg(test)]
mod tests;
