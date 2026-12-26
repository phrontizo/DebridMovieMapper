//! A swap: the slots it moves, the torrents it prunes behind them, and the removal of a staged copy
//! that is not to stay.

use super::copies::{being_read, copies_behind_slots, other_owned_coverage};
use super::library::{undone_by_dedup, Asked, LibraryNow, Prunable};
use super::pass::UpgradePass;
use super::picks::live_pick;
use super::UpgradeSkip;
use crate::acquire::FoundFor;
use crate::app_state::AppState;
use crate::languages::Standing;
use crate::now_unix_secs as now_secs;
use crate::scraper::MediaKind;
use crate::selection::SETTLING;
use crate::short_hash;
use crate::store::OwnedStatus;
use crate::torrents::{FileRecord, Origin};
use crate::vfs::MediaType;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Why [`apply_upgrade`] made no swap. It adds nothing, so unlike [`UpgradeSkip`] it never finds
/// the provider busy.
#[derive(Debug)]
pub(super) enum SwapSkip {
    /// A provider listing failed, a copy the swap changes started being read, or what the swap is
    /// judged by could not be read (each rolls the staged copy back), a selection write failed (the
    /// staged copy stays owned, the old one in place), or the staged copy's record no longer stands
    /// (nothing pruned). Retried on a later tick.
    Deferred(String),
    /// None of the copies the swap replaces is in the account any more: the staged copy was rolled
    /// back and there is nothing left to upgrade.
    Gone(String),
    /// Dedup would delete the staged copy again for a copy the swap leaves
    /// ([`undone_by_dedup`]): it was rolled back and is remembered for the title
    /// ([`crate::acquire::AcquisitionEngine::note_undone_upgrade`]). The next candidate is tried.
    Undone(String),
}

impl From<SwapSkip> for UpgradeSkip {
    /// The movie path's reading: a deferred swap defers the title, and a swap whose replaced copies
    /// are gone is evaluated (its cursor stamped).
    fn from(skip: SwapSkip) -> Self {
        match skip {
            SwapSkip::Deferred(reason) => UpgradeSkip::Deferred(reason),
            SwapSkip::Gone(reason) | SwapSkip::Undone(reason) => UpgradeSkip::NoChange(reason),
        }
    }
}

/// A staged, verified replacement ready to be swapped in. `slot_files` maps each selection slot to
/// the file_path within the staged torrent that should represent it (one entry for a movie, one per
/// episode for a pack).
#[derive(Debug)]
pub(super) struct StagedUpgrade {
    pub(super) hash: String,
    pub(super) torrent_id: String,
    pub(super) slot_files: Vec<(String, String)>,
    /// Its file list, as staging read it.
    pub(super) info: crate::rd_client::TorrentInfo,
    /// Its files as the scan will place them. Its record holds them unread until then.
    pub(super) files: Vec<FileRecord>,
}

/// What a swap prunes once its slot(s) are repointed — settled by [`apply_upgrade`] against the
/// provider listing it fetches just before its final idle check, so a presence-dependent decision
/// (phase a2's pack prune, and which torrents serve a title for rule 40) is made on the same
/// snapshot the prune itself runs against.
pub(super) enum PrunePlan {
    /// The torrents that held the copies a swap replaces: a film's, phase (a)'s singleton and a pack
    /// replaced whole. Each is pruned unless rule 40 keeps it ([`prunable_after_swap`]).
    Replaced(ReplacedPrune),
    /// Phase (a2): the multi-episode pack, pruned only if [`pack_prunable_after_repoint`] holds when
    /// coverage counts only OTHER records whose torrent is PRESENT ([`PackPrune::resolve`], on the
    /// coverage [`PackSwap::coverage`] reads as the prune is judged), and rule 40 does not keep it
    /// ([`prunable_after_swap`], under the pass's `config`).
    Pack {
        pack: PackSwap,
        config: std::sync::Arc<crate::config::Config>,
    },
}

impl PrunePlan {
    /// Every hash this plan could prune, before the listing settles a pack prune: what the final
    /// read check must cover.
    fn candidates(&self) -> Vec<String> {
        match self {
            PrunePlan::Replaced(r) => r.replaced.clone(),
            PrunePlan::Pack { pack, .. } => vec![pack.hash.clone()],
        }
    }

