//! The releases an admin picked: staging one, swapping it in, and when a pick gives way.

use super::checks::{
    check_file, check_staged, staging_corrections, FileFail, StagedCandidate, StagedReject,
};
use super::copies::{being_read, copies_serving, present_infos};
use super::library::{prunable_after_swap, Asked, LibraryNow};
use super::pass::{lock, UpgradePass};
use super::staging::{
    discard_staged, record_staged, stage_and_await_cached, FileSelection, NotStaged, StagedTorrent,
    LISTS_NO_VIDEO, NOT_CACHED, NOT_KNOWN_CACHED, NOT_KNOWN_FOR_THE_LINE, NO_VIDEO_FILE,
};
use super::swap::prune_claimed;
use super::UpgradeSkip;
use crate::app_state::AppState;
use crate::now_unix_secs as now_secs;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::short_hash;
use crate::store::OwnedStatus;
use crate::torrents::{Origin, TitleCopy};
use std::time::Duration;
use tracing::{info, warn};

/// A pick the debrid service held ready, staged, checked and recorded by [`stage_pick`]: its hash,
/// and the slots it fills, each with its file's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedPick {
    pub hash: String,
    pub slot_files: Vec<(String, String)>,
}

/// Why [`stage_pick`] staged nothing. The staged torrent, if any, is deleted again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickStaging {
    /// The debrid service does not hold the release ready: the pick job fetches it as a fetch does.
    NotReady,
    /// The release failed, for the reason given (a blacklist reason, or one of the pick job's own);
    /// a wrong title or a probe reject is blacklisted.
    Failed(String),
    /// No verdict this run (a listing, an add or a lookup failed, TMDB or the probe gave none).
    Deferred(String),
    /// The debrid service is too busy to add it, or a move to another account waits.
    Busy,
}

impl From<UpgradeSkip> for PickStaging {
    fn from(skip: UpgradeSkip) -> Self {
        match skip {
            UpgradeSkip::NoChange(reason)
                if [
                    NOT_CACHED,
                    NOT_KNOWN_CACHED,
                    NOT_KNOWN_FOR_THE_LINE,
                    LISTS_NO_VIDEO,
                ]
                .contains(&reason.as_str()) =>
            {
                PickStaging::NotReady
            }
            // Only a film's file selection turns a release down for want of a file.
            UpgradeSkip::NoChange(reason) if reason == NO_VIDEO_FILE => {
                PickStaging::Failed(crate::picking::FILM_MISSING.into())
            }
            UpgradeSkip::NoChange(reason) | UpgradeSkip::Deferred(reason) => {
                PickStaging::Deferred(reason)
            }
            UpgradeSkip::Busy(_) => PickStaging::Busy,
        }
    }
}

/// The episodes a release's files supply, each with its file's path.
type EpisodeFiles = Vec<(u32, u32, String)>;

/// The file of what `req` searched in the release `info`, with the episodes its files supply, as a
/// pick takes them: a film's file as a fetch chooses it (the file the release's `corrections`
/// place on the film, else the file named after it), with no episodes; for a show, the file of the
/// episode searched, with every episode its files supply as corrected, read under the show's
/// translation `numbering` for a release searched for `searched`. `Err` is the pick's reason for a
/// release with no such file, or whose episodes span seasons (decision 8 of the releases plan).
fn pick_files(
    req: &crate::store::AcquireRequest,
    info: &crate::rd_client::TorrentInfo,
    corrections: &[crate::corrections::Correction],
    numbering: Option<&crate::numbering::Numbering>,
    searched: Option<crate::numbering::Ep>,
) -> Result<(String, EpisodeFiles), &'static str> {
    match req.kind {
        MediaKind::Movie => crate::corrections::checked_file(corrections, info, req)
            .or_else(|| crate::acquire::named_target(info, req, corrections, None))
            .map(|file| (file.path.clone(), Vec::new()))
            .ok_or(crate::picking::FILM_MISSING),
        MediaKind::Series => {
            let eps = crate::acquire::episode_files_as_corrected(
                info,
                corrections,
                req.tmdb_id,
                numbering,
                searched,
            );
            let seasons: std::collections::BTreeSet<u32> = eps.iter().map(|(s, _, _)| *s).collect();
            if seasons.len() > 1 {
                return Err(SEVERAL_SEASONS);
            }
            let searched = req.season.zip(req.episode);
            let path = eps
                .iter()
                .find(|(s, e, _)| Some((*s, *e)) == searched)
                .map(|(_, _, p)| p.clone())
                .ok_or("EpisodeMissing")?;
            Ok((path, eps))
        }
    }
}

