//! Gathering the single episodes of a season into one pack.

use super::candidates::{
    corrected_away_from, ordering_prefs, rank_cached_pack_candidates, refuses_season,
    split_by_the_search,
};
use super::checks::{
    check_staged_pack, pack_files_to_read, readings_of_found, staged_episode_quality,
    staged_show_files, staging_corrections, StagedCandidate, StagedReject, LESS_THAN_ITS_NAME,
};
use super::copies::{
    being_read, copies_serving, episode_quality, keeps_a_file_of, or_unread, scrape_sample,
    show_copies, standing_in, ReadFiles, ServedFile, ShowCopies, NOT_READ_YET,
};
use super::library::{foresee, Asked, Replacing, Taking};
use super::memory::{
    known_lesser_pack, known_not_a_season_pack, known_unreadable_pack, passed_over_for_now,
    read_of_pack, remember_lesser_pack, remember_not_a_season_pack,
};
use super::pass::{
    may_stage, move_waits, MayAdd, UpgradePass, ENOUGH_REPLACED, MOVE_WAITS, NUMBERS_MOVED,
};
use super::picks::{decided, give_to_a_better_copy, live_pick, passed_over_for, PickedSlot};
use super::staging::{
    discard_staged, record_staged, stage_for_the_pass, FileSelection, StagedTorrent,
};
use super::swap::{
    any_listed, decided_since_the_pass_read, judge_the_swap, prune_behind_staged,
    roll_back_recorded, StagedUpgrade,
};
use super::UpgradeSkip;
use crate::acquire::FoundFor;
use crate::languages::Standing;
use crate::now_unix_secs as now_secs;
use crate::points;
use crate::release::QualitySummary;
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::OwnedStatus;
use crate::torrents::{Origin, TitleCopy, TorrentRecord};
use crate::vfs::MediaType;
use std::future::Future;
use std::time::Duration;
use tracing::{debug, info};

/// Inputs to the pure consolidation decision for ONE season.
#[derive(Debug, Clone)]
struct ConsolidationInput {
    /// Episodes of this season aired per TMDB (the "full season" target).
    aired_episodes: Vec<u32>,
    /// (episode, file) for each owned episode of this season, from every record that supplies it
    /// — singletons and packs alike (see `season_owned_quality`).
    owned_episode_quality: Vec<(u32, ServedFile)>,
    /// Whether the pack is cached. Production always passes `true` (staging only yields downloaded
    /// torrents); kept as a test seam for the uncached rejection.
    pack_cached: bool,
    /// Episodes the candidate pack supplies for this season.
    pack_episodes: Vec<u32>,
    /// Quality of the pack's release. Its files can tag less, so [`consolidate_show_seasons`] also
    /// judges each staged file at the quality it is served at.
    pack_quality: QualitySummary,
}

/// Pure: should we consolidate this season's scattered episodes into the candidate pack?
/// Requires: the pack is CACHED; it is a FULL-season pack (covers every aired episode); and it is
/// not a quality regression vs ANY episode we currently own ([`ServedFile::goes_into`], which depends
/// only on the candidate's scraped quality, so consolidation also asks it before staging: a
/// candidate failing it would only be added, polled and deleted again).
fn consolidation_target(i: &ConsolidationInput, prefs: &crate::config::QualityPrefs) -> bool {
    if !i.pack_cached {
        return false;
    }
    // Full season: every aired episode must be in the pack.
    let covers_full_season = i.aired_episodes.iter().all(|e| i.pack_episodes.contains(e));
    if !covers_full_season || i.aired_episodes.is_empty() {
        return false;
    }
    // No regression vs any owned episode.
    i.owned_episode_quality
        .iter()
        .all(|(_, owned)| owned.goes_into(&i.pack_quality, prefs))
}

/// Per-episode owned quality for one season of the show `tmdb_id`, gathered from EVERY owned copy
/// that supplies an episode of it — scattered singletons AND multi-episode/partial packs alike. The
/// consolidation prune below supersedes *any* in-season-covered copy (not just singletons), so the
/// no-regression gate must see all of them, expanded per-episode. Each episode is at the quality of
/// the file its copy serves it from ([`episode_quality`], with the copy's record in `records` by
/// lowercased hash), as dedup ranks it, so a pack's files need not share one quality. An episode
/// with no recorded quality counts as not read yet ([`or_unread`]), and holds back every pack.
/// Under what an admin decided and the files' languages (`decided`), a file with the wrong sound
/// sets no bar (rule 20 of the unread-files design), and an episode an admin keeps a file of is
/// left out, as consolidation leaves it alone (rule 34).
fn season_owned_quality(
    owned: &[(String, TitleCopy)],
    records: &std::collections::HashMap<String, TorrentRecord>,
    decided: &crate::selection::DecidedTables,
    prefs: &crate::config::QualityPrefs,
    tmdb_id: u64,
    season: u32,
) -> Vec<(u32, ServedFile)> {
    let mut out = Vec::new();
    for (hash, rec) in owned {
        let record = records.get(&hash.to_ascii_lowercase());
        for &(s, e) in rec.provides.iter().filter(|(s, _)| *s == season) {
            if keeps_a_file_of(decided, records, tmdb_id, (s, e)) {
                continue;
            }
            let standing = record
                .and_then(|record| standing_in(decided, hash, record, tmdb_id, Some((s, e)), prefs))
                .map_or(Standing::Unjudged, |(_, standing)| standing);
            if standing == Standing::WrongSound {
                continue;
            }
            let of_it = (hash.as_str(), rec);
            let quality = or_unread(episode_quality(
                &decided.judged,
                of_it,
                record,
                tmdb_id,
                (s, e),
                prefs,
            ));
            out.push((e, ServedFile { quality, standing }));
        }
    }
    out
}

/// Pure: is `season` worth consolidating? Only when ≥2 owned records supply episodes of it (genuine
/// scatter to merge). With a single owned record (e.g. a one-aired-episode season held as a
/// singleton), adopting an equal-quality single-episode "pack" is a lateral move, not a
/// consolidation — and because a pack may gather an episode for a loss of less than the step
/// (`points::may_gather`), two equal cached releases would swap A→B→A every daily tick (add + 4 MB
/// probe + delete + selection churn → spurious Jellyfin re-notify). Once episodes accumulate into ≥2
/// records the season consolidates; a single record is left for the acquisition path to fill.
fn season_has_scatter(owned: &[(String, TitleCopy)], season: u32) -> bool {
    owned
        .iter()
        .filter(|(_, r)| r.provides.iter().any(|(s, _)| *s == season))
        .count()
        >= 2
}