    /// What the release was found for, within the title.
    fn found_for(&self) -> FoundFor {
        match self {
            PrunePlan::Replaced(r) => r.found_for.clone(),
            PrunePlan::Pack { pack, .. } => FoundFor::Episode(pack.repointed),
        }
    }

    /// The title the swap upgrades.
    fn title(&self) -> crate::keeping::TitleKey {
        match self {
            PrunePlan::Replaced(r) => r.title.clone(),
            PrunePlan::Pack { pack, .. } => (MediaType::Show, pack.tmdb_id),
        }
    }

    /// The torrents to prune, given the provider `listing` fetched for this swap and the copy it is
    /// about to swap in (`staged`), or `None` when the swap would not last, since dedup would then
    /// delete that copy again ([`undone_by_dedup`]). Nothing is pruned, and the swap goes ahead,
    /// while a table dedup judges by too cannot be read, since dedup then deletes nothing either. An
    /// error says why the swap must wait: the cached file lists could not be read, or a language
    /// setting or the points changed too recently to tell. Called inside [`apply_upgrade`]'s hold of
    /// `AppState::redundant_removal`, so everything it judges on, the records and, for a pack, its
    /// slots and the show's other copies, is read under the lock.
    async fn resolve(
        &self,
        app: &AppState,
        listing: &[crate::rd_client::Torrent],
        staged: &StagedUpgrade,
    ) -> Result<Option<Vec<Prunable>>, String> {
        let (config, replaced, adopted) = match self {
            PrunePlan::Replaced(r) => (&r.config, r.replaced.clone(), &[][..]),
            PrunePlan::Pack { pack, config } => {
                let replaced = pack.coverage(app).await.resolve(listing);
                (config, replaced, &pack.adopted[..])
            }
        };
        let asked = Asked::AtTheSwap {
            staged: &staged.hash,
            adopted,
        };
        let title = self.title();
        judge_the_swap(app, config, &title, &replaced, asked, listing, staged).await
    }
}

/// The torrents of `replaced` a swap of the title `title` to `staged` prunes, given the provider
/// `listing` fetched for it ([`LibraryNow::prunable`]), or `None` when the swap would not last, since
/// dedup would then delete `staged` again ([`undone_by_dedup`]). Nothing is pruned, and the swap goes
/// ahead, while a table dedup judges by too cannot be read, since dedup then deletes nothing either.
/// An error says why the swap must wait: the cached file lists could not be read, or a language
/// setting or the points changed too recently to tell. Called under `AppState::redundant_removal`.
pub(super) async fn judge_the_swap(
    app: &AppState,
    config: &crate::config::Config,
    title: &crate::keeping::TitleKey,
    replaced: &[String],
    asked: Asked<'_>,
    listing: &[crate::rd_client::Torrent],
    staged: &StagedUpgrade,
) -> Result<Option<Vec<Prunable>>, String> {
    let library = match LibraryNow::read(app, config, Some(staged)).await {
        Ok(library) => library,
        Err(unread) => {
            asked.warn_unread(title, &unread);
            return Ok(Some(Vec::new()));
        }
    };
    let pruned = library.prunable(config, title, replaced, listing, asked);
    let as_it_is = (&library, &library.decided.judged);
    if !undone_by_dedup(as_it_is, config, &staged.hash, &pruned, listing)? {
        return Ok(Some(pruned));
    }
    if library.decided.settling {
        return Err(SETTLING.into());
    }
    Ok(None)
}

/// What phase (a2) knows of a pack a swap may prune ([`PrunePlan::Pack`]). The coverage the
/// decision rests on, each of the pack's episode slots and the show's other copies, is read only
/// when the prune is judged ([`PackSwap::coverage`]), under the lock (ruling 27), so a copy dedup
/// removed while the swap waited for it never counts.
pub(super) struct PackSwap {
    pub(super) tmdb_id: u64,
    pub(super) hash: String,
    pub(super) provides: Vec<(u32, u32)>,
    pub(super) repointed: (u32, u32),
    /// Hashes adopted earlier this tick ([`EpisodeTick::adopted`]).
    pub(super) adopted: Vec<String>,
}

