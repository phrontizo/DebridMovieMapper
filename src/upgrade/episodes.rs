//! The visit of a show, and the upgrade of its episodes one at a time.

use super::candidates::{is_pack_stream, rank_changes};
use super::checks::{
    check_staged, staged_show_files, staging_corrections, worth_the_swap, StagedCandidate,
    StagedReject, StillImproves,
};
use super::consolidation::try_consolidate_show;
use super::copies::{
    being_read, copies_serving, current_show_hashes, due_a_search, episode_copy, episode_quality,
    group_imdb_id, keeps_a_file_of, left_to_the_repoint, note_searched, or_unread, serving_file,
    show_copies, slot_copy, standing_in, stays_unchecked, ServedFile, ShowCopies, NOT_READ_YET,
};
use super::library::{foresee, Foreseen, Replacing, Taking};
use super::memory::{found_to_be_packs, note_a_refusal, note_of_no_use, NoUse};
use super::packs::{
    may_replace_whole, pack_episodes, replace_pack, replace_wrong_sound_packs,
    serves_the_rest_elsewhere, PackEpisodes, PackPhase, PackReplaced, PackSearch, PackSearches,
    PackTarget, SingleSearch, SinglesFound,
};
use super::pass::{
    may_stage, move_waits, shows_whose_numbers_wait, MayAdd, UpgradePass, ENOUGH_REPLACED,
    NUMBERS_MOVED,
};
use super::picks::{decided, give_to_a_better_copy, holds_an_open_pick, PickedSlot};
use super::staging::{
    discard_staged, record_staged, stage_for_the_pass, FileSelection, StagedTorrent,
};
use super::swap::{apply_upgrade, PackSwap, PrunePlan, ReplacedPrune, StagedUpgrade, SwapSkip};
use super::UpgradeSkip;
use crate::acquire::FoundFor;
use crate::languages::Standing;
use crate::now_unix_secs as now_secs;
use crate::points;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::OwnedStatus;
use crate::torrents::{Origin, TitleCopy};
use crate::vfs::MediaType;
use std::future::Future;
use std::time::Duration;
use tracing::{debug, info};

// ── per-episode upgrade + replacing a pack whole ──────────────────────────────────────────────

/// Stage ONE per-episode candidate: add + select + poll cached (via [`stage_and_await_cached`]),
/// locate the target `(season, episode)` among the resolved files (rejecting a multi-season pack —
/// that belongs to consolidation, not the per-episode path — and a candidate that turns out to lack
/// the target episode), validate the title, and probe the same audio/subtitle gate as acquisition.
/// The file the check read must also still be worth the swap (`still_improves`, [`worth_the_swap`]).
/// On success records the torrent as fetched for the episode ([`record_staged`]: `Verified`,
/// `Fetched`) and returns it for the episode's slot. On any failure the staged torrent is cleaned up
/// and the current release is left untouched (non-destructive). Episodes are read as acquisition
/// reads them ([`crate::acquire::episode_files_as_corrected`]: the release's corrections first, then
/// the names, read in the numbering of the search for the target episode), so a single-file release
/// that names its episode by an absolute number and no code (`[Group] Show - 05 (1080p).mkv`) is a
/// single. A candidate that is no single for ANY episode — its files carry more than one distinct
/// episode, or none that maps to one — is added to `not_singles` ([`EpisodeTick::not_singles`]): it
/// is rejected here for every target episode, so the caller skips it for the rest of the tick.
async fn stage_episode_candidate(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    base_req: &crate::store::AcquireRequest,
    cand: &release::ReleaseInfo,
    (season, episode): (u32, u32),
    still_improves: &StillImproves<'_>,
    not_singles: &mut std::collections::HashSet<String>,
) -> Result<StagedUpgrade, UpgradeSkip> {
    let hash = cand.info_hash.clone();
    let corrections = staging_corrections(app, tmdb_id, &hash).await?;
    let StagedTorrent {
        torrent_id, fresh, ..
    } = stage_for_the_pass(
        app,
        (MediaKind::Series, tmdb_id),
        &hash,
        FileSelection::AllVideos,
    )
    .await?;
    // The release was found by a search for the target episode, and its names are read in the
    // numbering that search gives them, here and by the scan once it is recorded so: the one the
    // visit read before it searched.
    let numberings = app.numberings_of(tmdb_id);
    let numbering = numberings.of(tmdb_id);
    let searched = Some((season, episode));
    let eps = crate::acquire::episode_files_as_corrected(
        &fresh,
        &corrections,
        tmdb_id,
        numbering,
        searched,
    );
    // Adopt a per-episode release ONLY when it is a TRUE singleton for the target (season, episode):
    // every parsed episode file must be exactly that episode. A multi-episode (or multi-season) pack
    // is left to the consolidation / whole-pack paths — adopting it here would record it with
    // provides=[(season, episode)] (truncated), hiding the pack's other episodes so `monitor_episodes`
    // re-acquires them as duplicate singletons and consolidation treats the pack as a singleton. That
    // is exactly the season-pack churn the `provides` mechanism exists to prevent. The per-episode
    // caller falls through to the next-best candidate on this NoChange (in-tick fall-through).
    if eps.iter().any(|(s, e, _)| *s != season || *e != episode) {
        // Two or more distinct episodes → rejected for ANY target episode, so remember it, for the
        // tick and for a week. (A single-episode torrent for a DIFFERENT episode is remembered for
        // the target alone: it is that episode's valid singleton.)
        let distinct: std::collections::HashSet<(u32, u32)> =
            eps.iter().map(|(s, e, _)| (*s, *e)).collect();
        let of_no_use_as = if distinct.len() > 1 {
            not_singles.insert(hash.to_ascii_lowercase());
            NoUse::Single
        } else {
            NoUse::Episode((season, episode))
        };
        note_of_no_use(app, MediaKind::Series, tmdb_id, &hash, of_no_use_as);
        discard_staged(app, &hash, &torrent_id).await;
        return Err(UpgradeSkip::NoChange(
            "multi-episode/season pack; not a per-episode candidate".into(),
        ));
    }
    let Some((_, _, path)) = eps.iter().find(|(s, e, _)| *s == season && *e == episode) else {
        // Reached only with no mapped episode at all (every mapped one would be the target, by the
        // check above): such a torrent lacks every target episode, so remember it too.
        not_singles.insert(hash.to_ascii_lowercase());
        note_of_no_use(app, MediaKind::Series, tmdb_id, &hash, NoUse::Single);
        discard_staged(app, &hash, &torrent_id).await;
        return Err(UpgradeSkip::NoChange(
            "candidate lacks the target episode".into(),
        ));
    };
    let file_path = path.clone();
    let probe_req = crate::store::AcquireRequest {
        season: Some(season),
        episode: Some(episode),
        ..base_req.clone()
    };
    // The title check runs on the whole path (a file with no episode code may take its season from
    // a directory) and the torrent name. A wrong title or a probe reject is blacklisted and the next
    // candidate tried; no verdict is not held against the release, and the caller moves on to the
    // next episode, which is retried on a later visit.
    check_staged(
        app,
        StagedCandidate {
            hash: &hash,
            torrent_id: &torrent_id,
            fresh: &fresh,
            corrections: &corrections,
            numbering,
            searched,
        },
        &file_path,
        MediaKind::Series,
        tmdb_id,
        (Some(season), Some(episode)),
        &probe_req,
    )
    .await
    .map_err(StagedReject::into_skip)?;
    let title = (MediaType::Show, tmdb_id);
    worth_the_swap(
        app,
        &title,
        cand,
        &torrent_id,
        &file_path,
        base_req,
        still_improves,
    )
    .await?;
    let quality = QualitySummary::of(cand);
    // A show with a translation records the episode searched, which the scan reads the names
    // against: another episode's number could read them in another numbering.
    let request = match numbering {
        Some(_) => probe_req.clone(),
        None => base_req.clone(),
    };
    record_staged(
        app,
        &hash,
        &torrent_id,
        TitleCopy {
            request,
            origin: Origin::Fetched,
            added_at: now_secs(),
            status: OwnedStatus::Verified,
            provides: vec![(season, episode)],
            quality: Some(quality.clone()),
        },
    )
    .await
    .map_err(UpgradeSkip::Deferred)?;
    let files = staged_show_files(&fresh, tmdb_id, &quality, &corrections, numbering, searched);
    let slot = crate::store::episode_slot(tmdb_id, season, episode);
    Ok(StagedUpgrade {
        hash,
        torrent_id,
        slot_files: vec![(slot, file_path)],
        info: fresh,
        files,
    })
}

