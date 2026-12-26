//! The library as rule 40 and dedup judge it: what a swap may prune, and whether dedup would undo
//! the swap.

use super::pass::UpgradePass;
use super::swap::StagedUpgrade;
use crate::app_state::AppState;
use crate::now_unix_secs as now_secs;
use crate::release::{self, QualitySummary};
use crate::scraper::MediaKind;
use crate::selection::{served_quality, SETTLING};
use crate::short_hash;
use crate::store::{movie_slot, OwnedStatus};
use crate::torrents::{FileRecord, Files, Origin, Placement, TitleCopy, TorrentRecord};
use crate::vfs::MediaType;
use tracing::{debug, warn};

/// Rule 40 (ruling 26): of the torrents `replaced` that held the copies of the title `swapped` a
/// swap has just replaced, those to prune. Every swap of the pass decides here, a film's or a
/// show's. A torrent stays, and only the slot moves, while:
///
/// - it is needed (rule 29, [`crate::tasks::needed_torrents`], judged with every replaced torrent
///   left out): it holds a copy of a kept title that no torrent that remains serves as well, or a
///   kept title it has no copy of (such as a show whose files all sit beside it with no episode
///   read, rule 42), or a kept title while its files are unread. A set, or a pack that also holds
///   another show, therefore stays while another kept title needs it;
/// - it is protected ([`crate::keeping::protected`]: by rule 31, added directly with a file DMM
///   could not place, by ruling 23, a set DMM could not split, or holding a file whose name gives
///   only episodes TMDB does not list while placing no episode of its show);
/// - or an admin keeps a file of it (rule 34 of the unread-files design);
/// - or a language setting or the points changed less than a day ago (rule 14 of that design, rule
///   27 of the points design);
/// - or, at a swap, it holds a copy of the swapped title whose place no copy left may take
///   ([`crate::tasks::irreplaceable_torrents`]). A visit does not know the new copy's languages
///   before it stages it, so it does not ask;
/// - or it was added directly and its files are unread, unless a cached file list of it shows a
///   single feature-length video ([`crate::acquire::count_feature_videos`]), since the scan has not
///   yet said what it holds (rule 50): a list that shows more than one (a set the schema step
///   carried as one film's record), no list cached, or none that can be read (the read of the
///   cache fails, [`crate::store::Store::try_all_infos`], or its row does not decode) keeps it.
///
/// The swapped title itself is left out of the kept titles, so only the other titles a torrent
/// holds can keep it. The swap has already judged the staged copy better than each copy it
/// replaces; and the staged copy's files are unread until the scan places them, so it serves
/// nothing there yet.
///
/// A torrent serves only as dedup counts it ([`crate::tasks::serving_torrents`]): listed
/// `downloaded` in the swap's `listing`, not hidden by the instant repair, with a cached file list
/// that shows a video; with an empty `listing` none does, while the carve-out still reads the
/// cached lists. A release whose corrections row does not decode serves nothing either, and a
/// file a person placed does not protect its torrent ([`crate::keeping::protected`]). Copies are
/// compared under what an admin decided, as dedup compares them: a torrent that holds another
/// title's live pick stays while that title is kept, a copy turned away covers nothing, and an
/// open pick's copy serves nothing. A torrent a pick still open names stays too: the pick job
/// swaps it in. The records, the lists, the corrections and what an admin decided are read afresh,
/// so a title listed, or a pick opened or swapped in, while the pass ran counts.
/// When any of them cannot be read, nothing is pruned. `asked` says
/// whether a swap asks, or a visit before it stages a candidate; only the log lines differ. Each
/// torrent to prune comes with its record and corrections row as read here ([`Prunable`]).
pub(super) async fn prunable_after_swap(
    app: &AppState,
    config: &crate::config::Config,
    swapped: &crate::keeping::TitleKey,
    replaced: &[String],
    listing: &[crate::rd_client::Torrent],
    asked: Asked<'_>,
) -> Vec<Prunable> {
    if replaced.is_empty() {
        return Vec::new();
    }
    match LibraryNow::read(app, config, None).await {
        Ok(library) => library.prunable(config, swapped, replaced, listing, asked),
        Err(unread) => {
            asked.warn_unread(swapped, &unread);
            Vec::new()
        }
    }
}