/// The translation in `numberings` of the show `req` names; `None` for a film.
fn numbering_of<'a>(
    numberings: &'a crate::numbering::Numberings,
    req: &crate::store::AcquireRequest,
) -> Option<&'a crate::numbering::Numbering> {
    match req.kind {
        MediaKind::Series => numberings.of(req.tmdb_id),
        MediaKind::Movie => None,
    }
}

/// Stage the release `cand` an admin picked as `pick` for `req` (a film, or the episode of a show
/// searched), whose search said it holds `holds`, as the upgrade stages a candidate, under
/// `config`, the configuration the pick job's run started with: add it and wait for it ready
/// ([`stage_and_await_cached`]), check the file of what was searched by its title and its probe
/// ([`check_staged`]), and record it `Verified` and `Fetched` ([`record_staged`]). It is not held to
/// being better than the copy the library holds, nor to a pack's completeness: the admin chose it.
/// A film takes its file as a fetch does ([`FileSelection::FilmAsFetched`]), and one with no file
/// for the film fails; a show's release fills the slots of the episodes it holds in one season,
/// leaving out those it is turned away for, and one whose files span seasons, or that lacks the
/// episode searched, fails ([`pick_files`]).
pub(crate) async fn stage_pick(
    app: &AppState,
    config: &std::sync::Arc<crate::config::Config>,
    pick: &crate::picking::PickRequest,
    req: &crate::store::AcquireRequest,
    cand: &release::ReleaseInfo,
    holds: release::Holds,
) -> Result<StagedPick, PickStaging> {
    if matches!(holds, release::Holds::Seasons(..)) {
        return Err(PickStaging::Failed(SEVERAL_SEASONS.into()));
    }
    let pass = UpgradePass::with_config(app, config.clone());
    let hash = cand.info_hash.to_ascii_lowercase();
    let tmdb_id = req.tmdb_id;
    let corrections = staging_corrections(&pass, tmdb_id, &hash).await?;
    let selection = match req.kind {
        MediaKind::Movie => FileSelection::FilmAsFetched {
            corrections: &corrections,
            req,
        },
        MediaKind::Series => FileSelection::AllVideos,
    };
    let StagedTorrent {
        torrent_id, fresh, ..
    } = stage_and_await_cached(app, &hash, selection).await?;
    // The release is recorded fetched for `req`, which the scan reads its names against too.
    let numberings = app.store.numberings();
    let numbering = numbering_of(&numberings, req);
    let searched = crate::acquire::searched_episode(req);
    let staged = StagedCandidate {
        hash: &hash,
        torrent_id: &torrent_id,
        fresh: &fresh,
        corrections: &corrections,
        numbering,
        searched,
    };
    let (path, provides) = match pick_files(req, &fresh, &corrections, numbering, searched) {
        Ok(files) => files,
        Err(reason) => {
            discard_staged(app, &hash, &torrent_id).await;
            return Err(PickStaging::Failed(reason.into()));
        }
    };
    if let Err(reject) = check_staged(
        &pass,
        staged,
        &path,
        req.kind,
        tmdb_id,
        (req.season, req.episode),
        req,
    )
    .await
    {
        return Err(match reject {
            StagedReject::NextCandidate { reason, .. } => PickStaging::Failed(reason.into()),
            StagedReject::TitleUnavailable => {
                PickStaging::Deferred("title check unavailable (TMDB unreachable)".into())
            }
            StagedReject::ProbeDeferred => PickStaging::Deferred("probe deferred".into()),
        });
    }
    // Ruling 9 of the releases plan: the slots of the episodes the release is turned away for stay
    // with what serves them.
    let turned_away = app.store.try_turned_away().await.map_err(|e| {
        PickStaging::Deferred(format!("the turned-away releases could not be read ({e})"))
    });
    let turned_away = match turned_away {
        Ok(turned_away) => turned_away,
        Err(deferred) => {
            discard_staged(app, &hash, &torrent_id).await;
            return Err(deferred);
        }
    };
    let slot_files = crate::acquire::pick_slot_files(pick, &path, &provides, &turned_away);
    record_staged(
        app,
        &hash,
        &torrent_id,
        TitleCopy {
            request: req.clone(),
            origin: Origin::Fetched,
            added_at: now_secs(),
            status: OwnedStatus::Verified,
            provides: provides.iter().map(|(s, e, _)| (*s, *e)).collect(),
            // A release of a resolution on "Never" keeps it, as any copy the library holds does.
            quality: Some(QualitySummary::of(cand)),
        },
    )
    .await
    .map_err(PickStaging::Deferred)?;
    Ok(StagedPick { hash, slot_files })
}