impl PackSwap {
    /// The pack-prune decision ([`PackPrune`]) on the slots and the show's copies as they are now:
    /// each of the pack's episodes with the hash its slot names, and the show's other `Verified`
    /// copies ([`other_owned_coverage`]).
    pub(super) async fn coverage(&self, app: &AppState) -> PackPrune {
        let mut served_by = std::collections::HashMap::new();
        for &(s, e) in &self.provides {
            if let Some(sel) = app
                .store
                .get_selection(crate::store::episode_slot(self.tmdb_id, s, e))
                .await
            {
                served_by.insert((s, e), sel.hash);
            }
        }
        PackPrune {
            tmdb_id: self.tmdb_id,
            hash: self.hash.clone(),
            provides: self.provides.clone(),
            repointed: self.repointed,
            served_by,
            others: other_owned_coverage(app, self.tmdb_id, &self.hash).await,
            adopted: self.adopted.clone(),
        }
    }
}

/// The torrents that held the copies of one title a swap replaces ([`PrunePlan::Replaced`]).
pub(super) struct ReplacedPrune {
    /// The title the swap upgrades.
    pub(super) title: crate::keeping::TitleKey,
    /// What the release swapped in was found for.
    pub(super) found_for: FoundFor,
    pub(super) replaced: Vec<String>,
    /// The pass's configuration: the quality prefs copies are compared under, and the removal
    /// delay that keeps a title that left its last list.
    pub(super) config: std::sync::Arc<crate::config::Config>,
}

/// The inputs of one phase-(a2) pack-prune decision ([`PrunePlan::Pack`]).
pub(super) struct PackPrune {
    tmdb_id: u64,
    hash: String,
    provides: Vec<(u32, u32)>,
    repointed: (u32, u32),
    /// Each of the pack's episodes → the hash its selection slot points at, read as the prune is
    /// judged ([`PackSwap::coverage`]).
    served_by: std::collections::HashMap<(u32, u32), String>,
    /// `(hash, provides)` of the show's OTHER `Verified` owned records, read as the prune is
    /// judged ([`other_owned_coverage`]).
    others: Vec<(String, Vec<(u32, u32)>)>,
    /// Hashes adopted earlier this tick ([`EpisodeTick::adopted`]): present even while the provider
    /// listing lags their add.
    adopted: Vec<String>,
}

impl PackPrune {
    /// Whether the pack is prunable once coverage counts only PRESENT other records — in the
    /// provider `listing`, or adopted earlier this tick. A `Verified`-but-absent record (its torrent
    /// lapsed off the provider) still names its slot, but the VFS then falls back to whichever present
    /// torrent holds the episode — typically this pack — so counting it as coverage would delete the
    /// only present copy of that episode. For a show no user's list wants nothing would bring it
    /// back (no file left to read, so on-read repair has nothing to repair); for a wanted one,
    /// `monitor_episodes` (which counts coverage per episode) would re-acquire it needlessly.
    /// Whether it then goes is rule 40's question ([`PrunePlan::resolve`]).
    pub(super) fn is_superseded(&self, listing: &[crate::rd_client::Torrent]) -> bool {
        let present: std::collections::HashSet<String> = listing
            .iter()
            .map(|t| t.hash.to_ascii_lowercase())
            .chain(self.adopted.iter().map(|h| h.to_ascii_lowercase()))
            .collect();
        let covered: Vec<(u32, u32)> = self
            .others
            .iter()
            .filter(|(h, _)| present.contains(&h.to_ascii_lowercase()))
            .flat_map(|(_, p)| p.iter().copied())
            .collect();
        pack_prunable_after_repoint(
            &self.hash,
            &self.provides,
            self.repointed,
            &self.served_by,
            &covered,
        )
    }

    /// The pack as the one torrent a swap prunes, when it [`Self::is_superseded`].
    fn resolve(&self, listing: &[crate::rd_client::Torrent]) -> Vec<String> {
        let (s, e) = self.repointed;
        if self.is_superseded(listing) {
            debug!(
                "upgrade: tmdb {} pack {} fully superseded by s{}e{}'s repoint; pruning it",
                self.tmdb_id,
                short_hash(&self.hash),
                s,
                e
            );
            vec![self.hash.clone()]
        } else {
            debug!(
                "upgrade: tmdb {} pack {} kept after s{}e{}'s repoint (still serves an episode, or is the only present holder of one)",
                self.tmdb_id, short_hash(&self.hash), s, e
            );
            Vec::new()
        }
    }
}

