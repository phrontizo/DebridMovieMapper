//! The search results a title may take, best first, and which of them are packs.

use super::checks::readings_of_found;
use super::copies::ServedFile;
use super::memory::{passed_over_for_now, was_no_single_of};
use super::pass::UpgradePass;
use super::picks::{decided, passed_over_for};
use super::UpgradeSkip;
use crate::acquire::FoundFor;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::store::movie_slot;
use crate::vfs::MediaType;
use tracing::warn;

/// Whether a candidate's addon-reported file is a container the probe can never read (a known file
/// name that isn't MKV/MP4, e.g. `.avi`). Upgrade staging adopts only a probe `Pass`, so such a
/// candidate could only ever be staged and rejected — skip it before the add + cached-poll + probe.
/// A candidate with NO reported file name is kept: its container is unknown until staged.
fn known_unverifiable(r: &release::ReleaseInfo) -> bool {
    r.file_name.is_some() && !r.container.is_verifiable()
}

/// The prefs upgrade candidates are ORDERED by: the configured prefs with `AUDIO_LANGUAGE=original`
/// resolved against the title's TMDB original + spoken languages (`req`), exactly as acquisition
/// ranks them. The raw prefs have no per-title language to hold a name against, so a release tagged
/// with the wrong language (`Rus`, 🇷🇺) would be staged like any other, and, if its audio tracks are
/// untagged, pass the probe. The hard filters and the points don't depend on audio, so these prefs
/// filter and count exactly what the raw ones do.
pub(super) fn ordering_prefs(
    app: &UpgradePass<'_>,
    req: &crate::store::AcquireRequest,
) -> crate::config::QualityPrefs {
    app.config.acquisition.prefs.with_resolved_audio(
        req.original_language.as_deref(),
        req.spoken_languages.as_deref().unwrap_or_default(),
    )
}

/// The releases a person corrected away from the title `media` `tmdb_id`, by lowercased hash (rule
/// 20 of the re-match design), with every release whose corrections row does not decode. A read
/// that fails as a whole defers, so nothing is staged until the table can be read.
pub(super) async fn corrected_away_from(
    app: &UpgradePass<'_>,
    media: MediaKind,
    tmdb_id: u64,
) -> Result<std::collections::HashMap<String, crate::corrections::Away>, UpgradeSkip> {
    app.store
        .corrected_away_from(media, tmdb_id)
        .await
        .map_err(|e| {
            warn!(
                "upgrade: tmdb {tmdb_id} — the corrections table could not be read ({e}); no title is searched for until it can be"
            );
            UpgradeSkip::Deferred("the corrections could not be read".into())
        })
}

/// Whether `away` refuses a pack of `season`: a season's request is a request for each of its
/// episodes, so a release moved away from any of them is refused (rule 20 of the re-match design).
pub(super) fn refuses_season(away: &crate::corrections::Away, season: u32) -> bool {
    match away {
        crate::corrections::Away::Whole => true,
        crate::corrections::Away::Episodes(episodes) => episodes.iter().any(|(s, _)| *s == season),
    }
}