/// The slots the release `pick` picked fills, each with its file's path, from the copy the account
/// lists as `torrent_id`, for `req`, under `config`: the files [`stage_pick`] would choose
/// ([`pick_files`]), less the slots the release is turned away for. The file of what was searched
/// is first checked where it is, by its title and its probe as [`stage_pick`] checks a staged
/// release ([`check_file`]), and anything but a probe `Pass` fails (rulings 17 and 20 of the
/// releases plan). Nothing is added, deleted or blacklisted.
pub(crate) async fn pick_in_the_account(
    app: &AppState,
    config: &std::sync::Arc<crate::config::Config>,
    pick: &crate::picking::PickRequest,
    req: &crate::store::AcquireRequest,
    torrent_id: &str,
) -> Result<Vec<(String, String)>, PickStaging> {
    let pass = UpgradePass::with_config(app, config.clone());
    let hash = pick.hash.to_ascii_lowercase();
    let corrections = staging_corrections(&pass, req.tmdb_id, &hash).await?;
    let info = app
        .provider
        .get_torrent_info(torrent_id)
        .await
        .map_err(|e| PickStaging::Deferred(format!("info failed: {e}")))?;
    // The copy's names are read against the episode its record was fetched for, as the scan
    // placed them, so the slots it fills are the episodes its files are placed on.
    let numberings = app.store.numberings();
    let numbering = numbering_of(&numberings, req);
    let searched = app
        .store
        .get_torrent(hash.clone())
        .await
        .and_then(|rec| rec.fetched_for)
        .and_then(|fetched| fetched.episode_of(req.tmdb_id));
    let (path, provides) = pick_files(req, &info, &corrections, numbering, searched)
        .map_err(|reason| PickStaging::Failed(reason.into()))?;
    let staged = StagedCandidate {
        hash: &hash,
        torrent_id,
        fresh: &info,
        corrections: &corrections,
        numbering,
        searched,
    };
    let checked = check_file(
        &pass,
        &staged,
        &path,
        req.kind,
        req.tmdb_id,
        (req.season, req.episode),
        req,
    )
    .await;
    match checked {
        Ok(()) => {}
        Err(FileFail::WrongTitle) => return Err(PickStaging::Failed("WrongTitle".into())),
        Err(FileFail::Unverifiable) => {
            return Err(PickStaging::Failed(crate::picking::UNVERIFIABLE.into()))
        }
        Err(FileFail::ProbeRejected(reason)) => return Err(PickStaging::Failed(reason.into())),
        Err(FileFail::TitleUnavailable) => {
            return Err(PickStaging::Deferred(
                "title check unavailable (TMDB unreachable)".into(),
            ))
        }
        Err(FileFail::ProbeDeferred) => return Err(PickStaging::Deferred("probe deferred".into())),
    }
    let turned_away = app.store.try_turned_away().await.map_err(|e| {
        PickStaging::Deferred(format!("the turned-away releases could not be read ({e})"))
    })?;
    Ok(crate::acquire::pick_slot_files(
        pick,
        &path,
        &provides,
        &turned_away,
    ))
}

/// The pick job's reason for a release whose files span seasons.
pub(crate) const SEVERAL_SEASONS: &str = "SeveralSeasons";

/// Why [`swap_in_pick`] swapped nothing in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickNotSwapped {
    /// The account's listing does not hold the pick's torrent (ruling 27 of the releases plan).
    NotInTheAccount,
    /// Anything else, said in the words given: the pick waits for the next run.
    Waits(String),
}

impl From<String> for PickNotSwapped {
    fn from(why: String) -> Self {
        PickNotSwapped::Waits(why)
    }
}