/// Shared swap/prune tail used by the movie, per-episode, and whole-pack callers. Fetches the
/// provider listing ONCE (before the final read check, so there is no network round-trip between
/// that check and the destructive prune), checks that a copy the swap replaces is still in the
/// account and that no copy the swap changes is being read, settles what `prune` resolves to against
/// that listing and that dedup would not delete the staged copy again, repoints every slot to the
/// staged release, then prunes. Non-destructive rollback: a mid-stage read of a changed copy or a
/// table that cannot be read (`Deferred`), the replaced copies leaving the account (`Gone`), or a
/// swap dedup would undo (`Undone`) fully deletes the staged torrent + drops its records and leaves
/// the current release intact. It adds nothing, so it never finds the provider busy ([`SwapSkip`]).
pub(super) async fn apply_upgrade(
    app: &UpgradePass<'_>,
    staged: StagedUpgrade,
    prune: PrunePlan,
    idle_window: Duration,
) -> Result<(), SwapSkip> {
    // Fetch the provider listing for the prune ONCE, and BEFORE the idle re-check below, so there is
    // NO network round-trip between the idle confirmation and the destructive prune — a read
    // starting in that window could otherwise have the old torrent deleted out from under it.
    // Distinguish a FETCH FAILURE from a genuinely-empty account: `unwrap_or_default()` would make a
    // failed `get_torrents` look empty, so `prune_owned_hash_in` (which treats "hash absent from the
    // listing" as "already gone → drop the record") would drop the old hashes' records while leaving
    // the still-present torrents orphaned → re-adopted as duplicates. On an `Err`, roll back the
    // staged candidate and defer.
    let listing = match app.provider.get_torrents().await {
        Ok(l) => l,
        Err(_) => {
            roll_back_recorded(app, &staged).await;
            return Err(SwapSkip::Deferred(
                "provider listing unavailable; deferring".into(),
            ));
        }
    };
    // The copies this swap replaces (what it prunes, and what its slots serve now) must still be in
    // the account. The pass decided which copies are present from its own listing, taken before it
    // reached this title, and staging takes many seconds more. A copy the user deleted meanwhile
    // reads as "already gone" to the prune, which would drop its record and keep the staged release:
    // a title (or episode) the user just removed would come back. When none of them is listed any
    // more, roll the staged candidate back and move on (`Gone`: nothing is left to upgrade).
    let mut replaced = prune.candidates();
    for (slot, _) in &staged.slot_files {
        if let Some(sel) = app.store.get_selection(slot.clone()).await {
            replaced.push(sel.hash);
        }
    }
    replaced.retain(|h| !h.eq_ignore_ascii_case(&staged.hash));
    if !replaced.is_empty() && !any_listed(&replaced, &listing) {
        roll_back_recorded(app, &staged).await;
        return Err(SwapSkip::Gone(format!(
            "the copy {} replaces left the provider account; rolled it back",
            short_hash(&staged.hash)
        )));
    }
    // Ruling 27: a swap's prune and dedup never judge at the same time. The lock is held from here,
    // before the read re-check and before the prune reads what it judges on (the records in
    // `prunable_after_swap`, and for a pack its slots and the show's copies in
    // `PackSwap::coverage`), to the prune's last delete, so the prune judges with what dedup
    // deleted gone, and dedup reads the records after these deletes.
    // Taken here, after the listing, so that waiting for dedup comes before the read re-check,
    // which stays the last thing before the slot writes and the prune. Taken after the run gate
    // (held for the whole pass), and held across store reads and writes, in-memory checks and the
    // provider's deletes only.
    let _judging = app.redundant_removal.lock().await;
    // A pick swapped into one of the staged slots while the pass ran, or one that passes the staged
    // release over, holds the slot (ruling 14 of the releases plan): the pass chose the release
    // without it. A staged release turned away for one of the slots since the pass read the table
    // is not swapped in either (ruling 28). Roll the staged copy back, as for a read below; the
    // next pass judges the slot again.
    let slots: Vec<String> = staged.slot_files.iter().map(|(s, _)| s.clone()).collect();
    if let Some(reason) = decided_since_the_pass_read(app, &staged.hash, &slots).await {
        roll_back_recorded(app, &staged).await;
        return Err(SwapSkip::Deferred(reason));
    }
    // Re-check IMMEDIATELY before the destructive swap+prune. Staging above can take many seconds
    // (add + select + cached-poll + 4 MB probe), during which a player may have started reading a
    // copy this swap changes: one it prunes, or one a repointed slot stops showing. If so, fully
    // roll back the freshly-staged candidate (delete it + drop its records — non-destructive: the
    // current release is untouched) and retry later, so the swap never interrupts a stream. A read
    // of anything else doesn't count.
    let mut changed = copies_behind_slots(app, &staged.slot_files).await;
    changed.extend(prune.candidates().iter().map(|h| h.to_ascii_lowercase()));
    changed.retain(|h| !h.eq_ignore_ascii_case(&staged.hash));
    if being_read(app, &changed, idle_window).await {
        // Nothing retries a failed rollback delete ([`roll_back_recorded`]): the staged copy is
        // left owned with no slot. `selection::repoint_to_better_copies` may later move the slot
        // onto it (it is a better copy), which then leaves the old copy in place with no slot, for
        // an enabled `DEDUP_REMOVE_DUPLICATES` to remove.
        roll_back_recorded(app, &staged).await;
        return Err(SwapSkip::Deferred(
            "a copy this swap changes started being read during staging; deferring".into(),
        ));
    }
    // Repoint every slot. If ANY selection write fails, do NOT prune (pruning behind a stale
    // selection would leave a slot resolving to a hash we're about to delete) — defer the prune.
    // Unlike the two defers above this one does NOT roll back: the staged copy stays owned (some
    // slots may already point at it) and the old copy stays in place. Only
    // `selection::repoint_to_better_copies` (for the slots) or an enabled `DEDUP_REMOVE_DUPLICATES`
    // tidies the pair up afterwards.
    //
    // First make sure the staged copy's record still stands as `record_staged` wrote it
    // ([`staged_copy_stands`]): a concurrent removal of it (dedup, once the fresh-title skip has
    // passed) during the listing fetch and the read re-check above would otherwise have every slot
    // repointed at a hash nobody owns, which nothing repoints back. Defer with the slots untouched.
    // `prune_behind_staged` checks again for a change that lands between the slot writes and the
    // prune.
    if !staged_copy_stands(app, &staged.hash).await {
        return Err(SwapSkip::Deferred(format!(
            "the record of staged {} no longer stands as it was staged; not repointing or pruning",
            short_hash(&staged.hash)
        )));
    }
    // Judge the swap before it is made: what it prunes, and whether dedup would then delete the
    // staged copy again (ruling V of the unread-files plan). The lock is still held, so dedup
    // changes nothing before the prune, which checks each record again (`Store::claim_for_removal`).
    let pruned = match prune.resolve(app, &listing, &staged).await {
        Ok(Some(pruned)) => pruned,
        Ok(None) => {
            roll_back_recorded(app, &staged).await;
            let (title, found_for) = (prune.title(), prune.found_for());
            (app.engine).note_undone_upgrade(&title, found_for, &staged.hash);
            app.was_undone(MediaKind::from(&title.0), title.1, &staged.hash);
            return Err(SwapSkip::Undone(format!(
                "dedup would delete {} again for a copy that stays; rolled it back",
                short_hash(&staged.hash)
            )));
        }
        Err(reason) => {
            roll_back_recorded(app, &staged).await;
            return Err(SwapSkip::Deferred(format!("{reason}; deferring the swap")));
        }
    };
    app.count_swap();
    for (slot, file_path) in &staged.slot_files {
        if let Err(e) = app
            .store
            .put_selection(
                slot.clone(),
                crate::store::SelectionEntry {
                    hash: staged.hash.clone(),
                    file_path: file_path.clone(),
                },
            )
            .await
        {
            return Err(SwapSkip::Deferred(format!(
                "selection write failed; deferring prune: {e}"
            )));
        }
    }
    // What a swap prunes is a copy the pass's own listing showed, never one adopted this visit, so
    // the listing alone locates its torrents.
    if !prune_behind_staged(app, &staged.hash, &pruned, &listing, &[]).await {
        return Err(SwapSkip::Deferred(format!(
            "the record of staged {} no longer stands as it was staged; not pruning what it supersedes",
            short_hash(&staged.hash)
        )));
    }
    Ok(())
}