/// Which owned copy a per-episode swap supersedes ([`upgrade_episode_slot`]), and so what it prunes.
/// Either way the torrent then goes only when rule 40 lets it ([`prunable_after_swap`]).
enum EpisodeSupersede<'a> {
    /// Phase (a): the episode's owned singleton — replaced outright once the slot is repointed.
    Singleton(&'a str),
    /// Phase (a2): the multi-episode pack currently serving the slot — replaced only when this
    /// repoint leaves it serving nothing and every other episode it provides is held by another
    /// PRESENT copy ([`pack_prunable_after_repoint`], [`PackPrune::resolve`]): the slots and the
    /// show's copies are read from the store as the prune is judged, under the lock
    /// ([`PackSwap::coverage`]), and checked against the swap's own provider listing.
    Pack {
        hash: &'a str,
        provides: &'a [(u32, u32)],
    },
}

impl EpisodeSupersede<'_> {
    /// What to prune once `repointed`'s slot moves to the staged release. `adopted` = the copies
    /// adopted earlier this tick ([`EpisodeTick::adopted`]): present even while the listing lags
    /// their add.
    fn prune_plan(
        &self,
        app: &UpgradePass<'_>,
        tmdb_id: u64,
        repointed: (u32, u32),
        adopted: &[(String, String)],
    ) -> PrunePlan {
        match self {
            EpisodeSupersede::Singleton(h) => PrunePlan::Replaced(ReplacedPrune {
                title: (MediaType::Show, tmdb_id),
                found_for: FoundFor::Episode(repointed),
                replaced: vec![h.to_string()],
                config: app.config.clone(),
            }),
            EpisodeSupersede::Pack { hash, provides } => PrunePlan::Pack {
                pack: PackSwap {
                    tmdb_id,
                    hash: hash.to_string(),
                    provides: provides.to_vec(),
                    repointed,
                    adopted: adopted.iter().map(|(h, _)| h.clone()).collect(),
                },
                config: app.config.clone(),
            },
        }
    }
}

/// Per-show-tick state shared by the per-episode phases (a) and (a2) ([`upgrade_episode_slot`]);
/// a pack replaced whole ([`replace_pack`]) adds its adoption too.
#[derive(Default)]
struct EpisodeTick {
    /// `(hash, torrent id)` of each copy adopted (staged + swapped in) earlier this tick, the id
    /// being the one its add returned. Each was confirmed downloaded by its own `get_torrent_info`
    /// at staging, so it counts as PRESENT for a pack-prune decision even while the provider
    /// listing lags the add (TorBox), and — being owned now — it is never re-staged by a later
    /// episode's scrape (on TorBox a re-add returns the SAME torrent id, so a rejection cleanup
    /// would delete the adopted torrent). Consolidation gets them too
    /// ([`ShowEpisodePass::adopted`]): it may fold such a copy into a pack while the listing still
    /// lacks it, and then prunes it by that id.
    adopted: Vec<(String, String)>,
    /// Lowercased infohashes that staged this tick as a torrent that is no single for ANY episode:
    /// its files carry more than one distinct episode, or none that maps to one
    /// ([`crate::acquire::episode_files_as_corrected`]: a multi-file pack of absolutely numbered
    /// `Show - 05.mkv` files with no explicit season). A single-file absolute-numbered release is a
    /// single and is adopted. The per-episode path adopts only a TRUE singleton, so such a torrent
    /// is rejected for EVERY target episode: skip it for the rest of the tick instead of re-staging
    /// it (add + cached poll + delete) for each later episode — Torrentio commonly lists the same
    /// season pack under every episode query. (A pack whose torrent name says so never gets this
    /// far: [`is_pack_stream`].)
    not_singles: std::collections::HashSet<String>,
    /// Lowercased infohashes that would not last for the episode tried last ([`Foreseen::lasts`]).
    held_back: std::collections::HashSet<String>,
}

/// One episode slot to upgrade ([`upgrade_episode_slot`]): the stage request (season/episode set),
/// the file candidates were ranked against by their names, which is asked again once a candidate's
/// file was read, and what a swap supersedes.
struct EpisodeTarget<'a> {
    req: &'a crate::store::AcquireRequest,
    season: u32,
    episode: u32,
    bar: &'a ServedFile,
    supersede: EpisodeSupersede<'a>,
    /// What a later candidate is asked by before it is staged ([`what_lasts`]).
    lasting: Option<Lasting<'a>>,
}

/// The library before a swap of one episode, and the torrents that swap prunes.
struct Lasting<'a> {
    foreseen: Foreseen<'a>,
    replaced: Vec<String>,
}

/// Ruling 29 for one `episode` of the show `tmdb_id`: the candidates of `ranked` from the first one
/// that dedup would leave in the library ([`Foreseen::lasts`]) on, and what the later ones are asked
/// by once their turn comes. A singleton goes with the swap, and a pack only when nothing else needs
/// it, as [`EpisodeSupersede::prune_plan`] has it.
async fn what_lasts<'a>(
    app: &'a UpgradePass<'a>,
    tmdb_id: u64,
    episode: (u32, u32),
    supersede: &EpisodeSupersede<'_>,
    ranked: Vec<release::ReleaseInfo>,
    tick: &EpisodeTick,
) -> (Vec<release::ReleaseInfo>, Option<Lasting<'a>>) {
    if ranked.is_empty() {
        return (ranked, None);
    }
    let listing = app.listing.get().map_or(&[][..], Vec::as_slice);
    let replaced = match supersede.prune_plan(app, tmdb_id, episode, &tick.adopted) {
        PrunePlan::Replaced(replaced) => replaced.replaced,
        PrunePlan::Pack { pack, .. } => {
            let goes = pack.coverage(app).await.is_superseded(listing);
            goes.then_some(pack.hash).into_iter().collect()
        }
    };
    let title = (MediaType::Show, tmdb_id);
    let episodes = [episode];
    let episodes = Replacing::Episodes(&episodes);
    let foreseen = foresee(app, &title, episodes, Taking::Every).await;
    let ranked = foreseen.after_those_that_go(ranked, &replaced).await;
    (ranked, Some(Lasting { foreseen, replaced }))
}

/// Outcome of [`upgrade_episode_slot`].
enum EpisodeUpgrade {
    /// The slot was repointed to a newly-staged copy (recorded in [`EpisodeTick::adopted`]).
    Swapped,
    /// Nothing that could be taken for this episode was found (candidates exhausted) — move on to
    /// the next episode.
    Unchanged,
    /// Nothing was adopted, and that says nothing about what there is: a transient glitch on this
    /// episode, or the copy the swap replaces left the account. Move on like [`Self::Unchanged`],
    /// but note no search ([`note_searched`]).
    Unsettled,
    /// A player is reading a copy the swap changes, or a post-stage `apply_upgrade` step deferred
    /// (a listing failure or a mid-stage read rolls the staged copy back; a failed selection write
    /// keeps it owned, possibly with some slots repointed, and leaves the old copy in place; a
    /// staged copy whose record no longer stands leaves every slot and copy as it was, nothing
    /// pruned), or the pass has staged as many releases as it may ([`ADDS_PER_PASS`]): stop ALL
    /// further show work this tick and signal deferral.
    Deferred,
    /// The provider is busy ([`UpgradeSkip::Busy`]): stop all further show work and end the pass.
    Busy,
}