/// What rule 40 and dedup judge a swap by, read afresh in one go ([`LibraryNow::read`]).
#[derive(Clone)]
pub(super) struct LibraryNow {
    /// `Store::corrections_written` before the records were read: a correction written after that
    /// puts off the prune's deletes (ruling 25, `Store::claim_for_removal`).
    written: u64,
    pub(super) records: Vec<(String, TorrentRecord)>,
    lists: crate::store::ListSnapshot,
    /// What a person said of each release's files: a file a person placed protects nothing (rule 19
    /// of the re-match design), and a release whose row does not decode serves nothing (ruling 10),
    /// as dedup reads them.
    pub(super) corrections: crate::corrections::AllCorrections,
    /// What an admin decided, as dedup reads it: a torrent holding another title's live pick is
    /// needed while that title is kept (rule 18), a copy turned away covers nothing (rule 25), and
    /// an open pick's copy serves nothing (decision 20).
    pub(super) decided: crate::selection::DecidedTables,
    pub(super) selection: Vec<(String, crate::store::SelectionEntry)>,
    /// What the slots the copy about to be swapped in takes name now.
    taken_from: Vec<(String, crate::store::SelectionEntry)>,
    /// The ids of the torrents the instant repair hides.
    hidden: std::collections::HashSet<String>,
    /// The cached file lists, or why they could not be read.
    pub(super) infos:
        Result<std::collections::HashMap<String, crate::rd_client::TorrentInfo>, String>,
    /// The file list of the copy about to be swapped in, by its lowercased hash, which the provider
    /// listing may not show yet.
    staged: Option<(String, crate::rd_client::TorrentInfo)>,
    /// The titles that are kept, once a part of the library was taken ([`Self::around`]).
    kept_titles: Option<std::collections::HashSet<crate::keeping::TitleKey>>,
}

/// The copies `rec` holds, whether it supplies them or not.
fn copies_held(rec: &TorrentRecord) -> Vec<CopyKey> {
    let of_a_title = |title: &crate::torrents::HeldTitle| match title.kind {
        MediaKind::Movie => vec![(true, title.tmdb_id, None)],
        MediaKind::Series => (rec.episodes_of(title.tmdb_id).into_iter())
            .map(|episode| (false, title.tmdb_id, Some(episode)))
            .collect(),
    };
    rec.titles.iter().flat_map(of_a_title).collect()
}

/// The slot of `copy`.
fn slot_of_copy(&(_, tmdb_id, episode): &CopyKey) -> String {
    match episode {
        None => movie_slot(tmdb_id),
        Some((s, e)) => crate::store::episode_slot(tmdb_id, s, e),
    }
}

impl LibraryNow {
    /// Read it, with the copy `staged` as it will be once its slots name it and the scan has placed
    /// its files. The error names what could not be read.
    pub(super) async fn read(
        app: &AppState,
        config: &crate::config::Config,
        staged: Option<&StagedUpgrade>,
    ) -> Result<Self, String> {
        let unread =
            |what: &str, e: crate::error::AppError| format!("{what} could not be read ({e})");
        let written = app.store.corrections_written();
        let mut records =
            (app.store.try_all_torrents().await).map_err(|e| unread("the torrent records", e))?;
        let lists = (app.store.list_snapshot().await).map_err(|e| unread("the lists", e))?;
        let corrections =
            (app.store.try_all_corrections().await).map_err(|e| unread("the corrections", e))?;
        if let Some(staged) = staged {
            for (_, rec) in records
                .iter_mut()
                .filter(|(hash, rec)| hash.eq_ignore_ascii_case(&staged.hash) && !rec.files_read())
            {
                rec.files = Files::Read(staged.files.clone());
            }
        }
        let prefs = &config.acquisition.prefs;
        let decided =
            crate::selection::DecidedTables::read(&app.store, &records, prefs, now_secs())
                .await
                .map_err(|e| unread("what an admin decided", e))?;
        let selection =
            (app.store.try_all_selection().await).map_err(|e| unread("the slots", e))?;
        let mut library = LibraryNow {
            written,
            records,
            lists,
            corrections,
            decided,
            selection,
            taken_from: Vec::new(),
            hidden: app.repair_manager.hidden_torrent_ids().await,
            infos: (app.store.try_all_infos().await)
                .map_err(|e| unread("the cached file lists", e)),
            staged: staged.map(|s| (s.hash.to_ascii_lowercase(), s.info.clone())),
            kept_titles: None,
        };
        if let Some(staged) = staged {
            library.give_the_slots(&staged.hash, &staged.slot_files);
        }
        Ok(library)
    }