/// Why the swap to the staged release `staged` must not write `slots` now, if it must not (rulings
/// 14 and 28 of the releases plan): `staged` is now turned away for one of them, as "Never fetch
/// this" pressed while the pass ran does; one of them holds a live pick the pass did not read
/// ([`UpgradePass::decided`]; a pass that read no marks read none); or a live pick passes `staged`
/// over. A pick counts only as the repoint and dedup honour it ([`live_pick`]), so a mark on a
/// copy turned away for its slot holds nothing (ruling 15). Nor when a language setting or the
/// points have changed since, or a file placed on one of the slots is now kept or no longer has the
/// wrong sound the pass would replace it for (rules 14 and 34 of the unread-files design, rule 27
/// of the points design). All of it is read afresh, by a caller holding
/// `AppState::redundant_removal`, and a read that fails defers too.
pub(super) async fn decided_since_the_pass_read(
    app: &UpgradePass<'_>,
    staged: &str,
    slots: &[String],
) -> Option<String> {
    let short = short_hash(staged);
    let read_now = async {
        let records = app.store.try_all_torrents().await?;
        let prefs = &app.config.acquisition.prefs;
        let now = crate::selection::DecidedTables::read_all_but_open_picks(
            &app.store,
            &records,
            prefs,
            now_secs(),
        )
        .await?;
        Ok::<_, crate::error::AppError>((records, now))
    };
    let (records, now) = match read_now.await {
        Ok(read) => read,
        Err(e) => {
            return Some(format!(
                "what an admin decided could not be read before the swap ({e}); deferring"
            ))
        }
    };
    if now.settling {
        return Some(format!("{SETTLING}; deferring"));
    }
    let read = app.decided.get();
    // The files now placed on a slot, with the hash of each one's torrent.
    let placed_on = |slot: &String| {
        let mut placed = Vec::new();
        for (hash, rec) in records.iter().filter(|(_, rec)| rec.counts()) {
            for file in rec.read_files() {
                if crate::languages::slots_of(&file.placement).contains(slot) {
                    placed.push((hash, &file.path));
                }
            }
        }
        placed
    };
    for slot in slots {
        let judged_anew = placed_on(slot).into_iter().any(|(hash, path)| {
            let was = read.map(|decided| decided.judged.standing(hash, path, slot));
            match (was, now.judged.standing(hash, path, slot)) {
                (was, Standing::Kept) => was != Some(Standing::Kept),
                (Some(Standing::WrongSound), is) => is != Standing::WrongSound,
                _ => false,
            }
        });
        if judged_anew {
            return Some(format!(
                "a file on slot {slot} was kept, or no longer has the wrong sound, since the pass read it; deferring"
            ));
        }
        let refused = crate::selection::parse_slot(slot)
            .is_some_and(|key| now.decided().refuses(staged, key.tmdb, key.episode));
        if refused {
            return Some(format!(
                "{short} was turned away for slot {slot} while the pass ran; deferring"
            ));
        }
        let Some(mark) = live_pick(&now, slot) else {
            continue;
        };
        let seen = read
            .and_then(|decided| live_pick(decided, slot))
            .is_some_and(|seen| seen.hash.eq_ignore_ascii_case(&mark.hash));
        if !seen {
            return Some(format!(
                "slot {slot} was picked while the pass ran; deferring"
            ));
        }
        if mark
            .passed_over
            .iter()
            .any(|h| h.eq_ignore_ascii_case(staged))
        {
            return Some(format!(
                "the pick of slot {slot} passes over {short}; deferring"
            ));
        }
    }
    None
}