impl From<&str> for PickNotSwapped {
    fn from(why: &str) -> Self {
        PickNotSwapped::Waits(why.to_string())
    }
}

impl std::fmt::Display for PickNotSwapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PickNotSwapped::NotInTheAccount => f.write_str("the account does not list it"),
            PickNotSwapped::Waits(why) => f.write_str(why),
        }
    }
}

/// Swap the pick `hash` into the slots `slot_files` of the title `title`, with `marks` (one per
/// slot), and prune what it replaced, as the upgrade swaps a staged copy in (decision 21 of the
/// releases plan). Under `AppState::redundant_removal`, like every swap and dedup (ruling 27): the
/// slots the release is turned away for are left out, read afresh (rule 29); a read of a copy the
/// swap changes within the idle window of `config` (the configuration the pick job's run started
/// with) defers it with nothing changed; the pick's record must stand
/// (`Verified`, counting, holding the title); then every slot and its mark are written in one
/// transaction, only while each slot still holds what was read ([`crate::store::Store::swap_in_pick_slots`]),
/// and with them the end of each decision to keep another copy's file for those slots
/// ([`keeps_a_pick_ends`]).
/// What is pruned then: for a film, its other copies; for a show, the copies
/// that served the slots it filled, once no slot names them and every other episode they hold is
/// held by another copy. Each through rule 40 ([`prunable_after_swap`]) and a claim right before
/// its delete. Before any of it the listing must hold the pick's torrent, so no slot is written
/// onto a torrent the account does not hold and nothing is pruned behind one (ruling 27); a pick
/// `staged_now`, added in this run, is exempt, since the debrid service can list an add late.
/// `Err` says why nothing was swapped; the pick waits for the next run.
pub(crate) async fn swap_in_pick(
    app: &AppState,
    config: &std::sync::Arc<crate::config::Config>,
    title: crate::keeping::TitleKey,
    hash: &str,
    slot_files: &[(String, String)],
    marks: Vec<(String, crate::picking::SlotPick)>,
    staged_now: bool,
) -> Result<(), PickNotSwapped> {
    let idle_window = Duration::from_secs(config.upgrade.idle_secs);
    let hash = hash.to_ascii_lowercase();
    let (media_type, tmdb_id) = title.clone();
    let kind = MediaKind::from(&media_type);
    let listing = app
        .provider
        .get_torrents()
        .await
        .map_err(|e| format!("the listing failed before the swap ({e})"))?;
    if crate::tasks::listing_is_suspect(&app.store, &listing).await {
        return Err("the listing is empty while torrents are known".into());
    }
    if !staged_now && !listing.iter().any(|t| t.hash.eq_ignore_ascii_case(&hash)) {
        return Err(PickNotSwapped::NotInTheAccount);
    }
    let _judging = app.redundant_removal.lock().await;
    let turned_away = app
        .store
        .try_turned_away()
        .await
        .map_err(|e| format!("the turned-away releases could not be read ({e})"))?;
    let refused = |slot: &str| match crate::store::episode_of_slot(slot) {
        Some((_, s, e)) => turned_away.refuses(&hash, kind, tmdb_id, &[(s, e)]),
        None => turned_away.refuses(&hash, kind, tmdb_id, &[]),
    };
    let mut writes = Vec::new();
    let mut behind = Vec::new();
    for (slot, path) in slot_files.iter().filter(|(slot, _)| !refused(slot)) {
        let Some((_, mark)) = marks.iter().find(|(s, _)| s == slot) else {
            continue;
        };
        let current = app.store.get_selection(slot.clone()).await;
        if let Some(current) = &current {
            let held = current.hash.to_ascii_lowercase();
            if held != hash && !behind.contains(&held) {
                behind.push(held);
            }
        }
        writes.push(crate::store::PickSlotWrite {
            slot: slot.clone(),
            expected: current,
            new: crate::store::SelectionEntry {
                hash: hash.clone(),
                file_path: path.clone(),
            },
            mark: mark.clone(),
        });
    }
    if writes.is_empty() {
        return Err("the pick fills no slot it is not turned away for".into());
    }
    let records = app
        .store
        .try_all_torrents()
        .await
        .map_err(|e| format!("the torrent records could not be read ({e})"))?;
    let candidates: Vec<String> = match kind {
        MediaKind::Movie => records
            .iter()
            .filter(|(h, rec)| {
                !h.eq_ignore_ascii_case(&hash) && rec.counts() && rec.holds(kind, tmdb_id)
            })
            .map(|(h, _)| h.to_ascii_lowercase())
            .collect(),
        MediaKind::Series => {
            let filled: std::collections::HashSet<(u32, u32)> = writes
                .iter()
                .filter_map(|w| crate::store::episode_of_slot(&w.slot).map(|(_, s, e)| (s, e)))
                .collect();
            let filled_slots: std::collections::HashSet<&str> =
                writes.iter().map(|w| w.slot.as_str()).collect();
            let selection = app
                .store
                .try_all_selection()
                .await
                .map_err(|e| format!("the slots could not be read ({e})"))?;
            let present = |h: &str| listing.iter().any(|t| t.hash.eq_ignore_ascii_case(h));
            behind
                .iter()
                .filter(|old| {
                    let still_serves = selection.iter().any(|(slot, entry)| {
                        !filled_slots.contains(slot.as_str())
                            && entry.hash.eq_ignore_ascii_case(old)
                    });
                    let Some((_, rec)) = records.iter().find(|(h, _)| h.eq_ignore_ascii_case(old))
                    else {
                        return !still_serves;
                    };
                    let rest_held = rec.episodes_of(tmdb_id).into_iter().all(|ep| {
                        filled.contains(&ep)
                            || records.iter().any(|(h, other)| {
                                !h.eq_ignore_ascii_case(old)
                                    && !h.eq_ignore_ascii_case(&hash)
                                    && other.counts()
                                    && present(h)
                                    && other.episodes_of(tmdb_id).contains(&ep)
                            })
                    });
                    !still_serves && rest_held
                })
                .cloned()
                .collect()
        }
    };
    let mut changed = behind.clone();
    changed.extend(candidates.iter().cloned());
    if being_read(app, &changed, idle_window).await {
        return Err("a copy the swap changes is being read".into());
    }
    let stands = records.iter().any(|(h, rec)| {
        h.eq_ignore_ascii_case(&hash)
            && rec.status == OwnedStatus::Verified
            && rec.counts()
            && rec.holds(kind, tmdb_id)
    });
    if !stands {
        return Err("the pick's record no longer stands".into());
    }
    let ends = keeps_a_pick_ends(app, &hash, &records, &writes).await?;
    let ended = match app.store.swap_in_pick_slots(writes, ends).await {
        Ok(Some(ended)) => ended,
        Ok(None) => return Err("a slot changed since the swap read it".into()),
        Err(e) => return Err(format!("the slots could not be written ({e})").into()),
    };
    for end in ended {
        info!(
            "picking: a kept file of {} is no longer kept for {} now the pick is in",
            short_hash(&end.hash),
            end.slot
        );
    }
    info!(
        "picking: {media_type:?} {tmdb_id} now served from the pick {}",
        short_hash(&hash)
    );
    let pruned = prunable_after_swap(
        app,
        config,
        &title,
        &candidates,
        &listing,
        Asked::AtTheSwap {
            staged: &hash,
            adopted: &[],
        },
    )
    .await;
    prune_claimed(app, &hash, &pruned, &listing, &[]).await;
    Ok(())
}