    /// Have the slots of `slot_files` name the torrent `hash`, each its file, as a swap to it does,
    /// which ends the pick of a slot it moves.
    fn give_the_slots(&mut self, hash: &str, slot_files: &[(String, String)]) {
        for (slot, file_path) in slot_files {
            self.decided.picks.remove(slot);
            self.decided.void_picks.remove(slot);
            let named = self.selection.extract_if(.., |(taken, _)| taken == slot);
            self.taken_from.extend(named);
            let entry = crate::store::SelectionEntry {
                hash: hash.to_string(),
                file_path: file_path.clone(),
            };
            self.selection.push((slot.clone(), entry));
        }
        self.decided.know_slots(&self.selection);
    }

    /// The part of it dedup weighs against a release that holds `copies`: the torrents that hold one
    /// of them, those that share another copy with such a torrent, and so on. No other torrent has a
    /// say in what dedup deletes among these ([`crate::tasks::plan_dedup`] compares the torrents
    /// that hold the same film or episode). Which titles are kept is told by the whole library, and
    /// a title's languages by the first record that has them, so that record stays as well.
    fn around(mut self, config: &crate::config::Config, copies: &[CopyKey]) -> LibraryNow {
        self.kept_titles = Some(self.kept(config));
        let held: Vec<Vec<CopyKey>> = (self.records.iter())
            .map(|(_, rec)| copies_held(rec))
            .collect();
        let mut met: std::collections::HashSet<CopyKey> = copies.iter().copied().collect();
        let mut stays = vec![false; held.len()];
        loop {
            let mut grew = false;
            for (stays, held) in stays.iter_mut().zip(&held) {
                if !*stays && held.iter().any(|copy| met.contains(copy)) {
                    met.extend(held);
                    (*stays, grew) = (true, true);
                }
            }
            if !grew {
                break;
            }
        }
        let mut titles: std::collections::HashSet<(bool, u64)> =
            met.iter().map(|&(is_film, id, _)| (is_film, id)).collect();
        for (stays, (_, rec)) in stays.iter_mut().zip(&self.records) {
            for title in rec.titles.iter().filter(|_| rec.counts()) {
                let key = (title.kind == MediaKind::Movie, title.tmdb_id);
                if title.original_language.is_some() && titles.remove(&key) {
                    *stays = true;
                }
            }
        }
        let mut stays = stays.into_iter();
        self.records.retain(|_| stays.next() == Some(true));
        let hashes: std::collections::HashSet<String> = (self.records.iter())
            .map(|(hash, _)| hash.to_ascii_lowercase())
            .collect();
        let is_met = |hash: &str| hashes.contains(&hash.to_ascii_lowercase());
        let slots: std::collections::HashSet<String> = met.iter().map(slot_of_copy).collect();
        self.selection
            .retain(|(slot, entry)| slots.contains(slot) || is_met(&entry.hash));
        if let Ok(infos) = &mut self.infos {
            infos.retain(|_, info| is_met(&info.hash));
        }
        self.decided.judged.keep_only(&hashes);
        self
    }

    /// The request a release for the title `title` would be recorded with, as a copy of it has it.
    /// `None` when the library holds no copy of the title.
    fn request_for(
        &self,
        (media_type, tmdb_id): &crate::keeping::TitleKey,
    ) -> Option<crate::store::AcquireRequest> {
        let kind = MediaKind::from(media_type);
        let mut counting = self.records.iter().filter(|(_, rec)| rec.counts());
        let copy = counting.find_map(|(_, rec)| rec.copy_of(kind, *tmdb_id));
        copy.map(|copy| copy.request)
    }