/// Roll back a staged candidate that [`record_staged`] already recorded: delete its torrent by the
/// KNOWN id the add returned (not from a listing snapshot, which may not show the add yet) and,
/// only once that delete succeeded, forget it ([`forget_deleted_copy`]). On a failed delete the
/// records are KEPT, so the torrent stays tracked rather than being re-adopted by
/// `record_mirror_owned` as a DUPLICATE (the `execute_remove`/`prune_owned_hash_in`
/// keep-on-failure discipline).
pub(super) async fn roll_back_recorded(app: &AppState, staged: &StagedUpgrade) {
    if app
        .provider
        .delete_torrent(&staged.torrent_id)
        .await
        .is_ok()
    {
        forget_deleted_copy(app, &staged.hash).await;
    }
}

/// Drop what the store holds for a copy whose torrent is gone, and mark its hash removed (ruling 9),
/// in one transaction (`Store::mark_removed_and_forget`): its record and any selection slot still
/// naming it go, so a write failure never leaves a slot behind for a forgotten record, and the mark
/// keeps a listing that still shows the torrent for a moment from having it placed afresh or taken
/// up by the account mirror as added directly. A slot naming a deleted torrent is stale anyway (the
/// VFS falls back past it).
async fn forget_deleted_copy(app: &AppState, hash: &str) {
    if let Err(e) = app
        .store
        .mark_removed_and_forget(hash.to_string(), now_secs())
        .await
    {
        warn!(
            "upgrade: dropping the records of deleted {} failed: {e}",
            short_hash(hash)
        );
    }
}