/// The ends of an admin's decisions to keep a file of another copy than the pick `hash` that the
/// swap writes with the slots of `writes` (rule 37 of the unread-files design), so the repoint does
/// not give a slot back to the kept file. A decision ends for each slot of `writes` its file is
/// placed on, whether or not the kept copy is in the account (ruling AH of the unread-files plan),
/// and stands for the file's other slots: by the copy's record, or with no record by the slots the
/// decision stored when it was made. One already ended for a slot is not ended again. A row that
/// does not decode holds nothing and is passed over (ruling AG). Keeps that cannot be read hold the
/// pick back, since a kept file would take the slot back from it.
async fn keeps_a_pick_ends(
    app: &AppState,
    hash: &str,
    records: &[(String, crate::torrents::TorrentRecord)],
    writes: &[crate::store::PickSlotWrite],
) -> Result<Vec<crate::store::KeepEnd>, PickNotSwapped> {
    let keeps = app
        .store
        .try_all_keeps()
        .await
        .map_err(|e| format!("the kept files could not be read ({e})"))?;
    let mut ends = Vec::new();
    for (kept_hash, rows) in &keeps {
        if kept_hash.eq_ignore_ascii_case(hash) {
            continue;
        }
        let rec = records
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(kept_hash))
            .map(|(_, rec)| rec);
        for (path, row) in rows {
            let Some(keep) = row else {
                continue;
            };
            let slots = match rec {
                Some(rec) => match rec.read_files().iter().find(|f| &f.path == path) {
                    Some(file) => crate::languages::slots_of(&file.placement),
                    None => continue,
                },
                None => keep.slots.clone(),
            };
            for write in writes.iter().filter(|w| slots.contains(&w.slot)) {
                if keep.ended_for.contains(&write.slot) {
                    continue;
                }
                ends.push(crate::store::KeepEnd {
                    hash: kept_hash.clone(),
                    path: path.clone(),
                    slot: write.slot.clone(),
                });
            }
        }
    }
    Ok(ends)
}