    /// Put `release` in it, which is not staged yet and is for the title of `request`: a file for
    /// each of `copies` that passed its check, with the slots of them, or, where `taking` names a
    /// torrent, with those that name it or nothing.
    fn take_in_a_release(
        &mut self,
        request: crate::store::AcquireRequest,
        copies: &[CopyKey],
        taking: Option<&str>,
        release: &Promised,
    ) {
        let hash = release.hash.as_str();
        // Names that tell nothing: the kinds of the files are those of the release.
        let files: Vec<FileRecord> = (copies.iter().enumerate())
            .map(|(index, &(_, tmdb_id, episode))| FileRecord {
                path: format!("{index}.mkv"),
                bytes: release.bytes,
                placement: match episode {
                    None => Placement::Film { tmdb_id },
                    Some(episode) => Placement::Episodes {
                        tmdb_id,
                        episodes: vec![episode],
                    },
                },
                quality: Some(release.quality.clone()),
                numbering: crate::numbering::FileNumbering::AsNamed,
            })
            .collect();
        let takes = |slot: &String| {
            taking.is_none_or(|of| {
                let mut named = self.selection.iter();
                let named = named.find(|(named, _)| named == slot);
                named.is_none_or(|(_, entry)| entry.hash.eq_ignore_ascii_case(of))
            })
        };
        let slot_files: Vec<(String, String)> = (copies.iter().map(slot_of_copy))
            .zip(files.iter().map(|file| file.path.clone()))
            .filter(|(slot, _)| takes(slot))
            .collect();
        let judged = std::mem::take(&mut self.decided.judged);
        let paths = files.iter().map(|file| file.path.clone());
        let stated = release.states_the_language;
        self.decided.judged = judged.with_a_passed_release(hash, paths, stated);
        let listed = files.iter().map(|file| crate::rd_client::TorrentFile {
            id: 0,
            path: file.path.clone(),
            bytes: file.bytes,
            selected: 1,
        });
        let info = crate::rd_client::TorrentInfo {
            files: listed.collect(),
            ..Default::default()
        };
        self.staged = Some((hash.to_string(), info));
        let record = TorrentRecord {
            files: Files::Read(files),
            ..TorrentRecord::single_title(&TitleCopy {
                request,
                origin: Origin::Fetched,
                added_at: now_secs(),
                status: OwnedStatus::Verified,
                provides: Vec::new(),
                quality: None,
            })
        };
        self.records.push((hash.to_string(), record));
        self.give_the_slots(hash, &slot_files);
    }

    /// The cached file lists, none when they could not be read.
    pub(super) fn infos(&self) -> impl Iterator<Item = &crate::rd_client::TorrentInfo> {
        self.infos.iter().flat_map(|infos| infos.values())
    }

    /// The titles that are kept.
    fn kept(
        &self,
        config: &crate::config::Config,
    ) -> std::collections::HashSet<crate::keeping::TitleKey> {
        if let Some(kept) = &self.kept_titles {
            return kept.clone();
        }
        let (listed, leaving) = crate::keeping::listed_and_leaving(&self.lists);
        crate::keeping::kept_titles(
            &self.records,
            &listed,
            &leaving,
            now_secs(),
            config.watchlist.removal_delay_secs,
        )
    }

    /// The torrents that serve, as dedup counts them ([`crate::tasks::serving_torrents`]), and the
    /// copy about to be swapped in.
    fn serving(
        &self,
        listing: &[crate::rd_client::Torrent],
    ) -> std::collections::HashMap<String, &crate::rd_client::TorrentInfo> {
        let mut serving = crate::tasks::serving_torrents(listing, &self.hidden, self.infos());
        serving.extend(self.staged.iter().map(|(hash, info)| (hash.clone(), info)));
        serving.retain(|hash, _| !self.corrections.unreadable.contains(hash));
        serving
    }

    /// Of the torrents `replaced`, those with a copy of the title `swapped` whose place no copy left
    /// may take ([`crate::tasks::irreplaceable_torrents`]), once `staged` has its slots. A copy left
    /// counts while its torrent can serve: it is in the `listing` or `adopted` since, and one the scan
    /// has no file list of yet counts too.
    fn irreplaceable(
        &self,
        prefs: &crate::config::QualityPrefs,
        swapped: &crate::keeping::TitleKey,
        replaced: &std::collections::HashSet<String>,
        (listing, adopted): (&[crate::rd_client::Torrent], &[String]),
        staged: &str,
    ) -> std::collections::HashSet<String> {
        let serving = self.serving(listing);
        let mut files: std::collections::HashMap<String, &crate::rd_client::TorrentInfo> = self
            .infos()
            .map(|info| (info.hash.to_ascii_lowercase(), info))
            .collect();
        files.extend(serving.iter().map(|(hash, info)| (hash.clone(), *info)));
        let present: std::collections::HashSet<String> = listing
            .iter()
            .filter(|t| t.status == "downloaded" && !self.hidden.contains(&t.id))
            .map(|t| &t.hash)
            .chain(adopted)
            .map(|hash| hash.to_ascii_lowercase())
            .filter(|hash| {
                !self.corrections.unreadable.contains(hash)
                    && (serving.contains_key(hash) || !files.contains_key(hash))
            })
            .collect();
        crate::tasks::irreplaceable_torrents(
            swapped,
            replaced,
            crate::tasks::AfterTheSwap {
                records: &self.records,
                selection: &self.selection,
                taken_from: &self.taken_from,
                staged,
                present: &present,
                files: &files,
                prefs,
                decided: self.decided.decided(),
            },
        )
    }