/// Whether the provider `listing` holds a torrent of any of `hashes`.
pub(super) fn any_listed(hashes: &[String], listing: &[crate::rd_client::Torrent]) -> bool {
    listing
        .iter()
        .any(|t| hashes.iter().any(|h| h.eq_ignore_ascii_case(&t.hash)))
}

/// Prune the `superseded` copies (against the swap's `listing`) that the staged copy `staged_hash`
/// replaces, but only while that staged copy's record still stands ([`staged_copy_stands`]); never
/// the staged copy itself. A concurrent removal of it (dedup's fresh-title skip is bounded only by
/// `UPGRADE_IDLE_SECS`, which a slow swap can outlast) would otherwise leave the title with neither
/// copy. Returns `false`, with nothing pruned, when the staged record does not stand; the caller
/// then defers. Nor is a copy pruned whose record or corrections row changed since rule 40 judged
/// it: each is checked again and held right before its delete (`Store::claim_for_removal`), so a
/// correction made meanwhile stands.
///
/// `adopted` holds `(hash, torrent id)` of copies adopted earlier in the same show visit
/// ([`ShowEpisodePass::adopted`]): one the listing doesn't show yet is deleted by that id
/// ([`prune_owned_hash_in`]).
pub(super) async fn prune_behind_staged(
    app: &AppState,
    staged_hash: &str,
    superseded: &[Prunable],
    listing: &[crate::rd_client::Torrent],
    adopted: &[(String, String)],
) -> bool {
    if !staged_copy_stands(app, staged_hash).await {
        return false;
    }
    prune_claimed(app, staged_hash, superseded, listing, adopted).await;
    true
}

/// Prune each of `superseded` but `kept`, the copy that replaced them, once its claim holds
/// ([`crate::store::Store::claim_for_removal`]): one whose record or corrections row changed since
/// rule 40 judged it stays. The deletes of [`prune_behind_staged`] and of a pick's swap
/// ([`swap_in_pick`]).
pub(super) async fn prune_claimed(
    app: &AppState,
    kept: &str,
    superseded: &[Prunable],
    listing: &[crate::rd_client::Torrent],
    adopted: &[(String, String)],
) {
    for Prunable { hash: old, judged } in superseded {
        if old.eq_ignore_ascii_case(kept) {
            continue;
        }
        let _claim = match app.store.claim_for_removal(old, judged).await {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                info!(
                    "upgrade: {} changed since the swap judged it; not pruning it",
                    short_hash(old)
                );
                continue;
            }
            Err(e) => {
                warn!(
                    "upgrade: {} could not be checked again before its prune ({e}); not pruning it",
                    short_hash(old)
                );
                continue;
            }
        };
        let added_id = adopted
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(old))
            .map(|(_, id)| id.as_str());
        prune_owned_hash_in(app, old, listing, added_id).await;
    }
}