/// Rank all CACHED target-improvement candidates best-first, skipping owned and blacklisted
/// hashes, releases a person corrected away from the title or the episode `req` names (rule 20 of
/// the re-match design) or an admin turned away for either (rule 29 of the releases design) or
/// passed over for that slot when they picked the copy it holds ([`passed_over_for`], rule 17),
/// releases dropped before because dedup would have deleted them again ([`undone_by_dedup`]), for
/// a film a release of several films (a set, rule 33: its search result
/// shows one, [`release::search_result_shows_a_set`], or its file list showed one,
/// `AcquisitionEngine::is_known_set`), candidates whose reported file is a known-unverifiable
/// container ([`known_unverifiable`]), anything a hard filter drops ([`release::hard_filter`]), and
/// a release whose name gives only other languages than the title's or whose file is too small to
/// be one ([`release::comes_last`] under the [`ordering_prefs`] of `req`), which never takes the
/// place of a copy whatever sets the bar (rule 10 of the points design). A release DMM read before
/// counts by what its file says ([`crate::languages::as_read`]), so one dropped after its check is
/// not staged again for a name that promises more, and is once an admin's points say so. Where the
/// search result does not name the file that was checked, what an earlier check of it found counts
/// (`AcquisitionEngine::found_to_be`).
/// The improving candidates are those the copy that sets the `bar` gives way to
/// ([`ServedFile::gives_way_to`]), ordered as acquisition orders them ([`release::rank_key`]). The
/// caller stages them in order until one is adopted (in-tick fall-through), so a top candidate that
/// fails a candidate-specific gate no longer ends the tick.
pub(super) async fn rank_changes(
    app: &UpgradePass<'_>,
    media: MediaKind,
    tmdb_id: u64,
    raws: &[release::RawCandidate],
    bar: &ServedFile,
    owned_hashes: &[String],
    req: &crate::store::AcquireRequest,
) -> Result<Vec<release::ReleaseInfo>, UpgradeSkip> {
    let prefs = &app.config.acquisition.prefs;
    let order = ordering_prefs(app, req);
    let readings = readings_of_found(app, raws).await.map_err(|e| {
        warn!(
            "upgrade: tmdb {tmdb_id} — what was read from the releases before could not be read ({e}); not searched for until it can be"
        );
        UpgradeSkip::Deferred("the readings could not be read".into())
    })?;
    // Fetch the per-title blacklist ONCE and test membership in memory, rather than one awaited redb
    // read per candidate (Torrentio commonly returns dozens of streams per title) — mirrors `acquire`.
    let blacklist = app.store.blacklisted_hashes_for(media, tmdb_id).await;
    // Beside the blacklist, the releases a person corrected away from this title, or from the
    // episode `req` names (rule 20 of the re-match design).
    let corrected_away = corrected_away_from(app, media, tmdb_id).await?;
    // Nor a release an admin turned away for the title, or for the episode `req` names.
    let decided = decided(app).await?;
    let turned_away = &decided.turned_away;
    let wanted: Vec<(u32, u32)> = match (req.season, req.episode) {
        (Some(s), Some(e)) => vec![(s, e)],
        _ => Vec::new(),
    };
    // Nor one the admin passed over when they picked the copy the slot holds (rule 17): the film's
    // slot, or the slot of the episode `req` names.
    let slot = match (media, req.season, req.episode) {
        (MediaKind::Movie, ..) => Some(movie_slot(tmdb_id)),
        (MediaKind::Series, Some(s), Some(e)) => Some(crate::store::episode_slot(tmdb_id, s, e)),
        (MediaKind::Series, ..) => None,
    };
    let passed_over = slot
        .map(|slot| passed_over_for(decided, &slot))
        .unwrap_or_default();
    let title = (MediaType::from(media), tmdb_id);
    let found_for = match wanted[..] {
        [episode] => FoundFor::Episode(episode),
        _ => FoundFor::Film,
    };
    let mut scored: Vec<(release::RankKey, release::ReleaseInfo)> = Vec::new();
    let track = crate::languages::Wanted::of(prefs, req);
    for raw in raws {
        let mut r = release::parse(raw);
        crate::languages::as_read(&mut r, &readings, &track);
        if let Some(file) = app.engine.found_to_be(&title, &r.info_hash, &track) {
            r.read = Some(file);
        }
        if owned_hashes
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&r.info_hash))
        {
            continue;
        }
        let hash = r.info_hash.to_ascii_lowercase();
        if blacklist.contains(&hash) {
            continue;
        }
        if corrected_away
            .get(&hash)
            .is_some_and(|away| away.refuses(&wanted))
        {
            continue;
        }
        if turned_away.refuses(&hash, media, tmdb_id, &wanted) || passed_over.contains(&hash) {
            continue;
        }
        // Nor one dropped before its swap because dedup would have deleted it again (ruling V of
        // the unread-files plan).
        if app.engine.upgrade_was_undone(&title, &found_for, &hash) {
            continue;
        }
        // Nor one whose check never answers, or that was of no use within the last week, for the
        // title or as the single of the episode `req` names.
        let no_single = |episode: &(u32, u32)| was_no_single_of(app, tmdb_id, &hash, *episode);
        if passed_over_for_now(app, media, tmdb_id, &hash) || wanted.iter().any(no_single) {
            continue;
        }
        // Rule 33: a film is never upgraded to a release of several films, whose search result
        // shows one (rule 35) or whose file list did when it was last added (`is_known_set`).
        if media == MediaKind::Movie
            && (release::search_result_shows_a_set(raw) || app.engine.is_known_set(&r.info_hash))
        {
            continue;
        }
        if known_unverifiable(&r) || release::comes_last(&r, &order) {
            continue;
        }
        // Its place among the candidates, `None` for one a hard filter drops.
        let Some(key) = release::rank_key(&r, &order) else {
            continue;
        };
        // Nor any other hash that has a record: one of this title's copies that has left the
        // account (the caller passes only the present ones as `owned_hashes`), which must not be
        // added back, or a torrent recorded under another title, or only shown, whose record
        // staging would overwrite.
        if app.store.get_torrent(r.info_hash.clone()).await.is_some() {
            continue;
        }
        if bar.gives_way_to(&QualitySummary::of_candidate(&r), prefs) {
            scored.push((key, r));
        }
    }
    // Best first (stable for ties).
    scored.sort_by_key(|(key, ..)| std::cmp::Reverse(*key));
    // Dedup by info_hash: Torrentio can return the same infohash under multiple stream entries
    // (different source/title strings, sometimes ranked differently). Without this, a duplicate
    // whose first entry fails and is blacklisted would still be tried again from its second entry —
    // re-adding, re-probing and re-blacklisting the SAME torrent (stage_and_verify does NOT re-check
    // the blacklist). Keep the best entry (the first after the sort).
    let mut seen = std::collections::HashSet::new();
    Ok(scored
        .into_iter()
        .filter(|(_, r)| seen.insert(r.info_hash.to_ascii_lowercase()))
        .map(|(_, r)| r)
        .collect())
}