    /// The torrents to prune ([`prunable_after_swap`]).
    pub(super) fn prunable(
        &self,
        config: &crate::config::Config,
        swapped: &crate::keeping::TitleKey,
        replaced: &[String],
        listing: &[crate::rd_client::Torrent],
        asked: Asked<'_>,
    ) -> Vec<Prunable> {
        let (media_type, tmdb_id) = swapped;
        let decided = &self.decided;
        let corrections = &self.corrections;
        let prefs = &config.acquisition.prefs;
        // Where none of a torrent's file lists can be read (the read fails, or its row does not
        // decode), what an unread torrent holds is unknown, and the carve-out below keeps it.
        if let Err(unread) = &self.infos {
            let kept = match asked {
                Asked::AtTheSwap { .. } => "keeping every unread torrent added directly",
                Asked::BeforeStaging | Asked::OfARelease { .. } => {
                    "every unread torrent added directly counts as staying"
                }
            };
            warn!("upgrade: {media_type:?} tmdb {tmdb_id} {unread}; {kept}");
        }
        let mut kept = self.kept(config);
        kept.remove(swapped);
        let serving = self.serving(listing);
        let without: std::collections::HashSet<String> =
            replaced.iter().map(|h| h.to_ascii_lowercase()).collect();
        let needed = crate::tasks::needed_torrents(
            &self.records,
            &kept,
            &without,
            &serving,
            prefs,
            decided.decided(),
        );
        // At a swap, the torrents with a copy of the swapped title whose place no copy left may
        // take. Before staging the new copy's languages are unknown.
        let irreplaceable = match asked {
            Asked::BeforeStaging => Default::default(),
            Asked::OfARelease { hash } => {
                self.irreplaceable(prefs, swapped, &without, (listing, &[]), hash)
            }
            Asked::AtTheSwap { staged, adopted } => {
                self.irreplaceable(prefs, swapped, &without, (listing, adopted), staged)
            }
        };
        // Per hash, the most feature-length videos any of its cached file lists shows.
        let mut features: std::collections::HashMap<String, usize> = Default::default();
        for info in self.infos() {
            let count = features.entry(info.hash.to_ascii_lowercase()).or_default();
            *count = (*count).max(crate::acquire::count_feature_videos(info));
        }
        let by_hash: std::collections::HashMap<String, &TorrentRecord> = self
            .records
            .iter()
            .map(|(h, rec)| (h.to_ascii_lowercase(), rec))
            .collect();
        let why_it_stays = |h: &String| {
            let lc = h.to_ascii_lowercase();
            let rec = by_hash.get(&lc);
            if needed.contains(&lc) {
                Some("another title it holds needs it")
            } else if decided.decided().open(&lc) {
                // Read afresh under `redundant_removal`, so a pick opened after the pass read the
                // requests counts: the pick job swaps this copy in.
                Some("a pick still open names it")
            } else if decided.judged.holds_a_kept_file(&lc) {
                Some("an admin keeps a file of it")
            } else if decided.settling {
                Some(SETTLING)
            } else if irreplaceable.contains(&lc) {
                Some("no copy left may take the place of one of its own")
            } else if rec.is_some_and(|rec| crate::keeping::protected(rec, corrections.of(&lc))) {
                Some("added directly with a file DMM could not place, a set DMM could not split, or holding only files of a show TMDB has no episode for")
            } else if rec.is_some_and(|rec| {
                let listed = serving.get(&lc);
                let unread = !rec.files_read()
                    || listed.is_some_and(|info| crate::tasks::lists_an_unknown_file(rec, info));
                rec.origin == Origin::AddedDirectly && unread && features.get(&lc) != Some(&1)
            }) {
                Some(
                    "added directly, a file of it unread, and no file list of it showing a single film",
                )
            } else {
                None
            }
        };
        let mut out = Vec::new();
        for h in replaced {
            match (why_it_stays(h), asked) {
                (Some(why), Asked::AtTheSwap { .. }) => debug!(
                    "upgrade: {media_type:?} tmdb {tmdb_id} {} kept: {why}; only the slot moves",
                    short_hash(h)
                ),
                (Some(why), Asked::BeforeStaging | Asked::OfARelease { .. }) => debug!(
                    "upgrade: {media_type:?} tmdb {tmdb_id} {} would stay after a swap: {why}",
                    short_hash(h)
                ),
                (None, _) => out.push(Prunable {
                    hash: h.clone(),
                    judged: crate::store::Judged::of(h, &self.records, corrections, self.written),
                }),
            }
        }
        out
    }
}