/// What an admin decided (rules 17 to 20 and 29 of the releases design): the releases turned away,
/// the live pick marks and the picks still open ([`crate::selection::DecidedTables::read`]), read
/// once for the pass, and with them what the languages of each file count as. A read that fails
/// defers, so nothing is staged until the tables can be read (decision 11 of the releases plan).
pub(super) async fn decided<'p>(
    app: &'p UpgradePass<'_>,
) -> Result<&'p crate::selection::DecidedTables, UpgradeSkip> {
    app.decided
        .get_or_try_init(|| async {
            let records = app.store.try_all_torrents().await?;
            let prefs = &app.config.acquisition.prefs;
            crate::selection::DecidedTables::read(&app.store, &records, prefs, now_secs()).await
        })
        .await
        .map_err(|e| {
            app.decided_failed
                .store(true, std::sync::atomic::Ordering::Relaxed);
            warn!(
                "upgrade: what an admin decided could not be read ({e}); no title is searched for until it can be"
            );
            UpgradeSkip::Deferred("what an admin decided could not be read".into())
        })
}

/// What an admin decided, for a step that goes on without it: [`decided`]'s read, or `None` when it
/// fails. Once a read of the pass has failed, and none has succeeded since, it gives `None` without
/// reading again, so the warning is not repeated at every such step.
pub(super) async fn decided_if_read<'p>(
    app: &'p UpgradePass<'_>,
) -> Option<&'p crate::selection::DecidedTables> {
    if let Some(decided) = app.decided.get() {
        return Some(decided);
    }
    if app
        .decided_failed
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return None;
    }
    decided(app).await.ok()
}

/// The live pick of `slot` (rules 16 and 17 of the releases design): its mark, live while the slot
/// names the picked hash, unless that copy is turned away for the slot, since a mark on a
/// turned-away copy holds nothing, as the repoint and dedup read it.
pub(super) fn live_pick<'d>(
    decided: &'d crate::selection::DecidedTables,
    slot: &str,
) -> Option<&'d crate::picking::SlotPick> {
    let mark = decided.picks.get(slot)?;
    let key = crate::selection::parse_slot(slot)?;
    (!decided.decided().refuses(&mark.hash, key.tmdb, key.episode)).then_some(mark)
}

/// What became of a slot when a release turned up that may take it ([`give_to_a_better_copy`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PickedSlot {
    /// No live pick holds it, or no better copy is there.
    Stays,
    /// A better copy has it now, and the pick has ended.
    Given,
    /// A better copy is there, but a copy of the film or the episode is being read.
    BeingRead,
}