/// Whether the record of the staged copy `hash` stands as [`record_staged`] wrote it, so that the
/// copies it replaces may be pruned: DMM fetched it, it is `Verified`, it counts, and it holds the
/// title its `fetched_for` names, the title it was staged for. A record removed meanwhile, one
/// that is `Pending` again or only shown, and one the scan placed without that title serve the
/// title no checked copy in place of the old one. A record the scan placed as a set that holds the
/// title still stands.
async fn staged_copy_stands(app: &AppState, hash: &str) -> bool {
    app.store
        .get_torrent(hash.to_string())
        .await
        .is_some_and(|rec| {
            rec.origin == Origin::Fetched
                && rec.status == OwnedStatus::Verified
                && rec.counts()
                && rec
                    .fetched_for
                    .is_some_and(|f| rec.holds(f.kind, f.tmdb_id))
        })
}

/// Delete a torrent (owned-only), then mark its hash removed and drop its record and the slots
/// naming it ([`forget_deleted_copy`]), against an
/// already-fetched provider listing — so a caller pruning N hashes does ONE `get_torrents()` instead
/// of N (the movie swap and the consolidation prune both fetch the listing once and reuse it).
///
/// A hash the listing lacks reads as already gone, unless `added_id` names the torrent its add
/// returned: a copy adopted earlier in the same show visit, which a lagging listing (TorBox) may
/// not show yet. That torrent is deleted by the id, as [`roll_back_recorded`] does; dropping only
/// its records would leave it in the account for the account mirror to adopt as an untracked
/// duplicate.
async fn prune_owned_hash_in(
    app: &AppState,
    hash: &str,
    torrents: &[crate::rd_client::Torrent],
    added_id: Option<&str>,
) {
    // Delete the provider torrent(s) FIRST; only drop the store records when the provider side is
    // gone (deleted now, or already absent from the listing). On a transient delete failure, KEEP
    // the records, so the torrent stays tracked rather than being re-adopted by
    // `record_mirror_owned` as a duplicate of the just-superseded release (mirrors
    // `execute_remove`). Nothing retries the delete: the superseded copy stays owned with no slot
    // (the selection repoint never deletes and has nothing to move, since the slot is already on the
    // better copy). Only an enabled `DEDUP_REMOVE_DUPLICATES` removes it, or, for a movie, the next
    // adopted upgrade, which prunes every copy of the film.
    let listed: Vec<&crate::rd_client::Torrent> = torrents
        .iter()
        .filter(|t| t.hash.eq_ignore_ascii_case(hash))
        .collect();
    let mut all_gone = true;
    if listed.is_empty() {
        if let Some(id) = added_id {
            all_gone = app.provider.delete_torrent(id).await.is_ok();
        }
    }
    for t in listed {
        if app.provider.delete_torrent(&t.id).await.is_err() {
            all_gone = false;
        }
    }
    if all_gone {
        forget_deleted_copy(app, hash).await;
    }
}

/// Pure: may the multi-episode pack `pack_hash` be PRUNED once the slot for `repointed` moves to a
/// newly-staged release? `served_by` maps each of the pack's episodes to the hash its selection slot
/// currently points at (an episode with no selection is absent); `other_provides` is the union of
/// `provides` across the group's OTHER owned records. True only when — treating `repointed` as no
/// longer served by the pack — the pack serves NO episode slot any more, AND every other episode it
/// provides is held by another owned record. Otherwise the pack is kept: it still serves an episode,
/// or deleting it would lose an episode nothing else holds. (`repointed` itself is exempt from the
/// coverage check: the staged replacement now holds it.)
fn pack_prunable_after_repoint(
    pack_hash: &str,
    pack_provides: &[(u32, u32)],
    repointed: (u32, u32),
    served_by: &std::collections::HashMap<(u32, u32), String>,
    other_provides: &[(u32, u32)],
) -> bool {
    let still_serves = pack_provides.iter().any(|ep| {
        *ep != repointed
            && served_by
                .get(ep)
                .is_some_and(|h| h.eq_ignore_ascii_case(pack_hash))
    });
    if still_serves {
        return false;
    }
    pack_provides
        .iter()
        .filter(|ep| **ep != repointed)
        .all(|ep| other_provides.contains(ep))
}

#[cfg(test)]
mod tests;