/// Consolidate a show's scattered per-episode torrents into a full-season CACHED pack, season by
/// season. Non-destructive: a pack that fails any gate (not cached / of a ruled-out kind / not a full
/// season / a quality regression / wrong title) is deleted and the scattered episodes
/// keep their selection untouched. The idle gate drops the staged pack on defer (no dangling stage).
/// `fetch_aired` yields the show's aired `(season, episode)` set and whether the lookup was complete
/// (`tasks::aired_episodes` in production); it is called only when a season is held as scattered
/// singles. `absent` are the show's copies the pass's listing lacked: never consolidated, pruned or
/// counted, though, as part of `group_hashes`, never staged either. `adopted` are the copies the
/// visit's earlier phases adopted ([`ShowEpisodePass::adopted`]).
pub(super) async fn try_consolidate_show<A, AFut>(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    absent: &[String],
    adopted: &[(String, String)],
    idle_window: Duration,
    fetch_aired: &A,
) -> Result<(), UpgradeSkip>
where
    A: Fn(u64) -> AFut,
    AFut: Future<Output = crate::tasks::AiredEpisodes>,
{
    // The show's copies that are in the account, from the records: only the files placed on its
    // episodes count.
    let present: Vec<String> = group_hashes
        .iter()
        .filter(|h| !absent.iter().any(|a| a.eq_ignore_ascii_case(h)))
        .cloned()
        .collect();
    let copies = show_copies(app, tmdb_id, &present).await;
    let owned = &copies.owned;
    // A representative request (for imdb id + metadata): prefer an owned record that actually has a
    // non-empty IMDB id (a mixed group's first record may be an empty-imdb mirror — see scrape_sample).
    let Some(sample) = scrape_sample(owned) else {
        return Err(UpgradeSkip::NoChange("no owned records".into()));
    };
    // Torrentio is IMDB-keyed: a show whose IMDB id never resolved in ANY owned copy can't be
    // scraped for a consolidation pack, so skip before the TMDB aired-episode lookup + per-season
    // scrapes rather than issuing fruitless empty-key requests each tick.
    if sample.request.imdb_id.is_empty() {
        return Err(UpgradeSkip::NoChange(
            "no imdb id; cannot scrape for consolidation".into(),
        ));
    }
    // Only a season with a single-episode record and at least two owned records supplying it, packs
    // included, can be consolidated (`season_has_scatter`, which `consolidate_show_seasons` checks
    // too), so a show held as packs alone — most of them — skips the aired-episode lookup (one TMDB
    // request per season) altogether.
    let scattered = owned
        .iter()
        .filter(|(_, r)| r.provides.len() == 1)
        .any(|(_, r)| season_has_scatter(owned, r.provides[0].0));
    if !scattered {
        return Ok(());
    }
    // Per-season completeness is enough here: a season only ever proceeds below when its
    // `season_aired` is non-empty, which means that season's air-date lookup succeeded — so
    // consolidation never prunes against a season whose aired set is unknown.
    let aired = fetch_aired(tmdb_id).await;
    // A complete lookup listing no aired regular episode (only specials, no air dates yet, only
    // future episodes, or a mismatched id) leaves nothing to consolidate into: the visit is done
    // (`NoChange` stamps the cursor). Only a failed lookup with nothing known defers, in
    // `consolidate_show_seasons`.
    if aired.complete && aired.pairs.is_empty() {
        return Err(UpgradeSkip::NoChange(
            "TMDB lists no aired regular episode".into(),
        ));
    }
    consolidate_show_seasons(
        app,
        tmdb_id,
        group_hashes,
        &copies,
        &aired.pairs,
        adopted,
        idle_window,
    )
    .await
}

/// Ruling 38 of the points plan: the episodes, of those a pack of `season` of the show `tmdb_id`
/// serves as `pack` gives them, whose slot a consolidation leaves alone, because one of the show's
/// `copies` that is `staying` in the account ranks above the pack's file. The next repoint would
/// only move the slot back, and the episode would change its file twice. A slot that names a copy
/// that goes is taken all the same.
async fn left_to_better_copies(
    app: &UpgradePass<'_>,
    decided: &crate::selection::DecidedTables,
    (tmdb_id, season): (u64, u32),
    copies: &ShowCopies,
    pack: &std::collections::BTreeMap<u32, QualitySummary>,
    staying: &(dyn Fn(&str) -> bool + Sync),
) -> std::collections::HashSet<u32> {
    let prefs = &app.config.acquisition.prefs;
    let mut left = std::collections::HashSet::new();
    for (&episode, file) in pack {
        let ep = (season, episode);
        let better = |(hash, copy): &(String, TitleCopy)| {
            let refused = decided.decided().refuses(hash, tmdb_id, Some(ep));
            let settled = copy.status == OwnedStatus::Verified && !refused;
            if !settled || !staying(hash) || !copy.provides.contains(&ep) {
                return false;
            }
            let record = copies.records.get(&hash.to_ascii_lowercase());
            let standing = record
                .and_then(|record| standing_in(decided, hash, record, tmdb_id, Some(ep), prefs))
                .map_or(Standing::Unjudged, |(_, standing)| standing);
            // Each file of the pack passes its check before its slot moves.
            let passed = Standing::Passed { stated: true };
            crate::languages::takes_slot(standing, passed).unwrap_or_else(|| {
                let of_it = (hash.as_str(), copy);
                let quality = episode_quality(&decided.judged, of_it, record, tmdb_id, ep, prefs);
                points::takes_slot(quality.as_ref(), Some(file), prefs)
            })
        };
        if !copies.owned.iter().any(better) {
            continue;
        }
        let slot = crate::store::episode_slot(tmdb_id, season, episode);
        let names = app.store.get_selection(slot).await;
        if names.is_none_or(|sel| staying(&sel.hash)) {
            left.insert(episode);
        }
    }
    left
}