/// Ruling V, asked between the check of a staged release and its swap: whether dedup would delete
/// the copy `staged` once the swap has pruned `pruned`, because a copy the swap leaves serves
/// everything it holds at least as well. The next visit would then stage the same release again,
/// and every visit after it. `library` is the library with the copy in its slots
/// ([`LibraryNow::read`]), and dedup's own planner answers ([`crate::tasks::plan_dedup`]). A copy
/// that ranks higher than each one left is not undone: it takes its slots, and both stay. An error
/// says why it cannot be told, and the swap then waits. `judged` is what its files count as: as they
/// are at the swap, and once each was read before a release is staged ([`Foreseen`]).
pub(super) fn undone_by_dedup(
    (library, judged): (&LibraryNow, &crate::languages::Judged),
    config: &crate::config::Config,
    staged: &str,
    pruned: &[Prunable],
    listing: &[crate::rd_client::Torrent],
) -> Result<bool, String> {
    if let Err(unread) = &library.infos {
        return Err(unread.clone());
    }
    let mut serving = library.serving(listing);
    serving.retain(|hash, _| !pruned.iter().any(|p| p.hash.eq_ignore_ascii_case(hash)));
    let plan = crate::tasks::plan_dedup(
        &library.records,
        &library.kept(config),
        &library.selection,
        &serving,
        &config.acquisition.prefs,
        &library.corrections,
        library.decided.decided().with_files_as(judged),
    );
    Ok(plan.remove.iter().any(|h| h.eq_ignore_ascii_case(staged)))
}

/// A torrent [`prunable_after_swap`] lets go, with what it was judged by: its record and its
/// corrections row as read then, which the prune checks again right before its delete
/// ([`prune_behind_staged`]).
pub(super) struct Prunable {
    pub(super) hash: String,
    pub(super) judged: crate::store::Judged,
}

/// Who asks [`prunable_after_swap`], which its log lines say: a swap, of the torrents it has just
/// replaced, or a visit before it stages a candidate, of those a swap would replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Asked<'a> {
    AtTheSwap {
        /// The hash of the copy just swapped in.
        staged: &'a str,
        /// The copies adopted earlier this visit, which count as present though the listing may
        /// not show them yet.
        adopted: &'a [String],
    },
    BeforeStaging,
    /// The same of the release `hash`, put in the library as if it was staged ([`Foreseen`]).
    OfARelease {
        hash: &'a str,
    },
}

impl Asked<'_> {
    /// Log that `unread` keeps every torrent whose copy of `swapped` is replaced.
    pub(super) fn warn_unread(&self, swapped: &crate::keeping::TitleKey, unread: &str) {
        let (media_type, tmdb_id) = swapped;
        let nothing_pruned = match self {
            Asked::AtTheSwap { .. } => "pruning nothing",
            Asked::BeforeStaging | Asked::OfARelease { .. } => {
                "every torrent a swap would replace counts as staying"
            }
        };
        warn!("upgrade: {media_type:?} tmdb {tmdb_id} {unread}; {nothing_pruned}");
    }
}

/// What a swap replaces the copies of, as dedup compares copies: the film's, or those of these
/// episodes of the show.
#[derive(Debug, Clone, Copy)]
pub(super) enum Replacing<'a> {
    Film,
    Episodes(&'a [(u32, u32)]),
}

/// The slots a swap takes ([`foresee`]).
#[derive(Debug, Clone, Copy)]
pub(super) enum Taking<'a> {
    /// Those of every copy it makes.
    Every,
    /// Only those that name this torrent, or nothing: a pack in place of a pack.
    Of(&'a str),
}

/// A film (`None`), or an episode of a show, that a torrent holds a copy of: whether it is a film,
/// its title's TMDB id, and its season and number.
type CopyKey = (bool, u64, Option<(u32, u32)>);

/// A release that is not staged yet, as [`Foreseen`] puts it in the library.
struct Promised {
    /// Its own hash, lowercased: dedup decides by it between torrents that are otherwise alike.
    hash: String,
    /// What each of its files would be.
    quality: QualitySummary,
    /// The size of each of its files, 0 where the search gives none.
    bytes: u64,
    /// Whether its sound states a wanted language, as far as DMM knows.
    states_the_language: bool,
}