/// Try `ranked` (best-first) for ONE episode slot until one is adopted: re-check idle before each
/// stage, stage a true singleton ([`stage_episode_candidate`]), then
/// idle-gated swap + prune via [`apply_upgrade`]. Shared by the per-singleton phase (a) and the
/// pack-served phase (a2), which differ only in what the swap supersedes ([`EpisodeSupersede`]).
/// Candidates already found to be no single earlier this tick ([`EpisodeTick::not_singles`]) are
/// skipped without staging; an adoption is recorded in `tick.adopted`.
async fn upgrade_episode_slot(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    target: EpisodeTarget<'_>,
    ranked: Vec<release::ReleaseInfo>,
    idle_window: Duration,
    tick: &mut EpisodeTick,
) -> EpisodeUpgrade {
    if ranked.is_empty() {
        return EpisodeUpgrade::Unchanged;
    }
    let EpisodeTarget {
        req,
        season,
        episode,
        bar,
        supersede,
        lasting,
    } = target;
    let copies = copies_serving(app, MediaKind::Series, tmdb_id, Some(&[(season, episode)])).await;
    let prefs = &app.config.acquisition.prefs;
    tick.held_back.clear();
    for (at, cand) in ranked.into_iter().enumerate() {
        let cand_hash = cand.info_hash.to_ascii_lowercase();
        // The `adopted` test is a second guard: an adopted copy is owned, so `rank_changes`, which
        // skips every owned hash, never ranks it. Re-staging it would be costly (on TorBox the
        // rejection cleanup would delete the adopted torrent, whose re-add returns its id).
        if tick.not_singles.contains(&cand_hash)
            || tick
                .adopted
                .iter()
                .any(|(h, _)| h.eq_ignore_ascii_case(&cand_hash))
        {
            debug!(
                "upgrade: tmdb {} s{}e{} skipping {} (found to be no single, or adopted, earlier this tick)",
                tmdb_id, season, episode, short_hash(&cand.info_hash)
            );
            continue;
        }
        // The first is known to last ([`what_lasts`]).
        if let Some(Lasting { foreseen, replaced }) = lasting.as_ref().filter(|_| at > 0) {
            if !foreseen.lasts(&cand, replaced).await {
                tick.held_back.insert(cand_hash);
                continue;
            }
        }
        if being_read(app, &copies, idle_window).await {
            debug!(
                "upgrade: tmdb {} s{}e{} is being read; deferring remaining show upgrade work",
                tmdb_id, season, episode
            );
            // Stop ALL further staging (remaining episodes and packs) this tick and
            // signal deferral so the caller leaves the cursor unstamped (unchanged behaviour).
            return EpisodeUpgrade::Deferred;
        }
        match may_stage(app).await {
            Ok(()) => {}
            Err(UpgradeSkip::Busy(_)) => return EpisodeUpgrade::Busy,
            Err(_) => return EpisodeUpgrade::Deferred,
        }
        match app.may_add(MediaKind::Series, tmdb_id, &cand.info_hash) {
            MayAdd::Yes => {}
            MayAdd::NotThisOne => continue,
            MayAdd::NoMore => {
                debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {ENOUGH_REPLACED}");
                return EpisodeUpgrade::Deferred;
            }
        }
        match stage_episode_candidate(
            app,
            tmdb_id,
            req,
            &cand,
            (season, episode),
            &|file| bar.gives_way_to(file, prefs),
            &mut tick.not_singles,
        )
        .await
        {
            Ok(staged) => {
                let prune = supersede.prune_plan(app, tmdb_id, (season, episode), &tick.adopted);
                let (new_hash, tid) = (staged.hash.clone(), staged.torrent_id.clone());
                match apply_upgrade(app, staged, prune, idle_window).await {
                    Ok(()) => {
                        info!(
                            "upgrade: tmdb {} s{}e{} swapped to {}",
                            tmdb_id,
                            season,
                            episode,
                            short_hash(&new_hash)
                        );
                        tick.adopted.push((new_hash, tid));
                        return EpisodeUpgrade::Swapped; // → the next episode
                    }
                    // The copy the swap replaces left the account during the pass: the staged copy
                    // was rolled back and there is nothing left to upgrade → the next episode.
                    Err(SwapSkip::Gone(reason)) => {
                        debug!(
                            "upgrade: tmdb {} s{}e{} no change: {}",
                            tmdb_id, season, episode, reason
                        );
                        app.cuts_short();
                        return EpisodeUpgrade::Unsettled;
                    }
                    Err(SwapSkip::Undone(reason)) => {
                        info!("upgrade: tmdb {tmdb_id} s{season}e{episode} {reason}; trying the next release");
                        continue;
                    }
                    // A post-stage defer: a listing failure, a mid-stage read or a table that could
                    // not be read rolled the staged copy back, a failed selection write kept it owned
                    // (possibly with some slots repointed; the old copy stays), or the staged
                    // copy's record no longer stood (nothing pruned). Each must propagate so the
                    // caller leaves the round-robin cursor unstamped and this work is reconsidered
                    // next tick — NOT swallowed as a false "swapped".
                    Err(SwapSkip::Deferred(_)) => return EpisodeUpgrade::Deferred,
                }
            }
            // Candidate-specific reject → try the next-best candidate for THIS episode.
            Err(UpgradeSkip::NoChange(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{}e{} no change: {}",
                    tmdb_id, season, episode, reason
                );
                continue;
            }
            // Transient glitch on this episode → give up this episode this tick (move to the
            // next episode), matching the prior per-episode fire-and-forget behaviour.
            Err(UpgradeSkip::Deferred(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{}e{} deferred: {}",
                    tmdb_id, season, episode, reason
                );
                if points::is_ruled_out(&bar.quality, prefs) {
                    let title = (MediaType::Show, tmdb_id);
                    let found_for = FoundFor::Episode((season, episode));
                    note_a_refusal(app, &title, &found_for, &cand.info_hash);
                }
                app.cuts_short();
                return EpisodeUpgrade::Unsettled;
            }
            // The provider queued the add: the next episode's would be queued too.
            Err(UpgradeSkip::Busy(reason)) => {
                debug!(
                    "upgrade: tmdb {} s{}e{} provider busy: {}",
                    tmdb_id, season, episode, reason
                );
                return EpisodeUpgrade::Busy;
            }
        }
    }
    EpisodeUpgrade::Unchanged
}