/// Rule 12 of the points design, asked when the releases `found` turned up, which may replace the
/// live picks of `slots`, slots of the title `title`: where a better copy is in the library already,
/// that copy takes the slot ([`crate::selection::better_copy_than_the_pick`]), so nothing has to be
/// fetched. A pick made while the pass ran stays, and so does one that now passes over each of
/// `found`. The write ends the pick, and the next scan may delete the picked copy as its duplicate; a
/// picked pack stays for its other episodes. Held under `AppState::redundant_removal`, so that dedup
/// does not delete the copy in between, and no pick is swapped in. The slots stay when anything it
/// goes by cannot be read. Gives [`PickedSlot::Given`] when one of them was given, and
/// [`UpgradePass::was_given`] tells which.
pub(super) async fn give_to_a_better_copy(
    app: &UpgradePass<'_>,
    title: &crate::keeping::TitleKey,
    slots: &[String],
    found: &[release::ReleaseInfo],
    idle_window: Duration,
) -> PickedSlot {
    let Ok(read) = decided(app).await else {
        return PickedSlot::Stays;
    };
    let picked: Vec<_> = (slots.iter())
        .filter(|slot| !app.was_given(slot))
        .filter_map(|slot| Some((slot, live_pick(read, slot)?)))
        .collect();
    if picked.is_empty() {
        return PickedSlot::Stays;
    }
    let _judging = app.redundant_removal.lock().await;
    let library = match LibraryNow::read(app, &app.config, None).await {
        Ok(library) => library,
        Err(unread) => {
            warn!("upgrade: {} {unread}; its pick keeps it", picked[0].0);
            return PickedSlot::Stays;
        }
    };
    let Ok(infos) = &library.infos else {
        return PickedSlot::Stays;
    };
    let listing = app.listing.get().map_or(&[][..], Vec::as_slice);
    let present = present_infos(app, listing, infos, &library.corrections).await;
    let (kind, tmdb_id) = (MediaKind::from(&title.0), title.1);
    let mut outcome = PickedSlot::Stays;
    for (slot, seen) in picked {
        // Ruling 14 of the releases plan: a pick made since the pass read them holds.
        let still_gives_way = live_pick(&library.decided, slot).is_some_and(|mark| {
            let passes_over = |hash: &str| {
                let mut passed_over = mark.passed_over.iter();
                passed_over.any(|h| h.eq_ignore_ascii_case(hash))
            };
            mark.hash.eq_ignore_ascii_case(&seen.hash)
                && found.iter().any(|cand| !passes_over(&cand.info_hash))
        });
        if !still_gives_way {
            continue;
        }
        let Some(repoint) = crate::selection::better_copy_than_the_pick(
            &library.records,
            &library.selection,
            &present,
            &app.config.acquisition.prefs,
            &library.decided,
            slot,
        ) else {
            continue;
        };
        let episode = crate::store::episode_of_slot(slot).map(|(_, s, e)| [(s, e)]);
        let copies = copies_serving(app, kind, tmdb_id, episode.as_ref().map(|ep| &ep[..])).await;
        if being_read(app, &copies, idle_window).await {
            return PickedSlot::BeingRead;
        }
        let (from, to) = (repoint.from.hash.clone(), repoint.to.hash.clone());
        let moved = crate::store::SlotMove {
            slot: repoint.slot,
            expected: repoint.from,
            new: repoint.to,
            unless: Some(from.clone()),
        };
        match app
            .store
            .repoint_selections_unless_picked(vec![moved])
            .await
        {
            Ok(true) => {
                info!(
                    "upgrade: {slot} now served from {} instead of the pick {}: a release turned up that may replace the pick, and this better copy is there already",
                    short_hash(&to),
                    short_hash(&from)
                );
                lock(&app.given).insert(slot.to_string());
                outcome = PickedSlot::Given;
            }
            Ok(false) => {}
            Err(e) => warn!("upgrade: {slot} could not be written ({e}); its pick keeps it"),
        }
    }
    outcome
}

/// The releases passed over for `slot` while its pick is live ([`live_pick`]), lowercased: the
/// upgrade engine never moves the slot to one of them (rule 17).
pub(super) fn passed_over_for(
    decided: &crate::selection::DecidedTables,
    slot: &str,
) -> std::collections::HashSet<String> {
    live_pick(decided, slot)
        .map(|mark| {
            mark.passed_over
                .iter()
                .map(|h| h.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default()
}

/// Decision 20 of the releases plan: whether one of `hashes` is the copy of a pick still open,
/// which the pick job swaps in. The title is then left alone, as one with a `Pending` copy is left
/// to `observe`.
pub(super) fn holds_an_open_pick(
    decided: &crate::selection::DecidedTables,
    hashes: &[String],
) -> bool {
    hashes.iter().any(|h| decided.decided().open(h))
}

impl From<NotStaged> for PickStaging {
    fn from(not_staged: NotStaged) -> Self {
        UpgradeSkip::from(not_staged).into()
    }
}

#[cfg(test)]
mod tests;