/// Whether the search has the TMDB season `season` of the show `tmdb_id` as two or more of its own.
/// A pack holds one of the search's seasons, so none is looked for that would hold all of this one.
pub(super) fn split_by_the_search(app: &UpgradePass<'_>, tmdb_id: u64, season: u32) -> bool {
    app.numberings_of(tmdb_id)
        .of(tmdb_id)
        .is_some_and(|numbering| !numbering.one_search_season(season))
}

/// Rank scraped candidates for a consolidation or a pack's replacement: keep only the CACHED packs
/// no hard filter drops, not in `owned_hashes` (and not a known-unverifiable container —
/// [`known_unverifiable`]), best first under `prefs` (which callers pass as the title's
/// [`ordering_prefs`]) in acquisition's order, `release::rank_key`. A pack DMM read before, as
/// `readings` hold it, is ranked by what its file says ([`crate::languages::as_read`]). One whose
/// name gives only other languages than the title's under those prefs, or whose file is too small
/// to be an episode ([`release::comes_last`]), is dropped: both callers judge a pack on its points
/// only, so it could replace correct-language copies, and untagged audio tracks would let it pass
/// the probe. So consolidation adopts the BEST pack, as acquisition would
/// rank it, instead of the first acceptable one in raw scraper order (which, once adopted, the
/// `already_pack` short-circuit would strand the season on). A single-episode
/// torrent ([`is_single_episode_stream`]) is dropped too: Torrentio lists every E1 single under the
/// season's episode-1 query, and staging one only to find it isn't a pack cost a full add + poll +
/// delete cycle per single on every visit. The async blacklist filter, and the skip of a hash owned
/// under another title, are applied by the caller (they can't be pure). Pure → unit-testable.
pub(super) fn rank_cached_pack_candidates(
    raws: &[crate::release::RawCandidate],
    prefs: &crate::config::QualityPrefs,
    owned_hashes: &[String],
    readings: &crate::languages::Readings,
) -> Vec<release::ReleaseInfo> {
    let wanted = crate::languages::Wanted::resolved(prefs);
    let mut scored: Vec<(release::ReleaseInfo, release::RankKey)> = raws
        .iter()
        .filter(|c| !is_single_episode_stream(c))
        .map(|c| {
            let mut r = release::parse(c);
            crate::languages::as_read(&mut r, readings, &wanted);
            r
        })
        .filter(|r| r.cached)
        .filter(|r| !known_unverifiable(r))
        .filter(|r| !release::comes_last(r, prefs))
        .filter(|r| {
            !owned_hashes
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&r.info_hash))
        })
        .filter_map(|r| release::rank_key(&r, prefs).map(|k| (r, k)))
        .collect();
    // Best first, in acquisition's order (`release::rank`).
    scored.sort_by_key(|(_, k)| std::cmp::Reverse(*k));
    // Dedup by info_hash (same rationale as rank_changes): a duplicated pack whose first entry
    // fails would otherwise be re-added/re-probed/re-blacklisted from its second entry.
    let mut seen = std::collections::HashSet::new();
    scored
        .into_iter()
        .filter(|(r, _)| seen.insert(r.info_hash.to_ascii_lowercase()))
        .map(|(r, _)| r)
        .collect()
}