/// Ruling 29, asked before a release is staged: the library, to put a release in that holds each
/// film or episode of `replacing`, copies of the title `swapped`, and has the slots of them
/// `taking` names. The film pass, both episode phases with rule 26's files, a pack in place of a
/// pack and consolidation ask it whether a release would last ([`Foreseen::lasts`]). So what a visit
/// stages and what dedup then does are judged by one planner, [`crate::tasks::plan_dedup`]. Nothing
/// is deleted here, so no lock is taken: the swap asks again under `AppState::redundant_removal`
/// ([`judge_the_swap`]).
pub(super) async fn foresee<'a>(
    app: &'a UpgradePass<'a>,
    swapped: &crate::keeping::TitleKey,
    replacing: Replacing<'_>,
    taking: Taking<'_>,
) -> Foreseen<'a> {
    let is_film = swapped.0 == MediaType::Movie;
    let copies: Vec<CopyKey> = match replacing {
        Replacing::Film => vec![(is_film, swapped.1, None)],
        Replacing::Episodes(episodes) => (episodes.iter())
            .map(|&episode| (is_film, swapped.1, Some(episode)))
            .collect(),
    };
    let library = match LibraryNow::read(app, &app.config, None).await {
        Ok(library) => Some(library),
        Err(unread) => {
            Asked::BeforeStaging.warn_unread(swapped, &unread);
            None
        }
    };
    let listing = app.listing.get().map_or(&[][..], Vec::as_slice);
    let serving = library.as_ref().map(|library| {
        let serving = library.serving(listing).into_keys();
        serving.collect()
    });
    Foreseen {
        app,
        swapped: swapped.clone(),
        library: library.map(|library| library.around(&app.config, &copies)),
        copies,
        taking: match taking {
            Taking::Every => None,
            Taking::Of(hash) => Some(hash.to_string()),
        },
        serving: serving.unwrap_or_default(),
    }
}

/// The library [`foresee`] read.
pub(super) struct Foreseen<'a> {
    app: &'a UpgradePass<'a>,
    swapped: crate::keeping::TitleKey,
    /// What a release put in it holds.
    copies: Vec<CopyKey>,
    /// The torrent whose slots alone it takes, with those that name none ([`Taking::Of`]).
    taking: Option<String>,
    /// The part of the library dedup weighs against such a release ([`LibraryNow::around`]). `None`
    /// when a table could not be read.
    library: Option<LibraryNow>,
    /// The torrents that serve in the whole library, by lowercased hash.
    serving: std::collections::HashSet<String>,
}

/// The quality the file of `cand` that serves would have in the library: its release's, or its
/// file's where DMM read it before, capped by the file the search result names. The resolution of the
/// image is no name's and is not capped. It stands as the release's own, since the files the release
/// is foreseen with are judged as of no known size.
pub(super) fn quality_promised(cand: &release::ReleaseInfo) -> QualitySummary {
    let quality = QualitySummary::of_candidate(cand);
    let named = cand.file_name.as_ref();
    let capped = named.and_then(|name| served_quality(Some(&quality), name));
    let mut promised = capped.unwrap_or(quality);
    if let Some(of_the_image) = promised.image_resolution.take() {
        promised.resolution = of_the_image.height();
    }
    promised
}