/// The post-aired-lookup body of [`try_consolidate_show`]: given the show's copies already read,
/// with the record each was read from (`copies`, [`show_copies`]: the records give each owned
/// episode its own file's quality), and its aired-episode set, consolidate each
/// scattered season into a
/// full-season cached pack. Split out from `try_consolidate_show` (which resolves the aired set
/// through its injected lookup) so the staging → record → repoint → prune orchestration can be
/// driven with an aired set directly. `adopted` holds `(hash, torrent id)` of the copies the
/// visit's earlier phases adopted ([`ShowEpisodePass::adopted`]): each counts as present, and is
/// pruned by its id when the listing doesn't show it yet. A copy the new pack supersedes is pruned
/// only when rule 40 lets it go ([`prunable_after_swap`]); its slots move either way. From a
/// season's post-stage read check to the last delete of its prune it holds
/// `AppState::redundant_removal` (ruling 27), as [`apply_upgrade`] does for a swap.
pub(super) async fn consolidate_show_seasons(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    copies: &ShowCopies,
    aired: &[(u32, u32)],
    adopted: &[(String, String)],
    idle_window: Duration,
) -> Result<(), UpgradeSkip> {
    let ShowCopies { owned, records } = copies;
    // A representative request (for imdb id + metadata): prefer an owned record that actually has a
    // non-empty IMDB id (a mixed group's first record may be an empty-imdb mirror — see scrape_sample).
    let Some(sample) = scrape_sample(owned) else {
        return Err(UpgradeSkip::NoChange("no owned records".into()));
    };

    // Seasons currently held as SCATTERED single-episode torrents (provides.len()==1).
    let mut seasons: Vec<u32> = owned
        .iter()
        .filter(|(_, r)| r.provides.len() == 1)
        .map(|(_, r)| r.provides[0].0)
        .collect();
    seasons.sort_unstable();
    seasons.dedup();

    // We have scattered episodes to consolidate but TMDB returned no aired episodes — almost
    // certainly a transient air-date lookup failure (`aired_episodes` swallows TMDB errors as empty).
    // Defer rather than stamp the cursor (which would skip this show for a full cursor wrap on a daily
    // job), mirroring the movie path's transient-failure handling.
    if !seasons.is_empty() && aired.is_empty() {
        return Err(UpgradeSkip::Deferred(
            "aired-episode lookup empty (likely transient TMDB failure)".into(),
        ));
    }

    // Fetch the per-title blacklist ONCE and test membership in memory (mirrors `rank_changes`),
    // rather than one awaited redb read per ranked candidate across every season.
    let blacklist = app
        .store
        .blacklisted_hashes_for(MediaKind::Series, tmdb_id)
        .await;
    let corrected_away = corrected_away_from(app, MediaKind::Series, tmdb_id).await?;
    let decided = decided(app).await?;
    let turned_away = &decided.turned_away;
    for season in seasons {
        // One search per season: a waiting switch stops the pass before the next one. A season
        // consolidated already is recorded and stays.
        if move_waits(app) {
            return Err(UpgradeSkip::Busy(MOVE_WAITS.into()));
        }
        let season_aired = crate::tasks::season_aired(aired, season);
        if season_aired.is_empty() {
            continue;
        }
        // Already a full-season pack owned for this season? (any hash whose provides covers it)
        let already_pack = owned.iter().any(|(_, r)| {
            let eps: Vec<u32> = r
                .provides
                .iter()
                .filter(|(s, _)| *s == season)
                .map(|(_, e)| *e)
                .collect();
            season_aired.iter().all(|e| eps.contains(e)) && r.provides.len() > 1
        });
        if already_pack {
            continue;
        }

        // Consolidation only makes sense when there are ≥2 owned records to MERGE for this season.
        // With a single owned record (e.g. a one-aired-episode season held as a singleton), adopting
        // an equal-quality single-episode "pack" is a lateral move, not a consolidation — and because
        // a pack may gather an episode for a loss of less than the step (`points::may_gather`), two
        // equal cached releases would swap A→B→A every daily tick (add + 4 MB probe + delete +
        // selection churn → spurious Jellyfin re-notify). Require genuine scatter to merge. (Once
        // episodes accumulate into ≥2 records the season is consolidated; a single record is left for
        // the acquisition path to fill.)
        if !season_has_scatter(owned, season) {
            continue;
        }
        if split_by_the_search(app, tmdb_id, season) {
            debug!(
                "consolidate: tmdb {} s{}: the search has this season as several, so no pack holds it",
                tmdb_id, season
            );
            continue;
        }
        // A `Pending` record supplying the season is `observe`'s (still downloading or unchecked):
        // leave the season alone until it settles rather than count it as scatter and prune it.
        if owned.iter().any(|(_, r)| {
            r.status == OwnedStatus::Pending && r.provides.iter().any(|(s, _)| *s == season)
        }) {
            continue;
        }

        // Per-episode owned quality across ALL records that supply an episode of this season (the
        // prune below supersedes any of them), each at its own file's. One of unknown quality counts
        // as the lowest, and one with none recorded is due a read and holds the pack back.
        let prefs = &app.config.acquisition.prefs;
        let season_owned_q = season_owned_quality(owned, records, decided, prefs, tmdb_id, season);
        // The copies consolidating this season repoints or prunes: those of its aired and owned
        // episodes.
        let mut season_eps: Vec<(u32, u32)> = season_aired.iter().map(|e| (season, *e)).collect();
        season_eps.extend(
            owned
                .iter()
                .flat_map(|(_, r)| r.provides.iter().copied())
                .filter(|(s, _)| *s == season),
        );
        let season_copies =
            copies_serving(app, MediaKind::Series, tmdb_id, Some(&season_eps)).await;
        // The releases passed over for an episode of the season whose slot holds a pick (rule 17
        // of the releases design): the pack would move that slot, so it is never one of them.
        let passed_over: std::collections::HashSet<String> = season_eps
            .iter()
            .flat_map(|&(s, e)| {
                passed_over_for(decided, &crate::store::episode_slot(tmdb_id, s, e))
            })
            .collect();
        // Each live pick of the season, at the quality its copy serves the episode (rule 17): the
        // pack would end the pick, so it is taken only when it beats every one of them (ruling 12).
        // Any pack beats one of a ruled-out kind. A pick whose copy is not among the show's copies
        // cannot be judged, and the season is left as it is.
        let mut picks: Vec<((u32, u32), ServedFile)> = Vec::new();
        let mut pick_unjudged = false;
        for &(s, e) in &season_eps {
            let slot = crate::store::episode_slot(tmdb_id, s, e);
            let Some(mark) = live_pick(decided, &slot) else {
                continue;
            };
            match owned
                .iter()
                .find(|(h, _)| h.eq_ignore_ascii_case(&mark.hash))
            {
                Some((hash, copy)) => {
                    let record = records.get(&hash.to_ascii_lowercase());
                    let of_it = (hash.as_str(), copy);
                    let quality =
                        episode_quality(&decided.judged, of_it, record, tmdb_id, (s, e), prefs);
                    let pick = ServedFile {
                        quality: or_unread(quality),
                        standing: Standing::Unjudged,
                    };
                    picks.push(((s, e), pick));
                }
                None => pick_unjudged = true,
            }
        }
        if pick_unjudged {
            debug!(
                "consolidate: tmdb {} s{}: a pick's copy is not among the show's copies; the season is left as it is",
                tmdb_id, season
            );
            continue;
        }
        // Rule 34 of the unread-files design: an episode an admin keeps a file of is left out. It
        // sets no bar (`season_owned_quality`) and keeps its slot, and no copy of it is replaced.
        let kept_episodes: std::collections::HashSet<(u32, u32)> = season_eps
            .iter()
            .copied()
            .filter(|&episode| keeps_a_file_of(decided, records, tmdb_id, episode))
            .collect();
        // Ruling AB: a pack would put no episode of a season whose every aired episode is kept in
        // a slot, and would stay beside the copies it replaces nothing of.
        if season_aired
            .iter()
            .all(|&e| kept_episodes.contains(&(season, e)))
        {
            debug!("consolidate: tmdb {tmdb_id} s{season}: an admin keeps a file of every aired episode; no pack is searched for");
            continue;
        }
        // A copy of a kept episode is neither replaced nor pruned: the episode's slot stays where
        // it is and may name it.
        let holds_a_kept_episode =
            |rec: &TitleCopy| rec.provides.iter().any(|ep| kept_episodes.contains(ep));
        // An episode still to be read for its picture goes into no pack (rule 19 of the points
        // design), so the season's search would find nothing it could take (ruling 73 of the points
        // plan).
        if season_owned_q
            .iter()
            .any(|(_, owned)| owned.quality.kinds_due)
        {
            debug!("consolidate: tmdb {tmdb_id} s{season}: {NOT_READ_YET}");
            continue;
        }
        // A gathered season counts as one of the pass's swaps, and none is searched for once they
        // are used up (rule 28 of the points design).
        if !app.swaps_left() {
            debug!("consolidate: tmdb {tmdb_id} s{season}: {ENOUGH_REPLACED}");
            return Err(UpgradeSkip::Deferred(ENOUGH_REPLACED.into()));
        }
        // Whether the season is still scattered among two or more copies without the episodes
        // `left` ([`season_has_scatter`]): with fewer there is nothing to gather.
        let gathers_enough = |left: &std::collections::HashSet<u32>| {
            let supplies = |copy: &TitleCopy| {
                (copy.provides.iter()).any(|(s, e)| *s == season && !left.contains(e))
            };
            owned.iter().filter(|(_, copy)| supplies(copy)).count() >= 2
        };

        // Scrape the season (episode 1 query returns season packs too), by the IMDb id the show's
        // translation was read under, so the search translates by the numbering the pack is read
        // by below.
        let imdb_id = app.search_id_of(tmdb_id, &sample.request.imdb_id);
        let raws = match app
            .scraper
            .find(&imdb_id, MediaKind::Series, Some(season), Some(1))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // A scrape failure is transient → Deferred (don't stamp the cursor), matching the
                // movie path. Earlier seasons already consolidated this tick are durable; remaining
                // seasons are retried next tick (an already-consolidated season skips via already_pack).
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} scrape failed: {e}"
                )));
            }
        };
        app.was_answered();
        if app.numbers_moved(tmdb_id, &imdb_id) {
            return Err(UpgradeSkip::Deferred(format!("s{season}: {NUMBERS_MOVED}")));
        }
        // Try the CACHED, not-owned candidate packs best first (the hard filters — cam/telesync,
        // ruled-out kinds — are applied inside the helper).
        let order = ordering_prefs(app, &sample.request);
        let readings = readings_of_found(app, &raws).await.map_err(|e| {
            UpgradeSkip::Deferred(format!("s{season} the readings could not be read ({e})"))
        })?;
        // Ruling 29, read for the season's first candidate that gets that far: the copies a
        // consolidation replaces, as far as they can be told before staging (each owned copy all of
        // whose episodes are aired ones of the season, which the pack must hold), the torrents of
        // the season that stay after it, and the library with the pack in it.
        let mut before_staging = None;
        let gathering = FoundFor::Season(season);
        for r in rank_cached_pack_candidates(&raws, &order, group_hashes, &readings) {
            let hash = r.info_hash.to_ascii_lowercase();
            // Nor one dropped before because dedup would have deleted it again (ruling V).
            if blacklist.contains(&hash)
                || known_not_a_season_pack(app, tmdb_id, season, &r.info_hash)
                || known_unreadable_pack(app, tmdb_id, season, &r.info_hash)
                || known_lesser_pack(app, (tmdb_id, season, &r.info_hash))
                || corrected_away
                    .get(&hash)
                    .is_some_and(|away| refuses_season(away, season))
                || turned_away.refuses_season(&hash, tmdb_id, season)
                || passed_over.contains(&hash)
                || app
                    .engine
                    .upgrade_was_undone(&(MediaType::Show, tmdb_id), &gathering, &hash)
                || passed_over_for_now(app, MediaKind::Series, tmdb_id, &hash)
            {
                continue;
            }
            // `consolidation_target`'s no-regression half needs only the scraped quality: skip a
            // candidate that loses the step for an owned episode BEFORE staging it (e.g. the
            // lesser pack a season's singles were split from, or a single listed under the E1
            // query) instead of adding, polling and deleting it on every visit.
            let prefs = &app.config.acquisition.prefs;
            let pack_quality = QualitySummary::of(&r);
            let as_found = QualitySummary::of_candidate(&r);
            if !(season_owned_q.iter()).all(|(_, owned)| owned.goes_into(&as_found, prefs)) {
                continue;
            }
            // Nor a pack that does not beat a pick of the season, judged as the per-episode
            // phases judge a candidate.
            if !(picks.iter()).all(|(_, pick)| pick.gives_way_to(&as_found, prefs)) {
                continue;
            }
            // Both asked of the pack's file of each episode, once it was read.
            let file_may_gather = |(_, episode): (u32, u32), file: &QualitySummary| {
                let of_it = season_owned_q.iter().filter(|(e, _)| *e == episode);
                let mut picks = picks.iter().filter(|((_, e), _)| *e == episode);
                of_it
                    .into_iter()
                    .all(|(_, owned)| owned.goes_into(file, prefs))
                    && picks.all(|(_, pick)| pick.gives_way_to(file, prefs))
            };
            // Nor a hash recorded under another title, or only shown (`group_hashes` holds this
            // show's): staging would overwrite that record (as in `rank_changes`).
            if app.store.get_torrent(r.info_hash.clone()).await.is_some() {
                continue;
            }
            if before_staging.is_none() {
                // Rule 12 of the points design: a better copy that is there already takes the slot
                // of each pick the pack may replace.
                let slots = picks.iter();
                let slots = slots.map(|((s, e), _)| crate::store::episode_slot(tmdb_id, *s, *e));
                let slots: Vec<String> = slots.collect();
                let (title, found) = ((MediaType::Show, tmdb_id), std::slice::from_ref(&r));
                let given = give_to_a_better_copy(app, &title, &slots, found, idle_window).await;
                if given == PickedSlot::BeingRead {
                    return Err(UpgradeSkip::Deferred(
                        "a copy of the season is being read; skip consolidation staging".into(),
                    ));
                }
                let aired: Vec<(u32, u32)> = season_aired
                    .iter()
                    .map(|e| (season, *e))
                    .filter(|ep| !kept_episodes.contains(ep))
                    .collect();
                let replaced: Vec<String> = owned
                    .iter()
                    .filter(|(_, rec)| {
                        !rec.provides.is_empty()
                            && !holds_a_kept_episode(rec)
                            && rec
                                .provides
                                .iter()
                                .all(|(s, e)| *s == season && season_aired.contains(e))
                    })
                    .map(|(h, _)| h.clone())
                    .collect();
                // The show's other copies of the season's episodes, which no pack of it replaces.
                let left: Vec<String> = owned
                    .iter()
                    .filter(|(h, rec)| {
                        !replaced.contains(h) && rec.provides.iter().any(|(s, _)| *s == season)
                    })
                    .map(|(h, _)| h.clone())
                    .collect();
                let swapped = (MediaType::Show, tmdb_id);
                let replacing = Replacing::Episodes(&aired);
                let foreseen = foresee(app, &swapped, replacing, Taking::Every).await;
                let staying = foreseen.staying(&replaced, &left);
                before_staging = Some((foreseen, replaced, staying));
            }
            let Some((foreseen, replaced, staying)) = &before_staging else {
                continue;
            };
            let promised = (season_aired.iter())
                .filter(|e| !kept_episodes.contains(&(season, **e)))
                .map(|e| (*e, as_found.clone()))
                .collect();
            let of_the_season = (tmdb_id, season);
            let stays = |hash: &str| staying.contains(&hash.to_ascii_lowercase());
            let left =
                left_to_better_copies(app, decided, of_the_season, copies, &promised, &stays).await;
            if !gathers_enough(&left) || !foreseen.lasts(&r, replaced).await {
                debug!(
                    "consolidate: tmdb {tmdb_id} s{season}: pack {} would serve too few episodes beside the better copies that stay; not staged",
                    short_hash(&r.info_hash)
                );
                continue;
            }

            // Pre-stage read check (mirrors the movie / per-episode / whole-pack paths): don't
            // add + select + probe (a 4 MB CDN fetch) a pack that the post-stage re-check would only
            // roll back because one of the season's copies is being read. This also short-circuits
            // the wasted staging when the per-episode phase already deferred this tick for the same
            // reason.
            if being_read(app, &season_copies, idle_window).await {
                return Err(UpgradeSkip::Deferred(
                    "a copy of the season is being read; skip consolidation staging".into(),
                ));
            }

            // Stage: add + select all videos + poll for the cached verdict (never adopt an uncached
            // pack: we never speculatively download a consolidation). A pack already in the provider
            // account is never staged (see `add_staging_candidate`); it, a failed add and an
            // uncached pack all move on to the next pack (the helper deletes what it added). A busy
            // provider would queue the next pack's add too, so it ends the pass.
            may_stage(app).await?;
            match app.may_add(MediaKind::Series, tmdb_id, &r.info_hash) {
                MayAdd::Yes => {}
                MayAdd::NotThisOne => {
                    app.waits_for_a_pack(replaced);
                    continue;
                }
                MayAdd::NoMore => {
                    debug!("consolidate: tmdb {tmdb_id} s{season}: {ENOUGH_REPLACED}");
                    return Err(UpgradeSkip::Deferred(ENOUGH_REPLACED.into()));
                }
            }
            let corrections = staging_corrections(app, tmdb_id, &r.info_hash).await?;
            let all = FileSelection::AllVideos;
            let of_the_show = (MediaKind::Series, tmdb_id);
            let StagedTorrent {
                torrent_id, fresh, ..
            } = match stage_for_the_pass(app, of_the_show, &r.info_hash, all).await {
                Ok(v) => v,
                Err(busy @ UpgradeSkip::Busy(_)) => return Err(busy),
                Err(_) => continue,
            };
            // (season, episode, path) of each selected video, as `observe` records them for the
            // same torrent: the release's corrections first, then the names, code-less pack files
            // under an explicit season included ([`crate::acquire::episode_files_as_corrected`]).
            // In the numbering of the search for the season's first episode that found the pack,
            // the episode its record names, as the visit read it before the search.
            let numberings = app.numberings_of(tmdb_id);
            let numbering = numberings.of(tmdb_id);
            let searched = Some((season, 1));
            let eps = crate::acquire::episode_files_as_corrected(
                &fresh,
                &corrections,
                tmdb_id,
                numbering,
                searched,
            );
            // Consolidation adopts a single-season pack only. A multi-season ("complete series") pack
            // would leave its other seasons recorded-as-owned but un-repointed/un-pruned — reject it
            // so provides/selection/prune stay consistent for the target season.
            if eps.iter().any(|(s, _, _)| *s != season) {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                remember_not_a_season_pack(app, tmdb_id, season, &r.info_hash);
                continue;
            }
            let pack_episodes: Vec<u32> = eps
                .iter()
                .filter(|(s, _, _)| *s == season)
                .map(|(_, e, _)| *e)
                .collect();

            let input = ConsolidationInput {
                aired_episodes: season_aired.clone(),
                owned_episode_quality: season_owned_q.clone(),
                pack_cached: true,
                pack_episodes: {
                    let mut v = pack_episodes.clone();
                    v.sort_unstable();
                    v.dedup();
                    v
                },
                pack_quality: as_found,
            };
            if !consolidation_target(&input, prefs) {
                // Non-destructive: drop the staged pack. A pack missing an aired episode stays
                // missing it (its files never change), so it is never staged again. (The
                // no-regression half was already checked before staging.)
                discard_staged(app, &r.info_hash, &torrent_id).await;
                if !season_aired.iter().all(|e| input.pack_episodes.contains(e)) {
                    remember_not_a_season_pack(app, tmdb_id, season, &r.info_hash);
                }
                continue;
            }
            // Each episode at two files, each at its served quality, against the owned copies of
            // that episode: a release can tag more than its files do, and an episode can be listed
            // twice. One is the file its slot will name, its first in `eps`, which the library
            // plays at first. The other is the one the repoint may then move the slot to, which
            // phase (a2) and dedup judge the pack by ([`staged_episode_quality`]). A pack judged by
            // its release alone, or by one of the two, would play a worse file than the copy it
            // replaces, or be adopted here and split again by phase (a2), visit after visit. Asked
            // by the names before the files are read, and once more by what was read (rule 17 of
            // the points design). A pack that fails is remembered for the season under the points
            // in force ([`LESSER_PACKS`]), since its files never change.
            let title = crate::torrents::HeldTitle {
                kind: MediaKind::Series,
                tmdb_id,
                ..crate::torrents::HeldTitle::from_request(&sample.request)
            };
            let wanted = crate::languages::Wanted::of(prefs, &sample.request);
            let holds_a_lesser_file = |read: &ReadFiles, checked: bool| {
                let slot_files = eps
                    .iter()
                    .filter(|(s, _, _)| *s == season)
                    .map(|(_, e, path)| {
                        let reading = read.get(path).and_then(Option::as_ref);
                        let mut file =
                            crate::languages::file_quality(&pack_quality, path, reading, &wanted);
                        file.kinds_due &= checked;
                        (*e, file)
                    });
                // A file in no slot that could not be read costs the pack nothing.
                let serving = staged_episode_quality(
                    &fresh,
                    title.clone(),
                    &pack_quality,
                    &corrections,
                    numbering,
                    searched,
                    (read, prefs),
                );
                let serving = serving.into_iter().filter(|((s, _), _)| *s == season);
                slot_files
                    .chain(serving.map(|((_, e), mut file)| {
                        file.kinds_due = false;
                        (e, file)
                    }))
                    .any(|(e, file)| !file_may_gather((season, e), &file))
            };
            let read_before = readings.get(&hash).cloned().unwrap_or_default();
            if holds_a_lesser_file(&read_before, false) {
                debug!(
                    "consolidate: tmdb {} s{} pack {}: a file reads below an owned copy of its episode; not adopted",
                    tmdb_id, season, short_hash(&r.info_hash)
                );
                discard_staged(app, &r.info_hash, &torrent_id).await;
                remember_lesser_pack(app, (tmdb_id, season, &r.info_hash));
                continue;
            }
            // Validate the show identity on a representative episode file, then read every file
            // the pack would put in a slot, each of which must pass the same probe gate as
            // acquisition (rule 28 of the unread-files design). A pack with no file in the season
            // can't pass `consolidation_target`, but the adopt path below must never be reachable
            // without both gates, so it is dropped here too.
            let Some((es, ee, path)) = eps.iter().find(|(s, _, _)| *s == season) else {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                continue;
            };
            // The slots the pack takes, each with the file it names: those of the season's
            // episodes but the kept ones, and but those a better copy that stays would get back.
            let mut slot_files: Vec<((u32, u32), String)> = eps
                .iter()
                .filter(|(s, e, _)| *s == season && !kept_episodes.contains(&(*s, *e)))
                .map(|(s, e, path)| ((*s, *e), path.clone()))
                .collect();
            // The file of each slot, as the names and then what was read say it is.
            let of_the_slots = |slots: &[((u32, u32), String)], read: &ReadFiles| {
                let mut files = std::collections::BTreeMap::new();
                for ((_, e), path) in slots {
                    let reading = read.get(path).and_then(Option::as_ref);
                    let mut file =
                        crate::languages::file_quality(&pack_quality, path, reading, &wanted);
                    file.kinds_due = false;
                    files.entry(*e).or_insert(file);
                }
                files
            };
            let files = of_the_slots(&slot_files, &read_before);
            let mut left =
                left_to_better_copies(app, decided, of_the_season, copies, &files, &stays).await;
            slot_files.retain(|((_, e), _)| !left.contains(e));
            if !gathers_enough(&left) {
                debug!(
                    "consolidate: tmdb {tmdb_id} s{season}: pack {} serves too few episodes beside the better copies that stay; not adopted",
                    short_hash(&r.info_hash)
                );
                discard_staged(app, &r.info_hash, &torrent_id).await;
                remember_lesser_pack(app, (tmdb_id, season, &r.info_hash));
                continue;
            }
            let placed = staged_show_files(
                &fresh,
                tmdb_id,
                &pack_quality,
                &corrections,
                numbering,
                searched,
            );
            let first = ((*es, *ee), path.as_str());
            let checked = pack_files_to_read(&slot_files, &placed, tmdb_id, &kept_episodes, first);
            let staged = StagedCandidate {
                hash: &r.info_hash,
                torrent_id: &torrent_id,
                fresh: &fresh,
                corrections: &corrections,
                numbering,
                searched,
            };
            match check_staged_pack(app, staged, &checked, tmdb_id, &sample.request).await {
                Ok(()) => {
                    let Some(read_now) = read_of_pack(app, &hash, &checked).await else {
                        discard_staged(app, &r.info_hash, &torrent_id).await;
                        app.was_not_at_fault(MediaKind::Series, tmdb_id, &hash);
                        return Err(UpgradeSkip::Deferred(format!(
                            "s{season} what was read of a staged pack is not stored; dropped it"
                        )));
                    };
                    let files = of_the_slots(&slot_files, &read_now);
                    left.extend(
                        left_to_better_copies(app, decided, of_the_season, copies, &files, &stays)
                            .await,
                    );
                    slot_files.retain(|((_, e), _)| !left.contains(e));
                    if holds_a_lesser_file(&read_now, true) || !gathers_enough(&left) {
                        info!(
                            "consolidate: tmdb {tmdb_id} s{season}: pack {} is dropped after its check: {LESS_THAN_ITS_NAME}",
                            short_hash(&r.info_hash)
                        );
                        discard_staged(app, &r.info_hash, &torrent_id).await;
                        remember_lesser_pack(app, (tmdb_id, season, &r.info_hash));
                        continue;
                    }
                    app.passed(MediaKind::Series, tmdb_id, &hash);
                }
                Err(StagedReject::NextCandidate { why: reason, .. }) => {
                    debug!(
                        "consolidate: tmdb {} s{} pack {} not adopted: {}",
                        tmdb_id,
                        season,
                        short_hash(&r.info_hash),
                        reason
                    );
                    continue;
                }
                // No verdict (TMDB unreachable): not blacklisted. Consolidation stops for the rest
                // of the show and is retried on a later tick.
                Err(StagedReject::TitleUnavailable) => {
                    return Err(UpgradeSkip::Deferred(format!(
                        "s{season} title check unavailable (TMDB unreachable)"
                    )));
                }
                // A deferred probe (a CDN fetch that failed transiently) is not held against the
                // pack. Like a failed add or an uncached pack, it moves on to the next candidate
                // pack, which is staged and probed afresh; the deferred one is tried again on a
                // later visit.
                Err(StagedReject::ProbeDeferred) => continue,
            }
            // Fetch the provider listing for the prune BEFORE the idle gate, so there is NO network
            // round-trip between the idle check and the destructive repoint+prune below — a stream
            // starting in that window could otherwise have its old episode torrent deleted out from
            // under it. One wasted listing on a deferred tick is negligible for a daily job.
            // Distinguish a FETCH FAILURE from an empty account: an `unwrap_or_default()` empty would
            // make `prune_owned_hash_in` drop the old episode records while orphaning their still-
            // present torrents (re-adopted as duplicates). On `Err`, drop the staged pack (nothing is
            // recorded yet) and defer — mirrors the idle-defer below.
            let listing = match app.provider.get_torrents().await {
                Ok(l) => l,
                Err(_) => {
                    discard_staged(app, &r.info_hash, &torrent_id).await;
                    return Err(UpgradeSkip::Deferred(format!(
                        "s{season} provider listing unavailable; dropped staged pack"
                    )));
                }
            };
            // Ruling 27: consolidation's prune and dedup never judge at the same time. Held from
            // here, before what the pack supersedes is worked out and before the post-stage read
            // check, to the end of this season's prune: `prunable_after_swap` reads the records
            // under it, and dedup reads them after these deletes. Taken after the run gate (held for
            // the whole pass), so that a wait for dedup, in which the scan may move a slot, comes
            // before both, and held across store reads and writes, in-memory checks and the
            // provider's deletes only.
            let _judging = app.redundant_removal.lock().await;
            let pack_eps_for_season: std::collections::HashSet<u32> = eps
                .iter()
                .filter(|(s, _, _)| *s == season)
                .map(|(_, e, _)| *e)
                .collect();
            // Every owned hash this pack fully supersedes for the season (pruned below when rule 40
            // lets it go): every episode such a copy provides is in this season and in the new
            // pack, so no held episode is left on a slot that isn't repointed. A copy with no
            // `provides` (files beside the show with no episode read, rule 42) is never one, nor is
            // a copy of a kept episode or one that a slot left alone names, whose slot stays where it
            // is (ruling 38 of the points plan). Whether a copy stays was asked before the pack's
            // episodes were known, and it may hold one that has not aired.
            let mut keeps_a_slot = std::collections::HashSet::new();
            for e in &left {
                let slot = crate::store::episode_slot(tmdb_id, season, *e);
                let names = app.store.get_selection(slot).await;
                keeps_a_slot.extend(names.map(|sel| sel.hash.to_ascii_lowercase()));
            }
            let superseded: Vec<&(String, TitleCopy)> = owned
                .iter()
                .filter(|(h, rec)| {
                    !h.eq_ignore_ascii_case(&r.info_hash)
                        && !keeps_a_slot.contains(&h.to_ascii_lowercase())
                        && !rec.provides.is_empty()
                        && !holds_a_kept_episode(rec)
                        && rec
                            .provides
                            .iter()
                            .all(|(s, e)| *s == season && pack_eps_for_season.contains(e))
                })
                .collect();
            // The copies this consolidation replaces (the records it prunes, and what the season's
            // slots serve now) must still be in the account: `owned` holds the copies the pass's
            // listing showed, taken before it reached this show. If the user deleted all of them
            // since, the prune would read them as already gone and the season would come back as a
            // pack (see `apply_upgrade`). Drop the staged pack and move on to the next season. A
            // copy adopted earlier this visit counts as present even before the listing shows its
            // add (as for phase (a2)'s pack prune, `PackPrune::resolve`).
            let mut replaced: Vec<String> = superseded.iter().map(|(h, _)| h.clone()).collect();
            for ((s, e), _) in &slot_files {
                if let Some(sel) = app
                    .store
                    .get_selection(crate::store::episode_slot(tmdb_id, *s, *e))
                    .await
                {
                    replaced.push(sel.hash);
                }
            }
            replaced.retain(|h| !h.eq_ignore_ascii_case(&r.info_hash));
            let adopted_now = replaced
                .iter()
                .any(|h| adopted.iter().any(|(a, _)| a.eq_ignore_ascii_case(h)));
            if !replaced.is_empty() && !any_listed(&replaced, &listing) && !adopted_now {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                debug!(
                    "consolidate: tmdb {} s{} copies left the provider account; dropped staged pack {}",
                    tmdb_id, season, short_hash(&r.info_hash)
                );
                break;
            }
            // A pick swapped into a slot of the season while the pass ran, or one that passes the
            // pack over, holds its slot, and a pack turned away for one of them since is not taken,
            // as at [`apply_upgrade`] (rulings 14 and 28 of the releases plan).
            let season_slots: Vec<String> = eps
                .iter()
                .filter(|(s, _, _)| *s == season)
                .map(|(s, e, _)| crate::store::episode_slot(tmdb_id, *s, *e))
                .collect();
            if let Some(reason) =
                decided_since_the_pass_read(app, &r.info_hash, &season_slots).await
            {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                return Err(UpgradeSkip::Deferred(format!("s{season} {reason}")));
            }
            // Read check. If one of the season's copies is being read, drop the staged pack (no
            // dangling stage) and retry on a later tick; consolidation re-stages cheaply (the pack
            // is cached).
            if being_read(app, &season_copies, idle_window).await {
                discard_staged(app, &r.info_hash, &torrent_id).await;
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} copy being read; dropped staged pack"
                )));
            }
            // Record the pack owned+verified with full-season provides, `Fetched`, BEFORE
            // the repoint+prune: on a failed write the pack is rolled back ([`record_staged`]) and,
            // like any consolidation deferral, consolidation is deferred for the rest of the show,
            // so the scattered episodes are never pruned against an unrecorded pack, and the next
            // tick stages it afresh.
            let provides: Vec<(u32, u32)> = eps.iter().map(|(s, e, _)| (*s, *e)).collect();
            record_staged(
                app,
                &r.info_hash,
                &torrent_id,
                TitleCopy {
                    request: crate::store::AcquireRequest {
                        season: Some(season),
                        episode: Some(1),
                        ..sample.request.clone()
                    }, // episode: Some(1) is a sentinel — the authoritative full-season set is in `provides`.
                    origin: Origin::Fetched,
                    added_at: now_secs(),
                    status: OwnedStatus::Verified,
                    provides: provides.clone(),
                    quality: Some(pack_quality.clone()),
                },
            )
            .await
            .map_err(|e| UpgradeSkip::Deferred(format!("s{season} {e}")))?;
            // What the swap prunes: every owned hash this new pack fully supersedes for the
            // season (`superseded` above) — scattered single episodes AND any smaller/older pack
            // (e.g. a prior full-season pack that didn't cover a newly-aired episode), never the
            // adopted pack — that rule 40 lets go ([`LibraryNow::prunable`]): one another kept
            // title needs, or one added directly with a file DMM could not place, stays with its
            // slots moved. Judged with the pack's files as the scan will place them, all read by
            // now, so a pack dedup would delete again for a copy that stays is rolled back,
            // remembered for the show and the next candidate tried (ruling V of the unread-files
            // plan). The provider listing was fetched once above, before the read check, and is
            // reused here.
            let mut staged = StagedUpgrade {
                hash: r.info_hash.clone(),
                torrent_id: torrent_id.clone(),
                slot_files: slot_files
                    .iter()
                    .map(|((s, e), path)| {
                        (crate::store::episode_slot(tmdb_id, *s, *e), path.clone())
                    })
                    .collect(),
                files: placed,
                info: fresh.clone(),
            };
            let superseded: Vec<String> = superseded.iter().map(|(h, _)| h.clone()).collect();
            let adopted_hashes: Vec<String> = adopted.iter().map(|(h, _)| h.clone()).collect();
            let swapped = (MediaType::Show, tmdb_id);
            let asked = Asked::AtTheSwap {
                staged: &r.info_hash,
                adopted: &adopted_hashes,
            };
            let judged = judge_the_swap(
                app,
                &app.config,
                &swapped,
                &superseded,
                asked,
                &listing,
                &staged,
            )
            .await;
            let note = || {
                let gathering = gathering.clone();
                (app.engine).note_undone_upgrade(&swapped, gathering, &r.info_hash);
            };
            let pruned = match judged {
                Ok(Some(pruned)) => pruned,
                Ok(None) => {
                    roll_back_recorded(app, &staged).await;
                    note();
                    app.was_undone(MediaKind::Series, tmdb_id, &hash);
                    info!(
                        "consolidate: tmdb {tmdb_id} s{season}: dedup would delete pack {} again for a copy that stays; rolled it back, trying the next pack",
                        short_hash(&r.info_hash)
                    );
                    continue;
                }
                Err(reason) => {
                    roll_back_recorded(app, &staged).await;
                    return Err(UpgradeSkip::Deferred(format!("s{season} {reason}")));
                }
            };
            // Which copies stay is known only now that their languages were compared with the
            // pack's: one that the pack may not replace keeps its slot too.
            let (read, _) = (app.store.try_languages_of(&r.info_hash).await).unwrap_or_default();
            let stays = |hash: &str| {
                let goes = pruned.iter().any(|p| p.hash.eq_ignore_ascii_case(hash));
                !goes && any_listed(&[hash.to_string()], &listing)
            };
            let files = of_the_slots(&slot_files, &read);
            left.extend(
                left_to_better_copies(app, decided, of_the_season, copies, &files, &stays).await,
            );
            if !gathers_enough(&left) {
                roll_back_recorded(app, &staged).await;
                note();
                app.was_undone(MediaKind::Series, tmdb_id, &hash);
                info!(
                    "consolidate: tmdb {tmdb_id} s{season}: pack {} would serve too few episodes beside the better copies that stay; rolled it back, trying the next pack",
                    short_hash(&r.info_hash)
                );
                continue;
            }
            staged.slot_files.retain(|(slot, _)| {
                let episode = crate::selection::parse_slot(slot).and_then(|key| key.episode);
                episode.is_none_or(|(_, e)| !left.contains(&e))
            });
            app.count_swap();
            // Repoint every episode slot of this season to the pack, but those left alone. If any
            // repoint fails to persist, DEFER the prune below: deleting a scattered episode whose
            // slot still points at the old (about-to-be-deleted) hash would break that episode's
            // playback. Nothing is lost
            // — every episode is still served by its (un-pruned) scattered hash, and the pack is
            // already recorded owned. NOTE: once the pack owned-record has persisted, `already_pack`
            // short-circuits this season on subsequent ticks, so consolidation does NOT re-run the
            // failed repoint; recovery of the now-redundant scattered records is via the
            // duplicate-dedup pass. (A put_selection failure is a rare redb-write/disk error.)
            // Unlike `apply_upgrade`, no "pack still owned?" check is needed before the repoint:
            // `record_staged` wrote the pack's record just above with no network call in between.
            let mut repoint_ok = true;
            for (slot, path) in &staged.slot_files {
                if app
                    .store
                    .put_selection(
                        slot.clone(),
                        crate::store::SelectionEntry {
                            hash: r.info_hash.clone(),
                            file_path: path.clone(),
                        },
                    )
                    .await
                    .is_err()
                {
                    repoint_ok = false;
                }
            }
            if !repoint_ok {
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} selection repoint failed; deferring prune"
                )));
            }
            // Prune what the swap was judged to prune above. A copy adopted earlier this visit
            // that the listing doesn't show yet is deleted by the id its add returned. Nothing is
            // pruned once the pack's own record no longer stands ([`prune_behind_staged`]).
            if !prune_behind_staged(app, &r.info_hash, &pruned, &listing, adopted).await {
                return Err(UpgradeSkip::Deferred(format!(
                    "s{season} the record of pack {} no longer stands as it was staged; not pruning what it supersedes",
                    short_hash(&r.info_hash)
                )));
            }
            info!(
                "consolidate: tmdb {} season {} -> pack {}",
                tmdb_id,
                season,
                short_hash(&r.info_hash)
            );
            break; // one pack per season per tick
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