/// The per-singleton-episode upgrade (a) + pack-served-episode upgrade (a2) body of
/// `try_upgrade_show`, WITHOUT the TMDB-driven consolidation tail (c) — split out so it is
/// unit-testable fully offline, mirroring the `try_consolidate_show` / `consolidate_show_seasons`
/// split below. A per-candidate `NoChange`
/// falls through to the next candidate, and a transient failure on one episode (a scrape, an add,
/// a deferred probe) moves on to the next episode; but a DEFERRAL — a player reading a copy one of
/// its swaps would change ([`being_read`], in the per-episode loops), or a post-stage `apply_upgrade` step failing (a provider-listing
/// fetch, a `put_selection` write, or the staged copy's record no longer standing) — stops all
/// further show work this tick.
///
/// Returns [`ShowEpisodePass::deferred`] on such a deferral. The caller then signals `Deferred`
/// so the round-robin cursor is NOT stamped and the skipped work is reconsidered next tick (rather
/// than waiting a full cursor wrap). A staging add that finds the provider busy
/// ([`UpgradeSkip::Busy`]) stops the show work too and returns [`ShowEpisodePass::busy`]; the
/// caller then ends the pass without consolidating. Either way it also returns what the phases
/// adopted, for consolidation.
pub(super) async fn upgrade_show_episodes_and_packs(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    idle_window: Duration,
) -> ShowEpisodePass {
    // Read first, since a copy is weighed by what its files count as ([`weighed`]).
    let Ok(decided) = decided(app).await else {
        return ShowEpisodePass {
            deferred: true,
            ..Default::default()
        };
    };
    // The show's copies, from the records: only the files placed on its episodes count.
    let ShowCopies { mut owned, records } = show_copies(app, tmdb_id, group_hashes).await;
    // Torrentio is IMDB-keyed: without an id anywhere in the group there is nothing to scrape.
    // Consolidation performs the identical check independently, so it self-skips too. Not a
    // deferral — there is no work to reconsider.
    let Some(found) = group_imdb_id(app, MediaKind::Series, tmdb_id, group_hashes).await else {
        return ShowEpisodePass::default();
    };
    let imdb_id = app.search_id_of(tmdb_id, &found);
    // What phases (a) and (a2) adopted / found to be no single so far this tick.
    let mut tick = EpisodeTick::default();
    // Set when a pack is left for a later pass, and the show's cursor with it.
    let mut waiting = false;
    let refused = |hash: &str, episode: (u32, u32)| {
        decided
            .turned_away
            .refuses(hash, MediaKind::Series, tmdb_id, &[episode])
    };
    // The episodes the scan's repoint gives another copy ([`left_to_the_repoint`]), planned on the
    // first file with the wrong sound or of a ruled-out kind that asks.
    let mut left: Option<std::collections::HashSet<(u32, u32)>> = None;

    // Rule 26 of the unread-files design: a pack whose every copy has the wrong sound is replaced
    // by one pack first. One it did not replace goes on to phase (a2), and one it did is no longer
    // owned.
    let whole = replace_wrong_sound_packs(
        app,
        tmdb_id,
        (&owned, &records),
        group_hashes,
        &imdb_id,
        idle_window,
        &mut tick.adopted,
    )
    .await;
    match whole.ended {
        PackPhase::Done => {}
        PackPhase::Deferred => {
            return ShowEpisodePass {
                deferred: true,
                adopted: tick.adopted,
                ..Default::default()
            }
        }
        PackPhase::Busy => {
            return ShowEpisodePass {
                busy: true,
                adopted: tick.adopted,
                ..Default::default()
            }
        }
    }
    waiting |= !whole.waiting.is_empty();
    if !tick.adopted.is_empty() {
        let current = current_show_hashes(app, tmdb_id).await;
        owned.retain(|(h, _)| current.contains(&h.to_ascii_lowercase()));
    }

    // (a) Per-singleton-episode upgrade.
    // Settled singletons only. A `Pending` record is `observe`'s: still downloading or unchecked,
    // and a Pending pack acquired for one episode lists only that episode until it resolves.
    // Swapping it would delete the download.
    for (hash, rec) in owned
        .iter()
        .filter(|(_, r)| r.provides.len() == 1 && r.status == OwnedStatus::Verified)
    {
        // One search per episode: a waiting switch stops the show work before the next one.
        if move_waits(app) {
            return ShowEpisodePass {
                busy: true,
                adopted: tick.adopted,
                ..Default::default()
            };
        }
        let (season, episode) = rec.provides[0];
        if keeps_a_file_of(decided, &records, tmdb_id, (season, episode)) {
            debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: an admin keeps a file of it; not replacing");
            continue;
        }
        // The singleton at its file's quality for the episode (`episode_quality`). No recorded
        // quality → unknown and due a read, so it waits (rule 19 of the points design).
        let prefs = &app.config.acquisition.prefs;
        let q = episode_quality(
            &decided.judged,
            (hash, rec),
            records.get(&hash.to_ascii_lowercase()),
            tmdb_id,
            (season, episode),
            prefs,
        );
        let q = or_unread(q);
        // The swap repoints the episode slot, so judge candidates against what the slot SERVES too:
        // when it points at another owned copy of this show (e.g. a better pack that also provides
        // the episode, or a copy adopted for it earlier this tick from a duplicate singleton), the
        // baseline is the better of the two (`points::bar`): the singleton at its file for the
        // episode (`episode_copy`), and the other copy at the file the slot names (`slot_copy`),
        // each as dedup and the selection repoint rank it.
        // Otherwise a candidate that beats only this singleton — any known one, when the singleton
        // is unknown — would move the slot off a better copy.
        // A copy turned away for the episode sets no bar (rule 24 of the releases design): the
        // slot it serves counts as missing. When the singleton is turned away and no other copy
        // serves the slot, the episode monitor fetches the episode as a missing one, as a film
        // whose every copy is turned away is fetched by the reconcile job.
        // Nor does a copy with the wrong sound set one (rule 20 of the unread-files design). When
        // the singleton has it and no other copy serves the slot, the bar is unknown quality, so the
        // best release ready takes its place: such a file is wanted gone, and no job fetches the
        // episode as a missing one while it is held.
        // The singleton's file is the one its slot names when it names one of the torrent's.
        let slot = crate::store::episode_slot(tmdb_id, season, episode);
        // The copy that took the slot of a pick in this pass is upgraded on a later one.
        if app.was_given(&slot) {
            continue;
        }
        let selected = app.store.get_selection(slot.clone()).await;
        let singleton = records.get(&hash.to_ascii_lowercase()).and_then(|record| {
            serving_file(
                decided,
                hash,
                record,
                tmdb_id,
                (season, episode),
                selected.as_ref(),
                prefs,
            )
        });
        let standing = singleton.as_ref().map_or(Standing::Unjudged, |(_, s)| *s);
        let wrong_sound = standing == Standing::WrongSound;
        let served_other: Option<(String, String)> = selected
            .filter(|sel| !sel.hash.eq_ignore_ascii_case(hash))
            .and_then(|sel| {
                group_hashes
                    .iter()
                    .chain(tick.adopted.iter().map(|(h, _)| h))
                    .find(|h| h.eq_ignore_ascii_case(&sel.hash))
                    .map(|h| (h.clone(), sel.file_path))
            })
            .filter(|(other, path)| {
                !refused(other, (season, episode))
                    && decided.judged.standing(other, path, &slot) != Standing::WrongSound
            });
        let singleton_refused = refused(hash, (season, episode));
        if singleton_refused && served_other.is_none() {
            debug!(
                "upgrade: tmdb {} s{}e{} is served only by a copy turned away for it; the episode monitor fetches it",
                tmdb_id, season, episode
            );
            continue;
        }
        let singleton_path = singleton.as_ref().map(|(path, _)| path.clone());
        // The singleton's file, when the search is for a replacement of its wrong sound.
        let searched_for = singleton
            .filter(|_| wrong_sound && served_other.is_none())
            .map(|(path, _)| path);
        if let Some(path) = &searched_for {
            if left.is_none() {
                left = Some(left_to_the_repoint(app, decided, tmdb_id).await);
            }
            if left
                .as_ref()
                .is_some_and(|left| left.contains(&(season, episode)))
            {
                debug!("upgrade: tmdb {tmdb_id} s{season}e{episode} has the wrong sound; the selection repoint gives it another copy");
                continue;
            }
            if !due_a_search(app, decided, hash, path, false) {
                debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: a replacement for its wrong sound was searched for less than a week ago");
                continue;
            }
        }
        // Each copy that could set the bar with what its file counts as, its torrent and its path.
        type OfTheCopy = (Standing, Option<(String, String)>);
        let of_the_singleton = (standing, singleton_path.map(|path| (hash.clone(), path)));
        let mut baseline: Vec<(Option<QualitySummary>, OfTheCopy)> = Vec::with_capacity(2);
        if !singleton_refused && !wrong_sound {
            if let Some(copy) = episode_copy(app, hash, tmdb_id, (season, episode)).await {
                baseline.push((copy.quality, of_the_singleton.clone()));
            }
        }
        if let Some((other, path)) = &served_other {
            if let Some(copy) = slot_copy(app, other, tmdb_id, path).await {
                let standing = decided.judged.standing(other, path, &slot);
                let file = Some((other.clone(), path.clone()));
                baseline.push((copy.quality, (standing, file)));
            }
        }
        // The bar, with what the file of the copy that sets it counts as.
        let best = points::bar(prefs, baseline.iter().cloned());
        let (q, (bar_standing, bar_file)) = if searched_for.is_some() {
            (QualitySummary::unknown(), (Standing::Unjudged, None))
        } else if singleton_refused || wrong_sound {
            // The singleton sets no bar, so the copy the slot names must. When it cannot be read as
            // a copy of the show, nothing sets one, and the episode is left to the episode monitor
            // as one no other copy serves.
            let Some(bar) = best else {
                debug!(
                    "upgrade: tmdb {} s{}e{} has no bar: its singleton is turned away for it or has the wrong sound, and the copy its slot names cannot be read",
                    tmdb_id, season, episode
                );
                continue;
            };
            bar
        } else if served_other.is_some() {
            best.unwrap_or((q, of_the_singleton))
        } else {
            (q, of_the_singleton)
        };
        let bar = ServedFile {
            quality: q,
            standing: bar_standing,
        };
        let q = &bar.quality;
        // The file that sets the bar, when it was read and is unchecked, or is of a ruled-out kind:
        // a search that found nothing for it waits a week too (ruling AK of the unread-files plan,
        // ruling 3 of the points plan).
        let ruled_out = points::is_ruled_out(q, prefs);
        if ruled_out {
            if left.is_none() {
                left = Some(left_to_the_repoint(app, decided, tmdb_id).await);
            }
            if (left.as_ref()).is_some_and(|left| left.contains(&(season, episode))) {
                debug!("upgrade: tmdb {tmdb_id} s{season}e{episode} is of a ruled-out kind; the selection repoint gives it another copy");
                continue;
            }
        }
        let waits_for = bar_file.filter(|_| ruled_out || stays_unchecked(bar.standing, q));
        if let Some((copy, path)) = &waits_for {
            if !due_a_search(app, decided, copy, path, ruled_out) {
                debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: a replacement for its ruled-out kind or unchecked tracks was searched for less than a week ago");
                if ruled_out {
                    app.note_nothing_replaces(copy, path);
                }
                continue;
            }
        }
        if q.kinds_due {
            debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {NOT_READ_YET}");
            continue;
        }
        if !app.swaps_left() {
            debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {ENOUGH_REPLACED}");
            return ShowEpisodePass {
                deferred: true,
                adopted: tick.adopted,
                ..Default::default()
            };
        }
        let req = crate::store::AcquireRequest {
            imdb_id: imdb_id.clone(),
            season: Some(season),
            episode: Some(episode),
            ..rec.request.clone()
        };
        // COST NOTE: this issues ONE scraper call per owned singleton episode per tick (not bounded by
        // UPGRADE_BUDGET_PER_TICK, which counts titles). A heavily-scattered season held as N
        // never-consolidated singletons produces an N-scrape burst for one title; the shared rate
        // limiter absorbs it (it's paced, not an error), but it dominates that title's tick until
        // consolidation folds the singletons into a pack.
        let mut raws = match app
            .scraper
            .find(&imdb_id, MediaKind::Series, Some(season), Some(episode))
            .await
        {
            Ok(r) => r,
            // Transient; other episodes/packs/consolidation still run this tick.
            Err(_) => {
                app.cuts_short();
                continue;
            }
        };
        app.was_answered();
        if app.numbers_moved(tmdb_id, &imdb_id) {
            debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {NUMBERS_MOVED}; deferring");
            return ShowEpisodePass {
                deferred: true,
                adopted: tick.adopted,
                ..Default::default()
            };
        }
        // A stream named as a season pack can never be adopted here (`is_pack_stream`).
        raws.retain(|c| !is_pack_stream(c));
        (tick.not_singles).extend(found_to_be_packs(app, (tmdb_id, season), &raws));
        let Ok(ranked) = rank_changes(
            app,
            MediaKind::Series,
            tmdb_id,
            &raws,
            &bar,
            group_hashes,
            &req,
        )
        .await
        else {
            return ShowEpisodePass {
                deferred: true,
                adopted: tick.adopted,
                ..Default::default()
            };
        };
        // Ruling 29: no candidate is staged that dedup would remove again, for the singleton where
        // rule 40 keeps it, or for another copy of the episode. Where a copy of a ruled-out kind
        // holds the slot, as a pick does beside a better copy, the bar says nothing of the others.
        // A better copy than the pick that is there already takes the slot first (rule 12 of the
        // points design), and the visit goes on to the next single.
        if !ranked.is_empty() {
            let title = (MediaType::Show, tmdb_id);
            let slots = std::slice::from_ref(&slot);
            match give_to_a_better_copy(app, &title, slots, &ranked, idle_window).await {
                PickedSlot::Stays => {}
                PickedSlot::Given => continue,
                PickedSlot::BeingRead => {
                    return ShowEpisodePass {
                        deferred: true,
                        adopted: tick.adopted,
                        ..Default::default()
                    }
                }
            }
        }
        let supersede = EpisodeSupersede::Singleton(hash);
        let (ranked, lasting) =
            what_lasts(app, tmdb_id, (season, episode), &supersede, ranked, &tick).await;
        let target = EpisodeTarget {
            req: &req,
            season,
            episode,
            bar: &bar,
            supersede,
            lasting,
        };
        match upgrade_episode_slot(app, tmdb_id, target, ranked, idle_window, &mut tick).await {
            EpisodeUpgrade::Deferred => {
                return ShowEpisodePass {
                    deferred: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            }
            EpisodeUpgrade::Busy => {
                return ShowEpisodePass {
                    busy: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            }
            EpisodeUpgrade::Unchanged => {
                if let Some(path) = &searched_for {
                    note_searched(app, hash, path).await;
                }
                if let Some((copy, path)) = &waits_for {
                    note_searched(app, copy, path).await;
                    if ruled_out && !app.left_unjudged(&raws) {
                        app.note_nothing_replaces(copy, path);
                    }
                }
            }
            EpisodeUpgrade::Swapped | EpisodeUpgrade::Unsettled => {}
        }
    }

    // (a2) Episodes served from a multi-episode pack (e.g. an SD/foreign-dub pack grabbed on an air
    // date while the season's other episodes are better singletons). Each episode whose selection
    // slot points at the pack is re-scored against the quality of the pack's file for that episode
    // (`episode_quality`, as dedup ranks it) and, on a cached TRUE singleton worth the whole step
    // more ([`points::improvement`]; consolidation takes a pack back only for a loss of less than the
    // step, so it doesn't fold the split pack back while it reads the singles as this phase judged
    // them, bar the returns `pack_split_candidates` names), swapped exactly like phase (a). The pack
    // itself is pruned only on the repoint that leaves it serving no slot AND with every episode it
    // provides held by another owned record that is PRESENT on the provider (`PackPrune::resolve`,
    // decided inside `apply_upgrade` against the swap's own listing), and only when rule 40 lets it
    // go (`prunable_after_swap`); otherwise it is kept.
    // Sample-first cost bound: the other served episodes are taken worst file first, so when the
    // sample, the first of them, yields no improving candidate (or its scrape fails), the rest of
    // that pack, whose files all rank at least as high, is skipped this visit — one scrape per
    // unimprovable pack, not one per episode it serves — bar the episodes whose file one of the
    // sample's own results would improve, which are searched: an unchecked file gives way for less than a
    // checked one that ranks lower. A stream whose torrent name says it is a
    // pack (a season token and no episode, a range, several codes: `is_pack_stream`) is dropped
    // before ranking, as in phase (a): this phase takes true singles only. One whose name doesn't
    // say so but which stages as no single is staged at most once per tick
    // (`EpisodeTick::not_singles`) and counts as no improving candidate from then on, so a pack
    // whose sample improves only on such packs is skipped the same way: one scrape and at most one
    // staging, never adopted.
    // The pack's files with the wrong sound go before all that, whatever their resolution: each is
    // searched for by itself, whatever the sample finds, against a bar of unknown quality (rules
    // 21 and 27 of the unread-files design). Its files of a ruled-out kind are among the served
    // ones, where they rank lowest, and each is searched for too, whatever the sample finds (rule 22
    // of the points design). Before the sample is replaced by a single, what its search found is
    // asked for a pack that improves on every file (rule 24).
    let mut pack_search: Option<PackSearch<'_>> = None;
    'packs: for (pack_hash, rec) in owned
        .iter()
        .filter(|(_, r)| r.provides.len() > 1 && r.status == OwnedStatus::Verified)
    {
        let pack_record = records.get(&pack_hash.to_ascii_lowercase());
        // The episodes the pack serves, and its files with the wrong sound, each with the episodes
        // it serves. A swap below reads the slots again when it judges the pack's prune
        // (`PackSwap::coverage`).
        let present: Vec<String> = group_hashes
            .iter()
            .chain(tick.adopted.iter().map(|(h, _)| h))
            .cloned()
            .collect();
        let PackEpisodes {
            served: served_by,
            wrong_files,
        } = pack_episodes(
            app,
            decided,
            tmdb_id,
            (pack_hash, rec),
            &owned,
            &records,
            &present,
        )
        .await;
        // Planning decision 3: none of the files of a pack still being read is replaced for its
        // sound, so that rule 26 replaces the pack whole once it is read throughout.
        let being_read = decided.judged.still_being_read(pack_hash, now_secs());
        let picture_being_read = decided
            .judged
            .still_being_read_for_its_kinds(pack_hash, now_secs());
        if being_read && !wrong_files.is_empty() {
            debug!(
                "upgrade: tmdb {tmdb_id} pack {}: its files are still being read; none is replaced for its sound yet",
                short_hash(pack_hash)
            );
        }
        for (path, episodes) in wrong_files.iter().filter(|_| !being_read) {
            if !due_a_search(app, decided, pack_hash, path, false) {
                debug!(
                    "upgrade: tmdb {tmdb_id} pack {}: a replacement for the wrong sound of {episodes:?} was searched for less than a week ago",
                    short_hash(pack_hash)
                );
                continue;
            }
            // The file has had its search once one was made for each of its episodes and one of them
            // found nothing.
            let (mut searched, mut found_nothing) = (true, false);
            for &(season, episode) in episodes {
                if !app.swaps_left() {
                    debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {ENOUGH_REPLACED}");
                    return ShowEpisodePass {
                        deferred: true,
                        adopted: tick.adopted,
                        ..Default::default()
                    };
                }
                let bar = ServedFile::with_no_bar();
                let search = SingleSearch {
                    imdb_id: &imdb_id,
                    request: &rec.request,
                    group_hashes,
                    not_singles: &tick.not_singles,
                };
                let found = match search.run(app, tmdb_id, (season, episode), &bar).await {
                    Ok(found) => found,
                    Err(stop) => {
                        return ShowEpisodePass {
                            adopted: tick.adopted,
                            ..stop
                        }
                    }
                };
                searched &= found.answered;
                // Ruling 29, as in phase (a): another torrent can hold the episode in the right
                // sound at more points, and no slot names it yet.
                let supersede = EpisodeSupersede::Pack {
                    hash: pack_hash,
                    provides: &rec.provides,
                };
                let found_for = (season, episode);
                let (ranked, lasting) =
                    what_lasts(app, tmdb_id, found_for, &supersede, found.ranked, &tick).await;
                let target = EpisodeTarget {
                    req: &found.req,
                    season,
                    episode,
                    bar: &bar,
                    supersede,
                    lasting,
                };
                match upgrade_episode_slot(app, tmdb_id, target, ranked, idle_window, &mut tick)
                    .await
                {
                    EpisodeUpgrade::Deferred => {
                        return ShowEpisodePass {
                            deferred: true,
                            adopted: tick.adopted,
                            ..Default::default()
                        };
                    }
                    EpisodeUpgrade::Busy => {
                        return ShowEpisodePass {
                            busy: true,
                            adopted: tick.adopted,
                            ..Default::default()
                        };
                    }
                    EpisodeUpgrade::Swapped => {}
                    EpisodeUpgrade::Unchanged => found_nothing = true,
                    EpisodeUpgrade::Unsettled => searched = false,
                }
            }
            // A pack that waits is searched for again by the next pass, not in a week.
            if searched && found_nothing && !whole.waiting.contains(pack_hash) {
                note_searched(app, pack_hash, path).await;
            }
        }
        // Each episode the pack serves, at the quality the pack's file for it is served at
        // (`episode_quality`, as dedup judges it): a pack's files need not share one quality, and
        // the pack's own is its largest file's as recorded. One not read for its picture yet is not
        // searched (rule 19 of the points design), and would stand for nothing as the sample. The
        // rest go worst file first: by that quality's `points::rank`, whatever their resolutions,
        // then episode order. A release worth the step over a file is worth it over every file that
        // ranks lower, so the sample stands for the episodes after it.
        // A pack turned away for an episode sets no bar for it (rule 24 of the releases design),
        // and the episode's slot names the pack, so no other copy sets one here: the episode is
        // skipped. Phase (a) has judged a singleton of it against the singleton's own bar, and
        // with none the episode monitor fetches the episode as a missing one, as for an episode
        // only a turned-away singleton serves.
        let mut served: Vec<((u32, u32), ServedFile)> = Vec::new();
        // Those it serves with a file whose week is not over. None is searched for, and a pack in
        // place of this one has to improve on them too.
        let mut in_their_week: Vec<((u32, u32), ServedFile)> = Vec::new();
        // The pack's file of each such episode that waits a week once a search for it found
        // nothing: one that was read and is unchecked, or is of a ruled-out kind. By episode.
        let mut waits_for: std::collections::BTreeMap<(u32, u32), String> = Default::default();
        // The episodes whose file is of a ruled-out kind.
        let mut ruled_out: std::collections::HashSet<(u32, u32)> = Default::default();
        for (season, episode) in served_by {
            // As in phase (a): the pack took this slot from a pick in this pass.
            if app.was_given(&crate::store::episode_slot(tmdb_id, season, episode)) {
                continue;
            }
            if refused(pack_hash, (season, episode)) {
                debug!(
                    "upgrade: tmdb {} pack {} s{}e{} is turned away for the episode it serves; the episode monitor fetches it",
                    tmdb_id, short_hash(pack_hash), season, episode
                );
                continue;
            }
            let prefs = &app.config.acquisition.prefs;
            let q = or_unread(episode_quality(
                &decided.judged,
                (pack_hash, rec),
                pack_record,
                tmdb_id,
                (season, episode),
                prefs,
            ));
            if q.kinds_due {
                debug!(
                    "upgrade: tmdb {tmdb_id} pack {} s{season}e{episode}: {NOT_READ_YET}",
                    short_hash(pack_hash)
                );
                continue;
            }
            // Such a file waits up to a day for the rest of its pack to be read, as one with the
            // wrong sound does, so that a pack replaces the pack when every file is of a ruled-out
            // kind. A file due for its picture alone counts here as still to be read (ruling 54).
            let goes = points::is_ruled_out(&q, &app.config.acquisition.prefs);
            if goes && picture_being_read {
                continue;
            }
            if goes {
                if left.is_none() {
                    left = Some(left_to_the_repoint(app, decided, tmdb_id).await);
                }
                if (left.as_ref()).is_some_and(|left| left.contains(&(season, episode))) {
                    debug!("upgrade: tmdb {tmdb_id} s{season}e{episode} is of a ruled-out kind; the selection repoint gives it another copy");
                    continue;
                }
            }
            // A file read and found unchecked, or of a ruled-out kind, whose search found nothing
            // waits a week (ruling AK of the unread-files plan, ruling 3 of the points plan).
            let (path, standing) = pack_record
                .and_then(|record| {
                    let ep = Some((season, episode));
                    standing_in(decided, pack_hash, record, tmdb_id, ep, prefs)
                })
                .unwrap_or((String::new(), Standing::Unjudged));
            // One nothing can read, such as an AVI, waits so too (ruling 52).
            let waits_a_week = goes || (q.unverified && stays_unchecked(standing, &q));
            let file = ServedFile {
                quality: q,
                standing,
            };
            if waits_a_week {
                if !due_a_search(app, decided, pack_hash, &path, goes) {
                    debug!(
                        "upgrade: tmdb {tmdb_id} pack {} s{season}e{episode}: a replacement for its ruled-out kind or unchecked tracks was searched for less than a week ago",
                        short_hash(pack_hash)
                    );
                    if goes {
                        app.note_nothing_replaces(pack_hash, &path);
                    }
                    in_their_week.push(((season, episode), file));
                    continue;
                }
                waits_for.insert((season, episode), path);
                if goes {
                    ruled_out.insert((season, episode));
                }
            }
            served.push(((season, episode), file));
        }
        let prefs = &app.config.acquisition.prefs;
        served.sort_by_key(|(episode, f)| (points::rank(Some(&f.quality), prefs), *episode));
        // Set when the sample's results improve nothing of the sample: the other episodes whose
        // file one of those same results would improve and those whose file is of a ruled-out kind,
        // the only ones still searched this visit.
        let mut worth_searching: Option<std::collections::HashSet<(u32, u32)>> = None;
        let mut searches = PackSearches {
            tmdb_id,
            pack_hash,
            waits_for,
            ruled_out,
            searched: Default::default(),
            found_nothing: Default::default(),
            a_pack_waits: whole.waiting.contains(pack_hash),
        };
        for (i, ((season, episode), file)) in served.iter().cloned().enumerate() {
            if worth_searching
                .as_ref()
                .is_some_and(|worth| !worth.contains(&(season, episode)))
            {
                continue;
            }
            if app.was_given(&crate::store::episode_slot(tmdb_id, season, episode)) {
                continue;
            }
            if !app.swaps_left() {
                debug!("upgrade: tmdb {tmdb_id} s{season}e{episode}: {ENOUGH_REPLACED}");
                return ShowEpisodePass {
                    deferred: true,
                    adopted: tick.adopted,
                    ..Default::default()
                };
            }
            let search = SingleSearch {
                imdb_id: &imdb_id,
                request: &rec.request,
                group_hashes,
                not_singles: &tick.not_singles,
            };
            // A search that failed is treated as "nothing better" for this episode.
            let SinglesFound {
                req,
                raws,
                packs,
                mut ranked,
                answered,
            } = match search.run(app, tmdb_id, (season, episode), &file).await {
                Ok(found) => found,
                Err(stop) => {
                    return ShowEpisodePass {
                        adopted: tick.adopted,
                        ..stop
                    }
                }
            };
            // Rule 24: a pack that improves on every file replaces the pack whole. Asked only of a
            // pack each episode of which is among those served here, with a file that was read, or
            // has a slot that names another copy in the account, which it keeps (ruling 53 of the
            // points plan). A file counts in its week too, since the weeks of a pack's files can
            // start on different days. The pack is looked for among what this search found.
            let bars: Vec<_> = served.iter().chain(&in_their_week).cloned().collect();
            let ask_for_a_pack = i == 0
                && !packs.is_empty()
                && serves_the_rest_elsewhere(app, tmdb_id, (pack_hash, rec), &bars, &present).await;
            if ask_for_a_pack {
                let may_go = may_replace_whole(app, decided, tmdb_id, pack_hash, rec).await;
                if let Some(season) = may_go {
                    if pack_search.is_none() {
                        pack_search =
                            PackSearch::read(app, tmdb_id, &imdb_id, group_hashes, idle_window)
                                .await;
                    }
                    let Some(pack_search) = &pack_search else {
                        return ShowEpisodePass {
                            deferred: true,
                            adopted: tick.adopted,
                            ..Default::default()
                        };
                    };
                    let target = PackTarget {
                        hash: pack_hash,
                        rec,
                        season,
                        bars,
                        found: Some((episode, packs)),
                    };
                    match replace_pack(app, pack_search, target, &mut tick.adopted).await {
                        PackReplaced::Replaced => continue 'packs,
                        PackReplaced::Searched => {}
                        // The visit goes on to single episodes, as rule 26's does.
                        PackReplaced::Waits => {
                            waiting = true;
                            searches.a_pack_waits = true;
                        }
                        PackReplaced::Deferred => {
                            return ShowEpisodePass {
                                deferred: true,
                                adopted: tick.adopted,
                                ..Default::default()
                            }
                        }
                        PackReplaced::Busy => {
                            return ShowEpisodePass {
                                busy: true,
                                adopted: tick.adopted,
                                ..Default::default()
                            }
                        }
                    }
                }
            }
            // What was staged for the pack and found to hold several episodes is no single here.
            (tick.not_singles).extend(found_to_be_packs(app, (tmdb_id, season), &raws));
            ranked
                .retain(|cand| !(tick.not_singles).contains(&cand.info_hash.to_ascii_lowercase()));
            // Rule 12 of the points design, as in phase (a): a better copy that is there already
            // takes the slot.
            let slot = crate::store::episode_slot(tmdb_id, season, episode);
            if !ranked.is_empty() && !app.was_given(&slot) {
                let title = (MediaType::Show, tmdb_id);
                let slots = std::slice::from_ref(&slot);
                match give_to_a_better_copy(app, &title, slots, &ranked, idle_window).await {
                    PickedSlot::Stays | PickedSlot::Given => {}
                    PickedSlot::BeingRead => {
                        return ShowEpisodePass {
                            deferred: true,
                            adopted: tick.adopted,
                            ..Default::default()
                        }
                    }
                }
            }
            if app.was_given(&slot) {
                ranked.clear();
            }
            // Ruling 29, as in phase (a).
            let supersede = EpisodeSupersede::Pack {
                hash: pack_hash,
                provides: &rec.provides,
            };
            let (ranked, lasting) =
                what_lasts(app, tmdb_id, (season, episode), &supersede, ranked, &tick).await;
            if ranked.is_empty() {
                // A search that failed says nothing of what there is.
                if !answered && i == 0 {
                    break;
                }
                if answered {
                    let nothing = !app.left_unjudged(&raws);
                    searches.had(app, (season, episode), nothing).await;
                }
                // Nor does the sample stand for the rest while the show has a place it has not used:
                // each time the sample's own release was out for the week, that of a later episode
                // would lose its turn (ruling 150 of the points plan).
                if i == 0 && !app.has_a_place(tmdb_id) {
                    // The sample does not stand for a file that ranks higher but gives way for
                    // less: an unchecked one, or one of unknown quality, does so at equal points.
                    // Nor does a sample without its subtitles, which no lower source replaces.
                    // So the sample's own results are judged against every other file the pack
                    // serves before the pack is given up, with no further scrape.
                    let search = SingleSearch {
                        imdb_id: &imdb_id,
                        request: &rec.request,
                        group_hashes,
                        not_singles: &tick.not_singles,
                    };
                    let ruled_out = &searches.ruled_out;
                    let promised = search.promised(app, tmdb_id, &raws, &served[1..], ruled_out);
                    let Ok(worth) = promised.await else {
                        return ShowEpisodePass {
                            deferred: true,
                            adopted: tick.adopted,
                            ..Default::default()
                        };
                    };
                    searches
                        .the_rest_had_theirs(app, (season, episode), &worth)
                        .await;
                    if worth.is_empty() {
                        debug!(
                            "upgrade: tmdb {} pack {} s{}e{} (sample) has no improving candidate, nor one for another file of the pack; skipping the rest of the pack this visit",
                            tmdb_id, short_hash(pack_hash), season, episode
                        );
                        break;
                    }
                    let mut promised: Vec<(u32, u32)> = worth.iter().copied().collect();
                    promised.sort_unstable();
                    debug!(
                        "upgrade: tmdb {} pack {} s{}e{} (sample) has no improving candidate; searching only the episodes its results would improve: {:?}",
                        tmdb_id, short_hash(pack_hash), season, episode, promised
                    );
                    worth_searching = Some(worth);
                }
                continue;
            }
            // The sample's candidates, to tell after staging whether they all turned out to be no
            // single (a season pack Torrentio lists under every episode query).
            let sample: Vec<String> = if i == 0 {
                ranked
                    .iter()
                    .map(|cand| cand.info_hash.to_ascii_lowercase())
                    .collect()
            } else {
                Vec::new()
            };
            let target = EpisodeTarget {
                req: &req,
                season,
                episode,
                bar: &file,
                supersede,
                lasting,
            };
            let upgraded =
                upgrade_episode_slot(app, tmdb_id, target, ranked, idle_window, &mut tick).await;
            let found_nothing = matches!(upgraded, EpisodeUpgrade::Unchanged);
            if found_nothing || matches!(upgraded, EpisodeUpgrade::Swapped) {
                let nothing = found_nothing && !app.left_unjudged(&raws);
                (searches.had(app, (season, episode), nothing)).await;
            }
            match upgraded {
                EpisodeUpgrade::Deferred => {
                    return ShowEpisodePass {
                        deferred: true,
                        adopted: tick.adopted,
                        ..Default::default()
                    };
                }
                EpisodeUpgrade::Busy => {
                    return ShowEpisodePass {
                        busy: true,
                        adopted: tick.adopted,
                        ..Default::default()
                    };
                }
                // The pack prune read the slots afresh; the next episode's will too.
                EpisodeUpgrade::Swapped => {}
                // Every improving candidate the sample had was no single: the same packs top the
                // other episodes' queries, so skip the rest of the pack as for an unimprovable one,
                // unless the show has a place it has not used.
                EpisodeUpgrade::Unchanged | EpisodeUpgrade::Unsettled
                    if !sample.is_empty()
                        && (sample.iter()).all(|h| {
                            tick.not_singles.contains(h) || tick.held_back.contains(h)
                        })
                        && !app.has_a_place(tmdb_id) =>
                {
                    debug!(
                        "upgrade: tmdb {} pack {} s{}e{} (sample) improves only on packs; searching the rest of the pack only for its files of a ruled-out kind and those another of the results would improve",
                        tmdb_id, short_hash(pack_hash), season, episode
                    );
                    // The results that are no packs were judged for the sample alone.
                    let search = SingleSearch {
                        imdb_id: &imdb_id,
                        request: &rec.request,
                        group_hashes,
                        not_singles: &tick.not_singles,
                    };
                    let ruled_out = &searches.ruled_out;
                    let promised = search.promised(app, tmdb_id, &raws, &served[1..], ruled_out);
                    let Ok(worth) = promised.await else {
                        return ShowEpisodePass {
                            deferred: true,
                            adopted: tick.adopted,
                            ..Default::default()
                        };
                    };
                    if found_nothing {
                        searches
                            .the_rest_had_theirs(app, (season, episode), &worth)
                            .await;
                    }
                    worth_searching = Some(worth);
                }
                EpisodeUpgrade::Unchanged | EpisodeUpgrade::Unsettled => {}
            }
        }
    }

    // The loops above return early on a mid-tick defer, so reaching here means they completed.
    ShowEpisodePass {
        deferred: waiting,
        busy: false,
        adopted: tick.adopted,
    }
}

/// What the per-episode and pack phases of one show visit did
/// ([`upgrade_show_episodes_and_packs`]).
#[derive(Default)]
pub(super) struct ShowEpisodePass {
    /// A mid-tick deferral stopped the show work: the caller leaves the cursor unstamped.
    pub(super) deferred: bool,
    /// A staging add found the provider busy ([`UpgradeSkip::Busy`]): the show work stopped, and
    /// the caller ends the pass (cursor unstamped) without consolidating.
    pub(super) busy: bool,
    /// `(hash, torrent id)` of every copy adopted this visit: singles by phases (a) and (a2)
    /// ([`EpisodeTick::adopted`]), and packs that replaced a pack whole. Consolidation runs
    /// next in the same visit and may fold one of them into a season pack while the provider
    /// listing still lacks it (TorBox lags an add); it then counts the copy as present and prunes
    /// it by that id ([`prune_behind_staged`]).
    pub(super) adopted: Vec<(String, String)>,
}

/// Show dispatch target for `run_upgrade_once`: per-episode upgrade (singletons, then episodes
/// served from a pack, or the pack whole) (`upgrade_show_episodes_and_packs`), then full-season
/// consolidation (`try_consolidate_show`).
///
/// If the per-episode/pack phase deferred mid-tick, return `Deferred` REGARDLESS of consolidation's
/// own result, so `run_upgrade_once` leaves the round-robin cursor unstamped and the skipped
/// episodes and packs are reconsidered next tick rather than waiting a full cursor wrap (a
/// `NoChange`/`Ok` from a scatter-free consolidation would otherwise stamp it). When the phase did
/// NOT defer, propagate consolidation's own `Result`. Consolidation is SKIPPED (its TMDB +
/// per-season scrapes would be wasted) when the phase deferred AND a copy of the show is still being
/// read — consolidation's own read check would discard the work anyway; a defer for another reason
/// (e.g. a transient listing failure) still lets consolidation run. When a staging add of the phase
/// found the provider busy ([`ShowEpisodePass::busy`]), it returns `Busy` before consolidating,
/// which ends the pass: consolidation's pack adds would be queued too.
pub(super) async fn try_upgrade_show<A, AFut>(
    app: &UpgradePass<'_>,
    tmdb_id: u64,
    group_hashes: &[String],
    absent: &[String],
    idle_window: Duration,
    fetch_aired: &A,
) -> Result<(), UpgradeSkip>
where
    A: Fn(u64) -> AFut,
    AFut: Future<Output = crate::tasks::AiredEpisodes>,
{
    // A copy of a pick still open is the pick job's, which swaps it in (decision 20 of the releases
    // plan): reconsider the show once the pick has ended, as a film with a `Pending` copy waits.
    if holds_an_open_pick(decided(app).await?, group_hashes) {
        return Err(UpgradeSkip::Deferred(
            "a copy of the show belongs to a pick still open; deferring".into(),
        ));
    }
    // The pass left out the shows whose new numbers waited when it started; one the refresher has
    // read since waits the same way. Then the show's numbering is read, once, before any search.
    match shows_whose_numbers_wait(app).await {
        Ok(waiting) if waiting.contains(&tmdb_id) => {
            return Err(UpgradeSkip::Deferred(
                "the show's new episode numbers are not in force yet".into(),
            ))
        }
        Ok(_) => {}
        Err(e) => {
            return Err(UpgradeSkip::Deferred(format!(
                "the episode numberings could not be read ({e})"
            )))
        }
    }
    app.visit_show(tmdb_id);
    let ShowEpisodePass {
        deferred,
        busy,
        adopted,
    } = upgrade_show_episodes_and_packs(app, tmdb_id, group_hashes, idle_window).await;
    // A busy provider would queue consolidation's pack adds too: end the pass here.
    if busy {
        return Err(UpgradeSkip::Busy(
            "a staging add found the provider busy".into(),
        ));
    }
    // If the episode/pack phase deferred because a copy of the show is being read, consolidation's
    // own read check would most likely discard its swap/prune too — so skip its network calls
    // (aired-episode lookup + per-season scrapes) rather than issuing them to throw the result away.
    if deferred
        && being_read(
            app,
            &copies_serving(app, MediaKind::Series, tmdb_id, None).await,
            idle_window,
        )
        .await
    {
        return Err(UpgradeSkip::Deferred(
            "show per-episode/pack upgrade deferred mid-tick (a copy is being read); skipping consolidation"
                .into(),
        ));
    }
    // Re-derive the CURRENT group membership from the store before consolidation. The per-episode
    // phase above can stage a NEW hash and prune the OLD singleton within THIS tick, so the
    // tick-start `group_hashes` snapshot is stale: consolidating against it would miss a
    // just-upgraded episode (invisible to consolidation's no-regression gate → a lower-quality pack
    // silently regresses it, and the freshly-staged higher-quality copy is orphaned → later deleted
    // by dedup). Feeding consolidation the fresh set makes `season_owned_quality` see the upgraded
    // episode, so the no-regression gate correctly rejects a lower-quality pack. What the phase
    // adopted goes along, so a copy the provider listing doesn't show yet is pruned by its id.
    let fresh_hashes = current_show_hashes(app, tmdb_id).await;
    let consolidated = try_consolidate_show(
        app,
        tmdb_id,
        &fresh_hashes,
        absent,
        &adopted,
        idle_window,
        fetch_aired,
    )
    .await;
    if deferred {
        return Err(UpgradeSkip::Deferred(
            "show per-episode/pack upgrade deferred mid-tick".into(),
        ));
    }
    consolidated
}

#[cfg(test)]
mod tests;