impl Foreseen<'_> {
    /// Whether `cand` would stay in the library once a swap to it had replaced the torrents
    /// `replaced`, so that it is worth staging: the swap's own question ([`undone_by_dedup`], on
    /// the torrents [`LibraryNow::prunable`] lets go). It is taken to pass, and what it holds beyond
    /// the copies foreseen does not count. One that would go again is logged at debug. When a table
    /// cannot be read dedup deletes nothing, and any will do. While the cached file lists cannot be
    /// read [`may_stage`] lets nothing be staged. The runtime gets its thread back before each
    /// question, since a search can find dozens of releases.
    pub(super) async fn lasts(&self, cand: &release::ReleaseInfo, replaced: &[String]) -> bool {
        let Some(library) = &self.library else {
            return true;
        };
        let Some(request) = library.request_for(&self.swapped) else {
            return true;
        };
        tokio::task::yield_now().await;
        let release = Promised {
            hash: cand.info_hash.to_ascii_lowercase(),
            quality: quality_promised(cand),
            bytes: self.size_of_a_file(cand),
            states_the_language: self.states_the_language(cand, &request).await,
        };
        let lasts = self.ask(library.clone(), request, &release, replaced);
        if !lasts {
            let (media_type, tmdb_id) = &self.swapped;
            debug!(
                "upgrade: {media_type:?} tmdb {tmdb_id} {} not staged: a copy that stays after the swap makes the new one redundant, so dedup would remove it",
                short_hash(&cand.info_hash)
            );
        }
        lasts
    }

    /// The candidates of `ranked` from the first one that lasts on ([`Self::lasts`]), none when no
    /// one does. A later one is asked about when its turn comes ([`upgrade_episode_slot`]).
    pub(super) async fn after_those_that_go(
        &self,
        mut ranked: Vec<release::ReleaseInfo>,
        replaced: &[String],
    ) -> Vec<release::ReleaseInfo> {
        for at in 0..ranked.len() {
            if self.lasts(&ranked[at], replaced).await {
                return ranked.split_off(at);
            }
        }
        Vec::new()
    }

    /// [`Self::lasts`] of `release`, a release for the title of `request` put in `library`. Every
    /// file that is due a read counts as read: dedup waits for such a file and then removes the new
    /// copy for it, so a visit waits too.
    fn ask(
        &self,
        mut library: LibraryNow,
        request: crate::store::AcquireRequest,
        release: &Promised,
        replaced: &[String],
    ) -> bool {
        library.take_in_a_release(request, &self.copies, self.taking.as_deref(), release);
        let config = &self.app.config;
        let listing = self.app.listing.get().map_or(&[][..], Vec::as_slice);
        let hash = release.hash.as_str();
        let asked = Asked::OfARelease { hash };
        let pruned = library.prunable(config, &self.swapped, replaced, listing, asked);
        let once_read = library.decided.judged.clone().once_read();
        let undone = undone_by_dedup((&library, &once_read), config, hash, &pruned, listing);
        !undone.unwrap_or(false)
    }

    /// The size of each file of `cand` that would serve. The search gives that of the file it names,
    /// and else that of the whole release, which its episodes share.
    fn size_of_a_file(&self, cand: &release::ReleaseInfo) -> u64 {
        let files = match &cand.file_name {
            Some(_) => 1,
            None => self.copies.len().max(1),
        };
        cand.size_bytes.unwrap_or(0) / files as u64
    }

    /// Whether the sound of `cand`, a release for the title of `request`, states a wanted language
    /// as far as DMM knows ([`crate::languages::may_state_the_language`]). A release dropped for a
    /// copy that stays, since it turned out to state none, is then not staged again.
    async fn states_the_language(
        &self,
        cand: &release::ReleaseInfo,
        request: &crate::store::AcquireRequest,
    ) -> bool {
        let hash = cand.info_hash.to_ascii_lowercase();
        let of = std::collections::HashSet::from([hash.clone()]);
        let read = self.app.store.try_readings_of(of).await;
        let read = read.ok().and_then(|mut read| read.remove(&hash));
        let prefs = &self.app.config.acquisition.prefs;
        let named = cand.file_name.as_deref();
        read.is_none_or(|files| {
            crate::languages::may_state_the_language(&files, named, request, prefs)
        })
    }

    /// Of the torrents `replaced` by a swap and those with a copy it leaves (`left`), the ones that
    /// stay in the account after it, by lowercased hash: rule 40 keeps the first
    /// ([`LibraryNow::prunable`]), and the second count while dedup would count them as serving.
    /// All of them do when that cannot be told.
    pub(super) fn staying(
        &self,
        replaced: &[String],
        left: &[String],
    ) -> std::collections::HashSet<String> {
        let mut stay = replaced.to_vec();
        let mut left = left.to_vec();
        if let Some(library) = &self.library {
            let config = &self.app.config;
            let listing = self.app.listing.get().map_or(&[][..], Vec::as_slice);
            let asked = Asked::BeforeStaging;
            let pruned = library.prunable(config, &self.swapped, replaced, listing, asked);
            stay.retain(|h| !pruned.iter().any(|p| p.hash.eq_ignore_ascii_case(h)));
            if library.infos.is_ok() {
                left.retain(|h| self.serving.contains(&h.to_ascii_lowercase()));
            }
        }
        let stay = stay.iter().chain(&left);
        stay.map(|h| h.to_ascii_lowercase()).collect()
    }
}

#[cfg(test)]
mod tests;