/// Whether a scraped stream is a SINGLE-episode torrent: its torrent name — the first line of the
/// stream description (Torrentio's title; a later line names the file inside a pack) — carries
/// exactly one episode code and no episode range, or no code but a trailing ` - NN` episode number
/// (the anime form `[Group] Show - 05 (1080p)`, which acquisition and phase (a) adopt as a single;
/// a batch `[Group] Show - 01-12` has no such number). A season pack's name carries none
/// (`Show.S01.1080p…`) or a range (`S01E01-E10`, `S01E01-10`, `S01E01-S01E10`, `S01E01~E10`), and
/// a stream without a recognisable code is kept: its content is unknown until staged.
pub(crate) fn is_single_episode_stream(c: &crate::release::RawCandidate) -> bool {
    let name = c.description.lines().next().unwrap_or_default();
    match crate::vfs::parse_se_all(name).len() {
        0 => crate::identification::trailing_episode_number(name).is_some(),
        1 => !EPISODE_RANGE_RE.is_match(name),
        _ => false,
    }
}

/// Whether a scraped stream's torrent name (the first description line, as for
/// [`is_single_episode_stream`]) plainly names a torrent of several episodes: an episode range
/// (`S01E01-10`), two or more episode codes (`S01E01E02`), or a season token with no episode code or
/// number at all (`Show.S01.1080p`, `Show Season 2 1080p`, `Show.S01-S03`). The per-episode phases
/// (a) and (a2) adopt only a true single ([`stage_episode_candidate`]) and drop such a stream before
/// ranking, so a season pack Torrentio lists under every episode query is never staged only to be
/// rejected. A name with an episode word (`Season 1 Episode 5`, `S01.Ep05`) or a trailing ` - NN`
/// number (the anime form `[Group] Show S2 - 05`) is kept, as is one with no code or season token
/// (`Show Complete Series`): those are singles, or their content is unknown until staged.
pub(crate) fn is_pack_stream(c: &crate::release::RawCandidate) -> bool {
    let name = c.description.lines().next().unwrap_or_default();
    if EPISODE_RANGE_RE.is_match(name) {
        return true;
    }
    let codes: std::collections::HashSet<(u32, u32)> =
        crate::vfs::parse_se_all(name).into_iter().collect();
    match codes.len() {
        0 => {
            crate::vfs::season_tokens(name).0.is_some()
                && !crate::vfs::EPISODE_WORD_RE.is_match(name)
                && crate::identification::trailing_episode_number(name).is_none()
        }
        1 => false,
        _ => true,
    }
}

/// An episode code followed directly by a range to a later episode that `vfs::parse_se_all` reads
/// as a single code: `S01E01-10` (a dash-only continuation counts only when it names the next
/// episode) and `S01E01~E10`. It also matches `S01E01-S01E10`, whose two endpoints `parse_se_all`
/// reads anyway, as it does for `S01E01 - S01E10`. The trailing `\b` keeps a resolution after a
/// single episode's code (`S01E05-720p`) from reading as one. Only the contiguous `SxxEyy` form is
/// needed here: `parse_se_all` leaves an `NxM` or separated `S01.E01` code that opens a range
/// (`1x01-10`, `S01.E01-10`) undecoded and gives both endpoints of an explicit second code
/// (`1x01-1x10`, `S01.E01-E10`), so neither reads as one code.
static EPISODE_RANGE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)s\d{1,2}e\d{1,3}[-~](?:s\d{1,2})?e?\d{1,3}\b").unwrap()
});

#[cfg(test)]
mod tests;
